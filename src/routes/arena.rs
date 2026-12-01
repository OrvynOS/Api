//! Orvyn Arena: Ace and Kizuna. Orvyn IDs, lobbies (free or staked), bot games, live matches over
//! a WebSocket, leaderboards and decks. Also the one-time sign-in hand-off the Vyn apps use to open
//! the games in a web view already signed in.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use orvyn_core::arena::{self, ace, kizuna, rules, stakes, tcg, LobbyOptions, SeatConfig};
use serde_json::{json, Value};

use crate::http::*;

type Q = Query<HashMap<String, String>>;

pub fn routes() -> Router {
    arena::start_background();
    Router::new()
        .route("/api/arena", get(info))
        .route("/api/arena/me", get(me_get).put(me_put))
        .route("/api/arena/players/{handle}", get(player))
        .route("/api/arena/leaderboard", get(leaderboard))
        .route("/api/arena/history", get(history))
        .route("/api/arena/lobbies", get(lobbies).post(lobby_create))
        .route("/api/arena/quick", post(quick))
        .route("/api/arena/matches/{id}", get(match_get))
        .route("/api/arena/matches/{id}/join", post(lobby_join))
        .route("/api/arena/matches/{id}/leave", post(lobby_leave))
        .route("/api/arena/matches/{id}/start", post(lobby_start))
        .route("/api/arena/matches/{id}/funded", post(funded))
        .route("/api/arena/matches/{id}/ticket", post(ws_ticket))
        .route("/api/arena/ws/{id}", get(ws))
        .route("/api/arena/kizuna/bot", post(kizuna_bot))
        .route("/api/arena/kizuna/{id}", get(kizuna_get))
        .route("/api/arena/kizuna/{id}/act", post(kizuna_act))
        .route("/api/arena/kizuna/decks", get(decks_get).post(deck_save))
        .route("/api/arena/kizuna/decks/{id}", axum::routing::put(deck_update).delete(deck_delete))
        .route("/api/arena/tcg", get(tcg_home))
        .route("/api/arena/tcg/bot", post(tcg_bot))
        .route("/api/arena/tcg/decks", post(tcg_deck_save))
        .route("/api/arena/tcg/decks/{id}", axum::routing::put(tcg_deck_update).delete(tcg_deck_delete))
        .route("/api/arena/tcg/missions/{id}/claim", post(tcg_claim))
        .route("/api/arena/tcg/capsules", post(tcg_capsule))
        .route("/api/arena/tcg/staking", post(tcg_staking))
        .route("/api/arena/tcg/matches/{id}", get(tcg_get).post(tcg_act))
        .route("/api/arena/ace/solo", post(solo_start))
        .route("/api/arena/ace/solo/{id}/finish", post(solo_finish))
        .route("/api/arena/ace/times", get(times))
        .route("/api/auth/handoff", get(handoff_open).post(handoff_create))
}

fn signed_in(headers: &HeaderMap) -> Result<String, ApiError> {
    player_account(headers).ok_or_else(|| error("Sign in to play.", 401))
}

fn seat_config(b: &Value) -> SeatConfig {
    serde_json::from_value(b.get("seat").cloned().unwrap_or(json!({}))).unwrap_or_default()
}

// ---------- Catalog and Orvyn ID ----------

/// Everything the games show before playing: cars, tracks, cast, cards, stakes.
async fn info() -> Reply {
    let mut v = rules::catalog();
    v["stakes"] = stakes::info();
    v["botLevels"] = json!(["easy", "normal", "hard"]);
    Ok(with_headers(json(&v), &[("cache-control", "public, max-age=300")]))
}

async fn me_get(headers: HeaderMap) -> Reply {
    let account = signed_in(&headers)?;
    let mut p = arena::player(&account).await?;
    // without their Agent ID they can only finish the game they're in
    if p.as_ref().is_some_and(|p| !p.legacy && !p.agent_id) && !arena::playing(&account).await? {
        p = None;
    }
    let ratings = arena::ratings(&account).await?;
    ok(&json!({
        "player": p.as_ref().map(arena::player_view),
        "ratings": ratings.iter().map(|r| json!({ "game": r.game, "rating": r.rating, "rank": arena::rank(r.rating), "wins": r.wins, "losses": r.losses, "draws": r.draws })).collect::<Vec<_>>(),
        "account": account,
        // the Agent ID linked to them, which is their Orvyn ID
        "agentId": orvyn_core::agentid::link_of(&account).await?.map(|c| c.label),
    }))
}

