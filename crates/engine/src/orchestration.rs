//! Runtime-neutral orchestration for one repository Durable Object.
//!
//! Everything here is portable: no Workers types, no clock, no console. The
//! Cloudflare runtime supplies the GitHub API client ([`Connector`]), the
//! slice [`Budget`] transport and the console sink; [`durable`] supplies the
//! SQLite checkpoint and the alarm.
//!
//! [`execute`] is the single place that turns one coordinator [`Work`] into a
//! [`WorkResult`]. It keeps the pre-build re-observation, the intent-error
//! short circuit and the adapter-error classification that the coordinator's
//! retry/block policy depends on.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use mergespan_core::{Action, CommandOutcome, Event, FailureKind, HeadActor, PrState};
use mergespan_github::api::{GitHubApi, Transport, TransportRequest, TransportResponse};
use mergespan_github::auth::{Auth, Signer};
use mergespan_github::error::TransportError;
use mergespan_github::model::{CreateInstallationTokenRequest, Repo};
use serde::{Deserialize, Serialize};

use crate::coordinator::{
    ConfigSource, Coordinator, CoordinatorState, PanelRecord, PullRequestFetch, Signal,
    WebhookHint, Work, WorkOp, WorkResult,
};
use crate::hint::HintEnvelope;
use crate::platform;
use crate::queue_api::{
    is_transient_queue, CommandExecution, CommentPermission, QueueError, QueueSession,
    SessionContext, SquashCheckpoint, StatusCommentIntent,
};

/// Hard ceiling on GitHub calls in one alarm slice. One coordinator work item
/// per slice, with room below the Workers Free subrequest limit.
pub const MAX_SLICE_CALLS: u8 = 45;

/// Verified repository identity for one Durable Object. It binds the numeric
/// repository ID, the installation that may act on it and the canonical
/// `owner/name`; a hint for any other repository is rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    id: u64,
    installation: u64,
    repo: String,
}

impl Identity {
    /// Derives the identity from a verified hint. Rejects zero IDs and
    /// repository names that GitHub cannot round-trip.
    pub fn from_hint(hint: &HintEnvelope) -> Result<Self, IdentityError> {
        Self::from_parts(
            hint.repository_id,
            hint.installation_id,
            &hint.repository_owner,
            &hint.repository_name,
        )
    }

    /// Builds the identity from the console-authorized numeric ids and the
    /// canonical `owner/name`. The same validation as [`Self::from_hint`]
    /// applies, so a console request can never persist a different identity
    /// shape than a webhook.
    pub fn from_parts(
        repository_id: u64,
        installation_id: u64,
        owner: &str,
        name: &str,
    ) -> Result<Self, IdentityError> {
        let repo = Repo::new(owner, name).map_err(|_| IdentityError::InvalidRepository)?;
        if repository_id == 0 || installation_id == 0 {
            return Err(IdentityError::InvalidIdentity);
        }
        Ok(Self {
            id: repository_id,
            installation: installation_id,
            repo: repo.full_name().to_ascii_lowercase(),
        })
    }

    /// Numeric repository ID.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Installation allowed to mint tokens for this repository.
    pub fn installation(&self) -> u64 {
        self.installation
    }

    /// Canonical lower-case `owner/name`.
    pub fn repo(&self) -> &str {
        &self.repo
    }

    /// The numeric repository and installation both match, regardless of slug.
    pub(crate) fn same_binding(&self, other: &Self) -> bool {
        self.id == other.id && self.installation == other.installation
    }

    /// True when both identities name the same numeric repository and
    /// canonical `owner/name`, regardless of installation. Binding a new
    /// installation is allowed only on this match.
    pub fn same_repository(&self, other: &Self) -> bool {
        self.id == other.id && self.repo == other.repo
    }

    /// Copy this identity with a different installation. Used only after the
    /// new installation has proven access with a successful token.
    pub fn with_installation(&self, installation: u64) -> Self {
        Self {
            id: self.id,
            installation,
            repo: self.repo.clone(),
        }
    }
}

/// Why an identity could not be derived. Kept separate from the runtime error
/// type so callers decide whether it is a 4xx rejection or a 5xx fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityError {
    InvalidRepository,
    InvalidIdentity,
}

impl IdentityError {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidRepository => "invalid repository",
            Self::InvalidIdentity => "invalid identity",
        }
    }
}

/// Durable per-repository state: identity, coordinator document, pending
/// signals folded in at the next slice boundary, and failure backoff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub identity: Identity,
    pub coordinator: Option<CoordinatorState>,
    pub pending: BTreeSet<Signal>,
    pub retry_at: u64,
    pub failures: u32,
    /// Reconcile receipts accepted before the first coordinator existed. The
    /// next slice merges them into `CoordinatorState::panel_requests` in the
    /// same checkpoint that creates the coordinator. Older checkpoints omit
    /// the field and deserialize as empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bootstrap_panel_requests: BTreeMap<String, PanelRecord>,
    /// Set when GitHub keeps refusing an installation token with 404, the
    /// definitive "installation or repository is gone" answer, or when a
    /// terminal configuration/removal state makes retries useless. A dormant
    /// queue has no periodic alarm; only relevant work may wake it. A 422 is
    /// treated as an ordinary failure because it also means
    /// validation/spam. Older checkpoints omit the field and deserialize as
    /// awake.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dormant: bool,
    /// Why the queue is dormant. Absent in old checkpoints and while awake.
    /// Kept as an optional additive field so an old reader still decodes the
    /// snapshot (it ignores the unknown key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dormant_reason: Option<DormantReason>,
    /// A different installation ID that named this exact repository. The
    /// stored binding is kept until a slice proves the new installation can
    /// mint a repository-scoped token; only then does it become the identity.
    /// Older checkpoints omit the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_installation: Option<u64>,
    /// Monotonic lifecycle fence. Dormancy and every wake bump it so a slice,
    /// settlement or squash checkpoint selected under an older lifecycle can
    /// never re-arm the queue or apply its result as current.
    #[serde(default)]
    pub lifecycle_generation: u64,
    /// Accepted comments still owed one dormant authorization attempt.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub comment_probes: BTreeSet<u64>,
    /// Read-only compatibility with snapshots that didn't record probe IDs.
    #[serde(default, skip_serializing)]
    pub comment_probe: bool,
    /// Consecutive slices whose last connect was refused as not-installed.
    /// Only these count toward [`DORMANT_AFTER_FAILURES`], so unrelated
    /// failures cannot make a first lost-installation refusal go dormant.
    /// Older checkpoints omit the field and deserialize as zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub uninstalled_failures: u32,
    /// First instant this repository's retained state may be deleted, or
    /// `None` while it is not awaiting deletion. A matched signed removal or
    /// the seventh definitive not-installed refusal starts the fixed
    /// [`RETENTION_WINDOW_MS`] window once; later removals never extend it.
    /// Only live access proven and checkpointed before the deadline clears it.
    /// At expiry the checkpoint stays frozen. Older checkpoints omit the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_deadline_ms: Option<u64>,
    /// Access-only proof for a store that has not built a coordinator. New
    /// receipts (including after a purge) do not establish a binding.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binding_verified: bool,
    /// Exact numeric comment IDs that reached a terminal disposition. The ID
    /// replaces the generic delivery receipt as the comment execution key, so
    /// a replay with a fresh webhook delivery UUID can never redo an effect.
    /// Retained with the state (no age or count cutoff, matching the previous
    /// retained receipts) and across restart, dormancy and removal.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub terminal_comments: BTreeSet<u64>,
    /// Exact delivery UUIDs whose matched removal or label/actor evidence was
    /// already spent. A replay is suppressed without a new receipt row; the
    /// marker is written in the same transaction as the first accepted effect
    /// or evidence. It is keyed by the webhook UUID, not by PR/head/login, so
    /// a fresh delivery still contributes independent authority.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub spent_evidence: BTreeSet<String>,
    /// Bounded in-snapshot delivery summary. This replaces the per-delivery
    /// `delivery_attempts` rows for the current runtime: entries piggyback on
    /// the state write an accepted delivery already needs, and no-op replays
    /// append nothing. Older checkpoints omit the field.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub delivery_log: VecDeque<DeliveryRecord>,
    /// Bounded, approximate write diagnostics. Counts are only folded into a
    /// checkpoint that another change already requires, never written on their
    /// own. Older checkpoints omit the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_budget: Option<WriteBudget>,
}

/// Maximum in-snapshot delivery entries retained for diagnostics.
pub const MAX_DELIVERY_LOG: usize = 50;

/// One accepted delivery summary, bounded in the snapshot for the console.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryRecord {
    pub at_ms: u64,
    pub delivery_id: String,
    pub event: Option<String>,
    pub action: Option<String>,
    pub result: String,
}

/// Maximum hourly buckets retained for write diagnostics (25 = current hour
/// plus the last 24 complete hours).
pub const WRITE_BUDGET_HOURS: usize = 25;

/// Approximate rows written, bucketed by UTC hour. `sql_rows` comes from the
/// backend's cumulative counter (native `changes()`, Workers `rowsWritten`);
/// `alarms` counts successful alarm sets separately from SQL rows. A live
/// sample is folded into the next ordinary checkpoint, never its own write.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteBudget {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hours: BTreeMap<u64, WriteSample>,
    /// Increments once per observed store lifetime, not on counter decreases.
    #[serde(default)]
    pub lifetime: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_write_at_ms: Option<u64>,
    /// Samples after this instant are visible live but not crash-durable yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folded_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteSample {
    #[serde(default)]
    pub sql_rows: u64,
    #[serde(default)]
    pub alarms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    /// Actual SQL rows attributed to each engine operation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub operations: BTreeMap<String, u64>,
}

const WRITE_HOUR_MS: u64 = 3_600_000;

fn write_hour(now_ms: u64) -> u64 {
    now_ms / WRITE_HOUR_MS * WRITE_HOUR_MS
}

fn first_write_hour(now_ms: u64) -> u64 {
    write_hour(now_ms).saturating_sub((WRITE_BUDGET_HOURS as u64 - 1) * WRITE_HOUR_MS)
}

/// Process-local tail of one repository's store. Created empty on every
/// reopen, even when the last persisted counters happened to be zero.
#[derive(Default)]
pub(crate) struct WriteMeter {
    folded: bool,
    live_since_ms: std::cell::Cell<Option<u64>>,
    tail: WriteBudget,
}

impl WriteMeter {
    pub fn record(&mut self, now: u64, sql_rows: u64, alarms: u64, operation: &str) {
        if sql_rows == 0 && alarms == 0 {
            return;
        }
        self.live_since_ms
            .set(self.live_since_ms.get().or(Some(now)));
        self.tail
            .hours
            .retain(|hour, _| *hour >= first_write_hour(now));
        let sample = self.tail.hours.entry(write_hour(now)).or_default();
        sample.sql_rows += sql_rows;
        sample.alarms += alarms;
        if sql_rows != 0 {
            *sample.operations.entry(operation.to_owned()).or_default() += sql_rows;
        }
        self.tail.last_write_at_ms = Some(now);
    }

