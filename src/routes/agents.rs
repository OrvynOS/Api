//! Agents: creating and listing them, an agent's page data and settings, its capabilities, knowledge,
//! mail, billing, card, jobs, exits, withdrawals, launch, identity proofs and holder chat.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::{Arc, LazyLock, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use orvyn_core::db::{db, Agent, AgentLog, KnowledgeDoc, Trade};
use orvyn_core::error::Kind;
use orvyn_core::evm;
use orvyn_core::views::{owner_agent, public_agent};
use orvyn_core::{billing, capabilities, cards, hires, hosting, invoices, mail, tiers, withdraw};
use serde_json::{json, Value};

use crate::check::{check_tax, is_hex_signature, is_url, Check};
use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/agents", get(list).post(create))
        .route("/api/agents/{id}", get(detail).patch(update))
        .route("/api/agents/{id}/agent-id", get(agent_id_get).post(agent_id_claim).delete(agent_id_unlink))
        .route("/api/agents/{id}/agent-id/start", post(agent_id_start))
        .route("/api/agents/{id}/billing", post(billing_sync))
        .route("/api/agents/{id}/billing/binance-pay", post(binance_pay))
        .route("/api/agents/{id}/billing/pay", get(billing_pay))
        .route("/api/agents/{id}/billing/register", post(billing_register))
        .route("/api/agents/{id}/billing/tier", get(billing_tier))
        .route("/api/agents/{id}/billing/treasury", post(billing_treasury))
        .route("/api/agents/{id}/card", get(card_get).post(card_link).patch(card_update).delete(card_unlink))
        .route("/api/agents/{id}/chat", get(chat_get).post(chat_post))
        .route("/api/agents/{id}/exits", get(exits_get).delete(exits_cancel))
        .route("/api/agents/{id}/cancel", get(cancel_get).post(cancel_post))
        .route("/api/admin/me", get(admin_me))
        .route("/api/admin/refunds", get(refunds_list))
        .route("/api/admin/refunds/{rid}", post(refund_decide))
        .route("/api/agents/{id}/hires", post(hire_create).get(hires_list))
        .route("/api/agents/{id}/hiring", get(hiring_get))
        .route("/api/agents/{id}/hiring/{proposal}", post(hiring_decide))
        .route("/api/agents/{id}/id/proof", post(id_proof))
        .route("/api/agents/{id}/invoices", get(invoices_list))
        .route("/api/agents/{id}/invoices/{number}", get(invoice_get))
        .route("/api/agents/{id}/knowledge", get(knowledge_list).post(knowledge_add))
        .route("/api/agents/{id}/knowledge/{doc_id}", delete(knowledge_delete))
        .route("/api/agents/{id}/launch", post(launch))
        .route("/api/agents/{id}/mail", get(mail_list).post(mail_send))
        .route("/api/agents/{id}/mail/settings", get(mail_settings_get).patch(mail_settings_update))
        .route("/api/agents/{id}/mail/{message_id}", get(mail_get).patch(mail_update).delete(mail_delete))
        .route("/api/agents/{id}/offer", get(offer))
        .route("/api/agents/{id}/telegram", get(telegram_get).post(telegram_connect).patch(telegram_mode).delete(telegram_disconnect))
        .route("/api/agents/{id}/telegram/link", post(telegram_link))
        .route("/api/telegram/bots/{id}", post(telegram_webhook))
        .route("/api/agents/{id}/capabilities", get(capabilities_list))
        .route("/api/agents/{id}/capabilities/all", post(capabilities_all))
        .route("/api/agents/{id}/capabilities/{cap_id}", get(capability_get).patch(capability_update))
        // For apps from before every agent had every capability: "install" turns one on and
        // "uninstall" turns it off (keeping its settings and budget).
        .route("/api/agents/{id}/plugins", get(capabilities_list).post(legacy_install))
        .route("/api/agents/{id}/plugins/{cap_id}", get(capability_get).patch(capability_update).delete(legacy_uninstall))
        .route("/api/agents/{id}/portfolio", get(portfolio))
        .route("/api/agents/{id}/withdraw", get(withdraw_get).post(withdraw_post))
}

type Q = Query<HashMap<String, String>>;

async fn agent_or_404(id: &str) -> Result<Agent, ApiError> {
    load_agent(id).await?.ok_or_else(|| error("agent not found", 404))
}

/// The agent, if the signed-in account is its creator; `message` (403) otherwise.
async fn owned(headers: &HeaderMap, id: &str, message: &str) -> Result<Agent, ApiError> {
    let agent = agent_or_404(id).await?;
    if current_account(headers).as_deref() != Some(agent.owner_account_id.as_str()) {
        return err(message, 403);
    }
    Ok(agent)
}

fn ms(t: &Option<chrono::DateTime<chrono::Utc>>) -> Value {
    t.map(|t| json!(t.timestamp_millis())).unwrap_or(Value::Null)
}

/// A core error as the routes answer it: the message, at its status (400 for "invalid").
fn core(e: orvyn_core::Error) -> ApiError {
    e.into()
}

// ---------- List, create, detail, settings ----------

async fn list() -> Reply {
    // Agents paused by Orvyn are hidden until released.
    let rows: Vec<Agent> = sqlx::query_as("select * from agents where held_reason is null order by created_at desc limit 200").fetch_all(db()).await?;
    ok(&rows.iter().map(public_agent).collect::<Vec<_>>())
}

static SYMBOL: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9]{2,10}$").unwrap());
static ICON: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^data:image/(png|jpeg|webp|gif);base64,").unwrap());

fn check_ai(c: &mut Check, key_required: bool) {
    let Some(ai) = c.body.get("ai").filter(|v| !v.is_null()) else {
        if key_required {
            c.push("ai: required");
        }
        return;
    };
    let provider = ai["provider"].as_str().unwrap_or("");
    if !orvyn_core::ai::providers::is_provider_id(provider) {
        c.push("unsupported AI provider");
    }
    if !ai["model"].as_str().is_some_and(|m| (1..=200).contains(&m.len())) {
        c.push("ai.model: must be 1-200 characters");
    }
    match ai["apiKey"].as_str().map(str::trim) {
        Some(k) if (8..=500).contains(&k.len()) => {}
        None if !key_required && ai["apiKey"].is_null() => {}
        _ => c.push("ai.apiKey: must be 8-500 characters"),
    }
}

async fn create(headers: HeaderMap, body: Bytes) -> Reply {
    let owner = require_account(&headers, "sign in with your wallet first")?;
    create_as(owner, body).await
}

/// Create an agent owned by `owner` (a web or mobile session, or Vyn desktop's sign-in).
pub(crate) async fn create_as(owner: String, body: Bytes) -> Reply {
    let raw = body_value(&body);
    let Some(mut c) = Check::new(&raw) else { return err("expected a JSON object", 400) };
    c.string("name", true, true, 1, 32);
    if !c.body.get("symbol").and_then(Value::as_str).is_some_and(|s| SYMBOL.is_match(s.trim())) {
        c.push("ticker must be 2-10 letters or digits");
    }
    c.string("description", false, false, 0, 500);
    if let Some(icon) = c.body.get("icon").filter(|v| !v.is_null()) {
        if !icon.as_str().is_some_and(|s| s.len() <= 700_000 && ICON.is_match(s)) {
            c.push("icon: must be a png, jpeg, webp or gif data URL under 700 KB");
        }
    }
    if let Some(links) = c.body.get("links").and_then(Value::as_object) {
        for k in ["website", "twitter", "telegram"] {
            if links.get(k).is_some_and(|v| !v.is_null() && !v.as_str().is_some_and(|s| is_url(s, 200))) {
                c.push(format!("links.{k}: must be a URL"));
            }
        }
    }
    c.string("persona", false, false, 0, 2000);
    c.string("strategy", false, false, 0, 4000);
    c.boolean("autopilotEnabled");
    c.number("autopilotIntervalMin", false, 1.0, 180.0, true);
    for k in ["capabilities", "plugins"] {
        if c.body.get(k).and_then(Value::as_array).is_some_and(|p| p.len() > 60) {
            c.push(format!("{k}: at most 60"));
        }
    }
    c.number("minHoldingTokens", false, 0.0, f64::MAX, false);
    c.number("chatMessagesPerHour", false, 1.0, 500.0, true);
    c.one_of("billingMode", &["manual", "autopay"]);
    c.number("rateLimitPerMinute", false, 1.0, 600.0, true);
    c.string("handle", false, true, 0, 40);
    check_tax(&mut c, "tax");
    c.one_of("launchpad", &["fourmeme", "flap", "orvyn", "none"]);
    check_ai(&mut c, true);
    if !c.ok() {
        return err(c.message(), 400);
    }
    let mut v = raw.clone();
    for k in ["name", "symbol"] {
        v[k] = json!(v[k].as_str().unwrap_or("").trim());
    }
    if let Some(h) = v["handle"].as_str() {
        v["handle"] = json!(h.trim().to_lowercase());
    }
    if let Some(k) = v["ai"]["apiKey"].as_str() {
        v["ai"]["apiKey"] = json!(k.trim());
    }
    if let Some(links) = v["links"].as_object().cloned() {
        v["links"] = json!({ "website": links.get("website").cloned().unwrap_or(Value::Null), "twitter": links.get("twitter").cloned().unwrap_or(Value::Null), "telegram": links.get("telegram").cloned().unwrap_or(Value::Null) });
    }
    let mut input: orvyn_core::lifecycle::CreateAgentInput = serde_json::from_value(v).map_err(|e| error(e.to_string(), 400))?;
    input.owner_account_id = owner;
    match orvyn_core::lifecycle::create_agent(input).await {
        Ok(agent) => Ok(json_status(&owner_agent(&agent), 201)),
        Err(e) if matches!(e.kind, Kind::Invalid | Kind::Conflict | Kind::Forbidden) => err(e.message, 400),
        Err(e) => Err(core(e)),
    }
}

