//! Dashboard read model: pure functions over the persisted coordinator state
//! and the append-only event store.
//!
//! Nothing here authenticates or enforces repository visibility. The caller
//! resolves a [`Permission`] from the session and the GitHub collaborator
//! check; this module only shapes the payload.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use mergespan_core::{CandidatePhase, CheckStatus, PauseReason};

use crate::coordinator::{CoordinatorState, PrInfo};
use crate::events::DeliveryView;

pub use crate::panel::Permission;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "read_model_tests.rs"]
mod tests;

// ---------------------------------------------------------------------------
// State view
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// A candidate is being built, validated or merged.
    Running,
    /// No candidate and no pause.
    Idle,
    /// Fail-closed pause or command failure.
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Creating,
    Validating,
    Verifying,
    Merging,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitState {
    pub parent: String,
    pub tree: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PausedView {
    /// `post_merge_mismatch` or `command_failure`.
    pub reason: String,
    pub pr: Option<u64>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<CommitState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<CommitState>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckView {
    pub name: String,
    /// `queued`, `in_progress` or `completed`.
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at_ms: Option<u64>,
    pub completed_at_ms: Option<u64>,
    pub details_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveView {
    pub pr: u64,
    pub title: String,
    pub author: String,
    pub urgent: bool,
    pub generation: u64,
    pub phase: Phase,
    pub validation_started_at_ms: Option<u64>,
    pub timeout_minutes: u64,
    pub branch: String,
    pub a: Option<String>,
    pub b: String,
    pub c: Option<String>,
    pub checks: Vec<CheckView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntryView {
    pub position: usize,
    pub pr: u64,
    pub title: String,
    pub author: String,
    pub urgent: bool,
    pub interrupted: bool,
    pub enqueued_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStateView {
    pub status: Status,
    pub permission: Permission,
    pub last_reconcile_at_ms: Option<u64>,
    pub next_reconcile_at_ms: Option<u64>,
    pub paused: Option<PausedView>,
    pub manual_pause: Option<ManualHoldView>,
    pub freeze: Option<ManualHoldView>,
    pub active: Option<ActiveView>,
    pub queue: Vec<QueueEntryView>,
    pub blocked: Vec<BlockedView>,
    /// Why the repository is sleeping. Omitted while awake or on old payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dormant_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualHoldView {
    pub reason: String,
    pub actor: String,
    pub at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedView {
    pub pr: u64,
    pub title: String,
    pub author: String,
    pub reasons: Vec<String>,
    pub observed_at_ms: Option<u64>,
}

pub fn state_view(state: &CoordinatorState, permission: Permission, now_ms: u64) -> RepoStateView {
    state_view_with_dormant(state, permission, now_ms, None)
}

/// State view with the runtime snapshot's dormant reason. A sleeping queue
/// has no next-reconcile instant because no alarm exists.
pub fn state_view_with_dormant(
    state: &CoordinatorState,
    permission: Permission,
    now_ms: u64,
    dormant_reason: Option<String>,
) -> RepoStateView {
    let paused = pause_view(state);
    let status = if paused.is_some() {
        Status::Paused
    } else if state.core.active.is_some() {
        Status::Running
    } else {
        Status::Idle
    };
    RepoStateView {
        status,
        permission,
        last_reconcile_at_ms: state.last_reconcile_ms,
        next_reconcile_at_ms: dormant_reason
            .is_none()
            .then(|| next_reconcile(state, now_ms))
            .flatten(),
        paused,
        manual_pause: state.core.manual_pause.as_ref().map(manual_hold_view),
        freeze: state.core.freeze.as_ref().map(manual_hold_view),
        active: active_view(state),
        queue: queue_views(state, now_ms),
        blocked: blocked_views(state),
        dormant_reason,
    }
}

/// Idle repository view without a coordinator document. Used before the first
/// successful connect and for a repository that is dormant from terminal
/// evidence, so diagnostics still explain why nothing is running.
pub fn idle_view(permission: Permission, dormant_reason: Option<String>) -> RepoStateView {
    RepoStateView {
        status: Status::Idle,
        permission,
        last_reconcile_at_ms: None,
        next_reconcile_at_ms: None,
        paused: None,
        manual_pause: None,
        freeze: None,
        active: None,
        queue: Vec::new(),
        blocked: Vec::new(),
        dormant_reason,
    }
}

fn manual_hold_view(hold: &mergespan_core::ManualHold) -> ManualHoldView {
    ManualHoldView {
        reason: hold.reason.clone(),
        actor: hold.actor.clone(),
        at_ms: hold.at_ms,
    }
}

/// Derive the display-only observed-ineligible list from already persisted
/// authoritative single-PR reads. It performs no GitHub call.
fn blocked_views(state: &CoordinatorState) -> Vec<BlockedView> {
    let mut blocked: Vec<BlockedView> = state
        .core
        .pull_requests
        .iter()
        .filter(|(_, record)| {
            record.state == mergespan_core::PrState::Open
                && record.has_label(&state.config.queue_label)
                && !record.is_eligible(&state.config)
        })
        .map(|(pr, record)| {
            let mut reasons = Vec::new();
            if record.draft {
                reasons.push("draft".to_owned());
            }
            if record.base_ref != state.config.base {
                reasons.push(format!(
                    "off base: {} (expected {})",
                    record.base_ref, state.config.base
                ));
            }
            if state.config.same_repo_only
                && (record.head_repo_full_name.is_empty()
                    || !record
                        .head_repo_full_name
                        .eq_ignore_ascii_case(&record.base_repo_full_name))
            {
                reasons.push("fork head (same_repo_only)".to_owned());
            }
            if record.state != mergespan_core::PrState::Open {
                reasons.push("closed".to_owned());
            }
            let info = state.pr_info.get(pr);
            BlockedView {
                pr: *pr,
                title: info.map(|info| info.title.clone()).unwrap_or_default(),
                author: info
                    .and_then(|info| info.author.clone())
                    .unwrap_or_default(),
                reasons,
                observed_at_ms: info.map(|info| info.updated_at_ms),
            }
        })
        .collect();
    blocked.sort_by(|left, right| {
        right
            .observed_at_ms
            .cmp(&left.observed_at_ms)
            .then_with(|| left.pr.cmp(&right.pr))
    });
    blocked.truncate(50);
    blocked
}

fn pause_view(state: &CoordinatorState) -> Option<PausedView> {
    if let Some(pause) = &state.core.paused {
        return Some(PausedView {
            reason: pause_reason(pause.reason),
            pr: pause.pr,
            message: pause.message.clone(),
            expected: pause.expected.as_ref().map(|value| CommitState {
                parent: value.parent.clone(),
                tree: value.tree.clone(),
            }),
            actual: pause.actual.as_ref().map(|value| CommitState {
                parent: value.parent.clone(),
                tree: value.tree.clone(),
            }),
        });
    }
    if let Some(drift) = &state.default_branch_drift {
        return Some(PausedView {
            reason: "default_branch_drift".to_owned(),
            pr: None,
            message: drift.message(),
            expected: None,
            actual: None,
        });
    }
    state.blocked.as_ref().map(|blocked| PausedView {
        reason: "command_failure".to_owned(),
        pr: blocked.pr,
        message: blocked.message.clone(),
        expected: None,
        actual: None,
    })
}

fn pause_reason(reason: PauseReason) -> String {
    match reason {
        PauseReason::PostMergeMismatch => "post_merge_mismatch".to_owned(),
        PauseReason::CommandFailure => "command_failure".to_owned(),
    }
}

fn next_reconcile(state: &CoordinatorState, now_ms: u64) -> Option<u64> {
    if state.core.paused.is_some() || state.blocked.is_some() {
        return None;
    }
    Some(
        state
            .next_reconcile_at_ms
            .max(state.reconcile_requested_at_ms.unwrap_or(0))
            .max(now_ms),
    )
}

fn active_view(state: &CoordinatorState) -> Option<ActiveView> {
    let active = state.core.active.as_ref()?;
    let info = state.pr_info.get(&active.pr);
    let record = state.core.pull_requests.get(&active.pr);
    let checks = state
        .active_checks
        .as_ref()
        .filter(|checks| {
            checks.pr == active.pr
                && checks.generation == active.generation
                && checks.candidate_sha == active.candidate_sha.clone().unwrap_or_default()
        })
        .map(|checks| {
            checks
                .checks
                .iter()
                .map(|check| CheckView {
                    name: check.name.clone(),
                    status: check_status(&check.status),
                    conclusion: conclusion(&check.status),
                    started_at_ms: (check.started_at_ms != 0).then_some(check.started_at_ms),
                    completed_at_ms: None,
                    details_url: check.details_url.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ActiveView {
        pr: active.pr,
        title: info.map(|info| info.title.clone()).unwrap_or_default(),
        author: info
            .and_then(|info| info.author.clone())
            .unwrap_or_default(),
        urgent: record.is_some_and(|record| record.has_label(&state.config.urgent_label)),
        generation: active.generation,
        phase: phase(&active.phase),
        validation_started_at_ms: active.validation_started_at_ms,
        timeout_minutes: state.config.timeout_minutes,
        branch: active.branch.clone(),
        a: active.base_sha.clone(),
        b: active.pr_head_sha.clone(),
        c: active.candidate_sha.clone(),
        checks,
    })
}

fn phase(phase: &CandidatePhase) -> Phase {
    match phase {
        CandidatePhase::Creating { .. } | CandidatePhase::ProvingReuse { .. } => Phase::Creating,
        CandidatePhase::Validating => Phase::Validating,
        CandidatePhase::Verifying { .. } => Phase::Verifying,
        CandidatePhase::PreparingMerge { .. } | CandidatePhase::Merging { .. } => Phase::Merging,
    }
}

fn check_status(status: &CheckStatus) -> String {
    match status {
        CheckStatus::Queued => "queued".to_owned(),
        CheckStatus::InProgress => "in_progress".to_owned(),
        CheckStatus::Completed { .. } => "completed".to_owned(),
    }
}

fn conclusion(status: &CheckStatus) -> Option<String> {
    match status {
        CheckStatus::Completed { conclusion } => Some(
            match conclusion {
                mergespan_core::CheckConclusion::Success => "success",
                mergespan_core::CheckConclusion::Failure => "failure",
                mergespan_core::CheckConclusion::Neutral => "neutral",
                mergespan_core::CheckConclusion::Cancelled => "cancelled",
                mergespan_core::CheckConclusion::TimedOut => "timed_out",
                mergespan_core::CheckConclusion::Skipped => "skipped",
                mergespan_core::CheckConclusion::ActionRequired => "action_required",
                mergespan_core::CheckConclusion::Stale => "stale",
            }
            .to_owned(),
        ),
        _ => None,
    }
}

fn queue_views(state: &CoordinatorState, now_ms: u64) -> Vec<QueueEntryView> {
    state
        .core
        .queue
        .iter()
        .enumerate()
        .filter_map(|(index, pr)| {
            let record = state.core.pull_requests.get(pr)?;
            let queued = record.queue?;
            let info = state.pr_info.get(pr);
            Some(QueueEntryView {
                position: index + 1,
                pr: *pr,
                title: info.map(|info| info.title.clone()).unwrap_or_default(),
                author: info
                    .and_then(|info| info.author.clone())
                    .unwrap_or_default(),
                urgent: queued.urgent,
                interrupted: queued.interrupted,
                enqueued_at_ms: state.queue_since.get(pr).copied().unwrap_or(now_ms),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Diagnostics view
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxView {
    pub kind: String,
    pub pr: Option<u64>,
    pub attempts: u32,
    pub available_at_ms: u64,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileView {
    pub last_at_ms: Option<u64>,
    pub last_result: Option<String>,
    pub next_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotView {
    pub generation: u64,
    pub pending_cleanup: usize,
}

/// A confirmed repository-default drift shown to the operator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultBranchDriftView {
    /// Base branch this queue is bound to.
    pub bound: String,
    /// Repository default branch at the last confirmation.
    pub current: String,
    pub at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsView {
    pub deliveries: Vec<DeliveryView>,
    pub outbox: Vec<OutboxView>,
    pub reconcile: ReconcileView,
    pub snapshot: SnapshotView,
    /// `running`, `idle`, `paused` or `dormant`; empty on old payloads.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Independent manual holds. Omitted when absent for old readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_pause: Option<ManualHoldView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze: Option<ManualHoldView>,
    /// Confirmed repository-default drift. Omitted when absent for old
    /// readers; it never rebinds the queue and clears on restoration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch_drift: Option<DefaultBranchDriftView>,
    /// Why the repository is sleeping. Omitted while awake or on old payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dormant_reason: Option<String>,
    /// Approximate write budget by hour. Older payloads omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_budget: Option<crate::orchestration::WriteBudget>,
}

pub fn diagnostics_view(
    state: &CoordinatorState,
    deliveries: Vec<DeliveryView>,
    now_ms: u64,
) -> DiagnosticsView {
    diagnostics_view_with_dormant(state, deliveries, now_ms, None)
}

pub fn diagnostics_view_with_dormant(
    state: &CoordinatorState,
    deliveries: Vec<DeliveryView>,
    now_ms: u64,
    dormant_reason: Option<String>,
) -> DiagnosticsView {
    let mut outbox: Vec<OutboxView> = state
        .outbox
        .values()
        .map(|entry| OutboxView {
            kind: entry.command.action.kind().to_owned(),
            pr: Some(entry.command.pr),
            attempts: entry.attempts,
            available_at_ms: entry.next_attempt_at_ms,
            last_error: entry.last_error.clone(),
        })
        .collect();
    outbox.sort_by_key(|entry| entry.available_at_ms);
    DiagnosticsView {
        deliveries,
        outbox,
        reconcile: ReconcileView {
            last_at_ms: state.last_reconcile_ms,
            last_result: state.last_reconcile_result.clone(),
            next_at_ms: dormant_reason
                .is_none()
                .then(|| next_reconcile(state, now_ms))
                .flatten(),
        },
        status: match (
            dormant_reason.is_some(),
            pause_view(state).is_some(),
            state.core.active.is_some(),
        ) {
            (true, _, _) => "dormant",
            (false, true, _) => "paused",
            (false, false, true) => "running",
            (false, false, false) => "idle",
        }
        .to_owned(),
        snapshot: SnapshotView {
            generation: state.core.next_generation,
            pending_cleanup: state.core.pending_cleanup.len(),
        },
        manual_pause: state.core.manual_pause.as_ref().map(manual_hold_view),
        freeze: state.core.freeze.as_ref().map(manual_hold_view),
        default_branch_drift: state.default_branch_drift.as_ref().map(|drift| {
            DefaultBranchDriftView {
                bound: drift.bound.clone(),
                current: drift.current.clone(),
                at_ms: drift.at_ms,
            }
        }),
        dormant_reason,
        write_budget: None,
    }
}

// ---------------------------------------------------------------------------
// Pull-request display cache
// ---------------------------------------------------------------------------

/// One pull request's cached display data.
pub fn pr_info(info: &BTreeMap<u64, PrInfo>, pr: u64) -> Option<&PrInfo> {
    info.get(&pr)
}
