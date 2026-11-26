//! What happens to a message a provider posted to the API: system addresses (postmaster@ & co.) are
//! forwarded to the operator; the rest is checked for SPF, DKIM and DMARC, parsed, and handed to
//! the API: plain text only, attachments listed but not stored.

use std::net::IpAddr;

use mail_auth::dmarc::verify::DmarcParameters;
use mail_auth::dmarc::Policy;
use mail_auth::spf::verify::SpfParameters;
use mail_auth::{SpfOutput, SpfResult};
use mail_auth::{AuthenticatedMessage, DkimResult, DmarcResult};
use mail_parser::MessageParser;

use crate::api::{self, ApiError, Attachment, Auth, From, InboundPayload};
use crate::config::{config, local_part, SYSTEM_LOCAL_PARTS, TEXT_LIMIT};
use crate::outbound::{forward_to_admin, resolver};

pub struct Envelope {
    pub mail_from: String,
    pub rcpts: Vec<String>,
    /// The sending server, when known (SMTP). Mail posted by a provider has none: SPF isn't checked
    /// and DMARC rests on aligned DKIM, as for forwarded mail.
    pub remote_ip: Option<IpAddr>,
    pub helo: String,
}

fn dkim_word(r: &DkimResult) -> &'static str {
    match r {
        DkimResult::Pass => "pass",
        DkimResult::Fail(_) => "fail",
        DkimResult::Neutral(_) => "neutral",
        DkimResult::TempError(_) => "temperror",
        DkimResult::PermError(_) => "permerror",
        DkimResult::None => "none",
    }
}

fn dmarc_word(r: &DmarcResult) -> &'static str {
    match r {
        DmarcResult::Pass => "pass",
        DmarcResult::Fail(_) => "fail",
        DmarcResult::TempError(_) => "temperror",
        DmarcResult::PermError(_) => "permerror",
        DmarcResult::None => "none",
    }
}

