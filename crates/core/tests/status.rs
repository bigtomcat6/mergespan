//! Behaviour tests for the per-PR status snapshot and its rendered comment.
//!
//! These deliberately assert the GitHub-facing content (visible details plus
//! the hidden marker), not just generation/cleanup bookkeeping. A same-head
//! requeue is included because a status keyed only by head SHA would look
//! unchanged even though the queue moved from validating back to queued.

use std::collections::BTreeSet;

use mergespan_core::{
    Action, BaseCheckFailure, CheckConclusion, CheckObservation, CheckSource, CheckStatus,
    ChecksObservation, Command, CommandId, CommandOutcome, CommandSettlement, Config, Event,
    Generation, HeadActor, ManualControl, MergeReadinessObservation, PrNumber, PrState,
    PullRequestObservation, STATUS_MARKER_PREFIX, STATUS_MARKER_SUFFIX, Sha, State, StatusFailure,
    StatusReason, StatusState, parse_status_marker, reduce,
};

const BASE: &str = "a1";

fn config() -> Config {
    Config {
        base: "main".into(),
        queue_label: "queue".into(),
        urgent_label: "urgent".into(),
        required_checks: vec!["ci".into()],
        timeout_minutes: 60,
        same_repo_only: false,
    }
}

fn labels(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn pr_obs(number: PrNumber, head: &str, seq: u64) -> PullRequestObservation {
    PullRequestObservation {
        number,
        state: PrState::Open,
        draft: false,
        base_ref: "main".into(),
        base_repo_full_name: "owner/repo".into(),
        head_repo_full_name: "owner/repo".into(),
        head_sha: head.into(),
        base_sha: BASE.into(),
        labels: labels(&["queue"]),
        head_actor: HeadActor::Unknown,
        seq,
    }
}

fn check(
    name: &str,
    head_sha: &str,
    conclusion: CheckConclusion,
    started_at_ms: u64,
    details_url: Option<&str>,
) -> CheckObservation {
    CheckObservation {
        name: name.into(),
        head_sha: head_sha.into(),
        source: CheckSource::GitHubActions,
        started_at_ms,
        status: CheckStatus::Completed { conclusion },
        details_url: details_url.map(str::to_owned),
    }
}

struct Harness {
    state: State,
    commands: Vec<Command>,
}

impl Harness {
    fn new() -> Self {
        Self {
            state: State::new(config()),
            commands: Vec::new(),
        }
    }

    fn apply(&mut self, event: Event) -> Vec<Command> {
        let transition = reduce(self.state.clone(), event);
        self.state = transition.state;
        self.commands.extend(transition.commands.iter().cloned());
        transition.commands
    }

    fn observe(&mut self, observation: PullRequestObservation) -> Vec<Command> {
        self.apply(Event::PullRequestObserved(observation))
    }

    fn settle(
        &mut self,
        command_id: CommandId,
        at_ms: u64,
        outcome: CommandOutcome,
    ) -> Vec<Command> {
        self.apply(Event::CommandSettled(CommandSettlement {
            command_id,
            at_ms,
            outcome,
        }))
    }

    fn status(&self, pr: PrNumber, now_ms: u64) -> mergespan_core::StatusSnapshot {
        self.state
            .status_snapshot(pr, now_ms)
            .expect("pull request has a status")
    }
}

#[derive(Clone, Debug)]
struct Started {
    pr: PrNumber,
    head_sha: Sha,
    generation: Generation,
    base_sha: Sha,
    candidate_sha: Sha,
    candidate_tree_sha: Sha,
}

fn create_command(commands: &[Command]) -> Command {
    commands
        .iter()
        .find(|command| matches!(command.action, Action::CreateCandidate { .. }))
        .cloned()
        .expect("create candidate command")
}

fn begin_candidate(harness: &mut Harness, pr: PrNumber, head: &str) -> Command {
    let commands = harness.observe(pr_obs(pr, head, 1));
    create_command(&commands)
}

fn settle_create(
    harness: &mut Harness,
    create: &Command,
    base_sha: &str,
    candidate_sha: &str,
    candidate_tree_sha: &str,
) -> Started {
    let head_sha = match &create.action {
        Action::CreateCandidate { head_sha, .. } => head_sha.clone(),
        _ => unreachable!(),
    };
    harness.settle(
        create.id,
        1_000,
        CommandOutcome::CandidateCreated {
            base_sha: base_sha.into(),
            candidate_sha: candidate_sha.into(),
            candidate_tree_sha: candidate_tree_sha.into(),
        },
    );
    Started {
        pr: create.pr,
        head_sha,
        generation: create.generation,
        base_sha: base_sha.into(),
        candidate_sha: candidate_sha.into(),
        candidate_tree_sha: candidate_tree_sha.into(),
    }
}

fn start_candidate(
    harness: &mut Harness,
    pr: PrNumber,
    head: &str,
    candidate: &str,
    tree: &str,
) -> Started {
    let create = begin_candidate(harness, pr, head);
    settle_create(harness, &create, BASE, candidate, tree)
}

fn pass_checks(harness: &mut Harness, started: &Started, seq: u64) -> CommandId {
    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: started.pr,
        generation: started.generation,
        candidate_sha: started.candidate_sha.clone(),
        checks: vec![check(
            "ci",
            &started.candidate_sha,
            CheckConclusion::Success,
            10,
            None,
        )],
        seq,
    }));
    commands
        .iter()
        .find(|command| matches!(command.action, Action::VerifyMergeReadiness { .. }))
        .map(|command| command.id)
        .expect("verify merge readiness command")
}

