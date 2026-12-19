// SPDX-License-Identifier: AGPL-3.0-only
//! Service-level tests: the permission matrix, CSRF, OAuth state, 409 and the
//! read-only permission cache.
//!
//! These tests use the runtime-neutral service directly with a stub gateway,
//! stub backend and no static assets. They never open a network connection
//! and never read a credential file.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use crate::dashboard::assets::{Asset, NoAssets, StaticAssets};
use crate::dashboard::backend::{BackendError, ConflictReason, PanelAction, StubBackend};
use crate::dashboard::gateway::stub::StubGateway;
use crate::dashboard::gateway::{
    GatewayError, GitHubGateway, RepoGrant, RepoListLimits, RepoPage, RepoRef, UserIdentity,
};
use crate::dashboard::http::Request;
use crate::dashboard::model::{EventKind, EventShas, EventSource, EventView};
use crate::dashboard::oauth::CounterEntropy;
use crate::dashboard::policy::Permission;
use crate::dashboard::service::Dashboard;
use crate::dashboard::session::{Session, SessionSigner};
use crate::dashboard::setup::{SetupCheck, FAILED, PASSED};
use crate::dashboard::{MAX_REPOSITORY_CURSOR_BYTES, MAX_REPOSITORY_CURSOR_STATE_BYTES};
use mergespan_core::ConfigWarning;

fn block_on<F: Future>(future: F) -> F::Output {
    struct ThreadWake;
    impl Wake for ThreadWake {
        fn wake(self: Arc<Self>) {}
    }
    let waker = Waker::from(Arc::new(ThreadWake));
    let mut context = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

const NOW: u64 = 1_700_000_000_000;
const ORIGIN: &str = "https://dashboard.example.com";
const SESSION_SECRET: &[u8] = &[0x37u8; 32];
const REPO: (&str, &str) = ("acme", "demo");

fn config() -> crate::dashboard::DashboardConfig {
    crate::dashboard::DashboardConfig::new(
        ORIGIN,
        "Iv1.client",
        "test-client-secret",
        SESSION_SECRET,
    )
    .unwrap()
}

fn repo_grant(repo: RepoRef, permission: Permission) -> RepoGrant {
    RepoGrant {
        user_id: 7,
        installation_id: 1,
        repository_id: 1,
        repo,
        permission,
    }
}

fn rename_event(from: &str, to: &str) -> EventView {
    EventView {
        id: "1".into(),
        at_ms: NOW,
        kind: EventKind::RepositoryRenamed,
        pr: None,
        generation: None,
        source: EventSource::System,
        actor: None,
        request_id: None,
        shas: EventShas::default(),
        detail: serde_json::json!({
            "type": "repository_renamed",
            "from": from,
            "to": to,
        }),
        title: None,
        author: None,
        result: None,
    }
}

fn dashboard(
    permission: Permission,
    paused: bool,
) -> Dashboard<StubBackend, StubGateway, NoAssets> {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let backend = if paused {
        StubBackend::paused(permission).with_raw_state(Some("{\"generation\":0}".into()))
    } else {
        StubBackend::idle(permission)
    };
    let gateway = StubGateway::new()
        .allow(7, "alice", repo.clone(), permission)
        .with_grants(vec![repo_grant(repo, permission)]);
    Dashboard::new(config(), backend, gateway, NoAssets).expect("test config is valid")
}

fn session_cookie(signer: &SessionSigner, csrf: &str) -> String {
    let session = Session {
        user_id: 7,
        login: "alice".into(),
        csrf_token: csrf.into(),
        expires_at_ms: NOW + 60_000,
    };
    signer.issue(&session)
}

fn request(method: &str, path: &str, session: Option<(&str, &str)>) -> Request {
    request_for(7, method, path, session)
}

fn request_for(user_id: u64, method: &str, path: &str, session: Option<(&str, &str)>) -> Request {
    let mut request = Request::new(method, path);
    if let Some((login, csrf)) = session {
        let signer = SessionSigner::new(SESSION_SECRET).unwrap();
        let cookie = SessionSigner::issue(
            &signer,
            &Session {
                user_id,
                login: login.into(),
                csrf_token: csrf.into(),
                expires_at_ms: NOW + 60_000,
            },
        );
        request = request.with_header("cookie", format!("mergespan_session={cookie}"));
    }
    request
}

fn post(method_path: &str, session: (&str, &str), csrf: &str, origin: &str) -> Request {
    request("POST", method_path, Some(session))
        .with_header(crate::dashboard::csrf::CSRF_HEADER_NAME, csrf)
        .with_header("origin", origin)
        .with_header(crate::dashboard::csrf::REQUEST_ID_HEADER_NAME, "req-1")
}

fn json(response: &crate::dashboard::http::Response) -> serde_json::Value {
    serde_json::from_slice(&response.body).expect("JSON error/response")
}

#[test]
fn unauthenticated_api_is_401_for_known_and_unknown_paths() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    for path in [
        "/api/v1/me",
        "/api/v1/nope",
        "/api/v1/repos/acme/demo/state",
    ] {
        let response = block_on(dashboard.handle(request("GET", path, None), NOW, &entropy));
        assert_eq!(response.status, 401, "{path}");
        assert_eq!(json(&response)["error"]["code"], "unauthorized");
    }
}

#[test]
fn read_user_post_is_403_and_write_user_resume_is_403() {
    let dashboard = dashboard(Permission::Read, true);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        post(
            "/api/v1/repos/acme/demo/reconcile",
            ("alice", "csrf"),
            "csrf",
            ORIGIN,
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 403);
    assert_eq!(json(&response)["error"]["code"], "forbidden");
}

#[test]
fn admin_resume_is_409_when_not_paused_and_202_when_paused() {
    let idle = dashboard(Permission::Admin, false);
    let paused = dashboard(Permission::Admin, true);
    let entropy = CounterEntropy::new();
    let body = br#"{"pr":127,"acknowledged":true}"#.to_vec();

    let mut request_idle = post(
        "/api/v1/repos/acme/demo/resume",
        ("alice", "csrf"),
        "csrf",
        ORIGIN,
    );
    request_idle.body = body.clone();
    request_idle.set_header("content-type", "application/json");
    let response = block_on(idle.handle(request_idle, NOW, &entropy));
    assert_eq!(response.status, 409);
    assert_eq!(json(&response)["error"]["code"], "conflict");

    let mut request_paused = post(
        "/api/v1/repos/acme/demo/resume",
        ("alice", "csrf"),
        "csrf",
        ORIGIN,
    );
    request_paused.body = body;
    request_paused.set_header("content-type", "application/json");
    let response = block_on(paused.handle(request_paused, NOW, &entropy));
    assert_eq!(response.status, 202);
    assert_eq!(json(&response)["request_id"], "req-1");
}

