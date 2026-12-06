mod common;

use std::collections::BTreeMap;

use base64::Engine as _;
use common::{MockTransport, block_on, client, empty_response, header, json_response};
use mergespan_github::{
    ApiErrorKind, Auth, CheckConclusion, CheckRunIdentity, CheckRunUpsert, CheckStatus,
    CreateCheckRun, CreateInstallationTokenRequest, Error, InstallationTokenPresence, MergeOutcome,
    MergePullRequest, PermissionLevel, Repo, RepositoryInstallationLookup, SquashExpectation,
    SquashReconciliation, plan_check_run_upsert,
};
use serde_json::{Value, json};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const D: &str = "dddddddddddddddddddddddddddddddddddddddd";
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

fn repo() -> Repo {
    Repo::new("acme", "demo").unwrap()
}

fn installation_auth() -> Auth {
    Auth::installation_token("ghs_test_token")
}

fn redirect_response(status: u16, location: &str) -> mergespan_github::TransportResponse {
    let mut response = empty_response(status);
    response.headers.push(("location".into(), location.into()));
    response
}

fn pr_json(number: u64, head_sha: &str, labels: &[&str]) -> Value {
    json!({
        "number": number,
        "state": "open",
        "draft": false,
        "merged": false,
        "title": "Test PR",
        "head": {"sha": head_sha, "ref": format!("feature/{number}")},
        "base": {"sha": A, "ref": "main"},
        "labels": labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>(),
        "user": {"login": "alice"}
    })
}

fn run_json(
    id: u64,
    name: &str,
    head_sha: &str,
    app_id: u64,
    status: &str,
    conclusion: Option<&str>,
    started_at: Option<&str>,
) -> Value {
    json!({
        "id": id,
        "name": name,
        "head_sha": head_sha,
        "status": status,
        "conclusion": conclusion,
        "started_at": started_at,
        "app": {"id": app_id, "slug": "github-actions"},
        "details_url": format!("https://example.invalid/check/{id}")
    })
}

#[test]
fn send_adds_contract_headers_and_never_puts_the_token_in_the_url() {
    let transport = MockTransport::with_responses(vec![json_response(200, json!({"ok": true}))]);
    let api = client(transport.clone());
    let request = mergespan_github::ApiRequest::get("/repos/acme/demo/pulls/1").unwrap();
    let response = block_on(api.send::<Value>(request, &installation_auth())).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body["ok"], true);

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, mergespan_github::Method::Get);
    assert_eq!(
        request.url,
        "https://api.github.com/repos/acme/demo/pulls/1"
    );
    assert!(!request.url.contains("ghs_test_token"));
    assert_eq!(
        header(request, "authorization"),
        Some("Bearer ghs_test_token")
    );
    assert_eq!(
        header(request, "accept"),
        Some("application/vnd.github+json")
    );
    assert_eq!(header(request, "x-github-api-version"), Some("2022-11-28"));
    assert_eq!(header(request, "user-agent"), Some("mergespan/0.1"));
    assert!(!request.follow_redirects);

    let debug = format!("{request:?}");
    assert!(!debug.contains("ghs_test_token"));
    assert!(debug.contains("authorization"));
}

#[test]
fn open_pull_requests_follow_next_pages() {
    let first = json_response(200, json!([pr_json(1, B, &["queue"])]));
    let mut first = first;
    first.headers.push((
        "link".into(),
        "<https://api.github.com/repositories/93446099/pulls?state=closed&base=other&page=2>; rel=\"next\", <https://api.github.com/repositories/93446099/pulls?state=closed&base=other&page=2>; rel=\"last\"".into(),
    ));
    let second = json_response(200, json!([pr_json(2, C, &["queue"]), pr_json(3, C, &[])]));

    let transport = MockTransport::with_responses(vec![first, second]);
    let api = client(transport.clone());
    let pulls =
        block_on(api.list_open_pull_requests(&repo(), "main", Some("queue"), &installation_auth()))
            .unwrap();
    assert_eq!(pulls.len(), 2);
    assert_eq!(pulls[0].number, 1);
    assert_eq!(pulls[1].number, 2);
    assert!(pulls[0].has_label("queue"));

    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].url.contains("state=open"));
    assert!(requests[0].url.contains("base=main"));
    assert!(!requests[0].url.contains("labels="));
    assert!(
        requests[1]
            .url
            .starts_with("https://api.github.com/repos/acme/demo/pulls?")
    );
    assert!(requests[1].url.contains("page=2"));
    assert!(requests[1].url.contains("state=open"));
    assert!(requests[1].url.contains("base=main"));
}

#[test]
fn branch_rules_follow_canonical_repository_links() {
    let mut first = json_response(200, json!([{"type": "deletion"}]));
    first.headers.push((
        "link".into(),
        "<https://api.github.com/repositories/93446099/rules/branches/main?per_page=100&page=2>; rel=\"next\", \
         <https://api.github.com/repositories/93446099/rules/branches/main?per_page=100&page=2>; rel=\"last\""
            .into(),
    ));
    let mut second = json_response(200, json!([{"type": "non_fast_forward"}]));
    second.headers.push((
        "link".into(),
        "<https://api.github.com/repositories/93446099/rules/branches/main?per_page=100&page=1>; rel=\"prev\", \
         <https://api.github.com/repositories/93446099/rules/branches/main?per_page=100&page=1>; rel=\"first\""
            .into(),
    ));

    let transport = MockTransport::with_responses(vec![first, second]);
    let api = client(transport.clone());
    let rules = block_on(api.list_branch_rules(&repo(), "main", &installation_auth())).unwrap();
    assert_eq!(rules.len(), 2);
    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .url
            .starts_with("https://api.github.com/repos/acme/demo/rules/branches/main?")
    );
    assert!(requests[1].url.contains("page=2"));
}

