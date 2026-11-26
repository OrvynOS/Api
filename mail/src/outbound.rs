//! Outbound delivery: claim queued messages from the API, DKIM-sign them as the mail domain and
//! deliver straight to each recipient domain's MX over SMTP (STARTTLS when offered). Results go
//! back per recipient: sent, temp (retried later by the API's backoff) or perm (failed for good).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use mail_auth::crypto::{RsaKey, Sha256};
use mail_auth::dkim::DkimSigner;
use mail_auth::headers::HeaderWriter;
use mail_auth::{DnsError, Error as AuthError, MessageAuthenticator};
use mail_builder::headers::raw::Raw;
use mail_builder::MessageBuilder;
use mail_send::smtp::message::Parameters;
use mail_send::{SmtpClient, SmtpClientBuilder};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::PrivateKeyDer;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::api::{self, OutboundJob, RecipientResult, Results};
use crate::config::{config, domain_of};

pub fn resolver() -> &'static MessageAuthenticator {
    static R: LazyLock<MessageAuthenticator> = LazyLock::new(|| {
        MessageAuthenticator::new_system_conf().or_else(|_| MessageAuthenticator::new_cloudflare()).expect("DNS resolver")
    });
    &R
}

fn err_text(e: impl std::fmt::Display) -> String {
    e.to_string().chars().take(500).collect()
}

fn result(status: &'static str, error: Option<String>) -> RecipientResult {
    RecipientResult { status, error }
}

/// MX hosts for a domain, best first. Err((perm, message)) for domains that can't receive mail.
async fn mx_hosts(domain: &str) -> Result<Vec<String>, (bool, String)> {
    match resolver().mx_lookup(domain, None::<&mail_auth::dns::NoCache>).await {
        Ok(set) => {
            let mut records: Vec<_> = set.records.iter().cloned().collect();
            records.sort_by_key(|m| m.preference);
            let hosts: Vec<String> = records.iter().flat_map(|m| m.exchanges.iter().map(|e| e.trim_end_matches('.').to_string())).collect();
            // RFC 7505 null MX: the domain accepts no mail.
            if hosts.len() == 1 && hosts[0].is_empty() {
                return Err((true, format!("{domain} accepts no email (null MX)")));
            }
            Ok(hosts.into_iter().filter(|h| !h.is_empty()).collect())
        }
        Err(AuthError::Dns(DnsError::RecordNotFound(code))) => {
            if format!("{code:?}").to_lowercase().contains("nxdomain") {
                Err((true, format!("domain {domain} does not exist")))
            } else {
                // No MX record: the domain's own address is the implicit MX (RFC 5321 §5.1).
                Ok(vec![domain.to_string()])
            }
        }
        Err(e) => Err((false, format!("DNS lookup for {domain} failed ({})", err_text(e)))),
    }
}

/// 5xx is permanent; anything else (4xx: greylisting, full mailbox) is retried later.
fn classify(code: u16) -> &'static str {
    if code >= 500 { "perm" } else { "temp" }
}

enum Attempt {
    /// The server gave its verdict for each recipient.
    Done(Results),
    /// Couldn't talk to this host: try the next MX.
    Unreachable(String),
}

fn reply_of(e: &mail_send::Error) -> Option<(u16, String)> {
    match e {
        mail_send::Error::UnexpectedReply(r) => Some((r.code, format!("{} {}", r.code, r.message))),
        _ => None,
    }
}

/// MAIL FROM, RCPT TO for each recipient, DATA: per-recipient results.
async fn transact<T: AsyncRead + AsyncWrite + Unpin>(client: &mut SmtpClient<T>, recipients: &[String], envelope_from: &str, message: &[u8]) -> Attempt {
    let all = |status: &'static str, error: String| Attempt::Done(recipients.iter().map(|r| (r.clone(), result(status, Some(error.clone())))).collect());
    if let Err(e) = client.mail_from(envelope_from, &Parameters::new()).await {
        return match reply_of(&e) {
            Some((code, text)) => all(classify(code), text),
            None => Attempt::Unreachable(err_text(e)),
        };
    }
    let mut results: Results = BTreeMap::new();
    let mut accepted = vec![];
    for r in recipients {
        match client.rcpt_to(r, &Parameters::new()).await {
            Ok(()) => accepted.push(r.clone()),
            Err(e) => match reply_of(&e) {
                Some((code, text)) => {
                    results.insert(r.clone(), result(classify(code), Some(text)));
                }
                None => return Attempt::Unreachable(err_text(e)),
            },
        }
    }
    if accepted.is_empty() {
        return Attempt::Done(results);
    }
    match client.data(message).await {
        Ok(_) => {
            for r in accepted {
                results.insert(r, result("sent", None));
            }
        }
        Err(e) => {
            let (status, text) = match reply_of(&e) {
                Some((code, text)) => (classify(code), text),
                // The connection broke after DATA: we can't know, so retry (a rare duplicate beats a loss).
                None => ("temp", err_text(e)),
            };
            for r in accepted {
                results.insert(r, result(status, Some(text.clone())));
            }
        }
    }
    Attempt::Done(results)
}

