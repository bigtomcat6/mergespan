//! Native tests for the coordinator's crash, retry and fencing logic.
//!
//! These tests never construct a `QueueSession` or touch the network. They
//! drive the coordinator exactly as the Durable Object should: produce a
//! `Work`, persist it, feed back a `WorkResult`.

use std::collections::BTreeSet;

use mergespan_core::{
    CheckConclusion, CheckObservation, CheckSource, CheckState, CheckStatus, ChecksObservation,
    CiMode, CommandOutcome, Event, HeadActor, MergeReadinessObservation, PrState,
    PullRequestObservation,
};

use super::*;
use crate::queue_api::CommandExecution;

fn config() -> Config {
    Config {
        base: "main".into(),
        queue_label: "queue".into(),
        urgent_label: "urgent".into(),
        required_checks: vec!["ci".into()],
        timeout_minutes: 60,
        same_repo_only: true,
        ci_mode: CiMode::QueueOnly,
    }
}

pub(crate) fn coordinator() -> Coordinator {
    let mut coordinator = Coordinator::new("o/r", config(), Some("cfg1".into()));
    // Most tests want deterministic scheduling; reconciliation tests set this
    // back to "due now" explicitly.
    coordinator.state.next_reconcile_at_ms = 9_000_000;
    coordinator
}

fn pr_obs(number: PrNumber, head: &str, base: &str, seq: Seq) -> PullRequestObservation {
    PullRequestObservation {
        number,
        state: PrState::Open,
        draft: false,
        base_ref: "main".into(),
        base_repo_full_name: "o/r".into(),
        head_repo_full_name: "o/r".into(),
        head_sha: head.into(),
        base_sha: base.into(),
        labels: BTreeSet::from(["queue".to_string()]),
        head_actor: HeadActor::External,
        seq,
    }
}

fn success_checks(candidate: &str) -> Vec<CheckObservation> {
    vec![CheckObservation {
        name: "ci".into(),
        head_sha: candidate.into(),
        source: CheckSource::GitHubActions,
        started_at_ms: 0,
        status: CheckStatus::Completed {
            conclusion: CheckConclusion::Success,
        },
        details_url: None,
    }]
}

fn pending_checks(candidate: &str) -> Vec<CheckObservation> {
    vec![CheckObservation {
        name: "ci".into(),
        head_sha: candidate.into(),
        source: CheckSource::GitHubActions,
        started_at_ms: 0,
        status: CheckStatus::InProgress,
        details_url: None,
    }]
}

fn failed_checks(candidate: &str) -> Vec<CheckObservation> {
    vec![CheckObservation {
        name: "ci".into(),
        head_sha: candidate.into(),
        source: CheckSource::GitHubActions,
        started_at_ms: 0,
        status: CheckStatus::Completed {
            conclusion: CheckConclusion::Failure,
        },
        details_url: Some("https://ci.example/1".into()),
    }]
}

fn settle(outcome: CommandOutcome) -> WorkResult {
    WorkResult::Command(Ok(CommandExecution::Settle(outcome)))
}

fn event(event: Event) -> WorkResult {
    WorkResult::Command(Ok(CommandExecution::Event(event)))
}

fn command_of(work: &Work) -> Command {
    match &work.op {
        WorkOp::Command(command) => command.clone(),
        other => panic!("expected a command work item, got {other:?}"),
    }
}

fn next_work(coordinator: &mut Coordinator, now: u64) -> Work {
    loop {
        let work = coordinator.on_alarm(now).expect("expected work");
        if matches!(work.op, WorkOp::VerifyDefaultBranch) {
            // These tests bind the queue to `main`; answer the reconcile
            // default proof with the bound base and continue to real work.
            let bound = coordinator.state.config.base.clone();
            coordinator
                .apply_work(now, work.key, WorkResult::DefaultBranch(Ok(bound)))
                .unwrap();
            continue;
        }
        return work;
    }
}

fn next_command(coordinator: &mut Coordinator, now: u64) -> (Work, Command) {
    loop {
        let work = next_work(coordinator, now);
        let command = command_of(&work);
        if matches!(command.action, Action::VerifyPullRequestHeadReuse { .. }) {
            // Most coordinator tests target the ordinary candidate path.
            // Settle the optional reuse proof as unproven and continue.
            coordinator
                .apply_work(
                    now,
                    work.key,
                    settle(CommandOutcome::PullRequestHeadReuseUnavailable),
                )
                .unwrap();
            continue;
        }
        return (work, command);
    }
}

/// Answer the hint and stop with the candidate's create command pending.
fn boot_queued_pr(coordinator: &mut Coordinator, now: u64) {
    coordinator.on_webhook_hint(now, WebhookHint::PullRequest { number: 1 });
    let work = next_work(coordinator, now);
    assert!(matches!(work.op, WorkOp::ObservePullRequest { number: 1 }));
    coordinator
        .apply_work(
            now,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(
                1, "head1", "base1", work.seq,
            ))),
        )
        .unwrap();
}

/// Close the candidate-creation command with C = cand1/tree1.
fn complete_create(coordinator: &mut Coordinator, now: u64) {
    let (work, command) = loop {
        let (work, command) = next_command(coordinator, now);
        if matches!(command.action, Action::PublishCheckRun { .. }) {
            coordinator
                .apply_work(now, work.key, settle(CommandOutcome::Completed))
                .unwrap();
            continue;
        }
        break (work, command);
    };
    assert!(
        matches!(
            command.action,
            Action::CreateCandidate {
                ref base_sha,
                ref head_sha,
                ..
            } if base_sha == "base1" && head_sha == "head1"
        ),
        "{command:?}"
    );
    coordinator
        .apply_work(
            now,
            work.key,
            settle(CommandOutcome::CandidateCreated {
                base_sha: "base1".into(),
                candidate_sha: "cand1".into(),
                candidate_tree_sha: "tree1".into(),
            }),
        )
        .unwrap();
}

/// Drain display/read commands and stop with the merge command pending.
fn reach_merge(coordinator: &mut Coordinator, now: u64) -> (Work, Command) {
    loop {
        let (work, command) = next_command(coordinator, now);
        match &command.action {
            Action::PublishCheckRun { .. } => {
                coordinator
                    .apply_work(now, work.key, settle(CommandOutcome::Completed))
                    .unwrap();
            }
            Action::VerifyCandidateChecks { candidate_sha } => {
                coordinator
                    .apply_work(
                        now,
                        work.key,
                        event(Event::ChecksObserved(ChecksObservation {
                            pr: command.pr,
                            generation: command.generation,
                            candidate_sha: candidate_sha.clone(),
                            checks: success_checks(candidate_sha),
                            seq: work.seq,
                        })),
                    )
                    .unwrap();
            }
            Action::VerifyMergeReadiness {
                head_sha,
                base_sha,
                candidate_sha,
                ..
            } => {
                let mut pull_request = pr_obs(command.pr, head_sha, base_sha, work.seq);
                pull_request.base_sha = base_sha.clone();
                coordinator
                    .apply_work(
                        now,
                        work.key,
                        event(Event::MergeReadinessObserved(MergeReadinessObservation {
                            request_id: command.id,
                            pr: command.pr,
                            generation: command.generation,
                            pull_request,
                            base_sha: base_sha.clone(),
                            candidate_ref_sha: candidate_sha.clone(),
                            candidate_tree_sha: "tree1".into(),
                        })),
                    )
                    .unwrap();
            }
            Action::MergePullRequest { .. } => return (work, command),
            other => panic!("unexpected command before merge: {other:?}"),
        }
    }
}

pub(crate) fn create_and_reach_merge(coordinator: &mut Coordinator, now: u64) -> (Work, Command) {
    boot_queued_pr(coordinator, now);
    complete_create(coordinator, now);
    reach_merge(coordinator, now)
}

#[test]
fn status_comment_is_synthesized_from_the_core_snapshot() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 700);
    let entry = queue
        .state
        .outbox
        .values()
        .find(|entry| is_status_comment(&entry.command.action))
        .expect("a queued pull request gets one status publication");
    assert!(entry.command.id >= STATUS_COMMAND_ID_BASE);
    assert_eq!(
        entry.command.generation,
        queue.state.core.pull_requests[&1].generation
    );
    let Action::Comment { body, .. } = &entry.command.action else {
        unreachable!()
    };
    let marker = mergespan_core::parse_status_marker(body).expect("canonical strict marker");
    // The core pumps immediately after the enqueue transition, so the first
    // published snapshot is the candidate-building state.
    assert_eq!(marker.state, mergespan_core::StatusState::Validating);
    assert_eq!(
        marker.reason,
        mergespan_core::StatusReason::CandidateCreating
    );
    assert_eq!(marker.head_sha, "head1");
    assert_eq!(marker.candidate_sha, None);
    assert!(marker.failures.is_empty());
}

#[test]
fn unchanged_status_does_not_republish_on_a_timer() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 701);
    let status_count = |queue: &Coordinator| {
        queue
            .state
            .outbox
            .values()
            .filter(|entry| is_status_comment(&entry.command.action))
            .count()
    };
    assert_eq!(status_count(&queue), 1);
    queue.apply_core_event(701, Event::Timer { now_ms: 701 });
    assert_eq!(
        status_count(&queue),
        1,
        "updated_at alone must not enqueue another publication"
    );
}

#[test]
fn status_update_during_an_in_flight_publication_is_not_lost() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 730);
    let (_, status) = loop {
        let (work, command) = next_command(&mut queue, 730);
        if is_status_comment(&command.action) {
            break (work, command);
        }
        queue
            .apply_work(730, work.key, settle(CommandOutcome::Completed))
            .unwrap();
    };
    // The older publication is already handed to GitHub; its body must not be
    // replaced under the execution that is in flight.
    queue.state.outbox.get_mut(&status.id).unwrap().phase = OutboxPhase::Sending;
    queue.apply_core_event(
        730,
        Event::ManualPause(mergespan_core::ManualControl {
            reason: "maintenance".into(),
            actor: "alice".into(),
            request_id: Some("hold-1".into()),
            at_ms: 730,
        }),
    );
    let statuses: Vec<&OutboxEntry> = queue
        .state
        .outbox
        .values()
        .filter(|entry| is_status_comment(&entry.command.action))
        .collect();
    assert_eq!(
        statuses.len(),
        2,
        "a new publication follows the in-flight one"
    );
    let newest = statuses
        .iter()
        .max_by_key(|entry| entry.command.id)
        .unwrap();
    let Action::Comment { body, .. } = &newest.command.action else {
        unreachable!()
    };
    assert!(body.contains("Queue manually paused: maintenance"));
    let old = queue.state.outbox.get(&status.id).unwrap();
    let Action::Comment { body, .. } = &old.command.action else {
        unreachable!()
    };
    assert!(
        !body.contains("Queue manually paused: maintenance"),
        "the already-issued command keeps its exact body"
    );
}

#[test]
fn status_comment_failure_cannot_block_the_queue() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 720);
    let (status_work, status) = loop {
        let (work, command) = next_command(&mut queue, 720);
        if is_status_comment(&command.action) {
            break (work, command);
        }
        queue
            .apply_work(720, work.key, settle(CommandOutcome::Completed))
            .unwrap();
    };
    assert!(is_status_comment(&status.action));
    queue
        .apply_work(
            720,
            status_work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked("github unavailable".into()))),
        )
        .unwrap();
    assert!(!queue.is_blocked(), "a display publication never blocks");
    assert!(
        queue
            .state
            .outbox
            .values()
            .all(|entry| !is_status_comment(&entry.command.action)),
        "the failed display command is dropped, not parked"
    );
}

fn paused_check_for(queue: &Coordinator, pr: PrNumber) -> Option<&OutboxEntry> {
    queue
        .state
        .outbox
        .values()
        .filter(|entry| entry.command.pr == pr && is_paused_check(&entry.command.action))
        .max_by_key(|entry| entry.command.id)
}

fn status_comment_for(queue: &Coordinator, pr: PrNumber) -> Option<&OutboxEntry> {
    queue
        .state
        .outbox
        .values()
        .filter(|entry| entry.command.pr == pr && is_status_comment(&entry.command.action))
        .max_by_key(|entry| entry.command.id)
}

fn drain_feedback(queue: &mut Coordinator, now: u64) -> Vec<Command> {
    let mut commands = Vec::new();
    while let Some(work) = queue.on_alarm(now) {
        let command = command_of(&work);
        assert!(
            is_blocked_feedback(&command.action),
            "unexpected work while paused: {command:?}"
        );
        assert_ne!(action_class(&command.action), ActionClass::CriticalMutation);
        queue
            .apply_work(now, work.key, settle(CommandOutcome::Completed))
            .unwrap();
        commands.push(command);
    }
    commands
}

#[test]
fn blocked_critical_failure_publishes_paused_check_and_status_comment() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 800);
    let (work, create) = next_command(&mut queue, 800);
    assert!(matches!(create.action, Action::CreateCandidate { .. }));

    queue
        .apply_work(
            800,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked(
                "configuration at base differs".into(),
            ))),
        )
        .unwrap();

    assert!(queue.is_blocked());
    assert_eq!(
        queue.state.core.paused.as_ref().unwrap().reason,
        mergespan_core::PauseReason::CommandFailure
    );
    let check = paused_check_for(&queue, 1).expect("blocked PR gets a paused check");
    let Action::PublishCheckRun {
        state,
        title,
        summary,
        head_sha,
        ..
    } = &check.command.action
    else {
        unreachable!()
    };
    assert_eq!(state, &CheckState::Failure);
    assert_eq!(title.as_deref(), Some("Queue paused"));
    assert_eq!(head_sha, "head1");
    assert!(summary.contains("configuration at base differs"));
    assert!(summary.contains("maintainer"));

    let status = status_comment_for(&queue, 1).expect("single status comment");
    let Action::Comment { body, .. } = &status.command.action else {
        unreachable!()
    };
    let marker = mergespan_core::parse_status_marker(body).expect("well-formed marker");
    assert_eq!(marker.reason, mergespan_core::StatusReason::QueuePaused);
    assert_eq!(marker.state, mergespan_core::StatusState::Validating);
    assert!(body.contains("configuration at base differs"));
    assert!(body.contains("maintainer"));
    assert!(queue.state.has_blocked_feedback());

    let before = queue.state.outbox.len();
    let drained = drain_feedback(&mut queue, 800);
    assert!(
        drained.len() >= 2,
        "check and comment are separate outbox work"
    );
    assert!(queue.is_blocked());
    assert_eq!(queue.state.outbox.len(), before - drained.len());
    assert!(queue.next_alarm_at_ms(800).is_none());
}

#[test]
fn blocking_preserves_an_in_flight_normal_status_and_follows_with_paused() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 805);
    let normal_status_id = status_comment_for(&queue, 1).unwrap().command.id;
    let normal = queue.state.outbox.get_mut(&normal_status_id).unwrap();
    normal.phase = OutboxPhase::Ambiguous;
    normal.next_attempt_at_ms = 99_000;
    let (work, _) = next_command(&mut queue, 805);
    queue
        .apply_work(
            805,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked(
                "configuration at base differs".into(),
            ))),
        )
        .unwrap();

    // The already-handed normal body is not replaced under its sender, but
    // its replay is fenced so a late retry cannot publish it after the pause.
    let old = queue.state.outbox.get(&normal_status_id).unwrap();
    assert!(old.superseded);
    let Action::Comment { body, .. } = &old.command.action else {
        unreachable!()
    };
    let marker = mergespan_core::parse_status_marker(body).expect("well-formed marker");
    assert_eq!(
        marker.reason,
        mergespan_core::StatusReason::CandidateCreating
    );
    let paused = status_comment_for(&queue, 1).unwrap();
    let paused_status_id = paused.command.id;
    assert_ne!(paused_status_id, normal_status_id);
    let Action::Comment { body, .. } = &paused.command.action else {
        unreachable!()
    };
    let marker = mergespan_core::parse_status_marker(body).expect("well-formed marker");
    assert_eq!(marker.reason, mergespan_core::StatusReason::QueuePaused);
    assert!(body.contains("configuration at base differs"));

    // A stale settlement may still return after the change. It can only
    // discard itself; it must not be backed off and replayed on top of the
    // paused publication.
    queue
        .apply_work(
            806,
            WorkKey::Command(normal_status_id),
            WorkResult::Command(Ok(CommandExecution::Retry(
                "old status response lost".into(),
            ))),
        )
        .unwrap();
    assert!(!queue.state.outbox.contains_key(&normal_status_id));
    let current = status_comment_for(&queue, 1).unwrap();
    assert_eq!(current.command.id, paused_status_id);
    let Action::Comment { body, .. } = &current.command.action else {
        unreachable!()
    };
    assert!(body.contains("queue paused"));
}

#[test]
fn queue_label_hint_during_pause_publishes_paused_feedback_without_critical_work() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 810);
    let (work, _) = next_command(&mut queue, 810);
    queue
        .apply_work(
            810,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked(
                "configuration at base differs".into(),
            ))),
        )
        .unwrap();
    assert!(queue.is_blocked());
    drain_feedback(&mut queue, 810);
    assert!(queue.next_alarm_at_ms(810).is_none());

    // A pull request tagged while the queue is paused is still discovered
    // through the ordinary hint path. Its observation cannot start a
    // candidate because the core is parked.
    queue.on_webhook_hint(811, WebhookHint::PullRequest { number: 2 });
    assert_eq!(queue.next_alarm_at_ms(811), Some(811));
    let work = queue.on_alarm(811).expect("hint read while paused");
    assert!(matches!(work.op, WorkOp::ObservePullRequest { number: 2 }));
    queue
        .apply_work(
            811,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(
                2, "head2", "base1", work.seq,
            ))),
        )
        .unwrap();

    assert_eq!(
        queue.state.core.active.as_ref().map(|active| active.pr),
        Some(1),
        "the blocked candidate is not replaced"
    );
    assert!(queue.state.core.pull_requests[&2].queue.is_some());
    assert!(
        queue
            .state
            .outbox
            .values()
            .filter(|entry| entry.command.pr == 2)
            .all(|entry| action_class(&entry.command.action) != ActionClass::CriticalMutation),
        "a paused queue enqueues no critical command for the new PR"
    );
    let check = paused_check_for(&queue, 2).expect("newly queued PR gets a paused check");
    let Action::PublishCheckRun {
        state,
        title,
        summary,
        ..
    } = &check.command.action
    else {
        unreachable!()
    };
    assert_eq!(state, &CheckState::Queued { position: 1 });
    assert!(title.as_deref().unwrap().ends_with("(queue paused)"));
    assert!(summary.contains("configuration at base differs"));
    assert!(summary.contains("maintainer"));
    let status = status_comment_for(&queue, 2).expect("newly queued PR gets a status comment");
    let Action::Comment { body, .. } = &status.command.action else {
        unreachable!()
    };
    let marker = mergespan_core::parse_status_marker(body).expect("well-formed marker");
    assert_eq!(marker.state, mergespan_core::StatusState::Queued);
    assert_eq!(marker.reason, mergespan_core::StatusReason::QueuePaused);
    assert!(body.contains("configuration at base differs"));
    assert!(body.contains("maintainer"));
}

#[test]
fn urgent_label_during_pause_cannot_preempt_the_blocked_attempt() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 812);
    let (work, create) = next_command(&mut queue, 812);
    queue
        .apply_work(
            812,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked(
                "configuration at base differs".into(),
            ))),
        )
        .unwrap();
    drain_feedback(&mut queue, 812);

    queue.on_webhook_hint(813, WebhookHint::PullRequest { number: 2 });
    let work = queue.on_alarm(813).expect("hint read while paused");
    assert!(matches!(work.op, WorkOp::ObservePullRequest { number: 2 }));
    let mut urgent = pr_obs(2, "head2", "base1", work.seq);
    urgent.labels = BTreeSet::from(["queue".to_string(), "urgent".to_string()]);
    queue
        .apply_work(
            813,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(urgent)),
        )
        .unwrap();

    assert_eq!(
        queue.state.core.active.as_ref().map(|active| active.pr),
        Some(1),
        "the paused attempt is still the active one"
    );
    assert!(
        queue
            .state
            .outbox
            .values()
            .all(|entry| !matches!(entry.command.action, Action::CleanupCandidate { .. })),
        "urgent cannot emit a cleanup for the paused attempt"
    );
    let critical: Vec<&OutboxEntry> = queue
        .state
        .outbox
        .values()
        .filter(|entry| action_class(&entry.command.action) == ActionClass::CriticalMutation)
        .collect();
    assert_eq!(critical.len(), 1);
    assert_eq!(critical[0].command.id, create.id);
    let check = paused_check_for(&queue, 2).expect("urgent PR still gets paused feedback");
    let Action::PublishCheckRun {
        state,
        title,
        summary,
        ..
    } = &check.command.action
    else {
        unreachable!()
    };
    assert_eq!(state, &CheckState::Queued { position: 1 });
    assert!(title.as_deref().unwrap().contains("urgent"));
    assert!(title.as_deref().unwrap().ends_with("(queue paused)"));
    assert!(summary.contains("configuration at base differs"));
}

#[test]
fn paused_queue_never_returns_a_critical_command() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 820);
    let (work, create) = next_command(&mut queue, 820);
    queue
        .apply_work(
            820,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked("label removal failed".into()))),
        )
        .unwrap();
    assert!(queue.is_blocked());

    // A new observation is consumed without ever selecting the parked create
    // or any other critical mutation.
    let seq = queue.allocate_seq();
    queue.apply_observation(821, pr_obs(2, "head2", "base1", seq));
    let mut observed_hint = false;
    loop {
        let Some(work) = queue.on_alarm(821) else {
            break;
        };
        match &work.op {
            WorkOp::Command(command) => {
                assert_ne!(
                    action_class(&command.action),
                    ActionClass::CriticalMutation,
                    "critical command escaped the pause: {command:?}"
                );
                assert!(is_blocked_feedback(&command.action));
                queue
                    .apply_work(821, work.key, settle(CommandOutcome::Completed))
                    .unwrap();
            }
            WorkOp::ObservePullRequest { number } => {
                observed_hint = true;
                assert_eq!(*number, 2);
                queue
                    .apply_work(
                        821,
                        work.key,
                        WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(
                            2, "head2", "base1", work.seq,
                        ))),
                    )
                    .unwrap();
            }
            other => panic!("unexpected work while paused: {other:?}"),
        }
    }
    assert!(!observed_hint);
    assert!(queue.next_alarm_at_ms(821).is_none());
    let critical: Vec<&OutboxEntry> = queue
        .state
        .outbox
        .values()
        .filter(|entry| action_class(&entry.command.action) == ActionClass::CriticalMutation)
        .collect();
    assert_eq!(critical.len(), 1, "only the parked command remains");
    assert_eq!(critical[0].command.id, create.id);
    assert_eq!(critical[0].phase, OutboxPhase::Blocked);
}

#[test]
fn resume_restores_normal_check_and_status_comment() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 830);
    let (work, create) = next_command(&mut queue, 830);
    queue
        .apply_work(
            830,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked(
                "configuration at base differs".into(),
            ))),
        )
        .unwrap();
    let paused_check_id = paused_check_for(&queue, 1).unwrap().command.id;
    let status_id = status_comment_for(&queue, 1).unwrap().command.id;

    assert!(queue.resume(831));
    assert!(!queue.is_blocked());
    assert!(queue.state.core.paused.is_none());
    assert!(paused_check_for(&queue, 1).is_none());
    assert!(
        !queue.state.outbox.contains_key(&paused_check_id),
        "the normal check supersedes the paused check"
    );
    let normal_check = queue
        .state
        .outbox
        .values()
        .filter(|entry| {
            entry.command.pr == 1
                && matches!(entry.command.action, Action::PublishCheckRun { .. })
                && !is_paused_check(&entry.command.action)
        })
        .max_by_key(|entry| entry.command.id)
        .expect("normal check restored");
    let Action::PublishCheckRun { state, summary, .. } = &normal_check.command.action else {
        unreachable!()
    };
    assert_eq!(state, &CheckState::Validating);
    assert!(summary.contains("Validating"));
    assert!(!summary.contains("configuration at base differs"));
    assert!(!summary.contains("maintainer"));

    let status = queue.state.outbox.get(&status_id).unwrap();
    let Action::Comment { body, .. } = &status.command.action else {
        unreachable!()
    };
    let marker = mergespan_core::parse_status_marker(body).expect("well-formed marker");
    assert_eq!(
        marker.reason,
        mergespan_core::StatusReason::CandidateCreating
    );
    assert!(!body.contains("queue paused"));
    assert!(!body.contains("maintainer"));
    assert_eq!(
        queue.state.outbox[&create.id].phase,
        OutboxPhase::Ready,
        "the operator resume releases the parked command"
    );
}

#[test]
fn resume_preserves_raw_squash_refusal_and_details_link() {
    let mut queue = coordinator();
    let (_, _) = create_and_reach_merge(&mut queue, 200);
    let (generation, head_sha) = {
        let active = queue.state.core.active.as_ref().unwrap();
        (active.generation, active.pr_head_sha.clone())
    };
    let raw = mergespan_core::PublishedCheck {
        generation,
        head_sha: head_sha.clone(),
        state: CheckState::Validating,
        summary: "squash refused: Required check is pending; retrying within the validation window"
            .into(),
        details_url: Some("https://ci.example/runs/1".into()),
        hold: None,
    };
    queue
        .state
        .core
        .pull_requests
        .get_mut(&1)
        .unwrap()
        .last_check = Some(raw.clone());

    // An unrelated critical failure parks the queue while the refusal attempt
    // is still active.
    let blocked_command = Command {
        id: 900_000,
        pr: 2,
        generation: 1,
        action: Action::RemoveLabel {
            label: "queue".into(),
        },
    };
    queue.block(
        900,
        blocked_command.id,
        &blocked_command,
        "label removal failed".into(),
    );
    assert!(queue.is_blocked());
    assert!(paused_check_for(&queue, 1).is_some());

    assert!(queue.resume(901));
    let normal_check = queue
        .state
        .outbox
        .values()
        .filter(|entry| {
            entry.command.pr == 1
                && matches!(entry.command.action, Action::PublishCheckRun { .. })
                && !is_paused_check(&entry.command.action)
        })
        .max_by_key(|entry| entry.command.id)
        .expect("normal check restored");
    let Action::PublishCheckRun {
        summary,
        details_url,
        ..
    } = &normal_check.command.action
    else {
        unreachable!()
    };
    assert!(summary.contains("squash refused:"));
    assert!(summary.contains("retrying within the validation window"));
    assert_eq!(
        details_url.as_deref(),
        Some("https://ci.example/runs/1"),
        "the refusal details link must survive resume"
    );
    assert_eq!(
        queue.state.core.pull_requests[&1].last_check.as_ref(),
        Some(&raw),
        "raw refusal evidence must not be overwritten by the rendered check"
    );
}

