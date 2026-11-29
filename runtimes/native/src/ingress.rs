//! Public HTTP ingress: `GET /health` and `POST /webhook`.
//!
//! The Worker contract is preserved exactly:
//!
//! * `GET /health` → 200 `{"status":"ok","service":"mergespan"}`; every other
//!   method/path is 404 (including `/health/` and `POST /health`).
//! * `POST /webhook` requires `X-Hub-Signature-256`, `X-GitHub-Event` and
//!   `X-GitHub-Delivery`, verifies the HMAC over the exact raw body, caps the
//!   body at 1 MiB, and only acknowledges with 202 after the delivery and its
//!   queued signal are committed to SQLite.
//! * Unsupported but correctly signed events return 202 and change nothing.
//! * `ping` returns 200 `pong`.
//! * A valid signature with no routable signal returns 202 without persisting.
//!
//! There is no public route that exposes repository state or triggers work.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use mergespan_engine::coordinator::Signal;
use mergespan_engine::durable::AcceptOutcome;
use mergespan_engine::hint::HintEnvelope;
use mergespan_engine::orchestration::Identity;
use mergespan_github::error::WebhookError;
use mergespan_github::webhook::{
    HEADER_DELIVERY, HEADER_EVENT, HEADER_SIGNATURE_256, WebhookEvent, verify_and_parse_webhook,
};

use crate::service::{SHUTTING_DOWN, ServiceError};

/// Maximum accepted webhook body, matching the Worker.
pub const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;

/// Durable acceptance boundary. The HTTP layer never touches SQLite directly;
/// it forwards one verified hint and waits for the commit result before it
/// acknowledges the delivery.
pub trait DeliverySink: Send + Sync {
    /// Commit the hint. `Accepted`/`Duplicate`/`Ignored` mean the delivery is
    /// durable (or deliberately ignored); `IdentityMismatch` is a 403.
    fn accept(
        &self,
        identity: Identity,
        hint: HintEnvelope,
    ) -> Pin<Box<dyn Future<Output = Result<AcceptOutcome, ServiceError>> + Send + '_>>;
}

/// Shared state for every request.
#[derive(Clone)]
pub struct AppState {
    /// HMAC secret, loaded once at startup. Never logged.
    webhook_secret: Arc<String>,
    /// The single repository runtime.
    runtime: Arc<dyn DeliverySink>,
}

impl AppState {
    /// Build the HTTP state.
    pub fn new(webhook_secret: String, runtime: Arc<dyn DeliverySink>) -> Self {
        Self {
            webhook_secret: Arc::new(webhook_secret),
            runtime,
        }
    }
}

/// Route classifier shared with the tests and the axum fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicRoute {
    Health,
    Webhook,
    NotFound,
}

/// Classify a public request. Case-sensitive, exact-match, like Workers.
pub fn classify_public(method: &str, path: &str) -> PublicRoute {
    match (method, path) {
        ("GET", "/health") => PublicRoute::Health,
        ("POST", "/webhook") => PublicRoute::Webhook,
        _ => PublicRoute::NotFound,
    }
}

/// Only the two Worker routes exist. Everything else — including `HEAD`, a
/// lowercase verb, `/health/` or `POST /health` — is a JSON 404, exactly like
/// the Worker's `classify_public`.
pub async fn fallback(method: Method, uri: Uri) -> Response {
    match classify_public(method.as_str(), uri.path()) {
        PublicRoute::Health => health().await,
        PublicRoute::Webhook | PublicRoute::NotFound => {
            json_error(StatusCode::NOT_FOUND, "not_found")
        }
    }
}

/// `GET /health` liveness. Deliberately not a readiness probe.
pub async fn health() -> Response {
    json_response(
        StatusCode::OK,
        &serde_json::json!({"status": "ok", "service": "mergespan"}),
    )
}

