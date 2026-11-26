//! Orvyn Mail settings, all from the API's environment. Mail holds no database: agents, mailboxes
//! and the outbound queue are the API's (/api/mail/*, answered in process).

use std::sync::OnceLock;

use anyhow::{bail, Context, Result};

pub struct Config {
    /// The domain agents' addresses are on: <handle>@MAIL_DOMAIN.
    pub domain: String,
    /// The name this host gives when it says EHLO to the relay or a receiving server.
    pub hostname: String,
    /// DKIM: the private key whose public half is at <selector>._domainkey.<domain>.
    pub dkim_selector: String,
    pub dkim_private_key: Option<String>,
    pub max_message_bytes: usize,
    /// Where postmaster@, abuse@, dmarc@ … are forwarded (an operator's mailbox).
    pub admin_forward: Option<String>,
    pub outbound_concurrency: usize,
    pub poll_ms: u64,
}

/// Mirrors the API's limit on stored body text.
pub const TEXT_LIMIT: usize = 100_000;
pub const SYSTEM_LOCAL_PARTS: &[&str] = &["postmaster", "abuse", "dmarc", "hostmaster", "webmaster", "security"];

fn var(k: &str) -> Option<String> {
    std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// A file's contents (KEY_PATH), or the value itself (KEY, with literal "\n" turned into newlines,
/// as PEM keys pasted into a one-line variable usually carry them).
fn file_or_value(value_key: &str, path_key: &str) -> Result<Option<String>> {
    if let Some(path) = var(path_key) {
        return Ok(Some(std::fs::read_to_string(&path).with_context(|| format!("reading {path_key} ({path})"))?));
    }
    Ok(var(value_key).map(|v| v.replace("\\n", "\n").trim().to_string()))
}

fn int<T: std::str::FromStr + PartialOrd + Default>(k: &str, fallback: T) -> Result<T> {
    match var(k) {
        None => Ok(fallback),
        Some(v) => match v.parse::<T>() {
            Ok(n) if n > T::default() => Ok(n),
            _ => bail!("{k} must be a positive integer"),
        },
    }
}

impl Config {
    pub fn from_env() -> Result<Config> {
        Ok(Config {
            // MAIL_DOMAIN, or the API's ORVYN_MAIL_DOMAIN.
            domain: var("MAIL_DOMAIN").or_else(|| var("ORVYN_MAIL_DOMAIN")).unwrap_or_else(|| "orvyn.cash".into()).to_lowercase(),
            hostname: var("MAIL_HOSTNAME").unwrap_or_else(|| "mail.orvyn.cash".into()),
            dkim_selector: var("DKIM_SELECTOR").unwrap_or_else(|| "orvyn1".into()),
            dkim_private_key: file_or_value("DKIM_PRIVATE_KEY", "DKIM_PRIVATE_KEY_PATH")?,
            max_message_bytes: int("MAX_MESSAGE_BYTES", 10 * 1024 * 1024usize)?,
            admin_forward: var("MAIL_ADMIN_FORWARD").map(|v| v.to_lowercase()),
            outbound_concurrency: int("OUTBOUND_CONCURRENCY", 4usize)?,
            poll_ms: int("OUTBOUND_POLL_MS", 5000u64)?,
        })
    }
}

static CONFIG: OnceLock<Config> = OnceLock::new();

pub fn set(c: Config) {
    let _ = CONFIG.set(c);
}

pub fn config() -> &'static Config {
    CONFIG.get().expect("config not loaded")
}

/// The local part of an address, without a +tag.
pub fn local_part(address: &str) -> &str {
    let local = address.rsplit_once('@').map_or(address, |(l, _)| l);
    local.split('+').next().unwrap_or(local)
}

pub fn domain_of(address: &str) -> String {
    address.rsplit_once('@').map_or("", |(_, d)| d).to_lowercase()
}