#[test]
fn typed_admission_conflicts_are_409_with_distinct_static_messages() {
    let cases = [
        (
            ConflictReason::DraftPullRequest,
            "draft_pull_request",
            "the pull request is a draft and cannot be queued",
        ),
        (
            ConflictReason::PullRequestClosed,
            "pull_request_closed",
            "the pull request is closed or merged and cannot be queued",
        ),
        (
            ConflictReason::BaseMismatch,
            "base_mismatch",
            "the pull request targets a different base branch",
        ),
        (
            ConflictReason::ForkNotSupported,
            "fork_not_supported",
            "pull requests from forks are not supported",
        ),
        (
            ConflictReason::NotInitialized,
            "not_initialized",
            "MergeSpan has not received any events for this repository yet. Try Reconcile first.",
        ),
    ];
    for (reason, reason_code, message) in cases {
        let response = super::backend_error_response(BackendError::ConflictWith(reason));
        assert_eq!(response.status, 409);
        let body = json(&response);
        assert_eq!(body["error"]["code"], "conflict");
        assert_eq!(body["error"]["reason_code"], reason_code);
        assert_eq!(body["error"]["message"], message);
    }

    let response = super::backend_error_response(BackendError::Conflict);
    assert_eq!(response.status, 409);
    let body = json(&response);
    assert_eq!(body["error"]["code"], "conflict");
    assert!(body["error"]["reason_code"].is_null());
    assert_eq!(
        body["error"]["message"],
        "the current state does not allow this action"
    );
}

#[test]
fn resume_requires_the_exact_contract_body() {
    let dashboard = dashboard(Permission::Admin, true);
    let entropy = CounterEntropy::new();
    for body in [
        br#"{"pr":127}"#.to_vec(),
        br#"{"pr":0,"acknowledged":true}"#.to_vec(),
        br#"{"pr":127,"acknowledged":false}"#.to_vec(),
        b"not json".to_vec(),
    ] {
        let mut request = post(
            "/api/v1/repos/acme/demo/resume",
            ("alice", "csrf"),
            "csrf",
            ORIGIN,
        );
        request.body = body;
        let response = block_on(dashboard.handle(request, NOW, &entropy));
        assert_eq!(response.status, 400);
    }
}

#[test]
fn missing_or_mismatched_csrf_is_403() {
    let dashboard = dashboard(Permission::Admin, true);
    let entropy = CounterEntropy::new();

    let missing = request(
        "POST",
        "/api/v1/repos/acme/demo/reconcile",
        Some(("alice", "csrf")),
    )
    .with_header("origin", ORIGIN);
    let response = block_on(dashboard.handle(missing, NOW, &entropy));
    assert_eq!(response.status, 403);
    assert_eq!(json(&response)["error"]["code"], "csrf_invalid");

    let wrong = post(
        "/api/v1/repos/acme/demo/reconcile",
        ("alice", "csrf"),
        "other",
        ORIGIN,
    );
    let response = block_on(dashboard.handle(wrong, NOW, &entropy));
    assert_eq!(response.status, 403);
}

#[test]
fn missing_or_mismatched_origin_is_403() {
    let dashboard = dashboard(Permission::Admin, true);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        post(
            "/api/v1/repos/acme/demo/reconcile",
            ("alice", "csrf"),
            "csrf",
            "https://evil.example.com",
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 403);
    assert_eq!(json(&response)["error"]["code"], "origin_invalid");

    let mut request = post(
        "/api/v1/repos/acme/demo/reconcile",
        ("alice", "csrf"),
        "csrf",
        ORIGIN,
    );
    request.headers.retain(|(name, _)| name != "origin");
    let response = block_on(dashboard.handle(request, NOW, &entropy));
    assert_eq!(response.status, 403);
}

#[test]
fn missing_request_id_is_400() {
    let dashboard = dashboard(Permission::Admin, true);
    let entropy = CounterEntropy::new();
    let mut request = post(
        "/api/v1/repos/acme/demo/reconcile",
        ("alice", "csrf"),
        "csrf",
        ORIGIN,
    );
    request
        .headers
        .retain(|(name, _)| name != "x-mergespan-request-id");
    let response = block_on(dashboard.handle(request, NOW, &entropy));
    assert_eq!(response.status, 400);
}

#[test]
fn repository_without_permission_is_404() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/other/state",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 404);
    assert_eq!(json(&response)["error"]["code"], "not_found");
}

#[test]
fn state_and_events_read_paths_work_for_read_users() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/state",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    assert_eq!(json(&response)["permission"], "read");
    assert_eq!(json(&response)["status"], "idle");

    let response = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/events?limit=10&kinds=paused",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    assert!(json(&response)["events"].is_array());

    let response = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/events?limit=101",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 400);

    // SHA-1 repositories use 40-hex commit IDs, SHA-256 repositories 64.
    for (q, status) in [
        ("abcdef1".to_owned(), 200),
        ("a".repeat(40), 200),
        ("b".repeat(64), 200),
        ("c".repeat(65), 400),
    ] {
        let response = block_on(dashboard.handle(
            request(
                "GET",
                &format!("/api/v1/repos/acme/demo/events?q={q}"),
                Some(("alice", "csrf")),
            ),
            NOW,
            &entropy,
        ));
        assert_eq!(response.status, status, "q has {} characters", q.len());
    }
}

#[test]
fn state_json_requires_write_and_absent_snapshot_is_404() {
    let read = dashboard(Permission::Read, false);
    let write = dashboard(Permission::Write, false);
    let entropy = CounterEntropy::new();
    let cookie = session_cookie(&SessionSigner::new(SESSION_SECRET).unwrap(), "csrf");

    let read_request = Request::new("GET", "/api/v1/repos/acme/demo/diagnostics/state.json")
        .with_header("cookie", format!("mergespan_session={cookie}"));
    let response = block_on(read.handle(read_request, NOW, &entropy));
    assert_eq!(response.status, 403);

    let write_request = Request::new("GET", "/api/v1/repos/acme/demo/diagnostics/state.json")
        .with_header("cookie", format!("mergespan_session={cookie}"));
    let response = block_on(write.handle(write_request, NOW, &entropy));
    assert_eq!(response.status, 404);
    assert_eq!(json(&response)["error"]["code"], "snapshot_not_found");
}