/// Agent details, treasury and activity, for the agent page.
async fn detail(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = agent_or_404(&id).await?;
    let is_owner = current_account(&headers).as_deref() == Some(agent.owner_account_id.as_str());
    // Agents paused by Orvyn are hidden from everyone but their owner until released.
    if agent.held_reason.is_some() && !is_owner {
        return err("agent not found", 404);
    }
    let installed = capabilities::agent_capabilities(&agent.id, true).await?;
    let needs_funding = agent.status == "awaiting_funds" || agent.status == "failed" || (agent.status == "live" && agent.token_address.is_none() && orvyn_core::launchpad::launches_itself(&agent.launchpad));
    let (funding, balance, token) = tokio::join!(
        async { if needs_funding { orvyn_core::lifecycle::launch_funding(&agent).await.ok() } else { None } },
        async { evm::bnb_balance(&agent.evm_address).await.ok() },
        async { if agent.token_address.is_some() { orvyn_core::launchpad::token_stats(&agent).await.ok().flatten() } else { None } },
    );
    let trades: Vec<Trade> = sqlx::query_as("select * from trades where agent_id = $1 order by created_at desc limit 25").bind(&agent.id).fetch_all(db()).await?;
    // Withdrawals aren't activity; error entries (balances, provider failures) are owner only.
    let logs: Vec<AgentLog> = sqlx::query_as("select * from agent_logs where agent_id = $1 and kind <> 'withdraw' and ($2 or kind <> 'error') order by created_at desc limit 40").bind(&agent.id).bind(is_owner).fetch_all(db()).await?;
    let record = if installed.iter().any(|p| p.enabled && p.plugin.meta().id == "track-record") { Some(orvyn_stack::capabilities::record::track_record(&agent.id, 50).await?) } else { None };
    let caps = capability_views(&installed, is_owner);
    let trades: Vec<Value> = trades
        .iter()
        .map(|t| {
            let mut v = serde_json::to_value(t).unwrap();
            if let Some(o) = v.as_object_mut() {
                o.remove("result");
                o.insert("createdAt".into(), json!(t.created_at.timestamp_millis()));
            }
            v
        })
        .collect();
    let logs: Vec<Value> = logs.iter().map(|l| json!({ "id": l.id, "agentId": l.agent_id, "kind": l.kind, "message": l.message, "createdAt": l.created_at.timestamp_millis() })).collect();
    ok(&json!({
        "agent": if is_owner { owner_agent(&agent) } else { public_agent(&agent) },
        "premium": orvyn_core::agentid::owner_verified(&agent),
        "funding": funding.map(|f| json!({ "required": evm::to_bnb(f.required), "balance": evm::to_bnb(f.balance), "launchCost": evm::to_bnb(f.launch_cost), "requiredWei": f.required.to_string(), "ready": f.ready })),
        "wallet": { "address": agent.evm_address, "balanceBnb": balance.map(evm::to_bnb) },
        "token": token,
        "capabilities": caps,
        // The same list, for apps from before it was renamed.
        "plugins": caps,
        "record": record,
        "trades": trades,
        "logs": logs,
    }))
}

/// Owner-only: update persona, strategy, autopilot, chat limits and the AI model.
async fn update(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can change it").await?;
    let raw = body_value(&body);
    let Some(mut c) = Check::new(&raw) else { return err("expected a JSON object", 400) };
    let persona = c.string("persona", false, false, 0, 2000);
    let strategy = c.string("strategy", false, false, 0, 4000);
    let autopilot = c.boolean("autopilotEnabled");
    let interval = c.number("autopilotIntervalMin", false, 1.0, 180.0, true);
    let min_holding = c.number("minHoldingTokens", false, 0.0, f64::MAX, false);
    let gas = c.number("gasReserveBnb", false, 0.002, 100.0, false);
    let chat = c.number("chatMessagesPerHour", false, 1.0, 500.0, true);
    let billing_mode = c.one_of("billingMode", &["manual", "autopay"]);
    let rate = c.number("rateLimitPerMinute", false, 1.0, 600.0, true);
    let details = c.string("billingDetails", false, false, 0, 500);
    check_ai(&mut c, false);
    if !c.ok() {
        return err(c.message(), 400);
    }
    let mut current = agent.clone();
    if let Some(ai) = raw.get("ai").filter(|v| !v.is_null()) {
        let (provider, model) = (ai["provider"].as_str().unwrap_or(""), ai["model"].as_str().unwrap_or(""));
        let key = ai["apiKey"].as_str().map(str::trim);
        if key.is_some() || provider != agent.ai_provider || model != agent.ai_model {
            current = match orvyn_core::lifecycle::update_agent_ai(&agent, provider, model, key).await {
                Ok(a) => a,
                Err(e) if e.kind == Kind::Invalid => return err(e.message, 400),
                Err(e) => return Err(core(e)),
            };
        }
    }
    let any = persona.is_some() || strategy.is_some() || autopilot.is_some() || interval.is_some() || min_holding.is_some() || gas.is_some() || chat.is_some() || billing_mode.is_some() || rate.is_some() || details.is_some();
    if any {
        current = sqlx::query_as(
            "update agents set persona = coalesce($2, persona), strategy = coalesce($3, strategy), autopilot_enabled = coalesce($4, autopilot_enabled),
               autopilot_interval_min = coalesce($5, autopilot_interval_min), min_holding_tokens = coalesce($6, min_holding_tokens), gas_reserve_bnb = coalesce($7, gas_reserve_bnb),
               chat_messages_per_hour = coalesce($8, chat_messages_per_hour), billing_mode = coalesce($9, billing_mode), rate_limit_per_minute = coalesce($10, rate_limit_per_minute),
               billing_details = coalesce($11, billing_details)
             where id = $1 returning *",
        )
        .bind(&agent.id)
        .bind(persona)
        .bind(strategy)
        .bind(autopilot)
        .bind(interval.map(|n| n as i32))
        .bind(min_holding)
        .bind(gas)
        .bind(chat.map(|n| n as i32))
        .bind(billing_mode)
        .bind(rate.map(|n| n as i32))
        .bind(details)
        .fetch_one(db())
        .await?;
    }
    ok(&owner_agent(&current))
}

// ---------- Binance Agent ID ----------

async fn agent_id_get(Path(id): Path<String>) -> Reply {
    let agent = agent_or_404(&id).await?;
    if agent.held_reason.is_some() {
        return err("agent not found", 404);
    }
    // The agent shows its owner's Agent ID (agents don't link their own).
    ok(&json!({
        "ownerVerified": orvyn_core::agentid::owner_verified(&agent),
        "agentId": orvyn_core::agentid::owner_agent_id(&agent),
        "verifiedAt": ms(&agent.agent_id_verified_at),
        "email": mail::agent_address(agent.handle.as_deref()),
    }))
}

