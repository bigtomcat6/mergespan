//! Tests for the dashboard read model.

use mergespan_core::{CandidatePhase, CheckConclusion, CheckObservation, CheckSource, CheckStatus};

use super::*;
use crate::coordinator::{BlockedState, Coordinator, OutboxEntry, OutboxPhase, PrInfo};
use crate::events::DeliveryView;
use crate::panel::Permission;
use mergespan_core::ActiveCandidate;

fn config() -> mergespan_core::Config {
    mergespan_core::Config::from_toml("required_checks=['ci']\nsame_repo_only=true\nbase='main'")
        .unwrap()
}

fn coordinator() -> Coordinator {
    Coordinator::new("acme/demo", config(), Some("cfg1".into()))
}

fn info(pr: u64, title: &str, author: &str) -> PrInfo {
    PrInfo {
        pr,
        title: title.into(),
        author: Some(author.into()),
        updated_at_ms: 10,
    }
}

#[test]
fn idle_state_has_no_active_or_paused_sections() {
    let coordinator = coordinator();
    let view = state_view(coordinator.state(), Permission::Read, 1_000);
    assert_eq!(view.status, Status::Idle);
    assert_eq!(view.permission, Permission::Read);
    assert!(view.active.is_none());
    assert!(view.paused.is_none());
    assert!(view.queue.is_empty());
    assert_eq!(view.next_reconcile_at_ms, Some(1_000));
}

#[test]
fn queue_positions_titles_and_waiting_time_are_projected() {
    let mut state = coordinator().state().clone();
    state.pr_info.insert(7, info(7, "First", "alice"));
    state.pr_info.insert(8, info(8, "Second", "bob"));
    state.queue_since.insert(7, 100);
    state.queue_since.insert(8, 200);
    state.core.queue = vec![7, 8];
    for (pr, urgent) in [(7, false), (8, true)] {
        state.core.pull_requests.insert(pr, tracked(pr, urgent));
    }

    let view = state_view(&state, Permission::Write, 1_000);
    assert_eq!(view.status, Status::Idle);
    assert_eq!(view.permission, Permission::Write);
    assert_eq!(view.queue.len(), 2);
    assert_eq!(view.queue[0].position, 1);
    assert_eq!(view.queue[0].title, "First");
    assert_eq!(view.queue[0].author, "alice");
    assert_eq!(view.queue[0].enqueued_at_ms, 100);
    assert!(!view.queue[0].urgent);
    assert_eq!(view.queue[1].position, 2);
    assert!(view.queue[1].urgent);
    // The interrupted flag defaults to false for legacy entries.
    assert!(!view.queue[1].interrupted);
}

#[test]
fn active_candidate_reports_phase_checks_and_timeout() {
    let mut state = coordinator().state().clone();
    state.pr_info.insert(7, info(7, "Add the thing", "alice"));
    let mut record = tracked(7, false);
    record.labels.insert("urgent".into());
    state.core.pull_requests.insert(7, record);
    let mut active = ActiveCandidate::new(
        7,
        3,
        "main".into(),
        "b".repeat(40),
        CandidatePhase::Validating,
    );
    active.base_sha = Some("a".repeat(40));
    active.candidate_sha = Some("c".repeat(40));
    active.candidate_tree_sha = Some("d".repeat(40));
    active.validation_started_at_ms = Some(500);
    state.core.active = Some(active);
    state.active_checks = Some(mergespan_core::ChecksObservation {
        pr: 7,
        generation: 3,
        candidate_sha: "c".repeat(40),
        checks: vec![CheckObservation {
            name: "ci".into(),
            head_sha: "c".repeat(40),
            source: CheckSource::GitHubActions,
            started_at_ms: 600,
            status: CheckStatus::Completed {
                conclusion: CheckConclusion::Success,
            },
            details_url: Some("https://ci.example/1".into()),
        }],
        seq: 4,
    });

    let view = state_view(&state, Permission::Admin, 1_000);
    assert_eq!(view.status, Status::Running);
    let active = view.active.expect("active candidate");
    assert_eq!(active.pr, 7);
    assert_eq!(active.title, "Add the thing");
    assert_eq!(active.author, "alice");
    assert!(active.urgent);
    assert_eq!(active.generation, 3);
    assert_eq!(active.phase, Phase::Validating);
    assert_eq!(active.validation_started_at_ms, Some(500));
    assert_eq!(active.timeout_minutes, 60);
    assert_eq!(active.branch, "mergespan/queue/7");
    assert_eq!(active.a, Some("a".repeat(40)));
    assert_eq!(active.c, Some("c".repeat(40)));
    assert_eq!(active.checks.len(), 1);
    assert_eq!(active.checks[0].status, "completed");
    assert_eq!(active.checks[0].conclusion.as_deref(), Some("success"));
    assert_eq!(active.checks[0].started_at_ms, Some(600));
}

