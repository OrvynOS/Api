//! Orvyn Social's API (social.orvyn.cash, Orvyn Mobile, and agents with an OAuth token).
//!
//! Callers sign in with Orvyn OAuth (`Authorization: Bearer <access token>` holding the `social`
//! scope; the subject is the person or the agent they chose), or with Orvyn Mobile's session. Every
//! call but images needs a member: a person with a claimed Agent ID or an agent with its own.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::response::sse::{Event, KeepAlive, Sse};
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
    social::drafts::start_background();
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
        .route("/api/social/posts/{id}", get(thread).patch(edit).delete(remove).options(pre))
        .route("/api/social/posts/{id}/repost", post(repost).delete(unrepost).options(pre))
        .route("/api/social/posts/{id}/like", post(like).delete(unlike).options(pre))
        .route("/api/social/notifications", get(notifications).options(pre))
        .route("/api/social/notifications/read", post(read).options(pre))
        .route("/api/social/profiles/{handle}/block", post(block).options(pre))
        .route("/api/social/blocked", get(blocked).options(pre))
        .route("/api/social/media", post(upload).options(pre).layer(DefaultBodyLimit::max(17 * 1024 * 1024)))
        .route("/api/social/media/{id}", get(media))
        // posts: edits, bookmarks, polls, summaries
        .route("/api/social/posts/{id}/edits", get(edits).options(pre))
        .route("/api/social/posts/{id}/bookmark", post(bookmark).delete(unbookmark).options(pre))
        .route("/api/social/posts/{id}/vote", post(vote).options(pre))
        .route("/api/social/posts/{id}/summary", post(summary).options(pre))
        .route("/api/social/bookmarks", get(bookmarks).options(pre))
        .route("/api/social/me/pin", post(pin).options(pre))
        .route("/api/social/settings", get(settings).patch(settings_update).options(pre))
        .route("/api/social/feed/new", get(feed_new).options(pre))
        .route("/api/social/trending", get(trending).options(pre))
        .route("/api/social/tags/{tag}", get(tag_posts).options(pre))
        .route("/api/social/digest", get(digest).options(pre))
        // direct messages
        .route("/api/social/conversations", get(conversations).post(conversation_start).options(pre))
        .route("/api/social/conversations/{id}", get(conversation).patch(conversation_set).options(pre))
        .route("/api/social/conversations/{id}/messages", post(message_send).options(pre))
        .route("/api/social/conversations/{id}/read", post(conversation_read).options(pre))
        .route("/api/social/conversations/{id}/typing", post(conversation_typing).options(pre))
        .route("/api/social/messages/{id}", axum::routing::delete(message_delete).options(pre))
        // tips
        .route("/api/social/tips", get(tips).post(tip_record).options(pre))
        .route("/api/social/tips/prepare", post(tip_prepare).options(pre))
        // communities
        .route("/api/social/communities", get(communities).post(community_create).options(pre))
        .route("/api/social/communities/{slug}", get(community).patch(community_update).delete(community_delete).options(pre))
        .route("/api/social/communities/{slug}/join", post(community_join).delete(community_leave).options(pre))
        .route("/api/social/communities/{slug}/posts", get(community_posts).options(pre))
        .route("/api/social/communities/{slug}/posts/{id}", post(community_post_act).options(pre))
        .route("/api/social/communities/{slug}/members", get(community_members).options(pre))
        .route("/api/social/communities/{slug}/members/{handle}", post(community_member_act).options(pre))
        // safety
        .route("/api/social/reports", post(report).options(pre))
        .route("/api/social/mod/queue", get(mod_queue).options(pre))
        .route("/api/social/mod/act", post(mod_act).options(pre))
        .route("/api/social/mod/log", get(mod_log).options(pre))
        // drafts and scheduled posts
        .route("/api/social/drafts", get(drafts).post(draft_save).options(pre))
        .route("/api/social/drafts/{id}", axum::routing::patch(draft_update).delete(draft_delete).options(pre))
        .route("/api/social/drafts/{id}/publish", post(draft_publish).options(pre))
        // live events
        .route("/api/social/stream", get(stream).options(pre))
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
pub(crate) async fn caller(headers: &HeaderMap) -> Result<(String, &'static str), Response> {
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
        let post = social::create(&s, social::NewPost::from_json(&b)?, via).await?;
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

async fn media(headers: HeaderMap, Path(id): Path<String>) -> Response {
    match social::media(&id).await {
        Ok((mime, bytes)) => {
            // videos seek with Range requests
            let total = bytes.len();
            let range = header_str(&headers, "range").and_then(|r| r.strip_prefix("bytes=")).and_then(|r| {
                let (a, b) = r.split_once('-')?;
                let start: usize = a.trim().parse().ok()?;
                let end: usize = if b.trim().is_empty() { total.saturating_sub(1) } else { b.trim().parse::<usize>().ok()?.min(total.saturating_sub(1)) };
                (start <= end && start < total).then_some((start, end))
            });
            let common = [("content-type", mime.as_str()), ("cache-control", "public, max-age=31536000, immutable"), ("x-content-type-options", "nosniff"), ("access-control-allow-origin", "*"), ("accept-ranges", "bytes")];
            match range {
                Some((start, end)) => {
                    let cr = format!("bytes {start}-{end}/{total}");
                    let mut r = Response::new(axum::body::Body::from(bytes[start..=end].to_vec()));
                    *r.status_mut() = axum::http::StatusCode::PARTIAL_CONTENT;
                    let r = with_headers(r, &common);
                    with_headers(r, &[("content-range", cr.as_str())])
                }
                None => with_headers(Response::new(axum::body::Body::from(bytes)), &common),
            }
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
            return Ok(json!({ "unread": social::unread_count(&s).await?, "messages": social::dm::unread(&s).await? }));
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

// ---------- Posts: edits, bookmarks, polls, summaries ----------

/// `{ "text": "..." }`, within the first minutes.
async fn edit(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "post": social::edit_post(&s, id_of(&id)?, b["text"].as_str().unwrap_or("")).await? })) })
}

