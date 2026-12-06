// SPDX-License-Identifier: AGPL-3.0-only
//! Public HTTP ingress: `/health`, `/webhook` and the authenticated dashboard.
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
//! The dashboard adds only page, asset, `/auth/*` and `/api/v1/*` routes. Only
//! the authenticated API reaches repository state; the webhook path never
//! reaches the dashboard. When dashboard configuration is absent, pages and
//! embedded assets still load but `/auth/*` and `/api/v1/*` answer 503 so login
//! is disabled safely.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use mergespan_engine::coordinator::Signal;
use mergespan_engine::dashboard::{
    Dashboard, DashboardBackend, GitHubGateway, PublicRoute as EngineRoute,
    Request as DashboardRequest, Response as DashboardResponse, StaticAssets,
    classify_public as classify_dashboard,
};
use mergespan_engine::durable::AcceptOutcome;
use mergespan_engine::hint::HintEnvelope;
use mergespan_engine::orchestration::Identity;
use mergespan_github::error::WebhookError;
use mergespan_github::webhook::{
    HEADER_DELIVERY, HEADER_EVENT, HEADER_SIGNATURE_256, WebhookEvent, verify_and_parse_webhook,
};

use crate::assets::EmbeddedAssets;
use crate::entropy::OsEntropy;
use crate::service::{SHUTTING_DOWN, ServiceError};

/// Maximum accepted webhook body, matching the Worker.
pub const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;

type DashboardHandler = dyn Fn(DashboardRequest, u64) -> Pin<Box<dyn Future<Output = DashboardResponse> + Send>>
    + Send
    + Sync;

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
    /// `None` means dashboard login is disabled; static pages remain available.
    dashboard: Option<Arc<DashboardHandler>>,
}

impl AppState {
    /// Build the webhook-only HTTP state. Dashboard routes are disabled until
    /// [`Self::with_dashboard`] is called.
    pub fn new(webhook_secret: String, runtime: Arc<dyn DeliverySink>) -> Self {
        Self {
            webhook_secret: Arc::new(webhook_secret),
            runtime,
            dashboard: None,
        }
    }

    /// Attach a configured dashboard. Existing webhook and health routes are
    /// unaffected either way.
    pub fn with_dashboard<B, G, A>(mut self, dashboard: Option<Arc<Dashboard<B, G, A>>>) -> Self
    where
        B: DashboardBackend + 'static,
        G: GitHubGateway + 'static,
        A: StaticAssets + 'static,
    {
        if let Some(dashboard) = dashboard {
            self.dashboard = Some(Arc::new(move |request, now_ms| {
                let dashboard = dashboard.clone();
                Box::pin(async move { dashboard.handle(request, now_ms, &OsEntropy).await })
            }));
        }
        self
    }
}

/// Route classifier shared with the tests and the axum fallback.
///
/// Dashboard page, asset, auth and API routes are public in the sense that
/// they are reachable; the API authenticates before doing anything else. The
/// existing `/health` and `/webhook` cases keep their exact method match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicRoute {
    Health,
    Webhook,
    Page,
    Asset,
    Auth,
    Api,
    NotFound,
}

/// Classify a public request. Case-sensitive, exact-match, like Workers.
pub fn classify_public(method: &str, path: &str) -> PublicRoute {
    match classify_dashboard(method, path) {
        EngineRoute::Health => PublicRoute::Health,
        EngineRoute::Webhook => PublicRoute::Webhook,
        EngineRoute::Page => PublicRoute::Page,
        EngineRoute::Asset => PublicRoute::Asset,
        EngineRoute::Auth => PublicRoute::Auth,
        EngineRoute::Api => PublicRoute::Api,
        EngineRoute::NotFound => PublicRoute::NotFound,
    }
}

