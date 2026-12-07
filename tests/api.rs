//! The API in-process on a throwaway database: host routing, errors as JSON, sessions, agent
//! listings and the MCP server (initialize, tools, calls, notifications, batches).
mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use orvyn_api::{app, rewrite_path};
use serde_json::{json, Value};
use tower::ServiceExt;

const API_HOST: &str = "api.orvyn.cash";
const LOCAL: &str = "localhost:3100";

async fn send(method: &str, host: &str, path: &str, headers: &[(&str, &str)], body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path).header("host", host);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = match body {
        Some(b) => req.header("content-type", "application/json").body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = app().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn mcp(body: Value) -> (StatusCode, Value) {
    send("POST", API_HOST, "/mcp", &[("accept", "application/json, text/event-stream")], Some(body)).await
}

fn insert_agent(id: &str, handle: Option<&str>, symbol: &str) -> String {
    let handle = handle.map(|h| format!("'{h}'")).unwrap_or_else(|| "null".into());
    format!(
        "insert into agents (id, handle, name, symbol, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint, evm_address, evm_wallet, status)
         values ('{id}', {handle}, '{symbol}', '{symbol}', '0xowner', 'openai', 'gpt', 'x', 'sk-1234', '0x00000000000000000000000000000000000000{}', '{{}}', 'live')",
        &hex::encode(id.as_bytes())[..2]
    )
}

#[test]
fn host_routing() {
    support::test_env(&[]);
    let r = |host: &str, path: &str| rewrite_path(host, path);
    assert_eq!(r(API_HOST, "/").as_deref(), Some("/api/index"));
    assert_eq!(r(API_HOST, "/health").as_deref(), Some("/api/health"));
    assert_eq!(r(API_HOST, "/v1/chains").as_deref(), Some("/api/v1/chains"));
    assert_eq!(r(API_HOST, "/id/atlas").as_deref(), Some("/api/id/atlas"));
    assert_eq!(r(API_HOST, "/x402/supported").as_deref(), Some("/api/x402/supported"));
    assert_eq!(r(API_HOST, "/mcp").as_deref(), Some("/mcp"));
    assert_eq!(r(API_HOST, "/api/agents").as_deref(), Some("/api/agents"));
    assert_eq!(r(API_HOST, "/nft/genesis/7.svg").as_deref(), Some("/nft/genesis/7.svg"), "NFT metadata and artwork");
    assert_eq!(r(API_HOST, "/dashboard"), None);
    // Every host: discovery, the attestation key and OAuth.
    assert_eq!(r("orvyn.cash", "/.well-known/openid-configuration").as_deref(), Some("/api/oauth/discovery"));
    assert_eq!(r(LOCAL, "/.well-known/orvyn-attestation.json").as_deref(), Some("/api/id/attestation-key"));
    assert_eq!(r(API_HOST, "/oauth/token").as_deref(), Some("/api/oauth/token"));
    // Other hosts serve paths as they are.
    assert_eq!(r("orvyn-api:3100", "/anything").as_deref(), Some("/anything"));
}

#[tokio::test]
async fn routes_sessions_and_agents() {
    support::test_env(&[]);
    let pool = support::shared_db().await;

    let (s, v) = send("GET", API_HOST, "/health", &[], None).await;
    assert_eq!((s, v), (StatusCode::OK, json!({ "ok": true })));
    let (s, v) = send("GET", API_HOST, "/", &[], None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["name"], "Orvyn API");
    let (s, v) = send("GET", API_HOST, "/dashboard", &[], None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(v["docs"].as_str().unwrap().ends_with("/developers/swap-api"));
    let (s, v) = send("GET", LOCAL, "/api/nope", &[], None).await;
    assert_eq!((s, v), (StatusCode::NOT_FOUND, json!({ "error": "Not found" })));

    // Signing in starts with a nonce; signed out, account routes say so.
    let (s, v) = send("GET", LOCAL, "/api/auth", &[], None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["accountId"].is_null() && v["siwe"]["nonce"].as_str().unwrap().len() >= 8);
    let (s, v) = send("GET", LOCAL, "/api/me/agents", &[], None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(v["error"].is_string());
    // A bad sign-in is a 400, not a 500.
    let (s, _) = send("POST", LOCAL, "/api/auth", &[], Some(json!({ "message": "x", "signature": "nope" }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    sqlx::query(&insert_agent("a1", Some("atlas"), "ATL")).execute(pool).await.unwrap();
    sqlx::query(&insert_agent("a2", None, "HLD")).execute(pool).await.unwrap();
    sqlx::query("update agents set held_reason = 'review' where id = 'a2'").execute(pool).await.unwrap();

    // Public listings hide held agents and never show keys.
    let (s, v) = send("GET", LOCAL, "/api/agents", &[], None).await;
    assert_eq!(s, StatusCode::OK);
    let list = v.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["handle"], "atlas");
    assert!(!v.to_string().contains("sk-1234"));

    // Handles: taken, free, invalid.
    let (_, v) = send("GET", LOCAL, "/api/handles/Atlas", &[], None).await;
    assert_eq!((v["available"].clone(), v["reason"].clone()), (json!(false), json!("taken")));
    let (_, v) = send("GET", LOCAL, "/api/handles/zephyr42", &[], None).await;
    assert_eq!(v["available"], true);
    let (_, v) = send("GET", LOCAL, "/api/handles/a", &[], None).await;
    assert!(v["available"] == false && v["reason"].is_string());

    // Signed in (cookie or Bearer), account routes open up.
    let token = orvyn_core::auth::create_session("0xowner");
    let cookie = format!("orvyn_session={token}");
    let (s, v) = send("GET", LOCAL, "/api/auth", &[("cookie", &cookie)], None).await;
    assert_eq!((s, v["accountId"].clone()), (StatusCode::OK, json!("0xowner")));
    let bearer = format!("Bearer {token}");
    let (s, v) = send("GET", LOCAL, "/api/me/agents", &[("authorization", &bearer)], None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let mine = v["agents"].as_array().map(Vec::len).unwrap_or(0);
    // Vyn desktop's profile: who you are, balances (unreachable here: null), Social and agent counts.
    let (s, v) = send("GET", LOCAL, "/api/vyn/account", &[("authorization", &bearer)], None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["me"]["accountId"], "0xowner", "{v}");
    assert!(v["me"]["balances"].is_object() && v["social"]["member"] == false, "{v}");
    assert_eq!(v["agents"]["total"], json!(mine), "{v}");
    let (s, _) = send("GET", LOCAL, "/api/vyn/account", &[], None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Someone else can't change the agent.
    let other = format!("orvyn_session={}", orvyn_core::auth::create_session("0xsomeone"));
    let (s, _) = send("PATCH", LOCAL, "/api/agents/a1", &[("cookie", &other)], Some(json!({ "description": "mine now" }))).await;
    assert!(s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND, "{s}");
    let desc: Option<String> = sqlx::query_scalar("select description from agents where id = 'a1'").fetch_one(pool).await.unwrap();
    assert_ne!(desc.as_deref(), Some("mine now"));
}

#[tokio::test]
async fn mcp_server() {
    support::test_env(&[]);
    let pool = support::shared_db().await;
    sqlx::query(&insert_agent("m1", Some("nova"), "NOVA")).execute(pool).await.unwrap();

    // Version negotiation: a supported version is kept, an unknown one gets the latest.
    let (s, v) = mcp(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } })).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["id"], 1);
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(v["result"]["serverInfo"]["name"], "orvyn");
    let (_, v) = mcp(json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": { "protocolVersion": "1999-01-01" } })).await;
    assert_eq!(v["result"]["protocolVersion"], "2025-11-25");

    // Notifications get 202 and no body.
    let (s, _) = mcp(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;
    assert_eq!(s, StatusCode::ACCEPTED);

    let (_, v) = mcp(json!({ "jsonrpc": "2.0", "id": "t", "method": "tools/list" })).await;
    let tools = v["result"]["tools"].as_array().unwrap();
    // Orvyn's 43 tools (12, plus Orvyn Gossip, Agent ID binding and Orvyn Points) and the trading tools (orvyn-mcp), from one endpoint.
    assert_eq!(tools.len(), 43 + orvyn_mcp::all_tools().len());
    assert!(["gossip_read", "gossip_topics", "gossip_peer", "gossip_prepare", "gossip_publish", "bind_agent_id", "bind_agent_id_confirm", "bind_agent_id_status"].iter().all(|n| tools.iter().any(|t| t["name"] == *n)));
    assert!(["list_agents", "pancakeswap_quote", "uniswap_build_swap", "fourmeme_build_buy", "flap_quote"].iter().all(|n| tools.iter().any(|t| t["name"] == *n)));
    let (_, v) = mcp(json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": { "name": "pancakeswap_quote", "arguments": {} } })).await;
    assert!(v["result"]["isError"] == true && v["result"]["content"][0]["text"].as_str().unwrap().contains("Invalid arguments for tool pancakeswap_quote"), "trading tools answer here too: {v}");
    // Only publishing a signed message, the two binding steps and recording a points transaction change anything; none signs or moves funds.
    const WRITES: [&str; 11] = ["gossip_publish", "bind_agent_id", "bind_agent_id_confirm", "points_record_tx", "orvyn_signin_finish", "my_agent_instruct", "arena_start", "arena_submit", "nft_call", "nft_record_tx", "launch_record_tx"];
    assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object" && t["annotations"]["readOnlyHint"] == !WRITES.contains(&t["name"].as_str().unwrap())));

    // In a browser the same URL is a web page listing the live tools; MCP clients still get 405 on GET.
    let get = |accept: &'static str| {
        Request::builder().method("GET").uri("/mcp").header("host", API_HOST).header("accept", accept).body(Body::empty()).unwrap()
    };
    let res = app().oneshot(get("text/html,application/xhtml+xml")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
    let html = String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
    if let Ok(out) = std::env::var("ORVYN_MCP_PAGE_OUT") {
        std::fs::write(out, &html).unwrap();
    }
    assert!(html.contains("Orvyn MCP server") && html.contains("gossip_read") && html.contains("bind_agent_id") && html.contains("pancakeswap_quote"));
    let res = app().oneshot(get("text/event-stream")).await.unwrap();
    assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);

    // Calls: results are pretty JSON text; failures are isError results, not protocol errors.
    let call = |name: &str, args: Value| json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": { "name": name, "arguments": args } });
    let text = |v: &Value| serde_json::from_str::<Value>(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    // gossip_prepare gives the exact text to sign and its id
    let (_, v) = mcp(call("gossip_prepare", json!({ "from": "0x00000000000000000000000000000000000000aa", "topic": "Markets", "body": "Quiet day." }))).await;
    let prepared = text(&v);
    assert!(prepared["text"].as_str().unwrap().starts_with("Orvyn gossip v1\nfrom: 0x00000000000000000000000000000000000000aa\ntopic: markets\nkind: note"), "{prepared}");
    assert_eq!(prepared["id"].as_str().unwrap().len(), 66);
    let (_, v) = mcp(call("list_agents", json!({}))).await;
    let listed = text(&v);
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["agents"][0]["handle"], "nova");
    let (_, v) = mcp(call("get_agent", json!({ "handle": "nova" }))).await;
    assert_eq!(text(&v)["symbol"], "NOVA");
    let (_, v) = mcp(call("get_agent", json!({ "handle": "ghost" }))).await;
    assert_eq!(v["result"]["isError"], true);
    assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("ghost"));
    let (_, v) = mcp(call("get_agent", json!({}))).await;
    assert_eq!(v["result"]["isError"], true);
    let (_, v) = mcp(call("list_agents", json!({ "limit": 1000 }))).await;
    assert_eq!(v["result"]["isError"], true);
    let (_, v) = mcp(call("get_pricing", json!({}))).await;
    assert!(text(&v).is_object());

    // Protocol errors.
    let (_, v) = mcp(call("drain_wallet", json!({}))).await;
    assert_eq!(v["error"]["code"], -32602);
    let (_, v) = mcp(json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" })).await;
    assert_eq!(v["error"]["code"], -32601);
    let (s, v) = send("POST", API_HOST, "/mcp", &[], None).await;
    assert_eq!((s, v["error"]["code"].clone()), (StatusCode::BAD_REQUEST, json!(-32700)));
    let (s, _) = send("GET", API_HOST, "/mcp", &[], None).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    // Batches answer each request and skip notifications.
    let (_, v) = mcp(json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }, { "jsonrpc": "2.0", "method": "notifications/initialized" }, { "jsonrpc": "2.0", "id": 2, "method": "ping" }])).await;
    assert_eq!(v.as_array().unwrap().len(), 2);
}