#[test]
fn session_expiry_is_401() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let mut request = request("GET", "/api/v1/me", Some(("alice", "csrf")));
    // Replace the freshly issued cookie with a session that expired one ms
    // before the request time.
    let signer = SessionSigner::new(SESSION_SECRET).unwrap();
    let expired = signer.issue(&Session {
        user_id: 7,
        login: "alice".into(),
        csrf_token: "csrf".into(),
        expires_at_ms: NOW,
    });
    request.headers.retain(|(name, _)| name != "cookie");
    request = request.with_header("cookie", format!("mergespan_session={expired}"));
    let response = block_on(dashboard.handle(request, NOW, &entropy));
    assert_eq!(response.status, 401);
    assert_eq!(json(&response)["error"]["code"], "unauthorized");
}

#[test]
fn login_redirects_and_callback_issues_httponly_secure_session() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(Request::new("GET", "/auth/login"), NOW, &entropy));
    assert_eq!(response.status, 302);
    let location = response.header("location").unwrap();
    assert!(location.starts_with("https://github.com/login/oauth/authorize?"));
    assert!(location.contains("redirect_uri=https%3A%2F%2Fdashboard.example.com%2Fauth%2Fcallback"));
    let set_cookie = response.header("set-cookie").unwrap();
    assert!(set_cookie.contains("mergespan_oauth_state="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("Secure"));
    assert!(set_cookie.contains("SameSite=Lax"));
    let cookie_token = set_cookie
        .split(';')
        .next()
        .unwrap()
        .split_once('=')
        .unwrap()
        .1;
    let state = location
        .split_once("state=")
        .unwrap()
        .1
        .split('&')
        .next()
        .unwrap();

    let response = block_on(
        dashboard.handle(
            Request::new("GET", "/auth/callback")
                .with_header("cookie", format!("mergespan_oauth_state={cookie_token}"))
                .with_header("x-test", "callback")
                .tap_query(&format!("code=valid-code&state={state}")),
            NOW,
            &entropy,
        ),
    );
    assert_eq!(
        response.status,
        302,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    assert_eq!(response.header("location"), Some("/"));
    let cookies: Vec<&str> = response
        .headers
        .iter()
        .filter(|(name, _)| name == "set-cookie")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(cookies.len(), 2);
    assert!(cookies
        .iter()
        .any(|cookie| cookie.starts_with("mergespan_session=")));
    assert!(cookies
        .iter()
        .any(|cookie| cookie.starts_with("mergespan_oauth_state=;")));
    for cookie in cookies {
        assert!(cookie.contains("; Secure"), "{cookie}");
        assert!(cookie.contains("HttpOnly"), "{cookie}");
        assert!(cookie.contains("SameSite=Lax"), "{cookie}");
    }
}

trait TapQuery {
    fn tap_query(self, query: &str) -> Self;
}

impl TapQuery for Request {
    fn tap_query(mut self, query: &str) -> Self {
        self.query = Some(query.to_owned());
        self
    }
}

#[test]
fn callback_with_bad_or_mismatched_state_is_400() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        Request::new("GET", "/auth/callback").tap_query("code=valid-code&state=forged"),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 400);
    assert_eq!(json(&response)["error"]["code"], "invalid_state");
}

#[test]
fn logout_clears_session_and_requires_csrf() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let cookie = session_cookie(&SessionSigner::new(SESSION_SECRET).unwrap(), "csrf");
    let request = Request::new("POST", "/auth/logout")
        .with_header("cookie", format!("mergespan_session={cookie}"))
        .with_header("origin", ORIGIN)
        .with_header(crate::dashboard::csrf::CSRF_HEADER_NAME, "csrf");
    let response = block_on(dashboard.handle(request, NOW, &entropy));
    assert_eq!(response.status, 204);
    assert!(response.body.is_empty(), "a 204 must have no body");
    let cleared = response.header("set-cookie").unwrap();
    assert!(cleared.contains("Max-Age=0"));
    assert!(cleared.contains("; Secure"), "{cleared}");

    let missing = Request::new("POST", "/auth/logout")
        .with_header("cookie", format!("mergespan_session={cookie}"))
        .with_header("origin", ORIGIN);
    let response = block_on(dashboard.handle(missing, NOW, &entropy));
    assert_eq!(response.status, 403);
}

#[test]
fn cacheable_read_requests_reuse_any_grant_level_for_60_seconds_then_recheck() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let entropy = CounterEntropy::new();
    let signer = SessionSigner::new(SESSION_SECRET).unwrap();
    let cookie = signer.issue(&Session {
        user_id: 7,
        login: "alice".into(),
        csrf_token: "csrf".into(),
        expires_at_ms: NOW + 120_000,
    });
    let state_request = || {
        Request::new("GET", "/api/v1/repos/acme/demo/state")
            .with_header("cookie", format!("mergespan_session={cookie}"))
    };
    for permission in [Permission::Read, Permission::Write, Permission::Admin] {
        let gateway = StubGateway::new().allow(7, "alice", repo.clone(), permission);
        let backend = StubBackend::idle(permission);
        let dashboard = Dashboard::new(config(), backend, gateway, NoAssets).unwrap();

        let response = block_on(dashboard.handle(state_request(), NOW, &entropy));
        assert_eq!(response.status, 200, "{permission:?}");
        assert_eq!(json(&response)["permission"], permission.as_str());
        assert_eq!(dashboard.gateway.permission_calls(), 1, "{permission:?}");

        let response = block_on(dashboard.handle(state_request(), NOW + 1_000, &entropy));
        assert_eq!(response.status, 200, "{permission:?}");
        assert_eq!(json(&response)["permission"], permission.as_str());
        assert_eq!(
            dashboard.gateway.permission_calls(),
            1,
            "a {permission:?} grant must be reused inside the cache window"
        );

        let response = block_on(dashboard.handle(
            state_request(),
            NOW + crate::dashboard::READ_PERMISSION_CACHE_MS + 1,
            &entropy,
        ));
        assert_eq!(response.status, 200, "{permission:?}");
        assert_eq!(
            dashboard.gateway.permission_calls(),
            2,
            "a {permission:?} grant must be rechecked after the cache window"
        );
    }
}

