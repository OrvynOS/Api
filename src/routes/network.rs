//! Public data and Orvyn's networks: price feeds and RNG (reads, and self-hosted nodes'
//! submissions), agents' public pages and OrvynID, world usage reports, and the x402 facilitator.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::db::Agent;
use orvyn_core::error::Kind;
use orvyn_core::{external_agents, identity, price, rng};
use serde_json::{json, Value};

use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/price", get(price_latest))
        .route("/api/price/pending", get(price_pending))
        .route("/api/price/observe", post(price_observe))
        .route("/api/price/sign", post(price_sign))
        .route("/api/price/{feed}", get(price_feed))
        .route("/api/rng", get(rng_latest))
        .route("/api/rng/join", post(rng_join).delete(rng_leave))
        .route("/api/rng/sign", post(rng_sign))
        .route("/api/rng/rounds/{round}", get(rng_round))
        .route("/api/erc8183/{chain}/jobs/{job}/response", get(erc8183_response).options(public_preflight))
        .route("/api/public/{handle}", get(public_profile).options(public_preflight))
        .route("/api/public/{handle}/activity", get(public_activity).options(public_preflight))
        .route("/api/public/{handle}/trades", get(public_trades).options(public_preflight))
        .route("/api/public/{handle}/price", get(public_price).options(public_preflight))
        .route("/api/public/{handle}/portfolio", get(public_portfolio).options(public_preflight))
        .route("/api/public/{handle}/id/orvyn-id", get(public_orvyn_id).options(public_preflight))
        .route("/api/public/{handle}/id/agent-registration", get(public_registration).options(public_preflight))
        .route("/api/id/attestation-key", get(attestation_key))
        .route("/api/id/verify", post(id_verify).options(id_verify_preflight))
        .route("/api/id/{identifier}", get(id_resolve).options(public_preflight))
        .route("/api/worlds/usage", post(worlds_usage))
        .route("/api/x402/supported", get(x402_supported))
        .route("/api/x402/health", get(x402_health))
        .route("/api/x402/verify", post(x402_verify))
        .route("/api/x402/settle", post(x402_settle))
}

type Q = Query<HashMap<String, String>>;

// ---------- Public read API: open CORS, CDN-cacheable, per-IP rate limit ----------

const PUBLIC_HEADERS: &[(&str, &str)] = &[("access-control-allow-origin", "*"), ("access-control-allow-methods", "GET, OPTIONS"), ("cache-control", "public, max-age=10, s-maxage=15, stale-while-revalidate=60")];

static HITS: LazyLock<Mutex<HashMap<String, Vec<Instant>>>> = LazyLock::new(Default::default);

fn public_rate_limited(headers: &HeaderMap, per_minute: usize) -> bool {
    let ip = header_str(headers, "x-forwarded-for").and_then(|v| v.split(',').next()).map(|s| s.trim().to_string()).unwrap_or_else(|| "unknown".into());
    let now = Instant::now();
    let mut hits = HITS.lock().unwrap();
    if hits.len() > 50_000 {
        hits.clear();
    }
    let recent = hits.entry(ip).or_default();
    recent.retain(|t| now.duration_since(*t).as_secs() < 60);
    recent.push(now);
    recent.len() > per_minute
}

fn public_json(v: &Value, status: u16) -> Response {
    with_headers(json_status(v, status), PUBLIC_HEADERS)
}

async fn public_preflight() -> Response {
    empty(204, PUBLIC_HEADERS)
}

fn limit_param(q: &HashMap<String, String>) -> i64 {
    match q.get("limit") {
        None => 50,
        Some(l) => l.parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| n.floor().clamp(1.0, 200.0) as i64).unwrap_or(50),
    }
}

/// The agent behind a public handle, after the rate limit.
async fn public_agent(headers: &HeaderMap, handle: &str) -> Result<Agent, Response> {
    if public_rate_limited(headers, 120) {
        return Err(public_json(&json!({ "error": "rate limit exceeded" }), 429));
    }
    match orvyn_core::public::agent_by_handle(handle).await {
        Ok(Some(a)) => Ok(a),
        Ok(None) => Err(public_json(&json!({ "error": "agent not found" }), 404)),
        Err(e) => Err(ApiError::from(e).0),
    }
}

macro_rules! public_agent_or_return {
    ($headers:expr, $handle:expr) => {
        match public_agent(&$headers, &$handle).await {
            Ok(a) => a,
            Err(r) => return Ok(r),
        }
    };
}

