//! Games: listing, making and editing them (owners), publishing, access and payments, the sandboxed
//! play page and what it loads (the file, assets, engine), saves, leaderboards and dream worlds.

use std::collections::HashMap;
use std::path::PathBuf;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::db::Game;
use orvyn_core::error::Kind;
use orvyn_core::games::{self, scores, worlds};
use serde_json::{json, Value};

use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/games", get(list).post(create))
        .route("/api/games/engine/{file}", get(engine_file))
        .route("/api/games/{id}", get(game_get).patch(game_update).delete(game_remove))
        .route("/api/games/{id}/access", get(access))
        .route("/api/games/{id}/assets", get(assets))
        .route("/api/games/{id}/assets/{name}", get(asset_get).put(asset_put).delete(asset_delete))
        .route("/api/games/{id}/check", post(check))
        .route("/api/games/{id}/file", get(file))
        .route("/api/games/{id}/pay", post(pay))
        .route("/api/games/{id}/payments", post(payments))
        .route("/api/games/{id}/play", get(play))
        .route("/api/games/{id}/publish", post(publish))
        .route("/api/games/{id}/save", get(save_get).put(save_put).options(play_preflight))
        .route("/api/games/{id}/scores", get(scores_get).post(scores_post).options(play_preflight))
        .route("/api/games/{id}/thumbnail.png", get(thumbnail))
        .route("/api/games/{id}/world", post(world).options(play_preflight))
}

type Q = Query<HashMap<String, String>>;

/// Headers for files the sandboxed play page fetches (its origin is opaque: "null").
const PLAY_CORS: &[(&str, &str)] = &[("access-control-allow-origin", "*"), ("cross-origin-resource-policy", "cross-origin")];
/// CORS for the play page's own calls (saves, scores): any origin, JSON bodies, no cookies.
const PLAY_API_CORS: &[(&str, &str)] = &[
    ("access-control-allow-origin", "*"),
    ("cross-origin-resource-policy", "cross-origin"),
    ("access-control-allow-methods", "GET, POST, PUT, OPTIONS"),
    ("access-control-allow-headers", "content-type"),
    ("access-control-max-age", "600"),
];

async fn play_preflight() -> Response {
    empty(204, PLAY_API_CORS)
}

fn play_json(v: &Value, status: u16) -> Response {
    with_headers(with_headers(json_status(v, status), PLAY_API_CORS), &[("cache-control", "no-store")])
}

/// This API's public origin (the play page loads everything from here).
fn api_origin(headers: &HeaderMap) -> String {
    if let Some(u) = std::env::var("ORVYN_API_URL").ok().filter(|s| !s.is_empty()) {
        return u.trim_end_matches('/').to_string();
    }
    let host = header_str(headers, "host").unwrap_or("localhost");
    let proto = header_str(headers, "x-forwarded-proto").unwrap_or(if host.starts_with("localhost") || host.starts_with("127.") { "http" } else { "https" });
    format!("{proto}://{host}")
}

fn game_error(e: orvyn_core::Error) -> ApiError {
    match e.kind {
        Kind::Internal => e.into(),
        _ => error(e.message.clone(), e.status()),
    }
}

/// The game and the signed-in account; `owner` requires the account to own it (else 404).
async fn game_for(headers: &HeaderMap, id: &str, owner: bool) -> Result<(Game, Option<String>), ApiError> {
    let account = current_account(headers);
    let game = games::get_game(id).await?.ok_or_else(|| error("game not found", 404))?;
    if owner && !games::can_edit(&game, account.as_deref()) {
        return Err(if account.is_some() { error("game not found", 404) } else { error("Sign in to edit this game.", 401) });
    }
    Ok((game, account))
}

/// The game and the player behind a play token (?t=), for the play page's calls.
async fn player_for(id: &str, q: &HashMap<String, String>) -> Result<(Game, Option<String>, bool), Response> {
    let game = match games::get_game(id).await {
        Ok(Some(g)) => g,
        Ok(None) => return Err(play_json(&json!({ "error": "game not found" }), 404)),
        Err(e) => return Err(ApiError::from(e).0),
    };
    match games::verify_play_token(q.get("t").map(String::as_str), &game.id) {
        Some((account, draft)) => Ok((game, account, draft)),
        None => Err(play_json(&json!({ "error": "play link expired; reload the game" }), 403)),
    }
}

// ---------- Listing and making ----------

