//! Commands emitted by the core and their durable outcomes.
//!
//! The runtime persists state and commands in one transaction, then executes
//! commands through its outbox. Command ids are stable across restarts and are
//! the only acknowledgement currency: candidate refs are not reused until the
//! previous create/cleanup work has been acknowledged.

use serde::{Deserialize, Serialize};

use crate::model::{BaseCheckFailure, CommandId, Generation, PrNumber, Sha};

/// One durable side effect requested by the core.
///
/// `generation` identifies the queue attempt that produced the command. The
/// runtime should drop stale queue-mutating commands from superseded attempts
/// (in particular `PublishCheckRun`, so an old status cannot overwrite the
/// current one). `CleanupCandidate` is the exception: it must still delete the
/// candidate branch that its own generation created, because its acknowledgement
/// is what releases the same-name ref gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub id: CommandId,
    pub pr: PrNumber,
    pub generation: Generation,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// Create `branch` at exactly `base_sha` (A), then merge `head_sha` (B)
    /// into it. The runtime reports C and C's tree when done.
    CreateCandidate {
        branch: String,
        base_ref: String,
        base_sha: Sha,
        head_sha: Sha,
    },
    /// Prove the exact pull request head B can be verified without building a
    /// candidate: A must be an ancestor of B, and every required check other
    /// than MergeSpan's own gate must have passed on exactly B. A read-only
    /// proof; any failure selects the ordinary candidate path.
    VerifyPullRequestHeadReuse {
        branch: String,
        base_ref: String,
        base_sha: Sha,
        head_sha: Sha,
    },
    /// Read checks for the candidate commit and report them. This is the kick
    /// for a durable polling task; the runtime keeps reporting snapshots until
    /// the checks are terminal or the runtime-side wait budget is exhausted.
    VerifyCandidateChecks {
        candidate_sha: Sha,
    },
    /// Read PR + base + candidate branch atomically and report readiness.
    VerifyMergeReadiness {
        branch: String,
        base_ref: String,
        head_sha: Sha,
        base_sha: Sha,
        candidate_sha: Sha,
        /// The tested commit is the pull request head B; there is no candidate
        /// ref to read.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reuse_pr_head: bool,
    },
    /// Squash-merge the pull request with `head_sha` as the guarded head.
    /// `validation_deadline_at_ms` is the absolute end of the candidate's
    /// validation window; the runtime must not start a squash after it.
    MergePullRequest {
        branch: String,
        head_sha: Sha,
        base_sha: Sha,
        candidate_sha: Sha,
        candidate_tree_sha: Sha,
        #[serde(default)]
        validation_deadline_at_ms: Option<u64>,
        /// The tested commit is the pull request head B and its tree; no
        /// candidate branch exists.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reuse_pr_head: bool,
    },
    /// Cancel any workflow runs for the candidate and delete its branch. This
    /// is one durable multi-step task; its completion releases the ref gate.
    /// A missing branch (404) counts as success.
    CleanupCandidate {
        branch: String,
        candidate_sha: Option<Sha>,
        /// The attempt never owned a candidate ref. Retire only the durable
        /// local intents for its generation; do not read or write any ref.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reuse_pr_head: bool,
    },
    RemoveLabel {
        label: String,
    },
    /// Add a configured label. Used by dashboard operations to drive the
    /// existing label/webhook state machine; the core itself never emits it.
    AddLabel {
        label: String,
    },
    /// Apply a bundled label add, for example a comment `urgent` command or a
    /// dashboard Add. `panel_add` is a runtime-only admission hint: dashboard
    /// Adds require it so their fork guard is preserved across retries and
    /// restarts without changing the durable `add_labels` action tag. It is
    /// skipped when false so older runtimes keep decoding checkpoints written
    /// by this one.
    AddLabels {
        labels: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        panel_add: bool,
    },
    PublishCheckRun {
        name: String,
        head_sha: Sha,
        state: CheckState,
        summary: String,
        details_url: Option<String>,
    },
    Comment {
        body: String,
        /// Triggering issue-comment id when this is a reply to a verified
        /// command. The marker uses it so an identical reply to a different
        /// command still sends. Older persisted commands omit it and keep the
        /// automatic-notification marker semantics.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<u64>,
        /// An advisory lookup to prepare this notification before sending.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_failure: Option<CheckFailureNotice>,
    },
    /// Add one reaction to an issue comment. Used to acknowledge a successful
    /// command (`+1`) or reject a definitively unauthorized one (`confused`);
    /// `+1` recovery is at-most-once, while `confused` may be safely re-posted
    /// because GitHub treats the same author and content as idempotent.
    React {
        comment_id: u64,
        content: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckFailureNotice {
    pub name: String,
    pub base_ref: String,
    pub queue_label: String,
    pub summary: String,
    pub details_url: Option<String>,
}

impl CheckFailureNotice {
    pub fn body(&self, evidence: Option<&BaseCheckFailure>) -> String {
        let Self {
            name,
            base_ref,
            queue_label,
            summary,
            details_url,
        } = self;
        let mut body = format!(
            "MergeSpan removed this pull request from the queue because a required \
             check failed.\n\n- {summary}"
        );
        if let Some(url) = details_url {
            body.push_str(": ");
            body.push_str(url);
        }
        if let Some(evidence) = evidence.filter(|evidence| evidence.name == *name) {
            let commit = format!("`{base_ref}@{}`", evidence.base_sha);
            let link = match &evidence.details_url {
                Some(url) => format!("[{commit}](<{url}>)"),
                None => commit,
            };
            body.push_str(&format!(
                "\n- This same required check `{name}` also failed on {link}.\n\n\
                 This failure was likely not caused by this pull request. \
                 Wait until `{base_ref}` is fixed, then add the `{queue_label}` label again."
            ));
        } else {
            body.push_str(&format!(
                "\n\nFix the failure, then add the `{queue_label}` label again."
            ));
        }
        body
    }
}

impl Action {
    /// Stable lowercase command kind for structured logs.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::CreateCandidate { .. } => "create_candidate",
            Self::VerifyPullRequestHeadReuse { .. } => "verify_pull_request_head_reuse",
            Self::VerifyCandidateChecks { .. } => "verify_candidate_checks",
            Self::VerifyMergeReadiness { .. } => "verify_merge_readiness",
            Self::MergePullRequest { .. } => "merge_pull_request",
            Self::CleanupCandidate { .. } => "cleanup_candidate",
            Self::RemoveLabel { .. } => "remove_label",
            Self::AddLabel { .. } => "add_label",
            Self::AddLabels {
                panel_add: true, ..
            } => "panel_add_labels",
            Self::AddLabels { .. } => "add_labels",
            Self::PublishCheckRun { .. } => "publish_check_run",
            Self::Comment { .. } => "comment",
            Self::React { .. } => "react",
        }
    }
}