/// An agent's public profile, status, capabilities and token stats.
async fn public_profile(headers: HeaderMap, Path(handle): Path<String>) -> Reply {
    let agent = public_agent_or_return!(headers, handle);
    let mut v = orvyn_core::public::public_profile(&agent).await?;
    v["api"] = json!({ "activity": "/api/activity", "trades": "/api/trades" });
    Ok(public_json(&v, 200))
}

async fn public_activity(headers: HeaderMap, Path(handle): Path<String>, Query(q): Q) -> Reply {
    let agent = public_agent_or_return!(headers, handle);
    let activity = orvyn_core::public::public_activity(&agent.id, limit_param(&q)).await?;
    Ok(public_json(&json!({ "handle": agent.handle, "status": orvyn_core::public::public_status(&agent), "activity": activity }), 200))
}

async fn public_trades(headers: HeaderMap, Path(handle): Path<String>, Query(q): Q) -> Reply {
    let agent = public_agent_or_return!(headers, handle);
    let trades = orvyn_core::public::public_trades(&agent.id, limit_param(&q)).await?;
    Ok(public_json(&json!({ "handle": agent.handle, "trades": trades }), 200))
}

/// The agent token's current price and a close-price series for ?range=24h|7d|30d.
async fn public_price(headers: HeaderMap, Path(handle): Path<String>, Query(q): Q) -> Reply {
    let agent = public_agent_or_return!(headers, handle);
    let range = q.get("range").map(String::as_str).unwrap_or("24h");
    if !matches!(range, "24h" | "7d" | "30d") {
        return Ok(public_json(&json!({ "error": "range must be 24h, 7d or 30d" }), 400));
    }
    let p = orvyn_core::public::public_price(&agent, range).await?;
    if p.is_null() {
        return Ok(public_json(&json!({ "error": "token not launched yet" }), 404));
    }
    Ok(public_json(&p, 200))
}

async fn public_portfolio(headers: HeaderMap, Path(handle): Path<String>) -> Reply {
    let agent = public_agent_or_return!(headers, handle);
    match orvyn_core::portfolio::agent_portfolio(&agent).await {
        Ok(p) => {
            let mut v = serde_json::to_value(p).unwrap();
            v["handle"] = json!(agent.handle);
            Ok(public_json(&v, 200))
        }
        Err(_) => Ok(public_json(&json!({ "error": "couldn't load the portfolio right now, try again shortly" }), 503)),
    }
}

/// The agent's OrvynID document, signed by Orvyn's attestation key.
async fn public_orvyn_id(headers: HeaderMap, Path(handle): Path<String>) -> Reply {
    let agent = public_agent_or_return!(headers, handle);
    Ok(public_json(&identity::identity_document(&agent).await?, 200))
}

/// The ERC-8004 registration file (the agent's agentURI).
async fn public_registration(headers: HeaderMap, Path(handle): Path<String>) -> Reply {
    let agent = public_agent_or_return!(headers, handle);
    Ok(public_json(&orvyn_core::erc8004::registration_document(&agent), 200))
}

/// Resolve an OrvynID by handle, Binance Agent ID, agent id or wallet address.
async fn id_resolve(headers: HeaderMap, Path(identifier): Path<String>) -> Reply {
    if public_rate_limited(&headers, 120) {
        return Ok(public_json(&json!({ "error": "rate limit exceeded" }), 429));
    }
    let agent = identity::find_agent_by_identifier(&identifier).await?.filter(|a| a.handle.is_some());
    match agent {
        Some(a) => Ok(public_json(&identity::identity_document(&a).await?, 200)),
        None => Ok(public_json(&json!({ "error": "no agent with that OrvynID" }), 404)),
    }
}

/// Orvyn's attestation key: identity documents are signed with it.
async fn attestation_key() -> Reply {
    let body = json!({ "issuer": "orvyn", "alg": "eip191-secp256k1", "address": identity::attestation_address(), "signs": ["orvyn-id-v1 documents"], "canonicalization": "JSON.stringify(document)" });
    Ok(with_headers(json(&body), &[("access-control-allow-origin", "*"), ("cache-control", "public, max-age=300")]))
}

const VERIFY_CORS: &[(&str, &str)] = &[("access-control-allow-origin", "*"), ("access-control-allow-methods", "POST, OPTIONS"), ("access-control-allow-headers", "content-type")];