    pub fn sample(&self, previous: Option<WriteBudget>, now: u64) -> WriteBudget {
        let live_since = self.live_since_ms.get().unwrap_or(now);
        self.live_since_ms.set(Some(live_since));
        let start = first_write_hour(now);
        let end = write_hour(now);
        let old = previous.is_some();
        let mut view = previous.unwrap_or_default();
        view.hours.retain(|hour, _| (start..=end).contains(hour));
        if !self.folded {
            view.lifetime = view.lifetime.saturating_add(1);
            view.live_since_ms = Some(live_since);
            let gap_through = write_hour(live_since).min(end);
            let gap_start = if old {
                write_hour(view.folded_at_ms.unwrap_or(start)).max(start)
            } else {
                gap_through
            };
            for hour in (gap_start..=gap_through).step_by(WRITE_HOUR_MS as usize) {
                view.hours.entry(hour).or_default().partial = true;
            }
        }
        for (&hour, delta) in self.tail.hours.range(start..=end) {
            let row = view.hours.entry(hour).or_default();
            row.sql_rows += delta.sql_rows;
            row.alarms += delta.alarms;
            for (operation, count) in &delta.operations {
                *row.operations.entry(operation.clone()).or_default() += count;
            }
        }
        view.last_write_at_ms = view.last_write_at_ms.max(self.tail.last_write_at_ms);
        view
    }

    pub fn committed(&mut self) {
        self.folded = true;
        self.tail = WriteBudget::default();
    }
}

/// Why the runtime stopped scheduling a repository. Persisted so diagnostics
/// can explain a sleeping queue and so a wake cannot accidentally choose a
/// different lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DormantReason {
    /// The installation token was refused as gone after the existing streak.
    NotInstalled,
    /// A terminal connection/configuration failure: invalid App ID, unusable
    /// stored configuration, missing repository or unsupported repository
    /// shape. These cannot heal by retrying.
    TerminalConfiguration,
    /// The installation was removed (webhook evidence) and the stored binding
    /// matched the removal.
    Removed,
}

impl DormantReason {
    /// Stable lowercase name used by diagnostics and serialized payloads.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotInstalled => "not_installed",
            Self::TerminalConfiguration => "terminal_configuration",
            Self::Removed => "removed",
        }
    }
}

/// Consecutive not-installed refusals before a queue goes dormant. The normal
/// backoff reaches its five-minute cap first, so a token refusal that clears
/// within about ten minutes (for example right after the App is installed)
/// never sends a queue dormant. Only consecutive refusals count, so unrelated
/// failures cannot make a first lost-installation refusal go dormant.
pub const DORMANT_AFTER_FAILURES: u32 = 7;

/// Fixed window after which a removed (or definitively not-installed)
/// repository's retained state is deleted. Deliberately not configurable: a
/// shorter window could erase state a delayed redelivery still needs, and a
/// per-repository knob would make the guarantee hard to reason about.
pub const RETENTION_WINDOW_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// How often a dormant repository awaiting deletion rechecks whether the App
/// sees it again. Keeps a reinstall from waiting out the whole window without
/// turning a dead repository into a busy timer.
pub const RETENTION_CHECK_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl Snapshot {
    pub fn new(identity: Identity) -> Self {
        Self {
            identity,
            coordinator: None,
            pending: BTreeSet::new(),
            retry_at: 0,
            failures: 0,
            bootstrap_panel_requests: BTreeMap::new(),
            dormant: false,
            dormant_reason: None,
            pending_installation: None,
            lifecycle_generation: 0,
            comment_probes: BTreeSet::new(),
            comment_probe: false,
            uninstalled_failures: 0,
            retention_deadline_ms: None,
            binding_verified: false,
            terminal_comments: BTreeSet::new(),
            spent_evidence: BTreeSet::new(),
            delivery_log: VecDeque::new(),
            write_budget: None,
        }
    }

    pub(crate) fn provisional_binding(&self) -> bool {
        !self.binding_verified && self.coordinator.is_none()
    }

    /// Ends dormancy so newly accepted work runs at the next slice. The
    /// failure count is kept: if the App still does not cover the repository,
    /// the next refusal makes the queue dormant again without another ten
    /// minutes of retries. An ordinary backoff is left untouched.
    pub fn wake(&mut self) {
        if self.dormant && self.retention_deadline_ms.is_none() {
            self.dormant = false;
            self.dormant_reason = None;
            self.comment_probes.clear();
            self.retry_at = 0;
            self.lifecycle_generation = self.lifecycle_generation.saturating_add(1);
        }
    }

    /// Enters dormancy without scheduling another alarm. `retry_at` is left
    /// untouched: no timer is useful while asleep, and the next accepted
    /// relevant delivery re-arms the queue.
    pub fn dormant(&mut self, reason: DormantReason) {
        self.dormant = true;
        self.dormant_reason = Some(reason);
        self.lifecycle_generation = self.lifecycle_generation.saturating_add(1);
    }

    pub fn access_only(&self) -> bool {
        self.retention_deadline_ms.is_some()
            || if self.dormant {
                self.comment_probes.is_empty()
            } else {
                self.coordinator.as_ref().is_some_and(|state| {
                    state.is_hard_blocked() && !self.blocked_slice_ready(state)
                })
            }
    }

    /// True when a fail-closed block has work that may run without an
    /// operator: pause repair or feedback backfill, existing feedback, or
    /// eligible ingress for a pull request tagged during the pause.
    pub(crate) fn blocked_slice_ready(&self, state: &CoordinatorState) -> bool {
        state.blocked.is_some()
            && (state.needs_blocked_pause_repair()
                || state.needs_blocked_feedback_backfill()
                || state.has_blocked_feedback()
                || self.blocked_ingress_can_run(state))
    }

    /// A pending delivery may safely wake a blocked queue when it can only
    /// lead to read-only discovery of a not-yet-active pull request. Label
    /// changes must be for the configured queue or urgent label; a generic PR
    /// activity is also allowed because it may be the only signal for a PR
    /// opened with the queue label.
    fn blocked_ingress_can_run(&self, state: &CoordinatorState) -> bool {
        state.blocked.is_some()
            && self.pending.iter().any(|signal| match signal {
                Signal::Pull(number) => state.blocked_hint_discovery(*number),
                Signal::PullLabel { number, activity } => {
                    state.blocked_hint_discovery(*number)
                        && activity.added
                        && activity.label.as_deref().is_some_and(|label| {
                            label == state.config.queue_label || label == state.config.urgent_label
                        })
                }
                _ => false,
            })
    }

    /// Starts the fixed retention window once. A repeat removal or a later
    /// not-installed refusal during the same episode never moves the deadline:
    /// a repository cannot be kept alive by redelivering the evidence that
    /// retired it. A cancellation clears the field, so a genuinely new episode
    /// starts a fresh window.
    pub fn start_retention(&mut self, now_ms: u64) {
        if self.retention_deadline_ms.is_none() {
            self.retention_deadline_ms = Some(now_ms.saturating_add(RETENTION_WINDOW_MS));
        }
    }

    /// Cancels a pending deletion on positive access evidence. Bumps the
    /// lifecycle fence so a slice that already decided to purge under the old
    /// lifecycle cannot delete state that newer evidence has re-admitted.
    ///
    /// This deliberately cancels at or after the deadline too: a repository
    /// that answers a repository-scoped token is live, and the marker must
    /// not keep it eligible for deletion. The purge decision has its own
    /// stricter freshness fence (`checked_at >= deadline`), so only the purge
    /// path depends on when the evidence was gathered.
    pub fn cancel_retention(&mut self) {
        if self.retention_deadline_ms.take().is_some() {
            self.lifecycle_generation = self.lifecycle_generation.saturating_add(1);
        }
    }

    pub(crate) fn retention_expired(&self, now_ms: u64) -> bool {
        self.retention_deadline_ms
            .is_some_and(|deadline| now_ms >= deadline)
    }

    /// Keeps the pending deletion but invalidates any check that was selected
    /// before newer evidence arrived.
    ///
    /// A fresh signed delivery is not proof of restoration, so the deadline
    /// itself must survive. It is still new evidence that the repository may
    /// be live, so a final check already in flight must re-verify instead of
    /// deleting the delivery that just landed.
    pub fn fence_retention(&mut self) {
        if self.retention_deadline_ms.is_some() {
            self.lifecycle_generation = self.lifecycle_generation.saturating_add(1);
        }
    }

    /// Next instant a dormant retained queue must wake. Before the deadline it
    /// wakes at the low-frequency recheck interval; at or after the deadline a
    /// completed check waits one more interval rather than spinning.
    pub fn access_check_at(&self, now_ms: u64) -> u64 {
        let next = now_ms.saturating_add(RETENTION_CHECK_INTERVAL_MS);
        self.retention_deadline_ms
            .filter(|&deadline| now_ms < deadline)
            .map_or(next, |deadline| deadline.min(next))
    }

    pub(crate) fn migrate_comment_probes(&mut self) {
        if std::mem::take(&mut self.comment_probe) && self.dormant {
            self.comment_probes.extend(
                self.pending
                    .iter()
                    .filter_map(|signal| match signal {
                        Signal::Comment(command) => Some(command),
                        _ => None,
                    })
                    .chain(self.coordinator.iter().flat_map(|state| {
                        state
                            .pending_comments
                            .values()
                            .map(|pending| &pending.command)
                    }))
                    .filter(|command| is_probe_command(command))
                    .map(|command| command.comment_id),
            );
        }
    }

    /// Folds every signal accepted during the slice into the coordinator.
    /// Signals are drained, so a checkpoint taken after this call cannot
    /// replay them.
    pub fn apply_signals(&mut self, coordinator: &mut Coordinator, now_ms: u64) {
        for signal in std::mem::take(&mut self.pending) {
            let hint = match signal {
                Signal::Pull(number) => WebhookHint::PullRequest { number },
                Signal::PullLabel { number, activity } => {
                    WebhookHint::PullRequestLabel { number, activity }
                }
                Signal::Checks(head_sha) => WebhookHint::Checks { head_sha },
                Signal::Reconcile => WebhookHint::Reconcile,
                Signal::Comment(command) => WebhookHint::Comment(command),
                // Removal evidence was applied when the delivery was accepted;
                // it never becomes a coordinator hint.
                Signal::Removal { .. } => continue,
            };
            coordinator.on_webhook_hint(now_ms, hint);
        }
    }

    /// Exponential failure backoff, capped at five minutes and never earlier
    /// than the retained or server retry deadline. A run of not-installed
    /// refusals reaching [`DORMANT_AFTER_FAILURES`] makes the queue dormant
    /// with no alarm and no retry instant. Any other failure clears dormancy
    /// and keeps the computed retry instant, so a later accepted webhook
    /// cannot erase GitHub's rate-limit deadline.
    pub fn delay(&mut self, now_ms: u64, retry_at: u64, not_installed: bool) {
        let retry_at = retry_at.max(self.retry_at);
        self.failures = self.failures.saturating_add(1);
        if not_installed {
            self.uninstalled_failures = self.uninstalled_failures.saturating_add(1);
            if self.uninstalled_failures >= DORMANT_AFTER_FAILURES {
                self.dormant(DormantReason::NotInstalled);
                self.retry_at = 0;
                // Seven definitive refusals are enough to schedule deletion,
                // but the window starts only once per episode.
                self.start_retention(now_ms);
                return;
            }
        } else {
            self.uninstalled_failures = 0;
            if self.dormant {
                self.lifecycle_generation = self.lifecycle_generation.saturating_add(1);
            }
            self.dormant = false;
            self.dormant_reason = None;
        }
        let seconds = (10_u64 << self.failures.saturating_sub(1).min(6)).min(300);
        self.retry_at = retry_at.max(now_ms.saturating_add(seconds * 1000));
    }
}

