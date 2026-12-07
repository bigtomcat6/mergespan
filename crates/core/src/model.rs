//! Shared domain types for the pure MergeSpan queue.
//!
//! The core never talks to GitHub. The runtime normalises GitHub webhooks and
//! API reads into the observation types below. Observations are authoritative
//! snapshots: webhooks are only hints that make the runtime fetch again.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

pub type PrNumber = u64;
pub type Generation = u64;
pub type CommandId = u64;
pub type Seq = u64;
pub type Sha = String;

/// Candidate branch name for a pull request.
pub fn candidate_branch(pr: PrNumber) -> String {
    format!("mergespan/queue/{pr}")
}

/// Fresh sibling candidate branch for a pull request.
///
/// A rebuilt runtime may find the deterministic [`candidate_branch`] already
/// occupied by a ref it cannot prove it created. It must never overwrite,
/// claim or delete that ref; it creates this equally small sibling instead.
pub fn candidate_sibling_branch(pr: PrNumber, nonce: u64) -> String {
    format!("mergespan/queue/{pr}-r{nonce}")
}

/// Pull request number encoded by either candidate ref shape.
///
/// Accepts only the exact deterministic ref and its `-r<nonce>` sibling, so a
/// malformed or unrelated branch can never be mistaken for a candidate.
pub fn candidate_branch_pr(branch: &str) -> Option<PrNumber> {
    let tail = branch.strip_prefix("mergespan/queue/")?;
    let (number, nonce) = match tail.split_once("-r") {
        Some((number, nonce)) => (number, Some(nonce)),
        None => (tail, None),
    };
    if number.is_empty() || number.starts_with('0') || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if nonce.is_some_and(|nonce| {
        nonce.is_empty() || nonce.starts_with('0') || !nonce.bytes().all(|b| b.is_ascii_digit())
    }) {
        return None;
    }
    number.parse().ok()
}

/// Whether `branch` is the deterministic or recovery candidate ref for `pr`.
pub fn is_candidate_branch(pr: PrNumber, branch: &str) -> bool {
    pr != 0 && candidate_branch_pr(branch) == Some(pr)
}

/// MergeSpan check run name on the original pull request head.
pub const CHECK_NAME: &str = "mergespan";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

/// Who moved the pull request head most recently.
///
/// The runtime maps an unknown actor to [`HeadActor::Unknown`]; the core treats
/// unknown exactly like [`HeadActor::External`] so a lost webhook cannot mask a
/// user push.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadActor {
    MergeSpan,
    External,
    Unknown,
}

impl HeadActor {
    /// Unknown actors are external.
    pub fn is_external(self) -> bool {
        !matches!(self, Self::MergeSpan)
    }

    fn unknown() -> Self {
        Self::Unknown
    }
}

/// Authoritative pull request snapshot supplied by the runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestObservation {
    pub number: PrNumber,
    pub state: PrState,
    pub draft: bool,
    /// Base branch name, for example `main`.
    pub base_ref: String,
    /// Full name of the base repository, for example `owner/repo`.
    #[serde(default)]
    pub base_repo_full_name: String,
    /// Full name of the head repository. Differs for fork pull requests.
    #[serde(default)]
    pub head_repo_full_name: String,
    /// Current head commit of the pull request, called B in the plan.
    pub head_sha: Sha,
    /// Current head commit of the base branch, called A in the plan.
    #[serde(default)]
    pub base_sha: Sha,
    #[serde(default)]
    pub labels: BTreeSet<String>,
    #[serde(default = "HeadActor::unknown")]
    pub head_actor: HeadActor,
    /// Runtime-assigned, monotonically increasing observation sequence.
    pub seq: Seq,
}

impl PullRequestObservation {
    pub fn has_label(&self, label: &str) -> bool {
        self.labels.contains(label)
    }
}

/// Where a check result came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckSource {
    GitHubActions,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckConclusion {
    Success,
    Failure,
    Neutral,
    Cancelled,
    TimedOut,
    Skipped,
    ActionRequired,
    Stale,
}

impl CheckConclusion {
    /// MergeSpan requires an actual success, not neutral or skipped.
    pub fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }

    pub fn is_failure(self) -> bool {
        !self.is_success()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CheckStatus {
    Queued,
    InProgress,
    Completed { conclusion: CheckConclusion },
}

/// One check run observed on a commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckObservation {
    pub name: String,
    pub head_sha: Sha,
    pub source: CheckSource,
    /// Used to pick the newest run when a name was re-run.
    #[serde(default)]
    pub started_at_ms: u64,
    pub status: CheckStatus,
    #[serde(default)]
    pub details_url: Option<String>,
}

/// Evidence that one required check failed on the latest base head as well as
/// on the candidate.
///
/// The runtime only fills this after a best-effort read of the current base
/// branch and its completed GitHub Actions runs. It is notification and history
/// metadata, not an input to the queue decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseCheckFailure {
    /// Exact required-check name that failed on both commits.
    pub name: String,
    /// Base commit whose latest completed run for `name` failed.
    pub base_sha: Sha,
    /// Link to that base run, or to the base commit when unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details_url: Option<String>,
}

/// Authoritative check snapshot for one candidate generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksObservation {
    pub pr: PrNumber,
    pub generation: Generation,
    /// Exact candidate commit C that the runtime queried.
    pub candidate_sha: Sha,
    pub checks: Vec<CheckObservation>,
    pub seq: Seq,
}

/// Result of the mandatory final freshness read, requested after all required
/// checks pass. It is deliberately one atomic observation so the core can
/// reject the merge if any of A, B, C, tree, labels, draft state or generation
/// changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeReadinessObservation {
    /// Matches the id of the `VerifyMergeReadiness` command.
    pub request_id: CommandId,
    pub pr: PrNumber,
    pub generation: Generation,
    /// Fresh authoritative pull request snapshot.
    pub pull_request: PullRequestObservation,
    /// Current head commit of the base branch.
    pub base_sha: Sha,
    /// Current commit the candidate branch points at.
    pub candidate_ref_sha: Sha,
    /// Tree of the current candidate commit.
    pub candidate_tree_sha: Sha,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_refs_accept_only_the_two_expected_shapes() {
        assert_eq!(candidate_branch_pr("mergespan/queue/7"), Some(7));
        assert_eq!(candidate_branch_pr("mergespan/queue/7-r4"), Some(7));
        assert_eq!(candidate_sibling_branch(7, 4), "mergespan/queue/7-r4");
        assert!(is_candidate_branch(7, "mergespan/queue/7-r4"));
        assert!(!is_candidate_branch(8, "mergespan/queue/7-r4"));

        for invalid in [
            "mergespan/queue/0",
            "mergespan/queue/07",
            "mergespan/queue/7-r",
            "mergespan/queue/7-r0",
            "mergespan/queue/7-r4x",
            "mergespan/queue/7/extra",
            "mergespan/queue/7-r4/extra",
            "refs/heads/mergespan/queue/7",
        ] {
            assert_eq!(candidate_branch_pr(invalid), None, "{invalid}");
        }
    }
}
