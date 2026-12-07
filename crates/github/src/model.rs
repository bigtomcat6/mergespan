//! Typed request bodies and response models for the GitHub endpoints used by
//! MergeSpan v0.1.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::validate::{is_git_sha, validate_label_name};

/// GitHub Actions' fixed app ID. Required checks must originate from this app
/// and from the exact candidate commit.
pub const GITHUB_ACTIONS_APP_ID: u64 = 15368;

/// The repository configuration path described in the v0.1 plan.
pub const MERGESPAN_CONFIG_PATH: &str = ".github/mergespan.toml";

/// One effective rule from `GET /repos/{owner}/{repo}/rules/branches/{branch}`.
///
/// The endpoint returns the rules that apply to the branch after layering every
/// active ruleset. `parameters` stays untyped per rule kind; callers parse only
/// the fields their rule type owns so an unknown rule kind is inert.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct BranchRule {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub parameters: serde_json::Value,
}

/// A repository owner/name pair used to build REST paths.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Repo {
    owner: String,
    name: String,
}

impl Repo {
    /// Create a repository handle.
    pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Result<Self, Error> {
        let owner = owner.into();
        let name = name.into();
        crate::validate::validate_repo_component(&owner)
            .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
        crate::validate::validate_repo_component(&name)
            .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
        Ok(Self { owner, name })
    }

    /// Parse an `owner/name` full name.
    pub fn from_full_name(full_name: &str) -> Result<Self, Error> {
        crate::validate::validate_repo_full_name(full_name)
            .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
        let (owner, name) = full_name
            .split_once('/')
            .ok_or_else(|| Error::InvalidRequest("repository must be owner/name".into()))?;
        Self::new(owner, name)
    }

    /// Repository owner.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Repository name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `owner/name`.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// A label returned by GitHub.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Label {
    /// Label ID, when present.
    #[serde(default)]
    pub id: Option<u64>,
    /// Label name.
    pub name: String,
    /// Label color without a leading `#`.
    #[serde(default)]
    pub color: Option<String>,
    /// Label description.
    #[serde(default)]
    pub description: Option<String>,
}

/// A GitHub user reference.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct User {
    /// Login name.
    pub login: String,
    /// Numeric ID, when present.
    #[serde(default)]
    pub id: Option<u64>,
    /// GitHub account type (for example `User` or `Bot`), when provided.
    #[serde(default, rename = "type")]
    pub account_type: Option<String>,
}

/// A Git object reference with only a SHA.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GitShaRef {
    /// Object SHA.
    pub sha: String,
    /// API URL, when present.
    #[serde(default)]
    pub url: Option<String>,
}

/// A Git object reference with a type.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GitObjectRef {
    /// Object SHA.
    pub sha: String,
    /// Object type (`commit`, `tree`, ...), when present.
    #[serde(default, rename = "type")]
    pub object_type: Option<String>,
    /// API URL, when present.
    #[serde(default)]
    pub url: Option<String>,
}

/// A branch returned by the branches API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Branch {
    /// Branch name without `refs/heads/`.
    pub name: String,
    /// Current commit.
    pub commit: BranchCommit,
    /// Whether the branch is protected.
    #[serde(default)]
    pub protected: bool,
}

/// The commit at the tip of a branch.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct BranchCommit {
    /// Commit SHA.
    pub sha: String,
    /// API URL, when present.
    #[serde(default)]
    pub url: Option<String>,
}

/// A file entry in a commit comparison.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CommitFile {
    /// Path of the file in the head (or new path for renames).
    pub filename: String,
    /// Previous path for renames.
    #[serde(default)]
    pub previous_filename: Option<String>,
    /// Change status, such as `added`, `modified`, `removed` or `renamed`.
    #[serde(default)]
    pub status: String,
}

/// A commit comparison returned by `GET /repos/{owner}/{repo}/compare/{base}...{head}`.
///
/// GitHub's response always includes `base_commit` and `merge_base_commit`,
/// but does not echo the compared head commit at the top level. The reuse proof
/// therefore verifies ancestry from these required fields and reads the exact
/// head commit separately. Missing or malformed comparison metadata fails
/// deserialization rather than being interpreted as a proof.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CommitComparison {
    /// `ahead`, `behind`, `diverged` or `identical`.
    pub status: String,
    /// Commits in `head` not in `base`.
    pub ahead_by: u64,
    /// Commits in `base` not in `head`.
    pub behind_by: u64,
    /// Total commits included in the comparison.
    pub total_commits: u64,
    /// Merge base of the two exact commits.
    pub merge_base_commit: GitShaRef,
    /// The exact compared base commit.
    pub base_commit: GitShaRef,
    /// Changed files from the first comparison page. `None` means GitHub did
    /// not include the field; an empty list means the comparison changed no
    /// files. The list is capped by GitHub at 300 entries.
    #[serde(default)]
    pub files: Option<Vec<CommitFile>>,
}

/// A Git ref returned by the refs API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GitRef {
    /// Full ref name, such as `refs/heads/main`.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Node ID, when present.
    #[serde(default)]
    pub node_id: Option<String>,
    /// API URL, when present.
    #[serde(default)]
    pub url: Option<String>,
    /// Referenced object.
    pub object: GitObjectRef,
}

/// A commit returned by the Git commits API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GitCommit {
    /// Commit SHA.
    pub sha: String,
    /// Node ID, when present.
    #[serde(default)]
    pub node_id: Option<String>,
    /// API URL, when present.
    #[serde(default)]
    pub url: Option<String>,
    /// Root tree.
    pub tree: GitShaRef,
    /// Commit message.
    #[serde(default)]
    pub message: String,
    /// Parent commits. Empty for a root commit; a squash commit has one.
    #[serde(default)]
    pub parents: Vec<GitShaRef>,
    /// Author identity, when present.
    #[serde(default)]
    pub author: Option<GitPerson>,
    /// Committer identity, when present.
    #[serde(default)]
    pub committer: Option<GitPerson>,
}

