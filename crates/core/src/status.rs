//! Per-pull-request status snapshots and their GitHub-facing rendering.
//!
//! MergeSpan keeps at most one status per pull request that entered the queue.
//! The runtime posts (and later updates in place) one comment whose hidden
//! marker starts with [`STATUS_MARKER_PREFIX`]. The visible body and the
//! strict marker JSON are both rendered from [`StatusSnapshot`], so the check
//! run title, the comment, and any runtime output summary cannot drift apart.
//!
//! # Compatibility
//!
//! Only non-derivable evidence is persisted in [`StatusEvidence`]. Old
//! checkpoints deserialize because [`crate::state::State::status_evidence`]
//! defaults to an empty map. Exited pull requests from such checkpoints are
//! deliberately not backfilled: [`State::status_snapshot`] returns `None`
//! until a new transition records evidence. Live queued and validating states
//! are always derived from the current state machine, so a same-head requeue
//! can never keep a stale validating status.

use serde::{Deserialize, Serialize};

use crate::CHECK_NAME;
use crate::command::{Action, CheckFailureNotice, CheckState, Command};
use crate::config::Config;
use crate::events::DequeueReason;
use crate::model::{BaseCheckFailure, PrNumber, PrState, Sha};
use crate::state::{ActiveCandidate, CandidatePhase, State, TrackedPullRequest};

/// Stable prefix the runtime scans for when updating the single status comment.
pub const STATUS_MARKER_PREFIX: &str = "<!-- mergespan:status v1 ";
/// Closing text of the hidden marker. The marker never spans multiple lines.
pub const STATUS_MARKER_SUFFIX: &str = " -->";

/// The four externally visible status states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusState {
    Queued,
    Validating,
    Merged,
    Removed,
}

impl StatusState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Validating => "validating",
            Self::Merged => "merged",
            Self::Removed => "removed",
        }
    }
}

/// Stable reason codes carried by the hidden marker and shown by the comment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusReason {
    // Queued.
    Queued,
    WaitingForActiveCandidate,
    WaitingForCleanup,
    WaitingForBase,
    ManuallyPaused,
    Frozen,
    QueuePaused,
    // Validating.
    CandidateCreating,
    ChecksRunning,
    SquashRefused,
    Verifying,
    MergePending,
    // Terminal.
    Merged,
    // Removed.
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

impl From<DequeueReason> for StatusReason {
    fn from(reason: DequeueReason) -> Self {
        match reason {
            DequeueReason::LabelRemoved => Self::LabelRemoved,
            DequeueReason::Closed => Self::Closed,
            DequeueReason::Draft => Self::Draft,
            DequeueReason::ExternalPush => Self::ExternalPush,
            DequeueReason::CheckFailed => Self::CheckFailed,
            DequeueReason::TimedOut => Self::TimedOut,
            DequeueReason::MergeConflict => Self::MergeConflict,
            DequeueReason::WorkflowPermission => Self::WorkflowPermission,
            DequeueReason::Panel => Self::Panel,
        }
    }
}

/// One failed required check and the link to its run, when GitHub returned one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusFailure {
    pub name: String,
    /// Always present in JSON (`null` when no link is available) so consumers
    /// can rely on a stable shape.
    pub url: Option<String>,
}

/// The strict, minimal marker payload.
///
/// The six fields below are the contract. Display-only context (position, wait
/// reason, merge SHA, next action, base-failure evidence) stays in the visible
/// body and in [`StatusSnapshot`]; it must not be added here without updating
/// every reader, because parsing is `deny_unknown_fields`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusMarker {
    pub state: StatusState,
    pub reason: StatusReason,
    pub head_sha: Sha,
    pub candidate_sha: Option<Sha>,
    pub failures: Vec<StatusFailure>,
    #[serde(rename = "updated_at")]
    pub updated_at_ms: u64,
}

/// Non-derivable facts about a pull request's latest queue episode.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusEvidence {
    /// True once a terminal merge has been observed or confirmed. The merge
    /// SHA itself may still be unknown when the runtime only saw the merged
    /// state through a pull request read.
    #[serde(default)]
    pub merge_confirmed: bool,
    /// True only when MergeSpan's merge outcome confirmed the merge. A merge
    /// observed externally is terminal but never claims this verification.
    #[serde(default)]
    pub merge_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_sha: Option<Sha>,
    /// Candidate commit that was validated, kept for the merged snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_sha: Option<Sha>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removal: Option<RemovalEvidence>,
}

