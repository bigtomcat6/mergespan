//! Runtime-neutral durable driver: accept, checkpoint and one alarm slice.
//!
//! The Cloudflare Durable Object and future runtimes share this module. The
//! runtime supplies three things only:
//!
//! * a synchronous [`SqlExecutor`] backend (Durable Object SQLite or native
//!   rusqlite),
//! * an [`Exclusive`] gate that holds the short checkpoint lock,
//! * an [`Alarm`] adapter that arms the next wakeup.
//!
//! Everything else — delivery deduplication, generation fencing, squash
//! checkpoints, outbox replay and the alarm ordering — is implemented once
//! here. The caller must not serialize around these functions itself; the
//! gate is entered exactly where the Cloudflare runner entered it.

use std::future::Future;

use mergespan_core::{Action, BaseCheckFailure, EventDetail, EventKind, QueueEvent};
use mergespan_github::model::Repo;

use crate::coordinator::{
    insert_panel_record, CommentCommand, Coordinator, LabelActivity, PanelRecord, Signal, Work,
    WorkKey, WorkOp, WorkResult, MAX_PENDING_COMMENTS,
};
use crate::hint::{HintData, HintEnvelope};
use crate::orchestration::{
    authenticate, connect, execute, is_probe_command, ConnectError, Connector, DormantReason,
    Identity, Snapshot,
};
use crate::platform;
use crate::queue_api::{
    CommandExecution, CommentPermission, QueueSession, SessionContext, SquashCheckpoint,
    StatusCommentIntent,
};
use crate::store::{DeliveryAttempt, InboundCommit, SqlExecutor, SqlStore, StateRecord};

/// Provisional wake for a side effect or an overlapping alarm delivery.
pub const BACKSTOP_MS: u64 = 120_000;
/// Minimum wakeup delay after a durable write, so a burst of accepted hints
/// cannot spin the isolate.
pub const SLICE_MS: u64 = 1_000;
/// Hard cap on replay-safe reads batched into one alarm. The shared GitHub
/// call budget still stops earlier when the serial prefix has spent it.
const MAX_BATCH_READS: usize = 8;

fn pending_comment(snapshot: &Snapshot, comment_id: u64) -> Option<&CommentCommand> {
    snapshot
        .coordinator
        .as_ref()
        .and_then(|state| state.pending_comments.get(&comment_id))
        .map(|pending| &pending.command)
        .or_else(|| {
            snapshot.pending.iter().find_map(|signal| match signal {
                Signal::Comment(command) if command.comment_id == comment_id => Some(command),
                _ => None,
            })
        })
}

/// A runtime error category that can be rebuilt from a static message.
pub trait RuntimeError: Sized {
    fn from_static(message: &'static str) -> Self;
}

/// Serializes the short checkpoint critical section.
///
/// The closure may await the [`Alarm`] adapter, exactly like the original
/// Durable Object runner. Implementations must not hold the gate across the
/// command's outbound GitHub call: [`Durable::run_slice`] only enters it for
/// the read-modify-write steps around each checkpoint.
pub trait Exclusive {
    type Error: RuntimeError;

    fn exclusive<R, F>(&self, body: F) -> impl Future<Output = Result<R, Self::Error>>
    where
        F: AsyncFnOnce() -> Result<R, Self::Error>;
}

/// Arms the repository wakeup at an absolute millisecond instant.
///
/// `only_earlier` keeps an already-earlier alarm rather than moving it later.
pub trait Alarm {
    type Error: RuntimeError;

    fn arm(&self, at_ms: u64, only_earlier: bool) -> impl Future<Output = Result<(), Self::Error>>;

    fn backstop(&self, at_ms: u64) -> impl Future<Output = Result<(), Self::Error>> {
        self.arm(at_ms, true)
    }

    fn settle(&self, at_ms: u64, _floor: u64) -> impl Future<Output = Result<(), Self::Error>> {
        self.arm(at_ms, false)
    }

    fn consumed(&self) {}

    /// Removes any armed wakeup when there is no stored repository. Used only
    /// when a repository becomes dormant: a terminal failure or a matched
    /// installation removal must stop the timer entirely, not push it a day
    /// out. A retained queue instead keeps its low-frequency access check.
    /// Runtimes that cannot cancel (or tests that do not care) keep this
    /// no-op default.
    fn disarm(&self) -> impl Future<Output = Result<(), Self::Error>> {
        async { Ok(()) }
    }

    /// Runtime purge primitive. Automatic retention calls it only after the
    /// scoped token probe and the documented name lookup both establish
    /// definitive absence at or after the deadline. It also cancels the
    /// timer; a native caller deletes the rows first.
    fn purge_store(&self) -> impl Future<Output = Result<(), Self::Error>>;

    /// Whether `purge_store` atomically owns the whole store, including the
    /// SQL checkpoint and the alarm.
    ///
    /// Cloudflare's `deleteAll()` is one atomic operation over keys, SQLite
    /// tables and the alarm, so the engine must not delete rows or disarm
    /// first: a failed `deleteAll` would leave a checkpoint-less object with
    /// no timer to retry. Native keeps the default (`false`) because only its
    /// SQL transaction can purge the rows, after which `purge_store` cancels
    /// the in-process timer.
    fn purge_owns_store(&self) -> bool {
        false
    }
}

/// The actual slot is authoritative, even when its timestamp is overdue.
/// Only an explicitly owned provisional alarm can be replaced on settlement.
#[derive(Clone, Copy)]
pub enum AlarmSchedule {
    Earlier,
    Backstop,
    Settle { retry_floor: u64 },
}

impl AlarmSchedule {
    pub fn choose(self, actual: Option<u64>, owned: Option<u64>, at: u64) -> (u64, Option<u64>) {
        let provisional = owned.is_some() && owned == actual;
        match self {
            Self::Backstop => (
                actual.unwrap_or(at),
                if actual.is_none() || provisional {
                    Some(actual.unwrap_or(at))
                } else {
                    None
                },
            ),
            Self::Earlier => (actual.map_or(at, |current| current.min(at)), None),
            Self::Settle { retry_floor } => (
                actual
                    .filter(|_| !provisional)
                    .map_or(at, |current| current.min(at))
                    .max(retry_floor),
                None,
            ),
        }
    }
}

/// Result of accepting one internal delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcceptOutcome {
    /// The delivery was new and its state + signal are durable.
    Accepted,
    /// The delivery ID was already committed; nothing changed.
    Duplicate,
    /// The stored snapshot belongs to a different repository identity.
    IdentityMismatch,
    /// The hint carried no routable signal; nothing was persisted.
    Ignored,
    /// The bounded pending-comment capacity is full. Nothing was persisted as
    /// accepted, so the ingress may ask GitHub to redeliver later.
    Busy,
    /// The canonical slug could not be verified against the current checkpoint.
    SlugUnverified,
}

struct SlugEvidence {
    revision: u64,
    stored: Identity,
    canonical: String,
}

/// Non-secret delivery metadata for the diagnostics page. Runtimes that only
/// forward a [`Signal`] leave both fields unset.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeliveryMeta {
    pub event: Option<String>,
    pub action: Option<String>,
}

/// One step of the batched alarm driver. The variants carry the in-memory
/// coordinator only across a single synchronous gate section, so the size is
/// deliberate and short-lived.
#[allow(clippy::large_enum_variant)]
enum SliceStep {
    /// A strictly replay-safe read. It runs without a pre-inflight checkpoint
    /// so a crash can never leave a half-written read behind.
    Read {
        revision: u64,
        latest: Snapshot,
        coordinator: Coordinator,
        work: Work,
    },
    /// A side effect. It keeps the original durable write-ahead mark and
    /// backstop, and runs alone after the read prefix settles.
    Effect {
        coordinator: Coordinator,
        work: Work,
        intent_error: bool,
    },
}

/// True when the read prefix may advance without crossing an unresolved
/// side effect or evidence fence. A pending cleanup of an ambiguous DELETE,
/// a blocked queue, or an outbox command (even one in backoff) is such a
/// fence: later reads could observe a half-settled world and enqueue work
/// that should have waited for the effect. The fence is about actual
/// effects, not about a candidate merely being active.
fn read_prefix_open(coordinator: &Coordinator) -> bool {
    coordinator.state().blocked.is_none()
        && coordinator.state().outbox.is_empty()
        && coordinator.state().core.pending_cleanup.is_empty()
}

/// Reads whose re-execution after a crash only repeats the same authoritative
/// GitHub observation. Nothing here writes a label, comment, check or merge.
fn replay_safe_read(work: &Work) -> bool {
    match &work.op {
        WorkOp::ObservePullRequest { .. }
        | WorkOp::ObserveQueue
        | WorkOp::VerifyDefaultBranch
        | WorkOp::Comment { .. } => true,
        WorkOp::Command(command) => matches!(
            command.action,
            Action::VerifyCandidateChecks { .. }
                | Action::VerifyMergeReadiness { .. }
                | Action::VerifyPullRequestHeadReuse { .. }
        ),
    }
}

/// During validation, repeating an identical successful scan/check read after
/// recreation is harmless. Ignore only its scheduling cursors and refreshed
/// timestamps; state transitions, different check/PR evidence, errors and
/// non-check ingress still require the usual durable settlement.
fn stable_validation_read(before: &Snapshot, after: &Snapshot) -> bool {
    use mergespan_core::CandidatePhase::Validating;

    let Some(old) = before.coordinator.as_ref() else {
        return false;
    };
    let mut same = after.clone();
    let Some(new) = same.coordinator.as_mut() else {
        return false;
    };
    if !old
        .core
        .active
        .as_ref()
        .is_some_and(|active| active.phase == Validating)
        || !old.outbox.is_empty()
        || !new.outbox.is_empty()
        || old.reconcile.is_some()
        || new.reconcile.is_some()
        || old.reconcile_requested_at_ms.is_some()
        || !before
            .pending
            .iter()
            .all(|signal| matches!(signal, Signal::Checks(_)))
        || !same.pending.is_empty()
    {
        return false;
    }
    if let (Some(old), Some(new)) = (&old.core.active, &mut new.core.active) {
        new.checks_seq = old.checks_seq;
    }
    if let (Some(old), Some(new)) = (&old.active_checks, &mut new.active_checks) {
        new.seq = old.seq;
    }
    if let (Some(old), Some(new)) = (&old.active_poll, &mut new.active_poll) {
        if old.last_error.is_none() && new.last_error.is_none() && !old.in_flight && !new.in_flight
        {
            new.next_at_ms = old.next_at_ms;
        }
    }
    for (number, pr) in &mut new.core.pull_requests {
        if let Some(previous) = old.core.pull_requests.get(number) {
            pr.last_seq = previous.last_seq;
        }
    }
    for (number, pr) in &mut new.observed_pull_requests {
        if let Some(previous) = old.observed_pull_requests.get(number) {
            pr.seq = previous.seq;
            pr.observed_at_ms = previous.observed_at_ms;
        }
    }
    for (number, pr) in &mut new.pr_info {
        if let Some(previous) = old.pr_info.get(number) {
            pr.updated_at_ms = previous.updated_at_ms;
        }
    }
    new.next_seq = old.next_seq;
    new.next_read_id = old.next_read_id;
    if new.last_reconcile_result.as_deref() == Some("ok") {
        new.last_reconcile_ms = old.last_reconcile_ms;
        new.next_reconcile_at_ms = old.next_reconcile_at_ms;
        new.next_plan_generation = old.next_plan_generation;
    }
    same.pending.clone_from(&before.pending);
    same == *before
}

/// The portable durable driver for one repository.
pub struct Durable<'a, B, G, A> {
    pub store: &'a SqlStore<B>,
    pub gate: &'a G,
    pub alarm: &'a A,
}

impl<B, G, A> Durable<'_, B, G, A>
where
    B: SqlExecutor,
    G: Exclusive,
    A: Alarm<Error = <G as Exclusive>::Error>,
{
    /// Loads the checkpoint, or `None` before the first write.
    pub fn load(&self) -> Result<Option<(u64, Snapshot)>, G::Error> {
        self.store
            .load_state()
            .map_err(|_| G::Error::from_static("SQLite checkpoint read failed"))?
            .map(|row| {
                if let Some((revision, snapshot)) = self.store.observed.lock().unwrap().as_ref() {
                    if *revision == row.generation {
                        return Ok((*revision, snapshot.clone()));
                    }
                }
                let mut snapshot = serde_json::from_str::<Snapshot>(&row.state_json)
                    .map_err(|_| G::Error::from_static("invalid stored queue"))?;
                snapshot.migrate_comment_probes();
                Ok((row.generation, snapshot))
            })
            .transpose()
    }

    fn lifecycle_matches(&self, expected: u64) -> bool {
        #[derive(serde::Deserialize)]
        struct Fence {
            #[serde(default)]
            lifecycle_generation: u64,
        }
        self.store
            .load_state()
            .ok()
            .flatten()
            .and_then(|row| serde_json::from_str::<Fence>(&row.state_json).ok())
            .is_some_and(|fence| fence.lifecycle_generation == expected)
    }

    /// Cloudflare consumed an alarm while a prior slice is still running.
    pub async fn backstop_overlap(&self, now_ms: u64) -> Result<(), G::Error> {
        self.gate
            .exclusive(async || {
                self.alarm.consumed();
                let Some((_, snapshot)) = self.load()? else {
                    return self.alarm.disarm().await;
                };
                let at = if snapshot.access_only() {
                    // A retained or sleeping queue needs its low-frequency
                    // access check, not a short slice backstop.
                    snapshot.access_check_at(now_ms).max(snapshot.retry_at)
                } else {
                    now_ms.saturating_add(BACKSTOP_MS).max(snapshot.retry_at)
                };
                self.alarm.backstop(at).await
            })
            .await
    }

    /// Re-arms what an already-committed snapshot needs after a duplicate
    /// delivery or a lost/failed arm. It never moves a timer later
    /// (`only_earlier`) and never changes durable state.
    async fn repair_alarm(&self, snapshot: &Snapshot, time_ms: u64) -> Result<(), G::Error> {
        let at = if snapshot.access_only() && snapshot.retention_deadline_ms.is_none() {
            snapshot.access_check_at(time_ms)
        } else {
            snapshot.retry_at.max(time_ms.saturating_add(SLICE_MS))
        };
        self.alarm.arm(at, true).await
    }

    /// A verified console request gives a sleeping legacy object a wakeup.
    pub async fn schedule_access_check(&self, now_ms: u64) -> Result<(), G::Error> {
        self.gate
            .exclusive(async || {
                if let Some((_, snapshot)) = self.load()?.filter(|(_, state)| state.access_only()) {
                    self.alarm
                        .arm(snapshot.access_check_at(now_ms), true)
                        .await?;
                }
                Ok(())
            })
            .await
    }

    fn retention_expired(&self, snapshot: &Snapshot, received_at: u64) -> Result<bool, G::Error> {
        if snapshot.retention_deadline_ms.is_none() {
            return Ok(false);
        }
        let now = platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
        Ok(snapshot.retention_expired(now.max(received_at)))
    }

    /// Writes the snapshot at the next generation.
    pub fn checkpoint(
        &self,
        revision: u64,
        snapshot: &Snapshot,
        time_ms: u64,
    ) -> Result<(), G::Error> {
        self.checkpoint_events(revision, snapshot, &[], time_ms)
    }

    /// Writes the snapshot and the events it produced in one transaction.
    ///
    /// Events are written only when the state write succeeds, so a reader can
    /// never see a transition without its history.
    pub fn checkpoint_events(
        &self,
        revision: u64,
        snapshot: &Snapshot,
        events: &[mergespan_core::QueueEvent],
        time_ms: u64,
    ) -> Result<(), G::Error> {
        self.checkpoint_op(revision, snapshot, events, time_ms, None, "checkpoint")
    }

    fn checkpoint_with_evidence(
        &self,
        revision: u64,
        snapshot: &Snapshot,
        events: &[QueueEvent],
        time_ms: u64,
        evidence: Option<(u64, u64, &BaseCheckFailure)>,
    ) -> Result<(), G::Error> {
        self.checkpoint_op(revision, snapshot, events, time_ms, evidence, "slice")
    }

    fn checkpoint_op(
        &self,
        revision: u64,
        snapshot: &Snapshot,
        events: &[QueueEvent],
        time_ms: u64,
        evidence: Option<(u64, u64, &BaseCheckFailure)>,
        operation: &'static str,
    ) -> Result<(), G::Error> {
        let rows = crate::events::rows_for(events, time_ms as i64)
            .map_err(|_| G::Error::from_static("invalid queue event"))?;
        let base_json = serde_json::to_string(snapshot)
            .map_err(|_| G::Error::from_static("invalid stored queue"))?;
        // Metrics never justify a write of their own. Only fold the bounded
        // counters into a checkpoint that another change already requires.
        if rows.is_empty()
            && evidence.is_none()
            && self
                .store
                .state_json_equals(&base_json)
                .map_err(|_| G::Error::from_static("SQLite checkpoint read failed"))?
        {
            return Ok(());
        }
        let mut measured = snapshot.clone();
        let wall = self.fold_writes(&mut measured, time_ms);
        let before = self.store.total_changes();
        let result = self
            .store
            .checkpoint_with_evidence(
                StateRecord {
                    generation: revision + 1,
                    state_json: serde_json::to_string(&measured)
                        .map_err(|_| G::Error::from_static("invalid stored queue"))?,
                    updated_at_ms: time_ms as i64,
                },
                &rows,
                evidence,
            )
            .map_err(|_| G::Error::from_static("SQLite checkpoint write failed"));
        self.store
            .record_sql(wall, before, operation, result.is_ok());
        if result.is_ok() {
            *self.store.observed.lock().unwrap() = None;
        }
        result
    }

    fn fold_writes(&self, snapshot: &mut Snapshot, fallback_ms: u64) -> u64 {
        let wall = platform::now_ms().unwrap_or(fallback_ms);
        let mut budget = self.store.sample_writes(snapshot.write_budget.take(), wall);
        budget.folded_at_ms = Some(wall);
        snapshot.write_budget = Some(budget);
        wall
    }

    /// Accepts one deduplicated internal hint.
    ///
    /// The platform has already verified the HMAC and routed the hint to this
    /// repository. This function keeps the original ordering: acquire the
    /// gate, load the checkpoint, fold the signal in, arm the wakeup and only
    /// then commit the delivery + state in one SQL transaction.
    pub async fn accept(
        &self,
        identity: Identity,
        delivery_id: &str,
        signal: Option<Signal>,
        time_ms: u64,
    ) -> Result<AcceptOutcome, G::Error> {
        self.accept_meta(
            identity,
            delivery_id,
            &DeliveryMeta::default(),
            signal,
            time_ms,
        )
        .await
    }

    /// Typed entry point for a verified hint: derives the signal, retains the
    /// label sender for the matching observation, and records the original
    /// webhook event/action with the receipt in the same transaction.
    ///
    /// Ingress can still drop unroutable hints before forwarding. If one is
    /// already delivered here, record it without scheduling queue work.
    pub async fn accept_hint(
        &self,
        identity: Identity,
        hint: &HintEnvelope,
        time_ms: u64,
        connector: &impl Connector,
    ) -> Result<AcceptOutcome, G::Error> {
        let signal = match (Signal::from_hint(hint), &hint.data, hint.action.as_deref()) {
            (
                Some(Signal::Pull(number)),
                HintData::PullRequestLabel {
                    sender_login,
                    head_sha,
                    changed_label,
                    ..
                },
                Some(action @ ("labeled" | "unlabeled")),
            ) => Some(Signal::PullLabel {
                number,
                activity: LabelActivity {
                    login: sender_login.clone(),
                    added: action == "labeled",
                    head_sha: head_sha.clone(),
                    label: Some(changed_label.clone()),
                },
            }),
            (signal, _, _) => signal,
        };
        let meta = DeliveryMeta {
            event: Some(hint.event.clone()),
            action: hint.action.clone(),
        };
        // The comment ID, not the webhook delivery UUID, is the execution key.
        // Redelivery with a fresh delivery ID still hits the same durable
        // receipt and cannot apply the command twice.
        let dedupe_id = match &hint.data {
            HintData::IssueComment { comment_id, .. } => format!("comment:{comment_id}"),
            _ => hint.delivery_id.clone(),
        };
        // Only a changed slug on the same binding needs GitHub. Get the
        // complete answer outside the checkpoint gate, then fence it below.
        let candidate = if signal.is_some() && !matches!(signal, Some(Signal::Removal { .. })) {
            self.load()?.filter(|(_, snapshot)| {
                snapshot.identity.same_binding(&identity) && snapshot.identity != identity
            })
        } else {
            None
        };
        let evidence = if let Some((revision, snapshot)) = candidate {
            let canonical = async {
                let (api, auth, _) = authenticate(connector, &snapshot.identity, time_ms, || {
                    self.lifecycle_matches(snapshot.lifecycle_generation)
                })
                .await
                .ok()?;
                let repositories = api.list_installation_repositories(&auth).await.ok()?;
                let [repository] = repositories.as_slice() else {
                    return None;
                };
                if repository.id != identity.id() {
                    return None;
                }
                let repo = Repo::from_full_name(&repository.full_name).ok()?;
                Some(repo.full_name().to_ascii_lowercase())
            }
            .await;
            let Some(canonical) = canonical else {
                return Ok(AcceptOutcome::SlugUnverified);
            };
            Some(SlugEvidence {
                revision,
                stored: snapshot.identity,
                canonical,
            })
        } else {
            None
        };
        self.accept_signal(identity, &dedupe_id, &meta, signal, time_ms, evidence)
            .await
    }

    /// Accepts one deduplicated internal hint and records the attempt for the
    /// diagnostics page. `meta` carries the original webhook event and action
    /// when the caller has them; a caller without them leaves both unset
    /// (legacy rows stay null).
    pub async fn accept_meta(
        &self,
        identity: Identity,
        delivery_id: &str,
        meta: &DeliveryMeta,
        signal: Option<Signal>,
        time_ms: u64,
    ) -> Result<AcceptOutcome, G::Error> {
        self.accept_signal(identity, delivery_id, meta, signal, time_ms, None)
            .await
    }

    async fn accept_signal(
        &self,
        identity: Identity,
        delivery_id: &str,
        meta: &DeliveryMeta,
        signal: Option<Signal>,
        time_ms: u64,
        evidence: Option<SlugEvidence>,
    ) -> Result<AcceptOutcome, G::Error> {
        let is_removal = matches!(&signal, Some(Signal::Removal { .. }));
        self.gate
            .exclusive(async || {
                let Some(signal) = signal else {
                    return Ok(AcceptOutcome::Ignored);
                };
                // Read through load_state first: deleteAll drops the receipt
                // table too, and a reused object must recreate its schema.
                let attempt = |result: &str| DeliveryAttempt {
                    delivery_id: delivery_id.to_owned(),
                    at_ms: time_ms as i64,
                    event: meta.event.clone(),
                    action: meta.action.clone(),
                    result: result.to_owned(),
                };
                let stored = self.load()?;
                let rename = if let Some(evidence) = evidence {
                    if !stored.as_ref().is_some_and(|(revision, snapshot)| {
                        *revision == evidence.revision && snapshot.identity == evidence.stored
                    }) {
                        return Ok(AcceptOutcome::SlugUnverified);
                    }
                    if evidence.canonical == evidence.stored.repo() {
                        // A delayed delivery says nothing about the current
                        // labels, branch, checks, or comment command.
                        return Ok(AcceptOutcome::Accepted);
                    }
                    if evidence.canonical != identity.repo() {
                        return Ok(AcceptOutcome::SlugUnverified);
                    }
                    Some(evidence.stored)
                } else {
                    if let Some((_, snapshot)) = stored.as_ref().filter(|_| !is_removal) {
                        if snapshot.identity.id() != identity.id() {
                            return Ok(AcceptOutcome::IdentityMismatch);
                        }
                        if snapshot.identity.repo() != identity.repo()
                            && !snapshot.provisional_binding()
                        {
                            return Ok(if snapshot.identity.same_binding(&identity) {
                                AcceptOutcome::SlugUnverified
                            } else {
                                AcceptOutcome::IdentityMismatch
                            });
                        }
                    }
                    None
                };
                if let Some((_, snapshot)) = &stored {
                    if self.retention_expired(snapshot, time_ms)? {
                        self.alarm
                            .arm(snapshot.access_check_at(time_ms), true)
                            .await?;
                        return Ok(AcceptOutcome::Ignored);
                    }
                }
                // Deduplicate before touching the alarm. A replay must not
                // re-apply a removal, cancel a window or move a timer based on
                // state it is not going to commit. It may still repair an arm
                // that failed after the original commit.
                if self
                    .store
                    .delivery_receipt_exists(delivery_id)
                    .map_err(|_| G::Error::from_static("SQLite receipt read failed"))?
                    && rename.is_none()
                {
                    self.store
                        .record_delivery_attempt(attempt("duplicate"))
                        .map_err(|_| G::Error::from_static("SQLite delivery attempt failed"))?;
                    if let Some((_, committed)) = &stored {
                        self.repair_alarm(committed, time_ms).await?;
                    }
                    return Ok(AcceptOutcome::Accepted);
                }
                if stored.as_ref().is_some_and(|(_, snapshot)| {
                    !is_removal
                        && snapshot.provisional_binding()
                        && snapshot.identity != identity
                        && snapshot
                            .delivery_log
                            .iter()
                            .any(|entry| entry.delivery_id == delivery_id)
                }) {
                    // The compact log is the receipt for an accepted provisional
                    // hint. Its exact replay cannot reclaim the binding.
                    return Ok(AcceptOutcome::Accepted);
                }
                let mut pending_installation = None;
                // An unverified provisional binding may be replaced before the
                // pre-mutation snapshot is serialized, so remember that the
                // commit must happen even when the folded signal is a replay.
                let mut rebound_provisional = false;
                let (revision, mut snapshot) = match stored {
                    Some((revision, snapshot)) if rename.is_some() => (revision, snapshot),
                    Some((revision, snapshot))
                        if snapshot.identity == identity
                            || (is_removal
                                && snapshot.identity.id() == identity.id()
                                && snapshot.identity.installation() == identity.installation()) =>
                    {
                        (revision, snapshot)
                    }
                    Some((revision, mut snapshot))
                        if !is_removal
                            && snapshot.provisional_binding()
                            && snapshot.identity.id() == identity.id() =>
                    {
                        // An unverified hint cannot reserve an old name or
                        // installation ID for this numeric repository.
                        snapshot.identity = identity.clone();
                        snapshot.pending_installation = None;
                        snapshot.uninstalled_failures = 0;
                        snapshot.lifecycle_generation =
                            snapshot.lifecycle_generation.saturating_add(1);
                        rebound_provisional = true;
                        (revision, snapshot)
                    }
                    Some((revision, snapshot))
                        if !is_removal && snapshot.identity.same_repository(&identity) =>
                    {
                        // A reinstall assigns a new installation ID for the
                        // same repository. Protect the stored binding and only
                        // record the new ID; a later slice proves access before
                        // the identity changes.
                        pending_installation = Some(identity.installation());
                        (revision, snapshot)
                    }
                    Some((_, snapshot)) if is_removal => {
                        // Removal evidence names an installation this object
                        // no longer binds. Matching the current binding only:
                        // an old or duplicated removal is a durable no-op.
                        self.store
                            .record_delivery_attempt(attempt("ignored"))
                            .map_err(|_| G::Error::from_static("SQLite delivery attempt failed"))?;
                        if snapshot.access_only() {
                            self.repair_alarm(&snapshot, time_ms).await?;
                        }
                        return Ok(AcceptOutcome::Ignored);
                    }
                    Some((_, snapshot)) => {
                        if snapshot.access_only() && snapshot.identity.id() == identity.id() {
                            self.repair_alarm(&snapshot, time_ms).await?;
                        }
                        return Ok(AcceptOutcome::IdentityMismatch);
                    }
                    None if is_removal => {
                        // No stored queue means no binding to remove. Never
                        // create a snapshot just to record an absence.
                        self.store
                            .record_delivery_attempt(attempt("ignored"))
                            .map_err(|_| G::Error::from_static("SQLite delivery attempt failed"))?;
                        return Ok(AcceptOutcome::Ignored);
                    }
                    None => (0, Snapshot::new(identity.clone())),
                };
                if let Some(installation) = pending_installation {
                    snapshot.pending_installation = Some(installation);
                }
                if self.retention_expired(&snapshot, time_ms)? {
                    // At the deadline the checkpoint stays frozen; the next
                    // access check decides from authoritative evidence.
                    self.repair_alarm(&snapshot, time_ms).await?;
                    return Ok(AcceptOutcome::Ignored);
                }
                let before = serde_json::to_string(&snapshot)
                    .map_err(|_| G::Error::from_static("invalid stored queue"))?;

                let rename_event = rename.map(|from| {
                    let event = QueueEvent::system(
                        EventKind::RepositoryRenamed,
                        None,
                        None,
                        Default::default(),
                        EventDetail::RepositoryRenamed {
                            from: from.repo().to_owned(),
                            to: identity.repo().to_owned(),
                        },
                    );
                    if let Some(state) = &mut snapshot.coordinator {
                        state.rename_repository(from.repo(), identity.repo(), time_ms);
                    }
                    snapshot.identity = identity;
                    snapshot.binding_verified = true;
                    // Old reads and unsent requests must stop. Keep the outbox
                    // and its send intents so the new session can recover them.
                    snapshot.lifecycle_generation = snapshot.lifecycle_generation.saturating_add(1);
                    event
                });
                let accept_noop = async |snapshot: &mut Snapshot, repair: bool| {
                    if let Some(event) = &rename_event {
                        record_delivery(snapshot, delivery_id, meta, time_ms);
                        self.arm_without_write(snapshot, time_ms).await?;
                        self.checkpoint_events(
                            revision,
                            snapshot,
                            std::slice::from_ref(event),
                            time_ms,
                        )?;
                    } else if repair {
                        self.arm_without_write(snapshot, time_ms).await?;
                    }
                    Ok(AcceptOutcome::Accepted)
                };

                // Matched removal and label/actor evidence are keyed by the
                // exact webhook delivery UUID. A spent or legacy marker means
                // this evidence already contributed; suppress it without a
                // write and without disturbing newer state or a restored
                // installation (whose new deliveries use new UUIDs).
                let spent_key = match &signal {
                    Signal::Removal { .. } => Some(format!("removal:{delivery_id}")),
                    Signal::PullLabel { .. } => Some(format!("label:{delivery_id}")),
                    _ => None,
                };
                if let Some(key) = &spent_key {
                    if snapshot.spent_evidence.contains(key) {
                        return accept_noop(&mut snapshot, false).await;
                    }
                    // Read-only upgrade compatibility: a pre-write-budget
                    // binary may have kept a legacy receipt for this delivery.
                    if self
                        .store
                        .delivery_receipt_exists(delivery_id)
                        .map_err(|_| G::Error::from_static("SQLite receipt read failed"))?
                    {
                        return accept_noop(&mut snapshot, false).await;
                    }
                }

                if let Signal::Removal { installation } = &signal {
                    if snapshot.provisional_binding()
                        || *installation != snapshot.identity.installation()
                    {
                        // An unverified hint cannot make a removal authoritative:
                        // it may name an old binding that never proved access.
                        self.store
                            .record_delivery_attempt(attempt("ignored"))
                            .map_err(|_| G::Error::from_static("SQLite delivery attempt failed"))?;
                        return Ok(AcceptOutcome::Ignored);
                    }
                    if !snapshot.dormant
                        || snapshot.dormant_reason != Some(DormantReason::Removed)
                        || !snapshot.comment_probes.is_empty()
                        || snapshot.retry_at != 0
                    {
                        snapshot.dormant(DormantReason::Removed);
                        snapshot.comment_probes.clear();
                        snapshot.retry_at = 0;
                    }
                    // Start the deletion window, but never extend an existing
                    // one: replaying or repeating the removal evidence must not
                    // keep a retired repository alive.
                    snapshot.start_retention(time_ms);
                    if let Some(key) = &spent_key {
                        snapshot.spent_evidence.insert(key.clone());
                    }
                    record_delivery(&mut snapshot, delivery_id, meta, time_ms);
                    // The prompt validation runs first; a failed arm must not
                    // commit removal state that has no timer. `only_earlier`
                    // preserves an already-earlier pending wake.
                    let next_check = snapshot.retry_at.max(time_ms.saturating_add(SLICE_MS));
                    self.alarm.arm(next_check, true).await?;
                    self.commit_accept(revision, snapshot, time_ms)?;
                    return Ok(AcceptOutcome::Accepted);
                }

                if let Signal::Comment(command) = &signal {
                    // The exact numeric comment ID is the execution key. A
                    // terminal disposition or a command already queued (in
                    // the pending set or the coordinator) makes a redelivery
                    // a zero-write duplicate, even when the queue is full.
                    let duplicate = snapshot.terminal_comments.contains(&command.comment_id)
                        || snapshot.pending.iter().any(|pending| {
                            matches!(pending, Signal::Comment(queued)
                                if queued.comment_id == command.comment_id)
                        })
                        || snapshot.coordinator.as_ref().is_some_and(|coordinator| {
                            coordinator
                                .pending_comments
                                .contains_key(&command.comment_id)
                        });
                    if duplicate {
                        return accept_noop(&mut snapshot, true).await;
                    }
                    // Upgrade compatibility: an older binary may already have
                    // executed this command and kept only its legacy
                    // command-only receipt. Reading it is free and prevents an
                    // upgrade-era replay from redoing the effect.
                    let legacy = format!("comment:{}", command.comment_id);
                    if self
                        .store
                        .delivery_receipt_exists(&legacy)
                        .map_err(|_| G::Error::from_static("SQLite receipt read failed"))?
                    {
                        return accept_noop(&mut snapshot, false).await;
                    }
                    // Count both stages: signals still folded in this snapshot
                    // and commands already handed to the coordinator. Reject
                    // before any write so ingress can leave it for redelivery.
                    let pending_comments = snapshot
                        .pending
                        .iter()
                        .filter(|signal| matches!(signal, Signal::Comment(_)))
                        .count()
                        + snapshot
                            .coordinator
                            .as_ref()
                            .map_or(0, |coordinator| coordinator.pending_comments.len());
                    if pending_comments >= MAX_PENDING_COMMENTS {
                        return Ok(AcceptOutcome::Busy);
                    }
                }

                if let Signal::Checks(head_sha) = &signal {
                    // Established, matching observations by the GitHub
                    // Actions producer are the primary authoritative wake for
                    // the current candidate. They join the ordinary hint path
                    // so the next slice performs the requested actual check
                    // read, while the 180s timer remains only the fallback.
                    //
                    // A nonmatching SHA is advisory noise: 202 with no durable
                    // hint, no state write and no alarm churn. In particular
                    // it must not accelerate the 30-minute idle reconcile.
                    let matching_candidate = snapshot
                        .coordinator
                        .as_ref()
                        .and_then(|coordinator| coordinator.core.active.as_ref())
                        .and_then(|active| active.candidate_sha.as_deref())
                        == Some(head_sha.as_str());
                    if !matching_candidate && snapshot.retention_deadline_ms.is_none() {
                        return accept_noop(&mut snapshot, false).await;
                    }
                }

                // Advisory duplicates need no receipt. For label actor/echo
                // evidence, a distinct UUID must be spent even if its payload
                // is already pending: after a drain it could affect attribution.
                if spent_key.is_none() && !rebound_provisional && snapshot.pending.contains(&signal)
                {
                    return accept_noop(&mut snapshot, true).await;
                }

                // Only work that can actually make a dormant repository
                // runnable may wake it. Unrelated hints stay durable but keep
                // the queue asleep, so a removed installation is never
                // re-probed by a check-run or an ordinary pull-request event.
                // A comment gets one auth probe: it must prove the App mention
                // and write permission before the queue is allowed to wake.
                if let Signal::Comment(command) = &signal {
                    if snapshot.dormant && is_probe_command(command) {
                        if snapshot.comment_probes.is_empty() {
                            snapshot.retry_at = 0;
                        }
                        snapshot.comment_probes.insert(command.comment_id);
                    }
                }
                let wake = snapshot.retention_deadline_ms.is_none()
                    && (!snapshot.dormant
                        || crate::orchestration::signal_wakes_dormant(&snapshot, &signal));
                // Receipts are not installation evidence. Fence stale
                // in-flight checks without clearing the deadline.
                snapshot.fence_retention();
                snapshot.pending.insert(signal);
                if wake {
                    snapshot.wake();
                }
                let state_json = serde_json::to_string(&snapshot)
                    .map_err(|_| G::Error::from_static("invalid stored queue"))?;
                if spent_key.is_none() && state_json == before && !rebound_provisional {
                    self.arm_without_write(&snapshot, time_ms).await?;
                    return Ok(AcceptOutcome::Accepted);
                }
                if self.retention_expired(&snapshot, time_ms)? {
                    self.repair_alarm(&snapshot, time_ms).await?;
                    return Ok(AcceptOutcome::Ignored);
                }
                if let Some(key) = &spent_key {
                    snapshot.spent_evidence.insert(key.clone());
                }
                record_delivery(&mut snapshot, delivery_id, meta, time_ms);
                // Acknowledged work always has a durable wakeup, even if this
                // isolate dies before returning the HTTP response.
                self.arm_without_write(&snapshot, time_ms).await?;
                if let Some(event) = rename_event {
                    self.checkpoint_events(revision, &snapshot, &[event], time_ms)?;
                } else {
                    self.commit_accept(revision, snapshot, time_ms)?;
                }
                Ok(AcceptOutcome::Accepted)
            })
            .await
    }

    /// Restores a consumed wakeup without touching the snapshot bytes. The
    /// runtime compares the real alarm before writing; `only_earlier` keeps a
    /// genuinely earlier concurrent wake. A dormant queue with no pending
    /// probe arms nothing. No stored deadline is used as proof that the same
    /// observation will actually run.
    async fn arm_without_write(&self, snapshot: &Snapshot, time_ms: u64) -> Result<(), G::Error> {
        if snapshot.retention_deadline_ms.is_some() {
            // A fresh receipt still owes the prompt validation that decides
            // whether the window clears; a repeated one cannot move an
            // already-earlier timer.
            return self
                .alarm
                .arm(
                    snapshot.retry_at.max(time_ms.saturating_add(SLICE_MS)),
                    true,
                )
                .await;
        }
        if snapshot.access_only() {
            // A legacy sleeping queue keeps its low-frequency access check; no
            // short slice wake is useful while it cannot run work.
            return self
                .alarm
                .arm(
                    snapshot.access_check_at(time_ms).max(snapshot.retry_at),
                    true,
                )
                .await;
        }
        let at = snapshot.retry_at.max(time_ms.saturating_add(SLICE_MS));
        if snapshot.retry_at > time_ms {
            self.alarm.settle(at, snapshot.retry_at).await?;
        } else {
            self.alarm.arm(at, true).await?;
        }
        Ok(())
    }

    /// Writes accepted state without a delivery receipt or diagnostic attempt.
    /// No-op replays never reach this point because their encoded bytes are
    /// compared before the write.
    fn commit_accept(
        &self,
        revision: u64,
        mut snapshot: Snapshot,
        time_ms: u64,
    ) -> Result<(), G::Error> {
        let wall = self.fold_writes(&mut snapshot, time_ms);
        let state_json = serde_json::to_string(&snapshot)
            .map_err(|_| G::Error::from_static("invalid stored queue"))?;
        let before = self.store.total_changes();
        let result = self
            .store
            .commit_state(InboundCommit {
                // The numeric comment ID or webhook delivery UUID is kept for
                // the inert column only; it no longer deduplicates anything.
                delivery_id: format!("state:{revision}:{}", time_ms),
                received_at_ms: time_ms as i64,
                expected_generation: Some(revision),
                new_generation: revision + 1,
                state_json,
                outbox: Vec::new(),
            })
            .map(|_| ())
            .map_err(|_| G::Error::from_static("SQLite delivery commit failed"));
        self.store
            .record_sql(wall, before, "inbound", result.is_ok());
        if result.is_ok() {
            *self.store.observed.lock().unwrap() = None;
        }
        result
    }

    /// Checkpoints the squash gate/handoff under the exclusive gate.
    pub async fn checkpoint_squash(
        &self,
        work: &Work,
        stage: SquashCheckpoint,
        context: &SessionContext,
        app_id: u64,
        expected_lifecycle: u64,
    ) -> Result<bool, G::Error> {
        let WorkKey::Command(id) = work.key else {
            return Ok(false);
        };
        let WorkOp::Command(command) = &work.op else {
            return Ok(false);
        };
        let Action::MergePullRequest { head_sha, .. } = &command.action else {
            return Ok(false);
        };
        let seq = work.seq;
        self.gate
            .exclusive(async || {
                let (revision, mut latest) = self
                    .load()?
                    .ok_or_else(|| G::Error::from_static("queue missing"))?;
                if latest.lifecycle_generation != expected_lifecycle {
                    // A removal or wake won the race with a pending squash
                    // continuation. Never checkpoint a new request on top of
                    // it; the already-sent request is not recalled.
                    return Ok(false);
                }
                let state = latest
                    .coordinator
                    .take()
                    .ok_or_else(|| G::Error::from_static("coordinator missing"))?;
                let mut coordinator = Coordinator::from_state(state)
                    .map_err(|_| G::Error::from_static("invalid coordinator state"))?;
                if !coordinator.matches_squash_work(work)
                    || !coordinator.checkpoint_squash(id, seq, stage, &latest.pending, context)
                {
                    return Ok(false);
                }
                if stage == SquashCheckpoint::Gate {
                    let key = match context.merges.get(&command.id) {
                        Some(intent) => intent.check_external_id(app_id),
                        None => crate::queue_api::check_external_id(
                            app_id,
                            command.pr,
                            command.generation,
                            head_sha,
                        ),
                    };
                    if let Some(id) = context.check_runs.get(&key) {
                        coordinator.session_mut().check_runs.insert(key, *id);
                    }
                }
                latest.coordinator = Some(coordinator.state().clone());
                let time_ms =
                    platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                self.checkpoint_op(revision, &latest, &[], time_ms, None, "squash")?;
                Ok(true)
            })
            .await
    }

    async fn checkpoint_status_comment_create(
        &self,
        work: &Work,
        claim: &StatusCommentIntent,
        expected_lifecycle: u64,
    ) -> Result<bool, G::Error> {
        self.gate
            .exclusive(async || {
                let (revision, mut latest) = self
                    .load()?
                    .ok_or_else(|| G::Error::from_static("queue missing"))?;
                if latest.lifecycle_generation != expected_lifecycle {
                    return Ok(false);
                }
                let state = latest
                    .coordinator
                    .take()
                    .ok_or_else(|| G::Error::from_static("coordinator missing"))?;
                let mut coordinator = Coordinator::from_state(state)
                    .map_err(|_| G::Error::from_static("invalid coordinator state"))?;
                if !coordinator.checkpoint_status_comment_create(work, claim) {
                    return Ok(false);
                }
                latest.coordinator = Some(coordinator.state().clone());
                let time_ms =
                    platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                self.checkpoint(revision, &latest, time_ms)?;
                Ok(true)
            })
            .await
    }

    /// A probe proves eligibility to wake, not permission to execute a command
    /// later. Leave authorized commands for the ordinary ordered comment path.
    async fn run_comment_probe<C: Connector>(
        &self,
        connector: &C,
        snapshot: &Snapshot,
        identity: &Identity,
        time_ms: u64,
    ) -> Result<(), G::Error> {
        let Some(&id) = snapshot.comment_probes.first() else {
            return Ok(());
        };
        let lifecycle = snapshot.lifecycle_generation;
        let permission = async {
            let Some(command) = pending_comment(snapshot, id).filter(|c| is_probe_command(c))
            else {
                return Some(CommentPermission::Invalid);
            };
            let (api, auth, app_id) = authenticate(connector, identity, time_ms, || {
                self.lifecycle_matches(lifecycle)
            })
            .await
            .ok()?;
            let app = QueueSession::read_app_identity(&api, app_id).await.ok()?;
            if command.login.eq_ignore_ascii_case(&app.login)
                || !command.mention.eq_ignore_ascii_case(&app.slug)
            {
                return Some(CommentPermission::Invalid);
            }
            let repo = Repo::from_full_name(identity.repo()).ok()?;
            QueueSession::read_comment_permission(
                &api,
                &repo,
                &auth,
                &command.login,
                command.user_id,
            )
            .await
            .ok()
        }
        .await;

        self.gate
            .exclusive(async || {
                let (revision, mut latest) = self
                    .load()?
                    .ok_or_else(|| G::Error::from_static("queue missing"))?;
                if latest.lifecycle_generation != lifecycle || !latest.comment_probes.remove(&id) {
                    return Ok(());
                }
                match permission {
                    Some(CommentPermission::Allowed) => {
                        latest.wake();
                    }
                    Some(CommentPermission::Denied | CommentPermission::Invalid) => {
                        // Conclusive rejection is finished: keep the exact command
                        // ID as a terminal spent marker in the same checkpoint so that
                        // a reopen cannot re-execute it after permission change.
                        latest.pending.retain(
                            |signal| !matches!(signal, Signal::Comment(c) if c.comment_id == id),
                        );
                        if let Some(state) = &mut latest.coordinator {
                            state.pending_comments.remove(&id);
                        }
                        latest.terminal_comments.insert(id);
                        // A rejection may reveal that other queued evidence can
                        // now wake a queue that only this probe kept asleep.
                        let wake = latest.dormant
                            && latest.pending.iter().any(|signal| {
                                crate::orchestration::signal_wakes_dormant(&latest, signal)
                            });
                        if wake {
                            latest.wake();
                        }
                    }
                    _ => {}
                }
                let now =
                    platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                latest.retry_at = latest.retry_at.max(connector.retry_at());
                let next = if latest.access_only() {
                    latest.access_check_at(now)
                } else {
                    latest.retry_at.max(now.saturating_add(SLICE_MS))
                };
                self.alarm.arm(next, false).await?;
                self.checkpoint_op(revision, &latest, &[], now, None, "probe")?;
                Ok(())
            })
            .await
    }

    /// Read-only access recheck. Positive scoped evidence cancels retention at
    /// any time. Only a definitive refusal gathered at/after the deadline can
    /// purge, and only after the documented name route agrees.
    async fn run_access_check<C: Connector>(
        &self,
        connector: &C,
        selected_revision: u64,
        snapshot: &Snapshot,
        _time_ms: u64,
    ) -> Result<(), G::Error> {
        use crate::orchestration::{
            installation_status, retention_deadline_evidence, DeadlineRetention,
            InstallationStatus, DORMANT_AFTER_FAILURES,
        };
        // The instant this check reads GitHub. A check that began before the
        // deadline is never authority to delete, even if the gate is only
        // acquired after the deadline.
        let checked_at =
            platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
        let deadline = snapshot.retention_deadline_ms;
        let checked_at_deadline = deadline.is_some_and(|deadline| checked_at >= deadline);
        // At/after expiry the stored installation must answer first, even
        // when a pending replacement hint exists. Only its definite refusal
        // authorizes the documented name route.
        let deadline_evidence = if checked_at_deadline {
            Some(retention_deadline_evidence(connector, snapshot, checked_at).await)
        } else {
            None
        };
        let pre_deadline = if checked_at_deadline {
            None
        } else {
            Some(installation_status(connector, snapshot, checked_at).await)
        };
        self.gate
            .exclusive(async || {
                let Some((revision, mut latest)) = self.load()? else {
                    // A purge already finished, or a fresh object exists;
                    // there is nothing left to delete and nothing to wake for.
                    self.alarm.disarm().await?;
                    return Ok(());
                };
                // Exact fence: a newer write, delivery, wake, identity change
                // or retention episode invalidates the evidence this slice
                // read. Never purge or re-arm under stale evidence.
                if revision != selected_revision
                    || !latest.access_only()
                    || latest.identity != snapshot.identity
                    || latest.retention_deadline_ms != snapshot.retention_deadline_ms
                    || latest.lifecycle_generation != snapshot.lifecycle_generation
                {
                    return Ok(());
                }
                let now =
                    platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                let deadline = latest.retention_deadline_ms;
                let expired = latest.retention_expired(now);
                let had_deadline = deadline.is_some();
                let before = latest.clone();
                if expired && checked_at_deadline {
                    match deadline_evidence.unwrap_or(DeadlineRetention::Unknown) {
                        DeadlineRetention::Live(identity) => {
                            latest.cancel_retention();
                            latest.identity = identity;
                            latest.binding_verified = true;
                            latest.pending_installation = None;
                            latest.uninstalled_failures = 0;
                            latest.comment_probes.clear();
                            latest.dormant = true;
                        }
                        DeadlineRetention::Purge => {
                            self.purge_retained().await?;
                            return Ok(());
                        }
                        DeadlineRetention::Unknown => {}
                    }
                } else if let Some(status) = pre_deadline {
                    match status {
                        InstallationStatus::Live(identity) => {
                            latest.cancel_retention();
                            latest.identity = identity;
                            latest.binding_verified = true;
                            latest.pending_installation = None;
                            latest.uninstalled_failures = 0;
                            if had_deadline {
                                latest.comment_probes.clear();
                                latest.dormant = true;
                            }
                        }
                        InstallationStatus::Absent if !had_deadline => {
                            // A never-initialized or access-only store still
                            // needs the existing refusal threshold before a
                            // window starts.
                            latest.uninstalled_failures =
                                latest.uninstalled_failures.saturating_add(1);
                            if latest.uninstalled_failures >= DORMANT_AFTER_FAILURES {
                                latest.dormant(DormantReason::NotInstalled);
                                latest.start_retention(now);
                            }
                        }
                        InstallationStatus::Unknown if !had_deadline => {
                            latest.uninstalled_failures = 0;
                        }
                        _ => {}
                    }
                }
                // Commit cancellation or a new window before replacing the
                // retention timer. The slice already owns an earlier-only
                // backstop; settle must use that ownership, never a plain
                // overwrite that could bury an earlier runtime alarm.
                let starting = !had_deadline && latest.retention_deadline_ms.is_some();
                let next = latest.access_check_at(now).max(latest.retry_at);
                if starting {
                    self.alarm.arm(next, true).await?;
                }
                if latest != before {
                    self.checkpoint(revision, &latest, now)?;
                }
                self.alarm.settle(next, latest.retry_at).await
            })
            .await
    }

    /// Deletes this repository's logical state after definitive absence.
    ///
    /// Native keeps its checkpoint in SQL, so the rows go first in one
    /// transaction and the runtime then only cancels the timer. Cloudflare's
    /// `deleteAll` owns rows, keys and the alarm atomically, so the engine
    /// must not touch either first: a failed delete would otherwise strand a
    /// checkpoint-less object with no timer to retry.
    async fn purge_retained(&self) -> Result<(), G::Error> {
        if !self.alarm.purge_owns_store() {
            self.store
                .purge_repository()
                .map_err(|_| G::Error::from_static("SQLite purge failed"))?;
        }
        self.alarm.purge_store().await
    }

    /// Runs exactly one alarm slice.
    pub async fn run_slice<C: Connector>(&self, connector: &C) -> Result<(), G::Error> {
        let time_ms =
            platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
        let slice = self
            .gate
            .exclusive(async || {
                let Some((revision, snapshot)) = self.load()? else {
                    // An alarm on empty storage (for example after a
                    // retention purge) must leave no timer behind.
                    self.alarm.disarm().await?;
                    return Ok(None::<(u64, Snapshot)>);
                };
                if snapshot.access_only() || snapshot.dormant {
                    let backstop = snapshot
                        .access_check_at(time_ms)
                        .min(time_ms.saturating_add(BACKSTOP_MS));
                    // Record whether this slice owns the provisional slot.
                    // Settlement can replace an owned backstop with the daily
                    // check, but must preserve any genuinely earlier alarm
                    // another runtime action already established.
                    self.alarm.backstop(backstop).await?;
                    return Ok(Some((revision, snapshot)));
                }
                if snapshot.retry_at > time_ms {
                    self.alarm
                        .settle(snapshot.retry_at, snapshot.retry_at)
                        .await?;
                    return Ok(None::<(u64, Snapshot)>);
                }
                if !snapshot.dormant
                    && snapshot.coordinator.as_ref().is_some_and(|state| {
                        state.is_hard_blocked() && !snapshot.blocked_slice_ready(state)
                    })
                {
                    // A plain fail-closed block sleeps until an operator
                    // resume. Only feedback, a legacy backfill, or an
                    // eligible ingress signal can run without an operator.
                    return Ok(None::<(u64, Snapshot)>);
                }
                Ok(Some((revision, snapshot)))
            })
            .await?;
        let Some((slice_revision, snapshot)) = slice else {
            return Ok(());
        };
        let slice_lifecycle = snapshot.lifecycle_generation;
        if snapshot.access_only() {
            return self
                .run_access_check(connector, slice_revision, &snapshot, time_ms)
                .await;
        }

        // A pending installation is used only for this slice's token attempt.
        // A successful token is the verified access that allows the binding to
        // change; every failure keeps the stored identity.
        let mut connect_snapshot = snapshot.clone();
        let connecting_installation = snapshot.pending_installation;
        if let Some(installation) = connecting_installation {
            connect_snapshot.identity = connect_snapshot.identity.with_installation(installation);
        }
        if snapshot.dormant {
            return self
                .run_comment_probe(connector, &snapshot, &connect_snapshot.identity, time_ms)
                .await;
        }
        let connected = async {
            let (api, auth, app_id) =
                authenticate(connector, &connect_snapshot.identity, time_ms, || {
                    self.lifecycle_matches(slice_lifecycle)
                })
                .await?;
            let (session, coordinator) = connect(
                api,
                &auth,
                app_id,
                &connect_snapshot,
                connector.bot_identity_cache(),
            )
            .await?;
            Ok::<_, ConnectError>((session, auth, coordinator))
        }
        .await;
        let (session, auth, new_coordinator) = match connected {
            Ok(connected) => connected,
            Err(error) => {
                self.gate
                    .exclusive(async || {
                        let (revision, mut latest) = self
                            .load()?
                            .ok_or_else(|| G::Error::from_static("queue missing"))?;
                        let time_ms = platform::now_ms()
                            .ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                        let not_installed = error == ConnectError::NotInstalled;
                        if latest.lifecycle_generation != slice_lifecycle {
                            // A removal or wake happened while this slice was
                            // connecting. Never let its late failure re-arm a
                            // dormant queue or bury the newer lifecycle.
                            return Ok(());
                        }
                        if not_installed && revision != slice_revision {
                            // A stale 404 must not put newly accepted work back to sleep.
                            return self
                                .alarm
                                .settle(
                                    latest.retry_at.max(time_ms.saturating_add(SLICE_MS)),
                                    latest.retry_at,
                                )
                                .await;
                        }
                        if error.is_terminal_configuration() {
                            latest.dormant(DormantReason::TerminalConfiguration);
                            latest.retry_at = 0;
                            latest.uninstalled_failures = 0;
                            self.alarm
                                .arm(latest.access_check_at(time_ms), false)
                                .await?;
                            self.checkpoint(revision, &latest, time_ms)?;
                            return Ok(());
                        }
                        if not_installed && latest.pending_installation.take().is_some() {
                            // The candidate reinstall could not prove access.
                            // Keep the existing binding untouched and do not
                            // punish it for the failed candidate: the next
                            // slice retries under the stored installation.
                            latest.uninstalled_failures = 0;
                            latest.delay(time_ms, connector.retry_at(), false);
                        } else {
                            latest.delay(time_ms, connector.retry_at(), not_installed);
                        }
                        if latest.dormant {
                            self.alarm
                                .arm(latest.access_check_at(time_ms), false)
                                .await?;
                            self.checkpoint(revision, &latest, time_ms)?;
                            return Ok(());
                        }
                        self.alarm.settle(latest.retry_at, latest.retry_at).await?;
                        self.checkpoint(revision, &latest, time_ms)?;
                        Ok(())
                    })
                    .await?;
                return Ok(());
            }
        };

        // One alarm may batch a serial prefix of strictly replay-safe reads.
        // No pre-inflight checkpoint is written: a crash mid-read simply
        // replays the same authoritative read on the next wake. The prefix
        // stops before every effect, which keeps its durable write-ahead
        // intent and backstop unchanged.
        let mut next = self
            .gate
            .exclusive(async || {
                let (revision, mut latest) = self
                    .load()?
                    .ok_or_else(|| G::Error::from_static("queue missing"))?;
                if latest.lifecycle_generation != slice_lifecycle {
                    // A removal or wake happened after this slice connected.
                    // The selected work belongs to the old lifecycle: never
                    // issue its writes or rebuild its alarm. An already-sent
                    // request is not recalled; the wake keeps its own alarm.
                    return Ok(None);
                }
                if latest.pending_installation == connecting_installation {
                    latest.identity = connect_snapshot.identity.clone();
                    latest.binding_verified = true;
                    latest.pending_installation = None;
                }
                let time_ms =
                    platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                let mut coordinator = match latest.coordinator.take() {
                    Some(state) => Coordinator::from_state(state)
                        .map_err(|_| G::Error::from_static("invalid coordinator state"))?,
                    None => new_coordinator
                        .ok_or_else(|| G::Error::from_static("coordinator missing"))?,
                };
                // Receipts accepted while no coordinator existed become part
                // of the coordinator's normal idempotency map in the same
                // checkpoint that creates it.
                if !latest.bootstrap_panel_requests.is_empty() {
                    coordinator
                        .merge_panel_requests(std::mem::take(&mut latest.bootstrap_panel_requests));
                }
                latest.apply_signals(&mut coordinator, time_ms);
                let work = coordinator.on_alarm(time_ms);
                let Some(work) = work else {
                    self.finish_slice(
                        revision,
                        latest,
                        coordinator,
                        time_ms,
                        connector,
                        false,
                        connecting_installation,
                        &connect_snapshot.identity,
                    )
                    .await?;
                    return Ok(None);
                };
                if replay_safe_read(&work) {
                    Ok(Some(SliceStep::Read {
                        revision,
                        latest,
                        coordinator,
                        work,
                    }))
                } else {
                    let intent_error = if let WorkOp::Command(command) = &work.op {
                        session
                            .record_intent(command, coordinator.session_mut())
                            .is_err()
                    } else {
                        false
                    };
                    latest.coordinator = Some(coordinator.state().clone());
                    let events = coordinator.take_events();
                    self.alarm
                        .backstop(time_ms.saturating_add(BACKSTOP_MS))
                        .await?;
                    self.checkpoint_events(revision, &latest, &events, time_ms)?;
                    Ok(Some(SliceStep::Effect {
                        coordinator,
                        work,
                        intent_error,
                    }))
                }
            })
            .await?;

        let mut executed_keys: Vec<WorkKey> = Vec::new();
        while let Some(step) = next {
            match step {
                SliceStep::Read {
                    revision,
                    mut latest,
                    mut coordinator,
                    work,
                } => {
                    executed_keys.push(work.key);
                    let result = execute(
                        &session,
                        &auth,
                        &mut coordinator,
                        &work,
                        false,
                        async |stage, context| {
                            self.checkpoint_squash(
                                &work,
                                stage,
                                context,
                                session.app_id(),
                                slice_lifecycle,
                            )
                            .await
                            .unwrap_or(false)
                        },
                        async |claim| {
                            self.checkpoint_status_comment_create(&work, claim, slice_lifecycle)
                                .await
                                .unwrap_or(false)
                        },
                    )
                    .await;
                    next = self
                        .gate
                        .exclusive(async || {
                            let (stored_revision, mut stored) = self
                                .load()?
                                .ok_or_else(|| G::Error::from_static("queue missing"))?;
                            // Any concurrent ingress, panel request, removal or
                            // wake changes the revision or lifecycle. Discard
                            // the in-memory prefix: every read in it is
                            // replay-safe, so the next alarm redoes it rather
                            // than write over newer state.
                            if stored.lifecycle_generation != slice_lifecycle
                                || stored_revision != revision
                            {
                                let now = platform::now_ms()
                                    .ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                                let retry_floor = connector.retry_at();
                                if stored.lifecycle_generation == slice_lifecycle
                                    && retry_floor > stored.retry_at
                                {
                                    // A 429/Retry-After observed by the
                                    // discarded prefix is a real server
                                    // deadline. Raise the floor on the newer
                                    // revision; never replace its state with
                                    // the stale in-memory prefix.
                                    stored.retry_at = retry_floor;
                                    self.checkpoint_op(
                                        stored_revision,
                                        &stored,
                                        &[],
                                        now,
                                        None,
                                        "retry-floor",
                                    )?;
                                }
                                if stored.access_only() {
                                    // A newer retained/sleeping revision needs
                                    // its access check, not the stale prefix's
                                    // short retry.
                                    self.alarm
                                        .arm(stored.access_check_at(now).max(stored.retry_at), true)
                                        .await?;
                                } else if stored.dormant {
                                    self.alarm.disarm().await?;
                                } else {
                                    // The newer revision is still durable even if an overlapping
                                    // callback consumed its prompt wake. Re-select it rather than
                                    // leaving only the provisional crash backstop.
                                    self.alarm
                                        .settle(
                                            stored.retry_at.max(now.saturating_add(SLICE_MS)),
                                            stored.retry_at,
                                        )
                                        .await?;
                                }
                                return Ok(None);
                            }
                            let time_ms = platform::now_ms()
                                .ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                            // The carried coordinator is the only state that
                            // holds this prefix; settled reads never left
                            // memory before this point.
                            coordinator
                                .apply_work(time_ms, work.key, result)
                                .map_err(|_| G::Error::from_static("read settlement failed"))?;
                            if let WorkOp::Comment { comment_id } = &work.op {
                                if !coordinator
                                    .state()
                                    .pending_comments
                                    .contains_key(comment_id)
                                {
                                    latest.terminal_comments.insert(*comment_id);
                                }
                            }
                            let config_changed =
                                coordinator.apply_pending_config(time_ms).is_some();
                            // Probe with a clone. `on_alarm` marks work as
                            // issued/in-flight; when the next step is an effect
                            // that mutation must NOT be persisted, or the effect
                            // would run with its issuance-time logic skipped.
                            let mut probe = coordinator.clone();
                            let next_work = if config_changed || connector.budget_exhausted() {
                                None
                            } else {
                                probe.on_alarm(time_ms)
                            };
                            if let Some(next_work) = next_work.filter(|work| {
                                executed_keys.len() < MAX_BATCH_READS
                                    && replay_safe_read(work)
                                    && read_prefix_open(&probe)
                                    && !executed_keys.contains(&work.key)
                            }) {
                                return Ok(Some(SliceStep::Read {
                                    revision,
                                    latest,
                                    coordinator: probe,
                                    work: next_work,
                                }));
                            }
                            // Stop before any effect. The prefix settles in one
                            // checkpoint and the effect runs with its own
                            // durable write-ahead mark on the next alarm.
                            self.finish_slice(
                                revision,
                                latest,
                                coordinator,
                                time_ms,
                                connector,
                                true,
                                connecting_installation,
                                &connect_snapshot.identity,
                            )
                            .await?;
                            Ok(None)
                        })
                        .await?;
                }
                SliceStep::Effect {
                    mut coordinator,
                    work,
                    intent_error,
                } => {
                    let result = execute(
                        &session,
                        &auth,
                        &mut coordinator,
                        &work,
                        intent_error,
                        async |stage, context| {
                            self.checkpoint_squash(
                                &work,
                                stage,
                                context,
                                session.app_id(),
                                slice_lifecycle,
                            )
                            .await
                            .unwrap_or(false)
                        },
                        async |claim| {
                            self.checkpoint_status_comment_create(&work, claim, slice_lifecycle)
                                .await
                                .unwrap_or(false)
                        },
                    )
                    .await;
                    self.gate
                        .exclusive(async || {
                            let (stored_revision, mut current) = self
                                .load()?
                                .ok_or_else(|| G::Error::from_static("queue missing"))?;
                            if current.lifecycle_generation != slice_lifecycle {
                                // Fence the in-flight continuation: the result
                                // may already have reached GitHub, but the
                                // queue must not apply a stale settlement or
                                // re-arm over the newer lifecycle.
                                if current.access_only() {
                                    let now = platform::now_ms().ok_or_else(|| {
                                        G::Error::from_static("clock unavailable")
                                    })?;
                                    self.alarm
                                        .arm(
                                            current
                                                .access_check_at(now)
                                                .max(current.retry_at),
                                            true,
                                        )
                                        .await?;
                                } else if current.dormant {
                                    self.alarm.disarm().await?;
                                }
                                return Ok(());
                            }
                            let time_ms = platform::now_ms()
                                .ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                            let state = current
                                .coordinator
                                .take()
                                .ok_or_else(|| G::Error::from_static("coordinator missing"))?;
                            let evidence = match (&work.op, &result) {
                                (WorkOp::Command(command), WorkResult::Command(Ok(
                                    CommandExecution::CheckFailureEvidence(Some(evidence)),
                                ))) if matches!(&command.action, Action::Comment { check_failure: Some(notice), .. }
                                    if notice.name == evidence.name) => {
                                    Some((command.pr, command.generation, evidence.clone()))
                                }
                                _ => None,
                            };
                            let mut coordinator = Self::settle_work(
                                state,
                                coordinator,
                                &work,
                                result,
                                time_ms,
                                session.app_id(),
                            )?;
                            if let WorkOp::Comment { comment_id } = &work.op {
                                if !coordinator
                                    .state()
                                    .pending_comments
                                    .contains_key(comment_id)
                                {
                                    current.terminal_comments.insert(*comment_id);
                                }
                            }
                            // Merge webhooks accepted during network awaits into
                            // the new snapshot.
                            coordinator.apply_pending_config(time_ms);
                            current.apply_signals(&mut coordinator, time_ms);
                            current.failures = 0;
                            current.uninstalled_failures = 0;
                            current.dormant_reason = None;
                            // A successful slice under a pending installation is
                            // the verified access that binds the new ID. The stored
                            // identity was protected until this point. If newer work
                            // recorded a different candidate during the network call,
                            // keep it: that candidate has not been verified yet.
                            if connecting_installation.is_some()
                                && current.pending_installation == connecting_installation
                            {
                                current.identity = connect_snapshot.identity.clone();
                                current.pending_installation = None;
                            }
                            current.retry_at = current.retry_at.max(connector.retry_at());
                            if current.retry_at <= time_ms {
                                current.retry_at = 0;
                            }
                            let next_alarm = coordinator.next_alarm_at_ms(time_ms);
                            if let Some(next) = next_alarm {
                                self.alarm
                                    .settle(
                                        next.max(current.retry_at)
                                            .max(time_ms.saturating_add(SLICE_MS)),
                                        current.retry_at,
                                    )
                                    .await?;
                            }
                            self.prune_history(&mut coordinator, time_ms);
                            current.coordinator = Some(coordinator.state().clone());
                            let events = coordinator.take_events();
                            self.checkpoint_with_evidence(stored_revision, &current, &events, time_ms,
                                evidence.as_ref().map(|(pr, generation, evidence)| (*pr, *generation, evidence)))?;
                            if next_alarm.is_none() && current.access_only() {
                                // Keep the crash backstop until feedback is durably drained.
                                self.alarm
                                    .settle(current.access_check_at(time_ms), current.retry_at)
                                    .await?;
                            }
                            Ok(())
                        })
                        .await?;
                    next = None;
                }
            }
        }
        Ok(())
    }

    /// Persists the applied read prefix exactly once and arms its next wake.
    /// Events are written atomically with the state; a crash before this call
    /// only loses replayable observations, never an external effect.
    #[allow(clippy::too_many_arguments)]
    async fn finish_slice<C: Connector>(
        &self,
        revision: u64,
        mut latest: Snapshot,
        mut coordinator: Coordinator,
        time_ms: u64,
        connector: &C,
        read_prefix: bool,
        connecting_installation: Option<u64>,
        connect_identity: &Identity,
    ) -> Result<(), G::Error> {
        self.prune_history(&mut coordinator, time_ms);
        latest.failures = 0;
        latest.uninstalled_failures = 0;
        latest.dormant_reason = None;
        if connecting_installation.is_some()
            && latest.pending_installation == connecting_installation
        {
            latest.identity = connect_identity.clone();
            latest.pending_installation = None;
        }
        latest.retry_at = latest.retry_at.max(connector.retry_at());
        if latest.retry_at <= time_ms {
            latest.retry_at = 0;
        }
        if let Some(next) = coordinator.next_alarm_at_ms(time_ms) {
            self.alarm
                .settle(
                    next.max(latest.retry_at)
                        .max(time_ms.saturating_add(SLICE_MS)),
                    latest.retry_at,
                )
                .await?;
        } else if latest.access_only() {
            self.alarm
                .arm(latest.access_check_at(time_ms).max(latest.retry_at), true)
                .await?;
        } else if latest.dormant {
            self.alarm.disarm().await?;
        }
        // A read-only prefix that produced no byte change and no event skips
        // the write entirely; the store compares the encoded snapshot.
        latest.coordinator = Some(coordinator.state().clone());
        let events = coordinator.take_events();
        if read_prefix && events.is_empty() {
            if let Some((current, before)) = self.load()? {
                if current == revision && stable_validation_read(&before, &latest) {
                    *self.store.observed.lock().unwrap() = Some((revision, latest));
                    return Ok(());
                }
            }
        }
        self.checkpoint_with_evidence(revision, &latest, &events, time_ms, None)
    }

    fn prune_history(&self, coordinator: &mut Coordinator, time_ms: u64) {
        if coordinator.history_prune_due(time_ms) {
            let cutoff = time_ms.saturating_sub(crate::coordinator::HISTORY_RETENTION_MS);
            let wall = platform::now_ms().unwrap_or(time_ms);
            let before = self.store.total_changes();
            let _ = self.store.prune_history(
                cutoff as i64,
                cutoff as i64,
                crate::coordinator::HISTORY_PRUNE_BATCH,
            );
            self.store.record_sql(wall, before, "prune", false);
            coordinator.note_history_pruned(time_ms);
        }
    }

    /// Preserve the status-comment binding learned by an in-flight attempt
    /// even when a newer ingress advanced the observation cursor. A newer
    /// binding already persisted wins, except that this response can settle
    /// the exact create claim checkpointed before its POST.
    fn merge_status_comment_result(
        settled: &mut Coordinator,
        command: &mergespan_core::Command,
        response: &SessionContext,
    ) {
        let pr = command.pr;
        let Some(response) = response.status_comments.get(&pr) else {
            return;
        };
        let replace = match settled.session().status_comments.get(&pr) {
            None => true,
            Some(current) if current.ambiguous_create != response.ambiguous_create => {
                // Never restore a superseded claim, or clear another POST's
                // claim with this attempt's success or definite rejection.
                current.ambiguous_create == Some(command.id)
                    && current.generation == command.generation
                    && response.generation == command.generation
                    && current.marker_prefix == response.marker_prefix
                    && current.comment_id.is_none()
                    && current.body_hash.is_none()
                    && response.ambiguous_create.is_none()
            }
            Some(current) if current.generation != response.generation => {
                response.generation > current.generation
            }
            Some(current) => {
                let newer_id =
                    current.comment_id.is_some() && current.comment_id != response.comment_id;
                let newer_body =
                    current.body_hash.is_some() && current.body_hash != response.body_hash;
                !newer_id && !newer_body
            }
        };
        if replace {
            settled
                .session_mut()
                .status_comments
                .insert(pr, response.clone());
        }
    }

    fn settle_work(
        latest: crate::coordinator::CoordinatorState,
        mut executed: Coordinator,
        work: &Work,
        result: WorkResult,
        time_ms: u64,
        app_id: u64,
    ) -> Result<Coordinator, G::Error> {
        if let WorkOp::Command(command) = &work.op {
            if let Action::MergePullRequest { head_sha, .. } = &command.action {
                let mut latest = Coordinator::from_state(latest)
                    .map_err(|_| G::Error::from_static("invalid coordinator state"))?;
                if !latest.matches_squash_work(work) {
                    return Err(G::Error::from_static("stale squash checkpoint"));
                }
                let context = executed.session();
                let key = match context.merges.get(&command.id) {
                    Some(intent) => intent.check_external_id(app_id),
                    None => crate::queue_api::check_external_id(
                        app_id,
                        command.pr,
                        command.generation,
                        head_sha,
                    ),
                };
                if let Some(id) = context.check_runs.get(&key) {
                    latest.session_mut().check_runs.insert(key, *id);
                } else {
                    latest.session_mut().check_runs.remove(&key);
                }
                latest.merge_squash_result_context(command, context);
                if let Some(entry) = &context.bot_identity {
                    latest.session_mut().remember_bot_identity(app_id, entry);
                }
                executed = latest;
            } else if latest.next_seq != work.seq {
                // A label write has no response state of its own. A dashboard
                // request may have advanced the cursor while its request was in
                // flight; keep that newer state and settle the exact attempt so
                // a superseded add cannot be replayed after the newer intent.
                let label_write = matches!(
                    command.action,
                    Action::AddLabel { .. } | Action::AddLabels { .. } | Action::RemoveLabel { .. }
                );
                let status_comment = crate::coordinator::is_status_comment(&command.action);
                let still_in_flight = latest.outbox.get(&command.id).is_some_and(|entry| {
                    matches!(
                        entry.phase,
                        crate::coordinator::OutboxPhase::Sending
                            | crate::coordinator::OutboxPhase::Recovering
                            | crate::coordinator::OutboxPhase::Ambiguous
                            | crate::coordinator::OutboxPhase::Reading
                    )
                });
                if !(label_write || status_comment) || !still_in_flight {
                    return Err(G::Error::from_static("stale work checkpoint"));
                }
                let mut settled = Coordinator::from_state(latest)
                    .map_err(|_| G::Error::from_static("invalid coordinator state"))?;
                if status_comment {
                    // Keep the exact comment binding this attempt learned. The
                    // coordinator marked the obsolete body superseded, so
                    // apply_work discards the replay without losing a confirmed
                    // comment id or create claim.
                    Self::merge_status_comment_result(&mut settled, command, executed.session());
                }
                executed = settled;
            }
        } else if latest.next_seq != work.seq {
            return Err(G::Error::from_static("stale work checkpoint"));
        }
        executed
            .apply_work(time_ms, work.key, result)
            .map_err(|_| G::Error::from_static("invalid command settlement"))?;
        Ok(executed)
    }

    // -----------------------------------------------------------------------
    // Dashboard surface (task C calls these; no SQL escapes this module).
    // -----------------------------------------------------------------------

    /// Apply one idempotent dashboard request under the single-writer gate and
    /// persist its state and event in one checkpoint.
    ///
    /// `identity` is the console-authorized repository identity: installation,
    /// numeric repository id and canonical owner/name. A fresh repository can
    /// only be created by a reconcile; the checkpoint stores the identity and a
    /// pending reconcile signal, and the next slice loads the base
    /// configuration and scans queue-labeled pull requests through the same
    /// path as the first webhook.
    pub async fn panel(
        &self,
        now_ms: u64,
        identity: Identity,
        request: crate::panel::PanelRequest,
    ) -> Result<crate::panel::PanelOutcome, G::Error> {
        self.gate
            .exclusive(async || {
                let (revision, mut latest) = match self.load()? {
                    Some((revision, snapshot)) => {
                        if !snapshot.identity.same_binding(&identity) {
                            // Refuse before taking or changing any coordinator
                            // state: a mismatched console grant can never
                            // overwrite the stored repository identity.
                            return Ok(crate::panel::PanelOutcome::rejected(
                                crate::panel::PanelRejection::IdentityMismatch,
                            ));
                        }
                        (revision, snapshot)
                    }
                    None => (0, Snapshot::new(identity)),
                };
                if latest.retention_deadline_ms.is_some() {
                    self.alarm.arm(latest.access_check_at(now_ms), true).await?;
                    return Ok(crate::panel::PanelOutcome::rejected(crate::panel::PanelRejection::QueueBlocked));
                }
                let Some(state) = latest.coordinator.take() else {
                    return self
                        .panel_without_coordinator(revision, latest, request, now_ms)
                        .await;
                };
                let mut coordinator = Coordinator::from_state(state)
                    .map_err(|_| G::Error::from_static("invalid coordinator state"))?;
                if let Some(pr) = request.pr.filter(|_| matches!(
                    request.action,
                    crate::panel::PanelAction::Enqueue { .. }
                        | crate::panel::PanelAction::Urgent
                        | crate::panel::PanelAction::Dequeue
                )) {
                    // Compare admission under this lock, not wall clock or
                    // permission-read completion time. This fold is persisted
                    // only when the dashboard request is newly accepted.
                    let received_at_ms = platform::now_ms().unwrap_or(now_ms);
                    latest.pending.retain(|signal| {
                        if let Signal::Comment(command) = signal {
                            if command.number == pr {
                                coordinator.on_webhook_hint(received_at_ms, crate::coordinator::WebhookHint::Comment(command.clone()));
                                return false;
                            }
                        }
                        true
                    });
                }
                let reconcile = matches!(request.action, crate::panel::PanelAction::Reconcile);
                let outcome = coordinator.apply_panel_request(now_ms, request);
                if matches!(&outcome, crate::panel::PanelOutcome::Accepted(accepted) if !accepted.duplicate) {
                    if reconcile {
                        latest.wake();
                    }
                    if !latest.dormant {
                        self.alarm.arm(now_ms.saturating_add(SLICE_MS), true).await?;
                    }
                    let events = coordinator.take_events();
                    latest.coordinator = Some(coordinator.state().clone());
                    let time_ms = platform::now_ms()
                        .ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                    self.checkpoint_op(revision, &latest, &events, time_ms, None, "panel")?;
                }
                Ok(outcome)
            })
            .await
    }

    /// A repository with no coordinator yet can only be initialized by a
    /// console reconcile. The request is validated and replayed exactly like
    /// the normal panel path: a bounded receipt is checkpointed with the
    /// reconcile event and pending slice signal, and the next slice merges it
    /// into the coordinator's durable `panel_requests` map. [`Self::run_slice`]
    /// then loads the base configuration, creates the coordinator and scans
    /// queue-labeled pull requests through the first-webhook path.
    async fn panel_without_coordinator(
        &self,
        revision: u64,
        mut latest: Snapshot,
        request: crate::panel::PanelRequest,
        now_ms: u64,
    ) -> Result<crate::panel::PanelOutcome, G::Error> {
        if request.request_id.trim().is_empty()
            || request.request_id.len() > 128
            || request.actor.trim().is_empty()
            || request.actor.len() > 100
        {
            return Ok(crate::panel::PanelOutcome::rejected(
                crate::panel::PanelRejection::InvalidRequest,
            ));
        }
        if let Some(existing) = latest.bootstrap_panel_requests.get(&request.request_id) {
            if existing.action == request.action.as_str() && existing.pr == request.pr {
                return Ok(crate::panel::PanelOutcome::Accepted(
                    crate::panel::PanelAcceptance {
                        request_id: request.request_id,
                        duplicate: true,
                        deferred: existing.result == "accepted_deferred",
                    },
                ));
            }
            return Ok(crate::panel::PanelOutcome::rejected(
                crate::panel::PanelRejection::IdempotencyConflict,
            ));
        }
        if !request.permission.allows(&request.action) {
            return Ok(crate::panel::PanelOutcome::rejected(
                crate::panel::PanelRejection::PermissionDenied,
            ));
        }
        if !matches!(&request.action, crate::panel::PanelAction::Reconcile) {
            return Ok(crate::panel::PanelOutcome::rejected(
                crate::panel::PanelRejection::NotInitialized,
            ));
        }
        insert_panel_record(
            &mut latest.bootstrap_panel_requests,
            request.request_id.clone(),
            PanelRecord {
                action: request.action.as_str().to_owned(),
                pr: request.pr,
                actor: request.actor.clone(),
                permission: request.permission.as_str().to_owned(),
                accepted_at_ms: now_ms,
                result: "accepted".to_owned(),
                confirmed: false,
            },
        );
        latest.pending.insert(Signal::Reconcile);
        latest.wake();
        let event = QueueEvent::panel(
            EventKind::ReconcileRequested,
            None,
            None,
            request.actor.clone(),
            request.request_id.clone(),
            EventDetail::Panel {
                action: request.action.as_str().to_owned(),
                actor: request.actor.clone(),
                permission: request.permission.as_str().to_owned(),
                result: "accepted".to_owned(),
                reason: None,
            },
        );
        // The acknowledged write always has a durable wakeup, even if this
        // isolate dies before returning the HTTP response.
        self.alarm
            .arm(now_ms.saturating_add(SLICE_MS), true)
            .await?;
        let time_ms =
            platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
        self.checkpoint_op(revision, &latest, &[event], time_ms, None, "panel")?;
        Ok(crate::panel::PanelOutcome::Accepted(
            crate::panel::PanelAcceptance {
                request_id: request.request_id,
                duplicate: false,
                deferred: false,
            },
        ))
    }

    /// Current dashboard state. `None` before the repository's first webhook.
    pub fn state_view(
        &self,
        permission: crate::panel::Permission,
        now_ms: u64,
    ) -> Result<Option<crate::read_model::RepoStateView>, G::Error> {
        let Some((_, snapshot)) = self.load()? else {
            return Ok(None);
        };
        let dormant = dormant_reason(&snapshot);
        match snapshot.coordinator.as_ref() {
            Some(state) => Ok(Some(crate::read_model::state_view_with_dormant(
                state, permission, now_ms, dormant,
            ))),
            None if dormant.is_some() => {
                Ok(Some(crate::read_model::idle_view(permission, dormant)))
            }
            None => Ok(None),
        }
    }

    /// One cursor-paginated event page.
    pub fn events(
        &self,
        query: &crate::events::EventQuery,
    ) -> Result<crate::events::EventPage, G::Error> {
        let pr_info = self.load()?.and_then(|(_, snapshot)| {
            snapshot
                .coordinator
                .as_ref()
                .map(|state| state.pr_info.clone())
        });
        crate::events::load_events(self.store, query, &pr_info.unwrap_or_default())
            .map_err(|_| G::Error::from_static("event history unavailable"))
    }

    /// One retained event by its stable numeric row id.
    pub fn event_by_id(&self, id: i64) -> Result<Option<crate::events::EventView>, G::Error> {
        let pr_info = self.load()?.and_then(|(_, snapshot)| {
            snapshot
                .coordinator
                .as_ref()
                .map(|state| state.pr_info.clone())
        });
        crate::events::load_event_by_id(self.store, id, &pr_info.unwrap_or_default())
            .map_err(|_| G::Error::from_static("event history unavailable"))
    }

    /// Every retained event for one pull request, oldest first.
    pub fn pr_timeline(&self, pr: u64) -> Result<Vec<crate::events::EventView>, G::Error> {
        let pr_info = self.load()?.and_then(|(_, snapshot)| {
            snapshot
                .coordinator
                .as_ref()
                .map(|state| state.pr_info.clone())
        });
        crate::events::load_pr_events(self.store, pr, &pr_info.unwrap_or_default())
            .map_err(|_| G::Error::from_static("event history unavailable"))
    }

    /// Bounded statistics over retained queue events. No network call.
    pub fn stats(
        &self,
        query: &crate::stats::StatsQuery,
        now_ms: u64,
    ) -> Result<crate::stats::StatsView, G::Error> {
        crate::stats::compute(self.store, query, now_ms)
            .map_err(|_| G::Error::from_static("queue statistics unavailable"))
    }

    /// Diagnostics page payload.
    pub fn diagnostics(
        &self,
        permission: crate::panel::Permission,
        now_ms: u64,
    ) -> Result<Option<crate::read_model::DiagnosticsView>, G::Error> {
        let Some((_, snapshot)) = self.load()? else {
            return Ok(None);
        };
        let dormant = dormant_reason(&snapshot);
        let deliveries = if snapshot.delivery_log.is_empty() {
            crate::events::load_deliveries(self.store, crate::events::MAX_DELIVERIES)
                .map_err(|_| G::Error::from_static("delivery history unavailable"))?
        } else {
            snapshot
                .delivery_log
                .iter()
                .map(|record| crate::events::DeliveryView {
                    at_ms: record.at_ms,
                    delivery_id: record.delivery_id.clone(),
                    event: record.event.clone(),
                    action: record.action.clone(),
                    result: record.result.clone(),
                })
                .collect()
        };
        let _ = permission;
        let write_budget = Some(self.store.sample_writes(snapshot.write_budget, now_ms));
        match snapshot.coordinator.as_ref() {
            Some(state) => {
                let mut view = crate::read_model::diagnostics_view_with_dormant(
                    state, deliveries, now_ms, dormant,
                );
                view.write_budget = write_budget;
                Ok(Some(view))
            }
            None if dormant.is_some() => Ok(Some(crate::read_model::DiagnosticsView {
                deliveries,
                reconcile: crate::read_model::ReconcileView {
                    last_at_ms: None,
                    last_result: None,
                    next_at_ms: None,
                },
                status: "dormant".to_owned(),
                snapshot: crate::read_model::SnapshotView {
                    generation: 0,
                    pending_cleanup: 0,
                },
                outbox: Vec::new(),
                manual_pause: None,
                freeze: None,
                default_branch_drift: None,
                dormant_reason: dormant,
                write_budget,
            })),
            None => Ok(None),
        }
    }
}

/// Append one accepted delivery to the bounded in-snapshot diagnostics log.
/// Callers invoke this only on a path that already changes state, so a no-op
/// replay adds neither bytes nor rows.
fn record_delivery(snapshot: &mut Snapshot, delivery_id: &str, meta: &DeliveryMeta, time_ms: u64) {
    snapshot
        .delivery_log
        .push_front(crate::orchestration::DeliveryRecord {
            at_ms: time_ms,
            delivery_id: delivery_id.to_owned(),
            event: meta.event.clone(),
            action: meta.action.clone(),
            result: "processed".to_owned(),
        });
    while snapshot.delivery_log.len() > crate::orchestration::MAX_DELIVERY_LOG {
        snapshot.delivery_log.pop_back();
    }
}

fn dormant_reason(snapshot: &Snapshot) -> Option<String> {
    snapshot.dormant.then(|| {
        snapshot
            .dormant_reason
            .map_or("unknown", DormantReason::as_str)
            .to_owned()
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::coordinator::{ConfigSource, WebhookHint};
    use crate::hint::{HintData, HintEnvelope};
    use crate::orchestration::{Budget, Budgeted, Connector};
    use crate::panel::{
        PanelAcceptance, PanelAction, PanelOutcome, PanelRejection, PanelRequest, Permission,
    };
    use crate::store::{DeliveryAttempt, SqlSession, SqlStore};
    use mergespan_github::api::{GitHubApi, Transport, TransportRequest, TransportResponse};
    use mergespan_github::auth::Signer;
    use mergespan_github::error::{SignerError, TransportError};
    use rusqlite::Connection;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::future::Future;
    use std::rc::Rc;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct TestError;

    impl RuntimeError for TestError {
        fn from_static(_: &'static str) -> Self {
            TestError
        }
    }

    struct Gate;

    impl Exclusive for Gate {
        type Error = TestError;

        async fn exclusive<R, F>(&self, body: F) -> Result<R, TestError>
        where
            F: AsyncFnOnce() -> Result<R, TestError>,
        {
            body().await
        }
    }

    struct AlarmTarget;

    impl Alarm for AlarmTarget {
        type Error = TestError;

        async fn arm(&self, _: u64, _: bool) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn purge_store(&self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingAlarm(Cell<Option<u64>>);

    impl RecordingAlarm {
        fn at_ms(&self) -> Option<u64> {
            self.0.get()
        }
    }

    impl Alarm for RecordingAlarm {
        type Error = TestError;

        async fn arm(&self, at_ms: u64, only_earlier: bool) -> Result<(), Self::Error> {
            self.0.set(Some(if only_earlier {
                self.0
                    .get()
                    .map(|existing| existing.min(at_ms))
                    .unwrap_or(at_ms)
            } else {
                at_ms
            }));
            Ok(())
        }

        async fn disarm(&self) -> Result<(), Self::Error> {
            self.0.set(None);
            Ok(())
        }

        async fn purge_store(&self) -> Result<(), Self::Error> {
            self.0.set(None);
            Ok(())
        }
    }

    #[derive(Default)]
    struct TimedAlarm {
        at: Cell<Option<u64>>,
        owned: Cell<Option<u64>>,
    }

    impl TimedAlarm {
        fn schedule(&self, mode: AlarmSchedule, at: u64) {
            let (at, owned) = mode.choose(self.at.get(), self.owned.get(), at);
            self.at.set(Some(at));
            self.owned.set(owned);
        }

        fn fire(&self, at: u64) {
            assert_eq!(self.at.take(), Some(at));
            self.consumed();
            platform::set_test_now(Some(at));
        }
    }

    impl Alarm for TimedAlarm {
        type Error = TestError;

        async fn arm(&self, at: u64, only_earlier: bool) -> Result<(), TestError> {
            if only_earlier {
                self.schedule(AlarmSchedule::Earlier, at);
            } else {
                // Native and Cloudflare `arm` keep whichever slot is earlier
                // even when the caller passes false. This fake must model
                // that runtime behaviour.
                self.at.set(Some(at));
                self.owned.set(None);
            }
            Ok(())
        }

        async fn backstop(&self, at: u64) -> Result<(), TestError> {
            self.schedule(AlarmSchedule::Backstop, at);
            Ok(())
        }

        async fn settle(&self, at: u64, retry_floor: u64) -> Result<(), TestError> {
            self.schedule(AlarmSchedule::Settle { retry_floor }, at);
            Ok(())
        }

        fn consumed(&self) {
            self.owned.set(None);
        }

        async fn disarm(&self) -> Result<(), TestError> {
            self.at.set(None);
            self.consumed();
            Ok(())
        }

        async fn purge_store(&self) -> Result<(), TestError> {
            self.at.set(None);
            self.consumed();
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    struct SliceSigner;

    impl Signer for SliceSigner {
        async fn sign_rs256(&self, _: &[u8]) -> Result<Vec<u8>, SignerError> {
            Ok(vec![0x5a; 256])
        }
    }

    #[derive(Clone)]
    struct SliceTransport {
        requests: Rc<RefCell<Vec<String>>>,
        failure: Option<Rc<FailureFixture>>,
    }

    struct FailureFixture {
        base_status: u16,
        failed_generation: u64,
        cleanup_attempts: Cell<u32>,
        posted: RefCell<Vec<String>>,
        patches: RefCell<Vec<serde_json::Value>>,
        comment_response: Cell<Option<u16>>,
        before_post: Box<dyn Fn(&str)>,
    }

    impl Default for FailureFixture {
        fn default() -> Self {
            Self {
                base_status: 0,
                failed_generation: 0,
                cleanup_attempts: Cell::new(0),
                posted: RefCell::new(vec![]),
                patches: RefCell::new(vec![]),
                comment_response: Cell::new(None),
                before_post: Box::new(|_| {}),
            }
        }
    }

    fn json_response(status: u16, value: serde_json::Value) -> TransportResponse {
        TransportResponse {
            status,
            headers: Vec::new(),
            body: serde_json::to_vec(&value).unwrap(),
        }
    }

    impl Transport for SliceTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.requests.borrow_mut().push(request.url.clone());
            let url = request.url.split('?').next().unwrap();
            let sha = "a".repeat(40);
            if let Some(failure) = &self.failure {
                use mergespan_github::api::Method;
                let e = "e".repeat(40);
                if url.ends_with("/branches/mergespan%2Fqueue%2F7") {
                    let attempts = failure.cleanup_attempts.get() + 1;
                    failure.cleanup_attempts.set(attempts);
                    // Fail the first authoritative cleanup read, then confirm the ref is gone.
                    return Ok(json_response(
                        if attempts == 1 { 503 } else { 404 },
                        serde_json::json!({}),
                    ));
                }
                if url.ends_with("/actions/runs") {
                    return Ok(json_response(
                        200,
                        serde_json::json!({"total_count": 0, "workflow_runs": []}),
                    ));
                }
                if url.ends_with("/check-runs/99") {
                    assert_eq!(request.method, Method::Patch);
                    let patch: serde_json::Value =
                        serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
                    assert_eq!(patch["conclusion"], "failure");
                    failure.patches.borrow_mut().push(patch);
                    return Ok(json_response(
                        200,
                        serde_json::json!({"id": 99, "name": "mergespan", "head_sha": "b".repeat(40), "status": "completed", "conclusion": "failure"}),
                    ));
                }
                let b = "b".repeat(40);
                if url.ends_with(&format!("/commits/{b}/check-runs")) {
                    // Re-adopt the exact failed attempt after cache compaction,
                    // not the newer same-head run in the response.
                    let generation = failure.failed_generation;
                    return Ok(json_response(
                        200,
                        serde_json::json!({"total_count": 2, "check_runs": [
                            {"id": 99, "name": "mergespan", "head_sha": b, "app": {"id": 42},
                             "status": "completed", "external_id": format!("mergespan:42:7:{generation}:{b}")},
                            {"id": 101, "name": "mergespan", "head_sha": b, "app": {"id": 42},
                             "status": "in_progress", "external_id": format!("mergespan:42:7:{}:{b}", generation + 1)}
                        ]}),
                    ));
                }
                if url.ends_with("/issues/7/labels/queue") {
                    assert_eq!(request.method, Method::Delete);
                    return Ok(json_response(200, serde_json::json!([])));
                }
                if url.ends_with("/branches/main") {
                    return Ok(json_response(
                        200,
                        serde_json::json!({"name": "main", "commit": {"sha": e}}),
                    ));
                }
                if url.ends_with(&format!("/commits/{e}/check-runs")) {
                    let mut response = json_response(
                        failure.base_status,
                        serde_json::json!({"total_count": 1, "check_runs": [{
                            "id": 20, "name": "ci", "head_sha": e, "app": {"id": 15368},
                            "status": "completed", "conclusion": "failure", "completed_at": "2026-12-01T00:00:02Z",
                            "details_url": "https://ci.example/base/20"
                        }]}),
                    );
                    if failure.base_status == 429 {
                        response.headers.push(("retry-after".into(), "600".into()));
                    }
                    return Ok(response);
                }
                if url.ends_with("/issues/7/comments") {
                    if request.method == Method::Post {
                        let post: serde_json::Value =
                            serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
                        (failure.before_post)(post["body"].as_str().unwrap());
                        failure
                            .posted
                            .borrow_mut()
                            .push(post["body"].as_str().unwrap().to_owned());
                        if mergespan_core::parse_status_marker(post["body"].as_str().unwrap())
                            .is_some()
                        {
                            return match failure.comment_response.get() {
                                None => std::future::pending().await,
                                Some(status) => {
                                    let mut response =
                                        json_response(status, serde_json::json!({"id": 100}));
                                    if status == 429 {
                                        response.headers.push(("retry-after".into(), "600".into()));
                                    }
                                    Ok(response)
                                }
                            };
                        }
                        return Ok(json_response(201, serde_json::json!({})));
                    }
                    return Ok(json_response(200, serde_json::json!([])));
                }
            }
            if url.ends_with("/access_tokens") {
                return Ok(json_response(
                    201,
                    serde_json::json!({
                        "token": "synthetic-token",
                        "expires_at": "2099-01-01T00:00:00Z"
                    }),
                ));
            }
            if url.ends_with("/app") {
                return Ok(json_response(
                    200,
                    serde_json::json!({
                        "id": 42,
                        "slug": "mergespan",
                        "login": "mergespan[bot]"
                    }),
                ));
            }
            if url.contains("/collaborators/") {
                return Ok(json_response(
                    200,
                    serde_json::json!({
                        "permission": "read",
                        "user": {"id": 9001}
                    }),
                ));
            }
            if url.ends_with("/repos/acme/demo") {
                return Ok(json_response(
                    200,
                    serde_json::json!({
                        "id": 123,
                        "full_name": "acme/demo",
                        "default_branch": "main"
                    }),
                ));
            }
            if url.ends_with("/branches/main") {
                return Ok(json_response(
                    200,
                    serde_json::json!({"name": "main", "commit": {"sha": sha}}),
                ));
            }
            if url.contains("/contents/") && url.ends_with("mergespan.toml") {
                return Ok(json_response(
                    200,
                    serde_json::json!({
                        "type": "file",
                        "encoding": "base64",
                        "content": "cmVxdWlyZWRfY2hlY2tzID0gWydidWlsZCddCnNhbWVfcmVwb19vbmx5ID0gdHJ1ZQo=",
                        "sha": "f".repeat(40),
                        "path": ".github/mergespan.toml",
                        "size": 51
                    }),
                ));
            }
            if url.ends_with("/pulls") {
                return Ok(json_response(
                    200,
                    serde_json::json!([{
                        "number": 7,
                        "state": "open",
                        "draft": false,
                        "merged": false,
                        "labels": [{"name": "queue"}],
                        "head": {
                            "sha": "b".repeat(40),
                            "ref": "topic",
                            "repo": {"id": 123, "full_name": "acme/demo"}
                        },
                        "base": {
                            "sha": sha,
                            "ref": "main",
                            "repo": {"id": 123, "full_name": "acme/demo"}
                        }
                    }]),
                ));
            }
            Ok(json_response(
                404,
                serde_json::json!({"message": "not found"}),
            ))
        }
    }

    struct SliceConnector {
        requests: Rc<RefCell<Vec<String>>>,
        budget: Rc<Budget>,
        failure: Option<Rc<FailureFixture>>,
    }

    impl Connector for SliceConnector {
        type Error = ();
        type Transport = Budgeted<SliceTransport>;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
            Ok(GitHubApi::new(
                Budgeted::new(
                    self.budget.clone(),
                    SliceTransport {
                        requests: self.requests.clone(),
                        failure: self.failure.clone(),
                    },
                ),
                SliceSigner,
            ))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            self.budget.retry_at()
        }
    }

    fn identity() -> Identity {
        Identity::from_hint(&hint()).unwrap()
    }

    fn store_with_snapshot(snapshot: Snapshot) -> SqlStore<Connection> {
        let store = SqlStore::open(Connection::open_in_memory().unwrap()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: serde_json::to_string(&snapshot).unwrap(),
                outbox: Vec::new(),
            })
            .unwrap();
        store
    }

    fn partial_store(identity: Identity) -> SqlStore<Connection> {
        store_with_snapshot(Snapshot::new(identity))
    }

    #[derive(Default)]
    struct ConfigFixture {
        idle: bool,
        complete_merge: bool,
        file_on_main: Cell<bool>,
        ready_label: bool,
        fail_rules_once: Cell<bool>,
        extra_rule: Cell<bool>,
        green_ci: Cell<bool>,
        branch: Cell<Option<char>>,
        rules_reads: Cell<usize>,
        scans: Cell<usize>,
        green_gates: Cell<usize>,
        puts: Cell<usize>,
        candidate_reads: Cell<usize>,
        merge_readbacks: Cell<usize>,
        cleanup_deletes: Cell<usize>,
        /// Prove and use the exact pull request head instead of building a
        /// candidate branch.
        reuse_green: bool,
        /// Drop the first merge PUT response after recording the request, so
        /// recovery must read the PR instead of repeating the PUT.
        reuse_lost_put: Cell<bool>,
        reuse_merge_writes: Cell<usize>,
        canonical_repo: Cell<Option<&'static str>>,
        on_merge_put: RefCell<Option<Box<dyn FnOnce()>>>,
        on_list_repositories: RefCell<Option<Box<dyn FnOnce()>>>,
        /// Actual repository default served by `GET /repos/acme/demo`.
        default_branch: Option<&'static str>,
        /// Branch the queue is bound to; defaults to `main`.
        base_branch: Option<&'static str>,
        /// Every request URL issued by the fixture.
        requests: RefCell<Vec<String>>,
        /// Captured squash PUT bodies.
        merge_puts: RefCell<Vec<serde_json::Value>>,
        status_post_response: Option<Cell<Option<u16>>>,
        status_writes: RefCell<Vec<(mergespan_github::api::Method, String)>>,
    }

    #[derive(Clone, Default)]
    struct ConfigTransport(Rc<ConfigFixture>);

    impl Connector for ConfigTransport {
        type Error = ();
        type Transport = Self;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self, SliceSigner>, ()> {
            Ok(GitHubApi::new(self.clone(), SliceSigner))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            0
        }
    }

    impl std::ops::Deref for ConfigTransport {
        type Target = ConfigFixture;

        fn deref(&self) -> &ConfigFixture {
            &self.0
        }
    }

    impl Transport for ConfigTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            use mergespan_github::api::Method;
            use serde_json::json;
            let (a, b, c, d, e) = (
                "a".repeat(40),
                "b".repeat(40),
                "c".repeat(40),
                "d".repeat(40),
                "e".repeat(40),
            );
            let url = request.url.split('?').next().unwrap();
            self.requests.borrow_mut().push(url.to_owned());
            let bound = self.base_branch.unwrap_or("main");
            let repo = self.canonical_repo.get().unwrap_or("acme/demo");
            let pull = |number, label| {
                json!({
                    "number": number, "state": "open", "labels": [{"name": label}],
                    "head": {"sha": b, "ref": "topic", "repo": {"id": 123, "full_name": repo}},
                    "base": {"sha": a, "ref": bound, "repo": {"id": 123, "full_name": repo}}
                })
            };
            let (status, body) = if url.ends_with("/app") {
                // Attribution is advisory and fails open. This fixture does not
                // model the bot identity, so the merge must proceed without a
                // custom body.
                (404, json!({"message": "Not Found"}))
            } else if url.ends_with("/access_tokens") {
                if self.canonical_repo.get().is_some() {
                    assert_eq!(
                        url,
                        "https://api.github.com/app/installations/456/access_tokens"
                    );
                    let body: serde_json::Value =
                        serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                    assert_eq!(body["repository_ids"], json!([123]));
                }
                (
                    201,
                    json!({"token": "synthetic-token", "expires_at": "2099-01-01T00:00:00Z"}),
                )
            } else if url.ends_with("/installation/repositories") {
                if let Some(run) = self.on_list_repositories.take() {
                    run();
                }
                (
                    200,
                    json!({"total_count": 1, "repositories": [{"id": 123, "full_name": repo}]}),
                )
            } else if url.ends_with(&format!("/repos/{repo}")) {
                (
                    200,
                    json!({"id": 1, "full_name": repo,
                    "default_branch": self.default_branch.unwrap_or("main")}),
                )
            } else if url.ends_with(&format!("/branches/{bound}")) && !url.contains("/rules/") {
                (
                    200,
                    json!({"name": "main", "commit": {"sha": if self.file_on_main.get() { &e } else { &a }}}),
                )
            } else if url.ends_with("/contents/.github/mergespan.toml") {
                if request.url.ends_with(&e) {
                    let content = if self.ready_label {
                        "cmVxdWlyZWRfY2hlY2tzPVsnY2knXQpzYW1lX3JlcG9fb25seT10cnVlCnF1ZXVlX2xhYmVsPSdyZWFkeScK"
                    } else {
                        "cmVxdWlyZWRfY2hlY2tzPVsnY2knXQpzYW1lX3JlcG9fb25seT10cnVlCg=="
                    };
                    (
                        200,
                        json!({"type": "file", "encoding": "base64", "content": content,
                        "path": ".github/mergespan.toml", "sha": d, "size": 42}),
                    )
                } else {
                    assert!(
                        request.url.ends_with(&a),
                        "config must be read at the exact base"
                    );
                    (404, json!({}))
                }
            } else if url.ends_with(&format!("/git/trees/{a}")) {
                (200, json!({"sha": a, "truncated": false, "tree": []}))
            } else if url.ends_with(&format!("/rules/branches/{bound}")) {
                self.rules_reads.set(self.rules_reads.get() + 1);
                if self.fail_rules_once.replace(false) {
                    (503, json!({}))
                } else {
                    let checks = if self.extra_rule.get() {
                        vec!["ci", "lint"]
                    } else {
                        vec!["ci"]
                    };
                    (
                        200,
                        json!([{"type": "required_status_checks", "parameters": {
                            "required_status_checks": checks.iter().map(|name| json!({"context": name, "integration_id": 15368})).collect::<Vec<_>>(),
                            "strict_required_status_checks_policy": false
                        }}]),
                    )
                }
            } else if url.ends_with("/pulls") {
                self.scans.set(self.scans.get() + 1);
                if self.ready_label {
                    (200, json!([pull(7, "queue"), pull(8, "ready")]))
                } else if self.idle || (self.complete_merge && self.puts.get() != 0) {
                    (200, json!([]))
                } else if self.file_on_main.get() {
                    (503, json!({}))
                } else {
                    (200, json!([pull(7, "queue")]))
                }
            } else if url.ends_with("/pulls/7") {
                let mut body = pull(7, "queue");
                if self.complete_merge && self.puts.get() != 0 {
                    body["state"] = json!("closed");
                    body["merged"] = json!(true);
                    body["merge_commit_sha"] = json!(e);
                }
                (200, body)
            } else if url.ends_with("/pulls/8") || url.ends_with("/pulls/9") {
                (404, json!({}))
            } else if url.ends_with("/branches/mergespan%2Fqueue%2F7") {
                match self.branch.get() {
                    Some(sha) => (
                        200,
                        json!({"name": "mergespan/queue/7", "commit": {"sha": sha.to_string().repeat(40)}}),
                    ),
                    None => (404, json!({})),
                }
            } else if url.ends_with("/git/refs") {
                assert_eq!(request.method, Method::Post);
                self.branch.set(Some('a'));
                (
                    201,
                    json!({"ref": "refs/heads/mergespan/queue/7", "object": {"sha": a}}),
                )
            } else if url.ends_with("/merges") {
                assert_eq!(self.branch.replace(Some('c')), Some('a'));
                (201, json!({"sha": c}))
            } else if url.contains("/compare/") {
                if self.reuse_green {
                    (
                        200,
                        json!({"status": "ahead", "ahead_by": 1, "behind_by": 0,
                        "total_commits": 1, "base_commit": {"sha": a},
                        "merge_base_commit": {"sha": a}}),
                    )
                } else {
                    // The default fixture models a diverged head, so the reuse
                    // proof falls back to the ordinary candidate path.
                    (
                        200,
                        json!({"status": "diverged", "ahead_by": 0, "behind_by": 1,
                        "base_commit": {"sha": a},
                        "merge_base_commit": {"sha": "f".repeat(40)}}),
                    )
                }
            } else if self.reuse_green && url.ends_with(&b) {
                (
                    200,
                    json!({"sha": b, "tree": {"sha": d}, "parents": [{"sha": a}]}),
                )
            } else if url.ends_with(&format!("/git/commits/{c}")) {
                (
                    200,
                    json!({"sha": c, "tree": {"sha": d}, "parents": [{"sha": a}, {"sha": b}]}),
                )
            } else if self.complete_merge && url.ends_with(&format!("/git/commits/{e}")) {
                assert_eq!(self.puts.get(), 1);
                self.merge_readbacks.set(self.merge_readbacks.get() + 1);
                (
                    200,
                    json!({"sha": e, "tree": {"sha": d}, "parents": [{"sha": a}]}),
                )
            } else if url.ends_with("/actions/runs") {
                self.candidate_reads.set(self.candidate_reads.get() + 1);
                if self.reuse_green {
                    let (status, conclusion) = if self.complete_merge && self.puts.get() != 0 {
                        ("in_progress", None)
                    } else {
                        ("completed", Some("success"))
                    };
                    (
                        200,
                        json!({"total_count": 1, "workflow_runs": [{"id": 10, "workflow_id": 100,
                        "check_suite_id": 20, "head_sha": b, "head_branch": "topic",
                        "event": "push", "status": status, "conclusion": conclusion, "run_attempt": 1}]}),
                    )
                } else if self.green_ci.get() || self.complete_merge {
                    let (status, conclusion) = if self.green_ci.get() {
                        ("completed", Some("success"))
                    } else {
                        ("in_progress", None)
                    };
                    (
                        200,
                        json!({"total_count": 1, "workflow_runs": [{"id": 10, "workflow_id": 100,
                        "check_suite_id": 20, "head_sha": c, "head_branch": "mergespan/queue/7",
                        "event": "push", "status": status, "conclusion": conclusion, "run_attempt": 1}]}),
                    )
                } else {
                    (200, json!({"total_count": 0, "workflow_runs": []}))
                }
            } else if url.ends_with("/actions/runs/10/attempts/1/jobs") {
                if self.reuse_green {
                    (
                        200,
                        json!({"total_count": 1, "jobs": [{"name": "ci", "run_id": 10,
                        "run_attempt": 1, "head_sha": b,
                        "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/7"}]}),
                    )
                } else {
                    (
                        200,
                        json!({"total_count": 1, "jobs": [{"name": "ci", "run_id": 10, "run_attempt": 1,
                        "head_sha": c, "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/3"}]}),
                    )
                }
            } else if url.ends_with(&format!("/commits/{c}/check-runs")) {
                let (status, conclusion) = if self.green_ci.get() || !self.complete_merge {
                    ("completed", Some("success"))
                } else {
                    ("in_progress", None)
                };
                (
                    200,
                    json!({"total_count": 1, "check_runs": [{"id": 3, "name": "ci", "head_sha": c,
                    "app": {"id": 15368}, "check_suite": {"id": 20}, "status": status, "conclusion": conclusion}]}),
                )
            } else if self.reuse_green && url.ends_with(&format!("/commits/{b}/check-runs")) {
                let conclusion = if self.complete_merge && self.puts.get() != 0 {
                    None
                } else {
                    Some("success")
                };
                (
                    200,
                    json!({"total_count": 1, "check_runs": [{"id": 7, "name": "ci", "head_sha": b,
                    "app": {"id": 15368}, "check_suite": {"id": 20},
                    "status": if conclusion.is_some() { "completed" } else { "in_progress" },
                    "conclusion": conclusion}]}),
                )
            } else if url.ends_with(&format!("/commits/{b}/check-runs")) {
                (200, json!({"total_count": 0, "check_runs": []}))
            } else if url.ends_with("/check-runs") || url.ends_with("/check-runs/99") {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body.unwrap()).unwrap();
                if body["conclusion"] == "success" {
                    self.green_gates.set(self.green_gates.get() + 1);
                }
                (
                    200,
                    json!({"id": 99, "name": "mergespan", "head_sha": b, "status": body["status"]}),
                )
            } else if url.ends_with("/pulls/7/merge") {
                assert_eq!(request.method, Method::Put);
                self.puts.set(self.puts.get() + 1);
                self.reuse_merge_writes
                    .set(self.reuse_merge_writes.get() + 1);
                if let Some(body) = request.body.as_deref() {
                    self.merge_puts
                        .borrow_mut()
                        .push(serde_json::from_slice(body).unwrap_or_default());
                }
                if let Some(run) = self.on_merge_put.take() {
                    run();
                }
                if self.reuse_lost_put.replace(false) {
                    return Err(TransportError::new("merge response lost"));
                }
                (200, json!({"merged": true, "sha": e, "message": "merged"}))
            } else if url.ends_with("/issues/7/comments") {
                match request.method {
                    Method::Get => (200, json!([])),
                    Method::Post => {
                        self.record_status_write(&request);
                        let status = if let Some(response) = &self.status_post_response {
                            std::future::poll_fn(|_| match response.get() {
                                Some(status) => std::task::Poll::Ready(status),
                                None => std::task::Poll::Pending,
                            })
                            .await
                        } else {
                            201
                        };
                        if status == 201 {
                            (201, json!({"id": 501, "body": "status"}))
                        } else {
                            (status, json!({"message": "status comment POST failed"}))
                        }
                    }
                    other => panic!("unexpected status comment method: {other:?}"),
                }
            } else if url.ends_with("/issues/comments/501") {
                assert_eq!(request.method, Method::Patch);
                self.record_status_write(&request);
                (200, json!({"id": 501, "body": "status"}))
            } else if url.ends_with("/git/refs/heads/mergespan/queue/7") {
                // A blocked/stale candidate is cleaned up normally. The
                // squash test still proves no PUT and no green gate ran.
                assert_eq!(request.method, Method::Delete);
                self.cleanup_deletes.set(self.cleanup_deletes.get() + 1);
                self.branch.set(None);
                (204, json!({}))
            } else if self.complete_merge && url.ends_with("/issues/7/labels/queue") {
                assert_eq!(request.method, Method::Delete);
                (200, json!([]))
            } else {
                panic!("unexpected request {:?} {}", request.method, request.url);
            };
            Ok(json_response(status, body))
        }
    }

    impl ConfigTransport {
        fn record_status_write(&self, request: &TransportRequest) {
            let body: serde_json::Value =
                serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            self.status_writes
                .borrow_mut()
                .push((request.method, body["body"].as_str().unwrap().to_owned()));
        }
    }

    fn config_store(source: ConfigSource) -> SqlStore<Connection> {
        let mut snapshot = Snapshot::new(identity());
        let queue =
            Coordinator::new_with_source("acme/demo", config(), Some("a".repeat(40)), source);
        snapshot.coordinator = Some(queue.state().clone());
        store_with_snapshot(snapshot)
    }

    fn config_slice(
        store: &SqlStore<Connection>,
        fixture: &Rc<ConfigFixture>,
        now: u64,
    ) -> crate::coordinator::CoordinatorState {
        let durable = Durable {
            store,
            gate: &Gate,
            alarm: &AlarmTarget,
        };
        platform::set_test_now(Some(now));
        let result = futures_lite_block_on(durable.run_slice(&ConfigTransport(fixture.clone())));
        platform::set_test_now(None);
        result.unwrap();
        durable.load().unwrap().unwrap().1.coordinator.unwrap()
    }

    #[test]
    fn reuse_only_merge_reaches_green_without_any_candidate_ref_write() {
        let store = config_store(ConfigSource::File);
        let fixture = Rc::new(ConfigFixture {
            reuse_green: true,
            complete_merge: true,
            ..Default::default()
        });
        let mut state = None;
        for slice in 0..30 {
            state = Some(config_slice(&store, &fixture, 2_000 + slice * 1_000));
            if fixture.puts.get() == 1
                && state
                    .as_ref()
                    .is_some_and(|state| state.core.active.is_none() && state.outbox.is_empty())
            {
                break;
            }
        }
        let _state = state.unwrap();
        assert_eq!(fixture.puts.get(), 1, "{:?}", fixture.requests.borrow());
        assert_eq!(fixture.merge_readbacks.get(), 1);
        let merged = store.load_state().unwrap().unwrap();
        let snapshot: crate::orchestration::Snapshot =
            serde_json::from_str(&merged.state_json).unwrap();
        let state = snapshot.coordinator.unwrap();
        assert!(state.core.active.is_none());
        assert!(state.core.pending_cleanup.is_empty());
        assert!(state.outbox.is_empty());
        assert!(
            fixture
                .requests
                .borrow()
                .iter()
                .all(|url| !url.contains("mergespan%2Fqueue%2F7")),
            "a reused PR head must never read or write a candidate ref: {:?}",
            fixture.requests.borrow()
        );
        assert!(fixture
            .requests
            .borrow()
            .iter()
            .any(|url| url.contains("/compare/")));
    }

    #[test]
    fn reuse_only_merge_restart_reads_merged_pr_instead_of_repeating_the_put() {
        let store = config_store(ConfigSource::File);
        let fixture = Rc::new(ConfigFixture {
            reuse_green: true,
            complete_merge: true,
            ..Default::default()
        });
        fixture.reuse_lost_put.set(true);
        for slice in 0..30 {
            config_slice(&store, &fixture, 2_000 + slice * 1_000);
            if fixture.reuse_merge_writes.get() == 1 {
                break;
            }
        }
        assert_eq!(fixture.reuse_merge_writes.get(), 1);
        let mut state = None;
        for slice in 0..10 {
            state = Some(config_slice(&store, &fixture, 40_000 + slice * 1_000));
            if state
                .as_ref()
                .is_some_and(|state| state.core.active.is_none() && state.outbox.is_empty())
            {
                break;
            }
        }
        assert_eq!(
            fixture.reuse_merge_writes.get(),
            1,
            "restart must reuse the merged readback instead of a second PUT: {:?}",
            fixture.requests.borrow()
        );
        let _state = state.unwrap();
        assert_eq!(fixture.merge_readbacks.get(), 1);
        let merged = store.load_state().unwrap().unwrap();
        let snapshot: crate::orchestration::Snapshot =
            serde_json::from_str(&merged.state_json).unwrap();
        let state = snapshot.coordinator.unwrap();
        assert!(state.core.active.is_none());
        assert!(state.core.pending_cleanup.is_empty());
        assert!(state.outbox.is_empty());
    }

    #[test]
    fn sqlite_write_budget_ignores_irrelevant_and_exact_pending_replays() {
        let store = config_store(ConfigSource::File);
        let alarm = TimedAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let start = store.backend().total_changes();
        let before = store.load_state().unwrap();
        futures_lite_block_on(durable.accept(identity(), "ignored", None, 2_000)).unwrap();
        futures_lite_block_on(durable.accept(
            identity(),
            "stale",
            Some(Signal::Checks("c".repeat(40))),
            3_000,
        ))
        .unwrap();
        assert_eq!(store.backend().total_changes() - start, 0);
        assert_eq!(store.load_state().unwrap(), before);
        assert_eq!(alarm.at.get(), None);
        futures_lite_block_on(durable.accept(identity(), "first", Some(Signal::Pull(7)), 4_000))
            .unwrap();
        let before = store.load_state().unwrap();
        let writes = store.backend().total_changes();
        let armed = alarm.at.get();
        futures_lite_block_on(durable.accept(identity(), "replay", Some(Signal::Pull(7)), 5_000))
            .unwrap();
        assert_eq!(store.backend().total_changes(), writes);
        assert_eq!(store.load_state().unwrap(), before);
        assert_eq!(alarm.at.get(), armed);
    }

    #[test]
    fn sqlite_write_budget_batches_idle_observations() {
        let store = config_store(ConfigSource::File);
        for pr in [8, 9] {
            futures_lite_block_on(
                Durable {
                    store: &store,
                    gate: &Gate,
                    alarm: &AlarmTarget,
                }
                .accept(identity(), &pr.to_string(), Some(Signal::Pull(pr)), 500),
            )
            .unwrap();
        }
        let fixture = Rc::new(ConfigFixture::default());
        let start = store.backend().total_changes();
        let state = config_slice(&store, &fixture, 2_000);
        // One settlement checkpoint. It writes the state row plus the single
        // `Enqueued` evidence row for PR 7 discovered by the scan; evidence
        // must never be suppressed to make a counter look smaller. The three
        // replay-safe reads (list, PR 8, PR 9) previously needed three
        // separate alarm checkpoints.
        let writes = store.backend().total_changes() - start;
        assert_eq!(
            writes, 2,
            "one read settlement checkpoint plus its evidence"
        );
        assert!(state.hints.is_empty(), "both authoritative reads settled");
        assert!(state.core.pull_requests.contains_key(&7));
        assert_eq!(fixture.scans.get(), 1);
    }

    #[test]
    fn sqlite_write_budget_clean_idle_full_rescan() {
        let store = config_store(ConfigSource::File);
        let alarm = TimedAlarm::default();
        let fixture = Rc::new(ConfigFixture {
            idle: true,
            ..Default::default()
        });
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        alarm.at.set(Some(1_000));
        for n in 0..8 {
            let at = alarm.at.get().unwrap();
            let start = store.backend().total_changes();
            alarm.fire(at);
            futures_lite_block_on(durable.run_slice(&ConfigTransport(fixture.clone()))).unwrap();
            let rows = store.backend().total_changes() - start;
            assert!(rows <= 1, "clean idle rescan used {rows} SQL rows");
            assert_eq!(fixture.scans.get(), n + 1);
            if n == 7 {
                assert_eq!(alarm.at.get(), Some(at + 1_800_000));
                eprintln!("stable idle rescan: {rows} SQLite rows");
            }
        }
        platform::set_test_now(None);
    }

    fn signed_event(event: &str, id: u64, mut payload: serde_json::Value) -> HintEnvelope {
        use mergespan_github::webhook::{verify_and_parse_webhook, webhook_signature_256};
        payload["repository"] = serde_json::json!({"id": 123, "full_name": "acme/demo", "name": "demo",
            "owner": {"login": "acme"}, "default_branch": "main", "private": true});
        payload["installation"] = serde_json::json!({"id": 456});
        let body = serde_json::to_vec(&payload).unwrap();
        let secret = b"synthetic-webhook-secret";
        let signature = webhook_signature_256(secret, &body).unwrap();
        HintEnvelope::from_webhook(
            verify_and_parse_webhook(
                secret,
                event,
                &format!("00000000-0000-4000-8000-{id:012}"),
                &signature,
                &body,
            )
            .unwrap(),
        )
        .unwrap()
    }

    fn signed_candidate_event(id: u64, sha: &str, green: bool) -> HintEnvelope {
        let (status, conclusion) = if green {
            ("completed", Some("success"))
        } else {
            ("in_progress", None)
        };
        let mut activity = serde_json::json!({"id": id, "name": "ci", "event": "push", "head_sha": sha, "status": status,
            "conclusion": conclusion, "head_branch": "mergespan/queue/7", "app": {"id": 15368}});
        let (event, action) = match id % 3 {
            0 => {
                activity["name"] = serde_json::json!("ci");
                ("check_run", if green { "completed" } else { "created" })
            }
            1 => ("check_suite", if green { "completed" } else { "requested" }),
            _ => {
                activity["workflow_id"] = serde_json::json!(100);
                (
                    "workflow_run",
                    if green { "completed" } else { "in_progress" },
                )
            }
        };
        signed_event(
            event,
            id,
            serde_json::json!({"action": action, (event): activity}),
        )
    }

    #[test]
    fn sqlite_write_budget_tag_to_merge_stays_within_sixty_rows() {
        use serde_json::json;
        let store = config_store(ConfigSource::File);
        let fixture = Rc::new(ConfigFixture {
            complete_merge: true,
            ..Default::default()
        });
        let alarm = TimedAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let start = store.backend().total_changes();
        let state = || durable.load().unwrap().unwrap().1.coordinator.unwrap();
        let fire = |at| {
            alarm.fire(at);
            futures_lite_block_on(durable.run_slice(&ConfigTransport(fixture.clone()))).unwrap();
        };
        let accept = |hint: &HintEnvelope, at| {
            platform::set_test_now(Some(at));
            assert_eq!(
                futures_lite_block_on(durable.accept_hint(
                    Identity::from_hint(hint).unwrap(),
                    hint,
                    at,
                    &ConfigTransport::default(),
                )),
                Ok(AcceptOutcome::Accepted)
            );
        };
        let tag = signed_event(
            "pull_request",
            99,
            json!({"action": "labeled", "number": 7,
            "sender": {"login": "alice"}, "label": {"name": "queue"},
            "pull_request": {"number": 7, "state": "open", "draft": false, "merged": false,
                "labels": [{"name": "queue"}], "head": {"sha": "b".repeat(40), "ref": "topic", "repo": {"id": 123}},
                "base": {"sha": "a".repeat(40), "ref": "main", "repo": {"id": 123}}}}),
        );
        accept(&tag, 1_000);
        let mut candidate_at = None;
        for _ in 0..20 {
            let at = alarm.at.get().unwrap();
            fire(at);
            if fixture.candidate_reads.get() > 0 {
                candidate_at = Some(at);
                break;
            }
        }
        let candidate_at = candidate_at.expect("candidate reached pending CI");
        let candidate = state().core.active.unwrap().candidate_sha.unwrap();
        assert_eq!(candidate, "c".repeat(40));
        for id in 1..=20 {
            let at = candidate_at + id * 90_000;
            while let Some(next) = alarm.at.get().filter(|next| *next <= at) {
                fire(next);
                assert_eq!(fixture.puts.get(), 0, "candidate is still pending");
            }
            let green = id == 20;
            fixture.green_ci.set(green);
            let hint = signed_candidate_event(id, &candidate, green);
            assert_eq!(
                Signal::from_hint(&hint),
                Some(Signal::Checks(candidate.clone()))
            );
            accept(&hint, at);
            let next = alarm.at.get().unwrap();
            assert!(next <= at + 1_000);
            if id == 1 {
                let before = store.load_state().unwrap();
                let writes = store.backend().total_changes();
                accept(&hint, at + 1);
                assert_eq!(store.backend().total_changes() - writes, 0);
                assert_eq!(store.load_state().unwrap(), before);
                assert_eq!(alarm.at.get(), Some(next));
            }
            let reads = fixture.candidate_reads.get();
            fire(next);
            assert!(
                fixture.candidate_reads.get() > reads,
                "matching event {id} must actually read candidate checks"
            );
            assert_eq!(fixture.puts.get(), 0, "observation is not a squash handoff");
        }
        for _ in 0..20 {
            if fixture.cleanup_deletes.get() == 1 && state().outbox.is_empty() {
                break;
            }
            fire(alarm.at.get().unwrap());
        }
        platform::set_test_now(None);
        let state = state();
        assert_eq!(
            fixture.green_gates.get(),
            2,
            "authorization and terminal check publication"
        );
        assert_eq!(fixture.puts.get(), 1);
        assert_eq!(fixture.merge_readbacks.get(), 1);
        assert_eq!(fixture.cleanup_deletes.get(), 1);
        assert_eq!(fixture.branch.get(), None);
        let merged = durable
            .events(&crate::events::EventQuery {
                kinds: vec!["merged".into()],
                ..Default::default()
            })
            .unwrap()
            .events;
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].result.as_deref(), Some("merged"));
        assert_eq!(merged[0].detail["merge_sha"], "e".repeat(40));
        assert!(state.core.active.is_none());
        assert!(state.core.pending_cleanup.is_empty());
        assert!(state.outbox.is_empty());
        let writes = store.backend().total_changes() - start;
        eprintln!(
            "measured tag -> confirmed merge and cleanup: {writes} SQLite rows, {} check reads, {} scans",
            fixture.candidate_reads.get(),
            fixture.scans.get()
        );
        assert!(
            writes <= 60,
            "tag -> merge write budget: measured {writes} SQLite rows, limit 60"
        );
    }

    #[test]
    fn cold_master_fixture_discovers_config_builds_verifies_squashes_and_cleans_up() {
        use serde_json::json;
        let store = partial_store(identity());
        let fixture = Rc::new(ConfigFixture {
            complete_merge: true,
            green_ci: Cell::new(true),
            default_branch: Some("master"),
            base_branch: Some("master"),
            ..Default::default()
        });
        let alarm = TimedAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let start = store.backend().total_changes();
        let state = || durable.load().unwrap().unwrap().1.coordinator.unwrap();

        // A signed queued pull request on a cold repository starts the queue.
        let tag = signed_event(
            "pull_request",
            77,
            json!({"action": "labeled", "number": 7,
            "sender": {"login": "alice"}, "label": {"name": "queue"},
            "pull_request": {"number": 7, "state": "open", "draft": false, "merged": false,
                "labels": [{"name": "queue"}], "head": {"sha": "b".repeat(40), "ref": "topic", "repo": {"id": 123}},
                "base": {"sha": "a".repeat(40), "ref": "master", "repo": {"id": 123}}}}),
        );
        assert_eq!(Signal::from_hint(&tag), Some(Signal::Pull(7)));
        platform::set_test_now(Some(1_000));
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(
                identity(),
                &tag,
                1_000,
                &ConfigTransport::default()
            )),
            Ok(AcceptOutcome::Accepted)
        );

        for _ in 0..120 {
            let Some(at) = alarm.at.get() else { break };
            platform::set_test_now(Some(at));
            futures_lite_block_on(durable.run_slice(&ConfigTransport(fixture.clone()))).unwrap();
            let current = state();
            if fixture.puts.get() == 1
                && fixture.cleanup_deletes.get() == 1
                && current.outbox.is_empty()
                && current.core.active.is_none()
            {
                break;
            }
        }
        platform::set_test_now(None);

        let state = state();
        assert_eq!(
            state.config.base, "master",
            "the cold queue bound the actual default branch"
        );
        assert_eq!(state.config_source, ConfigSource::Inferred);
        assert!(state.config.required_checks == vec!["ci".to_string()]);

        // The omitted config file was proven absent at the exact master head,
        // rules were read for master, and main was never used as a fallback.
        let requests = fixture.requests.borrow().clone();
        assert!(requests.iter().any(|url| url.ends_with("/repos/acme/demo")));
        assert!(requests
            .iter()
            .any(|url| url.ends_with("/branches/master") && !url.contains("/rules/")));
        assert!(requests
            .iter()
            .any(|url| url.ends_with("/rules/branches/master")));
        assert!(!requests.iter().any(|url| url.contains("/branches/main")));
        assert!(!requests
            .iter()
            .any(|url| url.contains("/rules/branches/main")));
        assert!(!requests
            .iter()
            .any(|url| url.ends_with("/contents/.github/mergespan.toml?ref=master")));

        // The candidate was built on master from A and B, its exact C check
        // was verified, and the squash PUT named head B.
        assert_eq!(
            fixture.green_gates.get(),
            2,
            "authorization and terminal check (active={:?}, outbox={})",
            state.core.active,
            state.outbox.len()
        );
        assert_eq!(fixture.puts.get(), 1);
        assert_eq!(fixture.merge_readbacks.get(), 1);
        assert_eq!(fixture.cleanup_deletes.get(), 1);
        assert_eq!(fixture.branch.get(), None);
        let merge_puts = fixture.merge_puts.borrow();
        assert_eq!(merge_puts.len(), 1);
        assert_eq!(merge_puts[0]["sha"], "b".repeat(40));
        assert_eq!(merge_puts[0]["merge_method"], "squash");

        let merged = durable
            .events(&crate::events::EventQuery {
                kinds: vec!["merged".into()],
                ..Default::default()
            })
            .unwrap()
            .events;
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].result.as_deref(), Some("merged"));
        assert_eq!(merged[0].detail["merge_sha"], "e".repeat(40));
        assert!(state.core.active.is_none());
        assert!(state.core.pending_cleanup.is_empty());
        assert!(state.outbox.is_empty());

        let writes = store.backend().total_changes() - start;
        eprintln!(
            "cold master fixture: {writes} SQLite rows, {} scans, {} candidate reads",
            fixture.scans.get(),
            fixture.candidate_reads.get()
        );
        assert!(
            writes <= 60,
            "cold master tag -> merge write budget: measured {writes} rows, limit 60"
        );
    }

    #[test]
    fn squash_tail_base_push_during_default_read_vetoes_durable_handoff() {
        run_squash_tail(1, 1, true, false);
    }

    #[test]
    fn squash_tail_budget_does_not_green_at_the_45_send_boundary() {
        run_squash_tail(20, 10, false, false);
    }

    #[test]
    fn squash_tail_budget_leaves_room_to_recreate_a_missing_revocation_check() {
        run_squash_tail(20, 6, false, false);
    }

    #[test]
    fn squash_tail_budget_with_room_merges_with_a_preexisting_reconcile() {
        run_squash_tail(20, 5, false, true);
    }

    fn run_squash_tail(job_pages: u32, check_pages: u32, race: bool, merges: bool) {
        use mergespan_core::CandidatePhase;
        use mergespan_github::api::Method;
        use serde_json::json;
        let store = config_store(ConfigSource::File);
        let alarm = TimedAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let fixture = Rc::new(ConfigFixture {
            complete_merge: true,
            green_ci: Cell::new(true),
            ..Default::default()
        });
        let fallback = ConfigTransport(fixture.clone());
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let tag = signed_event(
            "pull_request",
            101,
            json!({"action": "labeled", "number": 7,
            "sender": {"login": "alice"}, "label": {"name": "queue"},
            "pull_request": {"number": 7, "state": "open", "draft": false, "merged": false,
                "labels": [{"name": "queue"}], "head": {"sha": b, "ref": "topic", "repo": {"id": 123}},
                "base": {"sha": a, "ref": "main", "repo": {"id": 123}}}}),
        );
        let push = signed_event(
            "push",
            102,
            json!({"ref": "refs/heads/main", "before": a,
            "after": "f".repeat(40), "created": false, "deleted": false, "forced": false}),
        );
        let accept = |hint: &HintEnvelope, at| {
            assert_eq!(
                futures_lite_block_on(durable.accept_hint(
                    identity(),
                    hint,
                    at,
                    &ConfigTransport::default()
                )),
                Ok(AcceptOutcome::Accepted)
            );
        };
        let snapshot = || durable.load().unwrap().unwrap().1;
        platform::set_test_now(Some(1_000));
        accept(&tag, 1_000);
        for _ in 0..20 {
            if snapshot()
                .coordinator
                .unwrap()
                .core
                .active
                .is_some_and(|active| matches!(active.phase, CandidatePhase::PreparingMerge { .. }))
            {
                break;
            }
            alarm.fire(alarm.at.get().unwrap());
            futures_lite_block_on(durable.run_slice(&Scenario(
                &async |request: TransportRequest| {
                    if request.url.contains("/contents/.github/mergespan.toml") {
                        return explicit_squash_config();
                    }
                    fallback.send(request).await.unwrap()
                },
                Rc::default(),
            )))
            .unwrap();
        }
        let ready = snapshot().coordinator.unwrap();
        let active = ready.core.active.as_ref().unwrap();
        let generation = active.generation;
        let CandidatePhase::PreparingMerge { command_id } = &active.phase else {
            panic!("expected ready squash")
        };
        let command_id = *command_id;
        assert!(ready
            .session
            .check_runs
            .contains_key(&crate::queue_api::check_external_id(42, 7, generation, &b)));
        let now = alarm.at.get().unwrap();
        alarm.fire(now);
        if merges {
            accept(&push, now);
        }
        let calls = Cell::new(0);
        let gate = RefCell::new(Vec::new());
        let pushed = Cell::new(false);
        let job_reads = Cell::new(0);
        let check_reads = Cell::new(0);
        let connector = Scenario(
            &async |request: TransportRequest| {
                calls.set(calls.get() + 1);
                let (path, query) = request.url.split_once('?').unwrap_or((&request.url, ""));
                if path.ends_with("/contents/.github/mergespan.toml") {
                    assert_eq!(query, format!("ref={a}"));
                    return explicit_squash_config();
                }
                if path.ends_with("/actions/runs") {
                    return json_response(
                        200,
                        json!({"total_count": job_pages, "workflow_runs": (1..=job_pages).map(|id|
                    json!({"id": id, "workflow_id": id, "check_suite_id": id, "head_sha": c,
                    "head_branch": "mergespan/queue/7", "event": "push", "status": "completed",
                    "conclusion": "success", "run_attempt": 1})).collect::<Vec<_>>() }),
                    );
                }
                if path.ends_with("/attempts/1/jobs") {
                    job_reads.set(job_reads.get() + 1);
                    let id: u32 = path.split('/').rev().nth(3).unwrap().parse().unwrap();
                    let name = if id == 1 {
                        "ci".to_owned()
                    } else {
                        format!("extra-{id}")
                    };
                    return json_response(
                        200,
                        json!({"total_count": 1, "jobs": [{"name": name, "run_id": id,
                    "run_attempt": 1, "head_sha": c, "check_run_url": format!("https://api.github.com/repos/acme/demo/check-runs/{id}")}]}),
                    );
                }
                if path.ends_with(&format!("/commits/{c}/check-runs")) {
                    check_reads.set(check_reads.get() + 1);
                    let page = query
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("page="))
                        .map_or(1, |n| n.parse::<u32>().unwrap());
                    let name = if page == 1 {
                        "ci".to_owned()
                    } else {
                        format!("extra-{page}")
                    };
                    let mut response = json_response(
                        200,
                        json!({"total_count": check_pages, "check_runs": [{"id": page, "name": name,
                    "head_sha": c, "app": {"id": 15368}, "check_suite": {"id": page}, "status": "completed", "conclusion": "success"}]}),
                    );
                    if page < check_pages {
                        response.headers.push((
                            "Link".into(),
                            format!("<{path}?page={}>; rel=\"next\"", page + 1),
                        ));
                    }
                    return response;
                }
                if path.ends_with("/repos/acme/demo") && race && fixture.green_gates.get() != 0 {
                    assert!(!pushed.replace(true));
                    accept(&push, now);
                    let current = snapshot();
                    assert!(current.pending.contains(&Signal::Reconcile));
                    let state = current.coordinator.unwrap();
                    assert!(state.session.merges[&command_id].gate_may_be_green);
                    assert!(matches!(
                        state.core.active.unwrap().phase,
                        CandidatePhase::PreparingMerge { .. }
                    ));
                }
                if path.ends_with("/check-runs/99") {
                    assert_eq!(request.method, Method::Patch);
                    let body: serde_json::Value =
                        serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                    let conclusion = body["conclusion"].as_str().unwrap();
                    if race && conclusion == "failure" {
                        let state = snapshot().coordinator.unwrap();
                        assert_eq!(
                            state.outbox[&command_id].phase,
                            crate::coordinator::OutboxPhase::Reading
                        );
                    }
                    gate.borrow_mut().push(conclusion.to_owned());
                }
                fallback.send(request).await.unwrap()
            },
            Rc::default(),
        );
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        platform::set_test_now(None);
        let state = snapshot().coordinator.unwrap();
        assert_eq!(job_reads.get(), job_pages);
        assert_eq!(check_reads.get(), check_pages);
        assert!(calls.get() <= 45, "{} sends", calls.get());
        if merges {
            assert_eq!(fixture.puts.get(), 1);
            assert_eq!(fixture.merge_readbacks.get(), 1);
            assert!(state.core.active.is_none());
        } else {
            assert_eq!(fixture.puts.get(), 0);
            assert!(
                matches!(
                    state.core.active.unwrap().phase,
                    CandidatePhase::PreparingMerge { .. }
                ),
                "a locally vetoed handoff was never issued ({} sends)",
                calls.get()
            );
            assert!(!state.session.merges[&command_id].gate_may_be_green);
            let gate = gate.into_inner();
            if race {
                assert!(pushed.get());
                assert_eq!(gate, ["success", "failure"]);
                assert_eq!(
                    state.next_reconcile_at_ms, now,
                    "accepted push must remain due for reconcile"
                );
            } else {
                assert_eq!(
                    calls.get(),
                    11 + job_pages + check_pages,
                    "the advisory attribution read plus no sends into the unbudgeted tail"
                );
                assert!(
                    gate.is_empty(),
                    "insufficient request capacity must not green the gate"
                );
            }
        }
    }

    fn explicit_squash_config() -> TransportResponse {
        json_response(
            200,
            serde_json::json!({"type": "file", "encoding": "base64",
            "content": "cmVxdWlyZWRfY2hlY2tzPVsnY2knXQpzYW1lX3JlcG9fb25seT10cnVlCmJhc2U9J21haW4nCg==",
            "path": ".github/mergespan.toml", "sha": "d".repeat(40), "size": 52}),
        )
    }

    #[test]
    fn candidate_wake_survives_overlapping_alarm_and_stale_read() {
        for (earlier, rate_limited) in [(false, false), (true, false), (true, true)] {
            let store = config_store(ConfigSource::File);
            let fixture = Rc::new(ConfigFixture::default());
            let inner = ConfigTransport(fixture.clone());
            let alarm = TimedAlarm::default();
            let durable = Durable {
                store: &store,
                gate: &Gate,
                alarm: &alarm,
            };
            let accept_pull = |id, number, at| {
                futures_lite_block_on(durable.accept(
                    identity(),
                    id,
                    Some(Signal::Pull(number)),
                    at,
                ))
                .unwrap();
            };
            accept_pull("queue", 7, 1_000);
            for _ in 0..20 {
                alarm.fire(alarm.at.get().unwrap());
                futures_lite_block_on(durable.run_slice(&inner)).unwrap();
                if fixture.candidate_reads.get() > 0 {
                    break;
                }
            }
            let candidate = durable
                .load()
                .unwrap()
                .unwrap()
                .1
                .coordinator
                .unwrap()
                .core
                .active
                .unwrap()
                .candidate_sha
                .unwrap();
            // A status-comment retry may already hold an earlier alarm than the
            // generic three-second wake. Overlap that exact scheduled alarm so the
            // test exercises the same race regardless of which transition armed it.
            let at = alarm.at.get().unwrap();
            accept_pull("other-pr", 8, at - 1_000);
            alarm.fire(at);
            let raced = Cell::new(false);
            let connector = Scenario(
                &async |request: TransportRequest| {
                    if request.url.ends_with("/pulls/8") && !raced.replace(true) {
                        assert_eq!(alarm.at.get(), None, "reads do not pre-arm");
                        let checks = signed_candidate_event(1, &candidate, false);
                        durable
                            .accept_hint(identity(), &checks, at, &ConfigTransport::default())
                            .await
                            .unwrap();
                        alarm.fire(at + 1_000);
                        durable.backstop_overlap(at + 1_000).await.unwrap();
                        assert_eq!(alarm.at.get(), Some(at + 121_000));
                        if earlier {
                            // A real earlier wake remains pending, even when overdue.
                            alarm.arm(at + 1_000, true).await.unwrap();
                        }
                        platform::set_test_now(Some(at + 1_001));
                        if rate_limited {
                            let mut response = json_response(429, serde_json::json!({}));
                            response.headers.push(("Retry-After".into(), "600".into()));
                            return response;
                        }
                    }
                    inner.send(request).await.unwrap()
                },
                Rc::default(),
            );
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
            assert!(raced.get());
            let snapshot = durable.load().unwrap().unwrap().1;
            assert!(snapshot.pending.contains(&Signal::Checks(candidate)));
            let next = if rate_limited {
                assert_eq!(snapshot.retry_at, at + 601_001);
                snapshot.retry_at
            } else if earlier {
                at + 1_000
            } else {
                at + 2_001
            };
            assert_eq!(alarm.at.get(), Some(next));
            let reads = fixture.candidate_reads.get();
            // A status-comment display retry may run before the recovered
            // check observation. Keep waking the exact scheduled alarm until
            // the checks read happens, without changing the race itself.
            for _ in 0..10 {
                let Some(next) = alarm.at.get() else {
                    break;
                };
                alarm.fire(next);
                futures_lite_block_on(durable.run_slice(&inner)).unwrap();
                if fixture.candidate_reads.get() > reads {
                    break;
                }
            }
            assert!(
                fixture.candidate_reads.get() > reads,
                "the recovered wake actually observes checks"
            );
            platform::set_test_now(None);
        }
    }

    struct ConcurrentTransport {
        inner: ConfigTransport,
        store: Rc<SqlStore<Connection>>,
        fired: Rc<Cell<bool>>,
    }

    impl Transport for ConcurrentTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            let response = self.inner.send(request.clone()).await;
            if !self.fired.get() && request.url.split('?').next().unwrap().ends_with("/pulls/8") {
                self.fired.set(true);
                // A concurrent ingress commit lands while the read is in
                // flight. It bumps the generation and changes bytes without a
                // lifecycle change.
                let (revision, mut snapshot) = self
                    .store
                    .load_state()
                    .ok()
                    .flatten()
                    .and_then(|row| {
                        serde_json::from_str::<Snapshot>(&row.state_json)
                            .ok()
                            .map(|snapshot| (row.generation, snapshot))
                    })
                    .expect("stored snapshot");
                snapshot.retry_at = 777;
                self.store
                    .commit_state(InboundCommit {
                        delivery_id: "concurrent".into(),
                        received_at_ms: 1_999,
                        expected_generation: Some(revision),
                        new_generation: revision + 1,
                        state_json: serde_json::to_string(&snapshot).unwrap(),
                        outbox: Vec::new(),
                    })
                    .unwrap();
            }
            response
        }
    }

    struct ConcurrentConnector {
        fixture: Rc<ConfigFixture>,
        store: Rc<SqlStore<Connection>>,
        fired: Rc<Cell<bool>>,
    }

    impl Connector for ConcurrentConnector {
        type Error = ();
        type Transport = ConcurrentTransport;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, ()> {
            Ok(GitHubApi::new(
                ConcurrentTransport {
                    inner: ConfigTransport(self.fixture.clone()),
                    store: self.store.clone(),
                    fired: self.fired.clone(),
                },
                SliceSigner,
            ))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            0
        }
    }

    struct CrashingTransport {
        inner: ConfigTransport,
        crashed: Rc<Cell<bool>>,
    }

    impl Transport for CrashingTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            if !self.crashed.get() && request.url.split('?').next().unwrap().ends_with("/pulls/8") {
                self.crashed.set(true);
                panic!("simulated isolate crash during a replay-safe read");
            }
            self.inner.send(request).await
        }
    }

    struct CrashingConnector {
        fixture: Rc<ConfigFixture>,
        crashed: Rc<Cell<bool>>,
    }

    impl Connector for CrashingConnector {
        type Error = ();
        type Transport = CrashingTransport;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, ()> {
            Ok(GitHubApi::new(
                CrashingTransport {
                    inner: ConfigTransport(self.fixture.clone()),
                    crashed: self.crashed.clone(),
                },
                SliceSigner,
            ))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            0
        }
    }

    #[test]
    fn crash_during_a_read_leaves_no_checkpoint_and_the_next_slice_replays() {
        let store = config_store(ConfigSource::File);
        for pr in [8, 9] {
            futures_lite_block_on(
                Durable {
                    store: &store,
                    gate: &Gate,
                    alarm: &AlarmTarget,
                }
                .accept(identity(), &pr.to_string(), Some(Signal::Pull(pr)), 500),
            )
            .unwrap();
        }
        let fixture = Rc::new(ConfigFixture::default());
        let crashed = Rc::new(Cell::new(false));
        let before = store.load_state().unwrap();
        let writes = store.backend().total_changes();
        platform::set_test_now(Some(2_000));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            futures_lite_block_on(
                Durable {
                    store: &store,
                    gate: &Gate,
                    alarm: &AlarmTarget,
                }
                .run_slice(&CrashingConnector {
                    fixture: fixture.clone(),
                    crashed: crashed.clone(),
                }),
            )
        }));
        platform::set_test_now(None);
        assert!(result.is_err(), "the simulated crash must unwind");
        assert!(crashed.get());
        // No pre-inflight checkpoint was written for the read prefix.
        assert_eq!(store.load_state().unwrap(), before);
        assert_eq!(store.backend().total_changes(), writes);

        // A fresh slice replays the authoritative reads and settles once.
        let settled_before = store.backend().total_changes();
        platform::set_test_now(Some(2_000));
        let result = futures_lite_block_on(
            Durable {
                store: &store,
                gate: &Gate,
                alarm: &AlarmTarget,
            }
            .run_slice(&ConfigTransport(fixture.clone())),
        );
        platform::set_test_now(None);
        result.unwrap();
        let state = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        }
        .load()
        .unwrap()
        .unwrap()
        .1
        .coordinator
        .unwrap();
        assert!(state.hints.is_empty());
        assert!(store.backend().total_changes() > settled_before);
    }

    #[test]
    fn concurrent_ingress_during_a_read_discards_the_prefix_and_replays() {
        let store = Rc::new(config_store(ConfigSource::File));
        for pr in [8, 9] {
            futures_lite_block_on(
                Durable {
                    store: &store,
                    gate: &Gate,
                    alarm: &AlarmTarget,
                }
                .accept(identity(), &pr.to_string(), Some(Signal::Pull(pr)), 500),
            )
            .unwrap();
        }
        let fixture = Rc::new(ConfigFixture::default());
        let fired = Rc::new(Cell::new(false));
        platform::set_test_now(Some(2_000));
        let result = futures_lite_block_on(
            Durable {
                store: &store,
                gate: &Gate,
                alarm: &AlarmTarget,
            }
            .run_slice(&ConcurrentConnector {
                fixture: fixture.clone(),
                store: store.clone(),
                fired: fired.clone(),
            }),
        );
        platform::set_test_now(None);
        result.unwrap();
        assert!(fired.get());
        // The concurrent commit is the only write; the read prefix was not
        // settled over the newer revision.
        let bytes: Snapshot =
            serde_json::from_str(&store.load_state().unwrap().unwrap().state_json).unwrap();
        assert!(bytes.pending.contains(&Signal::Pull(8)));
        assert!(bytes.pending.contains(&Signal::Pull(9)));
        assert_eq!(bytes.retry_at, 777);
        assert!(bytes.coordinator.as_ref().unwrap().hints.is_empty());

        // A fresh slice replays the reads and settles once.
        platform::set_test_now(Some(2_000));
        let result = futures_lite_block_on(
            Durable {
                store: &store,
                gate: &Gate,
                alarm: &AlarmTarget,
            }
            .run_slice(&ConfigTransport(fixture.clone())),
        );
        platform::set_test_now(None);
        result.unwrap();
        let state = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        }
        .load()
        .unwrap()
        .unwrap()
        .1
        .coordinator
        .unwrap();
        assert!(state.hints.is_empty());
        assert_eq!(fixture.scans.get(), 1);
    }

    #[test]
    fn config_file_label_adoption_survives_list_settlement_and_restart() {
        let store = config_store(ConfigSource::Inferred);
        let fixture = Rc::new(ConfigFixture {
            file_on_main: Cell::new(true),
            ready_label: true,
            ..Default::default()
        });
        let updated = config_slice(&store, &fixture, 1_000);
        assert_eq!(updated.config_source, ConfigSource::File);
        assert_eq!(updated.config.queue_label, "ready");
        let listed = config_slice(&store, &fixture, 2_000);
        assert_eq!(fixture.scans.get(), 1);
        assert!(!listed.core.pull_requests.contains_key(&7));
        assert_eq!(listed.core.active.unwrap().pr, 8);
    }

    #[test]
    fn config_drift_during_create_settles_stale_and_applies_the_deferred_reload() {
        let store = config_store(ConfigSource::File);
        let fixture = Rc::new(ConfigFixture::default());
        let listed = config_slice(&store, &fixture, 1_000);
        assert_eq!(listed.core.active.unwrap().pr, 7);
        fixture.extra_rule.set(true);
        // The queue-front reuse proof is a replay-safe read; the candidate
        // effect that re-derives the configuration runs on the next slice.
        config_slice(&store, &fixture, 2_000);
        let mut settled = config_slice(&store, &fixture, 3_000);
        for now in (4_000..=12_000).step_by(1_000) {
            if settled.core.active.is_none() && settled.pending_config.is_none() {
                break;
            }
            settled = config_slice(&store, &fixture, now);
        }
        assert!(
            settled.blocked.is_none(),
            "ordinary drift must not hard-block the queue: {:?}",
            settled.blocked
        );
        assert!(settled.core.active.is_none());
        assert!(settled.pending_config.is_none());
        assert_eq!(settled.config.required_checks, ["ci", "lint"]);
        assert_eq!(settled.config_source, ConfigSource::Inferred);
        assert!(fixture.branch.get().is_none());
    }

    #[test]
    fn config_drift_after_inferred_candidate_creation_never_opens_the_gate_after_restart() {
        let store = config_store(ConfigSource::File);
        let fixture = Rc::new(ConfigFixture {
            fail_rules_once: Cell::new(true),
            ..Default::default()
        });
        config_slice(&store, &fixture, 1_000);
        config_slice(&store, &fixture, 2_000);
        // The queue-front reuse proof is a replay-safe read; its unproven
        // settlement schedules the ordinary candidate effect for the next
        // slice. A transient rules failure then blocks that create once it
        // executes. Run slices until the first rules read has happened.
        let mut attempted = None;
        for now in (3_000..=12_000).step_by(1_000) {
            attempted = Some(config_slice(&store, &fixture, now));
            if fixture.rules_reads.get() > 0 {
                break;
            }
        }
        let attempted = attempted.unwrap();
        assert_eq!(
            fixture.rules_reads.get(),
            1,
            "blocked: {:?}",
            attempted.blocked
        );
        assert!(
            fixture.branch.get().is_none(),
            "the transient rules read must precede ref creation"
        );
        let mut branch = fixture.branch.get();
        for now in (13_000..=40_000).step_by(1_000) {
            config_slice(&store, &fixture, now);
            branch = fixture.branch.get();
            if branch == Some('c') {
                break;
            }
        }
        assert_eq!(
            branch,
            Some('c'),
            "the inferred candidate must really be built"
        );
        fixture.file_on_main.set(true);
        let scans_before = fixture.scans.get();
        // Status-comment display work can precede the due fallback poll in
        // the selected queue. Keep waking within the same validation window
        // until the periodic scan actually reaches GitHub; the temporary base
        // has an equal-valued file and the PR list returns 503 before
        // observing any PR.
        let mut during_validation = config_slice(&store, &fixture, 196_000);
        for now in 197_000..=210_000 {
            if fixture.scans.get() > scans_before {
                break;
            }
            during_validation = config_slice(&store, &fixture, now);
        }
        assert!(fixture.scans.get() > scans_before);
        assert_eq!(
            during_validation
                .core
                .active
                .as_ref()
                .unwrap()
                .candidate_sha
                .as_deref(),
            Some("c".repeat(40).as_str())
        );
        fixture.file_on_main.set(false);
        fixture.extra_rule.set(true);
        fixture.green_ci.set(true);
        let reads_before = fixture.rules_reads.get();
        for now in (377_000..=400_000).step_by(1_000) {
            config_slice(&store, &fixture, now);
            if fixture.rules_reads.get() > reads_before {
                break;
            }
        }
        assert_eq!(fixture.green_gates.get(), 0);
        assert_eq!(fixture.puts.get(), 0);
        assert!(
            fixture.rules_reads.get() > reads_before,
            "the squash preflight must have refreshed the rules"
        );
        assert_eq!(during_validation.config_source, ConfigSource::Inferred);
    }

    fn hint() -> HintEnvelope {
        HintEnvelope {
            delivery_id: "seed".into(),
            event: "check_run".into(),
            action: None,
            repository_id: 123,
            repository_owner: "acme".into(),
            repository_name: "demo".into(),
            installation_id: 456,
            default_branch: None,
            data: HintData::CheckRun {
                id: 1,
                name: "ci".into(),
                head_sha: "c".repeat(40),
                status: "completed".into(),
                conclusion: Some("success".into()),
                external_id: None,
                app_id: Some(1538698),
                check_suite_id: None,
                pull_request_numbers: Vec::new(),
            },
        }
    }

    fn comment_hint(delivery_id: &str) -> HintEnvelope {
        HintEnvelope {
            delivery_id: delivery_id.into(),
            event: "issue_comment".into(),
            action: Some("created".into()),
            repository_id: 123,
            repository_owner: "acme".into(),
            repository_name: "demo".into(),
            installation_id: 456,
            default_branch: None,
            data: HintData::IssueComment {
                number: 42,
                comment_id: 99123,
                user_login: "alice".into(),
                user_id: 9001,
                mention: Some("mergespan".into()),
                command: "queue".into(),
            },
        }
    }

    fn comment_hint_id(delivery_id: &str, comment_id: u64) -> HintEnvelope {
        let mut hint = comment_hint(delivery_id);
        if let HintData::IssueComment {
            comment_id: current,
            ..
        } = &mut hint.data
        {
            *current = comment_id;
        }
        hint
    }

    fn config() -> mergespan_core::Config {
        mergespan_core::Config::from_toml(
            "required_checks=['ci']\nsame_repo_only=true\nbase='main'",
        )
        .unwrap()
    }

    fn seeded_store() -> SqlStore<Connection> {
        let store = SqlStore::open(Connection::open_in_memory().unwrap()).unwrap();
        let mut coordinator = Coordinator::new("acme/demo", config(), Some("cfg1".into()));
        coordinator.on_webhook_hint(1, WebhookHint::Reconcile);
        let snapshot = Snapshot {
            identity: Identity::from_hint(&hint()).unwrap(),
            coordinator: Some(coordinator.state().clone()),
            pending: Default::default(),
            retry_at: 0,
            failures: 0,
            bootstrap_panel_requests: Default::default(),
            dormant: false,
            dormant_reason: None,
            pending_installation: None,
            lifecycle_generation: 0,
            comment_probes: Default::default(),
            comment_probe: false,
            uninstalled_failures: 0,
            retention_deadline_ms: None,
            binding_verified: false,
            terminal_comments: Default::default(),
            spent_evidence: Default::default(),
            delivery_log: Default::default(),
            write_budget: Default::default(),
        };
        store
            .commit_inbound(InboundCommit {
                delivery_id: "seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: serde_json::to_string(&snapshot).unwrap(),
                outbox: Vec::new(),
            })
            .unwrap();
        store
    }

    fn panel(request_id: &str) -> PanelRequest {
        PanelRequest {
            request_id: request_id.into(),
            action: PanelAction::Reconcile,
            pr: None,
            actor: "alice".into(),
            permission: Permission::Write,
            acknowledged: false,
        }
    }

    #[test]
    fn panel_writes_the_command_and_event_in_one_checkpoint() {
        let store = seeded_store();
        let gate = Gate;
        let alarm = AlarmTarget;
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        platform::set_test_now(Some(500));
        let outcome = futures_lite_block_on(durable.panel(500, identity(), panel("req-1")));
        platform::set_test_now(None);
        assert!(matches!(outcome, Ok(PanelOutcome::Accepted(_))));

        // The event is durable and the alarm was armed for the label command.
        let page = durable
            .events(&crate::events::EventQuery::default())
            .unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].kind, "reconcile_requested");
        assert_eq!(page.events[0].source, "panel");
        assert_eq!(page.events[0].request_id.as_deref(), Some("req-1"));

        // Replaying the same request id is idempotent at the HTTP surface.
        let replay = futures_lite_block_on(durable.panel(501, identity(), panel("req-1")));
        assert!(matches!(
            replay,
            Ok(PanelOutcome::Accepted(ref accepted)) if accepted.duplicate
        ));
        assert_eq!(
            durable
                .events(&crate::events::EventQuery::default())
                .unwrap()
                .events
                .len(),
            1
        );

        let view = durable.state_view(Permission::Read, 502).unwrap().unwrap();
        assert_eq!(view.status, crate::read_model::Status::Idle);
        let diagnostics = durable.diagnostics(Permission::Read, 502).unwrap().unwrap();
        assert!(diagnostics.deliveries.is_empty());
        let budget = diagnostics.write_budget.expect("write budget folded");
        assert_eq!(budget.last_write_at_ms, Some(500));
        assert_eq!(budget.hours[&0].operations["panel"], 2);
    }

    #[test]
    fn reconcile_before_the_first_webhook_creates_the_checkpoint_and_requests_a_slice() {
        let store = SqlStore::open(Connection::open_in_memory().unwrap()).unwrap();
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let identity = Identity::from_parts(123, 456, "Acme", "Demo").unwrap();
        assert_eq!(
            futures_lite_block_on(durable.panel(500, identity.clone(), panel("req-x"))),
            Ok(PanelOutcome::Accepted(PanelAcceptance {
                request_id: "req-x".into(),
                duplicate: false,
                deferred: false,
            }))
        );

        let (generation, snapshot) = durable.load().unwrap().unwrap();
        assert_eq!(generation, 1);
        assert_eq!(snapshot.identity, identity);
        assert!(snapshot.coordinator.is_none());
        assert_eq!(snapshot.pending.len(), 1);
        assert!(snapshot.pending.contains(&Signal::Reconcile));
        assert_eq!(
            alarm.at_ms(),
            Some(1500),
            "the accepted reconcile must arm the next slice"
        );

        let page = durable
            .events(&crate::events::EventQuery::default())
            .unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].kind, "reconcile_requested");
        assert_eq!(page.events[0].source, "panel");
        assert_eq!(page.events[0].actor.as_deref(), Some("alice"));
        assert_eq!(page.events[0].request_id.as_deref(), Some("req-x"));

        // Reads never initialize a coordinator.
        assert!(durable.state_view(Permission::Read, 501).unwrap().is_none());
        assert!(durable.pr_timeline(7).unwrap().is_empty());
    }

    #[test]
    fn writes_other_than_reconcile_are_rejected_before_initialization() {
        let identity = identity();
        let actions = [
            PanelAction::Urgent,
            PanelAction::Dequeue,
            PanelAction::Resume,
            PanelAction::Enqueue { urgent: true },
            PanelAction::Pause {
                reason: "hold".into(),
            },
            PanelAction::Unpause,
            PanelAction::Freeze {
                reason: "freeze".into(),
            },
            PanelAction::Unfreeze,
        ];
        for partial in [false, true] {
            for action in &actions {
                let store = if partial {
                    partial_store(identity.clone())
                } else {
                    SqlStore::open(Connection::open_in_memory().unwrap()).unwrap()
                };
                let gate = Gate;
                let alarm = RecordingAlarm::default();
                let durable = Durable {
                    store: &store,
                    gate: &gate,
                    alarm: &alarm,
                };
                let mut request = panel("req-write");
                request.action = action.clone();
                request.pr = Some(7);
                if matches!(&request.action, PanelAction::Resume) {
                    request.permission = Permission::Admin;
                }
                assert_eq!(
                    futures_lite_block_on(durable.panel(500, identity.clone(), request)),
                    Ok(PanelOutcome::Rejected(PanelRejection::NotInitialized)),
                    "{action:?} partial={partial}"
                );
                if partial {
                    let (_, snapshot) = durable.load().unwrap().unwrap();
                    assert!(snapshot.coordinator.is_none());
                    assert!(snapshot.pending.is_empty());
                } else {
                    assert!(
                        durable.load().unwrap().is_none(),
                        "a rejected write must not create a snapshot"
                    );
                }
                assert!(durable
                    .events(&crate::events::EventQuery::default())
                    .unwrap()
                    .events
                    .is_empty());
                assert_eq!(alarm.at_ms(), None);
            }
        }
    }

    #[test]
    fn panel_refuses_a_snapshot_with_a_different_console_identity_before_mutation() {
        let identity = identity();
        for partial in [false, true] {
            for other in [
                Identity::from_parts(123, 999, "acme", "demo").unwrap(),
                Identity::from_parts(999, 456, "acme", "demo").unwrap(),
            ] {
                let store = if partial {
                    partial_store(identity.clone())
                } else {
                    seeded_store()
                };
                let gate = Gate;
                let alarm = RecordingAlarm::default();
                let durable = Durable {
                    store: &store,
                    gate: &gate,
                    alarm: &alarm,
                };
                let before = store.load_state().unwrap().unwrap();
                assert_eq!(
                    futures_lite_block_on(durable.panel(500, other, panel("req-mismatch"))),
                    Ok(PanelOutcome::Rejected(PanelRejection::IdentityMismatch)),
                    "partial={partial}"
                );
                let after = store.load_state().unwrap().unwrap();
                assert_eq!(after.generation, before.generation);
                assert_eq!(after.state_json, before.state_json);
                assert_eq!(alarm.at_ms(), None);
                assert!(durable
                    .events(&crate::events::EventQuery::default())
                    .unwrap()
                    .events
                    .is_empty());
            }
        }
    }

    #[test]
    fn panel_accepts_new_canonical_slug_without_renaming_the_checkpoint() {
        let store = seeded_store();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        };
        let grant = Identity::from_parts(123, 456, "acme", "renamed").unwrap();
        let mut read_only = panel("req-read-only");
        read_only.permission = Permission::Read;
        assert_eq!(
            futures_lite_block_on(durable.panel(500, grant.clone(), read_only)),
            Ok(PanelOutcome::Rejected(PanelRejection::PermissionDenied))
        );
        assert!(matches!(
            futures_lite_block_on(durable.panel(500, grant, panel("req-renamed"))),
            Ok(PanelOutcome::Accepted(_))
        ));
        let (_, snapshot) = durable.load().unwrap().unwrap();
        assert_eq!(snapshot.identity.repo(), "acme/demo");
        assert_eq!(snapshot.coordinator.unwrap().repo, "acme/demo");
    }

    fn renamed_hint() -> HintEnvelope {
        let mut hint = signed_event(
            "push",
            35,
            serde_json::json!({
                "ref": "refs/heads/main", "before": "a".repeat(40), "after": "d".repeat(40),
                "created": false, "deleted": false, "forced": false
            }),
        );
        hint.repository_name = "renamed".into();
        hint
    }

    #[test]
    fn verified_repository_rename_keeps_the_queue_and_does_not_revert_on_delayed_hints() {
        let store = seeded_store();
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let renamed = renamed_hint();
        let proposed = Identity::from_hint(&renamed).unwrap();
        let connector = ConfigTransport::default();
        for (repository_id, installation_id) in [(999, 456), (123, 999)] {
            let mut wrong = renamed.clone();
            wrong.repository_id = repository_id;
            wrong.installation_id = installation_id;
            assert_eq!(
                futures_lite_block_on(durable.accept_hint(
                    Identity::from_hint(&wrong).unwrap(),
                    &wrong,
                    500,
                    &connector
                )),
                Ok(AcceptOutcome::IdentityMismatch)
            );
        }
        assert!(connector.requests.borrow().is_empty());
        assert_eq!(alarm.at_ms(), None);
        let before = store.load_state().unwrap();
        connector.canonical_repo.set(Some("acme/other"));
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(proposed.clone(), &renamed, 500, &connector)),
            Ok(AcceptOutcome::SlugUnverified)
        );
        assert_eq!(store.load_state().unwrap(), before);
        assert_eq!(alarm.at_ms(), None);
        connector.canonical_repo.set(Some("acme/renamed"));
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(proposed.clone(), &renamed, 500, &connector)),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, snapshot) = durable.load().unwrap().unwrap();
        assert_eq!(snapshot.identity.repo(), "acme/renamed");
        assert_eq!(snapshot.coordinator.unwrap().repo, "acme/renamed");
        assert_eq!(alarm.at_ms(), Some(1500));
        assert_eq!(snapshot.delivery_log[0].delivery_id, renamed.delivery_id);
        let calls = connector.requests.borrow().len();
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(proposed, &renamed, 500, &connector)),
            Ok(AcceptOutcome::Accepted)
        );
        assert_eq!(
            connector.requests.borrow().len(),
            calls,
            "exact slug is a fast path"
        );
        let delayed = comment_hint("old-slug");
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(identity(), &delayed, 501, &connector)),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, snapshot) = durable.load().unwrap().unwrap();
        assert_eq!(snapshot.identity.repo(), "acme/renamed");
        assert!(!snapshot
            .pending
            .iter()
            .any(|signal| matches!(signal, Signal::Comment(_))));
        let events = durable
            .events(&crate::events::EventQuery::default())
            .unwrap()
            .events;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "repository_renamed");
        assert_eq!(events[0].detail["from"], "acme/demo");
        assert_eq!(events[0].detail["to"], "acme/renamed");
    }

    #[test]
    fn a_stale_initial_old_name_hint_is_replaced_by_the_current_installation() {
        let store = SqlStore::open(Connection::open_in_memory().unwrap()).unwrap();
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = ConfigTransport::default();

        // A first delivery for the numeric repository arrives with the old
        // name and the installation that no longer owns it. It can only
        // create an unverified provisional binding.
        let mut stale = signed_event(
            "push",
            36,
            serde_json::json!({
                "ref": "refs/heads/main", "before": "a".repeat(40), "after": "d".repeat(40),
                "created": false, "deleted": false, "forced": false
            }),
        );
        stale.repository_name = "old".into();
        stale.installation_id = 456;
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(
                Identity::from_hint(&stale).unwrap(),
                &stale,
                500,
                &connector
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, provisional) = durable.load().unwrap().unwrap();
        assert!(provisional.provisional_binding());
        assert_eq!(provisional.identity.repo(), "acme/old");
        assert_eq!(provisional.identity.installation(), 456);

        // The current, authoritative delivery names the new slug and the
        // replacement installation. Because nothing was verified yet, the
        // provisional identity must be replaced instead of rejecting the
        // numeric repository outright.
        let mut current = signed_event(
            "push",
            37,
            serde_json::json!({
                "ref": "refs/heads/main", "before": "a".repeat(40), "after": "d".repeat(40),
                "created": false, "deleted": false, "forced": false
            }),
        );
        current.repository_name = "demo".into();
        current.installation_id = 999;
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(
                Identity::from_hint(&current).unwrap(),
                &current,
                501,
                &connector
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, bootstrapped) = durable.load().unwrap().unwrap();
        assert!(bootstrapped.provisional_binding());
        assert_eq!(bootstrapped.identity.repo(), "acme/demo");
        assert_eq!(bootstrapped.identity.installation(), 999);
        let after_rebind = store.load_state().unwrap();
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(
                Identity::from_hint(&stale).unwrap(),
                &stale,
                502,
                &connector
            )),
            Ok(AcceptOutcome::Accepted)
        );
        assert_eq!(
            store.load_state().unwrap(),
            after_rebind,
            "the original delivery must not restore the old provisional binding"
        );
        assert!(
            connector.requests.borrow().is_empty(),
            "an unverified provisional binding must not need a GitHub round trip"
        );

        // An established binding still refuses a different numeric id and a
        // different name, so the bootstrap cannot overwrite real state.
        let established = seeded_store();
        let durable = Durable {
            store: &established,
            gate: &Gate,
            alarm: &alarm,
        };
        let mut different_name = renamed_hint();
        different_name.installation_id = 999;
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(
                Identity::from_hint(&different_name).unwrap(),
                &different_name,
                502,
                &connector
            )),
            Ok(AcceptOutcome::IdentityMismatch)
        );
        let (_, unchanged) = durable.load().unwrap().unwrap();
        assert_eq!(unchanged.identity.repo(), "acme/demo");
        assert_eq!(unchanged.identity.installation(), 456);

        let mut different_id = renamed_hint();
        different_id.repository_id = 999;
        different_id.installation_id = 999;
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(
                Identity::from_hint(&different_id).unwrap(),
                &different_id,
                503,
                &connector
            )),
            Ok(AcceptOutcome::IdentityMismatch)
        );
        let (_, unchanged) = durable.load().unwrap().unwrap();
        assert_eq!(unchanged.identity.id(), 123);
    }

    #[test]
    fn verified_repository_rename_fences_a_sent_squash_and_recovers_it_at_the_new_slug() {
        let store = Rc::new(config_store(ConfigSource::File));
        let alarm = Rc::new(TimedAlarm::default());
        let durable = Durable {
            store: &*store,
            gate: &Gate,
            alarm: &*alarm,
        };
        let connector = ConfigTransport(Rc::new(ConfigFixture {
            reuse_green: true,
            complete_merge: true,
            ..Default::default()
        }));
        let first_after_rename = Rc::new(Cell::new(None));
        connector.on_merge_put.replace(Some(Box::new({
            let (store, alarm, connector, first_after_rename) = (
                store.clone(),
                alarm.clone(),
                connector.clone(),
                first_after_rename.clone(),
            );
            move || {
                let durable = Durable {
                    store: &*store,
                    gate: &Gate,
                    alarm: &*alarm,
                };
                let (_, before) = durable.load().unwrap().unwrap();
                let hint = renamed_hint();
                connector.canonical_repo.set(Some("acme/renamed"));
                assert_eq!(
                    futures_lite_block_on(durable.accept_hint(
                        Identity::from_hint(&hint).unwrap(),
                        &hint,
                        platform::now_ms().unwrap(),
                        &connector,
                    )),
                    Ok(AcceptOutcome::Accepted)
                );
                let (_, after) = durable.load().unwrap().unwrap();
                let (before, after) = (before.coordinator.unwrap(), after.coordinator.unwrap());
                assert_eq!(
                    after.outbox, before.outbox,
                    "the in-flight send must not be reset"
                );
                assert_eq!(
                    after.session, before.session,
                    "keep the squash recovery intent"
                );
                assert_eq!(after.core.active, before.core.active);
                first_after_rename.set(Some(connector.requests.borrow().len()));
            }
        })));
        alarm.at.set(Some(2_000));
        for _ in 0..40 {
            alarm.fire(alarm.at.get().expect("queue has an armed wake"));
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
            let state = durable.load().unwrap().unwrap().1.coordinator.unwrap();
            if connector.merge_readbacks.get() != 0
                && state.core.active.is_none()
                && state.outbox.is_empty()
            {
                break;
            }
        }
        platform::set_test_now(None);
        assert_eq!(connector.puts.get(), 1);
        assert_eq!(connector.merge_readbacks.get(), 1);
        let requests = connector.requests.borrow();
        let after = &requests[first_after_rename.get().unwrap()..];
        assert!(after
            .iter()
            .any(|url| url.ends_with("/repos/acme/renamed/pulls/7")));
        assert!(
            after
                .iter()
                .filter(|url| url.contains("/repos/"))
                .all(|url| url.contains("/repos/acme/renamed/")
                    || url.ends_with("/repos/acme/renamed")),
            "{after:?}"
        );
        let (_, snapshot) = durable.load().unwrap().unwrap();
        let state = snapshot.coordinator.unwrap();
        assert_eq!(snapshot.identity.repo(), "acme/renamed");
        assert!(state.core.active.is_none() && state.outbox.is_empty());
    }

    #[test]
    fn verified_repository_rename_retries_if_checkpoint_changes_during_verification() {
        let store = Rc::new(seeded_store());
        let alarm = Rc::new(RecordingAlarm::default());
        let durable = Durable {
            store: &*store,
            gate: &Gate,
            alarm: &*alarm,
        };
        let connector = ConfigTransport::default();
        connector.canonical_repo.set(Some("acme/renamed"));
        connector.on_list_repositories.replace(Some(Box::new({
            let (store, alarm) = (store.clone(), alarm.clone());
            move || {
                let durable = Durable {
                    store: &*store,
                    gate: &Gate,
                    alarm: &*alarm,
                };
                assert_eq!(
                    futures_lite_block_on(durable.accept(
                        identity(),
                        "during-verification",
                        Some(Signal::Pull(9)),
                        501
                    )),
                    Ok(AcceptOutcome::Accepted)
                );
            }
        })));
        let hint = renamed_hint();
        let proposed = Identity::from_hint(&hint).unwrap();
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(proposed.clone(), &hint, 500, &connector)),
            Ok(AcceptOutcome::SlugUnverified)
        );
        let (_, snapshot) = durable.load().unwrap().unwrap();
        assert_eq!(snapshot.identity.repo(), "acme/demo");
        assert!(snapshot.pending.contains(&Signal::Pull(9)));
        assert_eq!(snapshot.delivery_log.len(), 1);
        assert!(durable
            .events(&crate::events::EventQuery::default())
            .unwrap()
            .events
            .is_empty());
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(proposed, &hint, 502, &connector)),
            Ok(AcceptOutcome::Accepted)
        );
        assert_eq!(
            durable.load().unwrap().unwrap().1.identity.repo(),
            "acme/renamed"
        );
    }

    #[test]
    fn verified_repository_rename_preserves_fork_rejection_and_observation_expiry() {
        use crate::coordinator::{ObservedPullRequest, OBSERVED_PULL_REQUEST_TTL_MS};
        let store = seeded_store();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        };
        let (revision, mut snapshot) = durable.load().unwrap().unwrap();
        let state = snapshot.coordinator.as_mut().unwrap();
        let now = OBSERVED_PULL_REQUEST_TTL_MS + 500;
        for (pr, head_repo, observed_at_ms) in [
            (7, "acme/demo", now),
            (8, "acme/renamed", now),
            (9, "acme/renamed", 1),
        ] {
            state.observed_pull_requests.insert(
                pr,
                ObservedPullRequest {
                    state: mergespan_core::PrState::Open,
                    draft: false,
                    base_ref: "main".into(),
                    base_repo_full_name: "acme/demo".into(),
                    head_repo_full_name: head_repo.into(),
                    observed_at_ms,
                    seq: 1,
                },
            );
        }
        durable.checkpoint(revision, &snapshot, now).unwrap();
        let connector = ConfigTransport::default();
        connector.canonical_repo.set(Some("acme/renamed"));
        let hint = renamed_hint();
        let proposed = Identity::from_hint(&hint).unwrap();
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(proposed.clone(), &hint, now, &connector)),
            Ok(AcceptOutcome::Accepted)
        );
        let enqueue = |pr| {
            futures_lite_block_on(durable.panel(
                now,
                proposed.clone(),
                PanelRequest {
                    pr: Some(pr),
                    action: PanelAction::Enqueue { urgent: false },
                    ..panel(&format!("enqueue-{pr}"))
                },
            ))
            .unwrap()
        };
        assert!(matches!(enqueue(7), PanelOutcome::Accepted(_)));
        assert_eq!(
            enqueue(8),
            PanelOutcome::Rejected(PanelRejection::ForkNotSupported)
        );
        assert!(
            matches!(enqueue(9), PanelOutcome::Accepted(_)),
            "an expired fork observation must defer to the fresh prewrite check"
        );
    }

    #[test]
    fn a_later_slice_initializes_the_coordinator_and_scans_queue_labels() {
        let store = partial_store(Identity::from_parts(123, 456, "acme", "demo").unwrap());
        let gate = Gate;
        let alarm = AlarmTarget;
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        assert!(matches!(
            futures_lite_block_on(durable.panel(500, identity(), panel("req-x"))),
            Ok(PanelOutcome::Accepted(_))
        ));

        let requests = Rc::new(RefCell::new(Vec::new()));
        let connector = SliceConnector {
            requests: requests.clone(),
            budget: Rc::new(Budget::default()),
            failure: None,
        };
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();

        let (_, snapshot) = durable.load().unwrap().unwrap();
        let state = snapshot
            .coordinator
            .expect("the next slice must initialize the coordinator");
        assert_eq!(state.config.base, "main");
        assert_eq!(
            state.config.required_checks,
            vec!["build".to_owned()],
            "the base-branch configuration must be loaded"
        );
        assert!(
            state.core.pull_requests.contains_key(&7),
            "the initialization slice must scan queue-labeled pull requests"
        );
        assert!(requests
            .borrow()
            .iter()
            .any(|url| { url.split('?').next().unwrap().ends_with("/pulls") }));
    }

    #[test]
    fn failed_check_notification_waits_for_durable_dequeue_effects() {
        use crate::coordinator::PullRequestFetch;
        use mergespan_core::{
            CheckConclusion, CheckObservation, CheckSource, CheckStatus, ChecksObservation,
            CommandOutcome, Event, HeadActor, PrState, PullRequestObservation,
        };

        let config = config();
        let started = 1_000;
        let deadline = started + config.timeout_ms();
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let mut queue = Coordinator::new("acme/demo", config, Some(a.clone()));
        queue.on_webhook_hint(started, WebhookHint::PullRequest { number: 7 });
        let work = queue.on_alarm(started).unwrap();
        queue
            .apply_work(
                started,
                work.key,
                WorkResult::PullRequest(PullRequestFetch::Found(PullRequestObservation {
                    number: 7,
                    state: PrState::Open,
                    draft: false,
                    base_ref: "main".into(),
                    base_repo_full_name: "acme/demo".into(),
                    head_repo_full_name: "acme/demo".into(),
                    head_sha: b.clone(),
                    base_sha: a.clone(),
                    labels: ["queue".into()].into(),
                    head_actor: HeadActor::External,
                    seq: work.seq,
                })),
            )
            .unwrap();
        loop {
            let work = queue.on_alarm(started).unwrap();
            let WorkOp::Command(command) = work.op else {
                panic!("unexpected work: {work:?}")
            };
            let outcome = match command.action {
                Action::CreateCandidate { .. } => {
                    CommandExecution::Settle(CommandOutcome::CandidateCreated {
                        base_sha: a.clone(),
                        candidate_sha: c.clone(),
                        candidate_tree_sha: "d".repeat(40),
                    })
                }
                Action::PublishCheckRun { .. } => {
                    CommandExecution::Settle(CommandOutcome::Completed)
                }
                Action::VerifyPullRequestHeadReuse { .. } => {
                    CommandExecution::Settle(CommandOutcome::PullRequestHeadReuseUnavailable)
                }
                Action::VerifyCandidateChecks { .. } => {
                    queue
                        .apply_work(
                            deadline - 1,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Event(
                                Event::ChecksObserved(ChecksObservation {
                                    pr: 7,
                                    generation: command.generation,
                                    candidate_sha: c.clone(),
                                    seq: work.seq,
                                    checks: vec![CheckObservation {
                                        name: "ci".into(),
                                        head_sha: c.clone(),
                                        source: CheckSource::GitHubActions,
                                        started_at_ms: 0,
                                        status: CheckStatus::Completed {
                                            conclusion: CheckConclusion::Failure,
                                        },
                                        details_url: Some("https://ci.example/candidate/3".into()),
                                    }],
                                }),
                            ))),
                        )
                        .unwrap();
                    break;
                }
                other => panic!("unexpected command: {other:?}"),
            };
            queue
                .apply_work(started, work.key, WorkResult::Command(Ok(outcome)))
                .unwrap();
        }
        let generation = queue.state().core.pull_requests[&7].generation;
        queue.session_mut().check_runs.insert(
            crate::queue_api::check_external_id(42, 7, generation, &b),
            99,
        );
        let mut snapshot = Snapshot::new(identity());
        snapshot.coordinator = Some(queue.state().clone());
        let events = queue.take_events();

        for base_status in [429, 200] {
            let store = Rc::new(store_with_snapshot(snapshot.clone()));
            let slice = Durable {
                store: &store,
                gate: &Gate,
                alarm: &AlarmTarget,
            };
            slice
                .checkpoint_events(1, &snapshot, &events, deadline - 1)
                .unwrap();
            let event = || {
                let result = slice
                    .events(&crate::events::EventQuery {
                        kinds: vec!["dequeued".into()],
                        ..Default::default()
                    })
                    .unwrap();
                assert_eq!(result.events.len(), 1);
                result.events.into_iter().next().unwrap()
            };
            let before = event();
            assert_eq!(before.detail["reason"], "check_failed");
            assert!(before.detail.get("base_check_failure").is_none());
            let id = before.id.parse().unwrap();
            let inspect = store.clone();
            let failure = Rc::new(FailureFixture {
                base_status,
                failed_generation: generation,
                cleanup_attempts: Cell::new(0),
                posted: RefCell::new(vec![]),
                patches: RefCell::new(vec![]),
                comment_response: Cell::new(None),
                before_post: Box::new(move |post| {
                    let durable = Durable {
                        store: &inspect,
                        gate: &Gate,
                        alarm: &AlarmTarget,
                    };
                    let snapshot = durable.load().unwrap().unwrap().1;
                    assert!(snapshot.coordinator.unwrap().outbox.values().any(|entry| {
                        matches!(&entry.command.action, Action::Comment { body, check_failure: None, .. }
                            if post.starts_with(body))
                    }), "final notification body must be durable before POST");
                    let detail = durable.event_by_id(id).unwrap().unwrap().detail;
                    if base_status == 200 {
                        assert_eq!(detail["base_check_failure"]["name"], "ci");
                        assert_eq!(detail["base_check_failure"]["base_sha"], "e".repeat(40));
                        assert_eq!(
                            detail["base_check_failure"]["details_url"],
                            "https://ci.example/base/20"
                        );
                    } else {
                        assert!(detail.get("base_check_failure").is_none());
                    }
                }),
            });
            let requests = Rc::new(RefCell::new(vec![]));
            let run = |time| {
                platform::set_test_now(Some(time));
                let connector = SliceConnector {
                    requests: requests.clone(),
                    budget: Rc::new(Budget::default()),
                    failure: Some(failure.clone()),
                };
                let result = futures_lite_block_on(slice.run_slice(&connector));
                platform::set_test_now(None);
                result.unwrap();
            };
            // Each slice restores from SQLite. First cleanup backs off past the next three slices.
            for time in deadline..deadline + 4 {
                run(time);
            }
            assert_eq!(failure.cleanup_attempts.get(), 1);
            // The batched read prefix may run the ordinary reconcile scan
            // (`/branches/main`); the failed-check notification comment must
            // still wait for the durable dequeue effects.
            assert!(!requests
                .borrow()
                .iter()
                .any(|url| url.ends_with("/comments")));
            let urls = requests.borrow();
            assert!(urls.iter().any(|url| url.ends_with("/check-runs/99")));
            assert!(urls
                .iter()
                .any(|url| url.ends_with("/issues/7/labels/queue")));
            drop(urls);

            // Walk the remaining slices one at a time. The notification may
            // only appear after the durable dequeue effects (cleanup, label
            // removal, failing check-run patch) have been issued. When an
            // active candidate is still present at issue time the comment
            // deliberately uses its checkpointed fallback body instead of an
            // extra advisory base-check read.
            let mut posted = false;
            for offset in 120_000..=140_000 {
                run(deadline + offset);
                if !failure.posted.borrow().is_empty() {
                    // The notification must not appear before every durable
                    // dequeue effect has been issued.
                    assert_eq!(failure.cleanup_attempts.get(), 2);
                    let urls = requests.borrow();
                    assert!(urls.iter().any(|url| url.ends_with("/check-runs/99")));
                    assert!(urls
                        .iter()
                        .any(|url| url.ends_with("/issues/7/labels/queue")));
                    drop(urls);
                    posted = true;
                    break;
                }
            }
            assert!(posted, "the failure notification must eventually post");
            assert_eq!(failure.cleanup_attempts.get(), 2);
            assert_eq!(failure.posted.borrow().len(), 1);
            let urls = requests.borrow();
            assert!(urls.iter().any(|url| url.ends_with("/check-runs/99")));
            assert!(urls
                .iter()
                .any(|url| url.ends_with("/issues/7/labels/queue")));
            let saw_base_evidence = urls
                .iter()
                .any(|url| url.contains("check_name=ci") && url.contains(&"e".repeat(40)));
            drop(urls);
            let state = slice.load().unwrap().unwrap().1.coordinator.unwrap();
            assert!(state
                .core
                .pull_requests
                .get(&7)
                .is_none_or(|pr| pr.unlabel_pending.is_none()));
            if base_status == 200 {
                let state = slice.load().unwrap().unwrap().1.coordinator.unwrap();
                let removal = state
                    .core
                    .status_evidence
                    .get(&7)
                    .and_then(|status| status.removal.as_ref())
                    .expect("removal evidence is retained");
                assert_eq!(removal.reason, mergespan_core::StatusReason::CheckFailed);
                assert_eq!(
                    removal
                        .base_check_failure
                        .as_ref()
                        .map(|evidence| evidence.base_sha.as_str()),
                    Some("e".repeat(40).as_str()),
                    "late base-failure evidence is persisted on the core status model"
                );
                let status_body = state
                    .outbox
                    .values()
                    .find_map(|entry| match &entry.command.action {
                        Action::Comment { body, .. }
                            if mergespan_core::parse_status_marker(body).is_some() =>
                        {
                            Some(body)
                        }
                        _ => None,
                    })
                    .expect("an enriched status comment is queued");
                let check = state.outbox.values().find(|entry| matches!(&entry.command.action,
                    Action::PublishCheckRun { summary, .. } if summary.contains("https://ci.example/base/20")
                )).expect("the exact failed check is queued for refresh");
                assert_eq!(check.command.generation, generation);
                let Action::PublishCheckRun {
                    head_sha,
                    state: check_state,
                    summary,
                    title,
                    details_url,
                    ..
                } = &check.command.action
                else {
                    unreachable!()
                };
                assert_eq!(head_sha, &b);
                assert_eq!(check_state, &mergespan_core::CheckState::Failure);
                assert_eq!(
                    details_url.as_deref(),
                    Some("https://ci.example/candidate/3")
                );
                assert!(status_body.contains(summary));
                assert_eq!(
                    title.as_deref(),
                    Some("Removed: required check `ci` failed")
                );
                // The base-refresh check is already queued with the exact evidence
                // above. At least the initial failed PATCH must have been applied by
                // the time the notification posted.
                assert!(!failure.patches.borrow().is_empty());
            }
            assert_eq!(
                slice.load().unwrap().unwrap().1.retry_at,
                0,
                "advisory 429 cannot stall later slices"
            );
            let after = event();
            assert_eq!(after.id, before.id, "enrich the existing fallback decision");
            let posted = failure.posted.borrow();
            assert_eq!(posted.len(), 1);
            let body = posted[0].split("\n\n<!--").next().unwrap();
            if base_status == 429 {
                assert_eq!(after.detail, before.detail);
                assert_eq!(
                    body,
                    "MergeSpan removed this pull request from the queue because a required check \
                    failed.\n\n- required check `ci` failed: https://ci.example/candidate/3\n\nFix the failure, then add the `queue` label again."
                );
            } else {
                assert!(
                    saw_base_evidence,
                    "the base-check evidence read must happen before the notification POST"
                );
                assert_eq!(
                    after.detail["base_check_failure"]["base_sha"],
                    "e".repeat(40)
                );
                assert_eq!(
                    after.detail["base_check_failure"]["details_url"],
                    "https://ci.example/base/20"
                );
                assert!(body.contains("also failed on [`main@"));
                assert!(
                    body.contains("Wait until `main` is fixed, then add the `queue` label again.")
                );
            }
        }
    }

    fn insert_status_work(snapshot: &mut Snapshot, id: u64, generation: u64) {
        use crate::coordinator::{OutboxEntry, OutboxPhase};
        use mergespan_core::{Command, StatusReason, StatusSnapshot, StatusState};

        let body = StatusSnapshot {
            pr: 7,
            state: StatusState::Queued,
            reason: StatusReason::Queued,
            head_sha: "b".repeat(40),
            candidate_sha: None,
            merge_sha: None,
            merge_verified: false,
            position: Some(1),
            urgent: false,
            wait_reason: None,
            checks: Vec::new(),
            failures: Vec::new(),
            check_failure: None,
            base_check_failure: None,
            reason_summary: None,
            next_action: None,
            hold: None,
            updated_at_ms: generation,
        }
        .comment_body();
        let state = snapshot.coordinator.as_mut().unwrap();
        state.next_reconcile_at_ms = u64::MAX;
        state.outbox.insert(
            id,
            OutboxEntry {
                command: Command {
                    id,
                    pr: 7,
                    generation,
                    action: Action::Comment {
                        body,
                        reply_to: None,
                        check_failure: None,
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
    }

    #[test]
    fn status_create_claim_survives_post_crash_and_display_expiry() {
        use crate::coordinator::{MAX_ATTEMPTS, STATUS_COMMAND_ID_BASE};
        use std::task::{Context, Poll, Waker};

        let id = STATUS_COMMAND_ID_BASE;
        let mut snapshot = Snapshot::new(identity());
        snapshot.coordinator = Some(
            Coordinator::new("acme/demo", config(), None)
                .state()
                .clone(),
        );
        insert_status_work(&mut snapshot, id, 1);
        let store = store_with_snapshot(snapshot);
        let slice = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        };
        let failure = Rc::new(FailureFixture::default());
        let connector = SliceConnector {
            requests: Rc::new(RefCell::new(vec![])),
            budget: Rc::new(Budget::default()),
            failure: Some(failure.clone()),
        };

        platform::set_test_now(Some(1_000));
        {
            let mut dispatched = std::pin::pin!(slice.run_slice(&connector));
            assert_eq!(
                dispatched
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            );
            assert_eq!(
                failure.posted.borrow().len(),
                1,
                "remote accepted the POST, but did not answer yet"
            );
        } // Drop the in-flight continuation before it can settle.
        platform::set_test_now(None);
        assert_eq!(
            slice
                .load()
                .unwrap()
                .unwrap()
                .1
                .coordinator
                .unwrap()
                .session
                .status_comments
                .get(&7)
                .and_then(|intent| intent.ambiguous_create),
            Some(id),
            "the create claim was on disk before the POST"
        );
        failure.comment_response.set(Some(201));
        for attempt in 1..=MAX_ATTEMPTS {
            platform::set_test_now(Some(u64::from(attempt) * 120_000));
            let result = futures_lite_block_on(slice.run_slice(&connector));
            platform::set_test_now(None);
            result.unwrap();
        }
        let (revision, mut snapshot) = slice.load().unwrap().unwrap();
        let state = snapshot.coordinator.as_ref().unwrap();
        assert!(!state.outbox.contains_key(&id));
        assert!(state.blocked.is_none());
        insert_status_work(&mut snapshot, id + 1, 2);
        slice.checkpoint(revision, &snapshot, 1_200_000).unwrap();
        platform::set_test_now(Some(1_200_000));
        let result = futures_lite_block_on(slice.run_slice(&connector));
        platform::set_test_now(None);
        result.unwrap();
        assert_eq!(
            failure.posted.borrow().len(),
            1,
            "empty reads must not duplicate the comment even in a new display command"
        );
    }

    #[test]
    fn definitive_status_create_rejection_allows_a_later_publication() {
        let id = crate::coordinator::STATUS_COMMAND_ID_BASE;
        let mut snapshot = Snapshot::new(identity());
        snapshot.coordinator = Some(
            Coordinator::new("acme/demo", config(), None)
                .state()
                .clone(),
        );
        insert_status_work(&mut snapshot, id, 1);
        let store = store_with_snapshot(snapshot);
        let slice = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        };
        let failure = Rc::new(FailureFixture::default());
        let run = |now, status| {
            failure.comment_response.set(Some(status));
            let connector = SliceConnector {
                requests: Rc::new(RefCell::new(vec![])),
                budget: Rc::new(Budget::default()),
                failure: Some(failure.clone()),
            };
            platform::set_test_now(Some(now));
            let result = futures_lite_block_on(slice.run_slice(&connector));
            platform::set_test_now(None);
            result.unwrap();
        };
        run(1_000, 429);
        let (_, snapshot) = slice.load().unwrap().unwrap();
        assert_eq!(
            snapshot.retry_at, 0,
            "a display-only POST must not back off the queue"
        );
        let state = snapshot.coordinator.as_ref().unwrap();
        assert!(state.outbox.contains_key(&id));
        assert_eq!(state.session.status_comments[&7].ambiguous_create, None);
        run(121_000, 422);
        let (revision, mut snapshot) = slice.load().unwrap().unwrap();
        let state = snapshot.coordinator.as_ref().unwrap();
        assert!(!state.outbox.contains_key(&id));
        assert!(state.blocked.is_none());
        insert_status_work(&mut snapshot, id + 1, 2);
        slice.checkpoint(revision, &snapshot, 122_000).unwrap();
        run(123_000, 201);
        assert_eq!(failure.posted.borrow().len(), 3);
        let state = slice.load().unwrap().unwrap().1.coordinator.unwrap();
        assert!(!state.outbox.contains_key(&(id + 1)));
    }

    #[test]
    fn bootstrap_reconcile_receipt_is_idempotent_before_and_after_initialization() {
        let store = SqlStore::open(Connection::open_in_memory().unwrap()).unwrap();
        let gate = Gate;
        let alarm = AlarmTarget;
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let identity = Identity::from_parts(123, 456, "acme", "demo").unwrap();

        assert_eq!(
            futures_lite_block_on(durable.panel(500, identity.clone(), panel("req-boot"))),
            Ok(PanelOutcome::Accepted(PanelAcceptance {
                request_id: "req-boot".into(),
                duplicate: false,
                deferred: false,
            }))
        );
        let (generation, _) = durable.load().unwrap().unwrap();
        assert_eq!(generation, 1);
        assert_eq!(
            durable
                .events(&crate::events::EventQuery::default())
                .unwrap()
                .events
                .len(),
            1
        );

        // A retry before the first slice must reuse the first receipt instead
        // of appending another audit event or checkpoint.
        assert_eq!(
            futures_lite_block_on(durable.panel(501, identity.clone(), panel("req-boot"))),
            Ok(PanelOutcome::Accepted(PanelAcceptance {
                request_id: "req-boot".into(),
                duplicate: true,
                deferred: false,
            }))
        );
        let (retry_generation, _) = durable.load().unwrap().unwrap();
        assert_eq!(retry_generation, generation);
        assert_eq!(
            durable
                .events(&crate::events::EventQuery::default())
                .unwrap()
                .events
                .len(),
            1
        );

        // The same id with a different action is an idempotency conflict even
        // while the coordinator does not exist yet.
        let mut conflicting = panel("req-boot");
        conflicting.action = PanelAction::Urgent;
        conflicting.pr = Some(7);
        assert_eq!(
            futures_lite_block_on(durable.panel(502, identity.clone(), conflicting)),
            Ok(PanelOutcome::Rejected(PanelRejection::IdempotencyConflict))
        );
        assert_eq!(durable.load().unwrap().unwrap().0, generation);
        assert_eq!(
            durable
                .events(&crate::events::EventQuery::default())
                .unwrap()
                .events
                .len(),
            1
        );

        // Initialization must carry the bootstrap receipt into the
        // coordinator's existing idempotency map.
        let requests = Rc::new(RefCell::new(Vec::new()));
        let connector = SliceConnector {
            requests,
            budget: Rc::new(Budget::default()),
            failure: None,
        };
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        let (initialized_generation, initialized) = durable.load().unwrap().unwrap();
        assert!(
            initialized.bootstrap_panel_requests.is_empty(),
            "the bootstrap receipt moved into the coordinator"
        );
        let coordinator = initialized
            .coordinator
            .as_ref()
            .expect("the slice must initialize the coordinator");
        let record = coordinator
            .panel_requests
            .get("req-boot")
            .expect("the bootstrap receipt must survive initialization");
        assert_eq!(record.action, "reconcile");
        assert_eq!(record.pr, None);
        assert_eq!(record.result, "accepted");
        let initialized_events = durable
            .events(&crate::events::EventQuery::default())
            .unwrap()
            .events
            .len();

        // The same replay after initialization must also be idempotent.
        assert_eq!(
            futures_lite_block_on(durable.panel(600, identity.clone(), panel("req-boot"))),
            Ok(PanelOutcome::Accepted(PanelAcceptance {
                request_id: "req-boot".into(),
                duplicate: true,
                deferred: false,
            }))
        );
        assert_eq!(
            store.load_state().unwrap().unwrap().generation,
            initialized_generation
        );
        assert_eq!(
            durable
                .events(&crate::events::EventQuery::default())
                .unwrap()
                .events
                .len(),
            initialized_events
        );

        // A reused id with another action remains a conflict after
        // initialization too.
        let mut conflicting = panel("req-boot");
        conflicting.action = PanelAction::Urgent;
        conflicting.pr = Some(7);
        assert_eq!(
            futures_lite_block_on(durable.panel(601, identity, conflicting)),
            Ok(PanelOutcome::Rejected(PanelRejection::IdempotencyConflict))
        );
        assert_eq!(
            store.load_state().unwrap().unwrap().generation,
            initialized_generation
        );
        assert_eq!(
            durable
                .events(&crate::events::EventQuery::default())
                .unwrap()
                .events
                .len(),
            initialized_events
        );
    }

    #[test]
    fn reconcile_bootstrap_preserves_pending_hints_and_failure_backoff() {
        let identity = identity();
        let mut snapshot = Snapshot::new(identity.clone());
        snapshot.pending.insert(Signal::Pull(7));
        snapshot.retry_at = 9_999;
        snapshot.failures = 3;
        let store = store_with_snapshot(snapshot.clone());
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        assert!(matches!(
            futures_lite_block_on(durable.panel(500, identity, panel("req-partial"))),
            Ok(PanelOutcome::Accepted(_))
        ));
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.pending.contains(&Signal::Pull(7)));
        assert!(after.pending.contains(&Signal::Reconcile));
        assert_eq!(after.pending.len(), snapshot.pending.len() + 1);
        assert_eq!(after.retry_at, snapshot.retry_at);
        assert_eq!(after.failures, snapshot.failures);
        assert_eq!(after.coordinator, None);
    }

    #[test]
    fn bootstrap_receipts_use_the_coordinator_bound_and_evict_the_oldest() {
        let store = SqlStore::open(Connection::open_in_memory().unwrap()).unwrap();
        let gate = Gate;
        let alarm = AlarmTarget;
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let identity = Identity::from_parts(123, 456, "acme", "demo").unwrap();
        let limit = crate::coordinator::MAX_PANEL_REQUESTS;
        for n in 0..=limit {
            let request = panel(&format!("req-{n}"));
            assert!(
                matches!(
                    futures_lite_block_on(durable.panel(
                        u64::try_from(n).unwrap() + 1,
                        identity.clone(),
                        request,
                    )),
                    Ok(PanelOutcome::Accepted(_))
                ),
                "request {n}"
            );
        }
        let (_, snapshot) = durable.load().unwrap().unwrap();
        assert_eq!(snapshot.bootstrap_panel_requests.len(), limit);
        assert!(!snapshot.bootstrap_panel_requests.contains_key("req-0"));
        assert!(snapshot
            .bootstrap_panel_requests
            .contains_key(&format!("req-{limit}")));
    }

    #[test]
    fn comment_delivery_is_claimed_once_by_comment_id() {
        let store = seeded_store();
        let identity = Identity::from_hint(&hint()).unwrap();
        let gate = Gate;
        let alarm = AlarmTarget;
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let first = futures_lite_block_on(durable.accept_hint(
            identity.clone(),
            &comment_hint("delivery-a"),
            10,
            &ConfigTransport::default(),
        ))
        .unwrap();
        assert_eq!(first, AcceptOutcome::Accepted);
        // A different webhook delivery ID for the same comment must not
        // enqueue a second execution.
        let replay = futures_lite_block_on(durable.accept_hint(
            identity,
            &comment_hint("delivery-b"),
            11,
            &ConfigTransport::default(),
        ))
        .unwrap();
        assert_eq!(replay, AcceptOutcome::Accepted);
        let (_, snapshot) = durable.load().unwrap().unwrap();
        let comments: Vec<_> = snapshot
            .pending
            .iter()
            .filter(|signal| matches!(signal, Signal::Comment(_)))
            .collect();
        assert_eq!(comments.len(), 1);
        assert!(matches!(
            comments[0],
            Signal::Comment(command) if command.comment_id == 99123
        ));
    }

    #[test]
    fn matching_candidate_checks_schedule_the_requested_observation_not_coalesce() {
        use crate::coordinator::coordinator_tests::create_and_reach_merge;
        use crate::coordinator::ActivePoll;

        let mut queue = Coordinator::new("acme/demo", config(), Some("a".repeat(40)));
        let _ = create_and_reach_merge(&mut queue, 100);
        let active = queue.state().core.active.as_ref().unwrap().clone();
        let candidate = active.candidate_sha.clone().unwrap();
        let generation = active.generation;
        let mut state = queue.state().clone();
        // A stored poll deadline is not proof that an actual wake is armed.
        state.active_poll = Some(ActivePoll {
            generation,
            attempts: 0,
            next_at_ms: 5_000,
            in_flight: false,
            last_error: None,
        });
        let mut snapshot = Snapshot::new(identity());
        snapshot.coordinator = Some(state);
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let writes = store.backend().total_changes();
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "matching",
                Some(Signal::Checks(candidate.clone())),
                1_000,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        // The hint is durable and its actual observation is scheduled by this
        // accepted wake, regardless of the old stored poll deadline.
        assert!(store.backend().total_changes() > writes);
        assert!(durable
            .load()
            .unwrap()
            .unwrap()
            .1
            .pending
            .contains(&Signal::Checks(candidate)));
        assert_eq!(alarm.at_ms(), Some(2_000));
    }

    #[test]
    fn nonmatching_checks_do_not_accelerate_a_far_idle_reconcile() {
        let mut snapshot = Snapshot::new(identity());
        let mut coordinator = Coordinator::new("acme/demo", config(), Some("a".repeat(40)));
        coordinator.on_webhook_hint(1, WebhookHint::Reconcile);
        let mut state = coordinator.state().clone();
        state.next_reconcile_at_ms = 1_800_000;
        snapshot.coordinator = Some(state);
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let before = store.load_state().unwrap();
        let writes = store.backend().total_changes();
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "advisory",
                Some(Signal::Checks("f".repeat(40))),
                1_000,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        assert_eq!(store.backend().total_changes(), writes);
        assert_eq!(store.load_state().unwrap(), before);
        assert_eq!(alarm.at_ms(), None);
    }

    #[test]
    fn spent_removal_uuid_survives_restore_and_does_not_stop_new_deliveries() {
        crate::platform::set_test_now(Some(500));
        let store = store_with_snapshot(dormant_snapshot(true));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "removal-old",
                Some(Signal::Removal { installation: 456 }),
                500,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let after = durable.load().unwrap().unwrap().1;
        assert!(after.dormant);
        assert!(after.spent_evidence.contains("removal:removal-old"));

        // A same-install restored queue is woken by fresh work.
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "fresh-label",
                Some(label_signal("queue")),
                600,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let awake = durable.load().unwrap().unwrap().1;
        assert!(
            awake.dormant,
            "a fresh delivery is evidence, not proof that access returned"
        );
        assert_eq!(
            awake.retention_deadline_ms,
            Some(500 + crate::orchestration::RETENTION_WINDOW_MS)
        );

        // The old removal UUID is spent: replaying it must not put the
        // retained queue back to sleep or write again.
        let writes = store.backend().total_changes();
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "removal-old",
                Some(Signal::Removal { installation: 456 }),
                700,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        assert_eq!(store.backend().total_changes(), writes);
        assert!(
            durable.load().unwrap().unwrap().1.dormant,
            "the spent replay changed nothing, including dormancy"
        );

        // A fresh removal delivery for the same installation still sleeps it.
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "removal-new",
                Some(Signal::Removal { installation: 456 }),
                800,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        assert!(durable.load().unwrap().unwrap().1.dormant);
        crate::platform::set_test_now(None);
    }

    #[test]
    fn spent_label_uuid_does_not_overwrite_fresh_actor_evidence() {
        let store = seeded_store();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        };
        let alice = Signal::PullLabel {
            number: 7,
            activity: LabelActivity {
                login: Some("alice".into()),
                added: true,
                head_sha: "b".repeat(40),
                label: Some("queue".into()),
            },
        };
        assert_eq!(
            futures_lite_block_on(durable.accept(identity(), "alice-1", Some(alice.clone()), 10)),
            Ok(AcceptOutcome::Accepted)
        );
        let writes = store.backend().total_changes();
        let before = store.load_state().unwrap();
        // Replaying Alice's exact delivery UUID is spent evidence; it must not
        // overwrite a later actor attribution.
        assert_eq!(
            futures_lite_block_on(durable.accept(identity(), "alice-1", Some(alice), 11)),
            Ok(AcceptOutcome::Accepted)
        );
        assert_eq!(store.backend().total_changes(), writes);
        assert_eq!(store.load_state().unwrap(), before);

        // A fresh Bob delivery for the same head/label is independent
        // authority and is accepted normally.
        let bob = Signal::PullLabel {
            number: 7,
            activity: LabelActivity {
                login: Some("bob".into()),
                added: true,
                head_sha: "b".repeat(40),
                label: Some("queue".into()),
            },
        };
        assert_eq!(
            futures_lite_block_on(durable.accept(identity(), "bob-1", Some(bob), 12)),
            Ok(AcceptOutcome::Accepted)
        );
        let after = durable.load().unwrap().unwrap().1;
        assert!(after.spent_evidence.contains("label:bob-1"));
    }

    #[test]
    fn terminal_comment_id_survives_restart_and_replay_is_zero_write() {
        let store = seeded_store();
        let identity = Identity::from_hint(&comment_hint("c1")).unwrap();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        };
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(
                identity.clone(),
                &comment_hint("c1"),
                10,
                &ConfigTransport::default()
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let connector = SliceConnector {
            requests: Rc::new(RefCell::new(Vec::new())),
            budget: Rc::new(Budget::default()),
            failure: None,
        };
        platform::set_test_now(Some(20));
        let result = futures_lite_block_on(durable.run_slice(&connector));
        platform::set_test_now(None);
        result.unwrap();

        // A read-only authorization denial is a terminal disposition. The
        // exact numeric comment ID and the reply intent settle atomically.
        let (_, snapshot) = durable.load().unwrap().unwrap();
        assert!(snapshot.terminal_comments.contains(&99123));
        assert!(!snapshot
            .coordinator
            .as_ref()
            .unwrap()
            .pending_comments
            .contains_key(&99123));
        assert!(
            snapshot
                .coordinator
                .as_ref()
                .unwrap()
                .outbox
                .values()
                .any(|entry| matches!(
                    entry.command.action,
                    Action::Comment { .. } | Action::React { .. }
                )),
            "the denial reply must be a durable effect intent"
        );

        // Restart: a fresh driver over the same SQLite state. A replay with a
        // new webhook delivery UUID is recognized by the terminal ID and
        // changes neither bytes nor rows.
        let writes = store.backend().total_changes();
        let before = store.load_state().unwrap();
        let restarted = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        };
        assert_eq!(
            futures_lite_block_on(restarted.accept_hint(
                identity,
                &comment_hint_id("c2", 99123),
                30,
                &ConfigTransport::default(),
            )),
            Ok(AcceptOutcome::Accepted)
        );
        assert_eq!(store.backend().total_changes(), writes);
        assert_eq!(store.load_state().unwrap(), before);
    }

    #[test]
    fn comment_label_intents_follow_durable_panel_admission_across_backoff() {
        use crate::coordinator::{AppIdentity, CommentWork, PullRequestFetch};
        use mergespan_core::{PrState, PullRequestObservation};

        for (buffered, panel_first, permission, comment_allowed) in [
            (false, false, Permission::Write, true),
            (true, false, Permission::Write, true),
            (false, true, Permission::Write, true),
            (false, false, Permission::Read, true),
            (false, true, Permission::Write, false),
        ] {
            let store = seeded_store();
            let durable = Durable {
                store: &store,
                gate: &Gate,
                alarm: &AlarmTarget,
            };
            let (revision, mut snapshot) = durable.load().unwrap().unwrap();
            let mut queue = Coordinator::from_state(snapshot.coordinator.take().unwrap()).unwrap();
            let mut observation = PullRequestObservation {
                number: 42,
                state: PrState::Open,
                draft: false,
                base_ref: "main".into(),
                base_repo_full_name: "acme/demo".into(),
                head_repo_full_name: "acme/demo".into(),
                head_sha: "head".into(),
                base_sha: "base".into(),
                labels: [queue.state().config.queue_label.clone()].into(),
                head_actor: mergespan_core::HeadActor::External,
                seq: 1,
            };
            queue.on_webhook_hint(1, WebhookHint::PullRequest { number: 42 });
            queue
                .apply_work(
                    1,
                    WorkKey::Hint(42),
                    WorkResult::PullRequest(PullRequestFetch::Found(observation.clone())),
                )
                .unwrap();
            snapshot.coordinator = Some(queue.state().clone());
            durable.checkpoint(revision, &snapshot, 1).unwrap();

            let mut hint = comment_hint("old-urgent");
            let HintData::IssueComment { command, .. } = &mut hint.data else {
                unreachable!()
            };
            *command = "urgent".into();
            let admit_comment = || {
                assert_eq!(
                    futures_lite_block_on(durable.accept_hint(
                        snapshot.identity.clone(),
                        &hint,
                        10,
                        &ConfigTransport::default(),
                    )),
                    Ok(AcceptOutcome::Accepted)
                );
            };
            if !panel_first {
                admit_comment();
            }
            let comment = WorkKey::Comment(99123);
            let retry_at = if !panel_first && !buffered {
                let (revision, mut snapshot) = durable.load().unwrap().unwrap();
                let mut queue =
                    Coordinator::from_state(snapshot.coordinator.take().unwrap()).unwrap();
                snapshot.apply_signals(&mut queue, 10);
                queue
                    .apply_work(
                        10,
                        comment,
                        WorkResult::Comment(Ok(CommentWork::PermissionUnavailable)),
                    )
                    .unwrap();
                let retry_at = queue.state().pending_comments[&99123].next_attempt_at_ms;
                assert!(retry_at > 10);
                snapshot.coordinator = Some(queue.state().clone());
                durable.checkpoint(revision, &snapshot, 10).unwrap();
                retry_at
            } else {
                10_000
            };
            let mut request = panel("dequeue");
            request.action = PanelAction::Dequeue;
            request.pr = Some(42);
            request.permission = permission;
            let outcome = futures_lite_block_on(durable.panel(10, identity(), request)).unwrap();
            assert_eq!(
                matches!(outcome, PanelOutcome::Accepted(_)),
                permission == Permission::Write
            );
            if panel_first {
                admit_comment();
            }

            // Reload the SQLite checkpoint and cross the permission backoff.
            let (_, mut snapshot) = durable.load().unwrap().unwrap();
            let mut queue = Coordinator::from_state(snapshot.coordinator.take().unwrap()).unwrap();
            snapshot.apply_signals(&mut queue, retry_at);
            observation.seq = queue.state().next_seq + 1;
            queue
                .apply_work(
                    retry_at,
                    comment,
                    WorkResult::Comment(Ok(if comment_allowed {
                        CommentWork::Read {
                            app: AppIdentity {
                                id: 1,
                                slug: "mergespan".into(),
                                login: "mergespan[bot]".into(),
                            },
                            pull: Box::new(PullRequestFetch::Found(observation)),
                        }
                    } else {
                        CommentWork::Denied {
                            app: AppIdentity {
                                id: 1,
                                slug: "mergespan".into(),
                                login: "mergespan[bot]".into(),
                            },
                            fresh: true,
                        }
                    })),
                )
                .unwrap();
            let add = comment_allowed && (panel_first || permission == Permission::Read);
            let actions = queue
                .state()
                .outbox
                .values()
                .map(|entry| &entry.command.action)
                .collect::<Vec<_>>();
            assert_eq!(
                actions
                    .iter()
                    .filter(|action| matches!(action, Action::AddLabels { .. }))
                    .count(),
                usize::from(add),
                "{buffered:?} {panel_first:?} {permission:?}"
            );
            assert_eq!(
                actions
                    .iter()
                    .filter(|action| matches!(action, Action::RemoveLabel { .. }))
                    .count(),
                if add { 0 } else { 2 }
            );
        }
    }

    #[test]
    fn comment_capacity_rejects_before_the_durable_receipt() {
        use crate::coordinator::CommentCommand;
        let store = seeded_store();
        let gate = Gate;
        let alarm = AlarmTarget;
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let (revision, mut snapshot) = durable.load().unwrap().unwrap();
        let half = (MAX_PENDING_COMMENTS / 2) as u64;
        for id in 1..=half {
            snapshot.pending.insert(Signal::Comment(CommentCommand {
                comment_id: id,
                number: 42,
                login: "alice".into(),
                user_id: 9001,
                mention: "mergespan".into(),
                command: "help".into(),
            }));
        }
        let coordinator = snapshot.coordinator.as_mut().unwrap();
        for id in 1000..(1000 + half) {
            coordinator.pending_comments.insert(
                id,
                crate::coordinator::PendingComment {
                    command: CommentCommand {
                        comment_id: id,
                        number: 42,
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
        }
        durable.checkpoint(revision, &snapshot, 5).unwrap();
        let identity = Identity::from_hint(&hint()).unwrap();
        let outcome = futures_lite_block_on(durable.accept_hint(
            identity.clone(),
            &comment_hint_id("delivery-overflow", 999),
            10,
            &ConfigTransport::default(),
        ))
        .unwrap();
        assert_eq!(outcome, AcceptOutcome::Busy);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(
            after
                .pending
                .iter()
                .filter(|signal| matches!(signal, Signal::Comment(_)))
                .count(),
            half as usize,
            "accepted items are not evicted by an overflow"
        );
        assert_eq!(
            after
                .coordinator
                .as_ref()
                .map_or(0, |coordinator| coordinator.pending_comments.len()),
            half as usize
        );
        assert!(!store.delivery_receipt_exists("comment:999").unwrap());
        assert!(!after
            .pending
            .iter()
            .any(|signal| matches!(signal, Signal::Comment(command) if command.comment_id == 999)));

        // A replay of an already accepted comment remains idempotent even at
        // the capacity boundary; it is recognized from the receipt first.
        let (revision, snapshot) = durable.load().unwrap().unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "comment:500".into(),
                received_at_ms: 11,
                expected_generation: Some(revision),
                new_generation: revision + 1,
                state_json: serde_json::to_string(&snapshot).unwrap(),
                outbox: Vec::new(),
            })
            .unwrap();
        let outcome = futures_lite_block_on(durable.accept_hint(
            identity,
            &comment_hint_id("delivery-overflow-replay", 500),
            12,
            &ConfigTransport::default(),
        ))
        .unwrap();
        assert_eq!(outcome, AcceptOutcome::Accepted);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(
            after
                .pending
                .iter()
                .filter(|signal| matches!(signal, Signal::Comment(_)))
                .count(),
            half as usize,
            "the replay does not insert a second signal"
        );
    }

    #[test]
    fn squash_refusal_and_final_readback_survive_concurrent_panel_reconcile() {
        use crate::coordinator::coordinator_tests::{
            coordinator, create_and_reach_merge, record_merge_intent,
        };
        use crate::queue_api::CommandExecution;
        use mergespan_core::CommandOutcome;

        for refused in [true, false] {
            let store = seeded_store();
            let durable = Durable {
                store: &store,
                gate: &Gate,
                alarm: &AlarmTarget,
            };
            let mut executed = coordinator();
            let (work, command) = create_and_reach_merge(&mut executed, 200);
            record_merge_intent(&mut executed, &command);
            let (revision, mut snapshot) = durable.load().unwrap().unwrap();
            snapshot.coordinator = Some(executed.state().clone());
            durable.checkpoint(revision, &snapshot, 200).unwrap();
            let app_id = 123;
            for stage in [SquashCheckpoint::Gate, SquashCheckpoint::Handoff] {
                assert!(futures_lite_block_on(durable.checkpoint_squash(
                    &work,
                    stage,
                    executed.session(),
                    app_id,
                    snapshot.lifecycle_generation,
                ))
                .unwrap());
            }
            assert!(matches!(
                futures_lite_block_on(durable.panel(201, identity(), panel("race-reconcile"))),
                Ok(PanelOutcome::Accepted(_))
            ));
            let mut dequeue = panel("too-late");
            dequeue.action = PanelAction::Dequeue;
            dequeue.pr = Some(command.pr);
            assert_eq!(
                futures_lite_block_on(durable.panel(201, identity(), dequeue)),
                Ok(PanelOutcome::Rejected(
                    crate::panel::PanelRejection::MergeInProgress
                ))
            );

            let outcome = if refused {
                executed
                    .session_mut()
                    .record_squash_refusal(&command, "guard refused".into());
                let mut wrong_work = work.clone();
                wrong_work.seq -= 1;
                assert!(!futures_lite_block_on(durable.checkpoint_squash(
                    &wrong_work,
                    SquashCheckpoint::Refused,
                    executed.session(),
                    app_id,
                    snapshot.lifecycle_generation,
                ))
                .unwrap());
                assert!(futures_lite_block_on(durable.checkpoint_squash(
                    &work,
                    SquashCheckpoint::Refused,
                    executed.session(),
                    app_id,
                    snapshot.lifecycle_generation,
                ))
                .unwrap());
                CommandOutcome::SquashRefused {
                    message: "guard refused".into(),
                    unmerged_confirmed: true,
                }
            } else {
                let Action::MergePullRequest {
                    base_sha,
                    candidate_tree_sha,
                    ..
                } = &command.action
                else {
                    unreachable!()
                };
                CommandOutcome::PullRequestMerged {
                    merge_sha: "squash".into(),
                    parent_sha: base_sha.clone(),
                    tree_sha: candidate_tree_sha.clone(),
                }
            };
            let (_, latest) = durable.load().unwrap().unwrap();
            let state = latest.coordinator.unwrap();
            assert!(state.next_seq > work.seq);
            assert_eq!(!state.session.squash_refusals.is_empty(), refused);
            let result = WorkResult::Command(Ok(CommandExecution::Settle(outcome)));
            let mut settled = Durable::<Connection, Gate, AlarmTarget>::settle_work(
                state, executed, &work, result, 202, app_id,
            )
            .unwrap();
            assert!(!settled.is_blocked());
            assert!(settled.state().core.paused.is_none());
            assert!(settled.state().reconcile_requested_at_ms.is_some());
            assert!(!settled.state().outbox.contains_key(&command.id));
            if refused {
                assert!(matches!(
                    settled.state().core.active.as_ref().unwrap().phase,
                    mergespan_core::CandidatePhase::Validating
                ));
            } else {
                assert!(settled.state().core.active.is_none());
                assert!(settled
                    .take_events()
                    .iter()
                    .any(|e| e.kind == mergespan_core::EventKind::Merged));
            }
        }
    }

    #[test]
    fn squash_settlement_keeps_only_the_current_apps_newest_verified_bot_identity() {
        use crate::coordinator::coordinator_tests::{
            coordinator, create_and_reach_merge, record_merge_intent,
        };
        use crate::queue_api::{CachedBotIdentity, CommandExecution};
        use mergespan_github::attribution::BotIdentity;

        let app_id = 123;
        let verified = CachedBotIdentity {
            app_id,
            identity: BotIdentity::new(42, "verified").unwrap(),
            verified_at_ms: 201,
        };
        let newer = CachedBotIdentity {
            identity: BotIdentity::new(43, "newer").unwrap(),
            verified_at_ms: 202,
            ..verified.clone()
        };
        let wrong_app = CachedBotIdentity {
            app_id: 456,
            ..newer.clone()
        };
        for (incoming, stored, expected) in [
            (verified.clone(), None, Some(verified.clone())),
            (newer.clone(), Some(verified.clone()), Some(newer.clone())),
            (verified.clone(), Some(newer.clone()), Some(newer.clone())),
            (wrong_app, Some(verified.clone()), Some(verified.clone())),
        ] {
            let store = seeded_store();
            let durable = Durable {
                store: &store,
                gate: &Gate,
                alarm: &AlarmTarget,
            };
            let mut executed = coordinator();
            let (work, command) = create_and_reach_merge(&mut executed, 200);
            record_merge_intent(&mut executed, &command);
            let mut latest = executed.state().clone();
            latest.session.bot_identity = stored;
            executed.session_mut().bot_identity = Some(incoming);
            let settled = Durable::<Connection, Gate, AlarmTarget>::settle_work(
                latest,
                executed,
                &work,
                WorkResult::Command(Ok(CommandExecution::Retry("retry squash".into()))),
                203,
                app_id,
            )
            .unwrap();

            let (revision, mut snapshot) = durable.load().unwrap().unwrap();
            snapshot.coordinator = Some(settled.state().clone());
            durable.checkpoint(revision, &snapshot, 203).unwrap();
            let (_, restored) = durable.load().unwrap().unwrap();
            assert_eq!(restored.coordinator.unwrap().session.bot_identity, expected);
        }
    }

    #[test]
    fn delivered_repository_ignore_is_logged_without_a_wakeup() {
        struct NeverArm;
        impl Alarm for NeverArm {
            type Error = TestError;
            async fn arm(&self, _: u64, _: bool) -> Result<(), Self::Error> {
                panic!("ignored delivery woke the queue")
            }
            async fn purge_store(&self) -> Result<(), Self::Error> {
                panic!("ignored delivery purged the queue")
            }
        }
        let store = seeded_store();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &NeverArm,
        };
        let mut ignored = hint();
        ignored.delivery_id = "ignored".into();
        ignored.action = Some("completed".into());
        let identity = Identity::from_hint(&ignored).unwrap();
        assert_eq!(
            futures_lite_block_on(durable.accept_hint(
                identity,
                &ignored,
                2,
                &ConfigTransport::default()
            )),
            Ok(AcceptOutcome::Ignored)
        );
        // An unroutable delivery is a zero-write 202: no receipt, no
        // diagnostic attempt row, no state generation bump.
        assert!(crate::events::load_deliveries(&store, 50)
            .unwrap()
            .is_empty());
        assert_eq!(store.load_state().unwrap().unwrap().generation, 1);
        assert_eq!(
            store
                .backend()
                .query("SELECT COUNT(*) FROM delivery_receipts", &[])
                .unwrap()
                .first()
                .map(|row| row.integer(0).unwrap())
                .unwrap_or_default(),
            1,
            "only the pre-upgrade seed receipt remains"
        );
    }

    #[test]
    fn accepted_deliveries_do_not_copy_into_legacy_diagnostics() {
        let store = seeded_store();
        let gate = Gate;
        let alarm = AlarmTarget;
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let identity = Identity::from_hint(&hint()).unwrap();
        let meta = DeliveryMeta {
            event: Some("pull_request".into()),
            action: Some("labeled".into()),
        };
        let signal = Some(crate::coordinator::Signal::Pull(7));
        futures_lite_block_on(durable.accept_meta(
            identity.clone(),
            "d-1",
            &meta,
            signal.clone(),
            10,
        ))
        .unwrap();
        // The exact pending duplicate changes no bytes: the generation stays
        // put and the legacy diagnostic tables receive nothing.
        futures_lite_block_on(durable.accept_meta(identity, "d-1", &meta, signal, 11)).unwrap();

        assert!(crate::events::load_deliveries(&store, 50)
            .unwrap()
            .is_empty());
        let record = store.load_state().unwrap().unwrap();
        assert_eq!(record.generation, 2, "one seed generation plus one accept");

        // Legacy callers that pass no metadata still write no attempt rows.
        let store = seeded_store();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let identity = Identity::from_hint(&hint()).unwrap();
        futures_lite_block_on(durable.accept(
            identity,
            "d-legacy",
            Some(crate::coordinator::Signal::Pull(7)),
            20,
        ))
        .unwrap();
        let attempts = store
            .backend()
            .query("SELECT event, action, result FROM delivery_attempts", &[])
            .unwrap();
        assert!(attempts.is_empty());

        // The legacy diagnostic helper and its table survive for old readers.
        store
            .record_delivery_attempt(DeliveryAttempt {
                delivery_id: "d-x".into(),
                at_ms: 30,
                event: None,
                action: None,
                result: "ignored".into(),
            })
            .unwrap();
        assert_eq!(crate::events::load_deliveries(&store, 50).unwrap().len(), 1);
    }

    #[test]
    fn stale_label_result_settles_without_discarding_newer_panel_state() {
        use crate::coordinator::{OutboxEntry, OutboxPhase, PANEL_COMMAND_ID_BASE};
        let mut state = Coordinator::new("acme/demo", config(), Some("cfg1".into()))
            .state()
            .clone();
        let add_id = PANEL_COMMAND_ID_BASE + 1;
        let delete_id = add_id + 1;
        let add = mergespan_core::Command {
            id: add_id,
            pr: 7,
            generation: 0,
            action: Action::AddLabel {
                label: "queue".into(),
            },
        };
        let delete = mergespan_core::Command {
            id: delete_id,
            pr: 7,
            generation: 0,
            action: Action::RemoveLabel {
                label: "queue".into(),
            },
        };
        state.outbox.insert(
            add_id,
            OutboxEntry {
                command: add.clone(),
                phase: OutboxPhase::Sending,
                attempts: 1,
                next_attempt_at_ms: 2,
                last_attempt_at_ms: Some(1),
                last_error: None,
                issued_seq: None,
                superseded: false,
                comment_reply_owner: None,
                panel_add: None,
            },
        );
        state.outbox.insert(
            delete_id,
            OutboxEntry {
                command: delete,
                phase: OutboxPhase::Ready,
                attempts: 0,
                next_attempt_at_ms: 3,
                last_attempt_at_ms: None,
                last_error: None,
                issued_seq: None,
                superseded: false,
                comment_reply_owner: None,
                panel_add: None,
            },
        );
        state.next_seq = 9;
        let mut latest = state.clone();
        latest.next_seq = 10;
        let executed = Coordinator::from_state(state).unwrap();
        let work = Work {
            key: WorkKey::Command(add_id),
            seq: 9,
            op: WorkOp::Command(add.clone()),
            recovery: false,
            backstop_at_ms: 0,
        };
        let mut settled = Durable::<Connection, Gate, AlarmTarget>::settle_work(
            latest,
            executed,
            &work,
            WorkResult::Command(Ok(crate::queue_api::CommandExecution::Settle(
                mergespan_core::CommandOutcome::Completed,
            ))),
            20,
            5,
        )
        .unwrap();
        assert!(!settled.state().outbox.contains_key(&add_id));
        assert!(
            settled.state().outbox.contains_key(&delete_id),
            "the newer intent must survive the stale result"
        );
        let next = settled.on_alarm(21).unwrap();
        assert!(matches!(
            next.key,
            WorkKey::Command(id) if id == delete_id
        ));
        let WorkOp::Command(command) = &next.op else {
            panic!("expected command work");
        };
        assert!(matches!(command.action, Action::RemoveLabel { .. }));
    }

    /// Answers every request, including the installation-token request,
    /// with one fixed status.
    #[derive(Clone, Copy)]
    struct TokenRefusal(u16);

    impl Transport for TokenRefusal {
        async fn send(&self, _: TransportRequest) -> Result<TransportResponse, TransportError> {
            Ok(json_response(
                self.0,
                serde_json::json!({"message": "refused"}),
            ))
        }
    }

    struct RefusingConnector(u16);

    impl Connector for RefusingConnector {
        type Error = ();
        type Transport = TokenRefusal;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
            Ok(GitHubApi::new(TokenRefusal(self.0), SliceSigner))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            0
        }

        async fn repository_token_presence(
            &self,
            _app_id: u64,
            _installation_id: u64,
            _repository_id: u64,
            _now_unix: u64,
        ) -> crate::orchestration::TokenPresence {
            if self.0 == 404 {
                crate::orchestration::TokenPresence::Absent
            } else {
                crate::orchestration::TokenPresence::Unknown
            }
        }
    }

    /// Runs `slices` failing slices, each at the previous retry instant, and
    /// returns the snapshot after every slice.
    fn refused_slices(
        store: &SqlStore<Connection>,
        status: u16,
        slices: u32,
    ) -> Vec<(u64, Snapshot)> {
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store,
            gate: &gate,
            alarm: &alarm,
        };
        let connector = RefusingConnector(status);
        let mut now = 1_000_000;
        let mut after = Vec::new();
        for _ in 0..slices {
            crate::platform::set_test_now(Some(now));
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
            let (_, snapshot) = durable.load().unwrap().unwrap();
            if snapshot.dormant {
                assert_eq!(
                    alarm.at_ms(),
                    Some(snapshot.access_check_at(now)),
                    "a retained dormant queue arms exactly its recheck"
                );
            } else {
                assert_eq!(
                    alarm.at_ms(),
                    Some(snapshot.retry_at),
                    "a failed slice must arm exactly its retry instant"
                );
            }
            after.push((now, snapshot.clone()));
            now = snapshot.retry_at.max(now + 1);
        }
        crate::platform::set_test_now(None);
        after
    }

    fn awake_dormant_snapshot(with_coordinator: bool) -> Snapshot {
        let mut snapshot = dormant_snapshot(with_coordinator);
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        snapshot.retry_at = 0;
        snapshot
    }

    fn dormant_snapshot(with_coordinator: bool) -> Snapshot {
        let mut snapshot = Snapshot::new(identity());
        if with_coordinator {
            let mut coordinator = Coordinator::new("acme/demo", config(), Some("cfg1".into()));
            coordinator.on_webhook_hint(1, WebhookHint::Reconcile);
            snapshot.coordinator = Some(coordinator.state().clone());
        }
        snapshot.dormant = true;
        snapshot.dormant_reason = Some(DormantReason::NotInstalled);
        snapshot.failures = crate::orchestration::DORMANT_AFTER_FAILURES;
        snapshot.uninstalled_failures = crate::orchestration::DORMANT_AFTER_FAILURES;
        snapshot.retry_at = 50_000_000;
        snapshot
    }

    #[test]
    fn not_installed_refusals_make_the_queue_dormant_after_the_backoff_cap() {
        let threshold = crate::orchestration::DORMANT_AFTER_FAILURES;
        for status in [404] {
            let store = seeded_store();
            for (attempt, (now, snapshot)) in (1..).zip(refused_slices(&store, status, threshold)) {
                assert_eq!(snapshot.failures, attempt);
                assert_eq!(snapshot.uninstalled_failures, attempt);
                if attempt < threshold {
                    assert!(!snapshot.dormant, "status {status}, attempt {attempt}");
                    assert!(snapshot.retry_at <= now + 300_000);
                } else {
                    assert!(snapshot.dormant, "status {status} must end dormant");
                    assert_eq!(snapshot.retry_at, 0, "dormant queues keep no retry");
                    assert_eq!(snapshot.dormant_reason, Some(DormantReason::NotInstalled));
                }
            }
        }
        // A repository that never initialized goes dormant the same way, and
        // dormancy only moves the retry instant: pending hints survive.
        let mut snapshot = Snapshot::new(identity());
        snapshot.pending.insert(Signal::Pull(7));
        let store = store_with_snapshot(snapshot.clone());
        let (_, last) = refused_slices(&store, 404, threshold).pop().unwrap();
        assert!(last.dormant);
        assert_eq!(last.coordinator, None);
        assert_eq!(last.pending, snapshot.pending);
    }

    #[test]
    fn earlier_unrelated_failures_do_not_dormant_a_first_lost_installation() {
        let threshold = crate::orchestration::DORMANT_AFTER_FAILURES;
        let mut snapshot = awake_dormant_snapshot(true);
        snapshot.failures = threshold;
        snapshot.uninstalled_failures = 0;
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let mut now = 1_000_000;
        for attempt in 1..threshold {
            crate::platform::set_test_now(Some(now));
            futures_lite_block_on(durable.run_slice(&RefusingConnector(404))).unwrap();
            let (_, after) = durable.load().unwrap().unwrap();
            assert_eq!(after.uninstalled_failures, attempt);
            assert!(!after.dormant, "attempt {attempt} of {threshold}");
            assert!(after.retry_at <= now + 300_000);
            now = after.retry_at;
        }
        crate::platform::set_test_now(None);
    }

    #[test]
    fn other_token_failures_keep_the_five_minute_cap() {
        for status in [401, 403, 422, 429, 500] {
            let store = seeded_store();
            let slices = refused_slices(&store, status, 12);
            for (now, snapshot) in &slices {
                assert!(!snapshot.dormant, "status {status} must never go dormant");
                assert_eq!(snapshot.uninstalled_failures, 0, "status {status}");
                assert!(snapshot.retry_at <= now + 300_000);
            }
            let (now, last) = slices.last().unwrap();
            assert_eq!(last.retry_at, now + 300_000);
        }
    }

    #[test]
    fn ordinary_failures_clear_dormancy_and_keep_the_rate_limit_deadline() {
        let mut snapshot = dormant_snapshot(true);
        snapshot.retry_at = 50_000_000;
        let deadline = 120_000_000;
        snapshot.delay(60_000_000, deadline, false);
        assert!(!snapshot.dormant);
        assert_eq!(snapshot.uninstalled_failures, 0);
        assert_eq!(snapshot.retry_at, deadline);
        // A webhook accepted afterwards must not erase that deadline.
        snapshot.wake();
        assert_eq!(snapshot.retry_at, deadline);
        // Neither a shorter server deadline nor ordinary backoff may replace it.
        snapshot.delay(61_000_000, 100_000_000, false);
        assert_eq!(snapshot.retry_at, deadline);
    }

    #[test]
    fn successful_reconnect_clears_dormancy() {
        let mut coordinator = Coordinator::new("acme/demo", config(), Some("cfg1".into()));
        coordinator.on_webhook_hint(1, WebhookHint::Reconcile);
        let mut snapshot = Snapshot::new(identity());
        snapshot.coordinator = Some(coordinator.state().clone());
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        snapshot.retry_at = 0;
        snapshot.failures = crate::orchestration::DORMANT_AFTER_FAILURES;
        snapshot.uninstalled_failures = crate::orchestration::DORMANT_AFTER_FAILURES;
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let requests = Rc::new(RefCell::new(Vec::new()));
        let connector = SliceConnector {
            requests,
            budget: Rc::new(Budget::default()),
            failure: None,
        };
        crate::platform::set_test_now(Some(1_000_000));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(!after.dormant);
        assert_eq!(after.uninstalled_failures, 0);
        assert_eq!(after.failures, 0);
    }

    /// Delivers a webhook before returning the installation-token response.
    #[derive(Clone)]
    struct RacingConnector<'a> {
        durable: &'a Durable<'a, Connection, Gate, RecordingAlarm>,
        status: u16,
        budget: Rc<Budget>,
    }

    impl Transport for RacingConnector<'_> {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            assert!(request.url.ends_with("/access_tokens"));
            assert_eq!(
                self.durable
                    .accept(
                        identity(),
                        "race-wake",
                        Some(Signal::PullLabel {
                            number: 7,
                            activity: LabelActivity {
                                login: Some("alice".into()),
                                added: true,
                                head_sha: "b".repeat(40),
                                label: Some("queue".into()),
                            },
                        }),
                        RACE_NOW_MS,
                    )
                    .await,
                Ok(AcceptOutcome::Accepted)
            );
            let mut response = TokenRefusal(self.status).send(request).await?;
            if self.status == 429 {
                response.headers.push(("Retry-After".into(), "600".into()));
            }
            Ok(response)
        }
    }

    impl<'a> Connector for RacingConnector<'a> {
        type Error = ();
        type Transport = Budgeted<Self>;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
            Ok(GitHubApi::new(
                Budgeted::new(self.budget.clone(), self.clone()),
                SliceSigner,
            ))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            self.budget.retry_at()
        }
    }

    const RACE_NOW_MS: u64 = 60_000_000;

    fn raced_token_failure(snapshot: Snapshot, status: u16) -> (Snapshot, Option<u64>) {
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let connector = RacingConnector {
            durable: &durable,
            status,
            budget: Rc::new(Budget::default()),
        };
        crate::platform::set_test_now(Some(RACE_NOW_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.pending.iter().any(|signal| matches!(
            signal,
            Signal::PullLabel { number: 7, activity }
                if activity.label.as_deref() == Some("queue")
        )));
        (after, alarm.at_ms())
    }

    #[test]
    fn accepted_work_while_a_slice_is_pending_is_not_buried_by_the_refusal() {
        let (after, alarm_at) = raced_token_failure(awake_dormant_snapshot(true), 404);
        assert!(!after.dormant);
        assert_eq!(after.retry_at, 0, "the accepted wake must survive");
        assert_eq!(
            after.uninstalled_failures,
            crate::orchestration::DORMANT_AFTER_FAILURES,
            "the in-flight refusal must not count toward dormancy"
        );
        assert_eq!(alarm_at, Some(RACE_NOW_MS + SLICE_MS));
    }

    #[test]
    fn accepted_work_does_not_discard_a_token_retry_after() {
        let (after, alarm_at) = raced_token_failure(Snapshot::new(identity()), 429);
        assert_eq!(after.retry_at, RACE_NOW_MS + 600_000);
        assert_eq!(alarm_at, Some(after.retry_at));
        assert_eq!(after.failures, 1);
    }

    #[test]
    fn accepted_work_does_not_stop_a_token_422_from_breaking_the_404_streak() {
        let mut snapshot = Snapshot::new(identity());
        snapshot.failures = crate::orchestration::DORMANT_AFTER_FAILURES - 1;
        snapshot.uninstalled_failures = snapshot.failures;
        let (after, alarm_at) = raced_token_failure(snapshot, 422);
        assert_eq!(after.uninstalled_failures, 0);
        assert!(!after.dormant);
        assert_eq!(after.retry_at, RACE_NOW_MS + 300_000);
        assert_eq!(alarm_at, Some(after.retry_at));
    }

    #[test]
    fn a_webhook_or_console_write_wakes_a_dormant_queue() {
        let gate = Gate;
        // An accepted webhook.
        let store = store_with_snapshot(dormant_snapshot(true));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "wake",
                Some(label_signal("queue")),
                500,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(!after.dormant);
        assert_eq!(after.retry_at, 0);
        assert_eq!(alarm.at_ms(), Some(500 + SLICE_MS));

        // A console write, with and without a coordinator.
        for with_coordinator in [true, false] {
            let store = store_with_snapshot(dormant_snapshot(with_coordinator));
            let alarm = RecordingAlarm::default();
            let durable = Durable {
                store: &store,
                gate: &gate,
                alarm: &alarm,
            };
            assert!(matches!(
                futures_lite_block_on(durable.panel(500, identity(), panel("req-wake"))),
                Ok(PanelOutcome::Accepted(_))
            ));
            let (_, after) = durable.load().unwrap().unwrap();
            assert!(!after.dormant, "coordinator: {with_coordinator}");
            assert_eq!(after.retry_at, 0);
            assert_eq!(
                after.failures,
                crate::orchestration::DORMANT_AFTER_FAILURES,
                "waking keeps the failure count"
            );
            assert_eq!(alarm.at_ms(), Some(500 + SLICE_MS));
        }

        // If the App still does not cover the repository, the next refusal
        // makes the queue dormant again without another ten minutes of
        // retries.
        let store = store_with_snapshot(dormant_snapshot(true));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        futures_lite_block_on(durable.panel(500, identity(), panel("req-again"))).unwrap();
        crate::platform::set_test_now(Some(2_000));
        futures_lite_block_on(durable.run_slice(&RefusingConnector(404))).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.dormant);
        assert_eq!(after.dormant_reason, Some(DormantReason::NotInstalled));
        assert_eq!(after.retry_at, 0);
        assert_eq!(
            after.retention_deadline_ms,
            Some(2_000 + crate::orchestration::RETENTION_WINDOW_MS)
        );
        assert_eq!(
            alarm.at_ms(),
            Some(2_000 + crate::orchestration::RETENTION_CHECK_INTERVAL_MS),
            "the retained queue rechecks the installation, it does not sleep forever"
        );
    }

    #[test]
    fn a_read_does_not_wake_a_dormant_queue() {
        let store = store_with_snapshot(dormant_snapshot(true));
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        durable.state_view(Permission::Read, 500).unwrap();
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.dormant);
        assert_eq!(after.retry_at, 50_000_000);
        assert_eq!(alarm.at_ms(), None);
    }

    #[test]
    fn state_and_diagnostics_explain_dormancy_before_the_first_coordinator() {
        let mut snapshot = Snapshot::new(identity());
        snapshot.dormant(DormantReason::Removed);
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let view = durable.state_view(Permission::Read, 500).unwrap().unwrap();
        assert_eq!(view.status, crate::read_model::Status::Idle);
        assert_eq!(view.dormant_reason.as_deref(), Some("removed"));
        assert_eq!(view.next_reconcile_at_ms, None);

        let diagnostics = durable.diagnostics(Permission::Read, 500).unwrap().unwrap();
        assert_eq!(diagnostics.dormant_reason.as_deref(), Some("removed"));
        assert_eq!(diagnostics.reconcile.next_at_ms, None);
        assert_eq!(diagnostics.snapshot.generation, 0);
        assert_eq!(alarm.at_ms(), None);
    }

    fn accept_signal_into_dormant(snapshot: Snapshot, signal: Signal) -> (Snapshot, Option<u64>) {
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "wake-probe",
                Some(signal.clone()),
                500,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.pending.contains(&signal));
        (after, alarm.at_ms())
    }

    fn label_signal(label: &str) -> Signal {
        Signal::PullLabel {
            number: 7,
            activity: LabelActivity {
                login: Some("alice".into()),
                added: true,
                head_sha: "b".repeat(40),
                label: Some(label.into()),
            },
        }
    }

    #[test]
    fn only_relevant_hints_wake_a_dormant_queue() {
        let access_check = Some(500 + crate::orchestration::RETENTION_CHECK_INTERVAL_MS);
        for signal in [label_signal("queue"), label_signal("urgent")] {
            let (after, alarm_at) = accept_signal_into_dormant(dormant_snapshot(true), signal);
            assert!(!after.dormant);
            assert_eq!(after.dormant_reason, None);
            assert_eq!(alarm_at, Some(500 + SLICE_MS));
        }

        for signal in [Signal::Pull(7), label_signal("docs")] {
            let (after, alarm_at) =
                accept_signal_into_dormant(dormant_snapshot(true), signal.clone());
            assert!(after.dormant, "{signal:?} must not wake");
            assert_eq!(after.dormant_reason, Some(DormantReason::NotInstalled));
            assert_eq!(
                alarm_at, access_check,
                "{signal:?} only schedules an access check"
            );
        }

        // A check hint cannot match any candidate here, so it is advisory
        // noise: 202 with no durable hint and no alarm.
        let store = store_with_snapshot(dormant_snapshot(true));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "irrelevant-checks",
                Some(Signal::Checks("b".repeat(40))),
                500,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.dormant);
        assert!(after.pending.is_empty());
        assert_eq!(alarm.at_ms(), None);

        // Before the first coordinator exists, the documented defaults decide.
        let (after, alarm_at) =
            accept_signal_into_dormant(dormant_snapshot(false), label_signal("urgent"));
        assert!(!after.dormant);
        assert_eq!(alarm_at, Some(500 + SLICE_MS));
        let (after, alarm_at) =
            accept_signal_into_dormant(dormant_snapshot(false), label_signal("docs"));
        assert!(after.dormant);
        assert_eq!(alarm_at, access_check);

        // A comment command and a base-branch move still wake.
        let (after, alarm_at) =
            accept_signal_into_dormant(dormant_snapshot(true), Signal::Reconcile);
        assert!(!after.dormant);
        assert_eq!(alarm_at, Some(500 + SLICE_MS));
        // A recognized command does not wake on the delivery alone: it gets
        // one authorization probe and wakes only after verification.
        let (after, alarm_at) = accept_signal_into_dormant(
            dormant_snapshot(true),
            comment_signal("queue", "mergespan"),
        );
        assert!(after.dormant);
        assert!(!after.comment_probes.is_empty());
        assert_eq!(alarm_at, Some(500 + SLICE_MS));
    }

    #[test]
    fn terminal_configuration_goes_dormant_with_an_access_only_alarm() {
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        snapshot.retry_at = 0;
        let mut state = snapshot.coordinator.take().unwrap();
        state.config.queue_label.clear();
        snapshot.coordinator = Some(state);
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let requests = Rc::new(RefCell::new(Vec::new()));
        let connector = SliceConnector {
            requests: requests.clone(),
            budget: Rc::new(Budget::default()),
            failure: None,
        };
        crate::platform::set_test_now(Some(1_000_000));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.dormant);
        assert_eq!(
            after.dormant_reason,
            Some(DormantReason::TerminalConfiguration)
        );
        assert_eq!(after.retry_at, 0);
        assert_eq!(
            alarm.at_ms(),
            Some(1_000_000 + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
        );
        assert_eq!(
            requests.borrow().len(),
            1,
            "only the installation-token request may run before the terminal decode"
        );
    }

    #[derive(Clone)]
    struct RemovalRacingConnector<'a> {
        durable: &'a Durable<'a, Connection, Gate, RecordingAlarm>,
        budget: Rc<Budget>,
    }

    impl Transport for RemovalRacingConnector<'_> {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            assert!(request.url.ends_with("/access_tokens"));
            assert_eq!(
                self.durable
                    .accept(
                        identity(),
                        "race-removal",
                        Some(Signal::Removal { installation: 456 }),
                        RACE_NOW_MS,
                    )
                    .await,
                Ok(AcceptOutcome::Accepted)
            );
            Ok(json_response(
                201,
                serde_json::json!({"token": "synthetic-token", "expires_at": "2099-01-01T00:00:00Z"}),
            ))
        }
    }

    impl Connector for RemovalRacingConnector<'_> {
        type Error = ();
        type Transport = Budgeted<Self>;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
            Ok(GitHubApi::new(
                Budgeted::new(self.budget.clone(), self.clone()),
                SliceSigner,
            ))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            self.budget.retry_at()
        }
    }

    #[test]
    fn a_mid_slice_removal_fences_the_continuation_and_rearms_nothing() {
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        snapshot.retry_at = 0;
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let connector = RemovalRacingConnector {
            durable: &durable,
            budget: Rc::new(Budget::default()),
        };
        crate::platform::set_test_now(Some(RACE_NOW_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.dormant);
        assert_eq!(after.dormant_reason, Some(DormantReason::Removed));
        assert_eq!(
            alarm.at_ms(),
            Some(RACE_NOW_MS + SLICE_MS),
            "the removal must win the re-arm race and keep only its prompt validation"
        );
        assert!(after.retention_deadline_ms.is_some());
    }

    #[test]
    fn a_discoverable_legacy_dormant_queue_runs_access_only() {
        let store = store_with_snapshot(dormant_snapshot(true));
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        alarm.0.set(Some(50_000_000));
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let connector = retention_connector(ProbeReply::Present, LookupReply::Unknown);
        let (_, mut before) = durable.load().unwrap().unwrap();
        before.uninstalled_failures = 0; // A live probe breaks the refusal streak.
        before.binding_verified = true;
        crate::platform::set_test_now(Some(1_000_000));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(
            alarm.at_ms(),
            Some(1_000_000 + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
        );
        assert_eq!(connector.calls.borrow().len(), 1);
        let mut stored = durable.load().unwrap().unwrap().1;
        // The merged write-budget diagnostics ride along with the checkpoint
        // that persisted the verified binding; they are not repository state.
        stored.write_budget = before.write_budget.clone();
        assert_eq!(stored, before);
    }

    #[test]
    fn an_eligible_label_webhook_wakes_a_quiet_block_and_publishes_paused_feedback() {
        let coordinator = Coordinator::new("acme/demo", config(), Some("a".repeat(40)));
        let mut state = coordinator.state().clone();
        state.next_reconcile_at_ms = 9_000_000;
        state.blocked = Some(crate::coordinator::BlockedState {
            pr: None,
            command_id: None,
            message: "synthetic hard block".into(),
            at_ms: 1,
            gate_revocation: None,
        });
        state.core.paused = Some(mergespan_core::QueuePause {
            reason: mergespan_core::PauseReason::CommandFailure,
            pr: None,
            message: "synthetic hard block".into(),
            expected: None,
            actual: None,
        });
        let mut snapshot = Snapshot::new(identity());
        snapshot.coordinator = Some(state);
        snapshot.dormant = false;
        snapshot.retry_at = 0;
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let now = 1_000_000;
        crate::platform::set_test_now(Some(now));
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "label-queue-7",
                Some(label_signal("queue")),
                now,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, accepted) = durable.load().unwrap().unwrap();
        assert!(accepted.pending.contains(&label_signal("queue")));
        assert!(!accepted.access_only());
        assert_eq!(alarm.at_ms(), Some(now + SLICE_MS));

        let fixture = Rc::new(ConfigFixture::default());
        let mut last = accepted;
        for _ in 0..8 {
            futures_lite_block_on(durable.run_slice(&ConfigTransport(fixture.clone()))).unwrap();
            last = durable.load().unwrap().unwrap().1;
            if last
                .coordinator
                .as_ref()
                .is_some_and(|state| state.paused_check_published.contains_key(&7))
                && last
                    .coordinator
                    .as_ref()
                    .is_some_and(|state| state.outbox.is_empty())
            {
                break;
            }
        }
        crate::platform::set_test_now(None);
        let state = last.coordinator.as_ref().unwrap();
        assert!(state.blocked.is_some());
        assert!(state.core.paused.is_some());
        assert!(state.core.pull_requests[&7].queue.is_some());
        assert!(state.paused_check_published.contains_key(&7));
        assert!(state.outbox.is_empty(), "paused feedback drained");
        assert!(
            state.outbox.values().all(|entry| !matches!(
                entry.command.action,
                Action::CreateCandidate { .. }
                    | Action::MergePullRequest { .. }
                    | Action::CleanupCandidate { .. }
                    | Action::RemoveLabel { .. }
            )),
            "no critical command may run while blocked"
        );
        assert!(
            fixture
                .requests
                .borrow()
                .iter()
                .all(|url| !url.contains("/merge")
                    && !url.contains("mergespan%2Fqueue")
                    && !url.ends_with("/labels/queue")),
            "the parked core must not build or merge a candidate: {:?}",
            fixture.requests.borrow()
        );
        assert!(
            last.access_only(),
            "feedback drains back to the low-frequency access check"
        );
    }

    #[test]
    fn a_pre_change_alarm_less_block_repairs_before_an_urgent_ingress() {
        use crate::coordinator::coordinator_tests::{
            coordinator, create_and_reach_merge, record_merge_intent,
        };

        let mut queue = coordinator();
        let (work, merge) = create_and_reach_merge(&mut queue, 200);
        record_merge_intent(&mut queue, &merge);
        queue
            .apply_work(
                200,
                work.key,
                WorkResult::Command(Ok(CommandExecution::Blocked(
                    "squash outcome unknown".into(),
                ))),
            )
            .unwrap();
        let mut state = queue.state().clone();
        let mut record = state.core.pull_requests.remove(&1).unwrap();
        record.number = 7;
        record.head_sha = "b".repeat(40);
        state.core.pull_requests.insert(7, record);
        let active = state.core.active.as_mut().unwrap();
        active.pr = 7;
        active.pr_head_sha = "b".repeat(40);
        state.blocked.as_mut().unwrap().pr = Some(7);
        state.blocked.as_mut().unwrap().command_id = None;
        state.outbox.clear();
        state.core.paused = None;
        state.paused_check_published.clear();
        state.status_published.clear();
        state.next_reconcile_at_ms = 9_000_000;

        let mut snapshot = Snapshot::new(identity());
        snapshot.coordinator = Some(state);
        snapshot.dormant = false;
        snapshot.retry_at = 0;
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let now = 1_000_000;
        crate::platform::set_test_now(Some(now));
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "urgent-active-7",
                Some(label_signal("urgent")),
                now,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, accepted) = durable.load().unwrap().unwrap();
        assert!(!accepted.access_only());
        assert_eq!(alarm.at_ms(), Some(now + SLICE_MS));

        let fixture = Rc::new(ConfigFixture::default());
        let mut last = accepted;
        for _ in 0..8 {
            futures_lite_block_on(durable.run_slice(&ConfigTransport(fixture.clone()))).unwrap();
            last = durable.load().unwrap().unwrap().1;
            let state = last.coordinator.as_ref().unwrap();
            if state.core.paused.is_some()
                && state.paused_check_published.contains_key(&7)
                && state.outbox.is_empty()
            {
                break;
            }
        }
        crate::platform::set_test_now(None);
        let state = last.coordinator.as_ref().unwrap();
        assert!(state.blocked.is_some());
        assert!(
            state.core.paused.is_some(),
            "the mirrored pause is established before discovery"
        );
        assert!(state.paused_check_published.contains_key(&7));
        assert_eq!(
            state.core.active.as_ref().map(|active| active.pr),
            Some(7),
            "the parked attempt is protected"
        );
        assert!(state.hints.contains_key(&7), "the urgent hint is retained");
        assert!(
            state.outbox.values().all(|entry| !matches!(
                entry.command.action,
                Action::CreateCandidate { .. }
                    | Action::MergePullRequest { .. }
                    | Action::CleanupCandidate { .. }
                    | Action::RemoveLabel { .. }
            )),
            "no critical command may run while repairing a paused queue"
        );
        assert!(
            fixture
                .requests
                .borrow()
                .iter()
                .all(|url| !url.contains("/merge")
                    && !url.contains("mergespan%2Fqueue")
                    && !url.ends_with("/labels/queue")),
            "the parked core must not build or merge: {:?}",
            fixture.requests.borrow()
        );
        assert!(
            last.access_only(),
            "one repair returns to the low-frequency access check"
        );
    }

    #[test]
    fn a_discoverable_hard_block_ignores_irrelevant_pending_ingress() {
        let mut snapshot = awake_dormant_snapshot(true);
        snapshot.uninstalled_failures = 0;
        snapshot.pending.insert(label_signal("docs"));
        let state = snapshot.coordinator.as_mut().unwrap();
        state.blocked = Some(crate::coordinator::BlockedState {
            pr: None,
            command_id: None,
            message: "synthetic hard block".into(),
            at_ms: 1,
            gate_revocation: None,
        });
        state.core.paused = Some(mergespan_core::QueuePause {
            reason: mergespan_core::PauseReason::CommandFailure,
            pr: None,
            message: "synthetic hard block".into(),
            expected: None,
            actual: None,
        });
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let now = 1_000_000;
        futures_lite_block_on(durable.schedule_access_check(now)).unwrap();
        assert_eq!(
            alarm.at_ms(),
            Some(now + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
        );
        let oldest = durable.load().unwrap().unwrap().1;
        let connector = retention_connector(ProbeReply::Present, LookupReply::Unknown);
        crate::platform::set_test_now(Some(now));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let after = durable.load().unwrap().unwrap().1;
        assert_eq!(after.pending, oldest.pending);
        assert_eq!(after.coordinator, oldest.coordinator);
        assert_eq!(connector.calls.borrow().len(), 1);
    }

    #[test]
    fn stale_status_comment_settlement_preserves_the_comment_binding() {
        let coordinator = Coordinator::new("acme/demo", config(), None);
        let pr = 7;
        let id = 1;
        let generation = 1;
        let seq = 10;
        let command = mergespan_core::Command {
            id,
            pr,
            generation,
            action: Action::Comment {
                body: format!("{}{{}} -->", mergespan_core::STATUS_MARKER_PREFIX),
                reply_to: None,
                check_failure: None,
            },
        };
        let mut latest = coordinator.state().clone();
        latest.next_seq = seq + 1;
        latest.outbox.insert(
            id,
            crate::coordinator::OutboxEntry {
                command: command.clone(),
                phase: crate::coordinator::OutboxPhase::Sending,
                attempts: 1,
                next_attempt_at_ms: 0,
                last_attempt_at_ms: Some(1),
                last_error: None,
                issued_seq: None,
                superseded: true,
                comment_reply_owner: None,
                panel_add: None,
            },
        );
        // A newer status publication is already pending for the same PR. It
        // keeps the PR-dependent session intent alive through compaction.
        let successor = mergespan_core::Command {
            id: id + 1,
            pr,
            generation,
            action: Action::Comment {
                body: "newer status".into(),
                reply_to: None,
                check_failure: None,
            },
        };
        latest.outbox.insert(
            successor.id,
            crate::coordinator::OutboxEntry {
                command: successor,
                phase: crate::coordinator::OutboxPhase::Ready,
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
        let mut executed = Coordinator::from_state(latest.clone()).unwrap();
        executed.session_mut().status_comments.insert(
            pr,
            StatusCommentIntent {
                generation,
                marker_prefix: mergespan_core::STATUS_MARKER_PREFIX.to_owned(),
                comment_id: Some(501),
                body_hash: Some(77),
                ambiguous_create: None,
            },
        );
        assert_eq!(
            executed.session().status_comments[&pr].comment_id,
            Some(501)
        );
        let work = Work {
            key: WorkKey::Command(id),
            seq,
            op: WorkOp::Command(command),
            recovery: false,
            backstop_at_ms: 1,
        };
        assert_eq!(latest.next_seq, seq + 1);
        let settled = Durable::<Connection, Gate, AlarmTarget>::settle_work(
            latest,
            executed,
            &work,
            WorkResult::Command(Ok(CommandExecution::Settle(
                mergespan_core::CommandOutcome::Completed,
            ))),
            100,
            42,
        )
        .unwrap();
        assert!(
            !settled.state().outbox.contains_key(&id),
            "the superseded body is discarded, not replayed"
        );
        assert_eq!(
            settled.session().status_comments[&pr].comment_id,
            Some(501),
            "the confirmed in-flight comment id survives the stale cursor"
        );
    }

    fn blocked_feedback_snapshot(pr: u64) -> Snapshot {
        let mut state = Coordinator::new("acme/demo", config(), Some("a".repeat(40)))
            .state()
            .clone();
        state.next_reconcile_at_ms = 9_000_000;
        state.blocked = Some(crate::coordinator::BlockedState {
            pr: Some(pr),
            command_id: None,
            message: "queue label removal retries exhausted".into(),
            at_ms: 1,
            gate_revocation: None,
        });
        state.core.paused = Some(mergespan_core::QueuePause {
            reason: mergespan_core::PauseReason::CommandFailure,
            pr: Some(pr),
            message: "candidate cleanup failed".into(),
            expected: None,
            actual: None,
        });
        let mut snapshot = Snapshot::new(identity());
        snapshot.coordinator = Some(state);
        snapshot
    }

    #[test]
    fn legacy_hard_block_with_core_pause_backfills_feedback_on_its_next_alarm() {
        use mergespan_core::{Event, HeadActor, PrState, PullRequestObservation, StatusReason};

        let mut snapshot = blocked_feedback_snapshot(7);
        let state = snapshot.coordinator.as_mut().unwrap();
        state.core = mergespan_core::reduce(
            state.core.clone(),
            Event::PullRequestObserved(PullRequestObservation {
                number: 7,
                state: PrState::Open,
                draft: false,
                base_ref: "main".into(),
                base_repo_full_name: "acme/demo".into(),
                head_repo_full_name: "acme/demo".into(),
                head_sha: "b".repeat(40),
                base_sha: "a".repeat(40),
                labels: ["queue".into()].into(),
                head_actor: HeadActor::External,
                seq: 1,
            }),
        )
        .state;
        let core_pause = state.core.paused.clone();
        assert!(snapshot.pending.is_empty() && state.hints.is_empty() && state.outbox.is_empty());
        let store = store_with_snapshot(snapshot);
        let alarm = TimedAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = ConfigTransport::default();
        let now = 1_000_000;
        alarm.at.set(Some(now));
        alarm.fire(now);
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        let state = durable.load().unwrap().unwrap().1.coordinator.unwrap();
        assert!(state.paused_check_published.contains_key(&7));
        assert!(connector
            .requests
            .borrow()
            .iter()
            .any(|url| { url.ends_with("/repos/acme/demo/check-runs") }));
        assert!(state.core.active.is_none());
        assert_eq!(state.core.paused, core_pause);
        assert!(
            connector.status_writes.borrow().is_empty(),
            "one command per alarm"
        );

        alarm.fire(now + SLICE_MS);
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        let settled = durable.load().unwrap().unwrap().1;
        let state = settled.coordinator.as_ref().unwrap();
        assert!(state.outbox.is_empty());
        assert!(state.core.active.is_none());
        assert!(
            settled.access_only(),
            "backfilled block returns to access-only"
        );
        assert_eq!(
            alarm.at.get(),
            Some(settled.access_check_at(now + SLICE_MS))
        );
        let writes = connector.status_writes.borrow();
        assert_eq!(writes.len(), 1);
        assert_eq!(
            mergespan_core::parse_status_marker(&writes[0].1)
                .unwrap()
                .reason,
            StatusReason::QueuePaused
        );
        platform::set_test_now(None);
    }

    fn resume_during_first_paused_status_post(response: u16, preserve_newer_claim: bool) {
        use mergespan_core::{parse_status_marker, StatusReason};
        use mergespan_github::api::Method;
        use std::task::{Context, Poll, Waker};

        let store = store_with_snapshot(blocked_feedback_snapshot(1));
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &AlarmTarget,
        };
        let connector = ConfigTransport(Rc::new(ConfigFixture {
            status_post_response: Some(Cell::new(None)),
            ..Default::default()
        }));
        let now = 1_000_000;
        platform::set_test_now(Some(now));
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "queue-7",
                Some(label_signal("queue")),
                now
            )),
            Ok(AcceptOutcome::Accepted)
        );
        // Discovery then paused check, one outbox command per alarm.
        for _ in 0..2 {
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        }
        let mut posting = std::pin::pin!(durable.run_slice(&connector));
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(posting.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(connector.status_writes.borrow().len(), 1);
        assert_eq!(
            parse_status_marker(&connector.status_writes.borrow()[0].1)
                .unwrap()
                .reason,
            StatusReason::QueuePaused
        );
        let sent = durable.load().unwrap().unwrap().1.coordinator.unwrap();
        let claim = sent.session.status_comments[&7].clone();
        let old = claim.ambiguous_create.unwrap();

        let resume = PanelRequest {
            action: PanelAction::Resume,
            pr: Some(1),
            permission: Permission::Admin,
            acknowledged: true,
            ..panel("resume")
        };
        assert!(matches!(
            futures_lite_block_on(durable.panel(now + 1, identity(), resume)),
            Ok(PanelOutcome::Accepted(_))
        ));
        let (rev, mut snapshot) = durable.load().unwrap().unwrap();
        let state = snapshot.coordinator.as_mut().unwrap();
        assert!(state.next_seq > sent.next_seq);
        assert!(state.outbox[&old].superseded);
        let successor = state
            .outbox
            .values()
            .find(|entry| {
                entry.command.pr == 7
                    && !entry.superseded
                    && crate::coordinator::is_status_comment(&entry.command.action)
            })
            .unwrap()
            .command
            .id;
        let newer = StatusCommentIntent {
            ambiguous_create: Some(successor),
            ..claim
        };
        if preserve_newer_claim {
            state.session.status_comments.insert(7, newer.clone());
            durable.checkpoint(rev, &snapshot, now + 1).unwrap();
        }
        connector
            .status_post_response
            .as_ref()
            .unwrap()
            .set(Some(response));
        assert_eq!(posting.as_mut().poll(&mut cx), Poll::Ready(Ok(())));

        let state = durable.load().unwrap().unwrap().1.coordinator.unwrap();
        assert!(!state.outbox.contains_key(&old));
        assert!(state.outbox.contains_key(&successor));
        let binding = &state.session.status_comments[&7];
        if preserve_newer_claim {
            assert_eq!(binding, &newer);
        } else {
            assert_eq!(
                binding.ambiguous_create, None,
                "the exact create claim is settled"
            );
            assert_eq!(binding.comment_id, (response == 201).then_some(501));
            connector
                .status_post_response
                .as_ref()
                .unwrap()
                .set(Some(201));
            for _ in 0..12 {
                futures_lite_block_on(durable.run_slice(&connector)).unwrap();
                if connector.status_writes.borrow().len() > 1 {
                    break;
                }
            }
            let writes = connector.status_writes.borrow();
            assert_eq!(writes.len(), 2);
            assert_eq!(
                writes[1].0,
                if response == 201 {
                    Method::Patch
                } else {
                    Method::Post
                }
            );
            assert_ne!(
                parse_status_marker(&writes[1].1).unwrap().reason,
                StatusReason::QueuePaused
            );
        }
        platform::set_test_now(None);
    }

    #[test]
    fn stale_paused_status_create_rejection_allows_the_resumed_body_to_post() {
        resume_during_first_paused_status_post(429, false);
    }

    #[test]
    fn stale_paused_status_create_success_makes_the_resumed_body_patch() {
        resume_during_first_paused_status_post(201, false);
    }

    #[test]
    fn stale_paused_status_create_cannot_replace_a_different_claim() {
        for response in [429, 201, 503] {
            resume_during_first_paused_status_post(response, true);
        }
    }

    #[test]
    fn dormant_snapshot_round_trips_and_old_readers_ignore_the_additive_fields() {
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant_reason = Some(DormantReason::Removed);
        let json = serde_json::to_string(&snapshot).unwrap();
        assert!(json.contains("\"dormant_reason\":\"removed\""));
        let parsed: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, snapshot);

        let mut older = serde_json::to_value(&snapshot).unwrap();
        older.as_object_mut().unwrap().remove("dormant_reason");
        let parsed: Snapshot = serde_json::from_value(older).unwrap();
        assert_eq!(parsed.dormant_reason, None);
        assert!(parsed.dormant);
        assert_eq!(parsed.coordinator, snapshot.coordinator);
        assert_eq!(parsed.pending, snapshot.pending);

        // The old reader's shape: dormant is still a bool and the new key is
        // simply unknown to it.
        let mut old_reader = serde_json::to_value(&snapshot).unwrap();
        old_reader.as_object_mut().unwrap().remove("dormant_reason");
        assert_eq!(old_reader["dormant"], serde_json::json!(true));

        // The retention deadline is additive: a snapshot written before the
        // feature has no key and deserializes as no pending deletion, while a
        // retained snapshot round-trips its absolute instant.
        let mut retained = dormant_snapshot(true);
        retained.retention_deadline_ms = Some(RETENTION_DEADLINE_MS);
        let json = serde_json::to_string(&retained).unwrap();
        assert!(json.contains("\"retention_deadline_ms\""));
        assert_eq!(serde_json::from_str::<Snapshot>(&json).unwrap(), retained);
        let mut pre_upgrade = serde_json::to_value(&retained).unwrap();
        pre_upgrade
            .as_object_mut()
            .unwrap()
            .remove("retention_deadline_ms");
        assert_eq!(
            serde_json::from_value::<Snapshot>(pre_upgrade)
                .unwrap()
                .retention_deadline_ms,
            None
        );
        // Without a deadline the key is omitted entirely, so an old reader
        // never sees a new field it could reject.
        assert!(!serde_json::to_string(&snapshot)
            .unwrap()
            .contains("retention_deadline_ms"));
    }

    #[test]
    fn a_new_installation_is_recorded_but_not_bound_until_access_is_verified() {
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        snapshot.retry_at = 0;
        let old_identity = snapshot.identity.clone();
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let new_identity = old_identity.with_installation(999);
        assert_eq!(
            futures_lite_block_on(durable.accept(
                new_identity.clone(),
                "reinstall-hint",
                Some(Signal::Pull(7)),
                500,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, recorded) = durable.load().unwrap().unwrap();
        assert_eq!(recorded.identity, old_identity, "the binding is protected");
        assert_eq!(recorded.pending_installation, Some(999));
        assert_eq!(alarm.at_ms(), Some(500 + SLICE_MS));

        // A different repository is still refused outright.
        let wrong_repo = Identity::from_parts(999, 999, "acme", "other").unwrap();
        assert_eq!(
            futures_lite_block_on(durable.accept(
                wrong_repo,
                "wrong-repo",
                Some(Signal::Pull(7)),
                501,
            )),
            Ok(AcceptOutcome::IdentityMismatch)
        );

        // A successful token under the pending ID is the verified access that
        // binds it.
        let requests = Rc::new(RefCell::new(Vec::new()));
        let connector = SliceConnector {
            requests: requests.clone(),
            budget: Rc::new(Budget::default()),
            failure: None,
        };
        crate::platform::set_test_now(Some(1_000_000));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, bound) = durable.load().unwrap().unwrap();
        assert_eq!(bound.identity, new_identity);
        assert_eq!(bound.pending_installation, None);
        assert_eq!(
            requests.borrow().first().map(String::as_str),
            Some("https://api.github.com/app/installations/999/access_tokens"),
            "the pending installation proves itself with its own token"
        );
    }

    #[test]
    fn a_pending_installation_that_cannot_access_keeps_the_existing_binding() {
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        snapshot.retry_at = 0;
        snapshot.pending_installation = Some(999);
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(1_000_000));
        futures_lite_block_on(durable.run_slice(&RefusingConnector(404))).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(!after.dormant, "the stored binding must not be punished");
        assert_eq!(after.pending_installation, None);
        assert_eq!(after.uninstalled_failures, 0);
        assert_eq!(after.identity, identity(), "the old binding is kept");
        assert_eq!(alarm.at_ms(), Some(after.retry_at));
    }

    fn accept_removal(
        snapshot: Option<Snapshot>,
        installation: u64,
    ) -> (Option<Snapshot>, AcceptOutcome, Option<u64>) {
        let store = match snapshot {
            Some(snapshot) => store_with_snapshot(snapshot),
            None => SqlStore::open(Connection::open_in_memory().unwrap()).unwrap(),
        };
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        alarm.0.set(Some(77));
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(500));
        let outcome = futures_lite_block_on(durable.accept(
            identity(),
            "removal-1",
            Some(Signal::Removal { installation }),
            500,
        ))
        .unwrap();
        crate::platform::set_test_now(None);
        (
            durable.load().unwrap().map(|(_, snapshot)| snapshot),
            outcome,
            alarm.at_ms(),
        )
    }

    #[test]
    fn matched_removal_sleeps_without_losing_queue_state() {
        let mut before = dormant_snapshot(true);
        before.dormant = false;
        before.dormant_reason = None;
        before.retry_at = 0;
        before.pending.insert(Signal::Checks("c".repeat(40)));
        let saved = before.clone();
        let (after, outcome, alarm_at) = accept_removal(Some(before), 456);
        assert_eq!(outcome, AcceptOutcome::Accepted);
        let after = after.unwrap();
        assert!(after.dormant);
        assert_eq!(after.dormant_reason, Some(DormantReason::Removed));
        assert_eq!(after.retry_at, 0);
        assert_eq!(
            after.retention_deadline_ms,
            Some(500 + crate::orchestration::RETENTION_WINDOW_MS),
            "a matched removal starts the fixed deletion window"
        );
        assert_eq!(
            alarm_at,
            Some(77),
            "an already-earlier validation timer is preserved"
        );
        assert_eq!(after.coordinator, saved.coordinator);
        assert_eq!(after.pending, saved.pending);
        assert_eq!(
            after.bootstrap_panel_requests,
            saved.bootstrap_panel_requests
        );

        // A repeat delivery is a receipt duplicate and changes nothing,
        // including the deadline.
        let store = store_with_snapshot(saved.clone());
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(500));
        let first = futures_lite_block_on(durable.accept(
            identity(),
            "removal-dup",
            Some(Signal::Removal { installation: 456 }),
            500,
        ));
        assert_eq!(first, Ok(AcceptOutcome::Accepted));
        let second = futures_lite_block_on(durable.accept(
            identity(),
            "removal-dup",
            Some(Signal::Removal { installation: 456 }),
            501,
        ));
        assert_eq!(second, Ok(AcceptOutcome::Accepted));
        crate::platform::set_test_now(None);
        assert_eq!(
            alarm.at_ms(),
            Some(500 + SLICE_MS),
            "a duplicate removal does not move the validation"
        );
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(
            after.retention_deadline_ms,
            Some(500 + crate::orchestration::RETENTION_WINDOW_MS),
            "a duplicate removal does not extend the window"
        );
    }

    #[test]
    fn mismatched_missing_and_duplicate_removals_are_noops() {
        // Different installation: the stored binding wins.
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        let (after, outcome, _) = accept_removal(Some(snapshot.clone()), 99);
        assert_eq!(outcome, AcceptOutcome::Ignored);
        let after = after.unwrap();
        assert!(!after.dormant);
        assert_eq!(after.coordinator, snapshot.coordinator);

        // No state: a removal must not create a binding.
        let (after, outcome, alarm_at) = accept_removal(None, 2);
        assert_eq!(outcome, AcceptOutcome::Ignored);
        assert!(after.is_none());
        assert_eq!(
            alarm_at,
            Some(77),
            "an ignored removal leaves the alarm alone"
        );
    }

    #[test]
    fn a_removed_queue_only_wakes_for_a_relevant_event_and_keeps_its_queue() {
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        let (after, _, _) = accept_removal(Some(snapshot), 456);
        let mut snapshot = after.unwrap();

        crate::platform::set_test_now(Some(600));
        // Unrelated hints stay recorded but asleep.
        let store = store_with_snapshot(snapshot.clone());
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "after-removal-checks",
                Some(Signal::Checks("c".repeat(40))),
                600,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, still) = durable.load().unwrap().unwrap();
        assert!(still.dormant);
        assert_eq!(
            alarm.at_ms(),
            Some(600 + SLICE_MS),
            "the receipt schedules an independent access check"
        );

        // A queue label event is fresh work, but it is not itself proof that
        // the installation is back. Hold it durably and keep the access check.
        let saved = still.coordinator.clone();
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "after-removal-label",
                Some(Signal::PullLabel {
                    number: 7,
                    activity: LabelActivity {
                        login: Some("alice".into()),
                        added: true,
                        head_sha: "b".repeat(40),
                        label: Some("queue".into()),
                    },
                }),
                601,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let (_, held) = durable.load().unwrap().unwrap();
        assert!(
            held.dormant,
            "a label event alone does not wake retained state"
        );
        assert_eq!(held.dormant_reason, Some(DormantReason::Removed));
        assert_eq!(held.coordinator, saved);
        assert_eq!(
            held.retention_deadline_ms,
            Some(500 + crate::orchestration::RETENTION_WINDOW_MS)
        );
        assert_eq!(
            alarm.at_ms(),
            Some(600 + SLICE_MS),
            "the earliest access check is preserved"
        );
        snapshot = held;
        assert!(snapshot
            .pending
            .iter()
            .any(|signal| matches!(signal, Signal::PullLabel { number: 7, .. })));
        crate::platform::set_test_now(None);
    }

    fn comment_signal(command: &str, mention: &str) -> Signal {
        Signal::Comment(crate::coordinator::CommentCommand {
            comment_id: 9,
            number: 7,
            login: "alice".into(),
            user_id: 1,
            mention: mention.into(),
            command: command.into(),
        })
    }

    fn probe_snapshot(command: &str) -> Snapshot {
        let mut snapshot = dormant_snapshot(true);
        let state = snapshot.coordinator.as_mut().unwrap();
        state.pending_comments.insert(
            9,
            crate::coordinator::PendingComment {
                command: match comment_signal(command, "mergespan") {
                    Signal::Comment(command) => command,
                    _ => unreachable!(),
                },
                received_at_ms: 500,
                attempts: 0,
                next_attempt_at_ms: 500,
                in_flight: false,
                last_error: None,
                superseded_labels: Default::default(),
            },
        );
        snapshot.comment_probes.insert(9);
        snapshot
    }

    #[test]
    fn dormant_comment_gets_one_probe_and_only_a_recognized_verb_starts_it() {
        for (verb, expect_probe) in [
            ("queue", true),
            ("urgent", true),
            ("dequeue", true),
            ("refresh", true),
            ("help", true),
            ("bogus", false),
        ] {
            let mut snapshot = dormant_snapshot(true);
            snapshot.dormant_reason = Some(DormantReason::Removed);
            let store = store_with_snapshot(snapshot);
            let gate = Gate;
            let alarm = RecordingAlarm::default();
            let durable = Durable {
                store: &store,
                gate: &gate,
                alarm: &alarm,
            };
            assert_eq!(
                futures_lite_block_on(durable.accept(
                    identity(),
                    "probe-verb",
                    Some(comment_signal(verb, "mergespan")),
                    500,
                )),
                Ok(AcceptOutcome::Accepted)
            );
            let (_, after) = durable.load().unwrap().unwrap();
            assert!(
                after.dormant,
                "{verb}: still asleep until the probe proves auth"
            );
            assert_eq!(after.comment_probes.contains(&9), expect_probe, "{verb}");
            assert_eq!(
                alarm.at_ms(),
                Some(
                    500 + if expect_probe {
                        SLICE_MS
                    } else {
                        crate::orchestration::RETENTION_CHECK_INTERVAL_MS
                    }
                ),
                "{verb}"
            );
        }
    }

    #[test]
    fn a_failed_comment_probe_leaves_only_the_dormant_access_alarm() {
        let mut snapshot = probe_snapshot("queue");
        snapshot.pending.clear();
        snapshot.retry_at = 0;
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let seeded = durable.load().unwrap().unwrap().1;
        assert!(seeded.comment_probes.contains(&9), "probe must persist");
        assert!(seeded.dormant, "dormant must persist");
        crate::platform::set_test_now(Some(1_000_000));
        futures_lite_block_on(durable.run_slice(&RefusingConnector(503))).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.dormant);
        assert_eq!(after.dormant_reason, Some(DormantReason::NotInstalled));
        assert!(after.comment_probes.is_empty());
        assert_eq!(
            alarm.at_ms(),
            Some(1_000_000 + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
        );
        assert!(
            after
                .coordinator
                .as_ref()
                .is_some_and(|state| state.pending_comments.contains_key(&9)),
            "the command stays recorded but never wakes the queue"
        );
    }

    #[test]
    fn overlap_backstop_keeps_an_existing_access_alarm() {
        let store = store_with_snapshot(dormant_snapshot(false));
        let alarm = RecordingAlarm(Cell::new(Some(100)));
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        futures_lite_block_on(durable.backstop_overlap(100)).unwrap();
        assert_eq!(alarm.at_ms(), Some(100));
    }

    #[derive(Clone, Copy, Debug)]
    enum LifecycleRace {
        RemoveThen404,
        RemoveThen503,
        RemoveThenWakeThenSuccess,
    }

    #[derive(Clone)]
    struct LifecycleRacingConnector<'a> {
        durable: &'a Durable<'a, Connection, Gate, RecordingAlarm>,
        race: LifecycleRace,
        budget: Rc<Budget>,
        requests: Rc<RefCell<Vec<String>>>,
    }

    impl Transport for LifecycleRacingConnector<'_> {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.requests.borrow_mut().push(request.url.clone());
            assert!(request.url.ends_with("/access_tokens"));
            assert_eq!(
                self.durable
                    .accept(
                        identity(),
                        "race-removal",
                        Some(Signal::Removal { installation: 456 }),
                        RACE_NOW_MS,
                    )
                    .await,
                Ok(AcceptOutcome::Accepted)
            );
            if matches!(self.race, LifecycleRace::RemoveThenWakeThenSuccess) {
                assert_eq!(
                    self.durable
                        .accept(
                            identity(),
                            "race-wake",
                            Some(Signal::PullLabel {
                                number: 7,
                                activity: LabelActivity {
                                    login: Some("alice".into()),
                                    added: true,
                                    head_sha: "b".repeat(40),
                                    label: Some("queue".into()),
                                },
                            }),
                            RACE_NOW_MS + 1,
                        )
                        .await,
                    Ok(AcceptOutcome::Accepted)
                );
            }
            match self.race {
                LifecycleRace::RemoveThen404 => Ok(json_response(
                    404,
                    serde_json::json!({"message": "not found"}),
                )),
                LifecycleRace::RemoveThen503 => Ok(json_response(
                    503,
                    serde_json::json!({"message": "unavailable"}),
                )),
                LifecycleRace::RemoveThenWakeThenSuccess => Ok(json_response(
                    201,
                    serde_json::json!({"token": "synthetic", "expires_at": "2099-01-01T00:00:00Z"}),
                )),
            }
        }
    }

    impl Connector for LifecycleRacingConnector<'_> {
        type Error = ();
        type Transport = Budgeted<Self>;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
            Ok(GitHubApi::new(
                Budgeted::new(self.budget.clone(), self.clone()),
                SliceSigner,
            ))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            self.budget.retry_at()
        }
    }

    fn lifecycle_race(race: LifecycleRace) -> (Snapshot, Option<u64>, Rc<RefCell<Vec<String>>>) {
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        snapshot.retry_at = 0;
        snapshot.coordinator.as_mut().unwrap().next_reconcile_at_ms = 0;
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let requests = Rc::new(RefCell::new(Vec::new()));
        let connector = LifecycleRacingConnector {
            durable: &durable,
            race,
            budget: Rc::new(Budget::default()),
            requests: requests.clone(),
        };
        crate::platform::set_test_now(Some(RACE_NOW_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        (after, alarm.at_ms(), requests)
    }

    #[test]
    fn a_removal_during_connect_fences_late_404_and_503_without_rearming() {
        for race in [LifecycleRace::RemoveThen404, LifecycleRace::RemoveThen503] {
            let (after, alarm_at, requests) = lifecycle_race(race);
            assert!(after.dormant, "{race:?}");
            assert_eq!(after.dormant_reason, Some(DormantReason::Removed));
            assert_eq!(
                alarm_at,
                Some(RACE_NOW_MS + SLICE_MS),
                "{race:?} must keep only the removal's prompt validation"
            );
            assert_eq!(requests.borrow().len(), 1, "{race:?}: only the token");
        }
    }

    #[test]
    fn a_wake_after_removal_stays_held_until_access_is_verified() {
        let (after, alarm_at, requests) = lifecycle_race(LifecycleRace::RemoveThenWakeThenSuccess);
        assert!(after.dormant);
        assert_eq!(
            alarm_at,
            Some(RACE_NOW_MS + SLICE_MS),
            "the removal's prompt validation remains the earliest timer"
        );
        assert!(after.retention_deadline_ms.is_some());
        assert_eq!(
            requests.borrow().len(),
            1,
            "the selected work never issues its writes"
        );
        assert!(
            after
                .pending
                .iter()
                .any(|signal| matches!(signal, Signal::PullLabel { number: 7, .. })),
            "the wake signal remains durable for the next lifecycle"
        );
        assert_eq!(
            after.coordinator.as_ref().unwrap().last_reconcile_ms,
            None,
            "the stale slice did not run the selected full scan"
        );
    }

    struct Scenario<F>(F, Rc<Budget>);

    #[derive(Clone, Copy)]
    struct ScenarioTransport<F>(F);

    impl<F: AsyncFn(TransportRequest) -> TransportResponse> Transport for ScenarioTransport<F> {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            Ok((self.0)(request).await)
        }
    }

    impl<F: Copy + AsyncFn(TransportRequest) -> TransportResponse> Connector for Scenario<F> {
        type Error = ();
        type Transport = Budgeted<ScenarioTransport<F>>;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
            Ok(GitHubApi::new(
                Budgeted::new(self.1.clone(), ScenarioTransport(self.0)),
                SliceSigner,
            ))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            self.1.retry_at()
        }
    }

    #[test]
    fn lifecycle_regression_initialized_pause_does_not_wake_but_reconcile_does() {
        let store = store_with_snapshot(dormant_snapshot(true));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            alarm: &alarm,
            gate: &Gate,
        };
        let mut pause = panel("pause-dormant");
        pause.action = PanelAction::Pause {
            reason: "maintenance".into(),
        };
        assert!(matches!(
            futures_lite_block_on(durable.panel(500, identity(), pause)).unwrap(),
            PanelOutcome::Accepted(_)
        ));
        assert!(durable.load().unwrap().unwrap().1.dormant);
        assert_eq!(alarm.at_ms(), None);
        assert!(matches!(
            futures_lite_block_on(durable.panel(501, identity(), panel("wake"))).unwrap(),
            PanelOutcome::Accepted(_)
        ));
        let (_, awake) = durable.load().unwrap().unwrap();
        assert!(!awake.dormant);
        assert!(awake.coordinator.unwrap().core.manual_pause.is_some());
        assert_eq!(alarm.at_ms(), Some(501 + SLICE_MS));
    }

    #[test]
    fn lifecycle_regression_pending_comment_probes_survive_overlap_duplicate_and_busy() {
        let store = store_with_snapshot(dormant_snapshot(true));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            alarm: &alarm,
            gate: &Gate,
        };
        let mut valid = comment_signal("refresh", "mergespan");
        if let Signal::Comment(command) = &mut valid {
            command.comment_id = 10;
        }
        for (name, signal) in [
            ("wrong", comment_signal("queue", "another-app")),
            ("valid", valid.clone()),
        ] {
            assert_eq!(
                futures_lite_block_on(durable.accept(
                    identity(),
                    name,
                    Some(signal),
                    RACE_NOW_MS - SLICE_MS
                )),
                Ok(AcceptOutcome::Accepted)
            );
        }
        for id in 11..(11 + MAX_PENDING_COMMENTS as u64 - 2) {
            let Signal::Comment(mut unrelated) = comment_signal("bogus", "mergespan") else {
                unreachable!()
            };
            unrelated.comment_id = id;
            assert_eq!(
                futures_lite_block_on(durable.accept(
                    identity(),
                    &format!("comment-{id}"),
                    Some(Signal::Comment(unrelated)),
                    RACE_NOW_MS - SLICE_MS
                )),
                Ok(AcceptOutcome::Accepted)
            );
        }
        let Signal::Comment(mut busy) = comment_signal("queue", "mergespan") else {
            unreachable!()
        };
        busy.comment_id = 1000;
        let busy = Signal::Comment(busy);
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "busy",
                Some(busy.clone()),
                RACE_NOW_MS
            )),
            Ok(AcceptOutcome::Busy)
        );
        let requests = RefCell::new(Vec::new());
        let connector = Scenario(
            &async |request: TransportRequest| {
                assert!(
                    durable.load().unwrap().unwrap().1.dormant,
                    "authorization must not temporarily wake the queue"
                );
                requests.borrow_mut().push(request.url.clone());
                if request.url.ends_with("/access_tokens") {
                    alarm.0.set(None); // CF consumed an alarm while this request was in flight.
                    let time = crate::platform::now_ms().unwrap();
                    durable.backstop_overlap(time).await.unwrap();
                    assert_eq!(
                        alarm.at_ms(),
                        Some(time + BACKSTOP_MS),
                        "overlap must keep a backstop for pending probes"
                    );
                    assert_eq!(
                        durable
                            .accept(identity(), "valid", Some(valid.clone()), RACE_NOW_MS)
                            .await,
                        Ok(AcceptOutcome::Accepted)
                    );
                    return json_response(
                        201,
                        serde_json::json!({"token": "synthetic", "expires_at": "2099-01-01T00:00:00Z"}),
                    );
                }
                if request.url.ends_with("/app") {
                    return json_response(200, serde_json::json!({"id": 42, "slug": "mergespan"}));
                }
                if request.url.ends_with("/collaborators/alice/permission") {
                    return json_response(
                        200,
                        serde_json::json!({"permission": "write", "user": {"id": 1}}),
                    );
                }
                panic!("unexpected work while dormant: {}", request.url);
            },
            Rc::default(),
        );
        crate::platform::set_test_now(Some(RACE_NOW_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        assert!(durable.load().unwrap().unwrap().1.dormant);
        let next = alarm
            .at_ms()
            .expect("wrong mention must leave the newer probe scheduled");
        assert!(!requests
            .borrow()
            .iter()
            .any(|url| url.contains("/collaborators/")));
        assert_eq!(
            futures_lite_block_on(durable.accept(identity(), "busy", Some(busy), RACE_NOW_MS)),
            Ok(AcceptOutcome::Accepted)
        );
        crate::platform::set_test_now(Some(next));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert!(!durable.load().unwrap().unwrap().1.dormant);
        assert_eq!(
            requests
                .borrow()
                .iter()
                .filter(|url| url.contains("/collaborators/"))
                .count(),
            1
        );
    }

    #[test]
    fn lifecycle_regression_cold_dormant_authorizes_without_reading_config() {
        for (permission, returned_user, awake) in
            [("read", 1, false), ("write", 2, false), ("write", 1, true)]
        {
            let store = store_with_snapshot(dormant_snapshot(false));
            let alarm = RecordingAlarm::default();
            let durable = Durable {
                store: &store,
                alarm: &alarm,
                gate: &Gate,
            };
            assert_eq!(
                futures_lite_block_on(durable.accept(
                    identity(),
                    "cold",
                    Some(comment_signal("queue", "mergespan")),
                    RACE_NOW_MS - SLICE_MS
                )),
                Ok(AcceptOutcome::Accepted)
            );
            let calls = RefCell::new(Vec::new());
            let connector = Scenario(
                &async |request: TransportRequest| {
                    assert!(durable.load().unwrap().unwrap().1.dormant);
                    calls.borrow_mut().push(request.url.clone());
                    if request.url.ends_with("/access_tokens") {
                        json_response(
                            201,
                            serde_json::json!({"token": "synthetic", "expires_at": "2099-01-01T00:00:00Z"}),
                        )
                    } else if request.url.ends_with("/app") {
                        json_response(200, serde_json::json!({"id": 42, "slug": "mergespan"}))
                    } else if request.url.ends_with("/collaborators/alice/permission") {
                        json_response(
                            200,
                            serde_json::json!({"permission": permission, "user": {"id": returned_user}}),
                        )
                    } else {
                        panic!("dormant authorization must not bootstrap: {}", request.url);
                    }
                },
                Rc::default(),
            );
            crate::platform::set_test_now(Some(RACE_NOW_MS));
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
            let (_, after) = durable.load().unwrap().unwrap();
            assert_eq!(after.dormant, !awake);
            assert!(after.coordinator.is_none());
            assert_eq!(
                alarm.at_ms(),
                Some(
                    RACE_NOW_MS
                        + if awake {
                            SLICE_MS
                        } else {
                            crate::orchestration::RETENTION_CHECK_INTERVAL_MS
                        }
                )
            );
            crate::platform::set_test_now(None);
            assert_eq!(calls.into_inner().len(), 3);
        }
    }

    #[test]
    fn lifecycle_regression_bootstrap_dormancy_needs_positive_evidence() {
        for (branch_status, rules_status, rules_body, file, dormant) in [
            (404, 200, "[]", None, false),
            (200, 404, r#"{"message":"Not Found"}"#, None, false),
            (200, 422, r#"{"message":"Validation Failed"}"#, None, false),
            (200, 503, r#"{"message":"Unavailable"}"#, None, false),
            (200, 200, "[]", None, true),
            (
                200,
                200,
                r#"[{"type":"required_status_checks","parameters":{}}]"#,
                None,
                false,
            ),
            (
                200,
                200,
                r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"mergespan"}]}}]"#,
                None,
                true,
            ),
            (200, 200, "[]", Some("Ww=="), true), // invalid TOML: [
            (
                200,
                200,
                "[]",
                Some("YmFzZT0nb3RoZXInCnJlcXVpcmVkX2NoZWNrcz1bJ2J1aWxkJ10="),
                true,
            ),
        ] {
            let store = store_with_snapshot(Snapshot::new(identity()));
            let alarm = RecordingAlarm::default();
            let durable = Durable {
                store: &store,
                alarm: &alarm,
                gate: &Gate,
            };
            let fallback = SliceTransport {
                requests: Rc::default(),
                failure: None,
            };
            let a = "a".repeat(40);
            let tree = "f".repeat(40);
            let connector = Scenario(
                &async |request: TransportRequest| {
                    let path = request.url.split('?').next().unwrap();
                    if path.ends_with("/rules/branches/main") {
                        return json_response(
                            rules_status,
                            serde_json::from_str(rules_body).unwrap(),
                        );
                    }
                    if path.ends_with("/branches/main") && branch_status != 200 {
                        return json_response(
                            branch_status,
                            serde_json::json!({"message": "Not Found"}),
                        );
                    }
                    if path.ends_with("/contents/.github/mergespan.toml") {
                        return match file {
                            Some(content) => json_response(
                                200,
                                serde_json::json!({"type": "file", "encoding": "base64", "content": content, "sha": tree, "path": ".github/mergespan.toml", "size": 20}),
                            ),
                            None => json_response(404, serde_json::json!({"message": "Not Found"})),
                        };
                    }
                    if path.ends_with(&format!("/git/trees/{a}")) {
                        return json_response(
                            200,
                            serde_json::json!({"sha": a, "tree": [], "truncated": false}),
                        );
                    }
                    fallback.send(request).await.unwrap()
                },
                Rc::default(),
            );
            crate::platform::set_test_now(Some(RACE_NOW_MS));
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
            crate::platform::set_test_now(None);
            let (_, after) = durable.load().unwrap().unwrap();
            assert_eq!(
                after.dormant, dormant,
                "branch={branch_status} rules={rules_status} {rules_body} file={file:?}"
            );
            assert_eq!(
                alarm.at_ms(),
                Some(if dormant {
                    RACE_NOW_MS + crate::orchestration::RETENTION_CHECK_INTERVAL_MS
                } else {
                    after.retry_at
                })
            );
        }
    }

    #[test]
    fn lifecycle_regression_candidate_dispatch_stops_after_removal_even_if_reawakened() {
        use crate::coordinator::{PullRequestFetch, WebhookHint};
        use mergespan_core::{HeadActor, PrState, PullRequestObservation};
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        for wake in [false, true] {
            let config = mergespan_core::config::Config::from_toml(
                "required_checks = ['build']\nsame_repo_only = true\nci_mode = 'queue_only'",
            )
            .unwrap();
            let mut queue = Coordinator::new("acme/demo", config, Some(a.clone()));
            queue.on_webhook_hint(RACE_NOW_MS, WebhookHint::PullRequest { number: 7 });
            let work = queue.on_alarm(RACE_NOW_MS).unwrap();
            queue
                .apply_work(
                    RACE_NOW_MS,
                    work.key,
                    WorkResult::PullRequest(PullRequestFetch::Found(PullRequestObservation {
                        number: 7,
                        state: PrState::Open,
                        draft: false,
                        base_ref: "main".into(),
                        base_repo_full_name: "acme/demo".into(),
                        head_repo_full_name: "acme/demo".into(),
                        head_sha: b.clone(),
                        base_sha: a.clone(),
                        labels: ["queue".into()].into(),
                        head_actor: HeadActor::External,
                        seq: work.seq,
                    })),
                )
                .unwrap();
            let mut snapshot = Snapshot::new(identity());
            snapshot.coordinator = Some(queue.state().clone());
            let store = store_with_snapshot(snapshot);
            let alarm = RecordingAlarm::default();
            let durable = Durable {
                store: &store,
                alarm: &alarm,
                gate: &Gate,
            };
            let requests = RefCell::new(Vec::new());
            let fallback = SliceTransport {
                requests: Rc::default(),
                failure: None,
            };
            let connector = Scenario(
                &async |request: TransportRequest| {
                    let path = request.url.split('?').next().unwrap();
                    requests
                        .borrow_mut()
                        .push((request.method, path.to_owned()));
                    if path.ends_with("/pulls/7") {
                        return json_response(
                            200,
                            serde_json::json!({"number": 7, "state": "open", "draft": false, "merged": false, "labels": [{"name": "queue"}], "head": {"sha": b, "ref": "topic", "repo": {"id": 123, "full_name": "acme/demo"}}, "base": {"sha": a, "ref": "main", "repo": {"id": 123, "full_name": "acme/demo"}}}),
                        );
                    }
                    if path.ends_with("/branches/mergespan%2Fqueue%2F7") {
                        assert_eq!(
                            durable
                                .accept(
                                    identity(),
                                    "during-ref-read",
                                    Some(Signal::Removal { installation: 456 }),
                                    RACE_NOW_MS
                                )
                                .await,
                            Ok(AcceptOutcome::Accepted)
                        );
                        if wake {
                            assert_eq!(
                                durable
                                    .accept(
                                        identity(),
                                        "after-ref-removal",
                                        Some(Signal::Reconcile),
                                        RACE_NOW_MS + 1
                                    )
                                    .await,
                                Ok(AcceptOutcome::Accepted)
                            );
                        }
                        return json_response(404, serde_json::json!({"message": "Not Found"}));
                    }
                    fallback.send(request).await.unwrap()
                },
                Rc::default(),
            );
            for _ in 0..8 {
                crate::platform::set_test_now(Some(RACE_NOW_MS));
                futures_lite_block_on(durable.run_slice(&connector)).unwrap();
                crate::platform::set_test_now(None);
                if requests
                    .borrow()
                    .last()
                    .is_some_and(|(_, path)| path.ends_with("/branches/mergespan%2Fqueue%2F7"))
                {
                    break;
                }
            }
            let requests = requests.into_inner();
            assert!(
                requests
                    .last()
                    .is_some_and(|(_, path)| path.ends_with("/branches/mergespan%2Fqueue%2F7")),
                "no dispatch after the ref lookup: {requests:?}"
            );
            assert!(
                durable.load().unwrap().unwrap().1.dormant,
                "retained state stays asleep until access is verified"
            );
            assert_eq!(
                alarm.at_ms(),
                Some(RACE_NOW_MS + SLICE_MS),
                "the removal's prompt validation remains the earliest timer"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Repository retention
    // -----------------------------------------------------------------------

    #[test]
    fn expired_retention_rejects_new_queue_work_without_rewriting_the_checkpoint() {
        let mut snapshot = retained_snapshot(DormantReason::Removed);
        snapshot.pending.insert(label_signal("queue"));
        let store = store_with_snapshot(snapshot);
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &RecordingAlarm::default(),
        };
        let oldest = durable.load().unwrap();
        let now = RETENTION_DEADLINE_MS;
        let _ = futures_lite_block_on(durable.accept(
            identity(),
            "late-label",
            Some(label_signal("urgent")),
            now,
        ))
        .unwrap();
        assert!(!store.delivery_receipt_exists("late-label").unwrap());
        assert_eq!(durable.load().unwrap(), oldest);
        assert!(matches!(
            futures_lite_block_on(durable.panel(
                now,
                identity(),
                PanelRequest {
                    request_id: "late-reconcile".into(),
                    actor: "alice".into(),
                    permission: Permission::Write,
                    pr: None,
                    action: PanelAction::Reconcile,
                    acknowledged: false,
                }
            ))
            .unwrap(),
            PanelOutcome::Rejected(_)
        ));
        assert_eq!(durable.load().unwrap(), oldest);
    }

    #[test]
    fn a_removal_is_not_committed_if_its_alarm_cannot_be_armed() {
        struct UnavailableAlarm;
        impl Alarm for UnavailableAlarm {
            type Error = TestError;
            async fn arm(&self, _: u64, _: bool) -> Result<(), Self::Error> {
                Err(TestError)
            }
            async fn purge_store(&self) -> Result<(), Self::Error> {
                panic!("unexpected purge")
            }
        }
        let store = seeded_store();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &UnavailableAlarm,
        };
        let before = durable.load().unwrap();
        assert!(futures_lite_block_on(durable.accept(
            identity(),
            "cannot-arm",
            Some(Signal::Removal { installation: 456 }),
            RETENTION_START_MS
        ))
        .is_err());
        assert!(!store.delivery_receipt_exists("cannot-arm").unwrap());
        assert_eq!(durable.load().unwrap(), before);
    }

    #[test]
    fn the_first_raw_receipt_does_not_make_a_stale_removal_authoritative() {
        let store = SqlStore::open(Connection::open_in_memory().unwrap()).unwrap();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &RecordingAlarm::default(),
        };
        futures_lite_block_on(durable.accept(
            identity(),
            "stale-hint",
            Some(Signal::Pull(7)),
            RETENTION_START_MS,
        ))
        .unwrap();
        let before = durable.load().unwrap().unwrap().1;
        futures_lite_block_on(durable.accept(
            identity(),
            "old-removal",
            Some(Signal::Removal { installation: 456 }),
            RETENTION_START_MS + 1000,
        ))
        .unwrap();
        let after = durable.load().unwrap().unwrap().1;
        assert_eq!(after, before);
        assert!(after.retention_deadline_ms.is_none());
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ProbeReply {
        Present,
        Absent,
        Unknown,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum LookupReply {
        Found(u64),
        Absent,
        Unknown,
    }

    /// Retention evidence fake. It overrides the two `Connector` seams so a
    /// test can describe exactly what the GitHub helper will report without
    /// reproducing its HTTP policy here.
    #[derive(Clone)]
    struct RetentionConnector {
        /// First probe of the stored installation.
        stored: ProbeReply,
        /// Every later probe of the stored installation.
        repeat: ProbeReply,
        /// Probe of any other (pending or name-resolved) installation.
        pending: ProbeReply,
        lookup: LookupReply,
        stored_probes: Rc<Cell<u32>>,
        calls: Rc<RefCell<Vec<String>>>,
        budget: Rc<Budget>,
    }

    impl Connector for RetentionConnector {
        type Error = ();
        type Transport = SliceTransport;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
            Ok(GitHubApi::new(
                SliceTransport {
                    requests: self.calls.clone(),
                    failure: None,
                },
                SliceSigner,
            ))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            self.budget.retry_at()
        }

        async fn repository_token_presence(
            &self,
            _app_id: u64,
            installation_id: u64,
            _repository_id: u64,
            _now_unix: u64,
        ) -> crate::orchestration::TokenPresence {
            self.calls
                .borrow_mut()
                .push(format!("token:{installation_id}"));
            let reply = if installation_id == identity().installation() {
                let probes = self.stored_probes.get();
                self.stored_probes.set(probes.saturating_add(1));
                if probes == 0 {
                    self.stored
                } else {
                    self.repeat
                }
            } else {
                self.pending
            };
            match reply {
                ProbeReply::Present => crate::orchestration::TokenPresence::Present,
                ProbeReply::Absent => crate::orchestration::TokenPresence::Absent,
                ProbeReply::Unknown => crate::orchestration::TokenPresence::Unknown,
            }
        }

        async fn repository_installation_lookup(
            &self,
            _app_id: u64,
            repo: &Repo,
            _now_unix: u64,
        ) -> crate::orchestration::InstallationLookup {
            self.calls
                .borrow_mut()
                .push(format!("lookup:{}", repo.full_name()));
            match self.lookup {
                LookupReply::Found(id) => crate::orchestration::InstallationLookup::Found(id),
                LookupReply::Absent => crate::orchestration::InstallationLookup::Absent,
                LookupReply::Unknown => crate::orchestration::InstallationLookup::Unknown,
            }
        }
    }

    type ScriptedResponse = (u16, Vec<(String, String)>, Vec<u8>);
    type ScriptedFixture = (u16, Vec<(String, String)>, serde_json::Value);

    /// Scripted transport for exercising the real GitHub helper through the
    /// engine's retention integration without a network.
    #[derive(Clone, Default)]
    struct ScriptedTransport {
        responses: Rc<RefCell<VecDeque<ScriptedResponse>>>,
        requests: Rc<RefCell<Vec<String>>>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<ScriptedFixture>) -> Self {
            Self {
                responses: Rc::new(RefCell::new(
                    responses
                        .into_iter()
                        .map(|(status, headers, body)| {
                            (status, headers, serde_json::to_vec(&body).unwrap())
                        })
                        .collect(),
                )),
                requests: Rc::new(RefCell::new(Vec::new())),
            }
        }
    }

    impl Transport for ScriptedTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.requests.borrow_mut().push(request.url.clone());
            let Some((status, headers, body)) = self.responses.borrow_mut().pop_front() else {
                return Err(TransportError::new("unexpected request"));
            };
            Ok(TransportResponse {
                status,
                headers,
                body,
            })
        }
    }

    /// Uses the real GitHub helper for both retention seams so tests exercise
    /// redirect following and 422 corroboration end to end.
    #[derive(Clone)]
    struct HelperConnector {
        transport: ScriptedTransport,
    }

    impl Connector for HelperConnector {
        type Error = ();
        type Transport = ScriptedTransport;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
            Ok(GitHubApi::new(self.transport.clone(), SliceSigner))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            0
        }

        async fn repository_token_presence(
            &self,
            app_id: u64,
            installation_id: u64,
            repository_id: u64,
            now_unix: u64,
        ) -> crate::orchestration::TokenPresence {
            let Ok(api) = self.api().await else {
                return crate::orchestration::TokenPresence::Unknown;
            };
            crate::orchestration::probe_repository_token(
                &api,
                app_id,
                installation_id,
                repository_id,
                now_unix,
            )
            .await
        }

        async fn repository_installation_lookup(
            &self,
            app_id: u64,
            repo: &Repo,
            now_unix: u64,
        ) -> crate::orchestration::InstallationLookup {
            let Ok(api) = self.api().await else {
                return crate::orchestration::InstallationLookup::Unknown;
            };
            crate::orchestration::route_repository_installation(&api, app_id, repo, now_unix).await
        }
    }

    fn redirect(location: &str) -> (u16, Vec<(String, String)>, serde_json::Value) {
        (
            301,
            vec![("location".into(), location.into())],
            serde_json::json!({}),
        )
    }

    const RETENTION_START_MS: u64 = 1_000_000;
    const RETENTION_DEADLINE_MS: u64 =
        RETENTION_START_MS + crate::orchestration::RETENTION_WINDOW_MS;

    /// A dormant queue whose fixed deletion window already started. This is
    /// the shape left behind by a matched removal or the seventh refusal.
    fn retained_snapshot(reason: DormantReason) -> Snapshot {
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant_reason = Some(reason);
        snapshot.retry_at = 0;
        snapshot.retention_deadline_ms = Some(RETENTION_DEADLINE_MS);
        snapshot
    }

    fn retention_connector(stored: ProbeReply, lookup: LookupReply) -> RetentionConnector {
        RetentionConnector {
            stored,
            repeat: stored,
            pending: ProbeReply::Absent,
            lookup,
            stored_probes: Rc::new(Cell::new(0)),
            calls: Rc::new(RefCell::new(Vec::new())),
            budget: Rc::new(Budget::default()),
        }
    }

    #[test]
    fn the_retention_window_starts_once_and_never_extends() {
        let mut snapshot = Snapshot::new(identity());
        snapshot.start_retention(1_000);
        snapshot.start_retention(50_000_000);
        assert_eq!(
            snapshot.retention_deadline_ms,
            Some(1_000 + crate::orchestration::RETENTION_WINDOW_MS)
        );

        // A second, distinct removal delivery during the same episode is
        // accepted but cannot move the deadline.
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(RETENTION_START_MS + 5_000_000));
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "removal-again",
                Some(Signal::Removal { installation: 456 }),
                RETENTION_START_MS + 5_000_000,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(after.retention_deadline_ms, Some(RETENTION_DEADLINE_MS));
    }

    #[test]
    fn the_seventh_definitive_refusal_starts_the_window_once() {
        let threshold = crate::orchestration::DORMANT_AFTER_FAILURES;
        let store = seeded_store();
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let connector = RefusingConnector(404);
        let mut now = 1_000_000;
        let mut deadline = None;
        for attempt in 1..=threshold {
            crate::platform::set_test_now(Some(now));
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
            let (_, snapshot) = durable.load().unwrap().unwrap();
            if attempt < threshold {
                assert!(!snapshot.dormant);
                assert_eq!(snapshot.retention_deadline_ms, None);
                now = snapshot.retry_at;
            } else {
                assert!(snapshot.dormant);
                deadline = snapshot.retention_deadline_ms;
                assert_eq!(
                    deadline,
                    Some(now + crate::orchestration::RETENTION_WINDOW_MS),
                    "the seventh definitive refusal starts the fixed window"
                );
                assert_eq!(
                    alarm.at_ms(),
                    Some(now + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
                );
            }
        }

        // The next wake is a recheck, not another refusal: it must not move
        // the deadline even though GitHub still answers 404.
        now += crate::orchestration::RETENTION_CHECK_INTERVAL_MS;
        crate::platform::set_test_now(Some(now));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(after.retention_deadline_ms, deadline);
        assert_eq!(
            alarm.at_ms(),
            Some(now + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
        );
    }

    #[test]
    fn a_fresh_receipt_keeps_the_deletion_deadline_and_does_not_wake_merge_work() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(RETENTION_START_MS + 1_000));
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "fresh-checks",
                Some(Signal::Checks("c".repeat(40))),
                RETENTION_START_MS + 1_000,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(after.dormant, "a non-waking event stays a recorded hint");
        assert_eq!(
            after.retention_deadline_ms,
            Some(RETENTION_DEADLINE_MS),
            "a signed receipt alone is not restoration evidence"
        );
        assert_eq!(
            alarm.at_ms(),
            Some(RETENTION_START_MS + 1_000 + SLICE_MS),
            "the receipt schedules a prompt independent access check"
        );
    }

    #[test]
    fn a_stale_same_install_removal_is_corrected_by_the_prompt_validation() {
        let mut snapshot = dormant_snapshot(true);
        snapshot.dormant = false;
        snapshot.dormant_reason = None;
        snapshot.retry_at = 0;
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let connector = retention_connector(ProbeReply::Present, LookupReply::Unknown);
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(RETENTION_START_MS));
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "stale-removal",
                Some(Signal::Removal { installation: 456 }),
                RETENTION_START_MS,
            )),
            Ok(AcceptOutcome::Accepted)
        );
        // The delivery only proves the App event; the removal is validated
        // against GitHub before the repository sleeps for the whole window.
        // That validation is an access-only probe: it clears a stale removal
        // but must not start merge work or treat queued state as current.
        crate::platform::set_test_now(Some(RETENTION_START_MS + SLICE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(
            after.dormant,
            "an access-only probe keeps the queue asleep instead of resuming stale work"
        );
        assert_eq!(after.retention_deadline_ms, None);
        assert_eq!(after.identity, identity(), "the same installation is kept");
        assert_eq!(after.pending_installation, None);
        assert_eq!(
            alarm.at_ms(),
            Some(RETENTION_START_MS + SLICE_MS + crate::orchestration::RETENTION_CHECK_INTERVAL_MS),
            "a dormant queue remains discoverable but runs only access checks"
        );
    }

    #[test]
    fn a_live_recheck_before_the_deadline_cancels_deletion() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let connector = retention_connector(ProbeReply::Present, LookupReply::Unknown);
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let now = RETENTION_START_MS + crate::orchestration::RETENTION_CHECK_INTERVAL_MS;
        crate::platform::set_test_now(Some(now));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert!(
            after.dormant,
            "an access-only recheck must not wake merge work"
        );
        assert_eq!(after.retention_deadline_ms, None);
        assert_eq!(after.pending_installation, None, "the same binding is kept");
        assert_eq!(
            alarm.at_ms(),
            Some(now + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
        );
        assert_eq!(connector.calls.borrow().len(), 1);
    }

    #[test]
    fn an_earlier_runtime_alarm_wins_the_daily_settle() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let alarm = TimedAlarm::default();
        // The runtime keeps an existing earlier slot through backstop and
        // settlement, even though its `arm` ignores `only_earlier` for the
        // non-backed-off path.
        alarm.at.set(Some(RETENTION_DEADLINE_MS - 5_000));
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = retention_connector(ProbeReply::Present, LookupReply::Unknown);
        let now = RETENTION_DEADLINE_MS - 10_000;
        crate::platform::set_test_now(Some(now));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(
            alarm.at.get(),
            Some(RETENTION_DEADLINE_MS - 5_000),
            "the daily settle must not bury an earlier runtime alarm"
        );
    }

    #[test]
    fn a_live_recheck_at_the_deadline_cancels_deletion_and_stays_dormant() {
        let mut snapshot = retained_snapshot(DormantReason::NotInstalled);
        snapshot.pending.insert(label_signal("queue"));
        snapshot
            .pending
            .insert(comment_signal("queue", "mergespan"));
        snapshot.comment_probes.insert(17);
        let store = store_with_snapshot(snapshot);
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let connector = retention_connector(ProbeReply::Present, LookupReply::Unknown);
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(
            after.retention_deadline_ms, None,
            "a scoped success cancels the marker even at the deadline"
        );
        assert!(
            after.dormant,
            "restoration does not start queued work by itself"
        );
        assert!(
            after.comment_probes.is_empty(),
            "a stale probe cannot start work after restoration"
        );
        assert!(after.pending.contains(&label_signal("queue")));
        assert_eq!(
            alarm.at_ms(),
            Some(RETENTION_DEADLINE_MS + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
        );
        assert_eq!(connector.calls.borrow().len(), 1);
        assert_eq!(connector.calls.borrow()[0], "token:456");
    }

    #[test]
    fn ambiguous_evidence_never_purges_at_the_deadline() {
        for (stored, lookup) in [
            (ProbeReply::Unknown, LookupReply::Unknown),
            (ProbeReply::Unknown, LookupReply::Absent),
            (ProbeReply::Absent, LookupReply::Unknown),
        ] {
            let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
            let gate = Gate;
            let alarm = RecordingAlarm::default();
            let durable = Durable {
                store: &store,
                gate: &gate,
                alarm: &alarm,
            };
            let oldest = durable.load().unwrap();
            let connector = retention_connector(stored, lookup);
            crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
            crate::platform::set_test_now(None);
            assert_eq!(
                durable.load().unwrap(),
                oldest,
                "{stored:?}/{lookup:?} must retain the frozen checkpoint"
            );
            assert!(store.delivery_receipt_exists("seed").unwrap());
            assert_eq!(
                alarm.at_ms(),
                Some(RETENTION_DEADLINE_MS + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
            );
        }
    }

    #[test]
    fn an_unknown_first_stage_keeps_the_deadline_and_skips_the_name_route() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = retention_connector(ProbeReply::Unknown, LookupReply::Absent);
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(after.retention_deadline_ms, Some(RETENTION_DEADLINE_MS));
        assert!(store.delivery_receipt_exists("seed").unwrap());
        assert_eq!(connector.calls.borrow().len(), 1);
        assert_eq!(connector.calls.borrow()[0], "token:456");
        assert_eq!(
            alarm.at_ms(),
            Some(RETENTION_DEADLINE_MS + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
        );
    }

    #[test]
    fn a_pre_deadline_definitive_absence_keeps_the_window_and_skips_the_name_route() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let connector = retention_connector(ProbeReply::Absent, LookupReply::Absent);
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let now = RETENTION_DEADLINE_MS - 1_000;
        crate::platform::set_test_now(Some(now));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(after.retention_deadline_ms, Some(RETENTION_DEADLINE_MS));
        assert!(store.delivery_receipt_exists("seed").unwrap());
        assert_eq!(connector.calls.borrow().len(), 1);
        assert_eq!(connector.calls.borrow()[0], "token:456");
        assert!(
            connector
                .calls
                .borrow()
                .iter()
                .all(|call| !call.starts_with("lookup")),
            "the name route is only for a definitive answer at/after the deadline"
        );
        assert_eq!(alarm.at_ms(), Some(RETENTION_DEADLINE_MS));
    }

    #[test]
    fn definitive_absence_and_name_404_purge_every_row_and_timer() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let connector = retention_connector(ProbeReply::Absent, LookupReply::Absent);
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(durable.load().unwrap(), None);
        assert_eq!(store.load_state().unwrap(), None);
        assert_eq!(store.pending_count().unwrap(), 0);
        assert!(!store.delivery_receipt_exists("seed").unwrap());
        for table in [
            "delivery_receipts",
            "delivery_attempts",
            "queue_events",
            "outbox",
            "repository_state",
        ] {
            let rows = store
                .backend()
                .query(&format!("SELECT COUNT(*) FROM {table}"), &[])
                .unwrap();
            assert_eq!(rows[0].integer(0).unwrap(), 0, "{table} must be empty");
        }
        assert_eq!(alarm.at_ms(), None, "the timer is gone with the state");
        assert!(connector
            .calls
            .borrow()
            .iter()
            .any(|call| call == "lookup:acme/demo"));
    }

    #[test]
    fn definitive_absence_and_the_same_installation_lookup_purges() {
        // A new repository that reused the old name can be covered by the same
        // installation. The numeric scoped refusal still proves the stored
        // repository is absent, so this is not restoration.
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let connector = retention_connector(ProbeReply::Absent, LookupReply::Found(456));
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(durable.load().unwrap(), None);
        assert_eq!(alarm.at_ms(), None);
    }

    #[test]
    fn at_the_deadline_the_stored_installation_answers_before_a_pending_hint() {
        let mut snapshot = retained_snapshot(DormantReason::Removed);
        snapshot.pending_installation = Some(999);
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = RetentionConnector {
            stored: ProbeReply::Present,
            repeat: ProbeReply::Absent,
            pending: ProbeReply::Present,
            lookup: LookupReply::Absent,
            stored_probes: Rc::new(Cell::new(0)),
            calls: Rc::new(RefCell::new(Vec::new())),
            budget: Rc::new(Budget::default()),
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(after.retention_deadline_ms, None);
        assert_eq!(after.identity, identity());
        assert_eq!(after.pending_installation, None);
        assert!(after.dormant);
        assert_eq!(
            connector.calls.borrow().len(),
            1,
            "the pending hint must not be consulted before the stored answer"
        );
        assert_eq!(connector.calls.borrow()[0], "token:456");
    }

    #[test]
    fn a_pending_installation_cannot_rescue_a_stored_definite_refusal() {
        let mut snapshot = retained_snapshot(DormantReason::Removed);
        snapshot.pending_installation = Some(999);
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = RetentionConnector {
            stored: ProbeReply::Absent,
            repeat: ProbeReply::Absent,
            pending: ProbeReply::Present,
            lookup: LookupReply::Absent,
            stored_probes: Rc::new(Cell::new(0)),
            calls: Rc::new(RefCell::new(Vec::new())),
            budget: Rc::new(Budget::default()),
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(durable.load().unwrap(), None);
        assert_eq!(alarm.at_ms(), None);
        assert_eq!(connector.calls.borrow().len(), 2);
        assert_eq!(connector.calls.borrow()[0], "token:456");
        assert_eq!(connector.calls.borrow()[1], "lookup:acme/demo");
    }

    #[test]
    fn definitive_absence_and_same_install_second_success_cancels() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = RetentionConnector {
            stored: ProbeReply::Absent,
            repeat: ProbeReply::Present,
            pending: ProbeReply::Absent,
            lookup: LookupReply::Found(456),
            stored_probes: Rc::new(Cell::new(0)),
            calls: Rc::new(RefCell::new(Vec::new())),
            budget: Rc::new(Budget::default()),
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(after.retention_deadline_ms, None);
        assert_eq!(after.identity, identity());
        assert!(after.dormant);
        assert!(store.delivery_receipt_exists("seed").unwrap());
        let calls = connector.calls.borrow();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], "token:456");
        assert_eq!(calls[1], "lookup:acme/demo");
        assert_eq!(calls[2], "token:456");
    }

    #[test]
    fn definitive_absence_and_a_new_installation_second_success_cancels() {
        let mut snapshot = retained_snapshot(DormantReason::Removed);
        snapshot.identity = Identity::from_parts(123, 456, "acme", "old-name").unwrap();
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = RetentionConnector {
            stored: ProbeReply::Absent,
            repeat: ProbeReply::Absent,
            pending: ProbeReply::Present,
            lookup: LookupReply::Found(999),
            stored_probes: Rc::new(Cell::new(0)),
            calls: Rc::new(RefCell::new(Vec::new())),
            budget: Rc::new(Budget::default()),
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(after.retention_deadline_ms, None);
        assert_eq!(after.identity.installation(), 999);
        assert_eq!(after.pending_installation, None);
        assert!(after.dormant);
        let calls = connector.calls.borrow();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], "token:456");
        assert_eq!(calls[1], "lookup:acme/old-name");
        assert_eq!(calls[2], "token:999");
    }

    #[test]
    fn definitive_absence_and_a_new_installation_second_refusal_purges() {
        let mut snapshot = retained_snapshot(DormantReason::Removed);
        snapshot.identity = Identity::from_parts(123, 456, "acme", "old-name").unwrap();
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = RetentionConnector {
            stored: ProbeReply::Absent,
            repeat: ProbeReply::Absent,
            pending: ProbeReply::Absent,
            lookup: LookupReply::Found(999),
            stored_probes: Rc::new(Cell::new(0)),
            calls: Rc::new(RefCell::new(Vec::new())),
            budget: Rc::new(Budget::default()),
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(durable.load().unwrap(), None);
        assert_eq!(alarm.at_ms(), None);
    }

    #[test]
    fn a_new_installation_second_unknown_keeps_the_deadline_and_alarm() {
        let mut snapshot = retained_snapshot(DormantReason::Removed);
        snapshot.identity = Identity::from_parts(123, 456, "acme", "old-name").unwrap();
        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = RetentionConnector {
            stored: ProbeReply::Absent,
            repeat: ProbeReply::Absent,
            pending: ProbeReply::Unknown,
            lookup: LookupReply::Found(999),
            stored_probes: Rc::new(Cell::new(0)),
            calls: Rc::new(RefCell::new(Vec::new())),
            budget: Rc::new(Budget::default()),
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(after.retention_deadline_ms, Some(RETENTION_DEADLINE_MS));
        assert!(after.dormant);
        assert!(store.delivery_receipt_exists("seed").unwrap());
        assert_eq!(
            alarm.at_ms(),
            Some(RETENTION_DEADLINE_MS + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
        );
    }

    #[test]
    fn a_renamed_repository_lookup_follows_same_origin_redirects_and_purges() {
        let transport = ScriptedTransport::new(vec![
            (404, Vec::new(), serde_json::json!({})),
            redirect("/repos/acme/new-name/installation"),
            (200, Vec::new(), serde_json::json!({"id": 456})),
            (404, Vec::new(), serde_json::json!({})),
        ]);
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = HelperConnector {
            transport: transport.clone(),
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(durable.load().unwrap(), None);
        assert_eq!(alarm.at_ms(), None);
        let requests = transport.requests.borrow();
        assert_eq!(requests.len(), 4);
        assert!(requests[1].ends_with("/repos/acme/demo/installation"));
        assert!(
            requests[2].ends_with("/repos/acme/new-name/installation"),
            "the documented rename redirect is followed: {requests:?}"
        );
        assert!(
            requests[3].ends_with("/app/installations/456/access_tokens"),
            "the resolved installation is probed a second time: {requests:?}"
        );
    }

    #[test]
    fn a_confirmed_422_absence_purges_after_the_name_route_agrees() {
        let transport = ScriptedTransport::new(vec![
            (
                422,
                Vec::new(),
                serde_json::json!({"message": "validation failed"}),
            ),
            (201, Vec::new(), serde_json::json!({"token": "synthetic"})),
            (
                200,
                Vec::new(),
                serde_json::json!({"total_count": 1, "repositories": [{"id": 999, "full_name": "acme/other"}]}),
            ),
            (404, Vec::new(), serde_json::json!({})),
        ]);
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let connector = HelperConnector {
            transport: transport.clone(),
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(durable.load().unwrap(), None);
        assert_eq!(alarm.at_ms(), None);
        assert_eq!(transport.requests.borrow().len(), 4);
    }

    #[test]
    fn a_generic_422_is_never_absence_without_a_complete_same_scope_listing() {
        let cases = [
            // The listing still contains the numeric repository.
            vec![
                (
                    422,
                    Vec::new(),
                    serde_json::json!({"message": "validation failed"}),
                ),
                (201, Vec::new(), serde_json::json!({"token": "synthetic"})),
                (
                    200,
                    Vec::new(),
                    serde_json::json!({"total_count": 1, "repositories": [{"id": 123, "full_name": "acme/demo"}]}),
                ),
            ],
            // An incomplete listing is not proof.
            vec![
                (
                    422,
                    Vec::new(),
                    serde_json::json!({"message": "validation failed"}),
                ),
                (201, Vec::new(), serde_json::json!({"token": "synthetic"})),
                (
                    200,
                    Vec::new(),
                    serde_json::json!({"total_count": 2, "repositories": [{"id": 999, "full_name": "acme/other"}]}),
                ),
            ],
            // The corroborating listing itself failed.
            vec![
                (
                    422,
                    Vec::new(),
                    serde_json::json!({"message": "validation failed"}),
                ),
                (201, Vec::new(), serde_json::json!({"token": "synthetic"})),
                (503, Vec::new(), serde_json::json!({})),
            ],
        ];
        for responses in cases {
            let transport = ScriptedTransport::new(responses);
            let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
            let alarm = RecordingAlarm::default();
            let durable = Durable {
                store: &store,
                gate: &Gate,
                alarm: &alarm,
            };
            let connector = HelperConnector {
                transport: transport.clone(),
            };
            crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
            crate::platform::set_test_now(None);
            let (_, after) = durable.load().unwrap().unwrap();
            assert_eq!(
                after.retention_deadline_ms,
                Some(RETENTION_DEADLINE_MS),
                "an unconfirmed 422 must retain the deadline"
            );
            assert!(store.delivery_receipt_exists("seed").unwrap());
            assert_eq!(
                transport.requests.borrow().len(),
                3,
                "an ambiguous 422 never reaches the name route"
            );
        }
    }

    #[test]
    fn an_unknown_recheck_defers_without_moving_the_deadline() {
        for now in [
            RETENTION_START_MS + crate::orchestration::RETENTION_CHECK_INTERVAL_MS,
            RETENTION_DEADLINE_MS,
        ] {
            let store = store_with_snapshot(retained_snapshot(DormantReason::NotInstalled));
            let gate = Gate;
            let alarm = RecordingAlarm::default();
            let durable = Durable {
                store: &store,
                gate: &gate,
                alarm: &alarm,
            };
            let connector = retention_connector(ProbeReply::Unknown, LookupReply::Unknown);
            crate::platform::set_test_now(Some(now));
            futures_lite_block_on(durable.run_slice(&connector)).unwrap();
            crate::platform::set_test_now(None);
            let (_, after) = durable.load().unwrap().unwrap();
            assert_eq!(
                after.retention_deadline_ms,
                Some(RETENTION_DEADLINE_MS),
                "an inconclusive answer must not move the deadline"
            );
            let expected = if now >= RETENTION_DEADLINE_MS {
                now + crate::orchestration::RETENTION_CHECK_INTERVAL_MS
            } else {
                RETENTION_DEADLINE_MS.min(now + crate::orchestration::RETENTION_CHECK_INTERVAL_MS)
            };
            assert_eq!(
                alarm.at_ms(),
                Some(expected),
                "a failed final check waits a full interval instead of spinning"
            );
        }
    }

    #[derive(Clone)]
    struct RetentionRacingConnector<'a> {
        durable: &'a Durable<'a, Connection, Gate, RecordingAlarm>,
        calls: Rc<RefCell<Vec<String>>>,
        budget: Rc<Budget>,
    }

    impl Connector for RetentionRacingConnector<'_> {
        type Error = ();
        type Transport = SliceTransport;
        type Signer = SliceSigner;

        async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
            Ok(GitHubApi::new(
                SliceTransport {
                    requests: self.calls.clone(),
                    failure: None,
                },
                SliceSigner,
            ))
        }

        fn app_id(&self) -> Option<u64> {
            Some(42)
        }

        fn retry_at(&self) -> u64 {
            self.budget.retry_at()
        }

        async fn repository_token_presence(
            &self,
            _app_id: u64,
            installation_id: u64,
            _repository_id: u64,
            _now_unix: u64,
        ) -> crate::orchestration::TokenPresence {
            self.calls
                .borrow_mut()
                .push(format!("token:{installation_id}"));
            crate::orchestration::TokenPresence::Absent
        }

        async fn repository_installation_lookup(
            &self,
            _app_id: u64,
            _repo: &Repo,
            _now_unix: u64,
        ) -> crate::orchestration::InstallationLookup {
            self.calls.borrow_mut().push("lookup".into());
            // The fresh delivery arrives while the at-deadline check is in
            // flight. Restore the decision clock before returning so the
            // gate sees the newer revision at the deadline.
            crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS - 500));
            let accepted = self
                .durable
                .accept(
                    identity(),
                    "race-fresh",
                    Some(Signal::Pull(7)),
                    RETENTION_DEADLINE_MS - 500,
                )
                .await;
            crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
            assert_eq!(accepted, Ok(AcceptOutcome::Accepted));
            crate::orchestration::InstallationLookup::Found(456)
        }
    }

    #[test]
    fn a_fresh_event_fences_a_concurrent_at_deadline_check() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let calls = Rc::new(RefCell::new(Vec::new()));
        let connector = RetentionRacingConnector {
            durable: &durable,
            calls: calls.clone(),
            budget: Rc::new(Budget::default()),
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(calls.borrow().len(), 3);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(
            after.retention_deadline_ms,
            Some(RETENTION_DEADLINE_MS),
            "a fresh receipt keeps the window and only fences the in-flight check"
        );
        assert!(after.pending.contains(&Signal::Pull(7)));
        assert!(store.delivery_receipt_exists("seed").unwrap());
        assert_eq!(
            alarm.at_ms(),
            Some(RETENTION_DEADLINE_MS + 500),
            "the accepted event keeps its own prompt check instead of being purged"
        );
    }

    struct DelayedGate {
        target: u64,
        calls: Cell<u32>,
    }

    impl Exclusive for DelayedGate {
        type Error = TestError;

        async fn exclusive<R, F>(&self, body: F) -> Result<R, Self::Error>
        where
            F: AsyncFnOnce() -> Result<R, Self::Error>,
        {
            let calls = self.calls.get() + 1;
            self.calls.set(calls);
            // The first entry selects the slice while the clock is still
            // before the deadline. The second is the retention decision; by
            // then the wall clock has crossed the deadline.
            if calls > 1 {
                crate::platform::set_test_now(Some(self.target));
            }
            body().await
        }
    }

    #[test]
    fn a_scoped_success_still_cancels_when_the_gate_opens_after_expiry() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let gate = DelayedGate {
            target: RETENTION_DEADLINE_MS + 5_000,
            calls: Cell::new(0),
        };
        let alarm = RecordingAlarm::default();
        let connector = retention_connector(ProbeReply::Present, LookupReply::Unknown);
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS - 1_000));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(
            after.retention_deadline_ms, None,
            "positive evidence cancels even if the gate opens later"
        );
        assert!(after.dormant);
        assert!(store.delivery_receipt_exists("seed").unwrap());
    }

    #[test]
    fn a_check_started_before_the_deadline_cannot_purge_after_it() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let gate = DelayedGate {
            target: RETENTION_DEADLINE_MS + 5_000,
            calls: Cell::new(0),
        };
        let alarm = RecordingAlarm::default();
        let connector = retention_connector(ProbeReply::Absent, LookupReply::Absent);
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS - 1_000));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        let (_, after) = durable.load().unwrap().unwrap();
        assert_eq!(
            after.retention_deadline_ms,
            Some(RETENTION_DEADLINE_MS),
            "a check that began before the deadline is not purge authority"
        );
        assert!(store.delivery_receipt_exists("seed").unwrap());
        assert_eq!(connector.calls.borrow().len(), 1);
        assert_eq!(connector.calls.borrow()[0], "token:456");
        assert!(
            connector
                .calls
                .borrow()
                .iter()
                .all(|call| !call.starts_with("lookup")),
            "the name route is not consulted for a pre-deadline check"
        );
        assert!(
            alarm.at_ms().is_some(),
            "the deferred check is re-armed, not left without a timer"
        );
    }

    #[test]
    fn a_never_initialized_retained_store_gets_a_window_and_probe() {
        let store = store_with_snapshot(Snapshot::new(identity()));
        let slices = refused_slices(&store, 404, 7);
        for (_, snapshot) in &slices[..6] {
            assert!(snapshot.retention_deadline_ms.is_none());
        }
        let (now, snapshot) = &slices[6];
        assert!(snapshot.coordinator.is_none() && snapshot.dormant);
        assert_eq!(
            snapshot.retention_deadline_ms,
            Some(now + crate::orchestration::RETENTION_WINDOW_MS)
        );
    }

    #[test]
    fn a_failed_cancellation_checkpoint_keeps_the_backstop_for_retry() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        store.backend().execute_batch("CREATE TRIGGER fail_checkpoint BEFORE UPDATE ON repository_state BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;").unwrap();
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        let oldest = durable.load().unwrap();
        let now = RETENTION_DEADLINE_MS - 5000;
        crate::platform::set_test_now(Some(now));
        assert!(
            futures_lite_block_on(durable.run_slice(&retention_connector(
                ProbeReply::Present,
                LookupReply::Unknown
            )))
            .is_err()
        );
        assert_eq!(durable.load().unwrap(), oldest);
        assert_eq!(alarm.at_ms(), Some(RETENTION_DEADLINE_MS));
        store
            .backend()
            .execute_batch("DROP TRIGGER fail_checkpoint")
            .unwrap();
        crate::platform::set_test_now(Some(now + 1000));
        futures_lite_block_on(durable.run_slice(&retention_connector(
            ProbeReply::Present,
            LookupReply::Unknown,
        )))
        .unwrap();
        crate::platform::set_test_now(None);
        assert!(durable
            .load()
            .unwrap()
            .unwrap()
            .1
            .retention_deadline_ms
            .is_none());
    }

    #[test]
    fn a_reused_object_recovers_schema_before_deduping_the_first_receipt() {
        let store = seeded_store();
        // Stand in for deleteAll dropping tables, not merely clearing rows.
        store.backend().execute_batch("DROP TABLE repository_state; DROP TABLE delivery_receipts; DROP TABLE delivery_attempts; DROP TABLE outbox; DROP TABLE queue_events;").unwrap();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &RecordingAlarm::default(),
        };
        assert_eq!(
            futures_lite_block_on(durable.accept(
                identity(),
                "after-schema-loss",
                Some(Signal::Pull(7)),
                RETENTION_START_MS
            )),
            Ok(AcceptOutcome::Accepted)
        );
        let after = durable.load().unwrap().unwrap().1;
        assert!(after.provisional_binding());
        assert!(
            after
                .delivery_log
                .iter()
                .any(|record| record.delivery_id == "after-schema-loss"),
            "the recovered store records the accepted delivery in the snapshot"
        );
    }

    #[test]
    fn a_restart_keeps_the_deadline_durable() {
        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        // A new process only has the store; the deadline comes back from JSON.
        let gate = Gate;
        let alarm = RecordingAlarm::default();
        let connector = retention_connector(ProbeReply::Absent, LookupReply::Unknown);
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        assert_eq!(
            durable.load().unwrap().unwrap().1.retention_deadline_ms,
            Some(RETENTION_DEADLINE_MS)
        );
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        futures_lite_block_on(durable.run_slice(&connector)).unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(
            durable.load().unwrap().unwrap().1.retention_deadline_ms,
            Some(RETENTION_DEADLINE_MS)
        );
        assert!(alarm.at_ms().is_some());
    }

    #[test]
    fn a_failed_runtime_owned_purge_keeps_the_checkpoint_and_timer_for_retry() {
        struct FailingOwnedAlarm(Cell<Option<u64>>);

        impl Alarm for FailingOwnedAlarm {
            type Error = TestError;

            async fn arm(&self, at_ms: u64, only_earlier: bool) -> Result<(), Self::Error> {
                self.0.set(Some(if only_earlier {
                    self.0.get().map_or(at_ms, |current| current.min(at_ms))
                } else {
                    at_ms
                }));
                Ok(())
            }

            async fn purge_store(&self) -> Result<(), Self::Error> {
                Err(TestError)
            }

            fn purge_owns_store(&self) -> bool {
                true
            }
        }

        let store = store_with_snapshot(retained_snapshot(DormantReason::Removed));
        let alarm = FailingOwnedAlarm(Cell::new(None));
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(RETENTION_DEADLINE_MS));
        assert!(
            futures_lite_block_on(durable.run_slice(&retention_connector(
                ProbeReply::Absent,
                LookupReply::Absent
            )))
            .is_err()
        );
        crate::platform::set_test_now(None);
        // The runtime-owned atomic purge failed, so nothing was removed and
        // the existing timer still retries.
        assert!(durable.load().unwrap().is_some());
        assert!(store.delivery_receipt_exists("seed").unwrap());
        assert!(alarm.0.get().is_some());
    }

    #[test]
    fn a_cancelled_episode_can_start_a_new_window_and_purge_later() {
        let mut snapshot = dormant_snapshot(true);
        snapshot.start_retention(RETENTION_START_MS);
        snapshot.cancel_retention();
        assert_eq!(snapshot.retention_deadline_ms, None);
        let restart = RETENTION_START_MS + 2 * crate::orchestration::RETENTION_WINDOW_MS;
        snapshot.start_retention(restart);
        let new_deadline = restart + crate::orchestration::RETENTION_WINDOW_MS;
        assert_eq!(snapshot.retention_deadline_ms, Some(new_deadline));

        let store = store_with_snapshot(snapshot);
        let alarm = RecordingAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &Gate,
            alarm: &alarm,
        };
        crate::platform::set_test_now(Some(new_deadline));
        futures_lite_block_on(durable.run_slice(&retention_connector(
            ProbeReply::Absent,
            LookupReply::Absent,
        )))
        .unwrap();
        crate::platform::set_test_now(None);
        assert_eq!(durable.load().unwrap(), None);
        assert_eq!(alarm.at_ms(), None);
    }

    /// Minimal block-on for futures that never await a real reactor.
    fn futures_lite_block_on<F: Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("test future yielded"),
        }
    }
}