/// A Git author or committer.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GitPerson {
    /// Name.
    #[serde(default)]
    pub name: Option<String>,
    /// Email address.
    #[serde(default)]
    pub email: Option<String>,
    /// ISO-8601 timestamp.
    #[serde(default)]
    pub date: Option<String>,
}

/// A tree returned by the Git trees API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GitTree {
    /// Tree SHA.
    pub sha: String,
    /// API URL, when present.
    #[serde(default)]
    pub url: Option<String>,
    /// True when the response was truncated by GitHub.
    pub truncated: bool,
    /// Entries in the tree.
    pub tree: Vec<GitTreeEntry>,
}

/// One entry in a Git tree.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GitTreeEntry {
    /// Repository-relative path.
    pub path: String,
    /// File mode.
    pub mode: String,
    /// Object type.
    #[serde(rename = "type")]
    pub object_type: String,
    /// Object SHA.
    pub sha: String,
    /// Blob size, when present.
    #[serde(default)]
    pub size: Option<u64>,
}

/// Repository metadata used to discover the actual default branch.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RepositoryMetadata {
    /// Repository ID.
    pub id: u64,
    /// `owner/name`.
    pub full_name: String,
    /// Repository default branch, when GitHub returns it.
    #[serde(default)]
    pub default_branch: Option<String>,
}

/// A repository summary embedded in a pull request.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RepositorySummary {
    /// Repository ID.
    pub id: u64,
    /// `owner/name`.
    pub full_name: String,
    /// Short name.
    #[serde(default)]
    pub name: Option<String>,
    /// Owner.
    #[serde(default)]
    pub owner: Option<User>,
}

/// One side (head or base) of a pull request.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PullRequestBranch {
    /// Commit SHA.
    pub sha: String,
    /// Branch name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Human-readable label such as `owner:branch`.
    #[serde(default)]
    pub label: Option<String>,
    /// Repository, or null when the source repository was deleted.
    #[serde(default)]
    pub repo: Option<RepositorySummary>,
    /// User that owns the source branch.
    #[serde(default)]
    pub user: Option<User>,
}

/// One commit returned by the pull-request commits API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PullRequestCommit {
    /// Commit SHA.
    pub sha: String,
    /// Git commit metadata.
    #[serde(default)]
    pub commit: PullRequestCommitDetails,
    /// GitHub user linked to the commit author, when recognized.
    #[serde(default)]
    pub author: Option<User>,
    /// Parent commits.
    #[serde(default)]
    pub parents: Vec<GitShaRef>,
}

/// The Git portion of a pull-request commit.
#[derive(Clone, Debug, PartialEq, Eq, Default, Deserialize)]
pub struct PullRequestCommitDetails {
    /// Git author identity.
    #[serde(default)]
    pub author: Option<GitPerson>,
    /// Full commit message.
    #[serde(default)]
    pub message: String,
}

/// A pull request returned by the pulls API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PullRequest {
    /// Pull request number.
    pub number: u64,
    /// `open` or `closed`.
    pub state: String,
    /// Whether the pull request is a draft.
    #[serde(default)]
    pub draft: bool,
    /// Whether the pull request has been merged.
    #[serde(default)]
    pub merged: bool,
    /// Merge commit SHA after a merge, or a synthetic value while unmerged.
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    /// Title.
    #[serde(default)]
    pub title: String,
    /// Number of commits in the pull request, when present.
    #[serde(default)]
    pub commits: u64,
    /// Body, when present.
    #[serde(default)]
    pub body: Option<String>,
    /// Source branch.
    pub head: PullRequestBranch,
    /// Target branch.
    pub base: PullRequestBranch,
    /// Labels.
    #[serde(default)]
    pub labels: Vec<Label>,
    /// Author.
    #[serde(default)]
    pub user: Option<User>,
    /// Last update timestamp.
    #[serde(default)]
    pub updated_at: Option<String>,
    /// Merge timestamp.
    #[serde(default)]
    pub merged_at: Option<String>,
    /// Mergeability, when GitHub computed it for this response.
    #[serde(default)]
    pub mergeable: Option<bool>,
    /// Mergeable state, when GitHub computed it for this response.
    #[serde(default)]
    pub mergeable_state: Option<String>,
    /// Web URL, when present.
    #[serde(default)]
    pub html_url: Option<String>,
}

impl PullRequest {
    /// Whether the pull request is open and not a draft.
    pub fn is_open_and_ready(&self) -> bool {
        self.state == "open" && !self.draft
    }

    /// Whether the given label is present.
    pub fn has_label(&self, name: &str) -> bool {
        self.labels.iter().any(|label| label.name == name)
    }

    /// Every label name.
    pub fn label_names(&self) -> Vec<&str> {
        self.labels
            .iter()
            .map(|label| label.name.as_str())
            .collect()
    }
}

/// Request body for creating a branch ref.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CreateRefRequest {
    /// Full ref name, `refs/heads/...`.
    pub r#ref: String,
    /// Commit SHA the new ref points at.
    pub sha: String,
}

/// Request body for the merge-branch API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MergeBranchRequest {
    /// Branch to merge into.
    pub base: String,
    /// Commit SHA or branch to merge.
    pub head: String,
    /// Optional merge commit message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
}

