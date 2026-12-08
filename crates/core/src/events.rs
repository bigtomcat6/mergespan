//! Queue events emitted by the pure reducer.
//!
//! Events are the append-only history behind the dashboard read model. The
//! core emits them alongside state transitions; the runtime persists them in
//! the same transaction as the new state. Nothing here does I/O, reads a
//! clock or depends on a specific runtime, so the module compiles to
//! `wasm32-unknown-unknown`.
//!
//! # Invariants
//!
//! * An event is only produced by an applied, non-duplicate transition:
//!   duplicate deliveries, stale generations and out-of-order observations are
//!   filtered before the reducer reaches the code that emits.
//! * `QueueEvent` carries no secrets: logins, PR numbers, commit SHAs, check
//!   names and the sanitized message the queue already publishes.
//! * The reducer never emits an event for the runtime's own label echo when
//!   the runtime marks the observation as the App's own write. The panel
//!   operation records its single `source = panel` event instead.

use serde::{Deserialize, Serialize};

use crate::model::{Generation, PrNumber, Sha};
use crate::state::PauseReason;

/// Event kinds in the dashboard contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Enqueued,
    Urgent,
    CandidateCreated,
    CandidateRebuilt,
    Interrupted,
    ChecksPassed,
    Verified,
    Merged,
    Dequeued,
    Paused,
    Resumed,
    ReconcileRequested,
    ManualPaused,
    ManualResumed,
    Frozen,
    Unfrozen,
    CommandRequested,
    RepositoryRenamed,
}

/// Who caused the event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    /// MergeSpan itself: timers, reconciliation, merge results.
    System,
    /// A GitHub label change delivered by webhook.
    Label,
    /// An operator action from the dashboard.
    Panel,
    /// A command parsed from an issue comment.
    Comment,
}

/// Why a pull request left the queue. This is the exact set in the dashboard
/// contract; generic command failures are reported as [`DequeueReason::CheckFailed`]
/// because they are candidate-validation failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DequeueReason {
    LabelRemoved,
    Closed,
    Draft,
    ExternalPush,
    CheckFailed,
    TimedOut,
    MergeConflict,
    WorkflowPermission,
    Panel,
}

/// Why an active candidate was rebuilt instead of being merged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RebuildReason {
    /// The base branch head moved away from the candidate's base.
    BaseMoved,
    /// MergeSpan itself pushed a new head.
    HeadMoved,
    /// The final freshness read no longer matched the candidate.
    ReadinessChanged,
    /// A command reported that its evidence was stale.
    Stale,
}

/// Expected or actual post-merge values used by the pause row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeExpectation {
    pub parent: Sha,
    pub tree: Sha,
}

/// Who produced a title-and-author observation. Kept separate from
/// [`crate::model::PullRequestObservation`] so observation wire data embedded
/// in existing snapshots is unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationActor {
    /// Login carried by the verified webhook, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// True when this observation is the echo of MergeSpan's own write. The
    /// reducer then skips the label-sourced event: the panel operation already
    /// recorded exactly one `source = panel` event.
    #[serde(default)]
    pub is_self: bool,
}

/// Commit handles attached to an event. Unset fields are omitted from JSON.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventShas {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a: Option<Sha>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b: Option<Sha>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c: Option<Sha>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s: Option<Sha>,
}

