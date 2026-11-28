//! Pure routing decisions. Kept free of Workers types so the public surface
//! (only `GET /health`; `POST /webhook` is the only other public route) can be
//! unit-tested natively.

use crate::config::{HEALTH_PATH, WEBHOOK_PATH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicRoute {
    Health,
    Webhook,
    NotFound,
}

/// Classifies a public request.
///
/// * `GET /health` is the harmless liveness endpoint.
/// * `POST /webhook` is the only inbound-events endpoint; the integration layer
///   owns HMAC verification and durable acceptance.
/// * Everything else is rejected, including every other public GET. There is
///   intentionally no public route that reaches a Durable Object.
pub fn classify_public(method: &str, path: &str) -> PublicRoute {
    match (method, path) {
        ("GET", HEALTH_PATH) => PublicRoute::Health,
        ("POST", WEBHOOK_PATH) => PublicRoute::Webhook,
        _ => PublicRoute::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_is_the_only_public_get() {
        assert_eq!(classify_public("GET", "/health"), PublicRoute::Health);
        assert_eq!(classify_public("GET", "/"), PublicRoute::NotFound);
        assert_eq!(classify_public("GET", "/health/"), PublicRoute::NotFound);
        assert_eq!(
            classify_public("GET", "/internal/health"),
            PublicRoute::NotFound
        );
        assert_eq!(classify_public("GET", "/webhook"), PublicRoute::NotFound);
    }

    #[test]
    fn webhook_is_post_only() {
        assert_eq!(classify_public("POST", "/webhook"), PublicRoute::Webhook);
        assert_eq!(classify_public("GET", "/webhook"), PublicRoute::NotFound);
        assert_eq!(classify_public("PUT", "/webhook"), PublicRoute::NotFound);
        assert_eq!(classify_public("POST", "/webhook/"), PublicRoute::NotFound);
    }

    #[test]
    fn method_matching_is_case_sensitive_like_worker_methods() {
        assert_eq!(classify_public("get", "/health"), PublicRoute::NotFound);
        assert_eq!(classify_public("POST", "/health"), PublicRoute::NotFound);
        assert_eq!(classify_public("HEAD", "/health"), PublicRoute::NotFound);
    }
}