const OWNER_LINKS: &str = "Agent IDs belong to people: link yours on your Account page, and all your agents show it.";

/// Agents don't link or unlink Agent IDs: their owner does, on their account.
async fn agent_id_unlink(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    owned(&headers, &id, "only the agent's creator can do this").await?;
    err(OWNER_LINKS, 410)
}

async fn agent_id_claim(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    owned(&headers, &id, "only the agent's creator can do this").await?;
    err(OWNER_LINKS, 410)
}

async fn agent_id_start(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    owned(&headers, &id, "only the agent's creator can do this").await?;
    err(OWNER_LINKS, 410)
}

// ---------- Billing ----------

/// Re-read the agent's subscription from the registry after a payment and resume it right away.
async fn billing_sync(Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = agent_or_404(&id).await?;
    if !billing::billing_enabled() {
        return ok(&json!({ "active": true, "paidUntil": null }));
    }
    let r: orvyn_core::Result<Value> = async {
        // Self-hosted agents only mirror the tier they bought; they're never paused for not paying.
        if agent.hosting_status == "external" {
            let s = billing::sync_self_hosted_tier(agent.clone()).await?;
            return Ok(json!({ "active": true, "tier": s.tier, "paidUntil": ms(&s.paid_until), "hostingStatus": s.hosting_status }));
        }
        let synced = billing::sync_subscription(agent.clone()).await?;
        let mut a = synced.agent;
        if synced.tier_changed {
            a = hosting::apply_plan(a.clone()).await.unwrap_or(a);
        }
        let tx = body_value(&body)["txHash"].as_str().filter(|t| t.len() == 66 && t.starts_with("0x") && t[2..].bytes().all(|b| b.is_ascii_hexdigit())).map(String::from);
        match tx {
            Some(t) => {
                let _ = invoices::attach_payment_tx_hash(&agent.id, &t).await;
            }
            None => {
                let _ = invoices::sync_invoices(&agent.id).await;
            }
        }
        if synced.active && a.status == "live" {
            a = hosting::provision_host(a).await?;
            a = hosting::resume_host(a).await?;
        }
        Ok(json!({ "active": synced.active, "tier": a.tier, "paidUntil": ms(&a.paid_until), "hostingStatus": a.hosting_status }))
    }
    .await;
    r.map(|v| json(&v)).map_err(|e| error(e.message, 502))
}

/// POST { months }: a Binance Pay order (USDT) for the agent's hosting.
async fn binance_pay(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = require_account(&headers, "sign in to pay with Binance Pay")?;
    if rate_limited(&format!("binance-pay:{account}"), 10) {
        return err("too many orders, try again in a minute", 429);
    }
    let agent = load_agent(&id).await?.filter(|a| a.held_reason.is_none()).ok_or_else(|| error("agent not found", 404))?;
    if !orvyn_core::binancepay::binance_pay_enabled() {
        return err("Binance Pay is not available", 503);
    }
    let months = body_value(&body)["months"].as_f64().filter(|m| m.fract() == 0.0 && (1.0..=36.0).contains(m)).ok_or_else(|| error("months must be 1-36", 400))?;
    let page = format!("{}/agents/{}", app_url(), agent.id);
    orvyn_core::binancepay::create_order(&agent, months as i32, Some(&account), Some(&page), Some(&page)).await.map(|o| json(&o)).map_err(|e| error(e.message, 502))
}

/// GET ?token=usdt|usdc|bnb&months=1..36: the unsigned calls that pay the agent's hosting.
async fn billing_pay(Path(id): Path<String>, Query(q): Q) -> Reply {
    let agent = load_agent(&id).await?.filter(|a| a.held_reason.is_none()).ok_or_else(|| error("agent not found", 404))?;
    if !billing::billing_enabled() {
        return err("billing is not configured", 400);
    }
    let token = match q.get("token").map(String::as_str).unwrap_or("usdt") {
        "usdt" => evm::BSC.usdt,
        "usdc" => evm::BSC.usdc,
        "bnb" => billing::NATIVE_TOKEN,
        _ => return err("token must be usdt, usdc or bnb", 400),
    };
    let months: f64 = q.get("months").map(|m| m.parse().unwrap_or(f64::NAN)).unwrap_or(1.0);
    if months.fract() != 0.0 || !(1.0..=36.0).contains(&months) {
        return err("months must be 1-36", 400);
    }
    match billing::payment_calls(&agent.id, token, months as u32).await {
        Ok(Some(calls)) => ok(&calls),
        Ok(None) => err("the registry doesn't accept that token", 400),
        Err(e) => err(e.message, 502),
    }
}

/// Owner-only, self-hosted agents: register in the registry so a tier can be bought.
async fn billing_register(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can do this").await?;
    if !billing::billing_enabled() {
        return err("billing is not configured", 400);
    }
    if agent.hosting_status != "external" {
        return err("Orvyn-hosted agents are registered automatically.", 400);
    }
    billing::register_self_hosted(agent).await.map(|a| json(&json!({ "registered": a.registered }))).map_err(|e| error(e.message, 502))
}

/// The agent's tier and environment, the tiers on offer, and (?tier=) the call that moves it there.
async fn billing_tier(Path(id): Path<String>, Query(q): Q) -> Reply {
    let agent = load_agent(&id).await?.filter(|a| a.held_reason.is_none()).ok_or_else(|| error("agent not found", 404))?;
    let mut body = json!({
        "tier": agent.tier,
        "environment": orvyn_core::environment::public_environment(&agent),
        "tiers": tiers::TIER_ORDER.iter().map(|t| { let s = t.spec(); json!({ "id": t.as_str(), "name": s.name, "usd": s.usd, "summary": s.summary, "categories": tiers::categories_for(*t).iter().map(|c| c.id).collect::<Vec<_>>() }) }).collect::<Vec<_>>(),
    });
    let Some(wanted) = q.get("tier") else { return ok(&body) };
    let Some(t) = tiers::TIER_ORDER.iter().find(|t| t.as_str() == wanted).copied() else { return err("tier must be basic, pro or studio", 400) };
    if t.as_str() == agent.tier {
        return err(format!("the agent is already on {}", t.spec().name), 400);
    }
    if !billing::billing_enabled() {
        return err("billing is not configured", 400);
    }
    match billing::tier_change_call(&agent.id, t).await {
        Ok(Some(call)) => {
            let mut change = serde_json::to_value(call).unwrap();
            change["to"] = json!(wanted);
            change["from"] = json!(agent.owner_account_id);
            body["change"] = change;
            ok(&body)
        }
        Ok(None) => err(format!("{} isn't offered yet", t.spec().name), 400),
        Err(e) => err(e.message, 502),
    }
}

/// Owner-only: the agent pays its own subscription now, from its treasury.
async fn billing_treasury(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can spend its treasury").await?;
    if !billing::billing_enabled() {
        return err("billing is not configured", 400);
    }
    if !agent.registered {
        return err("the agent isn't registered in the registry yet; try again in a few minutes", 400);
    }
    let months = body_value(&body)["months"].as_f64().filter(|m| m.fract() == 0.0 && (1.0..=12.0).contains(m)).ok_or_else(|| error("months must be 1-12", 400))?;
    let r: orvyn_core::Result<Response> = async {
        let result = billing::request_treasury_payment(&agent, months as i32).await?;
        let fresh = load_agent(&agent.id).await.ok().flatten().unwrap_or(agent.clone());
        let synced = billing::sync_subscription(fresh).await?;
        let mut a = synced.agent;
        let paid = result == billing::PayOutcome::Paid;
        if paid && synced.active && a.status == "live" {
            a = hosting::resume_host(hosting::provision_host(a).await?).await?;
        }
        let (name, message) = match result {
            billing::PayOutcome::Paid => ("paid", "Paid from the agent's treasury."),
            billing::PayOutcome::Insufficient => ("insufficient", "The agent doesn't have enough USDT, USDC or free BNB. Top it up or pay from your wallet."),
            _ => ("none", "Nothing to pay."),
        };
        Ok(json_status(&json!({ "result": name, "message": message, "active": synced.active, "paidUntil": ms(&a.paid_until) }), if name == "insufficient" { 402 } else { 200 }))
    }
    .await;
    r.map_err(|e| error(e.message, 502))
}

// ---------- Virtual card ----------

