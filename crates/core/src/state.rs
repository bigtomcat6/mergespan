//! Persisted queue state. Everything in this module is serializable and free
//! of runtime handles, clocks or I/O.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::command::{Action, CheckState, Command};
use crate::config::Config;
use crate::model::{CommandId, Generation, PrNumber, PrState, Seq, Sha, candidate_branch};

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
    /// Set when an urgent pull request preempted this entry's candidate. The
    /// flag is display-only: ordering, eligibility and merge decisions ignore
    /// it. A fresh enqueue clears it.
    #[serde(default)]
    pub interrupted: bool,
}

/// A check status already requested from the runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedCheck {
    pub generation: Generation,
    pub head_sha: Sha,
    pub state: CheckState,
    pub summary: String,
    pub details_url: Option<String>,
}

/// The single candidate currently being built, validated or merged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveCandidate {
    pub pr: PrNumber,
    pub generation: Generation,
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
    pub pull_requests: BTreeMap<PrNumber, TrackedPullRequest>,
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
            pull_requests: BTreeMap::new(),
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
