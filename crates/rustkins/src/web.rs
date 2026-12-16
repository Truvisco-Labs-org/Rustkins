//! Embedded web frontend and reverse proxy for the API.
//!
//! The frontend is served on its own port and proxies `/api/*` and `/healthz`
//! to the Rustkins API, so a browser only needs one origin.

use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use serde_json::json;

use crate::reject_cross_origin;

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const STYLES_CSS: &str = include_str!("../web/styles.css");
const FAVICON_SVG: &str = include_str!("../web/favicon.svg");

const MAX_PROXY_BODY_BYTES: usize = 2 * 1024 * 1024;
const API_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct WebState {
    api_base: String,
    client: reqwest::Client,
}

/// Build the router for the web frontend.
///
/// `/` and `/assets/*` serve the embedded single-page app. `/api/*` and
/// `/healthz` are proxied to `api_base_url`, so the browser talks to one origin.
pub fn web_app(api_base_url: impl Into<String>) -> Router {
    let client = reqwest::Client::builder()
        .timeout(API_TIMEOUT)
        .build()
        .unwrap_or_default();
    let state = WebState {
        api_base: api_base_url.into().trim_end_matches('/').to_owned(),
        client,
    };

    Router::new()
        .route("/", get(index))
        .route("/assets/app.js", get(script))
        .route("/assets/styles.css", get(styles))
        .route("/favicon.svg", get(favicon))
        .route("/healthz", get(proxy_api))
        .route("/api/{*path}", any(proxy_api))
        .with_state(state)
        .layer(middleware::from_fn(reject_cross_origin))
}

async fn index() -> Response {
    asset(INDEX_HTML, "text/html; charset=utf-8")
}

async fn script() -> Response {
    asset(APP_JS, "text/javascript; charset=utf-8")
}

async fn styles() -> Response {
    asset(STYLES_CSS, "text/css; charset=utf-8")
}

async fn favicon() -> Response {
    asset(FAVICON_SVG, "image/svg+xml")
}

fn asset(content: &'static str, content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        content,
    )
        .into_response()
}

fn is_forwardable_header(name: &str) -> bool {
    !matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
            | "origin"
            | "sec-fetch-site"
    )
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

async fn proxy_api(State(state): State<WebState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let url = format!("{}{}", state.api_base, path_and_query);

    let body = match to_bytes(body, MAX_PROXY_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("request body is too large or could not be read: {error}"),
            );
        }
    };

    let mut outgoing = state.client.request(parts.method, url);
    for (name, value) in &parts.headers {
        if !is_forwardable_header(name.as_str()) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()),
            reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            outgoing = outgoing.header(name, value);
        }
    }

    let response = match outgoing.body(body).send().await {
        Ok(response) => response,
        Err(error) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Rustkins API is not reachable: {error}"),
            );
        }
    };

    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = HeaderMap::new();
    for (name, value) in response.headers() {
        if !is_forwardable_header(name.as_str()) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            headers.append(name, value);
        }
    }
    let body = match response.bytes().await {
        Ok(bytes) => Body::from(bytes),
        Err(error) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Rustkins API response failed: {error}"),
            );
        }
    };

    let mut result = Response::new(body);
    *result.status_mut() = status;
    *result.headers_mut() = headers;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hop_by_hop_and_host_headers_are_not_forwarded() {
        for name in [
            "connection",
            "transfer-encoding",
            "upgrade",
            "host",
            "content-length",
            "origin",
            "sec-fetch-site",
        ] {
            assert!(!is_forwardable_header(name), "{name} must not be forwarded");
        }
        for name in ["content-type", "accept", "location"] {
            assert!(is_forwardable_header(name), "{name} should be forwarded");
        }
    }
}