#[test]
fn pagination_fails_closed_on_foreign_or_non_advancing_links() {
    for link in [
        "<https://evil.example/repos/acme/demo/pulls?page=2>; rel=\"next\"",
        "<https://api.github.com/repos/acme/demo/pulls?page=1>; rel=\"next\"",
        "<https://api.github.com/repos/acme/demo/pulls?page=2&page=3>; rel=\"next\"",
        "<https://api.github.com/repos/acme/other/pulls?page=2>; rel=\"next\"",
        "<https://api.github.com/repositories/demo/pulls?page=2>; rel=\"next\"",
        "<https://api.github.com/repositories/93446099/issues?page=2>; rel=\"next\"",
    ] {
        let mut response = json_response(200, json!([pr_json(1, B, &[])]));
        response.headers.push(("link".into(), link.into()));
        let transport = MockTransport::with_responses(vec![response]);
        let api = client(transport);
        let error =
            block_on(api.list_open_pull_requests(&repo(), "main", None, &installation_auth()))
                .unwrap_err();
        assert!(
            matches!(error, Error::Incomplete(_)),
            "unexpected error for {link}: {error:?}"
        );
    }
}

#[test]
fn api_errors_are_classified_and_credentials_are_redacted() {
    let transport = MockTransport::with_responses(vec![json_response(
        401,
        json!({"message": "Bad credentials for ghs_test_token"}),
    )]);
    let api = client(transport);
    let error = block_on(api.send::<Value>(
        mergespan_github::ApiRequest::get("/repos/acme/demo").unwrap(),
        &installation_auth(),
    ))
    .unwrap_err();
    match &error {
        Error::Api(api_error) => {
            assert_eq!(api_error.status, 401);
            assert_eq!(api_error.kind, ApiErrorKind::Unauthorized);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("ghs_test_token"));
    assert!(rendered.contains("***"));
}

#[test]
fn rate_limits_carry_retry_metadata() {
    let mut response = json_response(403, json!({"message": "API rate limit exceeded"}));
    response
        .headers
        .push(("x-ratelimit-remaining".into(), "0".into()));
    response.headers.push(("retry-after".into(), "60".into()));
    let transport = MockTransport::with_responses(vec![response]);
    let api = client(transport);
    let error = block_on(api.send::<Value>(
        mergespan_github::ApiRequest::get("/repos/acme/demo").unwrap(),
        &installation_auth(),
    ))
    .unwrap_err();
    match error {
        Error::Api(api_error) => {
            assert_eq!(api_error.kind, ApiErrorKind::RateLimited);
            assert_eq!(api_error.retry_after_seconds, Some(60));
            assert!(api_error.is_rate_limited());
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn redirects_are_refused_without_following() {
    let transport = MockTransport::with_responses(vec![empty_response(302)]);
    let api = client(transport.clone());
    let error = block_on(api.send::<Value>(
        mergespan_github::ApiRequest::get("/repos/acme/demo").unwrap(),
        &installation_auth(),
    ))
    .unwrap_err();
    assert_eq!(error, Error::RedirectRefused { status: 302 });
    assert_eq!(transport.requests().len(), 1);
}

#[test]
fn repository_installation_compatibility_wrapper_keeps_the_installation_result() {
    let transport = MockTransport::with_responses(vec![
        redirect_response(301, "/repos/new-owner/new-name/installation"),
        json_response(200, json!({"id": 456})),
    ]);
    let api = client(transport);
    let installation = block_on(api.repository_installation(42, &repo(), 1_800_000_000)).unwrap();
    assert_eq!(installation.id, 456);

    let api = client(MockTransport::with_responses(vec![json_response(
        404,
        json!({"message": "Not Found"}),
    )]));
    let error = block_on(api.repository_installation(42, &repo(), 1_800_000_000)).unwrap_err();
    assert!(error.is_not_found());
}

#[test]
fn repository_installation_reports_a_direct_installed_answer() {
    let transport = MockTransport::with_responses(vec![json_response(200, json!({"id": 456}))]);
    let api = client(transport.clone());
    let lookup = block_on(api.repository_installation_lookup(42, &repo(), 1_800_000_000)).unwrap();
    match lookup {
        RepositoryInstallationLookup::Installed {
            installation,
            route,
        } => {
            assert_eq!(installation.id, 456);
            assert_eq!(route.requested_path, "/repos/acme/demo/installation");
            assert_eq!(route.final_path, "/repos/acme/demo/installation");
            assert_eq!(route.redirects, 0);
        }
        other => panic!("unexpected lookup: {other:?}"),
    }
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].url,
        "https://api.github.com/repos/acme/demo/installation"
    );
    assert!(
        header(&requests[0], "authorization")
            .unwrap()
            .starts_with("Bearer ey")
    );
    assert!(!requests[0].follow_redirects);
}

#[test]
fn repository_installation_follows_only_documented_same_origin_redirects() {
    let transport = MockTransport::with_responses(vec![
        redirect_response(301, "/repos/new-owner/new-name/installation"),
        redirect_response(
            301,
            "https://api.github.com/repos/final-owner/final-name/installation",
        ),
        json_response(200, json!({"id": 456})),
    ]);
    let api = client(transport.clone());
    let lookup = block_on(api.repository_installation_lookup(42, &repo(), 1_800_000_000)).unwrap();
    match lookup {
        RepositoryInstallationLookup::Installed {
            installation,
            route,
        } => {
            assert_eq!(installation.id, 456);
            assert_eq!(route.requested_path, "/repos/acme/demo/installation");
            assert_eq!(
                route.final_path,
                "/repos/final-owner/final-name/installation"
            );
            assert_eq!(route.redirects, 2);
        }
        other => panic!("unexpected lookup: {other:?}"),
    }
    let requests = transport.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1].url,
        "https://api.github.com/repos/new-owner/new-name/installation"
    );
    assert_eq!(
        requests[2].url,
        "https://api.github.com/repos/final-owner/final-name/installation"
    );
    for request in &requests {
        assert!(
            header(request, "authorization")
                .unwrap()
                .starts_with("Bearer ey")
        );
        assert!(!request.follow_redirects);
    }
}

