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

use mergespan_core::{Action, CheckState, CiMode, Command, CommandOutcome, CHECK_NAME};
use mergespan_github::api::{GitHubApi, Method, Transport, TransportRequest, TransportResponse};
use mergespan_github::auth::{Auth, Signer};
use mergespan_github::endpoints;
use mergespan_github::error::{SignerError, TransportError};
use mergespan_github::model::{
    CheckRun, CheckRunOutput, CheckStatus as GitHubCheckStatus, CreateCheckRun, Repo,
};

use crate::coordinator::{Config, Coordinator, ReconcilePlan, Signal, StateError, SCHEMA_VERSION};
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

    let state = snapshot
        .coordinator
        .expect("historical checkpoint must contain a coordinator");
    assert_eq!(state.schema, SCHEMA_VERSION);
    assert_eq!(state.repo, "acme/demo");
    assert_eq!(state.idle_rescans, 0);

    let coordinator = Coordinator::from_state(state.clone())
        .expect("the current release must read a v1 checkpoint");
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

fn historical_context() -> SessionContext {
    let mut snapshot: Snapshot =
        serde_json::from_str(FIXTURE).expect("historical checkpoint fixture must parse");
    snapshot
        .coordinator
        .take()
        .expect("historical checkpoint must contain a coordinator")
        .session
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
    transport.requests();
    created.id
}

fn upgrade_publish_command(
    generation: u64,
    head_sha: &str,
    state: CheckState,
    summary: &str,
) -> Command {
    upgrade_publish_command_retiring(generation, head_sha, state, summary, None)
}

fn upgrade_publish_command_retiring(
    generation: u64,
    head_sha: &str,
    state: CheckState,
    summary: &str,
    retire_head_sha: Option<&str>,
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
            retire_head_sha: retire_head_sha.map(str::to_owned),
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

#[test]
fn upgraded_publish_adopts_the_pre_attempt_in_progress_check() {
    let head = "b".repeat(40);
    let legacy = legacy_check_external_id(5, 7, &head);
    let new = check_external_id(5, 7, 2, &head);

    // The old writer's run exists on GitHub but the checkpoint never cached
    // its id. The upgraded publish must adopt this exact in-flight run instead
    // of creating a second same-head check.
    let mut context = historical_context();
    let transport = UpgradeCheckTransport::new();
    let old_id = old_writer_creates_in_progress_check(&transport, &head, &legacy);
    let session = upgrade_session(transport.clone());

    assert_eq!(
        run_upgraded(
            &session,
            &upgrade_publish_command(
                2,
                &head,
                CheckState::Validating,
                "Validating merge candidate"
            ),
            &mut context,
        ),
        CommandExecution::Settle(CommandOutcome::Completed)
    );

    assert_eq!(transport.run_status(old_id), "in_progress");
    assert_eq!(context.check_runs.get(&new), Some(&old_id));
    assert!(!context.check_runs.contains_key(&legacy));
    let requests = transport.requests();
    assert!(
        !requests
            .iter()
            .any(|request| request.method == Method::Post),
        "adoption must not create a second check on the same head"
    );
    let patch = requests
        .iter()
        .find(|request| request.method == Method::Patch)
        .expect("the pre-attempt run is the primary publication target");
    assert!(patch.url.ends_with(&format!("/check-runs/{old_id}")));
    let body: serde_json::Value =
        serde_json::from_slice(patch.body.as_ref().expect("PATCH body")).unwrap();
    assert_eq!(body["status"], "in_progress");
}

#[test]
fn adopted_check_retry_keeps_the_exact_run_mapping() {
    let head = "b".repeat(40);
    let legacy = legacy_check_external_id(5, 7, &head);
    let new = check_external_id(5, 7, 2, &head);

    let mut context = historical_context();
    let transport = UpgradeCheckTransport::new();
    transport.insert_run(42, &head, &legacy, "in_progress", None);
    transport.fail_next_patch();
    let session = upgrade_session(transport.clone());
    let command = upgrade_publish_command(
        2,
        &head,
        CheckState::Validating,
        "Validating merge candidate",
    );

    assert!(matches!(
        run_upgraded(&session, &command, &mut context),
        CommandExecution::Retry(_)
    ));
    assert_eq!(context.check_runs.get(&new), Some(&42));
    assert_eq!(transport.run_status(42), "in_progress");

    assert_eq!(
        run_upgraded(&session, &command, &mut context),
        CommandExecution::Settle(CommandOutcome::Completed)
    );
    assert_eq!(transport.run_status(42), "in_progress");
    assert_eq!(context.check_runs.get(&new), Some(&42));
}

#[test]
fn ambiguous_legacy_identity_blocks_instead_of_guessing() {
    let head = "b".repeat(40);
    let legacy = legacy_check_external_id(5, 7, &head);

    let mut context = historical_context();
    let transport = UpgradeCheckTransport::new();
    transport.insert_run(42, &head, &legacy, "in_progress", None);
    transport.insert_run(43, &head, &legacy, "in_progress", None);
    let session = upgrade_session(transport.clone());

    assert!(matches!(
        run_upgraded(
            &session,
            &upgrade_publish_command(
                2,
                &head,
                CheckState::Validating,
                "Validating merge candidate"
            ),
            &mut context,
        ),
        CommandExecution::Blocked(_)
    ));
    assert!(context.check_runs.is_empty());
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "only the ownership list was read");
    assert_eq!(requests[0].method, Method::Get);
}