#[test]
fn in_flight_paused_status_is_preserved_and_a_normal_publication_follows() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 840);
    let (work, _) = next_command(&mut queue, 840);
    queue
        .apply_work(
            840,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked(
                "configuration at base differs".into(),
            ))),
        )
        .unwrap();
    let paused_check_id = paused_check_for(&queue, 1).unwrap().command.id;
    let paused_status_id = status_comment_for(&queue, 1).unwrap().command.id;
    let paused_generation = queue.state.outbox[&paused_status_id].command.generation;
    queue.state.outbox.get_mut(&paused_status_id).unwrap().phase = OutboxPhase::Sending;
    queue.session_mut().status_comments.insert(
        1,
        crate::queue_api::StatusCommentIntent {
            generation: paused_generation,
            marker_prefix: STATUS_MARKER_PREFIX.to_owned(),
            comment_id: Some(501),
            body_hash: Some(77),
            ambiguous_create: None,
        },
    );

    assert!(queue.resume(841));
    // The in-flight paused body is never rewritten under its sender, but its
    // obsolete replay is fenced.
    let old = queue.state.outbox.get(&paused_status_id).unwrap();
    assert!(old.superseded);
    let Action::Comment { body, .. } = &old.command.action else {
        unreachable!()
    };
    assert!(body.contains("configuration at base differs"));
    let normal = status_comment_for(&queue, 1).unwrap();
    let normal_status_id = normal.command.id;
    assert_ne!(normal_status_id, paused_status_id);
    let Action::Comment { body, .. } = &normal.command.action else {
        unreachable!()
    };
    let marker = mergespan_core::parse_status_marker(body).expect("well-formed marker");
    assert_eq!(
        marker.reason,
        mergespan_core::StatusReason::CandidateCreating
    );
    assert!(!body.contains("queue paused"));
    assert!(
        !queue.state.outbox.contains_key(&paused_check_id),
        "the restored check removes the stale paused check"
    );
    let normal_check = queue
        .state
        .outbox
        .values()
        .find(|entry| {
            entry.command.pr == 1
                && matches!(entry.command.action, Action::PublishCheckRun { .. })
                && !is_paused_check(&entry.command.action)
        })
        .expect("normal check restored");
    assert!(normal_check.command.id > paused_check_id);

    // The old send may settle with a retry after the normal publication was
    // enqueued. It can only remove itself; it must not be backed off and
    // replayed behind the newer body. The confirmed comment id stays usable.
    queue
        .apply_work(
            841,
            WorkKey::Command(paused_status_id),
            WorkResult::Command(Ok(CommandExecution::Retry(
                "paused status response lost".into(),
            ))),
        )
        .unwrap();
    assert!(!queue.state.outbox.contains_key(&paused_status_id));
    assert_eq!(
        queue.session().status_comments[&1].comment_id,
        Some(501),
        "the legitimate in-flight comment binding survives settlement"
    );
    let current = status_comment_for(&queue, 1).unwrap();
    assert_eq!(current.command.id, normal_status_id);
    let Action::Comment { body, .. } = &current.command.action else {
        unreachable!()
    };
    assert!(!body.contains("queue paused"));
}

#[test]
fn blocked_status_comment_create_is_allowed_but_other_creates_are_not() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 850);
    let (work, _) = next_command(&mut queue, 850);
    queue
        .apply_work(
            850,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked(
                "configuration at base differs".into(),
            ))),
        )
        .unwrap();
    let status_id = status_comment_for(&queue, 1).unwrap().command.id;
    let work = queue.issue_command(status_id, 851, false).unwrap();
    let generation = match &work.op {
        WorkOp::Command(command) => command.generation,
        _ => unreachable!(),
    };
    let claim = crate::queue_api::StatusCommentIntent {
        generation,
        marker_prefix: STATUS_MARKER_PREFIX.to_owned(),
        comment_id: None,
        body_hash: None,
        ambiguous_create: Some(status_id),
    };
    assert!(queue.checkpoint_status_comment_create(&work, &claim));

    let ordinary = queue.allocate_core_command(
        1,
        generation,
        Action::Comment {
            body: "ordinary feedback".into(),
            reply_to: None,
            check_failure: None,
        },
    );
    queue.enqueue(ordinary.clone());
    let work = queue.issue_command(ordinary.id, 852, false).unwrap();
    assert!(
        !queue.checkpoint_status_comment_create(&work, &claim),
        "a blocked queue cannot authorize another create"
    );
}

#[test]
fn check_run_cache_compacts_to_the_current_attempt_and_keeps_legacy() {
    use crate::queue_api::{check_external_id, legacy_check_external_id};
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 710);
    let generation = queue.state.core.pull_requests[&1].generation;
    let current = check_external_id(5, 1, generation, "head1");
    let stale = check_external_id(5, 1, generation.saturating_add(1), "head1");
    let legacy = legacy_check_external_id(5, 1, "head1");
    queue.session_mut().check_runs.insert(current.clone(), 1);
    queue.session_mut().check_runs.insert(stale.clone(), 2);
    queue.session_mut().check_runs.insert(legacy.clone(), 3);
    queue.on_alarm(710);
    let cache = &queue.session().check_runs;
    assert!(cache.contains_key(&current), "current attempt is retained");
    assert!(!cache.contains_key(&stale), "another generation is dropped");
    assert!(
        cache.contains_key(&legacy),
        "a pre-attempt identity stays while its head is live"
    );
}

#[test]
fn legacy_check_survives_an_external_head_publication() {
    use crate::queue_api::legacy_check_external_id;
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 720);
    let generation = queue.state.core.pull_requests[&1].generation;
    let legacy = legacy_check_external_id(5, 1, "head1");
    queue.session_mut().check_runs.insert(legacy.clone(), 3);

    // External push removes the queued attempt and publishes its terminal
    // failure on the new head. The old head's legacy check id must survive
    // until that publication can retire the exact old run.
    let record = queue.state.core.pull_requests.get_mut(&1).unwrap();
    record.queue = None;
    record.head_sha = "head2".into();
    let command = queue.allocate_core_command(
        1,
        generation,
        Action::PublishCheckRun {
            name: mergespan_core::CHECK_NAME.into(),
            head_sha: "head2".into(),
            state: CheckState::Failure,
            title: None,
            summary: "Head moved from head1 to head2 by someone other than MergeSpan".into(),
            details_url: None,
            retire_head_sha: Some("head1".into()),
        },
    );
    queue.enqueue(command);
    queue.compact_history();
    assert!(
        queue.session().check_runs.contains_key(&legacy),
        "the old-head identity must survive until the terminal publication retires it"
    );
}

#[test]
fn webhook_hint_is_only_a_hint_and_dedupes() {
    let mut coordinator = coordinator();
    coordinator.on_webhook_hint(10, WebhookHint::PullRequest { number: 1 });
    coordinator.on_webhook_hint(11, WebhookHint::PullRequest { number: 1 });

    assert!(coordinator.state.core.pull_requests.is_empty());
    assert_eq!(coordinator.state.hints.len(), 1);

    let work = next_work(&mut coordinator, 11);
    assert!(matches!(work.op, WorkOp::ObservePullRequest { number: 1 }));
    assert_eq!(work.backstop_at_ms, 11 + INFLIGHT_BACKSTOP_MS);

    coordinator
        .apply_work(
            11,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(
                1, "head1", "base1", work.seq,
            ))),
        )
        .unwrap();
    assert!(coordinator.state.hints.is_empty());
    assert_eq!(coordinator.state.core.pull_requests[&1].head_sha, "head1");
}

#[test]
fn queued_pr_persists_inflight_before_create_send() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 100);

    let (work, command) = next_command(&mut coordinator, 100);
    assert!(matches!(command.action, Action::CreateCandidate { .. }));
    assert!(!work.recovery);
    assert_eq!(
        coordinator.state.outbox[&command.id].phase,
        OutboxPhase::Sending
    );
    assert_eq!(coordinator.state.outbox[&command.id].attempts, 1);

    // Simulate the platform persisting this exact state before the network.
    let encoded = coordinator.encode().unwrap();
    let restored = Coordinator::decode(&encoded).unwrap();
    assert_eq!(
        restored.state.outbox[&command.id].phase,
        OutboxPhase::Sending
    );
    assert_eq!(restored.state.core.active.as_ref().unwrap().pr, 1);
}

#[test]
fn create_crash_replays_as_read_first_recovery() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 100);
    let (_, command) = next_command(&mut coordinator, 100);

    let encoded = coordinator.encode().unwrap();
    let mut restored = Coordinator::decode(&encoded).unwrap();

    let (work, replayed) = next_command(&mut restored, 101);
    assert_eq!(replayed.id, command.id);
    assert!(work.recovery);
    assert!(matches!(replayed.action, Action::CreateCandidate { .. }));
    assert_eq!(
        restored.state.outbox[&command.id].phase,
        OutboxPhase::Recovering
    );
}

#[test]
fn merge_crash_replays_as_read_first_recovery() {
    let mut coordinator = coordinator();
    let (work, command) = create_and_reach_merge(&mut coordinator, 200);
    assert!(matches!(command.action, Action::MergePullRequest { .. }));
    assert!(!work.recovery);
    let mut before_handoff = Coordinator::decode(&coordinator.encode().unwrap()).unwrap();
    let (replayed, _) = next_command(&mut before_handoff, 201);
    assert!(!replayed.recovery, "preflight crash must not imply a PUT");
    assert!(coordinator.mark_squash_sent(command.id));
    assert_eq!(
        coordinator.state.outbox[&command.id].phase,
        OutboxPhase::Sending
    );

    let encoded = coordinator.encode().unwrap();
    let mut restored = Coordinator::decode(&encoded).unwrap();
    assert_eq!(restored.state.core.active.as_ref().unwrap().pr, 1);

    let (replayed_work, replayed) = next_command(&mut restored, 201);
    assert_eq!(replayed.id, command.id);
    assert!(replayed_work.recovery);
    assert!(matches!(replayed.action, Action::MergePullRequest { .. }));

    restored
        .apply_work(
            201,
            replayed_work.key,
            settle(CommandOutcome::PullRequestMerged {
                merge_sha: "merge1".into(),
                parent_sha: "base1".into(),
                tree_sha: "tree1".into(),
            }),
        )
        .unwrap();

    assert!(restored.state.core.active.is_none());
    assert!(restored.state.core.paused.is_none());
    assert_eq!(restored.state.core.pull_requests[&1].state, PrState::Merged);
    // Post-merge success check plus candidate cleanup are queued.
    assert!(restored
        .state
        .outbox
        .values()
        .any(|entry| matches!(entry.command.action, Action::CleanupCandidate { .. })));
}

#[test]
fn persisted_pr_hints_preempt_before_but_not_after_squash_handoff() {
    let mut queue = coordinator();
    let (_, merge) = create_and_reach_merge(&mut queue, 200);
    let mut handed_off = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    assert!(handed_off.mark_squash_sent(merge.id));

    for (queue, sent) in [(&mut queue, false), (&mut handed_off, true)] {
        queue.on_webhook_hint(201, WebhookHint::PullRequest { number: 2 });
        queue.on_webhook_hint(201, WebhookHint::PullRequest { number: 2 });
        assert_eq!(queue.state.hints.len(), 1);
        assert!(!queue.mark_squash_sent(merge.id));
        if sent {
            let (work, command) = next_command(queue, 201);
            assert_eq!(command.id, merge.id);
            assert!(work.recovery);
            queue
                .apply_work(
                    201,
                    work.key,
                    WorkResult::Command(Ok(CommandExecution::Retry("unknown".into()))),
                )
                .unwrap();
        }
        loop {
            let work = next_work(queue, 201);
            if let WorkOp::Command(command) = &work.op {
                assert!(matches!(command.action, Action::PublishCheckRun { .. }));
                queue
                    .apply_work(201, work.key, settle(CommandOutcome::Completed))
                    .unwrap();
                continue;
            }
            assert_eq!(work.key, WorkKey::Hint(2));
            let mut urgent = pr_obs(2, "head2", "base1", work.seq);
            urgent.labels.insert("urgent".into());
            queue
                .apply_work(
                    201,
                    work.key,
                    WorkResult::PullRequest(PullRequestFetch::Found(urgent)),
                )
                .unwrap();
            break;
        }
        assert_eq!(queue.state.outbox.contains_key(&merge.id), sent);
        assert_eq!(queue.state.core.pending_cleanup.is_empty(), sent);
    }
}

#[test]
fn persisted_candidate_hint_fences_both_checkpoints_and_revocation_precedes_urgent_work() {
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 200);
    let Action::MergePullRequest {
        branch,
        head_sha,
        base_sha,
        candidate_sha,
        candidate_tree_sha,
        ..
    } = &merge.action
    else {
        unreachable!()
    };
    queue.session_mut().merges.insert(
        merge.id,
        crate::queue_api::MergeIntent {
            pr: merge.pr,
            generation: merge.generation,
            branch: branch.clone(),
            head_sha: head_sha.clone(),
            base_sha: base_sha.clone(),
            candidate_sha: candidate_sha.clone(),
            candidate_tree_sha: candidate_tree_sha.clone(),
            accepted_sha: None,
            gate_may_be_green: false,
            deadline_skipped_put: false,
            attempt_check_identity: true,
            reuse_pr_head: false,
        },
    );
    let candidate_signal = || Signal::Checks(candidate_sha.clone());
    let pending: BTreeSet<_> = serde_json::from_str(
        &serde_json::to_string(&[candidate_signal(), candidate_signal()]).unwrap(),
    )
    .unwrap();
    assert_eq!(pending.len(), 1);
    let context = queue.session().clone();
    assert!(!queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Gate,
        &pending,
        &context
    ));
    assert!(queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Gate,
        &BTreeSet::from([Signal::Checks(head_sha.clone())]),
        &context,
    ));
    assert!(!queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Handoff,
        &pending,
        &context
    ));
    assert!(!queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Handoff,
        &BTreeSet::from([Signal::Pull(2)]),
        &context,
    ));

    // Ingress vetoes a PUT, but not its result. An earlier work cursor cannot
    // record evidence, and only the current command's exact proof is copied.
    let mut sent = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    assert!(sent.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Handoff,
        &BTreeSet::new(),
        &context
    ));
    let mut response = sent.session().clone();
    response.record_squash_refusal(&merge, "Required status check is expected".into());
    assert!(!sent.checkpoint_squash(
        merge.id,
        work.seq - 1,
        SquashCheckpoint::Refused,
        &pending,
        &response
    ));
    assert!(!sent.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Refused,
        &pending,
        &context
    ));
    assert!(sent.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Refused,
        &pending,
        &response
    ));
    let mut sent = Coordinator::decode(&sent.encode().unwrap()).unwrap();
    assert_eq!(sent.session().squash_refusals, response.squash_refusals);
    let (replay, command) = next_command(&mut sent, 201);
    assert_eq!(command, merge);
    assert!(replay.recovery);
    assert!(!sent.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Refused,
        &pending,
        &response
    ));

    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    let now = 201 + queue.state.config.timeout_ms();
    queue.on_webhook_hint(now, WebhookHint::PullRequest { number: 2 });
    queue.state.outbox.get_mut(&merge.id).unwrap().attempts = MAX_ATTEMPTS;
    let (work, command) = next_command(&mut queue, now);
    assert_eq!(command.id, merge.id);
    assert!(
        !work.recovery,
        "gate-only recovery does not imply an outbound squash"
    );
    queue
        .apply_work(
            now,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Retry("revocation unavailable".into()))),
        )
        .unwrap();
    assert!(!queue.is_blocked());
    assert!(queue.on_alarm(now).is_none());
    assert!(queue.state.hints.contains_key(&2));
    assert!(
        queue.state.core.pending_cleanup.is_empty(),
        "timeout cannot discard a possibly green gate"
    );
    let retry_at = queue.next_alarm_at_ms(now).unwrap();
    assert!(retry_at > now);
    let (work, command) = next_command(&mut queue, retry_at);
    assert_eq!(command.id, merge.id);
    queue
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = false;
    queue
        .apply_work(retry_at, work.key, settle(CommandOutcome::RevalidateChecks))
        .unwrap();
    assert!(matches!(
        queue.state.core.active.as_ref().unwrap().phase,
        mergespan_core::CandidatePhase::Validating
    ));
}

pub(crate) fn record_merge_intent(queue: &mut Coordinator, merge: &Command) {
    let Action::MergePullRequest {
        branch,
        head_sha,
        base_sha,
        candidate_sha,
        candidate_tree_sha,
        ..
    } = &merge.action
    else {
        unreachable!()
    };
    queue.session_mut().merges.insert(
        merge.id,
        crate::queue_api::MergeIntent {
            pr: merge.pr,
            generation: merge.generation,
            branch: branch.clone(),
            head_sha: head_sha.clone(),
            base_sha: base_sha.clone(),
            candidate_sha: candidate_sha.clone(),
            candidate_tree_sha: candidate_tree_sha.clone(),
            accepted_sha: None,
            gate_may_be_green: false,
            deadline_skipped_put: false,
            attempt_check_identity: true,
            reuse_pr_head: false,
        },
    );
}

#[test]
fn deadline_skipped_put_checkpoint_survives_restart_without_reopening_handoff() {
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 200);
    record_merge_intent(&mut queue, &merge);
    let gate = queue.session().clone();
    assert!(queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Gate,
        &BTreeSet::new(),
        &gate,
    ));
    let handoff = queue.session().clone();
    assert!(queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Handoff,
        &BTreeSet::new(),
        &handoff,
    ));
    assert!(matches!(
        queue.state.core.active.as_ref().unwrap().phase,
        mergespan_core::CandidatePhase::Merging { command_id } if command_id == merge.id
    ));
    assert_eq!(queue.state.outbox[&merge.id].phase, OutboxPhase::Sending);

    let mut skipped = queue.session().clone();
    skipped
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .deadline_skipped_put = true;
    let pending = BTreeSet::from([Signal::Pull(2)]);
    assert!(
        !queue.checkpoint_squash(
            merge.id,
            work.seq - 1,
            SquashCheckpoint::DeadlineSkippedPut,
            &pending,
            &skipped,
        ),
        "stale work cannot record a skipped PUT"
    );
    assert!(
        !queue.checkpoint_squash(
            merge.id,
            work.seq,
            SquashCheckpoint::DeadlineSkippedPut,
            &pending,
            &handoff,
        ),
        "the caller must prove this exact attempt skipped its PUT"
    );
    assert!(
        queue.checkpoint_squash(
            merge.id,
            work.seq,
            SquashCheckpoint::DeadlineSkippedPut,
            &pending,
            &skipped,
        ),
        "ingress may veto writes, not already-known results"
    );
    assert!(queue.session().merges[&merge.id].gate_may_be_green);
    assert!(queue.session().merges[&merge.id].deadline_skipped_put);

    let mut restored = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    assert!(restored.session().merges[&merge.id].gate_may_be_green);
    assert!(restored.session().merges[&merge.id].deadline_skipped_put);
    let (replay, command) = next_command(&mut restored, 201);
    assert_eq!(command, merge);
    assert!(
        replay.recovery,
        "a persisted skipped PUT resumes through read-back only"
    );
    assert!(
        !restored.checkpoint_squash(
            merge.id,
            work.seq,
            SquashCheckpoint::DeadlineSkippedPut,
            &pending,
            &skipped,
        ),
        "the recovered attempt cannot re-record the old handoff"
    );
}

#[test]
fn skipped_put_read_back_is_capped_after_gate_revocation() {
    for handed_off in [false, true] {
        let mut queue = coordinator();
        let (work, merge) = create_and_reach_merge(&mut queue, 200);
        record_merge_intent(&mut queue, &merge);
        let context = queue.session().clone();
        let pending = BTreeSet::new();
        assert!(queue.checkpoint_squash(
            merge.id,
            work.seq,
            SquashCheckpoint::Gate,
            &pending,
            &context
        ));
        if handed_off {
            assert!(queue.checkpoint_squash(
                merge.id,
                work.seq,
                SquashCheckpoint::Handoff,
                &pending,
                &context
            ));
        }
        let mut skipped = queue.session().clone();
        skipped
            .merges
            .get_mut(&merge.id)
            .unwrap()
            .deadline_skipped_put = true;
        assert!(queue.checkpoint_squash(
            merge.id,
            work.seq,
            SquashCheckpoint::DeadlineSkippedPut,
            &pending,
            &skipped
        ));
        queue.state.outbox.get_mut(&merge.id).unwrap().attempts = MAX_ATTEMPTS;

        let retry =
            |message: &str| WorkResult::Command(Ok(CommandExecution::Retry(message.into())));
        let now = 200 + queue.state.config.timeout_ms();
        queue.on_webhook_hint(now, WebhookHint::PullRequest { number: 2 });
        queue
            .apply_work(now, work.key, retry("revocation unavailable"))
            .unwrap();
        assert!(
            !queue.is_blocked(),
            "the possible green must still be revoked"
        );

        let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
        let retry_at = now + backoff_ms(MAX_ATTEMPTS);
        let (work, command) = next_command(&mut queue, retry_at);
        assert_eq!(
            command.id, merge.id,
            "no timer or hints can discard skip reconciliation"
        );
        queue
            .session_mut()
            .merges
            .get_mut(&merge.id)
            .unwrap()
            .gate_may_be_green = false;
        queue
            .apply_work(
                retry_at,
                work.key,
                retry("Squash commit could not be read back"),
            )
            .unwrap();
        assert!(queue.is_blocked());
        assert_eq!(
            queue.state.core.pull_requests[&merge.pr].state,
            PrState::Open
        );
        assert!(queue.state.core.pending_cleanup.is_empty());
        // Drain the paused feedback that the block publishes; nothing else
        // may wake this fail-closed merge.
        while let Some(work) = queue.on_alarm(retry_at) {
            match &work.op {
                WorkOp::Command(command) => {
                    assert!(is_blocked_feedback(&command.action));
                    assert_ne!(action_class(&command.action), ActionClass::CriticalMutation);
                    queue
                        .apply_work(retry_at, work.key, settle(CommandOutcome::Completed))
                        .unwrap();
                }
                WorkOp::ObservePullRequest { number } => {
                    assert_eq!(*number, 2);
                    queue
                        .apply_work(
                            retry_at,
                            work.key,
                            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(
                                2, "head2", "base1", work.seq,
                            ))),
                        )
                        .unwrap();
                }
                other => panic!("unexpected work while paused: {other:?}"),
            }
        }
        assert!(queue.next_alarm_at_ms(retry_at).is_none());
    }
}

#[test]
fn legacy_known_refusal_recovers_at_original_validation_deadline() {
    let mut queue = coordinator();
    let (_, merge) = create_and_reach_merge(&mut queue, 200);
    record_merge_intent(&mut queue, &merge);
    assert!(queue.mark_squash_sent(merge.id));
    queue
        .session_mut()
        .record_squash_refusal(&merge, "Required check is pending".into());

    let deadline = 200 + queue.state.config.timeout_ms();
    let mut legacy = serde_json::to_value(queue.state()).unwrap();
    let kind = &mut legacy["outbox"][merge.id.to_string()]["command"]["action"];
    assert!(kind
        .as_object_mut()
        .unwrap()
        .remove("validation_deadline_at_ms")
        .is_some());
    let mut mismatched = legacy.clone();
    mismatched["core"]["active"]["candidate_tree_sha"] = "another-tree".into();
    let mut queue = Coordinator::decode(&legacy.to_string()).unwrap();
    let mut mismatched = Coordinator::decode(&mismatched.to_string()).unwrap();
    let (_, stale) = next_command(&mut mismatched, deadline - 100);
    assert!(matches!(
        stale.action,
        Action::MergePullRequest {
            validation_deadline_at_ms: None,
            ..
        }
    ));

    let entry = queue.state.outbox.get_mut(&merge.id).unwrap();
    entry.attempts = MAX_ATTEMPTS - 1;
    let (retry, command) = next_command(&mut queue, deadline - 100);
    assert!(retry.recovery);
    assert_eq!(
        command, merge,
        "execution must inherit the exact absolute deadline"
    );
    for applied_at in [deadline - 100, deadline] {
        let mut replay = Coordinator::decode(&queue.encode().unwrap()).unwrap();
        replay
            .apply_work(
                applied_at,
                retry.key,
                WorkResult::Command(Ok(CommandExecution::Retry("PR unavailable".into()))),
            )
            .unwrap();
        assert!(
            !replay.is_blocked(),
            "known refusal may read back to its original deadline"
        );
        assert_eq!(replay.state.outbox[&merge.id].next_attempt_at_ms, deadline);
        let mut restored = Coordinator::decode(&replay.encode().unwrap()).unwrap();
        let (retry, command) = next_command(&mut restored, deadline);
        assert!(retry.recovery);
        assert_eq!(command, merge);
    }
}

#[test]
fn completed_histories_and_check_ids_leave_checkpoint_without_reusing_cursors() {
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 200);
    assert!(queue.mark_squash_sent(merge.id));
    queue
        .session_mut()
        .check_runs
        .insert("mergespan:5:1:head1".into(), 99);
    queue
        .apply_work(
            200,
            work.key,
            settle(CommandOutcome::PullRequestMerged {
                merge_sha: "merge1".into(),
                parent_sha: "base1".into(),
                tree_sha: "tree1".into(),
            }),
        )
        .unwrap();
    assert_eq!(queue.state.core.pull_requests[&1].state, PrState::Merged);
    assert!(!queue.session().check_runs.is_empty());
    while let Some(work) = queue.on_alarm(200) {
        let WorkOp::Command(command) = work.op else {
            panic!("unexpected work")
        };
        let result = match command.action {
            Action::CleanupCandidate { .. } => CommandOutcome::CandidateCleaned,
            Action::PublishCheckRun { .. } | Action::Comment { .. } => CommandOutcome::Completed,
            _ => panic!("unexpected command"),
        };
        queue.apply_work(200, work.key, settle(result)).unwrap();
    }
    assert!(queue.state.core.pull_requests.is_empty());
    assert!(queue.session().check_runs.is_empty());
    assert!(
        queue.state.core.status_evidence.is_empty(),
        "status evidence is pruned with the settled record it explains"
    );
    let old_seq = queue.state.next_seq;
    let old_command = queue.state.core.next_command_id;
    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    queue.apply_observation(200, pr_obs(1, "head1", "base1", old_seq));
    assert!(
        queue.state.core.pull_requests.is_empty(),
        "stale labeled observation"
    );
    for number in 2..1_002 {
        let seq = queue.allocate_seq();
        let mut closed = pr_obs(number, "head", "base1", seq);
        closed.state = PrState::Closed;
        queue.apply_observation(200, closed);
    }
    assert!(queue.state.core.pull_requests.is_empty());
    assert!(queue.encode().unwrap().len() < 4_096);
    let seq = queue.allocate_seq();
    queue.apply_observation(200, pr_obs(1, "head1", "base2", seq));
    let (_, new_command) = next_command(&mut queue, 201);
    assert!(new_command.id > old_command);
    assert!(new_command.generation > merge.generation);
}