/// Everything needed to explain why a pull request left the queue.
///
/// `check_failure` is the exact notice the legacy dequeue comment used. Keeping
/// it (instead of only a name/URL pair) preserves the existing reason wording
/// and lets the runtime repeat the same evidence lookup. `base_check_failure`
/// is filled later by the runtime; rendering keeps that link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalEvidence {
    pub reason: StatusReason,
    /// Exact reason text already published by the queue, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Head the removal actually applies to. A later push must not make the
    /// stale candidate/failure evidence look like it belongs to the new head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<Sha>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_sha: Option<Sha>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_failure: Option<CheckFailureNotice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_check_failure: Option<BaseCheckFailure>,
    /// Cause-specific advice computed where the full pull request context is
    /// available. Rendering falls back to a generic reason when this is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

/// A fully rendered status for one pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub pr: PrNumber,
    pub state: StatusState,
    pub reason: StatusReason,
    pub head_sha: Sha,
    pub candidate_sha: Option<Sha>,
    pub merge_sha: Option<Sha>,
    /// True only for a merge confirmed by MergeSpan's own merge outcome. An
    /// externally observed merged PR is terminal but `false` here.
    pub merge_verified: bool,
    pub position: Option<usize>,
    pub urgent: bool,
    pub wait_reason: Option<String>,
    pub checks: Vec<String>,
    pub failures: Vec<StatusFailure>,
    pub check_failure: Option<CheckFailureNotice>,
    pub base_check_failure: Option<BaseCheckFailure>,
    /// Exact reason text from the transition, preferred over a generic label.
    pub reason_summary: Option<String>,
    pub next_action: Option<String>,
    pub hold: Option<String>,
    pub updated_at_ms: u64,
}

impl StatusSnapshot {
    /// One-line title used by the check run and the comment heading.
    pub fn title(&self) -> String {
        match self.state {
            StatusState::Queued => {
                let mut title = match self.position {
                    Some(position) => format!("Queued at position {position}"),
                    None => "Queued".to_owned(),
                };
                if self.urgent {
                    title.push_str(" (urgent)");
                }
                title
            }
            StatusState::Validating => match self.reason {
                StatusReason::CandidateCreating => "Validating: building candidate".to_owned(),
                StatusReason::ChecksRunning => "Validating: required checks running".to_owned(),
                StatusReason::SquashRefused => "Validating: squash refused".to_owned(),
                StatusReason::Verifying => "Validating: verifying merge readiness".to_owned(),
                StatusReason::MergePending => {
                    "Validating: Validation passed; merge pending".to_owned()
                }
                _ => "Validating".to_owned(),
            },
            StatusState::Merged => match (&self.merge_sha, self.merge_verified) {
                (Some(sha), true) => format!("Merged as {sha}"),
                (Some(sha), false) => format!("Merged as {sha} (unverified)"),
                (None, true) => "Merged".to_owned(),
                (None, false) => "Merged (unverified)".to_owned(),
            },
            StatusState::Removed => format!("Removed: {}", self.reason_text()),
        }
    }

