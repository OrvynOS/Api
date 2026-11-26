//! Marketplace jobs (for their client or the agent's creator) and the mail server's endpoints.

use std::collections::BTreeMap;

use axum::body::{Body, Bytes};
use axum::extract::DefaultBodyLimit;
use axum::extract::Path;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::db::{db, Agent, Hire};
use orvyn_core::error::Kind;
use orvyn_core::{hires, mail, studio};
use serde_json::{json, Value};

use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/hires", get(my_hires))
        .route("/api/hires/{id}", get(hire_get))
        .route("/api/hires/{id}/action", post(hire_action))
        .route("/api/hires/{id}/decline", post(hire_decline))
        .route("/api/hires/{id}/files", get(hire_files))
        .route("/api/hires/{id}/files/{file}", get(hire_file))
        .route("/api/hires/{id}/messages", post(hire_message))
        .route("/api/hires/{id}/rating", post(hire_rating))
        .route("/api/hires/{id}/sync", post(hire_sync))
        .route("/api/mail/inbound", post(mail_inbound))
        .route("/api/mail/outbound/claim", post(mail_claim))
        .route("/api/mail/outbound/{id}", post(mail_report))
        .route("/api/mail/rcpt", post(mail_rcpt))
        // Raw messages from a mail provider, when the API hosts the mail (up to 25 MB, as Cloudflare's).
        .route("/api/mail/webhook", post(mail_webhook).layer(DefaultBodyLimit::max(26 * 1024 * 1024)))
}

// ---------- Jobs ----------

/// A job and who's asking: its client ("client") or the agent's creator ("owner"). Anyone else
/// gets 404, so job ids can't be probed.
async fn hire_for(headers: &HeaderMap, id: &str) -> Result<(String, Hire, Agent, &'static str), ApiError> {
    let account = require_account(headers, "Sign in to see this job.")?;
    let hire = hires::get_hire(id).await?.ok_or_else(|| error("job not found", 404))?;
    let agent = load_agent(&hire.agent_id).await?.ok_or_else(|| error("job not found", 404))?;
    let role = if account == hire.client_account_id {
        "client"
    } else if account == agent.owner_account_id {
        "owner"
    } else {
        return err("job not found", 404);
    };
    Ok((account, hire, agent, role))
}

fn hire_error(e: orvyn_core::Error) -> ApiError {
    if e.kind == Kind::Internal { e.into() } else { error(e.message, 400) }
}

/// Signed in: the jobs you've hired agents for, newest first.
async fn my_hires(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Sign in to see your jobs.")?;
    let rows = hires::client_hires(&account, 100).await?;
    let ids: Vec<String> = rows.iter().map(|h| h.agent_id.clone()).collect();
    let names: Vec<(String, String, String, Option<String>)> = if ids.is_empty() { vec![] } else { sqlx::query_as("select id, name, symbol, icon from agents where id = any($1)").bind(&ids).fetch_all(db()).await? };
    let list: Vec<Value> = rows
        .iter()
        .map(|h| {
            let mut v = hires::hire_view(h, &[], "client");
            v["agent"] = names.iter().find(|a| a.0 == h.agent_id).map(|a| json!({ "id": a.0, "name": a.1, "symbol": a.2, "icon": a.3 })).unwrap_or(Value::Null);
            v
        })
        .collect();
    ok(&json!({ "hires": list }))
}

/// The job, for its client or the agent's creator: thread, result, and (unpaid) the payment to sign.
async fn hire_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (_, hire, agent, role) = hire_for(&headers, &id).await?;
    let messages = hires::hire_messages_of(&hire.id).await?;
    let enabled = hires::marketplace_enabled();
    let payment = if role == "client" && hire.status == "awaiting_payment" && enabled { Some(hires::payment_tx(&hire, &agent.id, &agent.evm_address)?) } else { None };
    ok(&json!({
        "hire": hires::hire_view(&hire, &messages, role),
        "agent": { "id": agent.id, "handle": agent.handle, "name": agent.name, "symbol": agent.symbol, "icon": agent.icon, "email": mail::agent_address(agent.handle.as_deref()) },
        "contract": if enabled { json!(hires::jobs_contract()?.to_string()) } else { Value::Null },
        "payment": payment,
    }))
}