/// Whether one accepted hint is allowed to wake a dormant queue.
///
/// Only a queue/urgent label event for the effective configuration (or the
/// documented default labels before the first coordinator exists) and a
/// base-branch move may wake it. A generic pull-request activity, check run or
/// workflow run stays a harmless recorded hint: it can never make a repository
/// whose installation is gone start calling GitHub again. A comment is instead
/// handled by a one-shot probe, which must prove the App mention
/// and actor write permission first. Console writes are handled by
/// [`Durable::panel`], not this list.
pub fn signal_wakes_dormant(snapshot: &Snapshot, signal: &Signal) -> bool {
    match signal {
        // A comment is only allowed to wake after its probe proves both the
        // App mention and the actor's write permission.
        Signal::Reconcile => true,
        Signal::PullLabel { activity, .. } => {
            let (queue, urgent) = snapshot
                .coordinator
                .as_ref()
                .map(|state| {
                    (
                        state.config.queue_label.as_str(),
                        state.config.urgent_label.as_str(),
                    )
                })
                .unwrap_or((
                    mergespan_core::config::DEFAULT_QUEUE_LABEL,
                    mergespan_core::config::DEFAULT_URGENT_LABEL,
                ));
            activity
                .label
                .as_deref()
                .is_some_and(|label| label == queue || label == urgent)
        }
        Signal::Pull(_) | Signal::Checks(_) | Signal::Comment(_) | Signal::Removal { .. } => false,
    }
}

pub(crate) fn is_probe_command(command: &crate::coordinator::CommentCommand) -> bool {
    crate::coordinator::KNOWN_COMMENT_COMMANDS.contains(&command.command.as_str())
}

/// Per-slice GitHub call budget. The runtime's transport consults
/// [`Budget::admit`] before every request and [`Budget::note`] after every
/// response so a 429/403 rate-limit signal defers the rest of the slice.
#[derive(Default)]
pub struct Budget {
    calls: Cell<u8>,
    retry_at: Cell<u64>,
}

impl Budget {
    /// True when this slice may not issue another GitHub request.
    pub fn exhausted(&self) -> bool {
        !self.has_capacity(1)
    }

    fn has_capacity(&self, requests: u8) -> bool {
        requests <= MAX_SLICE_CALLS.saturating_sub(self.calls.get()) && self.retry_at.get() == 0
    }

    /// Records one admitted request.
    pub fn admit(&self) {
        self.calls.set(self.calls.get().saturating_add(1));
    }

    /// Calls admitted from the critical budget so far. Advisory reads are not
    /// counted, so a rate limit on them cannot spend the merge's allowance.
    #[cfg(test)]
    pub(crate) fn calls(&self) -> u8 {
        self.calls.get()
    }

    /// Instant at which the slice may resume after a rate-limit response.
    pub fn retry_at(&self) -> u64 {
        self.retry_at.get()
    }

    /// Parses rate-limit headers and, on 429 or a 403 that carries
    /// `retry-after`/`x-ratelimit-remaining: 0`, defers the slice. Returns
    /// `Err` only when the clock is unavailable.
    pub fn note(&self, status: u16, headers: &[(String, String)]) -> Result<(), TransportError> {
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let retry_after = header("retry-after").and_then(|value| value.parse::<u64>().ok());
        let remaining = header("x-ratelimit-remaining");
        if status == 429 || (status == 403 && (retry_after.is_some() || remaining == Some("0"))) {
            let current =
                platform::now_ms().ok_or_else(|| TransportError::new("clock unavailable"))?;
            let reset = header("x-ratelimit-reset")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0)
                .saturating_mul(1000);
            let retry = current.saturating_add(retry_after.unwrap_or(60).saturating_mul(1000));
            self.retry_at
                .set(retry.max(reset).min(current.saturating_add(86_400_000)));
        }
        Ok(())
    }
}

/// Transport decorator that enforces the per-slice call budget and rate-limit
/// backoff. The inner transport owns the actual I/O.
pub struct Budgeted<T> {
    budget: Rc<Budget>,
    inner: T,
}

impl<T> Budgeted<T> {
    pub fn new(budget: Rc<Budget>, inner: T) -> Self {
        Self { budget, inner }
    }
}

impl<T: Transport> Transport for Budgeted<T> {
    fn has_capacity(&self, requests: u8) -> bool {
        self.budget.has_capacity(requests) && self.inner.has_capacity(requests)
    }

    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
        let observe_only = request.observe_only;
        if request.follow_redirects {
            return Err(TransportError::new("GitHub redirect refused"));
        }
        if !observe_only {
            // One coordinator work item per alarm, with room below the Free
            // limit. Advisory reads never spend or block on this budget so a
            // rate limit on them cannot poison the merge gate or squash PUT,
            // and a 429 they surface never sets the shared retry deadline.
            if self.budget.exhausted() {
                return Err(TransportError::new("GitHub slice budget exhausted"));
            }
            self.budget.admit();
        }
        let response = self.inner.send(request).await?;
        if !observe_only {
            self.budget.note(response.status, &response.headers)?;
        }
        Ok(response)
    }
}

/// Check the committed lifecycle on the dispatch poll, before starting the
/// inner transport. The single-threaded runtime cannot interleave a checkpoint
/// here; once the inner transport starts, its request cannot be recalled.
pub(crate) struct LifecycleTransport<T, F>(pub T, pub F);

impl<T: Transport, F: Fn() -> bool> Transport for LifecycleTransport<T, F> {
    fn has_capacity(&self, requests: u8) -> bool {
        self.0.has_capacity(requests)
    }

    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
        if !(self.1)() {
            return Err(TransportError::new("stale queue lifecycle"));
        }
        self.0.send(request).await
    }
}

/// Supplies the GitHub API client and App ID for one slice.
///
/// Implementations own credential handling: they read the App ID, parse the
/// private key and mint nothing themselves. Everything after the client is
/// built is neutral and lives in [`connect`].
pub trait Connector {
    /// Runtime-specific failure while building the client.
    type Error;
    /// HTTP transport, for example the Cloudflare fetch budget.
    type Transport: Transport;
    /// RS256 signer, for example WebCrypto.
    type Signer: Signer;

    /// Builds the API client for this slice. Called once per slice.
    fn api(
        &self,
    ) -> impl std::future::Future<Output = Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error>>;

    /// GitHub App numeric ID, or `None` when it is missing or zero.
    fn app_id(&self) -> Option<u64>;

    /// Rate-limit retry instant recorded by this slice's transport.
    fn retry_at(&self) -> u64;

    /// Deployment-wide verified bot identity cache, when the runtime can share
    /// one across repositories (native process) or slices (Worker isolate).
    ///
    /// Defaulted so existing connectors keep the durable per-repository cache.
    fn bot_identity_cache(&self) -> Option<Rc<crate::queue_api::BotIdentityCache>> {
        None
    }

    /// True when the shared per-slice call budget has no room for another
    /// GitHub request. Read batching stops before it issues a guaranteed
    /// rejection; everything already read still settles in one checkpoint.
    fn budget_exhausted(&self) -> bool {
        false
    }

    /// Mint a token scoped to exactly `repository_id` under
    /// `installation_id` and report whether the installation can see that
    /// numeric repository.
    ///
    /// `Present` is positive evidence and cancels retention. `Absent` is
    /// deletion evidence only when GitHub authenticated the refusal: a 404,
    /// or a 422 confirmed against the same installation's complete documented
    /// repository listing. An unconfirmed 422, permission/auth failure, rate
    /// limit, transport error or incomplete listing is `Unknown` and never
    /// authorizes deletion. Runtime implementations delegate to the GitHub
    /// `repository_token_presence` helper; the default is deliberately
    /// conservative.
    fn repository_token_presence(
        &self,
        _app_id: u64,
        _installation_id: u64,
        _repository_id: u64,
        _now_unix: u64,
    ) -> impl std::future::Future<Output = TokenPresence> {
        async { TokenPresence::Unknown }
    }

    /// Resolve the installation that currently covers `repo` with an App JWT
    /// through the documented `GET /repos/{owner}/{repo}/installation`
    /// route.
    ///
    /// Implementations must follow only bounded (at most three) same-origin
    /// `https://api.github.com/repos/...` rename redirects and must never
    /// scan all installations or call an undocumented numeric route
    /// directly. A 404 is `Absent`; every other failure is `Unknown`.
    fn repository_installation_lookup(
        &self,
        _app_id: u64,
        _repo: &Repo,
        _now_unix: u64,
    ) -> impl std::future::Future<Output = InstallationLookup> {
        async { InstallationLookup::Unknown }
    }
}

/// Why [`connect`] could not build a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectError {
    InvalidAppId,
    ApiUnavailable,
    InstallationTokenUnavailable,
    /// GitHub refused the installation token with 404: the installation or
    /// repository is definitely gone. Other statuses stay ordinary failures.
    NotInstalled,
    InvalidRepository,
    InvalidStoredConfig,
    BaseConfigurationUnavailable,
    /// A planned bootstrap outcome that cannot heal by retrying.
    TerminalBootstrap,
    SameRepoOnlyRequired,
}

impl ConnectError {
    /// A failure that cannot heal by retrying: bad App credentials/configuration,
    /// an invalid stored configuration or repository identity, or a repository
    /// shape the queue cannot serve. Token refusals stay transient unless the
    /// existing consecutive-not-installed threshold turns them dormant.
    pub fn is_terminal_configuration(self) -> bool {
        matches!(
            self,
            Self::InvalidAppId
                | Self::InvalidRepository
                | Self::InvalidStoredConfig
                | Self::TerminalBootstrap
                | Self::SameRepoOnlyRequired
        )
    }

