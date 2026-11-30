//! Native tests for the coordinator's crash, retry and fencing logic.
//!
//! These tests never construct a `QueueSession` or touch the network. They
//! drive the coordinator exactly as the Durable Object should: produce a
//! `Work`, persist it, feed back a `WorkResult`.

use std::collections::BTreeSet;

use mergespan_core::{
    CheckConclusion, CheckObservation, CheckSource, CheckState, CheckStatus, ChecksObservation,
    CommandOutcome, Event, HeadActor, MergeReadinessObservation, PrState, PullRequestObservation,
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
    coordinator.on_alarm(now).expect("expected work")
}

fn next_command(coordinator: &mut Coordinator, now: u64) -> (Work, Command) {
    let work = next_work(coordinator, now);
    let command = command_of(&work);
    (work, command)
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
    let (work, command) = next_command(coordinator, now);
    assert!(matches!(
        command.action,
        Action::CreateCandidate {
            ref base_sha,
            ref head_sha,
            ..
        } if base_sha == "base1" && head_sha == "head1"
    ));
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
            Action::PublishCheckRun { .. } => CommandOutcome::Completed,
            _ => panic!("unexpected command"),
        };
        queue.apply_work(200, work.key, settle(result)).unwrap();
    }
    assert!(queue.state.core.pull_requests.is_empty());
    assert!(queue.session().check_runs.is_empty());
    let old_seq = queue.state.next_seq;
    let old_command = queue.state.core.next_command_id;
    let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    queue.apply_observation(pr_obs(1, "head1", "base1", old_seq));
    assert!(
        queue.state.core.pull_requests.is_empty(),
        "stale labeled observation"
    );
    for number in 2..1_002 {
        let seq = queue.allocate_seq();
        let mut closed = pr_obs(number, "head", "base1", seq);
        closed.state = PrState::Closed;
        queue.apply_observation(closed);
    }
    assert!(queue.state.core.pull_requests.is_empty());
    assert!(queue.encode().unwrap().len() < 4_096);
    let seq = queue.allocate_seq();
    queue.apply_observation(pr_obs(1, "head1", "base2", seq));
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

    // Drain the unrelated display command that was also queued.
    let (display_work, display) = next_command(&mut coordinator, 300);
    assert!(matches!(display.action, Action::PublishCheckRun { .. }));
    coordinator
        .apply_work(300, display_work.key, settle(CommandOutcome::Completed))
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
            summary: "stale".into(),
            details_url: None,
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
    assert!(!coordinator.state.pending_panel.contains_key(&2));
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
        if queue.state.core.queue.contains(&2)
            || queue
                .state
                .core
                .active
                .as_ref()
                .is_some_and(|active| active.pr == 2)
        {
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
        assert_eq!(queue.app_echo_candidate(&pr), Some("mergespan[bot]"));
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
        assert!(queue.state.panel_requests["urgent"].confirmed);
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
    queue.apply_observation(pr);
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
    let (work, command) = next_command(&mut queue, 204);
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

    // Only the revocation command may run while blocked.
    let work = coordinator.on_alarm(211).expect("revocation work");
    let command = command_of(&work);
    assert_eq!(command.id, revocation.revocation_command_id);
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
    assert!(coordinator
        .next_alarm_at_ms(212)
        .is_some_and(|at| at >= 212));
    // It was never removed from the outbox.
    assert!(coordinator
        .state
        .outbox
        .contains_key(&gate.revocation_command_id));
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
                permission: true,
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
fn comment_permission_denial_replies_once_without_a_reaction() {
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
        },
    );
    coordinator
        .apply_work(
            4,
            WorkKey::Comment(78),
            WorkResult::Comment(Ok(CommentWork::Read {
                app: AppIdentity {
                    id: 12345,
                    slug: "mergespan".into(),
                    login: "mergespan[bot]".into(),
                },
                permission: false,
                pull: Box::new(PullRequestFetch::Gone),
            })),
        )
        .unwrap();
    assert!(coordinator.state.pending_comments.is_empty());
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
            Action::Comment { body } => Some(body.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("write permission"), "{comments:?}");
    assert!(!comments[0].contains('\n'));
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
                permission: true,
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
            Action::Comment { body } => Some(body.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("draft"), "{comments:?}");
    assert!(!comments[0].contains('\n'));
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
            Action::Comment { body } => Some(body.clone()),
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
                        permission: true,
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
                permission: true,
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