#[test]
fn repository_installation_refuses_unsafe_or_undocumented_redirects() {
    for location in [
        "https://evil.example/repos/acme/demo/installation",
        "https://api.github.com/repositories/123/installation",
        "https://api.github.com/repos/acme/demo/installation?trace=1",
        "http://api.github.com/repos/acme/demo/installation",
        "//evil.example/repos/acme/demo/installation",
        "https://api.github.com:443/repos/acme/demo/installation",
        "https://api.github.com/repos/acme/installation",
        "https://api.github.com/repos/acme%2Fdemo/demo/installation",
        "https://api.github.com/repos/acme/demo/installation/",
    ] {
        let transport = MockTransport::with_responses(vec![redirect_response(301, location)]);
        let api = client(transport.clone());
        let error =
            block_on(api.repository_installation_lookup(42, &repo(), 1_800_000_000)).unwrap_err();
        assert!(
            matches!(error, Error::RedirectRefused { status: 301 }),
            "unexpected error for {location}: {error:?}"
        );
        assert_eq!(
            transport.requests().len(),
            1,
            "a refused redirect sent another request for {location}"
        );
    }

    let transport = MockTransport::with_responses(vec![empty_response(301)]);
    let api = client(transport.clone());
    let error =
        block_on(api.repository_installation_lookup(42, &repo(), 1_800_000_000)).unwrap_err();
    assert!(matches!(error, Error::UnexpectedResponse(_)));
    assert_eq!(transport.requests().len(), 1);

    let transport = MockTransport::with_responses(vec![redirect_response(
        308,
        "/repos/acme/demo/installation",
    )]);
    let api = client(transport.clone());
    let error =
        block_on(api.repository_installation_lookup(42, &repo(), 1_800_000_000)).unwrap_err();
    assert_eq!(error, Error::RedirectRefused { status: 308 });
    assert_eq!(transport.requests().len(), 1);
}

#[test]
fn repository_installation_redirect_chain_is_bounded() {
    let responses = (1..=4)
        .map(|page| {
            redirect_response(
                301,
                &format!("https://api.github.com/repos/acme/page-{page}/installation"),
            )
        })
        .collect();
    let transport = MockTransport::with_responses(responses);
    let api = client(transport.clone());
    let error =
        block_on(api.repository_installation_lookup(42, &repo(), 1_800_000_000)).unwrap_err();
    assert!(matches!(error, Error::RedirectRefused { status: 301 }));
    assert_eq!(transport.requests().len(), 4);
}

#[test]
fn repository_installation_404_is_negative_but_transient_answers_are_not() {
    let transport =
        MockTransport::with_responses(vec![json_response(404, json!({"message": "Not Found"}))]);
    let api = client(transport);
    let lookup = block_on(api.repository_installation_lookup(42, &repo(), 1_800_000_000)).unwrap();
    match lookup {
        RepositoryInstallationLookup::NotInstalled { route } => {
            assert_eq!(route.final_path, "/repos/acme/demo/installation");
            assert_eq!(route.redirects, 0);
        }
        other => panic!("unexpected lookup: {other:?}"),
    }

    for status in [401, 403, 422, 429, 500, 503] {
        let transport = MockTransport::with_responses(vec![json_response(
            status,
            json!({"message": "not definitive"}),
        )]);
        let api = client(transport);
        let error = block_on(api.repository_installation_lookup(42, &repo(), 1_800_000_000))
            .expect_err("only an authenticated 404 is negative");
        assert_eq!(error.status(), Some(status));
    }

    let transport = MockTransport::new();
    transport.push_error(mergespan_github::TransportError::new("offline"));
    let api = client(transport);
    assert!(block_on(api.repository_installation_lookup(42, &repo(), 1_800_000_000)).is_err());
}

#[test]
fn repository_token_presence_requires_exact_created_or_not_found() {
    let transport =
        MockTransport::with_responses(vec![json_response(201, json!({"token": "ghs_scoped"}))]);
    let api = client(transport.clone());
    let presence = block_on(api.repository_token_presence(42, 456, 123, 1_800_000_000)).unwrap();
    match presence {
        InstallationTokenPresence::Present(token) => {
            assert_eq!(token.token.expose(), "ghs_scoped");
        }
        InstallationTokenPresence::Unavailable => panic!("expected a created token"),
    }
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].url,
        "https://api.github.com/app/installations/456/access_tokens"
    );
    assert!(
        header(&requests[0], "authorization")
            .unwrap()
            .starts_with("Bearer ey")
    );
    let body: Value = serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["repository_ids"], json!([123]));

    let transport =
        MockTransport::with_responses(vec![json_response(404, json!({"message": "Not Found"}))]);
    let api = client(transport);
    assert!(matches!(
        block_on(api.repository_token_presence(42, 456, 123, 1_800_000_000)),
        Ok(InstallationTokenPresence::Unavailable)
    ));

    for status in [401, 403, 422, 429, 500, 503] {
        let transport = MockTransport::with_responses(vec![json_response(
            status,
            json!({"message": "not definitive"}),
        )]);
        let api = client(transport);
        assert!(
            block_on(api.repository_token_presence(42, 456, 123, 1_800_000_000)).is_err(),
            "status {status} must not become absence"
        );
    }

    let transport = MockTransport::new();
    transport.push_error(mergespan_github::TransportError::new("offline"));
    let api = client(transport);
    assert!(block_on(api.repository_token_presence(42, 456, 123, 1_800_000_000)).is_err());
}

#[test]
fn installation_repositories_paginate_completely_before_trusting_the_list() {
    let mut first = json_response(
        200,
        json!({
            "total_count": 2,
            "repositories": [{"id": 123, "full_name": "acme/demo"}]
        }),
    );
    first.headers.push((
        "link".into(),
        "<https://api.github.com/installation/repositories?per_page=100&page=2>; rel=\"next\", \
         <https://api.github.com/installation/repositories?per_page=100&page=2>; rel=\"last\""
            .into(),
    ));
    let second = json_response(
        200,
        json!({
            "total_count": 2,
            "repositories": [{"id": 456, "full_name": "acme/other"}]
        }),
    );
    let transport = MockTransport::with_responses(vec![first, second]);
    let api = client(transport.clone());
    let repositories = block_on(api.list_installation_repositories(&installation_auth())).unwrap();
    assert_eq!(repositories.len(), 2);
    assert_eq!(repositories[0].id, 123);
    assert_eq!(repositories[0].full_name, "acme/demo");
    assert_eq!(repositories[1].id, 456);

    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].url,
        "https://api.github.com/installation/repositories?per_page=100"
    );
    assert_eq!(
        requests[1].url,
        "https://api.github.com/installation/repositories?per_page=100&page=2"
    );
    assert_eq!(
        header(&requests[0], "authorization"),
        Some("Bearer ghs_test_token")
    );
}

