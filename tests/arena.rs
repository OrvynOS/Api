//! Orvyn Arena end to end on a throwaway database: Orvyn IDs, Kizuna against a bot and against a
//! person, Ace solo races verified by replay, stakes switched off, and the app sign-in hand-off.
mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use orvyn_api::app;
use orvyn_core::arena::rules::ace::{self, Track};
use serde_json::{json, Value};
use tower::ServiceExt;

const LOCAL: &str = "localhost:3100";
const A: &str = "0x00000000000000000000000000000000000000a1";
const B: &str = "0x00000000000000000000000000000000000000b2";

async fn raw(method: &str, path: &str, account: Option<&str>, body: Option<Value>, bearer: bool) -> axum::response::Response {
    let mut req = Request::builder().method(method).uri(path).header("host", LOCAL);
    if let Some(a) = account {
        let t = orvyn_core::auth::create_session(a);
        req = if bearer { req.header("authorization", format!("Bearer {t}")) } else { req.header("cookie", format!("orvyn_session={t}")) };
    }
    let req = match body {
        Some(b) => req.header("content-type", "application/json").body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    app().oneshot(req).await.unwrap()
}

async fn call(method: &str, path: &str, account: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let res = raw(method, path, account, body, false).await;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn arena_end_to_end() {
    support::test_env(&[("BSC_RPC_URL", &support::zero_rpc())]);
    let pool = support::shared_db().await;

    // The catalog: the garage, the tracks, the cast and the cards.
    let (s, cat) = call("GET", "/api/arena", None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(cat["cars"].as_array().unwrap().len(), 8);
    assert_eq!(cat["tracks"].as_array().unwrap().len(), 4);
    assert_eq!(cat["cast"].as_array().unwrap().len(), 8);
    assert_eq!(cat["kizuna"]["leaders"].as_array().unwrap().len(), 8);
    assert_eq!(cat["stakes"]["enabled"], false);
    assert_eq!(cat["stakes"]["feeBps"], 500);

    // Orvyn ID: it's the linked Agent ID.
    let (s, v) = call("GET", "/api/arena/me", Some(A), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["player"].is_null());
    let (s, _) = call("POST", "/api/arena/kizuna/bot", Some(A), Some(json!({ "leader": "akane" }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "no Orvyn ID yet");
    let (s, _) = call("PUT", "/api/arena/me", Some(A), Some(json!({ "character": "akane" }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "no Agent ID linked");
    for (who, name) in [(A, "comet-fan"), (B, "rival")] {
        sqlx::query("insert into agent_id_links (label, holder, wallet) values ($1, 'user:' || $2, $2)").bind(name).bind(who).execute(orvyn_core::db::db()).await.unwrap();
    }
    let (s, v) = call("PUT", "/api/arena/me", Some(A), Some(json!({ "character": "akane" }))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["player"]["handle"], "comet-fan");
    assert_eq!(v["player"]["car"], "kestrel-s", "the character's own car by default");
    let (s, _) = call("PUT", "/api/arena/me", Some(B), Some(json!({ "character": "gouki", "paint": "#0b0d10" }))).await;
    assert_eq!(s, StatusCode::OK);

    // Kizuna against a bot: a real game, then a concession.
    let (s, v) = call("POST", "/api/arena/kizuna/bot", Some(A), Some(json!({ "leader": "akane", "level": "easy" }))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["match"]["id"].as_str().unwrap().to_string();
    let (_, view) = call("GET", &format!("/api/arena/kizuna/{id}"), Some(A), None).await;
    let seat = view["seat"].as_u64().unwrap();
    assert!(view["game"]["sides"][seat as usize]["hand"].is_array());
    assert!(view["game"]["sides"][1 - seat as usize]["hand"].is_null(), "the bot's hand is hidden");
    // wait for our turn (the bot may go first)
    let mut view = view;
    for _ in 0..80 {
        if view["game"]["active"] == json!(seat) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        view = call("GET", &format!("/api/arena/kizuna/{id}"), Some(A), None).await.1;
    }
    assert_eq!(view["game"]["active"], json!(seat), "the bot ended its turn");
    let (s, v) = call("POST", &format!("/api/arena/kizuna/{id}/act"), Some(B), Some(json!({ "action": { "type": "endTurn" } }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "not B's game: {v}");
    let (s, v) = call("POST", &format!("/api/arena/kizuna/{id}/act"), Some(A), Some(json!({ "action": { "type": "concede" } }))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["game"]["over"], true);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let (_, m) = call("GET", &format!("/api/arena/matches/{id}"), Some(A), None).await;
    assert_eq!(m["status"], "done");
    assert!(m["seed"].is_string(), "the seed is revealed at the end");
    let (_, me) = call("GET", "/api/arena/me", Some(A), None).await;
    let k = me["ratings"].as_array().unwrap().iter().find(|r| r["game"] == "kizuna").cloned().unwrap();
    assert_eq!(k["losses"], 1);
    assert!(k["rating"].as_i64().unwrap() < 1000);

    // Kizuna against a person, through a lobby.
    let (s, lob) = call("POST", "/api/arena/lobbies", Some(A), Some(json!({ "game": "kizuna", "seat": { "leader": "mizuki" } }))).await;
    assert_eq!(s, StatusCode::CREATED, "{lob}");
    let lid = lob["id"].as_str().unwrap().to_string();
    let (_, list) = call("GET", "/api/arena/lobbies?game=kizuna", None, None).await;
    assert!(list["lobbies"].as_array().unwrap().iter().any(|l| l["id"] == json!(lid)));
    let (s, j) = call("POST", &format!("/api/arena/matches/{lid}/join"), Some(B), Some(json!({ "seat": { "leader": "gouki" } }))).await;
    assert_eq!(s, StatusCode::OK, "{j}");
    assert_eq!(j["status"], "live");
    let (_, va) = call("GET", &format!("/api/arena/kizuna/{lid}"), Some(A), None).await;
    assert_eq!(va["seat"], 0);
    assert_eq!(va["secondsLeft"].as_u64().map(|s| s > 60), Some(true), "people get a turn timer");
    let (s, _) = call("POST", &format!("/api/arena/kizuna/{lid}/act"), Some(B), Some(json!({ "action": { "type": "endTurn" } }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "not B's turn");
    let (s, _) = call("POST", &format!("/api/arena/kizuna/{lid}/act"), Some(A), Some(json!({ "action": { "type": "endTurn" } }))).await;
    assert_eq!(s, StatusCode::OK);
    let (_, vb) = call("GET", &format!("/api/arena/kizuna/{lid}"), Some(B), None).await;
    assert_eq!(vb["game"]["active"], 1);
    assert!(!vb["game"]["legal"].as_array().unwrap().is_empty());
    let (s, _) = call("POST", &format!("/api/arena/matches/{lid}/leave"), Some(B), None).await;
    assert_eq!(s, StatusCode::OK, "leaving a live game concedes it");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let (_, m) = call("GET", &format!("/api/arena/matches/{lid}"), Some(A), None).await;
    assert_eq!(m["status"], "done");
    assert_eq!(m["winner"], A);
    let (_, board) = call("GET", "/api/arena/leaderboard?game=kizuna", None, None).await;
    assert!(board["players"].as_array().unwrap().iter().any(|p| p["handle"] == "comet-fan"));

    // Ace solo: the server picks the grid; the finish is replayed.
    let (s, v) = call("POST", "/api/arena/ace/solo", Some(A), Some(json!({ "track": "neon-harbor", "car": "halcyon-e", "bots": 3, "level": "easy" }))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let solo = v["solo"].clone();
    let rid = solo["id"].as_str().unwrap().to_string();
    let slot = solo["you"].as_u64().unwrap() as usize;
    assert_eq!(solo["cars"].as_array().unwrap().len(), 4);
    // drive it with a strong bot's inputs, as if a very good player did
    let track = Track::by_id("neon-harbor").unwrap();
    let (run, inputs) = ace::bot_run(&track, ace::car("halcyon-e").unwrap(), slot, 1.0, 99, ace::COUNTDOWN + ace::MAX_TICKS);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&inputs);
    let (s, v) = call("POST", &format!("/api/arena/ace/solo/{rid}/finish"), Some(A), Some(json!({ "inputs": b64 }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "can't finish a two-minute race instantly: {v}");
    sqlx::query("update arena_matches set started_at = now() - interval '10 minutes' where id = $1").bind(&rid).execute(pool).await.unwrap();
    let (s, v) = call("POST", &format!("/api/arena/ace/solo/{rid}/finish"), Some(A), Some(json!({ "inputs": b64 }))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["result"]["you"]["finished"], json!(run.finished), "the server's replay is the race the player drove");
    assert_eq!(v["result"]["you"]["place"], 1, "a perfect driver beats easy bots");
    let (_, t) = call("GET", "/api/arena/ace/times?track=neon-harbor", None, None).await;
    assert_eq!(t["times"][0]["handle"], "comet-fan");

    // Stakes are off until the contract is configured.
    let (s, v) = call("POST", "/api/arena/lobbies", Some(A), Some(json!({ "game": "kizuna", "stakeUsd": 5, "seat": { "leader": "akane" } }))).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");

    // Profiles are public.
    let (s, p) = call("GET", "/api/arena/players/comet-fan", None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(p["recent"].as_array().unwrap().len() >= 3);
    assert!(!p.to_string().contains(A), "a profile doesn't show the wallet");

    // The Vyn apps' hand-off: a one-time code that sets the web session.
    let res = raw("POST", "/api/auth/handoff", Some(A), None, true).await;
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let code = serde_json::from_slice::<Value>(&bytes).unwrap()["code"].as_str().unwrap().to_string();
    let open = |code: String, next: &'static str, header: bool| async move {
        let mut r = Request::builder().uri(format!("/api/auth/handoff?code={code}&next={next}")).header("host", LOCAL);
        if header {
            r = r.header("x-orvyn-handoff", code);
        }
        app().oneshot(r.body(Body::empty()).unwrap()).await.unwrap()
    };
    let res = open(code.clone(), "/games/ace", false).await;
    assert!(res.headers().get("set-cookie").is_none(), "a link alone signs nobody in");
    let res = open(code.clone(), "/games/ace", true).await;
    assert_eq!((res.status(), res.headers()["location"].to_str().unwrap()), (StatusCode::FOUND, "/games/ace"));
    let set = res.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(set.starts_with("orvyn_games=") && set.contains("Path=/api/arena"), "{set}");
    let again = open(code.clone(), "//evil.example", true).await;
    assert!(again.headers().get("set-cookie").is_none(), "codes work once");
    assert_eq!(again.headers()["location"], "/games");
    // the pass plays games and does nothing else
    let pass = set.split(';').next().unwrap().to_string();
    let with = |path: &'static str| {
        let r = Request::builder().uri(path).header("host", LOCAL).header("cookie", pass.clone()).body(Body::empty()).unwrap();
        async move { app().oneshot(r).await.unwrap().status() }
    };
    assert_eq!(with("/api/arena/me").await, StatusCode::OK);
    assert_eq!(with("/api/market/mine").await, StatusCode::UNAUTHORIZED);
    assert_eq!(with("/api/me/agents").await, StatusCode::UNAUTHORIZED);
    let value = pass.split_once('=').unwrap().1;
    assert!(orvyn_core::auth::read_session(Some(value)).is_none(), "not a session");

    // A restart: the race can't be rebuilt, so it's cancelled; the card game is, so its clock runs.
    for (id, game, players) in [("a_lost", "ace", json!([])), ("k_lost", "kizuna", json!([{ "seat": 0, "account": A, "handle": "a", "character": "akane", "leader": "akane" }, { "seat": 1, "account": B, "handle": "b", "character": "gouki", "leader": "gouki" }]))] {
        sqlx::query("insert into arena_matches (id, game, mode, status, seats, players, config, seed, seed_hash, created_by, started_at) values ($1, $2, 'pvp', 'live', 2, $3, '{\"track\":\"neon-harbor\"}', '7', 'h', $4, now() - interval '20 minutes')")
            .bind(id).bind(game).bind(players).bind(A).execute(pool).await.unwrap();
    }
    assert!(orvyn_core::arena::ace::room_or_open("a_lost").await.is_err(), "never run again from the grid");
    orvyn_core::arena::sweep_interrupted().await.unwrap();
    let status = |id: &'static str| async move { orvyn_core::arena::get_match(id).await.unwrap().unwrap().status };
    assert_eq!(status("a_lost").await, "cancelled");
    assert_eq!(status("k_lost").await, "live");
    let late = orvyn_core::arena::finish_match("a_lost", &[(0, 1)], Some(0), json!({})).await.unwrap();
    assert_eq!(late.status, "cancelled", "a cancelled match is never paid");

    // Socket tickets are for one match and one account.
    let t = orvyn_core::arena::ws_ticket(&lid, A);
    assert_eq!(orvyn_core::arena::read_ws_ticket(&t, &lid).as_deref(), Some(A));
    assert_eq!(orvyn_core::arena::read_ws_ticket(&t, &rid), None);
}