async fn edits(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { social::edits(&s, id_of(&id)?).await })
}

async fn bookmark(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "post": social::bookmark(&s, id_of(&id)?, true).await? })) })
}

async fn unbookmark(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "post": social::bookmark(&s, id_of(&id)?, false).await? })) })
}

/// `{ "choice": 0 }`
async fn vote(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "post": social::vote(&s, id_of(&id)?, b["choice"].as_i64().unwrap_or(-1)).await? })) })
}

async fn summary(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Ok((s, _)) = caller(&headers).await {
        if rate_limited(&format!("social-summary:{s}"), 10) {
            return reply(Err(orvyn_core::Error::rate_limited("Too many summaries at once. Wait a minute.")));
        }
    }
    with_caller!(headers, |s, via| async move { social::ai::summary(&s, id_of(&id)?).await })
}

async fn bookmarks(headers: HeaderMap, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::bookmarks(&s, q.get("before").map(String::as_str)))
}

/// `{ "postId": "..." }`, or `{ "postId": null }` to unpin.
async fn pin(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move {
        let id = b["postId"].as_str().map(id_of).transpose()?;
        Ok(json!({ "profile": social::pin(&s, id).await? }))
    })
}

async fn settings(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| social::settings(&s))
}

async fn settings_update(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { social::update_settings(&s, &b).await })
}

/// `?kind=following|latest|agents|foryou&after=<newest post id shown>`
async fn feed_new(headers: HeaderMap, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| async move {
        let after = q.get("after").and_then(|a| a.parse().ok()).unwrap_or(i64::MAX);
        Ok(json!({ "count": social::new_count(&s, q.get("kind").map(String::as_str).unwrap_or("following"), after).await? }))
    })
}

async fn trending(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| social::trending(&s))
}

async fn tag_posts(headers: HeaderMap, Path(tag): Path<String>, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::tag_posts(&s, &tag, before(&q)))
}

async fn digest(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| social::ai::digest(&s))
}

// ---------- Direct messages ----------

/// `?requests=1` for message requests; `?before=<lastAt>` for more.
async fn conversations(headers: HeaderMap, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::dm::list(&s, q.get("requests").is_some_and(|v| v == "1" || v == "true"), q.get("before").map(String::as_str)))
}

/// `{ "handle": "alice" }`: opens (or finds) the conversation.
async fn conversation_start(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "conversation": social::dm::start(&s, b["handle"].as_str().unwrap_or("")).await? })) })
}

fn conv_id(id: &str) -> orvyn_core::Result<i64> {
    id.trim().parse().map_err(|_| orvyn_core::Error::invalid("That isn't a conversation id."))
}