#[test]
fn signed_numeric_id_must_match_the_gateway_identity_before_a_grant_or_cache() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new().allow(7, "alice", repo, Permission::Read);
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();

    // The same login is presented, but the signed numeric subject is another
    // account. A login match alone must not grant access or populate the cache.
    for _ in 0..2 {
        let response = block_on(dashboard.handle(
            request_for(
                8,
                "GET",
                "/api/v1/repos/acme/demo/state",
                Some(("alice", "csrf")),
            ),
            NOW,
            &entropy,
        ));
        assert_eq!(response.status, 404);
        assert_eq!(json(&response)["error"]["code"], "not_found");
    }
    assert_eq!(dashboard.gateway.permission_calls(), 2);

    let response = block_on(dashboard.handle(
        request_for(
            7,
            "GET",
            "/api/v1/repos/acme/demo/state",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    assert_eq!(json(&response)["permission"], "read");
}

#[test]
fn a_login_that_no_longer_resolves_to_the_signed_id_fails_closed() {
    // The signed session still says alice/id 7, but the login has moved on
    // (renamed or recycled). The gateway reports NotFound, so the request is
    // 404 and nothing is cached.
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new()
        .allow(7, "alice", repo.clone(), Permission::Read)
        .with_grants(vec![repo_grant(repo, Permission::Read)]);
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();

    for _ in 0..2 {
        let response = block_on(dashboard.handle(
            request_for(
                7,
                "GET",
                "/api/v1/repos/acme/demo/state",
                Some(("alice-renamed", "csrf")),
            ),
            NOW,
            &entropy,
        ));
        assert_eq!(response.status, 404);
        assert_eq!(json(&response)["error"]["code"], "not_found");
    }
    assert_eq!(dashboard.gateway.permission_calls(), 2);

    let response = block_on(dashboard.handle(
        request_for(7, "GET", "/api/v1/repos", Some(("alice-renamed", "csrf"))),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    assert!(json(&response).as_array().unwrap().is_empty());
}

#[test]
fn repo_listing_uses_the_signed_numeric_id_not_only_the_login() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new()
        .allow(7, "alice", repo.clone(), Permission::Read)
        .with_grants(vec![repo_grant(repo, Permission::Read)]);
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();

    let response = block_on(dashboard.handle(
        request_for(8, "GET", "/api/v1/repos", Some(("alice", "csrf"))),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    assert_eq!(json(&response).as_array().unwrap().len(), 0);

    let response = block_on(dashboard.handle(
        request_for(7, "GET", "/api/v1/repos", Some(("alice", "csrf"))),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    assert_eq!(json(&response).as_array().unwrap().len(), 1);
}

#[test]
fn fresh_requests_do_not_populate_the_cache() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let dashboard = dashboard(Permission::Write, true);
    let entropy = CounterEntropy::new();
    let cookie = session_cookie(&SessionSigner::new(SESSION_SECRET).unwrap(), "csrf");
    let state_request = || {
        Request::new("GET", "/api/v1/repos/acme/demo/state")
            .with_header("cookie", format!("mergespan_session={cookie}"))
    };
    let state_json_request = || {
        Request::new("GET", "/api/v1/repos/acme/demo/diagnostics/state.json")
            .with_header("cookie", format!("mergespan_session={cookie}"))
    };

    // A fresh request with an empty cache must not populate it.
    let response = block_on(dashboard.handle(state_json_request(), NOW, &entropy));
    assert_eq!(response.status, 200);
    assert_eq!(dashboard.gateway.permission_calls(), 1);

    // The next cacheable read must observe the current grant, not the one the
    // fresh request saw.
    dashboard
        .gateway
        .clone()
        .allow(7, "alice", repo, Permission::Read);
    let response = block_on(dashboard.handle(state_request(), NOW + 1_000, &entropy));
    assert_eq!(response.status, 200);
    assert_eq!(json(&response)["permission"], "read");
    assert_eq!(
        dashboard.gateway.permission_calls(),
        2,
        "the fresh lookup must not have seeded the cache with write"
    );
}

#[test]
fn fresh_requests_ignore_cached_grants_and_recheck_current_state() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let dashboard = dashboard(Permission::Admin, true);
    let entropy = CounterEntropy::new();
    let cookie = session_cookie(&SessionSigner::new(SESSION_SECRET).unwrap(), "csrf");
    let state_request = || {
        Request::new("GET", "/api/v1/repos/acme/demo/state")
            .with_header("cookie", format!("mergespan_session={cookie}"))
    };
    let state_json_request = || {
        Request::new("GET", "/api/v1/repos/acme/demo/diagnostics/state.json")
            .with_header("cookie", format!("mergespan_session={cookie}"))
    };

    // Cache an admin grant through a cacheable read request.
    let response = block_on(dashboard.handle(state_request(), NOW, &entropy));
    assert_eq!(response.status, 200);
    assert_eq!(json(&response)["permission"], "admin");
    assert_eq!(dashboard.gateway.permission_calls(), 1);

    // A fresh request ignores the valid cached admin grant and observes the
    // current read grant as a denial.
    dashboard
        .gateway
        .clone()
        .allow(7, "alice", repo.clone(), Permission::Read);
    let response = block_on(dashboard.handle(state_json_request(), NOW + 1_000, &entropy));
    assert_eq!(response.status, 403);
    assert_eq!(dashboard.gateway.permission_calls(), 2);

    // A fresh request also invokes the gateway again when the current grant
    // allows the required level.
    dashboard
        .gateway
        .clone()
        .allow(7, "alice", repo, Permission::Write);
    let response = block_on(dashboard.handle(state_json_request(), NOW + 2_000, &entropy));
    assert_eq!(response.status, 200);
    assert_eq!(dashboard.gateway.permission_calls(), 3);

    // The successful fresh request must not overwrite the cached admin grant.
    let response = block_on(dashboard.handle(state_request(), NOW + 3_000, &entropy));
    assert_eq!(response.status, 200);
    assert_eq!(json(&response)["permission"], "admin");
    assert_eq!(dashboard.gateway.permission_calls(), 3);
}

#[test]
fn security_headers_are_on_every_dashboard_response() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    for response in [
        block_on(dashboard.handle(request("GET", "/api/v1/me", None), NOW, &entropy)),
        block_on(dashboard.handle(Request::new("GET", "/definitely-not-a-page"), NOW, &entropy)),
    ] {
        assert_eq!(
            response.header("content-security-policy"),
            Some("default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")
        );
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(response.header("referrer-policy"), Some("same-origin"));
    }
}

#[test]
fn config_requires_https_even_on_loopback_and_rejects_weak_secrets() {
    for origin in [
        "http://dashboard.example.com",
        "http://127.0.0.1:8080/",
        "http://localhost:3000",
        "https:///missing-host",
    ] {
        assert_eq!(
            crate::dashboard::DashboardConfig::new(origin, "Iv1.client", "secret", SESSION_SECRET)
                .unwrap_err(),
            crate::dashboard::ConfigError::InvalidOrigin,
            "{origin}"
        );
    }
    assert_eq!(
        crate::dashboard::DashboardConfig::new(ORIGIN, "Iv1.client", "secret", [0u8; 31])
            .unwrap_err(),
        crate::dashboard::ConfigError::WeakSessionSecret
    );
}

#[test]
fn actions_forward_the_request_id_for_persistent_backend_idempotency() {
    // The stub backend deliberately does not persist idempotency: task A's
    // durable panel API owns the replay record. The dashboard service must
    // pass the client's request id unchanged.
    let dashboard = dashboard(Permission::Write, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        post(
            "/api/v1/repos/acme/demo/prs/9/urgent",
            ("alice", "csrf"),
            "csrf",
            ORIGIN,
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 202);
    assert_eq!(json(&response)["request_id"], "req-1");
    assert_eq!(dashboard.backend.actions().len(), 1);
    assert_eq!(dashboard.backend.actions()[0].request_id, "req-1");
    assert_eq!(
        dashboard.backend.actions()[0].action,
        PanelAction::Urgent { pr: 9 }
    );
}

#[test]
fn no_snapshot_repository_is_idle_not_404() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/state",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    let value = json(&response);
    assert_eq!(value["status"], "idle");
    assert_eq!(value["paused"], serde_json::Value::Null);
    assert_eq!(value["queue"].as_array().unwrap().len(), 0);
    assert_eq!(value["last_reconcile_at_ms"], serde_json::Value::Null);
}

#[test]
fn diagnostics_has_zero_counters_for_empty_backend() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/diagnostics",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    let value = json(&response);
    assert_eq!(value["deliveries"].as_array().unwrap().len(), 0);
    assert_eq!(value["outbox"].as_array().unwrap().len(), 0);
    assert_eq!(value["snapshot"]["generation"], 0);
}

#[test]
fn diagnostics_reports_cached_setup_warnings_on_cold_call() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let warning = ConfigWarning {
        field: "requird_checks".into(),
        suggestion: Some("required_checks".into()),
    };
    let gateway = StubGateway::new()
        .allow(7, "alice", repo.clone(), Permission::Read)
        .with_grants(vec![repo_grant(repo, Permission::Read)])
        .with_setup_checks(vec![SetupCheck::new(
            "repository_config",
            "Base configuration",
            PASSED,
            "valid",
            "none",
        )
        .with_warnings(vec![warning.clone()])]);
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway.clone(),
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();

    let first = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/diagnostics",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(first.status, 200);
    let fields = json(&first)["ignored_fields"].clone();
    assert_eq!(fields[0]["field"], "requird_checks");
    assert_eq!(fields[0]["suggestion"], "required_checks");
    assert_eq!(
        gateway.setup_calls(),
        1,
        "cold diagnostics performs one setup read"
    );

    let second = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/diagnostics",
            Some(("alice", "csrf")),
        ),
        NOW + 1_000,
        &entropy,
    ));
    assert_eq!(second.status, 200);
    let fields = json(&second)["ignored_fields"].clone();
    assert_eq!(fields[0]["field"], "requird_checks");
    assert_eq!(
        gateway.setup_calls(),
        1,
        "warm diagnostics reuses the cache"
    );
}

