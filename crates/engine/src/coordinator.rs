//! Durable queue coordinator for one repository Durable Object.
//!
//! # Layering
//!
//! * [`mergespan_core`] is the pure reducer. Input is an authoritative
//!   observation or a settled command; output is the next state plus
//!   [`mergespan_core::Command`]s.
//! * [`crate::queue_api`] executes exactly one core command per call and
//!   returns [`CommandExecution`]. It owns GitHub HTTP, installation tokens,
//!   intent checks and read-before-write recovery. It owns no storage, clock or
//!   alarm.
//! * This module owns the durable queue: configuration, core state, the
//!   per-command outbox, observation cursors, hint scheduling, reconciliation
//!   and the next-alarm calculation. It performs no I/O, so it is synchronous,
//!   natively testable and compiles for wasm.
//! * The Durable Object owns SQLite, the alarm, webhook delivery-ID
//!   deduplication and auth/repository routing. Tokens, installation IDs and
//!   raw webhook payloads never enter this state.
//!
//! # The one integration loop
//!
//! ```text
//! // webhook (deduplicated transactionally by the platform, hint only)
//! coordinator.on_webhook_hint(now, hint);
//! save(coordinator.encode());
//! set_alarm(coordinator.next_alarm_at_ms(now));
//!
//! // alarm
//! while let Some(work) = coordinator.on_alarm(now) {
//!     // 1. Persist BEFORE any network call. This is the inflight mark.
//!     save(coordinator.encode());
//!     set_alarm(work.backstop_at_ms);
//!
//!     // 2. For every command, persist the intent before executing.
//!     if let WorkOp::Command(command) = &work.op {
//!         queue.record_intent(command, coordinator.session_mut())?;
//!         save(coordinator.encode());
//!     }
//!
//!     // 3. Serial network step.
//!     let result = match &work.op {
//!         WorkOp::Command(command) => WorkResult::Command(
//!             queue.execute_guarded(auth, command, work.seq, coordinator.session_mut(),
//!                 work.recovery, checkpoint_squash_handoff)
//!                 .await
//!                 .map_err(|error| error.to_string()),
//!         ),
//!         WorkOp::ObservePullRequest { number } => WorkResult::PullRequest(
//!             fetch_pull(queue, auth, *number, work.seq).await,
//!         ),
//!         WorkOp::ObserveQueue => WorkResult::Queue(
//!             queue.observe_queue(auth, work.seq, HeadActor::Unknown)
//!                 .await
//!                 .map_err(|error| error.to_string()),
//!         ),
//!     };
//!
//!     // 4. Mirror any durable squash handoff, then apply and persist the result.
//!     coordinator.apply_work(now, work.key, result)?;
//!     save(coordinator.encode());
//! }
//! set_alarm(coordinator.next_alarm_at_ms(now));
//! ```
//!
//! *`fetch_pull` maps a GitHub 404 to [`PullRequestFetch::Gone`]; every other
//! error becomes [`PullRequestFetch::Failed`].*
//!
//! No SQL transaction is held across an `await`, because persistence is one
//! synchronous state-document write on either side of each network step.
//!
//! # Failure model
//!
//! * Ordinary mutating commands start in [`OutboxPhase::Sending`]. A mutation that returns
//!   [`CommandExecution::Retry`] moves to [`OutboxPhase::Ambiguous`]; the next
//!   attempt is issued as [`OutboxPhase::Recovering`] and [`Work::recovery`] is
//!   true. `queue_api` starts every candidate, merge and cleanup execution with
//!   fresh reads (branch ref, pull request, base head, exact candidate commit
//!   and tree). Squash preflight is instead [`OutboxPhase::Reading`]. The handoff
//!   callback fences persisted PR hints and checkpoints `Sending` immediately
//!   before the PUT. After that checkpoint, squash recovery cannot repeat the PUT.
//! * A read command is marked [`OutboxPhase::Reading`] before execution and may
//!   be replayed blindly after a crash; observations carry monotonically
//!   increasing cursors, so the core discards anything stale.
//! * [`CommandExecution::Blocked`] and fatal adapter errors pause the queue for
//!   critical commands (candidate creation, merge, cleanup, label removal).
//!   The command stays in the outbox until an operator calls
//!   [`Coordinator::resume`].
//! * `Blocked` is **not** a pause for check reads: a fresh candidate often has
//!   no complete Actions suite yet. Read commands retry with backoff and the
//!   core's validation timeout remains the fail-closed bound.
//! * Every retry has its own attempts counter, exponential backoff and
//!   next-attempt time. A backed-off entry never blocks another entry.
//! * While a merge is unresolved, reconciliation is suspended so a generic PR
//!   snapshot cannot end the candidate before post-merge parent/tree
//!   reconciliation has run.
//!
//! # Configuration
//!
//! The platform reads `.github/mergespan.toml` at the exact base commit and
//! calls [`Coordinator::on_config`]. A change while a candidate is active is
//! deferred; the old configuration stays effective (and the platform must keep
//! the matching [`crate::queue_api::QueueSession`]) until the candidate ends.
//! Then [`Coordinator::apply_pending_config`] returns the configuration to
//! install and the platform rebuilds its session before the next alarm work.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use mergespan_core::{
    reduce, Action, Command, CommandId, CommandOutcome, CommandSettlement, Config, Event,
    Generation, PrNumber, PrState, PullRequestObservation, Seq, Sha, State,
};
use serde::{Deserialize, Serialize};

use crate::queue_api::{refusal_key, CommandExecution, SessionContext, SquashCheckpoint};

/// Current persisted-state schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// How often a validating candidate's checks are re-read while idle.
pub const ACTIVE_CHECK_POLL_MS: u64 = 30_000;

/// How often the full labelled set is reconciled when nothing is dirty.
pub const FULL_RECONCILE_MS: u64 = 60_000;

/// Alarm backstop the platform must arm before every network call.
pub const INFLIGHT_BACKSTOP_MS: u64 = 60_000;

/// Attempts after which a critical mutation becomes a fail-closed pause, a
/// display-only command is dropped, and a read keeps retrying until timeout.
pub const MAX_ATTEMPTS: u32 = 8;

/// Reserved command-id range for coordinator-generated check polls. Core
/// command IDs start at 1 and cannot reach this range in practice.
pub const SYNTHETIC_COMMAND_ID_BASE: CommandId = 1 << 62;

const BACKOFF_BASE_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 60_000;
const RECONCILE_RETRY_MS: u64 = 5_000;

/// Observation/reconcile generation. Distinct from the core's candidate
/// generation, which fences queue attempts.
pub type PlanGeneration = u64;

// ---------------------------------------------------------------------------
// Persisted state
// ---------------------------------------------------------------------------

/// Everything the Durable Object must persist. Serialize it as one value in
/// the same synchronous SQLite transaction as the alarm decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorState {
    pub schema: u32,
    /// `owner/repo`. Credentials and installation routing stay in the gateway.
    pub repo: String,
    /// Effective queue configuration. Kept equal to `core.config`.
    pub config: Config,
    /// Exact commit the configuration was read from, when known.
    #[serde(default)]
    pub config_sha: Option<Sha>,
    /// Update seen while a candidate was active.
    #[serde(default)]
    pub pending_config: Option<PendingConfig>,
    /// Configuration captured for the active candidate.
    #[serde(default)]
    pub active_environment: Option<ActiveEnvironment>,
    /// Pure queue state.
    pub core: State,
    /// Exactly the `SessionContext` `queue_api` requires. Persist it with the
    /// command, before and after every execution.
    #[serde(default)]
    pub session: SessionContext,
    /// One entry per core command, plus coordinator scheduling metadata.
    #[serde(default)]
    pub outbox: BTreeMap<CommandId, OutboxEntry>,
    /// Monotonically increasing observation cursor.
    #[serde(default)]
    pub next_seq: Seq,
    /// Allocator for synthetic check-poll command IDs.
    #[serde(default)]
    pub next_read_id: CommandId,
    /// Pull requests dirtied by a webhook hint and awaiting an API read.
    #[serde(default)]
    pub hints: BTreeMap<PrNumber, Hint>,
    /// Check polling schedule for the active candidate.
    #[serde(default)]
    pub active_poll: Option<ActivePoll>,
    /// In-progress full reconciliation.
    #[serde(default)]
    pub reconcile: Option<ReconcilePlan>,
    /// When the next full reconciliation is due. `0` means "first alarm".
    #[serde(default)]
    pub next_reconcile_at_ms: u64,
    #[serde(default)]
    pub last_reconcile_ms: Option<u64>,
    #[serde(default)]
    pub reconcile_attempts: u32,
    #[serde(default)]
    pub next_plan_generation: PlanGeneration,
    /// Fail-closed stop. Set only by a critical command or fatal adapter error.
    #[serde(default)]
    pub blocked: Option<BlockedState>,
}

