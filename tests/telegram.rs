//! An agent on Telegram through its owner's bot, against a stand-in Bot API and a stand-in model:
//! connecting checks the token and sets a secret webhook, the token is never shown again, only the
//! owner's linked chat is answered unless the owner opens it to everyone, answers only get read-only
//! tools, each chat has the hourly limit, group chats are ignored, and disconnecting stops it.
mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::Request;
use axum::routing::post;
use axum::{Json, Router};
use orvyn_api::app;
use serde_json::{json, Value};
use tower::ServiceExt;

const OWNER: &str = "0x1111111111111111111111111111111111111111";
const TOKEN: &str = "123456789:AAEhBP0av28tNoAnAgoodTokenForTests12345";

#[derive(Clone, Default)]
struct Rec(Arc<Mutex<Vec<(String, Value)>>>);

async fn bot_api(State(r): State<Rec>, Path((bot, method)): Path<(String, String)>, Json(body): Json<Value>) -> Json<Value> {
    r.0.lock().unwrap().push((method.clone(), body));
    if bot != format!("bot{TOKEN}") {
        return Json(json!({ "ok": false, "description": "Unauthorized" }));
    }
    Json(match method.as_str() {
        "getMe" => json!({ "ok": true, "result": { "id": 777, "is_bot": true, "username": "atlas_test_bot" } }),
        _ => json!({ "ok": true, "result": true }),
    })
}

#[derive(Clone, Default)]
struct Model(Arc<Mutex<Vec<Value>>>);

async fn model(State(m): State<Model>, Json(body): Json<Value>) -> impl axum::response::IntoResponse {
    m.0.lock().unwrap().push(body);
    let events = [
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "My wallet holds 0 BNB right now." } }),
        json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" } }),
    ];
    let sse: String = events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect();
    ([("content-type", "text/event-stream")], sse)
}