#[test]
fn installation_repositories_reject_a_missing_next_link_before_advertised_last_page() {
    for missing_next_on in [1, 2] {
        let responses = (1..=missing_next_on)
            .map(|page| {
                let mut response = json_response(
                    200,
                    json!({
                        "total_count": missing_next_on,
                        "repositories": [{"id": page, "full_name": format!("acme/demo-{page}")}]
                    }),
                );
                if page == 1 {
                    let last = "<https://api.github.com/installation/repositories?per_page=100&page=3>; rel=\"last\"";
                    let link = if missing_next_on == 1 {
                        last.to_owned()
                    } else {
                        format!("<https://api.github.com/installation/repositories?per_page=100&page=2>; rel=\"next\", {last}")
                    };
                    response.headers.push(("link".into(), link));
                }
                response
            })
            .collect();
        let api = client(MockTransport::with_responses(responses));
        assert!(
            matches!(
                block_on(api.list_installation_repositories(&installation_auth())),
                Err(Error::Incomplete(_))
            ),
            "page {missing_next_on} ended the listing before the advertised last page"
        );
    }
}

#[test]
fn installation_repository_duplicates_are_not_a_complete_list_even_with_matching_total() {
    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({
            "total_count": 2,
            "repositories": [
                {"id": 123, "full_name": "acme/demo"},
                {"id": 123, "full_name": "acme/demo"}
            ]
        }),
    )]);
    let api = client(transport);
    let error = block_on(api.list_installation_repositories(&installation_auth())).unwrap_err();
    match error {
        Error::Incomplete(message) => assert!(message.contains("duplicate")),
        other => panic!("unexpected error: {other:?}"),
    }

    let mut first = json_response(
        200,
        json!({
            "total_count": 2,
            "repositories": [{"id": 123, "full_name": "acme/demo"}]
        }),
    );
    first.headers.push((
        "link".into(),
        "<https://api.github.com/installation/repositories?per_page=100&page=2>; rel=\"next\", \
         <https://api.github.com/installation/repositories?per_page=100&page=2>; rel=\"last\""
            .into(),
    ));
    let second = json_response(
        200,
        json!({
            "total_count": 2,
            "repositories": [{"id": 123, "full_name": "acme/demo"}]
        }),
    );
    let api = client(MockTransport::with_responses(vec![first, second]));
    let error = block_on(api.list_installation_repositories(&installation_auth())).unwrap_err();
    match error {
        Error::Incomplete(message) => assert!(message.contains("duplicate")),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn installation_repositories_reject_inconsistent_page_boundaries_and_links() {
    let api = client(MockTransport::with_responses(vec![json_response(
        200,
        json!({
            "total_count": 2,
            "repositories": [{"id": 123, "full_name": "acme/demo"}]
        }),
    )]));
    assert!(matches!(
        block_on(api.list_installation_repositories(&installation_auth())),
        Err(Error::Incomplete(_))
    ));

    let mut first = json_response(
        200,
        json!({
            "total_count": 2,
            "repositories": [{"id": 123, "full_name": "acme/demo"}]
        }),
    );
    first.headers.push((
        "link".into(),
        "<https://api.github.com/installation/repositories?per_page=100&page=1>; rel=\"next\""
            .into(),
    ));
    let api = client(MockTransport::with_responses(vec![first]));
    assert!(matches!(
        block_on(api.list_installation_repositories(&installation_auth())),
        Err(Error::Incomplete(_))
    ));

    let mut first = json_response(
        200,
        json!({
            "total_count": 2,
            "repositories": [{"id": 123, "full_name": "acme/demo"}]
        }),
    );
    first.headers.push((
        "link".into(),
        "<https://api.github.com/installation/repositories?per_page=100&page=2>; rel=\"next\", \
         <https://api.github.com/installation/repositories?per_page=100&page=2>; rel=\"next\""
            .into(),
    ));
    let api = client(MockTransport::with_responses(vec![first]));
    assert!(matches!(
        block_on(api.list_installation_repositories(&installation_auth())),
        Err(Error::Incomplete(_))
    ));

    let mut first = json_response(
        200,
        json!({
            "total_count": 3,
            "repositories": [{"id": 123, "full_name": "acme/demo"}]
        }),
    );
    first.headers.push((
        "link".into(),
        "<https://api.github.com/installation/repositories?per_page=100&page=3>; rel=\"next\", \
         <https://api.github.com/installation/repositories?per_page=100&page=3>; rel=\"last\""
            .into(),
    ));
    let api = client(MockTransport::with_responses(vec![first]));
    let error = block_on(api.list_installation_repositories(&installation_auth())).unwrap_err();
    match error {
        Error::Incomplete(message) => assert!(message.contains("exactly one page")),
        other => panic!("unexpected error: {other:?}"),
    }

    let mut first = json_response(
        200,
        json!({
            "total_count": 3,
            "repositories": [{"id": 123, "full_name": "acme/demo"}]
        }),
    );
    first.headers.push((
        "link".into(),
        "<https://api.github.com/installation/repositories?per_page=100&page=2>; rel=\"next\", \
         <https://api.github.com/installation/repositories?per_page=100&page=1>; rel=\"last\""
            .into(),
    ));
    let api = client(MockTransport::with_responses(vec![first]));
    assert!(matches!(
        block_on(api.list_installation_repositories(&installation_auth())),
        Err(Error::Incomplete(_))
    ));

    let mut first = json_response(
        200,
        json!({
            "total_count": 1,
            "repositories": [{"id": 123, "full_name": "acme/demo"}]
        }),
    );
    first.headers.push((
        "link".into(),
        "<https://api.github.com/installation/repositories?per_page=100&page=2>; rel=\"next\""
            .into(),
    ));
    let api = client(MockTransport::with_responses(vec![first]));
    let error = block_on(api.list_installation_repositories(&installation_auth())).unwrap_err();
    match error {
        Error::Incomplete(message) => assert!(message.contains("total_count was reached")),
        other => panic!("unexpected error: {other:?}"),
    }

    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({
            "total_count": 1,
            "repositories": [
                {"id": 123, "full_name": "acme/demo"},
                {"id": 456, "full_name": "acme/other"}
            ]
        }),
    )]);
    let api = client(transport);
    assert!(matches!(
        block_on(api.list_installation_repositories(&installation_auth())),
        Err(Error::Incomplete(_))
    ));

    let api = client(MockTransport::with_responses(vec![json_response(
        422,
        json!({"message": "Validation failed, or the endpoint has been spammed."}),
    )]));
    assert!(
        block_on(api.list_installation_repositories(&installation_auth())).is_err(),
        "a 422 is not an empty repository list"
    );
}