/// Configuration update deferred until the active candidate ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingConfig {
    pub config: Config,
    pub config_sha: Option<Sha>,
    pub requested_at_ms: u64,
}

/// Configuration identity captured when the active candidate started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveEnvironment {
    pub generation: Generation,
    pub config_sha: Option<Sha>,
}

/// One durable command and its delivery state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub command: Command,
    pub phase: OutboxPhase,
    /// Incremented before every network attempt, including a crashed one.
    pub attempts: u32,
    pub next_attempt_at_ms: u64,
    #[serde(default)]
    pub last_attempt_at_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

impl OutboxEntry {
    fn ready(command: Command) -> Self {
        Self {
            command,
            phase: OutboxPhase::Ready,
            attempts: 0,
            next_attempt_at_ms: 0,
            last_attempt_at_ms: None,
            last_error: None,
        }
    }
}

/// Delivery state of one outbox command.
///
/// `Sending` is persisted before a mutation starts (after squash preflight). Because a Durable Object
/// never runs two alarm callbacks concurrently, observing `Sending` at the
/// start of a later alarm means the previous result is unknown. The coordinator
/// then moves to `Ambiguous` and issues the read-first recovery replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxPhase {
    /// Ready at `next_attempt_at_ms`.
    Ready,
    /// A mutation was persisted; its result is not yet applied.
    Sending,
    /// A mutation returned a non-definitive result, or a crash interrupted
    /// one. The next step is a read-first recovery replay.
    Ambiguous,
    /// Read-first recovery replay in flight (or to be reissued after a crash).
    Recovering,
    /// A read command was persisted; a crash may repeat it safely.
    Reading,
    /// Fail-closed pause. No work until [`Coordinator::resume`].
    Blocked,
}

/// A webhook hint awaiting a read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hint {
    pub attempts: u32,
    pub next_attempt_at_ms: u64,
    pub in_flight: bool,
}

/// Polling schedule for the active candidate's checks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivePoll {
    pub generation: Generation,
    pub attempts: u32,
    pub next_at_ms: u64,
    pub in_flight: bool,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Full reconciliation. All steps are reads, so a crash resumes safely.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum ReconcilePlan {
    Listing {
        generation: PlanGeneration,
        started_at_ms: u64,
    },
    Fetching {
        generation: PlanGeneration,
        /// Tracked open pull requests that disappeared from the labelled list.
        pending: Vec<PrNumber>,
        cursor: usize,
        failed: bool,
        started_at_ms: u64,
    },
}

/// Fail-closed pause metadata surfaced to logs and the operator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedState {
    pub pr: Option<PrNumber>,
    pub command_id: Option<CommandId>,
    pub message: String,
    pub at_ms: u64,
}

// ---------------------------------------------------------------------------
// Hints
// ---------------------------------------------------------------------------

/// A verified, deduplicated webhook's useful content. The payload's labels,
/// heads and draft flags are deliberately absent: the coordinator must read
/// current state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookHint {
    PullRequest {
        number: PrNumber,
    },
    Checks {
        head_sha: Sha,
    },
    /// Base branch or queue branch moved; rediscover promptly.
    Reconcile,
    Ignored,
}

/// Coalesced signals in the durable ingress checkpoint. Keep the serialized
/// shape stable across deployments.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum Signal {
    Pull(PrNumber),
    Checks(Sha),
    Reconcile,
}

// ---------------------------------------------------------------------------
// Work yielded to the platform
// ---------------------------------------------------------------------------

/// One serialized side effect. Correlate the result with [`Work::key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Work {
    pub key: WorkKey,
    /// Pass to `queue_api::execute` / `observe_*` unchanged.
    pub seq: Seq,
    pub op: WorkOp,
    /// True when this is the read-first replay of an ambiguous mutation.
    pub recovery: bool,
    /// Persist state and arm an alarm for this instant before the network call.
    pub backstop_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkKey {
    Command(CommandId),
    Hint(PrNumber),
    Poll {
        generation: Generation,
    },
    ListQueue {
        generation: PlanGeneration,
    },
    ReconcilePull {
        plan: PlanGeneration,
        number: PrNumber,
    },
}

/// The platform executes exactly one of these per alarm step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkOp {
    /// `queue_api::QueueSession::execute` after `record_intent`.
    Command(Command),
    /// `queue_api::QueueSession::observe_pull_request` (404 maps to `Gone`).
    ObservePullRequest { number: PrNumber },
    /// `queue_api::QueueSession::observe_queue`.
    ObserveQueue,
}

/// Result of one [`Work`]. The platform maps adapter errors to `String`; no
/// credential or response body may be included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkResult {
    Command(Result<CommandExecution, String>),
    PullRequest(PullRequestFetch),
    Queue(Result<Vec<PullRequestObservation>, String>),
}

/// One pull request read, with disappearance separated from transport errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullRequestFetch {
    Found(PullRequestObservation),
    /// GitHub returned 404. Treated as closed/disappeared.
    Gone,
    Failed(String),
}

// ---------------------------------------------------------------------------
// Configuration results
// ---------------------------------------------------------------------------

/// Outcome of offering a freshly read configuration to the coordinator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigUpdate {
    /// Effective now; the platform should rebuild its `QueueSession`.
    Applied,
    /// A candidate is active; the platform must keep the old session until
    /// [`Coordinator::apply_pending_config`] returns the new one.
    Deferred,
}

/// Configuration that just became effective.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedConfig {
    pub config: Config,
    pub config_sha: Option<Sha>,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateError {
    Schema { found: u32, expected: u32 },
    EmptyRepo,
    Config(String),
}

impl fmt::Display for StateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Schema { found, expected } => write!(
                formatter,
                "unsupported coordinator schema {found} (expected {expected})"
            ),
            Self::EmptyRepo => formatter.write_str("coordinator repository name is empty"),
            Self::Config(message) => write!(formatter, "invalid queue configuration: {message}"),
        }
    }
}

impl std::error::Error for StateError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadError {
    Json(String),
    State(StateError),
}

impl fmt::Display for LoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(message) => write!(formatter, "invalid coordinator JSON: {message}"),
            Self::State(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for LoadError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyError {
    UnknownWork,
    StaleWork,
    ResultMismatch,
}

impl fmt::Display for ApplyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownWork => formatter.write_str("work is no longer pending"),
            Self::StaleWork => formatter.write_str("work belongs to an older generation or plan"),
            Self::ResultMismatch => formatter.write_str("work result does not match the request"),
        }
    }
}

impl std::error::Error for ApplyError {}

// ---------------------------------------------------------------------------
// Coordinator
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coordinator {
    state: CoordinatorState,
}

impl Coordinator {
    /// Create a coordinator for a repository with no persisted state.
    ///
    /// `config` must have been parsed and validated with
    /// [`Config::from_toml`]; `config_sha` is the exact base commit it was read
    /// from. The first alarm performs a discovery reconciliation.
    pub fn new(repo: impl Into<String>, config: Config, config_sha: Option<Sha>) -> Self {
        let repo = repo.into();
        let core = State::new(config.clone());
        Self {
            state: CoordinatorState {
                schema: SCHEMA_VERSION,
                repo,
                config,
                config_sha,
                pending_config: None,
                active_environment: None,
                core,
                session: SessionContext::default(),
                outbox: BTreeMap::new(),
                next_seq: 0,
                next_read_id: SYNTHETIC_COMMAND_ID_BASE,
                hints: BTreeMap::new(),
                active_poll: None,
                reconcile: None,
                next_reconcile_at_ms: 0,
                last_reconcile_ms: None,
                reconcile_attempts: 0,
                next_plan_generation: 0,
                blocked: None,
            },
        }
    }