/// Opportunistic STARTTLS: most MX certificates don't match their hostname, and refusing them would
/// just mean sending in plain text instead. Without STARTTLS on offer, plain SMTP.
async fn try_host(host: &str, port: u16, recipients: &[String], envelope_from: &str, message: &[u8]) -> Attempt {
    let builder = match SmtpClientBuilder::new(host.to_string(), port) {
        Ok(b) => b.implicit_tls(false).allow_invalid_certs().helo_host(config().hostname.clone()).timeout(Duration::from_secs(60)),
        Err(e) => return Attempt::Unreachable(e),
    };
    let outcome = match builder.connect().await {
        Ok(mut client) => {
            let r = transact(&mut client, recipients, envelope_from, message).await;
            let _ = client.quit().await;
            r
        }
        Err(mail_send::Error::MissingStartTls) => match builder.connect_plain().await {
            Ok(mut client) => {
                let r = transact(&mut client, recipients, envelope_from, message).await;
                let _ = client.quit().await;
                r
            }
            Err(e) => match reply_of(&e) {
                Some((code, text)) => Attempt::Done(recipients.iter().map(|r| (r.clone(), result(classify(code), Some(text.clone())))).collect()),
                None => Attempt::Unreachable(err_text(e)),
            },
        },
        // The server answered the greeting or EHLO with an error: its verdict stands.
        Err(e) => match reply_of(&e) {
            Some((code, text)) => Attempt::Done(recipients.iter().map(|r| (r.clone(), result(classify(code), Some(text.clone())))).collect()),
            None => Attempt::Unreachable(err_text(e)),
        },
    };
    match outcome {
        Attempt::Unreachable(e) => Attempt::Unreachable(format!("{host}: {e}")),
        done => done,
    }
}

/// A relay all mail goes through (OUTBOUND_RELAY), where outbound port 25 is blocked (Render) or for
/// local testing:
/// - `host:port`: a server that accepts mail from this host without AUTH (opportunistic STARTTLS);
/// - `smtp://user:pass@host:587`: STARTTLS required, then AUTH (Postmark, Mailgun, SES, Brevo…);
/// - `smtps://user:pass@host:465`: TLS from the start, then AUTH.
///
/// User and password may be percent-encoded (e.g. %40 for an @ in the user name).
#[derive(Debug, Clone, PartialEq)]
pub struct Relay {
    pub host: String,
    pub port: u16,
    pub credentials: Option<(String, String)>,
    pub implicit_tls: bool,
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_relay(value: &str) -> Option<Relay> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    let (scheme, rest) = match v.split_once("://") {
        Some((s, r)) => (s.to_lowercase(), r),
        None => (String::new(), v),
    };
    let rest = rest.trim_end_matches('/');
    let (userinfo, hostport) = match rest.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, rest),
    };
    let default_port = if scheme == "smtps" { 465 } else if scheme == "smtp" { 587 } else { 25 };
    let (host, port) = hostport.rsplit_once(':').map_or((hostport.to_string(), default_port), |(h, p)| (h.to_string(), p.parse().unwrap_or(default_port)));
    let credentials = userinfo.map(|u| {
        let (user, pass) = u.split_once(':').unwrap_or((u, ""));
        (percent_decode(user), percent_decode(pass))
    });
    Some(Relay { host, port, credentials, implicit_tls: scheme == "smtps" })
}

