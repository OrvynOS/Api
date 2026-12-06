//! Orvyn OAuth over HTTP: the consent and device pages' backends, developers' apps and
//! connections, and the protocol endpoints (token, device authorization, revoke, userinfo,
//! discovery, JWKS).

use std::collections::{BTreeMap, HashMap};

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use base64::Engine as _;
use orvyn_core::oauth::{self, OAuthError};
use serde_json::{json, Value};

use crate::check::is_url;
use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/oauth/authorize", get(authorize_get).post(authorize_post))
        .route("/api/oauth/clients", get(clients).post(register))
        .route("/api/oauth/clients/{id}", axum::routing::patch(update_client).delete(delete_client))
        .route("/api/oauth/clients/{id}/secret", post(rotate))
        .route("/api/oauth/connections", get(connections).delete(disconnect))
        .route("/api/oauth/device", get(device_get).post(device_post))
        .route("/api/oauth/device_authorization", post(device_authorization).options(preflight_oauth))
        .route("/api/oauth/agent-id/challenge", post(agent_id_challenge).options(preflight_oauth))
        .route("/api/oauth/discovery", get(discovery))
        .route("/api/oauth/jwks", get(jwks))
        .route("/api/oauth/revoke", post(revoke).options(preflight_oauth))
        .route("/api/oauth/token", post(token).options(preflight_oauth))
        .route("/api/oauth/userinfo", get(userinfo).post(userinfo).options(preflight_oauth))
}

type Q = Query<HashMap<String, String>>;

async fn preflight_oauth() -> Response {
    preflight(OAUTH_CORS)
}

/// An OAuth error as the app's pages get it: `{ error: message }` at its status.
fn page_error(e: OAuthError) -> ApiError {
    error(e.message, e.status)
}

fn scope_labels(scope: &[String]) -> Vec<Value> {
    scope.iter().map(|s| json!({ "id": s, "label": oauth::SCOPES.iter().find(|(k, _)| k == s).map(|(_, l)| *l) })).collect()
}

