//! Orvyn's API server on orvyn-core: the app's /api routes, the developer API (/v1, /id, /mcp),
//! Orvyn OAuth and the webhooks. Routes keep the TypeScript API's paths, bodies and responses.

pub mod aster_relay;
pub mod check;
pub mod http;
pub mod mail_host;
pub mod routes;

use axum::extract::Request;
use axum::http::Uri;
use axum::response::IntoResponse;
use axum::Router;
use serde_json::json;

use http::{classify_host, docs_url, HostKind};

/// Every route, before host routing.
pub fn router() -> Router {
    routes::all().fallback(|| async { http::json_status(&json!({ "error": "Not found" }), 404) })
}

/// Host routing (proxy.ts): api.orvyn.cash serves the developer API at clean paths (/v1, /id,
/// /oauth, /health, /) and /api; other hosts (Render's private network, local development) serve
/// every path as is. Returns the path to route, or None for a 404 on the API host.
pub fn rewrite_path(host: &str, path: &str) -> Option<String> {
    // Orvyn's attestation key and OAuth discovery, on every host.
    if path == "/.well-known/orvyn-attestation.json" {
        return Some("/api/id/attestation-key".into());
    }
    if path == "/.well-known/openid-configuration" || path == "/.well-known/oauth-authorization-server" {
        return Some("/api/oauth/discovery".into());
    }
    if path.starts_with("/oauth/") {
        return Some(format!("/api{path}"));
    }
    if classify_host(host) != HostKind::Api {
        return Some(path.into());
    }
    if path == "/" {
        return Some("/api/index".into());
    }
    if path == "/health" {
        return Some("/api/health".into());
    }
    if path.starts_with("/v1/") || path.starts_with("/id/") || path.starts_with("/x402/") || path.starts_with("/erc8183/") {
        return Some(format!("/api{path}"));
    }
    // NFT metadata and artwork (token URIs point here)
    if path == "/mcp" || path.starts_with("/api/") || path.starts_with("/nft/") {
        return Some(path.into());
    }
    None
}

/// The whole app: host routing in front of the router.
pub fn app() -> Router {
    orvyn_stack::install();
    let inner = router();
    Router::new().fallback_service(tower::service_fn(move |mut req: Request| {
        let inner = inner.clone();
        async move {
            let host = req.headers().get("host").and_then(|h| h.to_str().ok()).unwrap_or("").to_string();
            let path = req.uri().path().to_string();
            match rewrite_path(&host, &path) {
                Some(p) if p == path => {}
                Some(p) => {
                    let pq = match req.uri().query() {
                        Some(q) => format!("{p}?{q}"),
                        None => p,
                    };
                    if let Ok(uri) = pq.parse::<Uri>() {
                        *req.uri_mut() = uri;
                    }
                }
                None => return Ok::<_, std::convert::Infallible>(http::json_status(&json!({ "error": "Not found", "docs": format!("{}/developers/swap-api", docs_url()) }), 404).into_response()),
            }
            use tower::ServiceExt;
            inner.oneshot(req).await
        }
    }))
}