#[test]
fn transport_errors_are_redacted_too() {
    let transport = MockTransport::new();
    transport.push_error(mergespan_github::TransportError::new(
        "request to https://api.github.com failed for ghs_test_token",
    ));
    let api = client(transport);
    let error = block_on(api.send::<Value>(
        mergespan_github::ApiRequest::get("/repos/acme/demo").unwrap(),
        &installation_auth(),
    ))
    .unwrap_err();
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("ghs_test_token"));
    assert!(rendered.contains("***"));
}

#[test]
fn installation_token_is_scoped_and_the_jwt_has_expected_claims() {
    let transport = MockTransport::with_responses(vec![json_response(
        201,
        json!({
            "token": "ghs_installation",
            "expires_at": "2026-11-28T01:00:00Z",
            "permissions": {"checks": "write"},
            "repository_selection": "selected"
        }),
    )]);
    let api = client(transport.clone());
    let mut permissions = BTreeMap::new();
    permissions.insert("checks".to_string(), PermissionLevel::Write);
    let scope = CreateInstallationTokenRequest::scoped(vec!["demo".into()], permissions).unwrap();
    let token = block_on(api.create_installation_token(123, 456, &scope, 1_800_000_000)).unwrap();
    assert_eq!(token.token.expose(), "ghs_installation");
    assert!(!format!("{token:?}").contains("ghs_installation"));

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].url,
        "https://api.github.com/app/installations/456/access_tokens"
    );
    let authorization = header(&requests[0], "authorization").unwrap();
    let jwt = authorization.strip_prefix("Bearer ").unwrap();
    let mut parts = jwt.split('.');
    let header_part = parts.next().unwrap();
    let claims_part = parts.next().unwrap();
    assert_eq!(parts.count(), 1);

    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let jwt_header: Value = serde_json::from_slice(&engine.decode(header_part).unwrap()).unwrap();
    assert_eq!(jwt_header["alg"], "RS256");
    assert_eq!(jwt_header["typ"], "JWT");
    let claims: Value = serde_json::from_slice(&engine.decode(claims_part).unwrap()).unwrap();
    assert_eq!(claims["iss"], 123);
    assert_eq!(claims["iat"], 1_800_000_000_u64 - 60);
    assert_eq!(claims["exp"], 1_800_000_000_u64 + 540);

    let body: Value = serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["repositories"], json!(["demo"]));
    assert_eq!(body["permissions"]["checks"], "write");
}

#[test]
fn merge_head_handles_created_and_already_up_to_date() {
    let transport = MockTransport::with_responses(vec![
        json_response(201, json!({"sha": C})),
        empty_response(204),
    ]);
    let api = client(transport.clone());
    let outcome = block_on(api.merge_head_into_candidate(
        &repo(),
        "mergespan/queue/42",
        B,
        Some("MergeSpan candidate"),
        &installation_auth(),
    ))
    .unwrap();
    match outcome {
        MergeOutcome::Merged(commit) => assert_eq!(commit.sha, C),
        MergeOutcome::AlreadyUpToDate => panic!("expected a merge commit"),
    }

    let outcome = block_on(api.merge_head_into_candidate(
        &repo(),
        "mergespan/queue/42",
        B,
        None,
        &installation_auth(),
    ))
    .unwrap();
    assert_eq!(outcome, MergeOutcome::AlreadyUpToDate);

    let requests = transport.requests();
    assert_eq!(
        requests[0].url,
        "https://api.github.com/repos/acme/demo/merges"
    );
    let body: Value = serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["base"], "mergespan/queue/42");
    assert_eq!(body["head"], B);
    assert_eq!(body["commit_message"], "MergeSpan candidate");
}

#[test]
fn squash_merge_rejects_a_false_merged_flag() {
    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({"sha": null, "merged": false, "message": "Pull Request is not mergeable"}),
    )]);
    let api = client(transport);
    let body = MergePullRequest::squash(B).unwrap();
    let error = block_on(api.squash_merge(&repo(), 42, &body, &installation_auth())).unwrap_err();
    assert!(matches!(error, Error::MergeNotPerformed(_)));
}

#[test]
fn squash_reconciliation_checks_head_parent_and_tree() {
    let expectation = SquashExpectation {
        head_sha: B.into(),
        base_sha: A.into(),
        tree_sha: D.into(),
    };
    let merged_pr = json!({
        "number": 42,
        "state": "closed",
        "draft": false,
        "merged": true,
        "merge_commit_sha": E,
        "head": {"sha": B, "ref": "feature"},
        "base": {"sha": A, "ref": "main"}
    });
    let merge_commit = json!({
        "sha": E,
        "tree": {"sha": D},
        "message": "squash",
        "parents": [{"sha": A}]
    });

    let transport = MockTransport::with_responses(vec![
        json_response(200, merged_pr.clone()),
        json_response(200, merge_commit.clone()),
    ]);
    let api = client(transport);
    let result =
        block_on(api.reconcile_squash_merge(&repo(), 42, &expectation, &installation_auth()))
            .unwrap();
    assert_eq!(
        result,
        SquashReconciliation::Verified {
            merge_commit_sha: E.into()
        }
    );

    let mut bad_tree = merge_commit.clone();
    bad_tree["tree"]["sha"] = json!(C);
    let transport = MockTransport::with_responses(vec![
        json_response(200, merged_pr.clone()),
        json_response(200, bad_tree),
    ]);
    let api = client(transport);
    assert!(matches!(
        block_on(api.reconcile_squash_merge(&repo(), 42, &expectation, &installation_auth())),
        Ok(SquashReconciliation::TreeMismatch { .. })
    ));

    let mut bad_parent = merge_commit.clone();
    bad_parent["parents"] = json!([{"sha": C}]);
    let transport = MockTransport::with_responses(vec![
        json_response(200, merged_pr.clone()),
        json_response(200, bad_parent),
    ]);
    let api = client(transport);
    assert!(matches!(
        block_on(api.reconcile_squash_merge(&repo(), 42, &expectation, &installation_auth())),
        Ok(SquashReconciliation::BaseMismatch { .. })
    ));

    let mut changed_head = merged_pr.clone();
    changed_head["head"]["sha"] = json!(C);
    let transport = MockTransport::with_responses(vec![json_response(200, changed_head)]);
    let api = client(transport);
    assert!(matches!(
        block_on(api.reconcile_squash_merge(&repo(), 42, &expectation, &installation_auth())),
        Ok(SquashReconciliation::HeadChanged { .. })
    ));

    let mut not_merged = merged_pr;
    not_merged["merged"] = json!(false);
    not_merged["merge_commit_sha"] = json!(null);
    let transport = MockTransport::with_responses(vec![json_response(200, not_merged)]);
    let api = client(transport);
    assert!(matches!(
        block_on(api.reconcile_squash_merge(&repo(), 42, &expectation, &installation_auth())),
        Ok(SquashReconciliation::NotMerged { .. })
    ));
}

