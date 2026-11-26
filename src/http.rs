//! What every route shares: errors as `{ error }` JSON, who's signed in (the session cookie or a
//! Bearer session token), API keys, CORS headers and a per-key rate limit.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use orvyn_core::api_clients::{api_caller_for_key, ApiCaller};
use orvyn_core::db::{db, Agent};
use serde::Serialize;
use serde_json::{json, Value};

pub const SESSION_COOKIE: &str = "orvyn_session";

/// A route's error: a response, ready to send.
#[derive(Debug)]
pub struct ApiError(pub Response);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.0
    }
}

pub type Reply = Result<Response, ApiError>;

/// Core errors keep their message and status; unexpected ones become a generic 500 (logged).
impl From<orvyn_core::Error> for ApiError {
    fn from(e: orvyn_core::Error) -> Self {
        let status = e.status();
        if status >= 500 && e.kind == orvyn_core::error::Kind::Internal {
            eprintln!("[api] {}", e.message);
            return ApiError(json_status(&json!({ "error": "something went wrong" }), 500));
        }
        ApiError(json_status(&json!({ "error": e.message }), status))
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        orvyn_core::Error::from(e).into()
    }
}

pub fn json<T: Serialize>(v: &T) -> Response {
    json_status(v, 200)
}

pub fn json_status<T: Serialize>(v: &T, status: u16) -> Response {
    let mut r = axum::Json(v).into_response();
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    r
}

pub fn ok<T: Serialize>(v: &T) -> Reply {
    Ok(json(v))
}

pub fn error(message: impl Into<String>, status: u16) -> ApiError {
    ApiError(json_status(&json!({ "error": message.into() }), status))
}

pub fn err<T>(message: impl Into<String>, status: u16) -> Result<T, ApiError> {
    Err(error(message, status))
}

/// Add headers to a response.
pub fn with_headers(mut r: Response, headers: &[(&str, &str)]) -> Response {
    for (k, v) in headers {
        if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            r.headers_mut().insert(k, v);
        }
    }
    r
}

pub fn empty(status: u16, headers: &[(&str, &str)]) -> Response {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::NO_CONTENT);
    with_headers(r, headers)
}

pub fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub fn bearer(headers: &HeaderMap) -> String {
    let h = header_str(headers, "authorization").unwrap_or("");
    let lower = h.get(..7).map(str::to_ascii_lowercase);
    if lower.as_deref() == Some("bearer ") { h[7..].trim().to_string() } else { String::new() }
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

/// The signed-in account (a lowercase EVM address): the web app's session cookie, or (Orvyn
/// Mobile) the same session token sent as `Authorization: Bearer`. API keys use that header too;
/// they simply aren't session tokens, so they read as no account.
pub fn current_account(headers: &HeaderMap) -> Option<String> {
    if let Some(a) = orvyn_core::auth::read_session(cookie(headers, SESSION_COOKIE).as_deref()) {
        return Some(a);
    }
    let b = bearer(headers);
    if b.is_empty() { None } else { orvyn_core::auth::read_session(Some(&b)) }
}

pub fn require_account(headers: &HeaderMap, message: &str) -> Result<String, ApiError> {
    current_account(headers).ok_or_else(|| error(message, 401))
}

fn production() -> bool {
    std::env::var("NODE_ENV").as_deref() == Ok("production") || std::env::var("ORVYN_ENV").as_deref() == Ok("production")
}

/// The session cookie (7 days), or an expired one to sign out.
pub fn session_cookie(token: Option<&str>) -> String {
    let secure = if production() { "; Secure" } else { "" };
    match token {
        Some(t) => format!("{SESSION_COOKIE}={t}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}{secure}", 7 * 24 * 3600),
        None => format!("{SESSION_COOKIE}=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0"),
    }
}

pub fn set_cookie(mut r: Response, cookie: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(cookie) {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
    r
}

/// The caller behind `Authorization: Bearer <key>`: Orvyn's runtime or an API client.
pub fn api_caller(headers: &HeaderMap) -> Option<ApiCaller> {
    api_caller_for_key(Some(&bearer(headers)))
}

pub fn client_ip(headers: &HeaderMap) -> String {
    header_str(headers, "x-forwarded-for").and_then(|v| v.split(',').next()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "unknown".into())
}

static WINDOWS: LazyLock<Mutex<HashMap<String, (Instant, u32)>>> = LazyLock::new(Default::default);

/// Simple per-key rate limit (per process).
pub fn rate_limited(key: &str, per_minute: u32) -> bool {
    let mut w = WINDOWS.lock().unwrap();
    let now = Instant::now();
    match w.get_mut(key) {
        Some((start, count)) if now.duration_since(*start).as_secs() <= 60 => {
            *count += 1;
            *count > per_minute
        }
        _ => {
            w.insert(key.to_string(), (now, 1));
            false
        }
    }
}

pub async fn load_agent(id: &str) -> Result<Option<Agent>, ApiError> {
    Ok(sqlx::query_as("select * from agents where id = $1").bind(id).fetch_optional(db()).await?)
}

/// Parse a JSON body; `message` on anything unparseable.
pub fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8], message: &str) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|_| error(message, 400))
}

