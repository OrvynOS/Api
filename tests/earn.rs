//! Orvyn Earn's rules that hold before anything is read from BNB Chain: signed in, a market Earn has,
//! open unless it's closed, and the risks accepted (at the current version). The markets themselves
//! (Aave, Venus and Lista on BNB Chain) are checked against the real chain by
//! crates/core/tests/earn_live.rs, and every deposit and withdrawal call was tried there on mainnet.
mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use orvyn_api::app;
use orvyn_core::earn::{MARKETS, TERMS_VERSION};
use serde_json::{json, Value};
use tower::ServiceExt;

const ME: &str = "0x00000000000000000000000000000000000000a1";

async fn call(method: &str, path: &str, who: Option<&str>, body: Value) -> (StatusCode, Value) {
    let mut r = Request::builder().method(method).uri(path).header("host", "localhost:3100").header("content-type", "application/json");
    if let Some(who) = who {
        r = r.header("cookie", format!("orvyn_session={}", orvyn_core::auth::create_session(who)));
    }
    let res = app().oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let s = res.status();
    let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn deposit(id: &str, amount: &str) -> (u16, Value) {
    let (s, v) = call("POST", "/api/earn/deposit", Some(ME), json!({ "vault": id, "amount": amount })).await;
    (s.as_u16(), v)
}

fn says(r: &(u16, Value), status: u16, text: &str) {
    assert!(r.0 == status && r.1["error"].as_str().unwrap_or("").contains(text), "{r:?} (wanted {status}, {text})");
}

#[tokio::test]
async fn earn_rules() {
    support::test_env(&[]);
    let _ = support::shared_db().await;
    let env = |k: &str, v: &str| unsafe { std::env::set_var(k, v) };

    // three protocols, on BNB Chain, for the coins people hold there
    let protocols: Vec<_> = MARKETS.iter().map(|m| m.protocol.key()).collect();
    for p in ["aave", "venus", "lista"] {
        assert!(protocols.contains(&p), "{p} is in Earn");
    }
    assert!(MARKETS.iter().all(|m| ["USDT", "USDC", "BNB"].contains(&m.asset.symbol())));

    for p in ["deposit", "withdraw", "terms"] {
        assert_eq!(call("POST", &format!("/api/earn/{p}"), None, json!({})).await.0, StatusCode::UNAUTHORIZED);
    }
    says(&deposit("gauntlet-usdc-prime", "10").await, 404, "doesn't have that market");

    // open unless closed
    env("ORVYN_EARN_CLOSED", MARKETS[0].id);
    says(&deposit(MARKETS[0].id, "10").await, 503, "isn't open for deposits");
    env("ORVYN_EARN_CLOSED", "all");
    says(&deposit(MARKETS[1].id, "10").await, 503, "isn't open for deposits");
    env("ORVYN_EARN_CLOSED", "");

    // the risks come first, at the current version
    sqlx::query("delete from earn_terms").execute(orvyn_core::db::db()).await.unwrap();
    says(&deposit(MARKETS[0].id, "10").await, 412, "risks");
    assert_eq!(call("POST", "/api/earn/terms", Some(ME), json!({ "version": 2 })).await.0, StatusCode::CONFLICT);
    says(&deposit(MARKETS[0].id, "10").await, 412, "risks");
    assert_eq!(call("POST", "/api/earn/terms", Some(ME), json!({ "version": TERMS_VERSION })).await.0, StatusCode::OK);
}