async fn card_owner(headers: &HeaderMap, id: &str) -> Result<(String, Agent), ApiError> {
    let account = require_account(headers, "sign in first")?;
    let agent = agent_or_404(id).await?;
    if agent.owner_account_id.to_lowercase() != account.to_lowercase() {
        return err("only the agent's owner can manage its card", 403);
    }
    Ok((account, agent))
}

async fn card_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (_, agent) = card_owner(&headers, &id).await?;
    ok(&json!({ "card": cards::agent_card(&agent.id).await? }))
}

async fn card_link(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (account, agent) = card_owner(&headers, &id).await?;
    let b = body_value(&body);
    let (card_id, env_, chain, asset) = (b["cardId"].as_str(), b["environment"].as_str(), b["chainId"].as_str(), b["asset"].as_str());
    let chain_ok = chain.is_some_and(|c| c.strip_prefix("eip155:").is_some_and(|n| !n.is_empty() && n.bytes().all(|d| d.is_ascii_digit())));
    let (Some(card_id), Some(env_), Some(chain), Some(asset)) = (card_id, env_, chain, asset) else { return err("bad request", 400) };
    if card_id.len() > 128 || !chain_ok || asset.len() > 20 || !matches!(env_, "sandbox" | "production") {
        return err("bad request", 400);
    }
    let card = cards::link_card(&agent, &account, cards::NewCard { card_id, environment: env_, chain_id: chain, asset }).await.map_err(|e| error(e.message, 400))?;
    ok(&json!({ "card": card }))
}

async fn card_update(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (account, agent) = card_owner(&headers, &id).await?;
    let u: cards::CardUpdate = parse_body(&body, "bad request")?;
    let card = cards::update_card(&agent, &account, u).await.map_err(|e| error(e.message, 400))?;
    ok(&json!({ "card": card }))
}

async fn card_unlink(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (account, agent) = card_owner(&headers, &id).await?;
    cards::unlink_card(&agent, &account).await.map_err(|e| error(e.message, 400))?;
    ok(&json!({ "ok": true }))
}

// ---------- Holder chat ----------

/// Per process: one reply at a time per holder, and the owner's per-minute limit per agent.
static IN_FLIGHT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static WINDOWS: LazyLock<Mutex<HashMap<String, Vec<std::time::Instant>>>> = LazyLock::new(Default::default);

fn allow_request(agent_id: &str, per_minute: i32) -> bool {
    let now = std::time::Instant::now();
    let mut w = WINDOWS.lock().unwrap();
    let hits = w.entry(agent_id.to_string()).or_default();
    hits.retain(|t| now.duration_since(*t).as_secs() < 60);
    if hits.len() as i32 >= per_minute {
        return false;
    }
    hits.push(now);
    true
}

async fn gate(headers: &HeaderMap, id: &str) -> Result<(Agent, String, orvyn_core::auth::HolderStatus), ApiError> {
    let agent = agent_or_404(id).await?;
    let account = require_account(headers, "sign in with your wallet to chat")?;
    let holder = orvyn_core::auth::holder_status(agent.token_address.as_deref(), &agent.launchpad, agent.min_holding_tokens, &account).await?;
    Ok((agent, account, holder))
}

/// Holder status and this account's chat history.
async fn chat_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (agent, account, holder) = gate(&headers, &id).await?;
    let (messages, quota) = if holder.allowed {
        let history = orvyn_stack::sessions::chat::chat_history(&agent.id, &account).await?;
        (history.iter().map(|m| json!({ "role": m.role, "content": m.content, "createdAt": m.created_at.timestamp_millis() })).collect::<Vec<_>>(), Some(orvyn_stack::sessions::chat::chat_quota(&agent, &account).await?))
    } else {
        (vec![], None)
    };
    ok(&json!({ "holder": holder, "quota": quota, "messages": messages }))
}

/// Send a message; the reply streams back as server-sent events. Holders only.
async fn chat_post(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (agent, account, holder) = gate(&headers, &id).await?;
    if !holder.allowed {
        return err(holder.reason.unwrap_or_else(|| "holders only".into()), 403);
    }
    let message = body_value(&body)["message"].as_str().map(str::trim).filter(|m| (1..=2000).contains(&m.chars().count())).map(String::from);
    let Some(message) = message else { return err("message must be 1-2000 characters", 400) };
    if !hosting::agent_is_serving(&agent) {
        return err(hosting::not_serving_message(&agent), 402);
    }
    // Render hosting: the agent's own web service answers, with the owner's rate limit.
    if hosting::is_render_hosting() {
        if let Some(host) = &agent.host_internal {
            let key = std::env::var("ORVYN_INTERNAL_API_KEY").unwrap_or_default();
            let upstream = orvyn_core::http::client().post(format!("http://{host}/chat")).bearer_auth(key).header("x-orvyn-account", &account).json(&json!({ "message": message })).send().await;
            let Ok(up) = upstream else { return err("The agent's service is starting up. Try again shortly.", 503) };
            let status = up.status().as_u16();
            let kind = up.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/json").to_string();
            let mut r = Response::new(Body::from_stream(up.bytes_stream()));
            *r.status_mut() = axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
            return Ok(with_headers(r, &[("content-type", &kind), ("cache-control", "no-cache, no-transform")]));
        }
    }
    // Shared hosting: answer here, applying the owner's per-minute limit for this agent.
    if !allow_request(&agent.id, agent.rate_limit_per_minute) {
        return err(format!("This agent is busy (limit {} requests/min). Try again in a minute.", agent.rate_limit_per_minute), 429);
    }
    let slot = format!("{}:{account}", agent.id);
    if IN_FLIGHT.lock().unwrap().contains(&slot) {
        return err("Wait for the current reply to finish.", 429);
    }
    let quota = orvyn_stack::sessions::chat::chat_quota(&agent, &account).await?;
    if quota.remaining == 0 {
        return err(format!("You've used your {} messages for this hour. Try again later.", quota.limit), 429);
    }
    IN_FLIGHT.lock().unwrap().insert(slot.clone());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let agent = Arc::new(agent);
    tokio::spawn(async move {
        let _ = orvyn_stack::sessions::chat::stream_chat(agent, &account, &message, tx).await;
        IN_FLIGHT.lock().unwrap().remove(&slot);
    });
    let stream = async_stream(move |push| async move {
        while let Some(ev) = rx.recv().await {
            push(format!("data: {}\n\n", serde_json::to_string(&ev).unwrap()));
        }
    });
    let r = Response::new(Body::from_stream(stream));
    Ok(with_headers(r, &[("content-type", "text/event-stream"), ("cache-control", "no-cache, no-transform")]))
}

/// A byte stream fed by `f` through a channel.
pub fn async_stream<F, Fut>(f: F) -> impl futures_util::Stream<Item = Result<Bytes, Infallible>>
where
    F: FnOnce(Box<dyn Fn(String) + Send + Sync>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    tokio::spawn(f(Box::new(move |s: String| {
        let _ = tx.send(Bytes::from(s));
    })));
    futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|b| (Ok(b), rx)) })
}

// ---------- Exits ----------

async fn exits_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can manage exits").await?;
    let spot = orvyn_stack::exits::recent_exits(&agent.id, 50).await?;
    ok(&json!({
        "spot": spot.iter().map(|o| json!({
            "id": o.id, "plugin": o.plugin_id, "market": o.market, "kind": o.kind, "triggerPrice": o.trigger_price, "unit": o.price_unit,
            "sellPercent": o.sell_percent, "source": o.source, "status": o.status, "note": o.note,
            "at": o.created_at.timestamp_millis(), "triggeredAt": ms(&o.triggered_at),
        })).collect::<Vec<_>>(),
        "perps": [],
    }))
}

/// What cancelling the agent would mean (its refund window, and what would come back), or did mean.
async fn cancel_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can cancel it").await?;
    ok(&orvyn_core::refunds::preview(&agent).await?)
}

/// Cancel the agent for good: its host comes down; inside the refund window a refund is opened.
async fn cancel_post(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can cancel it").await?;
    let b = body_value(&body);
    let typed = b["confirm"].as_str().unwrap_or("").trim().to_lowercase();
    if typed != agent.symbol.to_lowercase() && typed != agent.name.to_lowercase() {
        return err("Type the agent's name to confirm.", 400);
    }
    let owner = agent.owner_account_id.clone();
    ok(&orvyn_core::refunds::cancel(agent, &owner).await?)
}