#[test]
fn upgraded_merged_publish_completes_the_pre_attempt_check() {
    let head = "b".repeat(40);
    let legacy = legacy_check_external_id(5, 7, &head);
    let new = check_external_id(5, 7, 2, &head);

    let mut context = historical_context();
    let transport = UpgradeCheckTransport::new();
    let old_id = old_writer_creates_in_progress_check(&transport, &head, &legacy);
    context.check_runs.insert(legacy.clone(), old_id);
    let session = upgrade_session(transport.clone());

    assert_eq!(
        run_upgraded(
            &session,
            &upgrade_publish_command(
                2,
                &head,
                CheckState::Success,
                "Merged as 0123456789abcdef0123456789abcdef01234567",
            ),
            &mut context,
        ),
        CommandExecution::Settle(CommandOutcome::Completed)
    );

    assert_eq!(transport.run_status(old_id), "completed");
    assert_eq!(transport.run_conclusion(old_id).as_deref(), Some("success"));
    assert_eq!(context.check_runs.get(&new), Some(&old_id));
    let requests = transport.requests();
    assert!(
        !requests
            .iter()
            .any(|request| request.method == Method::Post),
        "the merged terminal publication completes the original run"
    );
    let patch = requests
        .iter()
        .find(|request| request.method == Method::Patch)
        .expect("the exact pre-attempt run is completed");
    assert!(patch.url.ends_with(&format!("/check-runs/{old_id}")));
    let body: serde_json::Value =
        serde_json::from_slice(patch.body.as_ref().expect("PATCH body")).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["conclusion"], "success");
}

#[test]
fn external_push_removal_completes_the_old_head_check() {
    let old_head = "a".repeat(40);
    let new_head = "c".repeat(40);
    let old_legacy = legacy_check_external_id(5, 7, &old_head);
    let new_external = check_external_id(5, 7, 2, &new_head);

    let mut context = historical_context();
    let transport = UpgradeCheckTransport::new();
    let old_id = old_writer_creates_in_progress_check(&transport, &old_head, &old_legacy);
    context.check_runs.insert(old_legacy.clone(), old_id);
    let session = upgrade_session(transport.clone());

    assert_eq!(
        run_upgraded(
            &session,
            &upgrade_publish_command_retiring(
                2,
                &new_head,
                CheckState::Failure,
                "Head moved from the tested commit",
                Some(&old_head),
            ),
            &mut context,
        ),
        CommandExecution::Settle(CommandOutcome::Completed)
    );

    assert_eq!(transport.run_status(old_id), "completed");
    assert_eq!(transport.run_conclusion(old_id).as_deref(), Some("failure"));
    assert_eq!(transport.run_head(old_id), old_head);
    let new_id = *context
        .check_runs
        .get(&new_external)
        .expect("the removal still publishes a failure on the new head");
    assert_ne!(new_id, old_id);
    assert_eq!(transport.run_status(new_id), "completed");
    assert_eq!(transport.run_conclusion(new_id).as_deref(), Some("failure"));
    assert!(!context.check_runs.contains_key(&old_legacy));
}

