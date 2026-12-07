//! NFTs and Orvyn's token launcher on BNB Chain, for wallets holding a Binance Agent ID: what's on
//! the launchpad and market, a person's NFTs, calls for their Agentic Wallet, recording a
//! transaction right away, and the metadata Orvyn hosts (Genesis and launchpad collections).

use axum::body::{Body, Bytes};
use axum::extract::Path;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::{nft, token_launcher};

use crate::http::*;

pub fn routes() -> Router {
    Router::new()
        .route("/api/nft", get(overview))
        .route("/api/nft/mine", get(mine))
        .route("/api/nft/collections/{address}", get(collection))
        .route("/api/nft/call", post(call))
        .route("/api/nft/tx", post(record_tx))
        .route("/api/launch", get(launch_status))
        .route("/api/launch/call", post(launch_call))
        .route("/api/launch/tx", post(launch_tx))
        .route("/nft/genesis/{id}", get(genesis_meta))
        .route("/nft/meta/{draft}/{id}", get(draft_meta))
}

async fn overview() -> Reply {
    ok(&nft::overview().await?)
}

async fn mine(headers: HeaderMap) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    ok(&nft::mine(&account).await?)
}

async fn collection(Path(address): Path<String>) -> Reply {
    ok(&nft::collection(&address).await?)
}

/// The call for the person's Agentic Wallet: `{ action, ... }` (see `nft::call`).
async fn call(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    if rate_limited(&format!("nft-call:{account}"), 30) {
        return err("Too many tries. Wait a minute.", 429);
    }
    ok(&nft::call(&account, &body_value(&body)).await?)
}

async fn record_tx(headers: HeaderMap, body: Bytes) -> Reply {
    if rate_limited(&format!("nft-tx:{}", client_ip(&headers)), 30) {
        return err("Too many tries. Wait a minute.", 429);
    }
    ok(&nft::record_tx(body_value(&body)["txHash"].as_str().unwrap_or("")).await?)
}

async fn launch_status() -> Reply {
    ok(&token_launcher::status().await?)
}

/// `{ name, symbol, meta, creator }` to launch, or `{ collect: token }` to collect fees.
async fn launch_call(headers: HeaderMap, body: Bytes) -> Reply {
    let account = require_account(&headers, "Not signed in.")?;
    if rate_limited(&format!("launch-call:{account}"), 20) {
        return err("Too many tries. Wait a minute.", 429);
    }
    let b = body_value(&body);
    let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
    if let Some(t) = b["collect"].as_str() {
        return ok(&token_launcher::collect_call(&account, t).await?);
    }
    ok(&token_launcher::launch_call(&account, &s("name"), &s("symbol"), &s("meta"), &s("creator")).await?)
}

async fn launch_tx(headers: HeaderMap, body: Bytes) -> Reply {
    if rate_limited(&format!("launch-tx:{}", client_ip(&headers)), 30) {
        return err("Too many tries. Wait a minute.", 429);
    }
    ok(&token_launcher::record_tx(body_value(&body)["txHash"].as_str().unwrap_or("")).await?)
}

/// `<id>` is the metadata (JSON), `<id>.svg` the artwork.
async fn genesis_meta(Path(id): Path<String>) -> Reply {
    if let Some(n) = id.strip_suffix(".svg") {
        let n: u64 = n.parse().map_err(|_| orvyn_core::Error::not_found("No such Genesis."))?;
        if n == 0 || n > nft::GENESIS_SUPPLY as u64 {
            return Err(orvyn_core::Error::not_found("No such Genesis.").into());
        }
        let r = Response::new(Body::from(nft::genesis_svg(n)));
        return Ok(with_headers(r, &[("content-type", "image/svg+xml"), ("cache-control", "public, max-age=86400"), ("access-control-allow-origin", "*")]));
    }
    let n: u64 = id.trim_end_matches(".json").parse().map_err(|_| orvyn_core::Error::not_found("No such Genesis."))?;
    Ok(with_headers(ok(&nft::genesis_meta(n)?)?, &[("access-control-allow-origin", "*"), ("cache-control", "public, max-age=3600")]))
}

async fn draft_meta(Path((draft, id)): Path<(String, String)>) -> Reply {
    let n: u64 = id.trim_end_matches(".json").parse().map_err(|_| orvyn_core::Error::not_found("No such NFT."))?;
    Ok(with_headers(ok(&nft::draft_meta(&draft, n).await?)?, &[("access-control-allow-origin", "*"), ("cache-control", "public, max-age=3600")]))
}