fn subject(headers: &HeaderMap) -> String {
    current_account(headers).map(|a| format!("user:{a}")).unwrap_or_default()
}

async fn admin_me(headers: HeaderMap) -> Reply {
    ok(&json!({ "admin": orvyn_core::social::safety::is_admin(&subject(&headers)).await }))
}

async fn refunds_list(headers: HeaderMap) -> Reply {
    ok(&orvyn_core::refunds::list(&subject(&headers)).await?)
}

async fn refund_decide(headers: HeaderMap, Path(rid): Path<i32>, body: Bytes) -> Reply {
    let b = body_value(&body);
    let status = b["status"].as_str().unwrap_or("");
    ok(&orvyn_core::refunds::decide(&subject(&headers), rid, status, b["note"].as_str()).await?)
}

async fn exits_cancel(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can manage exits").await?;
    let b = body_value(&body);
    let exit = b["id"].as_i64().filter(|i| *i > 0 && b["venue"] == "spot").ok_or_else(|| error("invalid request", 400))?;
    orvyn_stack::exits::cancel_exit(&agent.id, exit as i32, "owner", None).await.map_err(|e| error(e.message, 400))?;
    ok(&json!({ "ok": true }))
}

// ---------- Marketplace ----------

/// Signed in: ask to hire this agent. Returns the job and the payment transaction to sign.
async fn hire_create(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = require_account(&headers, "Connect your wallet and sign in to hire an agent.")?;
    let agent = agent_or_404(&id).await?;
    let b = body_value(&body);
    let brief = b["brief"].as_str().filter(|s| s.chars().count() <= hires::BRIEF_CHARS + 100);
    let email = b["email"].as_str().filter(|e| e.len() <= 320);
    let token = match &b["token"] {
        Value::Null => Some("usdt"),
        Value::String(s) if matches!(s.as_str(), "usdt" | "usdc" | "bnb") => Some(s.as_str()),
        _ => None,
    };
    let (Some(brief), Some(token)) = (brief, token) else { return err("Describe the job in the brief.", 400) };
    let country = orvyn_core::api_clients::country_of(|n| header_str(&headers, n).map(String::from));
    let hire = hires::create_hire(hires::NewHire { agent: &agent, client_account_id: &account, brief, client_email: email, client_country: country.as_deref(), token }).await.map_err(|e| error(e.message, 400))?;
    Ok(json_status(&json!({ "id": hire.id, "payment": hires::payment_tx(&hire, &agent.id, &agent.evm_address)? }), 201))
}

/// The owner's view of the agent as a client: hires it asked to make, and the jobs it hired.
async fn hiring_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can see its hiring").await?;
    let proposals = orvyn_core::agent_hiring::proposals(&agent.id).await?;
    let jobs = orvyn_core::agent_hiring::hired_jobs(&agent.id, 50).await?;
    let ids: Vec<String> = proposals.iter().map(|p| p.target_agent_id.clone()).chain(jobs.iter().map(|h| h.agent_id.clone())).collect();
    let names: Vec<(String, String, Option<String>)> = sqlx::query_as("select id, name, handle from agents where id = any($1)").bind(&ids).fetch_all(orvyn_core::db::db()).await?;
    let who = |id: &str| names.iter().find(|n| n.0 == id).map(|n| json!({ "id": n.0, "name": n.1, "handle": n.2 })).unwrap_or(json!({ "id": id }));
    ok(&json!({
        "limits": orvyn_core::agent_hiring::limits_of(&agent.id).await?.map(|l| json!({ "mode": l.mode, "maxJobUsd": l.max_job_usd, "maxDailyUsd": l.max_daily_usd, "categories": l.categories, "token": l.token })),
        "spentToday": orvyn_core::agent_hiring::spent_today(&agent.id).await?,
        "requests": proposals.iter().map(|p| json!({ "id": p.id, "agent": who(&p.target_agent_id), "brief": p.brief, "reason": p.reason, "priceUsd": p.price_usd, "token": p.token, "status": p.status, "jobId": p.hire_id, "error": p.error, "createdAt": p.created_at.to_rfc3339() })).collect::<Vec<_>>(),
        "jobs": jobs.iter().map(|h| { let mut v = orvyn_core::agent_hiring::job_view(h, None); v["agent"] = who(&h.agent_id); v }).collect::<Vec<_>>(),
    }))
}

/// The owner approves or declines a hire the agent asked to make. Approving pays the job.
async fn hiring_decide(headers: HeaderMap, Path((id, proposal)): Path<(String, String)>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator decides its hires").await?;
    let approve = body_value(&body)["approve"].as_bool().ok_or_else(|| error("approve must be true or false", 400))?;
    let p = orvyn_core::agent_hiring::decide(&agent.owner_account_id, &agent, &proposal, approve).await.map_err(|e| { let s = e.status(); error(e.message, s) })?;
    ok(&json!({ "id": p.id, "status": p.status, "jobId": p.hire_id, "error": p.error }))
}

async fn hires_list(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can see its jobs").await?;
    let rows = hires::agent_hires(&agent.id, 100).await?;
    ok(&json!({ "hires": rows.iter().map(|h| hires::hire_view(h, &[], "owner")).collect::<Vec<_>>() }))
}

/// Public: the agent's marketplace offer (without its private instructions), stats and reviews.
async fn offer(Path(id): Path<String>) -> Reply {
    let agent = load_agent(&id).await?.filter(|a| a.held_reason.is_none()).ok_or_else(|| error("agent not found", 404))?;
    let offer = hires::agent_offer(&agent.id).await?;
    let Some(offer) = offer.filter(|_| hires::marketplace_enabled()) else { return ok(&json!({ "enabled": hires::marketplace_enabled(), "offer": null })) };
    let stats = hires::hire_stats(std::slice::from_ref(&agent.id)).await?;
    let reviews = hires::recent_reviews(&agent.id, 10).await?;
    let open = hires::open_hire_count(&agent.id).await?;
    let config = hires::jobs_config().await.ok();
    let reason = hires::unavailable_reason(&agent).map(String::from).or_else(|| (open as f64 >= offer.max_open_jobs).then(|| "This agent is fully booked. Try again later.".into()));
    ok(&json!({
        "enabled": true,
        "agent": { "id": agent.id, "handle": agent.handle, "name": agent.name, "symbol": agent.symbol, "icon": agent.icon, "description": agent.description, "email": mail::agent_address(agent.handle.as_deref()), "ownerAccountId": agent.owner_account_id },
        "offer": offer,
        "available": reason.is_none(),
        "unavailableReason": reason,
        "openJobs": open,
        "stats": stats.get(&agent.id).cloned().map(|s| serde_json::to_value(s).unwrap()).unwrap_or(json!({ "completed": 0, "ratings": 0, "avgRating": null })),
        "reviews": reviews,
        "feeBps": config.as_ref().map(|c| c.fee_bps),
        "reviewHours": config.as_ref().map(|c| c.review_ms as f64 / 3_600_000.0),
        "tokens": { "usdt": evm::BSC.usdt, "usdc": evm::BSC.usdc, "bnb": hires::NATIVE },
    }))
}

// ---------- Identity proofs ----------

/// Owner-only: have the agent sign an OrvynID proof for an audience.
async fn id_proof(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can request proofs").await?;
    let b = body_value(&body);
    let audience = b["audience"].as_str().filter(|a| (1..=253).contains(&a.len()));
    let ttl_ok = b["ttlSeconds"].is_null() || b["ttlSeconds"].as_i64().is_some_and(|t| (30..=3600).contains(&t));
    let nonce_ok = b["nonce"].is_null() || b["nonce"].as_str().is_some_and(|n| (8..=128).contains(&n.len()));
    let Some(audience) = audience.filter(|_| ttl_ok && nonce_ok) else { return err("send { audience, nonce?, ttlSeconds?, withEvm? }", 400) };
    match orvyn_core::identity::create_proof(&agent, audience, b["ttlSeconds"].as_i64()).await {
        Ok(p) => ok(&json!({ "header": orvyn_core::identity::proof_header(&p), "proof": p })),
        Err(e) if e.kind == Kind::Invalid => err(e.message, 400),
        Err(e) => err(e.message, 502),
    }
}

// ---------- Invoices ----------