/// A successful merge-branch response.
///
/// GitHub has returned this body in more than one shape; only `sha` is treated
/// as required. Callers should fetch the commit for authoritative tree and
/// parent data.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct MergeCommitResponse {
    /// Merge commit SHA.
    pub sha: String,
    /// Root tree, when present at the top level.
    #[serde(default)]
    pub tree: Option<GitShaRef>,
    /// Parents, when present at the top level.
    #[serde(default)]
    pub parents: Option<Vec<GitShaRef>>,
    /// Nested commit details.
    #[serde(default)]
    pub commit: Option<MergeCommitDetails>,
}

/// Nested commit details in a merge response.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct MergeCommitDetails {
    /// Commit message.
    #[serde(default)]
    pub message: Option<String>,
    /// Root tree.
    #[serde(default)]
    pub tree: Option<GitShaRef>,
}

/// Result of merging one commit or branch into another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeOutcome {
    /// A merge commit was created.
    Merged(MergeCommitResponse),
    /// GitHub reported HTTP 204: there was nothing to merge.
    AlreadyUpToDate,
}

/// The only merge method supported by MergeSpan v0.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum MergeMethod {
    /// Squash merge.
    #[serde(rename = "squash")]
    Squash,
}

/// Request body for the pull-request merge API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MergePullRequest {
    /// Expected PR head SHA. GitHub rejects the merge if it changed.
    pub sha: String,
    /// Always squash in v0.1.
    pub merge_method: MergeMethod,
    /// Optional squash commit title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_title: Option<String>,
    /// Optional squash commit message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
}

impl MergePullRequest {
    /// Build a squash merge request for an exact expected head SHA.
    pub fn squash(head_sha: impl Into<String>) -> Result<Self, Error> {
        let sha = head_sha.into();
        if !is_git_sha(&sha) {
            return Err(Error::InvalidRequest(
                "head sha is not a git object id".into(),
            ));
        }
        Ok(Self {
            sha,
            merge_method: MergeMethod::Squash,
            commit_title: None,
            commit_message: None,
        })
    }

    /// Validate this body before serialization.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_git_sha(&self.sha) {
            return Err(Error::InvalidRequest(
                "head sha is not a git object id".into(),
            ));
        }
        Ok(())
    }
}

/// Response from the pull-request merge API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct MergePullResult {
    /// Merge commit SHA when merged.
    #[serde(default)]
    pub sha: Option<String>,
    /// Whether GitHub merged the pull request.
    #[serde(default)]
    pub merged: bool,
    /// Human-readable result.
    #[serde(default)]
    pub message: String,
}

/// What a post-merge reconciliation found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SquashReconciliation {
    /// The squash commit has the expected single parent and tree.
    Verified {
        /// Squash merge commit SHA.
        merge_commit_sha: String,
    },
    /// The pull request is not merged.
    NotMerged {
        /// Current PR head SHA.
        head_sha: String,
    },
    /// The PR head no longer matches the validated head.
    HeadChanged {
        /// Expected head SHA.
        expected: String,
        /// Actual head SHA.
        actual: String,
    },
    /// The PR is marked merged but no merge commit SHA is available.
    MergeCommitMissing,
    /// The merge commit does not have exactly one parent.
    ParentCountMismatch {
        /// Merge commit SHA.
        merge_commit_sha: String,
        /// Actual parent SHAs.
        parents: Vec<String>,
    },
    /// The squash commit's parent is not the validated base commit.
    BaseMismatch {
        /// Expected base SHA.
        expected: String,
        /// Actual parent SHAs.
        parents: Vec<String>,
    },
    /// The squash commit's tree differs from the validated candidate tree.
    TreeMismatch {
        /// Expected tree SHA.
        expected: String,
        /// Actual tree SHA.
        actual: String,
    },
}

/// Expected identities for a post-merge reconciliation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SquashExpectation {
    /// PR head SHA that was validated.
    pub head_sha: String,
    /// Base branch SHA the candidate was built on.
    pub base_sha: String,
    /// Candidate root tree SHA.
    pub tree_sha: String,
}

impl SquashExpectation {
    /// Validate the expected object IDs.
    pub fn validate(&self) -> Result<(), Error> {
        for (field, value) in [
            ("head_sha", &self.head_sha),
            ("base_sha", &self.base_sha),
            ("tree_sha", &self.tree_sha),
        ] {
            if !is_git_sha(value) {
                return Err(Error::InvalidRequest(format!(
                    "{field} is not a git object id"
                )));
            }
        }
        Ok(())
    }
}

/// Check-run state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// Queued.
    #[default]
    Queued,
    /// Running.
    InProgress,
    /// Finished.
    Completed,
    /// Waiting for a status.
    Waiting,
    /// Requested.
    Requested,
    /// Pending.
    Pending,
    /// A status this version does not know. It is never treated as success.
    #[serde(other)]
    Unknown,
}

impl CheckStatus {
    /// Stable wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Waiting => "waiting",
            Self::Requested => "requested",
            Self::Pending => "pending",
            Self::Unknown => "unknown",
        }
    }

    /// Whether this status means the check has finished.
    pub const fn is_completed(self) -> bool {
        matches!(self, Self::Completed)
    }
}

/// Check-run conclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckConclusion {
    /// Success.
    Success,
    /// Failure.
    Failure,
    /// Neutral.
    Neutral,
    /// Cancelled.
    Cancelled,
    /// Skipped.
    Skipped,
    /// Timed out.
    TimedOut,
    /// Action required.
    ActionRequired,
    /// Stale.
    Stale,
    /// Startup failure.
    StartupFailure,
    /// A conclusion this version does not know. It is never treated as success.
    #[serde(other)]
    Unknown,
}

impl CheckConclusion {
    /// Stable wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Neutral => "neutral",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::TimedOut => "timed_out",
            Self::ActionRequired => "action_required",
            Self::Stale => "stale",
            Self::StartupFailure => "startup_failure",
            Self::Unknown => "unknown",
        }
    }

    /// Whether this conclusion is a literal success.
    ///
    /// MergeSpan requires `success` for a required check. `neutral` and
    /// `skipped` are not treated as passing: a skipped job may mean the
    /// verification never ran.
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }
}

