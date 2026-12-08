//! Upgrade compatibility tests for frozen durable checkpoints.
//!
//! These tests read a checkpoint saved by an older deployment. They are
//! deliberately separate from restart/checkpoint smoke tests: a restart proves
//! that the current process reopens its own state, while this file proves that
//! a later release can still read the earlier storage format (or fails with an
//! explicit schema error instead of silently resetting).
//!
//! The fixture is historical data, not a generated golden file. Do not refresh
//! it when the coordinator changes. If a schema bump makes it unreadable, that
//! is the signal to add a documented migration or to require a backup/restore
//! step in `docs/versions-and-upgrades.md`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::rc::Rc;
use std::task::{Context as TaskContext, Poll, Waker};

use mergespan_core::{
    Action, CandidatePhase, CheckConclusion, CheckObservation, CheckSource, CheckState,
    CheckStatus, ChecksObservation, CiMode, Command, CommandOutcome, Event, EventKind, HeadActor,
    MergeReadinessObservation, PrState, PullRequestObservation, CHECK_NAME,
};
use mergespan_github::api::{GitHubApi, Method, Transport, TransportRequest, TransportResponse};
use mergespan_github::auth::{Auth, Signer};
use mergespan_github::endpoints;
use mergespan_github::error::{SignerError, TransportError};
use mergespan_github::model::{
    CheckRun, CheckRunOutput, CheckStatus as GitHubCheckStatus, CreateCheckRun, Repo,
};

use crate::coordinator::{
    Config, Coordinator, PullRequestFetch, ReconcilePlan, Signal, StateError, WebhookHint, WorkOp,
    WorkResult, SCHEMA_VERSION,
};
use crate::orchestration::Snapshot;
use crate::queue_api::{
    check_external_id, legacy_check_external_id, CommandExecution, QueueSession, SessionContext,
};

const FIXTURE: &str = include_str!("../tests/fixtures/upgrade/checkpoint-v1.json");
const CLOUDFLARE_MERGE_FIXTURE: &str =
    include_str!("../../../runtimes/cloudflare/tests/fixtures/upgrade/checkpoint-v1-merge.json");

#[test]
fn historical_v1_checkpoint_reads_and_preserves_pending_work() {
    let snapshot: Snapshot =
        serde_json::from_str(FIXTURE).expect("historical checkpoint fixture must parse");

    // The identity and queued signal are the observable facts a release
    // upgrade must preserve; otherwise a restart would silently forget work.
    assert_eq!(snapshot.identity.id(), 123);
    assert_eq!(snapshot.identity.repo(), "acme/demo");
    assert!(snapshot.pending.contains(&Signal::Pull(7)));
    assert!(!snapshot.dormant);
    assert_eq!(snapshot.dormant_reason, None);
    assert_eq!(snapshot.lifecycle_generation, 0);
    assert!(!snapshot.comment_probe);
    assert_eq!(
        snapshot.retention_deadline_ms, None,
        "a checkpoint from before retention has no pending deletion"
    );

    let mut state = snapshot
        .coordinator
        .expect("historical checkpoint must contain a coordinator");
    assert_eq!(state.schema, SCHEMA_VERSION);
    assert_eq!(state.repo, "acme/demo");
    assert_eq!(state.idle_rescans, 0);

    let coordinator = Coordinator::from_state(state.clone())
        .expect("the current release must read a v1 checkpoint");
    state.next_status_id = Some(0); // Mark the old format as already migrated.
    assert_eq!(coordinator.state(), &state);

    // A read that only succeeds by dropping fields would still be a
    // regression. Round-trip the decoded document and require a stable value.
    let encoded = coordinator
        .encode()
        .expect("decoded historical checkpoint must re-encode");
    let decoded = Coordinator::decode(&encoded).expect("re-encoded checkpoint must decode");
    assert_eq!(decoded.state(), coordinator.state());
}

