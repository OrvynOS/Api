//! Orvyn Mail hosted by the API (Render, no VPS): mail comes in on `POST /api/mail/webhook` (posted
//! by a mail provider, e.g. Cloudflare Email Routing with mail/cloudflare/worker.js) and goes
//! out through an authenticated relay (OUTBOUND_RELAY). The mail crate's code does the work; its
//! calls to the API's /api/mail/* endpoints are answered in process, through the same handlers and
//! checks as over HTTP.
//!
//! On when MAIL_WEBHOOK_SECRET is set (with ORVYN_MAIL_DOMAIN and DKIM_PRIVATE_KEY for outbound).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use orvyn_mail::api::{ApiError, Backend};
use serde_json::Value;
use tower::ServiceExt;

static HOSTED: AtomicBool = AtomicBool::new(false);

/// Whether this process hosts the mail (the webhook answers only then).
pub fn hosted() -> bool {
    HOSTED.load(Ordering::SeqCst)
}

pub fn webhook_secret() -> Option<String> {
    std::env::var("MAIL_WEBHOOK_SECRET").ok().map(|s| s.trim().to_string()).filter(|s| s.len() >= 32)
}

/// The /api/mail/* endpoints, called in process with the mail server's key.
struct InProcess {
    key: String,
}

static ROUTER: LazyLock<Router> = LazyLock::new(crate::app);

impl Backend for InProcess {
    fn call(&self, path: String, body: Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, ApiError>> + Send>> {
        let key = self.key.clone();
        Box::pin(async move {
            let fail = |status: u16, message: String| ApiError { status, message: format!("{path}: {message}") };
            let req = Request::post(format!("/api/mail{path}"))
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .map_err(|e| fail(0, e.to_string()))?;
            let res = ROUTER.clone().oneshot(req).await.map_err(|e| fail(0, e.to_string()))?;
            let status = res.status().as_u16();
            let bytes = axum::body::to_bytes(res.into_body(), 10 * 1024 * 1024).await.map_err(|e| fail(status, e.to_string()))?;
            if !(200..300).contains(&status) {
                return Err(fail(status, String::from_utf8_lossy(&bytes).chars().take(200).collect()));
            }
            serde_json::from_slice(&bytes).map_err(|e| fail(status, e.to_string()))
        })
    }
}

/// Start hosting the mail: in-process calls, and the outbound queue. Returns a stop handle, or None
/// when mail isn't configured for this process.
pub fn start() -> anyhow::Result<Option<Arc<AtomicBool>>> {
    if webhook_secret().is_none() {
        return Ok(None);
    }
    let Some(key) = orvyn_core::env::env().orvyn_mail_api_key.clone() else {
        anyhow::bail!("MAIL_WEBHOOK_SECRET is set but ORVYN_MAIL_API_KEY isn't");
    };
    let _ = rustls::crypto::ring::default_provider().install_default();
    orvyn_mail::config::set(orvyn_mail::config::Config::from_env()?);
    orvyn_mail::api::set_backend(Box::new(InProcess { key }));
    let c = orvyn_mail::config::config();
    if c.dkim_private_key.is_none() {
        eprintln!("[mail] no DKIM key (DKIM_PRIVATE_KEY): outbound mail is unsigned and will mostly land in spam.");
    }
    if std::env::var("OUTBOUND_RELAY").map_or(true, |v| v.trim().is_empty()) {
        eprintln!("[mail] no OUTBOUND_RELAY: delivering straight to each domain's MX on port 25 (often blocked on cloud hosts).");
    }
    HOSTED.store(true, Ordering::SeqCst);
    let stopping = Arc::new(AtomicBool::new(false));
    orvyn_mail::outbound::start_outbound(stopping.clone());
    eprintln!("[mail] hosted here for {}: inbound on /api/mail/webhook, outbound {}", c.domain, if std::env::var("OUTBOUND_RELAY").is_ok() { "through the relay" } else { "direct" });
    Ok(Some(stopping))
}

/// Stop claiming outbound mail and let deliveries in flight finish.
pub async fn stop(stopping: Arc<AtomicBool>) {
    stopping.store(true, Ordering::SeqCst);
    orvyn_mail::outbound::drain(Duration::from_secs(30)).await;
}