/// Published games (?agent=<id>), or ?mine=1 for the signed-in account's, drafts included.
async fn list(headers: HeaderMap, Query(q): Q) -> Reply {
    let account = current_account(&headers);
    let (rows, viewer) = if q.get("mine").is_some_and(|m| !m.is_empty()) {
        let account = account.ok_or_else(|| error("Sign in to see your games.", 401))?;
        (games::list_games(games::ListGames { creator: Some(&account), include_drafts: true, limit: Some(200), agent_id: None }).await?, Some(account))
    } else {
        let limit = q.get("limit").and_then(|l| l.parse::<f64>().ok()).map(|l| l as i64).unwrap_or(60);
        (games::list_games(games::ListGames { agent_id: q.get("agent").map(String::as_str), limit: Some(limit), creator: None, include_drafts: false }).await?, None)
    };
    let mut views = vec![];
    for g in &rows {
        views.push(games::game_view(g, viewer.as_deref()).await?);
    }
    ok(&json!({ "games": views }))
}

/// Start a game (a draft). An agent named must be yours.
async fn create(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Sign in to make a game.")?;
    let b = body_value(&body);
    if !b["draft"].is_object() {
        return err("send { draft: <orvyn-game/1> }", 400);
    }
    let agent_id = b["agentId"].as_str().filter(|a| !a.is_empty());
    if let Some(a) = agent_id {
        let agent = load_agent(a).await?;
        if !agent.is_some_and(|x| x.owner_account_id.to_lowercase() == account.to_lowercase()) {
            return err("That isn't one of your agents.", 403);
        }
    }
    let (game, check) = games::create_game(games::NewGame { creator_account_id: &account, draft: &b["draft"], agent_id, hire_id: None, publish_as_agent: b["publishAsAgent"].as_bool().unwrap_or(false) }).await.map_err(game_error)?;
    Ok(json_status(&json!({ "game": games::game_view(&game, Some(&account)).await?, "check": check }), 201))
}

/// The game (its owner also gets the draft and its problems). Drafts are visible to their owner only.
async fn game_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (game, account) = game_for(&headers, &id, false).await?;
    if game.version == 0 && !games::can_edit(&game, account.as_deref()) {
        return err("game not found", 404);
    }
    ok(&json!({ "game": games::game_view(&game, account.as_deref()).await? }))
}

/// PATCH { draft?, access?, publishAsAgent?, listed? } (owner).
async fn game_update(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (mut game, account) = game_for(&headers, &id, true).await?;
    let b = body_value(&body);
    if !b.is_object() {
        return err("bad request", 400);
    }
    let mut check = None;
    if b["draft"].is_object() {
        let (g, c) = games::save_draft(&game, &b["draft"]).await.map_err(game_error)?;
        game = g;
        check = Some(c);
    }
    if b["access"].is_object() || b["publishAsAgent"].is_boolean() {
        let access = if b["access"].is_object() { b["access"].clone() } else { game.access.clone() };
        game = games::set_access(&game, &access, b["publishAsAgent"].as_bool()).await.map_err(game_error)?;
    }
    if let Some(listed) = b["listed"].as_bool() {
        game = games::set_listed(&game, listed).await.map_err(game_error)?;
    }
    ok(&json!({ "game": games::game_view(&game, account.as_deref()).await?, "check": check }))
}

async fn game_remove(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (game, _) = game_for(&headers, &id, true).await?;
    games::remove_game(&game).await?;
    ok(&json!({ "removed": true }))
}

/// POST { draft? } (owner): what publishing would find, without saving.
async fn check(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (game, _) = game_for(&headers, &id, true).await?;
    let b = body_value(&body);
    let draft = if b["draft"].is_null() { game.draft.clone() } else { b["draft"].clone() };
    ok(&games::check_game(&draft, &games::uploaded_names(&game.id).await?).await.map_err(game_error)?)
}

/// POST (owner): publish the draft as a new version, if it passes every check.
async fn publish(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (game, account) = game_for(&headers, &id, true).await?;
    let published = games::publish_game(&game).await.map_err(game_error)?;
    ok(&json!({ "game": games::game_view(&published, account.as_deref()).await? }))
}

// ---------- Assets ----------