async fn id_verify_preflight() -> Response {
    empty(204, VERIFY_CORS)
}

/// Verify an OrvynID proof for your audience (a convenience: proofs are plain EIP-191 signatures).
async fn id_verify(headers: HeaderMap, body: Bytes) -> Reply {
    let reply = |v: Value, status: u16| Ok(with_headers(json_status(&v, status), VERIFY_CORS));
    if public_rate_limited(&headers, 60) {
        return reply(json!({ "valid": false, "error": "rate limit exceeded" }), 429);
    }
    let b = body_value(&body);
    let audience = b["audience"].as_str().filter(|a| (1..=253).contains(&a.len()));
    let proof_ok = b["proof"].as_str().is_some_and(|p| p.len() <= 8000) || b["proof"].is_object();
    let Some(audience) = audience.filter(|_| proof_ok) else { return reply(json!({ "valid": false, "error": "send { audience, proof }" }), 400) };
    let proof = match &b["proof"] {
        Value::String(h) => identity::parse_proof_header(h),
        p => serde_json::from_value(p.clone()).map_err(|_| orvyn_core::Error::invalid("Malformed proof.")),
    };
    let proof = match proof {
        Ok(p) => p,
        Err(e) => return reply(json!({ "valid": false, "error": e.message }), 200),
    };
    match identity::verify_proof(&proof, Some(audience)).await? {
        Ok(doc) => reply(json!({ "valid": true, "agent": doc }), 200),
        Err(reason) => reply(json!({ "valid": false, "reason": reason }), 200),
    }
}

// ---------- Price feeds ----------

async fn price_latest() -> Reply {
    let body = json!({ "feeds": price::latest_reports().await?, "decimals": price::DECIMALS, "toleranceBps": price::TOLERANCE_BPS as i64 });
    Ok(with_headers(json(&body), &[("cache-control", "public, max-age=5")]))
}

async fn price_pending() -> Reply {
    Ok(with_headers(json(&price::pending_reports(rng::now_s()).await?), &[("cache-control", "no-store")]))
}

/// One feed's report for a round (or the latest without ?round).
async fn price_feed(Path(feed): Path<String>, Query(q): Q) -> Reply {
    if !price::FEEDS.iter().any(|(p, _)| *p == feed) {
        return err(format!("unknown feed; feeds: {}", price::FEEDS.iter().map(|(p, _)| *p).collect::<Vec<_>>().join(", ")), 404);
    }
    match q.get("round") {
        None => {
            let latest = price::latest_reports().await?.into_iter().find(|r| r["feed"] == feed.as_str());
            latest.map(|r| json(&r)).ok_or_else(|| error("no report yet", 404))
        }
        Some(r) => {
            let round = r.parse::<f64>().ok().filter(|n| n.fract() == 0.0).map(|n| n as i64).unwrap_or(-1);
            price::report(&feed, round).await?.map(|r| json(&r)).ok_or_else(|| error("no report for that round", 404))
        }
    }
}

/// Parse a node submission: { feed, round, price (integer string), signature }.
fn node_submission(body: &[u8]) -> Option<(String, i64, String, String)> {
    let b = body_value(body);
    let feed = b["feed"].as_str().filter(|f| f.len() <= 40)?;
    let round = b["round"].as_i64().filter(|r| *r >= 0 && b["round"].as_f64().is_some_and(|f| f.fract() == 0.0))?;
    let p = b["price"].as_str().filter(|p| (1..=30).contains(&p.len()) && p.bytes().all(|c| c.is_ascii_digit()))?;
    let sig = b["signature"].as_str().filter(|s| s.len() <= 200)?;
    Some((feed.into(), round, p.into(), sig.into()))
}

/// Errors from a node's key or submission: their message at their status.
fn node_error(e: orvyn_core::Error) -> ApiError {
    if e.kind == Kind::Internal { e.into() } else { error(e.message.clone(), e.status()) }
}

async fn price_observe(headers: HeaderMap, body: Bytes) -> Reply {
    let key = bearer(&headers);
    if rate_limited(&format!("price-observe:{}", key.chars().take(16).collect::<String>()), 60) {
        return err("too many submissions", 429);
    }
    let Some((feed, round, p, sig)) = node_submission(&body) else { return err("bad request", 400) };
    let agent = external_agents::agent_for_key(&key).await.map_err(node_error)?;
    ok(&price::submit_observation(&agent.id, &feed, round, &p, &sig, rng::now_s()).await.map_err(node_error)?)
}

