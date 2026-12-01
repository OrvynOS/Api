//! Lobby seats when several people act at once: everyone told they're in has a seat, and people
//! looking for a game at the same moment find each other.
mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use orvyn_api::app;
use orvyn_core::arena;
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call(method: &str, path: &str, who: &str, body: Value) -> (StatusCode, Value) {
    let r = Request::builder().method(method).uri(format!("/api/arena{path}")).header("host", "localhost:3100").header("content-type", "application/json");
    let r = r.header("cookie", format!("orvyn_session={}", orvyn_core::auth::create_session(who)));
    let res = app().oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let s = res.status();
    let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[tokio::test]
async fn seats_are_never_lost() {
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    support::shared_db().await;
    let people: Vec<String> = (1..=6).map(|i| format!("0x{:040x}", 0xf00 + i)).collect();
    for (i, p) in people.iter().enumerate() {
        sqlx::query("insert into agent_id_links (label, holder, wallet) values ($1, 'user:' || $2, $2)").bind(format!("racer{i}")).bind(p).execute(orvyn_core::db::db()).await.unwrap();
        assert_eq!(call("PUT", "/me", p, json!({})).await.0, StatusCode::OK);
    }
    // five people reach for two seats
    let (_, l) = call("POST", "/lobbies", &people[5], json!({ "game": "ace", "seats": 3 })).await;
    let id = l["id"].as_str().unwrap().to_string();
    let path = format!("/matches/{id}/join");
    let j = |i: usize| call("POST", &path, &people[i], json!({}));
    let r = tokio::join!(j(0), j(1), j(2), j(3), j(4));
    let results = [r.0, r.1, r.2, r.3, r.4];
    let seats = arena::seats_of(&arena::get_match(&id).await.unwrap().unwrap());
    for (i, r) in results.iter().enumerate() {
        assert_eq!(r.0 == StatusCode::OK, seats.iter().any(|s| s.account.as_deref() == Some(people[i].as_str())), "person {i}: {}", r.1);
    }
    assert_eq!(seats.len(), 3);

    // somebody leaves as somebody joins: neither undoes the other
    let (_, l) = call("POST", "/lobbies", &people[0], json!({ "game": "ace", "seats": 4 })).await;
    let id = l["id"].as_str().unwrap().to_string();
    let path = format!("/matches/{id}/join");
    call("POST", &path, &people[1], json!({})).await;
    let out = format!("/matches/{id}/leave");
    tokio::join!(call("POST", &out, &people[1], json!({})), call("POST", &path, &people[2], json!({})));
    let mut now: Vec<String> = arena::seats_of(&arena::get_match(&id).await.unwrap().unwrap()).into_iter().filter_map(|s| s.account).collect();
    now.sort();
    assert_eq!(now, [people[0].clone(), people[2].clone()]);

    // two people looking at once get the same lobby
    let q = || json!({ "game": "kizuna", "seat": { "leader": "akane" } });
    let (a, b) = tokio::join!(call("POST", "/quick", &people[3], q()), call("POST", "/quick", &people[4], q()));
    assert_eq!(a.1["id"], b.1["id"], "{} {}", a.1, b.1);
}
