//! Self-hosted agents connecting to Orvyn, AI keys and models, billing configuration, Binance Pay
//! orders and webhook, every agent's capabilities, and OrvynPay payees.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::error::Kind;
use orvyn_core::secrets::{decrypt_secret, SecretKind};
use orvyn_core::{billing, binancepay, capabilities, external_agents, orvynpay};
use serde_json::{json, Value};

use crate::check::is_hex_signature;
use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/agents/external", post(external_register).delete(external_revoke))
        .route("/api/agents/external/activity", post(external_activity))
        .route("/api/agents/external/environment", post(external_environment))
        .route("/api/ai/models", post(ai_models))
        .route("/api/ai/providers", get(ai_providers))
        .route("/api/billing/config", get(billing_config))
        .route("/api/binance-pay/orders/{order_id}", get(binance_order))
        .route("/api/binance-pay/webhook", post(binance_webhook))
        .route("/api/capabilities", get(catalog))
        // The same list, for apps from before it moved.
        .route("/api/bliss", get(catalog))
        .route("/api/pay/resolve", get(pay_resolve))
}

type Q = Query<HashMap<String, String>>;

fn status_of(e: &orvyn_core::Error) -> u16 {
    e.status()
}

// ---------- Self-hosted agents ----------

/// A self-hosted agent connects itself: Bearer an Orvyn OAuth token (scope `agents`, signed in as
/// its owner) plus the agent wallet's signature over the registration message.
async fn external_register(headers: HeaderMap, body: Bytes) -> Reply {
    let owner = match orvyn_core::oauth::authenticate_access(&bearer(&headers), "agents").await {
        Ok((subject, _)) => match subject.strip_prefix("user:") {
            Some(o) => o.to_string(),
            None => return err("connect agents as their owner", 403),
        },
        Err(e) => return Ok(oauth_error(&e)),
    };
    if rate_limited(&format!("external-register:{owner}"), 10) {
        return err("too many registrations, try again in a minute", 429);
    }
    let input: external_agents::RegisterInput = parse_body(&body, "invalid registration")?;
    let ok_ = input.wallet.len() <= 42
        && (1..=32).contains(&input.name.chars().count())
        && input.symbol.as_ref().is_none_or(|s| s.chars().count() <= 10)
        && input.description.as_ref().is_none_or(|s| s.chars().count() <= 500)
        && input.handle.as_ref().is_none_or(|s| s.chars().count() <= 40)
        && input.issued_at.len() <= 40
        && is_hex_signature(&input.signature);
    if !ok_ {
        return err("invalid registration", 400);
    }
    match external_agents::register_external_agent(&owner, &input).await {
        Ok(r) => Ok(json_status(&r, 201)),
        Err(e) if e.kind != Kind::Internal => err(e.message.clone(), status_of(&e)),
        Err(e) => Err(e.into()),
    }
}

/// The owner disconnects a self-hosted agent (?id=): its activity key stops working.
async fn external_revoke(headers: HeaderMap, Query(q): Q) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    match external_agents::revoke_external_agent_keys(&account, q.get("id").map(String::as_str).unwrap_or("")).await {
        Ok(()) => ok(&json!({ "ok": true })),
        Err(e) if e.kind != Kind::Internal => err(e.message.clone(), status_of(&e)),
        Err(e) => Err(e.into()),
    }
}

/// A self-hosted agent posts its activity (Bearer its agent key) to its public feed.
async fn external_activity(headers: HeaderMap, body: Bytes) -> Reply {
    let key = bearer(&headers);
    if rate_limited(&format!("external-activity:{}", key.chars().take(16).collect::<String>()), 30) {
        return err("too many posts, try again in a minute", 429);
    }
    let b = body_value(&body);
    let entries = b["entries"].as_array().filter(|e| (1..=20).contains(&e.len()) && e.iter().all(|x| x["kind"].as_str().is_some_and(|k| k.len() <= 20) && x["message"].as_str().is_some_and(|m| m.chars().count() <= 500)));
    let Some(entries) = entries else { return err("bad request", 400) };
    match external_agents::post_activity(&key, entries).await {
        Ok(r) => ok(&r),
        Err(e) if e.kind != Kind::Internal => err(e.message.clone(), status_of(&e)),
        Err(e) => Err(e.into()),
    }
}

/// A self-hosted agent reports the hardware it runs on (Bearer its agent key). Self-reported.
async fn external_environment(headers: HeaderMap, body: Bytes) -> Reply {
    let key = bearer(&headers);
    if rate_limited(&format!("external-environment:{}", key.chars().take(16).collect::<String>()), 6) {
        return err("too many reports, try again in a minute", 429);
    }
    let b = body_value(&body);
    if b["hardware"].is_null() || b["hardware"] == false {
        return err("bad request", 400);
    }
    match external_agents::report_environment(&key, &b["hardware"]).await {
        Ok(r) => ok(&r),
        Err(e) if e.kind != Kind::Internal => err(e.message.clone(), status_of(&e)),
        Err(e) => Err(e.into()),
    }
}

// ---------- AI ----------

/// Validate an API key and list the chat models it can use. Signed-in creators only.
async fn ai_models(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    ai_models_as(account, body).await
}