#[test]
fn historical_checkpoints_without_ci_mode_default_to_pr_and_queue() {
    for fixture in [FIXTURE, CLOUDFLARE_MERGE_FIXTURE] {
        let snapshot: Snapshot =
            serde_json::from_str(fixture).expect("historical checkpoint fixture must parse");
        let state = snapshot
            .coordinator
            .expect("historical checkpoint must contain a coordinator");
        assert_eq!(state.config.ci_mode, CiMode::PrAndQueue);
        assert_eq!(state.core.config.ci_mode, CiMode::PrAndQueue);

        let coordinator =
            Coordinator::from_state(state).expect("the current release must read a v1 checkpoint");
        assert_eq!(coordinator.state().config.ci_mode, CiMode::PrAndQueue);
        assert_eq!(coordinator.state().core.config.ci_mode, CiMode::PrAndQueue);
    }
}

#[test]
fn current_checkpoint_has_no_verifying_default_reconcile_plan() {
    // Build a coordinator at a representative mid-reconcile state and
    // encode it. The persisted ReconcilePlan must not contain the
    // VerifyingDefault variant (which was removed and never shipped).
    let config = Config::inferred("main", vec!["ci".into()]);
    let mut coordinator = Coordinator::new("acme/demo", config, Some("cfg1".into()));
    coordinator.state.reconcile = Some(ReconcilePlan::Listing {
        generation: 1,
        started_at_ms: 1_000,
    });
    let encoded = coordinator.encode().unwrap();
    assert!(
        !encoded.contains("verifying_default"),
        "must not serialize removed variant"
    );
    let decoded = Coordinator::decode(&encoded).unwrap();
    assert_eq!(decoded.state().reconcile, coordinator.state().reconcile);
}

#[test]
fn current_config_with_ci_mode_is_rejected_by_the_v010_shape() {
    // Current checkpoint includes ci_mode; the v0.1.0 Config struct has
    // deny_unknown_fields and no ci_mode, so a direct downgrade cannot
    // decode it. This is the actual compatibility boundary.
    let config = Config::inferred("main", vec!["ci".into()]);
    let coordinator = Coordinator::new("acme/demo", config, Some("cfg1".into()));
    let encoded = coordinator.encode().unwrap();
    let current = Coordinator::decode(&encoded).unwrap();
    assert_eq!(current.state().config.ci_mode, CiMode::PrAndQueue);

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct LegacyV010Config {
        base: String,
        queue_label: String,
        urgent_label: String,
        required_checks: Vec<String>,
        timeout_minutes: u64,
        same_repo_only: bool,
    }
    let parsed: Result<LegacyV010Config, _> =
        serde_json::from_value(serde_json::to_value(&current.state().config).unwrap());
    assert!(parsed.is_err(), "v0.1.0 must reject ci_mode");

    // The historical v1 fixture predates ci_mode, so the v0.1.0 shape can
    // still read that checkpoint's raw configuration. (The current parser
    // re-encodes the field with its default, so read the fixture value.)
    let raw: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    let historical: Result<LegacyV010Config, _> =
        serde_json::from_value(raw["coordinator"]["config"].clone());
    assert!(
        historical.is_ok(),
        "historical checkpoint must stay v0.1.0-readable"
    );
}

#[test]
fn drift_field_is_optional_for_same_and_older_checkpoint_reads() {
    let config = Config::inferred("main", vec!["ci".into()]);
    let coordinator = Coordinator::new("acme/demo", config, Some("cfg1".into()));
    let encoded = coordinator.encode().unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    value["coordinator"]["default_branch_drift"] = serde_json::Value::Null;
    let decoded = Coordinator::decode(&serde_json::to_string(&value).unwrap()).unwrap();
    assert!(decoded.state().default_branch_drift.is_none());
}

fn upgrade_session(
    transport: UpgradeCheckTransport,
) -> QueueSession<UpgradeCheckTransport, NeverSign> {
    QueueSession::new(
        GitHubApi::new(transport, NeverSign),
        Repo::new("acme", "demo").unwrap(),
        5,
        Config::inferred("main", vec!["ci".into()]),
    )
    .unwrap()
}