    /// Human-readable reason; the exact transition text wins when present.
    pub fn reason_text(&self) -> String {
        if let Some(summary) = &self.reason_summary {
            return summary.clone();
        }
        match self.state {
            StatusState::Queued => match self.reason {
                StatusReason::Queued => "waiting in the queue".to_owned(),
                StatusReason::WaitingForActiveCandidate => {
                    "waiting for the active pull request to finish".to_owned()
                }
                StatusReason::WaitingForCleanup => "waiting for candidate cleanup".to_owned(),
                StatusReason::WaitingForBase => "waiting for the base branch head".to_owned(),
                StatusReason::ManuallyPaused => "queue manually paused".to_owned(),
                StatusReason::Frozen => "queue frozen".to_owned(),
                StatusReason::QueuePaused => "queue paused".to_owned(),
                _ => "waiting in the queue".to_owned(),
            },
            StatusState::Validating => match self.reason {
                StatusReason::CandidateCreating => "building the merge candidate".to_owned(),
                StatusReason::ChecksRunning => {
                    "required checks running on the candidate".to_owned()
                }
                StatusReason::SquashRefused => {
                    "squash refused; revalidating the candidate".to_owned()
                }
                StatusReason::Verifying => {
                    "required checks passed; verifying merge freshness".to_owned()
                }
                StatusReason::MergePending => "Validation passed; merge pending".to_owned(),
                _ => "validating".to_owned(),
            },
            StatusState::Merged if !self.merge_verified => {
                "merged outside MergeSpan; the merge commit was not verified".to_owned()
            }
            StatusState::Merged => "merged".to_owned(),
            StatusState::Removed => match self.reason {
                StatusReason::CheckFailed => "candidate validation failed".to_owned(),
                StatusReason::TimedOut => "validation timed out".to_owned(),
                StatusReason::MergeConflict => "merge conflict".to_owned(),
                StatusReason::ExternalPush => {
                    "new commits were pushed by someone other than MergeSpan".to_owned()
                }
                StatusReason::LabelRemoved => {
                    "queue label removed or pull request became ineligible".to_owned()
                }
                StatusReason::Closed => "pull request was closed".to_owned(),
                StatusReason::Draft => "pull request was marked draft".to_owned(),
                StatusReason::Panel => "removed by an operator".to_owned(),
                _ => "removed from the queue".to_owned(),
            },
        }
    }

    /// Visible details shared by the comment and any runtime output summary.
    ///
    /// Every dynamic value is escaped before it is embedded in Markdown. Links
    /// are rendered only when they are usable HTTP(S) URLs.
    pub fn summary(&self) -> String {
        let mut out = format!("### MergeSpan: {}\n\n", self.escaped_title());
        out.push_str(&format!("- **Pull request:** #{}\n", self.pr));
        out.push_str(&format!("- **State:** {}\n", self.state.as_str()));
        out.push_str(&format!(
            "- **Reason:** {}\n",
            inline_text(&self.reason_text())
        ));
        out.push_str(&format!("- **PR head:** {}\n", code_span(&self.head_sha)));
        if let Some(candidate) = &self.candidate_sha {
            out.push_str(&format!("- **Candidate:** {}\n", code_span(candidate)));
        }
        if let Some(merge_sha) = &self.merge_sha {
            out.push_str(&format!("- **Merge commit:** {}\n", code_span(merge_sha)));
        }
        if let Some(position) = self.position {
            out.push_str(&format!("- **Position:** {position}\n"));
        }
        if let Some(wait_reason) = &self.wait_reason {
            out.push_str(&format!("- **Wait:** {}\n", inline_text(wait_reason)));
        }
        if !self.checks.is_empty() {
            let checks = self
                .checks
                .iter()
                .map(|name| code_span(name))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("- **CI:** {checks}\n"));
        }
        if !self.failures.is_empty() {
            out.push_str("- **Failing checks:**\n");
            for failure in &self.failures {
                let name = inline_text(&failure.name);
                match &failure.url {
                    Some(url) => {
                        out.push_str(&format!("  - {name} — {}\n", render_url(url)));
                    }
                    None => {
                        out.push_str(&format!("  - {name} — no link\n"));
                    }
                }
            }
        }
        if let Some(base) = &self.base_check_failure {
            let base_ref = self
                .check_failure
                .as_ref()
                .map(|notice| notice.base_ref.as_str())
                .unwrap_or("the base branch");
            let link = base
                .details_url
                .as_deref()
                .map(|url| format!(" — {}", render_url(url)))
                .unwrap_or_default();
            out.push_str(&format!(
                "- **Base failure:** {} also failed on {}{link}\n",
                inline_text(&base.name),
                code_span(&format!("{base_ref}@{}", base.base_sha))
            ));
        }
        if let Some(next_action) = &self.next_action {
            out.push_str(&format!("- **Next:** {}\n", inline_text(next_action)));
        }
        if let Some(hold) = &self.hold {
            out.push_str(&format!("- **Hold:** {}\n", inline_text(hold)));
        }
        out
    }

    /// Markdown-safe one-line title for the check run and comment heading.
    pub fn escaped_title(&self) -> String {
        inline_text(&self.title())
    }

    /// Full comment body: visible details plus the hidden strict marker.
    pub fn comment_body(&self) -> String {
        format!("{}\n\n{}", self.summary().trim_end(), self.marker_comment())
    }

    /// The strict marker payload.
    pub fn marker(&self) -> StatusMarker {
        StatusMarker {
            state: self.state,
            reason: self.reason,
            head_sha: self.head_sha.clone(),
            candidate_sha: self.candidate_sha.clone(),
            failures: self.failures.clone(),
            updated_at_ms: self.updated_at_ms,
        }
    }

    /// Compact JSON inside the marker. Field order is the struct order.
    ///
    /// `>` is emitted as the JSON escape `\u003e` so a dynamic check name
    /// containing `-->` cannot terminate the surrounding HTML comment. The
    /// escape round-trips losslessly through [`parse_status_marker`].
    pub fn marker_json(&self) -> String {
        let json = serde_json::to_string(&self.marker()).expect("status marker is serializable");
        escape_marker_json(&json)
    }

    /// The complete hidden marker line.
    pub fn marker_comment(&self) -> String {
        format!(
            "{STATUS_MARKER_PREFIX}{}{STATUS_MARKER_SUFFIX}",
            self.marker_json()
        )
    }

    /// Compare everything the reader can see except the update timestamp.
    ///
    /// The runtime should use this to avoid rewriting a comment whose content
    /// did not change; `updated_at_ms` alone must not create churn.
    pub fn same_content(&self, other: &Self) -> bool {
        self.pr == other.pr
            && self.state == other.state
            && self.reason == other.reason
            && self.head_sha == other.head_sha
            && self.candidate_sha == other.candidate_sha
            && self.merge_sha == other.merge_sha
            && self.merge_verified == other.merge_verified
            && self.position == other.position
            && self.urgent == other.urgent
            && self.wait_reason == other.wait_reason
            && self.checks == other.checks
            && self.failures == other.failures
            && self.check_failure == other.check_failure
            && self.base_check_failure == other.base_check_failure
            && self.reason_summary == other.reason_summary
            && self.next_action == other.next_action
            && self.hold == other.hold
    }

    /// Attach the runtime's base-failure evidence without losing the link.
    ///
    /// The name must match the recorded failing required check; otherwise the
    /// snapshot is returned unchanged.
    pub fn with_base_check_failure(mut self, evidence: BaseCheckFailure) -> Self {
        if let Some(notice) = self
            .check_failure
            .as_ref()
            .filter(|notice| notice.name == evidence.name)
        {
            self.next_action = Some(base_failure_next_action(notice));
            self.base_check_failure = Some(evidence);
        }
        self
    }
}