/// Client credentials from HTTP Basic (client_secret_basic), if present.
fn basic_credentials(headers: &HeaderMap) -> (Option<String>, Option<String>) {
    let Some(b64) = header_str(headers, "authorization").and_then(|h| h.strip_prefix("Basic ")) else { return (None, None) };
    let decoded = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok().and_then(|d| String::from_utf8(d).ok()).unwrap_or_default();
    let mut parts = decoded.splitn(2, ':');
    let decode = |s: &str| url::form_urlencoded::parse(format!("x={s}").as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default();
    let id = parts.next().filter(|s| !s.is_empty()).map(|s| decode(&s.replace('+', "%2B")));
    let secret = parts.next().map(|s| decode(&s.replace('+', "%2B")));
    (id, secret)
}

/// Form or JSON body as parameters.
fn form_of(headers: &HeaderMap, body: &[u8]) -> BTreeMap<String, String> {
    if header_str(headers, "content-type").is_some_and(|t| t.contains("application/json")) {
        let v = body_value(body);
        return v
            .as_object()
            .map(|o| o.iter().map(|(k, v)| (k.clone(), match v { Value::String(s) => s.clone(), other => other.to_string() })).collect())
            .unwrap_or_default();
    }
    url::form_urlencoded::parse(body).map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

// ---------- Consent page ----------

/// Checks the request and says who's signed in and who they can sign in as.
async fn authorize_get(headers: HeaderMap, Query(q): Q) -> Reply {
    let params: BTreeMap<String, String> = q.into_iter().collect();
    let req = oauth::parse_authorize_request(&params).await.map_err(|e| error(e.message, 400))?;
    let account = current_account(&headers);
    let subjects = match &account {
        Some(a) => oauth::subjects_for(a).await.map_err(page_error)?,
        None => vec![],
    };
    ok(&json!({ "client": req.client, "scope": scope_labels(&req.scope), "signedIn": account.is_some(), "subjects": subjects }))
}

/// Records the decision and returns where to send the browser.
async fn authorize_post(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    let b = body_value(&body);
    let (Some(params), Some(approve)) = (b["params"].as_str().filter(|p| p.len() <= 4000), b["approve"].as_bool()) else { return err("bad request", 400) };
    if !b["subject"].is_null() && !b["subject"].as_str().is_some_and(|s| s.len() <= 100) {
        return err("bad request", 400);
    }
    let params: BTreeMap<String, String> = url::form_urlencoded::parse(params.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let req = oauth::parse_authorize_request(&params).await.map_err(page_error)?;
    let redirect = if approve {
        let subject = b["subject"].as_str().map(String::from).unwrap_or_else(|| format!("user:{}", account.to_lowercase()));
        oauth::approve_authorization(&account, &req, &subject).await.map_err(page_error)?
    } else {
        oauth::deny_authorization(&req)
    };
    ok(&json!({ "redirect": redirect }))
}

// ---------- Developers' apps ----------

async fn clients(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    ok(&json!({ "clients": oauth::clients_of(&account).await.map_err(page_error)? }))
}

async fn register(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    if rate_limited(&format!("oauth-register:{account}"), 10) {
        return err("too many apps registered, try again later", 429);
    }
    let b = body_value(&body);
    let mut problems: Vec<&str> = vec![];
    if !b["name"].as_str().is_some_and(|n| (1..=60).contains(&n.trim().chars().count())) {
        problems.push("name must be 1-60 characters");
    }
    if !matches!(b["type"].as_str(), Some("public" | "confidential")) {
        problems.push("type must be public or confidential");
    }
    if !b["redirectUris"].as_array().is_some_and(|u| (1..=10).contains(&u.len()) && u.iter().all(|x| x.as_str().is_some_and(|s| s.len() <= 500))) {
        problems.push("give 1-10 redirect URIs");
    }
    let allowed = ["openid", "profile", "email", "wallet", "agent", "offline_access", "social"];
    if !b["scopes"].is_null() && !b["scopes"].as_array().is_some_and(|s| s.len() <= allowed.len() && s.iter().all(|x| x.as_str().is_some_and(|v| allowed.contains(&v)))) {
        problems.push("scopes must be among openid, profile, email, wallet, agent, offline_access, social");
    }
    for (k, max) in [("homepage", 300), ("logoUrl", 500)] {
        if !b[k].is_null() && !b[k].as_str().is_some_and(|s| is_url(s, max)) {
            problems.push(if k == "homepage" { "homepage must be a URL" } else { "logoUrl must be a URL" });
        }
    }
    if !problems.is_empty() {
        return err(problems.join("; "), 400);
    }
    let mut input: oauth::ClientInput = serde_json::from_value(b).map_err(|e| error(e.to_string(), 400))?;
    input.name = input.name.trim().to_string();
    let (client, secret) = oauth::register_client(&account, &input, false, None).await.map_err(page_error)?;
    Ok(json_status(&json!({ "client": client, "secret": secret }), 201))
}

/// Rotate a confidential app's secret (the old one stops working at once).
/// Change one of your apps: name, redirect URIs, scopes, homepage, logo.
async fn update_client(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    let u: oauth::ClientUpdate = serde_json::from_slice(&body).map_err(|_| error("invalid JSON body", 400))?;
    ok(&json!({ "client": oauth::update_client(&account, &id, &u).await.map_err(page_error)? }))
}

/// Delete one of your apps: everyone signed in to it is signed out.
async fn delete_client(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    oauth::delete_client(&account, &id).await.map_err(page_error)?;
    ok(&json!({ "deleted": true }))
}

async fn rotate(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    ok(&json!({ "secret": oauth::rotate_secret(&account, &id).await.map_err(page_error)? }))
}

async fn connections(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    ok(&json!({ "connections": oauth::connected_apps(&account).await.map_err(page_error)? }))
}

async fn disconnect(headers: HeaderMap, Query(q): Q) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    let Some(id) = q.get("id").and_then(|i| i.parse::<i32>().ok()) else { return err("?id= is required", 400) };
    oauth::disconnect_app(&account, id).await.map_err(page_error)?;
    ok(&json!({ "ok": true }))
}

// ---------- Device page ----------

async fn device_get(headers: HeaderMap, Query(q): Q) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    if rate_limited(&format!("oauth-device-lookup:{account}"), 20) {
        return err("too many attempts, try again in a minute", 429);
    }
    let (user_code, client, scope) = oauth::lookup_user_code(q.get("code").map(String::as_str).unwrap_or("")).await.map_err(page_error)?;
    ok(&json!({ "userCode": user_code, "client": client, "scope": scope_labels(&scope), "subjects": oauth::subjects_for(&account).await.map_err(page_error)? }))
}

async fn device_post(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "sign in first")?;
    let b = body_value(&body);
    let (Some(code), Some(approve)) = (b["code"].as_str().filter(|c| c.len() <= 20), b["approve"].as_bool()) else { return err("bad request", 400) };
    if !b["subject"].is_null() && !b["subject"].as_str().is_some_and(|s| s.len() <= 100) {
        return err("bad request", 400);
    }
    ok(&oauth::decide_device(&account, code, approve, b["subject"].as_str()).await.map_err(page_error)?)
}