#[test]
fn merge_phase_covers_preparing_and_merging() {
    let mut state = coordinator().state().clone();
    state.core.pull_requests.insert(7, tracked(7, false));
    let mut active = ActiveCandidate::new(
        7,
        3,
        "main".into(),
        "b".repeat(40),
        CandidatePhase::PreparingMerge { command_id: 9 },
    );
    active.base_sha = Some("a".repeat(40));
    state.core.active = Some(active);
    assert_eq!(
        state_view(&state, Permission::Read, 1_000)
            .active
            .unwrap()
            .phase,
        Phase::Merging
    );

    state.core.active.as_mut().unwrap().phase = CandidatePhase::Merging { command_id: 9 };
    assert_eq!(
        state_view(&state, Permission::Read, 1_000)
            .active
            .unwrap()
            .phase,
        Phase::Merging
    );

    state.core.active.as_mut().unwrap().phase = CandidatePhase::Creating { command_id: 3 };
    assert_eq!(
        state_view(&state, Permission::Read, 1_000)
            .active
            .unwrap()
            .phase,
        Phase::Creating
    );
}

#[test]
fn post_merge_pause_exposes_expected_and_actual() {
    let mut state = coordinator().state().clone();
    state.core.paused = Some(mergespan_core::QueuePause {
        reason: mergespan_core::PauseReason::PostMergeMismatch,
        pr: Some(7),
        message: "mismatch".into(),
        expected: Some(mergespan_core::MergeExpectation {
            parent: "a".repeat(40),
            tree: "d".repeat(40),
        }),
        actual: Some(mergespan_core::MergeExpectation {
            parent: "x".repeat(40),
            tree: "y".repeat(40),
        }),
    });
    // A paused queue has no next reconcile.
    state.next_reconcile_at_ms = 5_000;

    let view = state_view(&state, Permission::Read, 1_000);
    assert_eq!(view.status, Status::Paused);
    assert_eq!(view.next_reconcile_at_ms, None);
    let paused = view.paused.expect("paused");
    assert_eq!(paused.reason, "post_merge_mismatch");
    assert_eq!(paused.pr, Some(7));
    assert_eq!(paused.expected.unwrap().parent, "a".repeat(40));
    assert_eq!(paused.actual.unwrap().tree, "y".repeat(40));
}

#[test]
fn blocked_state_is_reported_as_a_pause() {
    let mut state = coordinator().state().clone();
    state.blocked = Some(BlockedState {
        pr: Some(7),
        command_id: Some(4),
        message: "squash outcome unknown".into(),
        at_ms: 10,
        gate_revocation: None,
    });
    let view = state_view(&state, Permission::Read, 1_000);
    assert_eq!(view.status, Status::Paused);
    let paused = view.paused.unwrap();
    assert_eq!(paused.reason, "command_failure");
    assert_eq!(paused.message, "squash outcome unknown");
}