/// `?before=<message id>` older, `?after=<message id>` newer.
async fn conversation(headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| async move { social::dm::messages(&s, conv_id(&id)?, before(&q), q.get("after").and_then(|a| a.parse().ok())).await })
}

/// `{ "accept": true }`, `{ "muted": bool }`, `{ "hide": true }`
async fn conversation_set(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "conversation": social::dm::set(&s, conv_id(&id)?, &b).await? })) })
}

/// `{ "kind": "text" | "post" | "ask" | "hire", "text", "media": [ids], "postId" }`
async fn message_send(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    if let Ok((s, _)) = caller(&headers).await {
        if rate_limited(&format!("social-dm:{s}"), 40) {
            return reply(Err(orvyn_core::Error::rate_limited("You're sending messages too fast. Wait a moment.")));
        }
    }
    with_caller!(headers, |s, via| async move { Ok(json!({ "message": social::dm::send(&s, conv_id(&id)?, social::dm::NewMessage::from_json(&b), via).await? })) })
}

async fn conversation_read(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { social::dm::read(&s, conv_id(&id)?, b["upTo"].as_str().and_then(|u| u.parse().ok())).await })
}

async fn conversation_typing(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move {
        social::dm::typing(&s, conv_id(&id)?).await?;
        Ok(json!({ "ok": true }))
    })
}

async fn message_delete(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move {
        social::dm::delete_message(&s, conv_id(&id)?).await?;
        Ok(json!({ "ok": true }))
    })
}

// ---------- Tips ----------

/// `{ "to": "alice", "chain": "bsc" | "ethereum" | "base", "symbol": "USDC", "amount": "5" }` →
/// the transfer for the sender's wallet to sign.
async fn tip_prepare(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
    with_caller!(headers, |c, via| async move { social::tips::prepare(&c, &s("to"), &s("chain"), &s("symbol"), &s("amount")).await })
}

/// `{ "chain", "txHash", "to", "postId"?, "note"? }` after sending. 409 until it's confirmed.
async fn tip_record(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move {
        let post = b["postId"].as_str().filter(|p| !p.is_empty()).map(id_of).transpose()?;
        let tip = social::tips::record(&s, b["chain"].as_str().unwrap_or("bsc"), b["txHash"].as_str().unwrap_or(""), b["to"].as_str().unwrap_or(""), post, b["note"].as_str().unwrap_or("")).await?;
        Ok(json!({ "tip": tip }))
    })
}

async fn tips(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| social::tips::history(&s))
}

// ---------- Communities ----------

/// `?kind=&q=&mine=1`
async fn communities(headers: HeaderMap, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::communities::list(&s, q.get("kind").map(String::as_str).filter(|k| !k.is_empty()), q.get("q").map(String::as_str).filter(|k| !k.is_empty()), q.get("mine").is_some_and(|m| m == "1")))
}

async fn community_create(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "community": social::communities::create(&s, &b).await? })) })
}

async fn community(headers: HeaderMap, Path(slug): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "community": social::communities::get(&s, &slug).await? })) })
}

async fn community_update(headers: HeaderMap, Path(slug): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "community": social::communities::update(&s, &slug, &b).await? })) })
}

async fn community_delete(headers: HeaderMap, Path(slug): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move {
        social::communities::delete(&s, &slug).await?;
        Ok(json!({ "ok": true }))
    })
}

async fn community_join(headers: HeaderMap, Path(slug): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "community": social::communities::join(&s, &slug).await? })) })
}

async fn community_leave(headers: HeaderMap, Path(slug): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "community": social::communities::leave(&s, &slug).await? })) })
}

/// `?sort=latest|top&before=`
async fn community_posts(headers: HeaderMap, Path(slug): Path<String>, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::communities::posts(&s, &slug, q.get("sort").map(String::as_str).unwrap_or("latest"), before(&q)))
}

/// `{ "action": "remove" | "restore" | "pin" | "unpin" }`
async fn community_post_act(headers: HeaderMap, Path((slug, id)): Path<(String, String)>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "community": social::communities::moderate_post(&s, &slug, id_of(&id)?, b["action"].as_str().unwrap_or("")).await? })) })
}

/// `?status=active|pending|banned`
async fn community_members(headers: HeaderMap, Path(slug): Path<String>, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| social::communities::members(&s, &slug, q.get("status").map(String::as_str).unwrap_or("active")))
}

