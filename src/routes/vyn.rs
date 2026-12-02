//! Vyn's API, for her desktop, mobile and chat-app clients: conversations and turns, memory,
//! reminders, notices, settings, Telegram, the companion agent, and the person's agents.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::db::{db, Agent};
use orvyn_core::error::Kind;
use orvyn_core::oauth::OAuthError;
use orvyn_core::vyn;
use serde_json::{json, Value};

use crate::check::is_hex_signature;
use crate::http::*;
use crate::routes::agents::async_stream;

pub fn routes() -> Router {
    Router::new()
        .route("/api/vyn/threads", get(threads_list).post(thread_create).options(pre))
        .route("/api/vyn/threads/{id}", get(thread_get).delete(thread_delete).options(pre))
        .route("/api/vyn/threads/{id}/turn", post(turn).options(pre))
        .route("/api/vyn/memories", get(memories).post(memory_add).delete(memory_forget).options(pre))
        .route("/api/vyn/notices", get(notices).options(pre))
        .route("/api/vyn/routines", get(routines).delete(routine_cancel).options(pre))
        .route("/api/vyn/settings", get(settings_get).put(settings_put).options(pre))
        .route("/api/vyn/telegram", post(telegram_link).delete(telegram_unlink).options(pre))
        .route("/api/vyn/telegram/webhook", post(telegram_webhook))
        .route("/api/vyn/binance", get(binance_get).post(binance_connect).delete(binance_disconnect).options(pre))
        .route("/api/vyn/companion", get(companion_get).post(companion_connect).delete(companion_disconnect).options(pre))
        .route("/api/vyn/account", get(account).options(pre))
        .route("/api/vyn/agents", get(agents).post(agent_create).options(pre))
        // Creating an agent from Vyn desktop: the signed-in calls the create flow needs.
        .route("/api/vyn/ai/models", post(ai_models).options(pre))
        .route("/api/vyn/inference/keys", post(inference_key).options(pre))
        .route("/api/vyn/inference/default", get(inference_default).options(pre))
        .route("/api/vyn/credits", get(credits).options(pre))
        .route("/api/vyn/agents/{id}", get(agent).options(pre))
        .route("/api/vyn/agents/{id}/chat", post(agent_chat).options(pre))
        .route("/api/vyn/agents/{id}/telegram", get(agent_telegram).post(agent_telegram_connect).patch(agent_telegram_mode).delete(agent_telegram_disconnect).options(pre))
        .route("/api/vyn/agents/{id}/telegram/link", post(agent_telegram_link).options(pre))
}

type Q = Query<HashMap<String, String>>;

async fn pre() -> Response {
    preflight(OAUTH_CORS)
}

fn vyn_json(v: &Value, status: u16) -> Response {
    with_headers(with_headers(json_status(v, status), OAUTH_CORS), &[("cache-control", "no-store")])
}

/// Errors as Vyn's clients get them: OAuth problems with their code, others with their message.
enum VynErr {
    OAuth(OAuthError),
    Core(orvyn_core::Error),
}

impl From<OAuthError> for VynErr {
    fn from(e: OAuthError) -> Self {
        VynErr::OAuth(e)
    }
}
impl From<orvyn_core::Error> for VynErr {
    fn from(e: orvyn_core::Error) -> Self {
        VynErr::Core(e)
    }
}
impl From<sqlx::Error> for VynErr {
    fn from(e: sqlx::Error) -> Self {
        VynErr::Core(e.into())
    }
}

fn vyn_error(e: VynErr) -> Response {
    match e {
        VynErr::OAuth(e) => vyn_json(&json!({ "error": e.message, "code": e.code }), e.status),
        VynErr::Core(e) if e.kind == Kind::Internal => {
            eprintln!("[vyn] {}", e.message);
            vyn_json(&json!({ "error": "something went wrong" }), 500)
        }
        VynErr::Core(e) => vyn_json(&json!({ "error": e.message }), e.status()),
    }
}

