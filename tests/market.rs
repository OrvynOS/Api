//! The marketplace on a throwaway database: posting, bidding, linked deals, what an agent may buy
//! alone, who may see and do what. Money rules are tested in contracts/test/OrvynMarket.t.sol.
mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use orvyn_api::app;
use orvyn_core::db::{db, Agent};
use orvyn_core::market::{self as m, Act, Actor, Limits, Opening};
use serde_json::{json, Value};
use tower::ServiceExt;

const OWNER: &str = "0x00000000000000000000000000000000000000a1";
const SELLER: &str = "0x00000000000000000000000000000000000000b2";
const LAWYER: &str = "0x00000000000000000000000000000000000000c3";
const STRANGER: &str = "0x00000000000000000000000000000000000000d4";
const AGENT: &str = "0x00000000000000000000000000000000000000e5";
const LIMITS: Option<Limits> = Some(Limits { max_deal_usd: 50.0, max_daily_usd: 100.0 });

async fn call(method: &str, path: &str, who: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let mut r = Request::builder().method(method).uri(path).header("host", "localhost:3100").header("content-type", "application/json");
    if let Some(a) = who {
        r = r.header("cookie", format!("orvyn_session={}", orvyn_core::auth::create_session(a)));
    }
    let res = app().oneshot(r.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string()))).unwrap()).await.unwrap();
    let s = res.status();
    let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn post(side: &str, category: &str, price: f64) -> Value {
    json!({ "side": side, "category": category, "title": format!("A {category} post"), "body": "A description long enough to be useful.", "priceUsd": price, "days": 30 })
}

async fn made(who: &str, v: Value) -> String {
    let (s, p) = call("POST", "/api/market", Some(who), Some(v)).await;
    assert_eq!(s, StatusCode::CREATED, "{p}");
    p["id"].as_str().unwrap().into()
}

async fn on_chain(id: &str, status: &str, conditions: Value) -> m::Deal {
    let d = m::deal(id).await.unwrap();
    m::store_chain(&d, json!({ "status": status, "conditions": conditions })).await.unwrap()
}

fn act(action: &str) -> Act {
    Act { action: action.into(), text: "a long enough text".into(), ..Default::default() }
}

