//! Persisted queue state. Everything in this module is serializable and free
//! of runtime handles, clocks or I/O.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::command::{Action, CheckState, Command};
use crate::config::Config;
use crate::model::{CommandId, Generation, PrNumber, PrState, Seq, Sha, candidate_branch};
use crate::status::StatusEvidence;

/// A pull request known to the queue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedPullRequest {
    pub number: PrNumber,
    pub state: PrState,
    pub draft: bool,
    pub base_ref: String,
    pub base_repo_full_name: String,
    pub head_repo_full_name: String,
    pub head_sha: Sha,
    pub base_sha: Sha,
    pub labels: BTreeSet<String>,
    pub last_seq: Seq,
    /// Generation of the current queue attempt. Commands for an older
    /// generation must not mutate this pull request.
    pub generation: Generation,
    pub queue: Option<QueuedPullRequest>,
    /// Set while a `RemoveLabel` is in flight. New queue labels are ignored
    /// until the removal is acknowledged so a failed candidate cannot
    /// auto-retry from a stale snapshot.
    pub unlabel_pending: Option<CommandId>,
    /// Last published check view, used to avoid duplicate check commands.
    pub last_check: Option<PublishedCheck>,
}

impl TrackedPullRequest {
    pub fn has_label(&self, label: &str) -> bool {
        self.labels.contains(label)
    }

    pub fn is_eligible(&self, config: &Config) -> bool {
        let same_repo = !self.head_repo_full_name.is_empty()
            && self.head_repo_full_name == self.base_repo_full_name;
        self.state == PrState::Open
            && !self.draft
            && self.base_ref == config.base
            && self.has_label(&config.queue_label)
            && (!config.same_repo_only || same_repo)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPullRequest {
    pub urgent: bool,
    /// Historical flag set when an older version's urgent pull request
    /// preempted this entry's candidate. Current transitions always leave it
    /// false; it is retained so old state and history keep reading. The flag
    /// is display-only: ordering, eligibility and merge decisions ignore it.
    /// A fresh enqueue clears it.
    #[serde(default)]
    pub interrupted: bool,
    /// A green pull request-head reuse proof was discarded after the base or
    /// head moved. The rest of this queue attempt must rebuild the ordinary
    /// candidate instead of discarding another proof. A fresh enqueue clears
    /// it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reuse_pr_head_disallowed: bool,
}

/// A check status already requested from the runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedCheck {
    pub generation: Generation,
    pub head_sha: Sha,
    pub state: CheckState,
    /// Base summary without the durable hold suffix.
    pub summary: String,
    pub details_url: Option<String>,
    /// Hold text that was appended when this view was published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
}

/// The single candidate currently being built, validated or merged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveCandidate {
    pub pr: PrNumber,
    pub generation: Generation,
    /// Exact candidate ref in use. Normally [`candidate_branch`], but a
    /// recovered generation may persist a verified `-r<nonce>` sibling.
    pub branch: String,
    pub base_ref: String,
    /// Pull request head at candidate start, B.
    pub pr_head_sha: Sha,
    /// Base commit the candidate was built from, A. Known after creation.
    pub base_sha: Option<Sha>,
    /// Candidate commit, C.
    pub candidate_sha: Option<Sha>,
    /// Tree of C, used for fail-closed post-merge reconciliation.
    pub candidate_tree_sha: Option<Sha>,
    /// The tested commit is the pull request head B, not a candidate branch.
    /// No candidate ref exists, so no cleanup may be emitted for this attempt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reuse_pr_head: bool,
    /// This generation already fell back from the pull request-head proof.
    /// Later requeues keep the ordinary candidate path until a fresh enqueue
    /// or an authoritative base refresh makes a new proof meaningful.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reuse_pr_head_disallowed: bool,
    pub phase: CandidatePhase,
    /// Highest checks observation sequence applied.
    pub checks_seq: Seq,
    /// When C was created; drives the validation timeout.
    pub validation_started_at_ms: Option<u64>,
}

