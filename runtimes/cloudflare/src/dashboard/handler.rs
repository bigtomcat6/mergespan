// SPDX-License-Identifier: AGPL-3.0-only
//! Cloudflare Worker adapter for the dashboard service.
//!
//! `/auth/*`, `/api/v1/*` and (as a fallback when Workers Static Assets does
//! not serve them) page/asset requests are converted into the engine's
//! runtime-neutral request, passed to [`Dashboard::handle`], and converted
//! back into a Workers response.
//!
//! The dashboard is built per isolate and cached by a local fingerprint of the
//! bindings, so the engine's 60-second grant cache for read requests survives
//! across requests. A secret rotation changes the fingerprint and rebuilds it.

use std::cell::RefCell;
use std::rc::Rc;

use mergespan_engine::dashboard::assets::{HTML_CONTENT_TYPE, PLACEHOLDER_INDEX};
use mergespan_engine::dashboard::http::MAX_DASHBOARD_BODY_BYTES;
use mergespan_engine::dashboard::{
    classify_public, Dashboard, NoAssets, PublicRoute, Response as EngineResponse,
};
use serde_json::json;
use worker::{Env, Request, Response};

use crate::dashboard::classify::{self, engine_request, https_origin};
use crate::dashboard::config::DashboardSettings;
use crate::dashboard::gateway::CloudflareGateway;
use crate::dashboard::repository::CloudflareRepository;
use crate::dashboard::WebCryptoEntropy;
use crate::runtime::body::{read_bounded, BodyError};

type CloudflareDashboard = Dashboard<CloudflareRepository, CloudflareGateway, NoAssets>;

thread_local! {
    /// One composed dashboard per isolate. The fingerprint covers the origin,
    /// OAuth client/session secrets, App credentials and allowed owners; a
    /// change rebuilds.
    static DASHBOARD: RefCell<Option<(u64, Rc<CloudflareDashboard>)>> = const { RefCell::new(None) };
}

/// Serve a page or asset through the Workers Static Assets binding.
///
/// The asset binding owns the SPA fallback and content types. This adapter
/// adds the section-6 security headers, which the edge does not attach when it
/// serves an asset directly. If the binding is absent (task B not deployed),
/// fall back to the engine placeholder/404 so local checks still work.
pub async fn handle_static(mut request: Request, env: &Env) -> worker::Result<Response> {
    let assets = match env.assets("ASSETS") {
        Ok(assets) => assets,
        Err(_) => return handle_request(&mut request, env).await,
    };
    let response = assets.fetch_request(request).await?;
    // Fetch responses have immutable headers; copy them without buffering the body.
    let headers = response.headers().clone();
    for (name, value) in mergespan_engine::dashboard::security_headers() {
        if !headers.has(&name)? {
            headers.set(&name, &value)?;
        }
    }
    Ok(response.with_headers(headers))
}

/// Handle one dashboard-classified request.
pub async fn handle_request(request: &mut Request, env: &Env) -> worker::Result<Response> {
    let method = request.method().as_ref().to_owned();
    let url = request.url()?;
    let route = classify_public(&method, url.path());

    // Page and asset requests normally go through `handle_static`. This is
    // only the fallback when the ASSETS binding is absent (task B not
    // deployed), so the Worker still has a safe response without web files.
    match route {
        PublicRoute::Page => return into_worker(page_placeholder()),
        PublicRoute::Asset => return into_worker(not_found()),
        PublicRoute::Auth | PublicRoute::Api => {}
        PublicRoute::Health | PublicRoute::Webhook | PublicRoute::NotFound => {
            return into_worker(not_found());
        }
    }

    let origin = match https_origin(&url) {
        Some(origin) => origin,
        None => return into_worker(unavailable()),
    };
    let settings = match DashboardSettings::load(env, origin) {
        Ok(settings) => settings,
        Err(_) => return into_worker(unavailable()),
    };

    let headers: Vec<(String, String)> = request.headers().entries().collect();
    let body = match read_bounded(request, MAX_DASHBOARD_BODY_BYTES).await {
        Ok(body) => body,
        Err(BodyError::TooLarge { .. }) => return into_worker(payload_too_large()),
        Err(BodyError::Read) => return into_worker(invalid_request()),
    };
    let engine_request = engine_request(&method, &url, headers, body);

    let dashboard = match dashboard_for(env, &settings) {
        Some(dashboard) => dashboard,
        None => return into_worker(unavailable()),
    };
    let now_ms = match crate::runtime::now() {
        Ok(now_ms) => now_ms,
        Err(_) => return into_worker(unavailable()),
    };
    let response = dashboard
        .handle(engine_request, now_ms, &WebCryptoEntropy)
        .await;
    into_worker(response)
}

fn dashboard_for(env: &Env, settings: &DashboardSettings) -> Option<Rc<CloudflareDashboard>> {
    let key = settings.fingerprint();
    if let Some(cached) = DASHBOARD.with(|cache| {
        cache
            .borrow()
            .as_ref()
            .filter(|(cached_key, _)| *cached_key == key)
            .map(|(_, dashboard)| Rc::clone(dashboard))
    }) {
        return Some(cached);
    }

    let gateway = CloudflareGateway::new(settings);
    let backend = CloudflareRepository::new(env.clone());
    let dashboard =
        Rc::new(Dashboard::new(settings.config().clone(), backend, gateway, NoAssets).ok()?);
    DASHBOARD.with(|cache| {
        *cache.borrow_mut() = Some((key, Rc::clone(&dashboard)));
    });
    Some(dashboard)
}

fn into_worker(response: EngineResponse) -> worker::Result<Response> {
    let status = response.status;
    // `Response::from_bytes` always creates a byte body, and a literal
    // zero-length body is still a body that the Fetch API rejects for 204 and
    // other null-body statuses. Build those with `Response::empty()` so the
    // logout 204 keeps only its headers and Set-Cookie.
    let mut output = match classify::response_body(status, response.body.len()) {
        classify::BodyRepresentation::Empty => Response::empty()?.with_status(status),
        classify::BodyRepresentation::Bytes => {
            Response::from_bytes(response.body)?.with_status(status)
        }
    };
    let headers = output.headers_mut();
    // `from_bytes` sets an octet-stream content type; the engine response owns
    // the real type.
    let _ = headers.delete("content-type");
    for (name, value) in response.headers {
        headers.append(&name, &value)?;
    }
    Ok(output)
}

fn page_placeholder() -> EngineResponse {
    let mut response = EngineResponse::new(200, Some(HTML_CONTENT_TYPE), PLACEHOLDER_INDEX);
    response.set_header("cache-control", "no-cache");
    response
}

fn not_found() -> EngineResponse {
    error(404, "not_found", "the requested resource does not exist")
}

fn unavailable() -> EngineResponse {
    error(
        503,
        "dashboard_unavailable",
        "dashboard login is not configured",
    )
}

fn payload_too_large() -> EngineResponse {
    error(413, "payload_too_large", "the request body is too large")
}

fn invalid_request() -> EngineResponse {
    error(400, "invalid_request", "the request could not be read")
}

fn error(status: u16, code: &'static str, message: &'static str) -> EngineResponse {
    EngineResponse::json(status, json!({"error": {"code": code, "message": message}}))
}