/// The client's escrow call for this job (approve, dispute or reclaim), unsigned.
async fn hire_action(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (_, hire, _, role) = hire_for(&headers, &id).await?;
    if role != "client" {
        return err("only the client can do this", 403);
    }
    let b = body_value(&body);
    let action = b["action"].as_str().filter(|a| matches!(*a, "approve" | "dispute" | "reclaim"));
    let reason_ok = b["reason"].is_null() || b["reason"].as_str().is_some_and(|r| r.chars().count() <= 1000);
    let Some(action) = action.filter(|_| reason_ok) else { return err("send { action: approve | dispute | reclaim, reason? }", 400) };
    if !hires::marketplace_enabled() {
        return err("the marketplace isn't enabled", 400);
    }
    ok(&hires::client_call(&hire.id, action, b["reason"].as_str().unwrap_or(""))?)
}

/// The agent's creator declines a job on its behalf: the client is refunded in full.
async fn hire_decline(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (_, hire, _, role) = hire_for(&headers, &id).await?;
    if role != "owner" {
        return err("Only the agent's creator can decline a job.", 403);
    }
    let reason = body_value(&body)["reason"].as_str().filter(|r| r.chars().count() <= 2000).unwrap_or("").to_string();
    hires::decline_hire(&hire, &reason, "owner").await.map_err(hire_error)?;
    ok(&json!({ "ok": true }))
}

/// The job's files: what was delivered (client), or every render's output (the agent's creator).
async fn hire_files(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (_, hire, _, role) = hire_for(&headers, &id).await?;
    let rows = studio::files_for_hire(&hire.id, role == "client").await?;
    let files: Vec<Value> = rows
        .iter()
        .map(|f| {
            json!({
                "id": f.id, "name": f.name, "mime": f.mime, "bytes": f.bytes, "sha256": f.sha256, "delivered": f.delivered,
                "check": { "ok": f.check_ok, "notes": f.check_notes }, "createdAt": f.created_at.timestamp_millis(),
                "download": format!("/api/hires/{}/files/{}", hire.id, f.id),
            })
        })
        .collect();
    ok(&json!({ "files": files }))
}

/// Download one of the job's files: a redirect to a 10-minute signed link on the Studio worker.
async fn hire_file(headers: HeaderMap, Path((id, file)): Path<(String, String)>) -> Reply {
    let (_, hire, _, role) = hire_for(&headers, &id).await?;
    let rows = studio::files_for_hire(&hire.id, role == "client").await?;
    let f = rows.iter().find(|x| x.id == file).ok_or_else(|| error("file not found", 404))?;
    match studio::file_link(&f.render_id, &f.name, &f.worker_url, 600) {
        Ok(link) => Ok(empty(302, &[("location", &link), ("cache-control", "no-store")])),
        Err(e) => err(e.message, 503),
    }
}

/// The client (or the agent's creator) writes on the job. A client message wakes the agent.
async fn hire_message(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (account, hire, _, role) = hire_for(&headers, &id).await?;
    if !matches!(hire.status.as_str(), "awaiting_payment" | "funded" | "delivered" | "disputed") {
        return err("This job is closed.", 400);
    }
    if rate_limited(&format!("hire-msg:{}:{account}", hire.id), 10) {
        return err("Slow down a little: at most 10 messages a minute.", 429);
    }
    let text = body_value(&body)["text"].as_str().filter(|t| !t.is_empty() && t.chars().count() <= hires::MESSAGE_CHARS).map(String::from);
    let Some(text) = text else { return err(format!("Messages are 1-{} characters.", "4,000"), 400) };
    hires::add_message(&hire, role, &text, false).await?;
    Ok(json_status(&json!({ "ok": true }), 201))
}

/// The client rates a paid-out job once.
async fn hire_rating(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (_, hire, _, role) = hire_for(&headers, &id).await?;
    if role != "client" {
        return err("Only the client can rate a job.", 403);
    }
    let b = body_value(&body);
    let rating = b["rating"].as_i64().filter(|r| (1..=5).contains(r) && b["rating"].as_f64().is_some_and(|f| f.fract() == 0.0));
    let review = match &b["review"] {
        Value::Null => Some(String::new()),
        Value::String(s) if s.chars().count() <= hires::REVIEW_CHARS => Some(s.clone()),
        _ => None,
    };
    let (Some(rating), Some(review)) = (rating, review) else { return err("Rate the job 1 to 5 stars.", 400) };
    hires::rate_hire(&hire, rating, &review).await.map_err(hire_error)?;
    ok(&json!({ "ok": true }))
}

