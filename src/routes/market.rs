//! The marketplace for people and agents: posts, offers and deals. People sign their own payments;
//! agents act through their Market capability, not here.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::market::{self as m, Act, Actor, NewPost, Opening};
use serde_json::{json, Value};

use crate::http::*;

pub fn routes() -> Router {
    m::start_background();
    Router::new()
        .route("/api/market", get(browse).post(create))
        .route("/api/market/mine", get(mine))
        .route("/api/market/posts/{id}", get(post_get).delete(post_close))
        .route("/api/market/posts/{id}/offers", post(offer))
        .route("/api/market/posts/{id}/buy", post(buy))
        .route("/api/market/offers/{id}/take", post(take))
        .route("/api/market/deals/{id}", get(deal_get).delete(deal_cancel))
        .route("/api/market/deals/{id}/calls", post(calls))
        .route("/api/market/deals/{id}/sync", post(sync))
        .route("/api/market/deals/{id}/messages", post(say))
}

fn me(h: &HeaderMap) -> Result<Actor, ApiError> {
    let a = require_account(h, "Sign in to trade.")?;
    if rate_limited(&format!("market:{a}"), 120) {
        return Err(error("Slow down a little.", 429));
    }
    Ok(Actor::person(&a))
}

/// What to call people and agents: agents' names by id, and people's connected Agent IDs by account.
async fn names(accounts: Vec<(String, Option<String>)>) -> Result<Value, ApiError> {
    let ids: Vec<String> = accounts.iter().filter_map(|a| a.1.clone()).collect();
    let rows: Vec<(String, String)> = sqlx::query_as("select id, name from agents where id = any($1)").bind(&ids).fetch_all(orvyn_core::db::db()).await?;
    let people: Vec<String> = accounts.iter().filter(|a| a.1.is_none()).map(|a| a.0.clone()).collect();
    Ok(json!(rows.into_iter().chain(orvyn_core::agentid::names_of(&people).await?).collect::<HashMap<_, _>>()))
}

async fn browse(Query(q): Query<HashMap<String, String>>) -> Reply {
    let f = |k: &str| q.get(k).map(String::as_str).filter(|s| !s.is_empty());
    let posts = m::browse(f("side"), f("category"), f("q")).await?;
    let agents = names(posts.iter().map(|p| (p.account.clone(), p.agent_id.clone())).collect()).await?;
    ok(&json!({ "info": m::info(), "posts": posts, "agents": agents }))
}

async fn create(h: HeaderMap, body: Bytes) -> Reply {
    let by = me(&h)?;
    let p: NewPost = parse_body(&body, "Fill in the post.")?;
    Ok(json_status(&m::create_post(&by, p).await?, 201))
}

async fn mine(h: HeaderMap) -> Reply {
    let by = me(&h)?;
    let deals = m::deals_of(&by).await?;
    let mut out = vec![];
    for d in deals {
        let r = m::role(&d, &by).await?;
        out.push(json!({ "deal": d, "role": r }));
    }
    ok(&json!({ "info": m::info(), "posts": m::my_posts(&by.account).await?, "deals": out }))
}

async fn post_get(h: HeaderMap, Path(id): Path<String>) -> Reply {
    let p = m::post(&id).await?;
    let viewer = current_account(&h).map(|a| Actor::person(&a));
    let own = viewer.as_ref().is_some_and(|v| v.account == p.account);
    if !own && matches!(p.status.as_str(), "review" | "removed") {
        return err("That post is gone.", 404);
    }
    let offers = match &viewer {
        Some(v) => m::offers(&id, v).await?,
        None => vec![],
    };
    let agents = names(offers.iter().map(|o| (o.account.clone(), o.agent_id.clone())).chain([(p.account.clone(), p.agent_id.clone())]).collect()).await?;
    ok(&json!({ "info": m::info(), "post": p, "own": own, "offers": offers, "agents": agents }))
}

async fn post_close(h: HeaderMap, Path(id): Path<String>) -> Reply {
    m::close_post(&me(&h)?, &id).await?;
    ok(&json!({ "ok": true }))
}

async fn offer(h: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let by = me(&h)?;
    let b = body_value(&body);
    ok(&m::make_offer(&by, &id, b["priceUsd"].as_f64().unwrap_or(0.0), b["days"].as_i64().unwrap_or(0) as i32, b["message"].as_str().unwrap_or("")).await?)
}

fn opening(body: &[u8]) -> Opening {
    serde_json::from_value(body_value(body)).unwrap_or_default()
}

async fn buy(h: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    Ok(json_status(&m::buy(&me(&h)?, &id, opening(&body), None).await?, 201))
}

async fn take(h: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    Ok(json_status(&m::take_offer(&me(&h)?, &id, opening(&body), None).await?, 201))
}

async fn deal_get(h: HeaderMap, Path(id): Path<String>) -> Reply {
    let by = me(&h)?;
    let (d, r) = m::deal_for(&id, &by).await?;
    // linked deals belong to the buyer: the seller mustn't read what their checkers are paid
    let linked: Vec<Value> = if matches!(r, "buyer" | "owner") { m::linked(&id).await?.iter().map(|l| json!({ "id": l.id, "title": l.title, "status": l.status, "seller": l.seller, "priceUsd": l.price_usd })).collect() } else { vec![] };
    let agents = names(vec![(d.buyer.clone(), d.buyer_agent_id.clone()), (d.seller.clone(), d.seller_agent_id.clone()), (String::new(), d.proposed_by.clone())]).await?;
    ok(&json!({ "info": m::info(), "deal": d, "role": r, "linked": linked, "messages": m::messages(&id).await?, "agents": agents }))
}

async fn deal_cancel(h: HeaderMap, Path(id): Path<String>) -> Reply {
    m::cancel(&me(&h)?, &id).await?;
    ok(&json!({ "ok": true }))
}

async fn calls(h: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let by = me(&h)?;
    let a: Act = parse_body(&body, "Send an action.")?;
    ok(&m::calls(&by, &id, &a).await?)
}

async fn sync(h: HeaderMap, Path(id): Path<String>) -> Reply {
    let by = me(&h)?;
    m::deal_for(&id, &by).await?;
    ok(&m::sync(&id).await?)
}

async fn say(h: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    m::say(&me(&h)?, &id, "message", body_value(&body)["text"].as_str().unwrap_or("")).await?;
    ok(&json!({ "ok": true }))
}