#[test]
fn merge_retry_backs_off_then_recovers() {
    let mut coordinator = coordinator();
    let (work, command) = create_and_reach_merge(&mut coordinator, 300);
    assert!(coordinator.mark_squash_sent(command.id));

    coordinator
        .apply_work(
            300,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Retry(
                "transport error after request".into(),
            ))),
        )
        .unwrap();
    assert_eq!(
        coordinator.state.outbox[&command.id].phase,
        OutboxPhase::Ambiguous
    );
    let retry_at = coordinator.state.outbox[&command.id].next_attempt_at_ms;
    assert!(retry_at > 300);

    // Drain the unrelated display commands that were also queued.
    let (display_work, display) = next_command(&mut coordinator, 300);
    assert!(matches!(display.action, Action::PublishCheckRun { .. }));
    coordinator
        .apply_work(300, display_work.key, settle(CommandOutcome::Completed))
        .unwrap();
    let (status_work, status) = next_command(&mut coordinator, 300);
    assert!(matches!(status.action, Action::Comment { .. }));
    coordinator
        .apply_work(300, status_work.key, settle(CommandOutcome::Completed))
        .unwrap();

    assert!(coordinator.on_alarm(300).is_none());
    assert_eq!(coordinator.next_alarm_at_ms(300), Some(retry_at));

    let (recovery_work, replayed) = next_command(&mut coordinator, retry_at);
    assert_eq!(replayed.id, command.id);
    assert!(recovery_work.recovery);
}

#[test]
fn blocked_create_pauses_until_resume() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 400);
    let (work, command) = next_command(&mut coordinator, 400);

    coordinator
        .apply_work(
            400,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Blocked(
                "configuration at base differs".into(),
            ))),
        )
        .unwrap();

    assert!(coordinator.is_blocked());
    assert_eq!(coordinator.blocked().unwrap().command_id, Some(command.id));
    // The queue is parked, but its paused feedback is the one allowed wake.
    let feedback = command_of(&coordinator.on_alarm(400).expect("paused feedback"));
    assert!(is_blocked_feedback(&feedback.action));
    assert_ne!(
        action_class(&feedback.action),
        ActionClass::CriticalMutation
    );
    while let Some(work) = coordinator.on_alarm(400) {
        let feedback = command_of(&work);
        assert!(is_blocked_feedback(&feedback.action));
        assert_ne!(
            action_class(&feedback.action),
            ActionClass::CriticalMutation
        );
        coordinator
            .apply_work(400, work.key, settle(CommandOutcome::Completed))
            .unwrap();
    }
    assert!(coordinator.on_alarm(400).is_none());
    assert_eq!(coordinator.next_alarm_at_ms(400), None);

    coordinator.resume(401);
    assert!(!coordinator.is_blocked());
    assert_eq!(
        coordinator.state.outbox[&command.id].phase,
        OutboxPhase::Ready
    );
    let (work, replayed) = next_command(&mut coordinator, 401);
    assert_eq!(replayed.id, command.id);
    assert!(!work.recovery);
}

#[test]
fn fatal_transport_error_retries_before_failing_closed() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 450);
    let (work, command) = next_command(&mut coordinator, 450);

    coordinator
        .apply_work(
            450,
            work.key,
            WorkResult::Command(Err("transport: connection reset".into())),
        )
        .unwrap();

    assert!(!coordinator.is_blocked());
    assert_eq!(
        coordinator.state.outbox[&command.id].phase,
        OutboxPhase::Ambiguous
    );
    let retry_at = coordinator.state.outbox[&command.id].next_attempt_at_ms;

    let (recovery_work, replayed) = next_command(&mut coordinator, retry_at);
    assert_eq!(replayed.id, command.id);
    assert!(recovery_work.recovery);
}

#[test]
fn observation_instead_of_settlement_does_not_wedge_create() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 470);
    let (work, command) = next_command(&mut coordinator, 470);

    // queue_api can answer a pre-build check with an observation rather than
    // a settlement. The candidate must not stay stuck in `Creating`.
    coordinator
        .apply_work(
            470,
            work.key,
            event(Event::PullRequestObserved(pr_obs(
                1, "head1", "base1", work.seq,
            ))),
        )
        .unwrap();

    assert!(coordinator.state.core.active.is_none());
    assert!(!coordinator.state.outbox.contains_key(&command.id));
    assert!(coordinator
        .state
        .outbox
        .values()
        .any(|entry| matches!(entry.command.action, Action::CleanupCandidate { .. })));
}

#[test]
fn blocked_check_read_retries_without_pausing() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 500);
    complete_create(&mut coordinator, 500);

    // Drain the check-run display command.
    loop {
        let (work, command) = next_command(&mut coordinator, 500);
        match &command.action {
            Action::PublishCheckRun { .. } => {
                coordinator
                    .apply_work(500, work.key, settle(CommandOutcome::Completed))
                    .unwrap();
            }
            Action::VerifyCandidateChecks { .. } => {
                coordinator
                    .apply_work(
                        500,
                        work.key,
                        WorkResult::Command(Ok(CommandExecution::Blocked(
                            "required-check evaluation is incomplete".into(),
                        ))),
                    )
                    .unwrap();
                break;
            }
            other => panic!("unexpected command {other:?}"),
        }
    }

    // The status publication is display-only and stays outside the read's
    // backoff. Drain it before asserting the next wakeup.
    let (status_work, status) = next_command(&mut coordinator, 500);
    assert!(matches!(status.action, Action::Comment { .. }));
    coordinator
        .apply_work(500, status_work.key, settle(CommandOutcome::Completed))
        .unwrap();

    assert!(!coordinator.is_blocked());
    let entry = coordinator
        .state
        .outbox
        .values()
        .find(|entry| matches!(entry.command.action, Action::VerifyCandidateChecks { .. }))
        .unwrap();
    assert_eq!(entry.phase, OutboxPhase::Ready);
    let retry_at = entry.next_attempt_at_ms;
    assert!(retry_at > 500);
    assert_eq!(coordinator.next_alarm_at_ms(500), Some(retry_at));

    let (_, replayed) = next_command(&mut coordinator, retry_at);
    assert!(matches!(
        replayed.action,
        Action::VerifyCandidateChecks { .. }
    ));
}

#[test]
fn active_check_poll_uses_synthetic_command_and_failure_dequeues() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 600);
    complete_create(&mut coordinator, 600);

    // Drain the initial read with checks still running.
    loop {
        let (work, command) = next_command(&mut coordinator, 600);
        match &command.action {
            Action::PublishCheckRun { .. } => {
                coordinator
                    .apply_work(600, work.key, settle(CommandOutcome::Completed))
                    .unwrap();
            }
            Action::VerifyCandidateChecks { candidate_sha } => {
                coordinator
                    .apply_work(
                        600,
                        work.key,
                        event(Event::ChecksObserved(ChecksObservation {
                            pr: command.pr,
                            generation: command.generation,
                            candidate_sha: candidate_sha.clone(),
                            checks: pending_checks(candidate_sha),
                            seq: work.seq,
                        })),
                    )
                    .unwrap();
                break;
            }
            other => panic!("unexpected command {other:?}"),
        }
    }

    let poll_at = 600 + ACTIVE_CHECK_POLL_MS;
    let (work, poll) = next_command(&mut coordinator, poll_at);
    assert!(matches!(work.key, WorkKey::Poll { .. }));
    assert!(poll.id >= SYNTHETIC_COMMAND_ID_BASE);
    assert!(matches!(poll.action, Action::VerifyCandidateChecks { .. }));

    let candidate_sha = match &poll.action {
        Action::VerifyCandidateChecks { candidate_sha } => candidate_sha.clone(),
        _ => unreachable!(),
    };
    coordinator
        .apply_work(
            poll_at,
            work.key,
            event(Event::ChecksObserved(ChecksObservation {
                pr: poll.pr,
                generation: poll.generation,
                candidate_sha: candidate_sha.clone(),
                checks: failed_checks(&candidate_sha),
                seq: work.seq,
            })),
        )
        .unwrap();

    assert!(coordinator.state.core.active.is_none());
    assert!(coordinator.state.core.queue.is_empty());
    assert!(coordinator.state.core.pull_requests[&1].queue.is_none());
}

#[test]
fn failed_check_notice_does_not_delay_another_candidates_final_poll() {
    let mut queue = coordinator();
    let started = 1_000;
    boot_queued_pr(&mut queue, started);
    complete_create(&mut queue, started);
    queue.apply_event(
        started,
        Event::PullRequestObserved(pr_obs(2, "head2", "base1", queue.state.next_seq + 1)),
    );
    let checks = |work: &Work, command: &Command, sha: &str, checks| {
        event(Event::ChecksObserved(ChecksObservation {
            pr: command.pr,
            generation: command.generation,
            candidate_sha: sha.into(),
            checks,
            seq: work.seq,
        }))
    };

    // PR 1 fails and its label removal backs off, letting PR 2 start CI.
    let removal = loop {
        let (work, command) = next_command(&mut queue, started);
        let result = match &command.action {
            Action::CleanupCandidate { .. } => settle(CommandOutcome::CandidateCleaned),
            Action::PublishCheckRun { .. } => settle(CommandOutcome::Completed),
            Action::VerifyCandidateChecks { candidate_sha } if command.pr == 1 => {
                checks(&work, &command, candidate_sha, failed_checks(candidate_sha))
            }
            Action::RemoveLabel { .. } if command.pr == 1 => {
                queue
                    .apply_work(
                        started,
                        work.key,
                        WorkResult::Command(Ok(CommandExecution::Retry("response lost".into()))),
                    )
                    .unwrap();
                break command.id;
            }
            other => panic!("unexpected command before PR 1 label backoff: {other:?}"),
        };
        queue.apply_work(started, work.key, result).unwrap();
    };
    loop {
        let (work, command) = next_command(&mut queue, started);
        let result = match &command.action {
            Action::CreateCandidate { .. } if command.pr == 2 => {
                settle(CommandOutcome::CandidateCreated {
                    base_sha: "base1".into(),
                    candidate_sha: "cand2".into(),
                    candidate_tree_sha: "tree2".into(),
                })
            }
            Action::PublishCheckRun { .. } => settle(CommandOutcome::Completed),
            Action::VerifyCandidateChecks { candidate_sha } if command.pr == 2 => {
                queue
                    .apply_work(
                        started,
                        work.key,
                        checks(
                            &work,
                            &command,
                            candidate_sha,
                            pending_checks(candidate_sha),
                        ),
                    )
                    .unwrap();
                break;
            }
            other => panic!("unexpected command while starting PR 2: {other:?}"),
        };
        queue.apply_work(started, work.key, result).unwrap();
    }

    // A late alarm finishes PR 1's label removal just before PR 2's deadline.
    let deadline = started + config().timeout_ms();
    let mut now = deadline - 8_000;
    let (work, command) = next_command(&mut queue, now);
    assert_eq!(command.id, removal);
    assert!(work.recovery);
    queue
        .apply_work(now, work.key, settle(CommandOutcome::Completed))
        .unwrap();

    let mut fallback = None;
    now += crate::durable::SLICE_MS;
    while now < deadline {
        let work = next_work(&mut queue, now);
        let result = match &work.op {
            WorkOp::Command(command) => match &command.action {
                Action::Comment {
                    check_failure: Some(_),
                    ..
                } if command.pr == 1 => {
                    // This optional GitHub read can consume the rest of PR 2's window.
                    now += 8_000;
                    WorkResult::Command(Ok(CommandExecution::CheckFailureEvidence(None)))
                }
                Action::Comment {
                    body,
                    check_failure: None,
                    ..
                } if command.pr == 1 => {
                    fallback = Some(body.clone());
                    // Match a durable slice: settle against the command as persisted at handoff.
                    queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
                    assert_eq!(queue.state.outbox[&command.id].command, *command);
                    settle(CommandOutcome::Completed)
                }
                Action::VerifyCandidateChecks { candidate_sha } if command.pr == 2 => {
                    assert!(matches!(work.key, WorkKey::Poll { .. }));
                    queue
                        .apply_work(
                            now,
                            work.key,
                            checks(&work, command, candidate_sha, success_checks(candidate_sha)),
                        )
                        .unwrap();
                    break;
                }
                other => panic!("unexpected command before PR 2 poll: {other:?}"),
            },
            WorkOp::ObservePullRequest { number: 1 } => {
                let mut observation = pr_obs(1, "head1", "base1", work.seq);
                observation.labels.clear();
                WorkResult::PullRequest(PullRequestFetch::Found(observation))
            }
            other => panic!("unexpected work before PR 2 poll: {other:?}"),
        };
        queue.apply_work(now, work.key, result).unwrap();
        now += crate::durable::SLICE_MS;
    }

    assert!(
        queue
            .take_events()
            .iter()
            .any(|event| { event.pr == Some(2) && event.kind == EventKind::ChecksPassed }),
        "PR 2 must read its green checks before the deadline"
    );
    assert_eq!(fallback.as_deref(), Some("MergeSpan removed this pull request from the queue because a required check \
        failed.\n\n- required check `ci` failed: https://ci.example/1\n\nFix the failure, then add the `queue` label again."));
}

#[test]
fn unresolved_merge_suppresses_reconciliation() {
    let mut coordinator = coordinator();
    let (work, command) = create_and_reach_merge(&mut coordinator, 700);
    assert!(coordinator.mark_squash_sent(command.id));
    coordinator
        .apply_work(
            700,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Retry("unknown outcome".into()))),
        )
        .unwrap();
    assert_eq!(
        coordinator.state.outbox[&command.id].phase,
        OutboxPhase::Ambiguous
    );

    // Ignore unrelated display work for this assertion.
    coordinator
        .state
        .outbox
        .retain(|_, entry| matches!(entry.command.action, Action::MergePullRequest { .. }));
    coordinator.state.next_reconcile_at_ms = 0;

    assert!(coordinator.on_alarm(700).is_none());
    assert_eq!(
        coordinator.next_alarm_at_ms(700),
        Some(coordinator.state.outbox[&command.id].next_attempt_at_ms)
    );
}

#[test]
fn reconcile_fetches_tracked_pr_that_disappears() {
    let mut coordinator = coordinator();

    // Queue PR 2 but leave its base head unknown so no candidate starts.
    coordinator.on_webhook_hint(800, WebhookHint::PullRequest { number: 2 });
    let work = next_work(&mut coordinator, 800);
    coordinator
        .apply_work(
            800,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(2, "head2", "", work.seq))),
        )
        .unwrap();
    assert_eq!(coordinator.state.core.queue, vec![2]);
    assert!(coordinator.state.core.active.is_none());

    coordinator.on_webhook_hint(800, WebhookHint::Reconcile);
    let list_work = loop {
        let work = next_work(&mut coordinator, 800);
        match &work.op {
            WorkOp::ObserveQueue => break work,
            WorkOp::Command(command)
                if matches!(command.action, Action::PublishCheckRun { .. }) =>
            {
                // Drain the "queued at position" display update first.
                coordinator
                    .apply_work(800, work.key, settle(CommandOutcome::Completed))
                    .unwrap();
            }
            other => panic!("unexpected work before the list: {other:?}"),
        }
    };
    assert!(matches!(list_work.key, WorkKey::ListQueue { .. }));

    coordinator
        .apply_work(800, list_work.key, WorkResult::Queue(Ok(Vec::new())))
        .unwrap();

    let fetch_work = next_work(&mut coordinator, 800);
    assert!(matches!(
        fetch_work.op,
        WorkOp::ObservePullRequest { number: 2 }
    ));
    assert!(matches!(
        fetch_work.key,
        WorkKey::ReconcilePull { number: 2, .. }
    ));

    coordinator
        .apply_work(
            800,
            fetch_work.key,
            WorkResult::PullRequest(PullRequestFetch::Gone),
        )
        .unwrap();

    assert!(coordinator.state.core.queue.is_empty());
    assert_eq!(
        coordinator.state.core.pull_requests[&2].state,
        PrState::Closed
    );
    assert!(coordinator.state.reconcile.is_none());
}

#[test]
fn retry_backoff_does_not_starve_other_commands() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 900);
    complete_create(&mut coordinator, 900);

    // Put the older display command into a long backoff.
    let display = coordinator
        .state
        .outbox
        .values()
        .find(|entry| matches!(entry.command.action, Action::PublishCheckRun { .. }))
        .map(|entry| entry.command.id)
        .expect("display command");
    coordinator
        .state
        .outbox
        .get_mut(&display)
        .unwrap()
        .next_attempt_at_ms = 900 + 60_000;

    let (work, command) = next_command(&mut coordinator, 900);
    assert!(matches!(
        command.action,
        Action::VerifyCandidateChecks { .. }
    ));
    assert!(matches!(work.key, WorkKey::Command(id) if id != display));
}

#[test]
fn stale_generation_and_wrong_phase_commands_are_pruned() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 1_000);

    let stale_check = Command {
        id: 900,
        pr: 1,
        generation: 0,
        action: Action::PublishCheckRun {
            name: "mergespan".into(),
            head_sha: "head1".into(),
            state: CheckState::Validating,
            title: None,
            summary: "stale".into(),
            details_url: None,
            retire_head_sha: None,
        },
    };
    let stale_create = Command {
        id: 901,
        pr: 1,
        generation: 0,
        action: Action::CreateCandidate {
            branch: "mergespan/queue/1".into(),
            base_ref: "main".into(),
            base_sha: "old".into(),
            head_sha: "head1".into(),
        },
    };
    let hot_comment = Command {
        id: 902,
        pr: 1,
        generation: 0,
        action: Action::Comment {
            body: "failure from an older generation".into(),
            reply_to: None,
            check_failure: None,
        },
    };
    coordinator.enqueue(stale_check.clone());
    coordinator.enqueue(stale_create.clone());
    coordinator.enqueue(hot_comment.clone());

    let (_, command) = next_command(&mut coordinator, 1_000);
    assert!(matches!(command.action, Action::CreateCandidate { .. }));
    assert!(!coordinator.state.outbox.contains_key(&stale_check.id));
    assert!(!coordinator.state.outbox.contains_key(&stale_create.id));
    // Comments are append-only and intentionally survive generation fencing.
    assert!(coordinator.state.outbox.contains_key(&hot_comment.id));
}

#[test]
fn config_change_is_deferred_until_candidate_ends() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 1_100);
    complete_create(&mut coordinator, 1_100);

    let captured = coordinator
        .state
        .active_environment
        .as_ref()
        .expect("active environment");
    assert_eq!(captured.config_sha.as_deref(), Some("cfg1"));

    let mut next_config = config();
    next_config.timeout_minutes = 5;
    assert_eq!(
        coordinator
            .on_config(1_100, next_config.clone(), Some("cfg2".into()))
            .unwrap(),
        ConfigUpdate::Deferred
    );
    assert_eq!(coordinator.state.core.config.timeout_minutes, 60);
    assert!(coordinator.state.pending_config.is_some());
    assert!(coordinator.apply_pending_config(1_100).is_none());

    // Fail the checks read to end the candidate.
    loop {
        let (work, command) = next_command(&mut coordinator, 1_100);
        match &command.action {
            Action::PublishCheckRun { .. } => {
                coordinator
                    .apply_work(1_100, work.key, settle(CommandOutcome::Completed))
                    .unwrap();
            }
            Action::VerifyCandidateChecks { candidate_sha } => {
                coordinator
                    .apply_work(
                        1_100,
                        work.key,
                        event(Event::ChecksObserved(ChecksObservation {
                            pr: command.pr,
                            generation: command.generation,
                            candidate_sha: candidate_sha.clone(),
                            checks: failed_checks(candidate_sha),
                            seq: work.seq,
                        })),
                    )
                    .unwrap();
                break;
            }
            other => panic!("unexpected command {other:?}"),
        }
    }
    assert!(coordinator.state.core.active.is_none());

    // The next alarm applies the deferred configuration and returns no work,
    // so the platform can rebuild its QueueSession before executing anything.
    assert!(coordinator.on_alarm(1_100).is_none());
    assert_eq!(coordinator.state.config.timeout_minutes, 5);
    assert_eq!(coordinator.state.core.config.timeout_minutes, 5);
    assert_eq!(coordinator.state.config_sha.as_deref(), Some("cfg2"));
    assert!(coordinator.state.pending_config.is_none());
    assert!(coordinator.apply_pending_config(1_100).is_none());
    assert!(coordinator.next_alarm_at_ms(1_100).is_some());
}

#[test]
fn equal_config_values_still_record_a_source_transition() {
    let mut coordinator =
        Coordinator::new_with_source("o/r", config(), Some("cfg1".into()), ConfigSource::Inferred);
    assert_eq!(coordinator.state().config_source, ConfigSource::Inferred);

    assert_eq!(
        coordinator
            .on_config_with_source(1_000, config(), Some("cfg2".into()), ConfigSource::File)
            .unwrap(),
        ConfigUpdate::Applied
    );
    assert_eq!(coordinator.state().config_source, ConfigSource::File);
    assert_eq!(coordinator.state().config_sha.as_deref(), Some("cfg2"));
    assert!(coordinator.state().pending_config.is_none());

    assert_eq!(
        coordinator
            .on_config_with_source(1_001, config(), Some("cfg2".into()), ConfigSource::Inferred)
            .unwrap(),
        ConfigUpdate::Applied
    );
    assert_eq!(
        coordinator.state().config_source,
        ConfigSource::Inferred,
        "a later inferred source must be recorded even when values are equal"
    );
}

#[test]
fn timeout_failure_queues_cleanup_before_another_candidate() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 1_200);
    complete_create(&mut coordinator, 1_200);

    let timeout = config().timeout_ms();
    let (work, command) = next_command(&mut coordinator, 1_200 + timeout + 1);
    assert!(matches!(command.action, Action::CleanupCandidate { .. }));
    assert!(matches!(work.op, WorkOp::Command(_)));
    assert!(coordinator.state.core.active.is_none());
    assert!(coordinator.state.core.queue.is_empty());
    assert!(coordinator.state.core.pull_requests[&1].queue.is_none());
    assert!(coordinator.state.core.pull_requests[&1]
        .unlabel_pending
        .is_some());
}

#[test]
fn json_roundtrip_keeps_phase_attempts_and_cursor() {
    let mut coordinator = coordinator();
    let (work, command) = create_and_reach_merge(&mut coordinator, 1_300);
    assert!(coordinator.mark_squash_sent(command.id));
    let seq_before = coordinator.state.next_seq;
    coordinator
        .apply_work(
            1_300,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Retry("ambiguous".into()))),
        )
        .unwrap();

    let encoded = coordinator.encode().unwrap();
    let restored = Coordinator::decode(&encoded).unwrap();
    assert_eq!(restored.state.next_seq, seq_before);
    assert_eq!(
        restored.state.outbox[&command.id].phase,
        OutboxPhase::Ambiguous
    );
    assert_eq!(restored.state.outbox[&command.id].attempts, 1);
    assert_eq!(
        restored.state.outbox[&command.id].next_attempt_at_ms,
        coordinator.state.outbox[&command.id].next_attempt_at_ms
    );
}

// ---------------------------------------------------------------------------
// Dashboard operations and event history
// ---------------------------------------------------------------------------

use crate::panel::{PanelAction, PanelOutcome, PanelRejection, PanelRequest, Permission};
use mergespan_core::{EventDetail, EventKind, EventSource};

fn labels(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn panel(
    action: PanelAction,
    pr: Option<PrNumber>,
    permission: Permission,
    acknowledged: bool,
    request_id: &str,
) -> PanelRequest {
    PanelRequest {
        request_id: request_id.to_owned(),
        action,
        pr,
        actor: "alice".into(),
        permission,
        acknowledged,
    }
}

fn observe_pr(coordinator: &mut Coordinator, now: u64, number: PrNumber, head: &str, seq: u64) {
    coordinator.on_webhook_hint(now, WebhookHint::PullRequest { number });
    coordinator
        .apply_work(
            now,
            WorkKey::Hint(number),
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(number, head, "base1", seq))),
        )
        .unwrap();
}

fn add_label_commands(coordinator: &Coordinator) -> usize {
    coordinator
        .state
        .outbox
        .values()
        .filter(|entry| matches!(entry.command.action, Action::AddLabel { .. }))
        .count()
}

fn apply_comment(
    queue: &mut Coordinator,
    now: u64,
    comment_id: u64,
    number: PrNumber,
    login: &str,
    command: &str,
    observation: PullRequestObservation,
) {
    queue.state.pending_comments.insert(
        comment_id,
        PendingComment {
            command: CommentCommand {
                comment_id,
                number,
                login: login.into(),
                user_id: 9001,
                mention: "mergespan".into(),
                command: command.into(),
            },
            received_at_ms: 1,
            attempts: 0,
            next_attempt_at_ms: 1,
            in_flight: false,
            last_error: None,
            superseded_labels: Default::default(),
        },
    );
    queue
        .apply_work(
            now,
            WorkKey::Comment(comment_id),
            WorkResult::Comment(Ok(CommentWork::Read {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                pull: Box::new(PullRequestFetch::Found(observation)),
            })),
        )
        .unwrap();
}

fn label_actions(queue: &Coordinator) -> Vec<(CommandId, &'static str, Vec<String>)> {
    queue
        .state
        .outbox
        .iter()
        .filter_map(|(id, entry)| match &entry.command.action {
            Action::AddLabel { label } => Some((*id, "add", vec![label.clone()])),
            Action::RemoveLabel { label } => Some((*id, "remove", vec![label.clone()])),
            Action::AddLabels { labels, .. } => Some((*id, "add", labels.clone())),
            _ => None,
        })
        .collect()
}