    /// Restore persisted state, validating and repairing invariants.
    pub fn from_state(mut state: CoordinatorState) -> Result<Self, StateError> {
        if state.schema != SCHEMA_VERSION {
            return Err(StateError::Schema {
                found: state.schema,
                expected: SCHEMA_VERSION,
            });
        }
        if state.repo.trim().is_empty() {
            return Err(StateError::EmptyRepo);
        }
        state
            .config
            .validate()
            .map_err(|error| StateError::Config(error.to_string()))?;
        // The effective configuration is authoritative.
        state.core.config = state.config.clone();

        // Old checkpoints called even an unissued squash `Merging`. Only
        // provably unissued legacy work may be returned to preflight.
        if let Some(active) = &mut state.core.active {
            if let mergespan_core::CandidatePhase::Merging { command_id } = active.phase {
                if state
                    .outbox
                    .get(&command_id)
                    .is_some_and(|entry| entry.phase == OutboxPhase::Ready && entry.attempts == 0)
                    && state
                        .session
                        .merges
                        .get(&command_id)
                        .is_none_or(|intent| intent.accepted_sha.is_none())
                {
                    active.phase = mergespan_core::CandidatePhase::PreparingMerge { command_id };
                }
            }
        }

        let mut max_seq = 0u64;
        for record in state.core.pull_requests.values() {
            max_seq = max_seq.max(record.last_seq);
        }
        if let Some(active) = &state.core.active {
            max_seq = max_seq.max(active.checks_seq);
        }
        state.next_seq = state
            .next_seq
            .max(max_seq)
            .max(state.core.pruned_observations_through.unwrap_or_default());
        state.next_read_id = state.next_read_id.max(SYNTHETIC_COMMAND_ID_BASE);

        Ok(Self { state })
    }