fn ready(harness: &mut Harness, started: &Started, request_id: CommandId, seq: u64) -> Command {
    let commands = harness.apply(Event::MergeReadinessObserved(MergeReadinessObservation {
        request_id,
        pr: started.pr,
        generation: started.generation,
        pull_request: pr_obs(started.pr, &started.head_sha, seq),
        base_sha: started.base_sha.clone(),
        candidate_ref_sha: started.candidate_sha.clone(),
        candidate_tree_sha: started.candidate_tree_sha.clone(),
    }));
    commands
        .iter()
        .find(|command| matches!(command.action, Action::MergePullRequest { .. }))
        .cloned()
        .expect("merge command")
}

fn fail_check(harness: &mut Harness, started: &Started, url: &str) -> Vec<Command> {
    harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: started.pr,
        generation: started.generation,
        candidate_sha: started.candidate_sha.clone(),
        checks: vec![check(
            "ci",
            &started.candidate_sha,
            CheckConclusion::Failure,
            10,
            Some(url),
        )],
        seq: 1,
    }))
}

fn assert_marker_shape(body: &str, expected_json: serde_json::Value) {
    let marker = parse_status_marker(body).expect("hidden status marker");
    let marker_value = serde_json::to_value(&marker).expect("marker json value");
    assert_eq!(marker_value, expected_json);
    assert!(body.contains(STATUS_MARKER_PREFIX));
    assert!(body.contains(STATUS_MARKER_SUFFIX));
    assert_eq!(
        body.lines()
            .filter(|line| line.starts_with("<!-- mergespan:status v1 "))
            .count(),
        1,
        "exactly one hidden marker line"
    );
}

#[test]
fn queued_status_exposes_position_wait_reason_and_strict_marker() {
    let mut harness = Harness::new();
    let _active = start_candidate(&mut harness, 1, "b1", "c1", "t1");
    harness.observe(pr_obs(2, "b2", 1));

    let status = harness.status(2, 1_000);
    assert_eq!(status.state, StatusState::Queued);
    assert_eq!(status.reason, StatusReason::WaitingForActiveCandidate);
    assert_eq!(status.position, Some(1));
    assert_eq!(status.head_sha, "b2");
    assert_eq!(status.candidate_sha, None);
    assert_eq!(status.title(), "Queued at position 1");
    assert!(
        status
            .summary()
            .contains("waiting for the active pull request to finish")
    );
    assert!(status.summary().contains("pull request #1 is validating"));
    assert!(status.summary().contains("#2"));
    assert_eq!(
        status.marker_json(),
        r#"{"state":"queued","reason":"waiting_for_active_candidate","head_sha":"b2","candidate_sha":null,"failures":[],"updated_at":1000}"#
    );
    assert_marker_shape(
        &status.comment_body(),
        serde_json::json!({
            "state": "queued",
            "reason": "waiting_for_active_candidate",
            "head_sha": "b2",
            "candidate_sha": null,
            "failures": [],
            "updated_at": 1000,
        }),
    );

    // A manual hold becomes the visible wait reason without changing the
    // four-state contract.
    harness.apply(Event::ManualPause(ManualControl {
        reason: "maintenance window".into(),
        actor: "alice".into(),
        request_id: Some("req-1".into()),
        at_ms: 1_100,
    }));
    let paused = harness.status(2, 1_100);
    assert_eq!(paused.state, StatusState::Queued);
    assert_eq!(paused.reason, StatusReason::ManuallyPaused);
    assert_eq!(paused.wait_reason.as_deref(), Some("maintenance window"));
}