fn reply_comments(queue: &Coordinator) -> Vec<(u64, String)> {
    queue
        .state
        .outbox
        .values()
        .filter_map(|entry| match &entry.command.action {
            Action::Comment {
                body,
                reply_to: Some(comment_id),
                ..
            } => Some((*comment_id, body.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn panel_urgent_enqueues_the_label_and_writes_one_panel_event() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 100);
    observe_pr(&mut coordinator, 100, 2, "head2", 2);
    assert_eq!(coordinator.state.core.queue, vec![2]);
    let _ = coordinator.take_events();

    let outcome = coordinator.apply_panel_request(
        101,
        panel(
            PanelAction::Urgent,
            Some(2),
            Permission::Write,
            false,
            "req-1",
        ),
    );
    assert!(matches!(
        outcome,
        PanelOutcome::Accepted(ref accepted) if !accepted.duplicate && !accepted.deferred
    ));
    let events = coordinator.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::Urgent);
    assert_eq!(events[0].source, EventSource::Panel);
    assert_eq!(events[0].request_id.as_deref(), Some("req-1"));
    assert_eq!(events[0].actor.as_deref(), Some("alice"));
    assert!(matches!(
        events[0].detail,
        EventDetail::Panel {
            ref action,
            ref permission,
            ..
        } if action == "urgent" && permission == "write"
    ));
    assert_eq!(add_label_commands(&coordinator), 1);
    assert!(coordinator
        .state
        .outbox
        .values()
        .any(|entry| matches!(entry.command.action, Action::Comment { .. })));
    assert!(coordinator.state.pending_panel.contains_key(&2));

    // The same request id is idempotent and enqueues nothing again.
    let replay = coordinator.apply_panel_request(
        102,
        panel(
            PanelAction::Urgent,
            Some(2),
            Permission::Write,
            false,
            "req-1",
        ),
    );
    assert!(matches!(
        replay,
        PanelOutcome::Accepted(ref accepted) if accepted.duplicate
    ));
    assert_eq!(add_label_commands(&coordinator), 1);
    assert!(coordinator.take_events().is_empty());

    // A different request id is rejected only if it reuses the id.
    let conflict = coordinator.apply_panel_request(
        103,
        panel(
            PanelAction::Dequeue,
            Some(2),
            Permission::Write,
            false,
            "req-1",
        ),
    );
    assert_eq!(
        conflict,
        PanelOutcome::Rejected(PanelRejection::IdempotencyConflict)
    );
}

#[test]
fn panel_echo_suppresses_the_label_event_and_confirms_the_request() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 100);
    observe_pr(&mut coordinator, 100, 2, "head2", 2);
    let _ = coordinator.take_events();
    coordinator.apply_panel_request(
        101,
        panel(
            PanelAction::Urgent,
            Some(2),
            Permission::Write,
            false,
            "req-1",
        ),
    );
    let _ = coordinator.take_events();

    let mut echo = pr_obs(2, "head2", "base1", 3);
    echo.labels = labels(&["queue", "urgent"]);
    label_hint(&mut coordinator, &echo, "urgent", true, "mergespan[bot]");
    coordinator
        .apply_work(
            102,
            WorkKey::Hint(2),
            WorkResult::PullRequest(PullRequestFetch::FoundFromApp(
                echo,
                "mergespan[bot]".into(),
            )),
        )
        .unwrap();

    // The app's own label echo must not add a second (label-sourced) event.
    let events = coordinator.take_events();
    assert!(events.iter().all(|event| event.kind != EventKind::Urgent));
    assert!(!coordinator.state.pending_panel.contains_key(&2));
    assert!(coordinator.state.panel_requests["req-1"].confirmed);
    assert!(coordinator.state.core.pull_requests[&2]
        .queue
        .is_some_and(|queued| queued.urgent));

    // The human label path still emits one label event.
    let mut human = pr_obs(2, "head2", "base1", 4);
    human.labels = labels(&["queue"]);
    coordinator.on_webhook_hint(103, WebhookHint::PullRequest { number: 2 });
    coordinator
        .apply_work(
            103,
            WorkKey::Hint(2),
            WorkResult::PullRequest(PullRequestFetch::Found(human)),
        )
        .unwrap();
    let _ = coordinator.take_events();
}

#[test]
fn panel_dequeue_is_an_intent_until_a_verified_echo_proves_removal() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 100);
    observe_pr(&mut coordinator, 100, 2, "head2", 2);
    let _ = coordinator.take_events();

    let outcome = coordinator.apply_panel_request(
        101,
        panel(
            PanelAction::Dequeue,
            Some(2),
            Permission::Write,
            false,
            "req-d",
        ),
    );
    assert!(matches!(outcome, PanelOutcome::Accepted(_)));
    let events = coordinator.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::CommandRequested);
    assert_eq!(events[0].source, EventSource::Panel);
    assert!(matches!(
        events[0].detail,
        EventDetail::CommandRequested { ref command, ref result, .. }
            if command == "dequeue" && result == "requested"
    ));
    assert!(coordinator.state.core.pull_requests[&2]
        .unlabel_pending
        .is_some());
    assert!(!coordinator.state.pending_panel[&2]["queue"].expect_present);
    assert!(coordinator
        .state
        .outbox
        .values()
        .any(|entry| matches!(entry.command.action, Action::RemoveLabel { .. })));

    // The verified echo proves the label removal even without a DELETE response.
    let mut echo = pr_obs(2, "head2", "base1", 3);
    echo.labels = labels(&[]);
    label_hint(&mut coordinator, &echo, "queue", false, "mergespan[bot]");
    coordinator
        .apply_work(
            102,
            WorkKey::Hint(2),
            WorkResult::PullRequest(PullRequestFetch::FoundFromApp(
                echo,
                "mergespan[bot]".into(),
            )),
        )
        .unwrap();
    let events = coordinator.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::Dequeued);
    assert_eq!(events[0].source, EventSource::Panel);
    assert_eq!(events[0].actor.as_deref(), Some("alice"));
    assert!(!coordinator.state.core.queue.contains(&2));
    assert!(coordinator
        .state
        .core
        .pull_requests
        .get(&2)
        .is_some_and(|record| record.queue.is_none()));
    assert!(!coordinator.state.pending_panel[&2].contains_key("queue"));
    assert!(!coordinator.state.pending_panel[&2]["urgent"].expect_present);
}

fn label_hint(
    queue: &mut Coordinator,
    pr: &PullRequestObservation,
    label: &str,
    added: bool,
    login: &str,
) {
    queue.on_webhook_hint(
        102,
        WebhookHint::PullRequestLabel {
            number: pr.number,
            activity: LabelActivity {
                login: Some(login.into()),
                added,
                head_sha: pr.head_sha.clone(),
                label: Some(label.into()),
            },
        },
    );
}

#[test]
fn unrelated_label_and_reconcile_cannot_duplicate_or_confirm_panel_urgent() {
    for reconcile in [false, true] {
        let mut queue = coordinator();
        boot_queued_pr(&mut queue, 100);
        observe_pr(&mut queue, 100, 2, "head2", 2);
        queue.apply_panel_request(
            101,
            panel(
                PanelAction::Urgent,
                Some(2),
                Permission::Write,
                false,
                "urgent",
            ),
        );
        queue.take_events();

        let mut pr = pr_obs(2, "head2", "base1", queue.state.next_seq + 1);
        pr.labels = labels(&["queue", "urgent", "docs"]);
        if reconcile {
            queue.state.next_reconcile_at_ms = 102;
            let list = queue.next_reconcile_work(102).unwrap();
            pr.seq = list.seq;
            queue
                .apply_work(102, list.key, WorkResult::Queue(Ok(vec![pr.clone()])))
                .unwrap();
            pr.seq += 1;
        }
        label_hint(&mut queue, &pr, "docs", true, "mergespan[bot]");
        assert_eq!(queue.app_echo_candidate(&pr), None);
        queue
            .apply_work(
                102,
                WorkKey::Hint(2),
                WorkResult::PullRequest(PullRequestFetch::Found(pr.clone())),
            )
            .unwrap();
        assert!(queue
            .take_events()
            .iter()
            .all(|event| event.kind != EventKind::Urgent));
        assert!(!queue.state.panel_requests["urgent"].confirmed);
        assert!(queue.state.pending_panel[&2]["urgent"]
            .awaiting_actor
            .is_some());

        // A second pending label on the same PR must not replace the first.
        let dequeued = queue.state.core.queue.contains(&2)
            || queue
                .state
                .core
                .active
                .as_ref()
                .is_some_and(|active| active.pr == 2);
        if dequeued {
            assert!(matches!(
                queue.apply_panel_request(
                    103,
                    panel(
                        PanelAction::Dequeue,
                        Some(2),
                        Permission::Write,
                        false,
                        "dequeue"
                    )
                ),
                PanelOutcome::Accepted(_)
            ));
            assert_eq!(queue.state.pending_panel[&2].len(), 2);
        }
        let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
        pr.seq = queue.state.next_seq + 1;
        label_hint(&mut queue, &pr, "urgent", true, "mergespan[bot]");
        if dequeued {
            // The later dequeue replaced the urgent add with an urgent
            // removal, so this echo cannot confirm the old add request.
            assert_eq!(queue.app_echo_candidate(&pr), None);
        } else {
            assert_eq!(queue.app_echo_candidate(&pr), Some("mergespan[bot]"));
        }
        queue
            .apply_work(
                104,
                WorkKey::Hint(2),
                WorkResult::PullRequest(PullRequestFetch::FoundFromApp(
                    pr,
                    "mergespan[bot]".into(),
                )),
            )
            .unwrap();
        if dequeued {
            assert!(!queue.state.panel_requests["urgent"].confirmed);
            assert!(!queue.state.pending_panel[&2]["urgent"].expect_present);
        } else {
            assert!(queue.state.panel_requests["urgent"].confirmed);
        }
        assert!(queue
            .take_events()
            .iter()
            .all(|event| event.kind != EventKind::Urgent));
        assert!(queue.state.pending_panel[&2].contains_key("queue"));
    }
}

#[test]
fn unconfirmed_panel_label_audit_is_released_without_guessing_actor() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 100);
    observe_pr(&mut queue, 100, 2, "head2", 2);
    queue.apply_panel_request(
        101,
        panel(
            PanelAction::Urgent,
            Some(2),
            Permission::Write,
            false,
            "urgent",
        ),
    );
    queue.take_events();
    let mut pr = pr_obs(2, "head2", "base1", queue.state.next_seq + 1);
    pr.labels = labels(&["queue", "urgent"]);
    queue.apply_observation(101, pr);
    assert!(queue
        .take_events()
        .iter()
        .all(|event| event.kind != EventKind::Urgent));
    queue.sync_view_state(101 + PANEL_ECHO_TTL_MS);
    let events = queue.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::Urgent);
    assert_eq!(events[0].source, EventSource::Label);
    assert_eq!(events[0].actor, None);
}

#[test]
fn matching_unlabel_by_other_actor_does_not_suppress_dequeue_event() {
    for (login, reconcile_first) in [("bob", false), ("bob", true), ("other[bot]", false)] {
        let mut queue = coordinator();
        boot_queued_pr(&mut queue, 100);
        observe_pr(&mut queue, 100, 2, "head2", 2);
        queue.apply_panel_request(
            101,
            panel(
                PanelAction::Dequeue,
                Some(2),
                Permission::Write,
                false,
                "req-d",
            ),
        );
        queue.take_events();
        let mut observation = pr_obs(2, "head2", "base1", queue.state.next_seq + 1);
        observation.labels.clear();
        if reconcile_first {
            queue.state.reconcile = Some(ReconcilePlan::Fetching {
                generation: 1,
                pending: vec![2],
                cursor: 0,
                failed: false,
                started_at_ms: 101,
            });
            let read = queue.next_reconcile_work(102).unwrap();
            observation.seq = read.seq;
            queue
                .apply_work(
                    102,
                    read.key,
                    WorkResult::PullRequest(PullRequestFetch::Found(observation.clone())),
                )
                .unwrap();
            assert!(queue.take_events().is_empty());
            observation.seq = queue.state.next_seq + 1;
        }
        label_hint(&mut queue, &observation, "queue", false, login);
        queue
            .apply_work(
                102,
                WorkKey::Hint(2),
                WorkResult::PullRequest(PullRequestFetch::Found(observation)),
            )
            .unwrap();
        let events = queue.take_events();
        assert!(events.iter().any(|e| e.kind == EventKind::Dequeued
            && e.source == EventSource::Label
            && e.actor.as_deref() == Some(login)));
        assert!(!queue.state.panel_requests["req-d"].confirmed);
    }
}

#[test]
fn dequeue_before_gate_fences_squash_and_successful_removal_schedules_authoritative_read() {
    let mut queue = coordinator();
    let (issued, merge) = create_and_reach_merge(&mut queue, 200);
    record_merge_intent(&mut queue, &merge);
    assert!(matches!(
        queue.apply_panel_request(
            201,
            panel(
                PanelAction::Dequeue,
                Some(merge.pr),
                Permission::Write,
                false,
                "req-d"
            )
        ),
        PanelOutcome::Accepted(_)
    ));
    let context = queue.session().clone();
    assert!(!queue.checkpoint_squash(
        merge.id,
        issued.seq,
        SquashCheckpoint::Gate,
        &BTreeSet::new(),
        &context
    ));
    let work = loop {
        let (work, command) = next_command(&mut queue, 202);
        match command.action {
            Action::RemoveLabel { .. } => break work,
            Action::PublishCheckRun { .. } => queue
                .apply_work(202, work.key, settle(CommandOutcome::Completed))
                .unwrap(),
            other => panic!("dequeue did not fence squash scheduling: {other:?}"),
        }
    };
    queue.take_events();
    queue
        .apply_work(
            203,
            work.key,
            WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
        )
        .unwrap();
    let confirmed = queue.take_events();
    assert_eq!(
        confirmed
            .iter()
            .filter(|event| event.kind == EventKind::Dequeued
                && matches!(event.detail, EventDetail::Dequeued { .. }))
            .count(),
        1,
        "the DELETE response emits the canonical exit once"
    );
    let (work, command) = loop {
        let (work, command) = next_command(&mut queue, 204);
        match command.action {
            // The urgent DELETE is scheduled too, even though the panel only
            // needs the queue lifecycle row.
            Action::RemoveLabel { .. } => {
                queue
                    .apply_work(
                        204,
                        work.key,
                        WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
                    )
                    .unwrap();
            }
            Action::Comment { .. } => break (work, command),
            other => panic!("unexpected command after dequeue: {other:?}"),
        }
    };
    assert!(matches!(command.action, Action::Comment { .. }));
    queue
        .apply_work(204, work.key, settle(CommandOutcome::Completed))
        .unwrap();
    let work = queue.on_alarm(205).unwrap();
    assert_eq!(work.key, WorkKey::Hint(merge.pr));
    let mut observation = pr_obs(merge.pr, "head1", "base1", work.seq);
    observation.labels.clear();
    queue
        .apply_work(
            205,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(observation)),
        )
        .unwrap();
    assert!(queue.state.core.active.is_none());
    assert!(!queue.state.core.pending_cleanup.is_empty());
    assert!(queue.state.panel_requests["req-d"].confirmed);
    assert!(queue
        .take_events()
        .iter()
        .all(|e| e.kind != EventKind::Dequeued));
}

#[test]
fn failed_panel_delete_fences_fresh_squash_after_restart() {
    let mut queue = coordinator();
    let (issued, merge) = create_and_reach_merge(&mut queue, 200);
    record_merge_intent(&mut queue, &merge);
    queue.take_events();
    queue.apply_panel_request(
        201,
        panel(
            PanelAction::Dequeue,
            Some(merge.pr),
            Permission::Write,
            false,
            "failed-dequeue",
        ),
    );
    let id = queue.state.core.pull_requests[&merge.pr]
        .unlabel_pending
        .unwrap();
    let remove = queue.issue_command(id, 202, false).unwrap();
    queue
        .apply_work(
            202,
            remove.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Other,
                message: "DELETE returned 403".into(),
            }),
        )
        .unwrap();
    assert!(queue.state.core.paused.is_some());
    assert!(queue
        .take_events()
        .iter()
        .all(|e| e.kind != EventKind::Dequeued));
    let pr = &queue.state.core.pull_requests[&merge.pr];
    assert!(pr.unlabel_pending.is_none() && pr.has_label(&queue.state.config.queue_label));
    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    let context = queue.session().clone();
    assert!(!queue.checkpoint_squash(
        merge.id,
        issued.seq,
        SquashCheckpoint::Gate,
        &BTreeSet::new(),
        &context
    ));
    queue
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = true;
    assert!(!queue.checkpoint_squash(
        merge.id,
        issued.seq,
        SquashCheckpoint::Handoff,
        &BTreeSet::new(),
        &context
    ));
    let (revocation, command) = next_command(&mut queue, 203);
    assert_eq!(
        command.id, merge.id,
        "allow revocation of an already green gate"
    );
    queue
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = false;
    // Simulate a preflight cancelled before any PUT, then clear other due work.
    queue
        .apply_work(
            203,
            revocation.key,
            WorkResult::Command(Ok(CommandExecution::Retry("gate revoked".into()))),
        )
        .unwrap();
    queue.state.outbox.retain(|id, _| *id == merge.id);
    queue.state.next_reconcile_at_ms = 100_000;
    assert_eq!(queue.next_alarm_at_ms(30_000), Some(100_000));
    assert!(queue.on_alarm(30_000).is_none());
}

#[test]
fn dequeue_after_gate_vetoes_handoff_but_not_revocation() {
    let mut queue = coordinator();
    let (issued, merge) = create_and_reach_merge(&mut queue, 200);
    record_merge_intent(&mut queue, &merge);
    let context = queue.session().clone();
    assert!(queue.checkpoint_squash(
        merge.id,
        issued.seq,
        SquashCheckpoint::Gate,
        &BTreeSet::new(),
        &context
    ));
    assert!(matches!(
        queue.apply_panel_request(
            201,
            panel(
                PanelAction::Dequeue,
                Some(merge.pr),
                Permission::Write,
                false,
                "req-d"
            )
        ),
        PanelOutcome::Accepted(_)
    ));
    assert!(!queue.checkpoint_squash(
        merge.id,
        issued.seq,
        SquashCheckpoint::Handoff,
        &BTreeSet::new(),
        &context
    ));
    let (work, command) = next_command(&mut queue, 202);
    assert_eq!(command.id, merge.id);
    assert!(
        !work.recovery,
        "only the gate, not the PUT, was checkpointed"
    );
}

#[test]
fn panel_resume_requires_acknowledgement_and_the_paused_pr() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 100);
    coordinator.state.core.paused = Some(mergespan_core::QueuePause {
        reason: mergespan_core::PauseReason::PostMergeMismatch,
        pr: Some(1),
        message: "mismatch".into(),
        expected: None,
        actual: None,
    });

    let missing_ack = coordinator.apply_panel_request(
        101,
        panel(
            PanelAction::Resume,
            Some(1),
            Permission::Admin,
            false,
            "r-1",
        ),
    );
    assert_eq!(
        missing_ack,
        PanelOutcome::Rejected(PanelRejection::AcknowledgmentRequired)
    );

    let wrong_pr = coordinator.apply_panel_request(
        102,
        panel(PanelAction::Resume, Some(9), Permission::Admin, true, "r-2"),
    );
    assert_eq!(
        wrong_pr,
        PanelOutcome::Rejected(PanelRejection::PausedPullRequestMismatch)
    );

    let not_admin = coordinator.apply_panel_request(
        103,
        panel(PanelAction::Resume, Some(1), Permission::Write, true, "r-3"),
    );
    assert_eq!(
        not_admin,
        PanelOutcome::Rejected(PanelRejection::PermissionDenied)
    );

    let _ = coordinator.take_events();
    let accepted = coordinator.apply_panel_request(
        104,
        panel(PanelAction::Resume, Some(1), Permission::Admin, true, "r-4"),
    );
    assert!(matches!(
        accepted,
        PanelOutcome::Accepted(ref accepted) if !accepted.deferred && !accepted.duplicate
    ));
    assert!(coordinator.state.core.paused.is_none());
    let events = coordinator.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::Resumed);
    assert_eq!(events[0].source, EventSource::Panel);
}

#[test]
fn resume_of_a_blocked_merge_revokes_the_exact_gate_before_releasing() {
    let mut coordinator = coordinator();
    let (_, merge) = create_and_reach_merge(&mut coordinator, 200);
    record_merge_intent(&mut coordinator, &merge);
    coordinator
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = true;
    // A squash handoff may already have happened before the block.
    assert!(coordinator.mark_squash_sent(merge.id));
    coordinator.state.outbox.get_mut(&merge.id).unwrap().phase = OutboxPhase::Blocked;
    coordinator.state.blocked = Some(BlockedState {
        pr: Some(merge.pr),
        command_id: Some(merge.id),
        message: "squash outcome unknown".into(),
        at_ms: 210,
        gate_revocation: None,
    });
    let head_sha = match &merge.action {
        Action::MergePullRequest { head_sha, .. } => head_sha.clone(),
        _ => unreachable!(),
    };
    let _ = coordinator.take_events();

    let outcome = coordinator.apply_panel_request(
        211,
        panel(
            PanelAction::Resume,
            Some(merge.pr),
            Permission::Admin,
            true,
            "r-gate",
        ),
    );
    assert!(matches!(
        outcome,
        PanelOutcome::Accepted(ref accepted) if accepted.deferred
    ));
    // Still paused, but the operation itself is recorded once.
    assert!(coordinator.is_blocked());
    let events = coordinator.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::Resumed);
    assert_eq!(events[0].source, EventSource::Panel);
    assert!(matches!(
        events[0].detail,
        EventDetail::Panel { ref result, .. } if result == "accepted_deferred"
    ));
    let revocation = coordinator
        .state
        .blocked
        .as_ref()
        .and_then(|blocked| blocked.gate_revocation.clone())
        .expect("gate revocation scheduled");
    assert_eq!(revocation.head_sha, head_sha);
    assert!(coordinator
        .state
        .outbox
        .contains_key(&revocation.revocation_command_id));

    // Checkpoint written by the old binary after resume was accepted, but
    // before revocation was dispatched. It has no session binding and the
    // original merge intent has no attempt-scoped identity flag.
    let mut old = serde_json::to_value(coordinator.state()).unwrap();
    old["session"]
        .as_object_mut()
        .unwrap()
        .remove("revocation_merges");
    old["session"]["merges"][merge.id.to_string()]
        .as_object_mut()
        .unwrap()
        .remove("attempt_check_identity");
    let mut coordinator = Coordinator::from_state(serde_json::from_value(old).unwrap()).unwrap();

    // Only the exact revocation command may run while blocked.
    let work = coordinator.on_alarm(211).expect("revocation work");
    let command = command_of(&work);
    assert_eq!(command.id, revocation.revocation_command_id);
    assert_eq!(
        coordinator.session().revocation_merges.get(&command.id),
        Some(&merge.id)
    );
    assert!(!coordinator.session().merges[&merge.id].attempt_check_identity);
    assert!(matches!(
        command.action,
        Action::PublishCheckRun {
            state: CheckState::Failure,
            ..
        }
    ));
    assert_eq!(
        coordinator.next_alarm_at_ms(211),
        Some(revocation.next_attempt_at_ms.max(211))
    );

    coordinator
        .apply_work(212, work.key, settle(CommandOutcome::Completed))
        .unwrap();
    assert!(!coordinator.is_blocked());
    assert!(!coordinator.session().merges[&merge.id].gate_may_be_green);
    // The ambiguous squash stays read-back only.
    assert_eq!(
        coordinator.state.outbox[&merge.id].phase,
        OutboxPhase::Ambiguous
    );
    // The confirmation only changes state; the one panel event was already
    // written when the request was accepted.
    assert!(coordinator.take_events().is_empty());
}

#[test]
fn a_failed_gate_revocation_keeps_the_queue_paused() {
    let mut coordinator = coordinator();
    let (_, merge) = create_and_reach_merge(&mut coordinator, 200);
    record_merge_intent(&mut coordinator, &merge);
    coordinator
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = true;
    coordinator.state.outbox.get_mut(&merge.id).unwrap().phase = OutboxPhase::Blocked;
    coordinator.state.blocked = Some(BlockedState {
        pr: Some(merge.pr),
        command_id: Some(merge.id),
        message: "squash outcome unknown".into(),
        at_ms: 210,
        gate_revocation: None,
    });
    coordinator.apply_panel_request(
        211,
        panel(
            PanelAction::Resume,
            Some(merge.pr),
            Permission::Admin,
            true,
            "r-gate",
        ),
    );
    let work = coordinator.on_alarm(211).expect("revocation work");
    coordinator
        .apply_work(
            212,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Retry(
                "revocation response lost".into(),
            ))),
        )
        .unwrap();
    assert!(coordinator.is_blocked());
    let gate = coordinator
        .state
        .blocked
        .as_ref()
        .and_then(|blocked| blocked.gate_revocation.as_ref())
        .expect("revocation still pending");
    assert_eq!(gate.attempts, 1);
    assert_eq!(gate.last_error.as_deref(), Some("revocation response lost"));
    let revocation_id = gate.revocation_command_id;
    let revocation_retry = gate.next_attempt_at_ms;
    assert!(coordinator
        .next_alarm_at_ms(212)
        .is_some_and(|at| at >= 212));
    // It was never removed from the outbox.
    assert!(coordinator.state.outbox.contains_key(&revocation_id));

    // The exact revocation remains prioritized when due, but its backoff must
    // not starve safe feedback.
    let feedback = coordinator
        .on_alarm(213)
        .expect("paused feedback runs during revocation backoff");
    let feedback = command_of(&feedback);
    assert!(is_blocked_feedback(&feedback.action));
    assert_ne!(
        action_class(&feedback.action),
        ActionClass::CriticalMutation
    );
    assert_eq!(
        coordinator.state.outbox[&revocation_id].command.id,
        revocation_id
    );
    assert_eq!(
        coordinator.state.outbox[&revocation_id].command.action,
        Action::PublishCheckRun {
            name: CHECK_NAME.into(),
            head_sha: match &coordinator.state.blocked.as_ref().unwrap().gate_revocation {
                Some(gate) => gate.head_sha.clone(),
                None => unreachable!(),
            },
            state: CheckState::Failure,
            title: None,
            summary: "MergeSpan revoked the merge authorization before resuming the queue"
                .to_owned(),
            details_url: None,
            retire_head_sha: None,
        },
        "the exact revocation check id must not be replaced"
    );
    assert!(coordinator
        .next_alarm_at_ms(213)
        .is_some_and(|at| at <= 213 || at == revocation_retry));

    // Once the feedback drains, read-only discovery of a newly tagged PR also
    // runs while the exact revocation is in backoff.
    drain_feedback(&mut coordinator, 213);
    coordinator.on_webhook_hint(214, WebhookHint::PullRequest { number: 2 });
    let discovery = coordinator
        .on_alarm(214)
        .expect("discovery runs during revocation backoff");
    assert!(matches!(
        discovery.op,
        WorkOp::ObservePullRequest { number: 2 }
    ));
    assert_eq!(
        coordinator.state.outbox[&revocation_id].command.id, revocation_id,
        "discovery must not replace the exact revocation"
    );
}

#[test]
fn hard_block_predicate_allows_only_the_pending_gate_revocation() {
    let mut coordinator = coordinator();
    assert!(!coordinator.state.is_hard_blocked());
    coordinator.state.blocked = Some(BlockedState {
        pr: Some(1),
        command_id: Some(2),
        message: "blocked".into(),
        at_ms: 10,
        gate_revocation: None,
    });
    assert!(coordinator.state.is_hard_blocked());
    assert!(coordinator.on_alarm(10).is_none());
    assert_eq!(coordinator.next_alarm_at_ms(10), None);

    coordinator.state.blocked.as_mut().unwrap().gate_revocation = Some(GateRevocation {
        revocation_command_id: 99,
        merge_command_id: 2,
        pr: 1,
        generation: 1,
        head_sha: "b".repeat(40),
        request_id: Some("r".into()),
        attempts: 0,
        next_attempt_at_ms: 20,
        last_error: None,
    });
    assert!(!coordinator.state.is_hard_blocked());
    assert_eq!(coordinator.next_alarm_at_ms(10), Some(20));
}