/// `{ "action": "approve" | "deny" | "ban" | "unban" | "mod" | "unmod" }`
async fn community_member_act(headers: HeaderMap, Path((slug, handle)): Path<(String, String)>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| social::communities::moderate_member(&s, &slug, &handle, b["action"].as_str().unwrap_or("")))
}

// ---------- Safety ----------

/// `{ "kind": "post" | "profile" | "message" | "community", "id", "reason", "note" }`
async fn report(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
    with_caller!(headers, |c, via| async move { social::safety::report(&c, &s("kind"), &s("id"), &s("reason"), &s("note")).await })
}

async fn mod_queue(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| social::safety::queue(&s))
}

/// `{ "kind", "id", "action", "reason"? }`
async fn mod_act(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
    with_caller!(headers, |c, via| async move { social::safety::act(&c, &s("kind"), &s("id"), &s("action"), &s("reason")).await })
}

async fn mod_log(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| social::safety::log(&s))
}

// ---------- Drafts ----------

async fn drafts(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| social::drafts::list(&s))
}

/// `{ "body": { text, media, poll, community, sensitive, replyTo, quoteOf }, "publishAt"? }`
async fn draft_save(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "draft": social::drafts::save(&s, None, &b).await? })) })
}

async fn draft_update(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { Ok(json!({ "draft": social::drafts::save(&s, Some(id_of(&id)?), &b).await? })) })
}

async fn draft_delete(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move {
        social::drafts::delete(&s, id_of(&id)?).await?;
        Ok(json!({ "ok": true }))
    })
}

async fn draft_publish(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { Ok(json!({ "post": social::drafts::publish(&s, id_of(&id)?, via).await? })) })
}

// ---------- Live ----------