#[test]
fn validating_status_tracks_candidate_ci_and_merge_pending_copy() {
    let mut harness = Harness::new();
    let create = begin_candidate(&mut harness, 3, "b3");
    let status = harness.status(3, 1_500);
    assert_eq!(status.state, StatusState::Validating);
    assert_eq!(status.reason, StatusReason::CandidateCreating);
    assert_eq!(status.candidate_sha, None);
    assert!(status.checks.is_empty());
    assert_eq!(status.title(), "Validating: building candidate");

    let started = settle_create(&mut harness, &create, BASE, "c3", "t3");
    let status = harness.status(3, 1_600);
    assert_eq!(status.reason, StatusReason::ChecksRunning);
    assert_eq!(status.candidate_sha.as_deref(), Some("c3"));
    assert_eq!(status.head_sha, "b3");
    assert_eq!(status.checks, vec!["ci"]);
    assert_eq!(status.title(), "Validating: required checks running");
    assert!(status.summary().contains("**Candidate:** `c3`"));
    assert!(status.summary().contains("**CI:** `ci`"));
    let marker = parse_status_marker(&status.comment_body()).expect("marker");
    assert_eq!(marker.state, StatusState::Validating);
    assert_eq!(marker.reason, StatusReason::ChecksRunning);
    assert_eq!(marker.candidate_sha.as_deref(), Some("c3"));
    assert_eq!(marker.head_sha, "b3");

    let request_id = pass_checks(&mut harness, &started, 1);
    let status = harness.status(3, 1_700);
    assert_eq!(status.reason, StatusReason::Verifying);
    assert!(status.summary().contains("verifying merge freshness"));
    assert!(status.candidate_sha.as_deref() == Some("c3"));

    let merge = ready(&mut harness, &started, request_id, 2);
    let status = harness.status(3, 1_800);
    assert_eq!(status.state, StatusState::Validating);
    assert_eq!(status.reason, StatusReason::MergePending);
    assert_eq!(
        status.title(),
        "Validating: Validation passed; merge pending"
    );
    assert!(
        status
            .summary()
            .contains("Validation passed; merge pending"),
        "{}",
        status.summary()
    );
    assert_eq!(status.merge_sha, None);

    assert!(harness.state.mark_squash_sent(merge.id));
    let status = harness.status(3, 1_900);
    assert_eq!(status.state, StatusState::Validating);
    assert_eq!(status.reason, StatusReason::MergePending);
    assert_eq!(status.merge_sha, None);
    assert_eq!(
        status.title(),
        "Validating: Validation passed; merge pending"
    );
}

#[test]
fn merged_status_appears_only_after_the_merge_sha_is_confirmed() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 4, "b4", "c4", "t4");
    let request_id = pass_checks(&mut harness, &started, 1);
    let merge = ready(&mut harness, &started, request_id, 2);

    let pending = harness.status(4, 2_000);
    assert_eq!(pending.state, StatusState::Validating);
    assert_eq!(pending.reason, StatusReason::MergePending);
    assert_eq!(pending.merge_sha, None);

    assert!(harness.state.mark_squash_sent(merge.id));
    let pending = harness.status(4, 2_100);
    assert_eq!(pending.state, StatusState::Validating);
    assert_eq!(
        pending.title(),
        "Validating: Validation passed; merge pending"
    );
    assert_eq!(pending.merge_sha, None);
    assert!(!pending.title().starts_with("Merged"));

    harness.settle(
        merge.id,
        2_200,
        CommandOutcome::PullRequestMerged {
            merge_sha: "m4".into(),
            parent_sha: started.base_sha.clone(),
            tree_sha: started.candidate_tree_sha.clone(),
        },
    );
    let merged = harness.status(4, 2_300);
    assert_eq!(merged.state, StatusState::Merged);
    assert_eq!(merged.reason, StatusReason::Merged);
    assert_eq!(merged.merge_sha.as_deref(), Some("m4"));
    assert_eq!(merged.candidate_sha.as_deref(), Some("c4"));
    assert_eq!(merged.head_sha, "b4");
    assert_eq!(merged.title(), "Merged as m4");
    assert!(merged.summary().contains("**Merge commit:** `m4`"));
    assert!(!pending.same_content(&merged));
    let marker = parse_status_marker(&merged.comment_body()).expect("marker");
    assert_eq!(marker.state, StatusState::Merged);
    assert_eq!(marker.reason, StatusReason::Merged);
    assert_eq!(marker.head_sha, "b4");
    assert_eq!(marker.candidate_sha.as_deref(), Some("c4"));
}

