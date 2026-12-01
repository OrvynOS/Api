//! Orvyn TCG end to end on a throwaway database: matches (bot, PLAY, duel), clocks, decks,
//! missions and capsules; and lobby seats when several people act at once.
mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use orvyn_api::app;
use orvyn_core::arena::{self, rules::tcg as rules, tcg};
use serde_json::{json, Value};
use tower::ServiceExt;

const A: &str = "0x00000000000000000000000000000000000000a1";
const B: &str = "0x00000000000000000000000000000000000000b2";

async fn call(method: &str, path: &str, who: Option<&str>, body: Value) -> (StatusCode, Value) {
    let mut r = Request::builder().method(method).uri(format!("/api/arena{path}")).header("host", "localhost:3100").header("content-type", "application/json");
    if let Some(a) = who {
        r = r.header("cookie", format!("orvyn_session={}", orvyn_core::auth::create_session(a)));
    }
    let res = app().oneshot(r.body(if body.is_null() { Body::empty() } else { Body::from(body.to_string()) }).unwrap()).await.unwrap();
    let s = res.status();
    let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn act(id: &str, who: &str, a: Value) -> (StatusCode, Value) {
    call("POST", &format!("/tcg/matches/{id}"), Some(who), a).await
}

/// Both people end their turns until round `round`, or the end.
async fn pass_until(id: &str, round: u64) {
    for _ in 0..20 {
        let v = tcg::view(id, None).await.unwrap();
        if v["game"]["over"] == true || v["game"]["round"].as_u64().unwrap() >= round {
            return;
        }
        let active = v["game"]["active"].as_u64().unwrap() as usize;
        let m = arena::get_match(id).await.unwrap().unwrap();
        let who = arena::seats_of(&m).into_iter().find(|s| s.seat == active).unwrap().account.unwrap();
        assert_eq!(act(id, &who, json!({ "type": "endTurn" })).await.0, StatusCode::OK);
    }
}

async fn rating(who: &str) -> Option<i64> {
    let (_, v) = call("GET", "/me", Some(who), Value::Null).await;
    v["ratings"].as_array().unwrap().iter().find(|r| r["game"] == "tcg").and_then(|r| r["rating"].as_i64())
}

async fn home(who: &str) -> Value {
    call("GET", "/tcg", Some(who), Value::Null).await.1
}

fn mission(h: &Value, id: &str) -> Value {
    h["missions"].as_array().unwrap().iter().find(|m| m["id"] == id).unwrap().clone()
}

#[tokio::test]
async fn tcg_end_to_end() {
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let pool = support::shared_db().await;

    assert_eq!(call("GET", "/tcg", None, Value::Null).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call("GET", "/tcg", Some(A), Value::Null).await.0, StatusCode::FORBIDDEN, "no Orvyn ID yet");
    for (who, h) in [(A, "ann"), (B, "ben")] {
        sqlx::query("insert into agent_id_links (label, holder, wallet) values ($1, 'user:' || $2, $2)").bind(h).bind(who).execute(orvyn_core::db::db()).await.unwrap();
        assert_eq!(call("PUT", "/me", Some(who), json!({})).await.0, StatusCode::OK);
    }
    let (h, again) = tokio::join!(home(A), home(A));
    assert_eq!((h["core"].as_i64(), h["cards"].as_object().unwrap().len()), (Some(99), 10));
    assert_eq!((h["staking"]["open"].clone(), h["capsule"]["cost"].clone()), (json!(false), json!(33)));
    let (s, v) = call("POST", "/tcg/staking", Some(A), json!({ "action": "stake", "amount": 1000 })).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(h["cards"], again["cards"], "the starter cards are given once");
    assert_eq!(h["cards"]["courier"], 2);

    // ---------- bot ----------
    let (s, v) = call("POST", "/tcg/bot", Some(A), json!({ "level": "easy" })).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["game"]["active"], 0, "the bot has already moved if it went first");
    assert!(v["game"]["sides"][1]["hand"].is_null() && v["secondsLeft"].is_null());
    assert_eq!(home(A).await["live"], json!(id), "a match to go back to");
    assert_eq!(act(&id, B, json!({ "type": "concede" })).await.0, StatusCode::FORBIDDEN);
    assert_eq!(act(&id, A, json!({ "type": "play", "uid": 9999, "node": 0 })).await.0, StatusCode::BAD_REQUEST);
    for _ in 0..200 {
        let (_, v) = call("GET", &format!("/tcg/matches/{id}"), Some(A), Value::Null).await;
        if v["game"]["over"] == true {
            break;
        }
        let a = v["game"]["legal"][0].clone();
        assert_eq!(act(&id, A, a).await.0, StatusCode::OK);
    }
    let m = arena::get_match(&id).await.unwrap().unwrap();
    assert_eq!(m.status, "done");
    assert_eq!(rating(A).await, None, "bots aren't ranked");
    let h = home(A).await;
    assert!(h["live"].is_null());
    assert_eq!(mission(&h, "play-1")["done"], 1);
    assert!(mission(&h, "cards-15")["done"].as_i64().unwrap() > 0);

    // ---------- missions pay once, even when claimed at the same moment ----------
    let (x, y) = tokio::join!(call("POST", "/tcg/missions/play-1/claim", Some(A), json!({})), call("POST", "/tcg/missions/play-1/claim", Some(A), json!({})));
    assert_eq!([x.0, y.0].iter().filter(|s| **s == StatusCode::OK).count(), 1);
    let h = home(A).await;
    assert_eq!((h["core"].clone(), h["xp"].clone(), h["level"].clone()), (json!(99), json!(20), json!(1)), "missions give XP, never CORE");
    assert_eq!(call("POST", "/tcg/missions/ranked-10/claim", Some(A), json!({})).await.0, StatusCode::CONFLICT);
    sqlx::query("update tcg_claims set period = '2000-01-01'").execute(pool).await.unwrap();
    assert_eq!(mission(&home(A).await, "play-1")["claimed"], false, "daily missions come back");

    // ---------- PLAY: two people looking at once find each other; it's ranked ----------
    let seat = json!({ "game": "tcg", "seat": {} });
    let (x, y) = tokio::join!(call("POST", "/quick", Some(A), seat.clone()), call("POST", "/quick", Some(B), seat.clone()));
    assert_eq!(x.1["id"], y.1["id"], "{} {}", x.1, y.1);
    let id = x.1["id"].as_str().unwrap().to_string();
    pass_until(&id, 3).await;
    assert_eq!(act(&id, B, json!({ "type": "concede" })).await.0, StatusCode::OK);
    assert!(rating(A).await.unwrap() > 1000 && rating(B).await.unwrap() < 1000);
    let h = home(A).await;
    assert_eq!((mission(&h, "ranked-1")["done"].clone(), mission(&h, "duel")["done"].clone()), (json!(1), json!(0)));
    assert!(act(&id, A, json!({ "type": "endTurn" })).await.1["game"]["over"] == true, "over is over");

    // ---------- DUEL: by link, never ranked, and quick concessions earn nothing ----------
    let before = rating(A).await;
    let duel = || async {
        let (_, l) = call("POST", "/lobbies", Some(B), json!({ "game": "tcg", "private": true })).await;
        let id = l["id"].as_str().unwrap().to_string();
        let (_, open) = call("GET", "/lobbies?game=tcg", None, Value::Null).await;
        assert!(open["lobbies"].as_array().unwrap().is_empty(), "duels aren't listed");
        assert_eq!(call("POST", &format!("/matches/{id}/join"), Some(A), json!({})).await.1["status"], "live");
        id
    };
    let id = duel().await;
    act(&id, B, json!({ "type": "concede" })).await;
    assert_eq!(mission(&home(A).await, "duel")["done"], 0, "over before round 3");
    let id = duel().await;
    pass_until(&id, 3).await;
    assert_eq!(call("POST", &format!("/matches/{id}/leave"), Some(B), json!({})).await.0, StatusCode::OK, "leaving concedes");
    assert_eq!(arena::get_match(&id).await.unwrap().unwrap().winner.as_deref(), Some(A));
    assert_eq!(mission(&home(A).await, "duel")["done"], 1);
    assert_eq!(rating(A).await, before);
    let (s, _) = call("POST", "/lobbies", Some(A), json!({ "game": "tcg", "stakeUsd": 5 })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "never for money");

    // ---------- the clock runs with nobody watching, and two missed turns in a row forfeit ----------
    let id = duel().await;
    let late = "update arena_matches set started_at = now() - interval '2 minutes', actions = (select coalesce(jsonb_agg(jsonb_set(a, '{at}', to_jsonb((a->>'at')::bigint - 120000))), '[]') from jsonb_array_elements(actions) a) where id = $1";
    let mut turns = 0;
    while arena::get_match(&id).await.unwrap().unwrap().status == "live" {
        sqlx::query(late).bind(&id).execute(pool).await.unwrap();
        tcg::sweep().await.unwrap();
        turns += 1;
        assert!(turns < 6);
    }
    let m = arena::get_match(&id).await.unwrap().unwrap();
    assert_eq!((turns, m.result.unwrap()["reason"].clone()), (3, json!("forfeit")), "A B B: the second player missed two in a row");

    // ---------- a lobby nobody joins closes; a match that ended in a crash is still closed ----------
    let (_, l) = call("POST", "/quick", Some(A), seat.clone()).await;
    let id = l["id"].as_str().unwrap();
    sqlx::query("update arena_matches set created_at = now() - interval '2 minutes' where id = $1").bind(id).execute(pool).await.unwrap();
    let (_, other) = call("POST", "/quick", Some(B), seat.clone()).await;
    assert_ne!(other["id"], json!(id), "nobody is sent to somebody who has gone");
    tcg::sweep().await.unwrap();
    assert_eq!(arena::get_match(id).await.unwrap().unwrap().status, "cancelled");
    call("POST", &format!("/matches/{}/leave", other["id"].as_str().unwrap()), Some(B), json!({})).await;
    let id = duel().await;
    sqlx::query("update arena_matches set actions = '[{\"p\":0,\"k\":\"act\",\"a\":{\"type\":\"concede\"},\"at\":1}]' where id = $1").bind(&id).execute(pool).await.unwrap();
    tcg::sweep().await.unwrap();
    assert_eq!(arena::get_match(&id).await.unwrap().unwrap().status, "done");

    // ---------- capsules: 99 CORE is three, and there's no other way to get more ----------
    let open = |key: &'static str| call("POST", "/tcg/capsules", Some(A), json!({ "key": key }));
    let (x, y) = tokio::join!(open("same-key-1"), open("same-key-1"));
    assert_eq!((x.0, &x.1), (StatusCode::OK, &y.1), "a retry is the same capsule");
    assert_eq!((x.1["core"].clone(), x.1["cards"].as_array().unwrap().len()), (json!(66), 5));
    assert_eq!(home(A).await["core"], 66, "charged once");
    let r = tokio::join!(open("race-key-1"), open("race-key-2"), open("race-key-3"), open("race-key-4"));
    assert_eq!([r.0.0, r.1.0, r.2.0, r.3.0].iter().filter(|s| **s == StatusCode::OK).count(), 2, "66 CORE is two more, however fast they're opened");
    assert_eq!(home(A).await["core"], 0);
    assert_eq!(open("poor-key-1").await.0, StatusCode::CONFLICT);
    assert!(sqlx::query("update tcg_players set spent = spent + 1 where account_id = $1").bind(A).execute(pool).await.is_err(), "the database itself refuses to overspend");
    for (card, n) in home(A).await["cards"].as_object().unwrap() {
        assert!(n.as_u64().unwrap() as u32 <= rules::max_copies(rules::card(card).unwrap()));
    }
    // what staking has earned counts, and a lower or missing reading never takes it back
    sqlx::query("update tcg_players set earned = 40 where account_id = $1").bind(A).execute(pool).await.unwrap();
    assert_eq!(home(A).await["core"], 40);
    // almost complete: only what's missing, for less; complete: nothing to buy
    for c in rules::CARDS {
        sqlx::query("insert into tcg_cards values ($1, $2, $3) on conflict (account_id, card) do update set count = $3").bind(A).bind(c.id).bind(rules::max_copies(c) as i32).execute(pool).await.unwrap();
    }
    sqlx::query("update tcg_cards set count = 1 where account_id = $1 and card = 'courier'").bind(A).execute(pool).await.unwrap();
    assert_eq!(home(A).await["capsule"], json!({ "cost": 7, "cards": 1, "untilEpic": null }));
    let (_, v) = open("last-key-1").await;
    assert_eq!(v, json!({ "cards": [{ "card": "courier", "new": false }], "cost": 7, "core": 33 }));
    assert!(open("full-key-1").await.1["error"].as_str().unwrap().contains("every card"));
    assert_eq!(home(A).await["core"], 33, "and it costs nothing");

    // ---------- decks: only cards they have ----------
    let mut deck = rules::starter();
    deck[0] = "titan-airframe".into();
    let body = json!({ "name": "Big one", "cards": deck });
    assert_eq!(call("POST", "/tcg/decks", Some(B), body.clone()).await.0, StatusCode::BAD_REQUEST, "Ben doesn't have it");
    let (s, d) = call("POST", "/tcg/decks", Some(A), body).await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    let did = d["id"].as_str().unwrap();
    assert_eq!(call("PUT", &format!("/tcg/decks/{did}"), Some(B), json!({ "name": "Mine", "cards": rules::starter() })).await.0, StatusCode::NOT_FOUND);
    assert_eq!(call("POST", "/tcg/bot", Some(B), json!({ "deckId": did })).await.0, StatusCode::NOT_FOUND);
    assert_eq!(call("POST", "/tcg/bot", Some(A), json!({ "deckId": did })).await.0, StatusCode::CREATED);
    assert_eq!(mission(&home(A).await, "deck")["done"], 1);
}