#[test]
fn actions_check_runs_are_paginated_and_total_checked() {
    let mut first = json_response(
        200,
        json!({
            "total_count": 2,
            "check_runs": [run_json(1, "ci", C, 15368, "completed", Some("success"), Some("2026-11-28T00:00:00Z"))]
        }),
    );
    first.headers.push((
        "link".into(),
        "<https://api.github.com/repositories/93446099/commits/cccccccccccccccccccccccccccccccccccccccc/check-runs?page=2>; rel=\"next\"".into(),
    ));
    let second = json_response(
        200,
        json!({
            "total_count": 2,
            "check_runs": [run_json(2, "ci", C, 15368, "completed", Some("success"), Some("2026-11-28T00:00:01Z"))]
        }),
    );
    let transport = MockTransport::with_responses(vec![first, second]);
    let api = client(transport.clone());
    let all = block_on(api.list_actions_check_runs(&repo(), C, &installation_auth())).unwrap();
    assert_eq!(all.total_count, 2);
    assert_eq!(all.runs.len(), 2);
    assert_eq!(transport.requests().len(), 2);
    assert!(transport.requests()[0].url.contains("app_id=15368"));
    assert!(transport.requests()[0].url.contains("filter=all"));

    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({
            "total_count": 2,
            "check_runs": [run_json(1, "ci", C, 15368, "completed", Some("success"), Some("2026-11-28T00:00:00Z"))]
        }),
    )]);
    let api = client(transport);
    let error =
        block_on(api.list_actions_check_runs(&repo(), C, &installation_auth())).unwrap_err();
    assert!(matches!(error, Error::Incomplete(_)));
}

#[test]
fn named_check_runs_reject_duplicate_ids_across_pages() {
    let mut first = json_response(
        200,
        json!({"total_count": 2, "check_runs": [
            run_json(1, "ci", C, 15368, "completed", Some("failure"), Some("2026-11-28T00:00:00Z"))
        ]}),
    );
    let second = first.clone();
    first.headers.push((
        "link".into(),
        format!(
            "<https://api.github.com/repos/acme/demo/commits/{C}/check-runs?page=2>; rel=\"next\""
        ),
    ));
    let auth = installation_auth();
    let named = client(MockTransport::with_responses(vec![
        first.clone(),
        second.clone(),
    ]));
    assert!(matches!(
        block_on(named.list_named_actions_check_runs(&repo(), C, "ci", &auth)),
        Err(Error::Incomplete(_))
    ));
    let unnamed = client(MockTransport::with_responses(vec![first, second]));
    let all = block_on(unnamed.list_actions_check_runs(&repo(), C, &auth)).unwrap();
    assert_eq!(all.runs.len(), 2, "keep candidate enumeration unchanged");
}

#[test]
fn workflow_runs_must_match_exact_sha_event_and_branch() {
    let exact = json!({
        "id": 9001,
        "name": "verify",
        "head_sha": C,
        "head_branch": "mergespan/queue/42",
        "event": "push",
        "status": "completed",
        "conclusion": "success",
        "workflow_id": 77
    });
    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({"total_count": 1, "workflow_runs": [exact]}),
    )]);
    let api = client(transport.clone());
    let runs = block_on(api.list_push_workflow_runs(
        &repo(),
        C,
        "mergespan/queue/42",
        &installation_auth(),
    ))
    .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, 9001);
    let url = &transport.requests()[0].url;
    assert!(url.contains("head_sha=cccccccccccccccccccccccccccccccccccccccc"));
    assert!(url.contains("event=push"));
    assert!(url.contains("branch=mergespan%2Fqueue%2F42"));

    let wrong_branch = json!({
        "id": 9002,
        "name": "verify",
        "head_sha": C,
        "head_branch": "feature/x",
        "event": "push",
        "workflow_id": 77
    });
    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({"total_count": 1, "workflow_runs": [wrong_branch]}),
    )]);
    let api = client(transport);
    let error = block_on(api.list_push_workflow_runs(
        &repo(),
        C,
        "mergespan/queue/42",
        &installation_auth(),
    ))
    .unwrap_err();
    assert!(matches!(error, Error::Ambiguous(_)));
}

#[test]
fn cancel_and_delete_use_exact_ids_and_accept_empty_bodies() {
    let transport = MockTransport::with_responses(vec![empty_response(202), empty_response(204)]);
    let api = client(transport.clone());
    block_on(api.cancel_workflow_run(&repo(), 9001, &installation_auth())).unwrap();
    block_on(api.delete_branch_ref(&repo(), "mergespan/queue/42", &installation_auth())).unwrap();
    let requests = transport.requests();
    assert_eq!(
        requests[0].url,
        "https://api.github.com/repos/acme/demo/actions/runs/9001/cancel"
    );
    assert_eq!(
        requests[1].url,
        "https://api.github.com/repos/acme/demo/git/refs/heads/mergespan/queue/42"
    );

    // A ref that disappeared between the read and delete is already clean.
    let transport = MockTransport::with_responses(vec![json_response(
        422,
        json!({"message": "Reference does not exist"}),
    )]);
    let api = client(transport);
    block_on(api.delete_branch_ref(&repo(), "mergespan/queue/42", &installation_auth())).unwrap();
}