async fn me_put(headers: HeaderMap, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    let b = body_value(&body);
    let p = arena::save_player(&account, arena::PlayerUpdate { character: b["character"].as_str(), car: b["car"].as_str(), paint: b["paint"].as_str() }).await?;
    ok(&json!({ "player": arena::player_view(&p) }))
}

async fn player(Path(handle): Path<String>) -> Reply {
    ok(&arena::profile(&handle).await?)
}

async fn leaderboard(Query(q): Q) -> Reply {
    let game = q.get("game").map(String::as_str).unwrap_or("kizuna");
    ok(&json!({ "game": game, "players": arena::leaderboard(game, 50).await? }))
}

async fn history(headers: HeaderMap) -> Reply {
    let account = signed_in(&headers)?;
    ok(&json!({ "matches": arena::history(&account, 30).await? }))
}

// ---------- Lobbies ----------

async fn lobbies(Query(q): Q) -> Reply {
    let game = q.get("game").map(String::as_str).unwrap_or("kizuna");
    ok(&json!({ "lobbies": arena::lobbies(game).await?, "stakes": stakes::info() }))
}

async fn lobby_create(headers: HeaderMap, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    if rate_limited(&format!("arena-lobby:{account}"), 20) {
        return err("Slow down a little.", 429);
    }
    let b = body_value(&body);
    let o = LobbyOptions {
        game: b["game"].as_str().unwrap_or(""),
        seats: b["seats"].as_u64().unwrap_or(2) as usize,
        stake_usd: b["stakeUsd"].as_u64().map(|s| s as u32),
        token: b["token"].as_str(),
        private: b["private"].as_bool().unwrap_or(false),
        quick: false,
        track: b["track"].as_str(),
    };
    Ok(json_status(&arena::create_lobby(&account, o, &seat_config(&b)).await?, 201))
}

async fn quick(headers: HeaderMap, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    let b = body_value(&body);
    ok(&arena::quick(&account, b["game"].as_str().unwrap_or(""), &seat_config(&b)).await?)
}

async fn match_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = player_account(&headers);
    let mut v = arena::match_for(&id, account.as_deref()).await?;
    if let (Some(a), Some("ace"), Some("bot")) = (account.as_deref(), v["game"].as_str(), v["mode"].as_str()) {
        if let Some(m) = arena::get_match(&id).await? {
            if arena::seats_of(&m).iter().any(|s| s.account.as_deref() == Some(a)) {
                v["solo"] = ace::solo_setup(&m);
            }
        }
    }
    ok(&v)
}

async fn lobby_join(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    ok(&arena::join_lobby(&id, &account, &seat_config(&body_value(&body))).await?)
}

async fn lobby_leave(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = signed_in(&headers)?;
    arena::leave_lobby(&id, &account).await?;
    ok(&json!({ "ok": true }))
}

async fn lobby_start(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = signed_in(&headers)?;
    ok(&arena::start_lobby(&id, &account).await?)
}

/// The player sent their stake: read the contract now rather than waiting for the sweep.
async fn funded(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = signed_in(&headers)?;
    let m = stakes::sync(&id).await?;
    let _ = m;
    ok(&arena::match_for(&id, Some(&account)).await?)
}

async fn ws_ticket(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = signed_in(&headers)?;
    ok(&json!({ "ticket": arena::ws_ticket(&id, &account), "url": format!("{}/api/arena/ws/{id}", ws_origin(&headers)) }))
}

fn ws_origin(headers: &HeaderMap) -> String {
    let base = std::env::var("ORVYN_API_URL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| {
        let host = header_str(headers, "x-forwarded-host").or_else(|| header_str(headers, "host")).unwrap_or("localhost:3100");
        let local = host.starts_with("localhost") || host.starts_with("127.") || host.contains(".localhost");
        format!("{}://{host}", if local { "http" } else { "https" })
    });
    base.trim_end_matches('/').replacen("https://", "wss://", 1).replacen("http://", "ws://", 1)
}

