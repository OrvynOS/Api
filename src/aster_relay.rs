//! `orvyn-api aster-relay`: forwards Orvyn's Aster traffic from a region Aster serves (Render,
//! Singapore). Aster restricts some regions, the US among them, and the API runs in Oregon.
//!
//! It holds no keys and signs nothing: requests arrive already signed by the API (behind the wallet
//! policy) and are passed on unchanged. It only serves requests carrying the shared secret
//! (`x-orvyn-relay`, ASTER_RELAY_SECRET), so it isn't an open proxy.
//!
//! - `/fapi/...`  → https://fapi.asterdex.com (the futures API)
//! - `/bapi/...`  → https://www.asterdex.com (the withdrawal fee)
//! - `/ws/<key>`  → wss://fstream.asterdex.com/ws/<key> (user data streams), as a websocket
//! - `/health`    → ok (no secret: Render's health check)

use axum::body::{Body, Bytes};
use axum::extract::ws::{Message as AxMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as TgMessage;

const HEADER: &str = "x-orvyn-relay";

fn upstream(var: &str, default: &str) -> String {
    std::env::var(var).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.into()).trim_end_matches('/').to_string()
}

fn secret() -> String {
    std::env::var("ASTER_RELAY_SECRET").unwrap_or_default()
}

/// Constant-time comparison of the shared secret.
fn allowed(headers: &HeaderMap) -> bool {
    let want = secret();
    let got = headers.get(HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
    want.len() >= 24 && got.len() == want.len() && got.bytes().zip(want.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

async fn forward(method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let path = uri.path();
    let base = if path.starts_with("/bapi/") { upstream("ASTER_WEB_UPSTREAM", "https://www.asterdex.com") } else { upstream("ASTER_UPSTREAM", "https://fapi.asterdex.com") };
    let url = match uri.query() {
        Some(q) => format!("{base}{path}?{q}"),
        None => format!("{base}{path}"),
    };
    let mut req = orvyn_core::http::client().request(method, url).timeout(std::time::Duration::from_secs(20));
    if let Some(ct) = headers.get("content-type") {
        req = req.header("content-type", ct.as_bytes());
    }
    if !body.is_empty() {
        req = req.body(body);
    }
    match req.send().await {
        Ok(res) => {
            let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let ct = res.headers().get("content-type").cloned();
            let bytes = res.bytes().await.unwrap_or_default();
            let mut r = Response::new(Body::from(bytes));
            *r.status_mut() = status;
            if let Some(ct) = ct {
                r.headers_mut().insert("content-type", ct);
            }
            r
        }
        Err(e) => (StatusCode::BAD_GATEWAY, format!("{{\"code\":-1,\"msg\":\"relay: {e}\"}}")).into_response(),
    }
}

async fn bridge(client: WebSocket, key: String) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let url = format!("{}/ws/{key}", upstream("ASTER_WS_UPSTREAM", "wss://fstream.asterdex.com"));
    let Ok((up, _)) = tokio_tungstenite::connect_async(url).await else { return };
    let (mut up_tx, mut up_rx) = up.split();
    let (mut cl_tx, mut cl_rx) = client.split();
    let down = async {
        while let Some(Ok(m)) = up_rx.next().await {
            let out = match m {
                TgMessage::Text(t) => AxMessage::Text(t.as_str().into()),
                TgMessage::Binary(b) => AxMessage::Binary(b),
                TgMessage::Ping(p) => AxMessage::Ping(p),
                TgMessage::Pong(p) => AxMessage::Pong(p),
                TgMessage::Close(_) => break,
                TgMessage::Frame(_) => continue,
            };
            if cl_tx.send(out).await.is_err() {
                break;
            }
        }
    };
    let upward = async {
        while let Some(Ok(m)) = cl_rx.next().await {
            let out = match m {
                AxMessage::Text(t) => TgMessage::Text(t.as_str().into()),
                AxMessage::Binary(b) => TgMessage::Binary(b),
                AxMessage::Ping(p) => TgMessage::Ping(p),
                AxMessage::Pong(p) => TgMessage::Pong(p),
                AxMessage::Close(_) => break,
            };
            if up_tx.send(out).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        _ = down => {}
        _ = upward => {}
    }
}

async fn handle(req: Request) -> Response {
    let path = req.uri().path().to_string();
    if path == "/health" {
        return "ok".into_response();
    }
    if !allowed(req.headers()) {
        return (StatusCode::FORBIDDEN, "{\"code\":-1,\"msg\":\"relay: not allowed\"}").into_response();
    }
    if let Some(key) = path.strip_prefix("/ws/") {
        let key: String = key.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let (mut parts, _) = req.into_parts();
        return match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(ws) => ws.on_upgrade(move |s| bridge(s, key)),
            Err(e) => e.into_response(),
        };
    }
    if !(path.starts_with("/fapi/") || path.starts_with("/bapi/")) {
        return (StatusCode::NOT_FOUND, "{\"code\":-1,\"msg\":\"relay: unknown path\"}").into_response();
    }
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap_or_default();
    forward(parts.method, parts.uri, parts.headers, bytes).await
}

/// Serve the relay on PORT (default 3100) until stopped.
pub async fn serve() -> anyhow::Result<()> {
    if secret().len() < 24 {
        anyhow::bail!("set ASTER_RELAY_SECRET (24+ characters) for the Aster relay");
    }
    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(3100);
    let app = Router::new().fallback(handle);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    eprintln!("aster relay on :{port}");
    axum::serve(listener, app).await?;
    Ok(())
}