#[test]
fn normal_post_merge_pause_resumes_without_a_gate_revocation() {
    let mut coordinator = coordinator();
    boot_queued_pr(&mut coordinator, 100);
    coordinator.state.core.paused = Some(mergespan_core::QueuePause {
        reason: mergespan_core::PauseReason::PostMergeMismatch,
        pr: Some(1),
        message: "mismatch".into(),
        expected: Some(mergespan_core::MergeExpectation {
            parent: "base1".into(),
            tree: "tree1".into(),
        }),
        actual: Some(mergespan_core::MergeExpectation {
            parent: "other".into(),
            tree: "other".into(),
        }),
    });
    let outcome = coordinator.apply_panel_request(
        101,
        panel(
            PanelAction::Resume,
            Some(1),
            Permission::Admin,
            true,
            "r-post",
        ),
    );
    assert!(matches!(
        outcome,
        PanelOutcome::Accepted(ref accepted) if !accepted.deferred
    ));
    assert!(coordinator.state.core.paused.is_none());
    assert!(coordinator.state.blocked.is_none());
}

#[test]
fn idle_reconciles_back_off_from_one_minute_to_thirty_minutes_and_cap() {
    let mut queue = coordinator();
    queue.state.next_reconcile_at_ms = 0;
    queue.state.idle_rescans = 0;
    let mut now = 1_000_000;
    for expected in [
        60_000_u64, 120_000, 240_000, 480_000, 960_000, 1_800_000, 1_800_000,
    ] {
        let work = next_work(&mut queue, now);
        assert!(matches!(work.op, WorkOp::ObserveQueue));
        assert!(matches!(work.key, WorkKey::ListQueue { .. }));
        queue
            .apply_work(now, work.key, WorkResult::Queue(Ok(Vec::new())))
            .unwrap();
        assert_eq!(
            queue.state.next_reconcile_at_ms,
            now.saturating_add(expected),
            "idle rescan after {now}"
        );
        now = queue.state.next_reconcile_at_ms;
    }
    assert!(queue.state.idle_rescans >= 6);
}

#[test]
fn accepted_work_shortens_the_armed_idle_rescan_deadline() {
    let mut queue = coordinator();
    queue.state.idle_rescans = 6;
    queue.state.next_reconcile_at_ms = 2_000_000;
    queue.on_webhook_hint(1_000_000, WebhookHint::PullRequest { number: 9 });
    assert_eq!(queue.state.idle_rescans, 0);
    assert_eq!(
        queue.state.next_reconcile_at_ms,
        1_000_000 + FULL_RECONCILE_MS,
        "the outstanding 30-minute scan is shortened to the normal cadence"
    );
    let hint = queue
        .on_alarm(1_000_000)
        .expect("the queued hint runs before the shortened scan");
    assert!(matches!(hint.op, WorkOp::ObservePullRequest { number: 9 }));
    assert_eq!(queue.state.next_reconcile_at_ms, 1_060_000);
}

#[test]
fn accepted_hint_resets_idle_backoff() {
    let mut queue = coordinator();
    queue.state.next_reconcile_at_ms = 0;
    for (level, now) in (0..4).zip([1_000_000_u64, 1_060_000, 1_180_000, 1_420_000]) {
        let work = next_work(&mut queue, now);
        queue
            .apply_work(now, work.key, WorkResult::Queue(Ok(Vec::new())))
            .unwrap();
        assert_eq!(queue.state.idle_rescans, level + 1);
    }
    queue.on_webhook_hint(2_000_000, WebhookHint::PullRequest { number: 9 });
    assert_eq!(queue.state.idle_rescans, 0);
    let work = queue.on_alarm(2_000_000).expect("hint read");
    assert!(matches!(work.op, WorkOp::ObservePullRequest { number: 9 }));
}

#[test]
fn a_nonempty_queue_resets_idle_backoff() {
    let mut queue = coordinator();
    queue.state.next_reconcile_at_ms = 0;
    for now in [1_000_000_u64, 1_060_000, 1_180_000] {
        let work = next_work(&mut queue, now);
        queue
            .apply_work(now, work.key, WorkResult::Queue(Ok(Vec::new())))
            .unwrap();
    }
    assert!(queue.state.idle_rescans >= 3);

    queue.on_webhook_hint(1_300_000, WebhookHint::PullRequest { number: 3 });
    let read = queue.on_alarm(1_300_000).expect("hint read");
    queue
        .apply_work(
            1_300_000,
            read.key,
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(3, "head3", "", read.seq))),
        )
        .unwrap();
    assert_eq!(queue.state.core.queue, vec![3]);

    queue.on_webhook_hint(1_300_000, WebhookHint::Reconcile);
    let list = loop {
        let work = queue.on_alarm(1_300_000).expect("reconcile work");
        match work.op {
            WorkOp::ObserveQueue => break work,
            WorkOp::VerifyDefaultBranch => queue
                .apply_work(
                    1_300_000,
                    work.key,
                    WorkResult::DefaultBranch(Ok(queue.state.config.base.clone())),
                )
                .unwrap(),
            WorkOp::Command(_) => queue
                .apply_work(1_300_000, work.key, settle(CommandOutcome::Completed))
                .unwrap(),
            other => panic!("unexpected work before the list: {other:?}"),
        }
    };
    queue
        .apply_work(
            1_300_000,
            list.key,
            WorkResult::Queue(Ok(vec![pr_obs(3, "head3", "", list.seq)])),
        )
        .unwrap();
    assert_eq!(queue.state.idle_rescans, 0);
    assert_eq!(
        queue.state.next_reconcile_at_ms,
        1_300_000 + FULL_RECONCILE_MS
    );
}

#[test]
fn an_active_candidate_does_not_grow_idle_backoff() {
    let mut queue = coordinator();
    let (work, command) = create_and_reach_merge(&mut queue, 700);
    assert!(queue.state.core.active.is_some());
    let reconcile = queue.next_reconcile_work(701);
    assert!(reconcile.is_none(), "active work owns the alarm");
    assert_eq!(queue.state.idle_rescans, 0);
    assert!(queue.state.next_reconcile_at_ms >= 700);
    let _ = (work, command);
}

#[test]
fn old_coordinator_state_without_idle_rescans_still_decodes() {
    let state = coordinator().state().clone();
    let mut value = serde_json::to_value(state).unwrap();
    value.as_object_mut().unwrap().remove("idle_rescans");
    let parsed: CoordinatorState = serde_json::from_value(value).unwrap();
    assert_eq!(parsed.idle_rescans, 0);
    assert!(!serde_json::to_string(&coordinator().state())
        .unwrap()
        .contains("idle_rescans"));
}

#[test]
fn panel_reconcile_schedules_an_immediate_reconcile() {
    let mut coordinator = coordinator();
    let _ = coordinator.take_events();
    let outcome = coordinator.apply_panel_request(
        500,
        panel(
            PanelAction::Reconcile,
            None,
            Permission::Write,
            false,
            "r-rec",
        ),
    );
    assert!(matches!(outcome, PanelOutcome::Accepted(_)));
    assert_eq!(coordinator.state.reconcile_requested_at_ms, Some(500));
    let events = coordinator.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::ReconcileRequested);
    assert_eq!(events[0].source, EventSource::Panel);
}

#[test]
fn manual_pause_and_freeze_hold_scheduling_without_touching_safety_pause() {
    let mut queue = coordinator();
    let paused = queue.apply_panel_request(
        10,
        panel(
            PanelAction::Pause {
                reason: "maintenance".into(),
            },
            None,
            Permission::Write,
            false,
            "manual-pause",
        ),
    );
    assert!(matches!(paused, PanelOutcome::Accepted(_)));
    assert!(queue.state.core.manual_pause.is_some());
    assert!(queue.state.core.paused.is_none());

    queue.on_webhook_hint(11, WebhookHint::PullRequest { number: 1 });
    let work = queue.on_alarm(11).expect("hint work");
    queue
        .apply_work(
            11,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(
                1, "head1", "base1", work.seq,
            ))),
        )
        .unwrap();
    assert!(queue.state.core.active.is_none());
    assert!(queue
        .state
        .outbox
        .values()
        .all(|entry| !matches!(entry.command.action, Action::CreateCandidate { .. })));

    let unpaused = queue.apply_panel_request(
        12,
        panel(
            PanelAction::Unpause,
            None,
            Permission::Write,
            false,
            "manual-unpause",
        ),
    );
    assert!(matches!(unpaused, PanelOutcome::Accepted(_)));
    let work = queue.on_alarm(12).expect("create work after unpause");
    assert!(matches!(work.op, WorkOp::Command(ref command)
        if matches!(command.action, Action::CreateCandidate { .. })));

    let mut frozen = coordinator();
    let (_, merge) = create_and_reach_merge(&mut frozen, 100);
    record_merge_intent(&mut frozen, &merge);
    let outcome = frozen.apply_panel_request(
        13,
        panel(
            PanelAction::Freeze {
                reason: "no merges".into(),
            },
            None,
            Permission::Write,
            false,
            "manual-freeze",
        ),
    );
    assert!(matches!(outcome, PanelOutcome::Accepted(_)));
    assert!(frozen.state.core.freeze.is_some());
    assert!(frozen.state.core.manual_pause.is_none());
    let entry = frozen.state.outbox.get(&merge.id).unwrap();
    assert!(frozen.merge_hold_barred(merge.id, entry));
    let unfrozen = frozen.apply_panel_request(
        101,
        panel(
            PanelAction::Unfreeze,
            None,
            Permission::Write,
            false,
            "manual-unfreeze",
        ),
    );
    assert!(matches!(unfrozen, PanelOutcome::Accepted(_)));
    let entry = frozen.state.outbox.get(&merge.id).unwrap();
    assert!(!frozen.merge_hold_barred(merge.id, entry));
}

#[test]
fn manual_unpause_and_unfreeze_never_clear_a_seeded_safety_pause() {
    let safety = mergespan_core::QueuePause {
        reason: mergespan_core::PauseReason::CommandFailure,
        pr: Some(4),
        message: "a critical command failed".into(),
        expected: None,
        actual: None,
    };
    let mut queue = coordinator();
    queue.state.core.paused = Some(safety.clone());

    for (at, action, request) in [
        (10, PanelAction::Unpause, "idle-unpause"),
        (11, PanelAction::Unfreeze, "idle-unfreeze"),
    ] {
        assert_eq!(
            queue.apply_panel_request(at, panel(action, None, Permission::Write, false, request)),
            PanelOutcome::Rejected(PanelRejection::NotPaused)
        );
        assert_eq!(queue.state.core.paused.as_ref(), Some(&safety));
    }

    // Both independent manual holds may be set and released; neither release
    // may touch the seeded fail-closed pause.
    for (at, action, request) in [
        (
            20,
            PanelAction::Pause {
                reason: "maintenance".into(),
            },
            "hold",
        ),
        (
            21,
            PanelAction::Freeze {
                reason: "no merges".into(),
            },
            "freeze",
        ),
    ] {
        assert!(matches!(
            queue.apply_panel_request(at, panel(action, None, Permission::Write, false, request)),
            PanelOutcome::Accepted(_)
        ));
    }
    assert_eq!(queue.state.core.paused.as_ref(), Some(&safety));
    assert!(queue.state.core.manual_pause.is_some());
    assert!(queue.state.core.freeze.is_some());

    assert!(matches!(
        queue.apply_panel_request(
            22,
            panel(
                PanelAction::Unpause,
                None,
                Permission::Write,
                false,
                "release-hold"
            )
        ),
        PanelOutcome::Accepted(_)
    ));
    assert_eq!(queue.state.core.paused.as_ref(), Some(&safety));
    assert!(queue.state.core.manual_pause.is_none());
    assert!(queue.state.core.freeze.is_some());

    assert!(matches!(
        queue.apply_panel_request(
            23,
            panel(
                PanelAction::Unfreeze,
                None,
                Permission::Write,
                false,
                "release-freeze"
            )
        ),
        PanelOutcome::Accepted(_)
    ));
    assert_eq!(queue.state.core.paused.as_ref(), Some(&safety));
    assert!(queue.state.core.freeze.is_none());
}

#[test]
fn comment_queue_command_adds_label_reacts_and_audits_the_commenter() {
    let mut coordinator = coordinator();
    let command = CommentCommand {
        comment_id: 77,
        number: 5,
        login: "alice".into(),
        user_id: 9001,
        mention: "mergespan".into(),
        command: "queue".into(),
    };
    coordinator.state.pending_comments.insert(
        77,
        PendingComment {
            command,
            received_at_ms: 1,
            attempts: 0,
            next_attempt_at_ms: 1,
            in_flight: false,
            last_error: None,
            superseded_labels: Default::default(),
        },
    );
    let observation = PullRequestObservation {
        labels: BTreeSet::new(),
        ..pr_obs(5, "head5", "base1", 3)
    };
    coordinator
        .apply_work(
            4,
            WorkKey::Comment(77),
            WorkResult::Comment(Ok(CommentWork::Read {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                pull: Box::new(PullRequestFetch::Found(observation)),
            })),
        )
        .unwrap();

    assert!(coordinator.state.pending_comments.is_empty());
    assert_eq!(
        coordinator
            .state
            .app_identity
            .as_ref()
            .unwrap()
            .identity
            .slug,
        "mergespan"
    );
    assert_eq!(add_label_commands(&coordinator), 1);
    assert!(coordinator.state.outbox.values().any(|entry| matches!(
        entry.command.action,
        Action::React { comment_id: 77, ref content } if content == "+1"
    )));
    let events = coordinator.take_events();
    let requested = events
        .iter()
        .find(|event| event.kind == EventKind::CommandRequested)
        .expect("command requested event");
    assert_eq!(requested.source, EventSource::Comment);
    assert_eq!(requested.actor.as_deref(), Some("alice"));
    assert_eq!(requested.request_id.as_deref(), Some("comment:77"));
    assert!(matches!(
        requested.detail,
        EventDetail::CommandRequested { ref command, ref result, .. }
            if command == "queue" && result == "accepted"
    ));
}

#[test]
fn comment_permission_denial_reacts_confused_without_a_reply_or_labels() {
    let mut coordinator = coordinator();
    coordinator.state.pending_comments.insert(
        78,
        PendingComment {
            command: CommentCommand {
                comment_id: 78,
                number: 5,
                login: "mallory".into(),
                user_id: 9002,
                mention: "mergespan".into(),
                command: "help".into(),
            },
            received_at_ms: 1,
            attempts: 0,
            next_attempt_at_ms: 1,
            in_flight: false,
            last_error: None,
            superseded_labels: Default::default(),
        },
    );
    coordinator
        .apply_work(
            4,
            WorkKey::Comment(78),
            WorkResult::Comment(Ok(CommentWork::Denied {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                fresh: true,
            })),
        )
        .unwrap();
    assert!(coordinator.state.pending_comments.is_empty());
    assert!(coordinator.comment_denial_cached(9002, 4));
    assert!(reply_comments(&coordinator).is_empty());
    assert!(label_actions(&coordinator).is_empty());
    let reactions: Vec<_> = coordinator
        .state
        .outbox
        .values()
        .filter_map(|entry| match &entry.command.action {
            Action::React {
                comment_id,
                content,
            } => Some((*comment_id, content.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(reactions, vec![(78, "confused".to_owned())]);
    let events = coordinator.take_events();
    assert_eq!(events.len(), 1, "{events:?}");
    let rejected = &events[0];
    assert_eq!(rejected.kind, EventKind::CommandRequested);
    assert_eq!(rejected.source, EventSource::Comment);
    assert_eq!(rejected.actor.as_deref(), Some("mallory"));
    assert_eq!(rejected.request_id.as_deref(), Some("comment:78"));
    assert!(matches!(
        rejected.detail,
        EventDetail::CommandRequested { ref command, ref result, ref reason }
            if command == "help"
                && result == "rejected"
                && reason.as_deref().is_some_and(|reason| reason.contains("write permission"))
    ));
}

#[test]
fn comment_permission_denial_cache_lasts_ten_minutes_without_refreshing_on_hits() {
    let mut coordinator = coordinator();
    coordinator.remember_comment_denial(1_000, 9002);
    assert!(!coordinator.comment_denial_cached(9003, 1_000));
    assert!(coordinator.comment_denial_cached(9002, 1_000));
    assert!(coordinator.comment_denial_cached(9002, 1_000 + COMMENT_DENIAL_CACHE_MS - 1));
    // Hitting the cache neither extends the entry nor inserts a duplicate.
    assert_eq!(coordinator.state.comment_denials.len(), 1);
    coordinator.remember_comment_denial(1_000 + COMMENT_DENIAL_CACHE_MS - 1, 9002);
    assert_eq!(coordinator.state.comment_denials.len(), 1);
    assert!(!coordinator.comment_denial_cached(9002, 1_000 + COMMENT_DENIAL_CACHE_MS));

    let restored = Coordinator::decode(&coordinator.encode().unwrap()).unwrap();
    assert!(restored.comment_denial_cached(9002, 1_000 + COMMENT_DENIAL_CACHE_MS - 1));
    assert!(!restored.comment_denial_cached(9002, 1_000 + COMMENT_DENIAL_CACHE_MS));
}

#[test]
fn comment_permission_denial_cache_starts_a_new_window_after_expiry() {
    let mut coordinator = coordinator();
    coordinator.remember_comment_denial(1_000, 9002);
    assert_eq!(
        coordinator.state.comment_denials[0].expires_at_ms,
        1_000 + COMMENT_DENIAL_CACHE_MS
    );

    // A repeat before the deadline is a cache hit, not a refresh.
    coordinator.remember_comment_denial(1_000 + COMMENT_DENIAL_CACHE_MS - 1, 9002);
    assert_eq!(
        coordinator.state.comment_denials[0].expires_at_ms,
        1_000 + COMMENT_DENIAL_CACHE_MS
    );
    assert!(!coordinator.comment_denial_cached(9002, 1_000 + COMMENT_DENIAL_CACHE_MS));

    // A fresh denial at the expired boundary begins a new ten-minute window.
    coordinator.remember_comment_denial(1_000 + COMMENT_DENIAL_CACHE_MS, 9002);
    assert_eq!(coordinator.state.comment_denials.len(), 1);
    assert_eq!(
        coordinator.state.comment_denials[0].expires_at_ms,
        1_000 + 2 * COMMENT_DENIAL_CACHE_MS
    );
    assert!(coordinator.comment_denial_cached(9002, 1_000 + 2 * COMMENT_DENIAL_CACHE_MS - 1));
    assert!(!coordinator.comment_denial_cached(9002, 1_000 + 2 * COMMENT_DENIAL_CACHE_MS));

    // The same happens again on the next expiry, never on a hit alone.
    coordinator.remember_comment_denial(1_000 + 2 * COMMENT_DENIAL_CACHE_MS, 9002);
    assert_eq!(
        coordinator.state.comment_denials[0].expires_at_ms,
        1_000 + 3 * COMMENT_DENIAL_CACHE_MS
    );
}

#[test]
fn comment_permission_denial_cache_hit_does_not_refresh_after_expiry() {
    let mut coordinator = coordinator();
    coordinator.remember_comment_denial(1_000, 9002);
    coordinator.state.pending_comments.insert(
        82,
        PendingComment {
            command: CommentCommand {
                comment_id: 82,
                number: 5,
                login: "mallory".into(),
                user_id: 9002,
                mention: "mergespan".into(),
                command: "help".into(),
            },
            received_at_ms: 1,
            attempts: 0,
            next_attempt_at_ms: 1,
            in_flight: false,
            last_error: None,
            superseded_labels: Default::default(),
        },
    );

    // A cache-hit result can be applied after its deadline. It still answers
    // this command, but must not mint a new denial window from the stale hit.
    coordinator
        .apply_work(
            1_000 + COMMENT_DENIAL_CACHE_MS,
            WorkKey::Comment(82),
            WorkResult::Comment(Ok(CommentWork::Denied {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                fresh: false,
            })),
        )
        .unwrap();
    assert!(!coordinator.comment_denial_cached(9002, 1_000 + COMMENT_DENIAL_CACHE_MS));
    assert_eq!(coordinator.state.comment_denials.len(), 1);
    assert_eq!(
        coordinator.state.comment_denials[0].expires_at_ms,
        1_000 + COMMENT_DENIAL_CACHE_MS
    );
    assert!(reply_comments(&coordinator).is_empty());
    assert!(label_actions(&coordinator).is_empty());
    let reactions: Vec<_> = coordinator
        .state
        .outbox
        .values()
        .filter_map(|entry| match &entry.command.action {
            Action::React {
                comment_id,
                content,
            } => Some((*comment_id, content.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(reactions, vec![(82, "confused".to_owned())]);
}

#[test]
fn comment_permission_denial_cache_is_bounded_fifo() {
    let mut coordinator = coordinator();
    for user_id in 1..=COMMENT_DENIAL_CACHE_LIMIT as u64 {
        coordinator.remember_comment_denial(0, user_id);
    }
    assert_eq!(
        coordinator.state.comment_denials.len(),
        COMMENT_DENIAL_CACHE_LIMIT
    );
    let front = coordinator.state.comment_denials.front().unwrap().clone();
    assert!(coordinator.comment_denial_cached(1, 1));
    assert_eq!(
        coordinator.state.comment_denials.front().unwrap(),
        &front,
        "a cache hit must not refresh the entry or change FIFO order"
    );
    coordinator.remember_comment_denial(1, COMMENT_DENIAL_CACHE_LIMIT as u64 + 1);
    assert_eq!(
        coordinator.state.comment_denials.len(),
        COMMENT_DENIAL_CACHE_LIMIT
    );
    assert!(
        !coordinator.comment_denial_cached(1, 1),
        "oldest is evicted"
    );
    assert!(coordinator.comment_denial_cached(2, 1));
    assert!(coordinator.comment_denial_cached(COMMENT_DENIAL_CACHE_LIMIT as u64 + 1, 1));
    assert!(
        !coordinator.comment_denial_cached(0, 1),
        "user id 0 is never cached"
    );
}

#[test]
fn comment_permission_denial_cache_restore_keeps_the_newest_entries() {
    let mut coordinator = coordinator();
    for user_id in 1..=COMMENT_DENIAL_CACHE_LIMIT as u64 + 5 {
        coordinator.state.comment_denials.push_back(CommentDenial {
            user_id,
            expires_at_ms: 1_000,
        });
    }
    let restored = Coordinator::decode(&coordinator.encode().unwrap()).unwrap();
    assert_eq!(
        restored.state.comment_denials.len(),
        COMMENT_DENIAL_CACHE_LIMIT
    );
    assert!(!restored.comment_denial_cached(1, 1), "oldest is dropped");
    assert!(restored.comment_denial_cached(6, 1));
    assert!(restored.comment_denial_cached(COMMENT_DENIAL_CACHE_LIMIT as u64 + 5, 1));
}

#[test]
fn comment_permission_denial_cache_is_scoped_to_one_repository() {
    let mut first = coordinator();
    let mut second = Coordinator::new("other/repo", config(), Some("cfg2".into()));
    first.remember_comment_denial(1_000, 9002);
    assert!(first.comment_denial_cached(9002, 1_001));
    assert!(!second.comment_denial_cached(9002, 1_001));
    second.remember_comment_denial(1_001, 9002);
    assert!(second.comment_denial_cached(9002, 1_002));
}

#[test]
fn comment_permission_unavailable_retries_then_replies_once() {
    let mut coordinator = coordinator();
    coordinator.state.pending_comments.insert(
        80,
        PendingComment {
            command: CommentCommand {
                comment_id: 80,
                number: 5,
                login: "alice".into(),
                user_id: 9001,
                mention: "mergespan".into(),
                command: "help".into(),
            },
            received_at_ms: 1,
            attempts: 0,
            next_attempt_at_ms: 1,
            in_flight: false,
            last_error: None,
            superseded_labels: Default::default(),
        },
    );
    let mut now = 1;
    for attempt in 0..MAX_ATTEMPTS {
        let work = coordinator
            .next_comment_work(now)
            .expect("the permission backoff must stay wakeable");
        assert_eq!(work.key, WorkKey::Comment(80));
        coordinator
            .apply_work(
                now,
                work.key,
                WorkResult::Comment(Ok(CommentWork::PermissionUnavailable)),
            )
            .unwrap();
        if attempt + 1 < MAX_ATTEMPTS {
            now = coordinator.state.pending_comments[&80].next_attempt_at_ms;
            assert!(coordinator.state.pending_comments.contains_key(&80));
        }
    }
    assert!(coordinator.state.pending_comments.is_empty());
    assert!(coordinator.state.comment_denials.is_empty());
    assert!(!coordinator
        .state
        .outbox
        .values()
        .any(|entry| matches!(entry.command.action, Action::React { .. })));
    let replies = reply_comments(&coordinator);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0].0, 80);
    assert!(replies[0].1.contains("could not verify"), "{replies:?}");
}

#[test]
fn denied_comment_reaction_failure_does_not_fall_back_to_a_reply() {
    let mut coordinator = coordinator();
    coordinator.state.pending_comments.insert(
        81,
        PendingComment {
            command: CommentCommand {
                comment_id: 81,
                number: 5,
                login: "mallory".into(),
                user_id: 9002,
                mention: "mergespan".into(),
                command: "queue".into(),
            },
            received_at_ms: 1,
            attempts: 0,
            next_attempt_at_ms: 1,
            in_flight: false,
            last_error: None,
            superseded_labels: Default::default(),
        },
    );
    coordinator
        .apply_work(
            2,
            WorkKey::Comment(81),
            WorkResult::Comment(Ok(CommentWork::Denied {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                fresh: true,
            })),
        )
        .unwrap();
    let reaction = coordinator
        .state
        .outbox
        .iter()
        .find_map(|(id, entry)| matches!(entry.command.action, Action::React { .. }).then_some(*id))
        .expect("confused reaction");
    let mut now = 2;
    for _ in 0..MAX_ATTEMPTS {
        let work = coordinator
            .advance_outbox(reaction, now)
            .expect("the reaction retries");
        coordinator
            .apply_work(
                now,
                work.key,
                WorkResult::Command(Ok(CommandExecution::Retry("reaction timed out".into()))),
            )
            .unwrap();
        if let Some(entry) = coordinator.state.outbox.get(&reaction) {
            now = entry.next_attempt_at_ms.max(now + 1);
        }
    }
    assert!(!coordinator.state.outbox.contains_key(&reaction));
    assert!(reply_comments(&coordinator).is_empty());
    assert!(label_actions(&coordinator).is_empty());
}

#[test]
fn comment_enqueue_of_a_draft_rejects_with_one_line_reason() {
    let mut coordinator = coordinator();
    coordinator.state.pending_comments.insert(
        79,
        PendingComment {
            command: CommentCommand {
                comment_id: 79,
                number: 5,
                login: "alice".into(),
                user_id: 9001,
                mention: "mergespan".into(),
                command: "urgent".into(),
            },
            received_at_ms: 1,
            attempts: 0,
            next_attempt_at_ms: 1,
            in_flight: false,
            last_error: None,
            superseded_labels: Default::default(),
        },
    );
    let mut observation = PullRequestObservation {
        labels: BTreeSet::new(),
        ..pr_obs(5, "head5", "base1", 3)
    };
    observation.draft = true;
    coordinator
        .apply_work(
            4,
            WorkKey::Comment(79),
            WorkResult::Comment(Ok(CommentWork::Read {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                pull: Box::new(PullRequestFetch::Found(observation)),
            })),
        )
        .unwrap();
    assert_eq!(add_label_commands(&coordinator), 0);
    assert!(!coordinator
        .state
        .outbox
        .values()
        .any(|entry| matches!(entry.command.action, Action::React { .. })));
    let comments: Vec<_> = coordinator
        .state
        .outbox
        .values()
        .filter_map(|entry| match &entry.command.action {
            Action::Comment {
                body,
                reply_to: Some(comment_id),
                ..
            } => Some((*comment_id, body.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].0, 79, "the marker carries the trigger");
    assert!(comments[0].1.starts_with("@alice "), "{comments:?}");
    assert!(comments[0].1.contains("draft"), "{comments:?}");
    assert!(!comments[0].1.contains('\n'));
    let rejected = coordinator
        .take_events()
        .into_iter()
        .find(|event| event.kind == EventKind::CommandRequested)
        .expect("rejected intent event");
    assert!(matches!(
        rejected.detail,
        EventDetail::CommandRequested { ref result, ref reason, .. }
            if result == "rejected" && reason.as_deref().is_some_and(|reason| reason.contains("draft"))
    ));
}

#[test]
fn urgent_then_dequeue_with_stale_labels_schedules_both_removals_and_survives_restart() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 101, 5, "alice", "urgent", stale.clone());
    assert_eq!(
        label_actions(&queue)
            .into_iter()
            .filter(|(_, kind, _)| *kind == "add")
            .count(),
        1,
        "urgent must schedule its bundled add intent"
    );

    stale.seq = 4;
    apply_comment(&mut queue, 5, 102, 5, "alice", "dequeue", stale);
    let actions = label_actions(&queue);
    assert_eq!(
        actions.iter().filter(|(_, kind, _)| *kind == "add").count(),
        0,
        "the later dequeue supersedes the stale urgent add"
    );
    let removes: Vec<_> = actions
        .iter()
        .filter(|(_, kind, _)| *kind == "remove")
        .map(|(_, _, labels)| labels.clone())
        .collect();
    assert_eq!(
        removes.len(),
        2,
        "both labels are always deleted: {actions:?}"
    );
    assert!(removes.iter().flatten().any(|label| label == "queue"));
    assert!(removes.iter().flatten().any(|label| label == "urgent"));

    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    let ids: Vec<CommandId> = label_actions(&queue)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    for id in ids {
        let work = queue.advance_outbox(id, 6).expect("removal work");
        queue
            .apply_work(
                7,
                work.key,
                WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
            )
            .unwrap();
    }
    let events = queue.take_events();
    let dequeued: Vec<_> = events
        .iter()
        .filter(|event| event.kind == EventKind::Dequeued)
        .collect();
    assert_eq!(dequeued.len(), 1, "one canonical dequeue lifecycle");
    assert_eq!(dequeued[0].source, EventSource::Comment);
    assert_eq!(dequeued[0].actor.as_deref(), Some("alice"));
    assert_eq!(dequeued[0].request_id.as_deref(), Some("comment:102"));
    assert!(reply_comments(&queue).is_empty());
    assert!(
        label_actions(&queue)
            .iter()
            .all(|(_, kind, _)| *kind == "remove"),
        "no old add may run after the dequeue"
    );
}

#[test]
fn comment_enqueue_does_not_trust_stale_present_labels() {
    let mut queue = coordinator();
    let observation = pr_obs(5, "head5", "base1", 3);
    assert!(observation.has_label("queue"));
    apply_comment(&mut queue, 4, 201, 5, "alice", "queue", observation.clone());
    assert!(
        label_actions(&queue)
            .iter()
            .any(|(_, kind, labels)| *kind == "add" && labels == &["queue".to_owned()]),
        "a stale present label cannot suppress the queue intent"
    );

    let mut both = observation;
    both.labels.insert("urgent".into());
    both.seq = 5;
    apply_comment(&mut queue, 6, 202, 5, "alice", "urgent", both);
    let adds: Vec<_> = label_actions(&queue)
        .into_iter()
        .filter(|(_, kind, _)| *kind == "add")
        .collect();
    assert_eq!(adds.len(), 1, "the newer urgent intent is the only add");
    assert_eq!(
        adds[0].2,
        vec!["queue".to_owned(), "urgent".to_owned()],
        "urgent always bundles both labels"
    );
}

#[test]
fn comment_intents_verify_in_received_order_across_permission_backoff() {
    let mut queue = coordinator();
    for (id, received, next, command) in [(801, 1, 100, "queue"), (802, 2, 1, "dequeue")] {
        queue.state.pending_comments.insert(
            id,
            PendingComment {
                command: CommentCommand {
                    comment_id: id,
                    number: 5,
                    login: "alice".into(),
                    user_id: 9001,
                    mention: "mergespan".into(),
                    command: command.into(),
                },
                received_at_ms: received,
                attempts: 0,
                next_attempt_at_ms: next,
                in_flight: false,
                last_error: None,
                superseded_labels: Default::default(),
            },
        );
    }
    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    assert!(
        queue.next_comment_work(2).is_none(),
        "the newer due command cannot pass the older backoff"
    );
    assert_eq!(
        queue.next_alarm_at_ms(2),
        Some(100),
        "the alarm must wait for the oldest command, not spin on the newer one"
    );
    assert_eq!(queue.state.pending_comments.len(), 2);

    let older = queue.next_comment_work(100).expect("older comment");
    assert_eq!(older.key, WorkKey::Comment(801));
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    queue
        .apply_work(
            100,
            older.key,
            WorkResult::Comment(Ok(CommentWork::Read {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                pull: Box::new(PullRequestFetch::Found(stale)),
            })),
        )
        .unwrap();
    assert!(label_actions(&queue)
        .iter()
        .any(|(_, kind, labels)| *kind == "add" && labels == &["queue".to_owned()]));

    let newer = queue.next_comment_work(101).expect("newer comment");
    assert_eq!(newer.key, WorkKey::Comment(802));
    let mut stale = pr_obs(5, "head5", "base1", 4);
    stale.labels.clear();
    queue
        .apply_work(
            101,
            newer.key,
            WorkResult::Comment(Ok(CommentWork::Read {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                pull: Box::new(PullRequestFetch::Found(stale)),
            })),
        )
        .unwrap();
    let actions = label_actions(&queue);
    assert!(actions.iter().all(|(_, kind, _)| *kind == "remove"));
    assert_eq!(
        actions
            .iter()
            .filter(|(_, kind, labels)| {
                *kind == "remove" && labels.iter().any(|label| label == "queue")
            })
            .count(),
        1
    );
    assert!(actions.iter().any(|(_, kind, labels)| {
        *kind == "remove" && labels.iter().any(|label| label == "urgent")
    }));
}

#[test]
fn pending_automatic_queue_unlabel_does_not_hide_dequeue_urgent_removal() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 100);
    observe_pr(&mut queue, 100, 1, "head1", 2);
    let generation = queue.state.core.pull_requests[&1].generation;
    queue
        .state
        .core
        .pull_requests
        .get_mut(&1)
        .unwrap()
        .labels
        .insert("urgent".into());
    let automatic = 700;
    queue
        .state
        .core
        .pull_requests
        .get_mut(&1)
        .unwrap()
        .unlabel_pending = Some(automatic);
    queue.enqueue(Command {
        id: automatic,
        pr: 1,
        generation,
        action: Action::RemoveLabel {
            label: "queue".into(),
        },
    });
    let automatic_entry = queue.state.outbox.get_mut(&automatic).unwrap();
    automatic_entry.phase = OutboxPhase::Ambiguous;
    automatic_entry.attempts = 3;
    automatic_entry.next_attempt_at_ms = 10_000;
    automatic_entry.last_error = Some("DELETE transient".into());
    assert!(queue.state.outbox.contains_key(&automatic));

    let mut stale = pr_obs(1, "head1", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 101, 201, 1, "alice", "dequeue", stale);

    let actions = label_actions(&queue);
    assert!(!queue.state.outbox.contains_key(&automatic));
    assert!(actions.iter().any(|(_, kind, labels)| {
        *kind == "remove" && labels.iter().any(|label| label == "queue")
    }));
    assert!(
        actions.iter().any(|(_, kind, labels)| {
            *kind == "remove" && labels.iter().any(|label| label == "urgent")
        }),
        "a pending automatic unlabel cannot skip urgent removal: {actions:?}"
    );
    assert!(queue.state.core.pull_requests[&1].unlabel_pending.is_some());
    let ids: Vec<CommandId> = actions.into_iter().map(|(id, _, _)| id).collect();
    for id in ids {
        let work = queue
            .advance_outbox(id, 10_001)
            .expect("dequeue removal past the stale auto retry");
        queue
            .apply_work(
                10_002,
                work.key,
                WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
            )
            .unwrap();
    }
    assert!(label_actions(&queue).is_empty());
    assert!(queue.state.pending_comments.is_empty());
}

#[test]
fn dequeue_then_queue_keeps_the_newer_add_last_after_a_selected_remove() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 301, 5, "alice", "dequeue", stale.clone());
    let queue_remove = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, labels)| *kind == "remove" && labels == &["queue".to_owned()])
        .map(|(id, _, _)| id)
        .expect("queue remove");
    let selected = queue
        .advance_outbox(queue_remove, 5)
        .expect("select remove");

    stale.seq = 6;
    apply_comment(&mut queue, 6, 302, 5, "alice", "queue", stale);
    assert!(queue.state.outbox.contains_key(&queue_remove));
    assert_eq!(
        queue.state.outbox[&queue_remove].phase,
        OutboxPhase::Sending,
        "a selected remove is allowed to settle first"
    );
    assert!(label_actions(&queue).iter().any(|(_, kind, labels)| {
        *kind == "add" && labels.iter().any(|label| label == "queue")
    }));

    queue
        .apply_work(
            7,
            selected.key,
            WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
        )
        .unwrap();
    let (work, command) = loop {
        let (work, command) = next_command(&mut queue, 8);
        match &command.action {
            Action::RemoveLabel { .. } => queue
                .apply_work(
                    9,
                    work.key,
                    WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
                )
                .unwrap(),
            Action::React { .. } => queue
                .apply_work(9, work.key, settle(CommandOutcome::Completed))
                .unwrap(),
            Action::AddLabel { label } if label == "queue" => break (work, command),
            other => panic!("later label intent was not last: {other:?}"),
        }
    };
    assert!(matches!(&command.action, Action::AddLabel { label } if label == "queue"));
    queue
        .apply_work(11, work.key, settle(CommandOutcome::Completed))
        .unwrap();
    assert!(!label_actions(&queue)
        .iter()
        .any(|(_, kind, labels)| *kind == "remove" && labels.iter().any(|label| label == "queue")));
}