fn bad(m: &str) -> VynErr {
    VynErr::Core(orvyn_core::Error::invalid(m))
}

/// Who a Vyn request is for: an Orvyn OAuth access token with the `vyn` scope, signed in as the
/// person, or an Orvyn session (web cookie, mobile Bearer).
async fn vyn_account(headers: &HeaderMap) -> Result<String, VynErr> {
    let token = bearer(headers);
    if token.split('.').count() == 3 && token.starts_with("eyJ") {
        let (subject, _) = orvyn_core::oauth::authenticate_access(&token, "vyn").await?;
        return subject.strip_prefix("user:").map(String::from).ok_or_else(|| VynErr::OAuth(OAuthError { code: "access_denied", message: "Vyn signs in as the person, not an agent".into(), status: 403 }));
    }
    current_account(headers).ok_or_else(|| VynErr::OAuth(OAuthError { code: "invalid_token", message: "sign in to Orvyn first".into(), status: 401 }))
}

/// Run `f` for the request's account and answer with its value (or the error).
async fn with_vyn<F, Fut>(headers: &HeaderMap, f: F) -> Reply
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<Value, VynErr>>,
{
    let account = match vyn_account(headers).await {
        Ok(a) => a,
        Err(e) => return Ok(vyn_error(e)),
    };
    Ok(match f(account).await {
        Ok(v) => vyn_json(&v, 200),
        Err(e) => vyn_error(e),
    })
}

fn iso(t: &chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ---------- Conversations ----------

async fn threads_list(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move { Ok(json!({ "threads": vyn::list_threads(&a).await? })) }).await
}

async fn thread_create(headers: HeaderMap, body: Bytes) -> Reply {
    let title = body_value(&body)["title"].as_str().map(String::from);
    with_vyn(&headers, |a| async move { Ok(json!({ "thread": vyn::create_thread(&a, title.as_deref()).await? })) }).await
}

async fn thread_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    with_vyn(&headers, |a| async move { Ok(json!({ "messages": vyn::thread_messages(&a, &id).await? })) }).await
}

async fn thread_delete(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    with_vyn(&headers, |a| async move {
        vyn::delete_thread(&a, &id).await?;
        Ok(json!({ "ok": true }))
    })
    .await
}

fn parse_turn(body: &[u8]) -> Result<vyn::TurnInput, VynErr> {
    let b = body_value(body);
    let names = vyn::device_tool_names();
    let ok_ = b.is_object()
        && (b["text"].is_null() || b["text"].as_str().is_some_and(|t| t.chars().count() <= 8000))
        && (b["toolResults"].is_null() || b["toolResults"].as_array().is_some_and(|r| r.len() <= 10 && r.iter().all(|x| x["toolCallId"].as_str().is_some_and(|i| i.len() <= 100) && x["toolName"].as_str().is_some_and(|n| names.contains(&n)))))
        && b["tools"].as_array().is_some_and(|t| t.len() <= 20 && t.iter().all(|x| x.as_str().is_some_and(|n| names.contains(&n))))
        && b["device"].as_str().is_some_and(|d| d.chars().count() <= 20);
    if !ok_ {
        return Err(bad("bad request"));
    }
    serde_json::from_value(b).map_err(|_| bad("bad request"))
}