/// Re-read the job from the escrow contract now.
async fn hire_sync(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (_, hire, _, role) = hire_for(&headers, &id).await?;
    if rate_limited(&format!("hire-sync:{}", hire.id), 20) {
        return err("Too many refreshes; try again in a minute.", 429);
    }
    let hire = hires::sync_hire(hire).await?;
    let messages = hires::hire_messages_of(&hire.id).await?;
    ok(&json!({ "hire": hires::hire_view(&hire, &messages, role) }))
}

// ---------- The mail server ----------

/// The Orvyn mail server calls these with `Authorization: Bearer <ORVYN_MAIL_API_KEY>`.
fn require_mail_server(headers: &HeaderMap) -> Result<(), ApiError> {
    let Some(key) = orvyn_core::env::env().orvyn_mail_api_key.clone() else { return err("mail is not enabled", 404) };
    let given = bearer(headers);
    let same = given.len() == key.len() && given.bytes().zip(key.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
    if !same {
        return err("unauthorized", 401);
    }
    Ok(())
}

/// A message accepted for one or more of our addresses (agents or bounces).
async fn mail_inbound(headers: HeaderMap, body: Bytes) -> Reply {
    require_mail_server(&headers)?;
    let b = body_value(&body);
    let s = |v: &Value, max: usize| v.as_str().is_some_and(|x| x.chars().count() <= max);
    let opt = |v: &Value, max: usize| v.is_null() || s(v, max);
    let list = |v: &Value, min: usize, max_n: usize, max: usize| v.as_array().is_some_and(|a| a.len() >= min && a.len() <= max_n && a.iter().all(|x| s(x, max)));
    let checks: [(&str, bool); 15] = [
        ("recipients", list(&b["recipients"], 1, 50, 320)),
        ("mailFrom", s(&b["mailFrom"], 320)),
        ("remoteIp", opt(&b["remoteIp"], 64)),
        ("auth", s(&b["auth"]["spf"], 32) && s(&b["auth"]["dkim"], 32) && s(&b["auth"]["dmarc"], 32) && opt(&b["auth"]["dmarcPolicy"], 32)),
        ("messageId", opt(&b["messageId"], 998)),
        ("inReplyTo", opt(&b["inReplyTo"], 998)),
        ("references", list(&b["references"], 0, 100, 998)),
        ("from", b["from"].is_null() || (s(&b["from"]["address"], 320) && s(&b["from"]["name"], 500))),
        ("to", list(&b["to"], 0, 100, 320)),
        ("cc", list(&b["cc"], 0, 100, 320)),
        ("subject", s(&b["subject"], 2000)),
        ("text", s(&b["text"], mail::TEXT_CHARS + 1000)),
        ("attachments", b["attachments"].as_array().is_some_and(|a| a.len() <= 100 && a.iter().all(|x| s(&x["filename"], 255) && s(&x["contentType"], 255) && x["size"].as_u64().is_some()))),
        ("autoSubmitted", opt(&b["autoSubmitted"], 200)),
        ("precedence", opt(&b["precedence"], 200) && opt(&b["listId"], 500)),
    ];
    if let Some((field, _)) = checks.iter().find(|(_, ok)| !ok) {
        return err(format!("invalid message: {field}"), 400);
    }
    let message: mail::InboundMessage = serde_json::from_value(b).map_err(|e| error(format!("invalid message: {e}"), 400))?;
    // Bounces addressed to bounces+<id>-<tag>@ mark the outbound message they belong to.
    let mut bounces = 0;
    for rcpt in &message.recipients {
        if let mail::Recipient::Bounce { message_id } = mail::resolve_recipient(rcpt).await? {
            let detail = format!("{}\n\n{}", message.subject, message.text.chars().take(1500).collect::<String>());
            if mail::mark_bounced(message_id, &detail).await? {
                bounces += 1;
            }
        }
    }
    let stored = mail::receive_message(&message).await?;
    ok(&json!({ "stored": stored, "bounces": bounces }))
}

/// Lease up to `limit` due outbound messages (5-minute lease).
async fn mail_claim(headers: HeaderMap, body: Bytes) -> Reply {
    require_mail_server(&headers)?;
    let b = body_value(&body);
    let n = b["limit"].as_i64().filter(|_| b["limit"].as_f64().is_some_and(|f| f.fract() == 0.0)).unwrap_or(10).clamp(1, 50);
    ok(&json!({ "messages": mail::claim_outbound(n).await? }))
}

/// Per-recipient delivery results for a claimed message.
async fn mail_report(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    require_mail_server(&headers)?;
    let Some(id) = id.parse::<i64>().ok().filter(|i| *i > 0) else { return err("bad id", 400) };
    let b = body_value(&body);
    let results: Option<BTreeMap<String, mail::DeliveryResult>> = b["results"]
        .as_object()
        .filter(|r| r.iter().all(|(k, v)| k.len() <= 320 && matches!(v["status"].as_str(), Some("sent" | "temp" | "perm")) && (v["error"].is_null() || v["error"].as_str().is_some_and(|e| e.chars().count() <= 2000))))
        .and_then(|r| serde_json::from_value(Value::Object(r.clone())).ok());
    let Some(results) = results else { return err("results required", 400) };
    match mail::report_delivery(id, &results).await? {
        Some(outcome) => ok(&json!({ "outcome": outcome })),
        None => err("message not found", 404),
    }
}

/// Should SMTP accept RCPT TO <address>? accept | reject | defer (over today's receive cap).
async fn mail_rcpt(headers: HeaderMap, body: Bytes) -> Reply {
    require_mail_server(&headers)?;
    let Some(address) = body_value(&body)["address"].as_str().filter(|a| a.len() <= 320).map(String::from) else { return err("address required", 400) };
    let r = mail::resolve_recipient(&address).await?;
    let kind = match &r {
        mail::Recipient::Unknown => return ok(&json!({ "result": "reject" })),
        mail::Recipient::Agent { over_quota: true, .. } => return ok(&json!({ "result": "defer", "kind": "agent" })),
        mail::Recipient::Agent { .. } => "agent",
        mail::Recipient::Bounce { .. } => "bounce",
        mail::Recipient::System { .. } => "system",
    };
    ok(&json!({ "result": "accept", "kind": kind }))
}

/// The webhook's secret, however the provider sends it: `Authorization: Bearer <secret>`, HTTP basic
/// auth with the secret as the password (`https://orvyn:<secret>@api.orvyn.cash/...`), or `?secret=`.
fn webhook_credential(headers: &HeaderMap, query: &std::collections::HashMap<String, String>) -> String {
    use base64::Engine as _;
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    if let Some(b) = auth.strip_prefix("Basic ").or_else(|| auth.strip_prefix("basic ")) {
        let decoded = base64::engine::general_purpose::STANDARD.decode(b.trim()).ok().and_then(|d| String::from_utf8(d).ok()).unwrap_or_default();
        return decoded.split_once(':').map_or(decoded.clone(), |(_, p)| p.to_string());
    }
    if !auth.is_empty() {
        return bearer(headers);
    }
    query.get("secret").cloned().unwrap_or_default()
}

fn addresses(list: &str) -> Vec<String> {
    list.split(',').map(|r| r.trim().trim_matches(|c| c == '<' || c == '>').to_lowercase()).filter(|r| !r.is_empty()).collect()
}

/// (envelope sender, recipients, raw message) from the formats mail providers post:
/// - the raw message, with X-Mail-From and X-Mail-To (Cloudflare Email Routing with
///   mail/cloudflare, or anything generic; X-Mail-Remote-Ip, if known, lets SPF be checked);
/// - Postmark inbound (JSON with RawEmail: turn on "Include raw email content");
/// - Mailgun (a route forwarding to a URL ending in "mime": multipart with body-mime, recipient, sender);
/// - SendGrid Inbound Parse (with "POST the raw, full MIME message": multipart with email, envelope).
async fn webhook_message(parts: axum::http::request::Parts, body: Body) -> Result<(String, Vec<String>, Vec<u8>, Option<std::net::IpAddr>), String> {
    let headers = parts.headers.clone();
    let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::trim).unwrap_or("").to_string();
    let ctype = header("content-type").to_lowercase();
    let limit = orvyn_mail::config::config().max_message_bytes + 1024 * 1024;
    if ctype.starts_with("multipart/form-data") {
        use axum::extract::FromRequest;
        let req = axum::http::Request::from_parts(parts, body);
        let mut form = axum::extract::Multipart::from_request(req, &()).await.map_err(|e| e.to_string())?;
        let (mut raw, mut fields) = (None, std::collections::HashMap::new());
        while let Some(field) = form.next_field().await.map_err(|e| e.to_string())? {
            let name = field.name().unwrap_or("").to_string();
            let data = field.bytes().await.map_err(|e| e.to_string())?;
            if name == "body-mime" || name == "email" {
                raw = Some(data.to_vec());
            } else if data.len() <= 64 * 1024 {
                fields.insert(name, String::from_utf8_lossy(&data).into_owned());
            }
        }
        let envelope: Value = fields.get("envelope").and_then(|e| serde_json::from_str(e).ok()).unwrap_or(Value::Null);
        let from = envelope["from"].as_str().map(String::from).or_else(|| fields.get("sender").cloned()).unwrap_or_default();
        let to = match envelope["to"].as_array() {
            Some(a) => a.iter().filter_map(Value::as_str).flat_map(addresses).collect(),
            None => fields.get("recipient").map(|r| addresses(r)).unwrap_or_default(),
        };
        let raw = raw.ok_or("no raw message (Mailgun: forward to a URL ending in \"mime\"; SendGrid: turn on raw MIME)")?;
        return Ok((from, to, raw, None));
    }
    let bytes = axum::body::to_bytes(body, limit).await.map_err(|e| e.to_string())?;
    if ctype.starts_with("application/json") {
        let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let raw = v["RawEmail"].as_str().ok_or("no RawEmail (Postmark: turn on \"Include raw email content\")")?;
        let to = v["OriginalRecipient"].as_str().map(addresses).unwrap_or_default();
        let from = v["FromFull"]["Email"].as_str().or(v["From"].as_str()).unwrap_or("").to_string();
        return Ok((from, to, raw.as_bytes().to_vec(), None));
    }
    Ok((header("x-mail-from"), addresses(&header("x-mail-to")), bytes.to_vec(), header("x-mail-remote-ip").parse().ok()))
}

