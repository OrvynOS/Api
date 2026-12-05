//! Linking a Binance Agent ID to a person or an agent: one at a time, and the only way to get an
//! Orvyn ID. Runs against a registry the test controls.
mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use orvyn_api::app;
use orvyn_core::{agentid, arena, social};
use serde_json::{json, Value};
use tower::ServiceExt;

/// Who holds each name (by token id, hex), and whether the network is down.
static HOLDERS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);
static DOWN: AtomicBool = AtomicBool::new(false);

fn give(label: &str, wallet: &str) {
    HOLDERS.lock().unwrap().insert(format!("{:064x}", agentid::agent_id_token_id(label)), wallet.trim_start_matches("0x").to_lowercase());
}

fn registry() -> String {
    use axum::routing::post;
    support::serve_forever(axum::Router::new().route(
        "/",
        post(|axum::Json(req): axum::Json<Value>| async move {
            let body = req.to_string();
            let owner = HOLDERS.lock().unwrap().iter().find(|(id, _)| body.contains(id.as_str())).map(|(_, w)| format!("0x{w:0>64}"));
            let mut out = match (req["method"].as_str(), owner) {
                _ if DOWN.load(Ordering::SeqCst) => json!({ "error": { "code": -32000, "message": "node unavailable" } }),
                (Some("eth_call"), Some(o)) => json!({ "result": o }),
                (Some("eth_call"), None) => json!({ "error": { "code": 3, "message": "execution reverted" } }),
                (Some("eth_chainId"), _) => json!({ "result": "0x38" }),
                _ => json!({ "result": "0x0" }),
            };
            out["jsonrpc"] = json!("2.0");
            out["id"] = req["id"].clone();
            axum::Json(out)
        }),
    ))
}

