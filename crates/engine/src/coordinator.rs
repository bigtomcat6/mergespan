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
//! calls [`Coordinator::on_config`]. When the file is confirmed absent, the
//! platform may call [`Coordinator::on_config_with_source`] with a configuration
//! inferred from the base branch's effective rules. A change while a candidate
//! is active is deferred; the old configuration stays effective (and the
//! platform must keep the matching [`crate::queue_api::QueueSession`]) until the
//! candidate ends. Then [`Coordinator::apply_pending_config`] returns the
//! configuration to install and the platform rebuilds its session before the
//! next alarm work.

use mergespan_core::EventSource;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use mergespan_core::{
    reduce, Action, CheckState, Command, CommandId, CommandOutcome, CommandSettlement, Config,
    DequeueReason, Event, EventDetail, EventKind, Generation, PauseReason, PrNumber, PrState,
    PullRequestObservation, QueueEvent, QueuePause, Seq, Sha, State, StatusReason, StatusSnapshot,
    StatusState, CHECK_NAME, SQUASH_REFUSAL_PREFIX, STATUS_MARKER_PREFIX,
};
use serde::{Deserialize, Serialize};

use crate::panel::{PanelAcceptance, PanelAction, PanelOutcome, PanelRejection, PanelRequest};
use crate::queue_api::{
    refusal_key, CommandExecution, SessionContext, SquashCheckpoint, StatusCommentIntent,
};

/// Current persisted-state schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// How often a validating candidate's checks are re-read while idle.
/// Fallback only. A matching `check_run`/`check_suite`/`workflow_run` webhook
/// for the current candidate SHA is the primary authoritative wake and sets
/// the poll due immediately; this timer exists for a missed or filtered
/// delivery. Keep it slow enough that an idle validating candidate does not
/// spend a write every half minute.
pub const ACTIVE_CHECK_POLL_MS: u64 = 180_000;

/// How often the full labelled set is reconciled when nothing is dirty.
pub const FULL_RECONCILE_MS: u64 = 60_000;

/// Successive complete successful idle rescans: 1, 2, 4, 8, 16 and 30 minutes.
/// The last entry repeats forever. Any accepted work, console action or
/// non-empty queue resets the counter.
pub const IDLE_RESCAN_MS: [u64; 6] = [60_000, 120_000, 240_000, 480_000, 960_000, 1_800_000];

/// Alarm backstop the platform must arm before every network call.
pub const INFLIGHT_BACKSTOP_MS: u64 = 60_000;

/// Attempts after which a critical mutation becomes a fail-closed pause, a
/// display-only command is dropped, and a read keeps retrying until timeout.
pub const MAX_ATTEMPTS: u32 = 8;

/// Reserved command-id range for coordinator-generated check polls. Core
/// command IDs start at 1 and cannot reach this range in practice.
pub const SYNTHETIC_COMMAND_ID_BASE: CommandId = 1 << 62;
/// Reserved command-id range for dashboard operations. Distinct from the
/// poll range so a diagnostic row can always tell them apart.
pub const PANEL_COMMAND_ID_BASE: CommandId = 3 << 62;
/// Reserved command-id range for synthesized status-comment publications.
/// Kept distinct from polls and dashboard operations.
pub const STATUS_COMMAND_ID_BASE: CommandId = 2 << 62;

/// Canonical title of the fail-closed pause feedback on the blocked pull
/// request. Other queued pull requests carry [`PAUSED_CHECK_SUFFIX`] after
/// their normal title instead.
const PAUSED_CHECK_TITLE: &str = "Queue paused";
const PAUSED_CHECK_SUFFIX: &str = " (queue paused)";

/// One-line instruction shared by every paused check and status comment.
const RESUME_INSTRUCTION: &str = "Ask a maintainer to investigate and resume the MergeSpan queue.";

/// Queue events, delivery attempts and cached pull-request display data are
/// retained for 90 days.
pub const HISTORY_RETENTION_MS: u64 = 90 * 24 * 60 * 60 * 1000;
/// How often the alarm prunes retained history (one bounded batch each time).
pub const HISTORY_PRUNE_INTERVAL_MS: u64 = 6 * 60 * 60 * 1000;
/// Rows deleted per history prune batch.
pub const HISTORY_PRUNE_BATCH: usize = 500;
/// How long a dashboard label command waits for its App echo.
pub const PANEL_ECHO_TTL_MS: u64 = 15 * 60 * 1000;
/// Success lifetime of the verified `/app` identity cache.
pub const APP_IDENTITY_CACHE_MS: u64 = 5 * 60 * 1000;
/// Maximum accepted comment commands awaiting execution.
pub const MAX_PENDING_COMMENTS: usize = 64;
/// Comment verbs the coordinator recognizes in the command line. A dormant
/// queue may only be woken by one of these after authorization.
pub const KNOWN_COMMENT_COMMANDS: [&str; 5] = ["queue", "urgent", "dequeue", "refresh", "help"];
/// Maximum dashboard request receipts retained per repository, oldest evicted
/// first. Replays return the original outcome without acting twice.
pub(crate) const MAX_PANEL_REQUESTS: usize = 256;
/// Bound on the per-PR authoritative observation cache used by dashboard
/// admission. It is advisory evidence, never a queue input.
const MAX_OBSERVED_PULL_REQUESTS: usize = 16;
/// How long a dashboard admission observation remains authoritative. After
/// this, the Add is treated as unobserved and the asynchronous prewrite read
/// decides; the expiry is checked by admission itself, not by later traffic.
pub const OBSERVED_PULL_REQUEST_TTL_MS: u64 = 15 * 60 * 1000;

/// Lifetime of one confirmed comment-permission denial. A hit never extends
/// this deadline, so a denied author retries the live GitHub check after it
/// elapses.
pub const COMMENT_DENIAL_CACHE_MS: u64 = 10 * 60 * 1000;
/// Maximum confirmed denials retained per repository, oldest evicted first.
pub const COMMENT_DENIAL_CACHE_LIMIT: usize = 1000;

const BACKOFF_BASE_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 60_000;
const RECONCILE_RETRY_MS: u64 = 5_000;
/// How often a drifted queue re-probes the repository default branch. The
/// probe is one GET; it never rebinds or changes the bound base.
const DRIFT_RECHECK_MS: u64 = 60_000;

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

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
    /// Where the effective configuration came from. The value never changes
    /// how configuration is parsed; it records whether a missing file is being
    /// inferred from live branch rules and therefore needs a refresh at the
    /// final merge gate.
    #[serde(default)]
    pub config_source: ConfigSource,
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
    /// Result summary of the last completed full reconciliation.
    #[serde(default)]
    pub last_reconcile_result: Option<String>,
    /// Consecutive complete successful idle rescans. Drives
    /// [`IDLE_RESCAN_MS`]; `0` is the normal one-minute cadence. Older
    /// checkpoints omit the field and deserialize as zero.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub idle_rescans: u32,
    #[serde(default)]
    pub next_plan_generation: PlanGeneration,
    /// Fail-closed stop. Set only by a critical command or fatal adapter error.
    /// Next alarm/work created by the transition that produced this state.
    #[serde(default)]
    pub blocked: Option<BlockedState>,
    /// Confirmed repository-default drift. Absent in old snapshots and while
    /// the bound default is confirmed. Clears automatically on restoration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch_drift: Option<DefaultBranchDrift>,
    /// Monotonic id allocator for dashboard-created commands.
    #[serde(default)]
    pub next_panel_id: CommandId,
    /// Monotonic id allocator for synthesized status-comment publications.
    #[serde(default)]
    pub next_status_id: Option<CommandId>,
    /// The exact validating attempt taken over from a pre-fencing checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_validating: Option<(PrNumber, Generation, Sha)>,
    /// Last rendered status content (visible summary plus the strict marker with
    /// `updated_at` zeroed) that was enqueued for each pull request. Advisory
    /// publication bookkeeping: losing it only causes one redundant,
    /// body-hash-deduplicated upsert.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub status_published: BTreeMap<PrNumber, String>,
    /// Last paused check content enqueued per pull request while the queue is
    /// fail-closed blocked. Advisory publication bookkeeping: losing it only
    /// causes one redundant check update after a restart.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub paused_check_published: BTreeMap<PrNumber, String>,
    /// Operator requests already accepted, keyed by `X-MergeSpan-Request-Id`.
    /// Bounded; a replay returns the original outcome without acting twice.
    #[serde(default)]
    pub panel_requests: BTreeMap<String, PanelRecord>,
    /// Label change the panel asked the App to make, awaiting its webhook
    /// echo. The echo then carries the operator's attribution and does not
    /// produce a second label-sourced event.
    #[serde(default, deserialize_with = "deserialize_panel_labels")]
    pub pending_panel: BTreeMap<PrNumber, BTreeMap<String, PanelPending>>,
    /// Canonical queue exits inherited by manual DELETEs, independent of the
    /// echo's lifetime. Retain only for the current tracked generation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    recorded_exits: BTreeMap<PrNumber, Generation>,
    /// The active PR's panel DELETE failed definitively; its CommandFailure
    /// pause must fence squash until the operator resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_panel_dequeue: Option<PrNumber>,
    /// Pull-request display cache: engine reads fill the title and author.
    #[serde(default)]
    pub pr_info: BTreeMap<PrNumber, PrInfo>,
    /// Last authoritative single-PR observation per pull request. Dashboard
    /// admission uses it only to reject a known-ineligible request without a
    /// new GitHub read; absence means "not observed", never "closed".
    #[serde(default)]
    pub observed_pull_requests: BTreeMap<PrNumber, ObservedPullRequest>,
    /// When each queued pull request entered the queue.
    #[serde(default)]
    pub queue_since: BTreeMap<PrNumber, u64>,
    /// Last checks snapshot for the active candidate (dashboard display only).
    #[serde(default)]
    pub active_checks: Option<mergespan_core::ChecksObservation>,
    /// When history pruning is next due.
    #[serde(default)]
    pub next_history_prune_ms: u64,
    /// An operator asked for an immediate reconciliation.
    #[serde(default)]
    pub reconcile_requested_at_ms: Option<u64>,
    /// Parsed comment commands accepted by the ingress but not yet executed.
    #[serde(default)]
    pub pending_comments: BTreeMap<u64, PendingComment>,
    /// Cached verified `/app` identity used only to check comment mentions and
    /// self echoes. Five-minute success cache; absent until first resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_identity: Option<CachedAppIdentity>,
    /// Confirmed comment-author denials, oldest first. Denials are
    /// repository-scoped by construction and never refreshed by a hit.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub comment_denials: VecDeque<CommentDenial>,
}

/// Verified GitHub App identity returned by `GET /app`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppIdentity {
    pub id: u64,
    pub slug: String,
    pub login: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedAppIdentity {
    pub identity: AppIdentity,
    pub verified_at_ms: u64,
}

/// One confirmed comment-author permission denial. The numeric user ID is the
/// key; entries belong to this repository's coordinator state, so independent
/// repositories never share a permission decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentDenial {
    pub user_id: u64,
    pub expires_at_ms: u64,
}

/// One parsed comment command awaiting the DO's permission/state reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingComment {
    pub command: CommentCommand,
    pub received_at_ms: u64,
    pub attempts: u32,
    pub next_attempt_at_ms: u64,
    #[serde(default)]
    pub in_flight: bool,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Labels already covered by a newer authorized dashboard admission.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) superseded_labels: BTreeSet<String>,
}

impl CoordinatorState {
    pub(crate) fn rename_repository(&mut self, from: &str, to: &str, now_ms: u64) {
        self.repo = to.to_owned();
        let same_repo = |base: &str, head: &str| {
            base.eq_ignore_ascii_case(from) && head.eq_ignore_ascii_case(from)
        };
        // Keep a fork's observed pair intact, even if its head name is now
        // the base's new name. Rewriting the base alone would make it eligible.
        self.observed_pull_requests.retain(|_, pr| {
            if !pr.is_fresh(now_ms) {
                return false;
            }
            if same_repo(&pr.base_repo_full_name, &pr.head_repo_full_name) {
                pr.base_repo_full_name = to.to_owned();
                pr.head_repo_full_name = to.to_owned();
            } else if pr.head_repo_full_name.eq_ignore_ascii_case(to)
                && (pr.base_repo_full_name.is_empty()
                    || pr.base_repo_full_name.eq_ignore_ascii_case(to))
            {
                return false;
            }
            true
        });
        for pr in self.core.pull_requests.values_mut() {
            if same_repo(&pr.base_repo_full_name, &pr.head_repo_full_name) {
                pr.base_repo_full_name = to.to_owned();
                pr.head_repo_full_name = to.to_owned();
            } else if pr.head_repo_full_name.eq_ignore_ascii_case(to)
                && (pr.base_repo_full_name.is_empty()
                    || pr.base_repo_full_name.eq_ignore_ascii_case(to))
            {
                pr.head_repo_full_name.clear();
            }
        }
    }

    /// True when a fail-closed block stops all work. A block that is waiting
    /// for the exact App gate revocation is not hard-blocked: that one
    /// command must keep running.
    pub fn is_hard_blocked(&self) -> bool {
        self.blocked
            .as_ref()
            .is_some_and(|blocked| blocked.gate_revocation.is_none())
    }

    /// A hard block still permits one append-only feedback attempt and
    /// read-only discovery of a pull request that was queued during the pause.
    /// Neither can touch labels, refs or merge state.
    pub fn has_blocked_feedback(&self) -> bool {
        self.is_hard_blocked()
            && (self
                .outbox
                .values()
                .any(|entry| !entry.superseded && is_blocked_feedback(&entry.command.action))
                || self.has_blocked_hint_discovery())
    }

    /// True when a persisted fail-closed block predates the mirrored core pause.
    /// The next slice must establish it before it can discover new work.
    pub fn needs_blocked_pause_repair(&self) -> bool {
        self.blocked.is_some() && self.core.paused.is_none()
    }

    /// A core pause can predate paused feedback. The paused check's enqueue
    /// record is checkpointed with the status publication, and survives drain.
    pub(crate) fn needs_blocked_feedback_backfill(&self) -> bool {
        let Some(blocked) = self.blocked.as_ref() else {
            return false;
        };
        self.blocked_feedback_targets().into_iter().any(|pr| {
            !self.paused_check_published.contains_key(&pr)
                && if blocked.pr == Some(pr) {
                    blocked.gate_revocation.is_none() && self.core.pull_requests.contains_key(&pr)
                } else {
                    self.core.status_snapshot(pr, blocked.at_ms).is_some()
                }
        })
    }

    /// The blocked PR, the active attempt, and everything waiting in the queue.
    fn blocked_feedback_targets(&self) -> BTreeSet<PrNumber> {
        let mut targets: BTreeSet<PrNumber> = self.core.queue.iter().copied().collect();
        if let Some(active) = &self.core.active {
            targets.insert(active.pr);
        }
        if let Some(pr) = self.blocked.as_ref().and_then(|blocked| blocked.pr) {
            targets.insert(pr);
        }
        targets
    }

    /// A blocked queue may read a hint only for a pull request that is not
    /// already active or waiting. Applying that observation cannot start a
    /// candidate because the core is parked; it can only discover a newly
    /// tagged PR so its paused feedback can be published.
    pub fn blocked_hint_discovery(&self, number: PrNumber) -> bool {
        if self.blocked.is_none() {
            return false;
        }
        let active = self
            .core
            .active
            .as_ref()
            .is_some_and(|active| active.pr == number);
        let queued = self
            .core
            .pull_requests
            .get(&number)
            .is_some_and(|record| record.queue.is_some());
        !active && !queued
    }

    fn has_blocked_hint_discovery(&self) -> bool {
        self.hints
            .keys()
            .any(|number| self.blocked_hint_discovery(*number))
    }
}

/// Where the effective repository configuration came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSource {
    /// `.github/mergespan.toml` was present at the exact base commit.
    #[default]
    File,
    /// The file was absent and the required checks came from live branch rules.
    Inferred,
}

/// Configuration update deferred until the active candidate ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingConfig {
    pub config: Config,
    pub config_sha: Option<Sha>,
    #[serde(default)]
    pub config_source: ConfigSource,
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
    /// Work cursor persisted with the exact attempt that was handed to the
    /// platform. Ordinary results are fenced by `next_seq`; an issued squash
    /// is fenced by this value so concurrent dashboard audit/read work cannot
    /// discard refusal or final-settlement evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_seq: Option<Seq>,
    /// A newer label intent replaced this command while its previous send may
    /// already have been handed to GitHub. The entry stays only long enough to
    /// accept/settle that attempt; it is never replayed on top of the newer
    /// intent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub superseded: bool,
    /// The trigger to answer on terminal failure, even after echo cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) comment_reply_owner: Option<(u64, String)>,
    /// Dashboard Add attribution persisted with the accepted label command.
    /// Unlike the expiring echo record, this survives until the command
    /// settles so a late terminal failure can still be attributed once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) panel_add: Option<PanelAddAttribution>,
}

/// Actor and request identity for one accepted dashboard Add label command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PanelAddAttribution {
    pub request_id: String,
    pub actor: String,
    pub urgent: bool,
    pub generation: Option<Generation>,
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
            issued_seq: None,
            superseded: false,
            comment_reply_owner: None,
            panel_add: None,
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
    /// A `None` entry records conflicting evidence for that exact label.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub label_activities: BTreeMap<String, Option<LabelActivity>>,
}

/// Attribution evidence from the signed label delivery; never a queue input.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct LabelActivity {
    pub login: Option<String>,
    pub added: bool,
    pub head_sha: Sha,
    /// Missing in old persisted signals: there is no safe attribution.
    #[serde(default)]
    pub label: Option<String>,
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
    /// An operator resume is waiting for the exact App check revocation
    /// before the block may be released. Until this is `None` the queue
    /// stays paused and only the revocation command may run.
    #[serde(default)]
    pub gate_revocation: Option<GateRevocation>,
}

/// A confirmed mismatch between the repository's actual default branch and
/// the base this queue is bound to.
///
/// Unlike [`BlockedState`], this hold clears automatically when a fresh read
/// confirms the bound default again. It never rebinds to the new default, and
/// an operator Reconcile does not override it. Older checkpoints omit it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultBranchDrift {
    /// The base branch this queue was bootstrapped to and is bound to.
    pub bound: String,
    /// The repository's actual default branch at the last confirmation.
    pub current: String,
    pub at_ms: u64,
}

impl DefaultBranchDrift {
    /// Safe operator-facing diagnostic naming both branches.
    pub fn message(&self) -> String {
        format!(
            "the repository default branch is `{}` but this queue is bound to `{}`; \
             MergeSpan never rebinds automatically. Restore the default branch or move this \
             repository to a deployment/queue bound to `{}`.",
            self.current, self.bound, self.current
        )
    }
}

/// Pending revocation of the `mergespan` App check before an operator resume
/// can clear a fail-closed block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRevocation {
    /// Outbox command id of the `PublishCheckRun { Failure }` revocation.
    pub revocation_command_id: CommandId,
    /// Merge command whose gate may be green.
    pub merge_command_id: CommandId,
    pub pr: PrNumber,
    pub generation: Generation,
    /// Exact pull-request head the App check was written to.
    pub head_sha: Sha,
    /// Operator request waiting for confirmation.
    #[serde(default)]
    pub request_id: Option<String>,
    pub attempts: u32,
    pub next_attempt_at_ms: u64,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Pull-request display data cached from an engine read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrInfo {
    pub pr: PrNumber,
    pub title: String,
    pub author: Option<String>,
    pub updated_at_ms: u64,
}

/// Compact authoritative observation kept for dashboard admission checks.
///
/// This is deliberately separate from the core's tracked records: the core
/// forgets settled pull requests, while the dashboard may still receive an Add
/// for the same PR. A missing entry means the repository has no authoritative
/// observation, so admission must defer the final eligibility check to the
/// asynchronous label write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedPullRequest {
    pub state: PrState,
    pub draft: bool,
    pub base_ref: String,
    #[serde(default)]
    pub base_repo_full_name: String,
    #[serde(default)]
    pub head_repo_full_name: String,
    /// Observation cursor; a lower sequence never replaces a higher one.
    pub seq: Seq,
    /// Runtime clock when the observation was stored. Missing in old
    /// checkpoints, which therefore expire immediately instead of becoming
    /// permanent admission evidence.
    #[serde(default)]
    pub observed_at_ms: u64,
}

impl ObservedPullRequest {
    fn from_observation(observation: &PullRequestObservation, observed_at_ms: u64) -> Self {
        Self {
            state: observation.state,
            draft: observation.draft,
            base_ref: observation.base_ref.clone(),
            base_repo_full_name: observation.base_repo_full_name.clone(),
            head_repo_full_name: observation.head_repo_full_name.clone(),
            seq: observation.seq,
            observed_at_ms,
        }
    }

    fn is_fresh(&self, now_ms: u64) -> bool {
        self.observed_at_ms != 0
            && now_ms >= self.observed_at_ms
            && now_ms.saturating_sub(self.observed_at_ms) <= OBSERVED_PULL_REQUEST_TTL_MS
    }
}

/// One accepted dashboard request, kept for idempotent replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelRecord {
    pub action: String,
    pub pr: Option<PrNumber>,
    pub actor: String,
    pub permission: String,
    pub accepted_at_ms: u64,
    pub result: String,
    pub confirmed: bool,
}

