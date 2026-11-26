//! The agent directory, the landing's live data and pricing, handles, the marketplace listing, and
//! a signed-in person's agents and combined inbox.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::Router;
use orvyn_core::db::{db, Agent, MailMessage};
use orvyn_core::views::owner_agent;
use orvyn_core::{billing, bliss, evm, hires, mail, tiers};
use serde_json::{json, Value};

use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/directory", get(directory))
        .route("/api/directory/handles", get(directory_handles))
        .route("/api/v1/site", get(site))
        .route("/api/handles/{handle}", get(handle))
        .route("/api/marketplace", get(marketplace))
        .route("/api/me/agents", get(my_agents))
        .route("/api/me/mail", get(my_mail))
}

type Q = Query<HashMap<String, String>>;

// ---------- Agent cards ----------

/// Token stats are shared by the landing and directory; cached for a minute per token.
static STATS: LazyLock<Mutex<HashMap<String, (Instant, Option<Value>)>>> = LazyLock::new(Default::default);

async fn token_stats(agent: &Agent) -> Option<Value> {
    let key = agent.token_address.clone()?;
    if let Some((at, v)) = STATS.lock().unwrap().get(&key).cloned() {
        if at.elapsed() < Duration::from_secs(60) {
            return v;
        }
    }
    let v = orvyn_core::launchpad::token_stats(agent).await.ok().flatten();
    STATS.lock().unwrap().insert(key, (Instant::now(), v.clone()));
    v
}

pub struct Card {
    pub agent: Agent,
    pub stats: Option<Value>,
    pub capabilities: Vec<String>,
}

pub async fn load_agent_cards(limit: i64) -> Result<Vec<Card>, ApiError> {
    // Agents paused by Orvyn are hidden until released.
    let rows: Vec<Agent> = sqlx::query_as("select * from agents where held_reason is null order by created_at desc limit $1").bind(limit).fetch_all(db()).await?;
    if rows.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let installed: Vec<(String, String, bool)> = sqlx::query_as("select agent_id, plugin_id, enabled from agent_plugins where agent_id = any($1) order by created_at, plugin_id").bind(&ids).fetch_all(db()).await?;
    let catalog = bliss::bliss_catalog();
    let mut capabilities: HashMap<String, Vec<String>> = HashMap::new();
    for (agent_id, plugin_id, enabled) in installed {
        if let Some(p) = catalog.iter().find(|p| p["id"] == plugin_id.as_str()) {
            if p["category"] == "capability" && enabled {
                capabilities.entry(agent_id).or_default().push(p["name"].as_str().unwrap_or("").to_string());
            }
        }
    }
    let stats = futures_util::future::join_all(rows.iter().map(token_stats)).await;
    Ok(rows.into_iter().zip(stats).map(|(agent, stats)| Card { capabilities: capabilities.remove(&agent.id).unwrap_or_default(), agent, stats }).collect())
}

fn stat(stats: &Option<Value>, key: &str) -> Value {
    stats.as_ref().map(|s| s[key].clone()).unwrap_or(Value::Null)
}

/// An agent card for browsers: public fields only.
pub fn public_card(c: &Card) -> Value {
    let a = &c.agent;
    json!({
        "id": a.id,
        "handle": a.handle,
        "name": a.name,
        "symbol": a.symbol,
        "hasToken": a.launchpad != "none",
        "icon": a.icon,
        "description": a.description,
        "status": a.status,
        "autopilot": a.autopilot_enabled,
        "capabilities": c.capabilities,
        "tier": a.tier,
        "environment": orvyn_core::environment::describe_environment(&orvyn_core::environment::environment_of_agent(a)),
        "priceUsd": stat(&c.stats, "priceUsd"),
        "marketCapUsd": stat(&c.stats, "marketCapUsd"),
        "change24h": stat(&c.stats, "change24hPct"),
    })
}

/// Headline numbers for the landing, from live agents only.
pub fn platform_stats(cards: &[Card]) -> Value {
    let live: Vec<&Card> = cards.iter().filter(|c| c.agent.status == "live").collect();
    let sum = |k: &str| live.iter().map(|c| c.stats.as_ref().and_then(|s| s[k].as_f64()).unwrap_or(0.0)).sum::<f64>();
    json!({
        "agents": live.len(),
        "premiumAgents": live.iter().filter(|c| orvyn_core::agentid::is_premium(&c.agent)).count(),
        "marketCapUsd": sum("marketCapUsd"),
        "volume24hUsd": sum("volume24hUsd"),
        "liquidityUsd": sum("liquidityUsd"),
    })
}

// ---------- Pricing ----------

static PRICING: LazyLock<Mutex<Option<(Instant, Value)>>> = LazyLock::new(Default::default);