#[test]
fn diagnostics_reports_build_metadata_for_initialized_and_uninitialized_repositories() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new()
        .allow(7, "alice", repo.clone(), Permission::Read)
        .with_grants(vec![repo_grant(repo, Permission::Read)]);
    let entropy = CounterEntropy::new();

    for missing in [false, true] {
        let backend = if missing {
            StubBackend::missing(Permission::Read)
        } else {
            StubBackend::idle(Permission::Read)
        };
        let dashboard = Dashboard::new(config(), backend, gateway.clone(), NoAssets).unwrap();
        let response = block_on(dashboard.handle(
            request(
                "GET",
                "/api/v1/repos/acme/demo/diagnostics",
                Some(("alice", "csrf")),
            ),
            NOW,
            &entropy,
        ));
        assert_eq!(response.status, 200, "missing={missing}");
        let value = json(&response);
        assert_eq!(
            value["version"],
            env!("CARGO_PKG_VERSION"),
            "missing={missing}"
        );
        let commit = value["commit"]
            .as_str()
            .unwrap_or_else(|| panic!("commit must be a string when missing={missing}"));
        assert_eq!(commit, crate::build_info::GIT_COMMIT, "missing={missing}");
        assert!(
            commit == "unknown"
                || (matches!(commit.len(), 40 | 64)
                    && commit.bytes().all(|byte| byte.is_ascii_hexdigit())),
            "commit must be a full lowercase Git SHA or unknown, got {commit:?}"
        );
    }
}

#[test]
fn page_and_asset_fallbacks_work_without_task_b_assets() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let page = block_on(dashboard.handle(Request::new("GET", "/"), NOW, &entropy));
    assert_eq!(page.status, 200);
    assert_eq!(
        page.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    let asset = block_on(dashboard.handle(Request::new("GET", "/app.css"), NOW, &entropy));
    assert_eq!(asset.status, 404);
}

struct TestAssets;

impl StaticAssets for TestAssets {
    fn get(&self, path: &str) -> Option<Asset> {
        match path {
            "/acme/app.js" => Some(Asset {
                body: b"console.log('asset');",
                content_type: "text/javascript",
            }),
            _ => None,
        }
    }

    fn index(&self) -> Option<Asset> {
        Some(Asset {
            body: b"<!doctype html><title>spa</title>",
            content_type: "text/html; charset=utf-8",
        })
    }
}