/// Insert one dashboard receipt under the shared bound.
pub(crate) fn insert_panel_record(
    records: &mut BTreeMap<String, PanelRecord>,
    request_id: String,
    record: PanelRecord,
) {
    records.insert(request_id, record);
    if records.len() > MAX_PANEL_REQUESTS {
        let oldest = records
            .iter()
            .min_by_key(|(_, record)| record.accepted_at_ms)
            .map(|(id, _)| id.clone());
        if let Some(oldest) = oldest {
            records.remove(&oldest);
        }
    }
}

/// Label change requested by the dashboard and awaiting its App echo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelPending {
    pub request_id: String,
    pub action: String,
    pub actor: String,
    pub permission: String,
    /// Durable outbox command that owns this pending label change, when known.
    /// Older checkpoints omit it; migration only attributes an unlinked
    /// echo when the checkpoint proves which command created it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<CommandId>,
    /// Queue generation this intent belongs to. Older checkpoints omit it and
    /// fall back to the current record generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<Generation>,
    /// Label whose presence or absence confirms the echo.
    pub label: String,
    pub expect_present: bool,
    pub requested_at_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed_by_app: bool,
    /// Reconciliation can apply a label transition before its actor arrives.
    /// Keep the audit event until exact evidence confirms/attributes it, or
    /// publish it unattributed when the intent expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting_actor: Option<QueueEvent>,
    /// True preserves the old panel behavior: the App echo confirms the
    /// request without emitting a second label-sourced lifecycle event. False
    /// lets that lifecycle event through with the operator as its actor.
    #[serde(default = "default_true")]
    pub suppress: bool,
    /// A canonical `dequeued` lifecycle was already emitted for this DELETE.
    /// Keeps the removal confirmation and a later authoritative reread from
    /// producing duplicates.
    #[serde(default)]
    pub lifecycle_emitted: bool,
}

impl PanelPending {
    fn is_panel_enqueue(&self) -> bool {
        self.expect_present
            && self.action == "enqueue"
            && matches!(self.permission.as_str(), "write" | "admin")
    }

    fn comment_reply_owner(&self) -> Option<(u64, String)> {
        if self.permission != "comment" {
            return None;
        }
        let id = self.request_id.strip_prefix("comment:")?.parse().ok()?;
        Some((id, self.actor.clone()))
    }
}

fn default_true() -> bool {
    true
}

fn deserialize_panel_labels<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<PrNumber, BTreeMap<String, PanelPending>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Labels {
        One(Box<PanelPending>),
        Many(BTreeMap<String, PanelPending>),
    }
    Ok(BTreeMap::<PrNumber, Labels>::deserialize(deserializer)?
        .into_iter()
        .map(|(pr, labels)| {
            let labels = match labels {
                Labels::One(pending) => BTreeMap::from([(pending.label.clone(), *pending)]),
                Labels::Many(labels) => labels,
            };
            (pr, labels)
        })
        .collect())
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
    PullRequestLabel {
        number: PrNumber,
        activity: LabelActivity,
    },
    Checks {
        head_sha: Sha,
    },
    /// Base branch or queue branch moved; rediscover promptly.
    Reconcile,
    /// A verified, parsed issue-comment command.
    Comment(CommentCommand),
    Ignored,
}

/// Coalesced signals in the durable ingress checkpoint. Keep the serialized
/// shape stable across deployments: new variants are additive, existing ones
/// keep their shape.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum Signal {
    Pull(PrNumber),
    PullLabel {
        number: PrNumber,
        activity: LabelActivity,
    },
    Checks(Sha),
    Reconcile,
    Comment(CommentCommand),
    /// One repository left the installation. The installation in the signed
    /// delivery must match the stored binding before the queue sleeps.
    Removal {
        installation: u64,
    },
}

/// One verified, parsed issue-comment command. Only bounded fields and the
/// signed author identity cross the ingress boundary.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct CommentCommand {
    pub comment_id: u64,
    pub number: PrNumber,
    pub login: String,
    pub user_id: u64,
    pub mention: String,
    pub command: String,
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
    /// Re-probe the repository's actual default branch while a drift hold is
    /// active. Only the hold clears; it never rebinds.
    VerifyDefault,
    ListQueue {
        generation: PlanGeneration,
    },
    ReconcilePull {
        plan: PlanGeneration,
        number: PrNumber,
    },
    Comment(u64),
}

/// The platform executes exactly one of these per alarm step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkOp {
    /// `queue_api::QueueSession::execute` after `record_intent`.
    Command(Command),
    /// `queue_api::QueueSession::observe_pull_request` (404 maps to `Gone`).
    ObservePullRequest { number: PrNumber },
    /// `queue_api::QueueSession::current_default_branch`.
    VerifyDefaultBranch,
    /// `queue_api::QueueSession::observe_queue`.
    ObserveQueue,
    /// Fresh `/app`, collaborator permission and PR read for one comment.
    Comment { comment_id: u64 },
}

/// Outcome of the read phase of one comment command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommentWork {
    /// The mention did not match this App, the author is this App itself, or
    /// the signed identity cannot be queried. Nothing was cached.
    Ignored,
    /// App identity and mention matched, but the permission read failed or
    /// did not prove write access. This result is never cached and keeps the
    /// existing retry plus one final reply.
    PermissionUnavailable,
    /// GitHub definitively reported no write permission. No pull request read
    /// occurred; the only response is a `confused` reaction on the original
    /// comment. `fresh` is true only for a new GitHub denial; a cache hit must
    /// never extend the denial's deadline.
    Denied { app: AppIdentity, fresh: bool },
    /// The permission read allowed the command and fresh reads completed.
    Read {
        app: AppIdentity,
        pull: Box<PullRequestFetch>,
    },
}

/// Result of one [`Work`]. The platform maps adapter errors to `String`; no
/// credential or response body may be included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkResult {
    Command(Result<CommandExecution, String>),
    PullRequest(PullRequestFetch),
    Queue(Result<Vec<PullRequestObservation>, String>),
    /// Fresh repository default branch, used only to prove drift or
    /// restoration. Errors are transient reads, never a new binding.
    DefaultBranch(Result<String, String>),
    /// The idle scan discovered a new policy; list again using that policy.
    QueueConfig {
        config: Config,
        base_sha: Sha,
        source: ConfigSource,
    },
    Comment(Result<CommentWork, String>),
}

/// One pull request read, with disappearance separated from transport errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullRequestFetch {
    /// A successful authoritative read and the authenticated App sender, if
    /// this was verified as its matching webhook echo.
    FoundFromApp(PullRequestObservation, String),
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
    /// Events produced since the last successful checkpoint. Not serialized:
    /// they are written with the state that produced them.
    pending_events: Vec<QueueEvent>,
}

impl Coordinator {
    /// Create a coordinator for a repository with no persisted state.
    ///
    /// `config` must have been parsed and validated with
    /// [`Config::from_toml`]; `config_sha` is the exact base commit it was read
    /// from. The first alarm performs a discovery reconciliation.
    pub fn new(repo: impl Into<String>, config: Config, config_sha: Option<Sha>) -> Self {
        Self::new_with_source(repo, config, config_sha, ConfigSource::File)
    }