/// Display state of the `mergespan` check run.
///
/// Runtime mapping: `Queued` and `Validating` are in-progress, `Success` is a
/// completed success, `Failure` is a completed failure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CheckState {
    Queued { position: usize },
    Validating,
    Success,
    Failure,
}

impl CheckState {
    pub fn queued(position: usize) -> Self {
        Self::Queued { position }
    }
}

/// Terminal or intermediate result of one command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CommandOutcome {
    CandidateCreated {
        base_sha: Sha,
        candidate_sha: Sha,
        candidate_tree_sha: Sha,
    },
    /// Candidate created on a fresh recovery sibling because the deterministic
    /// branch was already occupied by a ref this runtime could not prove it
    /// created. The core must persist and use `branch` for every later read,
    /// merge and cleanup of this generation.
    CandidateCreatedOnBranch {
        base_sha: Sha,
        candidate_sha: Sha,
        candidate_tree_sha: Sha,
        branch: String,
    },
    /// The pull request head B is safe to verify directly. A is an ancestor of
    /// B and every required check other than MergeSpan's own gate passed on
    /// exactly B. No candidate branch exists or will be created.
    PullRequestHeadReusable {
        base_sha: Sha,
        head_sha: Sha,
        head_tree_sha: Sha,
    },
    /// Reuse was not proven. The runtime must select the ordinary candidate
    /// path; this carries no side effect and installs no ref ownership.
    PullRequestHeadReuseUnavailable,
    /// Candidate creation stopped after selecting a recovery ref, or proved
    /// that no ref it owns was left behind. `branch` names the ref this attempt
    /// created and must clean up; absent means the deterministic ref was left
    /// untouched because its ownership could not be proven.
    CandidateCreationFailed {
        #[serde(default = "FailureKind::other")]
        kind: FailureKind,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    CandidateCleaned,
    /// The squash merge succeeded and the runtime read the resulting commit.
    /// Only settle with this outcome after the parent and tree are known; if the
    /// merge result is uncertain, keep retrying instead of reporting `Failed`.
    PullRequestMerged {
        merge_sha: Sha,
        parent_sha: Sha,
        tree_sha: Sha,
    },
    /// GitHub confirmed a merge, but its actual placement was not the intended one.
    PostMergeMismatch {
        message: String,
    },
    /// Evidence changed during preflight; wait on the existing candidate again.
    RevalidateChecks,
    /// A squash PUT was definitively refused (405/422), the gate was revoked,
    /// but the pull request read-back may be inconclusive. The message is the
    /// sanitized refusal detail. Confirmed detail is retained for validation
    /// timeout; otherwise the core revalidates the candidate.
    SquashRefused {
        message: String,
        /// True only when a fresh read confirmed the pull request is unmerged.
        #[serde(default)]
        unmerged_confirmed: bool,
    },
    Completed,
    /// The task exhausted its retries or hit a permanent error. Do not use this
    /// for an unknown merge outcome; keep retrying instead.
    Failed {
        #[serde(default = "FailureKind::other")]
        kind: FailureKind,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    MergeConflict,
    Stale,
    #[default]
    Other,
}

impl FailureKind {
    fn other() -> Self {
        Self::Other
    }
}

/// Acknowledgement of a command, delivered as an event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSettlement {
    pub command_id: CommandId,
    /// Runtime clock when the command settled; used as the validation start.
    pub at_ms: u64,
    pub outcome: CommandOutcome,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The command model deployed before the dashboard guard flag. It has the
    /// old `add_labels` action and no `panel_add` field.
    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct LegacyCommand {
        id: CommandId,
        pr: PrNumber,
        generation: Generation,
        action: LegacyAction,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    #[serde(tag = "action", rename_all = "snake_case")]
    enum LegacyAction {
        AddLabels { labels: Vec<String> },
    }

    #[test]
    fn add_labels_keeps_the_legacy_wire_shape_and_defaults_the_panel_guard() {
        let labels = vec!["queue".to_owned(), "urgent".to_owned()];
        let old_body = json!({
            "id": 4,
            "pr": 7,
            "generation": 1,
            "action": {"action": "add_labels", "labels": labels}
        });
        let command: Command = serde_json::from_value(old_body).unwrap();
        assert_eq!(
            command.action,
            Action::AddLabels {
                labels: labels.clone(),
                panel_add: false,
            }
        );
        assert_eq!(command.action.kind(), "add_labels");

        assert_eq!(
            serde_json::to_value(Action::AddLabels {
                labels: labels.clone(),
                panel_add: false,
            })
            .unwrap(),
            json!({"action": "add_labels", "labels": labels})
        );

        let guarded = serde_json::to_value(Command {
            id: 4,
            pr: 7,
            generation: 1,
            action: Action::AddLabels {
                labels: labels.clone(),
                panel_add: true,
            },
        })
        .unwrap();
        assert_eq!(guarded["action"]["action"], "add_labels");
        assert_eq!(guarded["action"]["panel_add"], true);
        assert_eq!(
            serde_json::from_value::<LegacyCommand>(guarded).unwrap(),
            LegacyCommand {
                id: 4,
                pr: 7,
                generation: 1,
                action: LegacyAction::AddLabels { labels },
            },
            "the deployed model must still decode checkpoints written by this one"
        );
    }

    #[test]
    fn the_removed_branch_only_panel_action_tag_is_not_accepted() {
        assert!(
            serde_json::from_value::<Action>(json!({
                "action": "panel_add_labels",
                "labels": ["queue"]
            }))
            .is_err()
        );
    }
}