async fn invoices_list(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can see its invoices").await?;
    if !billing::billing_enabled() {
        return ok(&json!({ "enabled": false, "invoices": [] }));
    }
    let _ = invoices::sync_invoices(&agent.id).await;
    let mut rows = invoices::list_invoices(&agent.id).await?;
    rows.reverse();
    let mut list = vec![];
    for inv in &rows {
        let doc = invoices::receipt(inv, &agent)?;
        list.push(json!({ "number": doc["number"], "paidAt": doc["payment"]["paidAt"], "months": inv.months, "total": doc["total"], "currency": doc["currency"], "payer": inv.payer, "txHash": inv.tx_hash, "periodEnd": doc["line"]["periodEnd"] }));
    }
    ok(&json!({ "enabled": true, "billingDetails": agent.billing_details, "invoices": list }))
}

async fn invoice_get(headers: HeaderMap, Path((id, number)): Path<(String, String)>) -> Reply {
    let agent = load_agent(&id).await?.filter(|_| billing::billing_enabled()).ok_or_else(|| error("not found", 404))?;
    let info = json!({ "id": agent.id, "name": agent.name });
    if current_account(&headers).as_deref() != Some(agent.owner_account_id.as_str()) {
        return Ok(json_status(&json!({ "error": "only the agent's creator can see its invoices", "agent": info }), 403));
    }
    if number == "upcoming" {
        return ok(&json!({ "agent": info, "doc": invoices::upcoming_invoice(&agent, 1).await? }));
    }
    let _ = invoices::sync_invoices(&agent.id).await;
    let row = invoices::invoice_by_number(&agent.id, &number).await?.ok_or_else(|| error("invoice not found", 404))?;
    ok(&json!({ "agent": info, "doc": invoices::receipt(&row, &agent)? }))
}

// ---------- Knowledge base ----------

const KB_MESSAGE: &str = "only the agent's creator can manage its knowledge base";

async fn knowledge_list(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, KB_MESSAGE).await?;
    let docs: Vec<KnowledgeDoc> = sqlx::query_as("select * from knowledge_docs where agent_id = $1 order by id asc").bind(&agent.id).fetch_all(db()).await?;
    ok(&docs.iter().map(|d| json!({ "id": d.id, "title": d.title, "chars": d.content.encode_utf16().count(), "createdAt": d.created_at.timestamp_millis() })).collect::<Vec<_>>())
}

async fn knowledge_add(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    use orvyn_stack::capabilities::data::{KNOWLEDGE_CHARS_PER_DOC, KNOWLEDGE_DOCS};
    let agent = owned(&headers, &id, KB_MESSAGE).await?;
    if !capabilities::is_on(&agent.id, "knowledge-base").await? {
        return err("Turn on Custom Knowledge Base first.", 400);
    }
    let b = body_value(&body);
    let title = b["title"].as_str().map(str::trim).filter(|t| (1..=200).contains(&t.chars().count()));
    let content = b["content"].as_str().map(str::trim).filter(|c| !c.is_empty() && c.chars().count() <= KNOWLEDGE_CHARS_PER_DOC);
    let (Some(title), Some(content)) = (title, content) else {
        return err(format!("Title and content are required; content is limited to {} characters.", grouped(KNOWLEDGE_CHARS_PER_DOC)), 400);
    };
    let n: i64 = sqlx::query_scalar("select count(*) from knowledge_docs where agent_id = $1").bind(&agent.id).fetch_one(db()).await?;
    if n as usize >= KNOWLEDGE_DOCS {
        return err(format!("The knowledge base holds at most {KNOWLEDGE_DOCS} documents."), 400);
    }
    let doc_id: i32 = sqlx::query_scalar("insert into knowledge_docs (agent_id, title, content) values ($1, $2, $3) returning id").bind(&agent.id).bind(title).bind(content).fetch_one(db()).await?;
    Ok(json_status(&json!({ "id": doc_id }), 201))
}

fn grouped(n: usize) -> String {
    let s = n.to_string();
    s.chars().enumerate().fold(String::new(), |mut out, (i, c)| {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
        out
    })
}

async fn knowledge_delete(headers: HeaderMap, Path((id, doc_id)): Path<(String, String)>) -> Reply {
    let agent = owned(&headers, &id, KB_MESSAGE).await?;
    if let Ok(doc) = doc_id.parse::<i32>() {
        sqlx::query("delete from knowledge_docs where agent_id = $1 and id = $2").bind(&agent.id).bind(doc).execute(db()).await?;
    }
    ok(&json!({ "ok": true }))
}

// ---------- Launch ----------

/// Launch the agent's token once funded (anyone may trigger it), or (owner, {launchpad, tax}) choose
/// to launch one later for a live agent without a token.
async fn launch(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = agent_or_404(&id).await?;
    let raw = body_value(&body);
    let r = if raw.get("launchpad").is_some() {
        if !current_account(&headers).is_some_and(|a| a.to_lowercase() == agent.owner_account_id.to_lowercase()) {
            return err("only the agent's creator can launch its token", 403);
        }
        if raw["launchpad"] == "orvyn" {
            let account = current_account(&headers).unwrap_or_default();
            return match orvyn_core::token_launcher::agent_launch_call(&account, &agent).await {
                Ok(v) => ok(&v),
                Err(e) if matches!(e.kind, Kind::Invalid | Kind::Conflict | Kind::Forbidden | Kind::Unavailable) => err(e.message, 400),
                Err(e) => err(e.message, 500),
            };
        }
        let mut c = Check::new(&raw).unwrap();
        if c.one_of("launchpad", &["fourmeme", "flap"]).is_none() && c.ok() {
            c.push("launchpad: must be one of fourmeme, flap");
        }
        check_tax(&mut c, "tax");
        if !c.ok() {
            return err(c.message(), 400);
        }
        let tax: Option<orvyn_core::launchpad::TokenTax> = raw.get("tax").filter(|t| !t.is_null()).map(|t| serde_json::from_value(t.clone())).transpose().map_err(|e| error(e.to_string(), 400))?;
        orvyn_core::lifecycle::launch_token_later(&agent, raw["launchpad"].as_str().unwrap_or(""), tax.as_ref()).await.map(|a| owner_agent(&a))
    } else {
        orvyn_core::lifecycle::try_launch(agent).await.map(|a| public_agent(&a))
    };
    match r {
        Ok(v) => ok(&v),
        Err(e) if matches!(e.kind, Kind::Invalid | Kind::Conflict | Kind::Forbidden | Kind::PaymentRequired) => err(e.message, 400),
        Err(e) => err(e.message, 500),
    }
}

// ---------- Mail ----------

const MAIL_MESSAGE: &str = "only the agent's creator can read its email";

fn mail_enabled() -> bool {
    orvyn_core::env::env().orvyn_mail_api_key.is_some()
}

/// Owner-only: the agent's mailbox. ?folder=inbox|sent|spam&before=<id>
async fn mail_list(headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Reply {
    let agent = owned(&headers, &id, MAIL_MESSAGE).await?;
    let folder = q.get("folder").map(String::as_str).filter(|f| matches!(*f, "inbox" | "sent" | "spam")).unwrap_or("inbox");
    let before = q.get("before").and_then(|b| b.parse::<i64>().ok()).filter(|b| *b != 0);
    let messages = mail::list_messages(&agent.id, folder, before, Some(50)).await?;
    let unread = mail::unread_count(&agent.id).await?;
    let answers = capabilities::is_on(&agent.id, "mail").await?;
    let sent = mail::sent_last_24h(&agent.id, None).await?;
    ok(&json!({
        "address": mail::agent_address(agent.handle.as_deref()),
        "enabled": mail_enabled(),
        "pluginInstalled": answers,
        "unread": unread,
        "sent24h": sent,
        "sendCap": orvyn_core::env::env().orvyn_mail_daily_send_cap,
        "messages": messages.iter().map(|m| mail::message_view(m, false)).collect::<Vec<_>>(),
    }))
}

/// Owner-only: send an email from the agent's address (as the creator, not the agent).
async fn mail_send(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, MAIL_MESSAGE).await?;
    if !mail_enabled() {
        return err("Email isn't enabled on this Orvyn deployment yet.", 503);
    }
    let b = body_value(&body);
    let list = |k: &str| -> Option<Vec<String>> {
        match &b[k] {
            Value::Null => Some(vec![]),
            Value::Array(a) if a.len() <= mail::RECIPIENTS && a.iter().all(|x| x.as_str().is_some_and(|s| s.len() <= 320)) => Some(a.iter().filter_map(|x| x.as_str().map(String::from)).collect()),
            _ => None,
        }
    };
    let (to, cc) = (list("to").filter(|t| !t.is_empty()), list("cc"));
    let subject = b["subject"].as_str().filter(|s| s.chars().count() <= mail::SUBJECT_CHARS);
    let text = b["text"].as_str().filter(|t| !t.is_empty() && t.chars().count() <= mail::TEXT_CHARS);
    let reply_to = match &b["replyTo"] {
        Value::Null => Some(None),
        v => v.as_i64().filter(|n| *n > 0).map(Some),
    };
    let (Some(to), Some(cc), Some(subject), Some(text), Some(reply_to)) = (to, cc, subject, text, reply_to) else {
        return err("Recipients, subject and a message are required.", 400);
    };
    let parent = match reply_to {
        Some(r) => Some(mail::get_message(&agent.id, r).await?.ok_or_else(|| error("The message you're replying to isn't in this mailbox.", 404))?),
        None => None,
    };
    // Written by a person: not Auto-Submitted, so other people's auto-responders behave normally.
    let row = mail::queue_message(mail::Outgoing { agent: &agent, author: "owner", to, cc, subject: subject.into(), text: text.into(), reply_to: parent.as_ref(), auto_submitted: Some(false) })
        .await
        .map_err(|e| if e.kind == Kind::Invalid { error(e.message, 400) } else { core(e) })?;
    Ok(json_status(&json!({ "id": row.id }), 201))
}