    /// Create a coordinator and remember whether the configuration came from
    /// the repository file or from inferred branch rules.
    pub fn new_with_source(
        repo: impl Into<String>,
        config: Config,
        config_sha: Option<Sha>,
        config_source: ConfigSource,
    ) -> Self {
        let repo = repo.into();
        let core = State::new(config.clone());
        Self {
            state: CoordinatorState {
                schema: SCHEMA_VERSION,
                repo,
                config,
                config_sha,
                config_source,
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
                last_reconcile_result: None,
                idle_rescans: 0,
                next_plan_generation: 0,
                blocked: None,
                default_branch_drift: None,
                next_panel_id: PANEL_COMMAND_ID_BASE,
                next_status_id: Some(STATUS_COMMAND_ID_BASE),
                legacy_validating: None,
                status_published: BTreeMap::new(),
                paused_check_published: BTreeMap::new(),
                panel_requests: BTreeMap::new(),
                pending_panel: BTreeMap::new(),
                recorded_exits: BTreeMap::new(),
                failed_panel_dequeue: None,
                pr_info: BTreeMap::new(),
                observed_pull_requests: BTreeMap::new(),
                queue_since: BTreeMap::new(),
                active_checks: None,
                next_history_prune_ms: 0,
                reconcile_requested_at_ms: None,
                pending_comments: BTreeMap::new(),
                app_identity: None,
                comment_denials: VecDeque::new(),
            },
            pending_events: Vec::new(),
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
        for observation in state.observed_pull_requests.values() {
            max_seq = max_seq.max(observation.seq);
        }
        if let Some(active) = &state.core.active {
            max_seq = max_seq.max(active.checks_seq);
        }
        state.next_seq = state
            .next_seq
            .max(max_seq)
            .max(state.core.pruned_observations_through.unwrap_or_default());
        state.next_read_id = state.next_read_id.max(SYNTHETIC_COMMAND_ID_BASE);
        state.next_panel_id = state.next_panel_id.max(PANEL_COMMAND_ID_BASE);
        // v0.2.2 always writes `next_status_id` (even when it is zero), and
        // v0.2.1 never writes it. Never infer ownership from a same-head run.
        if state.next_status_id.is_none() {
            state.next_status_id = Some(0);
            if let Some(active) = state.core.active.as_ref().filter(|active| {
                matches!(
                    active.phase,
                    mergespan_core::CandidatePhase::Validating
                        | mergespan_core::CandidatePhase::Verifying { .. }
                )
            }) {
                state.legacy_validating =
                    Some((active.pr, active.generation, active.pr_head_sha.clone()));
            }
        }
        while state.comment_denials.len() > COMMENT_DENIAL_CACHE_LIMIT {
            state.comment_denials.pop_front();
        }

        // Older checkpoints only recorded a reply owner in the echo record.
        // Restore it only when the exact outbox command is known.
        for (pr, labels) in &state.pending_panel {
            for pending in labels.values() {
                if let Some(entry) = pending.command_id.and_then(|id| state.outbox.get_mut(&id)) {
                    if entry.command.pr == *pr && entry.comment_reply_owner.is_none() {
                        entry.comment_reply_owner = pending.comment_reply_owner();
                    }
                }
            }
        }
        for (id, entry) in &mut state.outbox {
            let Action::AddLabels { labels, .. } = &entry.command.action else {
                continue;
            };
            if *id < PANEL_COMMAND_ID_BASE
                || *id != entry.command.id
                || entry.comment_reply_owner.is_some()
            {
                continue;
            }
            let Some(pending) = state.pending_panel.get(&entry.command.pr) else {
                continue;
            };
            let mut owners = labels
                .iter()
                .filter_map(|label| pending.get(label))
                .filter(|echo| {
                    if !echo.is_panel_enqueue()
                        || echo
                            .generation
                            .is_some_and(|generation| generation != entry.command.generation)
                    {
                        return false;
                    }
                    match echo.command_id {
                        Some(owner) => owner == *id,
                        // A uniquely outstanding write isn't enough: a newer
                        // write may already have settled. Only the last allocated
                        // command can claim an unlinked, matching accepted intent.
                        None => {
                            !entry.superseded
                                && id.checked_add(1) == Some(state.next_panel_id)
                                && state.panel_requests.get(&echo.request_id).is_some_and(
                                    |intent| {
                                        intent.action == echo.action
                                            && intent.pr == Some(entry.command.pr)
                                            && intent.actor == echo.actor
                                            && intent.permission == echo.permission
                                            && intent.accepted_at_ms == echo.requested_at_ms
                                            && !intent.confirmed
                                    },
                                )
                        }
                    }
                });
            let Some(owner) = owners.next() else { continue };
            if owners
                .any(|other| other.request_id != owner.request_id || other.actor != owner.actor)
            {
                continue;
            }
            entry.panel_add = Some(PanelAddAttribution {
                request_id: owner.request_id.clone(),
                actor: owner.actor.clone(),
                urgent: labels.len() > 1 || labels.contains(&state.config.urgent_label),
                generation: (entry.command.generation != 0).then_some(entry.command.generation),
            });
            // Keep the persisted attempt, including Sending and supersession.
            // The action stays the legacy `add_labels` body; the fork guard is
            // applied transiently at issue time from this durable attribution.
        }

        // Older checkpoints have no typed DELETE failure marker. Core's
        // unlabel failure only leaves the same candidate active on panel work.
        if state.failed_panel_dequeue.is_none() {
            if let (Some(active), Some(pause)) = (&state.core.active, &state.core.paused) {
                if pause.pr == Some(active.pr)
                    && pause.reason == mergespan_core::PauseReason::CommandFailure
                    && pause.message.starts_with(
                        "MergeSpan could not remove the queue label from pull request #",
                    )
                {
                    state.failed_panel_dequeue = Some(active.pr);
                }
            }
        }

        Ok(Self {
            state,
            pending_events: Vec::new(),
        })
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

    /// Merge receipts accepted before the coordinator existed into the durable
    /// replay map. Called once when first-initialization crosses into the
    /// normal `apply_panel_request` path; the shared bound still applies.
    pub(crate) fn merge_panel_requests(&mut self, records: BTreeMap<String, PanelRecord>) {
        for (request_id, record) in records {
            insert_panel_record(&mut self.state.panel_requests, request_id, record);
        }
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

    /// Cached verified App identity, if it is younger than the success TTL.
    pub fn cached_app_identity(&self, now_ms: u64) -> Option<AppIdentity> {
        self.state
            .app_identity
            .as_ref()
            .filter(|cached| now_ms.saturating_sub(cached.verified_at_ms) < APP_IDENTITY_CACHE_MS)
            .map(|cached| cached.identity.clone())
    }

    /// Cache one verified `/app` result for five minutes.
    pub fn remember_app_identity(&mut self, now_ms: u64, identity: AppIdentity) {
        self.state.app_identity = Some(CachedAppIdentity {
            identity,
            verified_at_ms: now_ms,
        });
    }

    /// True when this numeric user has a confirmed, unexpired denial for this
    /// repository. A hit is read-only: it neither extends the deadline nor
    /// changes the FIFO position.
    pub fn comment_denial_cached(&self, user_id: u64, now_ms: u64) -> bool {
        user_id != 0
            && self
                .state
                .comment_denials
                .iter()
                .any(|denial| denial.user_id == user_id && now_ms < denial.expires_at_ms)
    }

    /// Record one definite GitHub permission denial for ten minutes.
    ///
    /// Repeated denials for the same user are not refreshed. Expired entries
    /// are removed here, and the oldest live entry is evicted once the bound
    /// is reached, so the cache is a bounded FIFO around
    /// [`COMMENT_DENIAL_CACHE_LIMIT`].
    pub fn remember_comment_denial(&mut self, now_ms: u64, user_id: u64) {
        if user_id == 0 {
            return;
        }
        if self
            .state
            .comment_denials
            .iter()
            .any(|denial| denial.user_id == user_id && denial.expires_at_ms > now_ms)
        {
            return;
        }
        self.state
            .comment_denials
            .retain(|denial| denial.expires_at_ms > now_ms && denial.user_id != user_id);
        while self.state.comment_denials.len() >= COMMENT_DENIAL_CACHE_LIMIT {
            self.state.comment_denials.pop_front();
        }
        self.state.comment_denials.push_back(CommentDenial {
            user_id,
            expires_at_ms: now_ms.saturating_add(COMMENT_DENIAL_CACHE_MS),
        });
    }

    fn issued_squash(&self, id: CommandId, seq: Seq) -> Option<&OutboxEntry> {
        let entry = self.state.outbox.get(&id)?;
        (entry.issued_seq == Some(seq)
            && matches!(
                entry.phase,
                OutboxPhase::Reading | OutboxPhase::Sending | OutboxPhase::Recovering
            )
            && !self.is_blocked()
            && matches!(entry.command.action, Action::MergePullRequest { .. })
            && self.command_is_relevant(&entry.command))
        .then_some(entry)
    }

    pub(crate) fn matches_squash_work(&self, work: &Work) -> bool {
        matches!((&work.key, &work.op), (WorkKey::Command(id), WorkOp::Command(command))
            if self.issued_squash(*id, work.seq).is_some_and(|entry| &entry.command == command))
    }

    pub(crate) fn checkpoint_status_comment_create(
        &mut self,
        work: &Work,
        claim: &StatusCommentIntent,
    ) -> bool {
        let (WorkKey::Command(id), WorkOp::Command(command)) = (&work.key, &work.op) else {
            return false;
        };
        // The single status comment is display-only and remains authorized
        // while the queue is blocked: a pull request tagged during the pause
        // may not have a comment yet. Every other create stays fenced.
        if self.state.next_seq != work.seq
            || !is_status_comment(&command.action)
            || !self.state.outbox.get(id).is_some_and(|entry| {
                entry.command == *command
                    && entry.phase == OutboxPhase::Reading
                    && !entry.superseded
            })
            || self
                .state
                .session
                .status_comments
                .get(&command.pr)
                .is_some_and(|previous| {
                    previous.generation > command.generation || previous.ambiguous_create.is_some()
                })
        {
            return false;
        }
        self.state
            .session
            .status_comments
            .insert(command.pr, claim.clone());
        true
    }

    pub(crate) fn merge_squash_result_context(
        &mut self,
        command: &Command,
        context: &SessionContext,
    ) {
        if let Some(intent) = context.merges.get(&command.id) {
            self.state.session.merges.insert(command.id, intent.clone());
        }
        let key = refusal_key(command.pr, command.generation);
        if let Some(refusal) = context.squash_refusals.get(&key) {
            self.state
                .session
                .squash_refusals
                .insert(key, refusal.clone());
        }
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
        let Some(entry) = self.issued_squash(id, seq) else {
            return false;
        };
        let command = entry.command.clone();
        let phase = entry.phase;
        let label_barred = self.squash_label_barred(command.pr);
        let key = refusal_key(command.pr, command.generation);
        if (self.state.core.merge_hold() || self.state.core.paused.is_some())
            && matches!(stage, SquashCheckpoint::Gate | SquashCheckpoint::Handoff)
        {
            return false;
        }
        let Some(intent) = self.state.session.merges.get_mut(&id) else {
            return false;
        };
        match stage {
            SquashCheckpoint::Refused if phase == OutboxPhase::Sending => {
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
                self.state
                    .session
                    .record_squash_refusal(&command, refusal.message.clone());
                return true;
            }
            SquashCheckpoint::DeadlineSkippedPut
                if matches!(phase, OutboxPhase::Sending | OutboxPhase::Reading) =>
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
                Signal::Pull(_) | Signal::PullLabel { .. } => true,
                Signal::Checks(sha) => sha == &intent.candidate_sha,
                // Work selection already drained earlier signals. A base push
                // accepted during preflight can invalidate even the last GETs.
                Signal::Reconcile => stage == SquashCheckpoint::Handoff,
                Signal::Comment(_) | Signal::Removal { .. } => false,
            })
        {
            return false;
        }
        // A dashboard dequeue accepted before the PUT wins over the squash.
        // The label-removal command is already durable; its authoritative
        // observation then cancels the active candidate. Do not green the gate
        // or hand off the squash while that removal is pending.
        if label_barred {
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
        if self.state.core.merge_hold()
            || self.state.core.paused.is_some()
            || self
                .state
                .outbox
                .get(&id)
                .is_some_and(|entry| self.squash_label_barred(entry.command.pr))
        {
            return false;
        }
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
        if !matches!(hint, WebhookHint::Ignored) {
            self.reset_idle_backoff(now_ms);
        }
        match hint {
            WebhookHint::PullRequest { number } => {
                self.record_pull_hint(now_ms, number, None);
            }
            WebhookHint::PullRequestLabel { number, activity } => {
                self.record_pull_hint(now_ms, number, Some(activity));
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
                if self.state.reconcile.is_some() && self.state.default_branch_drift.is_none() {
                    // Finishing an older scan must not replace this new wake.
                    self.state.reconcile_requested_at_ms = Some(now_ms);
                }
            }
            WebhookHint::Comment(command) => {
                self.record_comment(now_ms, command);
            }
            WebhookHint::Ignored => {}
        }
    }

    fn record_pull_hint(&mut self, now_ms: u64, number: PrNumber, activity: Option<LabelActivity>) {
        let entry = self.state.hints.entry(number).or_insert_with(|| Hint {
            attempts: 0,
            next_attempt_at_ms: now_ms,
            in_flight: false,
            label_activities: BTreeMap::new(),
        });
        if let Some(activity) = activity {
            if let Some(label) = activity.label.as_ref().filter(|label| {
                *label == &self.state.config.queue_label
                    || *label == &self.state.config.urgent_label
            }) {
                entry
                    .label_activities
                    .entry(label.clone())
                    .and_modify(|previous| {
                        if previous.as_ref() != Some(&activity) {
                            *previous = None;
                        }
                    })
                    .or_insert(Some(activity));
            }
        }
        if !entry.in_flight {
            entry.next_attempt_at_ms = entry.next_attempt_at_ms.min(now_ms);
        }
    }

    fn record_comment(&mut self, now_ms: u64, command: CommentCommand) {
        if self
            .state
            .pending_comments
            .contains_key(&command.comment_id)
        {
            return;
        }
        self.state.idle_rescans = 0;
        // Capacity is enforced before the durable delivery claim across both
        // the snapshot's pending signals and this map. Folding must never
        // evict an acknowledged command.
        self.state.pending_comments.insert(
            command.comment_id,
            PendingComment {
                command,
                received_at_ms: now_ms,
                attempts: 0,
                next_attempt_at_ms: now_ms,
                in_flight: false,
                last_error: None,
                superseded_labels: BTreeSet::new(),
            },
        );
    }

    /// Offer a freshly read configuration file.
    pub fn on_config(
        &mut self,
        now_ms: u64,
        config: Config,
        source_sha: Option<Sha>,
    ) -> Result<ConfigUpdate, StateError> {
        self.on_config_with_source(now_ms, config, source_sha, ConfigSource::File)
    }

    /// Offer a freshly derived configuration and its source.
    ///
    /// Equal values need no invalidation, but still record whether this policy
    /// came from a file or live rules and which commit was read.
    pub fn on_config_with_source(
        &mut self,
        now_ms: u64,
        config: Config,
        source_sha: Option<Sha>,
        config_source: ConfigSource,
    ) -> Result<ConfigUpdate, StateError> {
        config
            .validate()
            .map_err(|error| StateError::Config(error.to_string()))?;

        if config == self.state.config {
            self.state.config_sha = source_sha;
            self.state.config_source = config_source;
            self.state.pending_config = None;
            return Ok(ConfigUpdate::Applied);
        }

        if self.state.core.active.is_some() {
            self.state.pending_config = Some(PendingConfig {
                config,
                config_sha: source_sha,
                config_source,
                requested_at_ms: now_ms,
            });
            return Ok(ConfigUpdate::Deferred);
        }

        self.install_config(now_ms, config, source_sha, config_source);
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
        self.install_config(
            now_ms,
            pending.config,
            pending.config_sha,
            pending.config_source,
        );
        Some(AppliedConfig {
            config: self.state.config.clone(),
            config_sha: self.state.config_sha.clone(),
        })
    }

    /// Operator action after investigating a fail-closed pause.
    ///
    /// Returns `false` without changing anything when a blocked squash still
    /// has a possibly-green App gate. Use the dashboard request path
    /// ([`Coordinator::apply_panel_request`]) to schedule the exact
    /// revocation; this direct method is for non-merge blocks and tests.
    pub fn resume(&mut self, now_ms: u64) -> bool {
        if self.state.blocked.as_ref().is_some_and(|blocked| {
            blocked.gate_revocation.is_some() || self.blocked_merge_gate_unresolved()
        }) {
            return false;
        }
        self.release_pause(now_ms);
        true
    }

    /// The blocked command is a merge whose gate may still be green.
    fn blocked_merge_gate_unresolved(&self) -> bool {
        let Some(blocked) = self.state.blocked.as_ref() else {
            return false;
        };
        let Some(command_id) = blocked.command_id else {
            return false;
        };
        let Some(entry) = self.state.outbox.get(&command_id) else {
            return false;
        };
        if !matches!(entry.command.action, Action::MergePullRequest { .. }) {
            return false;
        }
        self.state
            .session
            .merges
            .get(&command_id)
            .map(|intent| intent.gate_may_be_green)
            .unwrap_or(true)
    }

    fn release_pause(&mut self, now_ms: u64) {
        let paused_checks: Vec<PrNumber> =
            self.state.paused_check_published.keys().copied().collect();
        self.state.blocked = None;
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
        self.state.paused_check_published.clear();
        // Clearing the coordinator block also drops the mirrored core pause,
        // which lets the reducer pump the next queued pull request again.
        self.apply_core_event(now_ms, Event::ResumeQueue);
        // The core skips a check whose rendered content did not change. A
        // paused check did replace the visible run, so restore the normal
        // attempt explicitly for every PR whose check surface was overridden.
        for pr in paused_checks {
            self.publish_current_check(pr, now_ms);
        }
        // A paused surface for a PR whose status evidence was pruned cannot be
        // restored normally; never let that stale check run after resume.
        self.drop_paused_checks();
    }

    /// Apply one idempotent dashboard request.
    ///
    /// Callers must hold the repository's single-writer lock, reload the
    /// coordinator from storage, apply the request, and persist the state and
    /// [`Coordinator::take_events`] in one checkpoint. The pause checks and
    /// the resumed state are therefore re-evaluated against the same locked
    /// snapshot.
    pub fn apply_panel_request(&mut self, now_ms: u64, request: PanelRequest) -> PanelOutcome {
        if request.request_id.trim().is_empty()
            || request.request_id.len() > 128
            || request.actor.trim().is_empty()
            || request.actor.len() > 100
        {
            return PanelOutcome::rejected(PanelRejection::InvalidRequest);
        }
        if let Some(existing) = self.state.panel_requests.get(&request.request_id) {
            if existing.action == request.action.as_str() && existing.pr == request.pr {
                return PanelOutcome::Accepted(PanelAcceptance {
                    request_id: request.request_id,
                    duplicate: true,
                    deferred: existing.result == "accepted_deferred",
                });
            }
            return PanelOutcome::rejected(PanelRejection::IdempotencyConflict);
        }
        if !request.permission.allows(&request.action) {
            return PanelOutcome::rejected(PanelRejection::PermissionDenied);
        }
        self.reset_idle_backoff(now_ms);
        match request.action.clone() {
            PanelAction::Urgent => self.panel_urgent(now_ms, &request),
            PanelAction::Dequeue => self.panel_dequeue(now_ms, &request),
            PanelAction::Reconcile => self.panel_reconcile(now_ms, &request),
            PanelAction::Resume => self.panel_resume(now_ms, &request),
            PanelAction::Enqueue { urgent } => self.panel_enqueue(now_ms, &request, urgent),
            PanelAction::Pause { reason } => {
                self.panel_manual_hold(now_ms, &request, &reason, true, false)
            }
            PanelAction::Unpause => self.panel_manual_hold(now_ms, &request, "", false, false),
            PanelAction::Freeze { reason } => {
                self.panel_manual_hold(now_ms, &request, &reason, true, true)
            }
            PanelAction::Unfreeze => self.panel_manual_hold(now_ms, &request, "", false, true),
        }
    }

    /// Reject an Add only when a persisted, authoritative observation proves
    /// the pull request cannot enter this queue. No GitHub read happens here:
    /// an unobserved PR stays unknown and the asynchronous label write performs
    /// the final check.
    fn panel_admission_rejection(&self, now_ms: u64, pr: PrNumber) -> Option<PanelRejection> {
        let observation = self
            .state
            .observed_pull_requests
            .get(&pr)
            .filter(|observation| observation.is_fresh(now_ms));
        let (state, draft, base_ref, base_repo, head_repo) = if let Some(observation) = observation
        {
            (
                observation.state,
                observation.draft,
                observation.base_ref.as_str(),
                observation.base_repo_full_name.as_str(),
                observation.head_repo_full_name.as_str(),
            )
        } else {
            // Older checkpoints have no observation cache. Use a tracked
            // record only while the core still treats it as live queue state;
            // queued-label leftovers are stale evidence and fall through to the
            // async prewrite read.
            let record = self.state.core.pull_requests.get(&pr).filter(|_| {
                self.state
                    .core
                    .active
                    .as_ref()
                    .is_some_and(|active| active.pr == pr)
                    || self.state.core.queue.contains(&pr)
            })?;
            (
                record.state,
                record.draft,
                record.base_ref.as_str(),
                record.base_repo_full_name.as_str(),
                record.head_repo_full_name.as_str(),
            )
        };
        if state != PrState::Open {
            return Some(PanelRejection::PullRequestClosed);
        }
        if draft {
            return Some(PanelRejection::DraftPullRequest);
        }
        if base_ref != self.state.config.base {
            return Some(PanelRejection::BaseMismatch);
        }
        let repo = self.state.repo.as_str();
        let same_repo = !head_repo.is_empty()
            && head_repo.eq_ignore_ascii_case(repo)
            && (base_repo.is_empty() || base_repo.eq_ignore_ascii_case(repo));
        if !head_repo.is_empty() && !same_repo {
            return Some(PanelRejection::ForkNotSupported);
        }
        None
    }

    fn panel_enqueue(&mut self, now_ms: u64, request: &PanelRequest, urgent: bool) -> PanelOutcome {
        let Some(pr) = request.pr else {
            return PanelOutcome::rejected(PanelRejection::InvalidRequest);
        };
        if self.state.blocked.is_some() {
            return PanelOutcome::rejected(PanelRejection::QueueBlocked);
        }
        if self.state.core.active.as_ref().is_some_and(|active| {
            active.pr == pr
                && matches!(active.phase, mergespan_core::CandidatePhase::Merging { .. })
        }) {
            return PanelOutcome::rejected(PanelRejection::MergeInProgress);
        }
        if let Some(rejection) = self.panel_admission_rejection(now_ms, pr) {
            return PanelOutcome::rejected(rejection);
        }
        let generation = self
            .state
            .core
            .pull_requests
            .get(&pr)
            .map(|record| record.generation);
        let labels = std::iter::once(self.state.config.queue_label.clone())
            .chain(urgent.then(|| self.state.config.urgent_label.clone()))
            .collect::<Vec<_>>();
        let command_generation = generation.unwrap_or_default();
        let command_id = self.panel_command(
            pr,
            command_generation,
            Action::AddLabels {
                labels: labels.clone(),
                panel_add: false,
            },
        );
        if let Some(entry) = self.state.outbox.get_mut(&command_id) {
            entry.panel_add = Some(PanelAddAttribution {
                request_id: request.request_id.clone(),
                actor: request.actor.clone(),
                urgent,
                generation,
            });
        }
        for label in labels {
            self.record_panel_label(
                pr,
                PanelPending {
                    request_id: request.request_id.clone(),
                    action: "enqueue".to_owned(),
                    actor: request.actor.clone(),
                    permission: request.permission.as_str().to_owned(),
                    command_id: Some(command_id),
                    generation: Some(command_generation),
                    label,
                    expect_present: true,
                    requested_at_ms: now_ms,
                    removed_by_app: false,
                    awaiting_actor: None,
                    suppress: false,
                    lifecycle_emitted: false,
                },
            );
        }
        self.record_panel(request, now_ms, "requested");
        self.pending_events.push(QueueEvent::panel(
            EventKind::CommandRequested,
            Some(pr),
            generation,
            request.actor.clone(),
            request.request_id.clone(),
            EventDetail::CommandRequested {
                command: if urgent { "add_urgent" } else { "add" }.to_owned(),
                result: "requested".to_owned(),
                reason: None,
            },
        ));
        self.allocate_seq();
        PanelOutcome::Accepted(PanelAcceptance {
            request_id: request.request_id.clone(),
            duplicate: false,
            deferred: false,
        })
    }

    fn panel_manual_hold(
        &mut self,
        now_ms: u64,
        request: &PanelRequest,
        reason: &str,
        set: bool,
        freeze: bool,
    ) -> PanelOutcome {
        if self.state.blocked.is_some() {
            return PanelOutcome::rejected(PanelRejection::QueueBlocked);
        }
        let current = if freeze {
            self.state.core.freeze.as_ref()
        } else {
            self.state.core.manual_pause.as_ref()
        };
        if set == current.is_some() {
            return PanelOutcome::rejected(PanelRejection::NotPaused);
        }
        let control = mergespan_core::ManualControl {
            reason: reason.to_owned(),
            actor: request.actor.clone(),
            request_id: Some(request.request_id.clone()),
            at_ms: now_ms,
        };
        match (set, freeze) {
            (true, false) => self.apply_core_event(now_ms, Event::ManualPause(control)),
            (false, false) => self.apply_core_event(now_ms, Event::ManualResume(control)),
            (true, true) => self.apply_core_event(now_ms, Event::Freeze(control)),
            (false, true) => self.apply_core_event(now_ms, Event::Unfreeze(control)),
        }
        let applied = if freeze {
            self.state.core.freeze.is_some()
        } else {
            self.state.core.manual_pause.is_some()
        };
        if set && !applied {
            return PanelOutcome::rejected(PanelRejection::InvalidRequest);
        }
        if !set && !self.state.core.merge_hold() {
            if let Some(active) = &self.state.core.active {
                if let mergespan_core::CandidatePhase::PreparingMerge { command_id } = active.phase
                {
                    self.renew_ready_squash_deadline(command_id);
                }
            }
        }
        self.record_panel(request, now_ms, "accepted");
        self.allocate_seq();
        PanelOutcome::Accepted(PanelAcceptance {
            request_id: request.request_id.clone(),
            duplicate: false,
            deferred: false,
        })
    }

    fn panel_urgent(&mut self, now_ms: u64, request: &PanelRequest) -> PanelOutcome {
        let Some(pr) = request.pr else {
            return PanelOutcome::rejected(PanelRejection::InvalidRequest);
        };
        if self.state.core.paused.is_some() || self.state.blocked.is_some() {
            return PanelOutcome::rejected(PanelRejection::QueueBlocked);
        }
        let Some(record) = self.state.core.pull_requests.get(&pr) else {
            return PanelOutcome::rejected(PanelRejection::NotQueued);
        };
        if !self.state.core.queue.contains(&pr) {
            return PanelOutcome::rejected(PanelRejection::NotQueued);
        }
        let generation = record.generation;
        let label = self.state.config.urgent_label.clone();
        let command_id = self.panel_command(
            pr,
            generation,
            Action::AddLabel {
                label: label.clone(),
            },
        );
        self.panel_command(
            pr,
            generation,
            Action::Comment {
                body: crate::panel::operator_comment(PanelAction::Urgent, &request.actor),
                reply_to: None,
                check_failure: None,
            },
        );
        self.record_panel_label(
            pr,
            PanelPending {
                request_id: request.request_id.clone(),
                action: PanelAction::Urgent.as_str().to_owned(),
                actor: request.actor.clone(),
                permission: request.permission.as_str().to_owned(),
                command_id: Some(command_id),
                generation: Some(generation),
                label,
                expect_present: true,
                requested_at_ms: now_ms,
                removed_by_app: false,
                awaiting_actor: None,
                suppress: true,
                lifecycle_emitted: false,
            },
        );
        self.record_panel(request, now_ms, "accepted");
        self.panel_event(
            EventKind::Urgent,
            Some(pr),
            Some(generation),
            request,
            "accepted",
            None,
        );
        self.allocate_seq();
        PanelOutcome::Accepted(PanelAcceptance {
            request_id: request.request_id.clone(),
            duplicate: false,
            deferred: false,
        })
    }

    fn panel_dequeue(&mut self, now_ms: u64, request: &PanelRequest) -> PanelOutcome {
        let Some(pr) = request.pr else {
            return PanelOutcome::rejected(PanelRejection::InvalidRequest);
        };
        let Some(record) = self.state.core.pull_requests.get(&pr) else {
            return PanelOutcome::rejected(PanelRejection::NotQueued);
        };
        let active = self
            .state
            .core
            .active
            .as_ref()
            .filter(|active| active.pr == pr);
        if active.is_some_and(|active| {
            matches!(active.phase, mergespan_core::CandidatePhase::Merging { .. })
        }) {
            return PanelOutcome::rejected(PanelRejection::MergeInProgress);
        }
        let queued = self.state.core.queue.contains(&pr);
        if !queued && active.is_none() {
            return PanelOutcome::rejected(PanelRejection::NotQueued);
        }
        let generation = record.generation;
        // A core automatic unlabel is emitted together with the canonical
        // dequeued row. Replacing that command must still delete both labels
        // but cannot publish the same exit again.
        let exit_already_recorded = self.dequeue_exit_recorded(pr, generation);
        // A dequeue always asks GitHub to remove both owned labels, whatever
        // this PR's last observation showed. DELETE of an absent label is
        // idempotent, while a stale observation must not leave `urgent`
        // behind. The queue-label command owns the core's unlabel bookkeeping
        // only when no older in-flight DELETE still owns it.
        let labels = [
            self.state.config.queue_label.clone(),
            self.state.config.urgent_label.clone(),
        ];
        for label in labels {
            let is_queue = label == self.state.config.queue_label;
            let command_id = self.panel_command(
                pr,
                generation,
                Action::RemoveLabel {
                    label: label.clone(),
                },
            );
            if is_queue && !self.unlabel_pending_is_live(pr) {
                if let Some(record) = self.state.core.pull_requests.get_mut(&pr) {
                    record.unlabel_pending = Some(command_id);
                }
            }
            self.record_panel_label(
                pr,
                PanelPending {
                    request_id: request.request_id.clone(),
                    action: PanelAction::Dequeue.as_str().to_owned(),
                    actor: request.actor.clone(),
                    permission: request.permission.as_str().to_owned(),
                    command_id: Some(command_id),
                    generation: Some(generation),
                    label,
                    expect_present: false,
                    requested_at_ms: now_ms,
                    removed_by_app: false,
                    awaiting_actor: None,
                    suppress: false,
                    lifecycle_emitted: is_queue && exit_already_recorded,
                },
            );
        }
        self.panel_command(
            pr,
            generation,
            Action::Comment {
                body: crate::panel::operator_comment(PanelAction::Dequeue, &request.actor),
                reply_to: None,
                check_failure: None,
            },
        );
        self.record_panel(request, now_ms, "accepted");
        self.pending_events.push(QueueEvent::panel(
            EventKind::CommandRequested,
            Some(pr),
            Some(generation),
            request.actor.clone(),
            request.request_id.clone(),
            EventDetail::CommandRequested {
                command: "dequeue".to_owned(),
                result: "requested".to_owned(),
                reason: None,
            },
        ));
        self.allocate_seq();
        PanelOutcome::Accepted(PanelAcceptance {
            request_id: request.request_id.clone(),
            duplicate: false,
            deferred: false,
        })
    }

    fn panel_reconcile(&mut self, now_ms: u64, request: &PanelRequest) -> PanelOutcome {
        if self.state.blocked.is_some() {
            return PanelOutcome::rejected(PanelRejection::QueueBlocked);
        }
        self.state.reconcile_requested_at_ms = Some(now_ms);
        self.record_panel(request, now_ms, "accepted");
        self.panel_event(
            EventKind::ReconcileRequested,
            None,
            None,
            request,
            "accepted",
            None,
        );
        self.allocate_seq();
        PanelOutcome::Accepted(PanelAcceptance {
            request_id: request.request_id.clone(),
            duplicate: false,
            deferred: false,
        })
    }

    fn record_panel_label(&mut self, pr: PrNumber, pending: PanelPending) {
        if pending.permission != "comment" {
            for comment in self.state.pending_comments.values_mut() {
                if comment.command.number == pr {
                    comment.superseded_labels.insert(pending.label.clone());
                }
            }
        } else if let Some(entry) = pending
            .command_id
            .and_then(|id| self.state.outbox.get_mut(&id))
        {
            entry.comment_reply_owner = pending.comment_reply_owner();
        }
        if !pending.expect_present && pending.lifecycle_emitted {
            if let Some(generation) = pending.generation {
                self.state.recorded_exits.insert(pr, generation);
            }
        }
        let labels = self.state.pending_panel.entry(pr).or_default();
        if let Some(previous) = labels.insert(pending.label.clone(), pending) {
            // A different request cannot inherit proof or a parked transition.
            self.pending_events.extend(previous.awaiting_actor);
        }
    }

    fn dequeue_exit_recorded(&self, pr: PrNumber, generation: Generation) -> bool {
        self.state.recorded_exits.get(&pr) == Some(&generation)
            || self
                .state
                .core
                .pull_requests
                .get(&pr)
                .is_some_and(|record| {
                    record
                        .unlabel_pending
                        .is_some_and(|id| id < PANEL_COMMAND_ID_BASE)
                })
            || self
                .state
                .pending_panel
                .get(&pr)
                .and_then(|labels| labels.get(&self.state.config.queue_label))
                .is_some_and(|pending| {
                    !pending.expect_present
                        && pending.lifecycle_emitted
                        && pending.generation == Some(generation)
                })
    }

    fn confirm_label_removal(&mut self, pr: PrNumber, label: &str, id: CommandId) {
        let current_generation = self
            .state
            .core
            .pull_requests
            .get(&pr)
            .map(|record| record.generation)
            .unwrap_or_default();
        let Some(pending) = self
            .state
            .pending_panel
            .get_mut(&pr)
            .and_then(|labels| labels.get_mut(label))
            .filter(|pending| !pending.expect_present && pending.command_id == Some(id))
        else {
            return;
        };
        pending.removed_by_app = true;
        if label == self.state.config.queue_label && !pending.lifecycle_emitted {
            let observed = pending.awaiting_actor.take();
            let generation = pending.generation.unwrap_or(current_generation);
            self.pending_events.push(Self::dequeue_event(
                pr,
                generation,
                pending,
                observed.as_ref(),
            ));
            pending.lifecycle_emitted = true;
            if generation == current_generation && generation != 0 {
                self.state.recorded_exits.insert(pr, generation);
            }
        }
    }

    fn dequeue_event(
        pr: PrNumber,
        generation: Generation,
        pending: &PanelPending,
        observed: Option<&QueueEvent>,
    ) -> QueueEvent {
        let detail = EventDetail::Dequeued {
            reason: DequeueReason::Panel,
            message: None,
            failing_check: None,
            details_url: None,
            base_check_failure: None,
            old_head: None,
            new_head: None,
        };
        let mut event = if pending.permission == "comment" {
            QueueEvent::comment(
                EventKind::Dequeued,
                pr,
                Some(generation),
                pending.actor.clone(),
                pending.request_id.clone(),
                detail,
            )
        } else {
            QueueEvent::panel(
                EventKind::Dequeued,
                Some(pr),
                Some(generation),
                pending.actor.clone(),
                pending.request_id.clone(),
                detail,
            )
        };
        if let Some(observed) = observed {
            event.shas.clone_from(&observed.shas);
            event.generation = observed.generation;
        }
        event
    }

    fn panel_resume(&mut self, now_ms: u64, request: &PanelRequest) -> PanelOutcome {
        if !request.acknowledged {
            return PanelOutcome::rejected(PanelRejection::AcknowledgmentRequired);
        }
        let Some(pr) = request.pr else {
            return PanelOutcome::rejected(PanelRejection::InvalidRequest);
        };
        let paused_pr = self
            .state
            .core
            .paused
            .as_ref()
            .and_then(|pause| pause.pr)
            .or_else(|| self.state.blocked.as_ref().and_then(|blocked| blocked.pr));
        if self.state.core.paused.is_none() && self.state.blocked.is_none() {
            return PanelOutcome::rejected(PanelRejection::NotPaused);
        }
        if paused_pr != Some(pr) {
            return PanelOutcome::rejected(PanelRejection::PausedPullRequestMismatch);
        }

        if let Some(blocked) = self.state.blocked.clone() {
            if blocked.gate_revocation.is_none()
                && self.blocked_merge_gate_unresolved()
                && self
                    .schedule_gate_revocation(now_ms, request, &blocked)
                    .is_err()
            {
                return PanelOutcome::rejected(PanelRejection::GateIdentityUnavailable);
            }
            if self
                .state
                .blocked
                .as_ref()
                .is_some_and(|blocked| blocked.gate_revocation.is_some())
            {
                // Accepted but the queue stays paused until the exact App gate
                // is confirmed revoked. Exactly one panel event records the
                // operation; its result says the effect is deferred.
                self.record_panel(request, now_ms, "accepted_deferred");
                self.panel_event(
                    EventKind::Resumed,
                    Some(pr),
                    Some(blocked.command_id.unwrap_or_default()),
                    request,
                    "accepted_deferred",
                    None,
                );
                self.allocate_seq();
                return PanelOutcome::Accepted(PanelAcceptance {
                    request_id: request.request_id.clone(),
                    duplicate: false,
                    deferred: true,
                });
            }
        }

        // Recheck the pause against the same locked snapshot immediately
        // before applying the resume.
        if self.paused_pr() != Some(pr) {
            return PanelOutcome::rejected(PanelRejection::PausedPullRequestMismatch);
        }
        let generation = self
            .state
            .core
            .active
            .as_ref()
            .map(|active| active.generation);
        self.release_pause(now_ms);
        self.sync_active_environment(now_ms);
        self.record_panel(request, now_ms, "accepted");
        self.panel_event(
            EventKind::Resumed,
            Some(pr),
            generation,
            request,
            "accepted",
            None,
        );
        self.allocate_seq();
        PanelOutcome::Accepted(PanelAcceptance {
            request_id: request.request_id.clone(),
            duplicate: false,
            deferred: false,
        })
    }

    fn paused_pr(&self) -> Option<PrNumber> {
        self.state
            .core
            .paused
            .as_ref()
            .and_then(|pause| pause.pr)
            .or_else(|| self.state.blocked.as_ref().and_then(|blocked| blocked.pr))
    }

    fn record_panel(&mut self, request: &PanelRequest, now_ms: u64, result: &str) {
        insert_panel_record(
            &mut self.state.panel_requests,
            request.request_id.clone(),
            PanelRecord {
                action: request.action.as_str().to_owned(),
                pr: request.pr,
                actor: request.actor.clone(),
                permission: request.permission.as_str().to_owned(),
                accepted_at_ms: now_ms,
                result: result.to_owned(),
                confirmed: false,
            },
        );
    }

    fn panel_event(
        &mut self,
        kind: EventKind,
        pr: Option<PrNumber>,
        generation: Option<Generation>,
        request: &PanelRequest,
        result: &str,
        reason: Option<DequeueReason>,
    ) {
        self.pending_events.push(QueueEvent::panel(
            kind,
            pr,
            generation,
            request.actor.clone(),
            request.request_id.clone(),
            EventDetail::Panel {
                action: request.action.as_str().to_owned(),
                actor: request.actor.clone(),
                permission: request.permission.as_str().to_owned(),
                result: result.to_owned(),
                reason,
            },
        ));
    }

    /// Allocate a dashboard command id outside the core's id space.
    fn panel_command(&mut self, pr: PrNumber, generation: Generation, action: Action) -> CommandId {
        let id = self.state.next_panel_id;
        self.state.next_panel_id = id.saturating_add(1);
        self.enqueue(Command {
            id,
            pr,
            generation,
            action,
        });
        id
    }

    fn schedule_gate_revocation(
        &mut self,
        now_ms: u64,
        request: &PanelRequest,
        blocked: &BlockedState,
    ) -> Result<(), ()> {
        let Some(merge_command_id) = blocked.command_id else {
            return Err(());
        };
        let Some(intent) = self.state.session.merges.get(&merge_command_id).cloned() else {
            return Err(());
        };
        let Some(entry) = self.state.outbox.get(&merge_command_id) else {
            return Err(());
        };
        if !matches!(entry.command.action, Action::MergePullRequest { .. }) {
            return Err(());
        }
        let id = self.state.next_panel_id;
        self.state.next_panel_id = id.saturating_add(1);
        self.enqueue(Command {
            id,
            pr: intent.pr,
            generation: intent.generation,
            action: Action::PublishCheckRun {
                name: CHECK_NAME.into(),
                head_sha: intent.head_sha.clone(),
                state: CheckState::Failure,
                title: None,
                summary: "MergeSpan revoked the merge authorization before resuming the queue"
                    .to_owned(),
                details_url: None,
            },
        });
        if let Some(blocked) = self.state.blocked.as_mut() {
            blocked.gate_revocation = Some(GateRevocation {
                revocation_command_id: id,
                merge_command_id,
                pr: intent.pr,
                generation: intent.generation,
                head_sha: intent.head_sha,
                request_id: Some(request.request_id.clone()),
                attempts: 0,
                next_attempt_at_ms: now_ms,
                last_error: None,
            });
        }
        Ok(())
    }

    fn bind_gate_revocation(&mut self, command: &Command, revocation: &GateRevocation) -> bool {
        let merge_id = revocation.merge_command_id;
        let matches = |pr, generation, head: &str| {
            pr == revocation.pr
                && generation == revocation.generation
                && head == revocation.head_sha
        };
        if !matches!(&command.action, Action::PublishCheckRun { name, state: CheckState::Failure, head_sha, .. }
            if name == CHECK_NAME && matches(command.pr, command.generation, head_sha))
            || !self
                .state
                .session
                .merges
                .get(&merge_id)
                .is_some_and(|intent| matches(intent.pr, intent.generation, &intent.head_sha))
        {
            return false;
        }
        // GateRevocation and the original merge intent predate the session
        // index. Rebuild it on dispatch, even for a pre-attempt checkpoint.
        self.state
            .session
            .revocation_merges
            .insert(command.id, merge_id);
        true
    }

    fn is_gate_revocation(&self, id: CommandId) -> Option<GateRevocation> {
        self.state
            .blocked
            .as_ref()
            .and_then(|blocked| blocked.gate_revocation.as_ref())
            .filter(|revocation| revocation.revocation_command_id == id)
            .cloned()
    }

    /// The only command allowed to run while a resume waits for gate
    /// revocation. It never leaves the outbox on failure: the queue stays
    /// paused and retries until the exact App check is confirmed revoked.
    fn apply_gate_revocation_work(
        &mut self,
        now_ms: u64,
        id: CommandId,
        revocation: &GateRevocation,
        outcome: Result<CommandExecution, String>,
    ) -> Result<(), ApplyError> {
        match outcome {
            Ok(CommandExecution::Settle(CommandOutcome::Completed)) => {
                self.confirm_gate_revocation(now_ms, revocation);
                Ok(())
            }
            Ok(CommandExecution::Settle(outcome)) => {
                let message = format!("gate revocation failed closed: {outcome:?}");
                self.retry_gate_revocation(now_ms, id, message);
                Ok(())
            }
            Ok(CommandExecution::Retry(message)) => {
                self.retry_gate_revocation(now_ms, id, message);
                Ok(())
            }
            Ok(CommandExecution::Blocked(message)) => {
                self.retry_gate_revocation(now_ms, id, message);
                Ok(())
            }
            Ok(
                CommandExecution::Event(_)
                | CommandExecution::CheckFailureEvidence(_)
                | CommandExecution::LabelRemoved
                | CommandExecution::SquashPreflightVetoed
                | CommandExecution::DefaultBranchDrift { .. },
            ) => Err(ApplyError::ResultMismatch),
            Err(message) => {
                self.retry_gate_revocation(now_ms, id, message);
                Ok(())
            }
        }
    }

    fn retry_gate_revocation(&mut self, now_ms: u64, id: CommandId, message: String) {
        let attempts = self
            .state
            .blocked
            .as_ref()
            .and_then(|blocked| blocked.gate_revocation.as_ref())
            .map(|revocation| revocation.attempts)
            .unwrap_or_default();
        let retry_at = now_ms.saturating_add(backoff_ms(attempts.saturating_add(1)));
        if let Some(entry) = self.state.outbox.get_mut(&id) {
            entry.phase = OutboxPhase::Ready;
            entry.next_attempt_at_ms = retry_at;
            entry.last_error = Some(message.clone());
        }
        if let Some(blocked) = self.state.blocked.as_mut() {
            if let Some(gate) = blocked.gate_revocation.as_mut() {
                gate.attempts = gate.attempts.saturating_add(1);
                gate.next_attempt_at_ms = retry_at;
                gate.last_error = Some(message);
            }
        }
    }

    fn confirm_gate_revocation(&mut self, now_ms: u64, revocation: &GateRevocation) {
        // Only the exact generation and head may be released. A missing or
        // drifted intent leaves the queue paused for manual investigation.
        let confirmed = self
            .state
            .session
            .merges
            .get_mut(&revocation.merge_command_id)
            .is_some_and(|intent| {
                let matches = intent.head_sha == revocation.head_sha
                    && intent.generation == revocation.generation
                    && intent.pr == revocation.pr;
                if matches {
                    intent.gate_may_be_green = false;
                }
                matches
            });
        if !confirmed {
            if let Some(blocked) = self.state.blocked.as_mut() {
                if let Some(gate) = blocked.gate_revocation.as_mut() {
                    gate.last_error =
                        Some("revocation identity changed; queue stays paused".into());
                    gate.next_attempt_at_ms = now_ms.saturating_add(BACKOFF_MAX_MS);
                }
            }
            return;
        }
        self.state.outbox.remove(&revocation.revocation_command_id);
        self.state
            .session
            .revocation_merges
            .remove(&revocation.revocation_command_id);
        self.release_pause(now_ms);
        self.sync_active_environment(now_ms);
    }
    /// True when at least one append-only feedback command may run now. This
    /// is the read-only counterpart of the blocked feedback selection.
    fn blocked_feedback_work_due(&self, now_ms: u64) -> bool {
        self.state.outbox.values().any(|entry| {
            !entry.superseded
                && is_blocked_feedback(&entry.command.action)
                && match entry.phase {
                    OutboxPhase::Ready | OutboxPhase::Ambiguous => {
                        now_ms >= entry.next_attempt_at_ms
                    }
                    OutboxPhase::Sending | OutboxPhase::Recovering | OutboxPhase::Reading => true,
                    OutboxPhase::Blocked => false,
                }
        })
    }

    /// Produce at most one serial side effect. This is the only entry point
    /// that may lead to a GitHub call.
    pub fn on_alarm(&mut self, now_ms: u64) -> Option<Work> {
        if self.state.blocked.is_some() {
            // Re-assert the feedback surface on every wake. This also repairs
            // a checkpoint written before the mirrored pause existed, before
            // any read-only discovery can observe a new pull request.
            let repaired = self.ensure_blocked_pause();
            self.publish_status_comments(now_ms);
            self.publish_blocked_checks(now_ms);
            if repaired {
                // Persist the mirrored pause and its feedback before the next
                // slice is allowed to discover a newly tagged pull request.
                // A due revocation or due feedback is safe to run first: its
                // effect path checkpoints this repair before the network call.
                let revocation_due = self
                    .state
                    .blocked
                    .as_ref()
                    .and_then(|blocked| blocked.gate_revocation.as_ref())
                    .is_some_and(|revocation| now_ms >= revocation.next_attempt_at_ms);
                if !revocation_due && !self.blocked_feedback_work_due(now_ms) {
                    return None;
                }
            }
            // A fail-closed block normally stops the queue. The only
            // exceptions are the operator's exact App gate revocation, a
            // comment-scoped feedback reply, and an already-queued `confused`
            // rejection. The latter two are append-only: they cannot mutate
            // queue or label state while the queue is blocked.
            if let Some(revocation) = self
                .state
                .blocked
                .as_ref()
                .and_then(|blocked| blocked.gate_revocation.as_ref())
            {
                if now_ms >= revocation.next_attempt_at_ms {
                    if let Some(work) =
                        self.advance_outbox(revocation.revocation_command_id, now_ms)
                    {
                        return Some(work);
                    }
                }
            }
            // During the exact revocation's backoff, safe feedback and
            // discovery still run. The revocation keeps its exact check id
            // and is selected first again as soon as it is due.
            let replies: Vec<CommandId> = self
                .state
                .outbox
                .iter()
                .filter(|(_, entry)| is_blocked_feedback(&entry.command.action))
                .map(|(id, _)| *id)
                .collect();
            for id in replies {
                if let Some(work) = self.advance_outbox(id, now_ms) {
                    return Some(work);
                }
            }
            // Read-only discovery for a pull request tagged during the pause.
            // Applying its observation cannot start a candidate because the
            // core is parked, so only display feedback can be produced.
            return self.next_blocked_hint_work(now_ms);
        }
        // Revoke and reconcile a skipped PUT before a timer or hint can
        // discard its attempt, even if the gate has already been revoked.
        if let Some(id) = self.unsent_squash_recovery() {
            return self.advance_outbox(id, now_ms);
        }

        // A confirmed default-branch drift fails closed. Only an already
        // issued squash recovery may proceed; every other mutation, hint and
        // poll waits for the restore probe so the queue never rebinds.
        if self.state.default_branch_drift.is_some() {
            if let Some(work) = self.next_outbox_work(now_ms) {
                return Some(work);
            }
            return self.next_reconcile_work(now_ms);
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
        if !self.active_panel_dequeue_paused() {
            self.apply_core_event(now_ms, Event::Timer { now_ms });
        }
        self.prune_outbox();
        self.compact_history();
        self.sync_active_environment(now_ms);

        if let Some(work) = self.next_outbox_work(now_ms) {
            return Some(work);
        }
        if let Some(work) = self.next_comment_work(now_ms) {
            return Some(work);
        }
        if let Some(work) = self.next_hint_work(now_ms) {
            return Some(work);
        }
        if let Some(work) = self.next_poll_work(now_ms) {
            return Some(work);
        }
        if let Some(work) = self.next_reconcile_work(now_ms) {
            return Some(work);
        }
        self.next_status_work(now_ms)
    }

    /// Earliest instant at which [`Self::on_alarm`] should run again.
    ///
    /// `None` while a hard block has neither an operator gate revocation, one
    /// append-only feedback command, nor one read-only hint for a pull request
    /// tagged during the pause to finish.
    pub fn next_alarm_at_ms(&self, now_ms: u64) -> Option<u64> {
        if let Some(blocked) = &self.state.blocked {
            // A pending operator-resume gate revocation, feedback and
            // read-only discovery of a newly tagged pull request may still
            // wake a blocked queue. The revocation is prioritized when due;
            // during its backoff the other safe work may run. No critical
            // command may.
            let mut next = blocked
                .gate_revocation
                .as_ref()
                .map(|revocation| revocation.next_attempt_at_ms.max(now_ms));
            for entry in self.state.outbox.values() {
                if !is_blocked_feedback(&entry.command.action) {
                    continue;
                }
                let at = match entry.phase {
                    OutboxPhase::Ready | OutboxPhase::Ambiguous => entry.next_attempt_at_ms,
                    OutboxPhase::Sending | OutboxPhase::Recovering | OutboxPhase::Reading => now_ms,
                    OutboxPhase::Blocked => continue,
                };
                next = Some(next.map_or(at, |current: u64| current.min(at)));
            }
            for (number, hint) in &self.state.hints {
                if !self.state.blocked_hint_discovery(*number) {
                    continue;
                }
                let at = if hint.in_flight {
                    now_ms
                } else {
                    hint.next_attempt_at_ms
                };
                next = Some(next.map_or(at, |current: u64| current.min(at)));
            }
            return next.map(|at| at.max(now_ms));
        }
        if let Some(id) = self.unsent_squash_recovery() {
            let entry = self.state.outbox.get(&id)?;
            return Some(entry.next_attempt_at_ms.max(now_ms));
        }

        if self.state.default_branch_drift.is_some() {
            let mut next: Option<u64> = Some(self.state.next_reconcile_at_ms.max(now_ms));
            for (id, entry) in &self.state.outbox {
                if self.default_branch_drift_barred(*id, &entry.command) {
                    continue;
                }
                let at = match entry.phase {
                    OutboxPhase::Ready | OutboxPhase::Ambiguous => entry.next_attempt_at_ms,
                    OutboxPhase::Sending | OutboxPhase::Recovering | OutboxPhase::Reading => now_ms,
                    OutboxPhase::Blocked => continue,
                };
                next = Some(next.map_or(at, |current| current.min(at)));
            }
            return next;
        }

        let merge_pr = self.unresolved_merge_pr();
        let mut next: Option<u64> = if merge_pr.is_some() {
            // Reconciliation must not mask verification after a squash handoff.
            None
        } else {
            Some(self.state.next_reconcile_at_ms)
        };

        for (id, entry) in &self.state.outbox {
            if !self.command_is_relevant(&entry.command)
                || self.squash_preflight_barred(&entry.command)
                || self.merge_hold_barred(*id, entry)
                || self.candidate_pause_barred(entry)
                || self.check_failure_notice_barred(&entry.command)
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

        let mut oldest_comment: BTreeMap<PrNumber, (u64, u64)> = BTreeMap::new();
        for (id, pending) in &self.state.pending_comments {
            let key = (pending.received_at_ms, *id);
            oldest_comment
                .entry(pending.command.number)
                .and_modify(|current| {
                    if key < *current {
                        *current = key;
                    }
                })
                .or_insert(key);
        }
        for (id, pending) in &self.state.pending_comments {
            if oldest_comment.get(&pending.command.number) != Some(&(pending.received_at_ms, *id)) {
                continue;
            }
            let at = if pending.in_flight {
                now_ms
            } else {
                pending.next_attempt_at_ms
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

        if let Some(requested) = self.state.reconcile_requested_at_ms {
            if merge_pr.is_none() {
                next = Some(next.map_or(requested, |current| current.min(requested)));
            }
        }

        for pending in self.state.pending_panel.values().flat_map(BTreeMap::values) {
            if pending.awaiting_actor.is_some() {
                let at = pending.requested_at_ms.saturating_add(PANEL_ECHO_TTL_MS);
                next = Some(next.map_or(at, |current| current.min(at)));
            }
        }

        if let Some(active) = &self.state.core.active {
            if matches!(
                active.phase,
                mergespan_core::CandidatePhase::Validating
                    | mergespan_core::CandidatePhase::Verifying { .. }
                    | mergespan_core::CandidatePhase::PreparingMerge { .. }
            ) && !self.panel_dequeue_paused(active.pr)
            {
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
            WorkKey::VerifyDefault => self.apply_verify_default_work(now_ms, result)?,
            WorkKey::ReconcilePull { plan, number } => {
                self.apply_reconcile_pull_work(now_ms, plan, number, result)?
            }
            WorkKey::Comment(comment_id) => self.apply_comment_work(now_ms, comment_id, result)?,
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
        let ids: Vec<CommandId> = self
            .state
            .outbox
            .iter()
            .filter(|(_, entry)| !is_status_comment(&entry.command.action))
            .map(|(id, _)| *id)
            .collect();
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

    /// Status comments are display-only and deliberately run after reads,
    /// polls and reconciliation. They must never preempt queue work, but they
    /// also must not starve while a critical command backs off.
    fn next_status_work(&mut self, now_ms: u64) -> Option<Work> {
        let ids: Vec<CommandId> = self
            .state
            .outbox
            .iter()
            .filter(|(_, entry)| is_status_comment(&entry.command.action))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if !self.state.outbox.contains_key(&id) {
                continue;
            }
            let barred = self
                .state
                .outbox
                .get(&id)
                .is_some_and(|entry| self.default_branch_drift_barred(id, &entry.command));
            if barred {
                continue;
            }
            if let Some(work) = self.advance_outbox(id, now_ms) {
                return Some(work);
            }
        }
        None
    }

    fn advance_outbox(&mut self, id: CommandId, now_ms: u64) -> Option<Work> {
        if let Some(revocation) = self.is_gate_revocation(id) {
            if now_ms < revocation.next_attempt_at_ms {
                return None;
            }
            let command = self
                .state
                .outbox
                .get(&id)
                .map(|entry| entry.command.clone());
            if !command.is_some_and(|command| self.bind_gate_revocation(&command, &revocation)) {
                self.retry_gate_revocation(
                    now_ms,
                    id,
                    "gate revocation identity is unavailable; queue stays paused".into(),
                );
                return None;
            }
        }
        let entry = self.state.outbox.get(&id)?.clone();
        if entry.superseded {
            // Never replay an old conflicting label write on top of the newer
            // intent. A handed-off attempt that still returns is settled by
            // apply_command_work; this path is only a crash/abandoned replay.
            self.state.outbox.remove(&id);
            self.state.session.revocation_merges.remove(&id);
            self.clear_unlabel_owner(entry.command.pr, id);
            return None;
        }
        if self.default_branch_drift_barred(id, &entry.command) {
            return None;
        }
        if !self.command_is_relevant(&entry.command) {
            self.state.outbox.remove(&id);
            self.state.session.revocation_merges.remove(&id);
            return None;
        }
        if self.squash_preflight_barred(&entry.command)
            || self.merge_hold_barred(id, &entry)
            || self.candidate_pause_barred(&entry)
            || self.check_failure_notice_barred(&entry.command)
        {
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
        // Don't add an advisory read ahead of another candidate's deadline.
        // Checkpoint the existing fallback body before sending it.
        if let Action::Comment { check_failure, .. } = &mut entry.command.action {
            if self.state.core.active.is_some() && check_failure.take().is_some() {
                self.state
                    .outbox
                    .insert(id, OutboxEntry::ready(entry.command.clone()));
            }
        }
        // Dashboard Adds need their fork guard on every replay. The flag is
        // transient: linked commands carry durable `panel_add` attribution,
        // while an unlinked legacy panel-id bundle is still selected by the
        // same fallback. The persisted action remains the old `add_labels`.
        if entry.panel_add.is_some()
            || (id >= PANEL_COMMAND_ID_BASE && entry.comment_reply_owner.is_none())
        {
            if let Action::AddLabels { panel_add, .. } = &mut entry.command.action {
                *panel_add = true;
            }
        }
        let class = action_class(&entry.command.action);
        if self.unsent_squash_recovery() != Some(id) {
            let deadline = self.squash_validation_deadline(&entry.command);
            if let Action::MergePullRequest {
                validation_deadline_at_ms,
                ..
            } = &mut entry.command.action
            {
                *validation_deadline_at_ms = deadline;
            }
        }
        let status_comment = is_status_comment(&entry.command.action);
        if status_comment && recovery {
            // Old binaries marked the whole read/POST path Sending. Migrate
            // that uncertainty before a read-only replay can expire.
            let intent = self
                .state
                .session
                .status_comments
                .entry(entry.command.pr)
                .or_insert_with(|| StatusCommentIntent {
                    generation: entry.command.generation,
                    marker_prefix: STATUS_MARKER_PREFIX.to_owned(),
                    comment_id: None,
                    body_hash: None,
                    ambiguous_create: None,
                });
            intent.ambiguous_create.get_or_insert(id);
        }
        let phase = if status_comment {
            // The initial read cannot create anything. The separate claim
            // checkpoint, not the outbox phase, fences a possible POST.
            OutboxPhase::Reading
        } else if recovery {
            OutboxPhase::Recovering
        } else if class == ActionClass::Read
            || matches!(entry.command.action, Action::MergePullRequest { .. })
        {
            OutboxPhase::Reading
        } else {
            OutboxPhase::Sending
        };
        let seq = self.allocate_seq();
        {
            let current = self.state.outbox.get_mut(&id)?;
            current.phase = phase;
            current.attempts = current.attempts.saturating_add(1);
            current.last_attempt_at_ms = Some(now_ms);
            current.next_attempt_at_ms = now_ms;
            if matches!(entry.command.action, Action::MergePullRequest { .. }) {
                current.command = entry.command.clone();
                current.issued_seq = Some(seq);
            }
        }
        Some(self.work(
            WorkKey::Command(id),
            seq,
            WorkOp::Command(entry.command),
            recovery,
            now_ms,
        ))
    }

    // -----------------------------------------------------------------------
    // Comment commands
    // -----------------------------------------------------------------------

    fn next_comment_work(&mut self, now_ms: u64) -> Option<Work> {
        // Verification can back off on permission/PR reads, but a newer
        // command for the same PR must not be authorized first and then be
        // clobbered by the older one. Only the chronologically oldest pending
        // command per PR is eligible; different PRs remain independent.
        let mut oldest: BTreeMap<PrNumber, (u64, u64)> = BTreeMap::new();
        for (id, pending) in &self.state.pending_comments {
            let key = (pending.received_at_ms, *id);
            oldest
                .entry(pending.command.number)
                .and_modify(|current| {
                    if key < *current {
                        *current = key;
                    }
                })
                .or_insert(key);
        }
        let mut due: Vec<(u64, u64)> = self
            .state
            .pending_comments
            .iter()
            .filter(|(id, pending)| {
                oldest.get(&pending.command.number) == Some(&(pending.received_at_ms, **id))
                    && (pending.in_flight || now_ms >= pending.next_attempt_at_ms)
            })
            .map(|(id, pending)| (pending.received_at_ms, *id))
            .collect();
        due.sort_unstable();
        let id = due.first().map(|(_, id)| *id)?;
        let seq = self.allocate_seq();
        if let Some(pending) = self.state.pending_comments.get_mut(&id) {
            pending.in_flight = true;
            pending.attempts = pending.attempts.saturating_add(1);
            pending.next_attempt_at_ms = now_ms;
        }
        Some(self.work(
            WorkKey::Comment(id),
            seq,
            WorkOp::Comment { comment_id: id },
            false,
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

        if self.state.default_branch_drift.is_some() {
            // Fail closed: nothing but an already-issued squash recovery may
            // run. Restoration is probed on the reconcile cadence; an operator
            // Reconcile request cannot override or rebind a drifted queue.
            if merge_unresolved.is_some() || now_ms < self.state.next_reconcile_at_ms {
                return None;
            }
            let seq = self.allocate_seq();
            return Some(self.work(
                WorkKey::VerifyDefault,
                seq,
                WorkOp::VerifyDefaultBranch,
                false,
                now_ms,
            ));
        }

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

        let requested = self.state.reconcile_requested_at_ms;
        let due = self.state.next_reconcile_at_ms;
        if merge_unresolved.is_some() || now_ms < due.min(requested.unwrap_or(u64::MAX)) {
            return None;
        }

        let generation = self.state.next_plan_generation.saturating_add(1);
        self.state.next_plan_generation = generation;
        self.state.reconcile_requested_at_ms = None;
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

    /// Apply the result of a drift restore probe.
    ///
    /// A confirmed match clears only this hold; a mismatch refreshes the
    /// diagnostic and never rebinds. A read failure retries with the normal
    /// reconcile backoff and changes nothing else.
    fn apply_verify_default_work(
        &mut self,
        now_ms: u64,
        result: WorkResult,
    ) -> Result<(), ApplyError> {
        let WorkResult::DefaultBranch(result) = result else {
            return Err(ApplyError::ResultMismatch);
        };
        let Some(bound) = self
            .state
            .default_branch_drift
            .as_ref()
            .map(|drift| drift.bound.clone())
        else {
            return Err(ApplyError::StaleWork);
        };
        match result {
            Ok(current) if current == bound => {
                self.state.default_branch_drift = None;
                self.state.reconcile_attempts = 0;
                self.state.next_reconcile_at_ms = now_ms;
                Ok(())
            }
            Ok(current) => {
                self.note_default_branch_drift(now_ms, current);
                self.state.next_reconcile_at_ms = now_ms.saturating_add(DRIFT_RECHECK_MS);
                Ok(())
            }
            Err(_) => {
                self.state.reconcile_attempts = self.state.reconcile_attempts.saturating_add(1);
                self.state.next_reconcile_at_ms =
                    now_ms.saturating_add(backoff_ms(self.state.reconcile_attempts));
                Ok(())
            }
        }
    }

    fn note_default_branch_drift(&mut self, now_ms: u64, current: String) {
        self.state.default_branch_drift = Some(DefaultBranchDrift {
            bound: self.state.config.base.clone(),
            current,
            at_ms: now_ms,
        });
    }

    fn finish_list(&mut self, now_ms: u64, observations: Vec<PullRequestObservation>) {
        let mut listed = BTreeSet::new();
        for observation in observations {
            listed.insert(observation.number);
            self.apply_observation(now_ms, observation);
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
            self.state.last_reconcile_result = Some("ok".to_owned());
            self.state.reconcile_attempts = 0;
            self.schedule_next_reconcile(now_ms);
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

    /// True only when a completed rescan found no active candidate, no queued
    /// pull request and no outstanding work. A manual hold or safety pause is
    /// not idle: its existing wakeup contract stays in charge.
    /// Accepted work invalidates the idle counter and shortens the already
    /// armed rescan to the normal one-minute cadence. Without the deadline
    /// change the queue would keep sleeping for the old capped interval while
    /// claiming a fresh counter.
    fn reset_idle_backoff(&mut self, now_ms: u64) {
        self.state.idle_rescans = 0;
        let normal = now_ms.saturating_add(FULL_RECONCILE_MS);
        if self.state.next_reconcile_at_ms > normal {
            self.state.next_reconcile_at_ms = normal;
        }
    }

    fn idle_for_backoff(&self) -> bool {
        self.state.core.active.is_none()
            && self.state.core.queue.is_empty()
            && self.state.outbox.is_empty()
            && self.state.hints.is_empty()
            && self.state.pending_comments.is_empty()
            && self.state.reconcile_requested_at_ms.is_none()
            && self.state.reconcile.is_none()
            && self.state.blocked.is_none()
            && self.state.core.paused.is_none()
            && self.state.core.manual_pause.is_none()
            && self.state.core.freeze.is_none()
    }

    /// Schedules the next full rescan. A run of complete successful idle
    /// rescans backs off from one to thirty minutes; any other completed scan
    /// restores the normal one-minute cadence.
    fn schedule_next_reconcile(&mut self, now_ms: u64) {
        if self.idle_for_backoff() {
            let level = usize::try_from(self.state.idle_rescans)
                .unwrap_or(usize::MAX)
                .min(IDLE_RESCAN_MS.len() - 1);
            self.state.next_reconcile_at_ms = now_ms.saturating_add(IDLE_RESCAN_MS[level]);
            self.state.idle_rescans = self.state.idle_rescans.saturating_add(1);
        } else {
            self.state.idle_rescans = 0;
            self.state.next_reconcile_at_ms = now_ms.saturating_add(FULL_RECONCILE_MS);
        }
    }

    fn finish_reconcile(&mut self, now_ms: u64) {
        let failed = matches!(
            self.state.reconcile.as_ref(),
            Some(ReconcilePlan::Fetching { failed: true, .. })
        );
        self.state.reconcile = None;
        self.state.last_reconcile_ms = Some(now_ms);
        self.state.last_reconcile_result = Some(if failed {
            "failed".to_owned()
        } else {
            "ok".to_owned()
        });
        self.state.reconcile_attempts = 0;
        if failed {
            self.state.next_reconcile_at_ms = now_ms.saturating_add(RECONCILE_RETRY_MS);
        } else {
            self.schedule_next_reconcile(now_ms);
        }
    }

    fn unresolved_merge_pr(&self) -> Option<PrNumber> {
        let active = self.state.core.active.as_ref()?;
        if matches!(active.phase, mergespan_core::CandidatePhase::Merging { .. }) {
            Some(active.pr)
        } else {
            None
        }
    }

    fn label_removal_pending(&self, pr: PrNumber) -> bool {
        self.state
            .core
            .pull_requests
            .get(&pr)
            .is_some_and(|record| record.unlabel_pending.is_some())
    }

    fn panel_dequeue_paused(&self, pr: PrNumber) -> bool {
        self.state.failed_panel_dequeue == Some(pr)
            && self.state.core.paused.as_ref().is_some_and(|pause| {
                pause.pr == Some(pr) && pause.reason == mergespan_core::PauseReason::CommandFailure
            })
    }

    fn active_panel_dequeue_paused(&self) -> bool {
        self.state
            .core
            .active
            .as_ref()
            .is_some_and(|active| self.panel_dequeue_paused(active.pr))
    }

    fn squash_label_barred(&self, pr: PrNumber) -> bool {
        self.label_removal_pending(pr) || self.panel_dequeue_paused(pr)
    }

    fn squash_preflight_barred(&self, command: &Command) -> bool {
        matches!(command.action, Action::MergePullRequest { .. })
            && self.unresolved_merge_pr().is_none()
            && self.unsent_squash_recovery() != Some(command.id)
            && (self.state.core.merge_hold()
                || self.state.core.paused.is_some()
                || !self.state.hints.is_empty()
                || self.squash_label_barred(command.pr))
    }

    /// A confirmed default-branch drift bars every command except the exact
    /// read-first recovery of a squash that may already have reached GitHub,
    /// and any gate revocation needed to settle that recovery.
    fn default_branch_drift_barred(&self, id: CommandId, command: &Command) -> bool {
        if self.state.default_branch_drift.is_none() {
            return false;
        }
        if self.is_gate_revocation(id).is_some() {
            return false;
        }
        !(matches!(command.action, Action::MergePullRequest { .. })
            && (self.unsent_squash_recovery() == Some(id)
                || self.unresolved_merge_pr() == Some(command.pr)))
    }

    /// A durable manual hold bars scheduling a not-yet-issued squash. An
    /// already-issued squash still settles through its read-first recovery.
    fn candidate_pause_barred(&self, entry: &OutboxEntry) -> bool {
        self.state.core.manual_pause.is_some()
            && matches!(entry.command.action, Action::CreateCandidate { .. })
    }

    fn check_failure_notice_barred(&self, command: &Command) -> bool {
        matches!(
            command.action,
            Action::Comment {
                check_failure: Some(_),
                ..
            }
        ) && self.state.outbox.range(..command.id).any(|(_, entry)| {
            let prior = &entry.command;
            prior.pr == command.pr
                && prior.generation == command.generation
                && !entry.superseded
                && matches!(
                    prior.action,
                    Action::CleanupCandidate { .. }
                        | Action::RemoveLabel { .. }
                        | Action::PublishCheckRun {
                            state: CheckState::Failure,
                            ..
                        }
                )
                && self.command_is_relevant(prior)
        })
    }

    fn merge_hold_barred(&self, id: CommandId, entry: &OutboxEntry) -> bool {
        self.state.core.merge_hold()
            && matches!(entry.command.action, Action::MergePullRequest { .. })
            // A gate that may already be green must still be recovered while
            // held: recovery revokes the gate and settles without a PUT. Only
            // the new Gate/Handoff checkpoints stay vetoed.
            && self.unsent_squash_recovery() != Some(id)
            && !matches!(
                self.state.core.active.as_ref().map(|active| &active.phase),
                Some(mergespan_core::CandidatePhase::Merging { command_id }) if *command_id == id
            )
            && !matches!(entry.phase, OutboxPhase::Sending | OutboxPhase::Recovering)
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
            ..
        } = &command.action
        else {
            return None;
        };
        let Some(active) = self.state.core.active.as_ref() else {
            return *validation_deadline_at_ms;
        };
        if !self.command_is_relevant(command)
            || active.branch != *branch
            || active.pr_head_sha != *head_sha
            || active.base_sha.as_ref() != Some(base_sha)
            || active.candidate_sha.as_ref() != Some(candidate_sha)
            || active.candidate_tree_sha.as_ref() != Some(candidate_tree_sha)
        {
            return *validation_deadline_at_ms;
        }
        // Legacy actions omitted the deadline. A modern deadline can only
        // change for the exact unissued action after a final hold release
        // renewed the core's validation start past that action's deadline.
        active
            .validation_started_at_ms
            .filter(|start| {
                validation_deadline_at_ms.is_none_or(|deadline| {
                    *start >= deadline && self.unresolved_merge_pr().is_none()
                })
            })
            .map(|start| start.saturating_add(self.state.config.timeout_ms()))
            .or(*validation_deadline_at_ms)
    }

    fn renew_ready_squash_deadline(&mut self, id: CommandId) {
        let Some(entry) = self
            .state
            .outbox
            .get(&id)
            .filter(|entry| entry.phase == OutboxPhase::Ready)
        else {
            // Do not change the identity of a slice that still has to settle.
            return;
        };
        if self.unsent_squash_recovery() == Some(id) {
            return;
        }
        let deadline = self.squash_validation_deadline(&entry.command);
        if let Action::MergePullRequest {
            validation_deadline_at_ms,
            ..
        } = &mut self.state.outbox.get_mut(&id).unwrap().command.action
        {
            *validation_deadline_at_ms = deadline;
        }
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
        if entry.superseded {
            // The attempt may have reached GitHub, but the newer intent owns
            // the final state. Settle the old entry without replaying it or
            // letting its failure block the queue.
            self.state.outbox.remove(&id);
            self.clear_unlabel_owner(entry.command.pr, id);
            return Ok(());
        }
        if matches!(entry.phase, OutboxPhase::Ready | OutboxPhase::Blocked) {
            return Err(ApplyError::StaleWork);
        }
        let WorkResult::Command(outcome) = result else {
            return Err(ApplyError::ResultMismatch);
        };
        if let Some(revocation) = self.is_gate_revocation(id) {
            return self.apply_gate_revocation_work(now_ms, id, &revocation, outcome);
        }

        let intent = self.state.session.merges.get(&id);
        let vetoed = outcome == Ok(CommandExecution::SquashPreflightVetoed);
        let skipped = outcome == Ok(CommandExecution::Settle(CommandOutcome::RevalidateChecks))
            && intent.is_some_and(|intent| intent.deadline_skipped_put);
        let held_window = self.state.core.merge_hold()
            || matches!(entry.command.action, Action::MergePullRequest { validation_deadline_at_ms, .. }
                if self.squash_validation_deadline(&entry.command) > validation_deadline_at_ms);
        if (vetoed || (skipped && held_window))
            && entry.phase == OutboxPhase::Reading
            && self.unresolved_merge_pr().is_none()
            && self.command_is_relevant(&entry.command)
            && intent
                .is_some_and(|intent| !intent.gate_may_be_green && intent.accepted_sha.is_none())
        {
            // Keep the exact verified candidate/action, not a new validation
            // attempt. Only an unissued squash with a revoked gate can park.
            self.state
                .session
                .merges
                .get_mut(&id)
                .unwrap()
                .deadline_skipped_put = false;
            self.state
                .outbox
                .insert(id, OutboxEntry::ready(entry.command));
            self.renew_ready_squash_deadline(id);
            return Ok(());
        }
        let outcome = match outcome {
            Ok(CommandExecution::SquashPreflightVetoed)
                if matches!(entry.command.action, Action::MergePullRequest { .. }) =>
            {
                Ok(CommandExecution::Settle(CommandOutcome::RevalidateChecks))
            }
            Ok(CommandExecution::LabelRemoved) => {
                if !matches!(entry.command.action, Action::RemoveLabel { .. }) {
                    return Err(ApplyError::ResultMismatch);
                }
                Ok(CommandExecution::Settle(CommandOutcome::Completed))
            }
            other => other,
        };
        match outcome {
            Ok(CommandExecution::CheckFailureEvidence(evidence)) => {
                let pr = entry.command.pr;
                let mut command = entry.command;
                let Action::Comment {
                    body,
                    check_failure,
                    ..
                } = &mut command.action
                else {
                    return Err(ApplyError::ResultMismatch);
                };
                let notice = check_failure.take().ok_or(ApplyError::ResultMismatch)?;
                if let Some(evidence) = evidence {
                    let generation = command.generation;
                    let refreshed = self.state.core.refresh_check_failure_status(
                        pr,
                        generation,
                        &notice,
                        evidence.clone(),
                        now_ms,
                    );
                    *body = notice.body(Some(&evidence));
                    self.state.outbox.insert(id, OutboxEntry::ready(command));
                    if let Some((check, snapshot)) = refreshed {
                        self.enqueue(check);
                        self.publish_status_comment(pr, generation, &snapshot);
                    }
                    return Ok(());
                }
                // Checkpoint the final body before POST so recovery scans for the same marker.
                self.state.outbox.insert(id, OutboxEntry::ready(command));
                Ok(())
            }
            Ok(CommandExecution::LabelRemoved) => unreachable!("normalized label result"),
            Ok(CommandExecution::SquashPreflightVetoed) => Err(ApplyError::ResultMismatch),
            Ok(CommandExecution::Settle(settlement)) => {
                self.state.outbox.remove(&id);
                if id >= PANEL_COMMAND_ID_BASE
                    && matches!(entry.command.action, Action::RemoveLabel { .. })
                {
                    match &settlement {
                        CommandOutcome::Completed => {
                            let Action::RemoveLabel { label } = &entry.command.action else {
                                unreachable!("matched remove label")
                            };
                            // A 200 DELETE and a 404 for an absent label are
                            // both confirmation. Emit the canonical exit once
                            // here; a later verified echo or authoritative
                            // reread must not add a second lifecycle row.
                            self.confirm_label_removal(entry.command.pr, label, id);
                        }
                        CommandOutcome::Failed { .. } => {
                            self.state.failed_panel_dequeue = Some(entry.command.pr);
                        }
                        _ => {}
                    }
                }
                if let CommandOutcome::Failed { message, .. } = &settlement {
                    self.comment_label_failure(&entry, message);
                }
                if matches!(entry.command.action, Action::RemoveLabel { .. })
                    && settlement == CommandOutcome::Completed
                {
                    self.record_pull_hint(now_ms, entry.command.pr, None);
                    if let Some(record) = self.state.core.pull_requests.get_mut(&entry.command.pr) {
                        record.last_seq = record.last_seq.max(self.state.next_seq);
                    }
                }
                self.apply_core_event(
                    now_ms,
                    Event::CommandSettled(CommandSettlement {
                        command_id: id,
                        at_ms: now_ms,
                        outcome: settlement,
                    }),
                );
                Ok(())
            }
            Ok(CommandExecution::Event(event)) => {
                // Read commands end with an observation. A critical mutation
                // can also receive an observation from queue_api's pre-build
                // validation (for example main moved). Apply it, then make
                // sure the core phase cannot stay wedged on a command that
                // will never be executed again.
                let critical = action_class(&entry.command.action) == ActionClass::CriticalMutation;
                self.apply_event(now_ms, event);
                if critical && self.command_is_relevant(&entry.command) {
                    self.state.outbox.remove(&id);
                    self.apply_core_event(
                        now_ms,
                        Event::CommandSettled(CommandSettlement {
                            command_id: id,
                            at_ms: now_ms,
                            outcome: CommandOutcome::Failed {
                                kind: mergespan_core::FailureKind::Stale,
                                message: "pre-build validation changed the pull request".to_owned(),
                            },
                        }),
                    );
                } else {
                    self.state.outbox.remove(&id);
                }
                Ok(())
            }
            Ok(CommandExecution::DefaultBranchDrift { bound, current }) => {
                // Fail closed without rebinding. Keep the exact merge command
                // and candidate; the drift hold gates scheduling until a fresh
                // probe confirms the bound default again. No squash has been
                // issued from this attempt, so the App gate is not green.
                self.state.default_branch_drift = Some(DefaultBranchDrift {
                    bound,
                    current,
                    at_ms: now_ms,
                });
                // Probe restoration on the drift cadence, not the possibly
                // long idle backoff armed by the last clean reconcile.
                self.state.next_reconcile_at_ms = self
                    .state
                    .next_reconcile_at_ms
                    .min(now_ms.saturating_add(DRIFT_RECHECK_MS));
                if let Some(current) = self.state.outbox.get_mut(&id) {
                    if matches!(current.command.action, Action::MergePullRequest { .. }) {
                        current.phase = OutboxPhase::Ready;
                        current.next_attempt_at_ms = now_ms.saturating_add(BACKOFF_BASE_MS);
                        current.last_error = Some("repository default branch drifted".to_owned());
                    }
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
            PullRequestFetch::Found(ref observation)
            | PullRequestFetch::FoundFromApp(ref observation, _) => {
                if observation.number != number {
                    return Err(ApplyError::ResultMismatch);
                }
                let verified_app = match &fetch {
                    PullRequestFetch::FoundFromApp(_, sender) => Some(sender.as_str()),
                    _ => None,
                };
                let hint = self.state.hints.remove(&number).expect("known pull hint");
                self.apply_observation_with_evidence(
                    now_ms,
                    observation.clone(),
                    hint.label_activities,
                    verified_app,
                );
                Ok(())
            }
            PullRequestFetch::Gone => {
                self.state.hints.remove(&number);
                self.observe_gone(number, now_ms);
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
                self.apply_event(now_ms, Event::ChecksObserved(observation));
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
            Ok(
                CommandExecution::Settle(_)
                | CommandExecution::Event(_)
                | CommandExecution::CheckFailureEvidence(_)
                | CommandExecution::LabelRemoved
                | CommandExecution::SquashPreflightVetoed
                | CommandExecution::DefaultBranchDrift { .. },
            ) => Err(ApplyError::ResultMismatch),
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

        match result {
            WorkResult::QueueConfig {
                config,
                base_sha,
                source,
            } => {
                if self.state.core.active.is_some()
                    || !config.same_repo_only
                    || config.base != self.state.config.base
                {
                    return Err(ApplyError::StaleWork);
                }
                self.on_config_with_source(now_ms, config, Some(base_sha), source)
                    .map_err(|_| ApplyError::ResultMismatch)?;
                self.state.reconcile = None;
                self.state.next_reconcile_at_ms = now_ms;
                Ok(())
            }
            WorkResult::Queue(Ok(observations)) => {
                self.finish_list(now_ms, observations);
                Ok(())
            }
            WorkResult::Queue(Err(_)) => {
                self.state.reconcile = None;
                self.state.reconcile_attempts = self.state.reconcile_attempts.saturating_add(1);
                self.state.next_reconcile_at_ms =
                    now_ms.saturating_add(backoff_ms(self.state.reconcile_attempts));
                Ok(())
            }
            WorkResult::DefaultBranch(Ok(current)) => {
                // The listing read proves the actual default branch before it
                // lists. A mismatch stops the pass and holds the queue.
                self.note_default_branch_drift(now_ms, current);
                self.state.reconcile = None;
                self.state.next_reconcile_at_ms = now_ms.saturating_add(DRIFT_RECHECK_MS);
                Ok(())
            }
            WorkResult::DefaultBranch(Err(_)) => {
                self.state.reconcile = None;
                self.state.reconcile_attempts = self.state.reconcile_attempts.saturating_add(1);
                self.state.next_reconcile_at_ms =
                    now_ms.saturating_add(backoff_ms(self.state.reconcile_attempts));
                Ok(())
            }
            _ => Err(ApplyError::ResultMismatch),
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
            PullRequestFetch::Found(observation)
            | PullRequestFetch::FoundFromApp(observation, _) => {
                if observation.number != number {
                    return Err(ApplyError::ResultMismatch);
                }
                self.apply_observation(now_ms, observation);
                false
            }
            PullRequestFetch::Gone => {
                self.observe_gone(number, now_ms);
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

    fn apply_comment_work(
        &mut self,
        now_ms: u64,
        comment_id: u64,
        result: WorkResult,
    ) -> Result<(), ApplyError> {
        let Some(pending) = self.state.pending_comments.get(&comment_id).cloned() else {
            return Err(ApplyError::UnknownWork);
        };
        let WorkResult::Comment(outcome) = result else {
            return Err(ApplyError::ResultMismatch);
        };
        let (app, pull, fresh_denial) = match outcome {
            failure @ (Err(_) | Ok(CommentWork::PermissionUnavailable)) => {
                let (message, feedback) = match failure {
                    Err(message) => (message, None),
                    _ => (
                        "collaborator permission unavailable".to_owned(),
                        Some("MergeSpan could not verify this comment command; try again later."),
                    ),
                };
                let attempts = pending.attempts;
                if attempts >= MAX_ATTEMPTS {
                    self.comment_terminal_failure(&pending, comment_id, &message, feedback);
                } else if let Some(current) = self.state.pending_comments.get_mut(&comment_id) {
                    current.in_flight = false;
                    current.last_error = Some(message);
                    current.next_attempt_at_ms = now_ms.saturating_add(backoff_ms(attempts));
                }
                return Ok(());
            }
            Ok(CommentWork::Ignored) => {
                self.state.pending_comments.remove(&comment_id);
                return Ok(());
            }
            Ok(CommentWork::Denied { app, fresh }) => (app, None, fresh),
            Ok(CommentWork::Read { app, pull }) => (app, Some(pull), false),
        };
        self.remember_app_identity(now_ms, app.clone());
        if pending.command.login.eq_ignore_ascii_case(&app.login)
            || !pending.command.mention.eq_ignore_ascii_case(&app.slug)
        {
            self.state.pending_comments.remove(&comment_id);
            return Ok(());
        }
        // A definite denial must not read the pull request or touch labels.
        // Answer only with the `confused` reaction on the original comment.
        let Some(pull) = pull else {
            let generation = self
                .state
                .core
                .pull_requests
                .get(&pending.command.number)
                .map(|record| record.generation)
                .unwrap_or_default();
            self.comment_denied(now_ms, &pending, generation, fresh_denial);
            self.state.pending_comments.remove(&comment_id);
            return Ok(());
        };

        let mut observation = None;
        let mut gone = false;
        match *pull {
            PullRequestFetch::Found(read) | PullRequestFetch::FoundFromApp(read, _) => {
                self.apply_observation(now_ms, read.clone());
                observation = Some(read);
            }
            PullRequestFetch::Gone => gone = true,
            PullRequestFetch::Failed(_) => {
                let attempts = pending.attempts;
                if attempts >= MAX_ATTEMPTS {
                    self.comment_terminal_failure(
                        &pending,
                        comment_id,
                        "comment pull request read failed",
                        Some("MergeSpan could not read this pull request; try again later."),
                    );
                } else if let Some(current) = self.state.pending_comments.get_mut(&comment_id) {
                    current.in_flight = false;
                    current.last_error = Some("comment pull request read failed".into());
                    current.next_attempt_at_ms = now_ms.saturating_add(backoff_ms(attempts));
                }
                return Ok(());
            }
        }
        let generation = self
            .state
            .core
            .pull_requests
            .get(&pending.command.number)
            .map(|record| record.generation)
            .unwrap_or_default();
        let pr = pending.command.number;
        if gone {
            self.comment_rejected(now_ms, &pending, generation, "Pull request not found.");
            self.state.pending_comments.remove(&comment_id);
            return Ok(());
        }
        let command = pending.command.command.as_str();
        match command {
            "help" => {
                self.comment_succeeded(
                    now_ms,
                    &pending,
                    generation,
                    Some("Commands: queue, urgent, dequeue, refresh, help."),
                );
            }
            "refresh" => {
                self.comment_succeeded(now_ms, &pending, generation, None);
            }
            "queue" | "urgent" => {
                let Some(read) = observation.as_ref() else {
                    self.comment_rejected(
                        now_ms,
                        &pending,
                        generation,
                        "Pull request state is unavailable.",
                    );
                    self.state.pending_comments.remove(&comment_id);
                    return Ok(());
                };
                if let Some(reason) = self.comment_enqueue_refusal(read) {
                    self.comment_rejected(now_ms, &pending, generation, reason);
                    self.state.pending_comments.remove(&comment_id);
                    return Ok(());
                }
                let queue_label = self.state.config.queue_label.clone();
                let urgent_label = self.state.config.urgent_label.clone();
                let labels: Vec<_> = std::iter::once(queue_label)
                    .chain((command == "urgent").then_some(urgent_label))
                    .filter(|label| !pending.superseded_labels.contains(label))
                    .collect();
                if labels.is_empty() {
                    self.comment_requested_event(&pending, generation, "superseded", None);
                    self.state.pending_comments.remove(&comment_id);
                    return Ok(());
                }
                // The observation is authoritative for eligibility, not for
                // label idempotence: always persist the intent and let the
                // write read the current labels immediately before POSTing.
                let action = if command == "urgent" {
                    Action::AddLabels {
                        labels: labels.clone(),
                        panel_add: false,
                    }
                } else {
                    Action::AddLabel {
                        label: labels[0].clone(),
                    }
                };
                let command_id = self.panel_command(pr, generation, action);
                for label in labels {
                    self.comment_pending_label(
                        &pending, &label, true, command_id, generation, false,
                    );
                }
                self.comment_succeeded(now_ms, &pending, generation, None);
            }
            "dequeue" => {
                if self.state.core.active.as_ref().is_some_and(|active| {
                    active.pr == pr
                        && matches!(active.phase, mergespan_core::CandidatePhase::Merging { .. })
                }) {
                    self.comment_rejected(
                        now_ms,
                        &pending,
                        generation,
                        "A squash merge was already issued; dequeue cannot cancel it.",
                    );
                    self.state.pending_comments.remove(&comment_id);
                    return Ok(());
                }
                if observation.is_none() {
                    self.comment_rejected(
                        now_ms,
                        &pending,
                        generation,
                        "Pull request state is unavailable.",
                    );
                    self.state.pending_comments.remove(&comment_id);
                    return Ok(());
                }
                let queue_label = self.state.config.queue_label.clone();
                let urgent_label = self.state.config.urgent_label.clone();
                let labels: Vec<_> = [queue_label.clone(), urgent_label]
                    .into_iter()
                    .filter(|label| !pending.superseded_labels.contains(label))
                    .collect();
                if labels.is_empty() {
                    self.comment_requested_event(&pending, generation, "superseded", None);
                    self.state.pending_comments.remove(&comment_id);
                    return Ok(());
                }
                let exit_already_recorded = self.dequeue_exit_recorded(pr, generation);
                // Delete each label not superseded by a later admission,
                // regardless of the observed labels or a pending auto DELETE.
                for label in labels {
                    let is_queue = label == queue_label;
                    let command_id = self.panel_command(
                        pr,
                        generation,
                        Action::RemoveLabel {
                            label: label.clone(),
                        },
                    );
                    self.comment_pending_label(
                        &pending,
                        &label,
                        false,
                        command_id,
                        generation,
                        is_queue && exit_already_recorded,
                    );
                    if is_queue && !self.unlabel_pending_is_live(pr) {
                        if let Some(record) = self.state.core.pull_requests.get_mut(&pr) {
                            record.unlabel_pending = Some(command_id);
                        }
                    }
                }
                self.comment_succeeded(now_ms, &pending, generation, None);
            }
            _ => {
                self.comment_rejected(
                    now_ms,
                    &pending,
                    generation,
                    "Unknown command. Use queue, urgent, dequeue, refresh, or help.",
                );
            }
        }
        self.state.pending_comments.remove(&comment_id);
        Ok(())
    }

    fn comment_terminal_failure(
        &mut self,
        pending: &PendingComment,
        comment_id: u64,
        reason: &str,
        feedback: Option<&str>,
    ) {
        let generation = self
            .state
            .core
            .pull_requests
            .get(&pending.command.number)
            .map(|record| record.generation)
            .unwrap_or_default();
        let reason = sanitize_comment_reason(reason);
        self.comment_requested_event(pending, generation, "failed", Some(reason));
        if let Some(body) = feedback {
            self.comment_reply_command(pending, generation, body);
        }
        self.state.pending_comments.remove(&comment_id);
    }

    fn comment_enqueue_refusal(
        &self,
        read: &mergespan_core::PullRequestObservation,
    ) -> Option<&'static str> {
        if read.state != PrState::Open {
            return Some("Pull request is not open.");
        }
        if read.draft {
            return Some("Pull request is a draft; mark it ready for review first.");
        }
        if read.base_ref != self.state.config.base {
            return Some("Pull request does not target the configured base branch.");
        }
        if self.state.config.same_repo_only
            && (read.head_repo_full_name.is_empty()
                || !read
                    .head_repo_full_name
                    .eq_ignore_ascii_case(&read.base_repo_full_name))
        {
            return Some("Fork pull requests are not accepted by this queue.");
        }
        None
    }

    fn comment_requested_event(
        &mut self,
        pending: &PendingComment,
        generation: Generation,
        result: &str,
        reason: Option<String>,
    ) {
        self.pending_events.push(QueueEvent::comment(
            EventKind::CommandRequested,
            pending.command.number,
            Some(generation),
            pending.command.login.clone(),
            format!("comment:{}", pending.command.comment_id),
            EventDetail::CommandRequested {
                command: pending.command.command.clone(),
                result: result.to_owned(),
                reason,
            },
        ));
    }

    fn comment_succeeded(
        &mut self,
        _now_ms: u64,
        pending: &PendingComment,
        generation: Generation,
        reply: Option<&str>,
    ) {
        self.comment_requested_event(pending, generation, "accepted", None);
        if let Some(reply) = reply {
            self.comment_reply_command(pending, generation, reply);
        }
        self.panel_command(
            pending.command.number,
            generation,
            Action::React {
                comment_id: pending.command.comment_id,
                content: "+1".to_owned(),
            },
        );
    }

    fn comment_pending_label(
        &mut self,
        pending: &PendingComment,
        label: &str,
        expect_present: bool,
        command_id: CommandId,
        generation: Generation,
        lifecycle_emitted: bool,
    ) {
        self.record_panel_label(
            pending.command.number,
            PanelPending {
                request_id: format!("comment:{}", pending.command.comment_id),
                action: pending.command.command.clone(),
                actor: pending.command.login.clone(),
                permission: "comment".to_owned(),
                command_id: Some(command_id),
                generation: Some(generation),
                label: label.to_owned(),
                expect_present,
                requested_at_ms: pending.received_at_ms,
                removed_by_app: false,
                awaiting_actor: None,
                suppress: false,
                lifecycle_emitted,
            },
        );
    }

    /// Queue a reply that starts with the verified triggering login and whose
    /// marker includes the triggering comment id.
    fn comment_reply_command(
        &mut self,
        pending: &PendingComment,
        generation: Generation,
        body: &str,
    ) {
        self.schedule_comment_reply(
            pending.command.number,
            generation,
            &pending.command.login,
            pending.command.comment_id,
            body,
        );
    }

    fn schedule_comment_reply(
        &mut self,
        pr: PrNumber,
        generation: Generation,
        login: &str,
        comment_id: u64,
        body: &str,
    ) {
        self.panel_command(
            pr,
            generation,
            Action::Comment {
                body: format!("@{login} {body}"),
                reply_to: Some(comment_id),
                check_failure: None,
            },
        );
    }

    /// A label command owned by a comment failed terminally. Remove its
    /// pending echo record and answer the triggering comment once with the
    /// sanitized reason. Panel-owned Adds record one observable failure event
    /// before their pending echo is forgotten; lifecycle rows stay untouched.
    fn comment_label_failure(&mut self, entry: &OutboxEntry, reason: &str) {
        let Command { id, pr, action, .. } = &entry.command;
        let Some(mut labels) = label_intent_labels(action) else {
            return;
        };
        self.panel_label_failure(entry, reason);
        for label in &labels {
            self.drop_pending_label_command(*pr, label, *id);
        }
        let Some((comment_id, login)) = &entry.comment_reply_owner else {
            return;
        };
        if let Some(current) = self.state.outbox.get_mut(id) {
            current.comment_reply_owner = None;
        }
        let generation = self
            .state
            .core
            .pull_requests
            .get(pr)
            .map(|record| record.generation)
            .unwrap_or_default();
        let reason = sanitize_comment_reason(reason);
        let reason = if reason.is_empty() {
            "GitHub did not confirm the label change.".to_owned()
        } else {
            reason
        };
        labels.sort_unstable();
        let labels = labels
            .iter()
            .map(|label| format!("`{label}`"))
            .collect::<Vec<_>>()
            .join(", ");
        self.schedule_comment_reply(
            *pr,
            generation,
            login,
            *comment_id,
            &format!("MergeSpan could not update label {labels}: {reason}"),
        );
    }

    /// Record one durable, operator-visible failure for a panel-owned Add.
    /// Attribution comes from the accepted outbox command, not the expiring
    /// echo record, so a late settlement after restart still emits exactly one
    /// row. This never emits an enqueued/dequeued lifecycle row.
    fn panel_label_failure(&mut self, entry: &OutboxEntry, reason: &str) {
        let Some(attribution) = &entry.panel_add else {
            return;
        };
        let reason = sanitize_comment_reason(reason);
        let reason = if reason.is_empty() {
            "GitHub did not confirm the label change.".to_owned()
        } else {
            reason
        };
        self.pending_events.push(QueueEvent::panel(
            EventKind::CommandRequested,
            Some(entry.command.pr),
            attribution.generation,
            attribution.actor.clone(),
            attribution.request_id.clone(),
            EventDetail::CommandRequested {
                command: if attribution.urgent {
                    "add_urgent"
                } else {
                    "add"
                }
                .to_owned(),
                result: "failed".to_owned(),
                reason: Some(reason),
            },
        ));
    }

    fn comment_rejected(
        &mut self,
        _now_ms: u64,
        pending: &PendingComment,
        generation: Generation,
        reason: &str,
    ) {
        let reason = sanitize_comment_reason(reason);
        self.comment_requested_event(pending, generation, "rejected", Some(reason.clone()));
        self.comment_reply_command(pending, generation, &reason);
    }

    /// A definite permission denial records the same rejected audit event but
    /// never writes text, labels, refs or merge state. The only side effect is
    /// the original comment's reaction; a reaction failure is not replaced
    /// with a textual reply.
    fn comment_denied(
        &mut self,
        now_ms: u64,
        pending: &PendingComment,
        generation: Generation,
        fresh: bool,
    ) {
        if fresh {
            self.remember_comment_denial(now_ms, pending.command.user_id);
        }
        let reason = sanitize_comment_reason(
            "You need write permission on this repository to use queue commands.",
        );
        self.comment_requested_event(pending, generation, "rejected", Some(reason));
        self.panel_command(
            pending.command.number,
            generation,
            Action::React {
                comment_id: pending.command.comment_id,
                content: "confused".to_owned(),
            },
        );
    }

    // -----------------------------------------------------------------------
    // Command retry / block policy
    // -----------------------------------------------------------------------

    fn retry_command(&mut self, now_ms: u64, id: CommandId, entry: &OutboxEntry, message: String) {
        if entry.superseded {
            self.state.outbox.remove(&id);
            self.clear_unlabel_owner(entry.command.pr, id);
            return;
        }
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
                if entry.attempts >= MAX_ATTEMPTS
                    && !matches!(entry.command.action, Action::CompleteLegacyCheckRun { .. })
                {
                    self.state.outbox.remove(&id);
                    self.comment_label_failure(entry, &message);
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
                    self.comment_label_failure(entry, &message);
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
        if entry.superseded {
            self.state.outbox.remove(&id);
            self.clear_unlabel_owner(entry.command.pr, id);
            return;
        }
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
                self.comment_label_failure(entry, &message);
            }
            ActionClass::CriticalMutation => {
                self.comment_label_failure(entry, &message);
                self.block(now_ms, id, &entry.command, message)
            }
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
            gate_revocation: None,
        });
        self.ensure_blocked_pause();
        self.publish_status_comments(now_ms);
        self.publish_blocked_checks(now_ms);
    }

    /// Establish the core's mirrored pause before any paused feedback or
    /// read-only discovery. A checkpoint written by a build that predates the
    /// mirror has `blocked` set but `core.paused == None`; repairing it here
    /// prevents the pump from starting a candidate when the first ingress
    /// signal arrives and makes the waiting status derive `QueuePaused`.
    fn ensure_blocked_pause(&mut self) -> bool {
        let Some(blocked) = self.state.blocked.as_ref() else {
            return false;
        };
        if self.state.core.paused.is_some() {
            return false;
        }
        let pr = blocked.pr;
        let reason = sanitize_comment_reason(&blocked.message);
        self.state.core.paused = Some(QueuePause {
            reason: PauseReason::CommandFailure,
            pr,
            message: if reason.is_empty() {
                "a critical queue command failed".to_owned()
            } else {
                reason
            },
            expected: None,
            actual: None,
        });
        true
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

    fn apply_event(&mut self, now_ms: u64, event: Event) {
        match &event {
            Event::PullRequestObserved(observation) => {
                self.apply_observation(now_ms, observation.clone());
                return;
            }
            Event::PullRequestObservedFrom(observation, _) => {
                self.remember_pull_request_observation(now_ms, observation);
                self.state.next_seq = self.state.next_seq.max(observation.seq);
            }
            Event::ChecksObserved(observation) => {
                self.state.next_seq = self.state.next_seq.max(observation.seq);
                self.remember_active_checks(observation);
            }
            Event::MergeReadinessObserved(observation) => {
                let pr = observation.pull_request.clone();
                self.apply_pr_event(now_ms, event, &pr, &BTreeMap::new(), None);
                return;
            }
            _ => {}
        }
        self.apply_core_event(now_ms, event);
    }

    fn remember_active_checks(&mut self, observation: &mergespan_core::ChecksObservation) {
        let Some(active) = &self.state.core.active else {
            return;
        };
        if active.pr != observation.pr || active.generation != observation.generation {
            return;
        }
        self.state.active_checks = Some(observation.clone());
    }

    /// Keep the latest authoritative admission evidence for one pull request.
    /// Bounded and advisory: admission still treats a missing entry as unknown.
    fn remember_pull_request_observation(
        &mut self,
        now_ms: u64,
        observation: &PullRequestObservation,
    ) {
        if self
            .state
            .observed_pull_requests
            .get(&observation.number)
            .is_some_and(|previous| previous.seq > observation.seq)
        {
            return;
        }
        self.state.observed_pull_requests.insert(
            observation.number,
            ObservedPullRequest::from_observation(observation, now_ms),
        );
        while self.state.observed_pull_requests.len() > MAX_OBSERVED_PULL_REQUESTS {
            let Some(oldest) = self
                .state
                .observed_pull_requests
                .iter()
                .min_by_key(|(_, observation)| observation.seq)
                .map(|(pr, _)| *pr)
            else {
                break;
            };
            self.state.observed_pull_requests.remove(&oldest);
        }
    }

    /// Cache the title and author of a pull request the engine just read.
    /// Display-only: no queue decision reads it.
    pub fn note_pull_request_info(
        &mut self,
        now_ms: u64,
        pr: PrNumber,
        title: String,
        author: Option<String>,
    ) {
        self.state.pr_info.insert(
            pr,
            PrInfo {
                pr,
                title,
                author,
                updated_at_ms: now_ms,
            },
        );
    }

    /// Drain events produced since the last checkpoint. The caller must write
    /// them in the same transaction as [`Self::state`].
    pub fn take_events(&mut self) -> Vec<QueueEvent> {
        std::mem::take(&mut self.pending_events)
    }

    fn apply_observation(&mut self, now_ms: u64, observation: PullRequestObservation) {
        self.apply_observation_with_evidence(now_ms, observation, BTreeMap::new(), None);
    }

    fn matching_label_activity<'a>(
        activities: &'a BTreeMap<String, Option<LabelActivity>>,
        label: &str,
        observation: &PullRequestObservation,
    ) -> Option<&'a LabelActivity> {
        let activity = activities.get(label)?.as_ref()?;
        (activity.head_sha == observation.head_sha
            && activity.added == observation.has_label(label)
            && observation.state == PrState::Open
            && !observation.draft)
            .then_some(activity)
    }

    pub(crate) fn app_echo_candidate(&self, observation: &PullRequestObservation) -> Option<&str> {
        let activities = &self.state.hints.get(&observation.number)?.label_activities;
        self.state
            .pending_panel
            .get(&observation.number)?
            .iter()
            .find_map(|(label, pending)| {
                let activity = Self::matching_label_activity(activities, label, observation)?;
                let login = activity.login.as_deref()?;
                (login.ends_with("[bot]") && pending.expect_present == activity.added)
                    .then_some(login)
            })
    }

    fn apply_observation_with_evidence(
        &mut self,
        now_ms: u64,
        observation: PullRequestObservation,
        activities: BTreeMap<String, Option<LabelActivity>>,
        verified_app: Option<&str>,
    ) {
        self.apply_pr_event(
            now_ms,
            Event::PullRequestObserved(observation.clone()),
            &observation,
            &activities,
            verified_app,
        );
    }

    fn apply_pr_event(
        &mut self,
        now_ms: u64,
        event: Event,
        observation: &PullRequestObservation,
        activities: &BTreeMap<String, Option<LabelActivity>>,
        verified_app: Option<&str>,
    ) {
        self.remember_pull_request_observation(now_ms, observation);
        let pr = observation.number;
        let previous = self.state.core.pull_requests.get(&pr);
        let fresh = self.unresolved_merge_pr() != Some(pr)
            && previous.map_or_else(
                || {
                    self.state
                        .core
                        .pruned_observations_through
                        .is_none_or(|seq| seq < observation.seq)
                },
                |previous| previous.last_seq < observation.seq,
            );
        let matches_pr =
            fresh && previous.is_none_or(|previous| previous.head_sha == observation.head_sha);
        self.state.next_seq = self.state.next_seq.max(observation.seq);
        let first = self.pending_events.len();
        self.apply_core_event(now_ms, event);
        let events = self.pending_events.split_off(first);

        // The observation is authoritative immediately; only its audit row
        // can wait for an exact echo. A PR read may emit multiple label events.
        let mut confirmed = BTreeSet::new();
        let mut attributed = BTreeMap::new();
        if let Some(labels) = self.state.pending_panel.get_mut(&pr).filter(|_| fresh) {
            labels.retain(|label, pending| {
                let present = observation.has_label(label);
                let matching = matches_pr
                    && present == pending.expect_present
                    && observation.state == PrState::Open
                    && !observation.draft;
                let activity = Self::matching_label_activity(activities, label, observation);
                let login = activity.and_then(|activity| activity.login.as_deref());
                let self_echo = matching
                    && pending
                        .awaiting_actor
                        .as_ref()
                        .is_none_or(|event| event.shas.b.as_deref() == Some(&observation.head_sha))
                    && (login
                        .zip(verified_app)
                        .is_some_and(|(login, app)| login.eq_ignore_ascii_case(app))
                        || (pending.removed_by_app && !activities.contains_key(label)));
                if self_echo {
                    if let Some(record) = self.state.panel_requests.get_mut(&pending.request_id) {
                        record.confirmed = true;
                    }
                    if !pending.expect_present && label == &self.state.config.queue_label {
                        let parked = pending.awaiting_actor.take();
                        if parked.is_some() || !pending.lifecycle_emitted {
                            let observed = parked.as_ref().or_else(|| {
                                events.iter().find(|event| {
                                    event.pr == Some(pr)
                                        && event.kind == EventKind::Dequeued
                                        && event.source == EventSource::Label
                                })
                            });
                            let current_generation = self
                                .state
                                .core
                                .pull_requests
                                .get(&pr)
                                .map(|record| record.generation)
                                .unwrap_or_default();
                            let generation = pending.generation.unwrap_or(current_generation);
                            self.pending_events
                                .push(Self::dequeue_event(pr, generation, pending, observed));
                        }
                        confirmed.insert(label.clone());
                    } else if pending.suppress {
                        confirmed.insert(label.clone());
                    } else if let Some(mut parked) = pending.awaiting_actor.take() {
                        // Reconciliation may have observed the transition
                        // before the verified App echo arrived. Publish that
                        // exact lifecycle row once with the verified actor;
                        // suppress this observation's duplicate transition.
                        parked.actor = Some(pending.actor.clone());
                        parked.request_id = Some(pending.request_id.clone());
                        self.pending_events.push(parked);
                        confirmed.insert(label.clone());
                    } else {
                        attributed.insert(
                            label.clone(),
                            (pending.actor.clone(), pending.request_id.clone()),
                        );
                    }
                    return false;
                }
                if !matching || activities.contains_key(label) {
                    // A later authoritative reversal or competing exact
                    // delivery supersedes the completed DELETE's proof.
                    pending.removed_by_app = false;
                }
                if present && !pending.expect_present && pending.lifecycle_emitted {
                    // A re-add starts a new lifecycle; do not suppress a later exit.
                    return false;
                }
                if let Some(previous) = &pending.awaiting_actor {
                    if matching
                        && previous.shas.b.as_deref() == Some(&observation.head_sha)
                        && !activities.contains_key(label)
                    {
                        return true;
                    }
                }
                if let Some(mut previous) = pending.awaiting_actor.take() {
                    if matching && previous.shas.b.as_deref() == Some(&observation.head_sha) {
                        previous.actor = login.map(str::to_owned);
                        if previous.kind == EventKind::Dequeued {
                            pending.lifecycle_emitted = true;
                            confirmed.insert(label.clone());
                        }
                    }
                    self.pending_events.push(previous);
                }
                true
            });
            if labels.is_empty() {
                self.state.pending_panel.remove(&pr);
            }
        }

        for mut event in events {
            let label = if event.pr == Some(pr) && event.source == EventSource::Label {
                match event.kind {
                    EventKind::Enqueued | EventKind::Dequeued => {
                        Some(&self.state.config.queue_label)
                    }
                    EventKind::Urgent => Some(&self.state.config.urgent_label),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(label) = label.filter(|_| matches_pr) {
                let present = event.kind != EventKind::Dequeued;
                if event.kind == EventKind::Dequeued {
                    if let Some(pending) = self
                        .state
                        .pending_panel
                        .get_mut(&pr)
                        .and_then(|labels| labels.get_mut(label))
                    {
                        if pending.lifecycle_emitted {
                            continue;
                        }
                    }
                }
                if confirmed.contains(label) {
                    continue;
                }
                if let Some((actor, request_id)) = attributed.get(label) {
                    event.actor = Some(actor.clone());
                    event.request_id = Some(request_id.clone());
                    self.pending_events.push(event);
                    continue;
                }
                if let Some(activity) =
                    Self::matching_label_activity(activities, label, observation)
                        .filter(|activity| activity.added == present)
                {
                    event.actor.clone_from(&activity.login);
                } else if !activities.contains_key(label)
                    && observation.state == PrState::Open
                    && !observation.draft
                {
                    if let Some(pending) = self
                        .state
                        .pending_panel
                        .get_mut(&pr)
                        .and_then(|labels| labels.get_mut(label))
                        .filter(|pending| pending.expect_present == present)
                    {
                        if let Some(previous) = pending.awaiting_actor.replace(event) {
                            self.pending_events.push(previous);
                        }
                        continue;
                    }
                }
                if !present {
                    if let Some(pending) = self
                        .state
                        .pending_panel
                        .get_mut(&pr)
                        .and_then(|labels| labels.get_mut(label))
                        .filter(|pending| !pending.expect_present)
                    {
                        // This row is being published, rather than parked.
                        pending.lifecycle_emitted = true;
                    }
                }
            }
            self.pending_events.push(event);
        }
    }

    fn observe_gone(&mut self, number: PrNumber, now_ms: u64) {
        // A 404 means "gone", not a confirmed closed snapshot. Do not cache
        // this synthetic observation, and evict any older open/closed evidence
        // for the number; the async prewrite read decides.
        self.state.observed_pull_requests.remove(&number);
        let Some(record) = self.state.core.pull_requests.get(&number).cloned() else {
            return;
        };
        let seq = self.allocate_seq();
        self.apply_core_event(
            now_ms,
            Event::PullRequestObserved(PullRequestObservation {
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
            }),
        );
    }

    fn apply_core_event(&mut self, now_ms: u64, event: Event) {
        let transition = reduce(self.state.core.clone(), event);
        self.state.core = transition.state;
        if self
            .state
            .failed_panel_dequeue
            .is_some_and(|pr| !self.panel_dequeue_paused(pr))
        {
            self.state.failed_panel_dequeue = None;
        }
        for command in transition.commands {
            self.enqueue(command);
        }
        let ended = self
            .state
            .legacy_validating
            .as_ref()
            .is_some_and(|(pr, generation, head)| {
                !self.state.core.active.as_ref().is_some_and(|active| {
                    active.pr == *pr
                        && active.generation == *generation
                        && active.pr_head_sha == *head
                })
            });
        if ended {
            let (pr, generation, head_sha) = self.state.legacy_validating.take().unwrap();
            // Only a verified squash may give the old required check a
            // passing conclusion. Requeue or invalidation closes it as
            // failure.
            let merged = transition.events.iter().any(|event| {
                event.pr == Some(pr)
                    && event.generation == Some(generation)
                    && matches!(event.detail, EventDetail::Merged { matched: true, .. })
            });
            let command = self.allocate_core_command(
                pr,
                generation,
                Action::CompleteLegacyCheckRun { head_sha, merged },
            );
            self.enqueue(command);
        }
        self.pending_events.extend(transition.events);
        self.prune_outbox();
        // Core reducers do not emit status publication. The coordinator adds
        // one append-only comment command per changed PR after the step, using
        // the core's rendered snapshot. The runtime detects its marker and
        // upserts the single status comment in place.
        self.publish_status_comments(now_ms);
        // A blocked queue still makes progress on feedback only. Re-assert the
        // paused check after every core transition so a newly tagged pull
        // request cannot publish a normal queued/validating run.
        if self.state.blocked.is_some() {
            self.publish_blocked_checks(now_ms);
        }
    }

    /// Enqueue the newest core-rendered status snapshot for every pull request
    /// whose visible status or strict marker changed since the last enqueue.
    ///
    /// This never changes a queue decision and never replaces a core command:
    /// it only synthesizes a display-only `Action::Comment`. The body is
    /// rendered entirely by the core; the runtime owns marker detection,
    /// generation fencing and the in-place upsert.
    fn publish_status_comments(&mut self, now_ms: u64) {
        let prs: Vec<PrNumber> = self.state.core.pull_requests.keys().copied().collect();
        let paused_reason = self.blocked_feedback_reason();
        let paused_targets = self.state.blocked_feedback_targets();
        let mut retained = BTreeSet::new();
        for pr in prs {
            let Some(snapshot) = self.state.core.status_snapshot(pr, now_ms) else {
                continue;
            };
            retained.insert(pr);
            let snapshot = match &paused_reason {
                Some(reason) if paused_targets.contains(&pr) => {
                    paused_status_snapshot(snapshot, reason, now_ms)
                }
                _ => snapshot,
            };
            let generation = self
                .state
                .core
                .pull_requests
                .get(&pr)
                .map(|record| record.generation)
                .unwrap_or_default();
            self.publish_status_comment(pr, generation, &snapshot);
        }
        self.state
            .status_published
            .retain(|pr, _| retained.contains(pr));
    }

    fn publish_status_comment(
        &mut self,
        pr: PrNumber,
        generation: Generation,
        snapshot: &StatusSnapshot,
    ) {
        let key = status_content_key(snapshot);
        if self.state.status_published.get(&pr) != Some(&key) {
            self.enqueue_status_comment(pr, generation, snapshot.comment_body());
            self.state.status_published.insert(pr, key);
        }
    }

    fn enqueue_status_comment(&mut self, pr: PrNumber, generation: Generation, body: String) {
        // Coalesce onto a pending status publication for the same PR. The
        // newest body wins; a later retry of the same command is body-hash
        // deduplicated by the runtime and still targets the one comment.
        // Only coalesce a command whose body has not already been handed to
        // GitHub. Replacing a `Sending`/`Recovering` body would be lost when
        // its older attempt settles and removes the entry; a fresh command
        // then carries the newer snapshot.
        let pending = self.state.outbox.iter_mut().find(|(_, entry)| {
            entry.phase == OutboxPhase::Ready
                && entry.command.pr == pr
                && matches!(
                    &entry.command.action,
                    Action::Comment { body, reply_to: None, .. }
                        if body.contains(STATUS_MARKER_PREFIX)
                )
        });
        if let Some((_, entry)) = pending {
            entry.command.generation = generation;
            entry.command.action = Action::Comment {
                body,
                reply_to: None,
                check_failure: None,
            };
            return;
        }
        // The previous body was already handed to GitHub, may have reached it,
        // or is being read. Keep the exact attempt for its legitimate
        // settlement and comment ID, but fence any replay so an obsolete
        // paused body cannot publish after the replacement. This applies in
        // both directions: entering a pause and resuming from one.
        for entry in self.state.outbox.values_mut() {
            if entry.command.pr == pr
                && matches!(
                    entry.phase,
                    OutboxPhase::Sending
                        | OutboxPhase::Recovering
                        | OutboxPhase::Reading
                        | OutboxPhase::Ambiguous
                )
                && matches!(
                    &entry.command.action,
                    Action::Comment { body, reply_to: None, .. }
                        if body.contains(STATUS_MARKER_PREFIX)
                )
            {
                entry.superseded = true;
            }
        }
        let id = self
            .state
            .next_status_id
            .unwrap_or(0)
            .max(STATUS_COMMAND_ID_BASE);
        self.state.next_status_id = Some(id.saturating_add(1));
        self.enqueue(Command {
            id,
            pr,
            generation,
            action: Action::Comment {
                body,
                reply_to: None,
                check_failure: None,
            },
        });
    }

    /// The concrete fail-closed reason, bounded for one Markdown line.
    fn blocked_feedback_reason(&self) -> Option<String> {
        let blocked = self.state.blocked.as_ref()?;
        let reason = sanitize_comment_reason(&blocked.message);
        Some(if reason.is_empty() {
            "a critical queue command failed".to_owned()
        } else {
            reason
        })
    }

    /// Publish one paused `mergespan` check per feedback target. The blocked
    /// pull request gets a Failure (the queue stopped on its command); every
    /// other queued pull request keeps its position and state but is visibly
    /// paused. Each target is one outbox command, so a free-plan invocation
    /// sends at most one check update.
    fn publish_blocked_checks(&mut self, now_ms: u64) {
        let Some(reason) = self.blocked_feedback_reason() else {
            return;
        };
        let blocked_pr = self.state.blocked.as_ref().and_then(|blocked| blocked.pr);
        let revocation_pending = self
            .state
            .blocked
            .as_ref()
            .and_then(|blocked| blocked.gate_revocation.as_ref())
            .is_some();
        let targets = self.state.blocked_feedback_targets();
        for pr in targets {
            // The gate revocation is the one command that must run before a
            // resume. A paused check shares its check-run identity, so adding
            // one here would remove the revocation from the outbox.
            if revocation_pending && Some(pr) == blocked_pr {
                continue;
            }
            let Some(record) = self.state.core.pull_requests.get(&pr).cloned() else {
                continue;
            };
            let paused = self
                .state
                .core
                .status_snapshot(pr, now_ms)
                .map(|snapshot| paused_status_snapshot(snapshot, &reason, now_ms));
            let (state, title, summary) = if Some(pr) == blocked_pr {
                let summary = paused
                    .as_ref()
                    .map(StatusSnapshot::summary)
                    .unwrap_or_else(|| {
                        paused_fallback_snapshot(pr, &record.head_sha, &reason, now_ms).summary()
                    });
                (CheckState::Failure, PAUSED_CHECK_TITLE.to_owned(), summary)
            } else {
                let Some(paused) = paused else {
                    continue;
                };
                (
                    check_state_for_snapshot(&paused),
                    format!("{}{}", paused.title(), PAUSED_CHECK_SUFFIX),
                    paused.summary(),
                )
            };
            let key = paused_check_key(&state, &title, &summary);
            if self.state.paused_check_published.get(&pr) == Some(&key) {
                // A core transition may have queued a normal check for the
                // same PR while the pause held the content steady. The paused
                // command already owns the visible surface; the normal one
                // must not run before the resume publishes its replacement.
                self.drop_normal_checks(pr);
                continue;
            }
            self.state.paused_check_published.insert(pr, key);
            let command = self.allocate_core_command(
                pr,
                record.generation,
                Action::PublishCheckRun {
                    name: CHECK_NAME.into(),
                    head_sha: record.head_sha,
                    state,
                    title: Some(title),
                    summary,
                    details_url: None,
                },
            );
            self.enqueue(command);
        }
    }

    /// Remove ordinary check publications for one PR while a paused check owns
    /// the surface. The exact gate revocation is not a display update and is
    /// never dropped.
    fn drop_normal_checks(&mut self, pr: PrNumber) {
        let stale: Vec<CommandId> = self
            .state
            .outbox
            .iter()
            .filter(|(id, entry)| {
                entry.command.pr == pr
                    && matches!(entry.command.action, Action::PublishCheckRun { .. })
                    && !is_paused_check(&entry.command.action)
                    && self.is_gate_revocation(**id).is_none()
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.state.outbox.remove(&id);
            self.state.session.revocation_merges.remove(&id);
        }
    }

    /// Allocate a command id from the same monotonic space as core commands.
    ///
    /// Paused checks must sort after any normal check they replace, and the
    /// normal check restored on resume must sort after them. Sharing the core
    /// allocator keeps the existing latest-command-wins display rule intact;
    /// a separate synthetic range would let an older paused check survive a
    /// newer normal publication.
    fn allocate_core_command(
        &mut self,
        pr: PrNumber,
        generation: Generation,
        action: Action,
    ) -> Command {
        self.state.core.next_command_id = self.state.core.next_command_id.saturating_add(1);
        Command {
            id: self.state.core.next_command_id,
            pr,
            generation,
            action,
        }
    }

    /// Remove every remaining paused check command after resume. A normal
    /// replacement is allocated after these commands and removes them through
    /// `enqueue`; this sweep covers a PR whose snapshot cannot be restored.
    fn drop_paused_checks(&mut self) {
        let stale: Vec<CommandId> = self
            .state
            .outbox
            .iter()
            .filter(|(_, entry)| is_paused_check(&entry.command.action))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.state.outbox.remove(&id);
            self.state.session.revocation_merges.remove(&id);
        }
    }

    /// Restore the ordinary check surface for one PR after the pause clears.
    ///
    /// This is unconditional for a PR whose check was overridden: the core's
    /// `last_check` cache is intentionally untouched so the raw squash-refusal
    /// evidence it carries survives. The restored command reuses that raw
    /// display summary and details link instead of replacing them with the
    /// rendered status body.
    fn publish_current_check(&mut self, pr: PrNumber, now_ms: u64) {
        let Some(record) = self.state.core.pull_requests.get(&pr).cloned() else {
            return;
        };
        let Some(snapshot) = self.state.core.status_snapshot(pr, now_ms) else {
            return;
        };
        let state = check_state_for_snapshot(&snapshot);
        let mut summary = snapshot.summary();
        let raw = record.last_check.as_ref().filter(|check| {
            check.generation == record.generation && check.head_sha == record.head_sha
        });
        if let Some(raw_summary) = raw
            .filter(|check| {
                check.state == CheckState::Validating
                    && check.summary.starts_with(SQUASH_REFUSAL_PREFIX)
            })
            .map(|check| check.summary.as_str())
        {
            if !summary.contains(raw_summary) {
                summary.push_str("\n\n");
                summary.push_str(raw_summary);
            }
        }
        let details_url = raw.and_then(|check| check.details_url.clone());
        let command = self.allocate_core_command(
            pr,
            record.generation,
            Action::PublishCheckRun {
                name: CHECK_NAME.into(),
                head_sha: record.head_sha,
                state,
                title: Some(snapshot.title()),
                summary,
                details_url,
            },
        );
        self.enqueue(command);
    }

    fn next_blocked_hint_work(&mut self, now_ms: u64) -> Option<Work> {
        let number = self
            .state
            .hints
            .iter()
            .find(|(number, hint)| {
                self.state.blocked_hint_discovery(**number)
                    && (hint.in_flight || now_ms >= hint.next_attempt_at_ms)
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

    fn enqueue(&mut self, command: Command) {
        self.supersede_label_intents(&command);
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
                self.state.session.revocation_merges.remove(&id);
            }
        }
        self.state
            .outbox
            .entry(command.id)
            .or_insert_with(|| OutboxEntry::ready(command));
    }

    /// A new label intent for one PR supersedes older conflicting intents.
    /// Unsent/ambiguous commands are removed. A command whose send may already
    /// have been handed to GitHub is kept only to accept/settle that attempt,
    /// marked `superseded` so it is never replayed on top of the newer intent.
    /// A bundled add with only a partial overlap keeps its untargeted labels.
    fn supersede_label_intents(&mut self, command: &Command) {
        let Some(new_labels) = label_intent_labels(&command.action) else {
            return;
        };
        let new_labels: BTreeSet<&str> = new_labels.iter().map(String::as_str).collect();
        let candidates: Vec<(CommandId, OutboxEntry)> = self
            .state
            .outbox
            .iter()
            .filter(|(id, entry)| {
                **id != command.id
                    && entry.command.pr == command.pr
                    && label_intent_labels(&entry.command.action).is_some()
            })
            .map(|(id, entry)| (*id, entry.clone()))
            .collect();
        for (id, mut entry) in candidates {
            let Some(old_labels) = label_intent_labels(&entry.command.action) else {
                continue;
            };
            let overlap: Vec<String> = old_labels
                .iter()
                .filter(|label| new_labels.contains(label.as_str()))
                .cloned()
                .collect();
            if overlap.is_empty() {
                continue;
            }
            if overlap.len() == old_labels.len() {
                if matches!(
                    entry.phase,
                    OutboxPhase::Ready | OutboxPhase::Ambiguous | OutboxPhase::Blocked
                ) {
                    self.state.outbox.remove(&id);
                } else {
                    // Sending/Recovering: the POST may already have landed.
                    // Keep the exact attempt for settlement, but fence replay.
                    entry.superseded = true;
                    self.state.outbox.insert(id, entry);
                }
            } else if let Action::AddLabels { labels, .. } = &mut entry.command.action {
                // A bundled add keeps the labels this intent did not replace.
                // Its already-issued POST may still contain the old label, so
                // the newer intent must settle after it, but any retry now
                // carries only the remaining (untargeted) labels.
                labels.retain(|label| !new_labels.contains(label.as_str()));
                self.state.outbox.insert(id, entry);
            } else {
                continue;
            }
            self.clear_unlabel_owner(command.pr, id);
            for label in overlap {
                self.drop_pending_label_command(command.pr, &label, id);
            }
        }
    }

    fn clear_unlabel_owner(&mut self, pr: PrNumber, command_id: CommandId) {
        if let Some(record) = self.state.core.pull_requests.get_mut(&pr) {
            if record.unlabel_pending == Some(command_id) {
                record.unlabel_pending = None;
            }
        }
    }

    fn drop_pending_label_command(&mut self, pr: PrNumber, label: &str, command_id: CommandId) {
        let Some(labels) = self.state.pending_panel.get_mut(&pr) else {
            return;
        };
        let owned = labels
            .get(label)
            .is_some_and(|pending| pending.command_id == Some(command_id));
        if !owned {
            return;
        }
        if let Some(pending) = labels.remove(label) {
            self.pending_events.extend(pending.awaiting_actor);
        }
        if labels.is_empty() {
            self.state.pending_panel.remove(&pr);
        }
    }

    fn unlabel_pending_is_live(&self, pr: PrNumber) -> bool {
        self.state
            .core
            .pull_requests
            .get(&pr)
            .and_then(|record| record.unlabel_pending)
            .is_some_and(|id| self.state.outbox.contains_key(&id))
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
            self.state.session.revocation_merges.remove(&id);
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
        let queue_label = state.config.queue_label.clone();
        state.core.pull_requests.retain(|pr, record| {
            Some(*pr) == active_pr
                || record.queue.is_some()
                || record.unlabel_pending.is_some()
                || dependents.contains(pr)
                || record.is_eligible(&state.config)
                || (record.state == PrState::Open && record.has_label(&queue_label))
        });
        if state.core.pull_requests.len() < before {
            state.core.pruned_observations_through = Some(state.next_seq);
        }
        // Status evidence is history, not a tombstone. Drop it together with
        // the settled record it explains; a later re-entry starts a fresh
        // status episode and old checkpoints are never backfilled.
        state
            .core
            .status_evidence
            .retain(|pr, _| state.core.pull_requests.contains_key(pr) || dependents.contains(pr));
        state.recorded_exits.retain(|pr, generation| {
            state
                .core
                .pull_requests
                .get(pr)
                .is_some_and(|record| record.generation == *generation)
        });

        // Attempt identity is `(pr, generation, head)`. Legacy pre-attempt IDs have
        // no generation and also remain while an owned retirement is pending.
        let mut check_attempts: BTreeSet<(PrNumber, Generation, &str)> = state
            .core
            .pull_requests
            .iter()
            .filter(|(pr, record)| Some(**pr) == active_pr || record.queue.is_some())
            .map(|(pr, record)| (*pr, record.generation, record.head_sha.as_str()))
            .collect();
        check_attempts.extend(state.outbox.values().filter_map(
            |entry| match &entry.command.action {
                Action::PublishCheckRun { head_sha, .. }
                | Action::MergePullRequest { head_sha, .. } => Some((
                    entry.command.pr,
                    entry.command.generation,
                    head_sha.as_str(),
                )),
                _ => None,
            },
        ));
        let mut legacy_check_heads: BTreeSet<(PrNumber, &str)> = check_attempts
            .iter()
            .map(|(pr, _, head)| (*pr, *head))
            .collect();
        for entry in state.outbox.values() {
            if let Action::CompleteLegacyCheckRun { head_sha, .. } = &entry.command.action {
                legacy_check_heads.insert((entry.command.pr, head_sha.as_str()));
            }
        }
        state.session.check_runs.retain(|id, _| {
            match crate::queue_api::parse_check_external_id_for_compaction(id) {
                Some((pr, Some(generation), head)) => {
                    check_attempts.contains(&(pr, generation, head))
                }
                Some((pr, None, head)) => legacy_check_heads.contains(&(pr, head)),
                None => false,
            }
        });
        // A confirmed comment ID can be re-adopted. An unsettled create claim
        // must survive even when the PR and all its display work expire.
        state.session.status_comments.retain(|pr, intent| {
            intent.ambiguous_create.is_some()
                || state.core.pull_requests.contains_key(pr)
                || dependents.contains(pr)
        });
    }

    fn command_is_relevant(&self, command: &Command) -> bool {
        // A gate revocation scheduled by an operator resume must survive until
        // it is confirmed, whatever the core state says.
        if self
            .state
            .blocked
            .as_ref()
            .and_then(|blocked| blocked.gate_revocation.as_ref())
            .is_some_and(|revocation| revocation.revocation_command_id == command.id)
        {
            return true;
        }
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
            Action::VerifyPullRequestHeadReuse { .. } => matches!(
                &self.state.core.active,
                Some(active)
                    if active.pr == command.pr
                        && active.generation == command.generation
                        && matches!(
                            active.phase,
                            mergespan_core::CandidatePhase::ProvingReuse { command_id }
                                if command_id == command.id
                        )
            ),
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
            Action::RemoveLabel { label } => {
                label == &self.state.config.urgent_label
                    || command.id >= PANEL_COMMAND_ID_BASE
                    || self
                        .state
                        .outbox
                        .get(&command.id)
                        .is_some_and(|entry| entry.superseded)
                    || self
                        .state
                        .core
                        .pull_requests
                        .get(&command.pr)
                        .and_then(|record| record.unlabel_pending)
                        == Some(command.id)
            }
            // Comments/reactions are append-only and may explain a failure
            // from an older generation, so they are never fenced by generation.
            Action::Comment { .. }
            | Action::React { .. }
            | Action::CompleteLegacyCheckRun { .. } => true,
            Action::AddLabel { .. } | Action::AddLabels { .. } => true,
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
        self.sync_view_state(now_ms);
        let Some(active) = self.state.core.active.as_ref() else {
            self.state.active_environment = None;
            self.state.active_poll = None;
            self.state.active_checks = None;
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

    /// Maintain the display-only view caches. Every field here is advisory:
    /// no queue decision reads it.
    fn sync_view_state(&mut self, now_ms: u64) {
        self.state
            .observed_pull_requests
            .retain(|_, observation| observation.is_fresh(now_ms));
        let queued: BTreeSet<PrNumber> = self.state.core.queue.iter().copied().collect();
        self.state.queue_since.retain(|pr, _| queued.contains(pr));
        for pr in &self.state.core.queue {
            self.state.queue_since.entry(*pr).or_insert(now_ms);
        }

        // An echo that never arrives must not suppress a later real label
        // event forever.
        self.state.pending_panel.retain(|_, labels| {
            labels.retain(|_, pending| {
                if now_ms.saturating_sub(pending.requested_at_ms) < PANEL_ECHO_TTL_MS {
                    return true;
                }
                self.pending_events.extend(pending.awaiting_actor.take());
                false
            });
            !labels.is_empty()
        });

        let active_pr = self.state.core.active.as_ref().map(|active| active.pr);
        let tracked: BTreeSet<PrNumber> = self.state.core.pull_requests.keys().copied().collect();
        self.state.pr_info.retain(|pr, info| {
            Some(*pr) == active_pr
                || tracked.contains(pr)
                || now_ms.saturating_sub(info.updated_at_ms) <= HISTORY_RETENTION_MS
        });
    }

    /// True when the alarm should prune one batch of retained history.
    pub fn history_prune_due(&self, now_ms: u64) -> bool {
        self.state.next_history_prune_ms <= now_ms
    }

    /// Record a completed history prune (even a partial one).
    pub fn note_history_pruned(&mut self, now_ms: u64) {
        self.state.next_history_prune_ms = now_ms.saturating_add(HISTORY_PRUNE_INTERVAL_MS);
    }

    fn poll_matches_active(&self, generation: Generation) -> bool {
        self.state.core.active.as_ref().is_some_and(|active| {
            active.generation == generation
                && matches!(active.phase, mergespan_core::CandidatePhase::Validating)
        })
    }

    fn install_config(
        &mut self,
        now_ms: u64,
        config: Config,
        source_sha: Option<Sha>,
        config_source: ConfigSource,
    ) {
        let changed = config != self.state.config;
        self.state.config = config.clone();
        self.state.config_sha = source_sha;
        self.state.config_source = config_source;
        self.state.core.config = config;
        self.state.pending_config = None;
        if changed {
            self.state.reconcile = None;
            self.state.reconcile_attempts = 0;
            self.state.next_reconcile_at_ms = now_ms;
        }
        // Re-evaluate eligibility and pump under the new configuration. The
        // core ignores the timer unless a candidate timeout is due.
        self.apply_core_event(now_ms, Event::Timer { now_ms });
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

fn is_blocked_feedback(action: &Action) -> bool {
    match action {
        // A rejection reaction is append-only and cannot mutate queue or
        // label state, so an already-queued `confused` may finish draining
        // while the queue is hard-blocked. `+1` keeps its existing scheduling
        // acknowledgement semantics and is not drained here.
        Action::React { content, .. } if content == "confused" => true,
        Action::Comment {
            reply_to: Some(_), ..
        } => true,
        // The single status comment is the queue's feedback surface. It is
        // display-only and is allowed to publish the paused snapshot.
        action if is_status_comment(action) => true,
        // Paused `mergespan` checks are display-only. They are identified by
        // the title this coordinator writes; a normal check can never carry it.
        action if is_paused_check(action) => true,
        _ => false,
    }
}

/// True for a check run this coordinator rewrote while the queue was paused.
fn is_paused_check(action: &Action) -> bool {
    matches!(
        action,
        Action::PublishCheckRun { title: Some(title), .. }
            if title == PAUSED_CHECK_TITLE || title.ends_with(PAUSED_CHECK_SUFFIX)
    )
}

/// Overlay the fail-closed pause on a rendered core snapshot.
///
/// Queued and validating snapshots switch their reason to `queue_paused` so
/// the visible status and strict marker agree. Terminal snapshots keep their
/// real result and gain a hold line: the pull request is still merged or
/// removed, but the queue itself needs a maintainer.
fn paused_status_snapshot(
    mut snapshot: StatusSnapshot,
    reason: &str,
    now_ms: u64,
) -> StatusSnapshot {
    snapshot.updated_at_ms = now_ms;
    snapshot.next_action = Some(RESUME_INSTRUCTION.to_owned());
    match snapshot.state {
        StatusState::Queued | StatusState::Validating => {
            snapshot.reason = StatusReason::QueuePaused;
            snapshot.reason_summary = Some(format!("queue paused: {reason}"));
            snapshot.wait_reason = None;
            snapshot.hold = None;
        }
        StatusState::Merged | StatusState::Removed => {
            snapshot.hold = Some(format!("Queue paused: {reason}"));
        }
    }
    snapshot
}

/// Display-only fallback for a blocked PR whose checkpoints predate status
/// evidence and therefore cannot render a snapshot.
fn paused_fallback_snapshot(
    pr: PrNumber,
    head_sha: &str,
    reason: &str,
    now_ms: u64,
) -> StatusSnapshot {
    StatusSnapshot {
        pr,
        state: StatusState::Queued,
        reason: StatusReason::QueuePaused,
        head_sha: head_sha.to_owned(),
        candidate_sha: None,
        merge_sha: None,
        merge_verified: false,
        position: None,
        urgent: false,
        wait_reason: None,
        checks: Vec::new(),
        failures: Vec::new(),
        check_failure: None,
        base_check_failure: None,
        reason_summary: Some(format!("queue paused: {reason}")),
        next_action: Some(RESUME_INSTRUCTION.to_owned()),
        hold: None,
        updated_at_ms: now_ms,
    }
}

fn check_state_for_snapshot(snapshot: &StatusSnapshot) -> CheckState {
    match snapshot.state {
        StatusState::Queued => CheckState::queued(snapshot.position.unwrap_or(1)),
        StatusState::Validating => CheckState::Validating,
        StatusState::Merged => CheckState::Success,
        StatusState::Removed => CheckState::Failure,
    }
}

/// Stable content identity for a paused check publication.
fn paused_check_key(state: &CheckState, title: &str, summary: &str) -> String {
    format!("{state:?}\n{title}\n{summary}")
}

/// True for the runtime's updatable per-PR status publication command.
pub(crate) fn is_status_comment(action: &Action) -> bool {
    matches!(
        action,
        Action::Comment { body, reply_to: None, .. } if body.contains(STATUS_MARKER_PREFIX)
    )
}

/// Stable content identity for a rendered status snapshot.
///
/// The core intentionally varies `updated_at_ms` on every reduction; it must
/// not cause a publication. The visible summary plus the strict marker (with
/// the timestamp zeroed) covers everything [`StatusSnapshot::same_content`]
/// compares, including display-only fields such as position, wait reason,
/// checks and the manual hold.
fn status_content_key(snapshot: &StatusSnapshot) -> String {
    let mut marker = snapshot.marker();
    marker.updated_at_ms = 0;
    format!(
        "{}\n{}",
        snapshot.summary(),
        serde_json::to_string(&marker).expect("status marker is serializable")
    )
}

fn action_class(action: &Action) -> ActionClass {
    match action {
        action if is_status_comment(action) => ActionClass::Display,
        Action::Comment {
            check_failure: Some(_),
            ..
        } => ActionClass::Read,
        Action::CreateCandidate { .. }
        | Action::MergePullRequest { .. }
        | Action::CleanupCandidate { .. }
        | Action::RemoveLabel { .. } => ActionClass::CriticalMutation,
        Action::AddLabel { .. }
        | Action::AddLabels { .. }
        | Action::PublishCheckRun { .. }
        | Action::CompleteLegacyCheckRun { .. }
        | Action::Comment { .. }
        | Action::React { .. } => ActionClass::Display,
        Action::VerifyCandidateChecks { .. }
        | Action::VerifyMergeReadiness { .. }
        | Action::VerifyPullRequestHeadReuse { .. } => ActionClass::Read,
    }
}

fn label_intent_labels(action: &Action) -> Option<Vec<String>> {
    match action {
        Action::AddLabel { label } | Action::RemoveLabel { label } => Some(vec![label.clone()]),
        Action::AddLabels { labels, .. } => Some(labels.clone()),
        _ => None,
    }
}

fn sanitize_comment_reason(reason: &str) -> String {
    let one_line: String = reason
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(200)
        .collect();
    one_line.trim().to_owned()
}

fn backoff_ms(attempts: u32) -> u64 {
    let exponent = attempts.saturating_sub(1).min(6);
    (BACKOFF_BASE_MS << exponent).min(BACKOFF_MAX_MS)
}

#[cfg(test)]
#[path = "coordinator_tests.rs"]
pub(crate) mod coordinator_tests;

#[cfg(test)]
#[path = "full_ci_tests.rs"]
pub(crate) mod full_ci_tests;

#[cfg(test)]
#[path = "upgrade_tests.rs"]
pub(crate) mod upgrade_tests;