/// One step of a Vyn turn. With ?stream=1 the reply streams as server-sent events: { type: "text" }
/// pieces, then { type: "turn", turn }, or { type: "error" }.
async fn turn(headers: HeaderMap, Path(id): Path<String>, Query(q): Q, body: Bytes) -> Reply {
    let account = match vyn_account(&headers).await {
        Ok(a) => a,
        Err(e) => return Ok(vyn_error(e)),
    };
    if rate_limited(&format!("vyn-turn:{account}"), 60) {
        return Ok(vyn_error(VynErr::Core(orvyn_core::Error::rate_limited("slow down: too many steps this minute"))));
    }
    let input = match parse_turn(&body) {
        Ok(i) => i,
        Err(e) => return Ok(vyn_error(e)),
    };
    if q.get("stream").map(String::as_str) != Some("1") {
        return Ok(match vyn::run_turn(&account, &id, input, None).await {
            Ok(t) => vyn_json(&serde_json::to_value(t).unwrap(), 200),
            Err(e) => vyn_error(e.into()),
        });
    }
    let stream = async_stream(move |push| async move {
        let push = Arc::new(push);
        let p2 = push.clone();
        let on_text = move |t: &str| p2(format!("data: {}\n\n", json!({ "type": "text", "text": t })));
        let event = match vyn::run_turn(&account, &id, input, Some(&on_text)).await {
            Ok(t) => json!({ "type": "turn", "turn": t }),
            Err(e) => {
                let internal = e.kind == Kind::Internal;
                if internal {
                    eprintln!("[vyn] {}", e.message);
                }
                json!({ "type": "error", "message": if internal { "something went wrong".to_string() } else { e.message.clone() }, "status": e.status() })
            }
        };
        push(format!("data: {event}\n\n"));
    });
    let r = Response::new(Body::from_stream(stream));
    Ok(with_headers(with_headers(r, OAUTH_CORS), &[("content-type", "text/event-stream"), ("cache-control", "no-cache, no-transform")]))
}

// ---------- Memory, reminders, notices ----------

fn memory_view(m: &orvyn_core::db::VynMemory) -> Value {
    json!({ "id": m.id, "text": m.text, "kind": m.kind, "createdAt": iso(&m.created_at) })
}

async fn memories(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move { Ok(json!({ "memories": vyn::list_memories(&a, 500).await?.iter().map(memory_view).collect::<Vec<_>>() })) }).await
}

async fn memory_add(headers: HeaderMap, body: Bytes) -> Reply {
    let b = body_value(&body);
    with_vyn(&headers, |a| async move {
        let text = b["text"].as_str().map(str::trim).filter(|t| (2..=400).contains(&t.chars().count())).ok_or_else(|| bad("bad request"))?;
        let kind = match &b["kind"] {
            Value::Null => "fact",
            Value::String(k) if vyn::memory::KINDS.contains(&k.as_str()) => k.as_str(),
            _ => return Err(bad("bad request")),
        };
        let m = vyn::add_memory(&a, text, kind).await.map_err(|e| bad(&e.message))?;
        Ok(json!({ "memory": memory_view(&m) }))
    })
    .await
}

/// DELETE ?id=<n> forgets one memory; DELETE ?all=1 forgets everything.
async fn memory_forget(headers: HeaderMap, Query(q): Q) -> Reply {
    with_vyn(&headers, |a| async move {
        if q.get("all").map(String::as_str) == Some("1") {
            let all = vyn::list_memories(&a, 1000).await?;
            for m in &all {
                vyn::forget_memory(&a, m.id as i64).await?;
            }
            return Ok(json!({ "forgotten": all.len() }));
        }
        let id = q.get("id").and_then(|i| i.parse::<i64>().ok()).ok_or_else(|| bad("id is required"))?;
        if !vyn::forget_memory(&a, id).await? {
            return Err(VynErr::Core(orvyn_core::Error::not_found("no such memory")));
        }
        Ok(json!({ "forgotten": 1 }))
    })
    .await
}

async fn notices(headers: HeaderMap, Query(q): Q) -> Reply {
    let after = q.get("after").and_then(|a| a.parse::<f64>().ok()).filter(|a| a.is_finite()).unwrap_or(0.0) as i64;
    with_vyn(&headers, |a| async move {
        let list = vyn::notices(&a, after).await?;
        Ok(json!({ "notices": list.iter().map(|n| json!({ "id": n.id, "accountId": n.account_id, "threadId": n.thread_id, "title": n.title, "text": n.text, "createdAt": iso(&n.created_at) })).collect::<Vec<_>>() }))
    })
    .await
}

