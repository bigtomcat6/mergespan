mod common;

use common::block_on;
use mergespan_github::{
    CheckConclusion, CheckStatus, HEADER_DELIVERY, HEADER_EVENT, HEADER_SIGNATURE_256,
    WebhookError, WebhookEvent, WebhookPayload, parse_webhook, verify_and_parse_webhook,
    verify_webhook_signature, webhook_signature_256,
};

const PR: &str = include_str!("fixtures/pull_request_labeled.json");
const PUSH: &str = include_str!("fixtures/push_candidate.json");
const CHECK_RUN: &str = include_str!("fixtures/check_run_completed.json");
const CHECK_SUITE: &str = include_str!("fixtures/check_suite_completed.json");
const WORKFLOW_RUN: &str = include_str!("fixtures/workflow_run_completed.json");
const PING: &str = include_str!("fixtures/ping.json");
const COMMENT: &str = include_str!("fixtures/issue_comment_created.json");
const COMMENT_BOT: &str = include_str!("fixtures/issue_comment_bot.json");
const COMMENT_EDITED: &str = include_str!("fixtures/issue_comment_edited.json");
const COMMENT_OFF_PR: &str = include_str!("fixtures/issue_comment_off_pr.json");
const COMMENT_LONG: &str = include_str!("fixtures/issue_comment_long.json");

const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CANDIDATE: &str = "cccccccccccccccccccccccccccccccccccccccc";

#[test]
fn header_names_are_the_github_contract() {
    assert_eq!(HEADER_EVENT, "x-github-event");
    assert_eq!(HEADER_DELIVERY, "x-github-delivery");
    assert_eq!(HEADER_SIGNATURE_256, "x-hub-signature-256");
}

#[test]
fn pull_request_uses_signed_context_and_exposes_only_hints() {
    let webhook = parse_webhook("pull_request", "delivery-1", PR.as_bytes()).unwrap();
    assert_eq!(webhook.event, WebhookEvent::PullRequest);
    assert_eq!(webhook.action.as_deref(), Some("labeled"));
    let repo = webhook.repository.as_ref().unwrap();
    assert_eq!(repo.id, 123);
    assert_eq!(repo.full_name, "acme/demo");
    assert_eq!(repo.owner, "acme");
    assert_eq!(repo.name, "demo");
    assert_eq!(repo.default_branch.as_deref(), Some("main"));
    assert!(repo.private);
    assert_eq!(webhook.installation_id, Some(456));
    assert_eq!(webhook.sender_login.as_deref(), Some("alice"));

    let WebhookPayload::PullRequest(hint) = webhook.payload else {
        panic!("wrong payload");
    };
    assert_eq!(hint.number, 42);
    assert_eq!(hint.head_sha, HEAD);
    assert_eq!(hint.base_sha, BASE);
    assert_eq!(hint.head_ref, "feature/agent-work");
    assert_eq!(hint.base_ref, "main");
    assert_eq!(hint.labels, vec!["queue"]);
    assert_eq!(hint.head_repo_id, Some(123));
    assert_eq!(hint.base_repo_id, Some(123));
    assert!(!hint.draft);
    assert!(!hint.merged);
}

#[test]
fn push_hint_identifies_candidate_ref_but_is_not_authority() {
    let webhook = parse_webhook("push", "delivery-2", PUSH.as_bytes()).unwrap();
    assert_eq!(webhook.event, WebhookEvent::Push);
    assert!(webhook.action.is_none());
    let WebhookPayload::Push(hint) = webhook.payload else {
        panic!("wrong payload");
    };
    assert_eq!(hint.ref_name, "refs/heads/mergespan/queue/42");
    assert_eq!(hint.after, CANDIDATE);
    assert!(hint.created);
    assert!(!hint.deleted);
    assert!(!hint.forced);
    assert_eq!(hint.head_commit_id.as_deref(), Some(CANDIDATE));
}

