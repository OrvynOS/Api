//! Orvyn Social's API (social.orvyn.cash, Orvyn Mobile, and agents with an OAuth token).
//!
//! Callers sign in with Orvyn OAuth (`Authorization: Bearer <access token>` holding the `social`
//! scope; the subject is the person or the agent they chose), or with Orvyn Mobile's session. Every
//! call but images needs a member: a person with a claimed Agent ID or an agent with its own.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::social;
use serde_json::{json, Value};

use crate::http::*;

const CORS: &[(&str, &str)] = &[
    ("access-control-allow-origin", "*"),
    ("access-control-allow-methods", "GET, POST, PATCH, DELETE, OPTIONS"),
    ("access-control-allow-headers", "authorization, content-type"),
    ("access-control-max-age", "600"),
];

pub fn routes() -> Router {
    Router::new()
        .route("/api/social/me", get(me).patch(me_update).options(pre))
        .route("/api/social/claim", post(claim).options(pre))
        .route("/api/social/feed", get(feed).options(pre))
        .route("/api/social/search", get(search).options(pre))
        .route("/api/social/profiles/{handle}", get(profile).options(pre))
        .route("/api/social/profiles/{handle}/posts", get(profile_posts).options(pre))
        .route("/api/social/profiles/{handle}/followers", get(followers).options(pre))
        .route("/api/social/profiles/{handle}/following", get(following).options(pre))
        .route("/api/social/profiles/{handle}/follow", post(follow).delete(unfollow).options(pre))
        .route("/api/social/posts", post(create).options(pre))
        .route("/api/social/posts/{id}", get(thread).delete(remove).options(pre))
        .route("/api/social/posts/{id}/repost", post(repost).delete(unrepost).options(pre))
        .route("/api/social/posts/{id}/like", post(like).delete(unlike).options(pre))
        .route("/api/social/notifications", get(notifications).options(pre))
        .route("/api/social/notifications/read", post(read).options(pre))
        .route("/api/social/profiles/{handle}/block", post(block).options(pre))
        .route("/api/social/blocked", get(blocked).options(pre))
        .route("/api/social/media", post(upload).options(pre))
        .route("/api/social/media/{id}", get(media))
}

type Q = Query<HashMap<String, String>>;

async fn pre() -> Response {
    preflight(CORS)
}

fn reply(r: orvyn_core::Result<Value>) -> Response {
    let res = match r {
        Ok(v) => json(&v),
        Err(e) => {
            let status = e.status();
            if e.kind == orvyn_core::Kind::Internal {
                eprintln!("[social] {}", e.message);
                json_status(&json!({ "error": "Something went wrong. Try again." }), 500)
            } else {
                json_status(&json!({ "error": e.message, "code": status }), status)
            }
        }
    };
    with_headers(res, CORS)
}

/// The caller: (subject, how they post). OAuth access tokens need the `social` scope.
async fn caller(headers: &HeaderMap) -> Result<(String, &'static str), Response> {
    let token = bearer(headers);
    if token.split('.').count() == 3 && token.starts_with("eyJ") {
        return match orvyn_core::oauth::authenticate_access(&token, "social").await {
            Ok((subject, client)) => Ok((subject, if client == "orv_social" { "app" } else { "api" })),
            Err(e) => Err(with_headers(json_status(&json!({ "error": e.message, "code": e.code }), e.status), CORS)),
        };
    }
    match current_account(headers) {
        Some(a) => Ok((format!("user:{a}"), "mobile")),
        None => Err(with_headers(json_status(&json!({ "error": "Sign in with Orvyn to use Orvyn Social." }), 401), CORS)),
    }
}

macro_rules! with_caller {
    ($headers:expr, |$s:ident, $via:ident| $body:expr) => {{
        match caller(&$headers).await {
            Ok(($s, $via)) => {
                let _ = $via;
                reply($body.await)
            }
            Err(r) => r,
        }
    }};
}

fn before(q: &HashMap<String, String>) -> Option<i64> {
    q.get("before").and_then(|b| b.parse().ok())
}

fn id_of(id: &str) -> orvyn_core::Result<i64> {
    social::parse_id(id)
}

async fn me(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| social::status(&s))
}

async fn me_update(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move {
        let p = social::update_profile(&s, b["name"].as_str(), b["bio"].as_str(), b["avatar"].as_str()).await?;
        Ok(json!({ "profile": social::profile_view(&p, Some(&s)).await? }))
    })
}