// ---------- Protocol endpoints ----------

/// RFC 8628 device authorization.
async fn device_authorization(headers: HeaderMap, body: Bytes) -> Reply {
    let ip = header_str(&headers, "x-forwarded-for").and_then(|v| v.split(',').next()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("local").to_string();
    if rate_limited(&format!("oauth-device:{ip}"), 30) {
        return Ok(oauth_json(&json!({ "error": "slow_down", "error_description": "too many requests" }), 429));
    }
    let form = form_of(&headers, &body);
    let client = basic_credentials(&headers).0.or_else(|| form.get("client_id").cloned());
    Ok(match oauth::start_device_authorization(client.as_deref(), form.get("scope").map(String::as_str)).await {
        Ok(v) => oauth_json(&v, 200),
        Err(e) => oauth_error(&e),
    })
}

/// Sign in with Agent ID: the typed data the Agent ID's wallet signs for this client.
async fn agent_id_challenge(headers: HeaderMap, body: Bytes) -> Reply {
    let ip = header_str(&headers, "x-forwarded-for").and_then(|v| v.split(',').next()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("local").to_string();
    if rate_limited(&format!("oauth-agent-id:{ip}"), 30) {
        return Ok(oauth_json(&json!({ "error": "slow_down", "error_description": "too many requests" }), 429));
    }
    let form = form_of(&headers, &body);
    let client = basic_credentials(&headers).0.or_else(|| form.get("client_id").cloned()).unwrap_or_default();
    Ok(match oauth::agent_id_challenge(&client, form.get("agent_id").map(String::as_str).unwrap_or("")).await {
        Ok(v) => oauth_json(&v, 200),
        Err(e) => oauth_error(&e),
    })
}

async fn discovery() -> Reply {
    Ok(with_headers(with_headers(json(&oauth::discovery()), OAUTH_CORS), &[("cache-control", "public, max-age=3600")]))
}

async fn jwks() -> Reply {
    Ok(with_headers(with_headers(json(&oauth::jwks()?), OAUTH_CORS), &[("cache-control", "public, max-age=3600")]))
}

/// RFC 7009 token revocation (refresh tokens; access tokens expire in 15 minutes).
async fn revoke(headers: HeaderMap, body: Bytes) -> Reply {
    let form = form_of(&headers, &body);
    let (id, secret) = basic_credentials(&headers);
    let id = id.or_else(|| form.get("client_id").cloned());
    let secret = secret.or_else(|| form.get("client_secret").cloned());
    Ok(match oauth::revoke_token(form.get("token").map(String::as_str).unwrap_or(""), id.as_deref(), secret.as_deref()).await {
        Ok(()) => empty(200, OAUTH_CORS),
        Err(e) => oauth_error(&e),
    })
}

/// Token endpoint: authorization_code (+PKCE), refresh_token and device_code grants.
async fn token(headers: HeaderMap, body: Bytes) -> Reply {
    let ip = header_str(&headers, "x-forwarded-for").and_then(|v| v.split(',').next()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("local").to_string();
    if rate_limited(&format!("oauth-token:{ip}"), 120) {
        return Ok(oauth_json(&json!({ "error": "slow_down", "error_description": "too many requests" }), 429));
    }
    let form = form_of(&headers, &body);
    let (id, secret) = basic_credentials(&headers);
    Ok(match oauth::token_request(&form, id.as_deref(), secret.as_deref()).await {
        Ok(v) => oauth_json(&v, 200),
        Err(e) => oauth_error(&e),
    })
}

/// OpenID Connect userinfo: the claims the access token's scope releases.
async fn userinfo(headers: HeaderMap) -> Reply {
    Ok(match oauth::userinfo(&bearer(&headers)).await {
        Ok(v) => oauth_json(&v, 200),
        Err(e) => oauth_error(&e),
    })
}