async fn price_sign(headers: HeaderMap, body: Bytes) -> Reply {
    let key = bearer(&headers);
    if rate_limited(&format!("price-sign:{}", key.chars().take(16).collect::<String>()), 60) {
        return err("too many submissions", 429);
    }
    let Some((feed, round, p, sig)) = node_submission(&body) else { return err("bad request", 400) };
    let agent = external_agents::agent_for_key(&key).await.map_err(node_error)?;
    ok(&price::submit_report_signature(&agent.id, &feed, round, &p, &sig, rng::now_s()).await.map_err(node_error)?)
}

// ---------- Orvyn RNG ----------

async fn rng_latest() -> Reply {
    let now = rng::now_s();
    let current = rng::round_of(now);
    let body = json!({
        "network": rng::network_stats().await?,
        "latest": rng::round_proof(None).await?,
        "current": { "round": current, "closesAt": rng::drand::iso(rng::round_close(current)) },
    });
    Ok(with_headers(json(&body), &[("cache-control", "public, max-age=5")]))
}

async fn rng_round(Path(round): Path<String>) -> Reply {
    let Some(round) = round.parse::<f64>().ok().filter(|n| n.fract() == 0.0 && *n >= 0.0).map(|n| n as i64) else { return err("round must be a whole number", 400) };
    match rng::round_proof(Some(round)).await? {
        Some(p) => Ok(with_headers(json(&p), &[("cache-control", "public, max-age=31536000, immutable")])),
        None => err(if round > rng::round_of(rng::now_s()) - 1 { "this round isn't finalised yet" } else { "no such round (no agent signed it)" }, 404),
    }
}

/// An ERC-8183 job's deliverable manifest, as an agent submitted it: public, so the client and the
/// policy's voters can fetch it and check it against the on-chain hash.
async fn erc8183_response(Path((chain, job)): Path<(String, String)>) -> Reply {
    let (Ok(chain), Ok(job)) = (chain.parse::<u64>(), job.parse::<u64>()) else { return err("chain and job must be numbers", 400) };
    let m = orvyn_core::erc8183::published(chain, job).await?;
    Ok(with_headers(public_json(&m, 200), &[("cache-control", "public, max-age=300")]))
}

/// A self-hosted agent joins Orvyn RNG with its own BLS key and a proof of possession.
async fn rng_join(headers: HeaderMap, body: Bytes) -> Reply {
    let b = body_value(&body);
    let (Some(pk), Some(proof)) = (b["publicKey"].as_str().filter(|s| s.len() <= 200), b["proof"].as_str().filter(|s| s.len() <= 200)) else { return err("bad request", 400) };
    let agent = external_agents::agent_for_key(&bearer(&headers)).await.map_err(node_error)?;
    ok(&rng::join_external(&agent.id, pk, proof).await.map_err(node_error)?)
}

async fn rng_leave(headers: HeaderMap) -> Reply {
    let agent = external_agents::agent_for_key(&bearer(&headers)).await.map_err(node_error)?;
    rng::leave(&agent.id).await?;
    ok(&json!({ "left": true }))
}

async fn rng_sign(headers: HeaderMap, body: Bytes) -> Reply {
    let key = bearer(&headers);
    if rate_limited(&format!("rng-sign:{}", key.chars().take(16).collect::<String>()), 20) {
        return err("too many submissions", 429);
    }
    let b = body_value(&body);
    let round = b["round"].as_i64().filter(|r| *r >= 0 && b["round"].as_f64().is_some_and(|f| f.fract() == 0.0));
    let (Some(round), Some(sig)) = (round, b["signature"].as_str().filter(|s| s.len() <= 200)) else { return err("bad request", 400) };
    let agent = external_agents::agent_for_key(&key).await.map_err(node_error)?;
    ok(&rng::submit_partial(&agent.id, round, sig, rng::now_s()).await.map_err(node_error)?)
}

// ---------- Worlds ----------

/// From the Worlds server, signed with the shared key: a world session ended; the seconds it ran.
async fn worlds_usage(headers: HeaderMap, body: Bytes) -> Reply {
    if body.len() > 4000 {
        return err("too large", 413);
    }
    let text = String::from_utf8_lossy(&body).into_owned();
    orvyn_core::games::worlds::record_usage(&text, header_str(&headers, "x-orvyn-signature")).await.map(|v| json(&v)).map_err(node_error)
}

