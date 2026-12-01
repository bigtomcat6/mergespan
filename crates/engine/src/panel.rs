//! Dashboard operator entry points.
//!
//! Every operation is expressed through the existing queue semantics:
//!
//! * **urgent** and **dequeue** add or remove the App-owned label and post a
//!   comment naming the operator. The webhook echo then drives the existing
//!   state machine; the core's reducer never gains a new transition.
//! * **reconcile** sets the next full reconciliation to "now".
//! * **resume** re-checks the pause, revokes a possibly-green App gate when a
//!   blocked squash left one behind, then feeds `Event::ResumeQueue`.
//!
//! Requests are idempotent by `request_id`: a replay returns the original
//! acceptance without enqueueing a second command or writing a second event.

use serde::{Deserialize, Serialize};

use mergespan_core::PrNumber;

/// Repository permission for the dashboard contract. The engine does not
/// authenticate; the runtime supplies the resolved value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Read,
    Write,
    Admin,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
        }
    }

    /// Parse the dashboard's permission names. Unknown values are `Read`.
    pub fn parse(value: &str) -> Self {
        match value {
            "admin" => Self::Admin,
            "write" => Self::Write,
            _ => Self::Read,
        }
    }

    /// Minimum permission for each operator action.
    pub fn allows(self, action: &PanelAction) -> bool {
        match action {
            PanelAction::Urgent
            | PanelAction::Dequeue
            | PanelAction::Reconcile
            | PanelAction::Enqueue { .. }
            | PanelAction::Pause { .. }
            | PanelAction::Unpause
            | PanelAction::Freeze { .. }
            | PanelAction::Unfreeze => matches!(self, Self::Write | Self::Admin),
            PanelAction::Resume => matches!(self, Self::Admin),
        }
    }
}

/// One dashboard operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelAction {
    Urgent,
    Dequeue,
    Reconcile,
    Resume,
    /// Add the queue label and optionally the urgent label.
    Enqueue {
        urgent: bool,
    },
    /// Independent Write-level manual pause.
    Pause {
        reason: String,
    },
    /// Clear the manual pause. The safety pause stays untouched.
    Unpause,
    /// Stop new squash handoffs but keep enrolling and validating.
    Freeze {
        reason: String,
    },
    /// Clear the freeze.
    Unfreeze,
}

impl PanelAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Urgent => "urgent",
            Self::Dequeue => "dequeue",
            Self::Reconcile => "reconcile",
            Self::Resume => "resume",
            Self::Enqueue { .. } => "enqueue",
            Self::Pause { .. } => "pause",
            Self::Unpause => "unpause",
            Self::Freeze { .. } => "freeze",
            Self::Unfreeze => "unfreeze",
        }
    }
}

/// One idempotent operator request. The `request_id` is the client's
/// `X-MergeSpan-Request-Id`; replaying it must not act twice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelRequest {
    pub request_id: String,
    pub action: PanelAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrNumber>,
    pub actor: String,
    pub permission: Permission,
    /// Resume only: the operator checked both safety boxes.
    #[serde(default)]
    pub acknowledged: bool,
}

/// Why an operator request was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelRejection {
    /// The repository has no persisted queue yet. Only a reconcile may
    /// initialize it.
    NotInitialized,
    /// The persisted snapshot belongs to a different repository identity.
    IdentityMismatch,
    PermissionDenied,
    /// The queue is not paused (or blocked), so resume is meaningless.
    NotPaused,
    /// The requested PR is not the paused one.
    PausedPullRequestMismatch,
    /// The requested PR is neither the active candidate nor queued.
    NotQueued,
    /// A squash handoff is already in flight; a label change cannot cancel it.
    MergeInProgress,
    /// Resume requires both acknowledgement boxes.
    AcknowledgmentRequired,
    /// The queue is fail-closed blocked; reconciliation cannot run.
    QueueBlocked,
    /// The same request id was used with a different action or PR.
    IdempotencyConflict,
    /// The blocked merge intent cannot prove which App gate to revoke; the
    /// queue stays paused for manual investigation.
    GateIdentityUnavailable,
    /// The request id or actor is empty.
    InvalidRequest,
    /// The last authoritative observation marked the pull request as a draft.
    DraftPullRequest,
    /// The last authoritative observation marked the pull request closed or
    /// merged.
    PullRequestClosed,
    /// The last authoritative observation targeted a different base branch
    /// than this queue's configured base.
    BaseMismatch,
    /// The last authoritative observation was from a fork while this queue
    /// requires same-repository pull requests.
    ForkNotSupported,
}

/// Accepted operator request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelAcceptance {
    pub request_id: String,
    /// True when the request id was already accepted.
    pub duplicate: bool,
    /// True when the effect is deferred: the queue stays paused until the
    /// App gate revocation is confirmed.
    pub deferred: bool,
}

/// Result of [`crate::coordinator::Coordinator::apply_panel_request`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PanelOutcome {
    Accepted(PanelAcceptance),
    Rejected(PanelRejection),
}

impl PanelOutcome {
    pub fn rejected(reason: PanelRejection) -> Self {
        Self::Rejected(reason)
    }
}

/// Comment posted on the pull request alongside a label operation.
pub(crate) fn operator_comment(action: PanelAction, actor: &str) -> String {
    match action {
        PanelAction::Urgent => format!(
            "MergeSpan moved this pull request to the front of the queue at @{actor}'s \
             request from the dashboard."
        ),
        PanelAction::Dequeue => format!(
            "@{actor} requested that MergeSpan remove this pull request from the queue via \
             the dashboard."
        ),
        PanelAction::Enqueue { .. }
        | PanelAction::Pause { .. }
        | PanelAction::Unpause
        | PanelAction::Freeze { .. }
        | PanelAction::Unfreeze
        | PanelAction::Reconcile
        | PanelAction::Resume => String::new(),
    }
}