fn units(v: Option<&String>) -> Option<f64> {
    let v: alloy::primitives::U256 = v?.parse().ok()?;
    Some((v / alloy::primitives::U256::from(10u64).pow(alloy::primitives::U256::from(12))).to::<u128>() as f64 / 1e6)
}

/// What Orvyn charges, from the registry's hosting prices per tier (launch prices until it's deployed).
pub async fn pricing() -> Value {
    if let Some((at, v)) = PRICING.lock().unwrap().clone() {
        if at.elapsed() < Duration::from_secs(300) {
            return v;
        }
    }
    let basic_usd: f64 = std::env::var("ORVYN_MONTHLY_PRICE_USD").ok().and_then(|v| v.parse().ok()).unwrap_or(tiers::Tier::Basic.spec().usd as f64);
    let mut list: Vec<Value> = tiers::TIER_ORDER
        .iter()
        .map(|t| {
            let s = t.spec();
            json!({
                "id": t.as_str(),
                "name": s.name,
                "monthlyUsd": basic_usd * s.bps as f64 / 10_000.0,
                "monthlyBnb": null,
                "summary": s.summary,
                "runtime": { "vcpu": s.runtime.vcpu, "memoryGb": s.runtime.memory_gb },
                "studio": { "renderers": s.studio.renderers, "workers": s.studio.workers, "maxVideoSeconds": s.studio.max_video_seconds },
                "categories": tiers::categories_for(*t).iter().map(|c| c.name).collect::<Vec<_>>(),
            })
        })
        .collect();
    if billing::billing_enabled() {
        if let Ok(config) = billing::registry_config().await {
            let token = |k: &str| config.tokens[k].as_str().map(str::to_lowercase).unwrap_or_default();
            for t in list.iter_mut() {
                if let Some(p) = config.tier_prices.get(t["id"].as_str().unwrap_or("")) {
                    let find = |k: &str| p.iter().find(|(addr, _)| addr.to_lowercase() == token(k)).map(|(_, v)| v);
                    t["monthlyUsd"] = json!(units(find("usdt").or_else(|| find("usdc"))));
                    t["monthlyBnb"] = json!(units(find("bnb")));
                }
            }
        }
    }
    let basic = list[0].clone();
    let v = json!({
        "monthlyUsd": if basic["monthlyUsd"].is_null() { json!(basic_usd) } else { basic["monthlyUsd"].clone() },
        "monthlyBnb": basic["monthlyBnb"],
        "tiers": list,
        "binancePay": orvyn_core::binancepay::binance_pay_enabled(),
        "defaultTokenTaxPct": 1,
    });
    *PRICING.lock().unwrap() = Some((Instant::now(), v.clone()));
    v
}

// ---------- Routes ----------

/// The agent directory for the app: newest first, public fields only.
async fn directory(Query(q): Q) -> Reply {
    let limit = q.get("limit").and_then(|l| l.parse::<f64>().ok()).filter(|l| *l != 0.0).unwrap_or(120.0).clamp(1.0, 200.0) as i64;
    let cards = load_agent_cards(limit).await?;
    Ok(with_headers(json(&json!({ "agents": cards.iter().map(public_card).collect::<Vec<_>>() })), &[("cache-control", "public, s-maxage=15, stale-while-revalidate=60")]))
}

/// Live agents' handles, for the app's sitemap.
async fn directory_handles() -> Reply {
    let rows: Vec<(String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as("select handle, created_at from agents where status = 'live' and handle is not null and held_reason is null limit 45000").fetch_all(db()).await?;
    let list: Vec<Value> = rows.iter().map(|(h, t)| json!({ "handle": h, "createdAt": t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) })).collect();
    Ok(with_headers(json(&json!({ "agents": list })), &[("cache-control", "public, s-maxage=300")]))
}

/// What the landing shows live: pricing, platform totals and the top live agents.
async fn site() -> Reply {
    let cards = load_agent_cards(60).await?;
    let price = pricing().await;
    let mut featured: Vec<&Card> = cards.iter().filter(|c| c.agent.status == "live" && c.stats.is_some()).collect();
    let cap = |c: &Card| c.stats.as_ref().and_then(|s| s["marketCapUsd"].as_f64()).unwrap_or(0.0);
    featured.sort_by(|a, b| cap(b).total_cmp(&cap(a)));
    let featured: Vec<Value> = featured.into_iter().take(3).map(public_card).collect();
    Ok(with_headers(json(&json!({ "pricing": price, "stats": platform_stats(&cards), "featured": featured })), &[("cache-control", "public, s-maxage=60, stale-while-revalidate=300")]))
}