impl ActiveCandidate {
    pub fn new(
        pr: PrNumber,
        generation: Generation,
        base_ref: String,
        pr_head_sha: Sha,
        phase: CandidatePhase,
    ) -> Self {
        Self {
            pr,
            generation,
            branch: candidate_branch(pr),
            base_ref,
            pr_head_sha,
            base_sha: None,
            candidate_sha: None,
            candidate_tree_sha: None,
            reuse_pr_head: false,
            reuse_pr_head_disallowed: false,
            phase,
            checks_seq: 0,
            validation_started_at_ms: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum CandidatePhase {
    Creating {
        command_id: CommandId,
    },
    /// Proving the pull request head can be verified directly, before any
    /// candidate ref mutation is planned.
    ProvingReuse {
        command_id: CommandId,
    },
    Validating,
    Verifying {
        request_id: CommandId,
    },
    PreparingMerge {
        command_id: CommandId,
    },
    /// Squash handed off; the request may have reached GitHub.
    Merging {
        command_id: CommandId,
    },
}

/// A durable operator hold that is independent of the fail-closed safety
/// pause. Manual pause stops new candidates and merges but leaves checks
/// running; freeze still builds candidates and runs checks but stops merges.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualHold {
    /// Trimmed, single-line reason shown in the console and check summary.
    pub reason: String,
    /// Verified GitHub login that set the hold.
    pub actor: String,
    pub at_ms: u64,
}

/// Maximum accepted manual-hold reason length, in characters.
pub const MAX_MANUAL_REASON_CHARS: usize = 200;

impl ManualHold {
    pub fn new(reason: &str, actor: &str, at_ms: u64) -> Option<Self> {
        let reason = reason.trim();
        if reason.is_empty()
            || reason.chars().count() > MAX_MANUAL_REASON_CHARS
            || reason.chars().any(char::is_control)
            || actor.trim().is_empty()
        {
            return None;
        }
        Some(Self {
            reason: reason.to_owned(),
            actor: actor.to_owned(),
            at_ms,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuePause {
    pub reason: PauseReason,
    pub pr: Option<PrNumber>,
    pub message: String,
    /// Post-merge reconciliation values, when the pause was a mismatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<crate::events::MergeExpectation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<crate::events::MergeExpectation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    /// The squash commit's parent or tree did not match A and C.
    PostMergeMismatch,
    /// A critical durable command failed after retries.
    CommandFailure,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupRef {
    pub pr: PrNumber,
    pub generation: Generation,
}

/// Pure queue state. Persist this value together with emitted commands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub config: Config,
    pub paused: Option<QueuePause>,
    /// Independent Write-level manual pause. Absent in old snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_pause: Option<ManualHold>,
    /// Independent Write-level freeze. Absent in old snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze: Option<ManualHold>,
    pub pull_requests: BTreeMap<PrNumber, TrackedPullRequest>,
    /// Non-derivable status evidence for pull requests that entered the queue.
    /// Old checkpoints omit this map. Exited pull requests from those
    /// checkpoints are deliberately not backfilled.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub status_evidence: BTreeMap<PrNumber, StatusEvidence>,
    /// Reject snapshots issued before settled records were forgotten, without
    /// keeping a per-PR tombstone. The serial runtime advances this watermark.
    #[serde(default)]
    pub pruned_observations_through: Option<Seq>,
    /// Waiting pull requests in queue order. The active candidate is not here.
    pub queue: Vec<PrNumber>,
    /// Candidate cleanups that must be acknowledged before the next candidate
    /// starts. This is the same-name ref gate.
    pub pending_cleanup: BTreeMap<CommandId, CleanupRef>,
    pub next_generation: Generation,
    pub next_command_id: CommandId,
    pub active: Option<ActiveCandidate>,
}

impl State {
    /// Human-readable durable hold attached to check summaries.
    pub fn hold_summary(&self) -> Option<String> {
        if let Some(hold) = &self.manual_pause {
            Some(format!("Queue manually paused: {}", hold.reason))
        } else {
            self.freeze
                .as_ref()
                .map(|hold| format!("Queue frozen: {}", hold.reason))
        }
    }

    /// Both manual holds stop a new squash handoff. An already-issued squash
    /// is settled by the coordinator without resending.
    pub fn merge_hold(&self) -> bool {
        self.manual_pause.is_some() || self.freeze.is_some()
    }

    /// The runtime must checkpoint this transition before sending the squash.
    pub fn mark_squash_sent(&mut self, id: CommandId) -> bool {
        let Some(active) = &mut self.active else {
            return false;
        };
        if active.phase != (CandidatePhase::PreparingMerge { command_id: id }) {
            return false;
        }
        active.phase = CandidatePhase::Merging { command_id: id };
        true
    }

    pub fn new(config: Config) -> Self {
        Self {
            config,
            paused: None,
            manual_pause: None,
            freeze: None,
            pull_requests: BTreeMap::new(),
            status_evidence: BTreeMap::new(),
            pruned_observations_through: None,
            queue: Vec::new(),
            pending_cleanup: BTreeMap::new(),
            next_generation: 0,
            next_command_id: 0,
            active: None,
        }
    }

    pub(crate) fn allocate_generation(&mut self) -> Generation {
        self.next_generation = self.next_generation.saturating_add(1);
        self.next_generation
    }

    pub(crate) fn allocate_command(&mut self) -> CommandId {
        self.next_command_id = self.next_command_id.saturating_add(1);
        self.next_command_id
    }

    pub(crate) fn make_command(
        &mut self,
        pr: PrNumber,
        generation: Generation,
        action: Action,
    ) -> Command {
        Command {
            id: self.allocate_command(),
            pr,
            generation,
            action,
        }
    }

    pub fn queued_pr(&self, pr: PrNumber) -> Option<&QueuedPullRequest> {
        self.pull_requests
            .get(&pr)
            .and_then(|record| record.queue.as_ref())
    }

    pub fn is_pr_queued(&self, pr: PrNumber) -> bool {
        self.queue.contains(&pr)
    }
}