/// Send through an authenticating relay: TLS (STARTTLS or implicit) is required, never plain text.
async fn try_relay(relay: &Relay, creds: &(String, String), recipients: &[String], envelope_from: &str, message: &[u8]) -> Attempt {
    let builder = match SmtpClientBuilder::new(relay.host.clone(), relay.port) {
        Ok(b) => b.implicit_tls(relay.implicit_tls).helo_host(config().hostname.clone()).timeout(Duration::from_secs(60)).credentials((creds.0.clone(), creds.1.clone())),
        Err(e) => return Attempt::Unreachable(e),
    };
    match builder.connect().await {
        Ok(mut client) => {
            let r = transact(&mut client, recipients, envelope_from, message).await;
            let _ = client.quit().await;
            r
        }
        Err(e) => match reply_of(&e) {
            Some((code, text)) => Attempt::Done(recipients.iter().map(|r| (r.clone(), result(classify(code), Some(text.clone())))).collect()),
            None => Attempt::Unreachable(format!("{}: {}", relay.host, err_text(e))),
        },
    }
}

/// Deliver one message to the recipients on one domain, trying its MX hosts in order (or the relay).
pub async fn deliver_to_domain(domain: &str, recipients: &[String], envelope_from: &str, message: &[u8]) -> Results {
    let all = |status: &'static str, error: &str| recipients.iter().map(|r| (r.clone(), result(status, Some(error.to_string())))).collect::<Results>();
    let relay = std::env::var("OUTBOUND_RELAY").ok().and_then(|v| parse_relay(&v));
    if let Some(r @ Relay { credentials: Some(creds), .. }) = &relay {
        return match try_relay(r, creds, recipients, envelope_from, message).await {
            Attempt::Done(mut results) => {
                for rc in recipients {
                    results.entry(rc.clone()).or_insert_with(|| result("temp", Some("not accepted".into())));
                }
                results
            }
            Attempt::Unreachable(e) => all("temp", &e),
        };
    }
    let hosts: Vec<(String, u16)> = match relay {
        Some(r) => vec![(r.host, r.port)],
        None => match mx_hosts(domain).await {
            Ok(h) => h.into_iter().map(|h| (h, 25)).collect(),
            Err((perm, e)) => return all(if perm { "perm" } else { "temp" }, &e),
        },
    };
    let mut last_error = "no MX host reachable".to_string();
    for (host, port) in hosts.iter().take(5) {
        match try_host(host, *port, recipients, envelope_from, message).await {
            Attempt::Done(mut results) => {
                for r in recipients {
                    results.entry(r.clone()).or_insert_with(|| result("temp", Some("not accepted".into())));
                }
                return results;
            }
            Attempt::Unreachable(e) => last_error = e,
        }
    }
    all("temp", &last_error)
}

// ---------- Composing and signing ----------

/// The DKIM key (checked once at the first use; parsed per message, as RsaKey isn't Clone).
fn dkim_key() -> Option<RsaKey<Sha256>> {
    static OK: OnceLock<bool> = OnceLock::new();
    let pem = config().dkim_private_key.as_ref()?;
    let parse = || PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|e| e.to_string()).and_then(|der| RsaKey::<Sha256>::from_key_der(der).map_err(|e| e.to_string()));
    let ok = *OK.get_or_init(|| parse().map_err(|e| eprintln!("[mail] DKIM key: {e}")).is_ok());
    if ok { parse().ok() } else { None }
}

/// The message with a DKIM-Signature for the mail domain prepended (unsigned without a key).
pub fn sign(message: Vec<u8>) -> Vec<u8> {
    let Some(key) = dkim_key() else { return message };
    let c = config();
    let signer = DkimSigner::from_key(key).domain(c.domain.clone()).selector(c.dkim_selector.clone()).headers([
        "From",
        "To",
        "Cc",
        "Subject",
        "Date",
        "Message-ID",
        "In-Reply-To",
        "References",
        "MIME-Version",
        "Content-Type",
        "Auto-Submitted",
    ]);
    match signer.sign(&message) {
        Ok(sig) => {
            let mut out = sig.to_header().into_bytes();
            out.extend_from_slice(&message);
            out
        }
        Err(e) => {
            eprintln!("[mail] DKIM signing failed: {e}");
            message
        }
    }
}

fn bare_id(id: &str) -> String {
    id.trim().trim_start_matches('<').trim_end_matches('>').to_string()
}