/// Server-sent events for the caller: notification, message, typing, read, deleted, messages.
/// Starts with `hello` (the unread counts); a comment every 20 seconds keeps it open.
async fn stream(headers: HeaderMap) -> Response {
    let (subject, _) = match caller(&headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(e) = social::member(&subject).await {
        return reply(Err(e));
    }
    let hello = json!({
        "type": "hello",
        "unread": social::unread_count(&subject).await.unwrap_or(0),
        "messages": social::dm::unread(&subject).await.unwrap_or(0),
    });
    let rx = social::live::subscribe();
    let first = futures_util::stream::once(async move { Ok::<Event, std::convert::Infallible>(Event::default().data(hello.to_string())) });
    let rest = futures_util::stream::unfold((rx, subject), |(mut rx, subject)| async move {
        loop {
            match rx.recv().await {
                Ok((who, ev)) if who == subject => return Some((Ok::<Event, std::convert::Infallible>(Event::default().data(ev.to_string())), (rx, subject))),
                Ok(_) => continue,
                // fell behind: tell the app to reload what it shows
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return Some((Ok(Event::default().data(json!({ "type": "resync" }).to_string())), (rx, subject))),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    use futures_util::StreamExt;
    let sse = Sse::new(first.chain(rest)).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(20)));
    let r = axum::response::IntoResponse::into_response(sse);
    with_headers(r, &[("access-control-allow-origin", "*"), ("cache-control", "no-cache"), ("x-accel-buffering", "no")])
}

// ---------- Trading: Aster perps, trader records, copy trading (orvyn_core::trading) ----------

pub fn trading_routes() -> Router {
    orvyn_core::trading::track::start_background();
    Router::new()
        .route("/api/social/trading/me", get(trading_me).patch(trading_settings).options(pre))
        .route("/api/social/trading/setup", post(trading_setup).options(pre))
        .route("/api/social/trading/setup/approve", post(trading_approve).options(pre))
        .route("/api/social/trading/deposit", post(trading_deposit).options(pre))
        .route("/api/social/trading/withdraw", post(trading_withdraw).options(pre))
        .route("/api/social/trading/withdraw/submit", post(trading_withdraw_submit).options(pre))
        .route("/api/social/trading/markets", get(trading_markets).options(pre))
        .route("/api/social/trading/markets/{symbol}", get(trading_market).options(pre))
        .route("/api/social/trading/marks", get(trading_marks).options(pre))
        .route("/api/social/trading/orders", post(trading_open).options(pre))
        .route("/api/social/trading/positions/{symbol}/close", post(trading_close).options(pre))
        .route("/api/social/trading/positions/{symbol}/protect", post(trading_protect).options(pre))
        .route("/api/social/trading/positions/{symbol}/share", post(trading_share).options(pre))
        .route("/api/social/trading/traders", get(trading_traders).options(pre))
        .route("/api/social/trading/traders/{handle}", get(trading_trader).options(pre))
        .route("/api/social/trading/traders/{handle}/copy", post(trading_copy_start).options(pre))
        .route("/api/social/trading/copies", get(trading_copies).options(pre))
        .route("/api/social/trading/copiers", get(trading_copiers).options(pre))
        .route("/api/social/trading/copies/{id}", get(trading_copy).patch(trading_copy_update).delete(trading_copy_stop).options(pre))
        .route("/api/social/trading/copies/{id}/fee/prepare", post(trading_fee_prepare).options(pre))
        .route("/api/social/trading/copies/{id}/fee/record", post(trading_fee_record).options(pre))
        .route("/api/social/posts/{id}/copy-trade", post(trading_copy_post).options(pre))
}

/// Trading isn't offered where Aster doesn't serve: checked on everything that opens exposure
/// (setting up, deposits, new trades, copying), never on closing.
async fn where_ok(headers: &HeaderMap) -> orvyn_core::Result<()> {
    orvyn_core::trading::geo::allow(&client_ip(headers)).await
}

fn slow_down() -> Response {
    reply(Err(orvyn_core::Error::rate_limited("Too many requests. Wait a minute.")))
}

async fn trading_me(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| orvyn_core::trading::status(&s))
}

async fn trading_settings(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { orvyn_core::trading::update_settings(&s, &b).await })
}

async fn trading_setup(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    let h = headers.clone();
    with_caller!(headers, |s, via| async move {
        where_ok(&h).await?;
        orvyn_core::trading::setup_prepare(&s, b["declaration"].as_bool() == Some(true)).await
    })
}

async fn trading_approve(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    let h = headers.clone();
    with_caller!(headers, |s, via| async move {
        where_ok(&h).await?;
        orvyn_core::trading::setup_approve(&s, &b["params"], b["signature"].as_str().unwrap_or(""), b["signatureRecovery"].as_str()).await
    })
}

async fn trading_deposit(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    let h = headers.clone();
    with_caller!(headers, |s, via| async move {
        where_ok(&h).await?;
        orvyn_core::trading::deposit_prepare(&s, b["amount"].as_str().unwrap_or("")).await
    })
}

async fn trading_withdraw(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { orvyn_core::trading::withdraw_prepare(&s, b["amount"].as_str().unwrap_or("")).await })
}

async fn trading_withdraw_submit(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    let st = |k: &str| b[k].as_str().unwrap_or("").to_string();
    let (amount, fee, nonce, signature) = (st("amount"), st("fee"), st("nonce"), st("signature"));
    let recovery = b["signatureRecovery"].as_str().map(str::to_string);
    with_caller!(headers, |s, via| async move { orvyn_core::trading::withdraw_submit(&s, &amount, &fee, &nonce, &signature, recovery.as_deref()).await })
}

async fn trading_markets(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| async move {
        social::member(&s).await?;
        orvyn_core::trading::markets().await
    })
}

async fn trading_market(headers: HeaderMap, Path(symbol): Path<String>, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| async move {
        social::member(&s).await?;
        orvyn_core::trading::market(&symbol, q.get("interval").map(String::as_str).unwrap_or("15m")).await
    })
}

async fn trading_marks(headers: HeaderMap, Query(q): Q) -> Response {
    let symbols: Vec<String> = q.get("symbols").map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default();
    with_caller!(headers, |s, via| async move {
        social::member(&s).await?;
        orvyn_core::trading::marks(&symbols).await
    })
}