/// The app that produced a check run or check suite.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CheckApp {
    /// App ID.
    pub id: u64,
    /// App slug.
    #[serde(default)]
    pub slug: Option<String>,
    /// App name.
    #[serde(default)]
    pub name: Option<String>,
}

/// A check suite reference embedded in a check run.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CheckSuiteRef {
    /// Check suite ID.
    pub id: u64,
}

/// A pull request reference embedded in a check run or suite.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CheckPullRequestRef {
    /// Pull request number.
    pub number: u64,
}

/// Output produced by a check run.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CheckRunOutputSummary {
    /// Title.
    #[serde(default)]
    pub title: Option<String>,
    /// Summary.
    #[serde(default)]
    pub summary: Option<String>,
    /// Full text.
    #[serde(default)]
    pub text: Option<String>,
    /// Number of annotations.
    #[serde(default)]
    pub annotations_count: Option<u64>,
}

/// A check run returned by the checks API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CheckRun {
    /// Check run ID.
    pub id: u64,
    /// Check name.
    pub name: String,
    /// Exact commit the check ran on.
    pub head_sha: String,
    /// Caller-defined correlation value.
    #[serde(default)]
    pub external_id: Option<String>,
    /// Status.
    pub status: CheckStatus,
    /// Conclusion, only when completed.
    #[serde(default)]
    pub conclusion: Option<CheckConclusion>,
    /// Start timestamp.
    #[serde(default)]
    pub started_at: Option<String>,
    /// Completion timestamp.
    #[serde(default)]
    pub completed_at: Option<String>,
    /// Producing app.
    #[serde(default)]
    pub app: Option<CheckApp>,
    /// Check suite reference.
    #[serde(default)]
    pub check_suite: Option<CheckSuiteRef>,
    /// Details URL.
    #[serde(default)]
    pub details_url: Option<String>,
    /// Output summary.
    #[serde(default)]
    pub output: Option<CheckRunOutputSummary>,
    /// Associated pull requests, when present.
    #[serde(default)]
    pub pull_requests: Vec<CheckPullRequestRef>,
}

impl CheckRun {
    /// Whether this is a completed literal-success check from GitHub Actions.
    pub fn is_actions_success(&self) -> bool {
        self.app.as_ref().map(|app| app.id) == Some(GITHUB_ACTIONS_APP_ID)
            && self.status.is_completed()
            && self.conclusion.is_some_and(CheckConclusion::is_success)
    }
}

/// Check-runs page returned by the commits checks API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CheckRunsPage {
    /// Total check runs matching the query.
    #[serde(default)]
    pub total_count: u64,
    /// Check runs on this page.
    #[serde(default)]
    pub check_runs: Vec<CheckRun>,
}

/// All check runs for one commit, with the advertised total.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRunsAll {
    /// Total count reported by GitHub.
    pub total_count: u64,
    /// All collected runs.
    pub runs: Vec<CheckRun>,
}

/// Output attached to a check run request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CheckRunOutput {
    /// Title.
    pub title: String,
    /// Summary (Markdown).
    pub summary: String,
    /// Full text (Markdown).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Request body for creating a check run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CreateCheckRun {
    /// Check name. MergeSpan uses `mergespan`.
    pub name: String,
    /// Exact commit to attach the check to.
    pub head_sha: String,
    /// Details URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details_url: Option<String>,
    /// Caller-defined correlation value, used to reconcile prior writes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Status.
    pub status: CheckStatus,
    /// Start timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Conclusion. Required when status is completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<CheckConclusion>,
    /// Output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<CheckRunOutput>,
}

impl CreateCheckRun {
    /// Build a check run body and validate it.
    pub fn new(
        name: impl Into<String>,
        head_sha: impl Into<String>,
        status: CheckStatus,
    ) -> Result<Self, Error> {
        let value = Self {
            name: name.into(),
            head_sha: head_sha.into(),
            details_url: None,
            external_id: None,
            status,
            started_at: None,
            conclusion: None,
            output: None,
        };
        value.validate()?;
        Ok(value)
    }

    /// Validate names, IDs, and status/conclusion consistency.
    pub fn validate(&self) -> Result<(), Error> {
        if self.name.trim().is_empty() {
            return Err(Error::InvalidRequest("check name is empty".into()));
        }
        if !is_git_sha(&self.head_sha) {
            return Err(Error::InvalidRequest(
                "check head_sha is not a git object id".into(),
            ));
        }
        if self.status == CheckStatus::Unknown {
            return Err(Error::InvalidRequest(
                "check status must be a known value".into(),
            ));
        }
        if self.conclusion == Some(CheckConclusion::Unknown) {
            return Err(Error::InvalidRequest(
                "check conclusion must be a known value".into(),
            ));
        }
        match (self.status, self.conclusion) {
            (CheckStatus::Completed, Some(_)) => {}
            (CheckStatus::Completed, None) => {
                return Err(Error::InvalidRequest(
                    "completed check run requires a conclusion".into(),
                ));
            }
            (_, Some(_)) => {
                return Err(Error::InvalidRequest(
                    "a conclusion requires status `completed`".into(),
                ));
            }
            (_, None) => {}
        }
        Ok(())
    }
}

/// Request body for updating a check run.
///
/// `conclusion` and `details_url` are optional non-null fields in the GitHub
/// 2022-11-28 schema: omit them when absent, and never send an explicit
/// `null`. A stale details link is replaced with a current candidate/job or
/// legitimate pull-request URL instead of being cleared to null.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateCheckRun {
    /// New status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<CheckStatus>,
    /// New conclusion. Omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<CheckConclusion>,
    /// New details URL. Omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details_url: Option<String>,
    /// New output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<CheckRunOutput>,
    /// Completion timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
}