    /// Classify a failed bootstrap. Planned terminal outcomes are invalid
    /// TOML, a base mismatch, a proven-absent file whose rules supply no usable
    /// check.
    /// Unproven reads, ambiguous 404s, and transport failures stay transient.
    fn from_bootstrap(error: crate::queue_api::QueueError) -> Self {
        use crate::queue_api::QueueError as Queue;
        match error {
            Queue::Config(_) | Queue::ConfigMismatch { .. } | Queue::ConfigInference(_) => {
                Self::TerminalBootstrap
            }
            _ => Self::BaseConfigurationUnavailable,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidAppId => "invalid App ID",
            Self::ApiUnavailable => "App signing unavailable",
            Self::InstallationTokenUnavailable => "installation token unavailable",
            Self::NotInstalled => "App not installed on the repository",
            Self::InvalidRepository => "invalid repository",
            Self::InvalidStoredConfig => "invalid stored configuration",
            Self::BaseConfigurationUnavailable => "base configuration unavailable",
            Self::TerminalBootstrap => "repository bootstrap is terminal",
            Self::SameRepoOnlyRequired => "same_repo_only must be true",
        }
    }
}

/// Build the guarded client and mint a repository-scoped token without loading queue configuration.
pub(crate) async fn authenticate<C: Connector, F: Fn() -> bool>(
    source: &C,
    identity: &Identity,
    time_ms: u64,
    current: F,
) -> Result<
    (
        GitHubApi<LifecycleTransport<C::Transport, F>, C::Signer>,
        Auth,
        u64,
    ),
    ConnectError,
> {
    let app_id = source.app_id().ok_or(ConnectError::InvalidAppId)?;
    let api = source
        .api()
        .await
        .map_err(|_| ConnectError::ApiUnavailable)?
        .map_transport(|transport| LifecycleTransport(transport, current));
    let token = api
        .create_installation_token(
            app_id,
            identity.installation,
            &CreateInstallationTokenRequest {
                repository_ids: Some(vec![identity.id]),
                ..Default::default()
            },
            time_ms / 1000,
        )
        .await
        .map_err(|error| match error {
            mergespan_github::Error::Api(error)
                if error.kind == mergespan_github::ApiErrorKind::NotFound =>
            {
                ConnectError::NotInstalled
            }
            _ => ConnectError::InstallationTokenUnavailable,
        })?;
    Ok((api, Auth::InstallationToken(token.token), app_id))
}

/// Whether a repository-scoped installation token proves access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Constructed by each runtime's `Connector` implementation.
pub enum TokenPresence {
    /// The installation minted a token scoped to the exact numeric repository.
    Present,
    /// The installation authenticated but definitively does not cover the
    /// repository: a 404, or a 422 confirmed against the same installation's
    /// complete documented repository listing.
    Absent,
    /// Anything else, including an unconfirmed 422, permission/auth failure,
    /// rate limit or transport error.
    Unknown,
}

/// The installation that currently covers a repository, resolved by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Constructed by each runtime's `Connector` implementation.
pub enum InstallationLookup {
    /// The name route resolved one installation for this repository.
    Found(u64),
    /// GitHub answered 404 for the current name; the repository is gone or
    /// the App is not installed on it.
    Absent,
    /// A redirect we could not follow safely, an incomplete response, or any
    /// transport/auth/rate-limit failure. Never deletion evidence.
    Unknown,
}

pub(crate) enum InstallationStatus {
    /// A repository-scoped token was minted under the stored or pending
    /// installation. This is positive evidence and cancels retention.
    Live(Identity),
    /// The scoped probe definitively proved absence for every candidate
    /// installation. Deletion still requires a current name lookup at or
    /// after the deadline.
    Absent,
    /// Inconclusive. Never deletion evidence.
    Unknown,
}

/// Retention evidence for one access check.
///
/// A successful repository-scoped token is positive proof and cancels the
/// marker. Only a definitive refusal for both the stored and pending
/// installation is `Absent`; an ambiguous answer for either candidate keeps
/// the whole check inconclusive.
pub(crate) async fn installation_status<C: Connector>(
    connector: &C,
    snapshot: &Snapshot,
    time_ms: u64,
) -> InstallationStatus {
    let Some(app_id) = connector.app_id() else {
        return InstallationStatus::Unknown;
    };
    let repo_id = snapshot.identity.id();
    let stored_id = snapshot.identity.installation();
    let now_unix = time_ms / 1000;
    let stored = match connector
        .repository_token_presence(app_id, stored_id, repo_id, now_unix)
        .await
    {
        TokenPresence::Present => return InstallationStatus::Live(snapshot.identity.clone()),
        TokenPresence::Absent => TokenPresence::Absent,
        TokenPresence::Unknown => TokenPresence::Unknown,
    };
    let Some(candidate) = snapshot.pending_installation.filter(|id| *id != stored_id) else {
        return if stored == TokenPresence::Absent {
            InstallationStatus::Absent
        } else {
            InstallationStatus::Unknown
        };
    };
    let pending = match connector
        .repository_token_presence(app_id, candidate, repo_id, now_unix)
        .await
    {
        TokenPresence::Present => {
            return InstallationStatus::Live(snapshot.identity.with_installation(candidate));
        }
        TokenPresence::Absent => TokenPresence::Absent,
        TokenPresence::Unknown => TokenPresence::Unknown,
    };
    if stored == TokenPresence::Absent && pending == TokenPresence::Absent {
        InstallationStatus::Absent
    } else {
        InstallationStatus::Unknown
    }
}

/// Ask the documented name route for the installation that currently covers
/// the repository. The runtime follows bounded same-origin rename redirects
/// before answering.
pub(crate) async fn installation_lookup<C: Connector>(
    connector: &C,
    snapshot: &Snapshot,
    time_ms: u64,
) -> InstallationLookup {
    let Some(app_id) = connector.app_id() else {
        return InstallationLookup::Unknown;
    };
    let Ok(repo) = Repo::from_full_name(snapshot.identity.repo()) else {
        return InstallationLookup::Unknown;
    };
    connector
        .repository_installation_lookup(app_id, &repo, time_ms / 1000)
        .await
}

/// At/after the retention deadline, only the stored installation may supply
/// the first answer, regardless of any pending replacement hint.
#[derive(Clone)]
pub(crate) enum DeadlineRetention {
    /// A repository-scoped token proved the original numeric repository is
    /// live under the stored or newly resolved installation.
    Live(Identity),
    /// Both independent stages proved the original numeric repository is
    /// absent. Safe to purge.
    Purge,
    /// Anything else. The caller keeps the deadline and retries tomorrow.
    Unknown,
}

/// Retention evidence gathered at/after the deadline.
///
/// The order is fixed and never starts from a pending installation hint:
/// probe the stored installation against the original numeric repository;
/// only a definite refusal authorizes the documented name lookup; every 200
/// from that lookup (including the same installation) gets an immediate
/// second scoped-token attempt for the same numeric repository. A second
/// success is live evidence, a second definite refusal is purge authority,
/// and any unknown result retains the deadline.
pub(crate) async fn retention_deadline_evidence<C: Connector>(
    connector: &C,
    snapshot: &Snapshot,
    time_ms: u64,
) -> DeadlineRetention {
    let Some(app_id) = connector.app_id() else {
        return DeadlineRetention::Unknown;
    };
    let repo_id = snapshot.identity.id();
    let stored = snapshot.identity.installation();
    let now_unix = time_ms / 1000;
    match connector
        .repository_token_presence(app_id, stored, repo_id, now_unix)
        .await
    {
        TokenPresence::Present => {
            return DeadlineRetention::Live(snapshot.identity.clone());
        }
        TokenPresence::Unknown => return DeadlineRetention::Unknown,
        TokenPresence::Absent => {}
    }

    match installation_lookup(connector, snapshot, time_ms).await {
        InstallationLookup::Absent => DeadlineRetention::Purge,
        InstallationLookup::Unknown => DeadlineRetention::Unknown,
        InstallationLookup::Found(installation) => {
            // The repository may have been renamed or moved to a different
            // installation. Every resolved installation, including the
            // stored one, must prove the original numeric repository with a
            // fresh scoped token before it can cancel or authorize deletion.
            match connector
                .repository_token_presence(app_id, installation, repo_id, now_unix)
                .await
            {
                TokenPresence::Present => {
                    DeadlineRetention::Live(snapshot.identity.with_installation(installation))
                }
                TokenPresence::Absent => DeadlineRetention::Purge,
                TokenPresence::Unknown => DeadlineRetention::Unknown,
            }
        }
    }
}

/// Probe the repository-scoped token through the GitHub helper and map its
/// answer to retention evidence.
///
/// Only an authenticated 404 is [`TokenPresence::Absent`]. A 422 is
/// corroborated solely by the same installation's complete, unscoped
/// documented repository listing: absence there is definitive, presence (or
/// any listing failure) stays ambiguous. A validation/spam 422 can therefore
/// never become absence on its own. Nothing here scans all installations.
pub async fn probe_repository_token<T: Transport, S: Signer>(
    api: &GitHubApi<T, S>,
    app_id: u64,
    installation_id: u64,
    repository_id: u64,
    now_unix: u64,
) -> TokenPresence {
    use mergespan_github::model::{CreateInstallationTokenRequest, InstallationTokenPresence};
    match api
        .repository_token_presence(app_id, installation_id, repository_id, now_unix)
        .await
    {
        Ok(InstallationTokenPresence::Present(_)) => TokenPresence::Present,
        Ok(InstallationTokenPresence::Unavailable) => TokenPresence::Absent,
        Err(mergespan_github::Error::Api(error)) if error.status == 422 => {
            // GitHub also uses 422 for validation/spam. Only the same
            // installation's complete documented listing can corroborate
            // that this numeric repository is really outside its scope.
            let Ok(token) = api
                .create_installation_token(
                    app_id,
                    installation_id,
                    &CreateInstallationTokenRequest::default(),
                    now_unix,
                )
                .await
            else {
                return TokenPresence::Unknown;
            };
            let Ok(repositories) = api
                .list_installation_repositories(&Auth::InstallationToken(token.token))
                .await
            else {
                return TokenPresence::Unknown;
            };
            if repositories
                .iter()
                .all(|repository| repository.id != repository_id)
            {
                TokenPresence::Absent
            } else {
                TokenPresence::Unknown
            }
        }
        Err(_) => TokenPresence::Unknown,
    }
}