#[test]
fn check_hints_record_the_producing_app_without_trusting_it() {
    let webhook = parse_webhook("check_run", "delivery-3", CHECK_RUN.as_bytes()).unwrap();
    let WebhookPayload::CheckRun(hint) = webhook.payload else {
        panic!("wrong payload");
    };
    assert_eq!(hint.id, 7001);
    assert_eq!(hint.name, "mergespan");
    assert_eq!(hint.head_sha, HEAD);
    assert_eq!(hint.status, CheckStatus::Completed);
    assert_eq!(hint.conclusion, Some(CheckConclusion::Success));
    assert_eq!(hint.external_id.as_deref(), Some("mergespan:42:7"));
    // MergeSpan's own app, not GitHub Actions. Required-check evaluation must
    // re-read check runs from REST and enforce app ID 15368.
    assert_eq!(hint.app_id, Some(12345));
    assert_eq!(hint.check_suite_id, Some(8001));
    assert_eq!(hint.pull_request_numbers, vec![42]);
}

#[test]
fn check_suite_and_workflow_run_are_parsed() {
    let suite = parse_webhook("check_suite", "delivery-4", CHECK_SUITE.as_bytes()).unwrap();
    let WebhookPayload::CheckSuite(hint) = suite.payload else {
        panic!("wrong payload");
    };
    assert_eq!(hint.id, 8001);
    assert_eq!(hint.head_sha, CANDIDATE);
    assert_eq!(hint.app_id, Some(15368));
    assert_eq!(hint.head_branch.as_deref(), Some("mergespan/queue/42"));

    let run = parse_webhook("workflow_run", "delivery-5", WORKFLOW_RUN.as_bytes()).unwrap();
    let WebhookPayload::WorkflowRun(hint) = run.payload else {
        panic!("wrong payload");
    };
    assert_eq!(hint.id, 9001);
    assert_eq!(hint.head_sha, CANDIDATE);
    assert_eq!(hint.head_branch.as_deref(), Some("mergespan/queue/42"));
    assert_eq!(hint.event, "push");
    assert_eq!(hint.status, Some(CheckStatus::Completed));
    assert_eq!(hint.conclusion, Some(CheckConclusion::Success));
    assert_eq!(hint.workflow_id, 77);
}

#[test]
fn ping_is_accepted_without_requiring_an_action() {
    let webhook = parse_webhook("ping", "delivery-6", PING.as_bytes()).unwrap();
    assert_eq!(webhook.event, WebhookEvent::Ping);
    assert_eq!(webhook.action, None);
    let WebhookPayload::Ping(hint) = webhook.payload else {
        panic!("wrong payload");
    };
    assert_eq!(hint.hook_id, Some(1234));
    assert!(hint.zen.is_some());
}