impl UpdateCheckRun {
    /// Validate status and conclusion consistency.
    pub fn validate(&self) -> Result<(), Error> {
        if self.status == Some(CheckStatus::Unknown) {
            return Err(Error::InvalidRequest(
                "check status must be a known value".into(),
            ));
        }
        if self.conclusion == Some(CheckConclusion::Unknown) {
            return Err(Error::InvalidRequest(
                "check conclusion must be a known value".into(),
            ));
        }
        if self.conclusion.is_some() && self.status != Some(CheckStatus::Completed) {
            return Err(Error::InvalidRequest(
                "a conclusion requires status `completed`".into(),
            ));
        }
        Ok(())
    }
}

/// A create-or-update decision for the MergeSpan check run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckRunUpsert {
    /// No prior write was found; create a new check run.
    Create(CreateCheckRun),
    /// A prior write was persisted; update it in place.
    Update {
        /// Check run ID returned by the earlier create call.
        check_run_id: u64,
        /// Fields to update.
        update: UpdateCheckRun,
    },
}

/// Identifies a check run owned by this App, for reconciliation after a crash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRunIdentity {
    /// The MergeSpan App ID.
    pub app_id: u64,
    /// Check name, normally `mergespan`.
    pub name: String,
    /// PR head SHA the check is attached to.
    pub head_sha: String,
    /// Deterministic correlation value chosen by the caller.
    pub external_id: Option<String>,
}

impl CheckRunIdentity {
    /// Validate identity fields.
    pub fn validate(&self) -> Result<(), Error> {
        if self.app_id == 0 {
            return Err(Error::InvalidRequest("check app_id is zero".into()));
        }
        if self.name.trim().is_empty() {
            return Err(Error::InvalidRequest("check name is empty".into()));
        }
        if !is_git_sha(&self.head_sha) {
            return Err(Error::InvalidRequest(
                "check head_sha is not a git object id".into(),
            ));
        }
        Ok(())
    }
}

/// Pull request associated with a workflow run.
///
/// GitHub includes this array for `pull_request*` runs. Only the identity used
/// to prove the run belongs to the queue's exact pull request is typed.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WorkflowPullRequestRef {
    /// Pull request number.
    pub number: u64,
    /// Head commit metadata, when present.
    #[serde(default)]
    pub head: Option<WorkflowPullRequestHead>,
}

/// Head side of a pull request embedded in a workflow run.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WorkflowPullRequestHead {
    /// Exact head commit SHA.
    pub sha: String,
}

/// Workflow run returned by the Actions runs API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WorkflowRun {
    /// Run ID.
    pub id: u64,
    /// Workflow name.
    #[serde(default)]
    pub name: String,
    /// Commit the run is for.
    pub head_sha: String,
    /// Branch the run is for.
    #[serde(default)]
    pub head_branch: Option<String>,
    /// Triggering event.
    #[serde(default)]
    pub event: String,
    /// Status.
    #[serde(default)]
    pub status: Option<CheckStatus>,
    /// Conclusion.
    #[serde(default)]
    pub conclusion: Option<CheckConclusion>,
    /// Workflow ID.
    #[serde(default)]
    pub workflow_id: u64,
    /// Attempt number.
    #[serde(default)]
    pub run_attempt: Option<u64>,
    /// Check suite associated with the run (shared by reruns).
    #[serde(default)]
    pub check_suite_id: Option<u64>,
    /// Run number.
    #[serde(default)]
    pub run_number: Option<u64>,
    /// Workflow file path.
    #[serde(default)]
    pub path: Option<String>,
    /// Creation timestamp.
    #[serde(default)]
    pub created_at: Option<String>,
    /// Last update timestamp.
    #[serde(default)]
    pub updated_at: Option<String>,
    /// Pull requests associated with this run, when GitHub provides them.
    ///
    /// GitHub normally omits this key for `push` runs, but some payloads echo
    /// an explicit `null`. Both mean "no association"; only a real array is
    /// evidence. Treating `null` as a deserialization error would break
    /// ordinary candidate polling in `queue_only`, where the field is never
    /// consulted. An unreadable association stays an empty list.
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    pub pull_requests: Vec<WorkflowPullRequestRef>,
}

#[derive(Deserialize)]
pub(crate) struct WorkflowJobsPage {
    pub total_count: u64,
    pub jobs: Vec<WorkflowJob>,
}

/// Identity of a job returned by the attempt-specific Actions endpoint.
#[derive(Deserialize)]
pub struct WorkflowJob {
    pub name: String,
    pub run_id: u64,
    pub run_attempt: Option<u64>,
    pub head_sha: String,
    pub check_run_url: String,
}

/// Deserialize a missing or explicit `null` collection as its default.
///
/// GitHub emits optional arrays as either absent or `null` depending on the
/// endpoint and payload version. `#[serde(default)]` alone only covers the
/// absent case: `Vec<T>` rejects `null`. Keep the typed field a plain `Vec`
/// so callers never branch on an Option that only models transport noise.
fn deserialize_null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Option::unwrap_or_default)
}

impl WorkflowRun {
    /// Whether this run was triggered by a push to the exact candidate ref and
    /// commit. This is the only shape eligible for cancellation.
    pub fn is_exact_push_run(&self, head_sha: &str, candidate_branch: &str) -> bool {
        self.head_sha == head_sha
            && self.event == "push"
            && self.head_branch.as_deref() == Some(candidate_branch)
    }