async fn call(method: &str, path: &str, who: Option<&str>, headers: &[(&str, &str)], body: Option<Value>) -> (u16, Value) {
    let mut r = Request::builder().method(method).uri(path).header("host", "localhost:3100").header("content-type", "application/json");
    if let Some(a) = who {
        r = r.header("cookie", format!("orvyn_session={}", orvyn_core::auth::create_session(a)));
    }
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let res = app().oneshot(r.body(body.map_or(Body::empty(), |b| Body::from(b.to_string()))).unwrap()).await.unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn update(chat: i64, kind: &str, text: &str) -> Value {
    json!({ "update_id": 1, "message": { "message_id": 1, "chat": { "id": chat, "type": kind }, "from": { "id": chat, "first_name": "T" }, "text": text } })
}

/// The next message the bot sends to `chat` after `from` calls.
async fn sent_to(rec: &Rec, from: usize, chat: i64) -> String {
    for _ in 0..100 {
        if let Some((_, b)) = rec.0.lock().unwrap()[from..].iter().find(|(m, b)| m == "sendMessage" && b["chat_id"] == chat.to_string()) {
            return b["text"].as_str().unwrap_or("").to_string();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nothing was sent to {chat}");
}

#[tokio::test]
async fn an_agent_on_its_owners_telegram_bot() {
    let rec = Rec::default();
    let tg = support::serve_forever(Router::new().route("/{bot}/{method}", post(bot_api)).with_state(rec.clone()));
    let stand_in = Model::default();
    let ai = support::serve_forever(Router::new().route("/v1/messages", post(model)).with_state(stand_in.clone()));
    let rpc = support::zero_rpc();
    unsafe {
        std::env::set_var("AGENT_TELEGRAM_API_URL", &tg);
        std::env::set_var("ANTHROPIC_BASE_URL", &ai);
    }
    support::test_env(&[("BSC_RPC_URL", &rpc), ("ORVYN_API_URL", "https://api.orvyn.test")]);
    let db = support::shared_db().await;
    let key = orvyn_core::secrets::encrypt_secret("sk-test", "a1", orvyn_core::secrets::SecretKind::AiKey).unwrap();
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status, launchpad, subscription_active, chat_messages_per_hour) values ('a1', 'atlas', 'Atlas', 'ATL', $1, 'anthropic', 'm', $2, 'x', '0x00000000000000000000000000000000000000a1', '{}', 'live', 'none', true, 2)")
        .bind(OWNER)
        .bind(key)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("insert into agent_plugins (agent_id, plugin_id, config, state) values ('a1', 'trader', '{}', '{}')").execute(db).await.unwrap();

    // ---------- connecting ----------
    assert_eq!(call("POST", "/api/agents/a1/telegram", Some("0x2222222222222222222222222222222222222222"), &[], Some(json!({ "token": TOKEN }))).await.0, 403);
    let (s, v) = call("POST", "/api/agents/a1/telegram", Some(OWNER), &[], Some(json!({ "token": "not a token" }))).await;
    assert!(s == 400 && v["error"].as_str().unwrap().contains("@BotFather"), "{v}");
    let (s, v) = call("POST", "/api/agents/a1/telegram", Some(OWNER), &[], Some(json!({ "token": "123456789:AAEhBP0av28tNoAnAwrongTokenForTests1234" }))).await;
    assert!(s == 400 && v["error"].as_str().unwrap().contains("Unauthorized"), "{v}");
    let (s, v) = call("POST", "/api/agents/a1/telegram", Some(OWNER), &[], Some(json!({ "token": TOKEN }))).await;
    assert_eq!((s, v["username"].as_str(), v["mode"].as_str()), (200, Some("atlas_test_bot"), Some("owner")), "{v}");
    let hook = rec.0.lock().unwrap().iter().find(|(m, _)| m == "setWebhook").unwrap().1.clone();
    assert_eq!(hook["url"], "https://api.orvyn.test/api/telegram/bots/a1");
    let secret = hook["secret_token"].as_str().unwrap().to_string();
    assert!(secret.len() >= 32);
    let (_, v) = call("GET", "/api/agents/a1/telegram", Some(OWNER), &[], None).await;
    assert!(!v.to_string().contains("AAEh") && !v.to_string().contains(&secret), "the token and secret are never shown: {v}");
    let stored: String = sqlx::query_scalar("select token_encrypted from agent_telegram_bots").fetch_one(db).await.unwrap();
    assert!(stored.starts_with("v1:") && !stored.contains("AAEh"), "stored encrypted");

    // ---------- the webhook needs its secret ----------
    let hook_path = "/api/telegram/bots/a1";
    assert_eq!(call("POST", hook_path, None, &[], Some(update(5, "private", "hi"))).await.0, 401);
    assert_eq!(call("POST", hook_path, None, &[("x-telegram-bot-api-secret-token", "wrong")], Some(update(5, "private", "hi"))).await.0, 401);
    let auth = [("x-telegram-bot-api-secret-token", secret.as_str())];

    // ---------- only the owner, until it's opened to everyone ----------
    let n = rec.0.lock().unwrap().len();
    assert_eq!(call("POST", hook_path, None, &auth, Some(update(5, "private", "what do you hold?"))).await.0, 200);
    assert!(sent_to(&rec, n, 5).await.contains("only talk with Atlas's owner"));
    assert!(stand_in.0.lock().unwrap().is_empty(), "the model isn't asked");
    let (_, link) = call("POST", "/api/agents/a1/telegram/link", Some(OWNER), &[], Some(json!({}))).await;
    let code = link["url"].as_str().unwrap().split("start=").nth(1).unwrap().to_string();
    assert!(link["url"].as_str().unwrap().starts_with("https://t.me/atlas_test_bot?start="));
    let n = rec.0.lock().unwrap().len();
    call("POST", hook_path, None, &auth, Some(update(111, "private", &format!("/start {code}")))).await;
    assert!(sent_to(&rec, n, 111).await.starts_with("Linked."));
    let n = rec.0.lock().unwrap().len();
    call("POST", hook_path, None, &auth, Some(update(222, "private", &format!("/start {code}")))).await;
    assert!(sent_to(&rec, n, 222).await.contains("expired or was already used"), "a code works once");

    // The owner asks: the agent answers, with read-only tools only.
    let n = rec.0.lock().unwrap().len();
    call("POST", hook_path, None, &auth, Some(update(111, "private", "How much BNB do you have?"))).await;
    assert_eq!(sent_to(&rec, n, 111).await, "My wallet holds 0 BNB right now.");
    let tools: Vec<String> = stand_in.0.lock().unwrap()[0]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    assert!(tools.contains(&"get_treasury".to_string()) && !tools.iter().any(|t| ["buy_token", "sell_token", "social_post", "orvynpay_send"].contains(&t.as_str())), "{tools:?}");

    // ---------- everyone, with the hourly limit per chat ----------
    let (_, v) = call("PATCH", "/api/agents/a1/telegram", Some(OWNER), &[], Some(json!({ "mode": "everyone" }))).await;
    assert_eq!(v["mode"], "everyone");
    for (i, want) in ["My wallet holds", "My wallet holds", "That's 2 messages this hour"].iter().enumerate() {
        let n = rec.0.lock().unwrap().len();
        call("POST", hook_path, None, &auth, Some(update(5, "private", &format!("question {i}")))).await;
        assert!(sent_to(&rec, n, 5).await.starts_with(want), "message {i}");
    }
    // Groups are ignored.
    let n = rec.0.lock().unwrap().len();
    call("POST", hook_path, None, &auth, Some(update(-100, "group", "hello"))).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!rec.0.lock().unwrap()[n..].iter().any(|(m, _)| m == "sendMessage"));

    // ---------- the same through Vyn (the desktop app) ----------
    assert_eq!(call("GET", "/api/vyn/agents/a1/telegram", Some("0x2222222222222222222222222222222222222222"), &[], None).await.0, 404, "only its owner");
    let (s, v) = call("GET", "/api/vyn/agents/a1/telegram", Some(OWNER), &[], None).await;
    assert_eq!((s, v["username"].as_str(), v["mode"].as_str()), (200, Some("atlas_test_bot"), Some("everyone")));
    assert!(!v.to_string().contains("AAEh"));
    let (_, v) = call("PATCH", "/api/vyn/agents/a1/telegram", Some(OWNER), &[], Some(json!({ "mode": "owner" }))).await;
    assert_eq!(v["mode"], "owner");
    let (_, v) = call("POST", "/api/vyn/agents/a1/telegram/link", Some(OWNER), &[], Some(json!({}))).await;
    assert!(v["url"].as_str().unwrap().starts_with("https://t.me/atlas_test_bot?start="), "{v}");

    // ---------- disconnecting ----------
    assert_eq!(call("DELETE", "/api/agents/a1/telegram", Some(OWNER), &[], None).await, (200, json!({ "ok": true })));
    assert!(rec.0.lock().unwrap().iter().any(|(m, _)| m == "deleteWebhook"));
    assert_eq!(call("POST", hook_path, None, &auth, Some(update(111, "private", "hi"))).await.0, 404);
    let logs: Vec<String> = sqlx::query_scalar("select message from agent_logs where agent_id = 'a1' order by id").fetch_all(db).await.unwrap();
    assert!(logs.iter().any(|l| l.contains("connected the Telegram bot @atlas_test_bot")) && logs.iter().any(|l| l.contains("disconnected")));
}
