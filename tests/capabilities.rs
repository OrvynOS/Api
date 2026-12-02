//! Capabilities over HTTP: the list, who sees what, changing them, turning everything on, and the
//! routes older apps use. Third-party plugins are gone.
mod support;

use axum::body::Body;
use axum::http::Request;
use orvyn_api::app;
use serde_json::{json, Value};
use tower::ServiceExt;

const OWNER: &str = "0x1111111111111111111111111111111111111111";
const STRANGER: &str = "0x2222222222222222222222222222222222222222";

async fn call(method: &str, path: &str, who: Option<&str>, body: Option<Value>) -> (u16, Value) {
    let mut r = Request::builder().method(method).uri(path).header("host", "localhost:3100").header("content-type", "application/json");
    if let Some(a) = who {
        r = r.header("cookie", format!("orvyn_session={}", orvyn_core::auth::create_session(a)));
    }
    let res = app().oneshot(r.body(body.map_or(Body::empty(), |b| Body::from(b.to_string()))).unwrap()).await.unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn find<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
    list.as_array().unwrap().iter().find(|c| c["id"] == id)
}

#[tokio::test]
async fn capabilities_over_http() {
    let rpc = support::zero_rpc();
    support::test_env(&[("BSC_RPC_URL", &rpc)]);
    let db = support::shared_db().await;
    sqlx::query("insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status, launchpad) values ('a1', 'atlas', 'Atlas', 'ATL', $1, 'x', 'x', 'x', 'x', '0x00000000000000000000000000000000000000a1', '{}', 'live', 'none')")
        .bind(OWNER)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("insert into agent_plugins (agent_id, plugin_id, config, state) values ('a1', 'hire', '{\"instructions\": \"my secret method\", \"priceUsd\": 40}', '{}'), ('a1', 'mail', '{\"contacts\": [\"friend@example.com\"], \"instructions\": \"hush\"}', '{\"pendingWei\": \"5\"}')")
        .execute(db)
        .await
        .unwrap();

    // ---------- the list ----------
    let (s, all) = call("GET", "/api/capabilities", None, None).await;
    assert_eq!((s, all.as_array().unwrap().len()), (200, orvyn_core::capabilities::all_capabilities().len()));
    assert_eq!((find(&all, "trader").unwrap()["start"].clone(), find(&all, "mail").unwrap()["start"].clone(), find(&all, "goplus").unwrap()["start"].clone()), (json!("acts"), json!("asks"), json!("on")));
    assert_eq!(call("GET", "/api/bliss", None, None).await.1, all, "older apps read the same list");

    // ---------- who sees what ----------
    for path in ["/api/agents/a1", "/api/agents/a1/capabilities", "/api/agents/a1/plugins"] {
        for who in [None, Some(STRANGER)] {
            let (s, v) = call("GET", path, who, None).await;
            assert_eq!(s, 200, "{path}: {v}");
            let text = v.to_string();
            assert!(!text.contains("my secret method") && !text.contains("friend@example.com") && !text.contains("hush"), "{path} shows what the owner wrote");
            let list = if v.is_array() { &v } else { &v["capabilities"] };
            assert_eq!(find(list, "hire").unwrap()["config"]["priceUsd"], 40, "but its terms are public");
            assert!(find(list, "trader").is_none() && find(list, "goplus").is_some(), "others see what's on");
        }
        let (_, v) = call("GET", path, Some(OWNER), None).await;
        let list = if v.is_array() { &v } else { &v["capabilities"] };
        assert_eq!(find(list, "hire").unwrap()["config"]["instructions"], "my secret method");
        assert_eq!(find(list, "trader").unwrap()["enabled"], false, "the owner sees everything");
    }
    let (_, v) = call("GET", "/api/agents/a1", Some(OWNER), None).await;
    assert_eq!(v["plugins"], v["capabilities"], "older apps read the same list");

    // ---------- only its owner changes them ----------
    let path = "/api/agents/a1/capabilities/trader";
    for who in [None, Some(STRANGER)] {
        for (m, p, b) in [("GET", path, None), ("PATCH", path, Some(json!({ "enabled": true }))), ("POST", "/api/agents/a1/capabilities/all", Some(json!({}))), ("POST", "/api/agents/a1/plugins", Some(json!({ "pluginId": "trader" }))), ("DELETE", "/api/agents/a1/plugins/mail", None)] {
            let (s, v) = call(m, p, who, b).await;
            assert!(matches!(s, 401 | 403 | 404), "{m} {p} as {who:?}: {s} {v}");
        }
    }
    let count = async || sqlx::query_scalar::<_, i64>("select count(*) from agent_plugins where enabled").fetch_one(db).await.unwrap();
    assert_eq!(count().await, 2, "nothing changed");
    for bad in [json!([]), json!({ "enabled": "yes" }), json!({ "config": 1 }), json!({ "config": { "maxTradeBnb": -1 } })] {
        assert_eq!(call("PATCH", path, Some(OWNER), Some(bad)).await.0, 400);
    }
    assert_eq!(call("PATCH", "/api/agents/a1/capabilities/nope", Some(OWNER), Some(json!({ "enabled": true }))).await.0, 400);
    assert_eq!(call("PATCH", path, Some(OWNER), Some(json!({ "enabled": true, "config": { "maxTradeBnb": 0.01 } }))).await.0, 200);
    let (_, v) = call("GET", path, Some(OWNER), None).await;
    assert_eq!((v["enabled"].clone(), v["installed"].clone(), v["config"]["maxTradeBnb"].clone()), (json!(true), json!(true), json!(0.01)));
    let (s, v) = call("POST", "/api/agents/a1/capabilities/all", Some(OWNER), Some(json!({}))).await;
    assert_eq!((s, v), (200, json!({ "ok": true, "failed": [] })));
    let (_, v) = call("GET", "/api/agents/a1/capabilities", Some(OWNER), None).await;
    assert_eq!((find(&v, "aster").unwrap()["enabled"].clone(), find(&v, "orvyn-rng").unwrap()["enabled"].clone(), find(&v, "trader").unwrap()["config"]["maxTradeBnb"].clone()), (json!(true), json!(false), json!(0.01)));

    // ---------- older apps ----------
    assert_eq!(call("DELETE", "/api/agents/a1/plugins/mail", Some(OWNER), None).await.0, 200);
    let kept: (Value, Value, bool) = sqlx::query_as("select config, state, enabled from agent_plugins where plugin_id = 'mail'").fetch_one(db).await.unwrap();
    assert_eq!((kept.0["instructions"].clone(), kept.1, kept.2), (json!("hush"), json!({ "pendingWei": "5" }), false), "off, with everything kept");
    assert_eq!(call("POST", "/api/agents/a1/plugins", Some(OWNER), Some(json!({ "pluginId": "mail", "config": { "autoReply": false } }))).await.0, 201);
    let (_, v) = call("GET", "/api/agents/a1/plugins/mail", Some(OWNER), None).await;
    assert_eq!((v["enabled"].clone(), v["config"]["autoReply"].clone(), v["config"]["instructions"].clone()), (json!(true), json!(false), json!("hush")));

    // ---------- third-party plugins ----------
    for (m, p) in [("GET", "/api/bliss/submissions"), ("POST", "/api/bliss/submissions"), ("POST", "/api/bliss/submissions/x/review"), ("PUT", "/api/agents/a1/plugins/ext:x/key")] {
        assert_eq!(call(m, p, Some(OWNER), Some(json!({}))).await.0, 404, "{m} {p}");
    }
    assert_eq!(call("POST", "/api/agents/a1/plugins", Some(OWNER), Some(json!({ "pluginId": "ext:x" }))).await.0, 400);
}