#[test]
fn selected_add_settles_before_a_later_dequeue_removal() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 451, 5, "alice", "queue", stale.clone());
    let add = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, _)| *kind == "add")
        .map(|(id, _, _)| id)
        .expect("add label");
    let selected = queue.advance_outbox(add, 5).expect("select add");
    assert_eq!(queue.state.outbox[&add].phase, OutboxPhase::Sending);

    stale.seq = 6;
    apply_comment(&mut queue, 6, 452, 5, "alice", "dequeue", stale);
    assert!(queue.state.outbox.contains_key(&add));
    assert!(label_actions(&queue).iter().any(|(_, kind, labels)| {
        *kind == "remove" && labels.iter().any(|label| label == "queue")
    }));

    queue
        .apply_work(7, selected.key, settle(CommandOutcome::Completed))
        .unwrap();
    loop {
        let (work, command) = next_command(&mut queue, 8);
        match &command.action {
            Action::RemoveLabel { .. } => queue
                .apply_work(
                    9,
                    work.key,
                    WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
                )
                .unwrap(),
            Action::React { .. } => queue
                .apply_work(9, work.key, settle(CommandOutcome::Completed))
                .unwrap(),
            other => panic!("dequeue removal was not last: {other:?}"),
        }
        if !label_actions(&queue)
            .iter()
            .any(|(_, kind, _)| *kind == "remove")
        {
            break;
        }
    }
    assert!(label_actions(&queue).is_empty());
}

#[test]
fn selected_add_is_fenced_before_a_newer_panel_dequeue_replay() {
    let mut queue = coordinator();
    queue.state.core.pull_requests.insert(
        2,
        mergespan_core::TrackedPullRequest {
            number: 2,
            state: PrState::Open,
            draft: false,
            base_ref: "main".into(),
            base_repo_full_name: "o/r".into(),
            head_repo_full_name: "o/r".into(),
            head_sha: "head2".into(),
            base_sha: "base1".into(),
            labels: labels(&["queue"]),
            last_seq: 2,
            generation: 1,
            queue: Some(mergespan_core::QueuedPullRequest {
                urgent: false,
                interrupted: false,
                reuse_pr_head_disallowed: false,
            }),
            unlabel_pending: None,
            last_check: None,
        },
    );
    queue.state.core.queue.push(2);
    queue.state.core.manual_pause = Some(mergespan_core::ManualHold {
        reason: "test hold".into(),
        actor: "test".into(),
        at_ms: 1,
    });
    apply_comment(
        &mut queue,
        4,
        451,
        2,
        "alice",
        "queue",
        pr_obs(2, "head2", "base1", 3),
    );
    let add = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, _)| *kind == "add")
        .map(|(id, _, _)| id)
        .expect("add label");
    let selected = queue.advance_outbox(add, 5).expect("select add");
    assert_eq!(queue.state.outbox[&add].phase, OutboxPhase::Sending);

    assert!(matches!(
        queue.apply_panel_request(
            6,
            panel(
                PanelAction::Dequeue,
                Some(2),
                Permission::Write,
                false,
                "newer-dequeue",
            ),
        ),
        PanelOutcome::Accepted(_)
    ));
    assert!(queue.state.outbox[&add].superseded);

    // Simulate a stale in-flight result being discarded, then wake past every
    // old retry deadline. The fenced add must not replay over the deletes.
    loop {
        let (work, command) = next_command(&mut queue, 1_000);
        match &command.action {
            Action::RemoveLabel { .. } => queue
                .apply_work(
                    1_001,
                    work.key,
                    WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
                )
                .unwrap(),
            Action::React { .. } | Action::PublishCheckRun { .. } => queue
                .apply_work(1_001, work.key, settle(CommandOutcome::Completed))
                .unwrap(),
            other => panic!("superseded add replayed: {other:?}"),
        }
        if !label_actions(&queue)
            .iter()
            .any(|(_, kind, _)| *kind == "remove")
        {
            break;
        }
    }
    assert!(!queue.state.outbox.contains_key(&add));
    assert!(label_actions(&queue).is_empty());
    let _ = selected;
}

#[test]
fn old_add_retry_in_backoff_is_superseded_by_a_later_dequeue() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 401, 5, "alice", "queue", stale.clone());
    let add = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, _)| *kind == "add")
        .map(|(id, _, _)| id)
        .expect("add label");
    let work = queue.advance_outbox(add, 5).expect("issue add");
    queue
        .apply_work(
            6,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Retry("try later".into()))),
        )
        .unwrap();
    assert_eq!(queue.state.outbox[&add].phase, OutboxPhase::Ready);
    let add_retry_at = queue.state.outbox[&add].next_attempt_at_ms;
    assert!(add_retry_at > 6);

    stale.seq = 7;
    apply_comment(&mut queue, 7, 402, 5, "alice", "dequeue", stale);
    assert!(!queue.state.outbox.contains_key(&add));
    let actions = label_actions(&queue);
    assert!(actions.iter().all(|(_, kind, _)| *kind == "remove"));
    assert_eq!(
        actions
            .iter()
            .filter(|(_, kind, labels)| {
                *kind == "remove" && labels.iter().any(|label| label == "queue")
            })
            .count(),
        1
    );
    assert!(actions.iter().any(|(_, kind, labels)| {
        *kind == "remove" && labels.iter().any(|label| label == "urgent")
    }));

    // Past the old retry deadline the superseded add still must not replay.
    loop {
        let (work, command) = next_command(&mut queue, add_retry_at + 1);
        match &command.action {
            Action::RemoveLabel { .. } => queue
                .apply_work(
                    add_retry_at + 2,
                    work.key,
                    WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
                )
                .unwrap(),
            Action::React { .. } => queue
                .apply_work(
                    add_retry_at + 2,
                    work.key,
                    settle(CommandOutcome::Completed),
                )
                .unwrap(),
            other => panic!("superseded add replayed: {other:?}"),
        }
        if !label_actions(&queue)
            .iter()
            .any(|(_, kind, _)| *kind == "remove")
        {
            break;
        }
    }
    assert!(label_actions(&queue).is_empty());
}

#[test]
fn queue_only_supersession_keeps_the_untargeted_bundled_urgent_intent() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 705, 5, "alice", "urgent", stale);
    let bundled = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, _)| *kind == "add")
        .map(|(id, _, _)| id)
        .expect("bundled add");
    let old_work = queue.advance_outbox(bundled, 5).expect("issue bundled");
    assert_eq!(queue.state.outbox[&bundled].phase, OutboxPhase::Sending);

    queue.state.core.pull_requests.insert(
        5,
        mergespan_core::TrackedPullRequest {
            number: 5,
            state: PrState::Open,
            draft: false,
            base_ref: "main".into(),
            base_repo_full_name: "o/r".into(),
            head_repo_full_name: "o/r".into(),
            head_sha: "head5".into(),
            base_sha: "base1".into(),
            labels: labels(&["queue", "urgent"]),
            last_seq: 5,
            generation: 0,
            queue: Some(mergespan_core::QueuedPullRequest {
                urgent: true,
                interrupted: false,
                reuse_pr_head_disallowed: false,
            }),
            unlabel_pending: Some(800),
            last_check: None,
        },
    );
    queue.enqueue(Command {
        id: 800,
        pr: 5,
        generation: 0,
        action: Action::RemoveLabel {
            label: "queue".into(),
        },
    });
    let Action::AddLabels { labels, .. } = &queue.state.outbox[&bundled].command.action else {
        panic!("bundled add disappeared");
    };
    assert_eq!(labels, &["urgent".to_owned()]);
    assert!(queue.state.outbox.contains_key(&800));

    queue
        .apply_work(
            6,
            old_work.key,
            WorkResult::Command(Ok(CommandExecution::Retry("try later".into()))),
        )
        .unwrap();
    let Action::AddLabels { labels, .. } = &queue.state.outbox[&bundled].command.action else {
        panic!("bundled urgent intent was lost");
    };
    assert_eq!(labels, &["urgent".to_owned()]);
}

#[test]
fn label_supersession_is_scoped_to_the_same_pull_request() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 701, 5, "alice", "queue", stale.clone());
    let mut other = pr_obs(6, "head6", "base1", 5);
    other.labels.clear();
    apply_comment(&mut queue, 6, 702, 6, "bob", "queue", other);
    let other_add = queue
        .state
        .outbox
        .iter()
        .find_map(|(id, entry)| {
            (entry.command.pr == 6
                && matches!(&entry.command.action, Action::AddLabel { label } if label == "queue"))
            .then_some(*id)
        })
        .expect("PR 6 add");

    stale.seq = 7;
    apply_comment(&mut queue, 7, 703, 5, "alice", "dequeue", stale);
    assert!(
        queue.state.outbox.contains_key(&other_add),
        "scoped supersession cannot cancel another pull request"
    );
    assert!(queue
        .state
        .outbox
        .values()
        .any(|entry| entry.command.pr == 5
            && matches!(entry.command.action, Action::RemoveLabel { .. })));
}

#[test]
fn legacy_pending_panel_and_comment_action_still_decode() {
    let pending: PanelPending = serde_json::from_value(serde_json::json!({
        "request_id": "comment:9",
        "action": "queue",
        "actor": "alice",
        "permission": "comment",
        "label": "queue",
        "expect_present": true,
        "requested_at_ms": 1,
        "removed_by_app": false,
        "suppress": true,
        "lifecycle_emitted": false
    }))
    .unwrap();
    assert_eq!(pending.command_id, None);
    let command: Command = serde_json::from_value(serde_json::json!({
        "id": 900,
        "pr": 5,
        "generation": 1,
        "action": {"action": "comment", "body": "an old notification"}
    }))
    .unwrap();
    assert!(matches!(command.action, Action::Comment { .. }));
}

#[test]
fn legacy_pending_label_without_command_id_is_not_consumed_on_terminal_failure() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 504, 5, "alice", "dequeue", stale);
    let mut state = serde_json::to_value(queue.state()).unwrap();
    for labels in state["pending_panel"].as_object_mut().unwrap().values_mut() {
        for pending in labels.as_object_mut().unwrap().values_mut() {
            pending.as_object_mut().unwrap().remove("command_id");
        }
    }
    for entry in state["outbox"].as_object_mut().unwrap().values_mut() {
        entry.as_object_mut().unwrap().remove("comment_reply_owner");
    }
    // This owner may belong to a newer identical dequeue whose write already
    // settled. Same label and direction do not prove ownership of the failure.
    state["pending_panel"]["5"]["queue"]["request_id"] = "comment:505".into();
    state["pending_panel"]["5"]["queue"]["actor"] = "bob".into();
    let mut queue = Coordinator::decode(&state.to_string()).unwrap();
    let queue_remove = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, labels)| *kind == "remove" && labels == &["queue".to_owned()])
        .map(|(id, _, _)| id)
        .expect("queue remove");
    let work = queue.advance_outbox(queue_remove, 5).unwrap();
    queue
        .apply_work(
            6,
            work.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Other,
                message: "DELETE returned 403".into(),
            }),
        )
        .unwrap();
    assert!(reply_comments(&queue).is_empty());
    assert_eq!(
        queue.state.pending_panel[&5]["queue"].request_id,
        "comment:505"
    );
}

#[test]
fn legacy_pending_label_without_command_id_cannot_steal_the_opposite_direction() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 503, 5, "alice", "queue", stale);
    let mut state = serde_json::to_value(queue.state()).unwrap();
    for labels in state["pending_panel"].as_object_mut().unwrap().values_mut() {
        for pending in labels.as_object_mut().unwrap().values_mut() {
            pending.as_object_mut().unwrap().remove("command_id");
        }
    }
    for entry in state["outbox"].as_object_mut().unwrap().values_mut() {
        entry.as_object_mut().unwrap().remove("comment_reply_owner");
    }
    let mut queue = Coordinator::decode(&state.to_string()).unwrap();
    let failure_id = PANEL_COMMAND_ID_BASE + 9_999;
    queue.state.outbox.insert(
        failure_id,
        OutboxEntry {
            command: Command {
                id: failure_id,
                pr: 5,
                generation: 0,
                action: Action::RemoveLabel {
                    label: "queue".into(),
                },
            },
            phase: OutboxPhase::Ready,
            attempts: 0,
            next_attempt_at_ms: 0,
            last_attempt_at_ms: None,
            last_error: None,
            issued_seq: None,
            superseded: false,
            comment_reply_owner: None,
            panel_add: None,
        },
    );
    let work = queue.advance_outbox(failure_id, 5).unwrap();
    queue
        .apply_work(
            6,
            work.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Other,
                message: "DELETE returned 403".into(),
            }),
        )
        .unwrap();
    assert!(
        reply_comments(&queue).is_empty(),
        "legacy attribution must not steal an add pending for a remove failure"
    );
    assert!(queue.state.pending_panel[&5]["queue"].expect_present);
}

#[test]
fn terminal_comment_label_failure_replies_with_the_trigger_comment_identity() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 501, 5, "alice", "dequeue", stale);
    // A checkpoint with exact command IDs but no separate outbox owner can
    // still restore the trigger.
    let mut state = serde_json::to_value(queue.state()).unwrap();
    for entry in state["outbox"].as_object_mut().unwrap().values_mut() {
        entry.as_object_mut().unwrap().remove("comment_reply_owner");
    }
    let mut queue = Coordinator::decode(&state.to_string()).unwrap();
    let queue_remove = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, labels)| *kind == "remove" && labels == &["queue".to_owned()])
        .map(|(id, _, _)| id)
        .expect("queue remove");
    let work = queue.advance_outbox(queue_remove, 5).unwrap();
    queue
        .apply_work(
            6,
            work.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Other,
                message: "DELETE returned 403".into(),
            }),
        )
        .unwrap();
    let replies = reply_comments(&queue);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0].0, 501);
    assert!(replies[0].1.starts_with("@alice "), "{replies:?}");
    assert!(replies[0].1.contains("403"), "{replies:?}");
    assert!(!replies[0].1.contains('\n'));
    assert_eq!(
        queue
            .state
            .outbox
            .values()
            .filter(|entry| matches!(entry.command.action, Action::React { .. }))
            .count(),
        1,
        "+1 acknowledged scheduling only; the failure is a later reply"
    );
}

#[test]
fn blocked_label_failure_dispatches_only_its_scoped_feedback_reply() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 651, 5, "alice", "dequeue", stale);
    let queue_remove = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, labels)| *kind == "remove" && labels == &["queue".to_owned()])
        .map(|(id, _, _)| id)
        .expect("queue remove");
    let mut now = 10;
    for _ in 0..MAX_ATTEMPTS {
        let work = queue
            .advance_outbox(queue_remove, now)
            .expect("issue failing delete");
        queue
            .apply_work(
                now,
                work.key,
                WorkResult::Command(Ok(CommandExecution::Retry("DELETE timed out".into()))),
            )
            .unwrap();
        now = queue
            .state
            .outbox
            .get(&queue_remove)
            .map(|entry| entry.next_attempt_at_ms.max(now + 1))
            .unwrap_or(now + 1);
    }
    assert!(queue.is_blocked());
    assert_eq!(reply_comments(&queue).len(), 1);
    assert!(
        queue.next_alarm_at_ms(now).is_some(),
        "the scoped feedback reply must be wakeable while blocked"
    );
    let (work, command) = next_command(&mut queue, now);
    assert!(matches!(
        command.action,
        Action::Comment {
            reply_to: Some(651),
            ..
        }
    ));
    queue
        .apply_work(now, work.key, settle(CommandOutcome::Completed))
        .unwrap();
    assert!(queue.is_blocked(), "feedback must not release the block");
    assert!(reply_comments(&queue).is_empty());
    assert_eq!(queue.next_alarm_at_ms(now + 1), None);
    assert!(queue.on_alarm(now + 2).is_none());
    assert!(label_actions(&queue).iter().any(|(_, kind, labels)| {
        *kind == "remove" && labels.iter().any(|label| label == "urgent")
    }));
}