/// Resolve the installation through the documented, bounded-redirect name
/// route and map the helper result to retention evidence.
pub async fn route_repository_installation<T: Transport, S: Signer>(
    api: &GitHubApi<T, S>,
    app_id: u64,
    repo: &Repo,
    now_unix: u64,
) -> InstallationLookup {
    use mergespan_github::model::RepositoryInstallationLookup;
    match api
        .repository_installation_lookup(app_id, repo, now_unix)
        .await
    {
        Ok(RepositoryInstallationLookup::Installed {
            installation,
            route,
        }) if installation.id != 0
            && route.final_path.starts_with("/repos/")
            && route.final_path.ends_with("/installation") =>
        {
            InstallationLookup::Found(installation.id)
        }
        Ok(RepositoryInstallationLookup::Installed { .. }) => InstallationLookup::Unknown,
        Ok(RepositoryInstallationLookup::NotInstalled { .. }) => InstallationLookup::Absent,
        Err(_) => InstallationLookup::Unknown,
    }
}

/// Build an active session, bootstrapping the coordinator if necessary.
pub(crate) async fn connect<T: Transport, S: Signer>(
    api: GitHubApi<T, S>,
    auth: &Auth,
    app_id: u64,
    snapshot: &Snapshot,
    bot_identity_cache: Option<Rc<crate::queue_api::BotIdentityCache>>,
) -> Result<(QueueSession<T, S>, Option<Coordinator>), ConnectError> {
    let (mut session, coordinator) = if let Some(state) = &snapshot.coordinator {
        let repo = Repo::from_full_name(&snapshot.identity.repo)
            .map_err(|_| ConnectError::InvalidRepository)?;
        let session = QueueSession::new_with_source(
            api,
            repo,
            app_id,
            state.config.clone(),
            state.config_source,
        )
        .map_err(|_| ConnectError::InvalidStoredConfig)?;
        (session, None)
    } else {
        let (session, base) = QueueSession::load(api, &snapshot.identity.repo, app_id, auth)
            .await
            .map_err(ConnectError::from_bootstrap)?;
        let coordinator = Coordinator::new_with_source(
            &snapshot.identity.repo,
            base.config,
            Some(base.base_sha),
            base.config_source,
        );
        (session, Some(coordinator))
    };
    session.set_bot_identity_cache(bot_identity_cache);
    if !session.config().same_repo_only {
        return Err(ConnectError::SameRepoOnlyRequired);
    }
    Ok((session, coordinator))
}

