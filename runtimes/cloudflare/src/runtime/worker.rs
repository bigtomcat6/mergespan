//! Worker entrypoint and public routing for the default single Worker.
//!
//! The public surface is intentionally tiny: `GET /health` and
//! `POST /webhook`. No public route reaches a Durable Object, and the DO
//! namespace is only used through its private binding. Every request body
//! that is read is bounded.
//!
//! The ingress-only build uses `worker_ingress.rs` instead; both call the same
//! ingress handler and response helpers.

use crate::config::{HEALTH_PATH, WEBHOOK_PATH};
use crate::routes::{classify_public, PublicRoute};
use crate::runtime::response::{health, not_found};
use worker::{Context, Env, Request, Response};

/// Compile the synchronous webhook path during startup CPU instead of the
/// first request. See [`crate::hint::warm_webhook_path`].
#[worker::event(start)]
pub fn start() {
    crate::runtime::install_adapters();
    let _ = crate::hint::warm_webhook_path();
}

#[worker::event(fetch)]
pub async fn fetch(mut request: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    match classify_public(request.method().as_ref(), &request.path()) {
        PublicRoute::Health => {
            debug_assert_eq!(request.path(), HEALTH_PATH);
            health()
        }
        PublicRoute::Webhook => {
            debug_assert_eq!(request.path(), WEBHOOK_PATH);
            crate::ingress::handle_webhook(&mut request, &env).await
        }
        PublicRoute::NotFound => not_found(),
    }
}