impl State {
    /// The current status snapshot for one pull request, if it entered the queue.
    ///
    /// `now_ms` is the runtime clock; the pure core never reads one. Exited
    /// pull requests from before status evidence existed return `None` (no
    /// retroactive backfill). A same-head requeue is derived from the current
    /// queue, so it cannot inherit a stale validating candidate.
    pub fn status_snapshot(&self, pr: PrNumber, now_ms: u64) -> Option<StatusSnapshot> {
        let record = self.pull_requests.get(&pr)?;
        if let Some(active) = self.active.as_ref().filter(|active| active.pr == pr) {
            return Some(self.validating_snapshot(record, active, now_ms));
        }
        if record.queue.is_some() {
            return Some(self.queued_snapshot(record, now_ms));
        }
        if record.state == PrState::Merged {
            let evidence = self
                .status_evidence
                .get(&pr)
                .filter(|evidence| evidence.merge_confirmed)?;
            return Some(self.merged_snapshot(record, evidence, now_ms));
        }
        let removal = self.status_evidence.get(&pr)?.removal.as_ref()?;
        Some(self.removed_snapshot(record, removal, now_ms))
    }

    /// One-line check title for a pull request's current status.
    ///
    /// The runtime should publish this as the `mergespan` check run title so
    /// the check line and the status comment heading cannot drift apart.
    pub fn status_check_title(&self, pr: PrNumber, now_ms: u64) -> Option<String> {
        self.status_snapshot(pr, now_ms)
            .map(|status| status.escaped_title())
    }