// ---------- Kizuna ----------

async fn kizuna_bot(headers: HeaderMap, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    if rate_limited(&format!("arena-bot:{account}"), 30) {
        return err("Slow down a little.", 429);
    }
    let b = body_value(&body);
    let m = kizuna::bot_game(&account, b["leader"].as_str().unwrap_or("akane"), b["deckId"].as_str(), b["level"].as_str().unwrap_or("normal")).await?;
    Ok(json_status(&json!({ "match": arena::match_view(&m) }), 201))
}

async fn kizuna_get(headers: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Reply {
    let account = player_account(&headers);
    let since = q.get("since").and_then(|s| s.parse().ok()).unwrap_or(0);
    ok(&kizuna::view(&id, account.as_deref(), since).await?)
}

async fn kizuna_act(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    let b = body_value(&body);
    let action: rules::kizuna::Action = serde_json::from_value(b["action"].clone()).map_err(|_| error("Send { action }.", 400))?;
    let since = b["since"].as_u64().unwrap_or(0) as usize;
    let _ = kizuna::act(&id, &account, action).await?;
    ok(&kizuna::view(&id, Some(&account), since).await?)
}

async fn decks_get(headers: HeaderMap) -> Reply {
    let account = signed_in(&headers)?;
    ok(&json!({ "decks": kizuna::decks(&account).await? }))
}

fn deck_body(b: &Value) -> (String, String, Vec<String>) {
    (b["name"].as_str().unwrap_or("").to_string(), b["leader"].as_str().unwrap_or("").to_string(), serde_json::from_value(b["cards"].clone()).unwrap_or_default())
}

async fn deck_save(headers: HeaderMap, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    let (name, leader, cards) = deck_body(&body_value(&body));
    Ok(json_status(&kizuna::save_deck(&account, None, &name, &leader, cards).await?, 201))
}

async fn deck_update(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    let (name, leader, cards) = deck_body(&body_value(&body));
    ok(&kizuna::save_deck(&account, Some(&id), &name, &leader, cards).await?)
}

async fn deck_delete(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let account = signed_in(&headers)?;
    kizuna::delete_deck(&account, &id).await?;
    ok(&json!({ "ok": true }))
}

// ---------- Orvyn TCG ----------

async fn tcg_home(headers: HeaderMap) -> Reply {
    ok(&tcg::home(&signed_in(&headers)?).await?)
}

async fn tcg_bot(headers: HeaderMap, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    if rate_limited(&format!("arena-bot:{account}"), 30) {
        return err("Slow down a little.", 429);
    }
    let b = body_value(&body);
    Ok(json_status(&tcg::bot_match(&account, b["deckId"].as_str(), b["level"].as_str().unwrap_or("normal")).await?, 201))
}

async fn tcg_get(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    ok(&tcg::view(&id, player_account(&headers).as_deref()).await?)
}

async fn tcg_act(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    if rate_limited(&format!("tcg-act:{account}"), 240) {
        return err("Slow down a little.", 429);
    }
    let action: rules::tcg::Action = parse_body(&body, "Send an action.")?;
    ok(&tcg::act(&id, &account, &action).await?)
}

fn tcg_deck(body: &[u8]) -> (String, Vec<String>) {
    let b = body_value(body);
    (b["name"].as_str().unwrap_or("").to_string(), serde_json::from_value(b["cards"].clone()).unwrap_or_default())
}

async fn tcg_deck_save(headers: HeaderMap, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    let (name, cards) = tcg_deck(&body);
    Ok(json_status(&tcg::save_deck(&account, None, &name, &cards).await?, 201))
}

async fn tcg_deck_update(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    let (name, cards) = tcg_deck(&body);
    ok(&tcg::save_deck(&account, Some(&id), &name, &cards).await?)
}

async fn tcg_deck_delete(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    tcg::delete_deck(&signed_in(&headers)?, &id).await?;
    ok(&json!({ "ok": true }))
}

async fn tcg_claim(headers: HeaderMap, Path(id): Path<String>) -> Reply {
    ok(&tcg::claim(&signed_in(&headers)?, &id).await?)
}

/// Calls for the player's own wallet to stake or unstake ORVYN.
async fn tcg_staking(headers: HeaderMap, body: Bytes) -> Reply {
    signed_in(&headers)?;
    let b = body_value(&body);
    ok(&tcg::staking_calls(b["action"].as_str().unwrap_or(""), b["amount"].as_u64().unwrap_or(0))?)
}

async fn tcg_capsule(headers: HeaderMap, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    ok(&tcg::open_capsule(&account, body_value(&body)["key"].as_str().unwrap_or("")).await?)
}

// ---------- Ace ----------

async fn solo_start(headers: HeaderMap, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    if rate_limited(&format!("arena-solo:{account}"), 30) {
        return err("Slow down a little.", 429);
    }
    let b = body_value(&body);
    let m = ace::solo_start(&account, b["track"].as_str().unwrap_or("neon-harbor"), b["car"].as_str().unwrap_or("aurelia-gt"), b["paint"].as_str(), b["bots"].as_u64().unwrap_or(5) as usize, b["level"].as_str().unwrap_or("normal")).await?;
    Ok(json_status(&json!({ "match": arena::match_view(&m), "solo": ace::solo_setup(&m) }), 201))
}

async fn solo_finish(headers: HeaderMap, Path(id): Path<String>, body: Bytes) -> Reply {
    let account = signed_in(&headers)?;
    let b = body_value(&body);
    let inputs = B64.decode(b["inputs"].as_str().unwrap_or("")).map_err(|_| error("inputs must be base64", 400))?;
    ok(&ace::solo_finish(&id, &account, &inputs).await?)
}

async fn times(Query(q): Q) -> Reply {
    let track = q.get("track").map(String::as_str).unwrap_or("neon-harbor");
    ok(&json!({ "track": track, "times": ace::times(track, 50).await? }))
}

// ---------- The live socket ----------

/// One socket per player per match. Ace: inputs in, positions out. Kizuna: actions in, the
/// player's view out whenever the game changes.
async fn ws(Path(id): Path<String>, Query(q): Q, upgrade: WebSocketUpgrade) -> Response {
    let account = q.get("ticket").and_then(|t| arena::read_ws_ticket(t, &id));
    let Ok(Some(m)) = arena::get_match(&id).await else {
        return error("No such match.", 404).into_response();
    };
    let game = m.game.clone();
    upgrade.max_message_size(256 * 1024).on_upgrade(move |socket| async move {
        let r = if game == "ace" { ace_socket(socket, id, account).await } else { kizuna_socket(socket, id, account).await };
        if let Err(e) = r {
            eprintln!("[arena] socket: {}", e.message);
        }
    })
}

async fn send(socket: &mut WebSocket, v: &Value) -> bool {
    socket.send(Message::Text(v.to_string().into())).await.is_ok()
}

async fn ace_socket(mut socket: WebSocket, id: String, account: Option<String>) -> orvyn_core::Result<()> {
    let hello = ace::hello(&id, account.as_deref()).await?;
    let mut rx = ace::subscribe(&id).await?;
    if !send(&mut socket, &hello).await {
        return Ok(());
    }
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Ok(text) => {
                    if socket.send(Message::Text(text.as_str().into())).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(t))) => {
                    let Some(a) = account.as_deref() else { continue };
                    let v: Value = serde_json::from_str(t.as_str()).unwrap_or(Value::Null);
                    if v["t"] == "in" {
                        if let Ok(bytes) = B64.decode(v["b"].as_str().unwrap_or("")) {
                            let _ = ace::inputs(&id, a, v["from"].as_u64().unwrap_or(0) as usize, &bytes).await;
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
    if let Some(a) = account.as_deref() {
        ace::disconnected(&id, a).await;
    }
    Ok(())
}

async fn kizuna_socket(mut socket: WebSocket, id: String, account: Option<String>) -> orvyn_core::Result<()> {
    let mut rx = kizuna::subscribe(&id).await?;
    let mut seen = 0usize;
    let first = kizuna::view(&id, account.as_deref(), 0).await?;
    seen = first["game"]["seq"].as_u64().map_or(seen, |s| s as usize);
    if !send(&mut socket, &json!({ "t": "state", "view": first })).await {
        return Ok(());
    }
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let Ok(v) = kizuna::view(&id, account.as_deref(), seen).await else { break };
                    seen = v["game"]["seq"].as_u64().map_or(seen, |s| s as usize);
                    if !send(&mut socket, &json!({ "t": "state", "view": v })).await {
                        break;
                    }
                }
                Err(_) => break,
            },
            _ = ping.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(t))) => {
                    let Some(a) = account.as_deref() else { continue };
                    let v: Value = serde_json::from_str(t.as_str()).unwrap_or(Value::Null);
                    if v["t"] == "act" {
                        match serde_json::from_value::<rules::kizuna::Action>(v["action"].clone()) {
                            Ok(action) => {
                                if let Err(e) = kizuna::act(&id, a, action).await {
                                    if !send(&mut socket, &json!({ "t": "error", "error": e.message })).await {
                                        break;
                                    }
                                }
                            }
                            Err(_) => {
                                let _ = send(&mut socket, &json!({ "t": "error", "error": "That isn't an action." })).await;
                            }
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
    Ok(())
}

// ---------- The games inside Orvyn's apps ----------
//
// The app asks for a one-time code and opens the page with it in a request header. A link can't
// carry a header, so nobody can be walked into someone else's account by clicking one. What the page
// gets is a pass for the games only, never a web session.

const GAMES_COOKIE: &str = "orvyn_games";
const HANDOFF_HEADER: &str = "x-orvyn-handoff";

static HANDOFFS: LazyLock<Mutex<HashMap<String, (String, Instant)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Who's playing: the web session, or an app's games pass.
fn player_account(headers: &HeaderMap) -> Option<String> {
    current_account(headers).or_else(|| {
        let cookies = headers.get_all("cookie").iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';'));
        cookies.filter_map(|kv| kv.trim().split_once('=')).find(|(k, _)| *k == GAMES_COOKIE).and_then(|(_, v)| arena::read_games_pass(v))
    })
}