#[test]
fn removed_status_carries_reason_failing_check_links_and_next_action() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 5, "b5", "c5", "t5");
    fail_check(&mut harness, &started, "https://ci.example/run/5");

    let status = harness.status(5, 3_000);
    assert_eq!(status.state, StatusState::Removed);
    assert_eq!(status.reason, StatusReason::CheckFailed);
    assert_eq!(status.head_sha, "b5");
    assert_eq!(status.candidate_sha.as_deref(), Some("c5"));
    assert_eq!(
        status.failures,
        vec![StatusFailure {
            name: "ci".into(),
            url: Some("https://ci.example/run/5".into()),
        }]
    );
    assert_eq!(
        status.reason_summary.as_deref(),
        Some("required check `ci` failed")
    );
    assert!(
        status
            .title()
            .contains("Removed: required check `ci` failed")
    );
    assert!(status.summary().contains("https://ci.example/run/5"));
    assert!(
        status
            .summary()
            .contains("Fix the failure, then add the `queue` label again.")
    );
    let marker = parse_status_marker(&status.comment_body()).expect("marker");
    assert_eq!(marker.state, StatusState::Removed);
    assert_eq!(marker.reason, StatusReason::CheckFailed);
    assert_eq!(marker.head_sha, "b5");
    assert_eq!(marker.candidate_sha.as_deref(), Some("c5"));
    assert_eq!(
        marker.failures,
        vec![StatusFailure {
            name: "ci".into(),
            url: Some("https://ci.example/run/5".into()),
        }]
    );

    // The late base-failure evidence must be carried, not dropped. It also
    // changes the visible next action to the base-remediation wording.
    assert!(harness.state.set_status_base_check_failure(
        5,
        BaseCheckFailure {
            name: "ci".into(),
            base_sha: "a1".into(),
            details_url: Some("https://ci.example/base/1".into()),
        },
    ));
    let status = harness.status(5, 3_100);
    let base = status.base_check_failure.as_ref().expect("base evidence");
    assert_eq!(base.name, "ci");
    assert_eq!(
        base.details_url.as_deref(),
        Some("https://ci.example/base/1")
    );
    assert!(status.summary().contains("**Base failure:**"));
    assert!(status.summary().contains("`main@a1`"));
    assert!(status.summary().contains("https://ci.example/base/1"));
    assert!(
        status
            .summary()
            .contains("Wait until `main` is fixed, then add the `queue` label again.")
    );
    assert_eq!(
        status.marker().failures,
        vec![StatusFailure {
            name: "ci".into(),
            url: Some("https://ci.example/run/5".into()),
        }],
        "the marker keeps the PR-head failure; base evidence stays visible"
    );
    assert_eq!(
        status.marker().updated_at_ms,
        3_100,
        "updated_at follows the runtime clock supplied to the snapshot"
    );

    assert!(!harness.state.set_status_base_check_failure(
        5,
        BaseCheckFailure {
            name: "not-ci".into(),
            base_sha: "a1".into(),
            details_url: None,
        },
    ));
}