async fn routines(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move {
        let list = vyn::list_routines(&a).await?;
        Ok(json!({ "routines": list.iter().map(|r| json!({ "id": r.id, "title": r.title, "instruction": r.instruction, "schedule": r.schedule, "kind": r.kind, "nextRunAt": r.next_run_at.as_ref().map(iso) })).collect::<Vec<_>>() }))
    })
    .await
}

async fn routine_cancel(headers: HeaderMap, Query(q): Q) -> Reply {
    with_vyn(&headers, |a| async move {
        if !vyn::cancel_routine(&a, q.get("id").map(String::as_str).unwrap_or("")).await? {
            return Err(VynErr::Core(orvyn_core::Error::not_found("no such reminder")));
        }
        Ok(json!({ "cancelled": true }))
    })
    .await
}

// ---------- Settings and Telegram ----------

async fn settings_get(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move {
        Ok(json!({
            "settings": vyn::get_settings(&a).await?,
            "providers": orvyn_core::ai::providers::provider_catalog(),
            "telegram": { "available": vyn::telegram::telegram_enabled(), "chats": vyn::telegram::channels_for(&a).await? },
        }))
    })
    .await
}

async fn settings_put(headers: HeaderMap, body: Bytes) -> Reply {
    let b = body_value(&body);
    with_vyn(&headers, |a| async move {
        let p = &b["persona"];
        let ok_ = b["aiProvider"].as_str().is_some_and(|s| s.len() <= 40)
            && b["aiModel"].as_str().is_some_and(|s| (1..=200).contains(&s.len()))
            && (b["apiKey"].is_null() || b["apiKey"].as_str().is_some_and(|k| (8..=500).contains(&k.trim().len())))
            && (p.is_null() || (p.is_object() && (p["callMe"].is_null() || p["callMe"].as_str().is_some_and(|s| s.trim().chars().count() <= 40)) && (p["tone"].is_null() || matches!(p["tone"].as_str(), Some("warm" | "playful" | "calm" | "direct"))) && (p["about"].is_null() || p["about"].as_str().is_some_and(|s| s.trim().chars().count() <= 600))))
            && (b["timezone"].is_null() || b["timezone"].as_str().is_some_and(|s| s.len() <= 64))
            && (b["checkInTime"].is_null() || b["checkInTime"].as_str().is_some_and(vyn::time::is_hhmm));
        if !ok_ {
            return Err(bad("bad request"));
        }
        let mut v = b.clone();
        if let Some(k) = v["apiKey"].as_str() {
            v["apiKey"] = json!(k.trim());
        }
        for k in ["callMe", "about"] {
            if let Some(s) = v["persona"][k].as_str() {
                v["persona"][k] = json!(s.trim());
            }
        }
        let input: vyn::SettingsInput = serde_json::from_value(v).map_err(|_| bad("bad request"))?;
        Ok(json!({ "settings": vyn::save_settings(&a, &input).await? }))
    })
    .await
}

/// A one-time link that connects a Telegram chat to the person's Vyn (valid 15 minutes).
async fn telegram_link(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move { Ok(vyn::telegram::create_link_code(&a).await?) }).await
}

async fn telegram_unlink(headers: HeaderMap, Query(q): Q) -> Reply {
    let id = q.get("id").and_then(|i| i.parse::<i64>().ok()).unwrap_or(-1);
    with_vyn(&headers, |a| async move {
        if !vyn::telegram::unlink(&a, id).await? {
            return Err(VynErr::Core(orvyn_core::Error::not_found("no such chat")));
        }
        Ok(json!({ "unlinked": true }))
    })
    .await
}

/// Telegram's webhook: checked with the secret token, answered at once, handled after.
async fn telegram_webhook(headers: HeaderMap, body: Bytes) -> Reply {
    let text = |s: &'static str, status: u16| {
        let mut r = Response::new(Body::from(s));
        *r.status_mut() = axum::http::StatusCode::from_u16(status).unwrap();
        r
    };
    if !vyn::telegram::telegram_enabled() {
        return Ok(text("not configured", 404));
    }
    if !vyn::telegram::webhook_authorized(header_str(&headers, "x-telegram-bot-api-secret-token")) {
        return Ok(text("forbidden", 403));
    }
    let update = body_value(&body);
    if update.is_object() {
        tokio::spawn(async move { vyn::telegram::handle_update(&update).await });
    }
    Ok(text("ok", 200))
}