/// Create the check exactly as the pre-fencing v0.2.1 writer did: one POST with
/// the legacy `mergespan:{app}:{pr}:{head}` identity and `in_progress` state.
fn old_writer_creates_in_progress_check(
    transport: &UpgradeCheckTransport,
    head_sha: &str,
    external_id: &str,
) -> u64 {
    let api = GitHubApi::new(transport.clone(), NeverSign);
    let body = CreateCheckRun {
        name: CHECK_NAME.into(),
        head_sha: head_sha.to_owned(),
        details_url: None,
        external_id: Some(external_id.to_owned()),
        status: GitHubCheckStatus::InProgress,
        started_at: None,
        conclusion: None,
        output: Some(CheckRunOutput {
            title: "Validating".into(),
            summary: "Validating merge candidate".into(),
            text: None,
        }),
    };
    let request = endpoints::create_check_run(&Repo::new("acme", "demo").unwrap(), &body).unwrap();
    let created = run_ready(api.send::<CheckRun>(request, &Auth::installation_token("test-only")))
        .unwrap()
        .body;
    created.id
}

fn upgrade_publish_command(
    generation: u64,
    head_sha: &str,
    state: CheckState,
    summary: &str,
) -> Command {
    Command {
        id: generation,
        pr: 7,
        generation,
        action: Action::PublishCheckRun {
            name: CHECK_NAME.into(),
            head_sha: head_sha.to_owned(),
            state,
            title: None,
            summary: summary.to_owned(),
            details_url: None,
        },
    }
}

fn run_upgraded(
    session: &QueueSession<UpgradeCheckTransport, NeverSign>,
    command: &Command,
    context: &mut SessionContext,
) -> CommandExecution {
    run_ready(session.execute(&Auth::installation_token("test-only"), command, 1, context)).unwrap()
}

fn validating_checkpoint(
    transport: &UpgradeCheckTransport,
    old_format: bool,
    cache_id: bool,
) -> (Coordinator, u64) {
    let mut config = Config::inferred("main", vec!["ci".into()]);
    config.ci_mode = CiMode::QueueOnly;
    let mut old = Coordinator::new("acme/demo", config, None);
    observe(&mut old, 100, "b", "a");
    old.state.next_reconcile_at_ms = 9_000_000;
    let old_id = loop {
        let work = old.on_alarm(101).unwrap();
        let WorkOp::Command(command) = work.op else {
            panic!("expected old queue command");
        };
        let outcome = match command.action {
            Action::CreateCandidate { .. } => CommandOutcome::CandidateCreated {
                base_sha: "a".repeat(40),
                candidate_sha: "c".repeat(40),
                candidate_tree_sha: "d".repeat(40),
            },
            Action::PublishCheckRun {
                head_sha,
                state: CheckState::Validating,
                ..
            } => {
                let key = legacy_check_external_id(5, command.pr, &head_sha);
                let id = old_writer_creates_in_progress_check(transport, &head_sha, &key);
                if cache_id {
                    old.session_mut().check_runs.insert(key, id);
                    old.apply_work(101, work.key, settled(CommandOutcome::Completed))
                        .unwrap();
                } // Otherwise crash after POST, before settling the Sending entry.
                break id;
            }
            Action::PublishCheckRun { .. } => CommandOutcome::Completed,
            other => panic!("unexpected old queue command {other:?}"),
        };
        old.apply_work(101, work.key, settled(outcome)).unwrap();
    };
    assert!(matches!(
        old.state.core.active.as_ref().unwrap().phase,
        CandidatePhase::Validating
    ));
    let mut checkpoint = serde_json::to_value(old.state()).unwrap();
    if old_format {
        // The v0.2.1 writer does not serialize the status-comment allocator
        // or outbox. All lifecycle state and the legacy check cache are kept.
        let object = checkpoint.as_object_mut().unwrap();
        object.remove("next_status_id");
        object.remove("status_published");
        checkpoint["outbox"]
            .as_object_mut()
            .unwrap()
            .retain(|_, entry| {
                !matches!(
                    entry["command"]["action"]["action"].as_str(),
                    Some("comment")
                )
            });
    }
    (
        Coordinator::decode(&checkpoint.to_string()).unwrap(),
        old_id,
    )
}