#[test]
fn dotted_repo_page_paths_fall_back_but_exact_assets_win() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new().allow(7, "alice", repo, Permission::Read);
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        TestAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();

    // A valid repository name with a dot is an SPA page, not a missing asset.
    let page = block_on(dashboard.handle(Request::new("GET", "/acme/client.js"), NOW, &entropy));
    assert_eq!(page.status, 200);
    assert_eq!(
        page.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(page.body, b"<!doctype html><title>spa</title>");

    // The same shape still serves a real embedded file when one exists.
    let asset = block_on(dashboard.handle(Request::new("GET", "/acme/app.js"), NOW, &entropy));
    assert_eq!(asset.status, 200);
    assert_eq!(asset.header("content-type"), Some("text/javascript"));
    assert_eq!(asset.body, b"console.log('asset');");

    // Reserved asset namespaces never fall back to the SPA document.
    let missing =
        block_on(dashboard.handle(Request::new("GET", "/assets/missing.js"), NOW, &entropy));
    assert_eq!(missing.status, 404);
}

#[test]
fn unknown_api_after_login_is_404_not_401() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request("GET", "/api/v1/nope", Some(("alice", "csrf"))),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 404);
}

#[test]
fn me_returns_login_and_csrf_token() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request("GET", "/api/v1/me", Some(("alice", "csrf-123"))),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    let value = json(&response);
    assert_eq!(value["login"], "alice");
    assert_eq!(value["csrf_token"], "csrf-123");
}

#[test]
fn repos_returns_only_grants_the_gateway_reports() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new()
        .allow(7, "alice", repo.clone(), Permission::Read)
        .with_grants(vec![
            repo_grant(repo.clone(), Permission::Read),
            repo_grant(RepoRef::new("acme", "private"), Permission::Read),
        ]);
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request("GET", "/api/v1/repos", Some(("alice", "csrf"))),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    let value = json(&response);
    let repos = value.as_array().unwrap();
    assert_eq!(
        repos.len(),
        1,
        "unlisted/no-permission repo must not appear"
    );
    assert_eq!(repos[0]["repo"], "demo");
    assert_eq!(repos[0]["permission"], "read");
}

#[test]
fn page_paths_do_not_serve_api_or_auth() {
    // `/auth/unknown` and `/api/other` are not pages; they must 404 rather
    // than returning index.html.
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    for path in ["/auth/unknown", "/api/other"] {
        let response = block_on(dashboard.handle(Request::new("GET", path), NOW, &entropy));
        assert_eq!(response.status, 404, "{path}");
    }
}

#[test]
fn session_cookie_with_missing_login_is_rejected() {
    let signer = SessionSigner::new(SESSION_SECRET).unwrap();
    let token = signer.issue(&Session {
        user_id: 1,
        login: String::new(),
        csrf_token: "csrf".into(),
        expires_at_ms: NOW + 1,
    });
    assert!(signer.verify(&token, NOW).is_err());
}

#[test]
fn write_user_resume_is_403() {
    let dashboard = dashboard(Permission::Write, true);
    let entropy = CounterEntropy::new();
    let mut request = post(
        "/api/v1/repos/acme/demo/resume",
        ("alice", "csrf"),
        "csrf",
        ORIGIN,
    );
    request.body = br#"{"pr":127,"acknowledged":true}"#.to_vec();
    let response = block_on(dashboard.handle(request, NOW, &entropy));
    assert_eq!(response.status, 403);
    assert!(dashboard.backend.actions().is_empty());
}

#[test]
fn admin_state_json_returns_the_raw_snapshot() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new().allow(7, "alice", repo, Permission::Admin);
    let backend =
        StubBackend::idle(Permission::Admin).with_raw_state(Some("{\"generation\":7}".into()));
    let dashboard = Dashboard::new(config(), backend, gateway, NoAssets).unwrap();
    let entropy = CounterEntropy::new();
    let cookie = session_cookie(&SessionSigner::new(SESSION_SECRET).unwrap(), "csrf");
    let response = block_on(
        dashboard.handle(
            Request::new("GET", "/api/v1/repos/acme/demo/diagnostics/state.json")
                .with_header("cookie", format!("mergespan_session={cookie}")),
            NOW,
            &entropy,
        ),
    );
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"{\"generation\":7}");
    assert_eq!(response.header("content-type"), Some("application/json"));
}

#[test]
fn callback_rejects_a_valid_cookie_with_a_different_state() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(Request::new("GET", "/auth/login"), NOW, &entropy));
    let login = response.header("set-cookie").unwrap().to_owned();
    let cookie_token = login.split(';').next().unwrap().split_once('=').unwrap().1;
    let response = block_on(
        dashboard.handle(
            Request::new("GET", "/auth/callback")
                .tap_query("code=valid-code&state=different-state")
                .with_header("cookie", format!("mergespan_oauth_state={cookie_token}")),
            NOW,
            &entropy,
        ),
    );
    assert_eq!(response.status, 400);
    assert_eq!(json(&response)["error"]["code"], "invalid_state");
    assert_eq!(dashboard.gateway.exchange_calls(), 0);
}

#[test]
fn config_normalises_the_default_https_port() {
    let config = crate::dashboard::DashboardConfig::new(
        "https://dashboard.example.com:443/",
        "Iv1.client",
        "secret",
        SESSION_SECRET,
    )
    .unwrap();
    assert_eq!(config.origin(), "https://dashboard.example.com");
    assert_eq!(
        config.callback_url(),
        "https://dashboard.example.com/auth/callback"
    );
}

#[test]
fn a_grant_for_a_different_canonical_slug_is_rejected_before_relay() {
    let requested = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new().override_grant(
        requested,
        repo_grant(RepoRef::new("acme", "renamed"), Permission::Read),
    );
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/state",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 404);
    assert_eq!(json(&response)["error"]["code"], "not_found");
}