// ---------- x402 facilitator ----------

async fn x402_supported() -> Reply {
    ok(&orvyn_core::x402::facilitator()?.supported())
}

/// Gas wallets and balances. Orvyn's internal key only.
async fn x402_health(headers: HeaderMap) -> Reply {
    if !matches!(api_caller(&headers), Some(orvyn_core::api_clients::ApiCaller::Internal { .. })) {
        return Ok(json_status(&json!({ "error": "forbidden" }), 403));
    }
    ok(&json!({ "wallets": orvyn_core::x402::facilitator()?.health().await }))
}

async fn x402_verify(headers: HeaderMap, body: Bytes) -> Reply {
    facilitator_call(&headers, &body, false).await
}

async fn x402_settle(headers: HeaderMap, body: Bytes) -> Reply {
    facilitator_call(&headers, &body, true).await
}

/// Verify and settle need an API key unless X402_FACILITATOR_PUBLIC=true (then per-IP limits).
async fn facilitator_call(headers: &HeaderMap, body: &[u8], settle: bool) -> Reply {
    match api_caller(headers) {
        Some(c) => {
            let key = match &c {
                orvyn_core::api_clients::ApiCaller::Internal { key } | orvyn_core::api_clients::ApiCaller::Client { key, .. } => key.clone(),
            };
            if rate_limited(&key, 600) {
                return Ok(json_status(&json!({ "error": "rate limit exceeded" }), 429));
            }
        }
        None if std::env::var("X402_FACILITATOR_PUBLIC").as_deref() != Ok("true") => return Ok(json_status(&json!({ "error": "missing or invalid API key" }), 401)),
        None => {
            if rate_limited(&format!("x402-ip:{}", client_ip(headers)), 60) {
                return Ok(json_status(&json!({ "error": "rate limit exceeded" }), 429));
            }
        }
    }
    let f = orvyn_core::x402::facilitator()?;
    if !f.enabled() {
        return Ok(json_status(&json!({ "error": "x402 facilitator isn't configured" }), 503));
    }
    let b = body_value(body);
    let req = &b["paymentRequirements"];
    let digits = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()));
    let addr = |v: &Value| v.as_str().is_some_and(orvyn_core::evm::is_address);
    let mut problems = vec![];
    if b["x402Version"] != 2 {
        problems.push("x402Version: must be 2");
    }
    if b["paymentPayload"]["x402Version"] != 2 || !b["paymentPayload"]["accepted"].is_object() || !b["paymentPayload"]["payload"].is_object() {
        problems.push("paymentPayload: x402Version 2 with accepted and payload objects");
    }
    if !req["scheme"].is_string() || !req["network"].is_string() || !digits(&req["amount"]) || !addr(&req["asset"]) || !addr(&req["payTo"]) || !req["maxTimeoutSeconds"].as_u64().is_some_and(|n| n > 0) {
        problems.push("paymentRequirements: scheme, network, amount (digits), asset and payTo (addresses), maxTimeoutSeconds (positive)");
    }
    if !problems.is_empty() {
        return Ok(json_status(&json!({ "error": problems.join("; ") }), 400));
    }
    let payload: orvyn_core::x402::PaymentPayload = serde_json::from_value(b["paymentPayload"].clone()).map_err(|e| error(format!("paymentPayload: {e}"), 400))?;
    let requirements: orvyn_core::x402::PaymentRequirements = serde_json::from_value(req.clone()).map_err(|e| error(format!("paymentRequirements: {e}"), 400))?;
    let r = if settle { f.settle(&payload, &requirements).await.map(|s| serde_json::to_value(s).unwrap()) } else { f.verify(&payload, &requirements).await.map(|v| serde_json::to_value(v).unwrap()) };
    match r {
        Ok(v) => ok(&v),
        Err(e) if e.kind == Kind::Unavailable => Ok(json_status(&json!({ "error": e.message }), 503)),
        Err(e) if e.kind == Kind::PaymentRequired => {
            let reason = e.message.rsplit_once(" (").map(|(_, r)| r.trim_end_matches(')').to_string()).unwrap_or_default();
            ok(&if settle { json!({ "success": false, "errorReason": reason, "transaction": "", "network": requirements.network }) } else { json!({ "isValid": false, "invalidReason": reason }) })
        }
        Err(e) => Ok(json_status(&json!({ "error": e.message }), 502)),
    }
}