/// Executes exactly one coordinator [`Work`] and maps it to a [`WorkResult`].
///
/// `intent_error` reports that the command's intent could not be persisted;
/// the command is then failed closed rather than sent. `checkpoint` is the
/// platform's durable squash checkpoint callback.
pub async fn execute<T: Transport, S: Signer>(
    session: &QueueSession<T, S>,
    auth: &Auth,
    coordinator: &mut Coordinator,
    work: &Work,
    intent_error: bool,
    checkpoint: impl AsyncFnMut(SquashCheckpoint, &SessionContext) -> bool,
    claim_status_create: impl AsyncFnOnce(&StatusCommentIntent) -> bool,
) -> WorkResult {
    match &work.op {
        WorkOp::Command(command) => WorkResult::Command(
            session
                .log_command(auth, command, work.seq, async |session| {
                    if intent_error {
                        return Err("could not persist a valid command intent".into());
                    }
                    if let Action::CreateCandidate {
                        base_sha,
                        head_sha,
                        base_ref,
                        ..
                    } = &command.action
                    {
                        let read = session
                            .observe_pull_request_detailed(
                                auth,
                                command.pr,
                                work.seq,
                                HeadActor::Unknown,
                            )
                            .await;
                        match read {
                            Ok(read) if read.observation.number == command.pr => {
                                let pr = read.observation;
                                if let Some(time) = platform::now_ms() {
                                    coordinator.note_pull_request_info(
                                        time,
                                        pr.number,
                                        read.title,
                                        read.author,
                                    );
                                }
                                let config = session.config();
                                if pr.base_sha != *base_sha
                                    || pr.head_sha != *head_sha
                                    || pr.state != PrState::Open
                                    || pr.draft
                                    || pr.base_ref != *base_ref
                                    || !pr.has_label(&config.queue_label)
                                    || !pr
                                        .head_repo_full_name
                                        .eq_ignore_ascii_case(&session.repo().full_name())
                                    || !pr
                                        .base_repo_full_name
                                        .eq_ignore_ascii_case(&session.repo().full_name())
                                {
                                    return Ok(CommandExecution::Event(
                                        Event::PullRequestObserved(pr),
                                    ));
                                }
                                let (new_config, new_source) = match session
                                    .load_effective_config(auth, base_ref, base_sha)
                                    .await
                                {
                                    Ok(pair) => pair,
                                    Err(error) if is_transient_queue(&error) => {
                                        return Ok(CommandExecution::Retry(error.to_string()));
                                    }
                                    Err(error) => {
                                        return Ok(CommandExecution::Blocked(format!(
                                            "the effective configuration could not be read before \
                                             starting a candidate: {error}"
                                        )));
                                    }
                                };
                                let values_changed = new_config != *config;
                                let source_changed = new_source != session.config_source();
                                if (values_changed || source_changed)
                                    && new_config.same_repo_only
                                    && new_config.base == *base_ref
                                {
                                    let Some(time) = platform::now_ms() else {
                                        return Ok(CommandExecution::Retry(
                                            "Clock unavailable".into(),
                                        ));
                                    };
                                    coordinator
                                        .on_config_with_source(
                                            time,
                                            new_config,
                                            Some(base_sha.clone()),
                                            new_source,
                                        )
                                        .map_err(|error| error.to_string())?;
                                    // A Creating candidate defers the update until
                                    // this stale settlement retires its generation.
                                    if values_changed {
                                        return Ok(CommandExecution::Settle(
                                            CommandOutcome::Failed {
                                                kind: FailureKind::Stale,
                                                message: "Baseline configuration changed".into(),
                                            },
                                        ));
                                    }
                                } else if values_changed || source_changed {
                                    return Ok(CommandExecution::Blocked(
                                        "the effective configuration changed incompatibly before \
                                         starting a candidate"
                                            .into(),
                                    ));
                                }
                            }
                            Err(QueueError::GitHub(error)) if error.is_not_found() => {
                                if let Some(pr) =
                                    coordinator.state().core.pull_requests.get(&command.pr)
                                {
                                    return Ok(CommandExecution::Event(
                                        Event::PullRequestObserved(
                                            mergespan_core::PullRequestObservation {
                                                number: command.pr,
                                                state: PrState::Closed,
                                                draft: pr.draft,
                                                base_ref: pr.base_ref.clone(),
                                                base_repo_full_name: pr.base_repo_full_name.clone(),
                                                head_repo_full_name: pr.head_repo_full_name.clone(),
                                                head_sha: pr.head_sha.clone(),
                                                base_sha: pr.base_sha.clone(),
                                                labels: BTreeSet::new(),
                                                head_actor: HeadActor::Unknown,
                                                seq: work.seq,
                                            },
                                        ),
                                    ));
                                }
                            }
                            _ => {
                                return Ok(CommandExecution::Retry(
                                    "Pre-build PR observation unavailable".into(),
                                ));
                            }
                        }
                    }
                    let outcome = session
                        .execute_dispatch(
                            auth,
                            command,
                            work.seq,
                            coordinator.session_mut(),
                            work.recovery,
                            checkpoint,
                            claim_status_create,
                        )
                        .await;
                    match outcome {
                        Ok(outcome) => Ok(outcome),
                        Err(QueueError::GitHub(_)) => Ok(CommandExecution::Retry(
                            "GitHub command could not be verified".into(),
                        )),
                        Err(_) if matches!(command.action, Action::MergePullRequest { .. }) => Ok(
                            CommandExecution::Retry("merge could not be verified".into()),
                        ),
                        Err(_) => Err("invalid command state".into()),
                    }
                })
                .await,
        ),
        WorkOp::Comment { comment_id } => WorkResult::Comment({
            match coordinator
                .state()
                .pending_comments
                .get(comment_id)
                .cloned()
            {
                None => Err("comment command is missing".to_string()),
                Some(pending) => {
                    let now = match platform::now_ms() {
                        Some(now) => now,
                        None => return WorkResult::Comment(Err("clock unavailable".into())),
                    };
                    let app = match coordinator.cached_app_identity(now) {
                        Some(app) => Some(app),
                        None => match session.app_identity().await {
                            Ok(app) => {
                                coordinator.remember_app_identity(now, app.clone());
                                Some(app)
                            }
                            Err(_) => None,
                        },
                    };
                    let Some(app) = app else {
                        return WorkResult::Comment(Err("GitHub App identity unavailable".into()));
                    };
                    if pending.command.login.eq_ignore_ascii_case(&app.login)
                        || !pending.command.mention.eq_ignore_ascii_case(&app.slug)
                    {
                        return WorkResult::Comment(Ok(crate::coordinator::CommentWork::Ignored));
                    }
                    // A confirmed denial is repository-scoped and never reaches
                    // the pull request. Repeats inside the ten-minute window
                    // skip the collaborator lookup entirely.
                    if coordinator.comment_denial_cached(pending.command.user_id, now) {
                        return WorkResult::Comment(Ok(crate::coordinator::CommentWork::Denied {
                            app,
                            fresh: false,
                        }));
                    }
                    match session
                        .comment_permission(auth, &pending.command.login, pending.command.user_id)
                        .await
                    {
                        Ok(CommentPermission::Allowed) => {}
                        Ok(CommentPermission::Denied) => {
                            return WorkResult::Comment(Ok(
                                crate::coordinator::CommentWork::Denied { app, fresh: true },
                            ));
                        }
                        Ok(CommentPermission::Invalid) => {
                            return WorkResult::Comment(Ok(
                                crate::coordinator::CommentWork::Ignored,
                            ));
                        }
                        Ok(CommentPermission::Unknown) | Err(_) => {
                            return WorkResult::Comment(Ok(
                                crate::coordinator::CommentWork::PermissionUnavailable,
                            ));
                        }
                    }
                    let pull = match session
                        .observe_pull_request_detailed(
                            auth,
                            pending.command.number,
                            work.seq,
                            HeadActor::Unknown,
                        )
                        .await
                    {
                        Ok(read) => {
                            coordinator.note_pull_request_info(
                                now,
                                pending.command.number,
                                read.title,
                                read.author,
                            );
                            PullRequestFetch::Found(read.observation)
                        }
                        Err(QueueError::GitHub(error)) if error.is_not_found() => {
                            PullRequestFetch::Gone
                        }
                        Err(_) => {
                            PullRequestFetch::Failed("comment pull request read failed".into())
                        }
                    };
                    Ok(crate::coordinator::CommentWork::Read {
                        app,
                        pull: Box::new(pull),
                    })
                }
            }
        }),
        WorkOp::ObservePullRequest { number } => WorkResult::PullRequest(
            match session
                .observe_pull_request_detailed(auth, *number, work.seq, HeadActor::Unknown)
                .await
            {
                Ok(read) if read.observation.number == *number => {
                    if let Some(time) = platform::now_ms() {
                        coordinator.note_pull_request_info(time, *number, read.title, read.author);
                    }
                    let observation = read.observation;
                    if matches!(work.key, crate::coordinator::WorkKey::Hint(_))
                        && coordinator.app_echo_candidate(&observation).is_some()
                    {
                        let now = platform::now_ms().unwrap_or(0);
                        let cached = coordinator.cached_app_identity(now);
                        let login = match cached {
                            Some(app) => Some(app.login),
                            None => match session.app_identity().await {
                                Ok(app) => {
                                    coordinator.remember_app_identity(now, app.clone());
                                    Some(app.login)
                                }
                                Err(_) => session.app_sender_login().await,
                            },
                        };
                        if let Some(sender) = login {
                            return WorkResult::PullRequest(PullRequestFetch::FoundFromApp(
                                observation,
                                sender,
                            ));
                        }
                    }
                    PullRequestFetch::Found(observation)
                }
                Err(QueueError::GitHub(error)) if error.is_not_found() => PullRequestFetch::Gone,
                _ => PullRequestFetch::Failed("PR observation unavailable".into()),
            },
        ),
        WorkOp::VerifyDefaultBranch => {
            WorkResult::DefaultBranch(match session.current_default_branch(auth).await {
                Ok(branch) => Ok(branch),
                Err(_) => Err("repository default branch could not be read".into()),
            })
        }
        WorkOp::ObserveQueue => {
            // Prove the actual default branch before this listing advances.
            // A mismatch holds the queue; a read failure retries this pass.
            // The proof never rebinds.
            match session.current_default_branch(auth).await {
                Ok(current) if current == session.config().base => {}
                Ok(current) => return WorkResult::DefaultBranch(Ok(current)),
                Err(_) => {
                    return WorkResult::Queue(Err(
                        "the repository default branch could not be verified".into(),
                    ))
                }
            }
            // Refresh an inferred configuration before the idle label scan so
            // an explicit file appearing at `main` can switch the queue label
            // and adopt labels that an older inferred label would have missed.
            if session.config_source() == ConfigSource::Inferred
                && coordinator.state().core.active.is_none()
            {
                let base_ref = session.config().base.clone();
                let base_sha = match session.load_main(auth).await {
                    Ok(sha) => sha,
                    Err(_) => {
                        return WorkResult::Queue(Err(
                            "inferred base branch could not be read".into()
                        ));
                    }
                };
                let (new_config, new_source) = match session
                    .load_effective_config(auth, &base_ref, &base_sha)
                    .await
                {
                    Ok(pair) => pair,
                    Err(_) => {
                        return WorkResult::Queue(Err(
                            "inferred configuration could not be refreshed".into(),
                        ));
                    }
                };
                if !new_config.same_repo_only || new_config.base != base_ref {
                    return WorkResult::Queue(Err(
                        "inferred configuration changed incompatibly".into()
                    ));
                }
                if new_config != *session.config() || new_source != session.config_source() {
                    return WorkResult::QueueConfig {
                        config: new_config,
                        base_sha,
                        source: new_source,
                    };
                }
            }
            WorkResult::Queue(
                match session
                    .observe_pull_requests_detailed(
                        auth,
                        Some(&session.config().queue_label),
                        work.seq,
                        HeadActor::Unknown,
                    )
                    .await
                {
                    Ok(reads) => {
                        if let Some(time) = platform::now_ms() {
                            for read in &reads {
                                coordinator.note_pull_request_info(
                                    time,
                                    read.observation.number,
                                    read.title.clone(),
                                    read.author.clone(),
                                );
                            }
                        }
                        Ok(reads.into_iter().map(|read| read.observation).collect())
                    }
                    Err(_) => Err("queue observation unavailable".into()),
                },
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::{
        AppIdentity, CommentCommand, CommentWork, Coordinator, WebhookHint, Work, WorkKey, WorkOp,
        COMMENT_DENIAL_CACHE_MS, MAX_ATTEMPTS,
    };
    use crate::platform::set_test_now;
    use mergespan_core::{
        candidate_branch, Action, Command, Config, EventDetail, EventKind, EventSource,
    };
    use mergespan_github::api::{GitHubApi, TransportRequest, TransportResponse};
    use mergespan_github::auth::{Auth, Signer};
    use mergespan_github::error::{SignerError, TransportError};
    use mergespan_github::model::Repo;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Deny,
        Allow,
        Error,
        NotFound,
    }

    #[derive(Clone, Default)]
    struct RequestLog(Rc<RefCell<Vec<String>>>);

    impl RequestLog {
        fn push(&self, request: &TransportRequest) {
            self.0.borrow_mut().push(request.url.clone());
        }

        fn len(&self) -> usize {
            self.0.borrow().len()
        }

        fn urls(&self) -> Vec<String> {
            self.0.borrow().clone()
        }
    }

    struct CommentTransport {
        mode: Mode,
        log: RequestLog,
    }

    impl Transport for CommentTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.log.push(&request);
            if request.url.ends_with("/app") {
                return Ok(json(
                    200,
                    serde_json::json!({"id": 12345, "slug": "mergespan"}),
                ));
            }
            if request.url.contains("/collaborators/") {
                if matches!(self.mode, Mode::Error) {
                    return Ok(json(
                        500,
                        serde_json::json!({"message": "permission lookup failed"}),
                    ));
                }
                if matches!(self.mode, Mode::NotFound) {
                    return Ok(json(404, serde_json::json!({"message": "Not Found"})));
                }
                let permission = match self.mode {
                    Mode::Allow => "write",
                    _ => "read",
                };
                return Ok(json(
                    200,
                    serde_json::json!({
                        "permission": permission,
                        "user": {"id": 9002}
                    }),
                ));
            }
            assert!(self.mode == Mode::Allow, "unexpected request");
            if request.url.ends_with("/pulls/5") {
                return Ok(json(
                    200,
                    serde_json::json!({
                        "number": 5,
                        "state": "open",
                        "draft": false,
                        "merged": false,
                        "labels": [],
                        "head": {
                            "sha": "b".repeat(40),
                            "ref": "topic",
                            "repo": {"id": 1, "full_name": "acme/demo"}
                        },
                        "base": {
                            "sha": "a".repeat(40),
                            "ref": "main",
                            "repo": {"id": 1, "full_name": "acme/demo"}
                        }
                    }),
                ));
            }
            if request.url.ends_with("/branches/main") {
                return Ok(json(
                    200,
                    serde_json::json!({
                        "name": "main",
                        "commit": {"sha": "a".repeat(40)}
                    }),
                ));
            }
            panic!("unexpected URL: {}", request.url);
        }
    }

    fn json(status: u16, body: serde_json::Value) -> TransportResponse {
        TransportResponse {
            status,
            body: serde_json::to_vec(&body).unwrap(),
            headers: vec![],
        }
    }

    struct TestSign;

    impl Signer for TestSign {
        async fn sign_rs256(&self, _: &[u8]) -> Result<Vec<u8>, SignerError> {
            Ok(vec![0; 32])
        }
    }

    fn run_ready<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("test transport yielded"),
        }
    }

    #[test]
    fn bootstrap_failures_are_classified_as_terminal_or_transient() {
        use crate::queue_api::QueueError;
        use mergespan_github::error::ApiError;

        let api = |status, kind| {
            QueueError::GitHub(mergespan_github::Error::Api(ApiError {
                status,
                kind,
                message: "synthetic".into(),
                documentation_url: None,
                retry_after_seconds: None,
                rate_limit_reset: None,
            }))
        };
        for terminal in [
            QueueError::Config(mergespan_core::config::ConfigError::Invalid(
                "bad toml".into(),
            )),
            QueueError::ConfigInference("no usable check".into()),
            QueueError::ConfigMismatch {
                declared: "main".into(),
                expected: "trunk".into(),
            },
        ] {
            assert_eq!(
                ConnectError::from_bootstrap(terminal),
                ConnectError::TerminalBootstrap
            );
        }
        for transient in [
            QueueError::ConfigMissing,
            api(404, mergespan_github::ApiErrorKind::NotFound),
            QueueError::ConfigInferenceAmbiguous("tree read failed".into()),
            QueueError::Invalid("base branch does not exist".into()),
            api(422, mergespan_github::ApiErrorKind::Unprocessable),
            api(500, mergespan_github::ApiErrorKind::Server),
            QueueError::GitHub(mergespan_github::Error::Transport(
                mergespan_github::error::TransportError::new("offline"),
            )),
        ] {
            assert_eq!(
                ConnectError::from_bootstrap(transient),
                ConnectError::BaseConfigurationUnavailable
            );
        }
    }

    fn config() -> Config {
        Config::from_toml("required_checks=['ci']\nsame_repo_only=true").unwrap()
    }

    fn app() -> AppIdentity {
        AppIdentity {
            id: 12345,
            slug: "mergespan".into(),
            login: "mergespan[bot]".into(),
        }
    }

    fn harness(
        mode: Mode,
        now: u64,
    ) -> (
        Coordinator,
        RequestLog,
        crate::queue_api::QueueSession<CommentTransport, TestSign>,
    ) {
        set_test_now(Some(now));
        let log = RequestLog::default();
        let session = crate::queue_api::QueueSession::new(
            GitHubApi::new(
                CommentTransport {
                    mode,
                    log: log.clone(),
                },
                TestSign,
            ),
            Repo::new("acme", "demo").unwrap(),
            12345,
            config(),
        )
        .unwrap();
        let mut coordinator = Coordinator::new("acme/demo", config(), None);
        coordinator.remember_app_identity(now, app());
        (coordinator, log, session)
    }

    fn add_comment(coordinator: &mut Coordinator, comment_id: u64, now: u64) {
        coordinator.on_webhook_hint(
            now,
            WebhookHint::Comment(CommentCommand {
                comment_id,
                number: 5,
                login: "mallory".into(),
                user_id: 9002,
                mention: "mergespan".into(),
                command: "help".into(),
            }),
        );
    }

    fn run_comment<T: Transport, S: Signer>(
        session: &crate::queue_api::QueueSession<T, S>,
        auth: &Auth,
        coordinator: &mut Coordinator,
        comment_id: u64,
        now: u64,
    ) -> (Work, WorkResult) {
        let work = Work {
            key: WorkKey::Comment(comment_id),
            seq: comment_id,
            op: WorkOp::Comment { comment_id },
            recovery: false,
            backstop_at_ms: now,
        };
        let result = run_ready(execute(
            session,
            auth,
            coordinator,
            &work,
            false,
            async |_, _| true,
            async |_| false,
        ));
        (work, result)
    }

    fn confused_reactions(coordinator: &Coordinator) -> Vec<u64> {
        coordinator
            .state()
            .outbox
            .values()
            .filter_map(|entry| match &entry.command.action {
                Action::React {
                    comment_id,
                    content,
                } if content == "confused" => Some(*comment_id),
                _ => None,
            })
            .collect()
    }

    fn reply_comments(coordinator: &Coordinator) -> Vec<(u64, String)> {
        coordinator
            .state()
            .outbox
            .values()
            .filter_map(|entry| match &entry.command.action {
                Action::Comment {
                    reply_to: Some(comment_id),
                    body,
                    ..
                } => Some((*comment_id, body.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn denied_comment_is_cached_and_repeats_skip_permission_and_pr_reads() {
        let now = 1_000;
        let (mut coordinator, log, session) = harness(Mode::Deny, now);
        let auth = Auth::installation_token("test-only");

        add_comment(&mut coordinator, 41, now);
        let (work, result) = run_comment(&session, &auth, &mut coordinator, 41, now);
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::Denied { .. }))
        ));
        assert_eq!(log.len(), 1, "only the permission lookup is allowed");
        assert!(log.urls()[0].contains("/collaborators/mallory/permission"));
        coordinator.apply_work(now, work.key, result).unwrap();
        assert!(coordinator.comment_denial_cached(9002, now));
        assert!(reply_comments(&coordinator).is_empty());
        assert_eq!(confused_reactions(&coordinator), vec![41]);

        add_comment(&mut coordinator, 42, now + 1);
        let (work, result) = run_comment(&session, &auth, &mut coordinator, 42, now + 1);
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::Denied { .. }))
        ));
        assert_eq!(
            log.len(),
            1,
            "a cached denial must not call GitHub again: {:?}",
            log.urls()
        );
        coordinator.apply_work(now + 1, work.key, result).unwrap();
        let mut reactions = confused_reactions(&coordinator);
        reactions.sort_unstable();
        assert_eq!(reactions, vec![41, 42]);
        assert!(reply_comments(&coordinator).is_empty());
        assert!(coordinator.state().outbox.values().all(|entry| !matches!(
            entry.command.action,
            Action::AddLabel { .. } | Action::AddLabels { .. } | Action::RemoveLabel { .. }
        )));
        let events = coordinator.take_events();
        let rejected: Vec<_> = events
            .iter()
            .filter(|event| event.kind == EventKind::CommandRequested)
            .collect();
        assert_eq!(rejected.len(), 2, "{events:?}");
        for event in rejected {
            assert_eq!(event.source, EventSource::Comment);
            assert_eq!(event.actor.as_deref(), Some("mallory"));
            assert!(matches!(
                event.detail,
                EventDetail::CommandRequested { ref result, ref reason, .. }
                    if result == "rejected"
                        && reason.as_deref().is_some_and(|reason| reason.contains("write permission"))
            ));
        }
    }

    #[test]
    fn denied_comment_cache_expires_and_a_new_command_is_checked_again() {
        let now = 4_000;
        let (mut coordinator, log, session) = harness(Mode::Deny, now);
        let auth = Auth::installation_token("test-only");
        let permission_lookups = || {
            log.urls()
                .iter()
                .filter(|url| url.contains("/collaborators/"))
                .count()
        };

        add_comment(&mut coordinator, 45, now);
        let (work, result) = run_comment(&session, &auth, &mut coordinator, 45, now);
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::Denied { fresh: true, .. }))
        ));
        assert_eq!(permission_lookups(), 1);
        coordinator.apply_work(now, work.key, result).unwrap();
        assert_eq!(
            coordinator.state().comment_denials[0].expires_at_ms,
            now + COMMENT_DENIAL_CACHE_MS
        );

        // Inside both the denial and App-identity windows, nothing is asked of
        // GitHub and the hit does not extend the deadline.
        let hit = now + 60_000;
        set_test_now(Some(hit));
        add_comment(&mut coordinator, 46, hit);
        let (work, result) = run_comment(&session, &auth, &mut coordinator, 46, hit);
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::Denied { fresh: false, .. }))
        ));
        assert_eq!(log.urls().len(), 1, "{:?}", log.urls());
        coordinator.apply_work(hit, work.key, result).unwrap();
        assert_eq!(
            coordinator.state().comment_denials[0].expires_at_ms,
            now + COMMENT_DENIAL_CACHE_MS
        );

        // At the deadline the cached denial is gone: the command reaches the
        // collaborator endpoint again and a new ten-minute window starts.
        let expired = now + COMMENT_DENIAL_CACHE_MS;
        set_test_now(Some(expired));
        // The five-minute App-identity cache has also expired; refresh it so
        // this test still observes only the collaborator lookup.
        coordinator.remember_app_identity(expired, app());
        add_comment(&mut coordinator, 47, expired);
        let (work, result) = run_comment(&session, &auth, &mut coordinator, 47, expired);
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::Denied { fresh: true, .. }))
        ));
        assert_eq!(permission_lookups(), 2);
        coordinator.apply_work(expired, work.key, result).unwrap();
        assert_eq!(
            coordinator.state().comment_denials[0].expires_at_ms,
            expired + COMMENT_DENIAL_CACHE_MS
        );

        // The renewed window is a hit again.
        set_test_now(Some(expired + 1));
        add_comment(&mut coordinator, 48, expired + 1);
        let (work, result) = run_comment(&session, &auth, &mut coordinator, 48, expired + 1);
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::Denied { fresh: false, .. }))
        ));
        assert_eq!(permission_lookups(), 2);
        coordinator
            .apply_work(expired + 1, work.key, result)
            .unwrap();
        assert_eq!(
            coordinator.state().comment_denials[0].expires_at_ms,
            expired + COMMENT_DENIAL_CACHE_MS
        );

        assert!(reply_comments(&coordinator).is_empty());
        let mut reactions = confused_reactions(&coordinator);
        reactions.sort_unstable();
        assert_eq!(reactions, vec![45, 46, 47, 48]);
        assert!(coordinator.state().outbox.values().all(|entry| !matches!(
            entry.command.action,
            Action::AddLabel { .. } | Action::AddLabels { .. } | Action::RemoveLabel { .. }
        )));
        assert!(!log.urls().iter().any(|url| url.contains("/pulls/")));
        assert!(!log.urls().iter().any(|url| url.contains("/branches/")));
    }

    #[test]
    fn authorized_writer_is_checked_again_and_has_no_positive_cache() {
        let now = 5_000;
        let (mut coordinator, log, session) = harness(Mode::Allow, now);
        let auth = Auth::installation_token("test-only");

        add_comment(&mut coordinator, 49, now);
        let (work, result) = run_comment(&session, &auth, &mut coordinator, 49, now);
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::Read { .. }))
        ));
        coordinator.apply_work(now, work.key, result).unwrap();

        set_test_now(Some(now + 1));
        add_comment(&mut coordinator, 50, now + 1);
        let (work, result) = run_comment(&session, &auth, &mut coordinator, 50, now + 1);
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::Read { .. }))
        ));
        let permission_lookups = log
            .urls()
            .iter()
            .filter(|url| url.contains("/collaborators/"))
            .count();
        assert_eq!(
            permission_lookups, 2,
            "authorized results must not become a positive cache"
        );
        coordinator.apply_work(now + 1, work.key, result).unwrap();
        assert!(coordinator.state().comment_denials.is_empty());
        assert!(confused_reactions(&coordinator).is_empty());
        assert_eq!(reply_comments(&coordinator).len(), 2);
    }

    #[test]
    fn authorized_comment_reads_the_pr_and_is_never_cached_as_denied() {
        let now = 2_000;
        let (mut coordinator, log, session) = harness(Mode::Allow, now);
        let auth = Auth::installation_token("test-only");

        add_comment(&mut coordinator, 43, now);
        let (work, result) = run_comment(&session, &auth, &mut coordinator, 43, now);
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::Read { .. }))
        ));
        let urls = log.urls();
        assert_eq!(urls.len(), 3, "{urls:?}");
        assert!(urls[0].contains("/collaborators/mallory/permission"));
        assert!(urls[1].ends_with("/pulls/5"));
        assert!(urls[2].ends_with("/branches/main"));
        assert!(!coordinator.comment_denial_cached(9002, now));
        coordinator.apply_work(now, work.key, result).unwrap();
        assert!(!coordinator.comment_denial_cached(9002, now));
        assert!(confused_reactions(&coordinator).is_empty());
        assert_eq!(reply_comments(&coordinator).len(), 1);
    }

    #[test]
    fn unknown_permission_response_does_not_become_a_denial_or_reaction() {
        let now = 6_000;
        let (mut coordinator, log, session) = harness(Mode::NotFound, now);
        let auth = Auth::installation_token("test-only");
        add_comment(&mut coordinator, 51, now);

        let work = coordinator
            .on_alarm(now)
            .expect("the permission check must be issued");
        assert!(matches!(work.op, WorkOp::Comment { comment_id: 51 }));
        let result = run_ready(execute(
            &session,
            &auth,
            &mut coordinator,
            &work,
            false,
            async |_, _| true,
            async |_| false,
        ));
        assert!(matches!(
            result,
            WorkResult::Comment(Ok(CommentWork::PermissionUnavailable))
        ));
        assert_eq!(log.len(), 1, "only the permission lookup is attempted");
        assert!(log.urls()[0].contains("/collaborators/mallory/permission"));
        coordinator.apply_work(now, work.key, result).unwrap();

        assert!(coordinator.state().comment_denials.is_empty());
        assert!(!coordinator.comment_denial_cached(9002, now));
        assert!(confused_reactions(&coordinator).is_empty());
        assert!(reply_comments(&coordinator).is_empty());
        assert_eq!(coordinator.state().pending_comments[&51].attempts, 1);
        assert!(!log.urls().iter().any(|url| url.contains("/pulls/")));
    }

    #[test]
    fn permission_error_retries_and_is_never_cached() {
        let now = 3_000;
        let (mut coordinator, log, session) = harness(Mode::Error, now);
        let auth = Auth::installation_token("test-only");
        add_comment(&mut coordinator, 44, now);

        let mut at = now;
        for attempt in 0..MAX_ATTEMPTS {
            let work = coordinator
                .on_alarm(at)
                .expect("the permission retry must stay wakeable");
            assert!(matches!(work.op, WorkOp::Comment { comment_id: 44 }));
            let result = run_ready(execute(
                &session,
                &auth,
                &mut coordinator,
                &work,
                false,
                async |_, _| true,
                async |_| false,
            ));
            assert!(matches!(
                result,
                WorkResult::Comment(Ok(CommentWork::PermissionUnavailable))
            ));
            coordinator.apply_work(at, work.key, result).unwrap();
            assert!(!coordinator.comment_denial_cached(9002, at));
            assert!(coordinator.state().comment_denials.is_empty());
            if attempt + 1 < MAX_ATTEMPTS {
                at = coordinator.state().pending_comments[&44].next_attempt_at_ms;
            }
        }
        assert!(coordinator.state().pending_comments.is_empty());
        assert!(confused_reactions(&coordinator).is_empty());
        let replies = reply_comments(&coordinator);
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(replies[0].0, 44);
        assert!(replies[0].1.contains("could not verify"), "{replies:?}");
        assert!(!log.urls().iter().any(|url| url.contains("/pulls/")));
        assert!(!log.urls().iter().any(|url| url.contains("/branches/")));
    }

    struct ConfigStartTransport {
        calls: std::rc::Rc<RefCell<Vec<String>>>,
        rules_calls: std::rc::Rc<Cell<u32>>,
        rules_fail_first: bool,
    }

    impl Transport for ConfigStartTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            let url = request.url.clone();
            self.calls.borrow_mut().push(url.clone());
            let a = "a".repeat(40);
            let b = "b".repeat(40);
            let github_tree = "1".repeat(40);
            let body = if url.ends_with("/pulls/7") {
                json(
                    200,
                    serde_json::json!({
                        "number": 7, "state": "open", "draft": false, "merged": false,
                        "labels": [{"name": "queue"}],
                        "head": {"sha": b, "ref": "topic", "repo": {"id": 1, "full_name": "acme/demo"}},
                        "base": {"sha": a, "ref": "main", "repo": {"id": 1, "full_name": "acme/demo"}}
                    }),
                )
            } else if url.ends_with("/branches/main") {
                json(
                    200,
                    serde_json::json!({"name": "main", "commit": {"sha": a}}),
                )
            } else if url.contains("/contents/.github/mergespan.toml") {
                json(404, serde_json::json!({"message": "Not Found"}))
            } else if url.ends_with(&format!("/git/trees/{a}")) {
                json(
                    200,
                    serde_json::json!({
                        "sha": a, "truncated": false,
                        "tree": [{"path": ".github", "mode": "040000", "type": "tree", "sha": github_tree}]
                    }),
                )
            } else if url.ends_with(&format!("/git/trees/{github_tree}")) {
                json(
                    200,
                    serde_json::json!({"sha": github_tree, "truncated": false, "tree": []}),
                )
            } else if url.contains("/rules/branches/main") {
                let call = self.rules_calls.get();
                self.rules_calls.set(call + 1);
                if self.rules_fail_first && call == 0 {
                    json(503, serde_json::json!({"message": "rules unavailable"}))
                } else {
                    json(
                        200,
                        serde_json::json!([{
                            "type": "required_status_checks",
                            "parameters": {
                                "required_status_checks": [{"context": "ci", "integration_id": 15368}],
                                "strict_required_status_checks_policy": false
                            }
                        }]),
                    )
                }
            } else if url.contains("/branches/mergespan%2Fqueue%2F7") {
                json(500, serde_json::json!({"message": "stop after prebuild"}))
            } else {
                panic!("unexpected request {url}");
            };
            Ok(body)
        }
    }

    fn create_work(branch: &str) -> Work {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        Work {
            key: WorkKey::Command(4),
            seq: 4,
            op: WorkOp::Command(Command {
                id: 4,
                pr: 7,
                generation: 1,
                action: Action::CreateCandidate {
                    branch: branch.into(),
                    base_ref: "main".into(),
                    base_sha: a,
                    head_sha: b,
                },
            }),
            recovery: false,
            backstop_at_ms: 1_000,
        }
    }

    #[test]
    fn a_transient_candidate_config_read_retries_before_the_candidate_can_start() {
        let now = 1_000;
        set_test_now(Some(now));
        let calls = std::rc::Rc::new(RefCell::new(Vec::new()));
        let rules_calls = std::rc::Rc::new(Cell::new(0));
        let transport = ConfigStartTransport {
            calls: std::rc::Rc::clone(&calls),
            rules_calls: std::rc::Rc::clone(&rules_calls),
            rules_fail_first: true,
        };
        let session = crate::queue_api::QueueSession::new(
            GitHubApi::new(transport, TestSign),
            Repo::new("acme", "demo").unwrap(),
            12345,
            config(),
        )
        .unwrap();
        let mut coordinator = Coordinator::new("acme/demo", config(), Some("a".repeat(40)));
        let auth = Auth::installation_token("test-only");
        let work = create_work(&candidate_branch(7));

        let first = run_ready(execute(
            &session,
            &auth,
            &mut coordinator,
            &work,
            false,
            async |_, _| true,
            async |_| false,
        ));
        assert!(
            matches!(first, WorkResult::Command(Ok(CommandExecution::Retry(_)))),
            "{first:?}"
        );
        assert_eq!(rules_calls.get(), 1);
        assert_eq!(coordinator.state().config_source, ConfigSource::File);
        assert!(!calls
            .borrow()
            .iter()
            .any(|url| url.contains("/branches/mergespan%2Fqueue%2F7")));

        let second = run_ready(execute(
            &session,
            &auth,
            &mut coordinator,
            &work,
            false,
            async |_, _| true,
            async |_| false,
        ));
        assert!(
            matches!(second, WorkResult::Command(Err(_))),
            "the fixture stops after candidate intent lookup: {second:?}"
        );
        assert_eq!(
            coordinator.state().config_source,
            ConfigSource::Inferred,
            "the recovered candidate start must persist the inferred source"
        );
        assert_eq!(
            coordinator.state().config_sha.as_deref(),
            Some("a".repeat(40).as_str())
        );
    }

    struct CountingTransport {
        calls: Rc<Cell<u64>>,
        fail: bool,
    }

    impl Transport for CountingTransport {
        async fn send(
            &self,
            _request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.calls.set(self.calls.get().saturating_add(1));
            if self.fail {
                return Err(TransportError::new("synthetic send failure"));
            }
            Ok(TransportResponse {
                status: 200,
                headers: Vec::new(),
                body: Vec::new(),
            })
        }
    }

    fn budget_request(follow_redirects: bool) -> TransportRequest {
        TransportRequest {
            method: mergespan_github::api::Method::Get,
            url: "https://api.github.com/repos/acme/demo".into(),
            headers: Vec::new(),
            body: None,
            follow_redirects,
            observe_only: false,
            timeout_ms: None,
        }
    }

    #[test]
    fn slice_budget_caps_actual_transport_sends_including_failures() {
        let calls = Rc::new(Cell::new(0));
        let budget = Rc::new(Budget::default());
        let transport = Budgeted::new(
            budget.clone(),
            CountingTransport {
                calls: calls.clone(),
                fail: false,
            },
        );
        for _ in 0..MAX_SLICE_CALLS {
            run_ready(transport.send(budget_request(false))).unwrap();
        }
        assert_eq!(calls.get(), u64::from(MAX_SLICE_CALLS));
        assert!(budget.exhausted());
        let rejected = run_ready(transport.send(budget_request(false))).unwrap_err();
        assert!(rejected.message().contains("budget"));
        assert_eq!(calls.get(), u64::from(MAX_SLICE_CALLS));

        // A redirect is rejected before any hidden send. A failed send is still
        // admitted, so retries can never exceed the shared cap.
        let redirect_calls = Rc::new(Cell::new(0));
        let redirect_budget = Rc::new(Budget::default());
        let redirect = Budgeted::new(
            redirect_budget.clone(),
            CountingTransport {
                calls: redirect_calls.clone(),
                fail: false,
            },
        );
        assert!(run_ready(redirect.send(budget_request(true))).is_err());
        assert_eq!(redirect_calls.get(), 0);

        let failure_calls = Rc::new(Cell::new(0));
        let failure_budget = Rc::new(Budget::default());
        let failing = Budgeted::new(
            failure_budget.clone(),
            CountingTransport {
                calls: failure_calls.clone(),
                fail: true,
            },
        );
        for _ in 0..MAX_SLICE_CALLS {
            assert!(run_ready(failing.send(budget_request(false))).is_err());
        }
        assert_eq!(failure_calls.get(), u64::from(MAX_SLICE_CALLS));
        assert!(failure_budget.exhausted());
    }

    #[test]
    fn write_budget_samples_wall_hours_and_marks_zero_counter_recreation() {
        let hour = WRITE_HOUR_MS;
        let meter = WriteMeter::default();
        let mut base = meter.sample(None, 10);
        assert_eq!(base.lifetime, 1);
        base.folded_at_ms = Some(10);
        assert_eq!(base.hours[&0].sql_rows, 0);

        // No counters rolled backwards: both old and new start at zero.
        let mut meter = WriteMeter::default();
        let reopened = meter.sample(Some(base.clone()), 2 * hour + 1);
        assert_eq!(reopened.lifetime, 2);
        assert_eq!(reopened.live_since_ms, Some(2 * hour + 1));
        for at in [0, hour, 2 * hour] {
            assert!(reopened.hours[&at].partial);
        }
        meter.record(3 * hour - 1, 5, 0, "prune");
        meter.record(3 * hour + 1, 0, 1, "alarm");
        meter.record(3 * hour + 2, 2, 0, "inbound");
        let sampled = meter.sample(Some(base), 3 * hour + 3);
        assert_eq!(sampled.hours[&(2 * hour)].operations["prune"], 5);
        assert_eq!(sampled.hours[&(3 * hour)].operations["inbound"], 2);
        assert_eq!(sampled.hours[&(3 * hour)].alarms, 1);
        meter.committed();
        assert_eq!(meter.sample(Some(sampled.clone()), 4 * hour), sampled);
        let aged = meter.sample(Some(sampled), 29 * hour);
        assert!(
            aged.hours.is_empty(),
            "sparse hours age out without new writes"
        );
    }

    #[test]
    fn snapshots_written_before_bootstrap_receipts_still_decode() {
        let json = r#"{"identity":{"id":1,"installation":2,"repo":"acme/demo"},
            "coordinator":null,"pending":[],"retry_at":0,"failures":0}"#;
        let snapshot: Snapshot = serde_json::from_str(json).unwrap();
        assert!(snapshot.bootstrap_panel_requests.is_empty());
        assert!(!snapshot.dormant);
        assert!(snapshot.write_budget.is_none());
        // An awake snapshot is written exactly as before, so a rollback to a
        // build without the field reads it unchanged.
        let written = serde_json::to_string(&snapshot).unwrap();
        assert!(!written.contains("dormant"));
        assert!(!written.contains("bootstrap_panel_requests"));
        assert!(!written.contains("uninstalled_failures"));
    }
}