#[test]
fn persisted_sending_confused_reaction_is_replayed_as_recovery() {
    let mut queue = coordinator();
    queue.state.outbox.insert(
        60,
        OutboxEntry::ready(Command {
            id: 60,
            pr: 5,
            generation: 3,
            action: Action::React {
                comment_id: 78,
                content: "confused".into(),
            },
        }),
    );
    queue.state.outbox.get_mut(&60).unwrap().phase = OutboxPhase::Sending;

    let work = queue
        .advance_outbox(60, 1)
        .expect("an interrupted Sending must replay read-first");
    assert!(work.recovery);
    let command = command_of(&work);
    assert!(matches!(
        command.action,
        Action::React {
            comment_id: 78,
            ref content,
        } if content == "confused"
    ));
    assert_eq!(
        queue.state.outbox[&60].phase,
        OutboxPhase::Recovering,
        "the replay must carry the recovery flag used by the idempotent POST"
    );
}

#[test]
fn hard_block_drains_a_queued_confused_rejection_but_not_plus_one() {
    let mut queue = coordinator();
    queue.state.outbox.insert(
        51,
        OutboxEntry::ready(Command {
            id: 51,
            pr: 5,
            generation: 3,
            action: Action::React {
                comment_id: 78,
                content: "confused".into(),
            },
        }),
    );
    queue.state.outbox.insert(
        52,
        OutboxEntry::ready(Command {
            id: 52,
            pr: 5,
            generation: 3,
            action: Action::React {
                comment_id: 77,
                content: "+1".into(),
            },
        }),
    );
    queue.state.blocked = Some(BlockedState {
        pr: Some(5),
        command_id: Some(50),
        message: "hard stop".into(),
        at_ms: 1,
        gate_revocation: None,
    });

    assert_eq!(
        queue.next_alarm_at_ms(2),
        Some(2),
        "the rejection reaction must be wakeable while blocked"
    );
    let work = queue.on_alarm(2).expect("the queued confused drains");
    let command = command_of(&work);
    assert!(matches!(
        command.action,
        Action::React {
            comment_id: 78,
            ref content,
        } if content == "confused"
    ));
    queue
        .apply_work(2, work.key, settle(CommandOutcome::Completed))
        .unwrap();

    assert!(queue.is_blocked(), "feedback must not release the block");
    assert!(queue.state.outbox.contains_key(&52), "+1 stays queued");
    assert_eq!(
        queue.next_alarm_at_ms(3),
        None,
        "the +1 acknowledgement does not wake a blocked queue"
    );
    assert!(queue.on_alarm(4).is_none());
    assert!(reply_comments(&queue).is_empty());
}

#[test]
fn command_help_reply_mentions_the_triggering_login_and_carries_the_comment_id() {
    let mut queue = coordinator();
    let observation = pr_obs(5, "head5", "base1", 3);
    apply_comment(&mut queue, 4, 601, 5, "alice", "help", observation);
    let replies = reply_comments(&queue);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].0, 601);
    assert!(replies[0].1.starts_with("@alice "), "{replies:?}");
    assert!(replies[0]
        .1
        .contains("Commands: queue, urgent, dequeue, refresh, help."));
    assert!(!replies[0].1.contains('\n'));
}

#[test]
fn terminal_comment_add_failure_replies_with_the_trigger_comment_identity() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 602, 5, "alice", "queue", stale);
    let add = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, _)| *kind == "add")
        .map(|(id, _, _)| id)
        .expect("add label");
    let work = queue.advance_outbox(add, 5).unwrap();
    queue
        .apply_work(
            6,
            work.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Other,
                message: "label POST denied".into(),
            }),
        )
        .unwrap();
    let replies = reply_comments(&queue);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0].0, 602);
    assert!(replies[0].1.starts_with("@alice "), "{replies:?}");
    assert!(replies[0].1.contains("queue"), "{replies:?}");
    assert!(replies[0].1.contains("label POST denied"), "{replies:?}");
}

#[test]
fn terminal_urgent_add_failure_replies_once_for_the_bundled_labels() {
    let mut queue = coordinator();
    let mut stale = pr_obs(5, "head5", "base1", 3);
    stale.labels.clear();
    apply_comment(&mut queue, 4, 603, 5, "alice", "urgent", stale);
    let add = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, _)| *kind == "add")
        .map(|(id, _, _)| id)
        .expect("add labels");
    let work = queue.advance_outbox(add, 5).unwrap();
    queue
        .apply_work(
            6,
            work.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Other,
                message: "bundled label POST denied".into(),
            }),
        )
        .unwrap();
    let replies = reply_comments(&queue);
    assert_eq!(replies.len(), 1, "one comment gets one failure reply");
    assert_eq!(replies[0].0, 603);
    assert!(replies[0].1.starts_with("@alice "), "{replies:?}");
    assert!(replies[0].1.contains("queue"), "{replies:?}");
    assert!(replies[0].1.contains("urgent"), "{replies:?}");
    assert!(replies[0].1.contains("bundled label POST denied"));
}

#[test]
fn dequeue_404_is_confirmation_and_emits_only_one_panel_lifecycle() {
    let mut queue = coordinator();
    queue.state.core.pull_requests.insert(
        2,
        mergespan_core::TrackedPullRequest {
            number: 2,
            state: PrState::Open,
            draft: false,
            base_ref: "main".into(),
            base_repo_full_name: "o/r".into(),
            head_repo_full_name: "o/r".into(),
            head_sha: "head2".into(),
            base_sha: "base1".into(),
            labels: BTreeSet::new(),
            last_seq: 2,
            generation: 1,
            queue: Some(mergespan_core::QueuedPullRequest {
                urgent: false,
                interrupted: false,
                reuse_pr_head_disallowed: false,
            }),
            unlabel_pending: None,
            last_check: None,
        },
    );
    queue.state.core.queue.push(2);
    queue.state.core.manual_pause = Some(mergespan_core::ManualHold {
        reason: "test hold".into(),
        actor: "test".into(),
        at_ms: 1,
    });
    assert!(matches!(
        queue.apply_panel_request(
            101,
            panel(
                PanelAction::Dequeue,
                Some(2),
                Permission::Write,
                false,
                "panel-dequeue-404",
            ),
        ),
        PanelOutcome::Accepted(_)
    ));
    let queue_remove = label_actions(&queue)
        .into_iter()
        .find(|(_, kind, labels)| *kind == "remove" && labels == &["queue".to_owned()])
        .map(|(id, _, _)| id)
        .expect("queue remove");
    let work = queue.advance_outbox(queue_remove, 102).unwrap();
    queue
        .apply_work(103, work.key, settle(CommandOutcome::Completed))
        .unwrap();
    let events = queue.take_events();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == EventKind::Dequeued)
            .count(),
        1,
        "a 404 DELETE already confirms the label is absent"
    );
    assert_eq!(
        events
            .iter()
            .find(|event| event.kind == EventKind::Dequeued)
            .unwrap()
            .source,
        EventSource::Panel
    );
}

#[test]
fn panel_dequeue_always_deletes_both_labels_and_emits_one_lifecycle() {
    let mut queue = coordinator();
    queue.state.core.pull_requests.insert(
        2,
        mergespan_core::TrackedPullRequest {
            number: 2,
            state: PrState::Open,
            draft: false,
            base_ref: "main".into(),
            base_repo_full_name: "o/r".into(),
            head_repo_full_name: "o/r".into(),
            head_sha: "head2".into(),
            base_sha: "base1".into(),
            labels: BTreeSet::new(),
            last_seq: 2,
            generation: 1,
            queue: Some(mergespan_core::QueuedPullRequest {
                urgent: false,
                interrupted: false,
                reuse_pr_head_disallowed: false,
            }),
            unlabel_pending: None,
            last_check: None,
        },
    );
    queue.state.core.queue.push(2);
    queue.state.core.manual_pause = Some(mergespan_core::ManualHold {
        reason: "test hold".into(),
        actor: "test".into(),
        at_ms: 1,
    });
    assert!(matches!(
        queue.apply_panel_request(
            101,
            panel(
                PanelAction::Dequeue,
                Some(2),
                Permission::Write,
                false,
                "panel-dequeue-both",
            ),
        ),
        PanelOutcome::Accepted(_)
    ));
    let actions = label_actions(&queue);
    assert_eq!(actions.len(), 2, "{actions:?}");
    assert!(actions.iter().all(|(_, kind, _)| *kind == "remove"));
    assert_eq!(queue.state.pending_panel[&2].len(), 2);
    assert_eq!(queue.state.pending_panel[&2]["queue"].actor, "alice");
    assert_eq!(queue.state.pending_panel[&2]["urgent"].actor, "alice");
    assert!(!queue.state.pending_panel[&2]["queue"].expect_present);
    assert!(!queue.state.pending_panel[&2]["urgent"].expect_present);

    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    // A later queue generation cannot rewrite the provenance of an intent
    // that was already accepted for the old generation.
    queue
        .state
        .core
        .pull_requests
        .get_mut(&2)
        .unwrap()
        .generation = 99;
    let ids: Vec<CommandId> = label_actions(&queue)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    for id in ids {
        let work = queue.advance_outbox(id, 102).expect("panel removal");
        queue
            .apply_work(
                103,
                work.key,
                WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
            )
            .unwrap();
    }
    let events = queue.take_events();
    let dequeued: Vec<_> = events
        .iter()
        .filter(|event| event.kind == EventKind::Dequeued)
        .collect();
    assert_eq!(dequeued.len(), 1);
    assert_eq!(dequeued[0].source, EventSource::Panel);
    assert_eq!(dequeued[0].actor.as_deref(), Some("alice"));
    assert_eq!(dequeued[0].generation, Some(1));
}

fn replace_auto_unlabel_with_comment(queue: &mut Coordinator) {
    queue.state.core.pull_requests.insert(
        2,
        mergespan_core::TrackedPullRequest {
            number: 2,
            state: PrState::Open,
            draft: false,
            base_ref: "main".into(),
            base_repo_full_name: "o/r".into(),
            head_repo_full_name: "o/r".into(),
            head_sha: "head2".into(),
            base_sha: "base1".into(),
            labels: labels(&["queue", "urgent"]),
            last_seq: 2,
            generation: 4,
            queue: None,
            unlabel_pending: Some(700),
            last_check: None,
        },
    );
    queue.enqueue(Command {
        id: 700,
        pr: 2,
        generation: 4,
        action: Action::RemoveLabel {
            label: "queue".into(),
        },
    });
    let mut observation = pr_obs(2, "head2", "base1", 5);
    observation.labels = labels(&["queue", "urgent"]);
    apply_comment(queue, 6, 901, 2, "alice", "dequeue", observation);
    assert!(!queue.state.outbox.contains_key(&700));
    assert_eq!(
        queue.state.pending_panel[&2]["queue"].generation,
        Some(4),
        "the replacement keeps the queue generation"
    );
    assert!(queue.state.pending_panel[&2]["queue"].lifecycle_emitted);
    queue.take_events();
}

#[test]
fn repeated_replacement_of_auto_unlabel_does_not_emit_a_second_dequeued_lifecycle() {
    let mut queue = coordinator();
    replace_auto_unlabel_with_comment(&mut queue);
    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    let mut observation = pr_obs(2, "head2", "base1", 7);
    observation.labels = labels(&["queue", "urgent"]);
    apply_comment(&mut queue, 8, 902, 2, "bob", "dequeue", observation);
    assert!(queue.take_events().iter().any(|event| {
        event.kind == EventKind::CommandRequested
            && event.request_id.as_deref() == Some("comment:902")
    }));
    let ids: Vec<CommandId> = label_actions(&queue)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    assert_eq!(ids.len(), 2);
    for id in ids {
        let work = queue.advance_outbox(id, 9).expect("label delete");
        queue
            .apply_work(
                10,
                work.key,
                WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
            )
            .unwrap();
    }
    let events = queue.take_events();
    assert!(
        events.iter().all(|event| event.kind != EventKind::Dequeued),
        "the auto exit already published the canonical dequeued row"
    );
    assert!(!queue.state.core.pull_requests[&2].has_label("queue"));
    assert!(queue
        .state
        .core
        .pull_requests
        .get(&2)
        .is_some_and(|record| record.unlabel_pending.is_none()));
}

#[test]
fn auto_exit_observation_cannot_steal_the_comment_delete_failure_reply() {
    for verified_echo in [false, true] {
        let mut queue = coordinator();
        replace_auto_unlabel_with_comment(&mut queue);
        let remove = queue.state.core.pull_requests[&2].unlabel_pending.unwrap();
        let work = queue.advance_outbox(remove, 7).unwrap();
        queue
            .apply_work(
                8,
                work.key,
                WorkResult::Command(Ok(CommandExecution::Retry("response lost".into()))),
            )
            .unwrap();
        let at = if verified_echo {
            10
        } else {
            PANEL_ECHO_TTL_MS + 10
        };
        let mut observation = pr_obs(2, "head2", "base1", queue.state.next_seq + 1);
        let fetch = if verified_echo {
            observation.labels.clear();
            label_hint(&mut queue, &observation, "queue", false, "mergespan[bot]");
            PullRequestFetch::FoundFromApp(observation, "mergespan[bot]".into())
        } else {
            queue.on_webhook_hint(at, WebhookHint::PullRequest { number: 2 });
            PullRequestFetch::Found(observation)
        };
        queue
            .apply_work(at, WorkKey::Hint(2), WorkResult::PullRequest(fetch))
            .unwrap();
        assert!(queue
            .take_events()
            .iter()
            .all(|e| e.kind != EventKind::Dequeued));
        assert!(
            queue
                .state
                .pending_panel
                .get(&2)
                .is_none_or(|pending| !pending.contains_key("queue")),
            "queue echo audit has finished"
        );

        let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
        let retry_at = queue.state.outbox[&remove].next_attempt_at_ms.max(at + 1);
        let work = queue.advance_outbox(remove, retry_at).unwrap();
        queue
            .apply_work(
                retry_at + 1,
                work.key,
                settle(CommandOutcome::Failed {
                    kind: mergespan_core::FailureKind::Other,
                    message: "DELETE returned 403".into(),
                }),
            )
            .unwrap();
        let replies = reply_comments(&queue);
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(replies[0].0, 901);
        assert!(replies[0].1.starts_with("@alice "));
        assert!(replies[0].1.contains("403"));
    }
}

#[test]
fn freeze_bars_gate_and_handoff_until_unfrozen() {
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 300);
    record_merge_intent(&mut queue, &merge);
    let context = queue.session().clone();
    let freeze = |queue: &mut Coordinator, at: u64, request: &str| {
        queue.apply_panel_request(
            at,
            panel(
                PanelAction::Freeze {
                    reason: "hold".into(),
                },
                None,
                Permission::Write,
                false,
                request,
            ),
        )
    };
    let unfreeze = |queue: &mut Coordinator, at: u64, request: &str| {
        queue.apply_panel_request(
            at,
            panel(
                PanelAction::Unfreeze,
                None,
                Permission::Write,
                false,
                request,
            ),
        )
    };
    assert!(matches!(
        freeze(&mut queue, 301, "f-1"),
        PanelOutcome::Accepted(_)
    ));
    assert!(!queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Gate,
        &BTreeSet::new(),
        &context,
    ));
    assert!(matches!(
        unfreeze(&mut queue, 302, "f-2"),
        PanelOutcome::Accepted(_)
    ));
    assert!(queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Gate,
        &BTreeSet::new(),
        &context,
    ));
    assert!(matches!(
        freeze(&mut queue, 303, "f-3"),
        PanelOutcome::Accepted(_)
    ));
    assert!(!queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Handoff,
        &BTreeSet::new(),
        &context,
    ));
    assert!(matches!(
        unfreeze(&mut queue, 304, "f-4"),
        PanelOutcome::Accepted(_)
    ));
    assert!(queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Handoff,
        &BTreeSet::new(),
        &context,
    ));
}

#[test]
fn app_identity_cache_is_bounded_to_five_minutes() {
    let mut coordinator = coordinator();
    assert!(coordinator.cached_app_identity(0).is_none());
    coordinator.remember_app_identity(
        1_000,
        AppIdentity {
            id: 12345,
            slug: "mergespan".into(),
            login: "mergespan[bot]".into(),
        },
    );
    assert_eq!(
        coordinator
            .cached_app_identity(1_000 + APP_IDENTITY_CACHE_MS - 1)
            .unwrap()
            .slug,
        "mergespan"
    );
    assert!(coordinator
        .cached_app_identity(1_000 + APP_IDENTITY_CACHE_MS)
        .is_none());
}

#[test]
fn folding_does_not_evict_acknowledged_comment_commands() {
    let mut coordinator = coordinator();
    for id in 1..=(MAX_PENDING_COMMENTS as u64 + 2) {
        coordinator.on_webhook_hint(
            id,
            WebhookHint::Comment(CommentCommand {
                comment_id: id,
                number: 5,
                login: "alice".into(),
                user_id: 9001,
                mention: "mergespan".into(),
                command: "help".into(),
            }),
        );
    }
    assert_eq!(
        coordinator.state.pending_comments.len(),
        MAX_PENDING_COMMENTS + 2,
        "the fold stage keeps every acknowledged item; admission is capped earlier"
    );
    assert!(coordinator.state.pending_comments.contains_key(&1));
}

#[test]
fn manual_hold_still_recovers_an_unsent_green_gate_but_vetoes_new_checkpoints() {
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 400);
    record_merge_intent(&mut queue, &merge);
    queue
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = true;
    let context = queue.session().clone();
    assert!(matches!(
        queue.apply_panel_request(
            401,
            panel(
                PanelAction::Freeze {
                    reason: "hold after gate".into(),
                },
                None,
                Permission::Write,
                false,
                "freeze-green",
            ),
        ),
        PanelOutcome::Accepted(_)
    ));
    let entry = queue.state.outbox.get(&merge.id).unwrap();
    assert!(!queue.merge_hold_barred(merge.id, entry));
    // Restart with the hold and possibly-green gate persisted.
    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    assert!(queue.next_alarm_at_ms(402).is_some());
    let recovery = queue.on_alarm(402).expect("gate recovery must run");
    assert!(matches!(recovery.key, WorkKey::Command(id) if id == merge.id));
    assert!(!recovery.recovery, "gate recovery is not the issued squash");
    assert!(!queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Gate,
        &BTreeSet::new(),
        &context,
    ));
    assert!(!queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Handoff,
        &BTreeSet::new(),
        &context,
    ));

    let old_deadline = queue.squash_validation_deadline(&merge).unwrap();
    queue
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = false;
    queue
        .apply_work(
            403,
            recovery.key,
            WorkResult::Command(Ok(CommandExecution::SquashPreflightVetoed)),
        )
        .unwrap();
    let _ = queue.on_alarm(old_deadline + 1);
    assert!(
        matches!(queue.state.core.active.as_ref().map(|active| &active.phase),
        Some(mergespan_core::CandidatePhase::PreparingMerge { command_id }) if *command_id == merge.id)
    );
    assert!(queue.state.core.pull_requests[&merge.pr].has_label("queue"));

    let release = old_deadline + 2;
    assert!(matches!(
        queue.apply_panel_request(
            release,
            panel(
                PanelAction::Unfreeze,
                None,
                Permission::Write,
                false,
                "release-green"
            )
        ),
        PanelOutcome::Accepted(_)
    ));
    let deadline = release + queue.state.config.timeout_ms();
    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    let durable = &queue.state.outbox[&merge.id].command;
    assert!(
        matches!(durable.action, Action::MergePullRequest { validation_deadline_at_ms: Some(at), .. } if at == deadline)
    );
    let (work, renewed) = next_command(&mut queue, release);
    assert!(!work.recovery);
    assert_eq!(renewed.id, merge.id);
    assert!(
        matches!(renewed.action, Action::MergePullRequest { validation_deadline_at_ms: Some(deadline), .. }
        if deadline == release + queue.state.config.timeout_ms())
    );
}

#[test]
fn final_hold_release_during_revocation_keeps_the_old_work_fence_until_it_settles() {
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 400);
    record_merge_intent(&mut queue, &merge);
    assert!(queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Gate,
        &BTreeSet::new(),
        &queue.session().clone()
    ));
    let control = |queue: &mut Coordinator, time, action, id| {
        assert!(matches!(
            queue.apply_panel_request(time, panel(action, None, Permission::Write, false, id)),
            PanelOutcome::Accepted(_)
        ));
    };
    control(
        &mut queue,
        401,
        PanelAction::Pause {
            reason: "pause".into(),
        },
        "pause",
    );
    control(
        &mut queue,
        402,
        PanelAction::Freeze {
            reason: "freeze".into(),
        },
        "freeze",
    );
    let old = queue.squash_validation_deadline(&merge).unwrap();
    let (recovery, _) = next_command(&mut queue, old + 1);
    control(&mut queue, old + 2, PanelAction::Unpause, "unpause");
    assert!(queue.state.core.merge_hold());
    assert_eq!(queue.squash_validation_deadline(&merge), Some(old));
    control(&mut queue, old + 3, PanelAction::Unfreeze, "last-release");
    assert!(queue.matches_squash_work(&recovery));
    assert_eq!(queue.state.outbox[&merge.id].command, merge);
    queue
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = false;
    queue
        .apply_work(
            old + 4,
            recovery.key,
            WorkResult::Command(Ok(CommandExecution::SquashPreflightVetoed)),
        )
        .unwrap();
    let (fresh, renewed) = next_command(&mut queue, old + 4);
    assert_eq!(renewed.id, merge.id);
    assert_eq!(
        queue.squash_validation_deadline(&renewed),
        Some(old + 3 + queue.state.config.timeout_ms())
    );
    assert!(!queue.matches_squash_work(&recovery));
    assert!(queue.matches_squash_work(&fresh));
}

#[test]
fn manual_hold_release_does_not_renew_an_issued_squash() {
    let mut queue = coordinator();
    let (_, merge) = create_and_reach_merge(&mut queue, 400);
    record_merge_intent(&mut queue, &merge);
    assert!(queue.mark_squash_sent(merge.id));
    let old = queue.squash_validation_deadline(&merge).unwrap();
    for (at, action, id) in [
        (
            401,
            PanelAction::Freeze {
                reason: "freeze".into(),
            },
            "freeze",
        ),
        (old + 1, PanelAction::Unfreeze, "unfreeze"),
    ] {
        assert!(matches!(
            queue.apply_panel_request(at, panel(action, None, Permission::Write, false, id)),
            PanelOutcome::Accepted(_)
        ));
    }
    let (replay, unchanged) = next_command(&mut queue, old + 2);
    assert!(replay.recovery);
    assert_eq!(unchanged, merge);
}

#[test]
fn unverified_app_identity_failure_ends_with_only_internal_audit() {
    let mut queue = coordinator();
    queue.state.pending_comments.insert(
        81,
        PendingComment {
            command: CommentCommand {
                comment_id: 81,
                number: 5,
                login: "alice".into(),
                user_id: 9001,
                mention: "other-app".into(),
                command: "help".into(),
            },
            received_at_ms: 1,
            attempts: MAX_ATTEMPTS,
            next_attempt_at_ms: 1,
            in_flight: true,
            last_error: Some("read failed".into()),
            superseded_labels: Default::default(),
        },
    );
    queue
        .apply_work(
            4,
            WorkKey::Comment(81),
            WorkResult::Comment(Err("GitHub App identity unavailable".into())),
        )
        .unwrap();
    assert!(queue.state.pending_comments.is_empty());
    let events = queue.take_events();
    let failed = events
        .iter()
        .find(|event| event.kind == EventKind::CommandRequested)
        .expect("terminal failure event");
    assert_eq!(failed.source, EventSource::Comment);
    assert_eq!(failed.actor.as_deref(), Some("alice"));
    assert_eq!(failed.request_id.as_deref(), Some("comment:81"));
    assert!(matches!(
        failed.detail,
        EventDetail::CommandRequested { ref result, ref reason, .. }
            if result == "failed" && reason.as_deref().is_some_and(|reason| !reason.contains('\n'))
    ));
    let comments: Vec<_> = queue
        .state
        .outbox
        .values()
        .filter_map(|entry| match &entry.command.action {
            Action::Comment { body, .. } => Some(body.clone()),
            _ => None,
        })
        .collect();
    assert!(comments.is_empty());
    assert!(!queue
        .state
        .outbox
        .values()
        .any(|entry| matches!(entry.command.action, Action::React { .. })));
}

#[test]
fn verified_echo_publishes_a_parked_non_suppressed_lifecycle_once() {
    let mut queue = coordinator();
    let head = "head9".to_owned();
    let parked = QueueEvent::label(
        EventKind::Enqueued,
        9,
        Some(1),
        None,
        mergespan_core::EventShas {
            b: Some(head.clone()),
            ..mergespan_core::EventShas::default()
        },
        EventDetail::Enqueued {
            label: "queue".into(),
            urgent: false,
            position: 1,
        },
    );
    queue.state.pending_panel.insert(
        9,
        BTreeMap::from([(
            "queue".to_owned(),
            PanelPending {
                request_id: "comment:9".into(),
                action: "queue".into(),
                actor: "alice".into(),
                permission: "comment".into(),
                command_id: None,
                generation: None,
                label: "queue".into(),
                expect_present: true,
                requested_at_ms: 1,
                removed_by_app: false,
                awaiting_actor: Some(parked),
                suppress: false,
                lifecycle_emitted: false,
            },
        )]),
    );
    let mut echo = pr_obs(9, &head, "base1", 1);
    echo.labels = labels(&["queue"]);
    label_hint(&mut queue, &echo, "queue", true, "mergespan[bot]");
    queue
        .apply_work(
            2,
            WorkKey::Hint(9),
            WorkResult::PullRequest(PullRequestFetch::FoundFromApp(
                echo,
                "mergespan[bot]".into(),
            )),
        )
        .unwrap();
    let events = queue.take_events();
    let enqueued: Vec<_> = events
        .iter()
        .filter(|event| event.kind == EventKind::Enqueued)
        .collect();
    assert_eq!(enqueued.len(), 1);
    assert_eq!(enqueued[0].actor.as_deref(), Some("alice"));
    assert_eq!(enqueued[0].request_id.as_deref(), Some("comment:9"));
    assert!(!queue.state.pending_panel.contains_key(&9));
}