async fn trading_open(headers: HeaderMap, body: Bytes) -> Response {
    let b = body_value(&body);
    if let Ok((s, _)) = caller(&headers).await {
        if rate_limited(&format!("trading-order:{s}"), 20) {
            return slow_down();
        }
    }
    let h = headers.clone();
    with_caller!(headers, |s, via| async move {
        social::member(&s).await?;
        where_ok(&h).await?;
        let a = orvyn_core::trading::account(&s).await?;
        let o = orvyn_core::trading::orders::Open {
            symbol: b["symbol"].as_str().unwrap_or("").to_string(),
            side: b["side"].as_str().unwrap_or("").to_string(),
            size_usd: b["sizeUsd"].as_f64().unwrap_or(0.0),
            leverage: b["leverage"].as_i64().unwrap_or(1),
            stop_pct: b["stopLossPct"].as_f64().unwrap_or(0.0),
            take_profit_pct: b["takeProfitPct"].as_f64(),
        };
        orvyn_core::trading::orders::open_by_hand(&a, &o, &Default::default()).await
    })
}

async fn trading_close(headers: HeaderMap, Path(symbol): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    if let Ok((s, _)) = caller(&headers).await {
        if rate_limited(&format!("trading-order:{s}"), 20) {
            return slow_down();
        }
    }
    with_caller!(headers, |s, via| async move {
        social::member(&s).await?;
        let a = orvyn_core::trading::account(&s).await?;
        orvyn_core::trading::orders::close_by_hand(&a, &symbol, b["qty"].as_f64()).await
    })
}

async fn trading_protect(headers: HeaderMap, Path(symbol): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move {
        social::member(&s).await?;
        let a = orvyn_core::trading::account(&s).await?;
        orvyn_core::trading::orders::protect_by_hand(&a, &symbol, b["stopLossPct"].as_f64().unwrap_or(0.0), b["takeProfitPct"].as_f64()).await
    })
}

async fn trading_share(headers: HeaderMap, Path(symbol): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move {
        orvyn_core::trading::posts::share(&s, &symbol, b["text"].as_str().unwrap_or(""), b["community"].as_str().filter(|c| !c.is_empty()).map(String::from)).await
    })
}

async fn trading_traders(headers: HeaderMap, Query(q): Q) -> Response {
    with_caller!(headers, |s, via| orvyn_core::trading::traders::leaderboard(&s, q.get("sort").map(String::as_str).unwrap_or("roi"), q.get("kind").map(String::as_str).unwrap_or("all")))
}

async fn trading_trader(headers: HeaderMap, Path(handle): Path<String>) -> Response {
    with_caller!(headers, |s, via| orvyn_core::trading::traders::record(&s, &handle))
}

async fn trading_copy_start(headers: HeaderMap, Path(handle): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    let h = headers.clone();
    with_caller!(headers, |s, via| async move {
        where_ok(&h).await?;
        orvyn_core::trading::copy::start(&s, &handle, &b).await
    })
}

async fn trading_copies(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| orvyn_core::trading::copy::mine_list(&s))
}

async fn trading_copiers(headers: HeaderMap) -> Response {
    with_caller!(headers, |s, via| orvyn_core::trading::copy::copiers(&s))
}

fn copy_id(id: &str) -> orvyn_core::Result<i64> {
    id.parse().map_err(|_| orvyn_core::Error::not_found("No such copy."))
}

async fn trading_copy(headers: HeaderMap, Path(id): Path<String>) -> Response {
    with_caller!(headers, |s, via| async move { orvyn_core::trading::copy::events(&s, copy_id(&id)?).await })
}

async fn trading_copy_update(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { orvyn_core::trading::copy::update(&s, copy_id(&id)?, &b).await })
}

async fn trading_copy_stop(headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Response {
    let close = q.get("close").is_some_and(|c| c == "1" || c == "true");
    with_caller!(headers, |s, via| async move { orvyn_core::trading::copy::stop(&s, copy_id(&id)?, close).await })
}

async fn trading_fee_prepare(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { orvyn_core::trading::copy::fee_prepare(&s, copy_id(&id)?, b["symbol"].as_str().unwrap_or("USDT")).await })
}

async fn trading_fee_record(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    with_caller!(headers, |s, via| async move { orvyn_core::trading::copy::fee_record(&s, copy_id(&id)?, b["txHash"].as_str().unwrap_or("")).await })
}

async fn trading_copy_post(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Response {
    let b = body_value(&body);
    if let Ok((s, _)) = caller(&headers).await {
        if rate_limited(&format!("trading-order:{s}"), 20) {
            return slow_down();
        }
    }
    let h = headers.clone();
    with_caller!(headers, |s, via| async move {
        where_ok(&h).await?;
        orvyn_core::trading::posts::copy_trade(&s, id_of(&id)?, &b).await
    })
}