    /// Serialize the complete state for one synchronous SQLite write.
    pub fn encode(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.state)
    }

    /// Decode state written by [`Self::encode`].
    pub fn decode(source: &str) -> Result<Self, LoadError> {
        let state: CoordinatorState =
            serde_json::from_str(source).map_err(|error| LoadError::Json(error.to_string()))?;
        Self::from_state(state).map_err(LoadError::State)
    }

    pub fn state(&self) -> &CoordinatorState {
        &self.state
    }

    pub fn repo(&self) -> &str {
        &self.state.repo
    }

    pub fn is_blocked(&self) -> bool {
        self.state.blocked.is_some()
    }

    pub fn blocked(&self) -> Option<&BlockedState> {
        self.state.blocked.as_ref()
    }

    /// The `SessionContext` the platform must pass to
    /// `QueueSession::record_intent` and `QueueSession::execute`. Mutating it
    /// is only valid for those calls; persist immediately afterwards.
    pub fn session(&self) -> &SessionContext {
        &self.state.session
    }

    pub fn session_mut(&mut self) -> &mut SessionContext {
        &mut self.state.session
    }

    /// Fence the exact issued work. Ingress can veto a write, but must not
    /// prevent recording what has already happened to that write.
    pub fn checkpoint_squash(
        &mut self,
        id: CommandId,
        seq: Seq,
        stage: SquashCheckpoint,
        pending: &BTreeSet<Signal>,
        context: &SessionContext,
    ) -> bool {
        let Some(entry) = self.state.outbox.get(&id) else {
            return false;
        };
        if self.state.next_seq != seq
            || self.is_blocked()
            || !matches!(entry.command.action, Action::MergePullRequest { .. })
            || !self.command_is_relevant(&entry.command)
        {
            return false;
        }
        let command = &entry.command;
        let key = refusal_key(command.pr, command.generation);
        let Some(intent) = self.state.session.merges.get_mut(&id) else {
            return false;
        };
        match stage {
            SquashCheckpoint::Refused if entry.phase == OutboxPhase::Sending => {
                let Some(refusal) = context
                    .squash_refusals
                    .get(&key)
                    .filter(|refusal| refusal.command_id == Some(id))
                else {
                    return false;
                };
                if !intent.gate_may_be_green
                    || intent.deadline_skipped_put
                    || intent.accepted_sha.is_some()
                {
                    return false;
                }
                let command = command.clone();
                self.state
                    .session
                    .record_squash_refusal(&command, refusal.message.clone());
                return true;
            }
            SquashCheckpoint::DeadlineSkippedPut
                if matches!(entry.phase, OutboxPhase::Sending | OutboxPhase::Reading) =>
            {
                if !intent.gate_may_be_green
                    || intent.accepted_sha.is_some()
                    || self
                        .state
                        .session
                        .squash_refusals
                        .get(&key)
                        .is_some_and(|refusal| refusal.command_id == Some(id))
                    || !context
                        .merges
                        .get(&id)
                        .is_some_and(|current| current.deadline_skipped_put)
                {
                    return false;
                }
                intent.deadline_skipped_put = true;
                return true;
            }
            SquashCheckpoint::Gate | SquashCheckpoint::Handoff => {}
            _ => return false,
        }
        if !self.state.hints.is_empty()
            || pending.iter().any(|signal| match signal {
                Signal::Pull(_) => true,
                Signal::Checks(sha) => sha == &intent.candidate_sha,
                Signal::Reconcile => false,
            })
        {
            return false;
        }
        match stage {
            SquashCheckpoint::Gate => {
                if intent.gate_may_be_green
                    || intent.deadline_skipped_put
                    || !matches!(&self.state.core.active,
                    Some(active) if active.phase == (mergespan_core::CandidatePhase::PreparingMerge { command_id: id }))
                    || !self
                        .state
                        .outbox
                        .get(&id)
                        .is_some_and(|entry| entry.phase == OutboxPhase::Reading)
                {
                    return false;
                }
                intent.gate_may_be_green = true;
                true
            }
            SquashCheckpoint::Handoff => {
                if !intent.gate_may_be_green
                    || intent.deadline_skipped_put
                    || !self.mark_squash_sent(id)
                {
                    return false;
                }
                if let Some(refusal) = self.state.session.squash_refusals.get_mut(&key) {
                    refusal.command_id = None;
                }
                true
            }
            _ => unreachable!("post-write evidence handled above"),
        }
    }

    /// Advance the same state that is checkpointed immediately before the PUT.
    pub fn mark_squash_sent(&mut self, id: CommandId) -> bool {
        let Some(entry) = self.state.outbox.get_mut(&id) else {
            return false;
        };
        if !self.state.hints.is_empty()
            || entry.phase != OutboxPhase::Reading
            || !matches!(entry.command.action, Action::MergePullRequest { .. })
            || !self.state.core.mark_squash_sent(id)
        {
            return false;
        }
        entry.phase = OutboxPhase::Sending;
        true
    }

    /// Record a verified, deduplicated webhook hint. No network, no
    /// authoritative state change.
    pub fn on_webhook_hint(&mut self, now_ms: u64, hint: WebhookHint) {
        match hint {
            WebhookHint::PullRequest { number } => {
                let entry = self.state.hints.entry(number).or_insert_with(|| Hint {
                    attempts: 0,
                    next_attempt_at_ms: now_ms,
                    in_flight: false,
                });
                if !entry.in_flight {
                    entry.next_attempt_at_ms = entry.next_attempt_at_ms.min(now_ms);
                }
            }
            WebhookHint::Checks { head_sha } => {
                let candidate = self
                    .state
                    .core
                    .active
                    .as_ref()
                    .and_then(|active| active.candidate_sha.clone());
                let Some(candidate) = candidate else {
                    return;
                };
                if candidate != head_sha {
                    return;
                }
                let generation = self
                    .state
                    .core
                    .active
                    .as_ref()
                    .map(|active| active.generation)
                    .unwrap_or_default();
                match self.state.active_poll.as_mut() {
                    Some(poll) if poll.generation == generation => {
                        if !poll.in_flight {
                            poll.next_at_ms = now_ms;
                        }
                    }
                    _ => {
                        self.state.active_poll = Some(ActivePoll {
                            generation,
                            attempts: 0,
                            next_at_ms: now_ms,
                            in_flight: false,
                            last_error: None,
                        });
                    }
                }
            }
            WebhookHint::Reconcile => {
                self.state.next_reconcile_at_ms = now_ms;
            }
            WebhookHint::Ignored => {}
        }
    }

    /// Offer a freshly read configuration.
    pub fn on_config(
        &mut self,
        now_ms: u64,
        config: Config,
        source_sha: Option<Sha>,
    ) -> Result<ConfigUpdate, StateError> {
        config
            .validate()
            .map_err(|error| StateError::Config(error.to_string()))?;

        if config == self.state.config {
            self.state.config_sha = source_sha;
            self.state.pending_config = None;
            return Ok(ConfigUpdate::Applied);
        }

        if self.state.core.active.is_some() {
            self.state.pending_config = Some(PendingConfig {
                config,
                config_sha: source_sha,
                requested_at_ms: now_ms,
            });
            return Ok(ConfigUpdate::Deferred);
        }

        self.install_config(now_ms, config, source_sha);
        Ok(ConfigUpdate::Applied)
    }

    /// Apply a deferred configuration once no candidate is active. The platform
    /// must rebuild its `QueueSession` with the returned configuration before
    /// asking for more work.
    pub fn apply_pending_config(&mut self, now_ms: u64) -> Option<AppliedConfig> {
        if self.state.core.active.is_some() {
            return None;
        }
        let pending = self.state.pending_config.take()?;
        self.install_config(now_ms, pending.config, pending.config_sha);
        Some(AppliedConfig {
            config: self.state.config.clone(),
            config_sha: self.state.config_sha.clone(),
        })
    }

    /// Operator action after investigating a fail-closed pause.
    pub fn resume(&mut self, now_ms: u64) {
        self.state.blocked = None;
        self.state.core.paused = None;
        self.state.reconcile_attempts = 0;
        let merge_pr = self.unresolved_merge_pr();
        for entry in self.state.outbox.values_mut() {
            if entry.phase == OutboxPhase::Blocked {
                entry.phase = if matches!(entry.command.action, Action::MergePullRequest { .. })
                    && merge_pr == Some(entry.command.pr)
                {
                    OutboxPhase::Ambiguous
                } else {
                    OutboxPhase::Ready
                };
                entry.next_attempt_at_ms = now_ms;
                entry.attempts = 0;
                entry.last_error = None;
            }
        }
    }

    /// Produce at most one serial side effect. This is the only entry point
    /// that may lead to a GitHub call.
    pub fn on_alarm(&mut self, now_ms: u64) -> Option<Work> {
        if self.state.blocked.is_some() {
            return None;
        }
        // Revoke and reconcile a skipped PUT before a timer or hint can
        // discard its attempt, even if the gate has already been revoked.
        if let Some(id) = self.unsent_squash_recovery() {
            return self.advance_outbox(id, now_ms);
        }

        // A deferred configuration is installed only at a slice boundary.
        // Returning no work here lets the platform rebuild its QueueSession
        // from the new persisted configuration before executing anything.
        if self.state.core.active.is_none()
            && self.state.pending_config.is_some()
            && self.apply_pending_config(now_ms).is_some()
        {
            return None;
        }

        // Timeout handling lives in the core. Applying the timer on every wake
        // also lets a new configuration pump waiting pull requests.
        self.apply_core_event(Event::Timer { now_ms });
        self.prune_outbox();
        self.compact_history();
        self.sync_active_environment(now_ms);

        if let Some(work) = self.next_outbox_work(now_ms) {
            return Some(work);
        }
        if let Some(work) = self.next_hint_work(now_ms) {
            return Some(work);
        }
        if let Some(work) = self.next_poll_work(now_ms) {
            return Some(work);
        }
        self.next_reconcile_work(now_ms)
    }

    /// Earliest instant at which [`Self::on_alarm`] should run again.
    ///
    /// `None` while fail-closed blocked: only an operator resume or a new
    /// deployment should wake the queue.
    pub fn next_alarm_at_ms(&self, now_ms: u64) -> Option<u64> {
        if self.state.blocked.is_some() {
            return None;
        }
        if let Some(id) = self.unsent_squash_recovery() {
            let entry = self.state.outbox.get(&id)?;
            return Some(entry.next_attempt_at_ms.max(now_ms));
        }

        let merge_pr = self.unresolved_merge_pr();
        let mut next: Option<u64> = if merge_pr.is_some() {
            // Reconciliation must not mask verification after a squash handoff.
            None
        } else {
            Some(self.state.next_reconcile_at_ms)
        };

        for entry in self.state.outbox.values() {
            if !self.command_is_relevant(&entry.command) || self.hints_before_squash(&entry.command)
            {
                continue;
            }
            let at = match entry.phase {
                OutboxPhase::Ready => entry.next_attempt_at_ms,
                // A durable ambiguity waits out its backoff; an interrupted
                // attempt resumes immediately.
                OutboxPhase::Ambiguous => entry.next_attempt_at_ms,
                OutboxPhase::Sending | OutboxPhase::Recovering | OutboxPhase::Reading => now_ms,
                OutboxPhase::Blocked => continue,
            };
            next = Some(next.map_or(at, |current| current.min(at)));
        }

        for (number, hint) in &self.state.hints {
            if Some(*number) == merge_pr {
                // The merge recovery owns this PR until it settles.
                continue;
            }
            let at = if hint.in_flight {
                now_ms
            } else {
                hint.next_attempt_at_ms
            };
            next = Some(next.map_or(at, |current| current.min(at)));
        }

        if let Some(poll) = &self.state.active_poll {
            if self.poll_matches_active(poll.generation) {
                let at = if poll.in_flight {
                    now_ms
                } else {
                    poll.next_at_ms
                };
                next = Some(next.map_or(at, |current| current.min(at)));
            }
        }

        if let Some(active) = &self.state.core.active {
            if matches!(
                active.phase,
                mergespan_core::CandidatePhase::Validating
                    | mergespan_core::CandidatePhase::Verifying { .. }
                    | mergespan_core::CandidatePhase::PreparingMerge { .. }
            ) {
                if let Some(started_at) = active.validation_started_at_ms {
                    let at = started_at.saturating_add(self.state.config.timeout_ms());
                    next = Some(next.map_or(at, |current| current.min(at)));
                }
            }
        }

        if self.state.reconcile.is_some() && merge_pr.is_none() {
            next = Some(now_ms);
        }

        // While a merge is unresolved and its outbox entry is blocked or
        // already removed, there is deliberately nothing to wake for.
        next.map(|at| at.max(now_ms))
    }

    /// Apply the result of one [`Work`]. Performs no I/O.
    pub fn apply_work(
        &mut self,
        now_ms: u64,
        key: WorkKey,
        result: WorkResult,
    ) -> Result<(), ApplyError> {
        match key {
            WorkKey::Command(id) => self.apply_command_work(now_ms, id, result)?,
            WorkKey::Hint(number) => self.apply_hint_work(now_ms, number, result)?,
            WorkKey::Poll { generation } => self.apply_poll_work(now_ms, generation, result)?,
            WorkKey::ListQueue { generation } => {
                self.apply_list_work(now_ms, generation, result)?
            }
            WorkKey::ReconcilePull { plan, number } => {
                self.apply_reconcile_pull_work(now_ms, plan, number, result)?
            }
        }
        self.prune_outbox();
        self.compact_history();
        self.sync_active_environment(now_ms);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Outbox scheduling
    // -----------------------------------------------------------------------

    fn next_outbox_work(&mut self, now_ms: u64) -> Option<Work> {
        let ids: Vec<CommandId> = self.state.outbox.keys().copied().collect();
        for id in ids {
            if !self.state.outbox.contains_key(&id) {
                continue;
            }
            if let Some(work) = self.advance_outbox(id, now_ms) {
                return Some(work);
            }
        }
        None
    }

    fn advance_outbox(&mut self, id: CommandId, now_ms: u64) -> Option<Work> {
        let entry = self.state.outbox.get(&id)?.clone();
        if !self.command_is_relevant(&entry.command) {
            self.state.outbox.remove(&id);
            return None;
        }
        if self.hints_before_squash(&entry.command) {
            return None;
        }

        match entry.phase {
            OutboxPhase::Sending => {
                // The previous process never applied a result. The command was
                // already persisted; issue a read-first replay. This is the
                // ambiguous-result transition, retained even when the replay
                // is issued in the same alarm.
                if let Some(current) = self.state.outbox.get_mut(&id) {
                    current.phase = OutboxPhase::Ambiguous;
                    current.next_attempt_at_ms = now_ms;
                    current.last_error = Some(
                        "interrupted while sending; probing with a read-first replay".to_owned(),
                    );
                }
                self.issue_command(id, now_ms, true)
            }
            OutboxPhase::Ambiguous => {
                if now_ms < entry.next_attempt_at_ms {
                    return None;
                }
                self.issue_command(id, now_ms, true)
            }
            OutboxPhase::Recovering => self.issue_command(id, now_ms, true),
            OutboxPhase::Reading => self.issue_command(id, now_ms, false),
            OutboxPhase::Blocked => None,
            OutboxPhase::Ready => {
                if now_ms < entry.next_attempt_at_ms {
                    return None;
                }
                let recovery = false;
                self.issue_command(id, now_ms, recovery)
            }
        }
    }

    fn issue_command(&mut self, id: CommandId, now_ms: u64, recovery: bool) -> Option<Work> {
        let mut entry = self.state.outbox.get(&id)?.clone();
        let class = action_class(&entry.command.action);
        let deadline = self.squash_validation_deadline(&entry.command);
        if let Action::MergePullRequest {
            validation_deadline_at_ms,
            ..
        } = &mut entry.command.action
        {
            *validation_deadline_at_ms = deadline;
        }
        let phase = if recovery {
            OutboxPhase::Recovering
        } else if class == ActionClass::Read
            || matches!(entry.command.action, Action::MergePullRequest { .. })
        {
            OutboxPhase::Reading
        } else {
            OutboxPhase::Sending
        };
        {
            let entry = self.state.outbox.get_mut(&id)?;
            entry.phase = phase;
            entry.attempts = entry.attempts.saturating_add(1);
            entry.last_attempt_at_ms = Some(now_ms);
            entry.next_attempt_at_ms = now_ms;
        }
        let seq = self.allocate_seq();
        Some(self.work(
            WorkKey::Command(id),
            seq,
            WorkOp::Command(entry.command),
            recovery,
            now_ms,
        ))
    }

    // -----------------------------------------------------------------------
    // Hint reads
    // -----------------------------------------------------------------------

    fn next_hint_work(&mut self, now_ms: u64) -> Option<Work> {
        let blocked = self.unresolved_merge_pr();
        let number = self
            .state
            .hints
            .iter()
            .find(|(number, hint)| {
                Some(**number) != blocked && (hint.in_flight || now_ms >= hint.next_attempt_at_ms)
            })
            .map(|(number, _)| *number)?;

        if let Some(hint) = self.state.hints.get_mut(&number) {
            hint.in_flight = true;
            hint.attempts = hint.attempts.saturating_add(1);
            hint.next_attempt_at_ms = now_ms;
        }
        let seq = self.allocate_seq();
        Some(self.work(
            WorkKey::Hint(number),
            seq,
            WorkOp::ObservePullRequest { number },
            false,
            now_ms,
        ))
    }

    // -----------------------------------------------------------------------
    // Active check polling
    // -----------------------------------------------------------------------

    fn next_poll_work(&mut self, now_ms: u64) -> Option<Work> {
        let Some(active) = self.state.core.active.as_ref() else {
            self.state.active_poll = None;
            return None;
        };
        if !matches!(active.phase, mergespan_core::CandidatePhase::Validating) {
            self.state.active_poll = None;
            return None;
        }
        let candidate_sha = active.candidate_sha.clone()?;
        let generation = active.generation;
        let pr = active.pr;

        let due = match self.state.active_poll.as_mut() {
            Some(poll) if poll.generation == generation => {
                poll.in_flight || now_ms >= poll.next_at_ms
            }
            _ => {
                self.state.active_poll = Some(ActivePoll {
                    generation,
                    attempts: 0,
                    next_at_ms: now_ms,
                    in_flight: false,
                    last_error: None,
                });
                true
            }
        };
        if !due {
            return None;
        }

        // A synthetic command outside the core's ID space drives the read.
        // queue_api validates it against the persisted branch intent and
        // returns Event::ChecksObserved.
        let id = self.state.next_read_id;
        self.state.next_read_id = id.saturating_add(1);
        let command = Command {
            id,
            pr,
            generation,
            action: Action::VerifyCandidateChecks { candidate_sha },
        };
        if let Some(poll) = self.state.active_poll.as_mut() {
            poll.in_flight = true;
            poll.attempts = poll.attempts.saturating_add(1);
            poll.next_at_ms = now_ms;
        }
        let seq = self.allocate_seq();
        Some(self.work(
            WorkKey::Poll { generation },
            seq,
            WorkOp::Command(command),
            false,
            now_ms,
        ))
    }

    // -----------------------------------------------------------------------
    // Reconciliation
    // -----------------------------------------------------------------------

    fn next_reconcile_work(&mut self, now_ms: u64) -> Option<Work> {
        let merge_unresolved = self.unresolved_merge_pr();

        if let Some(plan) = self.state.reconcile.clone() {
            return match plan {
                ReconcilePlan::Listing { generation, .. } => {
                    if merge_unresolved.is_some() {
                        return None;
                    }
                    let seq = self.allocate_seq();
                    Some(self.work(
                        WorkKey::ListQueue { generation },
                        seq,
                        WorkOp::ObserveQueue,
                        false,
                        now_ms,
                    ))
                }
                ReconcilePlan::Fetching {
                    generation,
                    pending,
                    cursor,
                    ..
                } => {
                    let mut next = cursor;
                    let number = loop {
                        match pending.get(next).copied() {
                            Some(number) if Some(number) == merge_unresolved => {
                                next = next.saturating_add(1);
                            }
                            other => break other,
                        }
                    };
                    let Some(number) = number else {
                        self.finish_reconcile(now_ms);
                        return None;
                    };
                    if next != cursor {
                        if let Some(ReconcilePlan::Fetching { cursor, .. }) =
                            self.state.reconcile.as_mut()
                        {
                            *cursor = next;
                        }
                    }
                    let seq = self.allocate_seq();
                    Some(self.work(
                        WorkKey::ReconcilePull {
                            plan: generation,
                            number,
                        },
                        seq,
                        WorkOp::ObservePullRequest { number },
                        false,
                        now_ms,
                    ))
                }
            };
        }

        if merge_unresolved.is_some() || now_ms < self.state.next_reconcile_at_ms {
            return None;
        }

        let generation = self.state.next_plan_generation.saturating_add(1);
        self.state.next_plan_generation = generation;
        self.state.reconcile = Some(ReconcilePlan::Listing {
            generation,
            started_at_ms: now_ms,
        });
        let seq = self.allocate_seq();
        Some(self.work(
            WorkKey::ListQueue { generation },
            seq,
            WorkOp::ObserveQueue,
            false,
            now_ms,
        ))
    }

    fn finish_list(&mut self, now_ms: u64, observations: Vec<PullRequestObservation>) {
        let mut listed = BTreeSet::new();
        for observation in observations {
            listed.insert(observation.number);
            self.apply_observation(observation);
        }

        let blocked = self.unresolved_merge_pr();
        let mut pending = BTreeSet::new();
        for (number, record) in &self.state.core.pull_requests {
            // A tracked PR that disappears from the labelled, open list still
            // needs an authoritative read so close/merge/unlabel is observed.
            let still_tracked = record.state == PrState::Open
                || record.queue.is_some()
                || self
                    .state
                    .core
                    .active
                    .as_ref()
                    .is_some_and(|active| active.pr == *number);
            if still_tracked && !listed.contains(number) && Some(*number) != blocked {
                pending.insert(*number);
            }
        }

        if pending.is_empty() {
            self.state.reconcile = None;
            self.state.last_reconcile_ms = Some(now_ms);
            self.state.reconcile_attempts = 0;
            self.state.next_reconcile_at_ms = now_ms.saturating_add(FULL_RECONCILE_MS);
            return;
        }

        let generation = match self.state.reconcile.as_ref() {
            Some(ReconcilePlan::Listing { generation, .. }) => *generation,
            _ => self.state.next_plan_generation,
        };
        self.state.reconcile = Some(ReconcilePlan::Fetching {
            generation,
            pending: pending.into_iter().collect(),
            cursor: 0,
            failed: false,
            started_at_ms: now_ms,
        });
    }

    fn finish_reconcile(&mut self, now_ms: u64) {
        let failed = matches!(
            self.state.reconcile.as_ref(),
            Some(ReconcilePlan::Fetching { failed: true, .. })
        );
        self.state.reconcile = None;
        self.state.last_reconcile_ms = Some(now_ms);
        self.state.reconcile_attempts = 0;
        let retry_at = if failed {
            now_ms.saturating_add(RECONCILE_RETRY_MS)
        } else {
            now_ms.saturating_add(FULL_RECONCILE_MS)
        };
        self.state.next_reconcile_at_ms = retry_at;
    }

    fn unresolved_merge_pr(&self) -> Option<PrNumber> {
        let active = self.state.core.active.as_ref()?;
        if matches!(active.phase, mergespan_core::CandidatePhase::Merging { .. }) {
            Some(active.pr)
        } else {
            None
        }
    }

    fn hints_before_squash(&self, command: &Command) -> bool {
        !self.state.hints.is_empty()
            && matches!(command.action, Action::MergePullRequest { .. })
            && self.unresolved_merge_pr().is_none()
            && self.unsent_squash_recovery() != Some(command.id)
    }

    fn unsent_squash_recovery(&self) -> Option<CommandId> {
        let mergespan_core::CandidatePhase::PreparingMerge { command_id } =
            self.state.core.active.as_ref()?.phase
        else {
            return None;
        };
        let intent = self.state.session.merges.get(&command_id)?;
        (intent.gate_may_be_green || intent.deadline_skipped_put).then_some(command_id)
    }

    fn squash_validation_deadline(&self, command: &Command) -> Option<u64> {
        let Action::MergePullRequest {
            branch,
            head_sha,
            base_sha,
            candidate_sha,
            candidate_tree_sha,
            validation_deadline_at_ms,
        } = &command.action
        else {
            return None;
        };
        if validation_deadline_at_ms.is_some() {
            return *validation_deadline_at_ms;
        }
        // Legacy actions omitted the deadline. Use the original validation
        // start only if this action still belongs to that exact candidate.
        let active = self.state.core.active.as_ref()?;
        if !self.command_is_relevant(command)
            || active.branch != *branch
            || active.pr_head_sha != *head_sha
            || active.base_sha.as_ref() != Some(base_sha)
            || active.candidate_sha.as_ref() != Some(candidate_sha)
            || active.candidate_tree_sha.as_ref() != Some(candidate_tree_sha)
        {
            return None;
        }
        active
            .validation_started_at_ms
            .map(|start| start.saturating_add(self.state.config.timeout_ms()))
    }

    // -----------------------------------------------------------------------
    // Applying results
    // -----------------------------------------------------------------------

    fn apply_command_work(
        &mut self,
        now_ms: u64,
        id: CommandId,
        result: WorkResult,
    ) -> Result<(), ApplyError> {
        let Some(entry) = self.state.outbox.get(&id).cloned() else {
            return Err(ApplyError::UnknownWork);
        };
        if matches!(entry.phase, OutboxPhase::Ready | OutboxPhase::Blocked) {
            return Err(ApplyError::StaleWork);
        }
        let WorkResult::Command(outcome) = result else {
            return Err(ApplyError::ResultMismatch);
        };

        match outcome {
            Ok(CommandExecution::Settle(settlement)) => {
                self.state.outbox.remove(&id);
                if matches!(entry.command.action, Action::RemoveLabel { .. })
                    && settlement == CommandOutcome::Completed
                {
                    if let Some(record) = self.state.core.pull_requests.get_mut(&entry.command.pr) {
                        record.last_seq = record.last_seq.max(self.state.next_seq);
                    }
                }
                self.apply_core_event(Event::CommandSettled(CommandSettlement {
                    command_id: id,
                    at_ms: now_ms,
                    outcome: settlement,
                }));
                Ok(())
            }
            Ok(CommandExecution::Event(event)) => {
                // Read commands end with an observation. A critical mutation
                // can also receive an observation from queue_api's pre-build
                // validation (for example main moved). Apply it, then make
                // sure the core phase cannot stay wedged on a command that
                // will never be executed again.
                let critical = action_class(&entry.command.action) == ActionClass::CriticalMutation;
                self.apply_event(event);
                if critical && self.command_is_relevant(&entry.command) {
                    self.state.outbox.remove(&id);
                    self.apply_core_event(Event::CommandSettled(CommandSettlement {
                        command_id: id,
                        at_ms: now_ms,
                        outcome: CommandOutcome::Failed {
                            kind: mergespan_core::FailureKind::Stale,
                            message: "pre-build validation changed the pull request".to_owned(),
                        },
                    }));
                } else {
                    self.state.outbox.remove(&id);
                }
                Ok(())
            }
            Ok(CommandExecution::Retry(message)) => {
                self.retry_command(now_ms, id, &entry, message);
                Ok(())
            }
            Ok(CommandExecution::Blocked(message)) => {
                self.handle_blocked(now_ms, id, &entry, message);
                Ok(())
            }
            Err(message) => {
                // `queue_api` returns `Retry` for the GitHub errors it
                // classifies itself, but a few read-before-write paths
                // propagate a transport error. Treat that as an ambiguous
                // attempt and replay read-first, up to the attempt cap.
                self.retry_command(now_ms, id, &entry, message);
                Ok(())
            }
        }
    }

    fn apply_hint_work(
        &mut self,
        now_ms: u64,
        number: PrNumber,
        result: WorkResult,
    ) -> Result<(), ApplyError> {
        if !self.state.hints.contains_key(&number) {
            return Err(ApplyError::UnknownWork);
        }
        let WorkResult::PullRequest(fetch) = result else {
            return Err(ApplyError::ResultMismatch);
        };
        match fetch {
            PullRequestFetch::Found(observation) => {
                if observation.number != number {
                    return Err(ApplyError::ResultMismatch);
                }
                self.state.hints.remove(&number);
                self.apply_observation(observation);
                Ok(())
            }
            PullRequestFetch::Gone => {
                self.state.hints.remove(&number);
                self.observe_gone(number);
                Ok(())
            }
            PullRequestFetch::Failed(_) => {
                let mut drop_hint = false;
                if let Some(hint) = self.state.hints.get_mut(&number) {
                    hint.in_flight = false;
                    // `attempts` was incremented when the read was issued.
                    hint.next_attempt_at_ms = now_ms.saturating_add(backoff_ms(hint.attempts));
                    drop_hint = hint.attempts >= MAX_ATTEMPTS
                        && !self.state.core.active.as_ref().is_some_and(|active| {
                            matches!(
                                active.phase,
                                mergespan_core::CandidatePhase::PreparingMerge { .. }
                            )
                        });
                }
                if drop_hint {
                    // The periodic full reconcile still covers this PR.
                    self.state.hints.remove(&number);
                }
                Ok(())
            }
        }
    }

    fn apply_poll_work(
        &mut self,
        now_ms: u64,
        generation: Generation,
        result: WorkResult,
    ) -> Result<(), ApplyError> {
        let Some(active) = self.state.core.active.as_ref() else {
            return Ok(());
        };
        if active.generation != generation
            || !matches!(active.phase, mergespan_core::CandidatePhase::Validating)
        {
            return Ok(());
        }

        let WorkResult::Command(outcome) = result else {
            return Err(ApplyError::ResultMismatch);
        };
        match outcome {
            Ok(CommandExecution::Event(Event::ChecksObserved(observation))) => {
                if observation.pr != active.pr || observation.generation != generation {
                    return Err(ApplyError::ResultMismatch);
                }
                if let Some(poll) = self.state.active_poll.as_mut() {
                    if poll.generation == generation {
                        poll.in_flight = false;
                        poll.attempts = 0;
                        poll.next_at_ms = now_ms.saturating_add(ACTIVE_CHECK_POLL_MS);
                        poll.last_error = None;
                    }
                }
                self.apply_event(Event::ChecksObserved(observation));
                Ok(())
            }
            Ok(CommandExecution::Retry(message)) | Ok(CommandExecution::Blocked(message)) => {
                self.poll_failed(now_ms, generation, message);
                Ok(())
            }
            Err(message) => {
                self.poll_failed(now_ms, generation, message);
                Ok(())
            }
            Ok(CommandExecution::Settle(_)) | Ok(CommandExecution::Event(_)) => {
                Err(ApplyError::ResultMismatch)
            }
        }
    }

    fn apply_list_work(
        &mut self,
        now_ms: u64,
        generation: PlanGeneration,
        result: WorkResult,
    ) -> Result<(), ApplyError> {
        match self.state.reconcile.as_ref() {
            Some(ReconcilePlan::Listing {
                generation: current,
                ..
            }) if *current == generation => {}
            _ => return Err(ApplyError::StaleWork),
        }

        let WorkResult::Queue(outcome) = result else {
            return Err(ApplyError::ResultMismatch);
        };
        match outcome {
            Ok(observations) => {
                self.finish_list(now_ms, observations);
                Ok(())
            }
            Err(_) => {
                self.state.reconcile = None;
                self.state.reconcile_attempts = self.state.reconcile_attempts.saturating_add(1);
                self.state.next_reconcile_at_ms =
                    now_ms.saturating_add(backoff_ms(self.state.reconcile_attempts));
                Ok(())
            }
        }
    }

    fn apply_reconcile_pull_work(
        &mut self,
        now_ms: u64,
        plan: PlanGeneration,
        number: PrNumber,
        result: WorkResult,
    ) -> Result<(), ApplyError> {
        let Some(ReconcilePlan::Fetching {
            generation,
            pending,
            cursor,
            ..
        }) = self.state.reconcile.clone()
        else {
            return Err(ApplyError::StaleWork);
        };
        if generation != plan || pending.get(cursor).copied() != Some(number) {
            return Err(ApplyError::StaleWork);
        }

        let WorkResult::PullRequest(fetch) = result else {
            return Err(ApplyError::ResultMismatch);
        };
        let failed = match fetch {
            PullRequestFetch::Found(observation) => {
                if observation.number != number {
                    return Err(ApplyError::ResultMismatch);
                }
                self.apply_observation(observation);
                false
            }
            PullRequestFetch::Gone => {
                self.observe_gone(number);
                false
            }
            PullRequestFetch::Failed(_) => true,
        };

        let Some(ReconcilePlan::Fetching {
            cursor,
            failed: any_failed,
            ..
        }) = self.state.reconcile.as_mut()
        else {
            return Err(ApplyError::StaleWork);
        };
        *cursor = cursor.saturating_add(1);
        *any_failed = *any_failed || failed;

        let done = matches!(
            self.state.reconcile.as_ref(),
            Some(ReconcilePlan::Fetching { cursor, pending, .. }) if *cursor >= pending.len()
        );
        if done {
            self.finish_reconcile(now_ms);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Command retry / block policy
    // -----------------------------------------------------------------------

    fn retry_command(&mut self, now_ms: u64, id: CommandId, entry: &OutboxEntry, message: String) {
        match action_class(&entry.command.action) {
            ActionClass::Read => {
                // Reads are safe and the core timeout is the fail-closed bound.
                if let Some(current) = self.state.outbox.get_mut(&id) {
                    current.phase = OutboxPhase::Ready;
                    current.next_attempt_at_ms =
                        now_ms.saturating_add(backoff_ms(current.attempts));
                    current.last_error = Some(message);
                }
            }
            ActionClass::Display => {
                if entry.attempts >= MAX_ATTEMPTS {
                    self.state.outbox.remove(&id);
                } else if let Some(current) = self.state.outbox.get_mut(&id) {
                    current.phase = OutboxPhase::Ready;
                    current.next_attempt_at_ms =
                        now_ms.saturating_add(backoff_ms(current.attempts));
                    current.last_error = Some(message);
                }
            }
            ActionClass::CriticalMutation => {
                let mut next = now_ms.saturating_add(backoff_ms(entry.attempts));
                let mut recovering_known_result = false;
                if matches!(entry.command.action, Action::MergePullRequest { .. }) {
                    let refusal = self
                        .state
                        .session
                        .squash_refusals
                        .get(&refusal_key(entry.command.pr, entry.command.generation))
                        .is_some_and(|refusal| refusal.command_id == Some(id));
                    if let Some(intent) = self.state.session.merges.get(&id) {
                        recovering_known_result = intent.gate_may_be_green
                            && (intent.deadline_skipped_put
                                || refusal
                                || self.unsent_squash_recovery() == Some(id));
                        // Only a definitive refusal can wait past the cap for
                        // its validation deadline. Give it a final read even
                        // if the result of a pre-deadline slice is applied late.
                        if let Some(deadline) = self
                            .squash_validation_deadline(&entry.command)
                            .filter(|deadline| {
                                refusal
                                    && !intent.deadline_skipped_put
                                    && entry
                                        .last_attempt_at_ms
                                        .is_some_and(|start| start < *deadline)
                            })
                        {
                            recovering_known_result = true;
                            next = next.min(deadline.max(now_ms));
                        }
                    }
                }
                if entry.attempts >= MAX_ATTEMPTS && !recovering_known_result {
                    self.block(now_ms, id, &entry.command, message);
                } else if let Some(current) = self.state.outbox.get_mut(&id) {
                    current.phase = if current.phase == OutboxPhase::Reading {
                        OutboxPhase::Ready
                    } else {
                        OutboxPhase::Ambiguous
                    };
                    current.next_attempt_at_ms = next;
                    current.last_error = Some(message);
                }
            }
        }
    }

    fn handle_blocked(&mut self, now_ms: u64, id: CommandId, entry: &OutboxEntry, message: String) {
        match action_class(&entry.command.action) {
            ActionClass::Read => {
                // A fresh candidate commonly has no complete Actions suite.
                // Retrying keeps the core timeout in charge.
                if let Some(current) = self.state.outbox.get_mut(&id) {
                    current.phase = OutboxPhase::Ready;
                    current.next_attempt_at_ms =
                        now_ms.saturating_add(backoff_ms(current.attempts));
                    current.last_error = Some(message);
                }
            }
            ActionClass::Display => {
                self.state.outbox.remove(&id);
            }
            ActionClass::CriticalMutation => self.block(now_ms, id, &entry.command, message),
        }
    }

    fn block(&mut self, now_ms: u64, id: CommandId, command: &Command, message: String) {
        if let Some(entry) = self.state.outbox.get_mut(&id) {
            entry.phase = OutboxPhase::Blocked;
            entry.last_error = Some(message.clone());
        }
        self.state.blocked = Some(BlockedState {
            pr: Some(command.pr),
            command_id: Some(id),
            message,
            at_ms: now_ms,
        });
    }

    fn poll_failed(&mut self, now_ms: u64, generation: Generation, message: String) {
        if let Some(poll) = self.state.active_poll.as_mut() {
            if poll.generation == generation {
                poll.in_flight = false;
                // `attempts` was incremented when the poll was issued.
                poll.next_at_ms = now_ms.saturating_add(backoff_ms(poll.attempts));
                poll.last_error = Some(message);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Observations and core events
    // -----------------------------------------------------------------------

    fn apply_event(&mut self, event: Event) {
        match &event {
            Event::PullRequestObserved(observation) => {
                self.state.next_seq = self.state.next_seq.max(observation.seq);
            }
            Event::ChecksObserved(observation) => {
                self.state.next_seq = self.state.next_seq.max(observation.seq);
            }
            Event::MergeReadinessObserved(observation) => {
                self.state.next_seq = self.state.next_seq.max(observation.pull_request.seq);
            }
            _ => {}
        }
        self.apply_core_event(event);
    }

    fn apply_observation(&mut self, observation: PullRequestObservation) {
        self.apply_event(Event::PullRequestObserved(observation));
    }

    fn observe_gone(&mut self, number: PrNumber) {
        let Some(record) = self.state.core.pull_requests.get(&number).cloned() else {
            return;
        };
        let seq = self.allocate_seq();
        self.apply_core_event(Event::PullRequestObserved(PullRequestObservation {
            number,
            state: PrState::Closed,
            draft: record.draft,
            base_ref: record.base_ref,
            base_repo_full_name: record.base_repo_full_name,
            head_repo_full_name: record.head_repo_full_name,
            head_sha: record.head_sha,
            base_sha: record.base_sha,
            labels: BTreeSet::new(),
            head_actor: mergespan_core::HeadActor::External,
            seq,
        }));
    }

    fn apply_core_event(&mut self, event: Event) {
        let transition = reduce(self.state.core.clone(), event);
        self.state.core = transition.state;
        for command in transition.commands {
            self.enqueue(command);
        }
        self.prune_outbox();
    }

    fn enqueue(&mut self, command: Command) {
        // A newer display state supersedes an older check-run command so an
        // old validating check cannot overwrite a newer success/failure.
        if matches!(&command.action, Action::PublishCheckRun { .. }) {
            let stale: Vec<CommandId> = self
                .state
                .outbox
                .iter()
                .filter(|(_, entry)| {
                    entry.command.pr == command.pr
                        && matches!(&entry.command.action, Action::PublishCheckRun { .. })
                        && entry.command.id < command.id
                })
                .map(|(id, _)| *id)
                .collect();
            for id in stale {
                self.state.outbox.remove(&id);
            }
        }
        self.state
            .outbox
            .entry(command.id)
            .or_insert_with(|| OutboxEntry::ready(command));
    }

    fn prune_outbox(&mut self) {
        let stale: Vec<CommandId> = self
            .state
            .outbox
            .iter()
            .filter(|(_, entry)| !self.command_is_relevant(&entry.command))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.state.outbox.remove(&id);
        }
    }

    fn compact_history(&mut self) {
        let state = &mut self.state;
        let active_pr = state.core.active.as_ref().map(|active| active.pr);
        let mut dependents: BTreeSet<_> = state
            .outbox
            .values()
            .map(|entry| entry.command.pr)
            .collect();
        dependents.extend(
            state
                .core
                .pending_cleanup
                .values()
                .map(|cleanup| cleanup.pr),
        );
        let before = state.core.pull_requests.len();
        state.core.pull_requests.retain(|pr, record| {
            Some(*pr) == active_pr
                || record.queue.is_some()
                || record.unlabel_pending.is_some()
                || dependents.contains(pr)
                || record.is_eligible(&state.config)
        });
        if state.core.pull_requests.len() < before {
            state.core.pruned_observations_through = Some(state.next_seq);
        }

        let mut check_heads: BTreeSet<_> = state
            .core
            .pull_requests
            .iter()
            .filter(|(pr, record)| Some(**pr) == active_pr || record.queue.is_some())
            .map(|(pr, record)| (*pr, record.head_sha.as_str()))
            .collect();
        check_heads.extend(
            state
                .outbox
                .values()
                .filter_map(|entry| match &entry.command.action {
                    Action::PublishCheckRun { head_sha, .. }
                    | Action::MergePullRequest { head_sha, .. } => {
                        Some((entry.command.pr, head_sha.as_str()))
                    }
                    _ => None,
                }),
        );
        state.session.check_runs.retain(|id, _| {
            id.rsplit_once(':')
                .and_then(|(prefix, head)| {
                    let (_, pr) = prefix.rsplit_once(':')?;
                    Some((pr.parse::<PrNumber>().ok()?, head))
                })
                .is_some_and(|identity| check_heads.contains(&identity))
        });
    }

    fn command_is_relevant(&self, command: &Command) -> bool {
        match &command.action {
            Action::CreateCandidate { .. } => {
                matches!(
                    &self.state.core.active,
                    Some(active)
                        if active.pr == command.pr
                            && active.generation == command.generation
                            && matches!(
                                active.phase,
                                mergespan_core::CandidatePhase::Creating { command_id }
                                    if command_id == command.id
                            )
                )
            }
            Action::MergePullRequest { .. } => {
                matches!(
                    &self.state.core.active,
                    Some(active)
                        if active.pr == command.pr
                            && active.generation == command.generation
                            && matches!(
                                active.phase,
                                mergespan_core::CandidatePhase::PreparingMerge { command_id }
                                    | mergespan_core::CandidatePhase::Merging { command_id }
                                    if command_id == command.id
                            )
                )
            }
            Action::VerifyCandidateChecks { .. } => matches!(
                &self.state.core.active,
                Some(active)
                    if active.pr == command.pr
                        && active.generation == command.generation
                        && active.candidate_sha.is_some()
                        && matches!(
                            active.phase,
                            mergespan_core::CandidatePhase::Validating
                        )
            ),
            Action::VerifyMergeReadiness { .. } => matches!(
                &self.state.core.active,
                Some(active)
                    if active.pr == command.pr
                        && active.generation == command.generation
                        && matches!(
                            active.phase,
                            mergespan_core::CandidatePhase::Verifying { request_id }
                                if request_id == command.id
                        )
            ),
            Action::CleanupCandidate { .. } => self
                .state
                .core
                .pending_cleanup
                .get(&command.id)
                .is_some_and(|cleanup| cleanup.pr == command.pr),
            Action::RemoveLabel { .. } => {
                self.state
                    .core
                    .pull_requests
                    .get(&command.pr)
                    .and_then(|record| record.unlabel_pending)
                    == Some(command.id)
            }
            // Comments are append-only and may explain a failure from an older
            // generation, so they are never fenced by generation.
            Action::Comment { .. } => true,
            Action::PublishCheckRun { .. } => {
                match self.state.core.pull_requests.get(&command.pr) {
                    Some(record) => command.generation >= record.generation,
                    None => true,
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Environment / configuration / cursors
    // -----------------------------------------------------------------------

    fn sync_active_environment(&mut self, now_ms: u64) {
        let Some(active) = self.state.core.active.as_ref() else {
            self.state.active_environment = None;
            self.state.active_poll = None;
            return;
        };
        let generation = active.generation;
        let config_sha = self.state.config_sha.clone();
        match &self.state.active_environment {
            Some(environment)
                if environment.generation == generation && environment.config_sha == config_sha => {
            }
            _ => {
                self.state.active_environment = Some(ActiveEnvironment {
                    generation,
                    config_sha,
                });
            }
        }

        if !matches!(active.phase, mergespan_core::CandidatePhase::Validating)
            || active.candidate_sha.is_none()
        {
            self.state.active_poll = None;
            return;
        }
        match &self.state.active_poll {
            Some(poll) if poll.generation == generation => {}
            _ => {
                self.state.active_poll = Some(ActivePoll {
                    generation,
                    attempts: 0,
                    next_at_ms: now_ms.saturating_add(ACTIVE_CHECK_POLL_MS),
                    in_flight: false,
                    last_error: None,
                });
            }
        }
    }

    fn poll_matches_active(&self, generation: Generation) -> bool {
        self.state.core.active.as_ref().is_some_and(|active| {
            active.generation == generation
                && matches!(active.phase, mergespan_core::CandidatePhase::Validating)
        })
    }

    fn install_config(&mut self, now_ms: u64, config: Config, source_sha: Option<Sha>) {
        let changed = config != self.state.config;
        self.state.config = config.clone();
        self.state.config_sha = source_sha;
        self.state.core.config = config;
        self.state.pending_config = None;
        if changed {
            self.state.reconcile = None;
            self.state.reconcile_attempts = 0;
            self.state.next_reconcile_at_ms = now_ms;
        }
        // Re-evaluate eligibility and pump under the new configuration. The
        // core ignores the timer unless a candidate timeout is due.
        self.apply_core_event(Event::Timer { now_ms });
    }

    fn allocate_seq(&mut self) -> Seq {
        self.state.next_seq = self.state.next_seq.saturating_add(1);
        self.state.next_seq
    }

    fn work(&self, key: WorkKey, seq: Seq, op: WorkOp, recovery: bool, now_ms: u64) -> Work {
        Work {
            key,
            seq,
            op,
            recovery,
            backstop_at_ms: now_ms.saturating_add(INFLIGHT_BACKSTOP_MS),
        }
    }
}

// ---------------------------------------------------------------------------
// Policy helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActionClass {
    /// Candidate creation, merging, cleanup and label removal. A `Blocked`
    /// result pauses the queue.
    CriticalMutation,
    /// Check runs and comments. A `Blocked` result drops the command.
    Display,
    /// Authoritative reads. Blocked/Retry are retried until the core timeout.
    Read,
}

fn action_class(action: &Action) -> ActionClass {
    match action {
        Action::CreateCandidate { .. }
        | Action::MergePullRequest { .. }
        | Action::CleanupCandidate { .. }
        | Action::RemoveLabel { .. } => ActionClass::CriticalMutation,
        Action::PublishCheckRun { .. } | Action::Comment { .. } => ActionClass::Display,
        Action::VerifyCandidateChecks { .. } | Action::VerifyMergeReadiness { .. } => {
            ActionClass::Read
        }
    }
}

fn backoff_ms(attempts: u32) -> u64 {
    let exponent = attempts.saturating_sub(1).min(6);
    (BACKOFF_BASE_MS << exponent).min(BACKOFF_MAX_MS)
}

#[cfg(test)]
#[path = "coordinator_tests.rs"]
mod coordinator_tests;