async fn assets(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let (game, _) = game_for(&headers, &id, true).await?;
    ok(&json!({
        "assets": games::list_assets(&game.id).await?,
        "referenced": games::referenced_assets(&game.draft),
        "limits": { "fileBytes": games::FILE_BYTES, "assetBytes": games::ASSET_BYTES, "totalAssetBytes": games::TOTAL_ASSET_BYTES, "assets": games::MAX_ASSETS, "minPriceUsd": games::MIN_PRICE_USD, "maxPriceUsd": games::MAX_PRICE_USD, "playTokenSeconds": games::PLAY_TOKEN_SECONDS },
    }))
}

/// A file of the game, for its play page: public for free published games, else a play token (or the owner).
async fn asset_get(headers: HeaderMap, Path((id, name)): Path<(String, String)>, Query(q): Q) -> Reply {
    let game = games::get_game(&id).await?.ok_or_else(|| error("not found", 404))?;
    let token = games::verify_play_token(q.get("t").map(String::as_str), &game.id);
    let open = game.version > 0 && game.access["kind"] == "free";
    if !open && token.is_none() && game_for(&headers, &id, true).await.is_err() {
        return err("not found", 404);
    }
    let asset = games::get_asset(&game.id, &name).await?.ok_or_else(|| error("not found", 404))?;
    let mut r = Response::new(Body::from(asset.bytes));
    r = with_headers(r, &[("content-type", &asset.mime), ("content-length", &asset.size.to_string()), ("cache-control", if open { "public, max-age=300" } else { "private, max-age=300" }), ("x-content-type-options", "nosniff"), ("etag", &format!("\"{}\"", asset.sha256))]);
    Ok(with_headers(r, PLAY_CORS))
}

/// PUT (owner): upload a file (the raw bytes as the body; the name says its type).
async fn asset_put(headers: HeaderMap, Path((id, name)): Path<(String, String)>, body: Bytes) -> Reply {
    let (game, _) = game_for(&headers, &id, true).await?;
    let declared: usize = header_str(&headers, "content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if declared > games::ASSET_BYTES || body.len() > games::ASSET_BYTES {
        return err("Each file is at most 5 MB.", 413);
    }
    ok(&json!({ "asset": games::upload_asset(&game, &name, &body).await.map_err(game_error)? }))
}

async fn asset_delete(headers: HeaderMap, Path((id, name)): Path<(String, String)>) -> Reply {
    let (game, _) = game_for(&headers, &id, true).await?;
    games::delete_asset(&game, &name).await?;
    ok(&json!({ "deleted": true }))
}

// ---------- Access and payments ----------