    /// Whether GitHub explicitly associates this run with `pull` at the exact
    /// `head_sha`. Empty association metadata proves nothing.
    pub fn is_pull_request_run(&self, pull: u64, head_sha: &str) -> bool {
        self.head_sha == head_sha
            && matches!(self.event.as_str(), "pull_request" | "pull_request_target")
            && self.pull_requests.iter().any(|candidate| {
                candidate.number == pull
                    && candidate
                        .head
                        .as_ref()
                        .is_none_or(|head| head.sha == head_sha)
            })
    }
}

/// Workflow-runs page returned by the Actions runs API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WorkflowRunsPage {
    /// Total workflow runs matching the query.
    #[serde(default)]
    pub total_count: u64,
    /// Runs on this page.
    #[serde(default)]
    pub workflow_runs: Vec<WorkflowRun>,
}

/// Query parameters for listing check runs for a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRunQuery {
    /// Restrict to one app.
    pub app_id: Option<u64>,
    /// Restrict to one check name.
    pub check_name: Option<String>,
    /// Page size, 1-100.
    pub per_page: u8,
}

impl Default for CheckRunQuery {
    fn default() -> Self {
        Self {
            app_id: None,
            check_name: None,
            per_page: 100,
        }
    }
}

impl CheckRunQuery {
    /// Validate query values.
    pub fn validate(&self) -> Result<(), Error> {
        if self.app_id.is_some_and(|app_id| app_id == 0) {
            return Err(Error::InvalidRequest("check app_id is zero".into()));
        }
        if self
            .check_name
            .as_ref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err(Error::InvalidRequest("check_name is empty".into()));
        }
        if !(1..=100).contains(&self.per_page) {
            return Err(Error::InvalidRequest("per_page must be 1-100".into()));
        }
        Ok(())
    }
}

/// Query parameters for listing workflow runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowRunQuery {
    /// Exact commit SHA.
    pub head_sha: Option<String>,
    /// Event name, such as `push`.
    pub event: Option<String>,
    /// Branch name without `refs/heads/`.
    pub branch: Option<String>,
    /// Status filter.
    pub status: Option<String>,
    /// Page size, 1-100.
    pub per_page: u8,
}

impl Default for WorkflowRunQuery {
    fn default() -> Self {
        Self {
            head_sha: None,
            event: None,
            branch: None,
            status: None,
            per_page: 100,
        }
    }
}

impl WorkflowRunQuery {
    /// Validate query values.
    pub fn validate(&self) -> Result<(), Error> {
        if self.head_sha.as_ref().is_some_and(|sha| !is_git_sha(sha)) {
            return Err(Error::InvalidRequest(
                "workflow run head_sha is not a git object id".into(),
            ));
        }
        if self
            .event
            .as_ref()
            .is_some_and(|event| event.is_empty() || event.len() > 64)
        {
            return Err(Error::InvalidRequest("workflow event is invalid".into()));
        }
        if let Some(branch) = &self.branch {
            crate::validate::validate_ref_path(branch)
                .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
        }
        if self
            .status
            .as_ref()
            .is_some_and(|status| status.is_empty() || status.len() > 64)
        {
            return Err(Error::InvalidRequest("workflow status is invalid".into()));
        }
        if !(1..=100).contains(&self.per_page) {
            return Err(Error::InvalidRequest("per_page must be 1-100".into()));
        }
        Ok(())
    }
}

/// A file returned by the repository contents API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct FileContent {
    /// Object type, normally `file`.
    #[serde(rename = "type")]
    pub content_type: String,
    /// Encoding, normally `base64`.
    #[serde(default)]
    pub encoding: Option<String>,
    /// Encoded contents.
    #[serde(default)]
    pub content: Option<String>,
    /// Blob SHA.
    pub sha: String,
    /// Path.
    pub path: String,
    /// Size in bytes.
    #[serde(default)]
    pub size: u64,
    /// API URL, when present.
    #[serde(default)]
    pub url: Option<String>,
    /// Download URL, when present. Never followed by this crate.
    #[serde(default)]
    pub download_url: Option<String>,
}

impl FileContent {
    /// Decode the base64 file body.
    ///
    /// GitHub omits `content` and reports `encoding: "none"` for files above
    /// its inline size limit; that is rejected rather than silently returning
    /// an empty configuration.
    pub fn decoded_bytes(&self) -> Result<Vec<u8>, Error> {
        if self.content_type != "file" {
            return Err(Error::UnexpectedResponse(
                "repository path is not a file".into(),
            ));
        }
        let encoding = self.encoding.as_deref().unwrap_or("");
        if !encoding.eq_ignore_ascii_case("base64") {
            return Err(Error::UnexpectedResponse(format!(
                "unsupported content encoding `{encoding}`"
            )));
        }
        let content = self
            .content
            .as_deref()
            .ok_or_else(|| Error::UnexpectedResponse("file content is missing".into()))?;
        let compact: String = content
            .chars()
            .filter(|character| !character.is_ascii_whitespace())
            .collect();
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(compact.as_bytes())
            .map_err(|_| Error::UnexpectedResponse("file content is not valid base64".into()))
    }
}

/// Permission granted to an installation token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionLevel {
    /// Read.
    Read,
    /// Write.
    Write,
    /// Admin.
    Admin,
}

/// Request body for creating an installation access token.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CreateInstallationTokenRequest {
    /// Restrict the token to these repository names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repositories: Option<Vec<String>>,
    /// Restrict the token to these repository IDs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_ids: Option<Vec<u64>>,
    /// Restrict the token to these permissions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<BTreeMap<String, PermissionLevel>>,
}

impl CreateInstallationTokenRequest {
    /// Build a token request scoped to repository names and permissions.
    pub fn scoped(
        repositories: Vec<String>,
        permissions: BTreeMap<String, PermissionLevel>,
    ) -> Result<Self, Error> {
        let value = Self {
            repositories: Some(repositories),
            repository_ids: None,
            permissions: Some(permissions),
        };
        value.validate()?;
        Ok(value)
    }