#[test]
fn diagnostics_list_outbox_and_counts() {
    let mut state = coordinator().state().clone();
    state.core.next_generation = 4;
    state.core.pending_cleanup.insert(
        1,
        mergespan_core::CleanupRef {
            pr: 7,
            generation: 2,
        },
    );
    state.outbox.insert(
        9,
        OutboxEntry {
            issued_seq: None,
            command: mergespan_core::Command {
                id: 9,
                pr: 7,
                generation: 2,
                action: mergespan_core::Action::RemoveLabel {
                    label: "queue".into(),
                },
            },
            phase: OutboxPhase::Ambiguous,
            attempts: 3,
            next_attempt_at_ms: 2_000,
            last_attempt_at_ms: Some(1_500),
            last_error: Some("transport".into()),
            superseded: false,
            comment_reply_owner: None,
            panel_add: None,
        },
    );
    state.last_reconcile_ms = Some(900);
    state.last_reconcile_result = Some("ok".into());

    let deliveries = vec![DeliveryView {
        at_ms: 800,
        delivery_id: "d-1".into(),
        event: Some("pull_request".into()),
        action: Some("labeled".into()),
        result: "processed".into(),
    }];
    let view = diagnostics_view(&state, deliveries, 1_000);
    assert_eq!(view.outbox.len(), 1);
    assert_eq!(view.outbox[0].kind, "remove_label");
    assert_eq!(view.outbox[0].pr, Some(7));
    assert_eq!(view.outbox[0].attempts, 3);
    assert_eq!(view.outbox[0].last_error.as_deref(), Some("transport"));
    assert_eq!(view.reconcile.last_at_ms, Some(900));
    assert_eq!(view.reconcile.last_result.as_deref(), Some("ok"));
    assert_eq!(view.snapshot.generation, 4);
    assert_eq!(view.snapshot.pending_cleanup, 1);
    assert_eq!(view.deliveries.len(), 1);
}

fn tracked(pr: u64, urgent: bool) -> mergespan_core::TrackedPullRequest {
    mergespan_core::TrackedPullRequest {
        number: pr,
        state: mergespan_core::PrState::Open,
        draft: false,
        base_ref: "main".into(),
        base_repo_full_name: "acme/demo".into(),
        head_repo_full_name: "acme/demo".into(),
        head_sha: "b".repeat(40),
        base_sha: "a".repeat(40),
        labels: ["queue".to_string()].into(),
        last_seq: 1,
        generation: 1,
        queue: Some(mergespan_core::QueuedPullRequest {
            urgent,
            interrupted: false,
            reuse_pr_head_disallowed: false,
        }),
        unlabel_pending: None,
        last_check: None,
    }
}

#[test]
fn manual_holds_and_observed_blocked_prs_are_exposed_without_github_calls() {
    let mut state = coordinator().state().clone();
    state.core.manual_pause = Some(mergespan_core::ManualHold {
        reason: "operator window".into(),
        actor: "alice".into(),
        at_ms: 10,
    });
    state.core.freeze = Some(mergespan_core::ManualHold {
        reason: "no merges".into(),
        actor: "bob".into(),
        at_ms: 11,
    });
    state.core.pull_requests.insert(
        7,
        mergespan_core::TrackedPullRequest {
            number: 7,
            state: mergespan_core::PrState::Open,
            draft: true,
            base_ref: "release".into(),
            base_repo_full_name: "o/r".into(),
            head_repo_full_name: "fork/r".into(),
            head_sha: "head7".into(),
            base_sha: "base1".into(),
            labels: std::collections::BTreeSet::from(["queue".to_string()]),
            last_seq: 1,
            generation: 0,
            queue: None,
            unlabel_pending: None,
            last_check: None,
        },
    );
    state.pr_info.insert(
        7,
        crate::coordinator::PrInfo {
            pr: 7,
            title: "Blocked work".into(),
            author: Some("eve".into()),
            updated_at_ms: 99,
        },
    );
    let view = state_view(&state, Permission::Read, 100);
    assert_eq!(
        view.manual_pause.as_ref().unwrap().reason,
        "operator window"
    );
    assert_eq!(view.freeze.as_ref().unwrap().actor, "bob");
    assert_eq!(view.blocked.len(), 1);
    assert_eq!(view.blocked[0].pr, 7);
    assert!(view.blocked[0]
        .reasons
        .iter()
        .any(|reason| reason == "draft"));
    assert!(view.blocked[0]
        .reasons
        .iter()
        .any(|reason| reason.starts_with("off base")));
    assert!(view.blocked[0]
        .reasons
        .iter()
        .any(|reason| reason.contains("fork")));
    assert_eq!(view.blocked[0].observed_at_ms, Some(99));
    let diagnostics = diagnostics_view(&state, Vec::new(), 100);
    assert_eq!(diagnostics.manual_pause.unwrap().reason, "operator window");
    assert_eq!(diagnostics.freeze.unwrap().reason, "no merges");
}