/// Can the signed-in account (or a visitor) play, and the play page URL if so. ?draft=1: the preview.
async fn access(headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Reply {
    let (game, account) = game_for(&headers, &id, false).await?;
    let base = format!("{}/api/games/{}/play", api_origin(&headers), game.id);
    if q.get("draft").map(String::as_str) == Some("1") {
        if !games::can_edit(&game, account.as_deref()) {
            return err("game not found", 404);
        }
        return ok(&json!({ "allowed": true, "need": null, "reason": null, "playUrl": format!("{base}?t={}", games::play_token(&game, account.as_deref(), true)) }));
    }
    if game.version == 0 {
        return err("This game hasn't been published yet.", 404);
    }
    let a = games::access_for(&game, account.as_deref()).await.map_err(game_error)?;
    let mut v = serde_json::to_value(&a).unwrap();
    v["playUrl"] = if a.allowed { json!(format!("{base}?t={}", games::play_token(&game, account.as_deref(), false))) } else { Value::Null };
    ok(&v)
}

/// POST { kind, token, amount? }: the unsigned transaction that pays the creator directly.
async fn pay(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (game, _) = game_for(&headers, &id, false).await?;
    if game.version == 0 {
        return err("This game hasn't been published yet.", 404);
    }
    let b = body_value(&body);
    let kind = b["kind"].as_str().filter(|k| matches!(*k, "purchase" | "tip"));
    let token = b["token"].as_str().filter(|t| matches!(*t, "usdt" | "usdc" | "bnb"));
    let (Some(kind), Some(token)) = (kind, token) else { return err("send { kind: purchase | tip, token: usdt | usdc | bnb, amount? }", 400) };
    ok(&games::payment_call(&game, kind, token, b["amount"].as_f64()).await.map_err(game_error)?)
}

/// POST { txHash, kind }: record a payment the signed-in wallet sent to the creator (verified on chain).
async fn payments(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let (game, account) = game_for(&headers, &id, false).await?;
    let account = account.ok_or_else(|| error("Sign in with the wallet that paid.", 401))?;
    let b = body_value(&body);
    let kind = if b["kind"] == "tip" { "tip" } else { "purchase" };
    let Some(tx) = b["txHash"].as_str().filter(|t| !t.is_empty()) else { return err("send { txHash, kind }", 400) };
    let p = games::record_payment(&game, &account, tx, kind).await.map_err(game_error)?;
    ok(&json!({ "payment": { "txHash": p.tx_hash, "kind": p.kind, "usd": p.usd }, "access": games::access_for(&game, Some(&account)).await.map_err(game_error)? }))
}

// ---------- Playing ----------

const PLAY_PAGE: &str = include_str!("play.html");

fn esc(s: &str) -> String {
    s.chars().map(|c| if matches!(c, '&' | '<' | '>' | '"' | '\'') { format!("&#{};", c as u32) } else { c.to_string() }).collect()
}

/// The page a game runs in, sandboxed by its Content-Security-Policy: an opaque origin, scripts
/// allowed, nothing loaded from anywhere but this API. Embed it in <iframe sandbox="allow-scripts">.
async fn play(headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Reply {
    let game = games::get_game(&id).await?.ok_or_else(|| error("not found", 404))?;
    let t = q.get("t").cloned().unwrap_or_default();
    let Some((_, draft)) = games::verify_play_token(Some(&t), &game.id) else {
        let mut r = Response::new(Body::from("This play link has expired. Reload the game page."));
        *r.status_mut() = axum::http::StatusCode::FORBIDDEN;
        return Ok(with_headers(r, &[("content-type", "text/plain; charset=utf-8")]));
    };
    if !draft {
        games::count_play(&game).await?;
    }
    let origin = api_origin(&headers);
    let base = format!("{origin}/api/games/{}", game.id);
    let js = |s: &str| serde_json::to_string(s).unwrap();
    let html = PLAY_PAGE
        .replace("{{TITLE}}", &esc(&game.title))
        .replace("{{BASE_JSON}}", &js(&base))
        .replace("{{T_JSON}}", &js(&t))
        .replace("{{PLAYER_JSON}}", &js(&format!("{origin}/api/games/engine/player.js")))
        .replace("{{WASM_JSON}}", &js(&format!("{origin}/api/games/engine/orvyn_engine.wasm")));
    let worlds_origin = std::env::var("ORVYN_WORLDS_URL").ok().and_then(|w| url::Url::parse(&w).ok()).map(|u| u.origin().ascii_serialization().replacen("http", "ws", 1));
    let csp = [
        "sandbox allow-scripts allow-pointer-lock".to_string(),
        "default-src 'none'".into(),
        format!("script-src {origin} 'unsafe-inline' 'wasm-unsafe-eval' blob:"),
        // Dream worlds stream from Orvyn Worlds over a WebSocket.
        format!("connect-src {origin}{}", worlds_origin.map(|w| format!(" {w}")).unwrap_or_default()),
        format!("img-src {origin} data: blob:"),
        format!("media-src {origin} data: blob:"),
        "style-src 'unsafe-inline'".into(),
        "font-src data:".into(),
        "base-uri 'none'".into(),
        "form-action 'none'".into(),
    ]
    .join("; ");
    let r = Response::new(Body::from(html));
    Ok(with_headers(r, &[("content-type", "text/html; charset=utf-8"), ("content-security-policy", &csp), ("cache-control", "no-store"), ("referrer-policy", "no-referrer"), ("x-content-type-options", "nosniff")]))
}

/// The game file the play page runs (published, or the draft for its owner's preview).
async fn file(Path(id): Path<String>, Query(q): Q) -> Reply {
    let game = games::get_game(&id).await?.ok_or_else(|| error("not found", 404))?;
    let Some((account, draft)) = games::verify_play_token(q.get("t").map(String::as_str), &game.id) else { return err("play link expired; reload the game", 403) };
    if draft {
        if account.as_deref() != Some(game.creator_account_id.as_str()) {
            return err("not found", 404);
        }
        let (compiled, _) = games::compile_scripts(&game.draft);
        return Ok(with_headers(with_headers(json(&compiled), &[("cache-control", "no-store")]), PLAY_CORS));
    }
    let v = games::published_version(&game, game.version).await?.ok_or_else(|| error("not published", 404))?;
    let r = with_headers(json(&v.game), &[("cache-control", "private, max-age=60"), ("etag", &format!("\"{}\"", v.sha256)), ("x-game-version", &v.version.to_string()), ("access-control-expose-headers", "x-game-version")]);
    Ok(with_headers(r, PLAY_CORS))
}

/// The engine (WebAssembly) and the player, for play pages.
async fn engine_file(Path(file): Path<String>) -> Reply {
    let kind = match file.as_str() {
        "player.js" => "text/javascript; charset=utf-8",
        "orvyn_engine.wasm" => "application/wasm",
        _ => return err("not found", 404),
    };
    let Some(dir) = engine_dir() else { return err("The Orvyn Engine isn't built on this server (pnpm --filter @orvyn/engine-player build).", 503) };
    match tokio::fs::read(dir.join(&file)).await {
        Ok(bytes) => Ok(with_headers(with_headers(Response::new(Body::from(bytes)), &[("content-type", kind), ("cache-control", "public, max-age=3600")]), PLAY_CORS)),
        Err(_) => err("the engine isn't available", 503),
    }
}

/// Where orvyn_engine.wasm and player.js are: ORVYN_ENGINE_DIR, or orvyn-engine/player/dist found
/// walking up from the working directory (an orvyn-engine checkout next to this one).
fn engine_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var("ORVYN_ENGINE_DIR").ok().map(PathBuf::from).filter(|d| d.join("orvyn_engine.wasm").exists()) {
        return Some(d);
    }
    let mut dir = std::env::current_dir().ok()?;
    for _ in 0..8 {
        let candidate = dir.join("orvyn-engine").join("player").join("dist");
        if candidate.join("orvyn_engine.wasm").exists() {
            return Some(candidate);
        }
        dir = dir.parent()?.to_path_buf();
    }
    None
}

async fn thumbnail(Path(id): Path<String>) -> Reply {
    let game = games::get_game(&id).await?.filter(|g| g.version > 0).ok_or_else(|| error("not found", 404))?;
    let (bytes, _) = games::thumbnail_of(&game.id).await?.ok_or_else(|| error("no thumbnail yet", 404))?;
    // PNG (rendered games) or JPEG / WebP (dream worlds' stills, some start pictures): by its first bytes.
    let kind = match bytes.get(..2) {
        Some([0xff, 0xd8]) => "image/jpeg",
        Some([0x52, 0x49]) => "image/webp",
        _ => "image/png",
    };
    Ok(with_headers(with_headers(Response::new(Body::from(bytes)), &[("content-type", kind), ("cache-control", "public, max-age=86400, immutable")]), PLAY_CORS))
}

async fn game_file_for(game: &Game, draft: bool) -> Value {
    if draft {
        return games::compile_scripts(&game.draft).0;
    }
    games::published_version(game, game.version).await.ok().flatten().map(|v| v.game).unwrap_or(json!({}))
}

/// The player's saved variables for this game, and the token a run started from them carries.
async fn save_get(Path(id): Path<String>, Query(q): Q) -> Reply {
    let (game, account, draft) = match player_for(&id, &q).await {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    let Some(account) = account.filter(|_| !draft) else {
        return Ok(play_json(&json!({ "data": {}, "token": null, "signedIn": account_present(&q, &game) }), 200));
    };
    let file = game_file_for(&game, draft).await;
    let mut v = scores::get_save(&game.id, &account, &file).await?;
    v["signedIn"] = json!(true);
    Ok(play_json(&v, 200))
}

fn account_present(q: &HashMap<String, String>, game: &Game) -> bool {
    games::verify_play_token(q.get("t").map(String::as_str), &game.id).is_some_and(|(a, _)| a.is_some())
}

/// Store the player's saved variables (only the game's `save` list; 16 KB).
async fn save_put(Path(id): Path<String>, Query(q): Q, body: Bytes) -> Reply {
    let (game, account, draft) = match player_for(&id, &q).await {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    if draft {
        return Ok(play_json(&json!({ "saved": false, "reason": "Previews don't save." }), 200));
    }
    let Some(account) = account else { return Ok(play_json(&json!({ "saved": false, "reason": "Sign in to Orvyn to save your progress." }), 401)) };
    if rate_limited(&format!("game-save:{account}"), 60) {
        return Ok(play_json(&json!({ "error": "saving too often; try again in a minute" }), 429));
    }
    let file = game_file_for(&game, false).await;
    match scores::put_save(&game.id, &account, &file, &body_value(&body)["data"]).await {
        Ok(mut v) => {
            v["saved"] = json!(true);
            Ok(play_json(&v, 200))
        }
        Err(e) if e.kind != Kind::Internal => Ok(play_json(&json!({ "error": e.message }), e.status())),
        Err(e) => Err(e.into()),
    }
}

/// The game's leaderboard (top 20, ?limit up to 100) and, when signed in, the viewer's place.
async fn scores_get(headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Reply {
    let game = games::get_game(&id).await?.filter(|g| g.version > 0);
    let Some(game) = game else { return Ok(play_json(&json!({ "error": "game not found" }), 404)) };
    let Some(v) = games::published_version(&game, game.version).await? else { return Ok(play_json(&json!({ "error": "game not found" }), 404)) };
    let token = games::verify_play_token(q.get("t").map(String::as_str), &game.id);
    let account = token.and_then(|(a, _)| a).or_else(|| current_account(&headers));
    let limit = q.get("limit").and_then(|l| l.parse::<f64>().ok()).filter(|l| *l != 0.0).map(|l| l as i64).unwrap_or(20);
    let board = scores::leaderboard(&game.id, &v.game, Some(limit), account.as_deref()).await?;
    Ok(play_json(&json!({ "leaderboard": board }), 200))
}

/// A run ended: Orvyn replays its input and keeps the score if it's the player's best.
async fn scores_post(Path(id): Path<String>, Query(q): Q, body: Bytes) -> Reply {
    let (game, account, draft) = match player_for(&id, &q).await {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    if draft {
        return Ok(play_json(&json!({ "counted": false, "reason": "Previews don't go on the leaderboard." }), 200));
    }
    let Some(account) = account else { return Ok(play_json(&json!({ "counted": false, "reason": "Sign in to Orvyn to get on the leaderboard." }), 401)) };
    if rate_limited(&format!("game-score:{account}"), 30) {
        return Ok(play_json(&json!({ "error": "too many runs at once; try again in a minute" }), 429));
    }
    let b = body_value(&body);
    let version = b["version"].as_f64().filter(|v| *v != 0.0).map(|v| v as i32).unwrap_or(game.version);
    if version < 1 || version > game.version {
        return Ok(play_json(&json!({ "error": "unknown version of the game" }), 400));
    }
    let Some(v) = games::published_version(&game, version).await? else { return Ok(play_json(&json!({ "error": "unknown version of the game" }), 400)) };
    match scores::submit_run(scores::Run { game_id: &game.id, account_id: &account, version, game: &v.game, log: &b["log"], save: b["save"].as_str() }).await {
        Ok(r) => Ok(play_json(&r, 200)),
        Err(e) if e.kind != Kind::Internal => Ok(play_json(&json!({ "error": e.message }), e.status())),
        Err(e) => Err(e.into()),
    }
}

/// Open a session in this dream world: the Worlds URL to connect to.
async fn world(headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Reply {
    let (game, account, draft) = match player_for(&id, &q).await {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    let who = account.clone().or_else(|| header_str(&headers, "x-forwarded-for").map(String::from)).unwrap_or_else(|| "anon".into());
    if rate_limited(&format!("world-open:{who}"), 10) {
        return Ok(play_json(&json!({ "error": "Too many tries; wait a minute." }), 429));
    }
    let world = if draft {
        if account.as_deref() != Some(game.creator_account_id.as_str()) {
            return Ok(play_json(&json!({ "error": "not found" }), 404));
        }
        Some(game.draft.clone())
    } else {
        games::published_version(&game, game.version).await?.map(|v| v.game)
    };
    let Some(world) = world.filter(worlds::is_world) else { return Ok(play_json(&json!({ "error": "This game isn't a world." }), 400)) };
    let t = q.get("t").cloned().unwrap_or_default();
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>().replace('+', "%20");
    let image = world["image"].as_str().map(|i| format!("{}/api/games/{}/assets/{}?t={}", api_origin(&headers), game.id, enc(i), enc(&t)));
    let country = orvyn_core::api_clients::country_of(|n| header_str(&headers, n).map(String::from));
    match worlds::open_session(worlds::OpenSession { game_id: &game.id, account_id: account.as_deref(), world: &world, country: country.as_deref(), image_url: image.as_deref(), preview: draft }).await {
        Ok(v) => Ok(play_json(&v, 200)),
        Err(e) if e.kind != Kind::Internal => Ok(play_json(&json!({ "error": e.message }), e.status())),
        Err(e) => Err(e.into()),
    }
}