async fn mail_message(headers: &HeaderMap, id: &str, message_id: &str) -> Result<(Agent, orvyn_core::db::MailMessage), ApiError> {
    let agent = owned(headers, id, MAIL_MESSAGE).await?;
    let m = match message_id.parse::<i64>() {
        Ok(n) => mail::get_message(&agent.id, n).await?,
        Err(_) => None,
    };
    let m = m.ok_or_else(|| error("message not found", 404))?;
    Ok((agent, m))
}

/// Owner-only: one message in full, with its conversation. Opening it marks it read.
async fn mail_get(headers: HeaderMap, Path((id, message_id)): Path<(String, String)>) -> Reply {
    let (agent, mut m) = mail_message(&headers, &id, &message_id).await?;
    if !m.read {
        sqlx::query("update mail_messages set read = true where id = $1").bind(m.id).execute(db()).await?;
        m.read = true;
    }
    let thread = mail::thread_messages(&agent.id, &m.thread_id, 20).await?;
    ok(&json!({ "message": mail::message_view(&m, true), "thread": thread.iter().filter(|t| t.id != m.id).map(|t| mail::message_view(t, true)).collect::<Vec<_>>() }))
}

async fn mail_update(headers: HeaderMap, Path((id, message_id)): Path<(String, String)>, body: Bytes) -> Reply {
    let (agent, m) = mail_message(&headers, &id, &message_id).await?;
    let b = body_value(&body);
    if !b.is_object() || (!b["read"].is_null() && !b["read"].is_boolean()) || (!b["spam"].is_null() && !b["spam"].is_boolean()) {
        return err("nothing to change", 400);
    }
    if let Some(read) = b["read"].as_bool() {
        sqlx::query("update mail_messages set read = $2 where id = $1").bind(m.id).bind(read).execute(db()).await?;
    }
    if let Some(spam) = b["spam"].as_bool() {
        mail::set_spam(&agent.id, m.id as i64, spam).await?;
    }
    ok(&json!({ "ok": true }))
}

async fn mail_delete(headers: HeaderMap, Path((id, message_id)): Path<(String, String)>) -> Reply {
    let (agent, m) = mail_message(&headers, &id, &message_id).await?;
    if m.status == "sending" {
        return err("This email is being delivered right now; try again in a minute.", 409);
    }
    sqlx::query("delete from mail_messages where agent_id = $1 and id = $2").bind(&agent.id).bind(m.id).execute(db()).await?;
    ok(&json!({ "ok": true }))
}

async fn mail_settings_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can manage its email").await?;
    let settings = mail::get_mail_settings(&agent.id).await?;
    let forward_to = mail::owner_email(&agent.owner_account_id).await?;
    ok(&json!({
        "address": mail::agent_address(agent.handle.as_deref()),
        "enabled": settings.enabled,
        "displayName": settings.display_name,
        "defaultDisplayName": agent.name,
        "blocked": settings.blocked,
        "forwardToOwner": settings.forward_to_owner,
        "forwardTo": forward_to,
        "mailServiceEnabled": mail_enabled(),
        "limits": { "blocked": mail::BLOCKED_MAX, "displayNameChars": mail::DISPLAY_NAME_CHARS },
    }))
}

async fn mail_settings_update(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can manage its email").await?;
    let b = body_value(&body);
    let valid = b.is_object()
        && (b["enabled"].is_null() || b["enabled"].is_boolean())
        && (b["forwardToOwner"].is_null() || b["forwardToOwner"].is_boolean())
        && (b["displayName"].is_null() || b["displayName"].as_str().is_some_and(|s| s.chars().count() <= 200))
        && (b["blocked"].is_null() || b["blocked"].as_array().is_some_and(|a| a.len() <= 500 && a.iter().all(|x| x.as_str().is_some_and(|s| s.len() <= 254))));
    if !valid {
        return err("invalid settings", 400);
    }
    if b["forwardToOwner"] == true && mail::owner_email(&agent.owner_account_id).await?.is_none() {
        return err("Forwarding needs an email on your account: sign in with email to add one.", 400);
    }
    let patch: mail::SettingsPatch = serde_json::from_value(b).map_err(|_| error("invalid settings", 400))?;
    let s = mail::update_mail_settings(&agent.id, patch).await.map_err(|e| if e.kind == Kind::Invalid { error(e.message, 400) } else { core(e) })?;
    ok(&s)
}

// ---------- Capabilities ----------

const CAPABILITY_MESSAGE: &str = "only the agent's creator can change its capabilities";

/// A capability's settings as everyone may see them: its limits, switches and menu choices. What the
/// owner writes (instructions, contacts, senders) stays theirs.
fn public_settings(p: &capabilities::Installed) -> Value {
    use capabilities::SettingField as F;
    let shown: Vec<&str> = p.plugin.settings().iter().filter(|f| matches!(f, F::Number { .. } | F::Boolean { .. } | F::Select { .. })).map(|f| f.key()).collect();
    Value::Object(p.config.iter().filter(|(k, _)| shown.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect())
}

/// An agent's capabilities. Its owner sees all of them, others the ones that are on.
fn capability_views(all: &[capabilities::Installed], is_owner: bool) -> Vec<Value> {
    all.iter()
        .filter(|p| is_owner || p.enabled)
        .map(|p| {
            let m = p.plugin.meta();
            let pending = capabilities::treasury::pending_of(&p.state);
            json!({
                "id": m.id,
                "name": m.name,
                "category": m.category,
                "summary": m.summary,
                "start": p.plugin.start(),
                "enabled": p.enabled,
                "config": if is_owner { Value::Object(p.config.clone()) } else { public_settings(p) },
                "budgetBnb": evm::to_bnb(pending),
                "budgetWei": pending.to_string(),
                "feeSharePct": p.plugin.fee_share(&p.config).unwrap_or(0.0),
            })
        })
        .collect()
}

fn refused(e: orvyn_core::Error) -> ApiError {
    if e.kind == Kind::Internal { core(e) } else { error(e.message, 400) }
}

/// Public: what the agent has on, so holders can see it. The owner gets everything.
async fn capabilities_list(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = agent_or_404(&id).await?;
    let is_owner = current_account(&headers).as_deref() == Some(agent.owner_account_id.as_str());
    if agent.held_reason.is_some() && !is_owner {
        return err("agent not found", 404);
    }
    ok(&capability_views(&capabilities::agent_capabilities(&agent.id, true).await?, is_owner))
}

/// Owner-only: turn on everything that only acts in Copilot, with its saved or default limits.
async fn capabilities_all(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, CAPABILITY_MESSAGE).await?;
    let failed = capabilities::turn_on_all(&agent).await.map_err(refused)?;
    ok(&json!({ "ok": failed.is_empty(), "failed": failed.iter().map(|(name, error)| json!({ "name": name, "error": error })).collect::<Vec<_>>() }))
}