#[test]
fn diagnostics_api_shape_puts_dormancy_and_status_at_the_top_level() {
    let state = coordinator().state().clone();
    let diagnostics =
        diagnostics_view_with_dormant(&state, Vec::new(), 100, Some("removed".into()));
    let value = serde_json::to_value(&diagnostics).unwrap();
    assert_eq!(value["status"], "dormant");
    assert_eq!(value["dormant_reason"], "removed");
    assert!(value["reconcile"]["next_at_ms"].is_null());
    assert!(value["reconcile"].get("dormant_reason").is_none());

    // The pre-lifecycle payload has no status and no dormant reason.
    let old = serde_json::json!({
        "deliveries": [],
        "outbox": [],
        "reconcile": {"last_at_ms": null, "last_result": null, "next_at_ms": 5},
        "snapshot": {"generation": 0, "pending_cleanup": 0},
        "dormant": true
    });
    let parsed: DiagnosticsView = serde_json::from_value(old).unwrap();
    assert!(parsed.status.is_empty());
    assert!(parsed.dormant_reason.is_none());
    assert_eq!(parsed.reconcile.next_at_ms, Some(5));
}

#[test]
fn dormant_reason_is_visible_without_an_alarm_and_omitted_while_awake() {
    let state = coordinator().state().clone();
    let awake = state_view(&state, Permission::Read, 100);
    assert!(awake.dormant_reason.is_none());
    assert!(!serde_json::to_string(&awake).unwrap().contains("dormant"));

    let view = state_view_with_dormant(&state, Permission::Read, 100, Some("not_installed".into()));
    assert_eq!(view.status, Status::Idle);
    assert_eq!(view.dormant_reason.as_deref(), Some("not_installed"));
    assert_eq!(view.next_reconcile_at_ms, None);
    let value = serde_json::to_value(&view).unwrap();
    assert_eq!(value["dormant_reason"], "not_installed");
    assert!(value["next_reconcile_at_ms"].is_null());

    let idle = idle_view(Permission::Write, Some("removed".into()));
    assert_eq!(idle.status, Status::Idle);
    assert_eq!(idle.dormant_reason.as_deref(), Some("removed"));

    let diagnostics = diagnostics_view_with_dormant(
        &state,
        Vec::new(),
        100,
        Some("terminal_configuration".into()),
    );
    assert!(diagnostics.reconcile.next_at_ms.is_none());
    assert_eq!(
        diagnostics.dormant_reason.as_deref(),
        Some("terminal_configuration")
    );
    let value = serde_json::to_value(&diagnostics).unwrap();
    assert_eq!(value["dormant_reason"], "terminal_configuration");
}

#[test]
fn active_default_branch_drift_is_paused_with_both_names_and_retry_text() {
    let mut state = coordinator().state().clone();
    state.default_branch_drift = Some(crate::coordinator::DefaultBranchDrift {
        bound: "main".into(),
        current: "trunk".into(),
        at_ms: 1_000,
    });

    let view = state_view(&state, Permission::Read, 2_000);
    assert_eq!(view.status, Status::Paused);
    let paused = view.paused.as_ref().expect("drift is a paused state");
    assert_eq!(paused.reason, "default_branch_drift");
    assert!(paused.message.contains("`main`"));
    assert!(paused.message.contains("`trunk`"));
    assert!(paused.message.contains("Restore"));
    assert!(paused.message.contains("never rebinds"));
    let value = serde_json::to_value(&view).unwrap();
    assert_eq!(value["status"], "paused");
    assert!(value["paused"]["message"]
        .as_str()
        .unwrap()
        .contains("default branch"));

    let diagnostics = diagnostics_view(&state, Vec::new(), 2_000);
    assert_eq!(diagnostics.status, "paused");
    let drift = diagnostics
        .default_branch_drift
        .as_ref()
        .expect("diagnostics names the hold");
    assert_eq!(drift.bound, "main");
    assert_eq!(drift.current, "trunk");
}
