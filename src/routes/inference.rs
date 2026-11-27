//! Orvyn inference: credits (balance, top-ups, history), Orvyn API keys, chat in the app, and the
//! OpenAI-compatible gateway (/v1/chat/completions, /v1/models on api.orvyn.cash).
//!
//! Everything that spends needs a signed-in account (the session, or an `orv_sk_` key for the
//! gateway) with credit. The upstream model host and its key stay on this server.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use orvyn_core::{credits, inference};
use serde_json::{json, Value};

use crate::http::*;
use crate::routes::agents::async_stream;

pub fn routes() -> Router {
    Router::new()
        .route("/api/inference/models", get(models))
        .route("/api/credits", get(credits_get))
        .route("/api/credits/deposits", post(deposit))
        .route("/api/credits/deposit-call", post(deposit_call))
        .route("/api/inference/keys", get(keys_list).post(key_create))
        .route("/api/inference/keys/{id}", delete(key_revoke))
        .route("/api/chat/threads", get(threads))
        .route("/api/chat/threads/{id}", get(thread_get).delete(thread_delete))
        .route("/api/chat/turn", post(turn))
        .route("/api/v1/models", get(v1_models).options(pre))
        .route("/api/v1/chat/completions", post(v1_completions).options(pre))
}

const SIGN_IN: &str = "Sign in to Orvyn first.";

fn stream_response(stream: impl futures_util::Stream<Item = Result<Bytes, std::convert::Infallible>> + Send + 'static, cors: bool) -> Response {
    let r = Response::new(Body::from_stream(stream));
    let r = with_headers(r, &[("content-type", "text/event-stream"), ("cache-control", "no-cache, no-transform"), ("x-accel-buffering", "no")]);
    if cors { with_headers(r, OAUTH_CORS) } else { r }
}

// ---------- Models and credits ----------

async fn models() -> Reply {
    Ok(with_headers(json(&inference::models_view().await?), &[("cache-control", "public, max-age=300")]))
}

async fn credits_get(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, SIGN_IN)?;
    ok(&credits::summary(&account).await?)
}

async fn deposit(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, SIGN_IN)?;
    if rate_limited(&format!("credit-deposit:{account}"), 20) {
        return err("Too many tries. Wait a minute.", 429);
    }
    let b = body_value(&body);
    let hash = b["txHash"].as_str().unwrap_or("").trim().to_string();
    let entry = credits::record_deposit(&account, &hash).await?;
    let balance = credits::balance(&account).await?;
    ok(&json!({ "entry": credits::entry_view(&entry), "usd": credits::usd(balance) }))
}

async fn deposit_call(headers: HeaderMap, body: Bytes) -> Reply {
    require_account(&headers, SIGN_IN)?;
    let b = body_value(&body);
    let call = credits::deposit_call(b["token"].as_str().unwrap_or(""), b["amount"].as_f64().unwrap_or(0.0))?;
    ok(&json!({ "call": call }))
}

// ---------- API keys ----------

async fn keys_list(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, SIGN_IN)?;
    let keys = credits::list_keys(&account).await?;
    ok(&json!({ "keys": keys.iter().map(credits::key_view).collect::<Vec<_>>(), "baseUrl": format!("{}/v1", api_url()) }))
}

async fn key_create(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, SIGN_IN)?;
    let b = body_value(&body);
    let (key, secret) = credits::create_key(&account, b["name"].as_str().unwrap_or("")).await?;
    ok(&json!({ "key": credits::key_view(&key), "secret": secret }))
}

async fn key_revoke(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = require_account(&headers, SIGN_IN)?;
    credits::revoke_key(&account, &id).await?;
    ok(&json!({ "ok": true }))
}

// ---------- Chat ----------

async fn threads(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, SIGN_IN)?;
    let list = inference::list_threads(&account).await?;
    ok(&json!({ "threads": list.iter().map(inference::thread_view).collect::<Vec<_>>() }))
}

async fn thread_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = require_account(&headers, SIGN_IN)?;
    let (th, msgs) = inference::thread(&account, &id).await?;
    ok(&json!({ "thread": inference::thread_view(&th), "messages": msgs.iter().map(inference::message_view).collect::<Vec<_>>() }))
}

async fn thread_delete(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = require_account(&headers, SIGN_IN)?;
    inference::delete_thread(&account, &id).await?;
    ok(&json!({ "ok": true }))
}