    /// Validate scope values.
    pub fn validate(&self) -> Result<(), Error> {
        if self.repositories.is_some() && self.repository_ids.is_some() {
            return Err(Error::InvalidRequest(
                "specify repositories or repository_ids, not both".into(),
            ));
        }
        if let Some(repositories) = &self.repositories {
            if repositories.is_empty() {
                return Err(Error::InvalidRequest(
                    "repositories must not be empty".into(),
                ));
            }
            for repository in repositories {
                if repository.is_empty()
                    || repository.contains('/')
                    || repository.chars().any(char::is_control)
                {
                    return Err(Error::InvalidRequest("repository name is invalid".into()));
                }
            }
        }
        if self
            .repository_ids
            .as_ref()
            .is_some_and(|ids| ids.is_empty() || ids.contains(&0))
        {
            return Err(Error::InvalidRequest(
                "repository_ids must be non-empty and non-zero".into(),
            ));
        }
        if let Some(permissions) = &self.permissions {
            for name in permissions.keys() {
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
                {
                    return Err(Error::InvalidRequest("permission name is invalid".into()));
                }
            }
        }
        Ok(())
    }
}

/// The App installation that currently covers one repository.
///
/// Returned by `GET /repos/{owner}/{repo}/installation`. This answer is
/// name-based, not evidence about a stored numeric repository ID.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RepositoryInstallation {
    /// Installation ID.
    pub id: u64,
}

/// The documented route a repository-installation lookup actually used.
///
/// The requested path and the final path differ only after a safe, same-origin
/// redirect to the same documented route shape. The final path is retained so
/// callers can notice a canonical rename without trusting an undocumented
/// route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryInstallationRoute {
    /// Path requested before any redirect.
    pub requested_path: String,
    /// Path that produced the final answer.
    pub final_path: String,
    /// Number of validated same-origin redirects followed.
    pub redirects: u8,
}

/// Result of `GET /repos/{owner}/{repo}/installation`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepositoryInstallationLookup {
    /// The App covers this repository under the reported installation.
    Installed {
        /// Installation returned by GitHub.
        installation: RepositoryInstallation,
        /// Route used for the answer.
        route: RepositoryInstallationRoute,
    },
    /// GitHub answered 404 on the documented route. This is a name-based
    /// negative, not authoritative numeric absence.
    NotInstalled {
        /// Route used for the answer.
        route: RepositoryInstallationRoute,
    },
}

/// An installation access token.
///
/// The token is held in a [`SecretString`](crate::auth::SecretString), is not
/// serializable, and is redacted from `Debug`.
#[derive(Clone, Deserialize)]
pub struct InstallationToken {
    /// Bearer token.
    pub token: crate::auth::SecretString,
    /// ISO-8601 expiry timestamp.
    #[serde(default)]
    pub expires_at: String,
    /// Granted permissions.
    #[serde(default)]
    pub permissions: BTreeMap<String, String>,
    /// `all` or `selected`.
    #[serde(default)]
    pub repository_selection: String,
}

impl fmt::Debug for InstallationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InstallationToken")
            .field("token", &"***")
            .field("expires_at", &self.expires_at)
            .field("permissions", &self.permissions)
            .field("repository_selection", &self.repository_selection)
            .finish()
    }
}

/// Result of probing a repository-scoped installation token.
///
/// Only an authenticated 404 maps to [`Self::Unavailable`]. A 422 also means
/// validation failure or spam and must be treated as unknown, never absence.
#[derive(Clone, Debug)]
pub enum InstallationTokenPresence {
    /// GitHub created a token scoped to the exact numeric repository.
    Present(InstallationToken),
    /// GitHub answered 404 for this installation and repository.
    Unavailable,
}

/// Request body for creating an issue comment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IssueCommentRequest {
    /// Markdown body.
    pub body: String,
}

impl IssueCommentRequest {
    /// Validate a comment body.
    pub fn new(body: impl Into<String>) -> Result<Self, Error> {
        let body = body.into();
        if body.trim().is_empty() {
            return Err(Error::InvalidRequest("comment body is empty".into()));
        }
        if body.chars().count() > 60_000 {
            return Err(Error::InvalidRequest(
                "comment body exceeds 60000 characters".into(),
            ));
        }
        Ok(Self { body })
    }
}

/// A comment returned by the issues API.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct IssueComment {
    /// Comment ID.
    pub id: u64,
    /// Markdown body.
    #[serde(default)]
    pub body: String,
    /// Web URL.
    #[serde(default)]
    pub html_url: Option<String>,
    /// Author.
    #[serde(default)]
    pub user: Option<User>,
    /// The GitHub App that performed the action, when one authored it.
    ///
    /// This is the only field that proves App authorship. The bot account's
    /// numeric `user.id` is a different value from the App id, and a human can
    /// post an identical body, so author comparison must use this field.
    #[serde(default)]
    pub performed_via_github_app: Option<CheckApp>,
}