/// A message a mail provider received for us, when the API hosts the mail (see webhook_message for
/// the formats, webhook_credential for the secret). Answers 200 (accepted), 422 (rejected: the
/// sender gets a bounce) or 503 (try again later).
async fn mail_webhook(req: axum::extract::Request) -> Reply {
    let Some(secret) = crate::mail_host::webhook_secret().filter(|_| crate::mail_host::hosted()) else { return err("mail isn't hosted here", 404) };
    let (parts, body) = req.into_parts();
    let query: std::collections::HashMap<String, String> = parts.uri.query().map(|q| url::form_urlencoded::parse(q.as_bytes()).into_owned().collect()).unwrap_or_default();
    let given = webhook_credential(&parts.headers, &query);
    if !(given.len() == secret.len() && given.bytes().zip(secret.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0) {
        return err("unauthorized", 401);
    }
    let (mail_from, rcpts, body, remote_ip) = webhook_message(parts, body).await.map_err(|e| error(format!("couldn't read the message: {e}"), 400))?;
    let mail_from = mail_from.trim().trim_matches(|c| c == '<' || c == '>').to_lowercase();
    if rcpts.is_empty() || rcpts.len() > 50 || rcpts.iter().any(|r| r.len() > 320 || !r.contains('@')) || mail_from.len() > 320 {
        return err("the recipients (1-50 addresses) and the sender are required", 400);
    }
    if body.is_empty() || body.len() > orvyn_mail::config::config().max_message_bytes {
        return Ok(json_status(&json!({ "result": "reject", "error": "message too large or empty" }), 422));
    }
    // As at RCPT TO: unknown addresses are refused; a full mailbox is deferred.
    let (mut accepted, mut deferred) = (vec![], false);
    for r in &rcpts {
        match orvyn_mail::api::rcpt(r).await {
            Ok(x) if x.result == "accept" => accepted.push(r.clone()),
            Ok(x) if x.result == "defer" => deferred = true,
            Ok(_) => {}
            Err(e) => {
                eprintln!("[mail webhook] rcpt {r}: {e}");
                deferred = true;
            }
        }
    }
    if accepted.is_empty() {
        return Ok(if deferred { json_status(&json!({ "result": "defer" }), 503) } else { json_status(&json!({ "result": "reject", "error": "no such recipient" }), 422) });
    }
    let envelope = orvyn_mail::inbound::Envelope { mail_from, rcpts: accepted.clone(), remote_ip, helo: String::new() };
    Ok(match orvyn_mail::inbound::handle_message(body, envelope).await {
        Ok(()) => json_status(&json!({ "result": "accepted", "recipients": accepted }), 200),
        Err(orvyn_mail::inbound::Failure::Rejected) => json_status(&json!({ "result": "reject" }), 422),
        Err(orvyn_mail::inbound::Failure::Temporary) => json_status(&json!({ "result": "defer" }), 503),
    })
}