/// Structured payload of one event. Serialized by the engine as the
/// `detail_json` object the dashboard reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventDetail {
    /// Pull request entered the queue.
    Enqueued {
        label: String,
        urgent: bool,
        /// One-based queue position.
        position: usize,
    },
    /// A queued pull request was promoted to the front.
    Urgent { position: usize },
    /// The candidate commit C exists and validation starts.
    CandidateCreated {
        base_sha: Sha,
        head_sha: Sha,
        candidate_sha: Sha,
        candidate_tree_sha: Sha,
    },
    /// An active candidate was abandoned and the pull request requeued.
    CandidateRebuilt {
        reason: RebuildReason,
        /// Generation whose candidate was discarded.
        retired_generation: Generation,
        base_sha: Option<Sha>,
        head_sha: Sha,
    },
    /// An urgent pull request preempted the active candidate in an older
    /// version. Retained for reading historical events; current transitions
    /// never emit it.
    Interrupted { by_pr: PrNumber, position: usize },
    /// Every required check passed on C.
    ChecksPassed { checks: Vec<String> },
    /// The freshness read matched, so the squash was authorized.
    Verified {
        candidate_sha: Sha,
        candidate_tree_sha: Sha,
    },
    /// The squash landed. `matched` is the post-merge reconciliation result.
    Merged {
        merge_sha: Sha,
        parent_sha: Sha,
        tree_sha: Sha,
        matched: bool,
    },
    /// The pull request left the queue.
    Dequeued {
        reason: DequeueReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failing_check: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details_url: Option<String>,
        /// Best-effort evidence that the failing required check also failed on
        /// the latest base head. Present only for that case; omitted everywhere
        /// else so normal dequeue rows keep their existing JSON shape.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_check_failure: Option<crate::model::BaseCheckFailure>,
        /// Head before and after an external push.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_head: Option<Sha>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_head: Option<Sha>,
    },
    /// The queue stopped. Post-merge pauses carry the expected and actual
    /// parent and tree.
    Paused {
        reason: PauseReason,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<MergeExpectation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actual: Option<MergeExpectation>,
    },
    /// Manual pause/freeze state changed. `reason` is trimmed and bounded by
    /// the reducer.
    ManualControl { reason: String, at_ms: u64 },
    /// A parsed command was accepted or rejected. This is the intent event;
    /// lifecycle `enqueued`/`dequeued` still appears only after an applied
    /// queue transition.
    CommandRequested {
        command: String,
        result: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// GitHub confirmed a new slug for the existing numeric binding.
    RepositoryRenamed { from: String, to: String },
    /// An operator action accepted by the engine. `reason` is set for a panel
    /// dequeue so the row still explains the dequeue.
    Panel {
        action: String,
        actor: String,
        permission: String,
        result: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<DequeueReason>,
    },
}

/// One append-only queue event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEvent {
    pub kind: EventKind,
    pub pr: Option<PrNumber>,
    pub generation: Option<Generation>,
    pub source: EventSource,
    /// Login of the operator or webhook sender, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// Client request id for a panel operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default)]
    pub shas: EventShas,
    pub detail: EventDetail,
}

impl QueueEvent {
    /// Build a system event with no actor and no request id.
    pub fn system(
        kind: EventKind,
        pr: Option<PrNumber>,
        generation: Option<Generation>,
        shas: EventShas,
        detail: EventDetail,
    ) -> Self {
        Self {
            kind,
            pr,
            generation,
            source: EventSource::System,
            actor: None,
            request_id: None,
            shas,
            detail,
        }
    }

    /// Build a label event attributed to the webhook sender.
    pub fn label(
        kind: EventKind,
        pr: PrNumber,
        generation: Option<Generation>,
        actor: Option<String>,
        shas: EventShas,
        detail: EventDetail,
    ) -> Self {
        Self {
            kind,
            pr: Some(pr),
            generation,
            source: EventSource::Label,
            actor,
            request_id: None,
            shas,
            detail,
        }
    }

    /// Build a panel event.
    pub fn panel(
        kind: EventKind,
        pr: Option<PrNumber>,
        generation: Option<Generation>,
        actor: String,
        request_id: String,
        detail: EventDetail,
    ) -> Self {
        Self {
            kind,
            pr,
            generation,
            source: EventSource::Panel,
            actor: Some(actor),
            request_id: Some(request_id),
            shas: EventShas::default(),
            detail,
        }
    }

    /// Build a comment-command event. `request_id` is `comment:<id>`.
    pub fn comment(
        kind: EventKind,
        pr: PrNumber,
        generation: Option<Generation>,
        actor: String,
        request_id: String,
        detail: EventDetail,
    ) -> Self {
        Self {
            kind,
            pr: Some(pr),
            generation,
            source: EventSource::Comment,
            actor: Some(actor),
            request_id: Some(request_id),
            shas: EventShas::default(),
            detail,
        }
    }
}

/// The reducer skips the label echo of its own write.
pub(crate) fn is_self_echo(actor: Option<&ObservationActor>) -> bool {
    actor.is_some_and(|actor| actor.is_self)
}