/// The RFC 5322 message for a queued job.
pub fn compose(job: &OutboundJob) -> Vec<u8> {
    // The API sends Date.toUTCString() ("Tue, 24 Nov 2026 10:00:00 GMT"); ISO is accepted too.
    let date = chrono::DateTime::parse_from_rfc2822(&job.date)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(&job.date))
        .map(|d| d.timestamp())
        .unwrap_or_else(|_| chrono::Utc::now().timestamp());
    let mut m = MessageBuilder::new()
        .from((job.from.name.clone(), job.from.address.clone()))
        .to(job.to.iter().map(|a| a.as_str()).collect::<Vec<_>>())
        .subject(job.subject.as_str())
        .text_body(job.text.as_str())
        .message_id(bare_id(&job.message_id))
        .date(date);
    if !job.cc.is_empty() {
        m = m.cc(job.cc.iter().map(|a| a.as_str()).collect::<Vec<_>>());
    }
    if let Some(r) = &job.in_reply_to {
        m = m.in_reply_to(bare_id(r));
    }
    if !job.references.is_empty() {
        m = m.references(job.references.iter().map(|r| bare_id(r)).collect::<Vec<_>>());
    }
    // RFC 3834: agent mail is automatic, so other auto-responders (and other agents) don't answer it.
    if job.auto_submitted {
        m = m.header("Auto-Submitted", Raw::new(if job.in_reply_to.is_some() { "auto-replied" } else { "auto-generated" }));
    }
    m = m.header("X-Mailer", Raw::new("Orvyn Mail"));
    sign(m.write_to_vec().unwrap_or_default())
}

async fn deliver(job: OutboundJob) {
    let mut by_domain: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in &job.pending {
        by_domain.entry(domain_of(r)).or_default().push(r.clone());
    }
    let message = Arc::new(compose(&job));
    let mut tasks = vec![];
    for (domain, rcpts) in by_domain {
        let (message, from) = (message.clone(), job.envelope_from.clone());
        tasks.push(tokio::spawn(async move { deliver_to_domain(&domain, &rcpts, &from, &message).await }));
    }
    let mut results: Results = BTreeMap::new();
    for t in tasks {
        if let Ok(r) = t.await {
            results.extend(r);
        }
    }
    match api::report(job.id, &results).await {
        Ok(outcome) => {
            let summary = results.iter().map(|(r, x)| format!("{r}={}", x.status)).collect::<Vec<_>>().join(" ");
            println!("[out] #{} {summary} → {}", job.id, outcome["outcome"].as_str().unwrap_or("?"));
        }
        Err(e) => eprintln!("[out] #{} failed to report: {e}", job.id),
    }
}

pub struct Status {
    pub last_poll_at: AtomicI64,
    pub last_error: Mutex<Option<String>>,
    pub in_flight: AtomicUsize,
}

pub static STATUS: LazyLock<Status> = LazyLock::new(|| Status { last_poll_at: AtomicI64::new(0), last_error: Mutex::new(None), in_flight: AtomicUsize::new(0) });

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Poll the queue until stopped. An unreported claim is retried by the API once its lease expires.
pub fn start_outbound(stopping: Arc<AtomicBool>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let c = config();
        while !stopping.load(Ordering::SeqCst) {
            let free = c.outbound_concurrency.saturating_sub(STATUS.in_flight.load(Ordering::SeqCst));
            if free > 0 {
                match api::claim(free).await {
                    Ok(jobs) => {
                        STATUS.last_poll_at.store(now_ms(), Ordering::SeqCst);
                        *STATUS.last_error.lock().unwrap() = None;
                        for job in jobs {
                            STATUS.in_flight.fetch_add(1, Ordering::SeqCst);
                            tokio::spawn(async move {
                                deliver(job).await;
                                STATUS.in_flight.fetch_sub(1, Ordering::SeqCst);
                            });
                        }
                    }
                    Err(e) => {
                        eprintln!("[out] claim failed: {e}");
                        *STATUS.last_error.lock().unwrap() = Some(err_text(&e));
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(c.poll_ms)).await;
        }
    })
}