fn pull(head: &str, base: &str, seq: u64) -> PullRequestObservation {
    PullRequestObservation {
        number: 7,
        state: PrState::Open,
        draft: false,
        base_ref: "main".into(),
        base_repo_full_name: "acme/demo".into(),
        head_repo_full_name: "acme/demo".into(),
        head_sha: head.repeat(40),
        base_sha: base.repeat(40),
        labels: ["queue".into()].into(),
        head_actor: HeadActor::External,
        seq,
    }
}

fn observe(queue: &mut Coordinator, now: u64, head: &str, base: &str) {
    queue.on_webhook_hint(now, WebhookHint::PullRequest { number: 7 });
    let work = queue.on_alarm(now).unwrap();
    assert!(matches!(work.op, WorkOp::ObservePullRequest { number: 7 }));
    queue
        .apply_work(
            now,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(pull(head, base, work.seq))),
        )
        .unwrap();
}

fn settled(outcome: CommandOutcome) -> WorkResult {
    WorkResult::Command(Ok(CommandExecution::Settle(outcome)))
}

#[test]
fn current_generation_never_adopts_an_unbound_legacy_run() {
    let transport = UpgradeCheckTransport::new();
    let head = "b".repeat(40);
    let old = old_writer_creates_in_progress_check(
        &transport,
        &head,
        &legacy_check_external_id(5, 7, &head),
    );
    let mut context = SessionContext::default();
    let command = upgrade_publish_command(2, &head, CheckState::Validating, "New attempt");
    assert_eq!(
        run_upgraded(&upgrade_session(transport.clone()), &command, &mut context),
        CommandExecution::Settle(CommandOutcome::Completed)
    );
    assert_ne!(context.check_runs[&check_external_id(5, 7, 2, &head)], old);
    assert_eq!(transport.run_status(old), "in_progress");
}

#[test]
fn base_move_keeps_the_new_generation_separate_during_legacy_cleanup_outage() {
    let transport = UpgradeCheckTransport::new();
    let (mut queue, old_id) = validating_checkpoint(&transport, true, true);
    let old_generation = queue.state.core.active.as_ref().unwrap().generation;
    let seq = queue.allocate_seq();
    queue.apply_core_event(200, Event::PullRequestObserved(pull("b", "f", seq)));
    assert!(queue.state.core.pull_requests[&7].generation > old_generation);
    transport.fail_patch_for.set(Some(old_id));
    let session = upgrade_session(transport.clone());
    for _ in 0..20 {
        let work = queue.on_alarm(200).unwrap();
        let WorkOp::Command(command) = work.op else {
            panic!("expected rebuild work");
        };
        let result = match command.action {
            Action::CleanupCandidate { .. } => settled(CommandOutcome::CandidateCleaned),
            Action::CreateCandidate { .. } => settled(CommandOutcome::CandidateCreated {
                base_sha: "f".repeat(40),
                candidate_sha: "c".repeat(40),
                candidate_tree_sha: "d".repeat(40),
            }),
            _ => WorkResult::Command(Ok(run_upgraded(&session, &command, queue.session_mut()))),
        };
        let new_validating = matches!(
            command.action,
            Action::PublishCheckRun {
                state: CheckState::Validating,
                ..
            }
        );
        queue.apply_work(200, work.key, result).unwrap();
        if new_validating {
            let key = check_external_id(5, 7, command.generation, &"b".repeat(40));
            assert_ne!(queue.session().check_runs[&key], old_id);
            assert_eq!(transport.run_status(old_id), "in_progress");
            transport.fail_patch_for.set(None);
            let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
            let entry = queue
                .state
                .outbox
                .values()
                .find(|e| matches!(e.command.action, Action::CompleteLegacyCheckRun { .. }))
                .unwrap();
            let now = entry.next_attempt_at_ms;
            let work = queue.on_alarm(now).unwrap();
            let WorkOp::Command(command) = work.op else {
                panic!("expected legacy cleanup");
            };
            assert!(matches!(
                command.action,
                Action::CompleteLegacyCheckRun { .. }
            ));
            let result = run_upgraded(&session, &command, queue.session_mut());
            queue
                .apply_work(now, work.key, WorkResult::Command(Ok(result)))
                .unwrap();
            assert_eq!(transport.run_conclusion(old_id).as_deref(), Some("failure"));
            return;
        }
    }
    panic!("new generation did not publish validation");
}