/// POST /api/chat/turn { threadId?, text, model }: streams `{type:"text"}` events, then
/// `{type:"done", thread, message, userMessage, usd}` or `{type:"error", message, status}`.
async fn turn(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, SIGN_IN)?;
    if rate_limited(&format!("chat-turn:{account}"), 30) {
        return err("Slow down: too many messages this minute.", 429);
    }
    let b = body_value(&body);
    let thread_id = b["threadId"].as_str().map(String::from);
    let text = b["text"].as_str().unwrap_or("").to_string();
    let model = b["model"].as_str().map(String::from);
    let stream = async_stream(move |push| async move {
        let push = Arc::new(push);
        let p2 = push.clone();
        let on_text = move |t: &str| p2(format!("data: {}\n\n", json!({ "type": "text", "text": t })));
        let event = match inference::chat_turn(&account, thread_id.as_deref(), &text, model.as_deref(), Some(&on_text)).await {
            Ok(mut v) => {
                v["type"] = json!("done");
                v
            }
            Err(e) => {
                let internal = e.kind == orvyn_core::Kind::Internal;
                if internal {
                    eprintln!("[chat] {}", e.message);
                }
                json!({ "type": "error", "message": if internal { "Something went wrong. Try again.".to_string() } else { e.message.clone() }, "status": e.status() })
            }
        };
        push(format!("data: {event}\n\n"));
    });
    Ok(stream_response(stream, false))
}

// ---------- OpenAI-compatible gateway ----------

async fn pre() -> Response {
    preflight(OAUTH_CORS)
}

/// Errors in OpenAI's shape, so SDKs read them.
fn openai_error(message: &str, status: u16) -> Response {
    let kind = match status {
        401 => "authentication_error",
        402 => "insufficient_quota",
        429 => "rate_limit_error",
        400 | 404 => "invalid_request_error",
        _ => "api_error",
    };
    with_headers(json_status(&json!({ "error": { "message": message, "type": kind, "code": status } }), status), OAUTH_CORS)
}

fn core_error(e: orvyn_core::Error) -> Response {
    let status = e.status();
    if e.kind == orvyn_core::Kind::Internal {
        eprintln!("[v1] {}", e.message);
        return openai_error("Something went wrong. Try again.", 500);
    }
    openai_error(&e.message, status)
}

/// The caller: an Orvyn API key (`Authorization: Bearer orv_sk_…`) or a signed-in session.
async fn gateway_account(headers: &HeaderMap) -> Result<String, Response> {
    gateway_caller(headers).await.map(|(a, _)| a)
}

/// The caller and what its key is for ("vyn": Vyn's built-in key, which has a monthly allowance).
async fn gateway_caller(headers: &HeaderMap) -> Result<(String, Option<String>), Response> {
    let b = bearer(headers);
    if credits::is_orvyn_key(&b) {
        return match credits::key_owner(&b).await {
            Ok(Some(a)) => Ok(a),
            Ok(None) => Err(openai_error("That Orvyn API key isn't valid (revoked or mistyped).", 401)),
            Err(e) => Err(core_error(e)),
        };
    }
    current_account(headers).map(|a| (a, None)).ok_or_else(|| openai_error("Send an Orvyn API key: Authorization: Bearer orv_sk_… (create one at app.orvyn.cash/credits).", 401))
}

async fn v1_models(headers: HeaderMap) -> Response {
    if let Err(r) = gateway_account(&headers).await {
        return r;
    }
    match inference::openai_models().await {
        Ok(v) => with_headers(json(&v), OAUTH_CORS),
        Err(e) => core_error(e),
    }
}

async fn v1_completions(headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    let (account, purpose) = match gateway_caller(&headers).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if rate_limited(&format!("v1-completions:{account}"), 120) {
        return openai_error("Too many requests this minute.", 429);
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body) else { return openai_error("The body must be JSON.", 400) };
    // The source comes from the key itself for Vyn (never from what the caller says).
    let source = if purpose.as_deref() == Some("vyn") {
        "vyn"
    } else if q.get("source").map(String::as_str) == Some("agent") || header_str(&headers, "x-orvyn-source") == Some("agent") {
        "agent"
    } else {
        "api"
    };
    if body["stream"].as_bool() != Some(true) {
        return match inference::complete(&account, source, body, None).await {
            Ok((Some(v), _)) => with_headers(json(&v), OAUTH_CORS),
            Ok((None, _)) => openai_error("No reply.", 502),
            Err(e) => core_error(e),
        };
    }
    // Streaming: check the request up front so errors come back as a status, not mid-stream.
    let (first_tx, first_rx) = tokio::sync::oneshot::channel::<Option<Response>>();
    let stream = async_stream(move |push| async move {
        let push = Arc::new(push);
        let p2 = push.clone();
        let started = Arc::new(std::sync::Mutex::new(Some(first_tx)));
        let s2 = started.clone();
        let on_chunk = move |ev: &Value| {
            if let Some(tx) = s2.lock().unwrap().take() {
                let _ = tx.send(None);
            }
            p2(format!("data: {ev}\n\n"));
        };
        match inference::complete(&account, source, body, Some(&on_chunk)).await {
            Ok(_) => push("data: [DONE]\n\n".into()),
            Err(e) => {
                if let Some(tx) = started.lock().unwrap().take() {
                    let _ = tx.send(Some(core_error(e)));
                    return;
                }
                push(format!("data: {}\n\n", json!({ "error": { "message": e.message, "code": e.status() } })));
            }
        }
    });
    match first_rx.await {
        Ok(Some(error_response)) => error_response,
        _ => stream_response(stream, true),
    }
}
