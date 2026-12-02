//! Orvyn Earn against a vault the test controls: deposits only when the vault is open, the risks are
//! accepted, the total is within the limit and a trial run works; withdrawals always, to the same
//! wallet; nothing that couldn't be read is shown as zero. (It was also run against the real vaults, on
//! a local copy of Base.)
mod support;

use std::sync::{LazyLock, Mutex};

use alloy::primitives::{keccak256, Address, U256};
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use orvyn_api::app;
use orvyn_core::earn::VAULTS;
use orvyn_core::evm::BASE;
use serde_json::{json, Value};
use tower::ServiceExt;

sol! {
    function balanceOf(address account) returns (uint256);
    function previewRedeem(uint256 shares) returns (uint256);
    function performanceFee() returns (uint96);
    function managementFee() returns (uint96);
    function approve(address spender, uint256 amount) returns (bool);
    function deposit(uint256 assets, address onBehalf) returns (uint256);
    function withdraw(uint256 assets, address receiver, address onBehalf) returns (uint256);
    function redeem(uint256 shares, address receiver, address onBehalf) returns (uint256);
}

/// One share (18 decimals) is worth one USDC (6).
const SHARE: u64 = 1_000_000_000_000;

struct Chain {
    down: bool,
    usdc: u64,
    eth: u64,
    /// What `ME` has in the first vault, in USDC's smallest unit.
    held: u64,
    /// What the vault can pay out.
    cash: u64,
    takes_deposits: bool,
}
static CHAIN: LazyLock<Mutex<Chain>> = LazyLock::new(|| Mutex::new(Chain { down: false, usdc: 5_000_000_000, eth: 1, held: 0, cash: u64::MAX, takes_deposits: true }));

const ME: &str = "0x00000000000000000000000000000000000000a1";

fn set(f: impl FnOnce(&mut Chain)) {
    f(&mut CHAIN.lock().unwrap());
}

/// None: the contract reverts.
fn answer(req: &Value) -> Option<Vec<u8>> {
    let c = CHAIN.lock().unwrap();
    let word = |n: u64| Some(U256::from(n).abi_encode());
    if req["method"] == "eth_getBalance" {
        return word(c.eth);
    }
    assert_eq!(req["method"], "eth_call");
    assert_eq!(req["params"][1], "latest", "everything is read and tried on finished blocks");
    let tx = &req["params"][0];
    let to = tx["to"].as_str().unwrap_or("").to_lowercase();
    let from = tx["from"].as_str().unwrap_or("").to_lowercase();
    let data = hex::decode(tx["input"].as_str().or(tx["data"].as_str()).unwrap_or("").trim_start_matches("0x")).unwrap();
    if let Ok(b) = balanceOfCall::abi_decode(&data) {
        let mine = format!("{:#x}", b.account) == ME;
        return if to == BASE.usdc { word(c.usdc) } else { Some((U256::from(if mine && to == VAULTS[0].address { c.held } else { 0 }) * U256::from(SHARE)).abi_encode()) };
    }
    if let Ok(p) = previewRedeemCall::abi_decode(&data) {
        return Some((p.shares / U256::from(SHARE)).abi_encode());
    }
    if performanceFeeCall::abi_decode(&data).is_ok() {
        return word(100_000_000_000_000_000); // 10%
    }
    if managementFeeCall::abi_decode(&data).is_ok() {
        return word(0);
    }
    let same = |a: Address| format!("{a:#x}") == from;
    if let Ok(d) = depositCall::abi_decode(&data) {
        // tried as if exactly this much had been approved, and nothing else changed
        let owner: Address = from.parse().unwrap();
        let inner = keccak256((owner, U256::from(10u64)).abi_encode());
        let slot = format!("{:#x}", keccak256((to.parse::<Address>().unwrap(), inner).abi_encode()));
        let over = req["params"][2].as_object().expect("the allowance is only pretended");
        assert_eq!(over.len(), 1);
        let diff = over.iter().next().filter(|(k, _)| k.to_lowercase() == BASE.usdc).unwrap().1["stateDiff"].as_object().unwrap();
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[&slot].as_str().unwrap().parse::<U256>().unwrap(), d.assets);
        return (c.takes_deposits && same(d.onBehalf)).then(|| (d.assets * U256::from(SHARE)).abi_encode());
    }
    if let Ok(w) = withdrawCall::abi_decode(&data) {
        let ok = same(w.receiver) && same(w.onBehalf) && from == ME && w.assets <= U256::from(c.held.min(c.cash));
        return ok.then(|| w.assets.abi_encode());
    }
    let r = redeemCall::abi_decode(&data).ok()?;
    let ok = same(r.receiver) && same(r.onBehalf) && r.shares == U256::from(c.held) * U256::from(SHARE) && c.held <= c.cash;
    ok.then(|| r.shares.abi_encode())
}

