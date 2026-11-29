// SPDX-License-Identifier: AGPL-3.0-only
//! Pure classification of GitHub and OAuth failures for the dashboard gateway.
//!
//! The rules are deliberately centralized and testable on the host:
//!
//! * OAuth token-exchange failures: only a rejected grant is `Unauthorized`;
//!   throttling and 5xx are `Upstream`.
//! * GitHub API failures: 404 is the single "not installed or not visible"
//!   answer. 403 is never a 404 substitute: GitHub uses it for rate limits and
//!   for upstream credential/permission failures, so it is `Upstream`.
//! * Inaccessible discovery resources (404 while listing installation
//!   repositories) are skipped, not fatal.

use mergespan_engine::dashboard::{GatewayError, Request};
use serde::{Deserialize, Serialize};
use url::Url;

/// Classify an OAuth token-exchange HTTP status.
///
/// GitHub returns `200` with an `error` body for a rejected code; a non-200
/// status means the token endpoint itself failed. Only explicit client or
/// grant rejections remain `Unauthorized`; throttling, redirects, 403/404 and
/// 5xx are upstream, matching the native gateway.
pub fn oauth_exchange_status(status: u16) -> GatewayError {
    match status {
        400 | 401 => GatewayError::Unauthorized,
        _ => GatewayError::Upstream,
    }
}

/// Coarse GitHub REST failure. Kept platform-free so the rules can be tested
/// without the Workers bindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GithubFailure {
    pub status: Option<u16>,
}

impl GithubFailure {
    /// Build from an HTTP status.
    pub fn new(status: Option<u16>) -> Self {
        Self { status }
    }

    /// A transport failure with no HTTP status.
    pub fn transport() -> Self {
        Self { status: None }
    }
}

/// Map an OAuth token response `error` value.
///
/// Only a rejected authorization code is a 401 to the caller. Configuration
/// errors (`incorrect_client_credentials`, `redirect_uri_mismatch`), server
/// failures and unknown values are upstream, matching the native gateway.
pub fn oauth_error_code(code: &str) -> GatewayError {
    match code {
        "bad_verification_code" | "invalid_grant" => GatewayError::Unauthorized,
        _ => GatewayError::Upstream,
    }
}

/// Classify a GitHub REST failure for a direct repository lookup.
///
/// 404 is the single "not installed or not visible" answer. 403 is `Upstream`
/// whether it is a rate limit or a credential/permission problem; it must not
/// be turned into a 404.
pub fn direct_failure(failure: GithubFailure) -> GatewayError {
    match failure.status {
        Some(404) => GatewayError::NotFound,
        _ => GatewayError::Upstream,
    }
}

/// Whether a discovery step failed because that installation or repository is
/// inaccessible, so the caller can skip it instead of failing the login.
///
/// Only a 404 is skippable. A 403 is an upstream rate-limit or credential
/// failure and must surface, not silently shrink the repository list.
pub fn discovery_skippable(failure: GithubFailure) -> bool {
    matches!(failure.status, Some(404))
}

/// The browser-facing origin of a Workers request.
///
/// Only HTTPS is accepted: the engine rejects an HTTP dashboard origin, and a
/// Workers request URL is the only source the Worker trusts (never a forwarded
/// `Host` header string). A `None` result disables login rather than signing a
/// cookie for an unexpected scheme.
pub fn https_origin(url: &Url) -> Option<String> {
    (url.scheme() == "https").then(|| url.origin().ascii_serialization())
}

/// Convert the Workers request parts into the engine's HTTP request.
///
/// The URL supplies the raw percent-encoded path and query; header names are
/// lowercased exactly once, and the body has already been bounded by the
/// caller.
pub fn engine_request(
    method: &str,
    url: &Url,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> Request {
    let mut request = Request::new(method, url.path());
    request.query = url.query().map(str::to_owned);
    request.headers = headers
        .into_iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect();
    request.body = body;
    request
}

/// How the Workers adapter must represent a dashboard response body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyRepresentation {
    /// Build the response with `worker::Response::empty()`. A null body, not
    /// zero bytes: the Fetch API rejects a body on a null-body status.
    Empty,
    /// Build the response with `worker::Response::from_bytes()`.
    Bytes,
}

/// Choose the Workers body representation for one engine response.
///
/// HTTP defines 1xx, 204 and 304 as null-body statuses. A literal zero-length
/// byte body still counts as a body in the Fetch API, so the logout `204` must
/// use `Response::empty()` while retaining its `Set-Cookie` header. Other
/// zero-length responses are also emitted without a body to avoid a spurious
/// `content-length: 0`.
pub fn response_body(status: u16, body_len: usize) -> BodyRepresentation {
    if body_len == 0 || (100..200).contains(&status) || status == 204 || status == 304 {
        BodyRepresentation::Empty
    } else {
        BodyRepresentation::Bytes
    }
}