async fn call(method: &str, path: &str, who: &str, body: Value) -> (StatusCode, Value) {
    let r = Request::builder().method(method).uri(path).header("host", "localhost:3100").header("content-type", "application/json");
    let r = r.header("cookie", format!("orvyn_session={}", orvyn_core::auth::create_session(who)));
    let res = app().oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let s = res.status();
    let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

/// An Agent ID's message is EIP-712 typed data (what Binance's Agentic Wallet signs); an ENS name's is text.
fn sign(key: &PrivateKeySigner, message: &str) -> String {
    let sig = match serde_json::from_str::<alloy::dyn_abi::TypedData>(message) {
        Ok(typed) => key.sign_hash_sync(&typed.eip712_signing_hash().unwrap()).unwrap(),
        Err(_) => key.sign_message_sync(message.as_bytes()).unwrap(),
    };
    format!("0x{}", hex::encode(sig.as_bytes()))
}

async fn start(who: &str, name: &str) -> String {
    call("POST", "/api/agent-id/start", who, json!({ "name": name })).await.1["message"].as_str().unwrap().to_string()
}

async fn link(who: &str, name: &str, message: &str, signature: &str) -> (StatusCode, Value) {
    call("PUT", "/api/agent-id", who, json!({ "name": name, "message": message, "signature": signature })).await
}

async fn link_own(who: &str, name: &str) -> (StatusCode, Value) {
    call("PUT", "/api/agent-id", who, json!({ "name": name })).await
}

async fn link_agent(owner: &str, id: &str, name: &str) -> (StatusCode, Value) {
    call("POST", &format!("/api/agents/{id}/agent-id"), owner, json!({ "name": name })).await
}

async fn play(who: &str) -> (StatusCode, Value) {
    call("PUT", "/api/arena/me", who, json!({ "character": "rin" })).await
}

async fn me(who: &str) -> Value {
    call("GET", "/api/arena/me", who, Value::Null).await.1
}

async fn holders(pool: &sqlx::PgPool, label: &str) -> Vec<String> {
    sqlx::query_scalar("select holder from agent_id_links where label = $1").bind(label).fetch_all(pool).await.unwrap()
}

#[tokio::test]
async fn one_person_or_agent_per_agent_id() {
    support::test_env(&[("BSC_RPC_URL", &registry())]);
    let pool = support::shared_db().await;
    let person = |n: u32| format!("0x{n:040x}");
    let (a, b, c, d) = (person(0xa1), person(0xb2), person(0xc3), person(0xd4));
    let (key, other) = (PrivateKeySigner::random(), PrivateKeySigner::random());
    let wallet = format!("{:#x}", key.address());
    let agent = async |id: &str, owner: &str, address: &str| {
        sqlx::query("insert into agents (id, name, symbol, handle, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status) values ($1, $1, 'T', $1, $2, 'x', 'x', 'x', 'x', $3, '{}', 'live')")
            .bind(id).bind(owner).bind(address).execute(pool).await.unwrap();
    };
    agent("bot-c", &c, &person(0xc33)).await;
    agent("bot-a", &a, &wallet).await;

    // ---------- no Agent ID, no Orvyn ID ----------
    assert_eq!(play(&a).await.1["error"], "Link your Binance Agent ID to play.");
    let typed = call("PUT", "/api/arena/me", &a, json!({ "handle": "orvy_comet", "character": "rin" })).await;
    assert_eq!(typed.0, StatusCode::FORBIDDEN, "a name can't be typed in, whatever it starts with");
    assert_eq!(call("POST", "/api/arena/tcg/bot", &a, json!({})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(me(&a).await["player"], Value::Null);

    // ---------- in the wallet they signed in with: no signature ----------
    give("nova", &c);
    assert_eq!(call("POST", "/api/agent-id/start", &c, json!({ "name": "Nova.AI" })).await.1["message"], Value::Null);
    assert_eq!(link_own(&b, "nova").await.0, StatusCode::BAD_REQUEST, "someone else's");
    assert_eq!(link_own(&b, "unminted").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(link_own(&c, "nova").await.1["agentId"]["name"], "nova.ai");
    let (s, v) = play(&c).await;
    assert_eq!((s, &v["player"]["handle"], &v["player"]["agentId"]), (StatusCode::OK, &json!("nova"), &json!(true)));
    // names that could pass for Orvyn can't be a person's, even if they hold them
    give("orvynsupport", &b);
    give("admin", &b);
    assert!(link_own(&b, "orvynsupport").await.0 == StatusCode::BAD_REQUEST && link_own(&b, "admin").await.0 == StatusCode::BAD_REQUEST);

    // ---------- in another wallet: that wallet signs ----------
    give("alice", &wallet);
    assert_eq!(link_own(&a, "alice").await.0, StatusCode::BAD_REQUEST, "no signature");
    // EIP-712 typed data, the only thing Binance's Agentic Wallet signs: no QR code or pairing code
    let started = call("POST", "/api/agent-id/start", &a, json!({ "name": "alice" })).await.1;
    assert_eq!((&started["signType"], &started["signer"]), (&json!("eip712"), &json!(wallet)));
    assert!(started["agenticWallet"]["preview"].as_str().unwrap().starts_with("baw sign-message preview --binanceChainId 56 --signType EIP712"));
    assert!(!started.to_string().to_lowercase().contains("pairing"));
    let m = start(&a, "alice").await;
    let typed: Value = serde_json::from_str(&m).unwrap();
    assert_eq!((&typed["message"]["agentId"], &typed["message"]["holder"], &typed["message"]["target"]), (&json!("alice.ai"), &json!(wallet), &json!(a)));
    let good = sign(&key, &m);
    assert_eq!(link(&a, "alice", &m, &sign(&other, &m)).await.0, StatusCode::FORBIDDEN, "another wallet's signature");
    assert_eq!(link(&b, "alice", &m, &good).await.0, StatusCode::FORBIDDEN, "someone else's session: it names a's account");
    assert_eq!(link(&a, "nova", &m, &good).await.0, StatusCode::FORBIDDEN, "another name");
    let mut to_b = typed.clone();
    to_b["message"]["target"] = json!(b);
    assert_eq!(link(&a, "alice", &to_b.to_string(), &sign(&key, &to_b.to_string())).await.0, StatusCode::FORBIDDEN, "signed for another account");
    assert_eq!(link(&a, "alice", "not typed data", &good).await.0, StatusCode::BAD_REQUEST);
    let mut old = typed.clone();
    old["message"]["issuedAt"] = json!("1767225600");
    assert!(link(&a, "alice", &old.to_string(), &sign(&key, &old.to_string())).await.1["error"].as_str().unwrap().contains("expired"));
    // a 64-byte signature with Binance's signatureRecovery beside it
    let raw = hex::decode(good.trim_start_matches("0x")).unwrap();
    let (s64, rec) = (hex::encode(&raw[..64]), format!("{:02x}", raw[64] - 27));
    let split = call("PUT", "/api/agent-id", &a, json!({ "name": "alice", "message": m, "signature": s64, "signatureRecovery": rec })).await;
    assert_eq!(split.0, StatusCode::OK, "{}", split.1);
    assert_eq!(call("DELETE", "/api/agent-id", &a, json!({})).await.0, StatusCode::OK);
    let m = start(&a, "alice").await;
    let good = sign(&key, &m);
    let (s, v) = link(&a, "alice", &m, &good).await;
    assert_eq!((s, &v["agentId"]["name"], &v["agentId"]["wallet"]), (StatusCode::OK, &json!("alice.ai"), &json!(wallet)));
    assert_eq!(link(&a, "alice", &m, &good).await.0, StatusCode::CONFLICT, "a signature works once");
    assert_eq!(play(&a).await.1["player"]["handle"], "alice");

    // ---------- one person or agent at a time ----------
    // the same wallet's proof doesn't move it to another account
    let m = start(&b, "alice").await;
    let (s, v) = link(&b, "alice", &m, &sign(&key, &m)).await;
    assert_eq!((s, v["error"].as_str().unwrap()), (StatusCode::CONFLICT, "alice.ai is already linked to another account. Unlink it there first."));
    // a refused link doesn't use up the signature
    assert!(!link(&b, "alice", &m, &sign(&key, &m)).await.1["error"].as_str().unwrap().contains("already used"));
    // nor to an agent whose wallet holds it
    let (s, v) = link_agent(&a, "bot-a", "alice").await;
    assert!(s == StatusCode::BAD_REQUEST && v["error"].as_str().unwrap().contains("linked to another account"), "{v}");
    assert_eq!(holders(pool, "alice").await, [format!("user:{a}")]);
    // unlinked, the agent can have it, and then the person can't
    assert_eq!(call("DELETE", "/api/agent-id", &a, Value::Null).await.1["agentId"], Value::Null);
    let (s, v) = link_agent(&a, "bot-a", "alice").await;
    assert_eq!((s, &v["premium"]), (StatusCode::OK, &json!(true)), "{v}");
    let m = start(&a, "alice").await;
    let proof = sign(&key, &m);
    assert_eq!(link(&a, "alice", &m, &proof).await.1["error"], "alice.ai is already linked to an agent. Unlink it there first.");
    assert_eq!(holders(pool, "alice").await, ["agent:bot-a"]);
    // only its owner can unlink an agent's
    assert!(call("DELETE", "/api/agents/bot-a/agent-id", &b, Value::Null).await.0.is_client_error());
    assert_eq!(call("DELETE", "/api/agents/bot-a/agent-id", &a, Value::Null).await.0, StatusCode::OK);
    assert_eq!(call("GET", "/api/agents/bot-a/agent-id", &a, Value::Null).await.1["premium"], false);
    assert_eq!(link(&a, "alice", &m, &proof).await.0, StatusCode::OK);

    // ---------- everyone at once: exactly one gets it ----------
    give("rush", &wallet);
    for n in 0..10 {
        agent(&format!("rush{n}"), &person(0x900 + n), &wallet).await;
    }
    let people = futures_util::future::join_all((0..10).map(|n| {
        let key = key.clone();
        async move {
            let who = format!("0x{:040x}", 0x800 + n);
            let m = start(&who, "rush").await;
            link(&who, "rush", &m, &sign(&key, &m)).await.0
        }
    }));
    let agents = futures_util::future::join_all((0..10).map(|n| async move { link_agent(&format!("0x{:040x}", 0x900 + n), &format!("rush{n}"), "rush").await.0 }));
    let (p, g) = tokio::join!(people, agents);
    let won = p.iter().chain(&g).filter(|s| **s == StatusCode::OK).count();
    assert_eq!((won, holders(pool, "rush").await.len()), (1, 1), "{p:?} {g:?}");
    let badges: i64 = sqlx::query_scalar("select count(*) from agents where agent_id_name = 'rush'").fetch_one(pool).await.unwrap();
    assert_eq!(badges, g.iter().filter(|s| **s == StatusCode::OK).count() as i64, "and only the one that won has the badge");

    // ---------- a person has one at a time too: a new one replaces it ----------
    give("nova2", &c);
    assert_eq!(link_own(&c, "nova2").await.0, StatusCode::OK);
    assert_eq!((me(&c).await["player"]["handle"].clone(), holders(pool, "nova").await.len()), (json!("nova2"), 0));
    // so the freed one can be their agent's
    assert_eq!(link_agent(&c, "bot-c", "nova").await.0, StatusCode::OK);

    // ---------- Orvyn Social uses the same link ----------
    assert_eq!(social::claim(&format!("user:{a}"), "alice").await.unwrap().handle, "alice");
    assert_eq!(social::member(&format!("user:{a}")).await.unwrap().handle, "alice");
    assert!(social::claim(&format!("user:{c}"), "nova").await.is_err(), "it's the agent's");
    assert_eq!(social::member("agent:bot-c").await.unwrap().handle, "nova");
    // joining with one in the wallet they signed in with links it
    give("dora", &d);
    assert_eq!(social::claim(&format!("user:{d}"), "dora").await.unwrap().handle, "dora");
    assert_eq!(holders(pool, "dora").await, [format!("user:{d}")]);
    assert_eq!(agentid::names_of(&[a.to_uppercase().replace("0X", "0x"), b.clone()]).await.unwrap(), [(a.clone(), "alice.ai".to_string())]);

    // ---------- players from before ----------
    let old = person(0x01d);
    sqlx::query("insert into arena_players (account_id, handle, paint, legacy) values ($1, 'zed', '#112233', true)").bind(&old).execute(pool).await.unwrap();
    sqlx::query("insert into arena_ratings (account_id, game, rating, wins) values ($1, 'ace', 1300, 4)").bind(&old).execute(pool).await.unwrap();
    let (s, v) = play(&old).await;
    assert_eq!((s, &v["player"]["handle"], &v["player"]["agentId"]), (StatusCode::OK, &json!("zed"), &json!(false)), "they keep it");
    // until whoever holds that Agent ID links it; they still play and keep everything else
    give("zed", &person(0x2ed));
    assert_eq!(link_own(&person(0x2ed), "zed").await.0, StatusCode::OK);
    assert_eq!(play(&person(0x2ed)).await.1["player"]["handle"], "zed");
    let v = me(&old).await;
    assert!(v["player"]["handle"].as_str().unwrap().starts_with("player_") && v["ratings"][0]["wins"] == 4, "{v}");
    assert!(arena::require_player(&old).await.is_ok());

    // ---------- when the network is down, nothing changes ----------
    sqlx::query("update agent_id_links set verified_at = now() - interval '2 hours'").execute(pool).await.unwrap();
    DOWN.store(true, Ordering::SeqCst);
    agentid::recheck_people().await.unwrap();
    assert!(arena::require_player(&a).await.is_ok() && social::member(&format!("user:{a}")).await.is_ok());
    assert!(link_own(&b, "admin2").await.0.is_server_error());
    DOWN.store(false, Ordering::SeqCst);

    // ---------- the name moves to another wallet ----------
    give("alice", &format!("{:#x}", other.address()));
    let m = start(&b, "alice").await;
    assert_eq!(link(&b, "alice", &m, &sign(&key, &m)).await.0, StatusCode::FORBIDDEN, "the old holder can't link it any more");
    // its new holder can, without waiting for the hourly check
    assert_eq!(link(&b, "alice", &m, &sign(&other, &m)).await.0, StatusCode::OK);
    assert_eq!((holders(pool, "alice").await, play(&b).await.1["player"]["handle"].clone()), (vec![format!("user:{b}")], json!("alice")));
    assert_eq!(social::claim(&format!("user:{b}"), "alice").await.unwrap().handle, "alice");
    assert!(social::member(&format!("user:{a}")).await.is_err());
    // the last player can't play until they link another, and gets everything back when they do
    assert_eq!((me(&a).await["player"].clone(), arena::require_player(&a).await.is_err()), (Value::Null, true));
    assert_eq!(play(&a).await.0, StatusCode::FORBIDDEN);
    sqlx::query("insert into arena_matches (id, game, mode, status, seats, seed, seed_hash, created_by) values ('m1', 'kizuna', 'duel', 'live', 2, 'x', 'x', $1)").bind(&a).execute(pool).await.unwrap();
    sqlx::query("insert into arena_match_players (match_id, account_id, seat) values ('m1', $1, 0)").bind(&a).execute(pool).await.unwrap();
    assert!(me(&a).await["player"].is_object() && arena::require_player(&a).await.is_err(), "but can finish the game they're in");
    give("anna", &a);
    assert_eq!(link_own(&a, "anna").await.0, StatusCode::OK);
    let p = arena::require_player(&a).await.unwrap();
    assert_eq!((p.handle.as_str(), p.character.as_str()), ("anna", "rin"));
    // the hourly check unlinks the ones that moved, and only those
    give("dora", &person(0xfff));
    sqlx::query("update agent_id_links set verified_at = now() - interval '2 hours'").execute(pool).await.unwrap();
    agentid::recheck_people().await.unwrap();
    assert_eq!((holders(pool, "dora").await.len(), holders(pool, "anna").await.len(), holders(pool, "nova").await.len()), (0, 1, 1));

    let r = Request::builder().uri("/api/agent-id").header("host", "localhost:3100").body(Body::empty()).unwrap();
    assert_eq!(app().oneshot(r).await.unwrap().status(), StatusCode::UNAUTHORIZED);
}
