//! Binance MCP connections: the OAuth client metadata document, Binance's redirect back, and an
//! agent owner's connect / status / disconnect (Vyn's are under /api/vyn/binance); and signing an
//! agent in to its owner's Binance Agentic Wallet.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use orvyn_core::{agentic_wallet, binance};
use orvyn_core::error::Kind;
use serde_json::json;

use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/binance/client.json", get(client_document))
        .route("/api/binance/callback", get(callback))
        .route("/api/agents/{id}/binance", get(agent_status).post(agent_connect).delete(agent_disconnect))
        .route("/api/agents/{id}/binance-wallet", get(wallet_status).post(wallet_connect).delete(wallet_disconnect))
}

/// The client metadata document Binance reads (its URL is Orvyn's client_id).
async fn client_document() -> Reply {
    Ok(with_headers(json(&binance::client_metadata()), PUBLIC_CORS))
}

/// Binance sends the person back here after its consent screen.
async fn callback(Query(q): Query<HashMap<String, String>>) -> Reply {
    let back = |r: &str| empty(302, &[("location", r), ("cache-control", "no-store")]);
    let fail = |why: &str| {
        let safe = why.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let page = format!("<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Binance not connected</title><body style=\"font:16px system-ui;background:#0b0b0b;color:#eee;padding:40px\"><h1 style=\"color:#f0c46c;font-size:20px\">Binance wasn't connected</h1><p>{safe}</p><p><a style=\"color:#f0c46c\" href=\"{}\">Back to Orvyn</a></p></body>", app_url());
        with_headers(axum::response::Html(page).into_response(), &[("cache-control", "no-store")])
    };
    if let Some(e) = q.get("error") {
        return Ok(fail(q.get("error_description").unwrap_or(e)));
    }
    let (Some(state), Some(code)) = (q.get("state"), q.get("code")) else { return Ok(fail("Binance didn't send a code back")) };
    Ok(match binance::finish_connect(state, code).await {
        Ok(next) => back(&next),
        Err(e) if e.kind == Kind::Internal => {
            eprintln!("[binance] {}", e.message);
            fail("something went wrong connecting Binance")
        }
        Err(e) => fail(&e.message),
    })
}

async fn agent_status(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = load_agent(&id).await?.ok_or_else(|| error("agent not found", 404))?;
    let account = require_account(&headers, "sign in first")?;
    if account != agent.owner_account_id {
        return err("only the agent's owner can see its Binance connection", 403);
    }
    ok(&binance::connection_view(binance::connection(&account, Some(&agent.id)).await?.as_ref()))
}

async fn agent_connect(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = load_agent(&id).await?.ok_or_else(|| error("agent not found", 404))?;
    let account = require_account(&headers, "sign in first")?;
    let return_to = body_value(&body)["returnTo"].as_str().map(String::from);
    match binance::start_connect(&account, Some(&agent), return_to.as_deref()).await {
        Ok(url) => ok(&json!({ "url": url })),
        Err(e) if matches!(e.kind, Kind::Invalid | Kind::Forbidden) => err(e.message.clone(), e.status()),
        Err(e) => Err(e.into()),
    }
}

async fn agent_disconnect(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = load_agent(&id).await?.ok_or_else(|| error("agent not found", 404))?;
    let account = require_account(&headers, "sign in first")?;
    if account != agent.owner_account_id {
        return err("only the agent's owner can disconnect Binance", 403);
    }
    ok(&json!({ "disconnected": binance::disconnect(&account, Some(&agent.id)).await? }))
}

/// The agent's Binance Agentic Wallet: signed in, waiting for the owner (Binance's link and pairing
/// code), or not.
async fn wallet_status(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = load_agent(&id).await?.ok_or_else(|| error("agent not found", 404))?;
    let account = require_account(&headers, "sign in first")?;
    if account != agent.owner_account_id {
        return err("only the agent's owner can see its Binance Agentic Wallet", 403);
    }
    ok(&agentic_wallet::view(&agent.id).await?)
}

async fn wallet_connect(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = load_agent(&id).await?.ok_or_else(|| error("agent not found", 404))?;
    let account = require_account(&headers, "sign in first")?;
    match agentic_wallet::start_connect(&account, &agent).await {
        Ok(v) => ok(&v),
        Err(e) if matches!(e.kind, Kind::Invalid | Kind::Forbidden | Kind::Precondition | Kind::Unavailable) => err(e.message.clone(), e.status()),
        Err(e) => Err(e.into()),
    }
}

async fn wallet_disconnect(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = load_agent(&id).await?.ok_or_else(|| error("agent not found", 404))?;
    let account = require_account(&headers, "sign in first")?;
    match agentic_wallet::disconnect(&account, &agent).await {
        Ok(d) => ok(&json!({ "disconnected": d })),
        Err(e) if e.kind == Kind::Forbidden => err(e.message.clone(), 403),
        Err(e) => Err(e.into()),
    }
}