/// Wait for in-flight deliveries to finish (up to `timeout`).
pub async fn drain(timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while STATUS.in_flight.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Forward mail for postmaster@, abuse@ … to the operator, wrapped as an attachment (so the
/// original sender's DMARC isn't broken by re-sending it as them). Retried in memory a few times.
pub fn forward_to_admin(raw: Vec<u8>, rcpt: String, subject: String, from: String) {
    let Some(to) = config().admin_forward.clone() else { return };
    let c = config();
    let message = MessageBuilder::new()
        .from(("Orvyn Mail".to_string(), format!("postmaster@{}", c.domain)))
        .to(to.as_str())
        .subject(format!("[{rcpt}] {subject}").chars().take(300).collect::<String>())
        .text_body(format!("Mail for {rcpt} from {from}. The original message is attached."))
        .attachment("message/rfc822", "original.eml", raw)
        .header("Auto-Submitted", Raw::new("auto-generated"))
        .write_to_vec()
        .unwrap_or_default();
    let message = sign(message);
    // Bounces of these forwards go to a bare bounces@ address, which the server refuses: no loops.
    let envelope = format!("bounces@{}", c.domain);
    tokio::spawn(async move {
        let delays = [60u64, 300, 900, 3600];
        for n in 0..=delays.len() {
            let r = deliver_to_domain(&domain_of(&to), std::slice::from_ref(&to), &envelope, &message).await.remove(&to);
            match r {
                Some(x) if x.status == "sent" => return,
                Some(x) if x.status == "temp" && n < delays.len() => tokio::time::sleep(Duration::from_secs(delays[n])).await,
                other => {
                    eprintln!("[admin] forward of mail for {rcpt} failed: {}", other.and_then(|x| x.error).unwrap_or_default());
                    return;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Sender;
    use crate::config::Config;

    #[test]
    fn composes_and_signs() {
        crate::config::set(Config {
            domain: "orvyn.cash".into(),
            hostname: "mail.orvyn.cash".into(),
            dkim_selector: "orvyn1".into(),
            // A throwaway key made for this test only.
            dkim_private_key: Some(include_str!("../tests/dkim-test-key.pem").into()),
            max_message_bytes: 1 << 20,
            admin_forward: None,
            outbound_concurrency: 1,
            poll_ms: 1000,
        });
        let job = OutboundJob {
            id: 7,
            envelope_from: "bounces+7-abc@orvyn.cash".into(),
            from: Sender { name: "Nova".into(), address: "nova@orvyn.cash".into() },
            to: vec!["bob@example.com".into()],
            cc: vec![],
            pending: vec!["bob@example.com".into()],
            subject: "Re: Hello".into(),
            text: "Hi Bob".into(),
            message_id: "<m1@orvyn.cash>".into(),
            in_reply_to: Some("<q1@example.com>".into()),
            references: vec!["<q0@example.com>".into(), "<q1@example.com>".into()],
            auto_submitted: true,
            date: "Tue, 24 Nov 2026 10:00:00 GMT".into(),
        };
        let raw = String::from_utf8(compose(&job)).unwrap();
        assert!(raw.starts_with("DKIM-Signature:"), "{raw}");
        let sig = raw.split("\r\n").take_while(|l| !l.starts_with("From:") && !l.starts_with("Message-ID")).collect::<Vec<_>>().join("");
        assert!(sig.contains("d=orvyn.cash") && sig.contains("s=orvyn1"), "{sig}");
        for h in ["Message-ID: <m1@orvyn.cash>", "In-Reply-To: <q1@example.com>", "References: <q0@example.com>", "Auto-Submitted: auto-replied", "X-Mailer: Orvyn Mail", "Date: Tue, 24 Nov 2026 10:00:00 +0000", "Subject: Re: Hello"] {
            assert!(raw.contains(h), "missing {h}:\n{raw}");
        }
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;

    #[test]
    fn relays_parse() {
        assert_eq!(parse_relay("127.0.0.1:2525"), Some(Relay { host: "127.0.0.1".into(), port: 2525, credentials: None, implicit_tls: false }));
        assert_eq!(parse_relay("  "), None);
        assert_eq!(
            parse_relay("smtp://postmaster%40mg.orvyn.cash:p%3Ass@smtp.mailgun.org:587"),
            Some(Relay { host: "smtp.mailgun.org".into(), port: 587, credentials: Some(("postmaster@mg.orvyn.cash".into(), "p:ss".into())), implicit_tls: false })
        );
        assert_eq!(parse_relay("smtps://key:secret@smtp.postmarkapp.com"), Some(Relay { host: "smtp.postmarkapp.com".into(), port: 465, credentials: Some(("key".into(), "secret".into())), implicit_tls: true }));
        assert_eq!(parse_relay("smtp://u:p@relay.example"), Some(Relay { host: "relay.example".into(), port: 587, credentials: Some(("u".into(), "p".into())), implicit_tls: false }));
        // A broken escape is kept as it is; non-ASCII is fine.
        assert_eq!(parse_relay("smtp://ü%zz:p@h:25").unwrap().credentials, Some(("ü%zz".into(), "p".into())));
    }
}
