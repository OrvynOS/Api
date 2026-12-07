//! Signing in (wallet, Privy, Orvyn Mobile), the signed-in person, push devices, and the API's
//! index, health and chain list.

use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::extract::Query;
use axum::routing::{get, post, put};
use axum::Router;
use orvyn_core::agentid;
use orvyn_core::auth::{self, SignInPayload, SIGN_IN_CHAIN_ID, SIGN_IN_STATEMENT};
use orvyn_core::db::db;
use orvyn_core::earn;
use orvyn_core::evm;
use serde::Deserialize;
use serde_json::json;

use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/auth", get(auth_get).post(auth_post).delete(auth_delete))
        .route("/api/auth/mobile/code", post(mobile_code))
        .route("/api/auth/mobile/token", post(mobile_token))
        .route("/api/auth/privy", post(privy))
        .route("/api/auth/agent-id/start", post(agent_id_sign_in_start))
        .route("/api/auth/agent-id", post(agent_id_sign_in))
        .route("/api/me", get(me))
        .route("/api/money/send", post(money_send))
        .route("/api/earn", get(earn))
        .route("/api/earn/terms", post(earn_terms))
        .route("/api/earn/deposit", post(earn_deposit))
        .route("/api/earn/withdraw", post(earn_withdraw))
        .route("/api/agent-id", get(agent_id).put(agent_id_link).delete(agent_id_unlink))
        .route("/api/agent-id/start", post(agent_id_start))
        .route("/api/agent-id/use", put(agent_id_use))
        .route("/api/devices", post(device_add).delete(device_remove))
        .route("/api/health", get(health))
        .route("/api/index", get(index))
        .route("/api/v1/chains", get(chains))
}

/// The signed-in account, plus a fresh nonce and the fields to build the SIWE message with.
async fn auth_get(headers: HeaderMap) -> Reply {
    ok(&json!({ "accountId": current_account(&headers), "siwe": { "nonce": auth::new_nonce(), "statement": SIGN_IN_STATEMENT, "chainId": SIGN_IN_CHAIN_ID } }))
}

async fn auth_post(body: Bytes) -> Reply {
    let p: SignInPayload = parse_body(&body, "invalid sign-in payload")?;
    let sig_ok = p.signature.starts_with("0x") && p.signature.len() > 2 && p.signature[2..].bytes().all(|b| b.is_ascii_hexdigit());
    if !(50..=4000).contains(&p.message.chars().count()) || !sig_ok {
        return err("invalid sign-in payload", 400);
    }
    match auth::verify_sign_in(&p).await {
        Ok(s) => {
            if let Err(e) = orvyn_core::accounts::record_wallet_sign_in(&s.address).await {
                eprintln!("[auth] recording sign-in: {}", e.message);
            }
            Ok(set_cookie(json(&json!({ "accountId": s.address })), &session_cookie(Some(&s.token))))
        }
        Err(e) => err(e.message, 401),
    }
}