/// Validate a label name for the remove-label endpoint.
pub(crate) fn validate_remove_label(label: &str) -> Result<(), Error> {
    validate_label_name(label).map_err(|message| Error::InvalidRequest(message.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_body_requires_conclusion_when_completed() {
        assert!(CreateCheckRun::new("mergespan", "a".repeat(40), CheckStatus::Queued).is_ok());
        assert!(CreateCheckRun::new("mergespan", "a".repeat(40), CheckStatus::Completed).is_err());
        let mut body =
            CreateCheckRun::new("mergespan", "a".repeat(40), CheckStatus::Queued).unwrap();
        body.status = CheckStatus::Completed;
        body.conclusion = Some(CheckConclusion::Success);
        assert!(body.validate().is_ok());
    }

    #[test]
    fn installation_token_debug_is_redacted() {
        let token = InstallationToken {
            token: crate::auth::SecretString::new("ghs_secret"),
            expires_at: "2026-01-01T00:00:00Z".into(),
            permissions: BTreeMap::new(),
            repository_selection: "selected".into(),
        };
        let rendered = format!("{token:?}");
        assert!(!rendered.contains("ghs_secret"));
        assert!(rendered.contains("***"));
    }

    #[test]
    fn commit_comparison_requires_the_official_base_and_merge_base_fields() {
        let (a, b, f) = ("a".repeat(40), "b".repeat(40), "f".repeat(40));
        let official = serde_json::json!({
            "status": "ahead",
            "ahead_by": 2,
            "behind_by": 0,
            "total_commits": 2,
            "base_commit": {"sha": a},
            "merge_base_commit": {"sha": a},
            "commits": [{"sha": b}],
            "files": [
                {"filename": ".github/workflows/verify.yml", "status": "modified"},
                {"filename": ".github/workflows/release.yml", "status": "renamed",
                 "previous_filename": ".github/workflows/old-release.yml"}
            ]
        });
        let comparison: CommitComparison = serde_json::from_value(official).unwrap();
        assert_eq!(comparison.status, "ahead");
        assert_eq!(comparison.ahead_by, 2);
        assert_eq!(comparison.base_commit.sha, a);
        assert_eq!(comparison.merge_base_commit.sha, a);
        let files = comparison.files.expect("first-page files");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].filename, ".github/workflows/verify.yml");
        assert_eq!(
            files[1].previous_filename.as_deref(),
            Some(".github/workflows/old-release.yml")
        );

        // A comparison without the optional first-page list stays parseable for
        // callers that only need ancestry; absence is not an empty change set.
        let without_files = serde_json::json!({
            "status": "behind",
            "ahead_by": 0,
            "behind_by": 1,
            "total_commits": 1,
            "base_commit": {"sha": a},
            "merge_base_commit": {"sha": a}
        });
        let comparison: CommitComparison = serde_json::from_value(without_files).unwrap();
        assert!(comparison.files.is_none());

        // GitHub does not echo the compared head at the top level. A response
        // missing a proof field, or carrying an unexpected old head field, is
        // still parsed only from the official required fields.
        let missing_base = serde_json::json!({
            "status": "ahead",
            "ahead_by": 1,
            "behind_by": 0,
            "total_commits": 1,
            "merge_base_commit": {"sha": a}
        });
        assert!(serde_json::from_value::<CommitComparison>(missing_base).is_err());

        let malformed = serde_json::json!({
            "status": "ahead",
            "ahead_by": "two",
            "behind_by": 0,
            "total_commits": 2,
            "base_commit": {"sha": a},
            "merge_base_commit": {"sha": f}
        });
        assert!(serde_json::from_value::<CommitComparison>(malformed).is_err());
    }

    #[test]
    fn workflow_run_pull_request_association_requires_the_exact_head() {
        let head = "b".repeat(40);
        let run: WorkflowRun = serde_json::from_value(serde_json::json!({
            "id": 1,
            "head_sha": head,
            "head_branch": "topic",
            "event": "pull_request",
            "workflow_id": 10,
            "run_attempt": 1,
            "pull_requests": [{"number": 7, "head": {"sha": head}}]
        }))
        .unwrap();
        assert!(run.is_pull_request_run(7, &head));
        assert!(!run.is_pull_request_run(8, &head));
        assert!(!run.is_pull_request_run(7, &"c".repeat(40)));

        let push: WorkflowRun = serde_json::from_value(serde_json::json!({
            "id": 2,
            "head_sha": head,
            "head_branch": "topic",
            "event": "push",
            "workflow_id": 11,
            "run_attempt": 1
        }))
        .unwrap();
        assert!(push.is_exact_push_run(&head, "topic"));
        assert!(!push.is_pull_request_run(7, &head));
    }

    #[test]
    fn workflow_run_pull_requests_accepts_absent_and_explicit_null() {
        let head = "b".repeat(40);
        // GitHub omits the key for many push runs. The default must stay an
        // empty list, not an accidental PR association.
        let absent: WorkflowRun = serde_json::from_value(serde_json::json!({
            "id": 1,
            "head_sha": head,
            "head_branch": "mergespan/queue/7",
            "event": "push",
            "status": "completed",
            "conclusion": "success",
            "workflow_id": 10,
            "run_attempt": 1
        }))
        .unwrap();
        assert!(absent.pull_requests.is_empty());
        assert!(!absent.is_pull_request_run(7, &head));

        // Some payloads carry an explicit null. This is still "no
        // association", not a reason to fail candidate polling.
        let explicit_null: WorkflowRun = serde_json::from_value(serde_json::json!({
            "id": 2,
            "head_sha": head,
            "head_branch": "mergespan/queue/7",
            "event": "push",
            "status": "completed",
            "conclusion": "success",
            "workflow_id": 10,
            "run_attempt": 1,
            "pull_requests": null
        }))
        .unwrap();
        assert!(explicit_null.pull_requests.is_empty());
        assert!(!explicit_null.is_pull_request_run(7, &head));

        // A real array remains the only positive association signal.
        let associated: WorkflowRun = serde_json::from_value(serde_json::json!({
            "id": 3,
            "head_sha": head,
            "head_branch": "topic",
            "event": "pull_request",
            "workflow_id": 10,
            "run_attempt": 1,
            "pull_requests": [{"number": 7, "head": {"sha": head}}]
        }))
        .unwrap();
        assert_eq!(associated.pull_requests.len(), 1);
        assert!(associated.is_pull_request_run(7, &head));
    }
}