// ---------- The companion and the person's agents ----------

/// Is the person's Vyn on Orvyn as their agent? With ?wallet=&name=, also the message to sign.
async fn companion_get(headers: HeaderMap, Query(q): Q) -> Reply {
    with_vyn(&headers, |a| async move {
        let mut v = vyn::companion_view(vyn::companion_of(&a).await?.as_ref());
        let wallet = q.get("wallet").filter(|w| orvyn_core::evm::is_address(w));
        if let Some(wallet) = wallet {
            let name: String = q.get("name").filter(|n| !n.is_empty()).map(String::as_str).unwrap_or("Vyn").trim().chars().take(32).collect();
            let issued = iso(&chrono::Utc::now());
            let message = orvyn_core::external_agents::registration_message(wallet, &a, &name, &issued)?;
            v["challenge"] = json!({ "issuedAt": issued, "name": name, "message": message });
        }
        Ok(v)
    })
    .await
}

/// Vyn desktop connects Vyn as the person's self-hosted agent (her own wallet signs).
async fn companion_connect(headers: HeaderMap, body: Bytes) -> Reply {
    let account = match vyn_account(&headers).await {
        Ok(a) => a,
        Err(e) => return Ok(vyn_error(e)),
    };
    if rate_limited(&format!("vyn-companion:{account}"), 5) {
        return Ok(vyn_json(&json!({ "error": "too many tries, wait a minute" }), 429));
    }
    let b = body_value(&body);
    let name = match &b["name"] {
        Value::Null => Some("Vyn".to_string()),
        Value::String(n) if (1..=32).contains(&n.chars().count()) => Some(n.clone()),
        _ => None,
    };
    let ok_ = b["wallet"].as_str().is_some_and(|w| w.len() <= 42)
        && name.is_some()
        && (b["handle"].is_null() || b["handle"].as_str().is_some_and(|h| h.chars().count() <= 40))
        && b["issuedAt"].as_str().is_some_and(|i| i.len() <= 40)
        && b["signature"].as_str().is_some_and(is_hex_signature);
    if !ok_ {
        return Ok(vyn_json(&json!({ "error": "wallet, issuedAt and signature are required" }), 400));
    }
    let input = orvyn_core::external_agents::RegisterInput {
        wallet: b["wallet"].as_str().unwrap().into(),
        name: name.unwrap(),
        symbol: Some("VYN".into()),
        description: None,
        handle: b["handle"].as_str().map(String::from),
        issued_at: b["issuedAt"].as_str().unwrap().into(),
        signature: b["signature"].as_str().unwrap().into(),
    };
    Ok(match vyn::connect_companion(&account, &input).await {
        Ok(r) => vyn_json(&r, 201),
        Err(e) => vyn_error(e.into()),
    })
}

async fn companion_disconnect(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move { Ok(vyn::disconnect_companion(&a).await?) }).await
}

/// The person's Orvyn agents, for Vyn desktop's sidebar.
/// The person's profile for Vyn desktop: who they are, balances, credits, Social and their agents.
async fn account(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move {
        let subject = format!("user:{a}");
        let (user, balances, credits, social, rows) = tokio::join!(
            orvyn_core::accounts::get_user(&a),
            orvyn_core::money::balances(&a),
            orvyn_core::credits::summary(&a),
            orvyn_core::social::status(&subject),
            sqlx::query_as::<_, Agent>("select * from agents where lower(owner_account_id) = $1").bind(a.to_lowercase()).fetch_all(db()),
        );
        let mut me = serde_json::to_value(orvyn_core::accounts::user_view(user?.as_ref(), &a)).unwrap_or(Value::Null);
        me["balances"] = balances;
        let rows: Vec<Agent> = rows.map_err(orvyn_core::Error::from)?.into_iter().filter(|x| !x.companion).collect();
        let live = rows.iter().filter(|x| orvyn_core::public::public_status(x) == "live").count();
        Ok(json!({
            "me": me,
            "credits": credits.ok().map(|c| serde_json::to_value(c).unwrap_or(Value::Null)).and_then(|c| c.get("usd").cloned()),
            "social": social.ok(),
            "agents": { "total": rows.len(), "live": live },
        }))
    })
    .await
}