#[test]
fn generation_gate_revocation_cannot_fall_back_to_an_unrelated_legacy_run() {
    use crate::queue_api::MergeIntent;
    let transport = UpgradeCheckTransport::new();
    let head = "b".repeat(40);
    let old = old_writer_creates_in_progress_check(
        &transport,
        &head,
        &legacy_check_external_id(5, 7, &head),
    );
    let mut context = SessionContext::default();
    context.merges.insert(
        1,
        MergeIntent {
            pr: 7,
            generation: 2,
            branch: "mergespan/queue/7".into(),
            head_sha: head.clone(),
            base_sha: "a".repeat(40),
            candidate_sha: "c".repeat(40),
            candidate_tree_sha: "d".repeat(40),
            accepted_sha: None,
            gate_may_be_green: true,
            deadline_skipped_put: false,
            attempt_check_identity: true,
            reuse_pr_head: false,
        },
    );
    let command = upgrade_publish_command(2, &head, CheckState::Failure, "Revoked");
    context.revocation_merges.insert(command.id, 1);
    assert!(matches!(
        run_upgraded(&upgrade_session(transport.clone()), &command, &mut context),
        CommandExecution::Blocked(_)
    ));
    assert_eq!(transport.run_status(old), "in_progress");
}

fn finish_validation(
    queue: &mut Coordinator,
    session: &QueueSession<UpgradeCheckTransport, NeverSign>,
) {
    for _ in 0..20 {
        let Some(work) = queue.on_alarm(200) else {
            break;
        };
        let WorkOp::Command(command) = work.op else {
            break;
        };
        let result = match &command.action {
            Action::VerifyCandidateChecks { candidate_sha } => WorkResult::Command(Ok(
                CommandExecution::Event(Event::ChecksObserved(ChecksObservation {
                    pr: command.pr,
                    generation: command.generation,
                    candidate_sha: candidate_sha.clone(),
                    checks: vec![CheckObservation {
                        name: "ci".into(),
                        head_sha: candidate_sha.clone(),
                        source: CheckSource::GitHubActions,
                        started_at_ms: 0,
                        status: CheckStatus::Completed {
                            conclusion: CheckConclusion::Success,
                        },
                        details_url: None,
                    }],
                    seq: work.seq,
                })),
            )),
            Action::VerifyMergeReadiness {
                candidate_sha,
                base_sha,
                ..
            } => WorkResult::Command(Ok(CommandExecution::Event(Event::MergeReadinessObserved(
                MergeReadinessObservation {
                    request_id: command.id,
                    pr: command.pr,
                    generation: command.generation,
                    pull_request: pull("b", "a", work.seq),
                    base_sha: base_sha.clone(),
                    candidate_ref_sha: candidate_sha.clone(),
                    candidate_tree_sha: "d".repeat(40),
                },
            )))),
            Action::MergePullRequest { .. } => {
                assert!(queue.mark_squash_sent(command.id));
                settled(CommandOutcome::PullRequestMerged {
                    merge_sha: "e".repeat(40),
                    parent_sha: "a".repeat(40),
                    tree_sha: "d".repeat(40),
                })
            }
            Action::CleanupCandidate { .. }
            | Action::RemoveLabel { .. }
            | Action::Comment { .. } => settled(CommandOutcome::Completed),
            _ => WorkResult::Command(Ok(run_upgraded(session, &command, queue.session_mut()))),
        };
        queue.apply_work(200, work.key, result).unwrap();
    }
}