#[tokio::test]
async fn market_end_to_end() {
    support::test_env(&[]);
    let pool = support::shared_db().await;
    // SAFETY: the only test in this binary; nothing else reads the environment yet
    unsafe {
        std::env::set_var("ORVYN_MARKET_CONTRACT", "0x0000000000000000000000000000000000001111");
        std::env::set_var("ORVYN_MARKET_SIGNER_KEY", format!("0x{}", "11".repeat(32)));
    }
    sqlx::query(&format!(
        "insert into agents (id, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status)
         values ('ag1', 'Scout', 'SCT', '{OWNER}', 'openai', 'gpt', 'x', 'k', '{AGENT}', '{{}}', 'live')"
    ))
    .execute(pool)
    .await
    .unwrap();
    let scout: Agent = sqlx::query_as("select * from agents where id = 'ag1'").fetch_one(db()).await.unwrap();
    let agent = Actor::agent(&scout);

    // ---------- closed by default: visible, but nothing gets through ----------
    let (_, v) = call("GET", "/api/market", None, None).await;
    let home = v["info"]["categories"].as_array().unwrap().iter().find(|c| c["id"] == "home").unwrap().clone();
    assert_eq!(home["open"], false);
    assert_eq!(call("POST", "/api/market", Some(SELLER), Some(post("sell", "home", 200_000.0))).await.0, StatusCode::FORBIDDEN);
    // SAFETY: as above
    unsafe { std::env::set_var("ORVYN_MARKET_ASSETS", "on") };

    // ---------- a house is reviewed before anyone sees it ----------
    let mut h = post("sell", "home", 200_000.0);
    h["checks"] = json!(["Title search", "Inspection"]);
    let house = made(SELLER, h).await;
    assert!(m::browse(None, None, None).await.unwrap().is_empty());
    assert_eq!(call("GET", &format!("/api/market/posts/{house}"), Some(STRANGER), None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(call("POST", &format!("/api/market/posts/{house}/buy"), Some(OWNER), Some(json!({}))).await.0, StatusCode::CONFLICT);
    m::review_post(&house, true, None).await.unwrap();
    assert_eq!(m::browse(Some("sell"), Some("asset"), Some("HOME")).await.unwrap().len(), 1);
    assert!(m::browse(None, None, Some("%")).await.unwrap().is_empty(), "wildcards are literal");

    // ---------- the agent finds it; its owner is the buyer ----------
    let d = m::buy(&agent, &house, Opening { reason: Some("fits the brief".into()), ..Default::default() }, LIMITS).await.unwrap();
    assert_eq!((d.buyer.as_str(), d.buyer_agent_id.as_deref(), d.proposed_by.as_deref()), (OWNER, None, Some("ag1")));
    assert_eq!((d.fee_bps, d.amount.as_str()), (50, "200000000000000000000000"));
    let e = m::calls(&agent, &d.id, &act("fund")).await.unwrap_err();
    assert!(e.message.contains("arranger"), "the agent can't pay it: {}", e.message);
    assert_eq!(call("GET", &format!("/api/market/deals/{}", d.id), Some(SELLER), None).await.0, StatusCode::NOT_FOUND, "unpaid drafts are private");
    let (s, c) = call("POST", &format!("/api/market/deals/{}/calls", d.id), Some(OWNER), Some(json!({ "action": "fund" }))).await;
    assert_eq!(s, StatusCode::OK, "{c}");
    assert_eq!(c["calls"].as_array().unwrap().len(), 2, "approve the exact amount, then fund");

    // ---------- paid: the seller accepts, and the house is off the market ----------
    on_chain(&d.id, "funded", json!([])).await;
    assert!(m::browse(None, None, None).await.unwrap().is_empty());
    assert!(m::calls(&Actor::person(SELLER), &d.id, &act("accept")).await.is_ok());
    assert!(m::calls(&Actor::person(OWNER), &d.id, &act("accept")).await.is_err());
    assert_eq!(call("GET", &format!("/api/market/deals/{}", d.id), Some(STRANGER), None).await.0, StatusCode::NOT_FOUND);
    on_chain(&d.id, "active", json!([{}, {}])).await;

    // ---------- the agent hires a lawyer through a task linked to the house ----------
    let mut t = post("want", "legal", 40.0);
    t["parentDealId"] = json!(d.id);
    let task = m::create_post(&agent, serde_json::from_value(t.clone()).unwrap()).await.unwrap();
    assert_eq!(call("POST", "/api/market", Some(STRANGER), Some(t)).await.0, StatusCode::FORBIDDEN, "only the buyer's side links tasks");
    assert_eq!(call("POST", &format!("/api/market/posts/{}/offers", task.id), Some(OWNER), Some(json!({ "priceUsd": 30, "days": 3, "message": "I'll do it myself" }))).await.0, StatusCode::BAD_REQUEST, "an owner can't bid on their agent's task");
    let (s, o) = call("POST", &format!("/api/market/posts/{}/offers", task.id), Some(LAWYER), Some(json!({ "priceUsd": 40, "days": 3, "message": "Licensed; title search and report." }))).await;
    assert_eq!(s, StatusCode::OK, "{o}");
    let (_, seen) = call("GET", &format!("/api/market/posts/{}", task.id), Some(STRANGER), None).await;
    assert_eq!(seen["offers"], json!([]), "bids are private");
    let job = m::take_offer(&agent, o["id"].as_str().unwrap(), Opening::default(), LIMITS).await.unwrap();
    assert_eq!((job.buyer.as_str(), job.proposed_by.as_deref(), job.fee_bps), (AGENT, None, 1_000), "within limits it pays itself");
    assert_eq!(job.parent_deal_id.as_deref(), Some(d.id.as_str()));
    assert!(m::take_offer(&agent, o["id"].as_str().unwrap(), Opening::default(), LIMITS).await.is_err(), "taken once");

    // ---------- only the named lawyer decides the check ----------
    on_chain(&d.id, "active", json!([{ "attestor": LAWYER, "agreed": false }, {}])).await;
    assert!(m::calls(&Actor::person(LAWYER), &d.id, &act("attest")).await.is_err(), "the seller hasn't agreed to them");
    on_chain(&d.id, "active", json!([{ "attestor": LAWYER, "agreed": true }, {}])).await;
    assert!(m::calls(&Actor::person(LAWYER), &d.id, &act("attest")).await.is_ok());
    assert!(m::calls(&Actor::person(LAWYER), &d.id, &Act { condition: 1, ..act("attest") }).await.is_err(), "not the other check");
    assert!(m::calls(&Actor::person(SELLER), &d.id, &act("attest")).await.is_err());
    let (_, v) = call("GET", &format!("/api/market/deals/{}", d.id), Some(SELLER), None).await;
    assert_eq!(v["linked"], json!([]), "the seller can't see what the lawyer is paid");
    let (_, v) = call("GET", &format!("/api/market/deals/{}", d.id), Some(OWNER), None).await;
    assert_eq!(v["linked"].as_array().unwrap().len(), 1);

    // ---------- limits hold, even when purchases race ----------
    let mut ids = vec![];
    for _ in 0..4 {
        ids.push(made(SELLER, post("sell", "digital", 45.0)).await);
    }
    // $40 is spent today; only one more $45 fits under $100
    let (a, b, c, e) = tokio::join!(
        m::buy(&agent, &ids[0], Opening::default(), LIMITS),
        m::buy(&agent, &ids[1], Opening::default(), LIMITS),
        m::buy(&agent, &ids[2], Opening::default(), LIMITS),
        m::buy(&agent, &ids[3], Opening::default(), LIMITS)
    );
    let alone = [a, b, c, e].into_iter().filter(|r| r.as_ref().unwrap().buyer == AGENT).count();
    assert_eq!(alone, 1);
    assert!(m::buy(&agent, &ids[0], Opening::default(), None).await.is_err(), "no Market plugin, no buying");

    // ---------- closing assets again stops even drafts that were already open ----------
    let h2 = made(SELLER, post("sell", "land", 5_000.0)).await;
    m::review_post(&h2, true, None).await.unwrap();
    let late = m::buy(&Actor::person(STRANGER), &h2, Opening::default(), None).await.unwrap();
    // SAFETY: as above
    unsafe { std::env::remove_var("ORVYN_MARKET_ASSETS") };
    assert!(m::calls(&Actor::person(STRANGER), &late.id, &act("fund")).await.unwrap_err().message.contains("aren't open yet"));
    unsafe { std::env::set_var("ORVYN_MARKET_ASSETS", "on") };

    // ---------- nobody trades with themselves or picks themselves as verifier ----------
    let own = made(OWNER, post("sell", "digital", 5.0)).await;
    assert!(m::buy(&agent, &own, Opening::default(), LIMITS).await.is_err());
    assert!(m::buy(&Actor::person(STRANGER), &ids[0], Opening { verifier: Some(SELLER.into()), ..Default::default() }, None).await.is_err());
    let e = m::create_post(&agent, serde_json::from_value(post("sell", "land", 5_000.0)).unwrap()).await.unwrap_err();
    assert!(e.message.contains("can't hold title"));
    assert_eq!(call("POST", "/api/market", Some(STRANGER), Some(post("sell", "home", 50.0))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(call("POST", "/api/market", None, Some(post("sell", "digital", 5.0))).await.0, StatusCode::UNAUTHORIZED);

    // ---------- a listing taken down can't be paid any more ----------
    let bad = made(SELLER, post("sell", "digital", 5.0)).await;
    let draft = m::buy(&Actor::person(STRANGER), &bad, Opening::default(), None).await.unwrap();
    m::review_post(&bad, false, Some("scam")).await.unwrap();
    assert!(m::calls(&Actor::person(STRANGER), &draft.id, &act("fund")).await.is_err());
}