async fn agents(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move {
        let rows: Vec<Agent> = sqlx::query_as("select * from agents where lower(owner_account_id) = $1").bind(a.to_lowercase()).fetch_all(db()).await?;
        let list: Vec<Value> = rows
            .iter()
            .filter(|x| !x.companion)
            .map(|x| json!({ "id": x.id, "name": x.name, "handle": x.handle, "symbol": x.symbol, "icon": x.icon, "status": orvyn_core::public::public_status(x), "tier": x.tier, "autopilot": x.autopilot_enabled, "selfHosted": x.hosting_status == "external" }))
            .collect();
        Ok(json!({ "agents": list }))
    })
    .await
}

async fn own_agent(account: &str, id: &str) -> Result<Agent, VynErr> {
    let agent: Option<Agent> = sqlx::query_as("select * from agents where id = $1").bind(id).fetch_optional(db()).await?;
    agent.filter(|x| x.owner_account_id.to_lowercase() == account.to_lowercase()).ok_or_else(|| VynErr::Core(orvyn_core::Error::not_found("agent not found")))
}

/// One of the person's agents: its chat with them and what it has been doing.
async fn agent(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    with_vyn(&headers, |a| async move {
        let agent = own_agent(&a, &id).await?;
        let history = orvyn_stack::sessions::chat::chat_history(&agent.id, &a).await?;
        let activity = orvyn_core::public::public_activity(&agent.id, 40).await?;
        Ok(json!({
            "agent": { "id": agent.id, "name": agent.name, "handle": agent.handle, "status": orvyn_core::public::public_status(&agent), "tier": agent.tier },
            "messages": history.iter().map(|m| json!({ "role": m.role, "text": m.content })).collect::<Vec<_>>(),
            "activity": activity,
        }))
    })
    .await
}

/// The person talks to one of their own agents from Vyn desktop; the reply streams as SSE.
async fn agent_chat(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = match vyn_account(&headers).await {
        Ok(a) => a,
        Err(e) => return Ok(vyn_error(e)),
    };
    let agent = match own_agent(&account, &id).await {
        Ok(a) => a,
        Err(e) => return Ok(vyn_error(e)),
    };
    if !orvyn_core::hosting::agent_is_serving(&agent) {
        return Ok(vyn_json(&json!({ "error": orvyn_core::hosting::not_serving_message(&agent) }), 402));
    }
    let message = body_value(&body)["message"].as_str().map(str::trim).unwrap_or("").to_string();
    if message.is_empty() || message.chars().count() > 4000 {
        return Ok(vyn_json(&json!({ "error": "message must be 1-4000 characters" }), 400));
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let agent = Arc::new(agent);
    let stream = async_stream(move |push| async move {
        let run = tokio::spawn(async move { orvyn_stack::sessions::chat::stream_chat(agent, &account, &message, tx).await });
        while let Some(ev) = rx.recv().await {
            push(format!("data: {}\n\n", serde_json::to_string(&ev).unwrap()));
        }
        if let Ok(Err(e)) = run.await {
            push(format!("data: {}\n\n", json!({ "type": "error", "message": e.message })));
        }
    });
    let r = Response::new(Body::from_stream(stream));
    Ok(with_headers(with_headers(r, OAUTH_CORS), &[("content-type", "text/event-stream"), ("cache-control", "no-cache, no-transform")]))
}

// ---------- Binance (the person's Agentic sub-account, for Vyn) ----------

async fn binance_get(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move { Ok(orvyn_core::binance::connection_view(orvyn_core::binance::connection(&a, None).await?.as_ref())) }).await
}

