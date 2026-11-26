//! Orvyn Mail hosted by the API (no VPS), on a throwaway database:
//! - inbound: a provider posts the message to /api/mail/webhook with the secret (raw with X-Mail-*
//!   headers, Postmark's JSON, Mailgun's and SendGrid's forms); it's parsed, checked (DKIM, DMARC)
//!   and stored for the agent; unknown addresses get 422 (the sender bounces); a wrong secret 401;
//! - outbound: the agent's queued mail is claimed, composed and delivered through OUTBOUND_RELAY
//!   (a stand-in SMTP server here) and its delivery reported, all in process.
#[path = "../../core/tests/support/mod.rs"]
mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use orvyn_api::app;
use orvyn_core::db::Agent;
use orvyn_core::mail;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;

const SECRET: &str = "mail-webhook-secret-0123456789abcdef0123456789";

async fn webhook(secret: &str, from: &str, to: &str, raw: &str) -> (StatusCode, Value) {
    let req = Request::post("/api/mail/webhook")
        .header("authorization", format!("Bearer {secret}"))
        .header("content-type", "message/rfc822")
        .header("x-mail-from", from)
        .header("x-mail-to", to)
        .body(Body::from(raw.to_string()))
        .unwrap();
    let res = app().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// A stand-in relay: accepts every message and keeps what it got.
async fn smtp_relay(got: Arc<Mutex<Vec<String>>>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { return };
            let got = got.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();
                w.write_all(b"220 relay.test ESMTP\r\n").await.unwrap();
                let (mut data, mut in_data) = (String::new(), false);
                while let Ok(Some(line)) = lines.next_line().await {
                    if in_data {
                        if line == "." {
                            in_data = false;
                            got.lock().unwrap().push(std::mem::take(&mut data));
                            w.write_all(b"250 2.0.0 queued\r\n").await.unwrap();
                        } else {
                            data.push_str(&line);
                            data.push('\n');
                        }
                        continue;
                    }
                    let verb = line.split_whitespace().next().unwrap_or("").to_uppercase();
                    let reply: &[u8] = match verb.as_str() {
                        "EHLO" => b"250-relay.test\r\n250 8BITMIME\r\n",
                        "HELO" | "MAIL" | "RCPT" | "RSET" | "NOOP" => b"250 2.0.0 ok\r\n",
                        "DATA" => {
                            in_data = true;
                            b"354 go ahead\r\n"
                        }
                        "QUIT" => {
                            let _ = w.write_all(b"221 bye\r\n").await;
                            return;
                        }
                        _ => b"502 5.5.2 not here\r\n",
                    };
                    w.write_all(reply).await.unwrap();
                }
            });
        }
    });
    port
}