#[test]
fn tree_proof_only_reports_absence_from_the_exact_commit_tree() {
    let github_tree = "1".repeat(40);
    let root = json_response(
        200,
        json!({
            "sha": A,
            "truncated": false,
            "tree": [{"path": ".github", "mode": "040000", "type": "tree", "sha": github_tree}]
        }),
    );
    let empty_github = json_response(
        200,
        json!({"sha": github_tree, "truncated": false, "tree": []}),
    );
    let transport = MockTransport::with_responses(vec![root, empty_github]);
    let api = client(transport.clone());
    assert!(
        block_on(api.prove_path_absent_at_commit(
            &repo(),
            A,
            &[".github", "mergespan.toml"],
            &installation_auth()
        ))
        .unwrap()
    );
    let requests = transport.requests();
    assert_eq!(
        requests[0].url,
        format!("https://api.github.com/repos/acme/demo/git/trees/{A}")
    );
    assert_eq!(
        requests[1].url,
        format!("https://api.github.com/repos/acme/demo/git/trees/{github_tree}")
    );

    let root = json_response(
        200,
        json!({
            "sha": A,
            "truncated": false,
            "tree": [{"path": ".github", "mode": "040000", "type": "tree", "sha": github_tree}]
        }),
    );
    let present = json_response(
        200,
        json!({
            "sha": github_tree,
            "truncated": false,
            "tree": [{
                "path": "mergespan.toml",
                "mode": "100644",
                "type": "blob",
                "sha": "2".repeat(40)
            }]
        }),
    );
    let api = client(MockTransport::with_responses(vec![root, present]));
    assert!(
        !block_on(api.prove_path_absent_at_commit(
            &repo(),
            A,
            &[".github", "mergespan.toml"],
            &installation_auth()
        ))
        .unwrap()
    );

    let api = client(MockTransport::with_responses(vec![json_response(
        200,
        json!({"sha": A, "truncated": true, "tree": []}),
    )]));
    assert!(matches!(
        block_on(api.prove_path_absent_at_commit(
            &repo(),
            A,
            &[".github", "mergespan.toml"],
            &installation_auth()
        )),
        Err(Error::Incomplete(_))
    ));

    let api = client(MockTransport::with_responses(vec![json_response(
        404,
        json!({"message": "Not Found"}),
    )]));
    assert!(matches!(
        block_on(api.prove_path_absent_at_commit(
            &repo(),
            A,
            &[".github", "mergespan.toml"],
            &installation_auth()
        )),
        Err(Error::Api(error)) if error.is_not_found()
    ));

    let api = client(MockTransport::with_responses(vec![json_response(
        200,
        json!({
            "sha": A,
            "truncated": false,
            "tree": [{
                "path": ".github",
                "mode": "100644",
                "type": "blob",
                "sha": "3".repeat(40)
            }]
        }),
    )]));
    assert!(matches!(
        block_on(api.prove_path_absent_at_commit(
            &repo(),
            A,
            &[".github", "mergespan.toml"],
            &installation_auth()
        )),
        Err(Error::UnexpectedResponse(_))
    ));
}

#[test]
fn malformed_non_recursive_trees_cannot_prove_absence() {
    for tree in [
        json!({"sha": A}),
        json!({"sha": A, "tree": []}),
        json!({"sha": A, "truncated": false}),
        json!({"sha": A, "truncated": false, "tree": [
            {"path": ".github/mergespan.toml", "mode": "100644", "type": "blob", "sha": B}
        ]}),
        json!({"sha": A, "truncated": false, "tree": [
            {"path": "other", "mode": "100644", "type": "tree", "sha": B}
        ]}),
    ] {
        let api = client(MockTransport::with_responses(vec![json_response(
            200,
            tree.clone(),
        )]));
        assert!(
            block_on(api.prove_path_absent_at_commit(
                &repo(),
                A,
                &[".github", "mergespan.toml"],
                &installation_auth()
            ))
            .is_err(),
            "malformed tree proved absence: {tree}"
        );
    }
}

#[test]
fn repository_config_file_is_decoded_but_never_downloaded_from_elsewhere() {
    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({
            "type": "file",
            "encoding": "base64",
            "content": "cmVxdWlyZWRfY2hlY2tzID0gWyJjaSJdCg==",
            "sha": "f".repeat(40),
            "path": ".github/mergespan.toml",
            "size": 24
        }),
    )]);
    let api = client(transport.clone());
    let bytes = block_on(api.get_file_bytes(
        &repo(),
        ".github/mergespan.toml",
        Some("main"),
        &installation_auth(),
    ))
    .unwrap();
    assert_eq!(bytes, b"required_checks = [\"ci\"]\n");
    assert_eq!(
        transport.requests()[0].url,
        "https://api.github.com/repos/acme/demo/contents/.github/mergespan.toml?ref=main"
    );

    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({
            "type": "file",
            "encoding": "none",
            "content": "",
            "sha": "f".repeat(40),
            "path": ".github/mergespan.toml",
            "size": 1024
        }),
    )]);
    let api = client(transport);
    assert!(
        block_on(api.get_file_bytes(
            &repo(),
            ".github/mergespan.toml",
            None,
            &installation_auth()
        ))
        .is_err()
    );
}

