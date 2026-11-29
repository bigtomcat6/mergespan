// SPDX-License-Identifier: AGPL-3.0-only
//! CSRF verification for dashboard mutations.
//!
//! Every POST must present both a valid session cookie and an
//! `X-MergeSpan-CSRF` header whose value matches the token embedded in that
//! session. The Origin header must also match the configured public origin so
//! a cross-site form cannot reuse a stolen session. Read requests are exempt
//! because they carry no side effects and the session already proves identity.

use super::http::Request;
use super::session::Session;

/// Header name required on every mutating request.
pub const CSRF_HEADER_NAME: &str = "x-mergespan-csrf";
/// Header carrying the request idempotency key.
pub const REQUEST_ID_HEADER_NAME: &str = "x-mergespan-request-id";

/// Outcome of a CSRF check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CsrfOutcome {
    /// Token and origin both match.
    Valid,
    /// The header was missing or did not match the session token.
    TokenMismatch,
    /// The Origin header was absent or did not equal the configured origin.
    OriginMismatch,
}

/// Verify CSRF for one request against its resolved session.
pub fn verify(request: &Request, session: &Session, expected_origin: &str) -> CsrfOutcome {
    let Some(origin) = request.header("origin") else {
        return CsrfOutcome::OriginMismatch;
    };
    if !origin_matches(origin, expected_origin) {
        return CsrfOutcome::OriginMismatch;
    }
    let Some(token) = request.header(CSRF_HEADER_NAME) else {
        return CsrfOutcome::TokenMismatch;
    };
    if !token_matches(&session.csrf_token, token) {
        return CsrfOutcome::TokenMismatch;
    }
    CsrfOutcome::Valid
}

/// Compare two CSRF tokens without leaking prefix length.
fn token_matches(expected: &str, actual: &str) -> bool {
    expected.len() == actual.len()
        && expected
            .bytes()
            .zip(actual.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// Strict origin equality. The expected origin is always lowercase and has no
/// trailing slash; callers normalise it once at startup.
fn origin_matches(actual: &str, expected: &str) -> bool {
    actual.eq_ignore_ascii_case(expected)
}

/// Extract the optional idempotency key. An empty value is treated as absent
/// so the handler can decide whether to enforce it.
pub fn request_id(request: &Request) -> Option<String> {
    request
        .header(REQUEST_ID_HEADER_NAME)
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 64 && value.is_ascii())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::session::Session;

    fn session() -> Session {
        Session {
            user_id: 1,
            login: "alice".into(),
            csrf_token: "csrf-token".into(),
            expires_at_ms: u64::MAX,
        }
    }

    #[test]
    fn valid_when_token_and_origin_match() {
        let request = Request::new("POST", "/api/v1/repos/o/r/reconcile")
            .with_header("Origin", "https://example.com")
            .with_header(CSRF_HEADER_NAME, "csrf-token");
        assert_eq!(
            verify(&request, &session(), "https://example.com"),
            CsrfOutcome::Valid
        );
    }

    #[test]
    fn rejects_missing_or_wrong_token() {
        let base = Request::new("POST", "/").with_header("Origin", "https://example.com");
        assert_eq!(
            verify(&base, &session(), "https://example.com"),
            CsrfOutcome::TokenMismatch
        );
        let wrong = base.with_header(CSRF_HEADER_NAME, "other");
        assert_eq!(
            verify(&wrong, &session(), "https://example.com"),
            CsrfOutcome::TokenMismatch
        );
    }

    #[test]
    fn rejects_missing_or_mismatched_origin() {
        let request = Request::new("POST", "/").with_header(CSRF_HEADER_NAME, "csrf-token");
        assert_eq!(
            verify(&request, &session(), "https://example.com"),
            CsrfOutcome::OriginMismatch
        );
        let bad = request.with_header("Origin", "https://evil.example.com");
        assert_eq!(
            verify(&bad, &session(), "https://example.com"),
            CsrfOutcome::OriginMismatch
        );
    }

    #[test]
    fn request_id_validation() {
        let request = Request::new("POST", "/").with_header(REQUEST_ID_HEADER_NAME, "abc-123");
        assert_eq!(request_id(&request), Some("abc-123".into()));
        let empty = Request::new("POST", "/").with_header(REQUEST_ID_HEADER_NAME, "   ");
        assert_eq!(request_id(&empty), None);
        let long = Request::new("POST", "/").with_header(REQUEST_ID_HEADER_NAME, "a".repeat(65));
        assert_eq!(request_id(&long), None);
    }
}