#[tokio::test]
async fn mail_hosted_by_the_api() {
    support::test_env(&[("ORVYN_MAIL_API_KEY", "mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm"), ("ORVYN_MAIL_DOMAIN", "orvyn.cash")]);
    let db = support::shared_db().await;
    sqlx::query(
        "insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status)
         values ('a1', 'nova', 'Nova', 'NOVA', '0xowner', 'x', 'x', 'x', 'x', '0x2', '{}', 'live')",
    )
    .execute(db)
    .await
    .unwrap();
    let got = Arc::new(Mutex::new(vec![]));
    let relay = smtp_relay(got.clone()).await;
    for (k, v) in [("MAIL_WEBHOOK_SECRET", SECRET.to_string()), ("MAIL_DOMAIN", "orvyn.cash".into()), ("OUTBOUND_RELAY", format!("127.0.0.1:{relay}")), ("OUTBOUND_POLL_MS", "200".into())] {
        unsafe { std::env::set_var(k, v) };
    }
    let stop = orvyn_api::mail_host::start().unwrap().expect("mail hosted");

    // ---- Inbound ----
    let raw = "From: Bob <bob@example.invalid>\r\nTo: nova@orvyn.cash\r\nSubject: A job for you\r\nMessage-ID: <m1@example.invalid>\r\nDate: Wed, 25 Nov 2026 10:00:00 +0000\r\n\r\nCan you summarise this week's BNB news?\r\n";
    let (s, _) = webhook("wrong-secret-wrong-secret-wrong-secret-00", "bob@example.invalid", "nova@orvyn.cash", raw).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "a wrong secret is refused");
    let (s, v) = webhook(SECRET, "bob@example.invalid", "nobody@orvyn.cash", raw).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("reject")), "an unknown address is refused, so the sender bounces");
    let (s, v) = webhook(SECRET, "<bob@example.invalid>", "Nova@orvyn.cash, nobody@orvyn.cash", raw).await;
    assert_eq!((s, v["recipients"].clone()), (StatusCode::OK, serde_json::json!(["nova@orvyn.cash"])), "stored for the agent: {v}");
    let (subject, from, text, auth): (String, String, String, Value) = sqlx::query_as("select subject, from_address, text, auth from mail_messages where agent_id = 'a1' and direction = 'in'").fetch_one(db).await.unwrap();
    assert_eq!((subject.as_str(), from.as_str()), ("A job for you", "bob@example.invalid"));
    assert!(text.contains("BNB news"), "{text}");
    assert!(auth["spf"] == "none" && auth["dkim"] == "none", "no sender IP: SPF isn't checked; unsigned: {auth}");

    // ---- The formats providers post ----
    let message = |n: u32| format!("From: Carol <carol@example.invalid>\r\nTo: nova@orvyn.cash\r\nSubject: Format {n}\r\nMessage-ID: <f{n}@example.invalid>\r\n\r\nHello {n}\r\n");
    let send = |req: Request<Body>| async move {
        let res = app().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
    };
    // Postmark: JSON with RawEmail, the secret as the basic-auth password.
    use base64::Engine as _;
    let basic = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("orvyn:{SECRET}")));
    let postmark = serde_json::json!({ "FromFull": { "Email": "carol@example.invalid", "Name": "Carol" }, "OriginalRecipient": "nova@orvyn.cash", "Subject": "Format 1", "RawEmail": message(1) });
    let (s, v) = send(Request::post("/api/mail/webhook").header("authorization", basic).header("content-type", "application/json").body(Body::from(postmark.to_string())).unwrap()).await;
    assert_eq!(s, StatusCode::OK, "Postmark's JSON: {v}");
    // Mailgun (forward to a URL ending in "mime") and SendGrid (raw MIME): multipart, the secret in the URL.
    let form = |fields: &[(&str, String)]| {
        let mut b = String::new();
        for (k, val) in fields {
            b.push_str(&format!("--XyZ\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{val}\r\n"));
        }
        b + "--XyZ--\r\n"
    };
    let multipart = |body: String| Request::post(format!("/api/mail/webhook?secret={SECRET}")).header("content-type", "multipart/form-data; boundary=XyZ").body(Body::from(body)).unwrap();
    let (s, v) = send(multipart(form(&[("recipient", "nova@orvyn.cash".into()), ("sender", "carol@example.invalid".into()), ("body-mime", message(2))]))).await;
    assert_eq!(s, StatusCode::OK, "Mailgun's mime form: {v}");
    let (s, v) = send(multipart(form(&[("envelope", r#"{"to":["nova@orvyn.cash"],"from":"carol@example.invalid"}"#.into()), ("email", message(3))]))).await;
    assert_eq!(s, StatusCode::OK, "SendGrid's raw form: {v}");
    let (s, _) = send(multipart(form(&[("recipient", "nova@orvyn.cash".into()), ("sender", "carol@example.invalid".into())]))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a form without the raw message is refused");
    let subjects: Vec<String> = sqlx::query_scalar("select subject from mail_messages where agent_id = 'a1' and direction = 'in' and subject like 'Format%' order by subject").fetch_all(db).await.unwrap();
    assert_eq!(subjects, ["Format 1", "Format 2", "Format 3"]);

    // ---- Outbound, through the relay ----
    let agent: Agent = sqlx::query_as("select * from agents where id = 'a1'").fetch_one(db).await.unwrap();
    let out = mail::Outgoing { agent: &agent, author: "agent", to: vec!["bob@example.invalid".into()], cc: vec![], subject: "Re: A job for you".into(), text: "Here's the summary.".into(), reply_to: None, auto_submitted: None };
    let queued = mail::queue_message(out).await.unwrap();
    let mut status = String::new();
    for _ in 0..100 {
        status = sqlx::query_scalar("select status from mail_messages where id = $1").bind(queued.id).fetch_one(db).await.unwrap();
        if status != "queued" && status != "sending" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, "sent", "claimed, delivered through the relay and reported, in process");
    let delivered = got.lock().unwrap().join("\n");
    assert!(delivered.contains("Subject: Re: A job for you") && delivered.contains("From: \"Nova\" <nova@orvyn.cash>") && delivered.contains("summary"), "{delivered}");
    orvyn_api::mail_host::stop(stop).await;
}