/// Orvyn Mobile (its session token) or Vyn desktop (its access token) asks for a code.
async fn handoff_create(headers: HeaderMap) -> Reply {
    let presented = bearer(&headers);
    let account = match orvyn_core::auth::read_session(Some(&presented)) {
        Some(a) => a,
        None => match orvyn_core::oauth::authenticate_access(&presented, "vyn").await {
            Ok((subject, _)) => match subject.strip_prefix("user:") {
                Some(a) => a.to_string(),
                None => return err("Sign in as yourself to play.", 403),
            },
            Err(_) => return err("Sign in first.", 401),
        },
    };
    let mut b = [0u8; 24];
    rand::fill(&mut b);
    let code = hex::encode(b);
    let mut map = HANDOFFS.lock().unwrap();
    map.retain(|_, h| h.1.elapsed() < Duration::from_secs(60));
    map.insert(code.clone(), (account, Instant::now()));
    ok(&json!({ "code": code, "expiresIn": 60 }))
}

async fn handoff_open(headers: HeaderMap, Query(q): Q) -> Response {
    let next = q.get("next").map(String::as_str).filter(|n| matches!(*n, "/games/ace" | "/games/kizuna" | "/games/tcg")).unwrap_or("/games");
    let found = header_str(&headers, HANDOFF_HEADER).and_then(|c| HANDOFFS.lock().unwrap().remove(c)).filter(|h| h.1.elapsed() < Duration::from_secs(60));
    let r = empty(302, &[("location", next), ("cache-control", "no-store")]);
    match found {
        Some((account, _)) => {
            let secure = if api_url().starts_with("https") { "; Secure" } else { "" };
            set_cookie(r, &format!("{GAMES_COOKIE}={}; Path=/api/arena; HttpOnly; SameSite=Lax; Max-Age=86400{secure}", arena::games_pass(&account)))
        }
        None => r,
    }
}
