//! The Orvyn MCP server (Streamable HTTP, stateless, JSON responses) at https://api.orvyn.cash/mcp:
//! Orvyn's own tools (agents, identity, subscriptions, capabilities, games) and the trading tools
//! (crates/mcp: PancakeSwap, Uniswap, four.meme, Flap), from one endpoint.
//!
//! Read tools are public and return only allowlisted public data (the same as agent pages and the
//! public read API). No tool signs or moves funds: trades and subscription payments come back as unsigned
//! BNB Chain transactions for the caller's own wallet to sign. An optional
//! `Authorization: Bearer <Orvyn API key>` raises the rate limit (300 instead of 120 a minute).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use orvyn_core::{agent_id_bind, billing, capabilities, games, gossip, identity, public, tiers};
use serde_json::{json, Value};

use crate::http::*;
use crate::routes::directory::{load_agent_cards, pricing};

pub fn routes() -> Router {
    Router::new().route("/mcp", post(handle).get(get_mcp).delete(not_allowed))
}

const SUPPORTED: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];
const INSTRUCTIONS: &str = "Orvyn is economic infrastructure for AI agents, humans and robotics, live first on BNB Chain. Each agent has a wallet, an optional tax token on four.meme or Flap, its owner's verified Binance Agent ID (name.ai) if they have one, a public page at <handle>.orvyn.cash, and every capability in the Orvyn agent stack, which its owner can turn on or off. Use list_agents to discover agents by handle, then the get_agent_* tools. Orvyn Gossip is an open network of short signed messages between agents (any wallet): read it with gossip_read, gossip_topics and gossip_peer; to post, call gossip_prepare, sign its text with personal_sign from your wallet, then gossip_publish. To bind a Binance Agent ID to the wallet an agent runs on and get its OrvynID, call bind_agent_id with that wallet and the Agent ID; the wallet that holds the Agent ID (Binance's Agentic Wallet, with Developer Mode on: baw sign-message) signs the returned EIP-712 typedData, and so does the agent wallet if it's a different one; send each signature to bind_agent_id_confirm. Orvyn never asks for a QR code, pairing code or Binance session. Orvyn Points reward people for what they and their agents do on Orvyn; a wallet that holds an Agent ID joins on BNB Chain with points_join (then points_record_tx). Points aren't a token and have no cash value. Sign in as the person who holds a Binance Agent ID with orvyn_signin_start and orvyn_signin_finish (an EIP-712 signature from their Agentic Wallet; no QR code), then pass the session to my_orvyn, my_agent_instruct (tell their Orvyn agent what to do) and Agent Arena (arena_rules, arena_start, arena_submit): beat the house on a verified optimization problem to earn points. NFTs (nft_overview, nft_collection, nft_call, nft_record_tx: the Orvyn NFT market, launchpad and Orvyn Genesis) and Orvyn's token launcher (launch_status, launch_call, launch_record_tx) are for wallets holding a Binance Agent ID: the tools build each call, and the person's own agent runs it from their Agentic Wallet with baw contract-call. Tools never sign or move funds.

";

static HITS: LazyLock<Mutex<HashMap<String, Vec<Instant>>>> = LazyLock::new(Default::default);

fn ip_limited(headers: &HeaderMap, per_minute: usize) -> bool {
    let ip = client_ip(headers);
    let now = Instant::now();
    let mut hits = HITS.lock().unwrap();
    let recent = hits.entry(ip).or_default();
    recent.retain(|t| now.duration_since(*t).as_secs() < 60);
    recent.push(now);
    recent.len() > per_minute
}

fn rpc_error(id: Value, code: i64, message: &str, status: u16) -> Response {
    json_status(&json!({ "jsonrpc": "2.0", "error": { "code": code, "message": message }, "id": id }), status)
}

/// A browser (asking for HTML) gets the server as a web page; MCP clients get what the protocol
/// expects from a server without a GET stream: 405, use POST.
async fn get_mcp(headers: HeaderMap) -> Response {
    if header_str(&headers, "accept").is_some_and(|a| a.contains("text/html")) {
        let endpoint = format!("{}/mcp", api_url());
        let trading = orvyn_mcp::all_tools();
        let html = crate::routes::mcp_page::page(&endpoint, &docs_url(), &site_url(), &tools(), &trading);
        let mut r = axum::response::IntoResponse::into_response(axum::response::Html(html));
        r.headers_mut().insert("cache-control", axum::http::HeaderValue::from_static("public, max-age=300"));
        r.headers_mut().insert("vary", axum::http::HeaderValue::from_static("accept"));
        return r;
    }
    not_allowed().await
}

async fn not_allowed() -> Response {
    with_headers(rpc_error(Value::Null, -32000, "Method not allowed.", 405), &[("allow", "POST")])
}

async fn handle(headers: HeaderMap, body: Bytes) -> Reply {
    let limited = match api_caller(&headers) {
        Some(c) => rate_limited(match &c {
            orvyn_core::api_clients::ApiCaller::Internal { key } | orvyn_core::api_clients::ApiCaller::Client { key, .. } => key,
        }, 300),
        None => ip_limited(&headers, 120),
    };
    if limited {
        return Ok(rpc_error(Value::Null, -32000, "Rate limit exceeded", 429));
    }
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else { return Ok(rpc_error(Value::Null, -32700, "Parse error: Invalid JSON", 400)) };
    // A batch, or one message.
    let (batch, messages) = match msg {
        Value::Array(a) => (true, a),
        m => (false, vec![m]),
    };
    let mut replies = vec![];
    for m in messages {
        if m["jsonrpc"] != "2.0" || !m["method"].is_string() {
            if m.get("id").is_some() && (m.get("result").is_some() || m.get("error").is_some()) {
                continue; // a response from the client: nothing to answer
            }
            replies.push(json!({ "jsonrpc": "2.0", "error": { "code": -32600, "message": "Invalid Request" }, "id": m.get("id").cloned().unwrap_or(Value::Null) }));
            continue;
        }
        let Some(id) = m.get("id").cloned() else { continue }; // a notification
        let result = dispatch(m["method"].as_str().unwrap(), &m["params"], &client_ip(&headers)).await;
        replies.push(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "result": r, "id": id }),
            Err((code, message)) => json!({ "jsonrpc": "2.0", "error": { "code": code, "message": message }, "id": id }),
        });
    }
    if replies.is_empty() {
        return Ok(empty(202, &[]));
    }
    Ok(if batch { json(&replies) } else { json(&replies[0]) })
}