fn base() -> String {
    use axum::routing::post;
    support::serve_forever(axum::Router::new().route(
        "/",
        post(|axum::Json(req): axum::Json<Value>| async move {
            let down = CHAIN.lock().unwrap().down;
            axum::Json(match if down { None } else { answer(&req) } {
                _ if down => json!({ "jsonrpc": "2.0", "id": req["id"], "error": { "code": -32000, "message": "node unavailable" } }),
                // eth_getBalance is a number, not a 32-byte word
                Some(out) if req["method"] == "eth_getBalance" => json!({ "jsonrpc": "2.0", "id": req["id"], "result": format!("{:#x}", U256::from_be_slice(&out)) }),
                Some(out) => json!({ "jsonrpc": "2.0", "id": req["id"], "result": format!("0x{}", hex::encode(out)) }),
                None => json!({ "jsonrpc": "2.0", "id": req["id"], "error": { "code": 3, "message": "execution reverted" } }),
            })
        }),
    ))
}

async fn call(method: &str, path: &str, who: Option<&str>, body: Value) -> (StatusCode, Value) {
    let mut r = Request::builder().method(method).uri(path).header("host", "localhost:3100").header("content-type", "application/json");
    if let Some(who) = who {
        r = r.header("cookie", format!("orvyn_session={}", orvyn_core::auth::create_session(who)));
    }
    let res = app().oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let s = res.status();
    let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn deposit(vault: usize, amount: &str) -> (u16, Value) {
    let (s, v) = call("POST", "/api/earn/deposit", Some(ME), json!({ "vault": VAULTS[vault].id, "amount": amount })).await;
    (s.as_u16(), v)
}

async fn withdraw(body: Value) -> (u16, Value) {
    let mut b = body;
    b["vault"] = json!(VAULTS[0].id);
    let (s, v) = call("POST", "/api/earn/withdraw", Some(ME), b).await;
    (s.as_u16(), v)
}

fn data(v: &Value, i: usize) -> Vec<u8> {
    hex::decode(v["calls"][i]["data"].as_str().unwrap().trim_start_matches("0x")).unwrap()
}

fn says(r: &(u16, Value), status: u16, text: &str) {
    assert!(r.0 == status && r.1["error"].as_str().unwrap_or("").contains(text), "{r:?} (wanted {status}, {text})");
}

#[tokio::test]
async fn earn() {
    support::test_env(&[]);
    let _ = support::shared_db().await;
    let env = |k: &str, v: &str| unsafe { std::env::set_var(k, v) };
    env("EVM_RPC_BASE", &base());
    // Morpho's API is down throughout: it's only for showing
    env("MORPHO_API_URL", "http://127.0.0.1:9");
    let me: Address = ME.parse().unwrap();

    // ---------- closed unless it's opened ----------
    let (_, v) = call("GET", "/api/earn", None, Value::Null).await;
    assert_eq!((v["vaults"].as_array().unwrap().len(), &v["vaults"][0]["open"], &v["vaults"][0]["position"], &v["total"]), (VAULTS.len(), &json!(false), &Value::Null, &Value::Null));
    let chains: Vec<_> = v["vaults"].as_array().unwrap().iter().map(|x| (x["chainKey"].as_str().unwrap().to_string(), x["chainId"].as_u64().unwrap())).collect();
    assert_eq!(chains.len(), 12);
    assert!(chains.iter().all(|(k, id)| (k == "base" && *id == 8453) || (k == "ethereum" && *id == 1)), "{chains:?}");
    let assets: Vec<_> = v["vaults"].as_array().unwrap().iter().map(|x| x["asset"].as_str().unwrap().to_string()).collect();
    assert_eq!((assets.iter().filter(|a| *a == "USDC").count(), assets.iter().filter(|a| *a == "ETH").count()), (8, 4), "eight USDC vaults and four ETH");
    assert_eq!((&v["vaults"][0]["rate30d"], &v["vaults"][0]["performanceFee"]), (&Value::Null, &json!(0.1)), "Morpho's rates are unknown, not zero");
    for p in ["deposit", "withdraw", "terms"] {
        assert_eq!(call("POST", &format!("/api/earn/{p}"), None, json!({})).await.0, StatusCode::UNAUTHORIZED);
    }
    call("POST", "/api/earn/terms", Some(ME), json!({ "version": orvyn_core::earn::TERMS_VERSION })).await;
    says(&deposit(0, "10").await, 503, "isn't open for deposits");
    env("ORVYN_EARN_DEPOSITS", VAULTS[0].id);
    says(&deposit(1, "10").await, 503, "isn't open for deposits");

    // ---------- the risks come first ----------
    sqlx::query("delete from earn_terms").execute(orvyn_core::db::db()).await.unwrap();
    says(&deposit(0, "10").await, 412, "risks");
    assert_eq!(call("POST", "/api/earn/terms", Some(ME), json!({ "version": 99 })).await.0, StatusCode::CONFLICT);
    says(&deposit(0, "10").await, 412, "risks");
    call("POST", "/api/earn/terms", Some(ME), json!({ "version": orvyn_core::earn::TERMS_VERSION })).await;

    // ---------- amounts, balances and the limit ----------
    for (amount, why) in [("0", "more than zero"), ("0.99", "smallest"), ("-1", "Enter an amount"), ("1e3", "Enter an amount"), ("", "Enter an amount"), ("1.0000001", "6 decimal"), ("5000.01", "don't have that much"), ("1000.01", "up to $1000")] {
        says(&deposit(0, amount).await, 400, why);
    }
    set(|c| c.eth = 0);
    says(&deposit(0, "10").await, 400, "ETH on Base");
    set(|c| {
        c.eth = 1;
        c.held = 600_000_000;
    });
    says(&deposit(0, "400.01").await, 400, "up to $1000");
    set(|c| c.takes_deposits = false);
    says(&deposit(0, "10").await, 409, "Nothing was sent");
    set(|c| c.takes_deposits = true);

    // ---------- a deposit: exactly that much, and the shares to the same wallet ----------
    let (s, v) = deposit(0, "400").await;
    assert_eq!((s, &v["chainId"], v["calls"].as_array().unwrap().len(), &v["performanceFee"]), (200, &json!(8453), 2, &json!(0.1)));
    assert_eq!((v["calls"][0]["to"].as_str(), v["calls"][1]["to"].as_str()), (Some(BASE.usdc), Some(VAULTS[0].address)));
    assert!(v["calls"].as_array().unwrap().iter().all(|c| c["value"] == "0"));
    let a = approveCall::abi_decode(&data(&v, 0)).unwrap();
    assert_eq!((format!("{:#x}", a.spender).as_str(), a.amount), (VAULTS[0].address, U256::from(400_000_000u64)));
    let d = depositCall::abi_decode(&data(&v, 1)).unwrap();
    assert_eq!((d.assets, d.onBehalf), (U256::from(400_000_000u64), me));

    // ---------- withdrawals don't depend on any of that ----------
    env("ORVYN_EARN_DEPOSITS", "");
    env("ORVYN_EARN_LIMIT_USD", "0");
    sqlx::query("delete from earn_terms").execute(orvyn_core::db::db()).await.unwrap();
    let (s, v) = withdraw(json!({ "amount": "100" })).await;
    let w = withdrawCall::abi_decode(&data(&v, 0)).unwrap();
    assert_eq!((s, w.assets, w.receiver, w.onBehalf), (200, U256::from(100_000_000u64), me, me));
    let (s, v) = withdraw(json!({ "all": true })).await;
    let r = redeemCall::abi_decode(&data(&v, 0)).unwrap();
    assert_eq!((s, r.shares, r.receiver, r.onBehalf), (200, U256::from(600_000_000u64) * U256::from(SHARE), me, me));
    says(&withdraw(json!({ "amount": "600.01" })).await, 400, "You have 600.00 USDC");

    // ---------- a vault that's short of cash ----------
    set(|c| c.cash = 123_456_789);
    let (_, v) = call("GET", "/api/earn", Some(ME), Value::Null).await;
    assert_eq!((&v["vaults"][0]["position"]["value"], &v["vaults"][0]["position"]["withdrawable"], &v["total"]), (&json!(600.0), &json!(123.45), &json!(600.0)));
    says(&withdraw(json!({ "all": true })).await, 409, "up to 123.45 USDC");
    assert_eq!(withdraw(json!({ "amount": "123.45" })).await.0, 200);
    set(|c| c.cash = 0);
    says(&withdraw(json!({ "all": true })).await, 409, "no cash to pay out");

    // ---------- Base is down ----------
    set(|c| c.down = true);
    env("ORVYN_EARN_DEPOSITS", VAULTS[0].id);
    env("ORVYN_EARN_LIMIT_USD", "1000");
    let (_, v) = call("GET", "/api/earn", Some(ME), Value::Null).await;
    assert_eq!((&v["vaults"][0]["position"], &v["total"], &v["wallet"]["usdc"]), (&Value::Null, &Value::Null, &Value::Null), "unknown, never zero");
    call("POST", "/api/earn/terms", Some(ME), json!({ "version": orvyn_core::earn::TERMS_VERSION })).await;
    says(&deposit(0, "10").await, 503, "Nothing was sent");
    assert_eq!(withdraw(json!({ "amount": "50" })).await.0, 200, "the wallet checks it instead");
    says(&withdraw(json!({ "all": true })).await, 503, "still in the vault");
}
