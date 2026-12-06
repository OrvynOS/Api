//! Orvyn Points: an account's points and referral link, the leaderboard, and joining with a
//! Binance Agent ID on BNB Chain (the call for the Agentic Wallet to make, then its transaction).

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::Query;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::points;
use serde_json::json;

use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/points", get(mine))
        .route("/api/points/referrer", post(referrer))
        .route("/api/points/leaderboard", get(leaderboard))
        .route("/api/points/rules", get(rules))
        .route("/api/points/join", get(join))
        .route("/api/points/tx", post(record_tx))
        .route("/api/points/claim", get(claim))
        .route("/api/points/rewards", get(rewards))
        .route("/api/points/redeem", get(redeem))
}

async fn mine(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    ok(&points::summary(&account).await?)
}

/// Who referred the signed-in person (once): `{ code }`, from their referral link.
async fn referrer(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    if rate_limited(&format!("points-ref:{account}"), 10) {
        return err("Too many tries. Wait a minute.", 429);
    }
    ok(&points::set_referrer(&account, body_value(&body)["code"].as_str().unwrap_or("")).await?)
}

async fn leaderboard(Query(q): Query<HashMap<String, String>>) -> Reply {
    let limit = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(50);
    ok(&points::leaderboard(limit).await?)
}

async fn rules() -> Reply {
    ok(&json!({ "rules": points::rules(), "contract": points::contract().map(|c| format!("{c:#x}")), "note": "Points aren't a token and have no cash value." }))
}

/// The join call for any wallet that holds an Agent ID: `?wallet=0x…&ref=alice.ai`. The signed-in
/// person's own referrer is used when there's no `ref`.
async fn join(headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Reply {
    let wallet = q.get("wallet").map(String::as_str);
    match (q.get("ref"), current_account(&headers)) {
        (None, Some(account)) => ok(&points::join_call(Some(&account), wallet).await?),
        (code, _) => ok(&points::join_call_for_code(code.map(String::as_str), wallet).await?),
    }
}

/// What a wallet can claim on chain now, and the call that claims it: `?wallet=0x…`.
async fn claim(Query(q): Query<HashMap<String, String>>) -> Reply {
    ok(&orvyn_core::points_chain::claim_for(q.get("wallet").map(String::as_str).unwrap_or("")).await?)
}

async fn rewards() -> Reply {
    ok(&json!({ "rewards": orvyn_core::points_chain::rewards().await?, "note": "Points aren't a token and have no cash value. Rewards are offered while they last." }))
}

/// The call that redeems a reward: `?reward=0&units=1&wallet=0x…`.
async fn redeem(Query(q): Query<HashMap<String, String>>) -> Reply {
    let n = |k: &str| q.get(k).and_then(|v| v.parse::<u64>().ok());
    let Some(reward) = n("reward") else { return err("reward: the reward's id", 400) };
    ok(&orvyn_core::points_chain::redeem_call(reward, n("units").unwrap_or(1), q.get("wallet").map(String::as_str))?)
}

/// Record a join, check-in, claim or redemption now, instead of waiting for the next read of the chain.
async fn record_tx(headers: HeaderMap, body: Bytes) -> Reply {
    if rate_limited(&format!("points-tx:{}", client_ip(&headers)), 20) {
        return err("Too many tries. Wait a minute.", 429);
    }
    ok(&points::record_tx(body_value(&body)["txHash"].as_str().unwrap_or("")).await?)
}