/// `POST /webhook`.
///
/// Ordering matches the Worker exactly: headers are inspected before any body
/// byte is read, so a missing signature is `401` even when the body is huge.
/// The body is then streamed into a bounded buffer, preserving the exact raw
/// bytes for the HMAC. A declared `Content-Length` above the cap is rejected
/// before reading; a chunked body is rejected as soon as the limit is crossed.
pub async fn webhook(State(state): State<AppState>, request: axum::extract::Request) -> Response {
    use http_body_util::BodyExt;

    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    let Some(signature) = header(&headers, HEADER_SIGNATURE_256) else {
        return text_response(StatusCode::UNAUTHORIZED, "missing signature");
    };
    let Some(event) = header(&headers, HEADER_EVENT) else {
        return text_response(StatusCode::BAD_REQUEST, "missing event");
    };
    let Some(delivery_id) = header(&headers, HEADER_DELIVERY) else {
        return text_response(StatusCode::BAD_REQUEST, "missing delivery id");
    };

    let declared = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok());
    if declared.is_some_and(|value| value > MAX_WEBHOOK_BODY_BYTES) {
        return text_response(StatusCode::PAYLOAD_TOO_LARGE, "payload too large");
    }

    let mut body = body;
    let mut raw = Vec::with_capacity(declared.unwrap_or(0).min(MAX_WEBHOOK_BODY_BYTES));
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Some(data) = frame.data_ref() {
                    if raw.len().saturating_add(data.len()) > MAX_WEBHOOK_BODY_BYTES {
                        return text_response(StatusCode::PAYLOAD_TOO_LARGE, "payload too large");
                    }
                    raw.extend_from_slice(data);
                }
            }
            Err(_) => return text_response(StatusCode::BAD_REQUEST, "invalid request"),
        }
    }

    let webhook = match verify_and_parse_webhook(
        state.webhook_secret.as_bytes(),
        &event,
        &delivery_id,
        &signature,
        &raw,
    ) {
        Ok(webhook) => webhook,
        Err(
            WebhookError::EmptySecret
            | WebhookError::MissingSignature
            | WebhookError::MalformedSignature
            | WebhookError::InvalidSignature,
        ) => return text_response(StatusCode::UNAUTHORIZED, "invalid signature"),
        Err(WebhookError::UnsupportedEvent(_)) => {
            return StatusCode::ACCEPTED.into_response();
        }
        Err(_) => return text_response(StatusCode::BAD_REQUEST, "invalid webhook"),
    };

    if webhook.event == WebhookEvent::Ping {
        return text_response(StatusCode::OK, "pong");
    }

    let Some(hint) = HintEnvelope::from_webhook(webhook) else {
        return text_response(StatusCode::BAD_REQUEST, "invalid webhook");
    };
    // Signature verification and payload validation always run first. A
    // delivery with no routable signal is acknowledged without storage.
    if Signal::from_hint(&hint).is_none() {
        return StatusCode::ACCEPTED.into_response();
    }

    let identity = match Identity::from_hint(&hint) {
        Ok(identity) => identity,
        Err(_) => return text_response(StatusCode::BAD_REQUEST, "invalid webhook"),
    };

    // Everything below must complete before the 202 is sent.
    let runtime = state.runtime.clone();
    let outcome = runtime.accept(identity, hint).await;
    match outcome {
        Ok(AcceptOutcome::Accepted | AcceptOutcome::Duplicate | AcceptOutcome::Ignored) => {
            // Same as the Worker: no body, and only after the durable commit.
            StatusCode::ACCEPTED.into_response()
        }
        Ok(AcceptOutcome::IdentityMismatch) => {
            text_response(StatusCode::FORBIDDEN, "identity mismatch")
        }
        Err(error) if error.message() == SHUTTING_DOWN => {
            text_response(StatusCode::SERVICE_UNAVAILABLE, SHUTTING_DOWN)
        }
        Err(_) => text_response(StatusCode::BAD_GATEWAY, "queue notification failed"),
    }
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn json_response(status: StatusCode, value: &serde_json::Value) -> Response {
    let mut response = axum::Json(value).into_response();
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert("cache-control", "no-store".parse().unwrap());
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    response
}

fn json_error(status: StatusCode, error: &'static str) -> Response {
    json_response(status, &serde_json::json!({ "error": error }))
}

/// Plain-text error body, matching `worker::Response::error`.
fn text_response(status: StatusCode, body: &'static str) -> Response {
    let mut response = body.into_response();
    *response.status_mut() = status;
    response
}

/// Router construction.
///
/// axum rewrites `HEAD` to `GET` inside its route service, so a plain `get`
/// route would answer `HEAD /health` with 200. The Worker answers 404 to every
/// verb except `GET /health` and `POST /webhook`. [`classify_public`] is the
/// single source of truth; a gate in front of routing rejects anything else
/// before axum can rewrite it.
pub fn router(state: AppState) -> axum::Router {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/health", get(health))
        .route("/webhook", post(webhook))
        .fallback(fallback)
        .layer(axum::middleware::from_fn(worker_method_gate))
        .with_state(state)
}

async fn worker_method_gate(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    if classify_public(method.as_str(), uri.path()) == PublicRoute::NotFound {
        return fallback(method, uri).await;
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_matches_the_worker_exactly() {
        assert_eq!(classify_public("GET", "/health"), PublicRoute::Health);
        assert_eq!(classify_public("GET", "/"), PublicRoute::NotFound);
        assert_eq!(classify_public("GET", "/health/"), PublicRoute::NotFound);
        assert_eq!(
            classify_public("GET", "/internal/health"),
            PublicRoute::NotFound
        );
        assert_eq!(classify_public("GET", "/webhook"), PublicRoute::NotFound);
        assert_eq!(classify_public("POST", "/webhook"), PublicRoute::Webhook);
        assert_eq!(classify_public("PUT", "/webhook"), PublicRoute::NotFound);
        assert_eq!(classify_public("POST", "/webhook/"), PublicRoute::NotFound);
        assert_eq!(classify_public("get", "/health"), PublicRoute::NotFound);
        assert_eq!(classify_public("POST", "/health"), PublicRoute::NotFound);
        assert_eq!(classify_public("HEAD", "/health"), PublicRoute::NotFound);
    }

    #[test]
    fn webhook_limit_is_one_mib() {
        assert_eq!(MAX_WEBHOOK_BODY_BYTES, 1024 * 1024);
    }
}
