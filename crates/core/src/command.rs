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
        /// Canonical one-line title rendered by the core; falls back to the
        /// state label when absent (legacy persisted commands, internal gate
        /// transitions). Identical to the heading text of the status comment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        summary: String,
        details_url: Option<String>,
        /// Pre-fencing attempt head whose exact check this terminal publication
        /// must also retire when a removal replaced the head before publishing.
        /// Older persisted commands omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retire_head_sha: Option<Sha>,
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
    /// GitHub definitively refused the candidate merge because the App could
    /// not create or update workflow content with its approved workflows
    /// permission.
    ///
    /// `branch` has the same cleanup meaning as [`Self::CandidateCreationFailed`].
    /// The evidence carries the comparison facts used in the shared comment,
    /// check summary and console detail; it is absent only when no comparison
    /// could run, never as positive proof that the branch is current.
    WorkflowPermissionRefused {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default)]
        evidence: WorkflowPermissionEvidence,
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

/// Whether the workflow-path comparison could prove an overlap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowOverlap {
    /// At least one comparable file list was capped, missing, or unreadable.
    #[default]
    Unknown,
    /// Both complete changed-file lists named no common workflow path.
    Disjoint,
    /// At least one workflow path was returned by both complete file lists.
    Confirmed,
}

/// Evidence attached to a recognized GitHub candidate-merge refusal for the
/// App's workflows permission.
///
/// `behind_by` is `Some` only when the exact `base...head` comparison succeeded
/// and returned a recognized comparison status. `overlap` and the listed paths
/// are set only from actual changed-file entries returned on both sides of the
/// merge base; neither a capped list nor the path named by the refusal alone can
/// prove an overlap.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowPermissionEvidence {
    /// Workflow path named by GitHub's refusal message.
    #[serde(default)]
    pub refused_path: String,
    /// `behind_by` from the exact `base...head` comparison, when known.
    #[serde(default)]
    pub behind_by: Option<u64>,
    #[serde(default)]
    pub overlap: WorkflowOverlap,
    /// Workflow paths returned by both complete changed-file lists.
    #[serde(default)]
    pub overlapping_workflows: Vec<String>,
}

/// At most this many overlapping paths are rendered. The rest become a count,
/// keeping the check summary and pull request comment far below GitHub's size
/// limits even for a hostile repository with very long workflow paths.
const MAX_RENDERED_OVERLAP_PATHS: usize = 10;
/// Maximum characters rendered for one overlapping workflow path.
const MAX_RENDERED_WORKFLOW_PATH_CHARS: usize = 512;

impl WorkflowPermissionEvidence {
    /// Full actionable detail shared by the pull request comment, the failure
    /// check summary and the console event.
    ///
    /// The refusal is rendered structurally. GitHub's raw error text is never
    /// copied here because both publications render Markdown.
    pub fn detail(&self, base_ref: &str, queue_label: &str) -> String {
        let safe_base: String = base_ref
            .chars()
            .filter(|character| !character.is_control() && !character.is_whitespace())
            .collect();
        let path = code_span(&self.refused_path);
        let base = code_span(&safe_base);
        let label = code_span(queue_label);
        let merge = fenced_shell(&merge_command(&safe_base));
        let mut text = format!(
            "GitHub refused to create a merge candidate for {path}: the MergeSpan App was not \
             allowed to create or update workflow content. MergeSpan expects the App to have \
             Workflows read and write access, approved by the App owner and accepted by this \
             installation."
        );

        match self.behind_by {
            Some(0) => {
                text.push_str(&format!(
                    "\n\nThe pull request head already includes the current {base} base at the \
                     candidate commit. Do not update the branch or add the {label} label again \
                     yet. Ask a repository administrator to check the workflow rules and whether \
                     this installation has the approved Workflows write access and has accepted \
                     it. Do not change App settings or queue again blindly."
                ));
            }
            Some(behind_by) => {
                let commits = if behind_by == 1 { "commit" } else { "commits" };
                text.push_str(&format!(
                    "\n\nThe pull request head is {behind_by} {commits} behind the {base} base \
                     used for this candidate. In this candidate merge, GitHub would not let the \
                     App generate workflow content that is not already in the pull request head."
                ));
                match self.overlap {
                    WorkflowOverlap::Confirmed => {
                        text.push_str(
                            "\n\nAt least these workflow paths changed on both the branch and the \
                             base since their merge base:",
                        );
                        let shown = self
                            .overlapping_workflows
                            .len()
                            .min(MAX_RENDERED_OVERLAP_PATHS);
                        for path in &self.overlapping_workflows[..shown] {
                            text.push_str(&format!("\n- {}", code_span(&rendered_path(path))));
                        }
                        let remaining = self.overlapping_workflows.len().saturating_sub(shown);
                        if remaining > 0 {
                            text.push_str(&format!(
                                "\n- {remaining} more workflow paths, not listed."
                            ));
                        }
                        text.push_str(
                            "\n\nThose paths are confirmed overlaps. This comparison does not \
                             prove they caused the refusal, and synchronizing the branch does not \
                             guarantee the refusal will not return.",
                        );
                    }
                    WorkflowOverlap::Disjoint => {
                        text.push_str(
                            "\n\nThe branch and the base changed no common workflow path in the \
                             complete changed-file lists MergeSpan could read. This refusal is \
                             not explained by a confirmed workflow overlap.",
                        );
                    }
                    WorkflowOverlap::Unknown => {
                        text.push_str(
                            "\n\nThe changed workflow paths could not be fully compared, so \
                             overlap could not be determined.",
                        );
                    }
                }
                text.push_str(&format!(
                    "\n\nOn the pull request branch, update from the base, resolve any conflicts, \
                     push, wait for CI when your setup needs it, then add the {label} label \
                     again:\n{merge}\n\nSynchronizing the branch is a workaround: it lets the \
                     candidate merge reuse workflow content that is already in the pull request \
                     head. If the refusal returns after the head includes the base, stop and ask \
                     a repository administrator to check the workflow rules and whether this \
                     installation has the approved Workflows write access and has accepted it. \
                     Do not change App settings or queue again blindly."
                ));
            }
            None => {
                text.push_str(&format!(
                    "\n\nMergeSpan could not determine whether the pull request head already \
                     includes the current {base} base. On the pull request branch, check that \
                     first. If the head is behind, update from the base, resolve any conflicts, \
                     push, wait for CI when your setup needs it, then add the {label} label \
                     again:\n{merge}\n\nThat synchronization is a workaround. If the head already \
                     includes the base, or the refusal returns after synchronizing, stop and ask \
                     a repository administrator to check the workflow rules and whether this \
                     installation has the approved Workflows write access and has accepted it. \
                     Do not change App settings or queue again blindly."
                ));
            }
        }

        text
    }
}