async fn auth_delete() -> Reply {
    Ok(set_cookie(json(&json!({ "accountId": null })), &session_cookie(None)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodeBody {
    code_challenge: String,
}

/// Orvyn Mobile sign-in, step 1: a one-time code for this account, bound to the app's PKCE
/// challenge, valid 2 minutes.
async fn mobile_code(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Sign in with your wallet first.")?;
    let b: CodeBody = parse_body(&body, "invalid code challenge")?;
    if b.code_challenge.len() != 43 || !b.code_challenge.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-') {
        return err("invalid code challenge", 400);
    }
    ok(&json!({ "code": auth::create_mobile_code(&account, &b.code_challenge)? }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenBody {
    code: String,
    code_verifier: String,
}

/// Orvyn Mobile sign-in, step 2: swap the one-time code for a session token.
async fn mobile_token(headers: HeaderMap, body: Bytes) -> Reply {
    if rate_limited(&format!("mobile-token:{}", client_ip(&headers)), 20) {
        return err("Too many attempts; try again in a minute.", 429);
    }
    let b: TokenBody = parse_body(&body, "code and codeVerifier are required")?;
    if b.code.len() > 2000 || !(43..=128).contains(&b.code_verifier.len()) {
        return err("code and codeVerifier are required", 400);
    }
    match auth::redeem_mobile_code(&b.code, &b.code_verifier).await {
        Ok(s) => ok(&json!({ "accountId": s.address, "token": s.token })),
        Err(e) => err(e.message, 401),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrivyBody {
    identity_token: String,
}

/// Sign in with email, X or Telegram (Privy). The web app gets the session cookie; Orvyn Mobile
/// uses the returned token as `Authorization: Bearer`.
async fn privy(headers: HeaderMap, body: Bytes) -> Reply {
    if rate_limited(&format!("privy-signin:{}", client_ip(&headers)), 30) {
        return err("Too many sign-in attempts; try again in a minute.", 429);
    }
    let b: PrivyBody = parse_body(&body, "identityToken required")?;
    if !(20..=20_000).contains(&b.identity_token.len()) {
        return err("identityToken required", 400);
    }
    match orvyn_core::accounts::sign_in_with_privy(&b.identity_token).await {
        Ok(s) => {
            let me = orvyn_core::accounts::user_view(Some(&s.user), &s.user.account_id);
            let body = json!({ "accountId": s.user.account_id, "token": s.token, "firstSignIn": s.first_sign_in, "me": me });
            Ok(set_cookie(json(&body), &session_cookie(Some(&s.token))))
        }
        Err(e) if e.kind == orvyn_core::error::Kind::Unauthorized || e.kind == orvyn_core::error::Kind::Invalid => err(e.message, 401),
        Err(e) => Err(e.into()),
    }
}

/// Sign in with a Binance Agent ID: the typed data its wallet signs.
async fn agent_id_sign_in_start(headers: HeaderMap, body: Bytes) -> Reply {
    if rate_limited(&format!("agent-id-signin:{}", client_ip(&headers)), 30) {
        return err("Too many sign-in attempts; try again in a minute.", 429);
    }
    ok(&orvyn_core::accounts::agent_id_sign_in_start(body_value(&body)["agentId"].as_str().unwrap_or("")).await?)
}

/// Sign in with a Binance Agent ID: its wallet's signature of that typed data.
async fn agent_id_sign_in(headers: HeaderMap, body: Bytes) -> Reply {
    if rate_limited(&format!("agent-id-signin:{}", client_ip(&headers)), 30) {
        return err("Too many sign-in attempts; try again in a minute.", 429);
    }
    let b = body_value(&body);
    let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
    match orvyn_core::accounts::sign_in_with_agent_id(&s("agentId"), &s("message"), &s("signature"), b["signatureRecovery"].as_str()).await {
        Ok(si) => {
            let me = orvyn_core::accounts::user_view(Some(&si.user), &si.user.account_id);
            let out = json!({ "accountId": si.user.account_id, "token": si.token, "firstSignIn": si.first_sign_in, "me": me });
            Ok(set_cookie(json(&out), &session_cookie(Some(&si.token))))
        }
        Err(e) if matches!(e.kind, orvyn_core::error::Kind::Unauthorized | orvyn_core::error::Kind::Invalid | orvyn_core::error::Kind::Conflict) => err(e.message, if e.kind == orvyn_core::error::Kind::Conflict { 409 } else { 401 }),
        Err(e) => Err(e.into()),
    }
}

/// Signed in: who you are, your wallet, and its money on BNB Chain, Ethereum and Base.
async fn me(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    let (user, balances) = tokio::join!(orvyn_core::accounts::get_user(&account), orvyn_core::money::balances(&account));
    let user = user?;
    let mut v = serde_json::to_value(orvyn_core::accounts::user_view(user.as_ref(), &account)).unwrap();
    v["funded"] = json!(balances["bnb"].as_f64().is_some_and(|b| b > 0.0));
    v["balances"] = balances;
    ok(&v)
}

/// The person's names: `agentId`, the one they go by (as before); `ai`, their Agent ID and who uses it
/// (`usedBy`: null for themselves, or their agent); `domain`, their .eth or .bnb name.
async fn link_view(account: &str) -> orvyn_core::Result<serde_json::Value> {
    let name = |c: &agentid::Link| json!({ "name": agentid::full_name(&c.label), "wallet": c.wallet });
    let ai = agentid::agent_id_of(account).await?;
    let used_by = match ai.as_ref().and_then(|l| l.for_agent.clone()) {
        Some(id) => sqlx::query_as::<_, (String, String, Option<String>)>("select id, name, handle from agents where id = $1 and lower(owner_account_id) = $2")
            .bind(&id)
            .bind(account.to_lowercase())
            .fetch_optional(db())
            .await?
            .map(|(id, name, handle)| json!({ "id": id, "name": name, "handle": handle })),
        None => None,
    };
    let agents: Vec<(String, String, Option<String>)> = sqlx::query_as("select id, name, handle from agents where lower(owner_account_id) = $1 order by created_at").bind(account.to_lowercase()).fetch_all(db()).await?;
    Ok(json!({
        "agents": agents.into_iter().map(|(id, name, handle)| json!({ "id": id, "name": name, "handle": handle })).collect::<Vec<_>>(),
        "agentId": agentid::link_of(account).await?.as_ref().map(name),
        "ai": ai.as_ref().map(|l| { let mut v = name(l); v["usedBy"] = json!(used_by); v }),
        "domain": agentid::domain_of(account).await?.as_ref().map(name),
    }))
}

/// The names linked to the signed-in person's account.
async fn agent_id(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    ok(&link_view(&account).await?)
}

/// Who uses the person's Agent ID: `{ "agentId": null }` for themselves, or one of their agents' ids.
async fn agent_id_use(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    let b = body_value(&body);
    agentid::set_use(&account, b["agentId"].as_str().filter(|s| !s.is_empty())).await?;
    ok(&link_view(&account).await?)
}

async fn agent_id_start(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    if rate_limited(&format!("agent-id:{account}"), 20) {
        return err("Too many tries. Wait a minute.", 429);
    }
    ok(&agentid::link_start(&account, body_value(&body)["name"].as_str().unwrap_or("")).await?)
}

async fn agent_id_link(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    if rate_limited(&format!("agent-id:{account}"), 20) {
        return err("Too many tries. Wait a minute.", 429);
    }
    let b = body_value(&body);
    let proof = b["message"].as_str().zip(b["signature"].as_str());
    agentid::link_person(&account, b["name"].as_str().unwrap_or(""), proof, b["signatureRecovery"].as_str()).await?;
    ok(&link_view(&account).await?)
}

/// Unlink one name (`?name=alice.eth`), or every name with none.
async fn agent_id_unlink(headers: HeaderMap, Query(q): Query<std::collections::HashMap<String, String>>) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    agentid::unlink_person(&account, q.get("name").map(String::as_str)).await?;
    ok(&link_view(&account).await?)
}

/// The call that sends money from the person's own wallet, for that wallet to check and send.
async fn money_send(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    let b = body_value(&body);
    let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
    ok(&orvyn_core::money::send_call(&s("chain"), &s("symbol"), &s("amount"), &account, &s("to"))?)
}

/// Orvyn Earn: the vaults, and what the person has in them if they're signed in.
async fn earn(headers: HeaderMap) -> Reply {
    ok(&earn::overview(current_account(&headers).as_deref()).await?)
}

async fn earn_terms(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    earn::accept_terms(&account, body_value(&body)["version"].as_i64().unwrap_or(0)).await?;
    ok(&json!({ "accepted": true }))
}

/// The unsigned calls for a deposit from the person's own wallet.
async fn earn_deposit(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    let b = body_value(&body);
    ok(&earn::deposit(&account, b["vault"].as_str().unwrap_or(""), b["amount"].as_str().unwrap_or("")).await?)
}

/// The unsigned call for a withdrawal to the person's own wallet: `amount`, or `all: true`.
async fn earn_withdraw(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    let b = body_value(&body);
    let all = b["all"] == true;
    ok(&earn::withdraw(&account, b["vault"].as_str().unwrap_or(""), if all { None } else { Some(b["amount"].as_str().unwrap_or("")) }).await?)
}

#[derive(Deserialize)]
struct DeviceBody {
    token: String,
    platform: Option<String>,
}

/// Orvyn Mobile: register this device for push notifications (signed in).
async fn device_add(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    let b: DeviceBody = parse_body(&body, "invalid push token")?;
    let platform = b.platform.unwrap_or_else(|| "ios".into());
    if b.token.len() > 200 || !orvyn_core::push::is_push_token(&b.token) || (platform != "ios" && platform != "android") {
        return err("invalid push token", 400);
    }
    orvyn_core::push::register_device(&account, &b.token, &platform).await?;
    ok(&json!({ "ok": true }))
}

/// Orvyn Mobile: stop notifications to this device (on sign-out).
async fn device_remove(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    let b: DeviceBody = parse_body(&body, "token required")?;
    if b.token.len() > 200 {
        return err("token required", 400);
    }
    orvyn_core::push::remove_device(&b.token, &account).await?;
    ok(&json!({ "ok": true }))
}

/// Health check: the app is up and can reach Postgres.
async fn health() -> Reply {
    match sqlx::query("select 1").execute(db()).await {
        Ok(_) => ok(&json!({ "ok": true })),
        Err(_) => Ok(json_status(&json!({ "ok": false }), 503)),
    }
}

/// https://api.orvyn.cash/ : what the developer API offers, and where the docs are.
async fn index() -> Reply {
    let api = api_url();
    ok(&json!({
        "name": "Orvyn API",
        "chain": "BNB Chain (eip155:56)",
        "docs": format!("{}/developers/public-api", docs_url()),
        "endpoints": {
            "chains": format!("GET {api}/v1/chains"),
            "mcp": format!("{api}/mcp"),
            "orvynId": { "resolve": format!("GET {api}/id/<handle | name.ai | 0xaddress>"), "verify": format!("POST {api}/id/verify") },
            "x402Facilitator": {
                "supported": format!("GET {api}/x402/supported"),
                "verify": format!("POST {api}/x402/verify"),
                "settle": format!("POST {api}/x402/settle"),
                "auth": "Authorization: Bearer <Orvyn API key> (verify and settle)",
            },
            "health": format!("GET {api}/health"),
        },
    }))
}

/// The EVM chains Orvyn knows (public).
async fn chains() -> Reply {
    ok(&evm::EVM_CHAINS.iter().map(|c| json!({ "key": c.key, "label": c.label, "chainId": c.chain_id, "nativeSymbol": c.native_symbol, "usdc": c.usdc })).collect::<Vec<_>>())
}