pub fn body_value(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

/// Public read endpoints called from other sites.
pub const PUBLIC_CORS: &[(&str, &str)] = &[("access-control-allow-origin", "*"), ("access-control-allow-methods", "GET, OPTIONS"), ("access-control-allow-headers", "content-type")];

pub fn root_domain() -> String {
    std::env::var("NEXT_PUBLIC_ROOT_DOMAIN").ok().filter(|s| !s.is_empty()).or_else(|| std::env::var("ORVYN_ROOT_DOMAIN").ok().filter(|s| !s.is_empty())).unwrap_or_else(|| "orvyn.cash".into()).to_lowercase()
}

fn env_url(names: &[&str], default: String) -> String {
    names.iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty())).unwrap_or(default).trim_end_matches('/').to_string()
}

pub fn site_url() -> String {
    env_url(&["NEXT_PUBLIC_SITE_URL"], format!("https://{}", root_domain()))
}
pub fn app_url() -> String {
    env_url(&["NEXT_PUBLIC_APP_URL", "ORVYN_APP_URL"], format!("https://app.{}", root_domain()))
}
pub fn api_url() -> String {
    env_url(&["NEXT_PUBLIC_API_URL"], format!("https://api.{}", root_domain()))
}
pub fn docs_url() -> String {
    env_url(&["NEXT_PUBLIC_DOCS_URL"], format!("https://docs.{}", root_domain()))
}

/// Agent public page, e.g. https://atlas1938.orvyn.cash
pub fn agent_page_url(handle: &str) -> String {
    match url::Url::parse(&site_url()) {
        Ok(u) => {
            let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
            format!("{}://{handle}.{}{port}", u.scheme(), u.host_str().unwrap_or(""))
        }
        Err(_) => format!("https://{handle}.{}", root_domain()),
    }
}

#[derive(Debug, PartialEq)]
pub enum HostKind {
    Site,
    App,
    Api,
    Internal,
    Agent(String),
}

pub fn classify_host(host: &str) -> HostKind {
    let hostname = host.split(':').next().unwrap_or("").to_lowercase();
    let root = root_domain();
    let root = root.split(':').next().unwrap_or("").to_string();
    for base in [root.as_str(), "localhost"] {
        if hostname == base || hostname == format!("www.{base}") {
            return HostKind::Site;
        }
        if hostname == format!("app.{base}") {
            return HostKind::App;
        }
        if hostname == format!("api.{base}") {
            return HostKind::Api;
        }
        if let Some(sub) = hostname.strip_suffix(&format!(".{base}")) {
            // Only a single label is an agent handle (no nested subdomains).
            if !sub.is_empty() && !sub.contains('.') && !["www", "app", "api", "docs", "social"].contains(&sub) {
                return HostKind::Agent(sub.to_string());
            }
        }
    }
    HostKind::Internal
}

/// Public OAuth endpoints are called from browsers (SPAs, Vyn's webview) too.
pub const OAUTH_CORS: &[(&str, &str)] = &[("access-control-allow-origin", "*"), ("access-control-allow-methods", "GET, POST, OPTIONS"), ("access-control-allow-headers", "authorization, content-type")];

/// RFC 6749 error responses.
pub fn oauth_error(e: &orvyn_core::oauth::OAuthError) -> Response {
    let mut r = with_headers(json_status(&json!({ "error": e.code, "error_description": e.message }), e.status), OAUTH_CORS);
    r = with_headers(r, &[("cache-control", "no-store")]);
    if e.status == 401 {
        r = with_headers(r, &[("www-authenticate", &format!("Bearer error=\"{}\"", e.code))]);
    }
    if e.code == "server_error" {
        eprintln!("[oauth] {}", e.message);
        return with_headers(json_status(&json!({ "error": "server_error", "error_description": "something went wrong" }), 500), OAUTH_CORS);
    }
    r
}

pub fn oauth_json<T: Serialize>(v: &T, status: u16) -> Response {
    with_headers(json_status(v, status), &[("access-control-allow-origin", "*"), ("access-control-allow-methods", "GET, POST, OPTIONS"), ("access-control-allow-headers", "authorization, content-type"), ("cache-control", "no-store"), ("pragma", "no-cache")])
}

pub fn preflight(cors: &[(&str, &str)]) -> Response {
    empty(204, cors)
}