/// The legacy 404 responder for methods or paths outside the public surface.
pub async fn fallback(method: Method, uri: Uri) -> Response {
    match classify_public(method.as_str(), uri.path()) {
        PublicRoute::Health => health().await,
        PublicRoute::Webhook | PublicRoute::NotFound => {
            json_error(StatusCode::NOT_FOUND, "not_found")
        }
        PublicRoute::Page | PublicRoute::Asset | PublicRoute::Auth | PublicRoute::Api => {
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

    let hints: Vec<HintEnvelope> = HintEnvelope::from_webhook_all(webhook)
        .into_iter()
        .map(|hint| hint.with_verified_label(&raw))
        .collect();
    // Signature verification and payload validation always run first. A
    // delivery with no routable signal is acknowledged without storage.
    if hints.is_empty() || hints.iter().all(|hint| Signal::from_hint(hint).is_none()) {
        return StatusCode::ACCEPTED.into_response();
    }

    // Everything below must complete before the 202 is sent. An installation
    // removal may name several repositories; each gets its own verified
    // identity and durable receipt before the fan-out acknowledges.
    let runtime = state.runtime.clone();
    for hint in hints {
        if Signal::from_hint(&hint).is_none() {
            continue;
        }
        let Ok(identity) = Identity::from_hint(&hint) else {
            return text_response(StatusCode::BAD_REQUEST, "invalid webhook");
        };
        let outcome = runtime.accept(identity, hint).await;
        match outcome {
            Ok(AcceptOutcome::Accepted | AcceptOutcome::Duplicate | AcceptOutcome::Ignored) => {}
            Ok(AcceptOutcome::IdentityMismatch) => {
                return text_response(StatusCode::FORBIDDEN, "identity mismatch");
            }
            Ok(AcceptOutcome::Busy) => {
                return text_response(StatusCode::SERVICE_UNAVAILABLE, "queue busy");
            }
            Ok(AcceptOutcome::SlugUnverified) => {
                return text_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "repository slug could not be verified; redeliver the webhook",
                );
            }
            Err(error) if error.message() == SHUTTING_DOWN => {
                return text_response(StatusCode::SERVICE_UNAVAILABLE, SHUTTING_DOWN);
            }
            Err(_) => return text_response(StatusCode::BAD_GATEWAY, "queue notification failed"),
        }
    }
    StatusCode::ACCEPTED.into_response()
}

/// Dashboard fallback. Every path that is not `/health` or `/webhook` lands
/// here. With a dashboard configured the runtime-neutral service owns routing,
/// authentication and policy; without one, pages/assets still load and
/// auth/API answer 503.
pub async fn dashboard_fallback(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    match classify_public(&method, &path) {
        PublicRoute::Health => return health().await,
        PublicRoute::Webhook | PublicRoute::NotFound => {
            return json_error(StatusCode::NOT_FOUND, "not_found");
        }
        PublicRoute::Page | PublicRoute::Asset | PublicRoute::Auth | PublicRoute::Api => {}
    }

    if let Some(dashboard) = &state.dashboard {
        return dashboard_request(dashboard.as_ref(), request).await;
    }

    let response = match classify_public(&method, &path) {
        PublicRoute::Page => static_page(&path),
        PublicRoute::Asset => static_asset(&path),
        PublicRoute::Auth | PublicRoute::Api => disabled_response(),
        _ => mergespan_engine::dashboard::Response::json(
            404,
            serde_json::json!({"error": {
                "code": "not_found",
                "message": "the requested resource does not exist"
            }}),
        ),
    };
    response.into_axum()
}

async fn dashboard_request(
    dashboard: &DashboardHandler,
    request: axum::extract::Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let body =
        match axum::body::to_bytes(body, mergespan_engine::dashboard::MAX_DASHBOARD_BODY_BYTES)
            .await
        {
            Ok(body) => body.to_vec(),
            Err(_) => {
                return mergespan_engine::dashboard::Response::json(
                    413,
                    serde_json::json!({"error": {
                        "code": "payload_too_large",
                        "message": "the request body is too large"
                    }}),
                )
                .into_axum();
            }
        };
    let mut engine_request =
        mergespan_engine::dashboard::Request::new(parts.method.as_str(), parts.uri.path());
    engine_request.query = parts.uri.query().map(str::to_owned);
    engine_request.body = body;
    for (name, value) in &parts.headers {
        match value.to_str() {
            Ok(value) => engine_request
                .headers
                .push((name.as_str().to_ascii_lowercase(), value.to_owned())),
            Err(_) => {
                return mergespan_engine::dashboard::Response::json(
                    400,
                    serde_json::json!({"error": {
                        "code": "invalid_request",
                        "message": "a request header is invalid"
                    }}),
                )
                .into_axum();
            }
        }
    }
    let now_ms = mergespan_engine::platform::now_ms().unwrap_or(0);
    let response = dashboard(engine_request, now_ms).await;
    response.into_axum()
}

fn static_page(path: &str) -> mergespan_engine::dashboard::Response {
    let asset = mergespan_engine::dashboard::StaticAssets::get(&EmbeddedAssets, path)
        .or_else(|| mergespan_engine::dashboard::StaticAssets::index(&EmbeddedAssets))
        .unwrap_or(mergespan_engine::dashboard::Asset {
            body: mergespan_engine::dashboard::assets::PLACEHOLDER_INDEX,
            content_type: mergespan_engine::dashboard::assets::HTML_CONTENT_TYPE,
        });
    let mut response =
        mergespan_engine::dashboard::Response::new(200, Some(asset.content_type), asset.body);
    response.set_header("cache-control", "no-cache");
    response
}

fn static_asset(path: &str) -> mergespan_engine::dashboard::Response {
    match mergespan_engine::dashboard::StaticAssets::get(&EmbeddedAssets, path) {
        Some(asset) => {
            let mut response = mergespan_engine::dashboard::Response::new(
                200,
                Some(asset.content_type),
                asset.body,
            );
            response.set_header("cache-control", "no-cache");
            response
        }
        None => mergespan_engine::dashboard::Response::json(
            404,
            serde_json::json!({"error": {
                "code": "not_found",
                "message": "the requested resource does not exist"
            }}),
        ),
    }
}

fn disabled_response() -> mergespan_engine::dashboard::Response {
    mergespan_engine::dashboard::Response::json(
        503,
        serde_json::json!({"error": {
            "code": "dashboard_unavailable",
            "message": "dashboard login is not configured"
        }}),
    )
}

trait IntoAxum {
    fn into_axum(self) -> Response;
}

impl IntoAxum for mergespan_engine::dashboard::Response {
    fn into_axum(self) -> Response {
        let mut builder = Response::builder()
            .status(StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
        for (name, value) in &self.headers {
            if let (Ok(name), Ok(value)) = (
                axum::http::header::HeaderName::from_bytes(name.as_bytes()),
                axum::http::header::HeaderValue::from_str(value),
            ) {
                builder = builder.header(name, value);
            }
        }
        builder
            .body(axum::body::Body::from(self.body))
            .unwrap_or_else(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))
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
/// before axum can rewrite it. Dashboard routes are allowed through to the
/// fallback, which delegates to the engine service.
pub fn router(state: AppState) -> axum::Router {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/health", get(health))
        .route("/webhook", post(webhook))
        .fallback(dashboard_fallback)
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
    fn dashboard_public_routes_are_classified_without_authentication() {
        assert_eq!(classify_public("GET", "/"), PublicRoute::Page);
        assert_eq!(classify_public("GET", "/acme/demo"), PublicRoute::Page);
        assert_eq!(
            classify_public("GET", "/acme/demo/events"),
            PublicRoute::Page
        );
        assert_eq!(
            classify_public("GET", "/acme/demo/diagnostics"),
            PublicRoute::Page
        );
        assert_eq!(classify_public("GET", "/app.css"), PublicRoute::Asset);
        assert_eq!(classify_public("GET", "/assets/app.js"), PublicRoute::Asset);
        assert_eq!(classify_public("GET", "/acme/client.js"), PublicRoute::Page);
        assert_eq!(classify_public("GET", "/auth/login"), PublicRoute::Auth);
        assert_eq!(classify_public("GET", "/auth/callback"), PublicRoute::Auth);
        assert_eq!(classify_public("POST", "/auth/logout"), PublicRoute::Auth);
        assert_eq!(classify_public("GET", "/api/v1/me"), PublicRoute::Api);
        assert_eq!(
            classify_public("GET", "/api/v1/repos/o/r/state"),
            PublicRoute::Api
        );
        assert_eq!(
            classify_public("POST", "/api/v1/repos/o/r/reconcile"),
            PublicRoute::Api
        );
    }

    #[test]
    fn unknown_paths_remain_404() {
        for (method, path) in [
            ("GET", "/auth/other"),
            ("GET", "/api/other"),
            ("POST", "/acme/demo"),
            ("GET", "/acme/demo/other"),
            ("GET", "/health/"),
        ] {
            assert_eq!(
                classify_public(method, path),
                PublicRoute::NotFound,
                "{method} {path}"
            );
        }
    }

    #[test]
    fn webhook_limit_is_one_mib() {
        assert_eq!(MAX_WEBHOOK_BODY_BYTES, 1024 * 1024);
    }
}
