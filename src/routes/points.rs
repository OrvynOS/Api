//! Orvyn Points: an account's points and referral link, the leaderboard, and joining with a
//! Binance Agent ID on BNB Chain (the call for the Agentic Wallet to make, then its transaction).

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::{points, x_quests};
use serde_json::json;

use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/points", get(mine))
        .route("/api/points/referrer", post(referrer))
        .route("/api/points/leaderboard", get(leaderboard))
        .route("/api/points/inviters", get(inviters))
        .route("/api/activity", get(activity))
        .route("/api/points/rules", get(rules))
        .route("/api/points/join", get(join))
        .route("/api/points/tx", post(record_tx))
        .route("/api/points/claim", get(claim))
        .route("/api/points/rewards", get(rewards))
        .route("/api/points/redeem", get(redeem))
        .route("/api/points/x", get(x_status).delete(x_disconnect))
        .route("/api/points/x/connect", post(x_connect))
        .route("/api/points/x/callback", get(x_callback))
        .route("/api/points/x/check", post(x_check))
        .route("/api/admin/x-posts", get(x_posts).post(x_add_post))
        .route("/api/admin/points/bonus", get(bonus_list).post(bonus_grant))
        .route("/api/admin/points/usdt", get(usdt_list))
        .route("/api/admin/points/usdt/paid", post(usdt_paid))
        .route("/api/admin/x-posts/{id}", post(x_set_post))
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

/// A page of the leaderboard: `?limit=20&offset=40` (limit 1–100). Signed in, your row is marked.
/// Recent public transactions on Orvyn (joins, check-ins, launches, tips), for the landing.
async fn activity(Query(q): Query<HashMap<String, String>>) -> Reply {
    let limit = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(12);
    ok(&orvyn_core::activity::recent(limit).await?)
}

/// Who brought the most people (qualified invites), a page at a time.
async fn inviters(headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Reply {
    let limit = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(20);
    let offset = q.get("offset").and_then(|l| l.parse().ok()).unwrap_or(0);
    ok(&points::inviters_page(limit, offset, current_account(&headers).as_deref()).await?)
}

async fn leaderboard(headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Reply {
    let limit = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(50);
    let offset = q.get("offset").and_then(|l| l.parse().ok()).unwrap_or(0);
    ok(&points::leaderboard_page(limit, offset, current_account(&headers).as_deref()).await?)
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

// ---------- X quests ----------

async fn x_status(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    ok(&x_quests::status(&account).await?)
}

/// Start connecting X: `{ url }`, X's consent screen.
async fn x_connect(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    if rate_limited(&format!("x-connect:{account}"), 10) {
        return err("Too many tries. Wait a minute.", 429);
    }
    ok(&json!({ "url": x_quests::start(&account).await? }))
}

/// X sends the person back here after its consent screen.
async fn x_callback(Query(q): Query<HashMap<String, String>>) -> Reply {
    let back = |r: &str| empty(302, &[("location", r), ("cache-control", "no-store")]);
    let fail = |why: &str| {
        let safe = why.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let page = format!("<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>X not connected</title><body style=\"font:16px system-ui;background:#050608;color:#eef1f5;padding:40px\"><h1 style=\"font-size:20px\">X wasn't connected</h1><p>{safe}</p><p><a style=\"color:#7cc4ff\" href=\"{}\">Back to Points</a></p></body>", x_quests::points_url(""));
        with_headers(axum::response::Html(page).into_response(), &[("cache-control", "no-store")])
    };
    if q.contains_key("error") {
        return Ok(back(&x_quests::points_url("?x=cancelled#points-x")));
    }
    let (Some(state), Some(code)) = (q.get("state"), q.get("code")) else { return Ok(fail("X didn't send a code back.")) };
    Ok(match x_quests::finish(state, code).await {
        Ok(next) => back(&next),
        Err(e) if e.kind == orvyn_core::error::Kind::Internal => {
            eprintln!("[x] {}", e.message);
            fail("Something went wrong connecting X. Try again.")
        }
        Err(e) => fail(&e.message),
    })
}

/// Ask X what the person has done (follow, repost or like, posts about Orvyn). Each call reads the
/// X API, so once a minute at most.
async fn x_check(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    if rate_limited(&format!("x-check:{account}"), 1) {
        return err("Checked a moment ago. Try again in a minute.", 429);
    }
    ok(&x_quests::check(&account).await?)
}

async fn x_disconnect(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    ok(&json!({ "disconnected": x_quests::disconnect(&account).await? }))
}

async fn admin(headers: &HeaderMap) -> Result<(), ApiError> {
    let subject = current_account(headers).map(|a| format!("user:{a}")).unwrap_or_default();
    if !orvyn_core::social::safety::is_admin(&subject).await {
        return Err(error("Only Orvyn's admin can do this.", 403));
    }
    Ok(())
}

/// Bonus points given so far (admins).
async fn bonus_list(headers: HeaderMap) -> Reply {
    admin(&headers).await?;
    ok(&points::bonuses(200).await?)
}

/// Give bonus points (admins): `{ to: ["alice.ai", "0x…"], everyone?: true, points, reason }`.
async fn bonus_grant(headers: HeaderMap, body: Bytes) -> Reply {
    admin(&headers).await?;
    let by = current_account(&headers).unwrap_or_default();
    let b = body_value(&body);
    let to: Vec<String> = b["to"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let granted = points::grant_bonus(&by, &to, b["everyone"].as_bool().unwrap_or(false), b["points"].as_i64().unwrap_or(0), b["reason"].as_str().unwrap_or("")).await?;
    ok(&json!({ "granted": granted, "bonuses": points::bonuses(200).await? }))
}

/// Who finished "Start here" and is owed 1 USDT (admins), unpaid first.
async fn usdt_list(headers: HeaderMap) -> Reply {
    admin(&headers).await?;
    ok(&points::starters(1000).await?)
}

/// Mark a batch paid (admins): `{ accounts: ["0x…"], tx: "0x…" }`.
async fn usdt_paid(headers: HeaderMap, body: Bytes) -> Reply {
    admin(&headers).await?;
    let by = current_account(&headers).unwrap_or_default();
    let b = body_value(&body);
    let accounts: Vec<String> = b["accounts"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let marked = points::mark_starters_paid(&by, &accounts, b["tx"].as_str().unwrap_or("")).await?;
    ok(&json!({ "marked": marked, "starters": points::starters(1000).await? }))
}

async fn x_posts(headers: HeaderMap) -> Reply {
    admin(&headers).await?;
    ok(&json!({ "posts": x_quests::admin_posts().await? }))
}

/// Add a post to repost or like: `{ url, label }`.
async fn x_add_post(headers: HeaderMap, body: Bytes) -> Reply {
    admin(&headers).await?;
    let b = body_value(&body);
    ok(&json!({ "posts": x_quests::add_post(b["url"].as_str().unwrap_or(""), b["label"].as_str().unwrap_or("")).await? }))
}

/// Turn a post on or off: `{ active }`.
async fn x_set_post(headers: HeaderMap, Path(id): Path<i32>, body: Bytes) -> Reply {
    admin(&headers).await?;
    ok(&json!({ "posts": x_quests::set_post_active(id, body_value(&body)["active"].as_bool().unwrap_or(false)).await? }))
}