#[test]
fn validating_lifecycle_merges_and_completes_the_old_numeric_id() {
    let transport = UpgradeCheckTransport::new();
    let (mut queue, old_id) = validating_checkpoint(&transport, true, false);
    assert_eq!(transport.run_status(old_id), "in_progress");
    finish_validation(&mut queue, &upgrade_session(transport.clone()));
    assert!(queue
        .take_events()
        .iter()
        .any(|event| event.kind == EventKind::Merged));
    assert_eq!(transport.run_status(old_id), "completed");
    assert_eq!(transport.run_conclusion(old_id).as_deref(), Some("success"));
}

#[test]
fn uncached_legacy_cleanup_does_not_guess_between_duplicate_runs() {
    let transport = UpgradeCheckTransport::new();
    let (mut queue, old_id) = validating_checkpoint(&transport, true, false);
    let head = "b".repeat(40);
    let duplicate = old_writer_creates_in_progress_check(
        &transport,
        &head,
        &legacy_check_external_id(5, 7, &head),
    );
    finish_validation(&mut queue, &upgrade_session(transport.clone()));
    assert_eq!(transport.run_status(old_id), "in_progress");
    assert_eq!(transport.run_status(duplicate), "in_progress");
    let queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
    assert!(queue.state.outbox.values().any(|entry| {
        matches!(entry.command.action, Action::CompleteLegacyCheckRun { .. })
            && entry.last_error.is_some()
    }));
}

#[test]
fn validating_lifecycle_removal_retries_exact_old_head_after_display_retries_expire() {
    let transport = UpgradeCheckTransport::new();
    let (mut queue, old_id) = validating_checkpoint(&transport, true, true);
    let seq = queue.allocate_seq();
    queue.apply_core_event(200, Event::PullRequestObserved(pull("f", "a", seq)));
    assert!(queue.state.core.active.is_none());
    assert!(queue.state.core.pull_requests[&7].queue.is_none());
    transport.fail_patch_for.set(Some(old_id));
    let session = upgrade_session(transport.clone());
    let mut now = 200;
    let mut failures = 0;
    for _ in 0..100 {
        let Some(work) = queue.on_alarm(now) else {
            now = queue.next_alarm_at_ms(now).unwrap();
            if now >= 9_000_000 {
                break;
            }
            continue;
        };
        let WorkOp::Command(command) = work.op else {
            if matches!(work.op, WorkOp::ObservePullRequest { .. }) {
                let mut removed = pull("f", "a", work.seq);
                removed.labels.clear();
                queue
                    .apply_work(
                        now,
                        work.key,
                        WorkResult::PullRequest(PullRequestFetch::Found(removed)),
                    )
                    .unwrap();
                continue;
            }
            break;
        };
        let result = match command.action {
            Action::CleanupCandidate { .. }
            | Action::RemoveLabel { .. }
            | Action::Comment { .. } => settled(CommandOutcome::Completed),
            _ => {
                let result = run_upgraded(&session, &command, queue.session_mut());
                if matches!(result, CommandExecution::Retry(_)) {
                    failures += 1;
                    if failures == 9 {
                        transport.fail_patch_for.set(None);
                    }
                }
                WorkResult::Command(Ok(result))
            }
        };
        queue.apply_work(now, work.key, result).unwrap();
        queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
        if transport.run_status(old_id) == "completed" {
            break;
        }
    }
    assert_eq!(
        transport.run_status(old_id),
        "completed",
        "only {failures} retries"
    );
    assert_eq!(transport.run_conclusion(old_id).as_deref(), Some("failure"));
}

fn run_ready<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut TaskContext::from_waker(Waker::noop()))
    {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("test transport yielded"),
    }
}

#[derive(Clone)]
struct UpgradeCheckTransport {
    runs: Rc<RefCell<BTreeMap<u64, serde_json::Value>>>,
    fail_patch_for: Rc<Cell<Option<u64>>>,
}