    /// Attach an observed merge commit to a terminal merge status.
    ///
    /// External merges are terminal but unverified; setting the SHA only makes
    /// the observation more precise. Returns `false` when no merge has been
    /// recorded for the pull request.
    pub fn set_status_merge_sha(&mut self, pr: PrNumber, merge_sha: Sha) -> bool {
        let Some(evidence) = self
            .status_evidence
            .get_mut(&pr)
            .filter(|evidence| evidence.merge_confirmed)
        else {
            return false;
        };
        evidence.merge_sha = Some(merge_sha);
        true
    }

    /// Drop status evidence for pull requests the runtime no longer tracks.
    ///
    /// The runtime's history prune removes settled `pull_requests` records; it
    /// must call this in the same checkpoint so the evidence map cannot grow
    /// past the tracked set. Returns how many entries were removed.
    pub fn prune_status_evidence(&mut self) -> usize {
        let tracked = &self.pull_requests;
        let before = self.status_evidence.len();
        self.status_evidence
            .retain(|pr, _| tracked.contains_key(pr));
        before - self.status_evidence.len()
    }

    /// Enrich the current removed attempt and render its check and comment
    /// from the same snapshot. Late evidence never changes queue state.
    pub fn refresh_check_failure_status(
        &mut self,
        pr: PrNumber,
        generation: u64,
        notice: &CheckFailureNotice,
        evidence: BaseCheckFailure,
        now_ms: u64,
    ) -> Option<(Command, StatusSnapshot)> {
        let record = self.pull_requests.get(&pr)?;
        if record.generation != generation
            || record.queue.is_some()
            || record.state == PrState::Merged
            || self.active.as_ref().is_some_and(|active| active.pr == pr)
        {
            return None;
        }
        let removal = self
            .status_evidence
            .get_mut(&pr)
            .and_then(|status| status.removal.as_mut())?;
        if removal.reason != StatusReason::CheckFailed
            || removal.check_failure.as_ref() != Some(notice)
            || notice.name != evidence.name
        {
            return None;
        }
        removal.base_check_failure = Some(evidence);
        let snapshot = self.status_snapshot(pr, now_ms)?;
        let check = self.make_command(
            pr,
            generation,
            Action::PublishCheckRun {
                name: CHECK_NAME.into(),
                head_sha: snapshot.head_sha.clone(),
                state: CheckState::Failure,
                title: Some(snapshot.title()),
                summary: snapshot.summary(),
                details_url: notice.details_url.clone(),
                retire_head_sha: None,
            },
        );
        Some((check, snapshot))
    }

    fn queued_snapshot(&self, record: &TrackedPullRequest, now_ms: u64) -> StatusSnapshot {
        let position = self
            .queue
            .iter()
            .position(|queued| *queued == record.number)
            .map(|index| index + 1);
        let active_pr = self.active.as_ref().map(|active| active.pr);
        let (reason, wait_reason) = if let Some(pause) = &self.paused {
            (StatusReason::QueuePaused, Some(first_line(&pause.message)))
        } else if let Some(hold) = &self.manual_pause {
            (StatusReason::ManuallyPaused, Some(hold.reason.clone()))
        } else if let Some(hold) = &self.freeze {
            (StatusReason::Frozen, Some(hold.reason.clone()))
        } else if let Some(active_pr) = active_pr {
            (
                StatusReason::WaitingForActiveCandidate,
                Some(format!("pull request #{active_pr} is validating")),
            )
        } else if !self.pending_cleanup.is_empty() {
            (
                StatusReason::WaitingForCleanup,
                Some("a candidate branch cleanup is still pending".to_owned()),
            )
        } else if record.base_sha.is_empty() {
            (
                StatusReason::WaitingForBase,
                Some("no base branch head has been observed yet".to_owned()),
            )
        } else {
            (StatusReason::Queued, None)
        };
        StatusSnapshot {
            pr: record.number,
            state: StatusState::Queued,
            reason,
            head_sha: record.head_sha.clone(),
            candidate_sha: None,
            merge_sha: None,
            merge_verified: false,
            position,
            urgent: record.queue.is_some_and(|entry| entry.urgent),
            wait_reason,
            checks: Vec::new(),
            failures: Vec::new(),
            check_failure: None,
            base_check_failure: None,
            reason_summary: None,
            next_action: None,
            hold: None,
            updated_at_ms: now_ms,
        }
    }