#[test]
fn a_denied_candidate_page_returns_a_link_and_the_next_page() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new().with_pages(vec![
        crate::dashboard::gateway::RepoPage {
            grants: Vec::new(),
            next_cursor: Some("1".into()),
        },
        crate::dashboard::gateway::RepoPage {
            grants: vec![repo_grant(repo, Permission::Read)],
            next_cursor: None,
        },
    ]);
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();

    let response = block_on(dashboard.handle(
        request("GET", "/api/v1/repos", Some(("alice", "csrf"))),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    assert!(json(&response).as_array().unwrap().is_empty());
    let link = response.header("link").expect("next page link");
    assert!(link.starts_with("</api/v1/repos?cursor="), "{link}");
    assert!(link.ends_with(">; rel=\"next\""), "{link}");
    let cursor = link
        .strip_prefix("</api/v1/repos?cursor=")
        .unwrap()
        .strip_suffix(">; rel=\"next\"")
        .unwrap();

    let response = block_on(dashboard.handle(
        request(
            "GET",
            &format!("/api/v1/repos?cursor={cursor}"),
            Some(("alice", "csrf")),
        ),
        NOW + 1,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    let repos = json(&response);
    assert_eq!(repos.as_array().unwrap().len(), 1);
    assert_eq!(repos[0]["repo"], "demo");
    assert!(response.header("link").is_none());

    let response = block_on(dashboard.handle(
        request_for(
            8,
            "GET",
            &format!("/api/v1/repos?cursor={cursor}"),
            Some(("alice", "csrf")),
        ),
        NOW + 1,
        &entropy,
    ));
    assert_eq!(response.status, 400);
    assert_eq!(json(&response)["error"]["code"], "invalid_cursor");
}

#[test]
fn a_near_limit_adapter_cursor_round_trips_without_losing_the_next_page() {
    let state = format!(
        "{}{}",
        "x".repeat(MAX_REPOSITORY_CURSOR_STATE_BYTES - 1),
        "1"
    );
    assert_eq!(state.len(), MAX_REPOSITORY_CURSOR_STATE_BYTES);
    let gateway = LongCursorGateway {
        first_cursor: state,
        second_page: RepoPage {
            grants: vec![repo_grant(RepoRef::new(REPO.0, REPO.1), Permission::Read)],
            next_cursor: None,
        },
    };
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();

    let response = block_on(dashboard.handle(
        request("GET", "/api/v1/repos", Some(("alice", "csrf"))),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    assert!(json(&response).as_array().unwrap().is_empty());
    let link = response.header("link").expect("next page link");
    let cursor = link
        .strip_prefix("</api/v1/repos?cursor=")
        .unwrap()
        .strip_suffix(">; rel=\"next\"")
        .unwrap();
    assert!(
        cursor.len() <= MAX_REPOSITORY_CURSOR_BYTES,
        "{} > {}",
        cursor.len(),
        MAX_REPOSITORY_CURSOR_BYTES
    );

    let response = block_on(dashboard.handle(
        request(
            "GET",
            &format!("/api/v1/repos?cursor={cursor}"),
            Some(("alice", "csrf")),
        ),
        NOW + 1,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    let repos = json(&response);
    assert_eq!(
        repos.as_array().unwrap().len(),
        1,
        "the next page is not lost"
    );
    assert_eq!(repos[0]["repo"], "demo");
    assert!(response.header("link").is_none());

    let response = block_on(dashboard.handle(
        request_for(
            8,
            "GET",
            &format!("/api/v1/repos?cursor={cursor}"),
            Some(("alice", "csrf")),
        ),
        NOW + 1,
        &entropy,
    ));
    assert_eq!(response.status, 400);
    assert_eq!(json(&response)["error"]["code"], "invalid_cursor");
}

#[test]
fn an_oversized_adapter_cursor_is_rejected_instead_of_emitted() {
    let gateway = LongCursorGateway {
        first_cursor: "x".repeat(MAX_REPOSITORY_CURSOR_STATE_BYTES + 1),
        second_page: RepoPage {
            grants: Vec::new(),
            next_cursor: None,
        },
    };
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request("GET", "/api/v1/repos", Some(("alice", "csrf"))),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 502);
    assert_eq!(json(&response)["error"]["code"], "upstream_error");
    assert!(response.header("link").is_none());
}

/// A gateway whose first page advertises an exact adapter continuation.
struct LongCursorGateway {
    first_cursor: String,
    second_page: RepoPage,
}

impl GitHubGateway for LongCursorGateway {
    fn exchange_code<'a>(
        &'a self,
        _: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<UserIdentity, GatewayError>> + Send + 'a>> {
        Box::pin(async { Err(GatewayError::Unauthorized) })
    }

    fn list_repositories<'a>(
        &'a self,
        _: &'a UserIdentity,
        cursor: Option<&'a str>,
        limits: RepoListLimits,
    ) -> Pin<Box<dyn Future<Output = Result<RepoPage, GatewayError>> + Send + 'a>> {
        let first = self.first_cursor.clone();
        let second = self.second_page.clone();
        Box::pin(async move {
            match cursor {
                None => Ok(RepoPage {
                    grants: Vec::new(),
                    next_cursor: Some(first),
                }),
                Some(value) if value == first => {
                    if second.grants.len() > limits.max_grants {
                        return Err(GatewayError::Upstream);
                    }
                    Ok(second)
                }
                Some(_) => Err(GatewayError::Upstream),
            }
        })
    }

    fn grant<'a>(
        &'a self,
        _: &'a UserIdentity,
        _: &'a RepoRef,
    ) -> Pin<Box<dyn Future<Output = Result<RepoGrant, GatewayError>> + Send + 'a>> {
        Box::pin(async { Err(GatewayError::NotFound) })
    }

    fn open_pull_requests<'a>(
        &'a self,
        _: &'a RepoGrant,
        _: &'a str,
        _: usize,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<crate::dashboard::gateway::OpenPull>, GatewayError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[test]
fn missing_backend_snapshot_is_idle_for_reads_but_404_for_raw_state() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new().allow(7, "alice", repo, Permission::Write);
    let dashboard = Dashboard::new(
        config(),
        StubBackend::missing(Permission::Write),
        gateway,
        NoAssets,
    )
    .unwrap();
    let entropy = CounterEntropy::new();
    let cookie = session_cookie(&SessionSigner::new(SESSION_SECRET).unwrap(), "csrf");
    let get = |path: &str| {
        Request::new("GET", path).with_header("cookie", format!("mergespan_session={cookie}"))
    };

    let response = block_on(dashboard.handle(get("/api/v1/repos/acme/demo/state"), NOW, &entropy));
    assert_eq!(response.status, 200);
    assert_eq!(json(&response)["status"], "idle");

    let response = block_on(dashboard.handle(
        get("/api/v1/repos/acme/demo/events?limit=10"),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    assert!(json(&response)["events"].as_array().unwrap().is_empty());

    let response =
        block_on(dashboard.handle(get("/api/v1/repos/acme/demo/prs/7/events"), NOW, &entropy));
    assert_eq!(response.status, 200);
    assert!(json(&response).as_array().unwrap().is_empty());

    let response =
        block_on(dashboard.handle(get("/api/v1/repos/acme/demo/diagnostics"), NOW, &entropy));
    assert_eq!(response.status, 200);
    assert_eq!(json(&response)["snapshot"]["generation"], 0);

    let response = block_on(dashboard.handle(
        get("/api/v1/repos/acme/demo/diagnostics/state.json"),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 404);
    assert_eq!(json(&response)["error"]["code"], "snapshot_not_found");
}

#[test]
fn write_only_add_manual_hold_and_picker_endpoints() {
    let read = dashboard(Permission::Read, false);
    let write = dashboard(Permission::Write, false);
    let entropy = CounterEntropy::new();

    for path in [
        "/api/v1/repos/acme/demo/prs/9/add",
        "/api/v1/repos/acme/demo/pause",
        "/api/v1/repos/acme/demo/unpause",
        "/api/v1/repos/acme/demo/freeze",
        "/api/v1/repos/acme/demo/unfreeze",
    ] {
        let mut request = post(path, ("alice", "csrf"), "csrf", ORIGIN);
        request.body = br#"{"reason":"maintenance"}"#.to_vec();
        let response = block_on(read.handle(request, NOW, &entropy));
        assert_eq!(response.status, 403, "{path}");
    }
    let response = block_on(read.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/open-prs",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 403);

    let mut add = post(
        "/api/v1/repos/acme/demo/prs/9/add",
        ("alice", "csrf"),
        "csrf",
        ORIGIN,
    );
    add.body = br#"{"urgent":true}"#.to_vec();
    let response = block_on(write.handle(add, NOW, &entropy));
    assert_eq!(response.status, 202);
    assert_eq!(
        write.backend.actions().last().unwrap().action,
        PanelAction::Enqueue {
            pr: 9,
            urgent: true
        }
    );

    let mut pause = post(
        "/api/v1/repos/acme/demo/pause",
        ("alice", "csrf"),
        "csrf",
        ORIGIN,
    );
    pause.body = br#"{"reason":"maintenance"}"#.to_vec();
    let response = block_on(write.handle(pause, NOW, &entropy));
    assert_eq!(response.status, 202);
    assert_eq!(
        write.backend.actions().last().unwrap().action,
        PanelAction::Pause {
            reason: "maintenance".into()
        }
    );

    let response = block_on(write.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/open-prs",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
}

#[test]
fn stats_and_setup_are_readable_with_bounded_defaults() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let stats = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/stats",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(stats.status, 200);
    let body = json(&stats);
    assert_eq!(body["coverage"]["state"], "complete");
    assert_eq!(body["window"]["priority"], "all");
    assert!(body.get("definitions").is_some());

    let setup = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/setup",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(setup.status, 200);
    // The default stub gateway returns explicit unknown evidence.
    assert_eq!(json(&setup)["summary"], "unknown");
}

#[test]
fn setup_is_cached_and_manual_refresh_rechecks() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let backend = StubBackend::idle(Permission::Read);
    let gateway = StubGateway::new()
        .allow(7, "alice", repo.clone(), Permission::Read)
        .with_grants(vec![repo_grant(repo.clone(), Permission::Read)])
        .with_setup_checks(vec![SetupCheck::new(
            "app_permissions",
            "App permissions",
            PASSED,
            "observed",
            "none",
        )]);
    let dashboard = Dashboard::new(config(), backend, gateway.clone(), NoAssets).unwrap();
    let entropy = CounterEntropy::new();
    let first = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/setup",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(first.status, 200);
    assert_eq!(json(&first)["summary"], "passed");
    assert_eq!(json(&first)["cached"], false);
    assert_eq!(gateway.setup_calls(), 1);

    let cached = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/setup",
            Some(("alice", "csrf")),
        ),
        NOW + 1_000,
        &entropy,
    ));
    assert_eq!(json(&cached)["cached"], true);
    assert_eq!(gateway.setup_calls(), 1);

    let refreshed = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/setup?refresh=1",
            Some(("alice", "csrf")),
        ),
        NOW + 2_000,
        &entropy,
    ));
    assert_eq!(json(&refreshed)["cached"], false);
    assert_eq!(gateway.setup_calls(), 2);

    let failed = SetupCheck::new("manual_controls", "Manual controls", FAILED, "set", "clear");
    let gateway = StubGateway::new()
        .allow(7, "alice", repo.clone(), Permission::Read)
        .with_grants(vec![repo_grant(repo, Permission::Read)])
        .with_setup_checks(vec![
            SetupCheck::new(
                "app_permissions",
                "App permissions",
                PASSED,
                "observed",
                "none",
            ),
            failed,
        ]);
    let dashboard = Dashboard::new(
        config(),
        StubBackend::idle(Permission::Read),
        gateway,
        NoAssets,
    )
    .unwrap();
    let response = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/setup",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(json(&response)["summary"], "failed");
}