/// SPF, DKIM and DMARC for the message as received.
async fn authenticate(raw: &[u8], env: &Envelope) -> Auth {
    let r = resolver();
    let host = &config().hostname;
    let helo = if env.helo.is_empty() { "unknown" } else { env.helo.as_str() };
    // A null sender (bounces) is checked as postmaster@<HELO> (RFC 7208, 2.4).
    let sender = if env.mail_from.is_empty() { format!("postmaster@{helo}") } else { env.mail_from.clone() };
    let mail_from_domain = sender.rsplit_once('@').map_or(helo, |(_, d)| d).to_lowercase();
    let spf = match env.remote_ip {
        Some(ip) => r.verify_spf(SpfParameters::mail_from(ip, helo, host, &sender)).await,
        None => SpfOutput::new(mail_from_domain.clone()).with_result(SpfResult::None),
    };
    let Some(message) = AuthenticatedMessage::parse(raw) else {
        return Auth { spf: spf.result().to_string(), dkim: "none".into(), dmarc: "none".into(), dmarc_policy: None };
    };
    let dkim = r.verify_dkim(&message).await;
    let dmarc = r.verify_dmarc(DmarcParameters::new(&message, &dkim, &mail_from_domain, &spf)).await;
    let dmarc_result = dmarc.result();
    Auth {
        spf: spf.result().to_string(),
        dkim: if dkim.iter().any(|d| d.result() == &DkimResult::Pass) { "pass".into() } else { dkim.first().map_or("none", |d| dkim_word(d.result())).into() },
        dmarc: dmarc_word(&dmarc_result).into(),
        // The record's policy; none when the domain has no DMARC record.
        dmarc_policy: (!matches!(dmarc_result, DmarcResult::None)).then(|| {
            match dmarc.policy() {
                Policy::Reject => "reject",
                Policy::Quarantine => "quarantine",
                _ => "none",
            }
            .to_string()
        }),
    }
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Very rough HTML → text, only for messages that have no text part.
pub fn html_to_text(html: &str) -> String {
    let mut s = String::with_capacity(html.len());
    let lower = html.to_lowercase();
    // Drop <script> and <style> elements with their contents.
    let mut i = 0;
    while i < html.len() {
        let rest = &lower[i..];
        if let Some(tag) = ["<script", "<style"].iter().find(|t| rest.starts_with(**t)) {
            let close = format!("</{}>", &tag[1..]);
            match rest.find(&close) {
                Some(end) => i += end + close.len(),
                None => break,
            }
            continue;
        }
        let ch = html[i..].chars().next().unwrap();
        s.push(ch);
        i += ch.len_utf8();
    }
    // Line breaks for block ends, then strip the remaining tags.
    let mut out = String::with_capacity(s.len());
    let mut chars = s.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if c != '<' {
            out.push(c);
            continue;
        }
        let end = s[at..].find('>').map(|e| at + e);
        let Some(end) = end else {
            out.push(c);
            continue;
        };
        let tag = s[at + 1..end].trim().to_lowercase();
        let name = tag.trim_start_matches('/').split(|ch: char| ch.is_whitespace() || ch == '/').next().unwrap_or("");
        let block_end = tag.starts_with('/') && matches!(name, "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
        if name == "br" || block_end {
            out.push('\n');
        }
        while chars.peek().is_some_and(|(i, _)| *i <= end) {
            chars.next();
        }
    }
    let mut text = out.replace("&nbsp;", " ").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    while text.contains("\n\n\n") {
        text = text.replace("\n\n\n", "\n\n");
    }
    text.trim().to_string()
}

/// A header's value as text: unfolded, trimmed, at most 500 characters.
fn header_text(message: &mail_parser::Message, name: &str) -> Option<String> {
    let h = message.headers().get(name)?;
    let raw = String::from_utf8_lossy(h.raw_value()).to_string();
    let unfolded = raw.replace("\r\n", "").replace('\n', "");
    Some(truncate(unfolded.trim(), 500))
}

fn bracketed(id: &str) -> String {
    format!("<{}>", id.trim().trim_start_matches('<').trim_end_matches('>'))
}

pub enum Failure {
    /// The API refused the message itself (e.g. invalid): don't make the sender retry forever.
    Rejected,
    /// Try again later.
    Temporary,
}

pub async fn handle_message(raw: Vec<u8>, env: Envelope) -> Result<(), Failure> {
    let rcpts: Vec<String> = env.rcpts.iter().map(|r| r.to_lowercase()).collect();
    let (system, for_api): (Vec<String>, Vec<String>) = rcpts.into_iter().partition(|r| SYSTEM_LOCAL_PARTS.contains(&local_part(r)));

    let parsed = MessageParser::default().parse(&raw);
    let subject = parsed.as_ref().and_then(|m| m.subject()).map(|s| truncate(s, 2000)).unwrap_or_default();
    let from_box = parsed.as_ref().and_then(|m| m.from()).and_then(|f| f.first());
    let from_address = from_box.as_ref().and_then(|b| b.address()).map(|a| a.to_lowercase());

    for r in &system {
        forward_to_admin(raw.clone(), r.clone(), subject.clone(), from_address.clone().unwrap_or_else(|| env.mail_from.clone()));
    }
    if for_api.is_empty() {
        return Ok(());
    }

    let auth = authenticate(&raw, &env).await;
    let list = |l: Option<mail_parser::AddressList>| -> Vec<String> { l.map(|l| l.mailboxes().filter_map(|m| m.address().map(|a| a.to_lowercase())).take(50).collect()).unwrap_or_default() };
    let (text, payload_from, to, cc, message_id, in_reply_to, references, attachments, auto_submitted, precedence, list_id) = match &parsed {
        Some(m) => {
            let text = m.body_text(0).map(|t| t.to_string()).filter(|t| !t.trim().is_empty()).or_else(|| m.body_html(0).map(|h| html_to_text(&h))).unwrap_or_default();
            let refs: Vec<String> = m.references().map(|r| r.iter().map(bracketed).collect()).unwrap_or_default();
            let refs = refs[refs.len().saturating_sub(50)..].to_vec();
            let attachments = m
                .attachments()
                .take(50)
                .map(|a| Attachment {
                    filename: truncate(a.attachment_name().unwrap_or("attachment"), 255),
                    content_type: truncate(&a.content_type().map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream"))).unwrap_or_else(|| "application/octet-stream".into()), 255),
                    size: a.decoded_len(),
                })
                .collect();
            (
                text,
                from_box.as_ref().and_then(|b| b.address().map(|a| From { address: a.to_lowercase(), name: truncate(b.name().unwrap_or(""), 200) })),
                list(m.to()),
                list(m.cc()),
                m.message_id().map(bracketed),
                m.in_reply_to().and_then(|r| r.iter().next().map(bracketed)),
                refs,
                attachments,
                header_text(m, "Auto-Submitted"),
                header_text(m, "Precedence"),
                header_text(m, "List-Id"),
            )
        }
        None => (String::from_utf8_lossy(&raw).to_string(), None, vec![], vec![], None, None, vec![], vec![], None, None, None),
    };

    let payload = InboundPayload {
        recipients: for_api.clone(),
        mail_from: env.mail_from.clone(),
        remote_ip: env.remote_ip.map(|ip| ip.to_string()),
        auth,
        message_id,
        in_reply_to,
        references,
        from: payload_from,
        to,
        cc,
        subject,
        text: truncate(&text, TEXT_LIMIT),
        attachments,
        auto_submitted,
        precedence,
        list_id,
    };
    match api::inbound(&payload).await {
        Ok(r) => {
            println!(
                "[in] {} → {}: stored {}, bounces {} (spf {}, dkim {}, dmarc {})",
                if env.mail_from.is_empty() { "<>" } else { &env.mail_from },
                for_api.join(", "),
                r["stored"],
                r["bounces"],
                payload.auth.spf,
                payload.auth.dkim,
                payload.auth.dmarc
            );
            Ok(())
        }
        Err(ApiError { status, message }) => {
            eprintln!("[in] failed to store message: {message}");
            if (400..500).contains(&status) { Err(Failure::Rejected) } else { Err(Failure::Temporary) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_text() {
        let html = "<html><style>p{}</style><p>Hello&nbsp;there</p><div>Line<br>two &amp; more</div><script>x()</script></html>";
        assert_eq!(html_to_text(html), "Hello there\nLine\ntwo & more");
    }
}
