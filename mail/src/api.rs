//! The Orvyn API's mail endpoints (/api/mail/*, served by orvyn-api).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Where the /api/mail/* calls go: the Orvyn API answers them in process (crates/api mail_host.rs),
/// through the same handlers and checks as over HTTP. Gets the path after /api/mail (e.g. "/inbound")
/// and the JSON body.
pub trait Backend: Send + Sync {
    fn call(&self, path: String, body: Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, ApiError>> + Send>>;
}

static BACKEND: std::sync::OnceLock<Box<dyn Backend>> = std::sync::OnceLock::new();

/// Set once, before mail starts.
pub fn set_backend(b: Box<dyn Backend>) {
    let _ = BACKEND.set(b);
}

async fn call<T: for<'de> Deserialize<'de>>(path: &str, body: &impl Serialize) -> Result<T, ApiError> {
    if let Some(b) = BACKEND.get() {
        let body = serde_json::to_value(body).map_err(|e| ApiError { status: 0, message: format!("{path}: {e}") })?;
        let v = b.call(path.to_string(), body).await?;
        return serde_json::from_value(v).map_err(|e| ApiError { status: 0, message: format!("{path}: {e}") });
    }
    Err(ApiError { status: 503, message: format!("{path}: mail isn't set up (no backend)") })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Auth {
    pub spf: String,
    pub dkim: String,
    pub dmarc: String,
    pub dmarc_policy: Option<String>,
}

#[derive(Serialize)]
pub struct From {
    pub address: String,
    pub name: String,
}

#[derive(Serialize)]
pub struct Attachment {
    pub filename: String,
    #[serde(rename = "contentType")]
    pub content_type: String,
    pub size: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InboundPayload {
    pub recipients: Vec<String>,
    pub mail_from: String,
    pub remote_ip: Option<String>,
    pub auth: Auth,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub from: Option<From>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub auto_submitted: Option<String>,
    pub precedence: Option<String>,
    pub list_id: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Sender {
    pub name: String,
    pub address: String,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct OutboundJob {
    pub id: i64,
    pub envelope_from: String,
    pub from: Sender,
    pub to: Vec<String>,
    #[serde(default)]
    pub cc: Vec<String>,
    pub pending: Vec<String>,
    pub subject: String,
    pub text: String,
    pub message_id: String,
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
    pub auto_submitted: bool,
    pub date: String,
}

/// Per recipient: "sent", "temp" (retried later by the API's backoff) or "perm" (failed for good).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct RecipientResult {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub type Results = BTreeMap<String, RecipientResult>;

#[derive(Deserialize, Clone, Debug)]
pub struct Rcpt {
    pub result: String,
}

pub async fn rcpt(address: &str) -> Result<Rcpt, ApiError> {
    call("/rcpt", &json!({ "address": address })).await
}

pub async fn inbound(message: &InboundPayload) -> Result<Value, ApiError> {
    call("/inbound", message).await
}

pub async fn claim(limit: usize) -> Result<Vec<OutboundJob>, ApiError> {
    #[derive(Deserialize)]
    struct Claimed {
        messages: Vec<OutboundJob>,
    }
    Ok(call::<Claimed>("/outbound/claim", &json!({ "limit": limit })).await?.messages)
}

pub async fn report(id: i64, results: &Results) -> Result<Value, ApiError> {
    call(&format!("/outbound/{id}"), &json!({ "results": results })).await
}