/// Verify an AI provider key for `account` and list the models it can use.
pub(crate) async fn ai_models_as(account: String, body: Bytes) -> Reply {
    let b = body_value(&body);
    let provider = b["provider"].as_str().unwrap_or("");
    if !orvyn_core::ai::providers::is_provider_id(provider) {
        return err("unknown provider", 400);
    }
    let mut key = match &b["apiKey"] {
        Value::Null => None,
        Value::String(k) if (8..=500).contains(&k.trim().len()) => Some(k.trim().to_string()),
        _ => return err("unknown provider", 400),
    };
    if key.is_none() {
        if let Some(agent_id) = b["agentId"].as_str() {
            let agent = load_agent(agent_id).await?.filter(|a| a.owner_account_id == account).ok_or_else(|| error("not your agent", 403))?;
            if agent.ai_provider != provider {
                return err("enter an API key for this provider", 400);
            }
            key = Some(decrypt_secret(&agent.ai_key_encrypted, &agent.id, SecretKind::AiKey)?);
        }
    }
    let Some(key) = key else { return err("enter an API key", 400) };
    match orvyn_core::ai::providers::verify_provider_key(provider, &key).await {
        Ok(models) => ok(&json!({ "models": models })),
        Err(e) if e.kind == Kind::Invalid => err(e.message, 400),
        Err(_) => err("Could not reach the provider. Try again.", 502),
    }
}

async fn ai_providers() -> Reply {
    ok(&orvyn_core::ai::providers::provider_catalog())
}

// ---------- Billing and Binance Pay ----------

/// Registry address, accepted tokens and monthly prices, for the payment UI.
async fn billing_config() -> Reply {
    if !billing::billing_enabled() {
        return ok(&json!({ "enabled": false }));
    }
    match billing::registry_config().await {
        Ok(c) => {
            let mut v = serde_json::to_value(c).unwrap();
            v["enabled"] = json!(true);
            v["binancePay"] = json!(binancepay::binance_pay_enabled());
            ok(&v)
        }
        Err(e) => Ok(json_status(&json!({ "enabled": true, "error": e.message }), 502)),
    }
}

/// A Binance Pay order's status: pending, paid, credited, closed or failed.
async fn binance_order(Path(order_id): Path<String>) -> Reply {
    if order_id.is_empty() || order_id.len() > 32 || !order_id.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
        return err("order not found", 404);
    }
    let order = binancepay::get_order(&order_id).await?.ok_or_else(|| error("order not found", 404))?;
    ok(&binancepay::order_view(&order))
}

/// Binance Pay order notifications, verified over the raw body before anything is read.
async fn binance_webhook(headers: HeaderMap, body: Bytes) -> Reply {
    let raw = String::from_utf8_lossy(&body).into_owned();
    match binancepay::handle_webhook(&raw, |name| header_str(&headers, name).map(String::from)).await {
        Ok(true) => Ok(with_headers(axum::response::IntoResponse::into_response(binancepay::WEBHOOK_OK), &[("content-type", "application/json")])),
        Ok(false) => Ok(json_status(&json!({ "returnCode": "FAIL", "returnMessage": "invalid signature" }), 401)),
        Err(e) => {
            eprintln!("[binance-pay] webhook {}", e.message);
            // Not SUCCESS: Binance Pay retries, and the reconciler catches up meanwhile.
            Ok(json_status(&json!({ "returnCode": "FAIL", "returnMessage": "temporarily unavailable" }), 500))
        }
    }
}

// ---------- Capabilities ----------

/// What every agent can do, with each capability's settings and whether it starts on.
async fn catalog() -> Reply {
    ok(&capabilities::catalog())
}

// ---------- OrvynPay ----------

/// Who an OrvynPay payment to `to` would reach: name.ai, an Orvyn handle or a 0x address.
async fn pay_resolve(headers: HeaderMap, Query(q): Q) -> Reply {
    let cors = &[("access-control-allow-origin", "*")];
    let ip = header_str(&headers, "x-forwarded-for").and_then(|v| v.split(',').next()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("local").to_string();
    if rate_limited(&format!("pay-resolve:{ip}"), 60) {
        return Ok(json_status(&json!({ "error": "too many lookups, try again in a minute" }), 429));
    }
    let Some(to) = q.get("to").filter(|t| !t.is_empty()).map(|t| t.chars().take(120).collect::<String>()) else {
        return Ok(json_status(&json!({ "error": "?to=name.ai, an Orvyn handle or a 0x address" }), 400));
    };
    match orvynpay::resolve_payee(&to).await {
        Ok(p) => {
            let private = match orvyn_core::env::env().orvyn_shielded_pool.as_deref().and_then(|a| a.parse().ok()) {
                Some(pool) => orvynpay::pool_view(pool).await.ok().is_some_and(|v| v.keys_by_account.contains_key(&format!("{:#x}", p.address))),
                None => false,
            };
            Ok(with_headers(json(&json!({ "address": p.address.to_string(), "label": p.label, "agentId": p.agent_id, "via": if p.agent_id { "OrvynPay" } else { "direct transfer" }, "canReceivePrivately": private })), cors))
        }
        Err(e) if e.kind == Kind::Invalid => Ok(with_headers(json_status(&json!({ "error": e.message }), 404), cors)),
        Err(_) => Ok(with_headers(json_status(&json!({ "error": "couldn't resolve that payee" }), 502), cors)),
    }
}