/// Start connecting: returns Binance's consent page to open in the browser.
async fn binance_connect(headers: HeaderMap, body: Bytes) -> Reply {
    let return_to = body_value(&body)["returnTo"].as_str().map(String::from);
    with_vyn(&headers, |a| async move { Ok(json!({ "url": orvyn_core::binance::start_connect(&a, None, return_to.as_deref()).await? })) }).await
}

async fn binance_disconnect(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move { Ok(json!({ "disconnected": orvyn_core::binance::disconnect(&a, None).await? })) }).await
}

// ---------- Creating an agent (Vyn desktop) ----------

async fn agent_create(headers: HeaderMap, body: Bytes) -> Reply {
    match vyn_account(&headers).await {
        Ok(a) => with_headers_reply(crate::routes::agents::create_as(a, body).await),
        Err(e) => Ok(vyn_error(e)),
    }
}

async fn ai_models(headers: HeaderMap, body: Bytes) -> Reply {
    match vyn_account(&headers).await {
        Ok(a) => with_headers_reply(crate::routes::platform::ai_models_as(a, body).await),
        Err(e) => Ok(vyn_error(e)),
    }
}

/// An Orvyn AI key for a new agent, paid from the person's Orvyn credits.
async fn inference_key(headers: HeaderMap, body: Bytes) -> Reply {
    let name = body_value(&body)["name"].as_str().unwrap_or("").to_string();
    with_vyn(&headers, |a| async move {
        let (key, secret) = orvyn_core::credits::create_key(&a, &name).await?;
        Ok(json!({ "key": orvyn_core::credits::key_view(&key), "secret": secret }))
    })
    .await
}

async fn inference_default(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move { Ok(json!({ "model": orvyn_core::inference::default_model(&a).await? })) }).await
}

async fn credits(headers: HeaderMap) -> Reply {
    with_vyn(&headers, |a| async move { Ok(json!({ "usd": orvyn_core::credits::usd(orvyn_core::credits::balance(&a).await?) })) }).await
}

/// Vyn's routes answer with CORS headers like the rest of the Vyn API.
fn with_headers_reply(r: Reply) -> Reply {
    r.map(|res| with_headers(res, OAUTH_CORS))
}

// ---------- An agent's Telegram bot (Vyn desktop; the app uses /api/agents/{id}/telegram) ----------

async fn agent_telegram(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    with_vyn(&headers, |a| async move {
        let agent = own_agent(&a, &id).await?;
        Ok(orvyn_core::agent_telegram::view(orvyn_core::agent_telegram::bot_of(&agent.id).await?.as_ref()))
    })
    .await
}

async fn agent_telegram_connect(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let b = body_value(&body);
    with_vyn(&headers, |a| async move {
        let agent = own_agent(&a, &id).await?;
        if rate_limited(&format!("telegram-connect:{}", agent.id), 6) {
            return Err(VynErr::Core(orvyn_core::Error::rate_limited("Too many tries. Wait a minute.")));
        }
        Ok(orvyn_core::agent_telegram::connect(&agent, b["token"].as_str().unwrap_or(""), b["mode"].as_str().unwrap_or("owner")).await?)
    })
    .await
}

async fn agent_telegram_mode(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let b = body_value(&body);
    with_vyn(&headers, |a| async move {
        let agent = own_agent(&a, &id).await?;
        Ok(orvyn_core::agent_telegram::set_mode(&agent, b["mode"].as_str().unwrap_or("")).await?)
    })
    .await
}

async fn agent_telegram_disconnect(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    with_vyn(&headers, |a| async move {
        let agent = own_agent(&a, &id).await?;
        Ok(json!({ "ok": orvyn_core::agent_telegram::disconnect(&agent).await? }))
    })
    .await
}

async fn agent_telegram_link(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    with_vyn(&headers, |a| async move {
        let agent = own_agent(&a, &id).await?;
        Ok(orvyn_core::agent_telegram::owner_link(&agent).await?)
    })
    .await
}