/// A Markdown code span whose delimiter cannot be closed by the value itself.
fn code_span(value: &str) -> String {
    let longest = value
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    if value.starts_with([' ', '`']) || value.ends_with([' ', '`']) {
        format!("{fence} {value} {fence}")
    } else {
        format!("{fence}{value}{fence}")
    }
}

/// Bound one rendered path without changing the fact that it is a path.
fn rendered_path(path: &str) -> String {
    let mut characters = path.chars();
    let sample: String = characters
        .by_ref()
        .take(MAX_RENDERED_WORKFLOW_PATH_CHARS)
        .collect();
    if characters.next().is_some() {
        format!("{sample}…")
    } else {
        sample
    }
}

/// A copyable `git merge` command for the exact configured base ref.
fn merge_command(base_ref: &str) -> String {
    let remote_ref = format!("origin/{base_ref}");
    let quoted = format!("'{}'", remote_ref.replace('\'', "'\\''"));
    format!("git fetch origin && git merge {quoted}")
}

/// A fenced `sh` block whose fence is longer than any run of backticks in the
/// command, so a legal ref containing backticks cannot close the fence.
fn fenced_shell(command: &str) -> String {
    let longest = command
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}sh\n{command}\n{fence}")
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

    fn workflow_evidence(
        behind_by: Option<u64>,
        overlap: WorkflowOverlap,
        overlapping_workflows: &[&str],
    ) -> WorkflowPermissionEvidence {
        WorkflowPermissionEvidence {
            refused_path: ".github/workflows/verify.yml".into(),
            behind_by,
            overlap,
            overlapping_workflows: overlapping_workflows
                .iter()
                .map(|path| (*path).to_owned())
                .collect(),
        }
    }

    #[test]
    fn workflow_permission_detail_behind_with_overlap_lists_paths_and_sync_advice() {
        let detail = workflow_evidence(
            Some(3),
            WorkflowOverlap::Confirmed,
            &[
                ".github/workflows/verify.yml",
                ".github/workflows/release.yml",
            ],
        )
        .detail("release/v1", "queue");

        assert!(detail.contains("`.github/workflows/verify.yml`"));
        assert!(detail.contains("3 commits behind the `release/v1` base"));
        assert!(detail.contains("`.github/workflows/release.yml`"));
        assert!(detail.contains("confirmed overlaps"));
        assert!(detail.contains("does not prove they caused the refusal"));
        assert!(detail.contains("does not guarantee"));
        assert!(detail.contains("On the pull request branch"));
        assert!(detail.contains("```sh\ngit fetch origin && git merge 'origin/release/v1'\n```"));
        assert!(detail.contains("add the `queue` label again"));
        assert!(detail.contains("Synchronizing the branch is a workaround"));
        assert!(detail.contains("approved Workflows write access and has accepted it"));
        assert!(!detail.contains("No need to grant"));
        assert!(!detail.contains("GitHub response:"));
        assert!(!detail.contains("conflicts with the base"));
    }

    #[test]
    fn workflow_permission_detail_behind_disjoint_does_not_imply_overlap() {
        let detail =
            workflow_evidence(Some(1), WorkflowOverlap::Disjoint, &[]).detail("main", "queue");
        assert!(detail.contains("1 commit behind"));
        assert!(detail.contains("changed no common workflow path"));
        assert!(!detail.contains("At least these workflow paths changed"));
        assert!(!detail.contains("confirmed overlaps"));
        assert!(detail.contains("```sh\ngit fetch origin && git merge 'origin/main'\n```"));
        assert!(detail.contains("Synchronizing the branch is a workaround"));
        assert!(!detail.contains("No need to grant"));
    }

    #[test]
    fn workflow_permission_detail_behind_unknown_says_overlap_could_not_be_determined() {
        let detail =
            workflow_evidence(Some(2), WorkflowOverlap::Unknown, &[]).detail("main", "queue");
        assert!(detail.contains("overlap could not be determined"));
        assert!(!detail.contains("changed no common workflow path"));
        assert!(!detail.contains("confirmed overlaps"));
        assert!(detail.contains("```sh\ngit fetch origin && git merge 'origin/main'\n```"));
        assert!(!detail.contains("No need to grant"));
    }

    #[test]
    fn workflow_permission_detail_current_head_asks_an_administrator_without_requeue_advice() {
        let detail =
            workflow_evidence(Some(0), WorkflowOverlap::Unknown, &[]).detail("main", "queue");
        assert!(detail.contains("already includes the current `main` base"));
        assert!(detail.contains("Do not update the branch"));
        assert!(detail.contains("administrator"));
        assert!(detail.contains("workflow rules"));
        assert!(detail.contains("approved Workflows write access and has accepted it"));
        assert!(detail.contains("Do not change App settings"));
        assert!(!detail.contains("git fetch origin"));
        assert!(!detail.contains("No need to grant"));
        assert!(!detail.contains("conflicts with the base"));
    }

    #[test]
    fn workflow_permission_detail_unknown_ancestry_offers_both_steps_without_claiming_either() {
        let detail = workflow_evidence(None, WorkflowOverlap::Unknown, &[]).detail("main", "queue");
        assert!(detail.contains("could not determine whether the pull request head"));
        assert!(detail.contains("If the head is behind"));
        assert!(detail.contains("If the head already includes the base"));
        assert!(detail.contains("```sh\ngit fetch origin && git merge 'origin/main'\n```"));
        assert!(!detail.contains("No need to grant"));
        assert!(!detail.contains("The pull request head is"));
        assert!(!detail.contains("already includes the current `main` base at the candidate"));
        assert!(!detail.contains("At least these workflow paths changed"));
    }

    #[test]
    fn workflow_permission_detail_quotes_unusual_base_refs_and_backtick_paths() {
        let mut evidence = workflow_evidence(
            Some(1),
            WorkflowOverlap::Confirmed,
            &[".github/workflows/odd`name.yml"],
        );
        evidence.refused_path = ".github/workflows/odd`name.yml".into();
        let detail = evidence.detail("release/o'brien", "queue`label");

        assert!(
            detail
                .contains("```sh\ngit fetch origin && git merge 'origin/release/o'\\''brien'\n```")
        );
        assert!(detail.contains("``.github/workflows/odd`name.yml``"));
        assert!(detail.contains("``queue`label``"));

        let detail = evidence.detail("`release", "queue`");
        assert!(detail.contains("`` `release ``"));
        assert!(detail.contains("`` queue` ``"));
    }

    #[test]
    fn workflow_permission_detail_fence_cannot_be_closed_by_a_legal_ref() {
        let detail = workflow_evidence(Some(1), WorkflowOverlap::Unknown, &[])
            .detail("release/```x", "queue");
        assert!(
            detail.contains("````sh\ngit fetch origin && git merge 'origin/release/```x'\n````")
        );
        assert!(!detail.contains("\n```\ngit "));
    }

    #[test]
    fn workflow_permission_detail_bounds_the_confirmed_overlap_sample() {
        let mut paths: Vec<String> = (0..25)
            .map(|index| format!(".github/workflows/generated-{index:02}.yml"))
            .collect();
        paths[0] = format!(
            ".github/workflows/{}.yml",
            "a".repeat(MAX_RENDERED_WORKFLOW_PATH_CHARS * 4)
        );
        let mut evidence = workflow_evidence(Some(2), WorkflowOverlap::Confirmed, &[]);
        evidence.overlapping_workflows = paths;
        let detail = evidence.detail("main", "queue");

        assert_eq!(detail.matches("\n- `").count(), MAX_RENDERED_OVERLAP_PATHS);
        assert!(detail.contains("15 more workflow paths"));
        assert!(detail.len() < 65_535);
        assert!(detail.contains('…'), "a long path is shortened");
        assert!(!detail.contains(&"a".repeat(MAX_RENDERED_WORKFLOW_PATH_CHARS + 1)));
        assert!(!detail.contains("generated-10.yml"));
        assert!(!detail.contains("GitHub response:"));
    }
}
