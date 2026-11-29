//! Ingress-only Worker entrypoint (`--features ingress-only`).
//!
//! This is the optional split public Worker. It shares the route classifier,
//! bounded body reader, webhook HMAC verification/parser, hint envelope,
//! signal routing, and internal signer with the default Worker, but the
//! Durable Object class, SQLite store, GitHub orchestration, and RSA signing
//! are compiled out. `/internal/notify` is still signed and sent through the
//! cross-script `REPOSITORY` binding; the Durable Object re-verifies it and
//! owns deduplication.

use crate::config::{HEALTH_PATH, WEBHOOK_PATH};
use crate::routes::{classify_ingress, PublicRoute};
use crate::runtime::response::{health, not_found};
use worker::{Context, Env, Request, Response};

/// Warm the same synchronous webhook pipeline as the default Worker. No
/// binding, secret, network call, storage, or logging is involved.
#[worker::event(start)]
pub fn start() {
    crate::runtime::install_adapters();
    let _ = crate::hint::warm_webhook_path();
}

#[worker::event(fetch)]
pub async fn fetch(mut request: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    match classify_ingress(request.method().as_ref(), &request.path()) {
        PublicRoute::Health => {
            debug_assert_eq!(request.path(), HEALTH_PATH);
            health()
        }
        PublicRoute::Webhook => {
            debug_assert_eq!(request.path(), WEBHOOK_PATH);
            crate::ingress::handle_webhook(&mut request, &env).await
        }
        // The split ingress deliberately has no page, asset, auth or API
        // route. Dashboard paths are the same 404 as any unknown path.
        PublicRoute::Page
        | PublicRoute::Asset
        | PublicRoute::Auth
        | PublicRoute::Api
        | PublicRoute::NotFound => not_found(),
    }
}