    fn validating_snapshot(
        &self,
        record: &TrackedPullRequest,
        active: &ActiveCandidate,
        now_ms: u64,
    ) -> StatusSnapshot {
        let (reason, reason_summary) = match active.phase {
            CandidatePhase::Creating { .. } | CandidatePhase::ProvingReuse { .. } => {
                (StatusReason::CandidateCreating, None)
            }
            CandidatePhase::Validating => match self.saved_refusal(record, active) {
                Some(summary) => (StatusReason::SquashRefused, Some(summary)),
                None => (StatusReason::ChecksRunning, None),
            },
            CandidatePhase::Verifying { .. } => (StatusReason::Verifying, None),
            CandidatePhase::PreparingMerge { .. } | CandidatePhase::Merging { .. } => {
                (StatusReason::MergePending, None)
            }
        };
        StatusSnapshot {
            pr: active.pr,
            state: StatusState::Validating,
            reason,
            head_sha: active.pr_head_sha.clone(),
            candidate_sha: active.candidate_sha.clone(),
            merge_sha: None,
            merge_verified: false,
            position: None,
            urgent: false,
            wait_reason: None,
            checks: if active.candidate_sha.is_some() {
                self.config.required_checks.clone()
            } else {
                Vec::new()
            },
            failures: Vec::new(),
            check_failure: None,
            base_check_failure: None,
            reason_summary,
            next_action: None,
            hold: self.hold_summary(),
            updated_at_ms: now_ms,
        }
    }

    fn merged_snapshot(
        &self,
        record: &TrackedPullRequest,
        evidence: &StatusEvidence,
        now_ms: u64,
    ) -> StatusSnapshot {
        let post_merge_mismatch = self.paused.as_ref().is_some_and(|pause| {
            pause.pr == Some(record.number)
                && pause.reason == crate::state::PauseReason::PostMergeMismatch
        });
        let verified = evidence.merge_verified;
        StatusSnapshot {
            pr: record.number,
            state: StatusState::Merged,
            reason: StatusReason::Merged,
            head_sha: record.head_sha.clone(),
            candidate_sha: evidence.candidate_sha.clone(),
            merge_sha: evidence.merge_sha.clone(),
            merge_verified: verified,
            position: None,
            urgent: false,
            wait_reason: post_merge_mismatch
                .then(|| "post-merge verification failed; queue paused".to_owned()),
            checks: Vec::new(),
            failures: Vec::new(),
            check_failure: None,
            base_check_failure: None,
            reason_summary: None,
            next_action: if verified {
                post_merge_mismatch.then(|| {
                    "Investigate the post-merge mismatch before resuming the queue.".to_owned()
                })
            } else {
                Some("No action needed; the pull request is already merged.".to_owned())
            },
            hold: None,
            updated_at_ms: now_ms,
        }
    }

    fn removed_snapshot(
        &self,
        record: &TrackedPullRequest,
        removal: &RemovalEvidence,
        now_ms: u64,
    ) -> StatusSnapshot {
        let failures = removal
            .check_failure
            .iter()
            .map(|notice| StatusFailure {
                name: notice.name.clone(),
                url: notice.details_url.clone(),
            })
            .collect();
        StatusSnapshot {
            pr: record.number,
            state: StatusState::Removed,
            reason: removal.reason,
            head_sha: removal
                .head_sha
                .clone()
                .unwrap_or_else(|| record.head_sha.clone()),
            candidate_sha: removal.candidate_sha.clone(),
            merge_sha: None,
            merge_verified: false,
            position: None,
            urgent: false,
            wait_reason: None,
            checks: Vec::new(),
            failures,
            check_failure: removal.check_failure.clone(),
            base_check_failure: removal.base_check_failure.clone(),
            reason_summary: removal.summary.clone(),
            next_action: removal_next_action(&self.config, removal),
            hold: None,
            updated_at_ms: now_ms,
        }
    }

