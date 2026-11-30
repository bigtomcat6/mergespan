//! JSON responses for the default Worker's public routes.
//!
//! The JS split ingress (`runtimes/cloudflare-ingress`) must keep the same
//! route semantics, including the `cache-control` and
//! `x-content-type-options` headers and the exact bodies for `/health` and an
//! unknown path.

use serde_json::json;
use worker::{Response, Result};

/// `GET /health` body.
pub fn health() -> Result<Response> {
    json_response(
        json!({
            "status": "ok",
            "service": "mergespan",
        }),
        200,
    )
}

/// Unknown-route body.
pub fn not_found() -> Result<Response> {
    json_response(
        json!({
            "error": "not_found",
        }),
        404,
    )
}

fn json_response(value: serde_json::Value, status: u16) -> Result<Response> {
    let mut response = Response::from_json(&value)?;
    let headers = response.headers_mut();
    headers.set("cache-control", "no-store")?;
    headers.set("x-content-type-options", "nosniff")?;
    Ok(response.with_status(status))
}