/// Bounded outgoing-call counter for repository discovery.
///
/// Cloudflare Workers Free allows 50 subrequests per request. The dashboard
/// service supplies a conservative 30 GitHub calls and reserves 10 more for
/// repository summaries. Every installation page, token mint, repository page
/// and denied collaborator candidate takes one call from this counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallBudget {
    remaining: usize,
}

impl CallBudget {
    pub fn new(limit: usize) -> Self {
        Self { remaining: limit }
    }

    /// Remaining calls, before [`Self::take`].
    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// Spend one call. Returns false when the budget is exhausted.
    pub fn take(&mut self) -> bool {
        if self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        true
    }
}

/// Adapter-private repository-discovery continuation. The dashboard service
/// signs and binds this to the session user before exposing it in a `Link`
/// header.
///
/// GitHub pages start at 1 and `set_page(0)` is rejected, so a fresh cursor
/// must start on page 1. `Default` is written by hand: a derived `Default`
/// ignores the serde defaults and would start on page 0.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryCursor {
    #[serde(default)]
    pub installations: Vec<u64>,
    #[serde(default)]
    pub installations_done: bool,
    #[serde(default = "first_page")]
    pub installations_page: u32,
    #[serde(default)]
    pub installation: usize,
    #[serde(default = "first_page")]
    pub repositories_page: u32,
    #[serde(default)]
    pub repository_offset: usize,
}

const fn first_page() -> u32 {
    1
}

impl Default for DiscoveryCursor {
    fn default() -> Self {
        Self {
            installations: Vec::new(),
            installations_done: false,
            installations_page: first_page(),
            installation: 0,
            repositories_page: first_page(),
            repository_offset: 0,
        }
    }
}

impl DiscoveryCursor {
    /// Move to the first repository page of the next installation.
    pub fn advance_installation(&mut self) {
        self.installation = self.installation.saturating_add(1);
        self.repositories_page = first_page();
        self.repository_offset = 0;
    }

    /// Move to the next repository page of the current installation.
    pub fn next_repositories_page(&mut self) {
        self.repositories_page = self.repositories_page.saturating_add(1);
        self.repository_offset = 0;
    }
}

/// GitHub logins: alphanumeric plus `-`, at most 39 characters. Rejecting
/// invalid names before building a URL keeps the collaborator lookup fixed to
/// the API host and path.
pub fn valid_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= 39
        && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// GitHub owner/repository path components. Mirrors the engine's route