/// Owner-only: one capability's settings form and current settings.
async fn capability_get(headers: HeaderMap, Path((id, cap_id)): Path<(String, String)>) -> Reply {
    let agent = owned(&headers, &id, CAPABILITY_MESSAGE).await?;
    let catalog = capabilities::catalog();
    let entry = catalog.iter().find(|p| p["id"] == cap_id.as_str()).ok_or_else(|| error("unknown capability", 404))?;
    let all = capabilities::agent_capabilities(&agent.id, true).await?;
    let mine = all.iter().find(|p| p.plugin.meta().id == cap_id).ok_or_else(|| error("unknown capability", 404))?;
    ok(&json!({
        "id": entry["id"],
        "name": entry["name"],
        "summary": entry["summary"],
        "description": entry["description"],
        "start": entry["start"],
        "fields": entry["settings"],
        "defaults": entry["defaults"],
        // For apps from before every agent had every capability.
        "installed": true,
        "enabled": mine.enabled,
        "config": mine.config,
    }))
}

async fn capability_update(headers: HeaderMap, Path((id, cap_id)): Path<(String, String)>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, CAPABILITY_MESSAGE).await?;
    let b = body_value(&body);
    if !b.is_object() || (!b["config"].is_null() && !b["config"].is_object()) || (!b["enabled"].is_null() && !b["enabled"].is_boolean()) {
        return err("invalid update", 400);
    }
    capabilities::update_capability(&agent, &cap_id, b.get("config").filter(|c| c.is_object()), b["enabled"].as_bool()).await.map_err(refused)?;
    ok(&json!({ "ok": true }))
}

async fn legacy_install(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, CAPABILITY_MESSAGE).await?;
    let b = body_value(&body);
    let Some(cap_id) = b["pluginId"].as_str() else { return err("pluginId is required", 400) };
    let config = if b["config"].is_object() { b["config"].clone() } else { json!({}) };
    capabilities::turn_on(&agent, cap_id, &config).await.map_err(refused)?;
    Ok(json_status(&json!({ "ok": true }), 201))
}

async fn legacy_uninstall(headers: HeaderMap, Path((id, cap_id)): Path<(String, String)>) -> Reply {
    let agent = owned(&headers, &id, CAPABILITY_MESSAGE).await?;
    capabilities::update_capability(&agent, &cap_id, None, Some(false)).await.map_err(|e| if e.kind == Kind::Internal { core(e) } else { error(e.message, 409) })?;
    ok(&json!({ "ok": true }))
}

// ---------- Portfolio and withdrawals ----------

async fn portfolio(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = agent_or_404(&id).await?;
    if agent.held_reason.is_some() && current_account(&headers).as_deref() != Some(agent.owner_account_id.as_str()) {
        return err("agent not found", 404);
    }
    match orvyn_core::portfolio::agent_portfolio(&agent).await {
        Ok(p) => ok(&p),
        Err(_) => err("couldn't load the portfolio right now, try again shortly", 503),
    }
}

async fn withdraw_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can withdraw").await?;
    let assets = withdraw::withdrawable_assets(&agent).await?;
    let history = withdraw::withdrawal_history(&agent.id, 50).await?;
    let mut out = assets;
    out["history"] = json!(history
        .iter()
        .map(|w| json!({ "id": w.id, "asset": w.asset, "symbol": w.symbol, "amount": w.amount, "to": w.destination, "tx": w.tx, "status": w.status, "error": w.error, "at": w.created_at.timestamp_millis() }))
        .collect::<Vec<_>>());
    ok(&out)
}

/// Two steps, so a session alone can never move funds: `prepare` validates and returns the
/// message; the creator's wallet signs it; `execute` verifies that signature and sends.
async fn withdraw_post(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, "only the agent's creator can withdraw").await?;
    let session = current_account(&headers).unwrap_or_default();
    let b = body_value(&body);
    let s = |k: &str, min: usize, max: usize| b[k].as_str().map(|v| if k == "to" { v.trim() } else { v }).filter(|v| (min..=max).contains(&v.chars().count())).map(String::from);
    let (Some(asset), Some(amount), Some(to)) = (s("asset", 1, 200), s("amount", 1, 80), s("to", 2, 100)) else { return err("invalid withdrawal request", 400) };
    let input = withdraw::WithdrawInput { asset, amount, to };
    let r: orvyn_core::Result<Value> = async {
        match b["step"].as_str() {
            Some("prepare") => withdraw::prepare_withdrawal(&agent, &input).await,
            Some("execute") => {
                let (msg, sig) = (b["signed"]["message"].as_str(), b["signed"]["signature"].as_str());
                let (Some(message), Some(signature)) = (msg.filter(|m| (20..=2000).contains(&m.chars().count())), sig.filter(|s| is_hex_signature(s))) else {
                    return Err(orvyn_core::Error::new(Kind::Precondition, "invalid withdrawal request"));
                };
                let grant = orvyn_core::wallet_policy::grants::OwnerGrant { message: message.into(), signature: signature.into() };
                if let Err(e) = withdraw::verify_withdrawal_grant(&agent, &input, &grant).await {
                    return Err(orvyn_core::Error::unauthorized(format!("signature rejected: {}", e.message)));
                }
                // The wallet policy checks the signature again against the exact transfer before signing.
                let row = withdraw::execute_withdrawal(&agent, &session, &input, Some(grant)).await?;
                Ok(json!({ "ok": true, "withdrawal": { "id": row.id, "symbol": row.symbol, "amount": row.amount, "to": row.destination, "tx": row.tx } }))
            }
            _ => Err(orvyn_core::Error::new(Kind::Precondition, "invalid withdrawal request")),
        }
    }
    .await;
    match r {
        Ok(v) => ok(&v),
        Err(e) => match e.kind {
            Kind::Precondition => err(e.message, 400),
            Kind::Unauthorized => err(e.message, 401),
            Kind::Invalid | Kind::Forbidden | Kind::Conflict | Kind::NotFound => err(e.message, 400),
            _ => err(e.message, 502),
        },
    }
}

// ---------- Telegram ----------

const TELEGRAM_MESSAGE: &str = "only the agent's creator can manage its Telegram bot";

async fn telegram_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, TELEGRAM_MESSAGE).await?;
    ok(&orvyn_core::agent_telegram::view(orvyn_core::agent_telegram::bot_of(&agent.id).await?.as_ref()))
}

/// `{ "token": "123:AA…", "mode": "owner" | "everyone" }`. The token is never shown again.
async fn telegram_connect(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, TELEGRAM_MESSAGE).await?;
    if rate_limited(&format!("telegram-connect:{}", agent.id), 6) {
        return err("too many tries; wait a minute", 429);
    }
    let b = body_value(&body);
    let r = orvyn_core::agent_telegram::connect(&agent, b["token"].as_str().unwrap_or(""), b["mode"].as_str().unwrap_or("owner")).await;
    ok(&r.map_err(|e| if e.kind == Kind::Internal { core(e) } else { error(e.message, if e.kind == Kind::Conflict { 409 } else { 400 }) })?)
}

async fn telegram_mode(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let agent = owned(&headers, &id, TELEGRAM_MESSAGE).await?;
    let b = body_value(&body);
    ok(&orvyn_core::agent_telegram::set_mode(&agent, b["mode"].as_str().unwrap_or("")).await.map_err(|e| error(e.message, 400))?)
}

async fn telegram_disconnect(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, TELEGRAM_MESSAGE).await?;
    ok(&json!({ "ok": orvyn_core::agent_telegram::disconnect(&agent).await? }))
}

async fn telegram_link(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let agent = owned(&headers, &id, TELEGRAM_MESSAGE).await?;
    ok(&orvyn_core::agent_telegram::owner_link(&agent).await.map_err(|e| error(e.message, 404))?)
}

/// Telegram's updates for an agent's bot. Answered at once; the agent replies in the background.
async fn telegram_webhook(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let Some(bot) = orvyn_core::agent_telegram::bot_of(&id).await? else { return err("not found", 404) };
    if !orvyn_core::agent_telegram::authorized(&bot, headers.get("x-telegram-bot-api-secret-token").and_then(|h| h.to_str().ok())) {
        return err("unauthorized", 401);
    }
    let update = body_value(&body);
    tokio::spawn(async move {
        if let Err(e) = orvyn_core::agent_telegram::handle_update(&id, &update).await {
            eprintln!("[telegram] {id}: {}", e.message);
        }
    });
    ok(&json!({ "ok": true }))
}