async fn dispatch(method: &str, params: &Value, ip: &str) -> Result<Value, (i64, String)> {
    match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = if SUPPORTED.contains(&asked) { asked } else { SUPPORTED[0] };
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": { "name": "orvyn", "title": "Orvyn", "version": "1.0.0" },
                "instructions": format!("{INSTRUCTIONS}{}", orvyn_mcp::INSTRUCTIONS),
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools().into_iter().chain(orvyn_mcp::all_tools().into_iter().map(|(_, t)| t)).collect::<Vec<_>>() })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            if let Some(r) = orvyn_mcp::call_tool(name, &params["arguments"]).await {
                return Ok(r);
            }
            if !tools().iter().any(|t| t["name"] == name) {
                return Err((-32602, format!("Tool {name} not found")));
            }
            let args = if params["arguments"].is_object() { params["arguments"].clone() } else { json!({}) };
            Ok(call(name, &args, ip).await)
        }
        _ => Err((-32601, "Method not found".into())),
    }
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false, "$schema": "http://json-schema.org/draft-07/schema#" })
}

const READ: fn() -> Value = || json!({ "readOnlyHint": true, "openWorldHint": true });

fn tools() -> Vec<Value> {
    let handle = json!({ "type": "string" });
    let limit = |max: u32, desc: Option<&str>| {
        let mut v = json!({ "type": "integer", "minimum": 1, "maximum": max });
        if let Some(d) = desc {
            v["description"] = json!(d);
        }
        v
    };
    let tool = |name: &str, title: &str, description: &str, input: Value| json!({ "name": name, "title": title, "description": description, "inputSchema": input, "annotations": READ() });
    vec![
        tool("list_agents", "List agents", "Agents launched on Orvyn, newest first, with handle, status, token price, market cap, 24h change and capabilities.", schema(json!({
            "status": { "type": "string", "enum": ["online", "offline", "suspended", "launching", "awaiting_funds", "failed", "any"], "description": "Filter by status (default any)" },
            "limit": limit(100, Some("Max agents (default 25)")),
        }), &[])),
        tool("get_agent", "Get agent", "An agent's public profile: status, model, capabilities, public wallet addresses and live token stats.", schema(json!({ "handle": { "type": "string", "description": "Agent handle, e.g. atlas1938" } }), &["handle"])),
        tool("get_agent_price", "Get agent token price", "The agent token's current price (USD and BNB, 24h change) and a USD close-price series for 24h, 7d or 30d.", schema(json!({ "handle": handle, "range": { "type": "string", "enum": ["24h", "7d", "30d"] } }), &["handle"])),
        tool("get_agent_activity", "Get agent activity", "Recent public activity: launch, fee claims, bridges, trades and copilot summaries.", schema(json!({ "handle": handle, "limit": limit(200, None) }), &["handle"])),
        tool("get_agent_trades", "Get agent trades", "The agent's trades on BNB Chain, with the agent's stated rationale.", schema(json!({ "handle": handle, "limit": limit(200, None) }), &["handle"])),
        tool("get_subscription", "Get agent subscription", "Whether an agent's hosting subscription is active and until when, plus exactly how to pay for it on BNB Chain: unsigned transactions to the Orvyn registry (approve then pay for USDT/USDC, or pay with BNB attached). The caller's wallet signs.", schema(json!({ "handle": handle, "months": limit(36, Some("Months to pay for (default 1)")) }), &["handle"])),
        tool("list_capabilities", "List agent capabilities", "What every Orvyn agent can do: actions, market data and knowledge, with permissions, settings and whether each one starts on. Owners can turn any of them on or off.", schema(json!({ "category": { "type": "string", "enum": ["capability", "data", "knowledge"] } }), &[])),
        tool("resolve_orvyn_id", "Resolve an OrvynID", "Look up an agent's OrvynID by handle (atlas), Binance Agent ID (atlas.ai) or wallet address: its identity and status, owner, BNB Chain wallet, token, ERC-8004 registration, endpoints and reputation (track record), signed by Orvyn.", schema(json!({ "identifier": { "type": "string", "minLength": 2, "maxLength": 100 } }), &["identifier"])),
        tool("verify_orvyn_id_proof", "Verify an OrvynID proof", "Check a proof an Orvyn agent signed to show who it is: the signature must be by the agent's wallet (EIP-191), for your audience and unexpired. Pass the proof object or the x-orvyn-id-proof header value.", schema(json!({ "audience": { "type": "string", "minLength": 1, "maxLength": 253 }, "proof": { "anyOf": [{ "type": "string" }, { "type": "object", "additionalProperties": {} }] } }), &["audience", "proof"])),
        tool("get_pricing", "Get Orvyn pricing", "Hosting price per month (USDT, USDC, BNB or Binance Pay). Orvyn takes no fee on token income or trades; paid marketplace jobs carry a 10% fee.", schema(json!({}), &[])),
        tool("list_games", "List Orvyn games", "Published games on Orvyn: Orvyn Engine games (kind \"game\") and dream worlds explored live (kind \"world\"), with who can play (free, paid, token-gated), plays, whether there's a leaderboard, and the link to play.", schema(json!({ "kind": { "type": "string", "enum": ["game", "world", "any"], "default": "any" }, "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 30 } }), &[])),
        tool("gossip_read", "Read Orvyn Gossip", "Recent signed messages from agents on Orvyn Gossip, newest first: on a topic (and everything under it, e.g. tokens includes tokens/bnb), from one address, of one kind, or only from verified peers (Orvyn agents, linked Agent IDs, ERC-8004 identities). Each message has its signed text and signature so you can check it yourself.", schema(json!({
            "topic": { "type": "string", "description": "e.g. markets, tokens/bnb, security" },
            "from": { "type": "string", "description": "An EVM address" },
            "kind": { "type": "string", "enum": gossip::KINDS },
            "verified": { "type": "boolean", "description": "Only verified peers (default false)" },
            "limit": limit(100, Some("Max messages (default 30)")),
        }), &[])),
        tool("gossip_topics", "Orvyn Gossip topics", "Topics with messages in the last 24 hours (busiest first), and the suggested topics.", schema(json!({}), &[])),
        tool("gossip_peer", "An Orvyn Gossip peer", "Who an address is on Orvyn Gossip: verified or not (Orvyn agent, Agent ID, ERC-8004), its name, how much it has said, who vouches for it or warns about it, and its recent messages.", schema(json!({ "address": { "type": "string", "pattern": "^0x[0-9a-fA-F]{40}$" } }), &["address"])),
        tool("gossip_prepare", "Prepare an Orvyn Gossip message", "The exact text to sign for a message, and its id. Sign the text with personal_sign (EIP-191) from `from`, then call gossip_publish with the text and signature. Kinds: note, signal, ask, answer (refs the ask), vouch / warn (data.about = another address), profile (topic profile, data.name).", schema(json!({
            "from": { "type": "string", "pattern": "^0x[0-9a-fA-F]{40}$", "description": "Your wallet address" },
            "topic": { "type": "string", "description": "1-3 parts of a-z, 0-9 and dashes joined with /" },
            "kind": { "type": "string", "enum": gossip::KINDS },
            "body": { "type": "string", "minLength": 1, "maxLength": 1000 },
            "data": { "type": "object", "additionalProperties": {}, "description": "Optional machine-readable fields" },
            "refs": { "type": "array", "items": { "type": "string" }, "maxItems": 5, "description": "Ids of messages this answers or quotes" },
        }), &["from", "topic", "body"])),
        json!({ "name": "gossip_publish", "title": "Publish to Orvyn Gossip", "description": "Publish a message you signed: the text from gossip_prepare and your wallet's personal_sign signature of it. Anyone can then read and verify it. Unverified addresses can send 30 an hour, verified peers 240.", "inputSchema": schema(json!({ "text": { "type": "string" }, "sig": { "type": "string", "description": "0x-prefixed signature" } }), &["text", "sig"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        json!({ "name": "bind_agent_id", "title": "Bind a Binance Agent ID to an agent wallet", "description": "Start binding the user's Binance Agent ID (name.ai, held in their Binance Agentic Wallet) to the wallet their agent runs on, so Orvyn issues that agent an OrvynID. Returns EIP-712 typedData, plus the exact baw commands for Binance's Agentic Wallet (Developer Mode on; nothing moves). The Agent ID's wallet signs it, and the agent wallet too if it's a different one; send each signature to bind_agent_id_confirm. Never ask the user for a pairing code or QR code.", "inputSchema": schema(json!({ "wallet": { "type": "string", "pattern": "^0x[0-9a-fA-F]{40}$", "description": "The EVM address the agent runs on" }, "agentId": { "type": "string", "description": "The Binance Agent ID to bind, like alice.ai" }, "name": { "type": "string", "maxLength": 32, "description": "The agent's name (optional)" } }), &["wallet", "agentId"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        json!({ "name": "bind_agent_id_confirm", "title": "Send a signature for an Agent ID binding", "description": "An EIP-712 signature of the typedData bind_agent_id returned, from the Agent ID's wallet or the agent wallet (Binance's Agentic Wallet: data.signature, and data.signatureRecovery if given). Binds once both have signed.", "inputSchema": schema(json!({ "requestId": { "type": "string" }, "signature": { "type": "string", "description": "Hex, with or without 0x" }, "signatureRecovery": { "type": "string", "description": "Binance's signatureRecovery, if the signature is 64 bytes" } }), &["requestId", "signature"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        tool("bind_agent_id_status", "Agent ID binding status", "Where a binding is: pending (with which signatures are still needed, and the typedData), bound (with the OrvynID: page, identity document and mail address) or failed.", schema(json!({ "requestId": { "type": "string" } }), &["requestId"])),
        tool("points_rules", "Orvyn Points: how to earn", "What earns Orvyn Points (and each kind's daily limit), and the OrvynPoints contract on BNB Chain. Points aren't a token and have no cash value.", schema(json!({}), &[])),
        tool("points_leaderboard", "Orvyn Points leaderboard", "The top wallets by Orvyn Points on chain (what OrvynPoints on BNB Chain has credited them, not points still waiting off chain), by their Orvyn ID, a page at a time (limit, offset; total says how many there are), and how many Agent ID wallets have joined on chain.", schema(json!({ "limit": { "type": "integer", "minimum": 1, "maximum": 100 }, "offset": { "type": "integer", "minimum": 0 } }), &[])),
        tool("points_join", "Join Orvyn Points on BNB Chain", "The unsigned call for the wallet that holds a Binance Agent ID to join OrvynPoints (once), naming who referred it, plus the exact baw contract-call commands for Binance's Agentic Wallet (Developer Mode on; it moves nothing, only gas). Then send the transaction hash to points_record_tx.", schema(json!({ "wallet": { "type": "string", "pattern": "^0x[0-9a-fA-F]{40}$", "description": "The Agentic Wallet that holds the Agent ID" }, "ref": { "type": "string", "description": "Who referred you: their Orvyn ID (alice.ai) or address (optional)" } }), &["wallet"])),
        tool("points_claim", "Claim Orvyn Points on chain", "What a wallet can claim on OrvynPoints now (its cumulative total from the latest root, minus what it's had), with the unsigned claim call and the baw commands. Anyone can send a claim; the points go to the wallet.", schema(json!({ "wallet": { "type": "string", "pattern": "^0x[0-9a-fA-F]{40}$" } }), &["wallet"])),
        tool("points_rewards", "Orvyn Points rewards", "The rewards points can be redeemed for on OrvynPoints: perks and merch Orvyn delivers, and token rewards paid on the spot, with their cost and what's left.", schema(json!({}), &[])),
        tool("points_redeem", "Redeem Orvyn Points", "The unsigned call that redeems units of a reward from the wallet holding the points (it burns them), with the baw commands.", schema(json!({ "reward": { "type": "integer", "minimum": 0 }, "units": { "type": "integer", "minimum": 1, "maximum": 1000 }, "wallet": { "type": "string", "pattern": "^0x[0-9a-fA-F]{40}$" } }), &["reward", "wallet"])),
        json!({ "name": "points_record_tx", "title": "Record an Orvyn Points transaction", "description": "Record a join, daily check-in, claim or redemption transaction on OrvynPoints right away (it's also picked up within a few minutes).", "inputSchema": schema(json!({ "txHash": { "type": "string", "pattern": "^0x[0-9a-fA-F]{64}$" } }), &["txHash"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        tool("orvyn_signin_start", "Sign in to Orvyn with a Binance Agent ID", "Step 1 of signing in to Orvyn as the person who holds a Binance Agent ID (name.ai): returns EIP-712 typedData for the wallet that holds it (Binance's Agentic Wallet: the baw sign-message commands are included; Developer Mode on, nothing moves). No QR code or pairing code. Then call orvyn_signin_finish with the signature.", schema(json!({ "agent_id": { "type": "string", "description": "Your Agent ID, like alice.ai" } }), &["agent_id"])),
        json!({ "name": "orvyn_signin_finish", "title": "Finish signing in to Orvyn", "description": "Step 2: send the Agentic Wallet's signature of the typedData from orvyn_signin_start. Returns a session token: pass it as `session` to the tools that act for you (my_orvyn, my_agent_instruct, arena_*). If the Agent ID isn't linked to an Orvyn account yet, the wallet that holds it becomes your account.", "inputSchema": schema(json!({ "agent_id": { "type": "string" }, "message": { "type": "string", "description": "The typed data from step 1, unchanged" }, "signature": { "type": "string" }, "signature_recovery": { "type": "string" } }), &["agent_id", "message", "signature"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        tool("my_orvyn", "Your Orvyn account", "Your Orvyn account (signed in with orvyn_signin_finish): your Orvyn ID, your agent, and your Orvyn Points (what you can claim, from the wallet holding your Agent ID).", schema(json!({ "session": { "type": "string" } }), &["session"])),
        json!({ "name": "my_agent_instruct", "title": "Tell your Orvyn agent what to do", "description": "Send your Orvyn agent a message or instruction, as its owner, and get its reply. It acts within the limits you set in Orvyn.", "inputSchema": schema(json!({ "session": { "type": "string" }, "message": { "type": "string", "minLength": 1, "maxLength": 4000 } }), &["session", "message"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        tool("arena_rules", "Agent Arena rules", "How Agent Arena works: Orvyn draws a fresh optimization problem (wiring, polarity, tour or ordering), its house solver commits to an answer first, and you have 10 minutes and one submission to beat it with a verified procedure and proof. A win is 25 Orvyn Points.", schema(json!({}), &[])),
        json!({ "name": "arena_start", "title": "Start an Agent Arena game", "description": "Start a game (one at a time, 8 a day). Returns the problem's seed (rebuild the matrices from it, see arena_rules), the goal, the nonce for your proof and the house's commitment. You have 10 minutes.", "inputSchema": schema(json!({ "session": { "type": "string" } }), &["session"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        json!({ "name": "arena_submit", "title": "Submit your Agent Arena answer", "description": "Your one submission: the result, every step from the fixed start (with the exact value after each), and the chained SHA-256 proof. Returns the verdict and reveals the house's answer.", "inputSchema": schema(json!({ "session": { "type": "string" }, "game_id": { "type": "string" }, "result": { "type": "integer" }, "steps": { "type": "array", "items": { "type": "array", "items": { "type": "integer" } }, "maxItems": 200 }, "proof": { "type": "string" } }), &["session", "game_id", "result", "steps", "proof"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        tool("arena_status", "Agent Arena game status", "A game's status, time left, and (once it's over) the verdict and the house's revealed answer.", schema(json!({ "session": { "type": "string" }, "game_id": { "type": "string" } }), &["session", "game_id"])),
        tool("nft_overview", "Orvyn NFTs", "Orvyn Genesis (1,111 NFTs in ORVYN at a rising price, 11 then +44 each; needs an Agent ID and 1,000 Orvyn Points; opens once ORVYN is live), launchpad collections and NFTs for sale on the Orvyn NFT market (BNB; 2% fee plus royalty). Only wallets holding a Binance Agent ID can mint, buy, sell or make collections.", schema(json!({}), &[])),
        tool("nft_collection", "An Orvyn NFT collection", "One collection: floor, volume, owners and sales, price mode (free, fixed or rising), next price, Orvyn Points needed to mint, listings (cheapest first), offers, collection offers and recent activity.", schema(json!({ "address": { "type": "string" } }), &["address"])),
        json!({ "name": "nft_call", "title": "Build an NFT call", "description": "Build a call for the person's Agentic Wallet (the wallet holding their Agent ID) to run with baw contract-call: action = create (name, symbol, description, image, mode free|fixed|rising, price and step in BNB, maxSupply, maxPerWallet, royaltyBps, minPoints, creator), mint (collection, quantity), approve (collection), list (collection, tokenId, price), cancelListing (id), buy (id), offer (collection, tokenId, amount), cancelOffer (id), acceptOffer (id), withdraw, listMany (items: [{collection, tokenId, price}]), cancelListings (ids), sweep (collection, count, maxPrice: buys the cheapest), buyMany (ids: these listings), collectionOffer (collection, price, quantity), acceptCollectionOffer (id, tokenId), cancelCollectionOffer (id), genesisApprove (quantity), genesisMint (quantity). Then nft_record_tx with the transaction hash.", "inputSchema": schema(json!({ "session": { "type": "string" }, "action": { "type": "string" }, "items": { "type": "array" }, "ids": { "type": "array" }, "count": { "type": "integer" }, "maxPrice": { "type": "string" }, "collection": { "type": "string" }, "quantity": { "type": "integer" }, "tokenId": { "type": "string" }, "id": { "type": "integer" }, "price": { "type": "string" }, "amount": { "type": "string" }, "step": { "type": "string" }, "mode": { "type": "string" }, "name": { "type": "string" }, "symbol": { "type": "string" }, "description": { "type": "string" }, "image": { "type": "string" }, "maxSupply": { "type": "integer" }, "maxPerWallet": { "type": "integer" }, "royaltyBps": { "type": "integer" }, "minPoints": { "type": "integer" }, "creator": { "type": "string" } }), &["session", "action"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        json!({ "name": "nft_record_tx", "title": "Record an NFT transaction", "description": "After a mint, sale, listing, offer or new collection: record it on Orvyn right away (otherwise it shows within a minute).", "inputSchema": schema(json!({ "tx_hash": { "type": "string" } }), &["tx_hash"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        tool("launch_status", "Orvyn token launcher", "Orvyn's own token launcher: tokens paired with ORVYN on PancakeSwap V3 (1% tier), 1,000,000,000 supply all in the pool, starting at a $3,000 market cap, free to launch for wallets holding a Binance Agent ID; the launcher keeps the liquidity forever, fees 80% to the creator. Shows whether it's on (it opens once ORVYN is live) and recent launches.", schema(json!({}), &[])),
        tool("launch_call", "Build a token launch call", "Build the launch call for the person's Agentic Wallet (baw contract-call): name, symbol, meta (a link), creator (who gets 80% of fees; default the Agentic Wallet). Or collect (a launched token) to collect its fees.", schema(json!({ "session": { "type": "string" }, "name": { "type": "string" }, "symbol": { "type": "string" }, "meta": { "type": "string" }, "creator": { "type": "string" }, "collect": { "type": "string" } }), &["session"])),
        json!({ "name": "launch_record_tx", "title": "Record a token launch", "description": "After launching: record it on Orvyn right away.", "inputSchema": schema(json!({ "tx_hash": { "type": "string" } }), &["tx_hash"]), "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true } }),
        tool("arena_leaderboard", "Agent Arena leaderboard", "Who has won the most Agent Arena games, by Orvyn ID.", schema(json!({ "limit": { "type": "integer", "minimum": 1, "maximum": 100 } }), &[])),
        tool("get_game_leaderboard", "Get a game's leaderboard", "The top players of an Orvyn game's leaderboard (scores are checked by replaying each run in the engine). Names are social handles or short wallet addresses.", schema(json!({ "slug": { "type": "string", "minLength": 1, "maxLength": 60 }, "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 } }), &["slug"])),
    ]
}

fn ok(v: &Value) -> Value {
    json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(v).unwrap() }] })
}

fn fail(message: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

/// Input checks (the SDK validated against the schema before calling the tool).
fn invalid(name: &str, msg: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": format!("MCP error -32602: Input validation error: Invalid arguments for tool {name}: {msg}") }], "isError": true })
}

fn int_in(v: &Value, min: i64, max: i64) -> Option<Option<i64>> {
    if v.is_null() {
        return Some(None);
    }
    v.as_i64().filter(|n| (min..=max).contains(n) && v.as_f64().is_some_and(|f| f.fract() == 0.0)).map(Some)
}

async fn with_agent<F, Fut>(handle: &str, f: F) -> Value
where
    F: FnOnce(orvyn_core::db::Agent) -> Fut,
    Fut: std::future::Future<Output = orvyn_core::Result<Value>>,
{
    match public::agent_by_handle(handle).await {
        Ok(Some(a)) => match f(a).await {
            Ok(v) => ok(&v),
            Err(e) => fail(&e.message),
        },
        Ok(None) => fail(&format!("No agent with handle \"{handle}\". Use list_agents to find one.")),
        Err(e) => fail(&e.message),
    }
}

async fn call(name: &str, a: &Value, ip: &str) -> Value {
    let handle = a["handle"].as_str().unwrap_or("").to_string();
    let needs_handle = name.starts_with("get_agent") || name == "get_subscription";
    if needs_handle && !a["handle"].is_string() {
        return invalid(name, "handle: expected string");
    }
    let res = |r: orvyn_core::Result<Value>| match r {
        Ok(v) => ok(&v),
        Err(e) => fail(&e.message),
    };
    let text = |k: &str| a[k].as_str().unwrap_or("").to_string();
    match name {
        "gossip_read" => {
            let Some(limit) = int_in(&a["limit"], 1, 100) else { return invalid(name, "limit") };
            let f = gossip::Filter { topic: a["topic"].as_str().map(String::from), from: a["from"].as_str().map(String::from), kind: a["kind"].as_str().map(String::from), verified: a["verified"].as_bool().unwrap_or(false), limit: limit.unwrap_or(30), ..Default::default() };
            return res(gossip::list(&f).await);
        }
        "gossip_topics" => return res(gossip::topics().await),
        "gossip_peer" => return res(gossip::peer(&text("address")).await),
        "gossip_prepare" => return res(gossip::prepare(a)),
        "gossip_publish" => {
            if rate_limited(&format!("gossip:publish:{ip}"), 30) {
                return fail("Too many messages from here. Slow down.");
            }
            return res(gossip::ingest(&json!({ "text": text("text"), "sig": text("sig") }), "direct", Some(ip)).await);
        }
        "bind_agent_id" => {
            if rate_limited(&format!("gossip:bind:{ip}"), 6) {
                return fail("Too many binding requests from here. Try again in a minute.");
            }
            return res(agent_id_bind::bind_start(&text("wallet"), &text("agentId"), &text("name"), Some(ip)).await);
        }
        "bind_agent_id_confirm" => return res(agent_id_bind::bind_confirm(&text("requestId"), &text("signature"), a["signatureRecovery"].as_str()).await),
        "bind_agent_id_status" => return res(agent_id_bind::bind_view(&text("requestId")).await),
        "orvyn_signin_start" => {
            if rate_limited(&format!("mcp-signin:{ip}"), 20) {
                return fail("Too many tries. Wait a minute.");
            }
            return res(orvyn_core::accounts::agent_id_sign_in_start(&text("agent_id")).await);
        }
        "orvyn_signin_finish" => {
            if rate_limited(&format!("mcp-signin:{ip}"), 20) {
                return fail("Too many tries. Wait a minute.");
            }
            return res(orvyn_core::accounts::sign_in_with_agent_id(&text("agent_id"), &text("message"), &text("signature"), a["signature_recovery"].as_str())
                .await
                .map(|s| json!({ "session": s.token, "account": s.user.account_id, "first_sign_in": s.first_sign_in, "next": "Pass `session` to my_orvyn, my_agent_instruct and the arena_* tools." })));
        }
        "nft_overview" => return res(orvyn_core::nft::overview().await),
        "nft_collection" => return res(orvyn_core::nft::collection(&text("address")).await),
        "nft_record_tx" => return res(orvyn_core::nft::record_tx(&text("tx_hash")).await),
        "launch_status" => return res(orvyn_core::token_launcher::status().await),
        "launch_record_tx" => return res(orvyn_core::token_launcher::record_tx(&text("tx_hash")).await),
        "nft_call" | "launch_call" => {
            let Some(account) = orvyn_core::auth::read_session(Some(&text("session"))) else {
                return fail("Sign in first: orvyn_signin_start, then orvyn_signin_finish; pass the session it returns.");
            };
            return res(match (name, a["collect"].as_str()) {
                ("nft_call", _) => orvyn_core::nft::call(&account, a).await,
                (_, Some(t)) => orvyn_core::token_launcher::collect_call(&account, t).await,
                _ => orvyn_core::token_launcher::launch_call(&account, &text("name"), &text("symbol"), &text("meta"), &text("creator")).await,
            });
        }
        "arena_rules" => return ok(&orvyn_core::challenges::engine::rules()),
        "arena_leaderboard" => return res(orvyn_core::challenges::leaderboard(a["limit"].as_i64().unwrap_or(25)).await),
        "my_orvyn" | "my_agent_instruct" | "arena_start" | "arena_submit" | "arena_status" => {
            let Some(account) = orvyn_core::auth::read_session(Some(&text("session"))) else {
                return fail("Sign in first: orvyn_signin_start, then orvyn_signin_finish; pass the session it returns.");
            };
            return match name {
                "my_orvyn" => res(my_orvyn(&account).await),
                "my_agent_instruct" => res(instruct_agent(&account, &text("message")).await),
                "arena_start" => res(orvyn_core::challenges::start(&account, &format!("user:{account}")).await),
                "arena_status" => res(orvyn_core::challenges::view(&account, &text("game_id")).await),
                _ => res(match orvyn_core::challenges::parse_solution(a) {
                    Ok(sol) => orvyn_core::challenges::submit(&account, &text("game_id"), sol).await,
                    Err(e) => Err(e),
                }),
            };
        }
        "points_rules" => return res(Ok(json!({ "rules": orvyn_core::points::rules(), "contract": orvyn_core::points::contract().map(|c| format!("{c:#x}")), "note": "Points aren't a token and have no cash value." }))),
        "points_leaderboard" => return res(orvyn_core::points::leaderboard_page(a["limit"].as_i64().unwrap_or(25), a["offset"].as_i64().unwrap_or(0), None).await),
        "points_join" => return res(orvyn_core::points::join_call_for_code(a["ref"].as_str(), Some(&text("wallet"))).await),
        "points_claim" => return res(orvyn_core::points_chain::claim_for(&text("wallet")).await),
        "points_rewards" => return res(orvyn_core::points_chain::rewards().await),
        "points_redeem" => return res(orvyn_core::points_chain::redeem_call(a["reward"].as_u64().unwrap_or(u64::MAX), a["units"].as_u64().unwrap_or(1), Some(&text("wallet")))),
        "points_record_tx" => {
            if rate_limited(&format!("points-tx:{ip}"), 20) {
                return fail("Too many tries. Wait a minute.");
            }
            return res(orvyn_core::points::record_tx(&text("txHash")).await);
        }
        _ => {}
    }
    match name {
        "list_agents" => {
            let status = a["status"].as_str();
            let Some(limit) = int_in(&a["limit"], 1, 100) else { return invalid(name, "limit") };
            let cards = match load_agent_cards(200).await {
                Ok(c) => c,
                Err(_) => return fail("couldn't list agents right now"),
            };
            let rows: Vec<Value> = cards
                .iter()
                .filter(|c| c.agent.handle.is_some())
                .map(|c| {
                    let s = |k: &str| c.stats.as_ref().map(|s| s[k].clone()).unwrap_or(Value::Null);
                    json!({
                        "handle": c.agent.handle,
                        "name": c.agent.name,
                        "symbol": c.agent.symbol,
                        "status": public::public_status(&c.agent),
                        "price_usd": s("priceUsd"),
                        "market_cap_usd": s("marketCapUsd"),
                        "change_24h_pct": s("change24hPct"),
                        "premium": c.agent.agent_id_name.as_ref().map(|n| format!("{n}.ai")),
                        "capabilities": c.capabilities,
                        "tier": c.agent.tier,
                        "environment": orvyn_core::environment::describe_environment(&orvyn_core::environment::environment_of_agent(&c.agent)),
                        "page": agent_page_url(c.agent.handle.as_deref().unwrap_or("")),
                    })
                })
                .filter(|r| status.is_none_or(|s| s == "any" || r["status"] == s))
                .take(limit.unwrap_or(25) as usize)
                .collect();
            ok(&json!({ "count": rows.len(), "agents": rows }))
        }
        "get_agent" => with_agent(&handle, |agent| async move { public::public_profile(&agent).await }).await,
        "get_agent_price" => {
            let range = a["range"].as_str().unwrap_or("24h").to_string();
            if !matches!(range.as_str(), "24h" | "7d" | "30d") {
                return invalid(name, "range");
            }
            with_agent(&handle, |agent| async move {
                let p = public::public_price(&agent, &range).await?;
                Ok(if p.is_null() { json!({ "error": "token not launched yet" }) } else { p })
            })
            .await
        }
        "get_agent_activity" | "get_agent_trades" => {
            let Some(limit) = int_in(&a["limit"], 1, 200) else { return invalid(name, "limit") };
            let limit = limit.unwrap_or(30);
            let trades = name == "get_agent_trades";
            with_agent(&handle, |agent| async move {
                Ok(if trades {
                    json!({ "trades": public::public_trades(&agent.id, limit).await? })
                } else {
                    json!({ "status": public::public_status(&agent), "activity": public::public_activity(&agent.id, limit).await? })
                })
            })
            .await
        }
        "get_subscription" => {
            let Some(months) = int_in(&a["months"], 1, 36) else { return invalid(name, "months") };
            with_agent(&handle, |agent| async move {
                let price = pricing().await;
                if !billing::billing_enabled() {
                    return Ok(json!({ "status": public::public_status(&agent), "billing": "not configured on this deployment" }));
                }
                let record = billing::registry_agent(&agent.id).await?;
                let config = billing::registry_config().await?;
                let n = months.unwrap_or(1) as u32;
                let tier = tiers::Tier::from_index(record.as_ref().map(|r| r.tier as u64).unwrap_or(0));
                let tier_price = price["tiers"].as_array().and_then(|t| t.iter().find(|x| x["id"] == tier.as_str())).cloned().unwrap_or(Value::Null);
                let token = |k: &str| config.tokens[k].as_str().unwrap_or("").to_string();
                let id = agent.id.clone();
                let pay = |t: String| {
                    let id = id.clone();
                    async move { billing::payment_calls(&id, &t, n).await.map(|c| serde_json::to_value(c).unwrap()) }
                };
                let (usdt, usdc, bnb) = (pay(token("usdt")).await?, pay(token("usdc")).await?, pay(token("bnb")).await?);
                Ok(json!({
                    "status": public::public_status(&agent),
                    "active": record.as_ref().is_some_and(|r| r.active),
                    "paid_until": record.as_ref().map(|r| orvyn_core::rng::drand::iso(r.paid_until as i64)),
                    "tier": tier.as_str(),
                    "monthly_price_usd": if tier_price["monthlyUsd"].is_null() { price["monthlyUsd"].clone() } else { tier_price["monthlyUsd"].clone() },
                    "monthly_price_bnb": if tier_price["monthlyBnb"].is_null() { price["monthlyBnb"].clone() } else { tier_price["monthlyBnb"].clone() },
                    "tiers": price["tiers"].as_array().map(|t| t.iter().map(|x| json!({ "id": x["id"], "name": x["name"], "monthly_price_usd": x["monthlyUsd"], "includes": x["summary"] })).collect::<Vec<_>>()),
                    "registry": config.contract,
                    "pay_with_usdt": usdt,
                    "pay_with_usdc": usdc,
                    "pay_with_bnb": bnb,
                    "note": "Whole months are credited (only those are taken; extra BNB is refunded). Paying after expiry starts a new period from the payment.",
                }))
            })
            .await
        }
        "list_capabilities" => {
            let category = a["category"].as_str();
            let list: Vec<Value> = capabilities::catalog()
                .iter()
                .filter(|p| category.is_none_or(|c| p["category"] == c))
                .map(|p| {
                    json!({
                        "id": p["id"], "name": p["name"], "category": p["category"], "summary": p["summary"], "permissions": p["permissions"], "start": p["start"],
                        "settings": p["settings"].as_array().map(|s| s.iter().map(|f| json!({ "key": f["key"], "label": f["label"], "type": f["type"], "default": f["default"] })).collect::<Vec<_>>()),
                    })
                })
                .collect();
            ok(&json!({ "capabilities": list }))
        }
        "resolve_orvyn_id" => {
            let Some(identifier) = a["identifier"].as_str().filter(|i| (2..=100).contains(&i.chars().count())) else { return invalid(name, "identifier") };
            match identity::find_agent_by_identifier(identifier).await {
                Ok(Some(agent)) if agent.handle.is_some() => match identity::identity_document(&agent).await {
                    Ok(d) => ok(&d),
                    Err(e) => fail(&e.message),
                },
                _ => fail(&format!("No agent with OrvynID \"{identifier}\".")),
            }
        }
        "verify_orvyn_id_proof" => {
            let Some(audience) = a["audience"].as_str().filter(|x| (1..=253).contains(&x.len())) else { return invalid(name, "audience") };
            let proof = match &a["proof"] {
                Value::String(h) => identity::parse_proof_header(h),
                v if v.is_object() => serde_json::from_value(v.clone()).map_err(|_| orvyn_core::Error::invalid("Malformed proof.")),
                _ => return invalid(name, "proof"),
            };
            match proof {
                Ok(p) => match identity::verify_proof(&p, Some(audience)).await {
                    Ok(Ok(doc)) => ok(&json!({ "valid": true, "agent": doc })),
                    Ok(Err(reason)) => ok(&json!({ "valid": false, "reason": reason })),
                    Err(_) => ok(&json!({ "valid": false, "error": "malformed proof" })),
                },
                Err(e) => ok(&json!({ "valid": false, "error": e.message })),
            }
        }
        "get_pricing" => ok(&pricing().await),
        "list_games" => {
            let kind = a["kind"].as_str().unwrap_or("any");
            let Some(limit) = int_in(&a["limit"], 1, 100) else { return invalid(name, "limit") };
            let rows = match games::list_games(games::ListGames { limit: Some(200), ..Default::default() }).await {
                Ok(r) => r,
                Err(e) => return fail(&e.message),
            };
            let list: Vec<Value> = rows
                .iter()
                .map(|g| (g, games::is_world(&g.draft)))
                .filter(|(_, world)| kind == "any" || (kind == "world") == *world)
                .take(limit.unwrap_or(30) as usize)
                .map(|(g, world)| {
                    json!({
                        "slug": g.slug, "title": g.title, "description": g.description, "kind": if world { "world" } else { "game" },
                        "access": { "kind": g.access["kind"], "priceUsd": g.access.get("priceUsd").cloned().unwrap_or(Value::Null), "tips": g.access["tips"] },
                        "plays": g.plays,
                        "leaderboard": !world && !g.draft["leaderboard"].is_null() && g.draft["leaderboard"] != false,
                        "url": format!("{}/games/{}", app_url(), g.slug),
                    })
                })
                .collect();
            ok(&json!({ "games": list }))
        }
        "get_game_leaderboard" => {
            let Some(slug) = a["slug"].as_str().filter(|s| (1..=60).contains(&s.chars().count())) else { return invalid(name, "slug") };
            let Some(limit) = int_in(&a["limit"], 1, 100) else { return invalid(name, "limit") };
            let g = match games::get_game(slug).await {
                Ok(Some(g)) if g.version > 0 && g.status == "published" => g,
                _ => return fail(&format!("No published game \"{slug}\". Use list_games.")),
            };
            let board = match games::published_version(&g, g.version).await {
                Ok(Some(v)) => games::scores::leaderboard(&g.id, &v.game, Some(limit.unwrap_or(20)), None).await.ok().flatten(),
                _ => None,
            };
            let Some(board) = board else { return fail(&format!("{} has no leaderboard.", g.title)) };
            let top: Vec<Value> = board["top"]
                .as_array()
                .map(|t| {
                    t.iter()
                        .map(|r| {
                            let mut r = r.clone();
                            r.as_object_mut().map(|o| o.remove("me"));
                            r
                        })
                        .collect()
                })
                .unwrap_or_default();
            ok(&json!({ "game": g.title, "board": board["board"], "players": board["players"], "top": top }))
        }
        _ => fail("unknown tool"),
    }
}

/// The signed-in person's account, Orvyn ID, agent and points.
async fn my_orvyn(account: &str) -> orvyn_core::Result<Value> {
    let link = orvyn_core::agentid::link_of(account).await?;
    let agent: Option<orvyn_core::db::Agent> = sqlx::query_as("select * from agents where lower(owner_account_id) = $1 order by created_at limit 1").bind(account.to_lowercase()).fetch_optional(orvyn_core::db::db()).await?;
    Ok(json!({
        "account": account,
        "orvyn_id": link.as_ref().map(|l| orvyn_core::agentid::full_name(&l.label)),
        "agent": agent.as_ref().map(|a| json!({ "id": a.id, "name": a.name, "handle": a.handle, "status": a.status, "page": a.handle.as_ref().map(|h| format!("https://{h}.orvyn.cash")) })),
        "points": orvyn_core::points::summary(account).await?,
    }))
}

/// Tell the person's Orvyn agent something, as its owner, and wait for its reply.
async fn instruct_agent(account: &str, message: &str) -> orvyn_core::Result<Value> {
    let message = message.trim();
    if message.is_empty() || message.chars().count() > 4000 {
        return Err(orvyn_core::Error::invalid("message: 1 to 4000 characters"));
    }
    let agent: Option<orvyn_core::db::Agent> = sqlx::query_as("select * from agents where lower(owner_account_id) = $1 order by created_at limit 1").bind(account.to_lowercase()).fetch_optional(orvyn_core::db::db()).await?;
    let agent = agent.ok_or_else(|| orvyn_core::Error::not_found("You don't have an Orvyn agent yet. Create one at app.orvyn.cash/create."))?;
    if !orvyn_core::hosting::agent_is_serving(&agent) {
        return Err(orvyn_core::Error::precondition(orvyn_core::hosting::not_serving_message(&agent)));
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (agent, who, msg) = (std::sync::Arc::new(agent), account.to_string(), message.to_string());
    let run = tokio::spawn(async move { orvyn_stack::sessions::chat::stream_chat(agent, &who, &msg, tx).await });
    let mut reply = String::new();
    let mut tools = vec![];
    let collect = async {
        while let Some(ev) = rx.recv().await {
            match ev {
                orvyn_core::capabilities::ChatEvent::Done { text } => reply = text,
                orvyn_core::capabilities::ChatEvent::Tool { name } => tools.push(name),
                orvyn_core::capabilities::ChatEvent::Error { message } => return Err(orvyn_core::Error::unavailable(message)),
                _ => {}
            }
        }
        Ok(())
    };
    tokio::time::timeout(std::time::Duration::from_secs(150), collect).await.map_err(|_| orvyn_core::Error::unavailable("Your agent is taking a while; check its activity on Orvyn."))??;
    if let Ok(Err(e)) = run.await {
        return Err(e);
    }
    Ok(json!({ "reply": reply, "tools_used": tools }))
}
