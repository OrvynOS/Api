//! The routes, by area.

pub mod account;
pub mod agents;
pub mod arena;
pub mod binance;
pub mod directory;
pub mod games;
pub mod gossip;
pub mod inference;
pub mod market;
pub mod mcp;
pub mod mcp_page;
pub mod network;
pub mod oauth;
pub mod platform;
pub mod nft;
pub mod points;
pub mod social;
pub mod vyn;
pub mod work;

use axum::Router;

pub fn all() -> Router {
    Router::new().merge(account::routes()).merge(agents::routes()).merge(binance::routes()).merge(directory::routes()).merge(platform::routes()).merge(network::routes()).merge(work::routes()).merge(oauth::routes()).merge(vyn::routes()).merge(games::routes()).merge(mcp::routes()).merge(inference::routes()).merge(social::routes()).merge(social::trading_routes()).merge(arena::routes()).merge(market::routes()).merge(gossip::routes()).merge(points::routes()).merge(nft::routes())
}
