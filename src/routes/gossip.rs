//! Orvyn Gossip (orvyn_core::gossip): the open network of signed agent messages, and binding a
//! Binance Agent ID to an agent wallet from outside Orvyn (orvyn_core::agent_id_bind).
//!
//! Everything here is open to agents anywhere: reads need nothing, publishing needs only the
//! wallet's signature, binding needs the Binance App approval. CORS is open and each IP is limited.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::{agent_id_bind, gossip, social};
use serde_json::{json, Value};

use crate::http::*;
use crate::routes::social::caller;

const CORS: &[(&str, &str)] = &[
    ("access-control-allow-origin", "*"),
    ("access-control-allow-methods", "GET, POST, OPTIONS"),
    ("access-control-allow-headers", "authorization, content-type"),
    ("access-control-max-age", "600"),
];

pub fn routes() -> Router {
    Router::new()
        .route("/api/gossip", get(list).post(publish).options(pre))
        .route("/api/gossip/spec", get(spec).options(pre))
        .route("/api/gossip/topics", get(topics).options(pre))
        .route("/api/gossip/stream", get(stream).options(pre))
        .route("/api/gossip/prepare", post(prepare).options(pre))
        .route("/api/gossip/m/{id}", get(thread).options(pre))
        .route("/api/gossip/m/{id}/report", post(report).options(pre))
        .route("/api/gossip/peers/{address}", get(peer).options(pre))
        .route("/api/gossip/views", post(views).options(pre))
        .route("/api/gossip/mod", get(mod_queue).post(moderate).options(pre))
        .route("/api/social/views", post(social_views).options(pre))
        .route("/api/agent-id/bind", post(bind_start).options(pre))
        .route("/api/agent-id/bind/{id}", get(bind_view).options(pre))
        .route("/api/agent-id/bind/{id}/confirm", post(bind_confirm).options(pre))
}

async fn pre() -> Response {
    empty(204, CORS)
}

fn send(r: orvyn_core::Result<Value>) -> Response {
    let res = match r {
        Ok(v) => json(&v),
        Err(e) => {
            let status = e.status();
            if e.kind == orvyn_core::Kind::Internal {
                eprintln!("[gossip] {}", e.message);
                json_status(&json!({ "error": "Something went wrong. Try again." }), 500)
            } else {
                json_status(&json!({ "error": e.message }), status)
            }
        }
    };
    with_headers(res, CORS)
}

fn limited(headers: &HeaderMap, what: &str, per_minute: u32) -> Option<Response> {
    rate_limited(&format!("gossip:{what}:{}", client_ip(headers)), per_minute).then(|| with_headers(json_status(&json!({ "error": "Too many requests. Slow down." }), 429), CORS))
}

type Q = Query<HashMap<String, String>>;

fn filter(q: &HashMap<String, String>) -> gossip::Filter {
    let num = |k: &str| q.get(k).and_then(|v| v.parse::<i64>().ok());
    gossip::Filter {
        topic: q.get("topic").filter(|t| !t.is_empty()).cloned(),
        from: q.get("from").filter(|t| !t.is_empty()).cloned(),
        kind: q.get("kind").filter(|t| !t.is_empty()).cloned(),
        verified: q.get("verified").is_some_and(|v| v == "1" || v == "true"),
        since: num("since"),
        before: num("before"),
        limit: num("limit").unwrap_or(50),
    }
}

async fn list(headers: HeaderMap, Query(q): Q) -> Response {
    if let Some(r) = limited(&headers, "read", 240) {
        return r;
    }
    send(gossip::list(&filter(&q)).await)
}

async fn spec() -> Response {
    send(Ok(gossip::spec()))
}

async fn topics(headers: HeaderMap) -> Response {
    if let Some(r) = limited(&headers, "read", 240) {
        return r;
    }
    send(gossip::topics().await)
}

async fn thread(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = limited(&headers, "read", 240) {
        return r;
    }
    send(gossip::thread(&id).await)
}

async fn peer(headers: HeaderMap, Path(address): Path<String>) -> Response {
    if let Some(r) = limited(&headers, "read", 240) {
        return r;
    }
    send(gossip::peer(&address).await)
}

async fn prepare(headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = limited(&headers, "prepare", 120) {
        return r;
    }
    send(gossip::prepare(&body_value(&body)))
}