    fn saved_refusal(
        &self,
        record: &TrackedPullRequest,
        active: &ActiveCandidate,
    ) -> Option<String> {
        let check = record.last_check.as_ref()?;
        // A confirmed refusal is stored verbatim; an unconfirmed read-back is
        // stored as `Squash read-back unconfirmed; squash refused: …`. Both
        // must keep the refusal evidence visible on the validating snapshot.
        (check.generation == active.generation
            && check.head_sha == active.pr_head_sha
            && check.summary.contains("squash refused:"))
        .then(|| check.summary.clone())
    }
}

/// Parse the strict hidden marker from exactly one framed line.
///
/// The marker must be its own unindented line and must both start with
/// [`STATUS_MARKER_PREFIX`] and end with [`STATUS_MARKER_SUFFIX`]. This keeps
/// a dynamic `-->` inside JSON from being mistaken for the frame terminator.
/// Multiple framed lines are ambiguous and return `None`.
pub fn parse_status_marker(body: &str) -> Option<StatusMarker> {
    let mut payloads = body.lines().filter_map(|line| {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let payload = line
            .strip_prefix(STATUS_MARKER_PREFIX)?
            .strip_suffix(STATUS_MARKER_SUFFIX)?;
        Some(payload)
    });
    let payload = payloads.next()?;
    if payloads.next().is_some() {
        return None;
    }
    serde_json::from_str(payload).ok()
}

fn escape_marker_json(json: &str) -> String {
    json.replace('>', "\\u003e")
}

fn inline_text(text: &str) -> String {
    escape_markdown(&single_line(text))
}

fn single_line(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '&' {
            out.push_str("&amp;");
            continue;
        }
        if matches!(
            c,
            '\\' | '`'
                | '*'
                | '_'
                | '['
                | ']'
                | '<'
                | '>'
                | '|'
                | '~'
                | '!'
                | '{'
                | '}'
                | '('
                | ')'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn code_span(text: &str) -> String {
    let text = single_line(text);
    let mut longest_run = 0;
    let mut current_run = 0;
    for c in text.chars() {
        if c == '`' {
            current_run += 1;
            longest_run = longest_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    let fence = "`".repeat(longest_run + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

fn render_url(url: &str) -> String {
    match usable_http_url(url) {
        Some(url) => format!("<{url}>"),
        None => "link unavailable".to_owned(),
    }
}

fn usable_http_url(url: &str) -> Option<&str> {
    let url = url.trim();
    if url.is_empty()
        || url.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | '`' | '"' | '\'' | '\\')
        })
    {
        return None;
    }
    let scheme_len = if url
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        8
    } else if url
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        7
    } else {
        return None;
    };
    let rest = &url[scheme_len..];
    if rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('#') {
        return None;
    }
    Some(url)
}

fn removal_next_action(config: &Config, removal: &RemovalEvidence) -> Option<String> {
    if let Some(next_action) = &removal.next_action {
        return Some(next_action.clone());
    }
    let label = &config.queue_label;
    match removal.reason {
        StatusReason::CheckFailed => match &removal.base_check_failure {
            Some(base)
                if removal
                    .check_failure
                    .as_ref()
                    .is_some_and(|notice| notice.name == base.name) =>
            {
                Some(base_failure_next_action(removal.check_failure.as_ref()?))
            }
            _ => Some(format!(
                "Fix the failure, then add the {label} label again."
            )),
        },
        StatusReason::TimedOut => Some(format!(
            "Resolve the validation failure, then add the {label} label again."
        )),
        StatusReason::MergeConflict => Some(format!(
            "Resolve the conflict with {}, then add the {label} label again.",
            config.base
        )),
        StatusReason::ExternalPush => Some(format!(
            "Revise and finalize the pull request, then add the {label} label again."
        )),
        StatusReason::Closed => Some(format!(
            "Reopen the pull request, then add the {label} label again."
        )),
        StatusReason::Draft => Some(format!(
            "Mark the pull request ready for review, then add the {label} label again."
        )),
        StatusReason::LabelRemoved => Some(format!(
            "Add the {label} label again to re-enter the queue."
        )),
        StatusReason::Panel => Some(format!("Ask an operator or add the {label} label again.")),
        _ => None,
    }
}

fn base_failure_next_action(notice: &CheckFailureNotice) -> String {
    format!(
        "Wait until {} is fixed, then add the {} label again.",
        notice.base_ref, notice.queue_label
    )
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_owned()
}