#[test]
fn external_push_removal_finds_an_uncached_old_head_by_exact_identity() {
    let old_head = "a".repeat(40);
    let new_head = "c".repeat(40);
    let old_legacy = legacy_check_external_id(5, 7, &old_head);
    let new_external = check_external_id(5, 7, 2, &new_head);

    // v0.2.1's POST was accepted but its id never reached the checkpoint, and
    // the head moved before replay. The terminal action still carries the
    // exact old head, so only that deterministic legacy identity is retired.
    let mut context = historical_context();
    let transport = UpgradeCheckTransport::new();
    let old_id = old_writer_creates_in_progress_check(&transport, &old_head, &old_legacy);
    let session = upgrade_session(transport.clone());
    let command = upgrade_publish_command_retiring(
        2,
        &new_head,
        CheckState::Failure,
        "Head moved from the tested commit",
        Some(&old_head),
    );

    assert_eq!(
        run_upgraded(&session, &command, &mut context),
        CommandExecution::Settle(CommandOutcome::Completed)
    );
    assert_eq!(transport.run_status(old_id), "completed");
    assert_eq!(transport.run_conclusion(old_id).as_deref(), Some("failure"));
    let new_id = *context
        .check_runs
        .get(&new_external)
        .expect("the new head still publishes its own failure");
    assert_ne!(new_id, old_id);
    assert_eq!(transport.run_status(new_id), "completed");
}

#[test]
fn external_push_cleanup_retry_keeps_the_old_head_binding() {
    let old_head = "a".repeat(40);
    let new_head = "c".repeat(40);
    let old_legacy = legacy_check_external_id(5, 7, &old_head);
    let new_external = check_external_id(5, 7, 2, &new_head);

    let mut context = historical_context();
    context.check_runs.insert(old_legacy.clone(), 42);
    let transport = UpgradeCheckTransport::new();
    transport.insert_run(42, &old_head, &old_legacy, "in_progress", None);
    transport.fail_next_patch();
    let session = upgrade_session(transport.clone());
    let command = upgrade_publish_command_retiring(
        2,
        &new_head,
        CheckState::Failure,
        "Head moved from the tested commit",
        Some(&old_head),
    );

    assert!(matches!(
        run_upgraded(&session, &command, &mut context),
        CommandExecution::Retry(_)
    ));
    let new_id = *context
        .check_runs
        .get(&new_external)
        .expect("the current-head failure is already published");
    assert_eq!(transport.run_status(new_id), "completed");
    assert_eq!(transport.run_status(42), "in_progress");
    assert!(context.check_runs.contains_key(&old_legacy));

    assert_eq!(
        run_upgraded(&session, &command, &mut context),
        CommandExecution::Settle(CommandOutcome::Completed)
    );
    assert_eq!(transport.run_status(42), "completed");
    assert_eq!(transport.run_conclusion(42).as_deref(), Some("failure"));
    assert!(!context.check_runs.contains_key(&old_legacy));
}

