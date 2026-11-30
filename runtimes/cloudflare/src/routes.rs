//! Pure routing decisions for the default Worker.
//!
//! The default Worker exposes `/health`, `/webhook`, dashboard pages/assets,
//! `/auth/*` and `/api/v1/*`; the public API authenticates before any
//! repository Durable Object is contacted. The exact method/path matching and
//! the absence of public `/internal/*` routes are tested in
//! `mergespan_engine::dashboard`.
//!
//! The table is kept free of Workers types so it can be unit-tested natively.

use mergespan_engine::dashboard::{
    classify_public as classify_dashboard, PublicRoute as EngineRoute,
};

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

/// Classifies a public request for the default Worker.
///
/// * `GET /health` and `POST /webhook` keep their exact method/path match.
/// * Dashboard page/asset paths are served by Workers Static Assets. They are
///   classified here only as a Worker fallback when assets are absent.
/// * `/api/v1/*` is always classified as `Api`, even without a session, so
///   authentication (not route probing) decides the response.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_public_routes_are_classified() {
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
        assert_eq!(classify_public("GET", "/auth/login"), PublicRoute::Auth);
        assert_eq!(classify_public("GET", "/auth/callback"), PublicRoute::Auth);
        assert_eq!(classify_public("POST", "/auth/logout"), PublicRoute::Auth);
        assert_eq!(classify_public("GET", "/api/v1"), PublicRoute::Api);
        assert_eq!(classify_public("GET", "/api/v1/me"), PublicRoute::Api);
        assert_eq!(
            classify_public("GET", "/api/v1/repos/acme/demo/state"),
            PublicRoute::Api
        );
        assert_eq!(classify_public("GET", "/auth/other"), PublicRoute::NotFound);
        assert_eq!(classify_public("GET", "/nope"), PublicRoute::NotFound);
    }
}