#[test]
fn dequeue_write_confirmation_emits_one_canonical_lifecycle_for_panel_and_comment() {
    for comment in [false, true] {
        let mut queue = coordinator();
        queue.state.core.pull_requests.insert(
            2,
            mergespan_core::TrackedPullRequest {
                number: 2,
                state: PrState::Open,
                draft: false,
                base_ref: "main".into(),
                base_repo_full_name: "o/r".into(),
                head_repo_full_name: "o/r".into(),
                head_sha: "head2".into(),
                base_sha: "base1".into(),
                labels: labels(&["queue"]),
                last_seq: 2,
                generation: 1,
                queue: Some(mergespan_core::QueuedPullRequest {
                    urgent: false,
                    interrupted: false,
                    reuse_pr_head_disallowed: false,
                }),
                unlabel_pending: None,
                last_check: None,
            },
        );
        queue.state.core.queue.push(2);
        queue.state.core.manual_pause = Some(mergespan_core::ManualHold {
            reason: "test hold".into(),
            actor: "test".into(),
            at_ms: 1,
        });

        if comment {
            queue.state.pending_comments.insert(
                90,
                PendingComment {
                    command: CommentCommand {
                        comment_id: 90,
                        number: 2,
                        login: "alice".into(),
                        user_id: 9001,
                        mention: "mergespan".into(),
                        command: "dequeue".into(),
                    },
                    received_at_ms: 1,
                    attempts: 0,
                    next_attempt_at_ms: 1,
                    in_flight: false,
                    last_error: None,
                    superseded_labels: Default::default(),
                },
            );
            let mut observation = pr_obs(2, "head2", "base1", 3);
            observation.labels = labels(&["queue"]);
            queue
                .apply_work(
                    101,
                    WorkKey::Comment(90),
                    WorkResult::Comment(Ok(CommentWork::Read {
                        app: AppIdentity {
                            id: 12345,
                            slug: "mergespan".into(),
                            login: "mergespan[bot]".into(),
                        },
                        pull: Box::new(PullRequestFetch::Found(observation)),
                    })),
                )
                .unwrap();
        } else {
            queue.apply_panel_request(
                101,
                panel(
                    PanelAction::Dequeue,
                    Some(2),
                    Permission::Write,
                    false,
                    "req-panel-dequeue",
                ),
            );
        }

        let remove_id = queue
            .state
            .outbox
            .iter()
            .find_map(|(id, entry)| {
                matches!(entry.command.action, Action::RemoveLabel { ref label } if label == "queue")
                    .then_some(*id)
            })
            .expect("queue remove command");
        let work = queue
            .advance_outbox(remove_id, 102)
            .expect("issue queue remove");
        queue
            .apply_work(
                102,
                work.key,
                WorkResult::Command(Ok(CommandExecution::LabelRemoved)),
            )
            .unwrap();
        let events = queue.take_events();
        let dequeued: Vec<_> = events
            .iter()
            .filter(|event| event.kind == EventKind::Dequeued)
            .collect();
        assert_eq!(dequeued.len(), 1);
        assert_eq!(
            dequeued[0].source,
            if comment {
                EventSource::Comment
            } else {
                EventSource::Panel
            }
        );
        assert_eq!(dequeued[0].actor.as_deref(), Some("alice"));
        assert!(matches!(
            dequeued[0].detail,
            EventDetail::Dequeued {
                reason: DequeueReason::Panel,
                ..
            }
        ));

        // A later verified echo must not add a second canonical exit.
        let mut echo = pr_obs(2, "head2", "base1", 4);
        echo.labels = labels(&[]);
        label_hint(&mut queue, &echo, "queue", false, "mergespan[bot]");
        queue
            .apply_work(
                103,
                WorkKey::Hint(2),
                WorkResult::PullRequest(PullRequestFetch::FoundFromApp(
                    echo,
                    "mergespan[bot]".into(),
                )),
            )
            .unwrap();
        assert!(queue
            .take_events()
            .iter()
            .all(|event| event.kind != EventKind::Dequeued));
    }
}

#[test]
fn lost_comment_delete_response_reconciles_then_attributes_the_parked_exit_once() {
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 100);
    observe_pr(&mut queue, 100, 2, "head2", 2);
    queue.on_webhook_hint(
        101,
        WebhookHint::Comment(CommentCommand {
            comment_id: 90,
            number: 2,
            login: "alice".into(),
            user_id: 9001,
            mention: "mergespan".into(),
            command: "dequeue".into(),
        }),
    );
    let comment = queue.next_comment_work(101).unwrap();
    queue
        .apply_work(
            101,
            comment.key,
            WorkResult::Comment(Ok(CommentWork::Read {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                pull: Box::new(PullRequestFetch::Found(pr_obs(
                    2,
                    "head2",
                    "base1",
                    comment.seq,
                ))),
            })),
        )
        .unwrap();
    assert!(queue
        .take_events()
        .iter()
        .all(|e| e.kind != EventKind::Dequeued));
    let remove = queue.state.core.pull_requests[&2].unlabel_pending.unwrap();
    let work = queue.advance_outbox(remove, 102).unwrap();
    queue
        .apply_work(
            102,
            work.key,
            WorkResult::Command(Ok(CommandExecution::Retry("response lost".into()))),
        )
        .unwrap();

    queue.state.reconcile = Some(ReconcilePlan::Fetching {
        generation: 1,
        pending: vec![2],
        cursor: 0,
        failed: false,
        started_at_ms: 103,
    });
    let read = queue.next_reconcile_work(103).unwrap();
    let mut echo = pr_obs(2, "head2", "base1", read.seq);
    echo.labels.clear();
    queue
        .apply_work(
            103,
            read.key,
            WorkResult::PullRequest(PullRequestFetch::Found(echo.clone())),
        )
        .unwrap();
    assert!(queue
        .take_events()
        .iter()
        .all(|e| e.kind != EventKind::Dequeued));
    assert!(queue.state.pending_panel[&2]["queue"]
        .awaiting_actor
        .is_some());
    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();

    for expected in [1, 0] {
        echo.seq = queue.state.next_seq + 1;
        label_hint(&mut queue, &echo, "queue", false, "mergespan[bot]");
        queue
            .apply_work(
                104,
                WorkKey::Hint(2),
                WorkResult::PullRequest(PullRequestFetch::FoundFromApp(
                    echo.clone(),
                    "mergespan[bot]".into(),
                )),
            )
            .unwrap();
        let events = queue.take_events();
        let exits: Vec<_> = events
            .iter()
            .filter(|e| e.kind == EventKind::Dequeued)
            .collect();
        assert_eq!(exits.len(), expected);
        if let Some(exit) = exits.first() {
            assert_eq!(exit.source, EventSource::Comment);
            assert_eq!(exit.actor.as_deref(), Some("alice"));
            assert_eq!(exit.request_id.as_deref(), Some("comment:90"));
            assert_eq!(exit.shas.b.as_deref(), Some("head2"));
        }
    }
}

fn observe_authoritative(
    coordinator: &mut Coordinator,
    now: u64,
    observation: PullRequestObservation,
) {
    coordinator.on_webhook_hint(
        now,
        WebhookHint::PullRequest {
            number: observation.number,
        },
    );
    let work = next_work(coordinator, now);
    assert!(matches!(
        work.op,
        WorkOp::ObservePullRequest { number } if number == observation.number
    ));
    coordinator
        .apply_work(
            now,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(observation)),
        )
        .unwrap();
}

#[test]
fn dashboard_add_rejects_known_ineligible_observations_without_label_writes() {
    type Mutation = fn(&mut PullRequestObservation);
    let cases: [(&str, Mutation, PanelRejection); 4] = [
        (
            "draft",
            |observation| observation.draft = true,
            PanelRejection::DraftPullRequest,
        ),
        (
            "closed",
            |observation| observation.state = PrState::Closed,
            PanelRejection::PullRequestClosed,
        ),
        (
            "off-base",
            |observation| observation.base_ref = "release".into(),
            PanelRejection::BaseMismatch,
        ),
        (
            "fork",
            |observation| observation.head_repo_full_name = "fork/demo".into(),
            PanelRejection::ForkNotSupported,
        ),
    ];
    for (name, mutate, expected) in cases {
        let mut queue = coordinator();
        let mut observation = pr_obs(7, "head7", "base7", 1);
        mutate(&mut observation);
        observe_authoritative(&mut queue, 100, observation);
        let _ = queue.take_events();

        let outcome = queue.apply_panel_request(
            101,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "add-known-ineligible",
            ),
        );
        assert_eq!(
            outcome,
            PanelOutcome::Rejected(expected),
            "{name} must reject before scheduling any label write"
        );
        assert!(
            queue.state.outbox.values().all(|entry| !matches!(
                entry.command.action,
                Action::AddLabel { .. } | Action::AddLabels { .. }
            )),
            "{name} wrote a label command"
        );
        assert!(!queue.state.pending_panel.contains_key(&7));
        assert!(queue.take_events().is_empty());
    }
}

#[test]
fn dashboard_add_rejects_a_fork_even_without_same_repo_only() {
    for source in [
        "required_checks=['ci']",
        "required_checks=['ci']\nsame_repo_only=false",
    ] {
        let config = Config::from_toml(source).unwrap();
        assert!(!config.same_repo_only);
        let mut queue = Coordinator::new("o/r", config, Some("cfg1".into()));
        queue.state.next_reconcile_at_ms = 9_000_000;
        let mut observation = pr_obs(7, "head7", "base7", 1);
        observation.head_repo_full_name = "fork/demo".into();
        observe_authoritative(&mut queue, 100, observation);
        let _ = queue.take_events();

        assert_eq!(
            queue.apply_panel_request(
                101,
                panel(
                    PanelAction::Enqueue { urgent: false },
                    Some(7),
                    Permission::Write,
                    false,
                    "fork-add",
                )
            ),
            PanelOutcome::Rejected(PanelRejection::ForkNotSupported)
        );
        assert!(queue.state.outbox.values().all(|entry| !matches!(
            entry.command.action,
            Action::AddLabel { .. } | Action::AddLabels { .. }
        )));
        assert!(!queue.state.pending_panel.contains_key(&7));
    }
}

#[test]
fn legacy_checkpoint_without_the_observation_cache_still_reads_tracked_flags() {
    let mut queue = coordinator();
    observe_pr(&mut queue, 100, 7, "head7", 1);
    let mut legacy = serde_json::to_value(queue.state()).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("observed_pull_requests");
    let mut queue = Coordinator::decode(&legacy.to_string()).unwrap();
    assert!(queue.state.observed_pull_requests.is_empty());
    queue.state.core.pull_requests.get_mut(&7).unwrap().draft = true;

    assert_eq!(
        queue.apply_panel_request(
            101,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "legacy-add",
            )
        ),
        PanelOutcome::Rejected(PanelRejection::DraftPullRequest)
    );
    assert!(queue.state.outbox.values().all(|entry| !matches!(
        entry.command.action,
        Action::AddLabel { .. } | Action::AddLabels { .. }
    )));
}

#[test]
fn dashboard_add_observation_expiry_is_time_based_and_reopening_refreshes_it() {
    let mut queue = coordinator();
    let mut closed = pr_obs(7, "head7", "base7", 1);
    closed.state = PrState::Closed;
    observe_authoritative(&mut queue, 100, closed);
    assert_eq!(
        queue.apply_panel_request(
            100 + OBSERVED_PULL_REQUEST_TTL_MS,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "fresh-closed",
            ),
        ),
        PanelOutcome::Rejected(PanelRejection::PullRequestClosed)
    );
    let _ = queue.take_events();
    assert!(matches!(
        queue.apply_panel_request(
            101 + OBSERVED_PULL_REQUEST_TTL_MS,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "expired-closed",
            ),
        ),
        PanelOutcome::Accepted(_)
    ));
    assert!(queue.state.outbox.values().any(|entry| {
        entry.panel_add.is_some() && matches!(entry.command.action, Action::AddLabels { .. })
    }));

    let mut queue = coordinator();
    let mut closed = pr_obs(7, "head7", "base7", 1);
    closed.state = PrState::Closed;
    observe_authoritative(&mut queue, 100, closed);
    let _ = queue.take_events();
    observe_authoritative(&mut queue, 200, pr_obs(7, "head7", "base7", 3));
    assert!(matches!(
        queue.apply_panel_request(
            201,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "reopened",
            ),
        ),
        PanelOutcome::Accepted(_)
    ));
}

#[test]
fn old_observation_without_new_freshness_metadata_is_unknown() {
    let mut queue = coordinator();
    let mut closed = pr_obs(7, "head7", "base7", 1);
    closed.state = PrState::Closed;
    observe_authoritative(&mut queue, 100, closed);
    let mut state = serde_json::to_value(queue.state()).unwrap();
    state["observed_pull_requests"]["7"]
        .as_object_mut()
        .unwrap()
        .remove("observed_at_ms");
    let mut queue = Coordinator::decode(&state.to_string()).unwrap();
    let _ = queue.take_events();

    assert!(matches!(
        queue.apply_panel_request(
            101,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "old-observation",
            ),
        ),
        PanelOutcome::Accepted(_)
    ));
    queue.sync_view_state(101);
    assert!(!queue.state.observed_pull_requests.contains_key(&7));
}

#[test]
fn dashboard_add_ignores_pruned_and_gone_evidence_but_rejects_genuine_closed() {
    let mut queue = coordinator();
    let mut closed = pr_obs(7, "head7", "base7", 1);
    closed.state = PrState::Closed;
    observe_authoritative(&mut queue, 100, closed);
    assert_eq!(
        queue.apply_panel_request(
            101,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "genuine-closed",
            ),
        ),
        PanelOutcome::Rejected(PanelRejection::PullRequestClosed)
    );

    // A pruned/evicted cache entry is unknown, not closed.
    queue.state.observed_pull_requests.clear();
    let _ = queue.take_events();
    assert!(matches!(
        queue.apply_panel_request(
            102,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "pruned",
            ),
        ),
        PanelOutcome::Accepted(_)
    ));

    // A 404 Gone synthetic state is not authoritative closed evidence.
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 100);
    queue.state.outbox.clear();
    queue.on_webhook_hint(101, WebhookHint::PullRequest { number: 1 });
    let work = next_work(&mut queue, 101);
    queue
        .apply_work(
            101,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Gone),
        )
        .unwrap();
    assert!(!queue.state.observed_pull_requests.contains_key(&1));
    let _ = queue.take_events();
    assert!(matches!(
        queue.apply_panel_request(
            102,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(1),
                Permission::Write,
                false,
                "gone",
            ),
        ),
        PanelOutcome::Accepted(_)
    ));
}

#[test]
fn dashboard_add_accepts_an_unobserved_pull_request_for_async_validation() {
    let mut queue = coordinator();
    assert!(matches!(
        queue.apply_panel_request(
            100,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "add-unknown",
            )
        ),
        PanelOutcome::Accepted(_)
    ));
    assert_eq!(label_actions(&queue).len(), 1);
}

#[test]
fn gone_evicts_admission_evidence_after_core_prunes_the_pull_request() {
    let mut queue = coordinator();
    let mut closed = pr_obs(7, "head7", "base7", 1);
    closed.state = PrState::Closed;
    observe_authoritative(&mut queue, 100, closed);
    queue.state.core.pull_requests.remove(&7);
    assert!(queue.state.observed_pull_requests.contains_key(&7));

    queue.on_webhook_hint(101, WebhookHint::PullRequest { number: 7 });
    let work = next_work(&mut queue, 101);
    queue
        .apply_work(
            101,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Gone),
        )
        .unwrap();
    assert!(!queue.state.observed_pull_requests.contains_key(&7));
    assert!(!queue.state.core.pull_requests.contains_key(&7));
    assert!(matches!(
        queue.apply_panel_request(
            102,
            panel(
                PanelAction::Enqueue { urgent: false },
                Some(7),
                Permission::Write,
                false,
                "pruned-gone"
            ),
        ),
        PanelOutcome::Accepted(_)
    ));
}

#[test]
fn dashboard_add_terminal_async_failure_records_one_bounded_panel_event() {
    let mut queue = coordinator();
    assert!(matches!(
        queue.apply_panel_request(
            100,
            panel(
                PanelAction::Enqueue { urgent: true },
                Some(7),
                Permission::Write,
                false,
                "add-fails-async",
            )
        ),
        PanelOutcome::Accepted(_)
    ));
    let requested = queue.take_events();
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0].kind, EventKind::CommandRequested);

    let (work, command) = next_command(&mut queue, 101);
    assert!(matches!(
        command.action,
        Action::AddLabels {
            ref labels,
            panel_add: true,
        } if labels == &["queue".to_owned(), "urgent".to_owned()]
    ));
    let raw_reason = format!("pull request is a draft\n{}", "x".repeat(400));
    queue
        .apply_work(
            101,
            work.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Other,
                message: raw_reason,
            }),
        )
        .unwrap();

    let events = queue.take_events();
    let failures: Vec<_> = events
        .iter()
        .filter(|event| {
            event.kind == EventKind::CommandRequested
                && matches!(
                    &event.detail,
                    EventDetail::CommandRequested { result, .. } if result == "failed"
                )
        })
        .collect();
    assert_eq!(failures.len(), 1, "{events:?}");
    let failure = failures[0];
    assert_eq!(failure.source, EventSource::Panel);
    assert_eq!(failure.actor.as_deref(), Some("alice"));
    assert_eq!(failure.request_id.as_deref(), Some("add-fails-async"));
    let EventDetail::CommandRequested {
        command,
        result,
        reason,
    } = &failure.detail
    else {
        unreachable!()
    };
    assert_eq!(command, "add_urgent");
    assert_eq!(result, "failed");
    let reason = reason.as_deref().expect("failure carries a reason");
    assert!(reason.starts_with("pull request is a draft"));
    assert!(reason.chars().count() <= 200, "{reason:?}");
    assert!(!reason.contains('\n'));
    assert!(
        events
            .iter()
            .all(|event| !matches!(event.kind, EventKind::Enqueued | EventKind::Dequeued)),
        "a failed Add must not emit a label lifecycle row: {events:?}"
    );
    assert!(!queue.state.pending_panel.contains_key(&7));

    // The accepted request stays idempotent, but a replay schedules nothing.
    let replay = queue.apply_panel_request(
        102,
        panel(
            PanelAction::Enqueue { urgent: true },
            Some(7),
            Permission::Write,
            false,
            "add-fails-async",
        ),
    );
    assert!(matches!(
        replay,
        PanelOutcome::Accepted(ref accepted) if accepted.duplicate
    ));
    assert!(queue.take_events().is_empty());
    assert_eq!(add_label_commands(&queue), 0);
}

#[test]
fn legacy_comment_bundle_keeps_comment_ownership_after_its_echo_expires() {
    let mut queue = coordinator();
    let mut observation = pr_obs(7, "head7", "base7", 1);
    observation.labels.clear();
    apply_comment(&mut queue, 100, 500, 7, "bob", "urgent", observation);
    let now = 100 + PANEL_ECHO_TTL_MS + 1;
    queue.sync_view_state(now);
    assert!(queue.state.pending_panel.is_empty());

    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    let (work, command) = next_command(&mut queue, now);
    assert!(matches!(command.action, Action::AddLabels { .. }));
    assert!(queue.state.outbox[&command.id].panel_add.is_none());
    queue
        .apply_work(
            now,
            work.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Other,
                message: "GitHub rejected label write".into(),
            }),
        )
        .unwrap();
    assert_eq!(reply_comments(&queue).len(), 1);
    assert!(queue
        .take_events()
        .iter()
        .all(|event| event.source != EventSource::Panel));
}

#[test]
fn panel_add_failure_audit_survives_echo_expiry_and_restart() {
    let mut queue = coordinator();
    assert!(matches!(
        queue.apply_panel_request(
            100,
            panel(
                PanelAction::Enqueue { urgent: true },
                Some(7),
                Permission::Write,
                false,
                "late-failure",
            )
        ),
        PanelOutcome::Accepted(_)
    ));
    let (work, command) = next_command(&mut queue, 101);
    assert!(matches!(
        command.action,
        Action::AddLabels {
            ref labels,
            panel_add: true,
        } if labels == &["queue".to_owned(), "urgent".to_owned()]
    ));
    assert!(queue.state.outbox[&command.id].panel_add.is_some());

    let expiry = 100 + PANEL_ECHO_TTL_MS + 1;
    queue.sync_view_state(expiry);
    assert!(queue.state.pending_panel.is_empty());
    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    assert!(queue.state.outbox[&command.id].panel_add.is_some());

    queue
        .apply_work(
            expiry,
            work.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Stale,
                message: "pull request is a fork".into(),
            }),
        )
        .unwrap();
    let events = queue.take_events();
    let failures: Vec<_> = events
        .iter()
        .filter(|event| {
            event.kind == EventKind::CommandRequested
                && matches!(
                    &event.detail,
                    EventDetail::CommandRequested { result, .. } if result == "failed"
                )
        })
        .collect();
    assert_eq!(failures.len(), 1, "{events:?}");
    let failure = failures[0];
    assert_eq!(failure.source, EventSource::Panel);
    assert_eq!(failure.actor.as_deref(), Some("alice"));
    assert_eq!(failure.request_id.as_deref(), Some("late-failure"));
    assert!(matches!(
        &failure.detail,
        EventDetail::CommandRequested {
            command,
            result,
            reason: Some(reason),
        } if command == "add_urgent"
            && result == "failed"
            && reason == "pull request is a fork"
    ));
    assert!(events
        .iter()
        .all(|event| !matches!(event.kind, EventKind::Enqueued | EventKind::Dequeued)));
    assert!(!queue.state.pending_panel.contains_key(&7));
    assert!(queue.state.outbox.is_empty());

    // A repeated platform settlement after the entry is gone cannot duplicate
    // the audit row.
    assert!(queue
        .apply_work(
            expiry + 1,
            work.key,
            settle(CommandOutcome::Failed {
                kind: mergespan_core::FailureKind::Stale,
                message: "pull request is a fork".into(),
            }),
        )
        .is_err());
    assert!(queue.take_events().is_empty());
}

#[test]
fn dashboard_add_urgent_schedules_one_durable_label_write() {
    let mut queue = coordinator();
    assert!(matches!(
        queue.apply_panel_request(
            100,
            panel(
                PanelAction::Enqueue { urgent: true },
                Some(7),
                Permission::Write,
                false,
                "add-urgent"
            )
        ),
        PanelOutcome::Accepted(_)
    ));
    assert_eq!(queue.state.outbox.len(), 1);
    assert_eq!(queue.state.pending_panel[&7].len(), 2);
    let events = queue.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::CommandRequested);
    assert_eq!(events[0].source, EventSource::Panel);
    assert_eq!(events[0].actor.as_deref(), Some("alice"));
    assert_eq!(events[0].request_id.as_deref(), Some("add-urgent"));
}

#[test]
fn default_branch_drift_proves_before_reconcile_and_never_rebinds() {
    let mut queue = coordinator();
    queue.state.next_reconcile_at_ms = 0;

    // The existing listing read carries the fresh default-branch proof. A
    // mismatch stops that pass before it lists anything.
    let list = queue.on_alarm(1_000).expect("listing work");
    assert!(matches!(list.op, WorkOp::ObserveQueue));
    assert!(matches!(list.key, WorkKey::ListQueue { .. }));
    queue
        .apply_work(
            1_000,
            list.key,
            WorkResult::DefaultBranch(Ok("trunk".into())),
        )
        .unwrap();
    assert!(queue.state.reconcile.is_none());
    let drift = queue.state.default_branch_drift.as_ref().unwrap();
    assert_eq!(drift.bound, "main");
    assert_eq!(drift.current, "trunk");
    assert!(drift.message().contains("bound to `main`"));
    assert!(drift.message().contains("`trunk`"));
    let diagnostics = crate::read_model::diagnostics_view(&queue.state, Vec::new(), 1_500);
    let wire = diagnostics.default_branch_drift.as_ref().unwrap();
    assert_eq!(wire.bound, "main");
    assert_eq!(wire.current, "trunk");

    // Nothing but the restore probe is produced while drifted.
    let restore = queue.on_alarm(61_000).expect("restore probe");
    assert!(matches!(restore.op, WorkOp::VerifyDefaultBranch));
    assert!(matches!(restore.key, WorkKey::VerifyDefault));

    // A second mismatch keeps the hold without changing the bound base.
    queue
        .apply_work(
            61_000,
            restore.key,
            WorkResult::DefaultBranch(Ok("trunk".into())),
        )
        .unwrap();
    assert_eq!(
        queue
            .state
            .default_branch_drift
            .as_ref()
            .map(|drift| drift.bound.as_str()),
        Some("main")
    );

    // Restoring the bound default clears only the drift hold.
    queue
        .apply_work(
            121_000,
            WorkKey::VerifyDefault,
            WorkResult::DefaultBranch(Ok("main".into())),
        )
        .unwrap();
    assert!(queue.state.default_branch_drift.is_none());
    assert!(queue.state.blocked.is_none());
    assert!(queue.state.core.manual_pause.is_none());

    // A normal reconcile then runs again, including the listing proof.
    let next = queue.on_alarm(121_000).expect("normal reconcile resumes");
    assert!(matches!(next.op, WorkOp::ObserveQueue));
    assert!(matches!(next.key, WorkKey::ListQueue { .. }));
}

#[test]
fn drift_survives_read_failures_and_operator_reconcile_requests() {
    let mut queue = coordinator();
    queue.state.next_reconcile_at_ms = 0;
    let verify = queue.on_alarm(1_000).expect("verify work");
    queue
        .apply_work(
            1_000,
            verify.key,
            WorkResult::DefaultBranch(Ok("release".into())),
        )
        .unwrap();
    assert!(queue.state.default_branch_drift.is_some());

    // A failed REST read is a retry, never proof of drift or restoration.
    queue
        .apply_work(
            2_000,
            WorkKey::VerifyDefault,
            WorkResult::DefaultBranch(Err("unavailable".into())),
        )
        .unwrap();
    assert_eq!(
        queue
            .state
            .default_branch_drift
            .as_ref()
            .map(|drift| drift.current.as_str()),
        Some("release")
    );

    // An operator Reconcile request is not an override: the next work is the
    // restore probe, not a listing.
    queue.on_webhook_hint(3_000, WebhookHint::Reconcile);
    let next = queue.on_alarm(3_000).expect("restore probe");
    assert!(matches!(next.key, WorkKey::VerifyDefault));
}

#[test]
fn drift_hold_does_not_clear_unrelated_holds() {
    let mut queue = coordinator();
    queue.state.next_reconcile_at_ms = 0;
    let verify = queue.on_alarm(1_000).expect("verify work");
    queue
        .apply_work(
            1_000,
            verify.key,
            WorkResult::DefaultBranch(Ok("trunk".into())),
        )
        .unwrap();

    queue.state.blocked = Some(BlockedState {
        pr: None,
        command_id: None,
        message: "unrelated failure".into(),
        at_ms: 1_500,
        gate_revocation: None,
    });
    queue.state.core.manual_pause =
        Some(mergespan_core::state::ManualHold::new("maintenance", "alice", 1_500).unwrap());

    queue
        .apply_work(
            2_000,
            WorkKey::VerifyDefault,
            WorkResult::DefaultBranch(Ok("main".into())),
        )
        .unwrap();
    assert!(queue.state.default_branch_drift.is_none());
    assert_eq!(
        queue
            .state
            .blocked
            .as_ref()
            .map(|blocked| blocked.message.as_str()),
        Some("unrelated failure")
    );
    assert!(queue.state.core.manual_pause.is_some());
}
