//! Worker entrypoint and public routing for the default single Worker.
//!
//! `GET /health` and `POST /webhook` keep their exact old match. The default
//! Worker additionally serves dashboard pages through Workers Static Assets,
//! and routes `/auth/*` and `/api/v1/*` to the engine dashboard. Only an
//! authenticated, permission-checked API request is relayed to a repository
//! Durable Object through a signed internal request. Every body is bounded.
//!
//! The ingress-only build uses `worker_ingress.rs` instead; there the public
//! surface remains health + webhook only.

use crate::config::{HEALTH_PATH, WEBHOOK_PATH};
use crate::dashboard::{handle_request, handle_static};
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
        PublicRoute::Page | PublicRoute::Asset => handle_static(request, &env).await,
        PublicRoute::Auth | PublicRoute::Api => handle_request(&mut request, &env).await,
        PublicRoute::NotFound => not_found(),
    }
}