/// validation (`MAX_PATH_SEGMENT` = 100); anything else is a non-disclosing
/// 404 rather than a malformed upstream URL.
pub fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 100
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && segment != "."
        && segment != ".."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_discovery_cursor_starts_on_page_one() {
        // GitHub pages are 1-based and `ApiRequest::set_page(0)` is an error,
        // so a cursor that started on page 0 failed every first repos page.
        let fresh = DiscoveryCursor::default();
        assert_eq!(fresh.installations_page, 1);
        assert_eq!(fresh.repositories_page, 1);
        assert_eq!(
            fresh,
            serde_json::from_str::<DiscoveryCursor>("{}").unwrap()
        );
        let mut request = mergespan_github::api::ApiRequest::get("/app/installations").unwrap();
        assert!(request.set_page(fresh.installations_page).is_ok());
    }

    #[test]
    fn discovery_cursor_pages_stay_one_based() {
        let mut cursor = DiscoveryCursor::default();
        cursor.next_repositories_page();
        assert_eq!((cursor.repositories_page, cursor.repository_offset), (2, 0));
        cursor.repository_offset = 7;
        cursor.advance_installation();
        assert_eq!(cursor.installation, 1);
        assert_eq!((cursor.repositories_page, cursor.repository_offset), (1, 0));
    }

    #[test]
    fn only_https_request_urls_yield_an_origin() {
        assert_eq!(
            https_origin(&Url::parse("https://mergespan.example.com/auth/login?x=1").unwrap()),
            Some("https://mergespan.example.com".into())
        );
        assert_eq!(
            https_origin(&Url::parse("https://example.com:8443/").unwrap()),
            Some("https://example.com:8443".into())
        );
        assert_eq!(
            https_origin(&Url::parse("http://localhost:8787/").unwrap()),
            None
        );
        assert_eq!(
            https_origin(&Url::parse("ftp://example.com").unwrap()),
            None
        );
    }

    #[test]
    fn engine_request_keeps_the_raw_path_and_query() {
        let url = Url::parse("https://example.com/acme/demo/events?kinds=enqueued&q=127").unwrap();
        let request = engine_request(
            "GET",
            &url,
            vec![
                ("X-Test".into(), "one".into()),
                ("Cookie".into(), "a=1".into()),
            ],
            Vec::new(),
        );
        assert_eq!(request.path, "/acme/demo/events");
        assert_eq!(request.query.as_deref(), Some("kinds=enqueued&q=127"));
        assert_eq!(request.header("x-test"), Some("one"));
        assert_eq!(request.header("cookie"), Some("a=1"));
        assert!(request.body.is_empty());
    }

    #[test]
    fn null_body_statuses_use_a_worker_empty_response() {
        for status in [100, 101, 199, 204, 304] {
            assert_eq!(
                response_body(status, 0),
                BodyRepresentation::Empty,
                "status {status}"
            );
            assert_eq!(
                response_body(status, 5),
                BodyRepresentation::Empty,
                "status {status} must not carry a body"
            );
        }
        assert_eq!(response_body(200, 0), BodyRepresentation::Empty);
        assert_eq!(response_body(404, 0), BodyRepresentation::Empty);
        assert_eq!(response_body(200, 2), BodyRepresentation::Bytes);
        assert_eq!(response_body(404, 10), BodyRepresentation::Bytes);
    }

    #[test]
    fn login_and_segment_validation_rejects_path_tricks() {
        assert!(valid_login("octocat"));
        assert!(!valid_login("dependabot[bot]"));
        assert!(!valid_login(""));
        assert!(!valid_login("a/b"));
        assert!(!valid_login("a".repeat(40).as_str()));

        assert!(valid_segment("mergespan"));
        assert!(valid_segment("repo.name"));
        assert!(!valid_segment(""));
        assert!(!valid_segment("."));
        assert!(!valid_segment(".."));
        assert!(!valid_segment("a/b"));
        assert!(!valid_segment("a?b"));
        assert!(!valid_segment(&"a".repeat(101)));
    }

    #[test]
    fn oauth_status_separates_rejection_from_upstream_failure() {
        for status in [400, 401] {
            assert_eq!(
                oauth_exchange_status(status),
                GatewayError::Unauthorized,
                "status {status}"
            );
        }
        for status in [302, 403, 404, 422, 429, 500, 502, 503] {
            assert_eq!(
                oauth_exchange_status(status),
                GatewayError::Upstream,
                "status {status}"
            );
        }
    }

    #[test]
    fn oauth_error_codes_separate_grant_rejection_from_upstream_failure() {
        for code in ["bad_verification_code", "invalid_grant"] {
            assert_eq!(
                oauth_error_code(code),
                GatewayError::Unauthorized,
                "code {code}"
            );
        }
        for code in [
            "access_denied",
            "incorrect_client_credentials",
            "redirect_uri_mismatch",
            "server_error",
            "temporarily_unavailable",
        ] {
            assert_eq!(
                oauth_error_code(code),
                GatewayError::Upstream,
                "code {code}"
            );
        }
    }

    #[test]
    fn direct_lookup_maps_only_missing_repositories_to_not_found() {
        assert_eq!(
            direct_failure(GithubFailure::new(Some(404))),
            GatewayError::NotFound
        );
        for status in [401, 403, 429, 500, 502, 503] {
            assert_eq!(
                direct_failure(GithubFailure::new(Some(status))),
                GatewayError::Upstream,
                "status {status}"
            );
        }
        assert_eq!(
            direct_failure(GithubFailure::new(Some(403))),
            GatewayError::Upstream
        );
        assert_eq!(
            direct_failure(GithubFailure::transport()),
            GatewayError::Upstream
        );
    }

    #[test]
    fn a_denied_candidate_consumes_the_same_three_calls_as_a_grant() {
        // mint + canonical read + collaborator permission, whether the
        // collaborator answer is a grant or a denial.
        let mut budget = CallBudget::new(6);
        for expected in [5, 4, 3, 2, 1, 0] {
            assert!(budget.take());
            assert_eq!(budget.remaining(), expected);
        }
        assert_eq!(budget.remaining(), 0);
        assert!(
            !budget.take(),
            "an exhausted budget must stop, not truncate"
        );
    }

    #[test]
    fn discovery_skips_only_missing_resources() {
        assert!(discovery_skippable(GithubFailure::new(Some(404))));
        for status in [401, 403, 429, 500, 502, 503] {
            assert!(
                !discovery_skippable(GithubFailure::new(Some(status))),
                "status {status}"
            );
        }
        assert!(!discovery_skippable(GithubFailure::new(Some(403))));
        assert!(!discovery_skippable(GithubFailure::transport()));
    }
}