#[test]
fn unsupported_events_are_distinguishable_for_a_200_response() {
    match parse_webhook("issues", "delivery-7", b"{}") {
        Err(WebhookError::UnsupportedEvent(event)) => assert_eq!(event, "issues"),
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn event_header_must_match_the_payload_schema() {
    // A pull_request body under a push header has no `ref`, `before`, or `after`.
    assert!(matches!(
        parse_webhook("push", "delivery-8", PR.as_bytes()),
        Err(WebhookError::InvalidPayload(_))
    ));
}

#[test]
fn missing_action_installation_and_repository_fail_closed() {
    let mut value: serde_json::Value = serde_json::from_str(PR).unwrap();
    value.as_object_mut().unwrap().remove("action");
    assert!(matches!(
        parse_webhook(
            "pull_request",
            "delivery-9",
            &serde_json::to_vec(&value).unwrap()
        ),
        Err(WebhookError::MissingField("action"))
    ));

    let mut value: serde_json::Value = serde_json::from_str(PR).unwrap();
    value.as_object_mut().unwrap().remove("installation");
    assert!(matches!(
        parse_webhook(
            "pull_request",
            "delivery-10",
            &serde_json::to_vec(&value).unwrap()
        ),
        Err(WebhookError::MissingField("installation"))
    ));

    let mut value: serde_json::Value = serde_json::from_str(PR).unwrap();
    value.as_object_mut().unwrap().remove("repository");
    assert!(matches!(
        parse_webhook(
            "pull_request",
            "delivery-11",
            &serde_json::to_vec(&value).unwrap()
        ),
        Err(WebhookError::MissingField("repository"))
    ));
}

#[test]
fn inconsistent_repository_context_is_rejected() {
    let mut value: serde_json::Value = serde_json::from_str(PR).unwrap();
    value["repository"]["owner"]["login"] = serde_json::json!("mallory");
    assert!(matches!(
        parse_webhook(
            "pull_request",
            "delivery-12",
            &serde_json::to_vec(&value).unwrap()
        ),
        Err(WebhookError::InvalidField("repository.owner.login"))
    ));
}

#[test]
fn invalid_delivery_id_and_action_are_rejected() {
    assert_eq!(
        parse_webhook("ping", "", PING.as_bytes()),
        Err(WebhookError::InvalidDeliveryId)
    );
    let mut value: serde_json::Value = serde_json::from_str(PR).unwrap();
    value["action"] = serde_json::json!("Labeled");
    assert_eq!(
        parse_webhook(
            "pull_request",
            "delivery-13",
            &serde_json::to_vec(&value).unwrap()
        ),
        Err(WebhookError::InvalidField("action"))
    );
}

#[test]
fn signature_is_over_exact_raw_bytes_and_checked_before_parsing() {
    let secret = b"webhook-secret";
    let signature = webhook_signature_256(secret, PR.as_bytes()).unwrap();
    assert!(signature.starts_with("sha256="));

    verify_webhook_signature(secret, PR.as_bytes(), &signature).unwrap();

    let webhook = verify_and_parse_webhook(
        secret,
        "pull_request",
        "delivery-14",
        &signature,
        PR.as_bytes(),
    )
    .unwrap();
    assert_eq!(webhook.delivery_id, "delivery-14");

    // Re-encoding/altering the body must invalidate the signature.
    let mut changed = PR.as_bytes().to_vec();
    changed.push(b'\n');
    assert_eq!(
        verify_and_parse_webhook(secret, "pull_request", "delivery-15", &signature, &changed),
        Err(WebhookError::InvalidSignature)
    );

    // The parser is never reached for a bad signature, even with invalid JSON.
    assert_eq!(
        verify_and_parse_webhook(
            secret,
            "pull_request",
            "delivery-16",
            "sha256=00",
            b"not json"
        ),
        Err(WebhookError::MalformedSignature)
    );
}

#[test]
fn signature_header_edge_cases() {
    let secret = b"webhook-secret";
    let signature = webhook_signature_256(secret, PR.as_bytes()).unwrap();
    assert_eq!(
        verify_webhook_signature(secret, PR.as_bytes(), ""),
        Err(WebhookError::MissingSignature)
    );
    assert_eq!(
        verify_webhook_signature(b"", PR.as_bytes(), &signature),
        Err(WebhookError::EmptySecret)
    );
    assert_eq!(
        verify_webhook_signature(secret, PR.as_bytes(), "sha1=abcd"),
        Err(WebhookError::MalformedSignature)
    );
    assert_eq!(
        verify_webhook_signature(secret, PR.as_bytes(), "sha256=zz"),
        Err(WebhookError::MalformedSignature)
    );
    // Uppercase hex is accepted; the prefix is matched case-insensitively.
    verify_webhook_signature(secret, PR.as_bytes(), &signature.to_ascii_uppercase()).unwrap();
}

#[test]
fn issue_comment_parses_only_the_first_directed_command_line() {
    let webhook = parse_webhook("issue_comment", "delivery-c1", COMMENT.as_bytes()).unwrap();
    assert_eq!(webhook.event, WebhookEvent::IssueComment);
    assert_eq!(webhook.action.as_deref(), Some("created"));
    let WebhookPayload::IssueComment(hint) = webhook.payload else {
        panic!("wrong payload");
    };
    assert_eq!(hint.number, 42);
    assert_eq!(hint.comment_id, 99001);
    assert_eq!(hint.user_login, "alice");
    assert_eq!(hint.user_id, 9001);
    assert_eq!(hint.user_type.as_deref(), Some("User"));
    assert!(hint.is_pull_request);
    assert_eq!(hint.mention.as_deref(), Some("MergeSpan"));
    assert_eq!(hint.command, "queue");
}

#[test]
fn issue_comment_edge_fixtures_keep_the_parser_bounded() {
    let bot = parse_webhook("issue_comment", "delivery-c2", COMMENT_BOT.as_bytes()).unwrap();
    let WebhookPayload::IssueComment(bot) = bot.payload else {
        panic!("wrong payload");
    };
    assert_eq!(bot.user_type.as_deref(), Some("Bot"));
    assert!(bot.user_login.ends_with("[bot]"));

    let edited = parse_webhook("issue_comment", "delivery-c3", COMMENT_EDITED.as_bytes()).unwrap();
    assert_eq!(edited.action.as_deref(), Some("edited"));

    let off_pr = parse_webhook("issue_comment", "delivery-c4", COMMENT_OFF_PR.as_bytes()).unwrap();
    let WebhookPayload::IssueComment(off_pr) = off_pr.payload else {
        panic!("wrong payload");
    };
    assert!(!off_pr.is_pull_request);
    assert_eq!(off_pr.command, "help");

    let long = parse_webhook("issue_comment", "delivery-c5", COMMENT_LONG.as_bytes()).unwrap();
    let WebhookPayload::IssueComment(long) = long.payload else {
        panic!("wrong payload");
    };
    assert_eq!(long.command, "invalid");
    assert_eq!(long.mention, None);

    let mut unknown: serde_json::Value = serde_json::from_str(COMMENT).unwrap();
    unknown["comment"]["body"] = serde_json::json!("  @mergespan shoW  ");
    let unknown = parse_webhook(
        "issue_comment",
        "delivery-c6",
        &serde_json::to_vec(&unknown).unwrap(),
    )
    .unwrap();
    let WebhookPayload::IssueComment(unknown) = unknown.payload else {
        panic!("wrong payload");
    };
    assert_eq!(
        unknown.command, "show",
        "unknown tokens stay bounded and lowercased"
    );
}

#[test]
fn installation_deletion_routes_only_the_explicit_repositories() {
    let body = serde_json::json!({
        "action": "deleted",
        "installation": {"id": 456},
        "sender": {"login": "alice"},
        "repositories": [
            {"id": 123, "full_name": "acme/demo", "name": "demo", "owner": {"login": "acme"}},
            {"id": 124, "full_name": "acme/other", "name": "other", "owner": {"login": "acme"}}
        ]
    });
    let webhook = parse_webhook(
        "installation",
        "delivery-install",
        &serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    assert_eq!(webhook.event, WebhookEvent::Installation);
    assert_eq!(webhook.action.as_deref(), Some("deleted"));
    assert_eq!(webhook.installation_id, Some(456));
    assert_eq!(webhook.repository, None);
    assert_eq!(
        webhook
            .removals
            .iter()
            .map(|repo| repo.id)
            .collect::<Vec<_>>(),
        vec![123, 124]
    );

    assert_eq!(webhook.removals[0].full_name, "acme/demo");
}

#[test]
fn installation_deletion_without_repositories_is_a_noop() {
    let body = serde_json::json!({
        "action": "deleted",
        "installation": {"id": 456},
        "sender": {"login": "alice"}
    });
    let webhook = parse_webhook(
        "installation",
        "delivery-install-empty",
        &serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    assert!(webhook.removals.is_empty());
}

#[test]
fn installation_repositories_removed_routes_removed_only() {
    let body = serde_json::json!({
        "action": "removed",
        "installation": {"id": 456},
        "sender": {"login": "alice"},
        "repositories_added": [
            {"id": 200, "full_name": "acme/new", "name": "new", "owner": {"login": "acme"}}
        ],
        "repositories_removed": [
            {"id": 123, "full_name": "acme/demo", "name": "demo", "owner": {"login": "acme"}}
        ]
    });
    let webhook = parse_webhook(
        "installation_repositories",
        "delivery-repos",
        &serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    assert_eq!(webhook.event, WebhookEvent::InstallationRepositories);
    assert_eq!(webhook.action.as_deref(), Some("removed"));
    assert_eq!(webhook.removals.len(), 1);
    assert_eq!(webhook.removals[0].id, 123);

    // Added repositories never create a hint; a new binding only comes from
    // verified access.
    let body = serde_json::json!({
        "action": "added",
        "installation": {"id": 456},
        "sender": {"login": "alice"},
        "repositories_added": [
            {"id": 200, "full_name": "acme/new", "name": "new", "owner": {"login": "acme"}}
        ],
        "repositories_removed": []
    });
    let webhook = parse_webhook(
        "installation_repositories",
        "delivery-repos-added",
        &serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    assert!(webhook.removals.is_empty());
}

#[test]
fn async_verify_helper_compiles_for_hosts() {
    // This is not a real async API, but ensures test mocks can execute ready
    // futures without a runtime dependency.
    let value = block_on(async { 1_u8 });
    assert_eq!(value, 1);
}