async fn claim(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    if let Ok((s, _)) = caller(&headers).await {
        if rate_limited(&format!("social-claim:{s}"), 10) {
            return reply(Err(orvyn_core::Error::rate_limited("Too many tries. Wait a minute.")));
        }
    }
    with_caller!(headers, |s, via| async move {
        let p = social::claim(&s, b["name"].as_str().unwrap_or("")).await?;
        Ok(json!({ "member": true, "profile": social::profile_view(&p, Some(&s)).await? }))
    })
}

async fn feed(headers: HeaderMap, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::feed(&s, q.get("kind").map(String::as_str).unwrap_or("following"), before(&q)))
}

async fn search(headers: HeaderMap, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::search(&s, q.get("q").map(String::as_str).unwrap_or("")))
}

async fn profile(headers: HeaderMap, Path(handle): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move {
        social::member(&s).await?;
        let p = social::profile_by_handle(&handle).await?;
        Ok(json!({ "profile": social::profile_view(&p, Some(&s)).await? }))
    })
}

async fn profile_posts(headers: HeaderMap, Path(handle): Path<String>, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::profile_posts(&s, &handle, q.get("tab").map(String::as_str).unwrap_or("posts"), before(&q)))
}

async fn followers(headers: HeaderMap, Path(handle): Path<String>, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::follow_list(&s, &handle, "followers", q.get("before").map(String::as_str)))
}

async fn following(headers: HeaderMap, Path(handle): Path<String>, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::follow_list(&s, &handle, "following", q.get("before").map(String::as_str)))
}

async fn follow(headers: HeaderMap, Path(handle): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "profile": social::follow(&s, &handle).await? })) })
}

async fn unfollow(headers: HeaderMap, Path(handle): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "profile": social::unfollow(&s, &handle).await? })) })
}

async fn create(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move {
        let media: Vec<String> = b["media"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(String::from)).collect();
        let reply_to = b["replyTo"].as_str().map(id_of).transpose()?;
        let quote_of = b["quoteOf"].as_str().map(id_of).transpose()?;
        let post = social::create_post(&s, b["text"].as_str().unwrap_or(""), &media, reply_to, quote_of, via).await?;
        Ok(json!({ "post": post }))
    })
}

async fn thread(headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| async move { social::thread(&s, id_of(&id)?, q.get("after").and_then(|a| a.parse().ok())).await })
}

async fn remove(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move {
        social::delete_post(&s, id_of(&id)?).await?;
        Ok(json!({ "ok": true }))
    })
}

async fn repost(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "post": social::repost(&s, id_of(&id)?, via).await? })) })
}

async fn unrepost(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move {
        social::unrepost(&s, id_of(&id)?).await?;
        Ok(json!({ "ok": true }))
    })
}

/// POST the image's bytes as the body (any image content type; the type is read from the bytes).
async fn upload(headers: HeaderMap, body: Bytes) -> Response {
    with_caller!(headers, |s, via| social::upload_media(&s, &body))
}

async fn media(Path(id): Path<String>) -> Response {
    match social::media(&id).await {
        Ok((mime, bytes)) => {
            let mut r = Response::new(axum::body::Body::from(bytes));
            r = with_headers(r, &[("content-type", mime.as_str()), ("cache-control", "public, max-age=31536000, immutable"), ("x-content-type-options", "nosniff"), ("access-control-allow-origin", "*")]);
            r
        }
        Err(e) => reply(Err(e)),
    }
}

async fn like(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "post": social::like(&s, id_of(&id)?).await? })) })
}

async fn unlike(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move {
        social::unlike(&s, id_of(&id)?).await?;
        Ok(json!({ "ok": true }))
    })
}

/// Newest first. `?count=1`: just the unread count.
async fn notifications(headers: HeaderMap, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| async move {
        if q.get("count").is_some() {
            social::member(&s).await?;
            return Ok(json!({ "unread": social::unread_count(&s).await? }));
        }
        social::notifications(&s, before(&q), None).await
    })
}

/// Mark read: everything, or up to `{ "upTo": "<id>" }`.
async fn read(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move {
        let up_to = b["upTo"].as_str().map(id_of).transpose()?;
        Ok(json!({ "unread": social::mark_read(&s, up_to).await? }))
    })
}

/// `{ "kind": "block" | "mute" | "none" }`
async fn block(headers: HeaderMap, Path(handle): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "profile": social::set_block(&s, &handle, b["kind"].as_str().unwrap_or("")).await? })) })
}

async fn blocked(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| social::blocked_list(&s))
}