#[test]
fn check_run_upsert_and_reconciliation_are_explicit() {
    let desired = CreateCheckRun::new("mergespan", B, CheckStatus::InProgress).unwrap();
    assert!(matches!(
        plan_check_run_upsert(None, &desired).unwrap(),
        CheckRunUpsert::Create(_)
    ));
    let planned = plan_check_run_upsert(Some(7001), &desired).unwrap();
    match planned {
        CheckRunUpsert::Update {
            check_run_id,
            update,
        } => {
            assert_eq!(check_run_id, 7001);
            assert_eq!(update.status, Some(CheckStatus::InProgress));
        }
        CheckRunUpsert::Create(_) => panic!("expected update"),
    }

    let identity = CheckRunIdentity {
        app_id: 12345,
        name: "mergespan".into(),
        head_sha: B.into(),
        external_id: Some("mergespan:42:7".into()),
    };
    let run = json!({
        "id": 7001,
        "name": "mergespan",
        "head_sha": B,
        "external_id": "mergespan:42:7",
        "status": "in_progress",
        "app": {"id": 12345, "slug": "mergespan"}
    });
    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({"total_count": 1, "check_runs": [run.clone()]}),
    )]);
    let api = client(transport.clone());
    let found =
        block_on(api.find_check_run_by_external_id(&repo(), &identity, &installation_auth()))
            .unwrap();
    assert_eq!(found, Some(7001));
    assert!(transport.requests()[0].url.contains("check_name=mergespan"));
    assert!(transport.requests()[0].url.contains("app_id=12345"));

    let mut duplicate = run.clone();
    duplicate["id"] = json!(7002);
    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({"total_count": 2, "check_runs": [run, duplicate]}),
    )]);
    let api = client(transport);
    let error =
        block_on(api.find_check_run_by_external_id(&repo(), &identity, &installation_auth()))
            .unwrap_err();
    assert!(matches!(error, Error::Ambiguous(_)));
}

#[test]
fn required_checks_ignore_non_actions_apps_and_wrong_shas() {
    let required = vec!["ci".to_string()];
    let runs = vec![
        mergespan_github::CheckRun {
            id: 1,
            name: "ci".into(),
            head_sha: C.into(),
            external_id: None,
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Success),
            started_at: Some("2026-11-28T00:00:00Z".into()),
            completed_at: None,
            app: Some(mergespan_github::CheckApp {
                id: 15368,
                slug: Some("github-actions".into()),
                name: None,
            }),
            check_suite: None,
            details_url: None,
            output: None,
            pull_requests: Vec::new(),
        },
        mergespan_github::CheckRun {
            id: 2,
            name: "ci".into(),
            head_sha: B.into(),
            external_id: None,
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Success),
            started_at: Some("2026-11-28T00:00:01Z".into()),
            completed_at: None,
            app: Some(mergespan_github::CheckApp {
                id: 15368,
                slug: Some("github-actions".into()),
                name: None,
            }),
            check_suite: None,
            details_url: None,
            output: None,
            pull_requests: Vec::new(),
        },
    ];
    let report = mergespan_github::evaluate_required_checks(&required, &runs, C, true).unwrap();
    assert!(report.all_passed());
    let report = mergespan_github::evaluate_required_checks(&required, &runs, B, true).unwrap();
    assert!(report.all_passed());
    let report = mergespan_github::evaluate_required_checks(&required, &runs, D, true).unwrap();
    assert!(!report.all_passed());
}

#[test]
fn pull_request_commits_follow_pages_and_keep_oldest_first_order() {
    let mut first = json_response(
        200,
        json!([{
            "sha": B,
            "parents": [{"sha": A}],
            "author": {"login": "alice", "id": 11},
            "commit": {
                "author": {"name": "Alice", "email": "alice@example.com"},
                "message": "first: one\n\nFirst body."
            }
        }]),
    );
    first.headers.push((
        "link".into(),
        "<https://api.github.com/repos/acme/demo/pulls/42/commits?per_page=100&page=2>; rel=\"next\", \
         <https://api.github.com/repos/acme/demo/pulls/42/commits?per_page=100&page=2>; rel=\"last\""
            .to_string(),
    ));
    let second = json_response(
        200,
        json!([{
            "sha": C,
            "parents": [{"sha": B}],
            "author": {"login": "bob", "id": 22},
            "commit": {
                "author": {"name": "Bob", "email": "bob@example.com"},
                "message": "second: two"
            }
        }]),
    );
    let transport = MockTransport::with_responses(vec![first, second]);
    let api = client(transport.clone());
    let commits =
        block_on(api.list_pull_request_commits(&repo(), 42, &installation_auth())).unwrap();
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].commit.message, "first: one\n\nFirst body.");
    assert_eq!(commits[1].commit.message, "second: two");
    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].url,
        "https://api.github.com/repos/acme/demo/pulls/42/commits?per_page=100"
    );
    assert!(requests[1].url.contains("page=2"));
}

#[test]
fn user_lookup_requires_the_exact_login_and_numeric_id() {
    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({"login": "mergespan[bot]", "id": 4242}),
    )]);
    let api = client(transport.clone());
    let user = block_on(api.get_user("mergespan[bot]", &installation_auth())).unwrap();
    assert_eq!(user.id, Some(4242));
    assert_eq!(
        transport.requests()[0].url,
        "https://api.github.com/users/mergespan%5Bbot%5D"
    );

    let transport = MockTransport::with_responses(vec![json_response(
        200,
        json!({"login": "someone-else", "id": 1}),
    )]);
    let api = client(transport);
    assert!(block_on(api.get_user("mergespan[bot]", &installation_auth())).is_err());

    let transport =
        MockTransport::with_responses(vec![json_response(200, json!({"login": "mergespan[bot]"}))]);
    let api = client(transport);
    assert!(block_on(api.get_user("mergespan[bot]", &installation_auth())).is_err());
}

#[test]
fn repository_default_branch_is_validated_and_returned() {
    let repo = Repo::new("Acme", "Demo").unwrap();
    let auth = Auth::installation_token("ghs_test_token");
    let transport = common::MockTransport::with_responses(vec![common::json_response(
        200,
        json!({"id": 1, "full_name": "acme/demo", "default_branch": "Trunk"}),
    )]);
    let probe = transport.clone();
    let api = common::client(transport);
    // Owner/name identity is case-insensitive; the branch stays exact.
    let default = common::block_on(api.get_repository_default_branch(&repo, &auth)).unwrap();
    assert_eq!(default, "Trunk");
    assert!(
        probe
            .requests()
            .iter()
            .any(|request| request.url.ends_with("/repos/Acme/Demo"))
    );

    let bad = common::client(common::MockTransport::with_responses(vec![
        common::json_response(
            200,
            json!({"id": 1, "full_name": "other/demo", "default_branch": "main"}),
        ),
    ]));
    assert!(common::block_on(bad.get_repository_default_branch(&repo, &auth)).is_err());

    let missing = common::client(common::MockTransport::with_responses(vec![
        common::json_response(200, json!({"id": 1, "full_name": "Acme/Demo"})),
    ]));
    assert!(common::block_on(missing.get_repository_default_branch(&repo, &auth)).is_err());
}