#[test]
fn unknown_or_expired_event_id_is_404_after_read_permission() {
    let dashboard = dashboard(Permission::Read, false);
    let entropy = CounterEntropy::new();
    let response = block_on(dashboard.handle(
        request(
            "GET",
            "/api/v1/repos/acme/demo/events/999999",
            Some(("alice", "csrf")),
        ),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 404);
    assert_eq!(json(&response)["error"]["code"], "not_found");
}

#[test]
fn activity_accepts_and_filters_a_repository_renamed_row() {
    let repo = RepoRef::new(REPO.0, REPO.1);
    let gateway = StubGateway::new().allow(7, "alice", repo, Permission::Read);
    let backend = StubBackend::idle(Permission::Read)
        .with_events(vec![rename_event("acme/demo", "acme/demo")]);
    let dashboard = Dashboard::new(config(), backend, gateway, NoAssets).unwrap();
    let entropy = CounterEntropy::new();
    let cookie = session_cookie(&SessionSigner::new(SESSION_SECRET).unwrap(), "csrf");
    let get = |path: &str| {
        Request::new("GET", path).with_header("cookie", format!("mergespan_session={cookie}"))
    };

    let response = block_on(dashboard.handle(
        get("/api/v1/repos/acme/demo/events?kinds=repository_renamed"),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 200);
    let body = json(&response);
    assert_eq!(body["events"][0]["kind"], "repository_renamed");
    assert_eq!(body["events"][0]["detail"]["from"], "acme/demo");
    assert_eq!(body["events"][0]["detail"]["to"], "acme/demo");

    let response = block_on(dashboard.handle(
        get("/api/v1/repos/acme/demo/events?kinds=repository_renamed,not_a_kind"),
        NOW,
        &entropy,
    ));
    assert_eq!(response.status, 400);
    assert_eq!(json(&response)["error"]["code"], "invalid_request");
}