#[test]
fn same_head_requeue_returns_status_to_queued_and_rebuilds_the_candidate() {
    let mut harness = Harness::new();
    start_candidate(&mut harness, 6, "b6", "c6", "t6");
    let validating = harness.status(6, 4_000);
    assert_eq!(validating.state, StatusState::Validating);
    assert_eq!(validating.reason, StatusReason::ChecksRunning);
    assert_eq!(validating.candidate_sha.as_deref(), Some("c6"));

    // The base moved; the PR head is unchanged. The active candidate is
    // requeued, but the old status must not stay "validating".
    let mut base_moved = pr_obs(6, "b6", 2);
    base_moved.base_sha = "a2".into();
    let commands = harness.observe(base_moved);
    let cleanup = commands
        .iter()
        .find(|command| matches!(command.action, Action::CleanupCandidate { .. }))
        .cloned()
        .expect("candidate cleanup");
    assert_eq!(harness.state.queue, vec![6]);
    assert!(harness.state.active.is_none());

    let requeued = harness.status(6, 4_100);
    assert_eq!(requeued.state, StatusState::Queued);
    assert_eq!(requeued.reason, StatusReason::WaitingForCleanup);
    assert_eq!(requeued.position, Some(1));
    assert_eq!(requeued.head_sha, "b6", "same head SHA");
    assert_eq!(
        requeued.candidate_sha, None,
        "the retired candidate is gone"
    );
    assert_eq!(requeued.title(), "Queued at position 1");
    assert!(!validating.same_content(&requeued));
    assert_ne!(validating.marker_json(), requeued.marker_json());
    assert_ne!(validating.comment_body(), requeued.comment_body());
    let requeued_marker = parse_status_marker(&requeued.comment_body()).expect("marker");
    assert_eq!(requeued_marker.state, StatusState::Queued);
    assert_eq!(requeued_marker.reason, StatusReason::WaitingForCleanup);
    assert_eq!(requeued_marker.head_sha, "b6");
    assert_eq!(requeued_marker.candidate_sha, None);

    // Cleanup completion rebuilds from the new base with the same PR head.
    let rebuilt_commands = harness.settle(cleanup.id, 4_200, CommandOutcome::CandidateCleaned);
    let create = create_command(&rebuilt_commands);
    let rebuilt = harness.status(6, 4_250);
    assert_eq!(rebuilt.state, StatusState::Validating);
    assert_eq!(rebuilt.reason, StatusReason::CandidateCreating);
    assert_eq!(rebuilt.head_sha, "b6");
    assert_eq!(rebuilt.candidate_sha, None);

    let rebuilt = settle_create(&mut harness, &create, "a2", "c6b", "t6b");
    let validating_again = harness.status(6, 4_300);
    assert_eq!(validating_again.state, StatusState::Validating);
    assert_eq!(validating_again.reason, StatusReason::ChecksRunning);
    assert_eq!(validating_again.head_sha, "b6");
    assert_eq!(validating_again.candidate_sha.as_deref(), Some("c6b"));
    assert_eq!(rebuilt.head_sha, "b6");
    assert_ne!(validating.candidate_sha, validating_again.candidate_sha);
    let marker = parse_status_marker(&validating_again.comment_body()).expect("marker");
    assert_eq!(marker.state, StatusState::Validating);
    assert_eq!(marker.head_sha, "b6");
    assert_eq!(marker.candidate_sha.as_deref(), Some("c6b"));
}

#[test]
fn marker_parser_is_strict_and_requires_the_v1_prefix() {
    assert!(parse_status_marker("no marker here").is_none());
    assert!(
        parse_status_marker(
            r#"<!-- mergespan:status v1 {"state":"queued","reason":"queued","head_sha":"b","candidate_sha":null,"failures":[],"updated_at":1,"extra":true} -->"#
        )
        .is_none(),
        "unknown fields are rejected"
    );
    assert!(
        parse_status_marker(
            r#"<!-- mergespan:status v1 {"state":"queued","reason":"queued","head_sha":"b","candidate_sha":null,"failures":[],"updated_at":1} -->"#
        )
        .is_some()
    );
}

#[test]
fn old_checkpoints_without_status_evidence_deserialize_without_backfill() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 9, "b9", "c9", "t9");
    fail_check(&mut harness, &started, "https://ci.example/run/9");
    assert!(harness.state.status_snapshot(9, 5_000).is_some());

    let mut checkpoint = serde_json::to_value(&harness.state).expect("serialize state");
    checkpoint
        .as_object_mut()
        .expect("state object")
        .remove("status_evidence");
    let restored: State = serde_json::from_value(checkpoint).expect("old checkpoint");
    assert!(restored.status_evidence.is_empty());
    assert!(restored.pull_requests.contains_key(&9));
    assert!(
        restored.status_snapshot(9, 5_100).is_none(),
        "exited old pull requests are not backfilled"
    );

    let mut pruned = harness.state;
    pruned.pull_requests.remove(&9);
    assert_eq!(pruned.prune_status_evidence(), 1);
    assert!(pruned.status_evidence.is_empty());
}