#[test]
fn later_publication_retires_a_same_head_orphan_with_the_published_conclusion() {
    let head = "b".repeat(40);
    let legacy = legacy_check_external_id(5, 7, &head);
    let new = check_external_id(5, 7, 2, &head);

    // The broken v0.2.2 path had already created its successor check and left
    // the old pre-attempt run in progress. A later publication of the same
    // attempt must retire that exact orphan without rewriting completed history.
    let mut context = historical_context();
    context.check_runs.insert(legacy.clone(), 1);
    context.check_runs.insert(new.clone(), 2);
    let transport = UpgradeCheckTransport::new();
    transport.insert_run(1, &head, &legacy, "in_progress", None);
    transport.insert_run(2, &head, &new, "completed", Some("success"));
    let session = upgrade_session(transport.clone());

    assert_eq!(
        run_upgraded(
            &session,
            &upgrade_publish_command(2, &head, CheckState::Success, "Merged as 0123456789abcdef"),
            &mut context,
        ),
        CommandExecution::Settle(CommandOutcome::Completed)
    );

    assert_eq!(transport.run_status(1), "completed");
    assert_eq!(transport.run_conclusion(1).as_deref(), Some("success"));
    assert_eq!(transport.run_status(2), "completed");
    assert!(!context.check_runs.contains_key(&legacy));
    assert_eq!(context.check_runs.get(&new), Some(&2));
}

#[test]
fn completed_pre_attempt_check_is_not_adopted_or_rewritten() {
    let head = "b".repeat(40);
    let legacy = legacy_check_external_id(5, 7, &head);
    let new = check_external_id(5, 7, 2, &head);

    let mut context = historical_context();
    let transport = UpgradeCheckTransport::new();
    transport.insert_run(42, &head, &legacy, "completed", Some("success"));
    let session = upgrade_session(transport.clone());

    assert_eq!(
        run_upgraded(
            &session,
            &upgrade_publish_command(
                2,
                &head,
                CheckState::Validating,
                "Validating merge candidate"
            ),
            &mut context,
        ),
        CommandExecution::Settle(CommandOutcome::Completed)
    );

    assert_eq!(transport.run_status(42), "completed");
    assert_eq!(transport.run_conclusion(42).as_deref(), Some("success"));
    let new_id = *context
        .check_runs
        .get(&new)
        .expect("the requeue gets its own attempt");
    assert_ne!(new_id, 42);
    let requests = transport.requests();
    assert!(
        !requests
            .iter()
            .any(|request| request.method == Method::Patch
                && request.url.ends_with("/check-runs/42")),
        "completed history is never PATCHed"
    );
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

struct RecordedRequest {
    method: Method,
    url: String,
    body: Option<Vec<u8>>,
}

#[derive(Clone)]
struct UpgradeCheckTransport {
    runs: Rc<RefCell<BTreeMap<u64, serde_json::Value>>>,
    requests: Rc<RefCell<Vec<RecordedRequest>>>,
    fail_next_patch: Rc<Cell<bool>>,
}

impl UpgradeCheckTransport {
    fn new() -> Self {
        Self {
            runs: Rc::new(RefCell::new(BTreeMap::new())),
            requests: Rc::new(RefCell::new(Vec::new())),
            fail_next_patch: Rc::new(Cell::new(false)),
        }
    }

    fn fail_next_patch(&self) {
        self.fail_next_patch.set(true);
    }

    fn insert_run(
        &self,
        id: u64,
        head_sha: &str,
        external_id: &str,
        status: &str,
        conclusion: Option<&str>,
    ) {
        let mut run = serde_json::json!({
            "id": id,
            "name": "mergespan",
            "head_sha": head_sha,
            "external_id": external_id,
            "status": status,
            "app": {"id": 5, "slug": "mergespan"}
        });
        if let Some(conclusion) = conclusion {
            run["conclusion"] = serde_json::json!(conclusion);
        }
        self.runs.borrow_mut().insert(id, run);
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

    fn run_head(&self, id: u64) -> String {
        self.runs.borrow()[&id]["head_sha"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        std::mem::take(&mut *self.requests.borrow_mut())
    }

    fn check_run_id(url: &str) -> Option<u64> {
        url.rsplit('/').next()?.parse().ok()
    }
}

impl Transport for UpgradeCheckTransport {
    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
        self.requests.borrow_mut().push(RecordedRequest {
            method: request.method,
            url: request.url.clone(),
            body: request.body.clone(),
        });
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
                if self.fail_next_patch.replace(false) {
                    return Err(TransportError::new("patch response lost"));
                }
                let id = Self::check_run_id(url).expect("check run id");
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