/// Is <handle>.orvyn.cash free? Used by the create form.
async fn handle(Path(handle): Path<String>) -> Reply {
    let handle = handle.to_lowercase();
    if let Some(reason) = orvyn_core::public::validate_handle(&handle) {
        return ok(&json!({ "handle": handle, "available": false, "reason": reason }));
    }
    let available = orvyn_core::public::handle_available(&handle, &[]).await?;
    ok(&json!({ "handle": handle, "available": available, "reason": if available { Value::Null } else { json!("taken") } }))
}

/// Public: every agent offering jobs, with its service, price and track record.
async fn marketplace() -> Reply {
    if !hires::marketplace_enabled() {
        return ok(&json!({ "enabled": false, "listings": [] }));
    }
    let listings = hires::marketplace_listings().await?;
    let config = hires::jobs_config().await.ok();
    let body = json!({ "enabled": true, "feeBps": config.as_ref().map(|c| c.fee_bps), "reviewHours": config.as_ref().map(|c| c.review_ms as f64 / 3_600_000.0), "listings": listings });
    Ok(with_headers(json(&body), &[("cache-control", "public, max-age=30")]))
}

/// Signed in: the agents you created (held ones included), with unread mail and open jobs.
async fn my_agents(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Sign in to see your agents.")?;
    let rows: Vec<Agent> = sqlx::query_as("select * from agents where owner_account_id = $1 order by created_at desc limit 100").bind(&account).fetch_all(db()).await?;
    let ids: Vec<String> = rows.iter().map(|a| a.id.clone()).collect();
    let unread: Vec<(String, i64)> = if ids.is_empty() {
        vec![]
    } else {
        sqlx::query_as("select agent_id, count(*) from mail_messages where agent_id = any($1) and direction = 'in' and status = 'received' and read = false group by agent_id").bind(&ids).fetch_all(db()).await?
    };
    let open = hires::open_hire_counts(&ids).await?;
    let balances = futures_util::future::join_all(rows.iter().map(|a| async move { evm::bnb_balance(&a.evm_address).await.ok().map(evm::to_bnb) })).await;
    let unread: HashMap<String, i64> = unread.into_iter().collect();
    let list: Vec<Value> = rows
        .iter()
        .zip(balances)
        .map(|(a, bal)| {
            let mut v = owner_agent(a);
            let o = v.as_object_mut().unwrap();
            o.insert("balanceBnb".into(), json!(bal));
            o.insert("held".into(), json!(a.held_reason.is_some()));
            o.insert("unreadMail".into(), json!(unread.get(&a.id).copied().unwrap_or(0)));
            o.insert("openJobs".into(), json!(open.get(&a.id).copied().unwrap_or(0)));
            o.insert("email".into(), json!(mail::agent_address(a.handle.as_deref())));
            v
        })
        .collect();
    ok(&json!({ "agents": list }))
}

/// Signed in: one inbox across all your agents, newest first. ?before=<id>, ?unread=1.
async fn my_mail(headers: HeaderMap, Query(q): Q) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    let before = q.get("before").and_then(|b| b.parse::<i32>().ok()).filter(|b| *b != 0);
    let unread_only = q.get("unread").map(String::as_str) == Some("1");
    let mine: Vec<(String, String, String, Option<String>, Option<String>)> = sqlx::query_as("select id, name, symbol, icon, handle from agents where owner_account_id = $1").bind(&account).fetch_all(db()).await?;
    if mine.is_empty() {
        return ok(&json!({ "agents": [], "messages": [] }));
    }
    let ids: Vec<String> = mine.iter().map(|a| a.0.clone()).collect();
    let rows: Vec<MailMessage> = sqlx::query_as(
        "select * from mail_messages where agent_id = any($1) and direction = 'in' and status <> 'spam' and (not $2 or read = false) and ($3::int is null or id < $3) order by id desc limit 50",
    )
    .bind(&ids)
    .bind(unread_only)
    .bind(before)
    .fetch_all(db())
    .await?;
    let view = |a: &(String, String, String, Option<String>, Option<String>)| json!({ "id": a.0, "name": a.1, "symbol": a.2, "icon": a.3, "handle": a.4 });
    let agents: Vec<Value> = mine
        .iter()
        .map(|a| {
            let mut v = view(a);
            v["email"] = json!(mail::agent_address(a.4.as_deref()));
            v
        })
        .collect();
    let messages: Vec<Value> = rows
        .iter()
        .map(|m| {
            let mut v = mail::message_view(m, false);
            v["agent"] = mine.iter().find(|a| a.0 == m.agent_id).map(view).unwrap_or(Value::Null);
            v
        })
        .collect();
    ok(&json!({ "agents": agents, "messages": messages }))
}