impl UpgradeCheckTransport {
    fn new() -> Self {
        Self {
            runs: Rc::new(RefCell::new(BTreeMap::new())),
            fail_patch_for: Rc::new(Cell::new(None)),
        }
    }

    fn run_status(&self, id: u64) -> String {
        self.runs.borrow()[&id]["status"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn run_conclusion(&self, id: u64) -> Option<String> {
        self.runs.borrow()[&id]
            .get("conclusion")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    fn check_run_id(url: &str) -> Option<u64> {
        url.rsplit('/').next()?.parse().ok()
    }
}

impl Transport for UpgradeCheckTransport {
    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
        let body = match (request.method, request.url.as_str()) {
            (Method::Get, url) if url.contains("/check-runs?") => {
                let runs: Vec<_> = self.runs.borrow().values().cloned().collect();
                serde_json::json!({"total_count": runs.len(), "check_runs": runs})
            }
            (Method::Get, url) => {
                let id = Self::check_run_id(url).expect("check run id");
                self.runs.borrow()[&id].clone()
            }
            (Method::Patch, url) => {
                let id = Self::check_run_id(url).expect("check run id");
                if self.fail_patch_for.get() == Some(id) {
                    return Err(TransportError::new("patch response lost"));
                }
                let update: serde_json::Value =
                    serde_json::from_slice(request.body.as_deref().expect("PATCH body")).unwrap();
                let mut runs = self.runs.borrow_mut();
                let run = runs.get_mut(&id).expect("known check run");
                run["status"] = update["status"].clone();
                if let Some(conclusion) = update.get("conclusion") {
                    run["conclusion"] = conclusion.clone();
                } else {
                    run.as_object_mut().unwrap().remove("conclusion");
                }
                if let Some(output) = update.get("output") {
                    run["output"] = output.clone();
                }
                run.clone()
            }
            (Method::Post, url) if url.ends_with("/check-runs") => {
                let create: serde_json::Value =
                    serde_json::from_slice(request.body.as_deref().expect("POST body")).unwrap();
                let next = self.runs.borrow().keys().max().copied().unwrap_or(0) + 1;
                let mut run = serde_json::json!({
                    "id": next,
                    "name": "mergespan",
                    "head_sha": create["head_sha"],
                    "external_id": create["external_id"],
                    "status": create["status"],
                    "app": {"id": 5, "slug": "mergespan"}
                });
                if let Some(conclusion) = create.get("conclusion") {
                    run["conclusion"] = conclusion.clone();
                }
                if let Some(output) = create.get("output") {
                    run["output"] = output.clone();
                }
                self.runs.borrow_mut().insert(next, run.clone());
                run
            }
            (method, url) => panic!("unexpected {method:?} {url}"),
        };
        Ok(TransportResponse {
            status: 200,
            body: serde_json::to_vec(&body).unwrap(),
            headers: vec![],
        })
    }
}

struct NeverSign;

impl Signer for NeverSign {
    async fn sign_rs256(&self, _: &[u8]) -> Result<Vec<u8>, SignerError> {
        panic!("not used")
    }
}

#[test]
fn future_schema_is_rejected_instead_of_being_treated_as_v1() {
    let mut document: serde_json::Value =
        serde_json::from_str(FIXTURE).expect("historical checkpoint fixture must parse");
    document["coordinator"]["schema"] = serde_json::json!(SCHEMA_VERSION + 1);
    let snapshot: Snapshot =
        serde_json::from_value(document).expect("fixture shape must remain a Snapshot");
    let state = snapshot
        .coordinator
        .expect("fixture must contain a coordinator");

    let error = Coordinator::from_state(state).expect_err("future schemas must fail closed");
    match error {
        StateError::Schema { found, expected } => {
            assert_eq!(found, SCHEMA_VERSION + 1);
            assert_eq!(expected, SCHEMA_VERSION);
        }
        other => panic!("expected StateError::Schema, got {other:?}"),
    }
}
