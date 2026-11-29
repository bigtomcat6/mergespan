//! Pure routing decisions for the default Worker and the ingress-only Worker.
//!
//! The default Worker exposes `/health`, `/webhook`, dashboard pages/assets,
//! `/auth/*` and `/api/v1/*`; the public API authenticates before any
//! repository Durable Object is contacted. The ingress-only artifact keeps the
//! original surface exactly: only `GET /health` and `POST /webhook`.
//!
//! The table is kept free of Workers types so it can be unit-tested natively.

#[cfg(not(feature = "ingress-only"))]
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
#[cfg(not(feature = "ingress-only"))]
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

/// Classifies a public request for the ingress-only Worker.
///
/// This artifact deliberately has no dashboard routes or Durable Object
/// mutation path. Any non-health/webhook path is a 404, including paths that
/// the default Worker would classify as pages or API/auth.
pub fn classify_ingress(method: &str, path: &str) -> PublicRoute {
    match (method, path) {
        ("GET", crate::config::HEALTH_PATH) => PublicRoute::Health,
        ("POST", crate::config::WEBHOOK_PATH) => PublicRoute::Webhook,
        _ => PublicRoute::NotFound,
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(feature = "ingress-only"))]
    use super::classify_public;
    use super::*;

    #[test]
    fn health_and_webhook_keep_their_exact_method_match() {
        assert_eq!(classify_ingress("GET", "/health"), PublicRoute::Health);
        assert_eq!(classify_ingress("POST", "/webhook"), PublicRoute::Webhook);
        assert_eq!(classify_ingress("POST", "/health"), PublicRoute::NotFound);
        assert_eq!(classify_ingress("GET", "/webhook"), PublicRoute::NotFound);
        assert_eq!(classify_ingress("HEAD", "/health"), PublicRoute::NotFound);
        assert_eq!(classify_ingress("GET", "/health/"), PublicRoute::NotFound);
        assert_eq!(classify_ingress("POST", "/webhook/"), PublicRoute::NotFound);
        assert_eq!(
            classify_ingress("GET", "/internal/health"),
            PublicRoute::NotFound
        );
        assert_eq!(
            classify_ingress("POST", "/internal/dashboard"),
            PublicRoute::NotFound,
            "the signed DO relay must never be a public route"
        );
    }

    #[cfg(not(feature = "ingress-only"))]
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

    #[test]
    fn ingress_only_never_exposes_dashboard_routes() {
        assert_eq!(classify_ingress("GET", "/health"), PublicRoute::Health);
        assert_eq!(classify_ingress("POST", "/webhook"), PublicRoute::Webhook);
        for (method, path) in [
            ("GET", "/"),
            ("GET", "/acme/demo"),
            ("GET", "/app.css"),
            ("GET", "/assets/app.js"),
            ("GET", "/auth/login"),
            ("POST", "/auth/logout"),
            ("GET", "/api/v1/me"),
            ("POST", "/api/v1/repos/acme/demo/reconcile"),
            ("POST", "/internal/dashboard"),
        ] {
            assert_eq!(
                classify_ingress(method, path),
                PublicRoute::NotFound,
                "{method} {path}"
            );
        }
    }
}
