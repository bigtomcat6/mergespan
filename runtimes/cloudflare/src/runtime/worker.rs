//! Worker entrypoint and public routing.
//!
//! The public Worker surface is intentionally tiny: `GET /health` and
//! `POST /webhook`. No public route reaches a Durable Object, and the DO
//! namespace is only used through its private binding by the future pipeline.
//! Every request body that is read is bounded.

use crate::config::{HEALTH_PATH, WEBHOOK_PATH};
use crate::routes::{classify_public, PublicRoute};
use serde_json::json;
use worker::{Context, Env, Request, Response};

/// Compile the synchronous webhook path during startup CPU instead of the
/// first request. See [`crate::hint::warm_webhook_path`].
#[worker::event(start)]
pub fn start() {
    crate::runtime::orchestration::install_adapters();
    let _ = crate::hint::warm_webhook_path();
}

#[worker::event(fetch)]
pub async fn fetch(mut request: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    match classify_public(request.method().as_ref(), &request.path()) {
        PublicRoute::Health => {
            debug_assert_eq!(request.path(), HEALTH_PATH);
            json_response(
                json!({
                    "status": "ok",
                    "service": "mergespan",
                }),
                200,
            )
        }
        PublicRoute::Webhook => {
            debug_assert_eq!(request.path(), WEBHOOK_PATH);
            crate::ingress::handle_webhook(&mut request, &env).await
        }
        PublicRoute::NotFound => json_response(
            json!({
                "error": "not_found",
            }),
            404,
        ),
    }
}

fn json_response(value: serde_json::Value, status: u16) -> worker::Result<Response> {
    let mut response = Response::from_json(&value)?;
    let headers = response.headers_mut();
    headers.set("cache-control", "no-store")?;
    headers.set("x-content-type-options", "nosniff")?;
    Ok(response.with_status(status))
}