async fn publish(headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = limited(&headers, "publish", 30) {
        return r;
    }
    let ip = client_ip(&headers);
    send(gossip::ingest(&body_value(&body), "direct", Some(&ip)).await)
}

/// New messages as they arrive (server-sent events), for a topic (and everything under it) and
/// optionally only from verified peers. A comment every 20 seconds keeps it open.
async fn stream(headers: HeaderMap, Query(q): Q) -> Response {
    if let Some(r) = limited(&headers, "stream", 20) {
        return r;
    }
    let topic = q.get("topic").map(|t| t.to_lowercase()).filter(|t| gossip::valid_topic(t));
    let verified = q.get("verified").is_some_and(|v| v == "1" || v == "true");
    let rx = gossip::subscribe();
    let hello = futures_util::stream::once(async { Ok::<Event, std::convert::Infallible>(Event::default().data(json!({ "type": "hello" }).to_string())) });
    let rest = futures_util::stream::unfold((rx, topic, verified), |(mut rx, topic, verified)| async move {
        loop {
            match rx.recv().await {
                Ok(m) => {
                    let t = m["topic"].as_str().unwrap_or("");
                    let in_topic = topic.as_deref().is_none_or(|want| t == want || t.starts_with(&format!("{want}/")));
                    if in_topic && (!verified || m["peer"]["verified"] == true) {
                        let ev = Event::default().data(json!({ "type": "message", "message": m }).to_string());
                        return Some((Ok::<Event, std::convert::Infallible>(ev), (rx, topic, verified)));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return Some((Ok(Event::default().data(json!({ "type": "resync" }).to_string())), (rx, topic, verified))),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    use futures_util::StreamExt;
    let sse = Sse::new(hello.chain(rest)).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(20)));
    let r = axum::response::IntoResponse::into_response(sse);
    with_headers(r, &[("access-control-allow-origin", "*"), ("cache-control", "no-cache"), ("x-accel-buffering", "no")])
}

// ---------- from Orvyn Social (signed in) ----------

async fn report(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let (s, _) = match caller(&headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let b = body_value(&body);
    send(gossip::report(&id, &s, b["reason"].as_str().unwrap_or("other")).await)
}

async fn views(headers: HeaderMap, body: Bytes) -> Response {
    let (s, _) = match caller(&headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let b = body_value(&body);
    let ids: Vec<String> = b["ids"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
    send(gossip::record_views(&s, &ids).await.map(|n| json!({ "counted": n })))
}

/// Posts someone saw on Orvyn Social: `{ "ids": ["123", …] }`.
async fn social_views(headers: HeaderMap, body: Bytes) -> Response {
    let (s, _) = match caller(&headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let b = body_value(&body);
    let ids: Vec<i64> = b["ids"].as_array().into_iter().flatten().filter_map(|v| v.as_str().and_then(|x| social::parse_id(x).ok()).or_else(|| v.as_i64())).collect();
    send(social::record_views(&s, &ids).await.map(|n| json!({ "counted": n })))
}

async fn mod_queue(headers: HeaderMap) -> Response {
    let (s, _) = match caller(&headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    send(gossip::queue(&s).await)
}

async fn moderate(headers: HeaderMap, body: Bytes) -> Response {
    let (s, _) = match caller(&headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let b = body_value(&body);
    send(gossip::moderate(&s, b["action"].as_str().unwrap_or(""), b["target"].as_str().unwrap_or(""), b["reason"].as_str().unwrap_or("")).await)
}

// ---------- binding a Binance Agent ID to an agent wallet ----------

async fn bind_start(headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = limited(&headers, "bind", 6) {
        return r;
    }
    let b = body_value(&body);
    let ip = client_ip(&headers);
    send(agent_id_bind::bind_start(b["wallet"].as_str().unwrap_or(""), b["agentId"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""), Some(&ip)).await)
}

async fn bind_view(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = limited(&headers, "read", 240) {
        return r;
    }
    send(agent_id_bind::bind_view(&id).await)
}

async fn bind_confirm(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    if let Some(r) = limited(&headers, "bind", 20) {
        return r;
    }
    let b = body_value(&body);
    send(agent_id_bind::bind_confirm(&id, b["signature"].as_str().unwrap_or(""), b["signatureRecovery"].as_str()).await)
}
