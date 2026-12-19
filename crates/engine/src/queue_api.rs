// SPDX-License-Identifier: AGPL-3.0-only
//! Runtime-facing GitHub adapter for the pure MergeSpan queue.
//!
//! This module performs every GitHub read and mutation requested by
//! [`mergespan_core::Action`]. It owns no storage, SQL or Durable Object
//! handle. It reads the runtime clock only to enforce the action's absolute
//! validation deadline. The caller (the Durable Object runner) must:
//!
//! 1. persist the core [`mergespan_core::Command`] and the [`SessionContext`]
//!    together, before any mutation is attempted;
//! 2. call [`QueueSession::record_intent`] and persist the context again
//!    before execution, then checkpoint the gate, squash handoff and any
//!    definitive result before proceeding past their respective callbacks;
//! 3. persist the context again after `execute` returns, even on error,
//!    before acknowledging or retrying the command;
//! 4. treat [`CommandExecution::Blocked`] as a fail-closed pause: keep the
//!    command pending, do not guess, and do not start another candidate;
//! 5. treat [`CommandExecution::Retry`] as a transient step: keep the command
//!    pending and retry after the alarm backoff.
//!
//! The context is deliberately small and serializable. It records only what
//! cannot be recovered unambiguously from GitHub:
//!
//! - the exact base/head a candidate branch was created from, so a crash
//!   between creating the ref and recording its commit cannot adopt an unknown
//!   ref;
//! - the exact squash request, so a lost merge response is resolved from the
//!   authoritative pull request instead of being retried blindly;
//! - check-run IDs already reconciled for deterministic external IDs;
//! - the latest definitive squash refusal and the exact command it belongs to,
//!   so a later ambiguous handoff can never reuse it as permission to PUT.
//!
//! Only [`mergespan_github::api::ApiRequest`] constructors are used for HTTP;
//! every request is fixed to `https://api.github.com`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::Rc;

use crate::coordinator::{ConfigSource, SYNTHETIC_COMMAND_ID_BASE};
use mergespan_core::{
    candidate_branch, candidate_sibling_branch, is_candidate_branch, parse_status_marker, Action,
    BaseCheckFailure, CheckConclusion as CoreConclusion, CheckObservation, CheckSource, CheckState,
    CheckStatus as CoreCheckStatus, ChecksObservation, CiMode, Command, CommandId, CommandOutcome,
    Config, ConfigError, Event, FailureKind, Generation, HeadActor, MergeReadinessObservation,
    PrNumber, PrState, PullRequestObservation, Seq, Sha, WorkflowOverlap,
    WorkflowPermissionEvidence, CHECK_NAME,
};
use mergespan_github::api::{
    ApiRequest, GitHubApi, Transport, TransportRequest, TransportResponse,
};
use mergespan_github::attribution::{build_squash_attribution, BotIdentity};
use mergespan_github::auth::{Auth, Signer};
use mergespan_github::checks::{
    evaluate_required_checks, infer_required_checks, plan_check_run_upsert, RequiredCheckState,
    RequiredChecksInferenceError,
};
use mergespan_github::endpoints;
use mergespan_github::error::{Error as GitHubError, SignerError, TransportError};
use mergespan_github::model::{
    Branch, CheckConclusion as GitHubConclusion, CheckRun, CheckRunIdentity, CheckRunOutput,
    CheckRunUpsert, CheckStatus as GitHubCheckStatus, CommitComparison, CreateCheckRun, GitCommit,
    GitRef, IssueComment, IssueCommentRequest, MergeOutcome, MergePullRequest, PullRequest,
    UpdateCheckRun, WorkflowJob, GITHUB_ACTIONS_APP_ID, MERGESPAN_CONFIG_PATH,
};

/// Maximum number of workflow attempt reads for one checks observation.
/// A larger fan-out would risk the Workers Free subrequest budget, so the
/// adapter fails closed instead of accepting a partial suite set.
pub const MAX_PUSH_RUN_DETAILS: usize = 20;
/// Maximum number of cancellation calls in one cleanup step. Remaining runs
/// are cancelled on the next retry after the alarm backoff.
pub const MAX_CANCELS_PER_STEP: usize = 20;
/// Maximum comment pages scanned for the deterministic marker.
pub const MAX_COMMENT_PAGES: u32 = 10;

/// Fatal adapter error. Recoverable GitHub states are represented as
/// [`CommandExecution::Retry`] or [`CommandExecution::Blocked`] instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueError {
    /// GitHub read or mutation failed.
    GitHub(GitHubError),
    /// The repository configuration is invalid.
    Config(ConfigError),
    /// `.github/mergespan.toml` does not exist at the requested commit.
    ConfigMissing,
    /// The file is absent and the branch rules cannot supply a safe
    /// configuration. The reason is safe to show to an operator.
    ConfigInference(String),
    /// File absence or effective branch rules could not be verified. This is
    /// not positive evidence of a terminal configuration failure.
    ConfigInferenceAmbiguous(String),
    /// The configuration targets a different base branch than this session.
    ConfigMismatch { declared: String, expected: String },
    /// A command or persisted context value is not usable.
    Invalid(String),
    /// More than one authoritative answer exists; guessing is unsafe.
    Ambiguous(String),
}

impl fmt::Display for QueueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitHub(error) => error.fmt(formatter),
            Self::Config(error) => error.fmt(formatter),
            Self::ConfigMissing => {
                formatter.write_str(".github/mergespan.toml is missing at the requested commit")
            }
            Self::ConfigInference(message) => write!(
                formatter,
                ".github/mergespan.toml is absent and the configuration could not be inferred: \
                 {message}"
            ),
            Self::ConfigInferenceAmbiguous(message) => write!(
                formatter,
                "effective configuration could not be verified: {message}"
            ),
            Self::ConfigMismatch { declared, expected } => write!(
                formatter,
                "mergespan.toml targets `{declared}` but this queue is for `{expected}`"
            ),
            Self::Invalid(message) => write!(formatter, "invalid queue adapter input: {message}"),
            Self::Ambiguous(message) => {
                write!(formatter, "ambiguous queue adapter state: {message}")
            }
        }
    }
}

impl std::error::Error for QueueError {}

impl From<GitHubError> for QueueError {
    fn from(error: GitHubError) -> Self {
        Self::GitHub(error)
    }
}

impl From<ConfigError> for QueueError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

/// Result of one core command execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandExecution {
    /// Advisory notification preparation, never a queue observation.
    CheckFailureEvidence(Option<BaseCheckFailure>),
    /// GitHub confirmed an actual label deletion (not an already-absent 404).
    LabelRemoved,
    /// A checkpoint vetoed the PUT (or recovery revoked a possibly green
    /// gate before handoff). Unlike a check change, this is not invalidation.
    SquashPreflightVetoed,
    /// The repository's actual default branch no longer matches the base this
    /// queue is bound to. Fail closed without rebinding or guessing; the
    /// coordinator holds the queue until the bound default is restored.
    DefaultBranchDrift { bound: String, current: String },
    /// The command is complete; apply this outcome through
    /// [`mergespan_core::CommandSettlement`].
    Settle(CommandOutcome),
    /// A read command produced an authoritative observation.
    Event(Event),
    /// The step is transiently incomplete. Keep the command pending.
    Retry(String),
    /// The mutation or its side effect cannot be proven safe. Fail closed and
    /// pause the queue; do not release the command or start another candidate.
    Blocked(String),
}

/// Result of the collaborator permission read for one comment command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentPermission {
    /// The numeric user matched and the permission is write, maintain or admin.
    Allowed,
    /// GitHub returned a recognized no-write role for the matching numeric
    /// user. This is the only result that may enter the denial cache.
    Denied,
    /// The signed command lacks a valid identity to query. This is not a
    /// confirmed denial and must never enter the denial cache.
    Invalid,
    /// The response does not prove an allow or a denial: a 404, a missing or
    /// mismatched numeric user, an absent permission, or an unrecognized
    /// value. Callers must retry and keep the final reply, never cache it.
    Unknown,
}

/// Persisted intent for a candidate branch.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BranchIntent {
    /// Original pull request number.
    pub pr: PrNumber,
    /// Queue generation that owns this branch.
    pub generation: Generation,
    /// Exact base commit A the ref was created from.
    pub base_sha: Sha,
    /// Exact pull request head B that was merged into A.
    pub head_sha: Sha,
    /// Candidate commit C once known.
    pub candidate_sha: Option<Sha>,
    /// Root tree of C once known.
    pub candidate_tree_sha: Option<Sha>,
}

impl BranchIntent {
    fn matches_create(
        &self,
        pr: PrNumber,
        generation: Generation,
        base_sha: &str,
        head_sha: &str,
    ) -> bool {
        self.pr == pr
            && self.generation == generation
            && self.base_sha == base_sha
            && self.head_sha == head_sha
    }
}

/// Persisted intent for one squash merge request.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MergeIntent {
    /// Original pull request number.
    pub pr: PrNumber,
    /// Queue generation that owns this merge.
    pub generation: Generation,
    /// Candidate branch.
    pub branch: String,
    /// Exact pull request head B.
    pub head_sha: Sha,
    /// Exact base commit A.
    pub base_sha: Sha,
    /// Exact candidate commit C.
    pub candidate_sha: Sha,
    /// Exact candidate root tree.
    pub candidate_tree_sha: Sha,
    /// Merge commit SHA acknowledged by GitHub, when already known.
    #[serde(default)]
    pub accepted_sha: Option<Sha>,
    /// An authorization PATCH may have reached GitHub. Old checkpoints lack
    /// the marker, so treat their prepared squash as possibly green.
    #[serde(default = "legacy_gate_may_be_green")]
    pub gate_may_be_green: bool,
    /// The deadline elapsed during this command's handoff, before its PUT.
    #[serde(default)]
    pub deadline_skipped_put: bool,
    /// True when this intent was created by the generation-fenced runtime and
    /// owns an attempt-scoped check run. Legacy checkpoints default to `false`
    /// so their exact pre-attempt gate run is still updated or revoked.
    #[serde(default)]
    pub attempt_check_identity: bool,
    /// The tested commit is the pull request head B; there is no candidate
    /// branch to read, cancel or delete.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reuse_pr_head: bool,
}

fn legacy_gate_may_be_green() -> bool {
    true
}

/// Checkpoint at each point of no return for a squash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SquashCheckpoint {
    Gate,
    Handoff,
    Refused,
    DeadlineSkippedPut,
}

impl MergeIntent {
    /// External ID of the exact check run this merge is allowed to green or
    /// revoke. Pending legacy intents keep using the pre-attempt shape.
    pub(crate) fn check_external_id(&self, app_id: u64) -> String {
        if self.attempt_check_identity {
            check_external_id(app_id, self.pr, self.generation, &self.head_sha)
        } else {
            legacy_check_external_id(app_id, self.pr, &self.head_sha)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn matches_action(
        &self,
        pr: PrNumber,
        generation: Generation,
        branch: &str,
        head_sha: &str,
        base_sha: &str,
        candidate_sha: &str,
        candidate_tree_sha: &str,
        reuse_pr_head: bool,
    ) -> bool {
        self.pr == pr
            && self.generation == generation
            && self.branch == branch
            && self.head_sha == head_sha
            && self.base_sha == base_sha
            && self.candidate_sha == candidate_sha
            && self.candidate_tree_sha == candidate_tree_sha
            && self.reuse_pr_head == reuse_pr_head
    }
}

/// Per-generation history of a squash the API definitively refused without
/// merging. `command_id` binds the "refusal is proven, not ambiguous" proof to
/// the exact handoff that produced it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SquashRefusal {
    /// Number of HTTP 405/422 squash refusals recorded for this generation.
    /// Diagnostic; the absolute validation window, not this count, bounds
    /// retries.
    #[serde(default)]
    pub attempts: u32,
    /// Latest sanitized GitHub message.
    #[serde(default)]
    pub message: String,
    /// Command that received the latest definitive refusal, when known.
    #[serde(default)]
    pub command_id: Option<CommandId>,
}

/// Canonical hidden-marker family for the single core-rendered status comment.
pub const STATUS_COMMENT_MARKER_PREFIX: &str = mergespan_core::STATUS_MARKER_PREFIX;
/// Canonical closing text of the strict status marker.
pub const STATUS_COMMENT_MARKER_SUFFIX: &str = mergespan_core::STATUS_MARKER_SUFFIX;

/// Runtime binding for one pull request's updatable status comment.
///
/// This is deliberately separate from the append-only [`Action::Comment`]
/// flow. Only bodies carrying [`STATUS_COMMENT_MARKER_PREFIX`] use it; historic
/// notifications keep their deterministic body markers and are never edited.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StatusCommentIntent {
    /// Newest queue attempt allowed to write the status surface. A write from
    /// an older generation is ignored, so an out-of-order retry cannot roll
    /// the visible status backwards.
    pub generation: Generation,
    /// Marker family this binding belongs to. A different family forces a
    /// fresh paginated lookup instead of trusting the cached id.
    pub marker_prefix: String,
    /// GitHub issue-comment id once a write has been confirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_id: Option<u64>,
    /// Hash of the last confirmed body, so an identical rewrite is skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_hash: Option<u64>,
    /// Command id whose create POST may have reached GitHub without a
    /// confirmed response. Set durably before the POST; never cleared
    /// implicitly, so a retry or restart can never POST a duplicate from an
    /// empty or ambiguous list. A later successful PATCH clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambiguous_create: Option<CommandId>,
}

/// Small serializable state the Durable Object must persist with the core
/// command. No GitHub response body or credential belongs here.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionContext {
    /// Candidate branch intents keyed by branch name.
    #[serde(default)]
    pub branches: BTreeMap<String, BranchIntent>,
    /// Squash merge intents keyed by core command ID.
    #[serde(default)]
    pub merges: BTreeMap<CommandId, MergeIntent>,
    /// Check-run IDs keyed by deterministic external ID.
    #[serde(default)]
    pub check_runs: BTreeMap<String, u64>,
    /// Gate-revocation outbox commands keyed by command id, pointing at the
    /// merge command whose exact attempt-scoped (or legacy pre-attempt) gate
    /// run must be revoked. A plain `PublishCheckRun` for the revocation uses
    /// the stored merge intent's identity instead of a freshly computed key,
    /// so an old green gate is revoked rather than left behind.
    #[serde(default)]
    pub revocation_merges: BTreeMap<CommandId, CommandId>,
    /// Definitive squash refusals keyed by `"<pr>:<generation>"`. This spans
    /// rebuilt merge commands so the saved detail survives revalidation and
    /// runtime restarts.
    #[serde(default)]
    pub squash_refusals: BTreeMap<String, SquashRefusal>,
    /// One status-comment binding per pull request. Missing in old checkpoints.
    #[serde(default)]
    pub status_comments: BTreeMap<PrNumber, StatusCommentIntent>,
    /// Verified App bot identity for squash co-author attribution. Cached
    /// per App with the same five-minute success TTL as `/app`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_identity: Option<CachedBotIdentity>,
    /// Recovery sibling chosen for a deterministic candidate branch that was
    /// already occupied by a ref this runtime could not prove it created.
    /// Keyed by the deterministic branch name. Persisted so a retry keeps
    /// using the same verified ref instead of inventing another one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recovery_branches: BTreeMap<String, String>,
}

impl SessionContext {
    pub(crate) fn remember_bot_identity(&mut self, app_id: u64, entry: &CachedBotIdentity) {
        if entry.app_id == app_id && entry.can_replace(self.bot_identity.as_ref()) {
            self.bot_identity = Some(entry.clone());
        }
    }
}

/// One verified bot identity returned by `GET /users/<slug>[bot]`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CachedBotIdentity {
    /// Numeric App ID that resolved this identity.
    pub app_id: u64,
    /// Bot user identity.
    pub identity: BotIdentity,
    /// Time the identity was verified, in runtime milliseconds.
    pub verified_at_ms: u64,
}

impl CachedBotIdentity {
    fn can_replace(&self, existing: Option<&Self>) -> bool {
        existing.is_none_or(|cached| {
            cached.app_id != self.app_id || cached.verified_at_ms < self.verified_at_ms
        })
    }
}

/// Deployment-wide cache of verified App bot identities, keyed by App ID.
///
/// One instance is shared by every repository in a native process. A Worker
/// owns one per isolate; Workers do not share memory between isolates, so the
/// cache is deployment-wide only within one isolate (a cold isolate resolves
/// the identity again). The five-minute TTL matches the `/app` identity cache,
/// and a failed lookup never evicts a still-valid entry.
#[derive(Default)]
pub struct BotIdentityCache {
    entries: RefCell<BTreeMap<u64, CachedBotIdentity>>,
}

impl BotIdentityCache {
    /// Fresh entry for `app_id`, if one was verified inside the TTL. The
    /// entry's verification time travels with it so a caller refreshing a
    /// durable per-repository copy keeps the same TTL.
    pub fn get(&self, app_id: u64, now_ms: u64) -> Option<CachedBotIdentity> {
        self.entries
            .borrow()
            .get(&app_id)
            .filter(|cached| {
                cached.app_id == app_id
                    && now_ms.saturating_sub(cached.verified_at_ms)
                        < crate::coordinator::APP_IDENTITY_CACHE_MS
            })
            .cloned()
    }

    /// Remember a verified identity. Only a successful resolution calls this,
    /// so an error never evicts a valid entry.
    pub fn put(&self, entry: CachedBotIdentity) {
        let mut entries = self.entries.borrow_mut();
        if entry.can_replace(entries.get(&entry.app_id)) {
            entries.insert(entry.app_id, entry);
        }
    }
}

/// One authoritative pull request read plus its display data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestRead {
    pub observation: PullRequestObservation,
    pub title: String,
    pub author: Option<String>,
}

/// Repository, configuration and exact base commit loaded for one queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryBootstrap {
    /// Repository handle.
    pub repo: mergespan_github::model::Repo,
    /// Validated configuration read at `base_sha`.
    pub config: Config,
    /// Whether `config` came from the file or from inferred branch rules.
    pub config_source: ConfigSource,
    /// Base branch name.
    pub base_ref: String,
    /// Exact base commit the configuration was read from.
    pub base_sha: Sha,
}

/// GitHub adapter for one repository and one base branch.
///
/// The generic parameters are the runtime's HTTP transport and RS256 signer,
/// so this type compiles for Cloudflare and for native tests.
pub struct QueueSession<T, S> {
    api: GitHubApi<T, S>,
    repo: mergespan_github::model::Repo,
    app_id: u64,
    config: Config,
    config_source: ConfigSource,
    /// Optional deployment-wide bot identity cache supplied by the runtime.
    bot_identity_cache: Option<Rc<BotIdentityCache>>,
}

impl<T, S> QueueSession<T, S> {
    /// Create a session from an already loaded configuration file.
    pub fn new(
        api: GitHubApi<T, S>,
        repo: mergespan_github::model::Repo,
        app_id: u64,
        config: Config,
    ) -> Result<Self, QueueError> {
        Self::new_with_source(api, repo, app_id, config, ConfigSource::File)
    }

    /// Create a session and remember whether the configuration was inferred.
    pub fn new_with_source(
        api: GitHubApi<T, S>,
        repo: mergespan_github::model::Repo,
        app_id: u64,
        config: Config,
        config_source: ConfigSource,
    ) -> Result<Self, QueueError> {
        if app_id == 0 {
            return Err(QueueError::Invalid("GitHub App ID is zero".into()));
        }
        config.validate()?;
        Ok(Self {
            api,
            repo,
            app_id,
            config,
            config_source,
            bot_identity_cache: None,
        })
    }

    /// Install the runtime's deployment-wide bot identity cache.
    ///
    /// Additive: sessions built without a runtime cache keep the durable
    /// per-repository `SessionContext` cache only.
    pub fn set_bot_identity_cache(&mut self, cache: Option<Rc<BotIdentityCache>>) {
        self.bot_identity_cache = cache;
    }

    /// Where this session's effective configuration came from.
    pub fn config_source(&self) -> ConfigSource {
        self.config_source
    }

    /// Repository handle.
    pub fn repo(&self) -> &mergespan_github::model::Repo {
        &self.repo
    }

    /// Configuration used for required check names and labels.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// MergeSpan App ID used for check-run ownership and App-authorship checks.
    ///
    /// This is the App id, never the bot account's user id (a different value).
    pub fn app_id(&self) -> u64 {
        self.app_id
    }

    /// URL of the pull request on github.com.
    pub fn pull_request_url(&self, pr: PrNumber) -> String {
        format!(
            "https://github.com/{}/{}/pull/{pr}",
            self.repo.owner(),
            self.repo.name()
        )
    }

    /// Resolve the configured App's verified identity from `GET /app`.
    ///
    /// Only the configured numeric App ID is accepted. The dynamic slug is
    /// never hard-coded and never fetched by the ingress.
    pub async fn app_identity(&self) -> Result<crate::coordinator::AppIdentity, QueueError>
    where
        T: Transport,
        S: Signer,
    {
        Self::read_app_identity(&self.api, self.app_id).await
    }

    pub(crate) async fn read_app_identity(
        api: &GitHubApi<T, S>,
        app_id: u64,
    ) -> Result<crate::coordinator::AppIdentity, QueueError>
    where
        T: Transport,
        S: Signer,
    {
        Self::request_app_identity(api, app_id, false).await
    }

    async fn request_app_identity(
        api: &GitHubApi<T, S>,
        app_id: u64,
        advisory: bool,
    ) -> Result<crate::coordinator::AppIdentity, QueueError>
    where
        T: Transport,
        S: Signer,
    {
        #[derive(serde::Deserialize)]
        struct App {
            id: u64,
            slug: String,
        }
        let now = now_ms().ok_or_else(|| QueueError::Invalid("clock unavailable".into()))?;
        let jwt = api.create_app_jwt(app_id, now / 1000).await?;
        let request = ApiRequest::get("/app").expect("static GitHub endpoint");
        let request = if advisory {
            request.observe_only()
        } else {
            request
        };
        let response = api.send::<App>(request, &Auth::app_jwt(jwt)).await?;
        if response.body.id != app_id {
            return Err(QueueError::Invalid(
                "GitHub returned another App identity".into(),
            ));
        }
        let slug = response.body.slug;
        if slug.is_empty()
            || slug.len() > 100
            || !slug
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(QueueError::Invalid("GitHub App slug is invalid".into()));
        }
        Ok(crate::coordinator::AppIdentity {
            id: app_id,
            login: format!("{slug}[bot]"),
            slug,
        })
    }

    /// Resolve only a possible panel echo, not every webhook. A signed bot
    /// login identifies a sender, not necessarily this installation's App.
    pub(crate) async fn app_sender_login(&self) -> Option<String>
    where
        T: Transport,
        S: Signer,
    {
        self.app_identity().await.ok().map(|app| app.login)
    }

    /// Fresh collaborator permission for one comment author.
    ///
    /// Uses the actual REST permission value and the returned numeric user ID;
    /// `author_association` is never consulted. A response allows only write,
    /// maintain and admin for the matching user. A recognized no-write role
    /// (`read`, `triage` or `none`) for that same user is a definite
    /// [`CommentPermission::Denied`]. A 404 is documented as a generic
    /// resource-not-found, so it is [`CommentPermission::Unknown`] rather than
    /// proof of denial, as are a missing/mismatched user and an unrecognized
    /// permission value.
    pub async fn comment_permission(
        &self,
        auth: &Auth,
        login: &str,
        user_id: u64,
    ) -> Result<CommentPermission, QueueError>
    where
        T: Transport,
        S: Signer,
    {
        Self::read_comment_permission(&self.api, &self.repo, auth, login, user_id).await
    }

    pub(crate) async fn read_comment_permission(
        api: &GitHubApi<T, S>,
        repo: &mergespan_github::model::Repo,
        auth: &Auth,
        login: &str,
        user_id: u64,
    ) -> Result<CommentPermission, QueueError>
    where
        T: Transport,
        S: Signer,
    {
        #[derive(serde::Deserialize)]
        struct User {
            id: u64,
        }
        #[derive(serde::Deserialize)]
        struct Body {
            #[serde(default)]
            permission: String,
            #[serde(default)]
            user: Option<User>,
        }
        // GitHub usernames are ASCII alphanumerics, hyphens and - for
        // Enterprise Managed Users - underscores. The latter is path-safe in
        // this segment and must be accepted so a legitimate EMU writer is not
        // rejected before the actual permission read.
        if user_id == 0
            || login.is_empty()
            || login.len() > 100
            || !login
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Ok(CommentPermission::Invalid);
        }
        let request = ApiRequest::get(format!(
            "/repos/{}/{}/collaborators/{login}/permission",
            repo.owner(),
            repo.name()
        ))?;
        match api.send::<Body>(request, auth).await {
            Ok(response) => {
                let Some(user) = response.body.user.as_ref() else {
                    return Ok(CommentPermission::Unknown);
                };
                if user.id != user_id {
                    return Ok(CommentPermission::Unknown);
                }
                Ok(match response.body.permission.as_str() {
                    "write" | "maintain" | "admin" => CommentPermission::Allowed,
                    "read" | "triage" | "none" => CommentPermission::Denied,
                    _ => CommentPermission::Unknown,
                })
            }
            Err(error) if error.is_not_found() => Ok(CommentPermission::Unknown),
            Err(error) => Err(QueueError::GitHub(error)),
        }
    }
}

impl<T, S> QueueSession<T, S> {
    /// Resolve this App's bot user identity for squash co-author attribution.
    ///
    /// Uses the configured numeric App ID through `GET /app` (App JWT) and
    /// then `GET /users/<slug>[bot]` with the installation token. The bot's
    /// numeric user id is distinct from the App id.
    pub async fn resolve_bot_identity(&self, auth: &Auth) -> Result<BotIdentity, QueueError>
    where
        T: Transport,
        S: Signer,
    {
        // Only attribution may bypass the shared budget and backoff for `/app`.
        let app = Self::request_app_identity(&self.api, self.app_id, true).await?;
        let user = self.api.get_user(&app.login, auth).await?;
        let user_id = user
            .id
            .filter(|id| *id > 0)
            .ok_or_else(|| QueueError::Invalid("GitHub bot user id is missing".into()))?;
        Ok(BotIdentity::new(user_id, &app.slug)?)
    }

    /// Return the cached bot identity for this App, or resolve and cache it.
    ///
    /// Prefer the newest verified entry from either cache layer:
    ///
    /// 1. the runtime's deployment-wide [`BotIdentityCache`], shared by every
    ///    repository in a native process (per isolate on Workers);
    /// 2. the durable per-repository `SessionContext` entry, so retried merge
    ///    commands do not spend the same identity reads again.
    ///
    /// Both layers share the same five-minute TTL as the `/app` identity
    /// cache. A failed resolution never evicts a still-valid entry.
    async fn cached_bot_identity(
        &self,
        auth: &Auth,
        context: &mut SessionContext,
    ) -> Result<BotIdentity, QueueError>
    where
        T: Transport,
        S: Signer,
    {
        let now = now_ms().ok_or_else(|| QueueError::Invalid("clock unavailable".into()))?;
        if let Some(cached) = self
            .bot_identity_cache
            .as_ref()
            .and_then(|cache| cache.get(self.app_id, now))
        {
            context.remember_bot_identity(self.app_id, &cached);
        }
        if let Some(cached) = &context.bot_identity {
            if cached.app_id == self.app_id
                && now.saturating_sub(cached.verified_at_ms)
                    < crate::coordinator::APP_IDENTITY_CACHE_MS
            {
                return Ok(cached.identity.clone());
            }
        }
        let identity = self.resolve_bot_identity(auth).await?;
        let entry = CachedBotIdentity {
            app_id: self.app_id,
            identity: identity.clone(),
            verified_at_ms: now,
        };
        context.remember_bot_identity(self.app_id, &entry);
        if let Some(cache) = &self.bot_identity_cache {
            cache.put(entry);
        }
        Ok(identity)
    }

    /// Build a squash body with the GitHub-equivalent commit listing and this
    /// App's bot co-author trailer.
    ///
    /// Best-effort: any failure is logged with a sanitized detail and returns
    /// `None`, so the caller sends the normal merge body. No queue decision
    /// reads this result.
    async fn prepare_squash_body(
        &self,
        auth: &Auth,
        pull: &PullRequest,
        head_sha: &str,
        context: &mut SessionContext,
    ) -> Option<MergePullRequest>
    where
        T: Transport,
        S: Signer,
    {
        // GitHub documents the pull-request commits route as capped at 250.
        // Above that cap no complete PR-scoped source is reliably available
        // here, so fail open before spending any advisory read instead of
        // fabricating or silently dropping authors; the guarded merge must
        // never block on unavailable advisory evidence.
        const PULL_REQUEST_COMMIT_CAP: usize = 250;
        if pull.commits > PULL_REQUEST_COMMIT_CAP as u64 {
            log_attribution_failure(
                pull.number,
                "commits",
                &format!(
                    "pull request reports {} commits, above the {PULL_REQUEST_COMMIT_CAP}-commit \
                     API cap; a complete PR-scoped list is unavailable",
                    pull.commits
                ),
                auth.bearer(),
            );
            return None;
        }
        let bot = match self.cached_bot_identity(auth, context).await {
            Ok(bot) => bot,
            Err(error) => {
                log_attribution_failure(pull.number, "identity", &error, auth.bearer());
                return None;
            }
        };
        let commits = match self
            .api
            .list_pull_request_commits(&self.repo, pull.number, auth)
            .await
        {
            Ok(commits) => commits,
            Err(error) => {
                log_attribution_failure(pull.number, "commits", &error, auth.bearer());
                return None;
            }
        };
        if pull.commits > 0 {
            if commits.len() as u64 != pull.commits {
                log_attribution_failure(
                    pull.number,
                    "commits",
                    &format!(
                        "received {} commits but GitHub reported {}",
                        commits.len(),
                        pull.commits
                    ),
                    auth.bearer(),
                );
                return None;
            }
        } else if commits.len() >= PULL_REQUEST_COMMIT_CAP {
            // A full cap-sized page without a reliable count cannot prove
            // completeness, so the attribution is refused rather than guessed.
            log_attribution_failure(
                pull.number,
                "commits",
                &format!(
                    "commit list reached the {PULL_REQUEST_COMMIT_CAP}-commit API cap without a \
                     reliable pull-request count; completeness is unproven"
                ),
                auth.bearer(),
            );
            return None;
        }
        match build_squash_attribution(pull.number, &pull.title, pull.user.as_ref(), &commits, &bot)
        {
            Ok(Some(attribution)) => {
                let mut body = MergePullRequest::squash(head_sha).ok()?;
                body.commit_title = Some(attribution.title);
                body.commit_message = Some(attribution.message);
                Some(body)
            }
            Ok(None) => None,
            Err(error) => {
                log_attribution_failure(pull.number, "message", &error, auth.bearer());
                None
            }
        }
    }
}

impl<T: Transport, S: Signer> QueueSession<T, S> {
    /// Discover `owner/name`'s actual default branch, then load the exact
    /// current base commit and the effective configuration at that commit.
    ///
    /// The repository's default branch is read with the installation token and
    /// validated as a ref path. An explicit `base` in the file must equal it;
    /// an omitted `base` resolves to it. The configuration file is read with
    /// `?ref=<A>`, never from a branch name or the pull request head. Only a
    /// confirmed file absence at A triggers inference from that branch's
    /// effective rules.
    pub async fn load(
        api: GitHubApi<T, S>,
        full_name: &str,
        app_id: u64,
        auth: &Auth,
    ) -> Result<(Self, RepositoryBootstrap), QueueError> {
        let repo = mergespan_github::model::Repo::from_full_name(full_name)?;
        let default_branch = api.get_repository_default_branch(&repo, auth).await?;
        Self::load_bound(api, repo, app_id, default_branch, auth).await
    }

    /// Load a queue bound to an already resolved base branch.
    ///
    /// Production callers discover the base with [`Self::load`]; tests and
    /// persisted warm state use this to avoid an extra metadata read.
    pub async fn load_bound(
        api: GitHubApi<T, S>,
        repo: mergespan_github::model::Repo,
        app_id: u64,
        base_ref: String,
        auth: &Auth,
    ) -> Result<(Self, RepositoryBootstrap), QueueError> {
        let base_sha = fetch_branch_head(&api, &repo, &base_ref, auth)
            .await?
            .ok_or_else(|| {
                QueueError::Invalid(format!("base branch `{base_ref}` does not exist"))
            })?;
        let (config, config_source) =
            load_effective_config_at(&api, &repo, &base_ref, &base_sha, &base_ref, auth).await?;
        if config.base != base_ref {
            return Err(QueueError::ConfigMismatch {
                declared: config.base.clone(),
                expected: base_ref,
            });
        }
        let bootstrap = RepositoryBootstrap {
            repo: repo.clone(),
            config: config.clone(),
            config_source,
            base_ref: base_ref.to_owned(),
            base_sha,
        };
        let session = Self::new_with_source(api, repo, app_id, config, config_source)?;
        Ok((session, bootstrap))
    }

    /// Read `.github/mergespan.toml` at an exact commit.
    ///
    /// This deliberately does not infer. Callers that must compare the
    /// effective configuration use [`Self::load_effective_config`].
    pub async fn load_config(&self, auth: &Auth, commit: &str) -> Result<Config, QueueError> {
        load_config_at(&self.api, &self.repo, commit, &self.config.base, auth).await
    }

    /// Derive the effective configuration at an exact base commit.
    ///
    /// A file at `commit` always wins. Only a confirmed absence falls through
    /// to the branch's effective rules; those rules are read from `base_ref`
    /// because GitHub does not expose them at a historical commit. An omitted
    /// TOML `base` resolves to the branch the session is bound to.
    pub async fn load_effective_config(
        &self,
        auth: &Auth,
        base_ref: &str,
        commit: &str,
    ) -> Result<(Config, ConfigSource), QueueError> {
        load_effective_config_at(
            &self.api,
            &self.repo,
            base_ref,
            commit,
            &self.config.base,
            auth,
        )
        .await
    }

    /// Fresh authoritative repository default branch.
    ///
    /// Used before advancing a reconciliation and again immediately before a
    /// squash. A failure is a transient read failure, never proof that the
    /// default changed.
    pub async fn current_default_branch(&self, auth: &Auth) -> Result<String, QueueError> {
        Ok(self
            .api
            .get_repository_default_branch(&self.repo, auth)
            .await?)
    }

    /// Current head of the configured base branch.
    pub async fn load_main(&self, auth: &Auth) -> Result<Sha, QueueError> {
        fetch_branch_head(&self.api, &self.repo, &self.config.base, auth)
            .await?
            .ok_or_else(|| {
                QueueError::Invalid(format!("base branch `{}` does not exist", self.config.base))
            })
    }

    /// Current base head and the effective configuration at that exact commit.
    pub async fn load_main_bundle(&self, auth: &Auth) -> Result<(Sha, Config), QueueError> {
        let base_sha = self.load_main(auth).await?;
        let (config, _) = self
            .load_effective_config(auth, &self.config.base, &base_sha)
            .await?;
        Ok((base_sha, config))
    }

    /// Authoritative pull request snapshot. The base SHA is the current base
    /// branch head, not the possibly stale `base.sha` embedded in the PR.
    pub async fn observe_pull_request(
        &self,
        auth: &Auth,
        number: PrNumber,
        seq: Seq,
        head_actor: HeadActor,
    ) -> Result<PullRequestObservation, QueueError> {
        Ok(self
            .observe_pull_request_detailed(auth, number, seq, head_actor)
            .await?
            .observation)
    }

    /// Authoritative pull request snapshot plus the display title and author.
    /// The title and author are advisory; no queue decision reads them.
    pub async fn observe_pull_request_detailed(
        &self,
        auth: &Auth,
        number: PrNumber,
        seq: Seq,
        head_actor: HeadActor,
    ) -> Result<PullRequestRead, QueueError> {
        let pull = fetch_pull_request(&self.api, &self.repo, number, auth).await?;
        let base_sha = fetch_branch_head(&self.api, &self.repo, &self.config.base, auth)
            .await?
            .ok_or_else(|| {
                QueueError::Invalid(format!("base branch `{}` does not exist", self.config.base))
            })?;
        map_pull_request_read(pull, base_sha, seq, head_actor)
    }

    /// Authoritative snapshots for open pull requests on the configured base,
    /// optionally filtered by a label. One base-head read is shared by all
    /// observations. `seq` increments per returned pull request.
    pub async fn observe_pull_requests(
        &self,
        auth: &Auth,
        label: Option<&str>,
        first_seq: Seq,
        head_actor: HeadActor,
    ) -> Result<Vec<PullRequestObservation>, QueueError> {
        Ok(self
            .observe_pull_requests_detailed(auth, label, first_seq, head_actor)
            .await?
            .into_iter()
            .map(|read| read.observation)
            .collect())
    }

    /// Same as [`Self::observe_pull_requests`] but keeps the display title and
    /// author for the dashboard cache.
    pub async fn observe_pull_requests_detailed(
        &self,
        auth: &Auth,
        label: Option<&str>,
        first_seq: Seq,
        head_actor: HeadActor,
    ) -> Result<Vec<PullRequestRead>, QueueError> {
        let pulls = self
            .api
            .list_open_pull_requests(&self.repo, &self.config.base, label, auth)
            .await?;
        let base_sha = fetch_branch_head(&self.api, &self.repo, &self.config.base, auth)
            .await?
            .ok_or_else(|| {
                QueueError::Invalid(format!("base branch `{}` does not exist", self.config.base))
            })?;
        pulls
            .into_iter()
            .enumerate()
            .map(|(index, pull)| {
                map_pull_request_read(
                    pull,
                    base_sha.clone(),
                    first_seq.saturating_add(index as u64),
                    head_actor,
                )
            })
            .collect()
    }

    /// Authoritative snapshots for every open pull request carrying the
    /// configured queue label. Used by the reconciliation alarm.
    pub async fn observe_queue(
        &self,
        auth: &Auth,
        first_seq: Seq,
        head_actor: HeadActor,
    ) -> Result<Vec<PullRequestObservation>, QueueError> {
        self.observe_pull_requests(auth, Some(&self.config.queue_label), first_seq, head_actor)
            .await
    }

    /// Record the durable intent for a mutating command. The caller must
    /// persist [`SessionContext`] before calling [`Self::execute`].
    ///
    /// This is idempotent for the same command. A conflicting intent for the
    /// same branch or command ID is rejected instead of overwritten.
    pub fn record_intent(
        &self,
        command: &Command,
        context: &mut SessionContext,
    ) -> Result<(), QueueError> {
        match &command.action {
            Action::CreateCandidate {
                branch,
                base_ref,
                base_sha,
                head_sha,
            } => {
                ensure_candidate_branch(command.pr, branch)?;
                if *base_ref != self.config.base {
                    return Err(QueueError::Invalid(format!(
                        "candidate base `{base_ref}` is not the configured base `{}`",
                        self.config.base
                    )));
                }
                ensure_commit_sha(base_sha, "candidate base sha")?;
                ensure_commit_sha(head_sha, "candidate head sha")?;
                match context.branches.get(branch) {
                    None => {
                        context.branches.insert(
                            branch.clone(),
                            BranchIntent {
                                pr: command.pr,
                                generation: command.generation,
                                base_sha: base_sha.clone(),
                                head_sha: head_sha.clone(),
                                candidate_sha: None,
                                candidate_tree_sha: None,
                            },
                        );
                    }
                    Some(existing)
                        if existing.matches_create(
                            command.pr,
                            command.generation,
                            base_sha,
                            head_sha,
                        ) => {}
                    Some(existing) => {
                        return Err(QueueError::Ambiguous(format!(
                            "candidate branch `{branch}` already has intent for PR #{} generation {} ({}..{})",
                            existing.pr, existing.generation, existing.base_sha, existing.head_sha
                        )));
                    }
                }
            }
            Action::MergePullRequest {
                branch,
                head_sha,
                base_sha,
                candidate_sha,
                candidate_tree_sha,
                validation_deadline_at_ms: _,
                reuse_pr_head,
            } => {
                ensure_candidate_branch(command.pr, branch)?;
                ensure_commit_sha(head_sha, "merge head sha")?;
                ensure_commit_sha(base_sha, "merge base sha")?;
                ensure_commit_sha(candidate_sha, "candidate sha")?;
                ensure_commit_sha(candidate_tree_sha, "candidate tree sha")?;
                // A reused PR head has no candidate branch intent. Its durable
                // intent is the exact action identity, created below.
                if !reuse_pr_head {
                    let branch_intent = context.branches.get(branch).ok_or_else(|| {
                        QueueError::Invalid(
                            "MergePullRequest requires the persisted candidate branch intent"
                                .into(),
                        )
                    })?;
                    if branch_intent.pr != command.pr
                        || branch_intent.generation != command.generation
                        || branch_intent.base_sha != *base_sha
                        || branch_intent.head_sha != *head_sha
                        || branch_intent.candidate_sha.as_deref() != Some(candidate_sha.as_str())
                        || branch_intent.candidate_tree_sha.as_deref()
                            != Some(candidate_tree_sha.as_str())
                    {
                        return Err(QueueError::Ambiguous(
                            "MergePullRequest does not match the persisted candidate branch intent"
                                .into(),
                        ));
                    }
                }
                match context.merges.get(&command.id) {
                    None => {
                        context.merges.insert(
                            command.id,
                            MergeIntent {
                                pr: command.pr,
                                generation: command.generation,
                                branch: branch.clone(),
                                head_sha: head_sha.clone(),
                                base_sha: base_sha.clone(),
                                candidate_sha: candidate_sha.clone(),
                                candidate_tree_sha: candidate_tree_sha.clone(),
                                accepted_sha: None,
                                gate_may_be_green: false,
                                deadline_skipped_put: false,
                                attempt_check_identity: true,
                                reuse_pr_head: *reuse_pr_head,
                            },
                        );
                    }
                    Some(existing)
                        if existing.matches_action(
                            command.pr,
                            command.generation,
                            branch,
                            head_sha,
                            base_sha,
                            candidate_sha,
                            candidate_tree_sha,
                            *reuse_pr_head,
                        ) => {}
                    Some(_) => {
                        return Err(QueueError::Ambiguous(format!(
                            "merge command {} already has a different persisted intent",
                            command.id
                        )));
                    }
                }
            }
            Action::CleanupCandidate {
                branch,
                candidate_sha,
                reuse_pr_head,
            } => {
                ensure_candidate_branch(command.pr, branch)?;
                if let Some(candidate_sha) = candidate_sha {
                    ensure_commit_sha(candidate_sha, "cleanup candidate sha")?;
                }
                // A reuse-only cleanup retires local intents. It never owned a
                // candidate ref, so no ownership or remote check applies.
                if !*reuse_pr_head {
                    if let Some(existing) = context.branches.get(branch) {
                        if existing.pr != command.pr || existing.generation != command.generation {
                            return Err(QueueError::Ambiguous(format!(
                                "cleanup generation {} does not own branch `{branch}` (PR #{} generation {})",
                                command.generation, existing.pr, existing.generation
                            )));
                        }
                    }
                }
            }
            Action::VerifyPullRequestHeadReuse {
                branch,
                base_ref,
                base_sha,
                head_sha,
            } => {
                ensure_candidate_branch(command.pr, branch)?;
                if *base_ref != self.config.base {
                    return Err(QueueError::Invalid(format!(
                        "reuse base `{base_ref}` is not the configured base `{}`",
                        self.config.base
                    )));
                }
                ensure_commit_sha(base_sha, "reuse base sha")?;
                ensure_commit_sha(head_sha, "reuse head sha")?;
            }
            Action::VerifyCandidateChecks { candidate_sha } => {
                ensure_commit_sha(candidate_sha, "checks candidate sha")?;
            }
            Action::VerifyMergeReadiness {
                branch,
                head_sha,
                base_sha,
                candidate_sha,
                ..
            } => {
                ensure_candidate_branch(command.pr, branch)?;
                ensure_commit_sha(head_sha, "readiness head sha")?;
                ensure_commit_sha(base_sha, "readiness base sha")?;
                ensure_commit_sha(candidate_sha, "readiness candidate sha")?;
            }
            Action::RemoveLabel { .. }
            | Action::AddLabel { .. }
            | Action::AddLabels { .. }
            | Action::PublishCheckRun { .. }
            | Action::CompleteLegacyCheckRun { .. }
            | Action::Comment { .. }
            | Action::React { .. } => {}
        }
        Ok(())
    }

    /// Execute one command. [`Self::record_intent`] must already have been
    /// called and persisted for every command before this function.
    ///
    /// `seq` is the runtime's next monotonic observation sequence; it is used
    /// only by read commands that return an [`Event`].
    pub async fn execute(
        &self,
        auth: &Auth,
        command: &Command,
        seq: Seq,
        context: &mut SessionContext,
    ) -> Result<CommandExecution, QueueError> {
        self.execute_with_recovery(auth, command, seq, context, false)
            .await
    }

    pub async fn execute_with_recovery(
        &self,
        auth: &Auth,
        command: &Command,
        seq: Seq,
        context: &mut SessionContext,
        recovery: bool,
    ) -> Result<CommandExecution, QueueError> {
        self.execute_guarded(auth, command, seq, context, recovery, async |_, _| false)
            .await
    }

    pub async fn execute_guarded(
        &self,
        auth: &Auth,
        command: &Command,
        seq: Seq,
        context: &mut SessionContext,
        recovery: bool,
        checkpoint: impl AsyncFnMut(SquashCheckpoint, &SessionContext) -> bool,
    ) -> Result<CommandExecution, QueueError> {
        self.log_command(auth, command, seq, async |session| {
            session
                .execute_dispatch(
                    auth,
                    command,
                    seq,
                    context,
                    recovery,
                    checkpoint,
                    async |_| false,
                )
                .await
        })
        .await
    }

    pub(crate) async fn log_command<E: fmt::Display>(
        &self,
        auth: &Auth,
        command: &Command,
        seq: Seq,
        run: impl AsyncFnOnce(
            &QueueSession<ObservedTransport<'_, T>, ForwardSigner<'_, S>>,
        ) -> Result<CommandExecution, E>,
    ) -> Result<CommandExecution, E> {
        let http = std::cell::RefCell::new(CommandHttp::default());
        let secret = auth.bearer();
        let session = QueueSession {
            api: GitHubApi::new(
                ObservedTransport {
                    inner: self.api.transport(),
                    http: &http,
                    command,
                    seq,
                    secret,
                },
                ForwardSigner(self.api.signer()),
            ),
            repo: self.repo.clone(),
            app_id: self.app_id,
            config: self.config.clone(),
            config_source: self.config_source,
            bot_identity_cache: self.bot_identity_cache.clone(),
        };
        let result = run(&session).await;
        emit_command_result(command, &result, secret, seq, http.into_inner());
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_dispatch(
        &self,
        auth: &Auth,
        command: &Command,
        seq: Seq,
        context: &mut SessionContext,
        recovery: bool,
        checkpoint: impl AsyncFnMut(SquashCheckpoint, &SessionContext) -> bool,
        claim_status_create: impl AsyncFnOnce(&StatusCommentIntent) -> bool,
    ) -> Result<CommandExecution, QueueError> {
        match &command.action {
            Action::CreateCandidate {
                branch,
                base_ref,
                base_sha,
                head_sha,
            } => {
                self.create_candidate(auth, command, branch, base_ref, base_sha, head_sha, context)
                    .await
            }
            Action::VerifyPullRequestHeadReuse {
                branch,
                base_ref,
                base_sha,
                head_sha,
            } => {
                self.verify_pull_request_head_reuse(
                    auth, command, branch, base_ref, base_sha, head_sha,
                )
                .await
            }
            Action::VerifyCandidateChecks { candidate_sha } => {
                self.observe_checks(auth, command, candidate_sha, seq, context)
                    .await
            }
            Action::VerifyMergeReadiness {
                branch,
                base_ref,
                head_sha,
                base_sha,
                candidate_sha,
                reuse_pr_head: _,
            } => {
                self.observe_readiness(
                    auth,
                    command,
                    branch,
                    base_ref,
                    head_sha,
                    base_sha,
                    candidate_sha,
                    seq,
                    context,
                )
                .await
            }
            Action::MergePullRequest {
                branch,
                head_sha,
                base_sha,
                candidate_sha,
                candidate_tree_sha,
                validation_deadline_at_ms,
                reuse_pr_head,
            } => {
                self.merge_pull_request(
                    auth,
                    command,
                    branch,
                    head_sha,
                    base_sha,
                    candidate_sha,
                    candidate_tree_sha,
                    *validation_deadline_at_ms,
                    *reuse_pr_head,
                    context,
                    recovery,
                    checkpoint,
                )
                .await
            }
            Action::CleanupCandidate {
                branch,
                candidate_sha,
                reuse_pr_head,
            } => {
                self.cleanup_candidate(
                    auth,
                    command,
                    branch,
                    candidate_sha.as_deref(),
                    context,
                    *reuse_pr_head,
                )
                .await
            }
            Action::RemoveLabel { label } => self.remove_label(auth, command.pr, label).await,
            Action::AddLabel { label } => self.add_labels(auth, command.pr, &[label], false).await,
            Action::AddLabels { labels, panel_add } => {
                let labels: Vec<_> = labels.iter().map(String::as_str).collect();
                self.add_labels(auth, command.pr, &labels, *panel_add).await
            }
            Action::PublishCheckRun {
                name,
                head_sha,
                state,
                summary,
                title,
                details_url,
            } => {
                self.publish_check(
                    auth,
                    command,
                    name,
                    head_sha,
                    state,
                    summary,
                    title.as_deref(),
                    details_url.as_deref(),
                    context,
                )
                .await
            }
            Action::CompleteLegacyCheckRun { head_sha, merged } => {
                self.complete_legacy_check(auth, command.pr, head_sha, *merged, context)
                    .await
            }
            Action::Comment {
                body,
                check_failure: Some(notice),
                ..
            } if !body.contains(STATUS_COMMENT_MARKER_PREFIX) => {
                Ok(CommandExecution::CheckFailureEvidence(
                    self.base_check_failure_evidence(auth, &notice.base_ref, &notice.name)
                        .await,
                ))
            }
            Action::Comment { body, reply_to, .. } => {
                self.comment(
                    auth,
                    command,
                    body,
                    *reply_to,
                    context,
                    recovery,
                    claim_status_create,
                )
                .await
            }
            Action::React {
                comment_id,
                content,
            } => self.react(auth, *comment_id, content, recovery).await,
        }
    }

    async fn react(
        &self,
        auth: &Auth,
        comment_id: u64,
        content: &str,
        recovery: bool,
    ) -> Result<CommandExecution, QueueError> {
        if comment_id == 0 {
            return Err(QueueError::Invalid("comment id is zero".into()));
        }
        if !matches!(content, "+1" | "confused") {
            return Err(QueueError::Invalid(
                "refusing unexpected reaction content".into(),
            ));
        }
        // `+1` acknowledges scheduling only. The outbox marks `Sending`
        // before the POST, and recovery cannot prove whether that POST landed,
        // so preserve at-most-once instead of blindly posting it again.
        //
        // A `confused` rejection is different: GitHub documents the
        // issue-comment reaction POST as idempotent for the same author and
        // content, answering 200 when the reaction already exists. Re-issuing
        // it safely recovers a reaction that was persisted as `Sending` but
        // never actually posted.
        if recovery && content == "+1" {
            return Ok(CommandExecution::Settle(CommandOutcome::Completed));
        }
        let body = serde_json::json!({ "content": content });
        let request = ApiRequest::post_json(
            format!(
                "/repos/{}/{}/issues/comments/{}/reactions",
                self.repo.owner(),
                self.repo.name(),
                comment_id
            ),
            &body,
        )?;
        match self.api.send_discard(request, auth).await {
            Ok(_) => Ok(CommandExecution::Settle(CommandOutcome::Completed)),
            Err(error) if is_transient(&error) => Ok(CommandExecution::Retry(error.to_string())),
            Err(error) => Ok(settle_failed(FailureKind::Other, error.to_string())),
        }
    }

    /// Read-only proof that the exact pull request head B can be verified
    /// directly, without creating a candidate ref.
    ///
    /// Reuse requires the current base A to be an ancestor of B and every
    /// effective required check other than MergeSpan's own gate to have a
    /// completed success run on exactly B. Missing, unreadable, ambiguous,
    /// ineligible or any other failure returns a non-proof settlement so the
    /// core selects the ordinary candidate path in the same generation.
    #[allow(clippy::too_many_arguments)]
    async fn verify_pull_request_head_reuse(
        &self,
        auth: &Auth,
        command: &Command,
        branch: &str,
        base_ref: &str,
        base_sha: &str,
        head_sha: &str,
    ) -> Result<CommandExecution, QueueError> {
        ensure_candidate_branch(command.pr, branch)?;
        if base_ref != self.config.base {
            return Ok(CommandExecution::Blocked(format!(
                "reuse base `{base_ref}` is not the configured base `{}`",
                self.config.base
            )));
        }
        ensure_commit_sha(base_sha, "reuse base sha")?;
        ensure_commit_sha(head_sha, "reuse head sha")?;
        let unavailable = CommandExecution::Settle(CommandOutcome::PullRequestHeadReuseUnavailable);
        if self.config.ci_mode != CiMode::PrAndQueue {
            // queue_only must behave exactly as before: no proof reads at all.
            return Ok(unavailable);
        }

        let pull = match fetch_pull_request(&self.api, &self.repo, command.pr, auth).await {
            Ok(pull) => pull,
            Err(_) => return Ok(unavailable),
        };
        if pull.number != command.pr {
            return Ok(unavailable);
        }
        if self
            .validate_create_pull(&pull, base_ref, head_sha)
            .is_err()
        {
            return Ok(unavailable);
        }
        let current_base = match fetch_branch_head(&self.api, &self.repo, base_ref, auth).await {
            Ok(Some(sha)) => sha,
            Ok(None) | Err(_) => return Ok(unavailable),
        };
        if current_base != base_sha || base_sha == head_sha {
            return Ok(unavailable);
        }

        let comparison = match self
            .api
            .compare_commits(&self.repo, base_sha, head_sha, auth)
            .await
        {
            Ok(comparison) => comparison,
            Err(_) => return Ok(unavailable),
        };
        let merge_base = comparison.merge_base_commit.sha.as_str();
        if comparison.status != "ahead"
            || comparison.ahead_by == 0
            || comparison.ahead_by != comparison.total_commits
            || comparison.behind_by != 0
            || merge_base != base_sha
            || comparison.base_commit.sha != base_sha
        {
            return Ok(unavailable);
        }

        let commit = match fetch_commit(&self.api, &self.repo, head_sha, auth).await {
            Ok(commit) => commit,
            Err(_) => return Ok(unavailable),
        };
        if !is_commit_sha(&commit.tree.sha) {
            return Ok(unavailable);
        }

        // Keep at least one effective check other than the gate. The final
        // merge preflight re-derives the configuration at A before green.
        let required_reuse_checks: Vec<String> = self
            .config
            .required_checks
            .iter()
            .filter(|name| name.as_str() != CHECK_NAME)
            .cloned()
            .collect();
        if required_reuse_checks.is_empty() {
            return Ok(unavailable);
        }
        match self
            .reuse_head_check_report(auth, &pull, &required_reuse_checks)
            .await
        {
            Ok(true) => {}
            Ok(false) | Err(_) => return Ok(unavailable),
        }

        Ok(CommandExecution::Settle(
            CommandOutcome::PullRequestHeadReusable {
                base_sha: base_sha.to_owned(),
                head_sha: head_sha.to_owned(),
                head_tree_sha: commit.tree.sha,
            },
        ))
    }

    /// True only when every reuse-required check has a completed success result
    /// on exactly the pull request head, selected from workflow attempts that
    /// belong to this pull request.
    ///
    /// The rules mirror candidate observation: every workflow run and job must
    /// have an exact head/attempt identity, one suite/workflow per run, and one
    /// job/check-run producer per required name. Any run, job, check run or
    /// required-name producer that cannot be tied to this exact PR head fails
    /// closed instead of letting a newer unrelated check hide an older failure.
    async fn reuse_head_check_report(
        &self,
        auth: &Auth,
        pull: &PullRequest,
        required: &[String],
    ) -> Result<bool, QueueError> {
        let head_sha = pull.head.sha.as_str();
        let head_branch = pull.head.ref_name.as_str();
        if head_sha.is_empty() || head_branch.is_empty() || required.is_empty() {
            return Ok(false);
        }
        let mut runs = match self
            .api
            .list_commit_workflow_runs(&self.repo, head_sha, auth)
            .await
        {
            Ok(runs) => runs,
            Err(_) => return Ok(false),
        };
        if runs.len() > MAX_PUSH_RUN_DETAILS {
            return Ok(false);
        }
        runs.sort_by_key(|run| run.id);
        let check_runs_url = format!(
            "https://api.github.com/repos/{}/check-runs",
            self.repo.full_name()
        );
        let attempt_job_check_id = |job: &WorkflowJob, run_id, attempt| {
            if job.run_id != run_id
                || job.head_sha != head_sha
                || job.run_attempt.is_some_and(|number| number != attempt)
            {
                return None;
            }
            let (path, id) = job.check_run_url.rsplit_once('/')?;
            if !path.eq_ignore_ascii_case(&check_runs_url) {
                return None;
            }
            id.parse::<u64>().ok().filter(|id| *id != 0)
        };
        let mut suites = BTreeMap::new();
        let mut workflows = BTreeSet::new();
        let mut jobs = BTreeMap::new();
        for run in &runs {
            if run.head_sha != head_sha {
                return Ok(false);
            }
            // Accept a push to this pull request's head branch in the same
            // repository, or an explicitly associated pull_request run. Any
            // other event on the same commit is not proof for this PR.
            let associated_push = run.is_exact_push_run(head_sha, head_branch);
            let associated_pull = run.is_pull_request_run(pull.number, head_sha);
            if !associated_push && !associated_pull {
                return Ok(false);
            }
            let (Some(suite), Some(attempt)) = (run.check_suite_id, run.run_attempt) else {
                return Ok(false);
            };
            if suite == 0
                || attempt == 0
                || run.id == 0
                || run.workflow_id == 0
                || suites.insert(suite, (run.id, attempt)).is_some()
                || !workflows.insert(run.workflow_id)
            {
                return Ok(false);
            }
            let completed = run.status == Some(GitHubCheckStatus::Completed);
            let attempt_jobs = match self
                .api
                .list_workflow_attempt_jobs(&self.repo, run.id, attempt, auth)
                .await
            {
                Ok(jobs) => jobs,
                Err(_) => return Ok(false),
            };
            for job in attempt_jobs {
                let Some(id) = attempt_job_check_id(&job, run.id, attempt) else {
                    return Ok(false);
                };
                if jobs
                    .insert(id, (suite, job.name, completed, run.workflow_id))
                    .is_some()
                {
                    return Ok(false);
                }
            }
        }

        let all = match self
            .api
            .list_actions_check_runs(&self.repo, head_sha, auth)
            .await
        {
            Ok(all) => all,
            Err(_) => return Ok(false),
        };
        // Suite IDs survive reruns. Checks can see a newer attempt before Actions
        // does, so an unmatched required check needs independent older-job proof.
        let mut unmatched = BTreeMap::<_, BTreeMap<_, _>>::new();
        let mut unmatched_ids = BTreeSet::new();
        for check in &all.runs {
            if check.head_sha != head_sha {
                return Ok(false);
            }
            if check.app.as_ref().map(|app| app.id) != Some(GITHUB_ACTIONS_APP_ID)
                || !required.contains(&check.name)
                || jobs.contains_key(&check.id)
            {
                continue;
            }
            let Some(&(run_id, attempt)) = check
                .check_suite
                .as_ref()
                .and_then(|suite| suites.get(&suite.id))
            else {
                return Ok(false);
            };
            if attempt == 1 || check.id == 0 || !unmatched_ids.insert(check.id) {
                return Ok(false);
            }
            unmatched
                .entry((run_id, attempt))
                .or_default()
                .insert(check.id, check.name.as_str());
        }

        // Keep historical reads within the same total attempt-job budget.
        let mut remaining_attempt_reads = MAX_PUSH_RUN_DETAILS - runs.len();
        for ((run_id, latest_attempt), mut checks) in unmatched {
            for attempt in (1..latest_attempt).rev() {
                if remaining_attempt_reads == 0 {
                    return Ok(false);
                }
                remaining_attempt_reads -= 1;
                let Ok(older_jobs) = self
                    .api
                    .list_workflow_attempt_jobs(&self.repo, run_id, attempt, auth)
                    .await
                else {
                    return Ok(false);
                };
                let mut seen = BTreeSet::new();
                for job in older_jobs {
                    let Some(id) = attempt_job_check_id(&job, run_id, attempt) else {
                        return Ok(false);
                    };
                    if !seen.insert(id) || checks.remove(&id).is_some_and(|name| name != job.name) {
                        return Ok(false);
                    }
                }
                if checks.is_empty() {
                    break;
                }
            }
            if !checks.is_empty() {
                return Ok(false);
            }
        }

        let mut filtered = Vec::new();
        for mut run in all.runs {
            let Some((suite, name, completed, _)) = jobs.get(&run.id) else {
                continue;
            };
            if run.head_sha != head_sha
                || run.name != *name
                || run.app.as_ref().map(|app| app.id) != Some(GITHUB_ACTIONS_APP_ID)
                || run.check_suite.as_ref().map(|suite| suite.id) != Some(*suite)
            {
                return Ok(false);
            }
            if !completed {
                run.status = GitHubCheckStatus::InProgress;
            }
            filtered.push(run);
        }

        // Exactly one verified producer and one check run per required name.
        for name in required {
            let producers = jobs.values().filter(|(_, job, _, _)| job == name).count();
            if producers != 1 || filtered.iter().filter(|run| run.name == *name).count() != 1 {
                return Ok(false);
            }
        }

        // A suite can stay unchanged while a rerun starts during the reads.
        let mut latest = match self
            .api
            .list_commit_workflow_runs(&self.repo, head_sha, auth)
            .await
        {
            Ok(runs) => runs,
            Err(_) => return Ok(false),
        };
        latest.sort_by_key(|run| run.id);
        if latest != runs {
            return Ok(false);
        }

        let report = match evaluate_required_checks(required, &filtered, head_sha, true) {
            Ok(report) => report,
            Err(_) => return Ok(false),
        };
        Ok(report.complete
            && report.checks.len() == required.len()
            && report.checks.iter().all(|check| {
                check.state == RequiredCheckState::Success && check.check_run_id.is_some()
            }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_candidate(
        &self,
        auth: &Auth,
        command: &Command,
        branch: &str,
        base_ref: &str,
        base_sha: &str,
        head_sha: &str,
        context: &mut SessionContext,
    ) -> Result<CommandExecution, QueueError> {
        ensure_candidate_branch(command.pr, branch)?;
        if base_ref != self.config.base {
            return Ok(CommandExecution::Blocked(format!(
                "candidate base `{base_ref}` is not the configured base `{}`",
                self.config.base
            )));
        }
        let intent = context.branches.get(branch).cloned().ok_or_else(|| {
            QueueError::Invalid("CreateCandidate requires a persisted branch intent".into())
        })?;
        if !intent.matches_create(command.pr, command.generation, base_sha, head_sha) {
            return Ok(CommandExecution::Blocked(
                "CreateCandidate does not match the persisted branch intent".into(),
            ));
        }

        // Same-repository enforcement is repeated immediately before the ref
        // mutation, using the original pull request number.
        let pull = fetch_pull_request(&self.api, &self.repo, command.pr, auth).await?;
        if pull.number != command.pr {
            return Ok(CommandExecution::Blocked(format!(
                "GitHub returned PR #{} for the requested PR #{}, refusing to create a candidate",
                pull.number, command.pr
            )));
        }
        if let Err((kind, message)) = self.validate_create_pull(&pull, base_ref, head_sha) {
            return Ok(settle_failed(kind, message));
        }

        // The effective configuration must be the one at the exact candidate
        // base commit. A file at that commit wins; only its confirmed absence
        // falls through to the branch's live rules. Re-deriving here also
        // detects a rules-only change because that endpoint is not SHA-pinned.
        match self.load_effective_config(auth, base_ref, base_sha).await {
            Ok((config, _)) if config == self.config => {}
            Ok((config, _)) if config.same_repo_only && config.base == base_ref => {
                return Ok(settle_failed(
                    FailureKind::Stale,
                    "Baseline configuration changed".into(),
                ));
            }
            Ok(_) => {
                return Ok(CommandExecution::Blocked(
                    "the effective configuration at the candidate base differs from the loaded \
                     configuration; reload the queue before creating another candidate"
                        .into(),
                ));
            }
            Err(QueueError::ConfigMissing) => {
                return Ok(CommandExecution::Blocked(
                    ".github/mergespan.toml is missing at the candidate base commit".into(),
                ));
            }
            Err(QueueError::ConfigInference(reason)) => {
                return Ok(CommandExecution::Blocked(format!(
                    "the effective configuration could not be inferred at the candidate base: \
                     {reason}"
                )));
            }
            Err(error) if is_transient_queue(&error) => {
                return Ok(CommandExecution::Retry(error.to_string()));
            }
            Err(error) => return Err(error),
        }

        // A fresh runtime may find the deterministic ref already present in a
        // repository whose local state was purged. Only durable evidence may
        // reuse it: a verified create response for this ref at the exact base
        // SHA. A matching base or candidate commit alone is not ownership.
        // Anything else is left untouched and the candidate moves to a fresh
        // `-r<nonce>` sibling.
        let deterministic = branch.to_owned();
        let mut selected = context
            .recovery_branches
            .get(&deterministic)
            .cloned()
            .unwrap_or_else(|| deterministic.clone());
        let mut owns_selected = context
            .recovery_branches
            .get(&deterministic)
            .is_some_and(|chosen| chosen == &selected);
        let mut candidate: Option<(Sha, Sha)> = None;
        let mut nonce = command.id.max(1);
        let mut selection_attempts = 0u32;

        loop {
            selection_attempts = selection_attempts.saturating_add(1);
            if selection_attempts > 8 {
                return Ok(CommandExecution::Blocked(format!(
                    "could not find a fresh recovery candidate branch for PR #{}",
                    command.pr
                )));
            }
            let current = fetch_branch_head(&self.api, &self.repo, &selected, auth).await?;
            if current.is_none()
                && revoke_missing_candidate(context, command, &deterministic, &selected)
            {
                // Persist the revocation through the ordinary retry checkpoint
                // before sending another create that might be ambiguous.
                return Ok(retry_missing_candidate(&selected));
            }
            let mut replace = false;
            match current {
                None => match self
                    .api
                    .send::<GitRef>(
                        endpoints::create_branch_ref(&self.repo, &selected, base_sha)?,
                        auth,
                    )
                    .await
                {
                    Ok(response) => {
                        if response.status != 201
                            || response.body.ref_name != format!("refs/heads/{selected}")
                        {
                            return Ok(CommandExecution::Blocked(format!(
                                "GitHub did not confirm creation of ref `{selected}`"
                            )));
                        }
                        if response.body.object.sha != base_sha {
                            return Ok(CommandExecution::Blocked(format!(
                                "created ref `{selected}` at {}, expected {base_sha}",
                                response.body.object.sha
                            )));
                        }
                        // Persist ownership only after the create response
                        // proves the exact base. A conflict or a lost response
                        // is ambiguous and never establishes ownership.
                        owns_selected = true;
                        context
                            .recovery_branches
                            .insert(deterministic.clone(), selected.clone());
                    }
                    Err(error) if error.is_conflict() || error.status() == Some(422) => {
                        // Never adopt the ref an ambiguous create may have left
                        // behind, even when it points at the expected base.
                        replace = true;
                    }
                    Err(error) if is_transient(&error) => {
                        return Ok(CommandExecution::Retry(error.to_string()));
                    }
                    Err(error) => {
                        retire_candidate_generation(context, command, &selected);
                        return Ok(settle_create_failed(
                            FailureKind::Other,
                            error.to_string(),
                            None,
                        ));
                    }
                },
                Some(sha) if sha == base_sha => {
                    let recorded = context
                        .branches
                        .get(&selected)
                        .and_then(|intent| intent.candidate_sha.as_deref());
                    if recorded.is_some() {
                        return Ok(CommandExecution::Blocked(format!(
                            "candidate branch `{selected}` was reset to base {base_sha} after a \
                             candidate commit had already been recorded"
                        )));
                    }
                    // A pre-existing ref at the exact base is not proof of ownership on a
                    // newly bootstrapped or purged queue. Reuse it only when a
                    // prior verified create response was durably recorded.
                    if !owns_selected {
                        replace = true;
                    }
                }
                Some(sha) => {
                    let commit = fetch_commit(&self.api, &self.repo, &sha, auth).await?;
                    let verified = verified_candidate(&commit, base_sha, head_sha);
                    let recorded = context.branches.get(&selected).unwrap_or(&intent);
                    // Matching parents or an exact tree is not ownership.
                    // Reuse an existing ref only when this runtime durably
                    // recorded a verified create for it.
                    match verified {
                        Some(_) if !owns_selected => {
                            replace = true;
                        }
                        Some(tree) => {
                            if let Some(recorded) = &recorded.candidate_sha {
                                if recorded != &sha {
                                    return Ok(CommandExecution::Blocked(format!(
                                        "branch `{selected}` points at {sha}, persisted candidate is {recorded}"
                                    )));
                                }
                            }
                            if let Some(recorded) = &recorded.candidate_tree_sha {
                                if recorded != &tree {
                                    return Ok(CommandExecution::Blocked(format!(
                                        "branch `{selected}` has tree {tree}, persisted tree is {recorded}"
                                    )));
                                }
                            }
                            candidate = Some((sha, tree));
                        }
                        None => {
                            // Unknown, stale or tampered ref. Never update,
                            // claim or delete it; use a fresh sibling.
                            replace = true;
                        }
                    }
                }
            }
            if !replace {
                break;
            }
            let Some(next) = self
                .next_recovery_branch(
                    auth,
                    command.pr,
                    &mut nonce,
                    context
                        .recovery_branches
                        .get(&deterministic)
                        .map(String::as_str),
                )
                .await?
            else {
                return Ok(CommandExecution::Blocked(format!(
                    "no unused recovery candidate ref is available for PR #{}",
                    command.pr
                )));
            };
            selected = next;
            owns_selected = false;
            context
                .branches
                .entry(selected.clone())
                .or_insert_with(|| BranchIntent {
                    pr: command.pr,
                    generation: command.generation,
                    base_sha: base_sha.to_owned(),
                    head_sha: head_sha.to_owned(),
                    candidate_sha: None,
                    candidate_tree_sha: None,
                });
        }

        if candidate.is_none() {
            match self
                .api
                .merge_head_into_candidate(&self.repo, &selected, head_sha, None, auth)
                .await
            {
                Ok(MergeOutcome::Merged(merged)) => {
                    let candidate_sha = merged.sha;
                    if candidate_sha == base_sha || candidate_sha == head_sha {
                        return Ok(CommandExecution::Blocked(format!(
                            "merge API returned {candidate_sha} instead of a new merge commit"
                        )));
                    }
                    let commit = fetch_commit(&self.api, &self.repo, &candidate_sha, auth).await?;
                    let Some(tree) = verified_candidate(&commit, base_sha, head_sha) else {
                        return Ok(CommandExecution::Blocked(format!(
                            "merge commit {candidate_sha} does not have exactly the parents \
                             {base_sha} and {head_sha}"
                        )));
                    };
                    let ref_now = fetch_branch_head(&self.api, &self.repo, &selected, auth).await?;
                    if ref_now.is_none() {
                        revoke_missing_candidate(context, command, &deterministic, &selected);
                        return Ok(retry_missing_candidate(&selected));
                    }
                    // GitHub's ref read can briefly trail the merge write and
                    // return the exact pre-write base. That is not proof the
                    // merge was lost or the ref was tampered with: replaying
                    // this command re-reads the ref from scratch, and the
                    // outbox attempt cap still fails closed if it never
                    // converges. Any other SHA remains unexpected.
                    if ref_now.as_deref() == Some(base_sha) {
                        return Ok(CommandExecution::Retry(format!(
                            "merge created {candidate_sha} but ref `{selected}` still reads the \
                             pre-merge base {base_sha}; re-reading"
                        )));
                    }
                    if ref_now.as_deref() != Some(candidate_sha.as_str()) {
                        return Ok(CommandExecution::Blocked(format!(
                            "ref `{selected}` is {}, expected merge commit {candidate_sha}",
                            ref_now.unwrap_or_else(|| "<missing>".into())
                        )));
                    }
                    candidate = Some((candidate_sha, tree));
                }
                Ok(MergeOutcome::AlreadyUpToDate) => {
                    let ref_now = fetch_branch_head(&self.api, &self.repo, &selected, auth).await?;
                    match ref_now {
                        None => {
                            revoke_missing_candidate(context, command, &deterministic, &selected);
                            return Ok(retry_missing_candidate(&selected));
                        }
                        Some(sha) if sha != base_sha => {
                            let commit = fetch_commit(&self.api, &self.repo, &sha, auth).await?;
                            match verified_candidate(&commit, base_sha, head_sha) {
                                Some(tree) => candidate = Some((sha, tree)),
                                None => {
                                    return Ok(CommandExecution::Blocked(format!(
                                        "merge was already up to date but ref `{selected}` points \
                                         at unverified commit {sha}"
                                    )));
                                }
                            }
                        }
                        // A replay can observe HTTP 204 while the ref read is
                        // still serving the pre-write base. Re-read instead of
                        // adopting A as the candidate or pausing the queue.
                        Some(_) => {
                            return Ok(CommandExecution::Retry(format!(
                                "merge API reported already up to date while `{selected}` still \
                                 reads the pre-merge base {base_sha}; re-reading"
                            )));
                        }
                    }
                }
                Err(error) if error.is_conflict() => {
                    if let Some(refused_path) = workflow_permission_refusal(&error) {
                        let evidence = workflow_permission_evidence(
                            &self.api,
                            &self.repo,
                            base_sha,
                            head_sha,
                            &refused_path,
                            auth,
                        )
                        .await;
                        let branch =
                            (selected == deterministic || owns_selected).then(|| selected.clone());
                        return Ok(CommandExecution::Settle(
                            CommandOutcome::WorkflowPermissionRefused { branch, evidence },
                        ));
                    }
                    let message = format!(
                        "candidate merge conflicted (HTTP {}): {}",
                        error.status().unwrap_or(0),
                        github_detail(&error, auth.bearer())
                    );
                    return Ok(if selected == deterministic {
                        settle_failed(FailureKind::MergeConflict, message)
                    } else {
                        settle_create_failed(
                            FailureKind::MergeConflict,
                            message,
                            owns_selected.then(|| selected.clone()),
                        )
                    });
                }
                Err(error) if is_transient(&error) => {
                    return Ok(CommandExecution::Retry(error.to_string()));
                }
                Err(error) => {
                    // Right after a confirmed ref create, the merge endpoint
                    // can briefly answer `Base does not exist` for that ref.
                    // Re-read it: still at the exact base means the endpoint
                    // is trailing the create, so replay instead of removing
                    // the pull request. The outbox attempt cap still fails
                    // closed if it never converges.
                    if error.status() == Some(404) {
                        match fetch_branch_head(&self.api, &self.repo, &selected, auth).await? {
                            None => {
                                revoke_missing_candidate(
                                    context,
                                    command,
                                    &deterministic,
                                    &selected,
                                );
                                return Ok(retry_missing_candidate(&selected));
                            }
                            Some(sha) if sha == base_sha => {
                                return Ok(CommandExecution::Retry(format!(
                                    "candidate merge into `{selected}` returned HTTP 404 while \
                                     the ref reads the exact base {base_sha}; retrying"
                                )));
                            }
                            Some(_) => {}
                        }
                    }
                    let message = format!(
                        "candidate merge failed (HTTP {}): {}",
                        error.status().unwrap_or(0),
                        github_detail(&error, auth.bearer())
                    );
                    return Ok(if selected == deterministic {
                        settle_failed(FailureKind::Other, message)
                    } else {
                        settle_create_failed(FailureKind::Other, message, Some(selected.clone()))
                    });
                }
            }
        }

        let (candidate_sha, candidate_tree_sha) = candidate.expect("candidate set above");
        context
            .branches
            .entry(selected.clone())
            .or_insert_with(|| BranchIntent {
                pr: command.pr,
                generation: command.generation,
                base_sha: base_sha.to_owned(),
                head_sha: head_sha.to_owned(),
                candidate_sha: None,
                candidate_tree_sha: None,
            })
            .candidate_sha = Some(candidate_sha.clone());
        if let Some(recorded) = context.branches.get_mut(&selected) {
            recorded.candidate_tree_sha = Some(candidate_tree_sha.clone());
        }
        let outcome = if selected == deterministic {
            CommandOutcome::CandidateCreated {
                base_sha: base_sha.to_owned(),
                candidate_sha,
                candidate_tree_sha,
            }
        } else {
            CommandOutcome::CandidateCreatedOnBranch {
                base_sha: base_sha.to_owned(),
                candidate_sha,
                candidate_tree_sha,
                branch: selected,
            }
        };
        Ok(CommandExecution::Settle(outcome))
    }

    /// Next unused `-r<nonce>` sibling, excluding the owned ref already checked.
    async fn next_recovery_branch(
        &self,
        auth: &Auth,
        pr: PrNumber,
        nonce: &mut u64,
        owned: Option<&str>,
    ) -> Result<Option<String>, QueueError> {
        for _ in 0..8 {
            let branch = candidate_sibling_branch(pr, *nonce);
            *nonce = nonce.saturating_add(1);
            if owned != Some(branch.as_str())
                && fetch_branch_head(&self.api, &self.repo, &branch, auth)
                    .await?
                    .is_none()
            {
                return Ok(Some(branch));
            }
        }
        Ok(None)
    }

    async fn observe_checks(
        &self,
        auth: &Auth,
        command: &Command,
        candidate_sha: &str,
        seq: Seq,
        context: &mut SessionContext,
    ) -> Result<CommandExecution, QueueError> {
        ensure_commit_sha(candidate_sha, "candidate sha")?;
        // A recovered candidate records its actual sibling ref. Prefer the
        // intent whose exact candidate SHA matches, falling back to the
        // deterministic branch for ordinary candidates and old checkpoints.
        let branch = context
            .branches
            .iter()
            .find(|(_, intent)| {
                intent.pr == command.pr
                    && intent.generation == command.generation
                    && intent.candidate_sha.as_deref() == Some(candidate_sha)
            })
            .map(|(branch, _)| branch.clone())
            .unwrap_or_else(|| candidate_branch(command.pr));
        let intent = context.branches.get(&branch).cloned().ok_or_else(|| {
            QueueError::Invalid("VerifyCandidateChecks requires a persisted branch intent".into())
        })?;
        if intent.pr != command.pr
            || intent.generation != command.generation
            || intent.candidate_sha.as_deref() != Some(candidate_sha)
        {
            return Ok(CommandExecution::Blocked(
                "checks command does not match the persisted candidate branch intent".into(),
            ));
        }
        let ref_now = fetch_branch_head(&self.api, &self.repo, &branch, auth).await?;
        if ref_now.as_deref() != Some(candidate_sha) {
            return Ok(CommandExecution::Blocked(format!(
                "candidate ref `{branch}` is {}, expected {candidate_sha}",
                ref_now.unwrap_or_else(|| "<missing>".into())
            )));
        }

        let mut runs = self
            .api
            .list_push_workflow_runs(&self.repo, candidate_sha, &branch, auth)
            .await?;
        if runs.len() > MAX_PUSH_RUN_DETAILS {
            return Ok(CommandExecution::Blocked(format!(
                "{} push workflow runs on {candidate_sha} exceed the {MAX_PUSH_RUN_DETAILS}-run \
                 suite budget",
                runs.len()
            )));
        }
        runs.sort_by_key(|run| run.id);
        let mut suites = BTreeSet::new();
        let mut workflows = BTreeSet::new();
        let mut jobs = BTreeMap::new();
        for run in &runs {
            let (Some(suite), Some(attempt)) = (run.check_suite_id, run.run_attempt) else {
                return Ok(CommandExecution::Retry(
                    "Missing workflow attempt identity".into(),
                ));
            };
            if suite == 0
                || attempt == 0
                || run.id == 0
                || run.workflow_id == 0
                || !suites.insert(suite)
                || !workflows.insert(run.workflow_id)
            {
                return Ok(CommandExecution::Retry(
                    "Ambiguous push workflow attempt".into(),
                ));
            }
            let completed = run.status == Some(GitHubCheckStatus::Completed);
            for job in self
                .api
                .list_workflow_attempt_jobs(&self.repo, run.id, attempt, auth)
                .await?
            {
                let prefix = format!(
                    "https://api.github.com/repos/{}/check-runs",
                    self.repo.full_name()
                );
                let id = job.check_run_url.rsplit_once('/').and_then(|(path, id)| {
                    path.eq_ignore_ascii_case(&prefix)
                        .then(|| id.parse::<u64>().ok())
                        .flatten()
                });
                let Some(id) = id.filter(|id| *id != 0) else {
                    return Ok(CommandExecution::Retry("Unverified check run URL".into()));
                };
                if job.run_id != run.id
                    || job.head_sha != candidate_sha
                    || job.run_attempt.is_some_and(|number| number != attempt)
                {
                    return Ok(CommandExecution::Retry(
                        "Unverified workflow job identity".into(),
                    ));
                }
                if jobs.insert(id, (suite, job.name, completed)).is_some() {
                    return Ok(CommandExecution::Retry(
                        "Ambiguous check run ownership".into(),
                    ));
                }
            }
        }

        let all = self
            .api
            .list_actions_check_runs(&self.repo, candidate_sha, auth)
            .await?;
        let filtered: Vec<CheckRun> = all
            .runs
            .into_iter()
            .filter_map(|mut run| {
                let (suite, name, completed) = jobs.get(&run.id)?;
                if run.head_sha != candidate_sha
                    || run.name != *name
                    || run.app.as_ref().map(|app| app.id) != Some(GITHUB_ACTIONS_APP_ID)
                    || run.check_suite.as_ref().map(|suite| suite.id) != Some(*suite)
                {
                    return None;
                }
                if !completed {
                    run.status = GitHubCheckStatus::InProgress;
                }
                Some(run)
            })
            .collect();

        // The suite can stay unchanged while a rerun starts during the job reads.
        let mut latest = self
            .api
            .list_push_workflow_runs(&self.repo, candidate_sha, &branch, auth)
            .await?;
        latest.sort_by_key(|run| run.id);
        if latest != runs {
            return Ok(CommandExecution::Retry(
                "Workflow attempts changed during observation".into(),
            ));
        }

        let report =
            evaluate_required_checks(&self.config.required_checks, &filtered, candidate_sha, true)?;
        if !report.complete || report.checks.is_empty() {
            return Ok(CommandExecution::Blocked(
                "required-check evaluation is incomplete".into(),
            ));
        }

        let mut checks = Vec::with_capacity(report.checks.len());
        for outcome in report.checks {
            if jobs
                .values()
                .filter(|(_, name, _)| *name == outcome.name)
                .count()
                != 1
                || filtered
                    .iter()
                    .filter(|run| run.name == outcome.name)
                    .count()
                    != 1
            {
                continue;
            }
            let status = match outcome.state {
                RequiredCheckState::Success => CoreCheckStatus::Completed {
                    conclusion: CoreConclusion::Success,
                },
                RequiredCheckState::Pending => CoreCheckStatus::InProgress,
                RequiredCheckState::Failed => CoreCheckStatus::Completed {
                    conclusion: map_failed_conclusion(outcome.conclusion),
                },
                RequiredCheckState::Missing => continue,
                RequiredCheckState::Ambiguous => {
                    return Ok(CommandExecution::Blocked(format!(
                        "required check `{}` has ambiguous latest runs on {candidate_sha}",
                        outcome.name
                    )));
                }
            };
            checks.push(CheckObservation {
                name: outcome.name,
                head_sha: candidate_sha.to_owned(),
                source: CheckSource::GitHubActions,
                started_at_ms: 0,
                status,
                details_url: outcome.details_url,
            });
        }

        Ok(CommandExecution::Event(Event::ChecksObserved(
            ChecksObservation {
                pr: command.pr,
                generation: command.generation,
                candidate_sha: candidate_sha.to_owned(),
                checks,
                seq,
            },
        )))
    }

    /// Best-effort evidence that a required check failed on the current base
    /// head. Any error, missing branch, incomplete run list, or non-failure
    /// completed run returns `None`; callers must keep the legacy comment and
    /// must not turn this into a retry or a blocked dequeue.
    async fn base_check_failure_evidence(
        &self,
        auth: &Auth,
        base_ref: &str,
        check_name: &str,
    ) -> Option<BaseCheckFailure> {
        let request = endpoints::get_branch(&self.repo, base_ref)
            .ok()?
            .observe_only();
        let base_sha = self
            .api
            .send::<Branch>(request, auth)
            .await
            .ok()?
            .body
            .commit
            .sha;
        let all = self
            .api
            .list_named_actions_check_runs(&self.repo, &base_sha, check_name, auth)
            .await
            .ok()?;
        let mut evidence = latest_completed_failure(&all.runs, check_name, &base_sha)?;
        if !evidence.details_url.as_deref().is_some_and(|url| {
            url.starts_with("https://")
                && !url
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '\\'))
        }) {
            evidence.details_url = Some(format!(
                "https://github.com/{}/commit/{base_sha}",
                self.repo.full_name()
            ));
        }
        Some(evidence)
    }

    #[allow(clippy::too_many_arguments)]
    async fn observe_readiness(
        &self,
        auth: &Auth,
        command: &Command,
        branch: &str,
        base_ref: &str,
        head_sha: &str,
        base_sha: &str,
        candidate_sha: &str,
        seq: Seq,
        context: &mut SessionContext,
    ) -> Result<CommandExecution, QueueError> {
        ensure_candidate_branch(command.pr, branch)?;
        ensure_commit_sha(head_sha, "readiness head sha")?;
        ensure_commit_sha(base_sha, "readiness base sha")?;
        ensure_commit_sha(candidate_sha, "readiness candidate sha")?;
        if base_ref != self.config.base {
            return Ok(CommandExecution::Blocked(format!(
                "readiness base `{base_ref}` is not the configured base `{}`",
                self.config.base
            )));
        }
        let intent = context.branches.get(branch).cloned().ok_or_else(|| {
            QueueError::Invalid("VerifyMergeReadiness requires a persisted branch intent".into())
        })?;
        if intent.pr != command.pr
            || intent.generation != command.generation
            || intent.base_sha != base_sha
            || intent.head_sha != head_sha
            || intent.candidate_sha.as_deref() != Some(candidate_sha)
        {
            return Ok(CommandExecution::Blocked(
                "readiness command does not match the persisted candidate branch intent".into(),
            ));
        }

        let pull = fetch_pull_request(&self.api, &self.repo, command.pr, auth).await?;
        if pull.number != command.pr {
            return Ok(CommandExecution::Blocked(format!(
                "GitHub returned PR #{} for the requested PR #{} during readiness",
                pull.number, command.pr
            )));
        }
        let fresh_base = fetch_branch_head(&self.api, &self.repo, base_ref, auth)
            .await?
            .unwrap_or_default();
        let pull_request = map_pull_request(pull, fresh_base.clone(), seq, HeadActor::Unknown)?;

        let candidate_ref = fetch_branch_head(&self.api, &self.repo, branch, auth).await?;
        let (candidate_ref_sha, candidate_tree_sha) = match candidate_ref {
            Some(sha) => {
                let commit = fetch_commit(&self.api, &self.repo, &sha, auth).await?;
                (sha, commit.tree.sha)
            }
            None => (String::new(), String::new()),
        };

        Ok(CommandExecution::Event(Event::MergeReadinessObserved(
            MergeReadinessObservation {
                request_id: command.id,
                pr: command.pr,
                generation: command.generation,
                pull_request,
                base_sha: fresh_base,
                candidate_ref_sha,
                candidate_tree_sha,
            },
        )))
    }

    #[allow(clippy::too_many_arguments)]
    async fn merge_pull_request(
        &self,
        auth: &Auth,
        command: &Command,
        branch: &str,
        head_sha: &str,
        base_sha: &str,
        candidate_sha: &str,
        candidate_tree_sha: &str,
        validation_deadline_at_ms: Option<u64>,
        reuse_pr_head: bool,
        context: &mut SessionContext,
        recovery: bool,
        mut checkpoint: impl AsyncFnMut(SquashCheckpoint, &SessionContext) -> bool,
    ) -> Result<CommandExecution, QueueError> {
        ensure_candidate_branch(command.pr, branch)?;
        let intent = context.merges.get(&command.id).cloned().ok_or_else(|| {
            QueueError::Invalid("MergePullRequest requires a persisted merge intent".into())
        })?;
        if !intent.matches_action(
            command.pr,
            command.generation,
            branch,
            head_sha,
            base_sha,
            candidate_sha,
            candidate_tree_sha,
            reuse_pr_head,
        ) {
            return Ok(CommandExecution::Blocked(
                "merge command does not match the persisted merge intent".into(),
            ));
        }
        let key = refusal_key(command.pr, command.generation);
        let expired = || {
            validation_deadline_at_ms
                .is_some_and(|deadline| now_ms().is_none_or(|now| now >= deadline))
        };
        let known_refusal = context
            .squash_refusals
            .get(&key)
            .filter(|refusal| refusal.command_id == Some(command.id))
            .cloned();
        if intent.deadline_skipped_put {
            let outcome = deadline_outcome(context.squash_refusals.get(&key));
            return self
                .finish_skipped_put(auth, command, &intent, context, outcome)
                .await;
        }
        if !recovery && intent.gate_may_be_green && known_refusal.is_none() {
            return self
                .revoke_merge_gate(
                    auth,
                    command,
                    head_sha,
                    context,
                    CommandExecution::SquashPreflightVetoed,
                )
                .await;
        }
        if !reuse_pr_head {
            let branch_intent = context.branches.get(branch).cloned().ok_or_else(|| {
                QueueError::Invalid("MergePullRequest requires the persisted branch intent".into())
            })?;
            if branch_intent.pr != command.pr
                || branch_intent.generation != command.generation
                || branch_intent.head_sha != head_sha
                || branch_intent.base_sha != base_sha
                || branch_intent.candidate_sha.as_deref() != Some(candidate_sha)
                || branch_intent.candidate_tree_sha.as_deref() != Some(candidate_tree_sha)
            {
                return Ok(CommandExecution::Blocked(
                    "merge command does not match the persisted branch intent".into(),
                ));
            }
        }

        if let Some(refusal) = known_refusal {
            // An older refusal is diagnostic only, never proof about this PUT.
            return self
                .classify_squash_refusal(auth, command, &intent, &refusal.message, context, expired)
                .await;
        }

        let pull = fetch_pull_request(&self.api, &self.repo, command.pr, auth).await;
        if recovery {
            match &pull {
                // A merged read must still be verified below.
                Ok(pull) if pull.number == command.pr && pull.merged => {}
                // A successful read proving the PR is still open and unmerged,
                // with no acknowledged merge SHA, is conclusive once the gate
                // revocation is confirmed. Return to validation instead of
                // looping read-backs until the attempt cap pauses the queue:
                // fresh checks and reads must authorize the next safe PUT.
                Ok(pull)
                    if pull.number == command.pr
                        && pull.state == "open"
                        && !pull.merged
                        && intent.accepted_sha.is_none() =>
                {
                    if context.merges[&command.id].gate_may_be_green {
                        if let Err(outcome) = self
                            .revoke_gate_first(auth, command, head_sha, context)
                            .await
                        {
                            return Ok(outcome);
                        }
                    }
                    return Ok(CommandExecution::Settle(CommandOutcome::RevalidateChecks));
                }
                // Failed or inconclusive reads, a different or closed PR, and
                // an acknowledged-but-unmerged merge stay fail-closed.
                _ => {
                    return self
                        .revoke_merge_gate(
                            auth,
                            command,
                            head_sha,
                            context,
                            CommandExecution::Retry(
                                "Squash outcome unknown; only read-back is allowed".into(),
                            ),
                        )
                        .await;
                }
            }
        }
        let pull = pull?;
        if pull.number != command.pr {
            return Ok(CommandExecution::Blocked(format!(
                "GitHub returned PR #{} for the requested PR #{} during merge",
                pull.number, command.pr
            )));
        }
        if pull.merged {
            return self
                .settle_squash(auth, command, &intent, &pull, context)
                .await;
        }
        if intent.accepted_sha.is_some() {
            return Ok(CommandExecution::Retry(
                "GitHub acknowledged the merge but the pull request is not merged yet".into(),
            ));
        }
        if validation_deadline_at_ms.is_none() {
            return Ok(CommandExecution::Blocked(
                "Cannot authorize a squash without a validation deadline".into(),
            ));
        }

        if let Err((kind, message)) = self.validate_merge_pull(&pull, branch, head_sha, base_sha) {
            return Ok(settle_failed(kind, message));
        }
        let current_base = fetch_branch_head(&self.api, &self.repo, &self.config.base, auth)
            .await?
            .unwrap_or_default();
        if current_base != base_sha {
            return Ok(settle_failed(
                FailureKind::Stale,
                format!(
                    "base `{}` moved from {base_sha} to {current_base}",
                    self.config.base
                ),
            ));
        }
        // Best-effort co-author attribution is resolved before the final
        // check and policy revalidation. Those reads must stay the last
        // evidence before the gate PATCH, so no attribution I/O may fall
        // between them and the guarded PUT; a failure here only loses the new
        // trailer, never the merge. Resolve it in each candidate-verification
        // branch, after the tree is proven and before the final check read.
        let attributed_body;
        if reuse_pr_head {
            // The tested commit is B itself. Its tree is what the squash must
            // reproduce; there is no candidate ref to read.
            if candidate_sha != head_sha {
                return Ok(settle_failed(
                    FailureKind::Stale,
                    "reused proof does not name the pull request head".into(),
                ));
            }
            let head_commit = match fetch_commit(&self.api, &self.repo, head_sha, auth).await {
                Ok(commit) => commit,
                // A tree read failure before green is not a merge trigger.
                // Discard the proof and rebuild the ordinary candidate.
                Err(_) => {
                    return Ok(CommandExecution::Settle(
                        CommandOutcome::PullRequestHeadReuseUnavailable,
                    ));
                }
            };
            if !is_commit_sha(&head_commit.tree.sha) || head_commit.tree.sha != candidate_tree_sha {
                return Ok(settle_failed(
                    FailureKind::Stale,
                    format!(
                        "pull request head tree is {}, expected {candidate_tree_sha}",
                        head_commit.tree.sha
                    ),
                ));
            }
            attributed_body = self
                .prepare_squash_body(auth, &pull, head_sha, context)
                .await;
            let required: Vec<String> = self
                .config
                .required_checks
                .iter()
                .filter(|name| name.as_str() != CHECK_NAME)
                .cloned()
                .collect();
            match self.reuse_head_check_report(auth, &pull, &required).await {
                Ok(true) => {}
                // A changed check state is not a merge trigger. Rebuild the
                // ordinary candidate path instead.
                Ok(false) | Err(_) => {
                    return Ok(CommandExecution::Settle(
                        CommandOutcome::PullRequestHeadReuseUnavailable,
                    ));
                }
            }
        } else {
            let ref_now = fetch_branch_head(&self.api, &self.repo, branch, auth).await?;
            if ref_now.as_deref() != Some(candidate_sha) {
                return Ok(settle_failed(
                    FailureKind::Stale,
                    format!(
                        "candidate ref `{branch}` is {}, expected {candidate_sha}",
                        ref_now.unwrap_or_else(|| "<missing>".into())
                    ),
                ));
            }
            let candidate_commit = fetch_commit(&self.api, &self.repo, candidate_sha, auth).await?;
            match verified_candidate(&candidate_commit, base_sha, head_sha) {
                Some(tree) if tree == candidate_tree_sha => {}
                Some(tree) => {
                    return Ok(settle_failed(
                        FailureKind::Stale,
                        format!("candidate tree is {tree}, expected {candidate_tree_sha}"),
                    ));
                }
                None => {
                    return Ok(settle_failed(
                        FailureKind::Stale,
                        format!(
                            "candidate {candidate_sha} does not have exactly the parents {base_sha} \
                             and {head_sha}"
                        ),
                    ));
                }
            }

            attributed_body = self
                .prepare_squash_body(auth, &pull, head_sha, context)
                .await;
            // The candidate can have been rerun between the polling alarm and
            // this preflight. Bind the final gate to the exact current push attempt.
            let checks = self
                .observe_checks(auth, command, candidate_sha, 0, context)
                .await;
            if !matches!(checks, Ok(CommandExecution::Event(Event::ChecksObserved(ref found)))
                if self.config.required_checks.iter().all(|name| found.checks.iter().any(|check|
                    check.name == *name && matches!(check.status, CoreCheckStatus::Completed { conclusion: CoreConclusion::Success }))))
            {
                return Ok(CommandExecution::Settle(CommandOutcome::RevalidateChecks));
            }
        }
        // The persisted source describes the queue, not this candidate's
        // authorization. Resolve the policy at its exact base before green.
        match self
            .load_effective_config(auth, &self.config.base, base_sha)
            .await
        {
            Ok((config, _)) if config == self.config => {}
            Ok(_) => {
                return Ok(settle_failed(
                    FailureKind::Stale,
                    "Baseline configuration changed".into(),
                ));
            }
            Err(error) if is_transient_queue(&error) => {
                return Ok(CommandExecution::Retry(error.to_string()));
            }
            Err(error) => {
                return Ok(CommandExecution::Blocked(format!(
                    "the effective configuration could not be refreshed before the merge gate: {error}"
                )));
            }
        }
        // Baseline order: green the gate, then run the original pull request,
        // candidate and base freshness reads, then the guarded squash PUT. A
        // move or read failure in that window revokes the exact gate instead
        // of merging stale state. Best-effort co-author attribution was
        // resolved before the final check and policy revalidation, so the gate
        // PATCH remains the last GitHub call before the guarded PUT.
        // The base this queue is bound to must still be the repository's
        // actual default. This is a fresh read placed inside the gate flow,
        // after every candidate/base check and before the gate can go green.
        // A read failure only blocks this attempt through the normal retry;
        // it is never proof of drift or permission to guess a base.
        match self.current_default_branch(auth).await {
            Ok(current) if current == self.config.base => {}
            Ok(current) => {
                return Ok(CommandExecution::DefaultBranchDrift {
                    bound: self.config.base.clone(),
                    current,
                });
            }
            Err(error) => {
                return Ok(CommandExecution::Retry(format!(
                    "the repository default branch could not be verified before the merge gate: \
                     {error}"
                )));
            }
        }
        // Green is only ever a PATCH of a known ID, so restart can revoke the
        // exact attempt check even when the PATCH response never arrives.
        // Legacy pending merges bind to their original pre-attempt run.
        let external_id = intent.check_external_id(self.app_id);
        if !context.check_runs.contains_key(&external_id) {
            let gate = self
                .publish_check(
                    auth,
                    command,
                    CHECK_NAME,
                    head_sha,
                    &CheckState::Validating,
                    "Preparing the guarded squash",
                    None,
                    None,
                    context,
                )
                .await?;
            if !matches!(gate, CommandExecution::Settle(CommandOutcome::Completed)) {
                return Ok(gate);
            }
        }
        let check_run_id = context.check_runs[&external_id];
        let gate_summary = if reuse_pr_head {
            "Reused the pull request head checks; authorizing the guarded squash"
        } else {
            "Candidate verified; authorizing the guarded squash"
        };
        let mut desired = desired_check_run(
            CHECK_NAME,
            head_sha,
            &external_id,
            &CheckState::Success,
            gate_summary,
            None,
            Some(&self.pull_request_url(command.pr)),
        )?;
        if let Some(output) = &mut desired.output {
            output.title = "Validation passed; merge pending".to_owned();
        }
        let CheckRunUpsert::Update { update, .. } =
            plan_check_run_upsert(Some(check_run_id), &desired)?
        else {
            unreachable!("the gate check run ID is known");
        };
        let request = endpoints::update_check_run(&self.repo, check_run_id, &update)?;
        // All variable-length evidence reads are done. Protect the fixed tail:
        // green PATCH, four freshness reads, PUT, two read-back GETs and a
        // revoke PATCH (with a fallback POST if the check vanished).
        if !self.api.transport().has_capacity(10) {
            return Ok(CommandExecution::Retry(
                "Insufficient GitHub slice budget to authorize and verify squash".into(),
            ));
        }
        if !checkpoint(SquashCheckpoint::Gate, context).await {
            return Ok(CommandExecution::SquashPreflightVetoed);
        }
        context
            .merges
            .get_mut(&command.id)
            .expect("verified squash intent")
            .gate_may_be_green = true;
        if self.api.send::<CheckRun>(request, auth).await.is_err() {
            return self
                .revoke_merge_gate(
                    auth,
                    command,
                    head_sha,
                    context,
                    CommandExecution::Retry("Could not confirm publication of merge gate".into()),
                )
                .await;
        }
        // The gate is published before the final freshness reads so a base
        // move during the PATCH is caught here rather than merged: that window
        // is the authorization contract, and no other GitHub call is inserted.
        let fresh = async {
            let pull = fetch_pull_request(&self.api, &self.repo, command.pr, auth).await?;
            if pull.number != command.pr
                || self
                    .validate_merge_pull(&pull, branch, head_sha, base_sha)
                    .is_err()
            {
                return Ok::<_, QueueError>(false);
            }
            if !reuse_pr_head
                && fetch_branch_head(&self.api, &self.repo, branch, auth)
                    .await?
                    .as_deref()
                    != Some(candidate_sha)
            {
                return Ok(false);
            }
            Ok(
                fetch_branch_head(&self.api, &self.repo, &self.config.base, auth)
                    .await?
                    .as_deref()
                    == Some(base_sha),
            )
        }
        .await;
        if !matches!(fresh, Ok(true)) {
            return self
                .revoke_merge_gate(
                    auth,
                    command,
                    head_sha,
                    context,
                    if matches!(fresh, Ok(false)) {
                        settle_failed(
                            FailureKind::Stale,
                            "PR, candidate, or base changed before squash".into(),
                        )
                    } else {
                        CommandExecution::Retry("Final freshness read failed".into())
                    },
                )
                .await;
        }
        // Final pre-Handoff boundary: the App check may now be green, so a
        // confirmed default change must revoke it before any squash can be
        // sent. A failed read revokes and retries, never guesses drift. The
        // Handoff checkpoint still fences ingress accepted during these reads.
        match self.current_default_branch(auth).await {
            Ok(current) if current == self.config.base => {}
            Ok(current) => {
                return self
                    .revoke_merge_gate(
                        auth,
                        command,
                        head_sha,
                        context,
                        CommandExecution::DefaultBranchDrift {
                            bound: self.config.base.clone(),
                            current,
                        },
                    )
                    .await;
            }
            Err(error) => {
                return self
                    .revoke_merge_gate(
                        auth,
                        command,
                        head_sha,
                        context,
                        CommandExecution::Retry(format!(
                            "the repository default branch could not be re-verified before \
                             handoff: {error}"
                        )),
                    )
                    .await;
            }
        }
        // The absolute validation window is owned by the core. Never start a
        // squash after it; a definitive earlier refusal keeps its saved
        // sanitized message for the final failure. The body construction and
        // both checkpoints are local work: no GitHub call intervenes before
        // the PUT below.
        let body = match attributed_body {
            Some(body) => body,
            None => MergePullRequest::squash(head_sha)?,
        };
        let expired_before_handoff = expired();
        if !expired_before_handoff {
            if !checkpoint(SquashCheckpoint::Handoff, context).await {
                return self
                    .revoke_merge_gate(
                        auth,
                        command,
                        head_sha,
                        context,
                        CommandExecution::SquashPreflightVetoed,
                    )
                    .await;
            }
            if let Some(refusal) = context.squash_refusals.get_mut(&key) {
                refusal.command_id = None;
            }
        }
        if expired_before_handoff || expired() {
            context
                .merges
                .get_mut(&command.id)
                .unwrap()
                .deadline_skipped_put = true;
            if !checkpoint(SquashCheckpoint::DeadlineSkippedPut, context).await {
                return self
                    .revoke_merge_gate(auth, command, head_sha, context, squash_checkpoint_retry())
                    .await;
            }
            let outcome = deadline_outcome(context.squash_refusals.get(&key));
            return self
                .finish_skipped_put(auth, command, &intent, context, outcome)
                .await;
        }
        match self
            .api
            .squash_merge(&self.repo, command.pr, &body, auth)
            .await
        {
            Ok(result) => {
                let Some(merge_sha) = result.sha.filter(|sha| is_commit_sha(sha)) else {
                    return self
                        .revoke_merge_gate(
                            auth,
                            command,
                            head_sha,
                            context,
                            CommandExecution::Retry(
                                "merge response did not contain a valid merge commit SHA".into(),
                            ),
                        )
                        .await;
                };
                if let Some(current) = context.merges.get_mut(&command.id) {
                    current.accepted_sha = Some(merge_sha.clone());
                }
                if let Ok(pull) = fetch_pull_request(&self.api, &self.repo, command.pr, auth).await
                {
                    return self
                        .settle_squash(auth, command, &intent, &pull, context)
                        .await;
                }
                self.revoke_merge_gate(
                    auth,
                    command,
                    head_sha,
                    context,
                    CommandExecution::Retry("Merged pull request could not be read back".into()),
                )
                .await
            }
            Err(error) if is_squash_refusal(&error) => {
                let detail = github_detail(&error, auth.bearer());
                context.record_squash_refusal(command, detail.clone());
                if !checkpoint(SquashCheckpoint::Refused, context).await {
                    return self
                        .revoke_merge_gate(
                            auth,
                            command,
                            head_sha,
                            context,
                            squash_checkpoint_retry(),
                        )
                        .await;
                }
                self.classify_squash_refusal(auth, command, &intent, &detail, context, expired)
                    .await
            }
            Err(error) => {
                let outcome = if is_transient(&error)
                    || error.status() == Some(408)
                    || matches!(error, GitHubError::MergeNotPerformed(_))
                {
                    CommandExecution::Retry("Squash outcome unknown; reading back".into())
                } else {
                    settle_failed(merge_failure_kind(&error), error.to_string())
                };
                self.revoke_merge_gate(auth, command, head_sha, context, outcome)
                    .await
            }
        }
    }

    async fn finish_skipped_put(
        &self,
        auth: &Auth,
        command: &Command,
        intent: &MergeIntent,
        context: &mut SessionContext,
        outcome: CommandExecution,
    ) -> Result<CommandExecution, QueueError> {
        if context.merges[&command.id].gate_may_be_green {
            if let Err(retry) = self
                .revoke_gate_first(auth, command, &intent.head_sha, context)
                .await
            {
                return Ok(retry);
            }
        }
        match fetch_pull_request(&self.api, &self.repo, command.pr, auth).await {
            Ok(pull) if pull.number == command.pr && pull.merged => {
                // The gate is already revoked. Only verify the observed merge.
                Ok(self
                    .read_squash(auth, command, intent, &pull, context)
                    .await
                    .0)
            }
            Ok(pull) if pull.number != command.pr => Ok(CommandExecution::Blocked(
                "GitHub returned a different PR after skipping the squash".into(),
            )),
            Ok(_) => Ok(outcome),
            // A failed read cannot rule out a merge by another actor, including
            // one observed but not yet verified on a previous read-back.
            Err(_) => Ok(CommandExecution::Retry(
                "Pull request could not be read back after skipping the squash".into(),
            )),
        }
    }

    async fn refusal_base_and_candidate_current(
        &self,
        intent: &MergeIntent,
        auth: &Auth,
    ) -> Result<bool, QueueError> {
        let base = fetch_branch_head(&self.api, &self.repo, &self.config.base, auth).await?;
        if base.as_deref() != Some(intent.base_sha.as_str()) {
            return Ok(false);
        }
        if intent.reuse_pr_head {
            let pull = fetch_pull_request(&self.api, &self.repo, intent.pr, auth).await?;
            return Ok(pull.head.sha == intent.head_sha);
        }
        let candidate = fetch_branch_head(&self.api, &self.repo, &intent.branch, auth).await?;
        Ok(candidate.as_deref() == Some(intent.candidate_sha.as_str()))
    }

    /// Classify a definitive 405/422 after revoking authorization, both on the
    /// initial response and when recovering the same command from a snapshot.
    async fn classify_squash_refusal(
        &self,
        auth: &Auth,
        command: &Command,
        intent: &MergeIntent,
        detail: &str,
        context: &mut SessionContext,
        expired: impl Fn() -> bool,
    ) -> Result<CommandExecution, QueueError> {
        if context.merges[&command.id].gate_may_be_green {
            if let Err(outcome) = self
                .revoke_gate_first(auth, command, &intent.head_sha, context)
                .await
            {
                return Ok(outcome);
            }
        }
        let incomplete = |message: &str| {
            if expired() {
                settle_failed(FailureKind::Other, format!("squash refused: {detail}"))
            } else {
                CommandExecution::Retry(message.into())
            }
        };
        let pull = match fetch_pull_request(&self.api, &self.repo, command.pr, auth).await {
            Ok(pull) if pull.number == command.pr => pull,
            Ok(pull) => {
                return Ok(CommandExecution::Blocked(format!(
                    "GitHub returned PR #{} for the requested PR #{} after a squash refusal",
                    pull.number, command.pr
                )));
            }
            Err(_) => {
                return Ok(incomplete(
                    "Could not read back the pull request after squash refusal",
                ));
            }
        };
        if pull.merged {
            return self
                .settle_squash(auth, command, intent, &pull, context)
                .await;
        }
        if let Err((kind, message)) =
            self.validate_merge_pull(&pull, &intent.branch, &intent.head_sha, &intent.base_sha)
        {
            return Ok(settle_failed(
                kind,
                format!("squash refused: {detail}; {message}"),
            ));
        }
        let current = self.refusal_base_and_candidate_current(intent, auth).await;
        match current {
            Ok(true) => {}
            Ok(false) => {
                return Ok(settle_failed(
                    FailureKind::Stale,
                    format!("squash refused: {detail}; base or candidate moved"),
                ));
            }
            Err(_) => {
                return Ok(incomplete(
                    "Could not verify base and candidate after squash refusal",
                ));
            }
        }
        if pull.mergeable == Some(false) {
            return Ok(settle_failed(
                FailureKind::MergeConflict,
                format!(
                    "GitHub refused the squash; the pull request is not mergeable (mergeable=false): {detail}"
                ),
            ));
        }
        Ok(CommandExecution::Settle(CommandOutcome::SquashRefused {
            message: format!("squash refused: {detail}"),
            unmerged_confirmed: true,
        }))
    }

    async fn settle_squash(
        &self,
        auth: &Auth,
        command: &Command,
        intent: &MergeIntent,
        pull: &PullRequest,
        context: &mut SessionContext,
    ) -> Result<CommandExecution, QueueError> {
        let outcome = self.read_squash(auth, command, intent, pull, context).await;
        match outcome {
            (outcome, true) => Ok(outcome),
            (outcome, false) => {
                self.revoke_merge_gate(auth, command, &intent.head_sha, context, outcome)
                    .await
            }
        }
    }

    async fn read_squash(
        &self,
        auth: &Auth,
        command: &Command,
        intent: &MergeIntent,
        pull: &PullRequest,
        context: &SessionContext,
    ) -> (CommandExecution, bool) {
        let retry = |message: &str| (CommandExecution::Retry(message.into()), false);
        if pull.number != command.pr || !pull.merged {
            return retry("Merged pull request could not be confirmed");
        }
        let actual_repo = pull
            .base
            .repo
            .as_ref()
            .map(|repo| repo.full_name.as_str())
            .unwrap_or("");
        let expected_repo = self.repo.full_name();
        if actual_repo.is_empty() {
            return retry("Merged pull request has no base repository");
        }
        let mismatch = |message| {
            (
                CommandExecution::Settle(CommandOutcome::PostMergeMismatch { message }),
                false,
            )
        };
        if pull.base.ref_name != self.config.base
            || !actual_repo.eq_ignore_ascii_case(&expected_repo)
            || pull.head.sha != intent.head_sha
        {
            return mismatch(format!(
                "Expected target `{expected_repo}:{}` at head `{}`, got `{actual_repo}:{}` at head `{}`.",
                self.config.base, intent.head_sha, pull.base.ref_name, pull.head.sha
            ));
        }
        let Some(merge_sha) = pull
            .merge_commit_sha
            .as_ref()
            .filter(|sha| is_commit_sha(sha))
        else {
            return retry("Merged pull request has no verified squash SHA");
        };
        if context
            .merges
            .get(&command.id)
            .and_then(|merge| merge.accepted_sha.as_ref())
            .is_some_and(|accepted| accepted != merge_sha)
        {
            return mismatch(
                "The merged pull request does not report the acknowledged squash SHA.".into(),
            );
        }
        let Ok(commit) = fetch_commit(&self.api, &self.repo, merge_sha, auth).await else {
            return retry("Squash commit could not be read back");
        };
        let verified = commit.parents.len() == 1
            && commit.parents[0].sha == intent.base_sha
            && commit.tree.sha == intent.candidate_tree_sha;
        (
            CommandExecution::Settle(merged_outcome(merge_sha.clone(), &commit)),
            verified,
        )
    }

    async fn revoke_merge_gate(
        &self,
        auth: &Auth,
        command: &Command,
        head_sha: &str,
        context: &mut SessionContext,
        outcome: CommandExecution,
    ) -> Result<CommandExecution, QueueError> {
        match self
            .revoke_gate_first(auth, command, head_sha, context)
            .await
        {
            Ok(()) => Ok(outcome),
            Err(failure) => Ok(failure),
        }
    }

    /// Publish the revoked authorization before any follow-up read or retry.
    /// On success the persisted intent can no longer claim a possible green.
    async fn revoke_gate_first(
        &self,
        auth: &Auth,
        command: &Command,
        head_sha: &str,
        context: &mut SessionContext,
    ) -> Result<(), CommandExecution> {
        let gate = self
            .publish_check(
                auth,
                command,
                CHECK_NAME,
                head_sha,
                &CheckState::Failure,
                "Squash was not confirmed; MergeSpan revoked authorization",
                None,
                None,
                context,
            )
            .await;
        if matches!(
            gate,
            Ok(CommandExecution::Settle(CommandOutcome::Completed))
        ) {
            if let Some(intent) = context.merges.get_mut(&command.id) {
                intent.gate_may_be_green = false;
            }
            Ok(())
        } else {
            Err(CommandExecution::Retry(
                "Could not confirm that the merge gate was revoked".into(),
            ))
        }
    }

    async fn cleanup_candidate(
        &self,
        auth: &Auth,
        command: &Command,
        branch: &str,
        candidate_sha: Option<&str>,
        context: &mut SessionContext,
        reuse_pr_head: bool,
    ) -> Result<CommandExecution, QueueError> {
        ensure_candidate_branch(command.pr, branch)?;
        if let Some(candidate_sha) = candidate_sha {
            ensure_commit_sha(candidate_sha, "cleanup candidate sha")?;
        }
        if reuse_pr_head {
            // A pull-request-head attempt never owned a candidate ref. Retire
            // only its local evidence; do not read, cancel or delete any ref.
            retire_candidate_generation(context, command, branch);
            return Ok(CommandExecution::Settle(CommandOutcome::CandidateCleaned));
        }
        if let Some(intent) = context.branches.get(branch) {
            if intent.pr != command.pr || intent.generation != command.generation {
                return Ok(CommandExecution::Blocked(format!(
                    "cleanup generation {} does not own branch `{branch}` (PR #{} generation {})",
                    command.generation, intent.pr, intent.generation
                )));
            }
        }

        let current = fetch_branch_head(&self.api, &self.repo, branch, auth).await?;
        let Some(ref_sha) = current else {
            // Nothing exists to delete or cancel. Retire only this
            // generation's evidence so the next candidate is not blocked.
            retire_candidate_generation(context, command, branch);
            return Ok(CommandExecution::Settle(CommandOutcome::CandidateCleaned));
        };
        let Some(intent) = context.branches.get(branch).cloned() else {
            // An existing ref without any persisted intent is not ours.
            retire_candidate_generation(context, command, branch);
            return Ok(CommandExecution::Settle(CommandOutcome::CandidateCleaned));
        };
        let deterministic = candidate_branch(command.pr);
        let alias_owned = context
            .recovery_branches
            .get(&deterministic)
            .is_some_and(|chosen| chosen == branch);
        // An initial intent, an exact base ref, matching parents or an
        // ambiguous API response is not ownership. Only a durably recorded
        // verified create may delete the ref or cancel its runs.
        if !alias_owned {
            retire_candidate_generation(context, command, branch);
            return Ok(CommandExecution::Settle(CommandOutcome::CandidateCleaned));
        }

        let mut candidate_for_runs = candidate_sha.map(str::to_owned);
        if ref_sha == intent.base_sha && intent.candidate_sha.is_none() {
            if let Some(expected) = candidate_sha {
                if expected != ref_sha {
                    return Ok(CommandExecution::Blocked(format!(
                        "cleanup expected candidate {expected}, but `{branch}` is at base {ref_sha}"
                    )));
                }
            }
        } else {
            let commit = fetch_commit(&self.api, &self.repo, &ref_sha, auth).await?;
            let Some(tree) = verified_candidate(&commit, &intent.base_sha, &intent.head_sha) else {
                return Ok(CommandExecution::Blocked(format!(
                    "ref `{branch}` points at unverified commit {ref_sha}; refusing to delete it"
                )));
            };
            if let Some(recorded) = &intent.candidate_sha {
                if recorded != &ref_sha {
                    return Ok(CommandExecution::Blocked(format!(
                        "ref `{branch}` is {ref_sha}, persisted candidate is {recorded}"
                    )));
                }
            }
            if let Some(recorded) = &intent.candidate_tree_sha {
                if recorded != &tree {
                    return Ok(CommandExecution::Blocked(format!(
                        "ref `{branch}` has tree {tree}, persisted tree is {recorded}"
                    )));
                }
            }
            if let Some(expected) = candidate_sha {
                if expected != ref_sha {
                    return Ok(CommandExecution::Blocked(format!(
                        "cleanup expected candidate {expected}, but `{branch}` is at {ref_sha}"
                    )));
                }
            }
            candidate_for_runs = Some(ref_sha.clone());
        }
        let known_ref = Some(ref_sha);

        if let Some(candidate) = candidate_for_runs {
            ensure_commit_sha(&candidate, "cleanup candidate sha")?;
            let runs = match self
                .api
                .list_push_workflow_runs(&self.repo, &candidate, branch, auth)
                .await
            {
                Ok(runs) => runs,
                Err(error) if is_transient(&error) => {
                    return Ok(CommandExecution::Retry(error.to_string()));
                }
                Err(error) => {
                    return Ok(settle_failed(FailureKind::Other, error.to_string()));
                }
            };
            let mut cancellations = 0_usize;
            let mut active_seen = false;
            for run in &runs {
                if run
                    .status
                    .map(GitHubCheckStatus::is_completed)
                    .unwrap_or(false)
                {
                    continue;
                }
                active_seen = true;
                if cancellations >= MAX_CANCELS_PER_STEP {
                    break;
                }
                match self.api.cancel_workflow_run(&self.repo, run.id, auth).await {
                    Ok(()) => cancellations += 1,
                    Err(error) if error.is_not_found() || error.is_conflict() => {}
                    Err(error) if is_transient(&error) => {
                        return Ok(CommandExecution::Retry(error.to_string()));
                    }
                    Err(error) => {
                        return Ok(settle_failed(FailureKind::Other, error.to_string()));
                    }
                }
            }
            if active_seen {
                let after = match self
                    .api
                    .list_push_workflow_runs(&self.repo, &candidate, branch, auth)
                    .await
                {
                    Ok(runs) => runs,
                    Err(error) if is_transient(&error) => {
                        return Ok(CommandExecution::Retry(error.to_string()));
                    }
                    Err(error) => {
                        return Ok(settle_failed(FailureKind::Other, error.to_string()));
                    }
                };
                if after.iter().any(|run| {
                    !run.status
                        .map(GitHubCheckStatus::is_completed)
                        .unwrap_or(false)
                }) {
                    return Ok(CommandExecution::Retry(
                        "cancellation was accepted but a matched push run is still active".into(),
                    ));
                }
            }
        }

        if let Some(known) = known_ref {
            match fetch_branch_head(&self.api, &self.repo, branch, auth).await? {
                None => {}
                Some(sha) if sha == known => {
                    match self.api.delete_branch_ref(&self.repo, branch, auth).await {
                        Ok(()) => {}
                        Err(error) if error.is_not_found() => {}
                        Err(error) if is_transient(&error) => {
                            return Ok(CommandExecution::Retry(error.to_string()));
                        }
                        Err(error) => {
                            return Ok(settle_failed(FailureKind::Other, error.to_string()));
                        }
                    }
                }
                Some(sha) => {
                    return Ok(CommandExecution::Blocked(format!(
                        "ref `{branch}` moved from {known} to {sha} before deletion"
                    )));
                }
            }
        }

        retire_candidate_generation(context, command, branch);
        Ok(CommandExecution::Settle(CommandOutcome::CandidateCleaned))
    }

    async fn add_labels(
        &self,
        auth: &Auth,
        pr: PrNumber,
        labels: &[&str],
        panel_add: bool,
    ) -> Result<CommandExecution, QueueError> {
        if pr == 0 {
            return Err(QueueError::Invalid("pull request number is zero".into()));
        }
        // Only the two labels MergeSpan owns may be written. Dashboard Add and
        // comment label intents share this prewrite; they drive the existing
        // label state machine and must never write an arbitrary issue label.
        // `panel_add` carries the dashboard-only fork restriction.
        if let Some(label) = labels
            .iter()
            .find(|&&label| label != self.config.queue_label && label != self.config.urgent_label)
        {
            return Err(QueueError::Invalid(format!(
                "refusing to add unexpected label `{label}`"
            )));
        }
        // A dashboard request may post an arbitrary number. Resolve it as a
        // pull request and enforce the same constraints before any label
        // write, so an issue or a closed PR can never receive a queue label.
        let pull = match fetch_pull_request(&self.api, &self.repo, pr, auth).await {
            Ok(pull) => pull,
            Err(QueueError::GitHub(error)) if error.is_not_found() => {
                return Ok(settle_failed(
                    FailureKind::Stale,
                    "pull request not found".into(),
                ));
            }
            Err(QueueError::GitHub(error)) if is_transient(&error) => {
                return Ok(CommandExecution::Retry(error.to_string()));
            }
            Err(QueueError::GitHub(error)) => {
                return Ok(settle_failed(FailureKind::Other, error.to_string()));
            }
            Err(error) => return Ok(settle_failed(FailureKind::Other, error.to_string())),
        };
        if pull.number != pr {
            return Ok(settle_failed(
                FailureKind::Stale,
                "GitHub returned a different pull request than requested".into(),
            ));
        }
        if pull.state != "open" || pull.merged || pull.merged_at.is_some() {
            return Ok(settle_failed(
                FailureKind::Stale,
                "pull request is not open".into(),
            ));
        }
        if !pull.is_open_and_ready() {
            return Ok(settle_failed(
                FailureKind::Stale,
                "pull request is a draft".into(),
            ));
        }
        if pull.base.ref_name != self.config.base {
            return Ok(settle_failed(
                FailureKind::Stale,
                format!(
                    "pull request base `{}` is not `{}`",
                    pull.base.ref_name, self.config.base
                ),
            ));
        }
        if panel_add || self.config.same_repo_only {
            let base = pull
                .base
                .repo
                .as_ref()
                .map(|repo| repo.full_name.as_str())
                .unwrap_or_default();
            let head = pull
                .head
                .repo
                .as_ref()
                .map(|repo| repo.full_name.as_str())
                .unwrap_or_default();
            if base.is_empty() || head.is_empty() || !head.eq_ignore_ascii_case(base) {
                return Ok(settle_failed(
                    FailureKind::Stale,
                    "fork pull requests are not accepted by this queue".into(),
                ));
            }
        }
        if labels.iter().all(|label| pull.has_label(label)) {
            return Ok(CommandExecution::Settle(CommandOutcome::Completed));
        }
        let body = serde_json::json!({ "labels": labels });
        let request = ApiRequest::post_json(
            format!(
                "/repos/{}/{}/issues/{}/labels",
                self.repo.owner(),
                self.repo.name(),
                pr
            ),
            &body,
        )?;
        match self.api.send_discard(request, auth).await {
            Ok(_) => Ok(CommandExecution::Settle(CommandOutcome::Completed)),
            Err(error) if is_transient(&error) => Ok(CommandExecution::Retry(error.to_string())),
            Err(error) => Ok(settle_failed(FailureKind::Other, error.to_string())),
        }
    }

    async fn remove_label(
        &self,
        auth: &Auth,
        pr: PrNumber,
        label: &str,
    ) -> Result<CommandExecution, QueueError> {
        if pr == 0 {
            return Err(QueueError::Invalid("pull request number is zero".into()));
        }
        if label != self.config.queue_label && label != self.config.urgent_label {
            return Err(QueueError::Invalid(format!(
                "refusing to remove unexpected label `{label}`"
            )));
        }
        match self
            .api
            .send_discard(endpoints::remove_label(&self.repo, pr, label)?, auth)
            .await
        {
            Ok(_) => Ok(CommandExecution::LabelRemoved),
            Err(error) if error.is_not_found() => {
                // Removing an already absent label is idempotent.
                Ok(CommandExecution::Settle(CommandOutcome::Completed))
            }
            Err(error) if is_transient(&error) => Ok(CommandExecution::Retry(error.to_string())),
            Err(error) => Ok(settle_failed(FailureKind::Other, error.to_string())),
        }
    }

    /// This action is issued only for the attempt bound at restore. It never
    /// creates a check, modifies a completed run, or authorizes an open PR.
    async fn complete_legacy_check(
        &self,
        auth: &Auth,
        pr: PrNumber,
        head_sha: &str,
        merged: bool,
        context: &mut SessionContext,
    ) -> Result<CommandExecution, QueueError> {
        ensure_commit_sha(head_sha, "legacy check head sha")?;
        let external_id = legacy_check_external_id(self.app_id, pr, head_sha);
        let identity = CheckRunIdentity {
            app_id: self.app_id,
            name: CHECK_NAME.into(),
            head_sha: head_sha.into(),
            external_id: Some(external_id.clone()),
        };
        let id = match context.check_runs.get(&external_id).copied() {
            Some(id) => Some(id),
            None => match self
                .api
                .find_check_run_by_external_id(&self.repo, &identity, auth)
                .await
            {
                Ok(id) => id,
                Err(error) => return Ok(CommandExecution::Retry(error.to_string())),
            },
        };
        let completed = CommandExecution::Settle(CommandOutcome::Completed);
        let Some(id) = id else { return Ok(completed) };
        let run = match self.api.get_check_run(&self.repo, id, auth).await {
            Ok(run) => run,
            Err(error) => return Ok(CommandExecution::Retry(error.to_string())),
        };
        if !exact_check_run(&run, id, &identity) {
            return Ok(CommandExecution::Retry(
                "legacy check identity did not match".into(),
            ));
        }
        if run.status.is_completed() {
            return Ok(completed);
        }
        // Retain the verified numeric binding even if the PATCH answer is lost.
        context.check_runs.insert(external_id, id);
        let (conclusion, title, summary) = if merged {
            (
                GitHubConclusion::Success,
                "Merged",
                "MergeSpan verified the squash for this queue attempt.",
            )
        } else {
            (
                GitHubConclusion::Failure,
                "Attempt ended",
                "This MergeSpan queue attempt ended without merging.",
            )
        };
        let update = UpdateCheckRun {
            status: Some(GitHubCheckStatus::Completed),
            conclusion: Some(conclusion),
            details_url: Some(self.pull_request_url(pr)),
            output: Some(CheckRunOutput {
                title: title.into(),
                summary: summary.into(),
                text: None,
            }),
            completed_at: None,
        };
        match self
            .api
            .send::<CheckRun>(endpoints::update_check_run(&self.repo, id, &update)?, auth)
            .await
        {
            Ok(response)
                if exact_check_run(&response.body, id, &identity)
                    && response.body.status.is_completed()
                    && response.body.conclusion == Some(conclusion) =>
            {
                Ok(completed)
            }
            Ok(_) => Ok(CommandExecution::Retry(
                "legacy check completion was not confirmed".into(),
            )),
            Err(error) => Ok(CommandExecution::Retry(error.to_string())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_check(
        &self,
        auth: &Auth,
        command: &Command,
        name: &str,
        head_sha: &str,
        state: &CheckState,
        summary: &str,
        title: Option<&str>,
        details_url: Option<&str>,
        context: &mut SessionContext,
    ) -> Result<CommandExecution, QueueError> {
        if name != CHECK_NAME {
            return Err(QueueError::Invalid(format!(
                "refusing to publish unexpected check name `{name}`"
            )));
        }
        ensure_commit_sha(head_sha, "check head sha")?;
        let revocation = context.revocation_merges.get(&command.id).copied();
        let external_id = if let Some(merge_id) = revocation {
            // A dashboard resume revokes the exact run its merge intent
            // greened. Legacy intents own the pre-attempt key; a plain
            // attempt-scoped key here would leave the old green check behind.
            match context.merges.get(&merge_id).filter(|intent| {
                intent.pr == command.pr
                    && intent.generation == command.generation
                    && intent.head_sha == head_sha
                    && *state == CheckState::Failure
            }) {
                Some(intent) => intent.check_external_id(self.app_id),
                None => {
                    return Ok(CommandExecution::Blocked(
                        "gate revocation identity is unavailable; queue stays paused".into(),
                    ));
                }
            }
        } else {
            match &command.action {
                // A pending merge persisted before attempt fencing owns the
                // pre-attempt gate run. Update or revoke exactly that run
                // instead of creating a second same-name run for the same head.
                Action::MergePullRequest { .. } => match context.merges.get(&command.id) {
                    Some(intent) => intent.check_external_id(self.app_id),
                    None => {
                        check_external_id(self.app_id, command.pr, command.generation, head_sha)
                    }
                },
                _ => check_external_id(self.app_id, command.pr, command.generation, head_sha),
            }
        };
        let identity = CheckRunIdentity {
            app_id: self.app_id,
            name: name.into(),
            head_sha: head_sha.into(),
            external_id: Some(external_id.clone()),
        };
        let mut previous = context.check_runs.get(&external_id).copied();
        if previous.is_none() {
            match self
                .api
                .find_check_run_by_external_id(&self.repo, &identity, auth)
                .await
            {
                Ok(id) => previous = id,
                Err(error) if matches!(error, GitHubError::Ambiguous(_)) => {
                    return Ok(CommandExecution::Blocked(error.to_string()));
                }
                Err(error) if is_transient(&error) => {
                    return Ok(CommandExecution::Retry(error.to_string()));
                }
                Err(error) => {
                    return Ok(settle_failed(FailureKind::Other, error.to_string()));
                }
            }
        }
        if revocation.is_some() && previous.is_none() {
            return Ok(CommandExecution::Blocked(
                "exact gate check run is unavailable; queue stays paused".into(),
            ));
        }
        // `details_url` is an optional non-null field. A PATCH that omits it
        // would keep a previous failure link, so an update always replaces it
        // with a real URL: the supplied job link or the pull request itself.
        // Never send `null`.
        let details_url = details_url
            .map(str::to_owned)
            .or_else(|| previous.map(|_| self.pull_request_url(command.pr)));
        let desired = desired_check_run(
            name,
            head_sha,
            &external_id,
            state,
            summary,
            title,
            details_url.as_deref(),
        )?;

        let plan = match plan_check_run_upsert(previous, &desired) {
            Ok(plan) => plan,
            Err(error) => return Ok(settle_failed(FailureKind::Other, error.to_string())),
        };
        let outcome = match plan {
            CheckRunUpsert::Create(body) => self
                .api
                .send::<CheckRun>(endpoints::create_check_run(&self.repo, &body)?, auth)
                .await
                .map(|response| response.body),
            CheckRunUpsert::Update {
                check_run_id,
                update,
            } if revocation.is_some() => {
                // Do not trust a cached numeric id if GitHub cannot verify
                // that it still belongs to this merge's exact gate.
                match self.api.get_check_run(&self.repo, check_run_id, auth).await {
                    Ok(run) if exact_check_run(&run, check_run_id, &identity) => {}
                    Ok(_) => {
                        return Ok(CommandExecution::Blocked(
                            "gate check identity mismatch; queue stays paused".into(),
                        ))
                    }
                    Err(error) => return Ok(CommandExecution::Retry(error.to_string())),
                }
                context.check_runs.insert(external_id.clone(), check_run_id);
                match self
                    .api
                    .send::<CheckRun>(
                        endpoints::update_check_run(&self.repo, check_run_id, &update)?,
                        auth,
                    )
                    .await
                {
                    Ok(response)
                        if exact_check_run(&response.body, check_run_id, &identity)
                            && response.body.status.is_completed()
                            && response.body.conclusion == Some(GitHubConclusion::Failure) =>
                    {
                        Ok(response.body)
                    }
                    Ok(_) => {
                        return Ok(CommandExecution::Blocked(
                            "exact gate revocation was not confirmed; queue stays paused".into(),
                        ))
                    }
                    Err(error) => Err(error),
                }
            }
            CheckRunUpsert::Update {
                check_run_id,
                update,
            } => {
                self.update_or_recreate_check(auth, check_run_id, &update, &desired)
                    .await
            }
        };
        match outcome {
            Ok(run) => {
                context.check_runs.insert(external_id, run.id);
                Ok(CommandExecution::Settle(CommandOutcome::Completed))
            }
            Err(error) if is_transient(&error) => Ok(CommandExecution::Retry(error.to_string())),
            Err(error) => Ok(settle_failed(FailureKind::Other, error.to_string())),
        }
    }

    async fn update_or_recreate_check(
        &self,
        auth: &Auth,
        check_run_id: u64,
        update: &UpdateCheckRun,
        desired: &CreateCheckRun,
    ) -> Result<CheckRun, GitHubError> {
        match self
            .api
            .send::<CheckRun>(
                endpoints::update_check_run(&self.repo, check_run_id, update)?,
                auth,
            )
            .await
        {
            Ok(response) => Ok(response.body),
            Err(error) if error.is_not_found() => self
                .api
                .send::<CheckRun>(endpoints::create_check_run(&self.repo, desired)?, auth)
                .await
                .map(|response| response.body),
            Err(error) => Err(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn comment(
        &self,
        auth: &Auth,
        command: &Command,
        body: &str,
        reply_to: Option<u64>,
        context: &mut SessionContext,
        recovery: bool,
        claim_status_create: impl AsyncFnOnce(&StatusCommentIntent) -> bool,
    ) -> Result<CommandExecution, QueueError> {
        if reply_to == Some(0) {
            return Err(QueueError::Invalid("reply comment id is zero".into()));
        }
        // The core's durable status surface is one updatable comment per PR.
        // It is a separate path from the historic append-only notifications:
        // only the strict marker family switches to upsert semantics.
        if body.contains(STATUS_COMMENT_MARKER_PREFIX) {
            if reply_to.is_some() {
                return Err(QueueError::Invalid(
                    "status comments are not command replies".into(),
                ));
            }
            return self
                .upsert_status_comment(auth, command, body, context, recovery, claim_status_create)
                .await;
        }
        let marker = match reply_to {
            Some(comment_id) => comment_reply_marker(self.app_id, command.pr, comment_id, body),
            None => comment_marker(self.app_id, command.pr, body),
        };
        let marked = marked_comment(body, &marker);
        IssueCommentRequest::new(marked.clone())?;

        let request = ApiRequest::get(format!(
            "/repos/{}/{}/issues/{}/comments",
            self.repo.owner(),
            self.repo.name(),
            command.pr
        ))?
        .with_query("per_page", "100")?;
        let comments = match self
            .api
            .paginate::<Vec<IssueComment>, _, _>(request, auth, MAX_COMMENT_PAGES, |page| page)
            .await
        {
            Ok(comments) => comments,
            Err(GitHubError::Incomplete(message)) => {
                return Ok(CommandExecution::Blocked(format!(
                    "cannot prove comment idempotence: {message}"
                )));
            }
            Err(error) if is_transient(&error) => {
                return Ok(CommandExecution::Retry(error.to_string()));
            }
            Err(error) => {
                return Ok(settle_failed(FailureKind::Other, error.to_string()));
            }
        };
        if comments
            .iter()
            .any(|comment| comment.body.contains(marker.as_str()))
        {
            return Ok(CommandExecution::Settle(CommandOutcome::Completed));
        }

        let body = IssueCommentRequest::new(marked)?;
        match self
            .api
            .send_discard(
                endpoints::create_issue_comment(&self.repo, command.pr, &body)?,
                auth,
            )
            .await
        {
            Ok(_) => Ok(CommandExecution::Settle(CommandOutcome::Completed)),
            Err(error) if is_transient(&error) => Ok(CommandExecution::Retry(error.to_string())),
            Err(error) => Ok(settle_failed(FailureKind::Other, error.to_string())),
        }
    }

    /// Upsert the single core-rendered status comment for one pull request.
    ///
    /// Handoff contract: the core owns the visible body and strict hidden
    /// marker (its status snapshot renders both) and delivers them through an
    /// existing `Action::Comment` whose body contains
    /// [`STATUS_COMMENT_MARKER_PREFIX`]. The runtime renders nothing; it only
    /// persists the comment binding and applies these rules:
    ///
    /// * writes are fenced by queue generation (`StatusCommentIntent`);
    /// * a comment is trusted only when it was authored by this App
    ///   (`performed_via_github_app.id` equals the configured App id; the bot
    ///   user id is a different value), carries exactly one strict v1 marker,
    ///   and the full paginated list is complete;
    /// * an existing trusted comment is edited in place, never appended to;
    /// * a create is durably claimed before the POST. On a retry or restart
    ///   with an unconfirmed claim, an empty or ownership-unknown list never
    ///   POSTs again; the display command reconciles reads only until it
    ///   reaches its attempt cap. A missing comment is preferred to a
    ///   duplicate one;
    /// * forged (non-App) and legacy-marker comments are ignored untouched.
    ///
    /// Every failure here settles or retries the comment command only. It is
    /// an [`ActionClass::Display`](crate::coordinator) action, so it can never
    /// block a candidate gate, label cleanup or squash.
    async fn upsert_status_comment(
        &self,
        auth: &Auth,
        command: &Command,
        body: &str,
        context: &mut SessionContext,
        recovery: bool,
        claim_status_create: impl AsyncFnOnce(&StatusCommentIntent) -> bool,
    ) -> Result<CommandExecution, QueueError> {
        if !status_marker_is_well_formed(body) {
            return Ok(CommandExecution::Blocked(
                "status comment body has no single well-formed v1 marker".into(),
            ));
        }
        let request_body = IssueCommentRequest::new(body.to_owned())?;
        let body_hash = fnv1a64(body.as_bytes());
        let previous = context.status_comments.get(&command.pr).cloned();
        if let Some(previous) = &previous {
            if previous.generation > command.generation {
                // A newer attempt already owns the visible status. An
                // out-of-order retry must never roll it backwards.
                return Ok(CommandExecution::Settle(CommandOutcome::Completed));
            }
            if previous.marker_prefix == STATUS_COMMENT_MARKER_PREFIX
                && previous.comment_id.is_some()
                && previous.body_hash == Some(body_hash)
            {
                context.status_comments.insert(
                    command.pr,
                    StatusCommentIntent {
                        generation: command.generation,
                        ..previous.clone()
                    },
                );
                return Ok(CommandExecution::Settle(CommandOutcome::Completed));
            }
        }
        let cached = previous
            .as_ref()
            .filter(|intent| intent.marker_prefix == STATUS_COMMENT_MARKER_PREFIX)
            .and_then(|intent| intent.comment_id);
        if let Some(comment_id) = cached {
            match self
                .api
                .send::<IssueComment>(
                    endpoints::update_issue_comment(&self.repo, comment_id, &request_body)?,
                    auth,
                )
                .await
            {
                Ok(response) => {
                    if response.body.id != 0 && response.body.id != comment_id {
                        return Ok(CommandExecution::Blocked(format!(
                            "GitHub returned comment {} for the status comment {comment_id}",
                            response.body.id
                        )));
                    }
                    self.remember_status_comment(context, command, comment_id, body_hash);
                    return Ok(CommandExecution::Settle(CommandOutcome::Completed));
                }
                Err(error) if error.is_not_found() => {
                    // The cached comment was deleted out of band. Do not
                    // create until a complete list proves nothing remains.
                    self.forget_status_comment_id(context, command);
                }
                Err(error) if is_transient(&error) => {
                    return Ok(CommandExecution::Retry(error.to_string()));
                }
                Err(error) => {
                    return Ok(settle_failed(FailureKind::Other, error.to_string()));
                }
            }
        }

        let request = ApiRequest::get(format!(
            "/repos/{}/{}/issues/{}/comments",
            self.repo.owner(),
            self.repo.name(),
            command.pr
        ))?
        .with_query("per_page", "100")?;
        let comments = match self
            .api
            .paginate::<Vec<IssueComment>, _, _>(request, auth, MAX_COMMENT_PAGES, |page| page)
            .await
        {
            Ok(comments) => comments,
            Err(error) if is_transient(&error) => {
                // Never create from a partial or ambiguous read.
                return Ok(CommandExecution::Retry(error.to_string()));
            }
            Err(error) => {
                return Ok(settle_failed(FailureKind::Other, error.to_string()));
            }
        };
        let mut trusted = Vec::new();
        let mut unknown_ownership = Vec::new();
        for comment in comments {
            // Legacy and forged markers are preserved but never adopted.
            if !comment.body.contains(STATUS_COMMENT_MARKER_PREFIX) {
                continue;
            }
            match comment.performed_via_github_app.as_ref() {
                Some(app) if app.id == self.app_id => {
                    if !status_marker_is_well_formed(&comment.body) {
                        return Ok(CommandExecution::Blocked(
                            "an App-authored status comment has a malformed marker".into(),
                        ));
                    }
                    trusted.push(comment.id);
                }
                Some(_) => {}
                None if comment
                    .user
                    .as_ref()
                    .and_then(|user| user.account_type.as_deref())
                    == Some("User") => {}
                None => {
                    // A bot or an unidentifiable author without App metadata
                    // could already own the status surface. Never guess.
                    unknown_ownership.push(comment.id);
                }
            }
        }
        match trusted.as_slice() {
            [comment_id] => {
                let comment_id = *comment_id;
                match self
                    .api
                    .send::<IssueComment>(
                        endpoints::update_issue_comment(&self.repo, comment_id, &request_body)?,
                        auth,
                    )
                    .await
                {
                    Ok(response) => {
                        if response.body.id != 0 && response.body.id != comment_id {
                            return Ok(CommandExecution::Blocked(format!(
                                "GitHub returned comment {} for the status comment {comment_id}",
                                response.body.id
                            )));
                        }
                        self.remember_status_comment(context, command, comment_id, body_hash);
                        Ok(CommandExecution::Settle(CommandOutcome::Completed))
                    }
                    Err(error) if is_transient(&error) => {
                        Ok(CommandExecution::Retry(error.to_string()))
                    }
                    Err(error) => Ok(settle_failed(FailureKind::Other, error.to_string())),
                }
            }
            [] => {
                // Never create from an incomplete proof: an unknown-owner
                // marker could already be our status surface.
                if !unknown_ownership.is_empty() {
                    return Ok(CommandExecution::Retry(
                        "status comment ownership is unknown; not creating a duplicate".into(),
                    ));
                }
                // A prior create may have reached GitHub without a confirmed
                // response. The durable claim (or a recovery replay) forbids
                // another POST from an empty list; reconcile reads only.
                if recovery
                    || previous
                        .as_ref()
                        .and_then(|intent| intent.ambiguous_create)
                        .is_some()
                {
                    return Ok(CommandExecution::Retry(
                        "status comment create outcome is unknown; reconciling without a duplicate"
                            .into(),
                    ));
                }
                let request =
                    endpoints::create_issue_comment(&self.repo, command.pr, &request_body)?;
                let claim = StatusCommentIntent {
                    generation: command.generation,
                    marker_prefix: STATUS_COMMENT_MARKER_PREFIX.to_owned(),
                    comment_id: None,
                    body_hash: None,
                    ambiguous_create: Some(command.id),
                };
                if !claim_status_create(&claim).await {
                    return Ok(CommandExecution::Retry(
                        "status comment create was not checkpointed".into(),
                    ));
                }
                context.status_comments.insert(command.pr, claim);
                match self.api.send::<IssueComment>(request, auth).await {
                    // A lost response stays claimed and is recovered by the
                    // next complete list, which adopts the created comment.
                    Ok(response) if response.body.id != 0 => {
                        self.remember_status_comment(context, command, response.body.id, body_hash);
                        Ok(CommandExecution::Settle(CommandOutcome::Completed))
                    }
                    Ok(_) => Ok(CommandExecution::Retry(
                        "GitHub returned no usable status comment id; reconciling".into(),
                    )),
                    Err(error)
                        if matches!(error, GitHubError::Api(ref api)
                        if matches!(api.status, 400 | 401 | 403 | 404 | 410 | 422 | 429)) =>
                    {
                        // Only a definite rejection, not a timeout, malformed
                        // response or server error, proves there was no create.
                        context
                            .status_comments
                            .get_mut(&command.pr)
                            .unwrap()
                            .ambiguous_create = None;
                        if is_transient(&error) {
                            Ok(CommandExecution::Retry(error.to_string()))
                        } else {
                            Ok(settle_failed(FailureKind::Other, error.to_string()))
                        }
                    }
                    Err(error) => Ok(CommandExecution::Retry(error.to_string())),
                }
            }
            _ => Ok(CommandExecution::Blocked(format!(
                "{} App-authored status comments carry the same marker; refusing to guess",
                trusted.len()
            ))),
        }
    }

    fn remember_status_comment(
        &self,
        context: &mut SessionContext,
        command: &Command,
        comment_id: u64,
        body_hash: u64,
    ) {
        let generation = context
            .status_comments
            .get(&command.pr)
            .map(|previous| previous.generation.max(command.generation))
            .unwrap_or(command.generation);
        context.status_comments.insert(
            command.pr,
            StatusCommentIntent {
                generation,
                marker_prefix: STATUS_COMMENT_MARKER_PREFIX.to_owned(),
                comment_id: Some(comment_id),
                body_hash: Some(body_hash),
                ambiguous_create: None,
            },
        );
    }

    fn forget_status_comment_id(&self, context: &mut SessionContext, command: &Command) {
        let generation = context
            .status_comments
            .get(&command.pr)
            .map(|previous| previous.generation.max(command.generation))
            .unwrap_or(command.generation);
        let ambiguous_create = context
            .status_comments
            .get(&command.pr)
            .and_then(|previous| previous.ambiguous_create);
        context.status_comments.insert(
            command.pr,
            StatusCommentIntent {
                generation,
                marker_prefix: STATUS_COMMENT_MARKER_PREFIX.to_owned(),
                comment_id: None,
                body_hash: None,
                ambiguous_create,
            },
        );
    }

    fn validate_create_pull(
        &self,
        pull: &PullRequest,
        base_ref: &str,
        head_sha: &str,
    ) -> Result<(), (FailureKind, String)> {
        if !pull.is_open_and_ready() {
            return Err((
                FailureKind::Stale,
                "pull request is no longer open and ready".into(),
            ));
        }
        if pull.base.ref_name != base_ref {
            return Err((
                FailureKind::Stale,
                format!(
                    "pull request base changed from `{base_ref}` to `{}`",
                    pull.base.ref_name
                ),
            ));
        }
        if pull.head.sha != head_sha {
            return Err((
                FailureKind::Stale,
                format!(
                    "pull request head changed from {head_sha} to {}",
                    pull.head.sha
                ),
            ));
        }
        if !pull.has_label(&self.config.queue_label) {
            return Err((
                FailureKind::Stale,
                format!(
                    "pull request no longer has the `{}` label",
                    self.config.queue_label
                ),
            ));
        }
        let repo = self.repo.full_name();
        let base_repo = pull
            .base
            .repo
            .as_ref()
            .map(|repo| repo.full_name.as_str())
            .unwrap_or("");
        let head_repo = pull
            .head
            .repo
            .as_ref()
            .map(|repo| repo.full_name.as_str())
            .unwrap_or("");
        if !base_repo.eq_ignore_ascii_case(&repo) || !head_repo.eq_ignore_ascii_case(&repo) {
            return Err((
                FailureKind::Other,
                format!(
                    "candidate creation requires the original pull request to be in `{repo}`; \
                     base is `{base_repo}`, head is `{head_repo}`"
                ),
            ));
        }
        Ok(())
    }

    fn validate_merge_pull(
        &self,
        pull: &PullRequest,
        branch: &str,
        head_sha: &str,
        _base_sha: &str,
    ) -> Result<(), (FailureKind, String)> {
        if !pull.is_open_and_ready() {
            return Err((
                FailureKind::Stale,
                "pull request is no longer open and ready".into(),
            ));
        }
        if pull.base.ref_name != self.config.base {
            return Err((
                FailureKind::Stale,
                format!(
                    "pull request base is `{}`, expected `{}`",
                    pull.base.ref_name, self.config.base
                ),
            ));
        }
        if pull.head.sha != head_sha {
            return Err((
                FailureKind::Stale,
                format!(
                    "pull request head changed from {head_sha} to {}",
                    pull.head.sha
                ),
            ));
        }
        if !pull.has_label(&self.config.queue_label) {
            return Err((
                FailureKind::Stale,
                format!(
                    "pull request no longer has the `{}` label",
                    self.config.queue_label
                ),
            ));
        }
        let repo = self.repo.full_name();
        let base_repo = pull
            .base
            .repo
            .as_ref()
            .map(|repo| repo.full_name.as_str())
            .unwrap_or("");
        let head_repo = pull
            .head
            .repo
            .as_ref()
            .map(|repo| repo.full_name.as_str())
            .unwrap_or("");
        if !base_repo.eq_ignore_ascii_case(&repo) || !head_repo.eq_ignore_ascii_case(&repo) {
            return Err((
                FailureKind::Stale,
                format!("pull request is no longer in `{repo}`"),
            ));
        }
        if !is_candidate_branch(pull.number, branch) || pull.number == 0 {
            return Err((
                FailureKind::Stale,
                format!(
                    "candidate branch `{branch}` does not belong to PR #{}",
                    pull.number
                ),
            ));
        }
        Ok(())
    }
}

/// Key for the per-generation refusal budget.
pub(crate) fn refusal_key(pr: PrNumber, generation: Generation) -> String {
    format!("{pr}:{generation}")
}

impl SessionContext {
    pub(crate) fn record_squash_refusal(&mut self, command: &Command, message: String) {
        let key = refusal_key(command.pr, command.generation);
        let prefix = format!("{}:", command.pr);
        self.squash_refusals
            .retain(|existing, _| existing == &key || !existing.starts_with(&prefix));
        let refusal = self.squash_refusals.entry(key).or_insert(SquashRefusal {
            attempts: 0,
            message: String::new(),
            command_id: None,
        });
        if refusal.command_id != Some(command.id) {
            refusal.attempts = refusal.attempts.saturating_add(1);
        }
        refusal.message = message;
        refusal.command_id = Some(command.id);
    }
}

fn squash_checkpoint_retry() -> CommandExecution {
    CommandExecution::Retry("Could not checkpoint the squash result".into())
}

fn deadline_outcome(refusal: Option<&SquashRefusal>) -> CommandExecution {
    match refusal {
        Some(refusal) => settle_failed(
            FailureKind::Other,
            format!("squash refused: {}", refusal.message),
        ),
        None => CommandExecution::Settle(CommandOutcome::RevalidateChecks),
    }
}

/// A 405/422 from the squash PUT needs a fresh read before classification.
fn is_squash_refusal(error: &GitHubError) -> bool {
    matches!(error.status(), Some(405 | 422))
}

/// GitHub's message, stripped of markdown and credential-bearing URLs.
fn github_detail(error: &GitHubError, secret: &str) -> String {
    let message = match error {
        GitHubError::Api(error) => error.message.clone(),
        other => other.to_string(),
    };
    let sanitized = sanitize_detail_with_secret(&message, Some(secret));
    if sanitized.is_empty() {
        match error.status() {
            Some(status) => format!("GitHub returned HTTP {status}"),
            None => "GitHub request failed".to_owned(),
        }
    } else {
        sanitized
    }
}

/// Record a best-effort attribution failure without exposing credentials.
///
/// The merge must stay fail-open: a missing `/app`, bot user, commit list, or
/// malformed message only loses the new trailer, never the merge.
fn log_attribution_failure(
    pr: PrNumber,
    stage: &'static str,
    error: &(impl fmt::Display + ?Sized),
    secret: &str,
) {
    let detail = sanitize_detail_with_secret(&error.to_string(), Some(secret));
    emit_log(
        serde_json::json!({
            "event": "squash_attribution_unavailable",
            "pr": pr,
            "stage": stage,
            "detail": detail,
        })
        .to_string(),
    );
}

const MAX_LOG_DETAIL_CHARS: usize = 300;

/// Conservative single-line text for check summaries, PR comments and logs.
///
/// Removes the exact active credential first, then control characters,
/// markdown syntax, token-like words and URL userinfo or credential query
/// parameters, and bounds the result.
#[cfg(test)]
fn sanitize_detail(input: &str) -> String {
    sanitize_detail_with_secret(input, None)
}

fn sanitize_detail_with_secret(input: &str, secret: Option<&str>) -> String {
    let mut input = input.to_owned();
    if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
        if input.contains(secret) {
            input = input.replace(secret, "REDACTED-CREDENTIAL");
        }
    }
    let input = input.as_str();
    // Redact credentials and URLs on the raw word boundaries first: markdown
    // stripping would otherwise split `ghs_...` or `access_token=...` into
    // harmless-looking fragments.
    let flattened = input
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let redacted = flattened
        .split_whitespace()
        .map(redact_word)
        .collect::<Vec<_>>()
        .join(" ");

    let normalized = redacted.replace(
        [
            '`', '*', '~', '[', ']', '(', ')', '<', '>', '#', '|', '\\', '@',
        ],
        " ",
    );
    // Markdown wrappers can hide a credential prefix on the first pass.
    let output = normalized
        .split_whitespace()
        .map(redact_word)
        .collect::<Vec<_>>()
        .join(" ");
    if let Some((end, _)) = output.char_indices().nth(MAX_LOG_DETAIL_CHARS) {
        format!("{}...", output[..end].trim_end())
    } else {
        output
    }
}

fn redact_word(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    if [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "bearer",
        "basic",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
        || (word.starts_with("eyJ") && word.matches('.').count() >= 2)
    {
        return "REDACTED-CREDENTIAL".to_owned();
    }
    if let Some(index) = word.find("http://").or_else(|| word.find("https://")) {
        if url_is_credential_bearing(&word[index..]) {
            return "REDACTED-URL".to_owned();
        }
    }
    if let Some((name, _)) = word.split_once('=') {
        let name = name.trim_start_matches(['(', '[']);
        if is_sensitive_query_name(name) {
            return format!("{name}=REDACTED-VALUE");
        }
    }
    word.to_owned()
}

fn url_is_credential_bearing(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return true;
    }
    let query = url.split_once('?').map(|(_, query)| query).unwrap_or("");
    let fragment = url
        .split_once('#')
        .map(|(_, fragment)| fragment)
        .unwrap_or("");
    has_sensitive_pair(query) || has_sensitive_pair(fragment)
}

fn has_sensitive_pair(segment: &str) -> bool {
    segment.split('&').any(|pair| {
        let name = pair.split('=').next().unwrap_or("");
        is_sensitive_query_name(name)
    })
}

const SENSITIVE_QUERY_NAMES: &[&str] = &[
    "token",
    "access_token",
    "authorization",
    "jwt",
    "signature",
    "sig",
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "private_token",
    "client_secret",
    "api_key",
    "apikey",
    concat!("pass", "word"),
    "pwd",
    "secret",
    "code",
];

fn is_sensitive_query_name(name: &str) -> bool {
    SENSITIVE_QUERY_NAMES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HttpObservation {
    status: u16,
    request_id: Option<String>,
}

#[derive(Default)]
struct CommandHttp {
    latest: Option<HttpObservation>,
    failure: Option<HttpObservation>,
}

/// Transport decorator that records non-2xx responses without touching request
/// headers, bodies or credentials.
pub(crate) struct ObservedTransport<'a, T> {
    inner: &'a T,
    http: &'a std::cell::RefCell<CommandHttp>,
    command: &'a Command,
    seq: Seq,
    secret: &'a str,
}

impl<T: Transport> Transport for ObservedTransport<'_, T> {
    fn has_capacity(&self, requests: u8) -> bool {
        self.inner.has_capacity(requests)
    }

    async fn send(
        &self,
        mut request: TransportRequest,
    ) -> Result<TransportResponse, TransportError> {
        // Status comments have their own outbox backoff. A display retry
        // must not put the whole queue to sleep.
        if crate::coordinator::is_status_comment(&self.command.action) {
            request.observe_only = true;
        }
        let response = self.inner.send(request).await?;
        let observed = HttpObservation {
            status: response.status,
            request_id: safe_request_id(response.header("x-github-request-id"), self.secret),
        };
        let mut http = self.http.borrow_mut();
        if !(200..=299).contains(&response.status) {
            log_record(
                "github_non_2xx",
                self.command,
                None,
                Some(response.status),
                &response_message(&response),
                observed.request_id.as_deref(),
                self.secret,
                self.seq,
            );
            http.failure = Some(observed.clone());
        }
        http.latest = Some(observed);
        Ok(response)
    }
}

/// Borrowed signer so the observing HTTP decorator can reuse the session's
/// signer without storing a second credential.
pub(crate) struct ForwardSigner<'a, S>(&'a S);

impl<S: Signer> Signer for ForwardSigner<'_, S> {
    async fn sign_rs256(&self, message: &[u8]) -> Result<Vec<u8>, SignerError> {
        self.0.sign_rs256(message).await
    }
}

fn now_ms() -> Option<u64> {
    crate::platform::now_ms()
}

fn response_message(response: &TransportResponse) -> String {
    if response.body.len() > 16 * 1024 {
        return format!("GitHub returned HTTP {}", response.status);
    }
    #[derive(serde::Deserialize)]
    struct Body {
        #[serde(default)]
        message: Option<String>,
    }
    serde_json::from_slice::<Body>(&response.body)
        .ok()
        .and_then(|body| body.message)
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| format!("GitHub returned HTTP {}", response.status))
}

fn safe_request_id(value: Option<&str>, secret: &str) -> Option<String> {
    value
        .filter(|value| {
            !value.is_empty()
                && (secret.is_empty() || !value.contains(secret))
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':'))
                && redact_word(value) == *value
        })
        .map(str::to_owned)
}

fn emit_log(line: String) {
    crate::platform::log(line);
}

fn emit_command_result(
    command: &Command,
    result: &Result<CommandExecution, impl fmt::Display>,
    secret: &str,
    seq: Seq,
    http: CommandHttp,
) {
    let (result_kind, outcome_kind, message) = match result {
        Ok(CommandExecution::Settle(outcome)) => (
            "settled",
            Some(outcome_kind(outcome)),
            outcome_message(outcome),
        ),
        Ok(CommandExecution::LabelRemoved) => ("settle", Some("completed"), String::new()),
        Ok(CommandExecution::SquashPreflightVetoed) => ("vetoed", None, String::new()),
        Ok(CommandExecution::DefaultBranchDrift { bound, current }) => (
            "blocked",
            Some("default_branch_drift"),
            format!("repository default `{current}` differs from bound `{bound}`"),
        ),
        Ok(CommandExecution::Event(event)) => ("event", Some(event_kind(event)), String::new()),
        Ok(CommandExecution::CheckFailureEvidence(_)) => {
            ("settled", Some("notification_prepared"), String::new())
        }
        Ok(CommandExecution::Retry(message)) => ("retry", None, message.clone()),
        Ok(CommandExecution::Blocked(message)) => ("blocked", None, message.clone()),
        Err(error) => ("error", None, error.to_string()),
    };
    let failed = matches!(
        result,
        Ok(CommandExecution::Settle(CommandOutcome::Failed { .. }))
            | Ok(CommandExecution::Settle(
                CommandOutcome::WorkflowPermissionRefused { .. }
            ))
            | Ok(CommandExecution::Settle(
                CommandOutcome::SquashRefused { .. }
            ))
            | Ok(CommandExecution::Retry(_))
            | Ok(CommandExecution::Blocked(_))
            | Ok(CommandExecution::DefaultBranchDrift { .. })
            | Err(_)
    );
    let observed = if failed {
        http.failure.or(http.latest)
    } else {
        http.latest
    };
    log_record(
        "outbox_result",
        command,
        Some((result_kind, outcome_kind)),
        observed.as_ref().map(|observation| observation.status),
        &message,
        observed
            .as_ref()
            .and_then(|observation| observation.request_id.as_deref()),
        secret,
        seq,
    );
}

#[allow(clippy::too_many_arguments)]
fn log_record(
    event: &str,
    command: &Command,
    result: Option<(&str, Option<&str>)>,
    http_status: Option<u16>,
    message: &str,
    request_id: Option<&str>,
    secret: &str,
    seq: Seq,
) {
    let (result_kind, outcome_kind) = result.unwrap_or(("", None));
    let synthetic = command.id >= SYNTHETIC_COMMAND_ID_BASE;
    let event = if event == "outbox_result" && synthetic {
        "poll_result"
    } else {
        event
    };
    let value = serde_json::json!({
        "event": event,
        "command_id": command.id,
        "command_kind": command.action.kind(),
        "synthetic": synthetic,
        "seq": seq,
        "pr": command.pr,
        "generation": command.generation,
        "result": result_kind,
        "outcome": outcome_kind,
        "http_status": http_status,
        "message": sanitize_detail_with_secret(message, Some(secret)),
        "x_github_request_id": request_id,
    });
    if let Ok(line) = serde_json::to_string(&value) {
        emit_log(line);
    }
}

fn outcome_kind(outcome: &CommandOutcome) -> &'static str {
    match outcome {
        CommandOutcome::CandidateCreated { .. } => "candidate_created",
        CommandOutcome::CandidateCreatedOnBranch { .. } => "candidate_created_on_branch",
        CommandOutcome::PullRequestHeadReusable { .. } => "pull_request_head_reusable",
        CommandOutcome::PullRequestHeadReuseUnavailable => "pull_request_head_reuse_unavailable",
        CommandOutcome::CandidateCreationFailed { .. } => "candidate_creation_failed",
        CommandOutcome::WorkflowPermissionRefused { .. } => "workflow_permission_refused",
        CommandOutcome::CandidateCleaned => "candidate_cleaned",
        CommandOutcome::PullRequestMerged { .. } => "pull_request_merged",
        CommandOutcome::PostMergeMismatch { .. } => "post_merge_mismatch",
        CommandOutcome::RevalidateChecks => "revalidate_checks",
        CommandOutcome::SquashRefused { .. } => "squash_refused",
        CommandOutcome::Completed => "completed",
        CommandOutcome::Failed { .. } => "failed",
    }
}

fn outcome_message(outcome: &CommandOutcome) -> String {
    match outcome {
        CommandOutcome::CandidateCreated { .. } => "candidate created".into(),
        CommandOutcome::CandidateCreatedOnBranch { branch, .. } => {
            format!("candidate created on recovery branch {branch}")
        }
        CommandOutcome::PullRequestHeadReusable { head_sha, .. } => {
            format!("pull request head {head_sha} can reuse its checks")
        }
        CommandOutcome::PullRequestHeadReuseUnavailable => {
            "pull request head reuse was not proven".into()
        }
        CommandOutcome::CandidateCreationFailed { message, .. } => message.clone(),
        CommandOutcome::WorkflowPermissionRefused { evidence, .. } => {
            format!(
                "workflow permission refused for {} (behind_by {:?})",
                evidence.refused_path, evidence.behind_by
            )
        }
        CommandOutcome::CandidateCleaned => "candidate cleaned".into(),
        CommandOutcome::PullRequestMerged { merge_sha, .. } => {
            format!("pull request merged as {merge_sha}")
        }
        CommandOutcome::PostMergeMismatch { message } => message.clone(),
        CommandOutcome::RevalidateChecks => "revalidate checks".into(),
        CommandOutcome::SquashRefused { message, .. } => message.clone(),
        CommandOutcome::Completed => "completed".into(),
        CommandOutcome::Failed { kind, message } => match kind {
            FailureKind::MergeConflict => format!("conflict: {message}"),
            FailureKind::Stale => format!("stale: {message}"),
            FailureKind::Other => message.clone(),
        },
    }
}

fn event_kind(event: &Event) -> &'static str {
    match event {
        Event::PullRequestObserved(_) => "pull_request_observed",
        Event::PullRequestObservedFrom(_, _) => "pull_request_observed_from",
        Event::ChecksObserved(_) => "checks_observed",
        Event::MergeReadinessObserved(_) => "merge_readiness_observed",
        Event::CommandSettled(_) => "command_settled",
        Event::Timer { .. } => "timer",
        Event::ResumeQueue => "resume_queue",
        Event::ManualPause(_) => "manual_pause",
        Event::ManualResume(_) => "manual_resume",
        Event::Freeze(_) => "freeze",
        Event::Unfreeze(_) => "unfreeze",
    }
}

/// Authoritative merge commit object placement. The core reconciles exactly
/// the values returned here.
fn merged_outcome(merge_sha: Sha, commit: &GitCommit) -> CommandOutcome {
    let parent_sha = if commit.parents.len() == 1 {
        commit.parents[0].sha.clone()
    } else {
        // The core compares one parent SHA. Reporting a mismatch makes a
        // multi-parent or parentless merge pause the queue instead of passing.
        String::new()
    };
    CommandOutcome::PullRequestMerged {
        merge_sha,
        parent_sha,
        tree_sha: commit.tree.sha.clone(),
    }
}

fn settle_failed(kind: FailureKind, message: String) -> CommandExecution {
    CommandExecution::Settle(CommandOutcome::Failed { kind, message })
}

/// Candidate-creation failure that names the ref this attempt owns.
///
/// `branch: None` means the deterministic ref was never proven to belong to
/// this runtime, so the core must dequeue without emitting a cleanup/delete.
fn settle_create_failed(
    kind: FailureKind,
    message: String,
    branch: Option<String>,
) -> CommandExecution {
    CommandExecution::Settle(CommandOutcome::CandidateCreationFailed {
        kind,
        message,
        branch,
    })
}

/// Revoke ownership and exact replay evidence for a ref confirmed missing.
fn revoke_missing_candidate(
    context: &mut SessionContext,
    command: &Command,
    deterministic: &str,
    branch: &str,
) -> bool {
    let owned = context
        .recovery_branches
        .get(deterministic)
        .is_some_and(|alias| alias == branch);
    if owned {
        context.recovery_branches.remove(deterministic);
    }
    let mut had_evidence = false;
    if let Some(intent) = context
        .branches
        .get_mut(branch)
        .filter(|intent| intent.pr == command.pr && intent.generation == command.generation)
    {
        let sha = intent.candidate_sha.take();
        let tree = intent.candidate_tree_sha.take();
        had_evidence = sha.is_some() || tree.is_some();
    }
    owned || had_evidence
}

fn retry_missing_candidate(branch: &str) -> CommandExecution {
    CommandExecution::Retry(format!(
        "candidate ref `{branch}` is missing; prior ownership was revoked"
    ))
}

/// Retire local evidence after cleanup or a terminal refusal with no owned ref.
///
/// Removing the deterministic intent lets the next generation record its own
/// create intent. Evidence for other generations and PRs is left untouched.
fn retire_candidate_generation(context: &mut SessionContext, command: &Command, branch: &str) {
    let deterministic = candidate_branch(command.pr);
    let same_generation =
        |intent: &BranchIntent| intent.pr == command.pr && intent.generation == command.generation;
    if context
        .recovery_branches
        .get(&deterministic)
        .is_some_and(|alias| {
            context.branches.get(alias).map_or_else(
                || {
                    alias == branch
                        || context
                            .branches
                            .get(&deterministic)
                            .is_some_and(same_generation)
                },
                same_generation,
            )
        })
    {
        context.recovery_branches.remove(&deterministic);
    }
    context
        .branches
        .retain(|_, intent| !same_generation(intent));
    context
        .merges
        .retain(|_, intent| intent.pr != command.pr || intent.generation != command.generation);
    context
        .squash_refusals
        .remove(&refusal_key(command.pr, command.generation));
}

/// Deterministic check-run external ID for one exact queue attempt.
///
/// The queue generation is part of the identity so a genuine requeue creates a
/// fresh check run even when the pull request head is unchanged. A stale or
/// revoked gate can therefore only ever update the attempt that produced it.
pub fn check_external_id(
    app_id: u64,
    pr: PrNumber,
    generation: Generation,
    head_sha: &str,
) -> String {
    format!("mergespan:{app_id}:{pr}:{generation}:{head_sha}")
}

/// Pre-attempt external ID used by checkpoints written before generation
/// fencing. Kept only to adopt an in-flight legacy merge's exact gate run.
pub fn legacy_check_external_id(app_id: u64, pr: PrNumber, head_sha: &str) -> String {
    format!("mergespan:{app_id}:{pr}:{head_sha}")
}

fn exact_check_run(run: &CheckRun, id: u64, identity: &CheckRunIdentity) -> bool {
    id != 0
        && run.id == id
        && run.name == identity.name
        && run.head_sha == identity.head_sha
        && run.external_id == identity.external_id
        && run
            .app
            .as_ref()
            .is_some_and(|app| app.id == identity.app_id)
}

/// Parse either check-run external ID shape for cache compaction.
pub(crate) fn parse_check_external_id_for_compaction(
    id: &str,
) -> Option<(PrNumber, Option<Generation>, &str)> {
    parse_check_external_id(id)
}

/// Parse either check-run external ID shape.
///
/// Returns `(pr, generation, head_sha)`, where `generation` is `None` for the
/// legacy shape. Any other shape is not a MergeSpan identity.
fn parse_check_external_id(id: &str) -> Option<(PrNumber, Option<Generation>, &str)> {
    let mut parts = id.split(':');
    if parts.next()? != "mergespan" {
        return None;
    }
    let _app_id = parts.next()?.parse::<u64>().ok()?;
    let pr = parts.next()?.parse::<PrNumber>().ok()?;
    let rest: Vec<&str> = parts.collect();
    match rest.as_slice() {
        [head] => Some((pr, None, *head)),
        [generation, head] => Some((pr, Some(generation.parse::<Generation>().ok()?), *head)),
        _ => None,
    }
}

/// Deterministic invisible marker for an automatic notification body.
pub fn comment_marker(app_id: u64, pr: PrNumber, body: &str) -> String {
    format!(
        "<!-- mergespan:{app_id}:{pr}:{:016x} -->",
        fnv1a64(body.as_bytes())
    )
}

/// Deterministic invisible marker for a reply to one issue comment.
///
/// The trigger comment id is part of the marker so two identical replies to
/// different commands both send, while a retry or redelivery of the same
/// command finds its reply and does not post again. Automatic notifications
/// keep [`comment_marker`] semantics.
pub fn comment_reply_marker(app_id: u64, pr: PrNumber, comment_id: u64, body: &str) -> String {
    format!(
        "<!-- mergespan:{app_id}:{pr}:reply:{comment_id}:{:016x} -->",
        fnv1a64(body.as_bytes())
    )
}

/// True when the body carries exactly one strict, core-parsed v1 marker.
///
/// The core owns the schema (`parse_status_marker` is strict and rejects
/// unknown fields). The runtime only requires that exactly one marker family
/// occurs, so it can never edit a comment it could not re-find and fence.
fn status_marker_is_well_formed(body: &str) -> bool {
    let mut occurrences = body.match_indices(STATUS_COMMENT_MARKER_PREFIX);
    let Some((start, _)) = occurrences.next() else {
        return false;
    };
    if occurrences.next().is_some() {
        return false;
    }
    let rest = &body[start..];
    rest.contains(STATUS_COMMENT_MARKER_SUFFIX) && parse_status_marker(body).is_some()
}

fn marked_comment(body: &str, marker: &str) -> String {
    if body.contains(marker) {
        body.to_owned()
    } else {
        format!("{body}\n\n{marker}")
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn desired_check_run(
    name: &str,
    head_sha: &str,
    external_id: &str,
    state: &CheckState,
    summary: &str,
    title: Option<&str>,
    details_url: Option<&str>,
) -> Result<CreateCheckRun, QueueError> {
    let (status, conclusion, state_title) = match state {
        CheckState::Queued { .. } => (GitHubCheckStatus::Queued, None, "Queued"),
        CheckState::Validating => (GitHubCheckStatus::InProgress, None, "Validating"),
        CheckState::Success => (
            GitHubCheckStatus::Completed,
            Some(GitHubConclusion::Success),
            "Success",
        ),
        CheckState::Failure => (
            GitHubCheckStatus::Completed,
            Some(GitHubConclusion::Failure),
            "Failure",
        ),
    };
    let body = CreateCheckRun {
        name: name.to_owned(),
        head_sha: head_sha.to_owned(),
        details_url: details_url.map(str::to_owned),
        external_id: Some(external_id.to_owned()),
        status,
        started_at: None,
        conclusion,
        output: Some(CheckRunOutput {
            // The core-rendered one-line title wins so the check line cannot
            // drift from the status comment heading; the state label is the
            // fallback for legacy commands and internal gate transitions.
            title: title.unwrap_or(state_title).to_owned(),
            summary: summary.to_owned(),
            text: None,
        }),
    };
    body.validate()?;
    Ok(body)
}

fn map_failed_conclusion(conclusion: Option<GitHubConclusion>) -> CoreConclusion {
    match conclusion {
        Some(
            GitHubConclusion::Failure
            | GitHubConclusion::Cancelled
            | GitHubConclusion::TimedOut
            | GitHubConclusion::ActionRequired
            | GitHubConclusion::Stale
            | GitHubConclusion::StartupFailure
            | GitHubConclusion::Neutral
            | GitHubConclusion::Skipped
            | GitHubConclusion::Unknown,
        )
        | None => CoreConclusion::Failure,
        Some(GitHubConclusion::Success) => CoreConclusion::Success,
    }
}

/// Latest *completed* Actions run for `name` on exactly `base_sha`, ordered by
/// actual completion time.
///
/// The API request uses `filter=all`, so a completed run cannot
/// be hidden by a newer queued/in-progress attempt. We deliberately do not use
/// `started_at` or GitHub's `filter=latest`: the comment evidence must reflect
/// which completed run finished last. A completed run without `completed_at`,
/// or several runs at the same completion instant with different conclusions,
/// is ambiguous and returns `None` (legacy comment). Only an exact `failure`
/// conclusion is evidence; success, neutral, cancelled, skipped, timed out,
/// action_required, stale, startup_failure, or unknown all return `None`.
fn latest_completed_failure(
    runs: &[CheckRun],
    name: &str,
    base_sha: &str,
) -> Option<BaseCheckFailure> {
    let mut latest_at: Option<&str> = None;
    let mut latest: Vec<&CheckRun> = Vec::new();
    for run in runs.iter().filter(|run| {
        run.name == name
            && run.head_sha == base_sha
            && run.app.as_ref().map(|app| app.id) == Some(GITHUB_ACTIONS_APP_ID)
            && run.status == GitHubCheckStatus::Completed
    }) {
        let Some(completed_at) = run
            .completed_at
            .as_deref()
            .filter(|value| !value.is_empty())
        else {
            // A completed run without a completion timestamp cannot be
            // ordered. Never fall back to started_at for evidence.
            return None;
        };
        // GitHub REST timestamps are UTC `YYYY-MM-DDTHH:MM:SSZ`, which sort chronologically.
        match latest_at {
            None => {
                latest_at = Some(completed_at);
                latest = vec![run];
            }
            Some(current) if completed_at > current => {
                latest_at = Some(completed_at);
                latest = vec![run];
            }
            Some(current) if completed_at == current => latest.push(run),
            Some(_) => {}
        }
    }
    let first = *latest.first()?;
    if latest.iter().any(|run| run.conclusion != first.conclusion) {
        // Same completion instant but different results: do not pick one.
        return None;
    }
    if first.conclusion != Some(GitHubConclusion::Failure) {
        return None;
    }
    let run = latest.into_iter().max_by_key(|run| run.id)?;
    Some(BaseCheckFailure {
        name: name.to_owned(),
        base_sha: base_sha.to_owned(),
        details_url: run.details_url.clone(),
    })
}

/// True merge parents are exactly A and B. Order is not relied on; both must
/// be present and there must be exactly two.
fn verified_candidate(commit: &GitCommit, base_sha: &str, head_sha: &str) -> Option<Sha> {
    if commit.parents.len() != 2 {
        return None;
    }
    let parents: BTreeSet<&str> = commit
        .parents
        .iter()
        .map(|parent| parent.sha.as_str())
        .collect();
    if parents.len() != 2 || !parents.contains(base_sha) || !parents.contains(head_sha) {
        return None;
    }
    if base_sha == head_sha || !is_commit_sha(&commit.tree.sha) {
        return None;
    }
    Some(commit.tree.sha.clone())
}

fn map_pull_request(
    pull: PullRequest,
    base_sha: Sha,
    seq: Seq,
    head_actor: HeadActor,
) -> Result<PullRequestObservation, QueueError> {
    Ok(map_pull_request_read(pull, base_sha, seq, head_actor)?.observation)
}

fn map_pull_request_read(
    pull: PullRequest,
    base_sha: Sha,
    seq: Seq,
    head_actor: HeadActor,
) -> Result<PullRequestRead, QueueError> {
    if pull.number == 0 {
        return Err(QueueError::Invalid("pull request number is zero".into()));
    }
    let title = pull.title.clone();
    let author = pull.user.as_ref().map(|user| user.login.clone());
    let state = if pull.merged || pull.merged_at.is_some() {
        PrState::Merged
    } else {
        match pull.state.as_str() {
            "open" => PrState::Open,
            "closed" => PrState::Closed,
            other => {
                return Err(QueueError::Invalid(format!(
                    "unsupported pull request state `{other}`"
                )));
            }
        }
    };
    if !is_commit_sha(&pull.head.sha) {
        return Err(QueueError::Invalid(
            "pull request head is not a commit SHA".into(),
        ));
    }
    let base_repo_full_name = pull
        .base
        .repo
        .as_ref()
        .map(|repo| repo.full_name.clone())
        .unwrap_or_default();
    let head_repo_full_name = pull
        .head
        .repo
        .as_ref()
        .map(|repo| repo.full_name.clone())
        .unwrap_or_default();
    let labels = pull
        .labels
        .into_iter()
        .map(|label| label.name)
        .collect::<BTreeSet<_>>();
    Ok(PullRequestRead {
        observation: PullRequestObservation {
            number: pull.number,
            state,
            draft: pull.draft,
            base_ref: pull.base.ref_name,
            base_repo_full_name,
            head_repo_full_name,
            head_sha: pull.head.sha,
            base_sha,
            labels,
            head_actor,
            seq,
        },
        title,
        author,
    })
}

async fn load_config_at<T: Transport, S: Signer>(
    api: &GitHubApi<T, S>,
    repo: &mergespan_github::model::Repo,
    commit: &str,
    default_base: &str,
    auth: &Auth,
) -> Result<Config, QueueError> {
    ensure_commit_sha(commit, "configuration commit")?;
    let bytes = match api
        .get_file_bytes(repo, MERGESPAN_CONFIG_PATH, Some(commit), auth)
        .await
    {
        Ok(bytes) => bytes,
        Err(error) if error.is_not_found() => return Err(QueueError::ConfigMissing),
        Err(error) => return Err(error.into()),
    };
    let source = String::from_utf8(bytes)
        .map_err(|_| QueueError::Invalid("mergespan.toml is not valid UTF-8".into()))?;
    Ok(Config::from_toml_with_default_base(&source, default_base)?)
}

/// Resolve the configuration that actually governs `commit`.
///
/// The file is authoritative whenever it exists. Branch rules are consulted
/// only after a confirmed 404 for the exact commit. Inference failures are
/// reported as [`QueueError::ConfigInference`]; they never become an empty or
/// guessed configuration. An omitted TOML `base` resolves to `default_base`,
/// the actual default branch the session is bound to; inference uses it too.
async fn load_effective_config_at<T: Transport, S: Signer>(
    api: &GitHubApi<T, S>,
    repo: &mergespan_github::model::Repo,
    base_ref: &str,
    commit: &str,
    default_base: &str,
    auth: &Auth,
) -> Result<(Config, ConfigSource), QueueError> {
    match load_config_at(api, repo, commit, default_base, auth).await {
        Ok(config) => Ok((config, ConfigSource::File)),
        Err(QueueError::ConfigMissing) => {
            // The contents route's 404 alone is ambiguous: the commit may be
            // unresolved or invisible. Walk the exact commit's trees before
            // treating the file as absent.
            match api
                .prove_path_absent_at_commit(repo, commit, &[".github", "mergespan.toml"], auth)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    return Err(QueueError::ConfigInference(
                        "the configuration path exists but is not a regular file".into(),
                    ));
                }
                Err(error)
                    if is_transient(&error)
                        && !matches!(
                            error,
                            GitHubError::Incomplete(_)
                                | GitHubError::Serialization(_)
                                | GitHubError::UnexpectedResponse(_)
                        ) =>
                {
                    return Err(error.into());
                }
                Err(error) => {
                    return Err(QueueError::ConfigInferenceAmbiguous(format!(
                        "the exact commit tree did not prove the file absent: {}",
                        github_status_reason(&error)
                    )));
                }
            }
            let rules = match api.list_branch_rules(repo, base_ref, auth).await {
                Ok(rules) => rules,
                // Infrastructure failures keep their normal retry/backoff
                // classification. A failed rules read isn't evidence of an
                // empty or unusable ruleset, even after proving file absence.
                Err(error)
                    if is_transient(&error)
                        && !matches!(
                            error,
                            GitHubError::Incomplete(_)
                                | GitHubError::Serialization(_)
                                | GitHubError::UnexpectedResponse(_)
                        ) =>
                {
                    return Err(error.into());
                }
                Err(error) => {
                    return Err(QueueError::ConfigInferenceAmbiguous(format!(
                        "branch rules could not be read: {}",
                        github_status_reason(&error)
                    )));
                }
            };
            let required_checks =
                infer_required_checks(&rules, CHECK_NAME).map_err(|error| match error {
                    RequiredChecksInferenceError::Invalid(message) => {
                        QueueError::ConfigInferenceAmbiguous(message)
                    }
                    _ => QueueError::ConfigInference(error.to_string()),
                })?;
            let config = Config::inferred(base_ref, required_checks);
            config.validate()?;
            Ok((config, ConfigSource::Inferred))
        }
        Err(error) => Err(error),
    }
}

fn github_status_reason(error: &GitHubError) -> String {
    match error.status() {
        Some(status) => format!("HTTP {status}"),
        None => error.to_string(),
    }
}

async fn fetch_pull_request<T: Transport, S: Signer>(
    api: &GitHubApi<T, S>,
    repo: &mergespan_github::model::Repo,
    number: PrNumber,
    auth: &Auth,
) -> Result<PullRequest, QueueError> {
    if number == 0 {
        return Err(QueueError::Invalid("pull request number is zero".into()));
    }
    Ok(api
        .send::<PullRequest>(endpoints::get_pull_request(repo, number)?, auth)
        .await?
        .body)
}

async fn fetch_branch_head<T: Transport, S: Signer>(
    api: &GitHubApi<T, S>,
    repo: &mergespan_github::model::Repo,
    branch: &str,
    auth: &Auth,
) -> Result<Option<Sha>, QueueError> {
    match api
        .send::<Branch>(endpoints::get_branch(repo, branch)?, auth)
        .await
    {
        Ok(response) => {
            let sha = response.body.commit.sha;
            ensure_commit_sha(&sha, "branch head")?;
            Ok(Some(sha))
        }
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn fetch_commit<T: Transport, S: Signer>(
    api: &GitHubApi<T, S>,
    repo: &mergespan_github::model::Repo,
    sha: &str,
    auth: &Auth,
) -> Result<GitCommit, QueueError> {
    ensure_commit_sha(sha, "commit sha")?;
    let commit = api
        .send::<GitCommit>(endpoints::get_git_commit(repo, sha)?, auth)
        .await?
        .body;
    if commit.sha != sha {
        return Err(QueueError::Invalid(
            "GitHub returned a different commit than requested".into(),
        ));
    }
    Ok(commit)
}

fn ensure_candidate_branch(pr: PrNumber, branch: &str) -> Result<(), QueueError> {
    if pr == 0 {
        return Err(QueueError::Invalid("pull request number is zero".into()));
    }
    if !is_candidate_branch(pr, branch) {
        return Err(QueueError::Invalid(format!(
            "branch `{branch}` is not a candidate branch for PR #{pr}"
        )));
    }
    Ok(())
}

fn ensure_commit_sha(value: &str, field: &str) -> Result<(), QueueError> {
    if !is_commit_sha(value) {
        return Err(QueueError::Invalid(format!("{field} is not a commit SHA")));
    }
    Ok(())
}

/// Longest Git object ID: SHA-256 repositories use 64 hex characters, SHA-1
/// repositories 40. Search prefixes may be any length up to this.
pub const MAX_COMMIT_SHA_LEN: usize = 64;

/// Whether `value` is a full SHA-1 (40) or SHA-256 (64) hex commit ID.
pub(crate) fn is_commit_sha(value: &str) -> bool {
    matches!(value.len(), 40 | MAX_COMMIT_SHA_LEN)
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn is_transient_queue(error: &QueueError) -> bool {
    match error {
        QueueError::GitHub(error) => is_transient(error),
        QueueError::Config(_)
        | QueueError::ConfigMissing
        | QueueError::ConfigInference(_)
        | QueueError::ConfigInferenceAmbiguous(_)
        | QueueError::ConfigMismatch { .. }
        | QueueError::Invalid(_)
        | QueueError::Ambiguous(_) => false,
    }
}

fn is_transient(error: &GitHubError) -> bool {
    match error {
        GitHubError::Transport(_)
        | GitHubError::RedirectRefused { .. }
        | GitHubError::Signing(_)
        | GitHubError::Incomplete(_)
        | GitHubError::Serialization(_)
        | GitHubError::UnexpectedResponse(_) => true,
        GitHubError::Api(error) => error.status >= 500 || error.is_rate_limited(),
        GitHubError::InvalidRequest(_)
        | GitHubError::Ambiguous(_)
        | GitHubError::MergeNotPerformed(_) => false,
    }
}

fn merge_failure_kind(error: &GitHubError) -> FailureKind {
    // A 409 means the guarded head/base changed, not that the tree conflicts.
    // 405/422 squash refusals are classified from a fresh mergeability read in
    // `classify_squash_refusal`; they must never become a conflict by status.
    if error.is_conflict() {
        FailureKind::Stale
    } else {
        FailureKind::Other
    }
}

/// GitHub's documented first comparison page. A full page is treated as capped
/// even when it happens to contain exactly this many files.
const COMPARE_FILE_CAP: usize = 300;

/// Whole wall-clock budget for all advisory compare reads after a recognized
/// refusal. The refusal already settles the command; a slow diagnostic must
/// never delay ref cleanup, label removal, the failure check or the comment.
const WORKFLOW_EVIDENCE_DEADLINE_MS: u64 = 3_000;

const WORKFLOW_REFUSAL_RULE: &str = "Repository rule violations found";
const WORKFLOW_REFUSAL_PREFIX: &str =
    "refusing to allow a GitHub App to create or update workflow ";
const WORKFLOW_REFUSAL_SUFFIX: &str = " without workflows permission";

/// Recognize only the candidate-merges refusal for the App's workflows
/// permission. Any other 409, including a plain merge conflict, returns `None`
/// and keeps the existing conflict classification and text. The raw GitHub
/// message is deliberately not returned: publications render only the
/// structured refusal and the validated path.
fn workflow_permission_refusal(error: &GitHubError) -> Option<String> {
    if !error.is_conflict() {
        return None;
    }
    let GitHubError::Api(api) = error else {
        return None;
    };
    let message = api.message.as_str();
    if !message.contains(WORKFLOW_REFUSAL_RULE) {
        return None;
    }
    let start = message.find(WORKFLOW_REFUSAL_PREFIX)? + WORKFLOW_REFUSAL_PREFIX.len();
    let rest = message.get(start..)?;
    let end = rest.find(WORKFLOW_REFUSAL_SUFFIX)?;
    let path = rest
        .get(..end)?
        .trim()
        .trim_matches(|character| matches!(character, '`' | '\'' | '"'));
    is_workflow_file_path(path).then(|| path.to_owned())
}

/// A workflow file directly under `.github/workflows/`.
fn is_workflow_file_path(path: &str) -> bool {
    let Some(name) = path.strip_prefix(".github/workflows/") else {
        return false;
    };
    !name.is_empty()
        && !name.contains('/')
        && ((name.ends_with(".yml") && name.len() > 4)
            || (name.ends_with(".yaml") && name.len() > 5))
        && !name.chars().any(char::is_control)
}

/// Workflow paths from a complete first-page comparison.
///
/// `None` means the `files` field was absent or the page was capped, so the
/// list cannot prove that no other workflow path changed.
fn complete_comparison_workflow_paths(comparison: &CommitComparison) -> Option<BTreeSet<String>> {
    let files = comparison.files.as_ref()?;
    if files.len() >= COMPARE_FILE_CAP {
        return None;
    }
    let mut paths = BTreeSet::new();
    for file in files {
        for path in std::iter::once(&file.filename).chain(file.previous_filename.iter()) {
            if is_workflow_file_path(path) {
                paths.insert(path.clone());
            }
        }
    }
    Some(paths)
}

/// Best-effort comparison facts for a recognized refusal.
///
/// Every failure keeps the refusal classification: a failed, rate-limited or
/// timed-out compare only leaves `behind_by` or `overlap` unknown, and never
/// turns the refusal into a text conflict or a fabricated overlap. The whole
/// read is bounded by [`WORKFLOW_EVIDENCE_DEADLINE_MS`] and each request is
/// marked observe-only, so a stalled Worker `fetch` or a 429 cannot delay the
/// queued cleanup, label removal, failure check or comment.
async fn workflow_permission_evidence<T, S>(
    api: &GitHubApi<T, S>,
    repo: &mergespan_github::model::Repo,
    base_sha: &str,
    head_sha: &str,
    refused_path: &str,
    auth: &Auth,
) -> WorkflowPermissionEvidence
where
    T: Transport,
    S: Signer,
{
    let mut evidence = WorkflowPermissionEvidence {
        refused_path: refused_path.to_owned(),
        behind_by: None,
        overlap: WorkflowOverlap::Unknown,
        overlapping_workflows: Vec::new(),
    };

    let Some(now) = now_ms() else {
        return evidence;
    };
    let deadline = now.saturating_add(WORKFLOW_EVIDENCE_DEADLINE_MS);

    let Some(comparison) = advisory_compare(api, repo, base_sha, head_sha, deadline, auth).await
    else {
        return evidence;
    };
    if comparison.base_commit.sha != base_sha {
        return evidence;
    }
    let behind_by = match comparison.status.as_str() {
        "diverged"
            if comparison.ahead_by > 0
                && comparison.behind_by > 0
                && comparison.merge_base_commit.sha != base_sha =>
        {
            comparison.behind_by
        }
        "behind"
            if comparison.ahead_by == 0
                && comparison.behind_by > 0
                && comparison.merge_base_commit.sha != base_sha =>
        {
            comparison.behind_by
        }
        "ahead"
            if comparison.ahead_by > 0
                && comparison.behind_by == 0
                && comparison.merge_base_commit.sha == base_sha =>
        {
            0
        }
        "identical" if comparison.ahead_by == 0 && comparison.behind_by == 0 => 0,
        _ => return evidence,
    };
    evidence.behind_by = Some(behind_by);
    if behind_by == 0 {
        return evidence;
    }

    let merge_base = comparison.merge_base_commit.sha.as_str();
    let head_paths = complete_comparison_workflow_paths(&comparison);
    let base_paths = if merge_base == base_sha {
        Some(BTreeSet::new())
    } else if !is_commit_sha(merge_base) {
        None
    } else {
        match advisory_compare(api, repo, merge_base, base_sha, deadline, auth).await {
            // The merge base must still be the common ancestor for both
            // changed-file lists to describe the same two sides. Any other
            // relationship leaves the overlap unknown.
            Some(base_comparison)
                if base_comparison.base_commit.sha == merge_base
                    && base_comparison.merge_base_commit.sha == merge_base
                    && base_comparison.behind_by == 0
                    && base_comparison.ahead_by > 0 =>
            {
                complete_comparison_workflow_paths(&base_comparison)
            }
            _ => None,
        }
    };
    let (Some(head_paths), Some(base_paths)) = (head_paths, base_paths) else {
        return evidence;
    };

    let overlap: BTreeSet<String> = head_paths.intersection(&base_paths).cloned().collect();
    evidence.overlap = if overlap.is_empty() {
        WorkflowOverlap::Disjoint
    } else {
        WorkflowOverlap::Confirmed
    };
    evidence.overlapping_workflows = overlap.into_iter().collect();
    evidence
}

/// One observe-only comparison bounded by the remaining whole-read budget.
async fn advisory_compare<T, S>(
    api: &GitHubApi<T, S>,
    repo: &mergespan_github::model::Repo,
    base_sha: &str,
    head_sha: &str,
    deadline_ms: u64,
    auth: &Auth,
) -> Option<CommitComparison>
where
    T: Transport,
    S: Signer,
{
    let now = now_ms()?;
    let remaining = deadline_ms.checked_sub(now).filter(|&ms| ms > 0)?;
    api.compare_commits_advisory(repo, base_sha, head_sha, remaining, auth)
        .await
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::coordinator::{WebhookHint, Work, WorkResult};
    use crate::platform::{set_test_now, take_test_logs};
    use mergespan_github::api::{Method, TransportRequest, TransportResponse};
    use mergespan_github::error::{ApiError, ApiErrorKind, SignerError, TransportError};
    use mergespan_github::model::GitShaRef;

    struct UnmergedTransport(std::cell::RefCell<Vec<Method>>);

    impl Transport for UnmergedTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.0.borrow_mut().push(request.method);
            let body = match request.method {
                Method::Get => serde_json::json!({"number": 7, "state": "open", "merged": false,
                    "head": {"sha": "b".repeat(40), "ref": "topic"}, "base": {"sha": "a".repeat(40), "ref": "main"} }),
                Method::Patch => {
                    assert!(request.url.ends_with("/check-runs/99"));
                    let body: serde_json::Value =
                        serde_json::from_slice(&request.body.unwrap()).unwrap();
                    assert_eq!(body["conclusion"], "failure");
                    serde_json::json!({"id": 99, "name": "mergespan", "status": "completed", "head_sha": "b".repeat(40) })
                }
                method => panic!("unexpected write during recovery: {method:?}"),
            };
            Ok(TransportResponse {
                status: 200,
                body: serde_json::to_vec(&body).unwrap(),
                headers: vec![],
            })
        }
    }

    struct NeverSign;

    impl Signer for NeverSign {
        async fn sign_rs256(&self, _: &[u8]) -> Result<Vec<u8>, SignerError> {
            panic!("not used")
        }
    }

    /// A merge fixture that needs a real RS256 signature for the App JWT used
    /// by `GET /app`. The bytes are synthetic; nothing verifies them.
    struct TestMergeSign;

    impl Signer for TestMergeSign {
        async fn sign_rs256(&self, _: &[u8]) -> Result<Vec<u8>, SignerError> {
            Ok(vec![0x5a; 256])
        }
    }

    fn run_ready<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("test transport yielded"),
        }
    }

    struct LabelTransport {
        responses: std::cell::RefCell<std::collections::VecDeque<TransportResponse>>,
        requests: std::cell::RefCell<Vec<TransportRequest>>,
    }

    impl LabelTransport {
        fn new(responses: Vec<TransportResponse>) -> Self {
            Self {
                responses: std::cell::RefCell::new(responses.into()),
                requests: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl Transport for LabelTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.requests.borrow_mut().push(request);
            Ok(self
                .responses
                .borrow_mut()
                .pop_front()
                .expect("unexpected add-label request"))
        }
    }

    fn label_session(transport: LabelTransport) -> QueueSession<LabelTransport, NeverSign> {
        label_session_with_config(transport, "required_checks=['ci']\nsame_repo_only=true")
    }

    fn label_session_with_config(
        transport: LabelTransport,
        config: &str,
    ) -> QueueSession<LabelTransport, NeverSign> {
        QueueSession::new(
            GitHubApi::new(transport, NeverSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            Config::from_toml(config).unwrap(),
        )
        .unwrap()
    }

    fn fork_label_response() -> TransportResponse {
        let mut fork = pull_response("open", false, "main", vec![]);
        let mut body: serde_json::Value = serde_json::from_slice(&fork.body).unwrap();
        body["head"]["repo"]["full_name"] = "someone/demo".into();
        fork.body = serde_json::to_vec(&body).unwrap();
        fork
    }

    fn pull_response(state: &str, draft: bool, base: &str, labels: Vec<&str>) -> TransportResponse {
        let body = serde_json::json!({
            "number": 7,
            "state": state,
            "draft": draft,
            "merged": false,
            "labels": labels.into_iter().map(|name| serde_json::json!({"name": name})).collect::<Vec<_>>(),
            "head": {"sha": "b".repeat(40), "ref": "topic", "repo": {"id": 1, "full_name": "acme/demo"}},
            "base": {"sha": "a".repeat(40), "ref": base, "repo": {"id": 1, "full_name": "acme/demo"}}
        });
        TransportResponse {
            status: 200,
            body: serde_json::to_vec(&body).unwrap(),
            headers: vec![],
        }
    }

    fn empty_response(status: u16) -> TransportResponse {
        TransportResponse {
            status,
            body: vec![],
            headers: vec![],
        }
    }

    #[test]
    fn add_label_requires_an_open_ready_pull_request_and_honors_existing_labels() {
        let auth = Auth::installation_token("test-only");

        let closed = label_session(LabelTransport::new(vec![pull_response(
            "closed",
            false,
            "main",
            vec![],
        )]));
        assert!(matches!(
            run_ready(closed.add_labels(&auth, 7, &["queue"], false)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Failed {
                kind: FailureKind::Stale,
                ..
            })
        ));
        assert_eq!(closed.api.transport().requests.borrow().len(), 1);

        let missing = label_session(LabelTransport::new(vec![TransportResponse {
            status: 404,
            body: serde_json::to_vec(&serde_json::json!({"message": "Not Found"})).unwrap(),
            headers: vec![],
        }]));
        assert!(matches!(
            run_ready(missing.add_labels(&auth, 7, &["queue"], false)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Failed {
                kind: FailureKind::Stale,
                ..
            })
        ));
        assert_eq!(missing.api.transport().requests.borrow().len(), 1);

        let draft = label_session(LabelTransport::new(vec![pull_response(
            "open",
            true,
            "main",
            vec![],
        )]));
        assert!(matches!(
            run_ready(draft.add_labels(&auth, 7, &["queue"], false)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Failed {
                kind: FailureKind::Stale,
                ..
            })
        ));
        assert_eq!(draft.api.transport().requests.borrow().len(), 1);

        let off_base = label_session(LabelTransport::new(vec![pull_response(
            "open",
            false,
            "release",
            vec![],
        )]));
        assert!(matches!(
            run_ready(off_base.add_labels(&auth, 7, &["queue"], false)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Failed {
                kind: FailureKind::Stale,
                ..
            })
        ));
        assert_eq!(off_base.api.transport().requests.borrow().len(), 1);

        let existing = label_session(LabelTransport::new(vec![pull_response(
            "open",
            false,
            "main",
            vec!["queue"],
        )]));
        assert_eq!(
            run_ready(existing.add_labels(&auth, 7, &["queue"], false)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        assert_eq!(
            existing.api.transport().requests.borrow()[0].method,
            Method::Get
        );
        assert_eq!(existing.api.transport().requests.borrow().len(), 1);

        let valid = label_session(LabelTransport::new(vec![
            pull_response("open", false, "main", vec![]),
            empty_response(201),
        ]));
        assert_eq!(
            run_ready(valid.add_labels(&auth, 7, &["queue"], false)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        let requests = valid.api.transport().requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, Method::Get);
        assert_eq!(requests[1].method, Method::Post);
    }

    #[test]
    fn dashboard_panel_add_rejects_a_fork_even_without_same_repo_only() {
        let auth = Auth::installation_token("test-only");
        for config in [
            "required_checks=['ci']",
            "required_checks=['ci']\nsame_repo_only=false",
        ] {
            let panel = Command {
                id: 1,
                pr: 7,
                generation: 0,
                action: Action::AddLabels {
                    labels: vec!["queue".into()],
                    panel_add: true,
                },
            };
            let session =
                label_session_with_config(LabelTransport::new(vec![fork_label_response()]), config);
            let mut context = SessionContext::default();
            session.record_intent(&panel, &mut context).unwrap();
            let outcome = run_ready(session.execute(&auth, &panel, 1, &mut context)).unwrap();
            assert!(
                matches!(
                    outcome,
                    CommandExecution::Settle(CommandOutcome::Failed {
                        kind: FailureKind::Stale,
                        ref message,
                    }) if message.contains("fork")
                ),
                "{config}: {outcome:?}"
            );
            let requests = session.api.transport().requests.borrow();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, Method::Get);

            // Comment/other bundled label intents keep their existing
            // configuration-driven behaviour.
            let generic = Command {
                id: 2,
                pr: 7,
                generation: 0,
                action: Action::AddLabels {
                    labels: vec!["queue".into()],
                    panel_add: false,
                },
            };
            let session = label_session_with_config(
                LabelTransport::new(vec![fork_label_response(), empty_response(201)]),
                config,
            );
            let mut context = SessionContext::default();
            session.record_intent(&generic, &mut context).unwrap();
            let outcome = run_ready(session.execute(&auth, &generic, 2, &mut context)).unwrap();
            assert_eq!(outcome, CommandExecution::Settle(CommandOutcome::Completed));
            let requests = session.api.transport().requests.borrow();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1].method, Method::Post);
        }
    }

    #[test]
    fn legacy_panel_add_checkpoint_recovers_without_posting_to_a_fork() {
        use crate::coordinator::{Coordinator, WorkOp, WorkResult, PANEL_ECHO_TTL_MS};
        use crate::panel::{PanelAction, PanelOutcome, PanelRequest, Permission};
        use mergespan_core::{EventDetail, EventKind, EventSource};

        let config = "required_checks=['ci']\nsame_repo_only=false";
        for (linked, expired, sending) in [
            (true, false, false),
            (false, false, true),
            (false, true, true),
        ] {
            let mut queue = Coordinator::new("o/r", Config::from_toml(config).unwrap(), None);
            assert!(matches!(
                queue.apply_panel_request(
                    100,
                    PanelRequest {
                        request_id: "legacy-add".into(),
                        action: PanelAction::Enqueue { urgent: true },
                        pr: Some(7),
                        actor: "alice".into(),
                        permission: Permission::Write,
                        acknowledged: false,
                    }
                ),
                PanelOutcome::Accepted(_)
            ));
            let id = queue.state().outbox.keys().next().unwrap().to_string();
            if sending {
                assert!(!queue.on_alarm(101).unwrap().recovery);
            }
            let mut old = serde_json::to_value(queue.state()).unwrap();
            old["outbox"][&id]["command"]["action"]["action"] = "add_labels".into();
            old["outbox"][&id]
                .as_object_mut()
                .unwrap()
                .remove("panel_add");
            if expired {
                old["pending_panel"] = serde_json::json!({});
            } else if !linked {
                let mut pending = old["pending_panel"]["7"]["urgent"].take();
                pending.as_object_mut().unwrap().remove("command_id");
                pending.as_object_mut().unwrap().remove("generation");
                old["pending_panel"]["7"] = pending;
            }

            let mut queue = Coordinator::decode(&old.to_string()).unwrap();
            let now = 100 + PANEL_ECHO_TTL_MS + 1;
            let work = queue.on_alarm(now).unwrap();
            assert_eq!(work.recovery, sending);
            let WorkOp::Command(command) = work.op else {
                panic!("expected label work")
            };
            assert_eq!(command.id.to_string(), id);
            let session = label_session_with_config(
                LabelTransport::new(vec![fork_label_response(), empty_response(201)]),
                config,
            );
            // A second restart after the echo's timeout must not lose attribution.
            let mut queue = Coordinator::decode(&queue.encode().unwrap()).unwrap();
            assert!(queue.state().pending_panel.is_empty());
            let outcome = run_ready(session.execute(
                &Auth::installation_token("test-only"),
                &command,
                work.seq,
                queue.session_mut(),
            ))
            .unwrap();
            assert!(
                matches!(&outcome, CommandExecution::Settle(CommandOutcome::Failed { kind: FailureKind::Stale, message }) if message.contains("fork"))
            );
            let requests = session.api.transport().requests.borrow();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, Method::Get);
            queue
                .apply_work(now, work.key, WorkResult::Command(Ok(outcome)))
                .unwrap();
            let events = queue.take_events();
            if expired {
                assert!(
                    events.is_empty(),
                    "an unlinked historical request is not proof: {events:?}"
                );
            } else {
                assert_eq!(events.len(), 1, "{events:?}");
                assert_eq!(events[0].kind, EventKind::CommandRequested);
                assert_eq!(events[0].source, EventSource::Panel);
                assert_eq!(events[0].actor.as_deref(), Some("alice"));
                assert_eq!(events[0].request_id.as_deref(), Some("legacy-add"));
                assert!(
                    matches!(&events[0].detail, EventDetail::CommandRequested { command, result, .. }
                    if command == "add_urgent" && result == "failed")
                );
            }
            assert!(queue.state().outbox.is_empty());
        }
    }

    #[test]
    fn removing_a_missing_label_is_idempotent_and_a_real_delete_is_reported() {
        let auth = Auth::installation_token("test-only");
        let missing = label_session(LabelTransport::new(vec![empty_response(404)]));
        assert_eq!(
            run_ready(missing.remove_label(&auth, 7, "queue")).unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        assert_eq!(missing.api.transport().requests.borrow().len(), 1);
        assert_eq!(
            missing.api.transport().requests.borrow()[0].method,
            Method::Delete
        );

        let present = label_session(LabelTransport::new(vec![empty_response(200)]));
        assert_eq!(
            run_ready(present.remove_label(&auth, 7, "urgent")).unwrap(),
            CommandExecution::LabelRemoved
        );
    }

    #[test]
    fn dashboard_add_urgent_posts_both_labels_once_only_for_an_eligible_pr() {
        let auth = Auth::installation_token("test-only");
        let command = Command {
            id: 1,
            pr: 7,
            generation: 0,
            action: Action::AddLabels {
                labels: vec!["queue".into(), "urgent".into()],
                panel_add: false,
            },
        };
        let execute = |responses: Vec<TransportResponse>| {
            let session = label_session(LabelTransport::new(responses));
            let mut context = SessionContext::default();
            session.record_intent(&command, &mut context).unwrap();
            let result = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
            (session, result)
        };
        let mut fork = pull_response("open", false, "main", vec!["queue"]);
        let mut fork_body: serde_json::Value = serde_json::from_slice(&fork.body).unwrap();
        fork_body["head"]["repo"]["full_name"] = "someone/demo".into();
        fork.body = serde_json::to_vec(&fork_body).unwrap();
        for pull in [
            empty_response(404), // picker no longer points at a PR
            pull_response("open", true, "main", vec!["queue"]),
            pull_response("open", false, "release", vec!["queue"]),
            fork,
        ] {
            let (session, outcome) = execute(vec![pull]);
            assert!(matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::Failed {
                    kind: FailureKind::Stale,
                    ..
                })
            ));
            let requests = session.api.transport().requests.borrow();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, Method::Get);
            assert!(requests[0].url.ends_with("/pulls/7"));
        }
        let (session, outcome) = execute(vec![pull_response(
            "open",
            false,
            "main",
            vec!["queue", "urgent"],
        )]);
        assert_eq!(outcome, CommandExecution::Settle(CommandOutcome::Completed));
        assert_eq!(session.api.transport().requests.borrow().len(), 1);
        for labels in [vec![], vec!["queue"]] {
            let (session, outcome) = execute(vec![
                pull_response("open", false, "main", labels),
                empty_response(201),
            ]);
            assert_eq!(outcome, CommandExecution::Settle(CommandOutcome::Completed));
            let requests = session.api.transport().requests.borrow();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].method, Method::Get);
            assert_eq!(requests[1].method, Method::Post);
            assert!(requests[1].url.ends_with("/issues/7/labels"));
            let body: serde_json::Value =
                serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
            assert_eq!(body, serde_json::json!({"labels": ["queue", "urgent"]}));
        }
    }

    #[derive(Default)]
    struct MergeFixture {
        attempt: u64,
        queued: bool,
        optional_failure: bool,
        merged_base: Option<&'static str>,
        /// Pull request state served when it is not merged; defaults to open.
        pr_state: Option<&'static str>,
        lose_response: bool,
        sent: std::cell::Cell<u32>,
        rerun: std::cell::Cell<bool>,
        crash_after_green: bool,
        fail_revoke: std::cell::Cell<bool>,
        expect_revoke_first: std::cell::Cell<bool>,
        gate_writes: std::cell::RefCell<Vec<String>>,
        gate_updates: std::cell::RefCell<Vec<serde_json::Value>>,
        refuse_puts: std::cell::Cell<u32>,
        refuse_status: std::cell::Cell<u16>,
        refuse_message: std::cell::Cell<&'static str>,
        mergeable: Option<bool>,
        refused: std::cell::Cell<bool>,
        fail_pull_after_refusal: std::cell::Cell<u32>,
        externally_merged: bool,
        fail_next_pull: std::cell::Cell<bool>,
        unreadable_merge_commit: bool,
        stale_pr: bool,
        stale_base: bool,
        move_base_after_green: bool,
        base_reads: std::cell::RefCell<Vec<String>>,
        /// Serve the file as absent so the preflight falls through to rules.
        config_absent: bool,
        /// Actual repository default served by `GET /repos/acme/demo`.
        default_branch: Option<&'static str>,
        /// Default branch served only after the App gate is green. Models a
        /// rename that lands between the gate and the squash handoff.
        default_after_green: Option<&'static str>,
        /// HTTP status for the post-gate default read.
        default_after_green_status: Option<u16>,
        /// Base branch served by the branch/rules routes; defaults to `main`.
        base_branch: Option<&'static str>,
        /// HTTP status for `GET /repos/acme/demo`; `None` serves `default_branch`.
        default_branch_status: Option<u16>,
        /// Required contexts returned for `main`; `None` defaults to `build`.
        inferred_checks: Option<Vec<&'static str>>,
        rules_status: Option<u16>,
        requests: std::cell::RefCell<Vec<(Method, String)>>,
        // Full CI A: randomized I1 inputs. `None` keeps the legacy fixed
        // a/b/c/d/e fixture values used by older tests.
        base_sha: Option<String>,
        head_sha: Option<String>,
        candidate_sha: Option<String>,
        candidate_tree_sha: Option<String>,
        merge_sha: Option<String>,
        /// Branch ref served for the candidate branch; defaults to `candidate_sha`.
        candidate_ref_sha: Option<String>,
        /// Parents served for the candidate commit; defaults to `base_sha`/`head_sha`.
        candidate_parents: Option<Vec<String>>,
        /// Tree served for the candidate commit; defaults to `candidate_tree_sha`.
        candidate_commit_tree_sha: Option<String>,
        /// Parent/tree served for the squash commit. Defaults to the base and
        /// candidate tree; overrides model GitHub landing the squash on a
        /// base that moved after MergeSpan's last read.
        merge_parent_sha: Option<String>,
        merge_tree_sha: Option<String>,
        /// Required `build` check conclusion; defaults to success.
        candidate_conclusion: Option<&'static str>,
        /// Captured `PUT /pulls/7/merge` bodies for expected-head assertions.
        merge_puts: std::cell::RefCell<Vec<serde_json::Value>>,
        /// Optional failures for the best-effort attribution reads.
        app_status: Option<u16>,
        user_status: Option<u16>,
        commits_status: Option<u16>,
        /// Pull request `commits` count; defaults to the single fixture commit.
        pr_commit_count: Option<u64>,
        /// Ordered labels for guard/attribution/PUT assertions.
        sequence: std::cell::RefCell<Vec<&'static str>>,
        /// Number of requests the budget decorator treated as advisory.
        advisory_requests: std::cell::Cell<usize>,
        /// Serve the pull-request-head evidence paths used by reuse instead of
        /// the ordinary candidate branch paths.
        reuse: bool,
        reuse_status: Option<&'static str>,
        reuse_ahead_by: Option<u64>,
        reuse_behind_by: Option<u64>,
        reuse_total_commits: Option<u64>,
        /// Override the comparison base/merge-base SHA to model divergence.
        reuse_base_commit: Option<String>,
        reuse_merge_base_commit: Option<String>,
        /// Override the exact PR-head workflow runs/jobs/checks.
        reuse_runs: Option<Vec<serde_json::Value>>,
        reuse_jobs: BTreeMap<u64, Vec<serde_json::Value>>,
        reuse_checks: Option<Vec<serde_json::Value>>,
        /// Serve workflow runs with an explicit `null` `pull_requests` key.
        /// Used to prove ordinary candidate polling accepts explicit null,
        /// including `queue_only`.
        workflow_pull_requests: Option<serde_json::Value>,
        /// Override the tree served for the exact head commit.
        reuse_head_tree: Option<String>,
        /// Parent/tree for the squash read-back on the reuse path.
        reuse_merge_parent: Option<String>,
        reuse_merge_tree: Option<String>,
        unreadable_head_commit: bool,
    }

    impl Transport for MergeFixture {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            let url = request.url.split('?').next().unwrap();
            if request.observe_only {
                self.advisory_requests
                    .set(self.advisory_requests.get().saturating_add(1));
            }
            self.requests
                .borrow_mut()
                .push((request.method, url.to_owned()));
            let gate_green = self
                .gate_writes
                .borrow()
                .iter()
                .any(|gate| gate == "success");
            if url.ends_with("/repos/acme/demo") {
                if let Some(status) = self.default_branch_status {
                    return Ok(TransportResponse {
                        status,
                        body: br#"{"message":"repository unavailable"}"#.to_vec(),
                        headers: vec![],
                    });
                }
                if gate_green {
                    if let Some(status) = self.default_after_green_status {
                        return Ok(TransportResponse {
                            status,
                            body: br#"{"message":"repository unavailable"}"#.to_vec(),
                            headers: vec![],
                        });
                    }
                }
            }
            if url.ends_with("/contents/.github/mergespan.toml") && self.config_absent {
                return Ok(TransportResponse {
                    status: 404,
                    body: br#"{"message":"Not Found"}"#.to_vec(),
                    headers: vec![],
                });
            }
            if url.ends_with("/app") {
                self.sequence.borrow_mut().push("app");
                if let Some(status) = self.app_status {
                    return Ok(TransportResponse {
                        status,
                        body: serde_json::to_vec(&serde_json::json!({
                            "message": "app lookup failed"
                        }))
                        .unwrap(),
                        headers: vec![],
                    });
                }
                return Ok(TransportResponse {
                    status: 200,
                    body: serde_json::to_vec(&serde_json::json!({
                        "id": 5,
                        "slug": "mergespan"
                    }))
                    .unwrap(),
                    headers: vec![],
                });
            }
            if url.ends_with("/users/mergespan%5Bbot%5D") {
                self.sequence.borrow_mut().push("user");
                if let Some(status) = self.user_status {
                    return Ok(TransportResponse {
                        status,
                        body: serde_json::to_vec(&serde_json::json!({
                            "message": "user lookup failed"
                        }))
                        .unwrap(),
                        headers: vec![],
                    });
                }
                return Ok(TransportResponse {
                    status: 200,
                    body: serde_json::to_vec(&serde_json::json!({
                        "id": 4242,
                        "login": "mergespan[bot]"
                    }))
                    .unwrap(),
                    headers: vec![],
                });
            }
            if url.ends_with("/pulls/7/commits") {
                self.sequence.borrow_mut().push("commits");
                if let Some(status) = self.commits_status {
                    return Ok(TransportResponse {
                        status,
                        body: serde_json::to_vec(&serde_json::json!({
                            "message": "commit list lookup failed"
                        }))
                        .unwrap(),
                        headers: vec![],
                    });
                }
                return Ok(TransportResponse {
                    status: 200,
                    body: serde_json::to_vec(&serde_json::json!([{
                        "sha": "b".repeat(40),
                        "parents": [{"sha": "a".repeat(40)}],
                        "author": {"login": "alice", "id": 1},
                        "commit": {
                            "author": {"name": "Alice", "email": "alice@example.com"},
                            "message": "Test PR\n\nTest body"
                        }
                    }]))
                    .unwrap(),
                    headers: vec![],
                });
            }
            let github_tree = "9".repeat(40);
            let base_tree = "a".repeat(40);
            if url.ends_with(&format!("/git/trees/{base_tree}")) {
                return Ok(TransportResponse {
                    status: 200,
                    body: serde_json::to_vec(&serde_json::json!({
                        "sha": base_tree,
                        "truncated": false,
                        "tree": [{
                            "path": ".github",
                            "mode": "040000",
                            "type": "tree",
                            "sha": github_tree
                        }]
                    }))
                    .unwrap(),
                    headers: vec![],
                });
            }
            if url.ends_with(&format!("/git/trees/{github_tree}")) {
                return Ok(TransportResponse {
                    status: 200,
                    body: serde_json::to_vec(&serde_json::json!({
                        "sha": github_tree,
                        "truncated": false,
                        "tree": []
                    }))
                    .unwrap(),
                    headers: vec![],
                });
            }
            if url.ends_with(&format!(
                "/rules/branches/{}",
                self.base_branch.unwrap_or("main")
            )) {
                return Ok(TransportResponse {
                    status: self.rules_status.unwrap_or(200),
                    body: serde_json::to_vec(&if self.rules_status.is_some() {
                        serde_json::json!({"message":"rules unavailable"})
                    } else {
                        serde_json::json!([{
                            "type": "required_status_checks",
                            "parameters": {
                                "required_status_checks": self
                                    .inferred_checks
                                    .clone()
                                    .unwrap_or_else(|| vec!["build"])
                                    .into_iter()
                                    .map(|name| serde_json::json!({
                                        "context": name,
                                        "integration_id": GITHUB_ACTIONS_APP_ID
                                    }))
                                    .collect::<Vec<_>>(),
                                "strict_required_status_checks_policy": false
                            }
                        }])
                    })
                    .unwrap(),
                    headers: vec![],
                });
            }
            let a = self.base_sha.clone().unwrap_or_else(|| "a".repeat(40));
            let b = self.head_sha.clone().unwrap_or_else(|| "b".repeat(40));
            let c = self.candidate_sha.clone().unwrap_or_else(|| "c".repeat(40));
            let tree = self
                .candidate_tree_sha
                .clone()
                .unwrap_or_else(|| "d".repeat(40));
            let merge = self.merge_sha.clone().unwrap_or_else(|| "e".repeat(40));
            let build_conclusion = self.candidate_conclusion.unwrap_or("success");
            let attempt = if self.rerun.get() { 2 } else { self.attempt };
            let queued = self.queued || self.rerun.get();
            let status = if queued { "queued" } else { "completed" };
            let conclusion =
                (!queued).then_some(if self.optional_failure || build_conclusion != "success" {
                    "failure"
                } else {
                    "success"
                });
            let mut workflow = serde_json::json!({"id": 10, "workflow_id": 100, "check_suite_id": 20,
                "head_sha": c, "head_branch": "mergespan/queue/7", "event": "push", "status": status,
                "conclusion": conclusion, "run_attempt": attempt});
            if let Some(pull_requests) = &self.workflow_pull_requests {
                workflow["pull_requests"] = pull_requests.clone();
            }
            let expect_revoke = self.expect_revoke_first.replace(false);
            if expect_revoke {
                assert_eq!(request.method, Method::Patch);
            }
            let body = if request.method == Method::Put {
                assert!(url.ends_with("/pulls/7/merge"));
                self.sequence.borrow_mut().push("put");
                let put: serde_json::Value =
                    serde_json::from_slice(request.body.as_deref().unwrap_or_default()).unwrap();
                self.merge_puts.borrow_mut().push(put);
                if self.refuse_puts.get() > 0 {
                    self.refuse_puts.set(self.refuse_puts.get() - 1);
                    self.refused.set(true);
                    return Ok(TransportResponse {
                        status: self.refuse_status.get(),
                        body: serde_json::to_vec(
                            &serde_json::json!({"message": self.refuse_message.get()}),
                        )
                        .unwrap(),
                        headers: vec![("x-github-request-id".into(), "req:refusal-1".into())],
                    });
                }
                self.sent.set(self.sent.get() + 1);
                if self.lose_response {
                    return Err(TransportError::new("response lost"));
                }
                serde_json::json!({"merged": true, "sha": merge, "message": "merged"})
            } else if request.method == Method::Patch {
                assert!(url.ends_with("/check-runs/99"));
                let update: serde_json::Value =
                    serde_json::from_slice(&request.body.unwrap()).unwrap();
                self.gate_updates.borrow_mut().push(update.clone());
                let conclusion = update["conclusion"].as_str().unwrap();
                if expect_revoke {
                    assert_eq!(conclusion, "failure");
                }
                self.sequence.borrow_mut().push(if conclusion == "success" {
                    "gate:success"
                } else {
                    "gate:failure"
                });
                self.gate_writes.borrow_mut().push(conclusion.to_owned());
                if conclusion == "success" && self.crash_after_green {
                    std::future::pending::<()>().await;
                }
                if conclusion == "failure" && self.fail_revoke.replace(false) {
                    return Err(TransportError::new("revocation response lost"));
                }
                serde_json::json!({"id": 99, "name": "mergespan", "status": "completed", "head_sha": b})
            } else if url.ends_with("/repos/acme/demo") {
                let default = if gate_green {
                    self.default_after_green
                        .or(self.default_branch)
                        .unwrap_or("main")
                } else {
                    self.default_branch.unwrap_or("main")
                };
                serde_json::json!({
                    "id": 1,
                    "full_name": "acme/demo",
                    "default_branch": default
                })
            } else if url.ends_with("/contents/.github/mergespan.toml") {
                self.sequence.borrow_mut().push("config");
                serde_json::json!({
                    "type": "file",
                    "encoding": "base64",
                    "content": "cmVxdWlyZWRfY2hlY2tzID0gWydidWlsZCddCnNhbWVfcmVwb19vbmx5ID0gdHJ1ZQo=",
                    "sha": "f".repeat(40),
                    "path": ".github/mergespan.toml",
                    "size": 51
                })
            } else if url.ends_with("/pulls/7") {
                if self.fail_next_pull.replace(false) {
                    return Err(TransportError::new("read lost"));
                }
                if self.refused.get() && self.fail_pull_after_refusal.get() > 0 {
                    self.fail_pull_after_refusal
                        .set(self.fail_pull_after_refusal.get() - 1);
                    return Err(TransportError::new("read lost"));
                }
                let base = self
                    .merged_base
                    .filter(|_| self.externally_merged || self.sent.get() > 0);
                let head = if self.stale_pr {
                    "9".repeat(40)
                } else {
                    b.clone()
                };
                serde_json::json!({"number": 7, "state": if base.is_some() { "closed" } else { self.pr_state.unwrap_or("open") },
                    "merged": base.is_some(), "merge_commit_sha": base.map(|_| &merge),
                    "mergeable": self.mergeable,
                    "title": "Test PR", "commits": self.pr_commit_count.unwrap_or(1),
                    "user": {"login": "alice", "id": 1},
                    "labels": [{"name": "queue"}], "head": {"sha": head, "ref": "topic", "repo": {"id": 1, "full_name": "acme/demo"}},
                    "base": {"sha": a, "ref": base.unwrap_or(self.base_branch.unwrap_or("main")), "repo": {"id": 1, "full_name": "acme/demo"}}})
            } else if url.ends_with(&format!("/branches/{}", self.base_branch.unwrap_or("main"))) {
                let main = if self.stale_base
                    || (self.move_base_after_green
                        && self
                            .gate_writes
                            .borrow()
                            .iter()
                            .any(|gate| gate == "success"))
                {
                    "f".repeat(40)
                } else {
                    a.clone()
                };
                self.base_reads.borrow_mut().push(main.clone());
                serde_json::json!({"name": "main", "commit": {"sha": main}})
            } else if url.ends_with("/branches/mergespan%2Fqueue%2F7") {
                let candidate_ref = self.candidate_ref_sha.clone().unwrap_or_else(|| c.clone());
                serde_json::json!({"name": "mergespan/queue/7", "commit": {"sha": candidate_ref}})
            } else if url.ends_with("/actions/runs") {
                self.sequence.borrow_mut().push("checks");
                if self.reuse {
                    let runs = self.reuse_runs.clone().unwrap_or_else(|| {
                        let run_status = if self.queued { "queued" } else { "completed" };
                        let run_conclusion = (!self.queued).then_some("success");
                        vec![
                            serde_json::json!({"id": 10, "workflow_id": 100, "check_suite_id": 20,
                            "head_sha": b, "head_branch": "topic", "event": "push",
                            "status": run_status, "conclusion": run_conclusion, "run_attempt": 1}),
                        ]
                    });
                    serde_json::json!({"total_count": runs.len(), "workflow_runs": runs})
                } else {
                    serde_json::json!({"total_count": 1, "workflow_runs": [workflow]})
                }
            } else if self.reuse
                && url.contains("/actions/runs/10/attempts/")
                && url.ends_with("/jobs")
            {
                let attempt = url
                    .trim_end_matches("/jobs")
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                let jobs = self.reuse_jobs.get(&attempt).cloned().unwrap_or_else(|| {
                    if attempt != 1 {
                        return vec![];
                    }
                    vec![
                        serde_json::json!({"name": "build", "run_id": 10, "run_attempt": 1,
                        "head_sha": b,
                        "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/7"}),
                    ]
                });
                serde_json::json!({"total_count": jobs.len(), "jobs": jobs})
            } else if url.ends_with(&format!("/commits/{b}/check-runs")) && self.reuse {
                let checks = self.reuse_checks.clone().unwrap_or_else(|| {
                    vec![serde_json::json!({"id": 7, "name": "build", "head_sha": b,
                        "app": {"id": GITHUB_ACTIONS_APP_ID}, "check_suite": {"id": 20},
                        "status": "completed", "conclusion": "success"})]
                });
                serde_json::json!({"total_count": checks.len(), "check_runs": checks})
            } else if url.contains("/compare/") {
                let status = self.reuse_status.unwrap_or("ahead");
                let ahead = self
                    .reuse_ahead_by
                    .unwrap_or(if status == "ahead" { 1 } else { 0 });
                let behind = self.reuse_behind_by.unwrap_or(0);
                let total = self.reuse_total_commits.unwrap_or(ahead);
                let base_commit = self.reuse_base_commit.clone().unwrap_or_else(|| a.clone());
                let merge_base = self
                    .reuse_merge_base_commit
                    .clone()
                    .unwrap_or_else(|| base_commit.clone());
                serde_json::json!({"status": status, "ahead_by": ahead, "behind_by": behind,
                    "total_commits": total, "base_commit": {"sha": base_commit},
                    "merge_base_commit": {"sha": merge_base},
                    "commits": [{"sha": b}]})
            } else if self.reuse && url.ends_with(&b) {
                if self.unreadable_head_commit {
                    return Err(TransportError::new("head commit read lost"));
                }
                let head_tree = self.reuse_head_tree.clone().unwrap_or_else(|| tree.clone());
                serde_json::json!({
                    "sha": b,
                    "tree": {"sha": head_tree},
                    "parents": [{"sha": a}]
                })
            } else if url.ends_with(&format!("/actions/runs/10/attempts/{attempt}/jobs")) {
                let id = if attempt == 1 { 3 } else { 4 };
                let job = |name, id| {
                    serde_json::json!({"name": name, "run_id": 10, "run_attempt": attempt,
                    "head_sha": c, "check_run_url": format!("https://api.github.com/repos/acme/demo/check-runs/{id}")})
                };
                let mut jobs = vec![job("build", id)];
                if self.optional_failure {
                    jobs.push(job("lint", 5));
                }
                serde_json::json!({"total_count": jobs.len(), "jobs": jobs})
            } else if url.ends_with("/check-runs") {
                let check = |name, id, conclusion| {
                    serde_json::json!({"id": id, "name": name, "head_sha": c,
                    "app": {"id": GITHUB_ACTIONS_APP_ID}, "check_suite": {"id": 20}, "status": "completed", "conclusion": conclusion})
                };
                let mut checks = vec![check("build", 3, build_conclusion)];
                if self.optional_failure {
                    checks.push(check("lint", 5, "failure"));
                }
                serde_json::json!({"total_count": checks.len(), "check_runs": checks})
            } else if url.ends_with(&format!("/git/commits/{c}")) {
                let parents = self
                    .candidate_parents
                    .clone()
                    .unwrap_or_else(|| vec![a.clone(), b.clone()]);
                let candidate_tree = self
                    .candidate_commit_tree_sha
                    .clone()
                    .unwrap_or_else(|| tree.clone());
                serde_json::json!({
                    "sha": c,
                    "tree": {"sha": candidate_tree},
                    "parents": parents
                        .into_iter()
                        .map(|sha| serde_json::json!({"sha": sha}))
                        .collect::<Vec<_>>()
                })
            } else if url.ends_with(&merge) {
                if self.unreadable_merge_commit {
                    return Err(TransportError::new("commit read lost"));
                }
                let parent = if self.reuse {
                    self.reuse_merge_parent.clone()
                } else {
                    self.merge_parent_sha.clone()
                }
                .unwrap_or_else(|| a.clone());
                let merge_tree = if self.reuse {
                    self.reuse_merge_tree.clone()
                } else {
                    self.merge_tree_sha.clone()
                }
                .unwrap_or_else(|| {
                    if self.reuse {
                        self.reuse_head_tree.clone().unwrap_or_else(|| tree.clone())
                    } else {
                        tree.clone()
                    }
                });
                serde_json::json!({"sha": merge, "tree": {"sha": merge_tree}, "parents": [{"sha": parent}]})
            } else {
                panic!("unexpected request {url}");
            };
            Ok(TransportResponse {
                status: 200,
                body: serde_json::to_vec(&body).unwrap(),
                headers: vec![],
            })
        }
    }

    /// Shared handle so a test can wrap [`MergeFixture`] in the real
    /// [`crate::orchestration::Budgeted`] decorator and still inspect the
    /// captured requests (the fixture's `Transport` is consumed by the
    /// decorator).
    struct SharedFixture(std::rc::Rc<MergeFixture>);

    impl Transport for SharedFixture {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.0.send(request).await
        }
    }

    fn merge_fixture(
        transport: MergeFixture,
    ) -> (
        QueueSession<MergeFixture, TestMergeSign>,
        Command,
        SessionContext,
    ) {
        merge_fixture_with(transport)
    }

    fn merge_fixture_with<T: Transport>(
        transport: T,
    ) -> (QueueSession<T, TestMergeSign>, Command, SessionContext) {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        let session = QueueSession::new(
            GitHubApi::new(transport, TestMergeSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let (a, b, c, tree) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        );
        let branch = candidate_branch(7);
        let command = Command {
            id: 4,
            pr: 7,
            generation: 2,
            action: Action::MergePullRequest {
                branch: branch.clone(),
                head_sha: b.clone(),
                base_sha: a.clone(),
                candidate_sha: c.clone(),
                candidate_tree_sha: tree.clone(),
                validation_deadline_at_ms: Some(u64::MAX),
                reuse_pr_head: false,
            },
        };
        let mut context = SessionContext::default();
        context.branches.insert(
            branch,
            BranchIntent {
                pr: 7,
                generation: 2,
                base_sha: a,
                head_sha: b.clone(),
                candidate_sha: Some(c),
                candidate_tree_sha: Some(tree),
            },
        );
        context
            .check_runs
            .insert(check_external_id(5, 7, 2, &b), 99);
        session.record_intent(&command, &mut context).unwrap();
        (session, command, context)
    }

    /// One no-ref merge command: the pull request head B is the tested commit.
    fn reuse_merge_fixture(
        transport: MergeFixture,
    ) -> (
        QueueSession<MergeFixture, TestMergeSign>,
        Command,
        SessionContext,
    ) {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        let session = QueueSession::new(
            GitHubApi::new(transport, TestMergeSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let (a, b, tree) = ("a".repeat(40), "b".repeat(40), "d".repeat(40));
        let branch = candidate_branch(7);
        let command = Command {
            id: 4,
            pr: 7,
            generation: 2,
            action: Action::MergePullRequest {
                branch: branch.clone(),
                head_sha: b.clone(),
                base_sha: a.clone(),
                candidate_sha: b.clone(),
                candidate_tree_sha: tree,
                validation_deadline_at_ms: Some(u64::MAX),
                reuse_pr_head: true,
            },
        };
        let mut context = SessionContext::default();
        context
            .check_runs
            .insert(check_external_id(5, 7, 2, &b), 99);
        session.record_intent(&command, &mut context).unwrap();
        (session, command, context)
    }

    fn reuse_proof_fixture(
        transport: MergeFixture,
    ) -> (QueueSession<MergeFixture, NeverSign>, Command) {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        let session = QueueSession::new(
            GitHubApi::new(transport, NeverSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let command = Command {
            id: 3,
            pr: 7,
            generation: 2,
            action: Action::VerifyPullRequestHeadReuse {
                branch: candidate_branch(7),
                base_ref: "main".into(),
                base_sha: a,
                head_sha: b,
            },
        };
        (session, command)
    }

    /// Drive the real coordinator to an eligible ready candidate, freeze it,
    /// then unfreeze it. Returns the exact merge command the coordinator issues
    /// after the release.
    fn ready_merge_after_unfreeze() -> (crate::coordinator::Coordinator, Work, Command) {
        use crate::coordinator::{Coordinator, PullRequestFetch, WebhookHint, WorkOp, WorkResult};
        use crate::panel::{PanelAction, PanelOutcome, PanelRequest, Permission};

        let config = Config::from_toml(
            "required_checks = ['build']\nsame_repo_only = true\nci_mode = 'queue_only'",
        )
        .unwrap();
        let mut queue = Coordinator::new("acme/demo", config, Some("f".repeat(40)));
        let (a, b, c, tree) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        );
        let mut observation = PullRequestObservation {
            number: 7,
            state: PrState::Open,
            draft: false,
            base_ref: "main".into(),
            base_repo_full_name: "acme/demo".into(),
            head_repo_full_name: "acme/demo".into(),
            head_sha: b.clone(),
            base_sha: a.clone(),
            labels: BTreeSet::from(["queue".to_owned()]),
            head_actor: HeadActor::External,
            seq: 1,
        };
        queue.on_webhook_hint(300, WebhookHint::PullRequest { number: 7 });
        let work = queue.on_alarm(300).expect("hint work");
        assert!(matches!(work.op, WorkOp::ObservePullRequest { number: 7 }));
        queue
            .apply_work(
                300,
                work.key,
                WorkResult::PullRequest(PullRequestFetch::Found(observation.clone())),
            )
            .unwrap();

        let merge = loop {
            let work = queue.on_alarm(300).expect("candidate work");
            let WorkOp::Command(command) = &work.op else {
                panic!("unexpected work after unfreeze setup: {work:?}");
            };
            match &command.action {
                Action::CreateCandidate { .. } => {
                    queue
                        .apply_work(
                            300,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Settle(
                                CommandOutcome::CandidateCreated {
                                    base_sha: a.clone(),
                                    candidate_sha: c.clone(),
                                    candidate_tree_sha: tree.clone(),
                                },
                            ))),
                        )
                        .unwrap();
                }
                Action::PublishCheckRun { .. } => {
                    queue
                        .apply_work(
                            300,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Settle(
                                CommandOutcome::Completed,
                            ))),
                        )
                        .unwrap();
                }
                Action::VerifyCandidateChecks { candidate_sha } => {
                    let checks = vec![CheckObservation {
                        name: "build".into(),
                        head_sha: candidate_sha.clone(),
                        source: CheckSource::GitHubActions,
                        started_at_ms: 0,
                        status: CoreCheckStatus::Completed {
                            conclusion: CoreConclusion::Success,
                        },
                        details_url: None,
                    }];
                    queue
                        .apply_work(
                            300,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Event(
                                Event::ChecksObserved(ChecksObservation {
                                    pr: 7,
                                    generation: command.generation,
                                    candidate_sha: candidate_sha.clone(),
                                    checks,
                                    seq: work.seq,
                                }),
                            ))),
                        )
                        .unwrap();
                }
                Action::VerifyMergeReadiness {
                    head_sha,
                    base_sha,
                    candidate_sha,
                    ..
                } => {
                    observation.seq = work.seq;
                    observation.head_sha = head_sha.clone();
                    observation.base_sha = base_sha.clone();
                    queue
                        .apply_work(
                            300,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Event(
                                Event::MergeReadinessObserved(MergeReadinessObservation {
                                    request_id: command.id,
                                    pr: 7,
                                    generation: command.generation,
                                    pull_request: observation.clone(),
                                    base_sha: base_sha.clone(),
                                    candidate_ref_sha: candidate_sha.clone(),
                                    candidate_tree_sha: tree.clone(),
                                }),
                            ))),
                        )
                        .unwrap();
                }
                Action::MergePullRequest { .. } => break command.clone(),
                other => panic!("unexpected command before merge: {other:?}"),
            }
        };

        let freeze = queue.apply_panel_request(
            301,
            PanelRequest {
                request_id: "freeze".into(),
                action: PanelAction::Freeze {
                    reason: "maintenance".into(),
                },
                pr: None,
                actor: "alice".into(),
                permission: Permission::Write,
                acknowledged: false,
            },
        );
        assert!(matches!(freeze, PanelOutcome::Accepted(_)));
        assert!(queue.state().core.merge_hold());
        let unfreeze = queue.apply_panel_request(
            302,
            PanelRequest {
                request_id: "unfreeze".into(),
                action: PanelAction::Unfreeze,
                pr: None,
                actor: "alice".into(),
                permission: Permission::Write,
                acknowledged: false,
            },
        );
        assert!(matches!(unfreeze, PanelOutcome::Accepted(_)));
        assert!(!queue.state().core.merge_hold());

        let work = queue.on_alarm(302).expect("merge after unfreeze");
        let WorkOp::Command(command) = &work.op else {
            panic!("expected the released merge command");
        };
        let command = command.clone();
        assert_eq!(command.id, merge.id);
        (queue, work, command)
    }

    fn merge_session(
        command: &Command,
        fixture: MergeFixture,
    ) -> (QueueSession<MergeFixture, TestMergeSign>, SessionContext) {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        merge_session_with_source(command, fixture, config, ConfigSource::File)
    }

    fn merge_session_with_source(
        command: &Command,
        fixture: MergeFixture,
        config: Config,
        config_source: ConfigSource,
    ) -> (QueueSession<MergeFixture, TestMergeSign>, SessionContext) {
        let session = QueueSession::new_with_source(
            GitHubApi::new(fixture, TestMergeSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
            config_source,
        )
        .unwrap();
        let Action::MergePullRequest {
            branch,
            head_sha,
            base_sha,
            candidate_sha,
            candidate_tree_sha,
            ..
        } = &command.action
        else {
            panic!("expected a merge command");
        };
        let mut context = SessionContext::default();
        context.branches.insert(
            branch.clone(),
            BranchIntent {
                pr: command.pr,
                generation: command.generation,
                base_sha: base_sha.clone(),
                head_sha: head_sha.clone(),
                candidate_sha: Some(candidate_sha.clone()),
                candidate_tree_sha: Some(candidate_tree_sha.clone()),
            },
        );
        context.check_runs.insert(
            check_external_id(5, command.pr, command.generation, head_sha),
            99,
        );
        session.record_intent(command, &mut context).unwrap();
        (session, context)
    }

    #[test]
    fn queued_or_unbound_latest_attempt_cannot_reuse_same_suite_green() {
        for queued in [true, false] {
            let (session, command, mut context) = merge_fixture(MergeFixture {
                attempt: 2,
                queued,
                ..Default::default()
            });
            let auth = Auth::installation_token("test-only");
            let outcome = run_ready(session.observe_checks(
                &auth,
                &command,
                &"c".repeat(40),
                1,
                &mut context,
            ))
            .unwrap();
            assert!(
                matches!(outcome, CommandExecution::Event(Event::ChecksObserved(ref report)) if report.checks.is_empty())
            );
        }
    }

    #[test]
    fn pr_head_reuse_proof_accepts_exact_head_evidence_without_ref_reads() {
        let auth = Auth::installation_token("test-only");
        let (session, command) = reuse_proof_fixture(MergeFixture {
            reuse: true,
            ..Default::default()
        });
        let outcome =
            run_ready(session.execute(&auth, &command, 1, &mut SessionContext::default())).unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestHeadReusable {
                    ref base_sha,
                    ref head_sha,
                    ref head_tree_sha,
                }) if base_sha == &"a".repeat(40)
                    && head_sha == &"b".repeat(40)
                    && head_tree_sha == &"d".repeat(40)
            ),
            "{outcome:?}"
        );
        let requests = session.api.transport().requests.borrow();
        assert!(requests.iter().any(|(method, url)| *method == Method::Get
            && url.contains(&format!("/compare/{}...{}", "a".repeat(40), "b".repeat(40)))));
        assert!(requests
            .iter()
            .all(|(_, url)| !url.contains("mergespan%2Fqueue%2F7")));
        assert!(requests.iter().all(|(method, _)| *method == Method::Get));
        assert_eq!(
            requests
                .iter()
                .filter(|(_, url)| url.ends_with("/jobs"))
                .count(),
            1
        );
    }

    #[test]
    fn pr_head_reuse_proof_rejects_behind_or_non_ancestor_comparisons() {
        let auth = Auth::installation_token("test-only");
        for fixture in [
            MergeFixture {
                reuse: true,
                reuse_status: Some("behind"),
                reuse_ahead_by: Some(0),
                reuse_behind_by: Some(1),
                reuse_total_commits: Some(1),
                ..Default::default()
            },
            MergeFixture {
                reuse: true,
                reuse_behind_by: Some(1),
                ..Default::default()
            },
            MergeFixture {
                reuse: true,
                reuse_merge_base_commit: Some("f".repeat(40)),
                ..Default::default()
            },
            MergeFixture {
                reuse: true,
                reuse_base_commit: Some("f".repeat(40)),
                ..Default::default()
            },
        ] {
            let (session, command) = reuse_proof_fixture(fixture);
            let outcome =
                run_ready(session.execute(&auth, &command, 1, &mut SessionContext::default()))
                    .unwrap();
            assert_eq!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestHeadReuseUnavailable)
            );
        }
    }

    #[test]
    fn pr_head_reuse_proof_rejects_pending_failed_missing_and_ambiguous_head_checks() {
        let auth = Auth::installation_token("test-only");
        let pending = serde_json::json!({"id": 7, "name": "build", "head_sha": "b".repeat(40),
            "app": {"id": GITHUB_ACTIONS_APP_ID}, "check_suite": {"id": 20},
            "status": "in_progress", "conclusion": null});
        let failed = serde_json::json!({"id": 7, "name": "build", "head_sha": "b".repeat(40),
            "app": {"id": GITHUB_ACTIONS_APP_ID}, "check_suite": {"id": 20},
            "status": "completed", "conclusion": "failure"});
        let success_a = serde_json::json!({"id": 7, "name": "build", "head_sha": "b".repeat(40),
            "app": {"id": GITHUB_ACTIONS_APP_ID}, "check_suite": {"id": 20},
            "status": "completed", "conclusion": "success"});
        let success_b = serde_json::json!({"id": 8, "name": "build", "head_sha": "b".repeat(40),
            "app": {"id": GITHUB_ACTIONS_APP_ID}, "check_suite": {"id": 20},
            "status": "completed", "conclusion": "success"});
        let ambiguous_jobs = vec![
            serde_json::json!({"name": "build", "run_id": 10, "run_attempt": 1,
                "head_sha": "b".repeat(40),
                "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/7"}),
            serde_json::json!({"name": "build", "run_id": 10, "run_attempt": 1,
                "head_sha": "b".repeat(40),
                "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/8"}),
        ];
        for fixture in [
            MergeFixture {
                reuse: true,
                reuse_checks: Some(vec![pending.clone()]),
                ..Default::default()
            },
            MergeFixture {
                reuse: true,
                reuse_checks: Some(vec![failed.clone()]),
                ..Default::default()
            },
            MergeFixture {
                reuse: true,
                reuse_checks: Some(vec![]),
                ..Default::default()
            },
            MergeFixture {
                reuse: true,
                reuse_jobs: BTreeMap::from([(1, ambiguous_jobs)]),
                reuse_checks: Some(vec![success_a.clone(), success_b]),
                ..Default::default()
            },
            // An unowned required-name check must not be hidden by an owned
            // success from another workflow.
            MergeFixture {
                reuse: true,
                reuse_checks: Some(vec![success_a, failed.clone()]),
                ..Default::default()
            },
        ] {
            let (session, command) = reuse_proof_fixture(fixture);
            let outcome =
                run_ready(session.execute(&auth, &command, 1, &mut SessionContext::default()))
                    .unwrap();
            assert_eq!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestHeadReuseUnavailable),
                "{}",
                session.api.transport().requests.borrow().len()
            );
        }
    }

    #[test]
    fn queue_only_never_reads_pull_request_head_evidence() {
        let auth = Auth::installation_token("test-only");
        let config = Config::from_toml(
            "required_checks = ['build']\nsame_repo_only = true\nci_mode = 'queue_only'",
        )
        .unwrap();
        let session = QueueSession::new(
            GitHubApi::new(MergeFixture::default(), NeverSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let command = Command {
            id: 3,
            pr: 7,
            generation: 2,
            action: Action::VerifyPullRequestHeadReuse {
                branch: candidate_branch(7),
                base_ref: "main".into(),
                base_sha: "a".repeat(40),
                head_sha: "b".repeat(40),
            },
        };
        let outcome =
            run_ready(session.execute(&auth, &command, 1, &mut SessionContext::default())).unwrap();
        assert_eq!(
            outcome,
            CommandExecution::Settle(CommandOutcome::PullRequestHeadReuseUnavailable)
        );
        assert!(session.api.transport().requests.borrow().is_empty());
    }

    #[test]
    fn pr_head_reuse_merge_verifies_tree_and_merges_without_candidate_refs() {
        set_test_now(Some(302));
        let auth = Auth::installation_token("test-only");
        let (session, command, mut context) = reuse_merge_fixture(MergeFixture {
            reuse: true,
            merged_base: Some("main"),
            ..Default::default()
        });
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged {
                    ref parent_sha,
                    ref tree_sha,
                    ..
                }) if parent_sha == &"a".repeat(40) && tree_sha == &"d".repeat(40)
            ),
            "{outcome:?} {:?}",
            session.api.transport().requests.borrow()
        );
        let transport = session.api.transport();
        assert_eq!(transport.sent.get(), 1);
        assert_eq!(transport.merge_puts.borrow().len(), 1);
        assert_eq!(
            transport.merge_puts.borrow()[0]["sha"],
            serde_json::json!("b".repeat(40)),
            "the merge must guard the exact pull request head"
        );
        assert!(transport
            .requests
            .borrow()
            .iter()
            .all(|(_, url)| !url.contains("mergespan%2Fqueue%2F7")));
        assert!(transport
            .gate_writes
            .borrow()
            .iter()
            .any(|conclusion| conclusion == "success"));
    }

    #[test]
    fn pr_head_reuse_merge_withdraws_changed_evidence_before_green() {
        let auth = Auth::installation_token("test-only");
        let failed = serde_json::json!({"id": 7, "name": "build", "head_sha": "b".repeat(40),
            "app": {"id": GITHUB_ACTIONS_APP_ID}, "check_suite": {"id": 20},
            "status": "completed", "conclusion": "failure"});
        for fixture in [
            MergeFixture {
                reuse: true,
                reuse_checks: Some(vec![failed.clone()]),
                ..Default::default()
            },
            MergeFixture {
                reuse: true,
                unreadable_head_commit: true,
                ..Default::default()
            },
        ] {
            let (session, command, mut context) = reuse_merge_fixture(fixture);
            let outcome = run_ready(session.execute_guarded(
                &auth,
                &command,
                1,
                &mut context,
                false,
                async |_, _| true,
            ))
            .unwrap();
            assert_eq!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestHeadReuseUnavailable)
            );
            let transport = session.api.transport();
            assert_eq!(transport.sent.get(), 0);
            assert!(transport.gate_writes.borrow().is_empty());
        }
    }

    #[test]
    fn pr_head_reuse_merge_detects_base_move_and_head_change_without_put() {
        let auth = Auth::installation_token("test-only");
        for fixture in [
            MergeFixture {
                reuse: true,
                stale_base: true,
                ..Default::default()
            },
            MergeFixture {
                reuse: true,
                stale_pr: true,
                ..Default::default()
            },
        ] {
            let (session, command, mut context) = reuse_merge_fixture(fixture);
            let outcome = run_ready(session.execute_guarded(
                &auth,
                &command,
                1,
                &mut context,
                false,
                async |_, _| true,
            ))
            .unwrap();
            assert!(
                matches!(
                    outcome,
                    CommandExecution::Settle(CommandOutcome::Failed {
                        kind: FailureKind::Stale,
                        ..
                    })
                ),
                "{outcome:?}"
            );
            let transport = session.api.transport();
            assert_eq!(transport.sent.get(), 0);
            assert!(!transport
                .gate_writes
                .borrow()
                .iter()
                .any(|conclusion| conclusion == "success"));
        }
    }

    #[test]
    fn pr_head_reuse_merge_corrects_a_parent_that_moved_after_final_preflight() {
        set_test_now(Some(302));
        let auth = Auth::installation_token("test-only");
        let (session, command, mut context) = reuse_merge_fixture(MergeFixture {
            reuse: true,
            merged_base: Some("main"),
            reuse_merge_parent: Some("f".repeat(40)),
            ..Default::default()
        });
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged {
                    ref parent_sha,
                    ref tree_sha,
                    ..
                }) if parent_sha == &"f".repeat(40) && tree_sha == &"d".repeat(40)
            ),
            "{outcome:?}"
        );
        let transport = session.api.transport();
        assert_eq!(transport.sent.get(), 1);
        let writes = transport.gate_writes.borrow();
        assert_eq!(writes.iter().filter(|write| *write == "success").count(), 1);
        assert!(
            writes.iter().any(|write| write == "failure"),
            "the post-merge mismatch must revoke the green gate: {writes:?}"
        );
    }

    fn reuse_with_unmatched_required_check(
        attempt: u64,
        unmatched_status: &str,
        unmatched_conclusion: Option<&str>,
    ) -> MergeFixture {
        MergeFixture {
            reuse: true,
            reuse_runs: Some(vec![serde_json::json!({
                "id": 10,
                "workflow_id": 100,
                "check_suite_id": 20,
                "head_sha": "b".repeat(40),
                "head_branch": "topic",
                "event": "push",
                "status": "completed",
                "conclusion": "success",
                "run_attempt": attempt
            })]),
            reuse_jobs: BTreeMap::from([(
                attempt,
                vec![serde_json::json!({
                    "name": "build",
                    "run_id": 10,
                    "run_attempt": attempt,
                    "head_sha": "b".repeat(40),
                    "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/8"
                })],
            )]),
            reuse_checks: Some(vec![
                serde_json::json!({
                    "id": 9,
                    "name": "build",
                    "head_sha": "b".repeat(40),
                    "app": {"id": 15368},
                    "check_suite": {"id": 20},
                    "status": unmatched_status,
                    "conclusion": unmatched_conclusion
                }),
                serde_json::json!({
                    "id": 8,
                    "name": "build",
                    "head_sha": "b".repeat(40),
                    "app": {"id": 15368},
                    "check_suite": {"id": 20},
                    "status": "completed",
                    "conclusion": "success"
                }),
            ]),
            ..Default::default()
        }
    }

    #[test]
    fn reuse_merge_rejects_a_pending_same_suite_check_ahead_of_actions() {
        let auth = Auth::installation_token("test-only");
        for attempt in [1, 2] {
            // Both Actions run reads would report the same green attempt,
            // but Checks already exposes the next attempt's required job.
            let mut fixture = reuse_with_unmatched_required_check(attempt, "pending", None);
            fixture.merged_base = Some("main");
            let (session, command, mut context) = reuse_merge_fixture(fixture);
            let outcome = run_ready(session.execute_guarded(
                &auth,
                &command,
                1,
                &mut context,
                false,
                async |_, _| true,
            ))
            .unwrap();
            assert_eq!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestHeadReuseUnavailable),
                "Actions reported attempt {attempt}"
            );
            let transport = session.api.transport();
            assert!(transport.gate_writes.borrow().is_empty());
            assert!(transport.merge_puts.borrow().is_empty());
        }
    }

    #[test]
    fn reuse_ignores_only_proven_superseded_attempts_from_the_same_suite() {
        let auth = Auth::installation_token("test-only");
        for (older_job_attempt, reusable) in [(Some(1), true), (None, false), (Some(2), false)] {
            let mut fixture = reuse_with_unmatched_required_check(2, "completed", Some("failure"));
            if let Some(attempt) = older_job_attempt {
                fixture.reuse_jobs.insert(
                    1,
                    vec![serde_json::json!({
                        "name": "build",
                        "run_id": 10,
                        "run_attempt": attempt,
                        "head_sha": "b".repeat(40),
                        "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/9"
                    })],
                );
            }
            let (session, command) = reuse_proof_fixture(fixture);
            let outcome =
                run_ready(session.execute(&auth, &command, 1, &mut SessionContext::default()))
                    .unwrap();
            let actual = match outcome {
                CommandExecution::Settle(CommandOutcome::PullRequestHeadReusable { .. }) => true,
                CommandExecution::Settle(CommandOutcome::PullRequestHeadReuseUnavailable) => false,
                other => panic!("unexpected outcome: {other:?}"),
            };
            assert_eq!(
                actual, reusable,
                "older job metadata: {older_job_attempt:?}"
            );
        }
    }

    #[test]
    fn reuse_rejects_an_unowned_required_check_with_a_distinct_id() {
        // `filter=all` exposes an old failure from a different suite/attempt.
        // A distinct unowned check-run id must fail closed even though a
        // latest green attempt exists for another check run.
        let fixture = MergeFixture {
            reuse: true,
            reuse_runs: Some(vec![serde_json::json!({
                "id": 10,
                "workflow_id": 100,
                "check_suite_id": 20,
                "head_sha": "b".repeat(40),
                "head_branch": "topic",
                "event": "push",
                "status": "completed",
                "conclusion": "success",
                "run_attempt": 2
            })]),
            reuse_jobs: BTreeMap::from([(
                2,
                vec![serde_json::json!({
                    "name": "build",
                    "run_id": 10,
                    "run_attempt": 2,
                    "head_sha": "b".repeat(40),
                    "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/8"
                })],
            )]),
            reuse_checks: Some(vec![
                serde_json::json!({
                    "id": 8,
                    "name": "build",
                    "head_sha": "b".repeat(40),
                    "app": {"id": 15368},
                    "check_suite": {"id": 20},
                    "status": "completed",
                    "conclusion": "success"
                }),
                serde_json::json!({
                    "id": 9,
                    "name": "build",
                    "head_sha": "b".repeat(40),
                    "app": {"id": 15368},
                    "check_suite": {"id": 21},
                    "status": "completed",
                    "conclusion": "failure"
                }),
            ]),
            ..Default::default()
        };
        let (session, command) = reuse_proof_fixture(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome =
            run_ready(session.execute(&auth, &command, 1, &mut SessionContext::default())).unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestHeadReuseUnavailable)
            ),
            "{outcome:?}"
        );
    }

    #[test]
    fn reuse_accepts_an_open_pr_run_with_realistic_actions_metadata() {
        // Same-repository pull_request runs are the reuse source; model a
        // realistic open-PR Actions payload with `pull_requests` metadata.
        let fixture = MergeFixture {
            reuse: true,
            reuse_runs: Some(vec![serde_json::json!({
                "id": 10,
                "workflow_id": 100,
                "check_suite_id": 20,
                "head_sha": "b".repeat(40),
                "head_branch": "topic",
                "event": "pull_request",
                "status": "completed",
                "conclusion": "success",
                "run_attempt": 1,
                "pull_requests": [{
                    "number": 7,
                    "head": {"sha": "b".repeat(40)},
                    "base": {"sha": "a".repeat(40)}
                }]
            })]),
            reuse_jobs: BTreeMap::from([(
                1,
                vec![serde_json::json!({
                    "name": "build",
                    "run_id": 10,
                    "run_attempt": 1,
                    "head_sha": "b".repeat(40),
                    "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/7"
                })],
            )]),
            reuse_checks: Some(vec![serde_json::json!({
                "id": 7,
                "name": "build",
                "head_sha": "b".repeat(40),
                "app": {"id": 15368},
                "check_suite": {"id": 20},
                "status": "completed",
                "conclusion": "success"
            })]),
            ..Default::default()
        };
        let (session, command) = reuse_proof_fixture(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome =
            run_ready(session.execute(&auth, &command, 1, &mut SessionContext::default())).unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestHeadReusable { .. })
            ),
            "{outcome:?}"
        );
    }

    #[test]
    fn candidate_polling_accepts_explicit_null_pull_requests_including_queue_only() {
        // GitHub sometimes echoes `"pull_requests": null` on push runs. The
        // typed model must treat that as "no association" rather than a
        // deserialization error, and ordinary candidate polling (including
        // queue_only) must still succeed on such payloads.
        for ci_mode in [CiMode::PrAndQueue, CiMode::QueueOnly] {
            let config = Config::from_toml(&format!(
                "required_checks = ['build']\nsame_repo_only = true\nci_mode = '{}'",
                match ci_mode {
                    CiMode::PrAndQueue => "pr_and_queue",
                    CiMode::QueueOnly => "queue_only",
                }
            ))
            .unwrap();
            let session = QueueSession::new_with_source(
                GitHubApi::new(
                    MergeFixture {
                        attempt: 1,
                        workflow_pull_requests: Some(serde_json::Value::Null),
                        ..Default::default()
                    },
                    NeverSign,
                ),
                mergespan_github::model::Repo::new("acme", "demo").unwrap(),
                5,
                config,
                ConfigSource::File,
            )
            .unwrap();
            let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
            let branch = candidate_branch(7);
            let command = Command {
                id: 4,
                pr: 7,
                generation: 2,
                action: Action::VerifyCandidateChecks {
                    candidate_sha: c.clone(),
                },
            };
            let mut context = SessionContext::default();
            context.branches.insert(
                branch,
                BranchIntent {
                    pr: 7,
                    generation: 2,
                    base_sha: a,
                    head_sha: b,
                    candidate_sha: Some(c.clone()),
                    candidate_tree_sha: Some("d".repeat(40)),
                },
            );
            session.record_intent(&command, &mut context).unwrap();
            let auth = Auth::installation_token("test-only");
            let outcome = run_ready(session.observe_checks(
                &auth,
                &command,
                &"c".repeat(40),
                1,
                &mut context,
            ))
            .unwrap();
            assert!(
                matches!(
                    outcome,
                    CommandExecution::Event(Event::ChecksObserved(ref report))
                        if report.checks.iter().any(|check| check.name == "build")
                ),
                "{ci_mode:?}: explicit null pull_requests must not break candidate polling: {outcome:?}"
            );
        }
    }

    #[test]
    fn optional_job_failure_does_not_block_required_build() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            optional_failure: true,
            merged_base: Some("main"),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
        ));
    }

    #[test]
    fn inferred_candidate_merges_only_after_all_inferred_actions_checks_pass() {
        set_test_now(Some(302));
        let auth = Auth::installation_token("test-only");
        let (_queue, _work, command) = ready_merge_after_unfreeze();

        let (session, mut context) = merge_session_with_source(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                config_absent: true,
                inferred_checks: Some(vec!["build"]),
                ..Default::default()
            },
            Config::inferred("main", vec!["build".into()]),
            ConfigSource::Inferred,
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ),
            "{outcome:?} {:?}",
            session.api.transport().requests.borrow()
        );

        let (session, mut context) = merge_session_with_source(
            &command,
            MergeFixture {
                attempt: 1,
                optional_failure: true,
                config_absent: true,
                inferred_checks: Some(vec!["build", "lint"]),
                ..Default::default()
            },
            Config::inferred("main", vec!["build".into(), "lint".into()]),
            ConfigSource::Inferred,
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert_eq!(
            outcome,
            CommandExecution::Settle(CommandOutcome::RevalidateChecks),
            "a failing inferred Actions check must not authorize the squash"
        );
        assert_eq!(session.api.transport().sent.get(), 0);
    }

    #[test]
    fn squash_refresh_blocks_a_check_configured_after_validation_even_with_a_stale_file_source() {
        let auth = Auth::installation_token("test-only");
        let (_queue, _work, command) = ready_merge_after_unfreeze();
        let (session, mut context) = merge_session_with_source(
            &command,
            MergeFixture {
                attempt: 1,
                config_absent: true,
                inferred_checks: Some(vec!["build", "lint"]),
                ..Default::default()
            },
            Config::inferred("main", vec!["build".into()]),
            ConfigSource::File,
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::Failed {
                kind: FailureKind::Stale,
                ..
            })
        ));
        assert_eq!(session.api.transport().sent.get(), 0);
        assert!(
            !session
                .api
                .transport()
                .gate_writes
                .borrow()
                .iter()
                .any(|conclusion| conclusion == "success"),
            "the green gate must not be published after a live rules change"
        );
    }

    #[test]
    fn inferred_refresh_accepts_a_file_with_the_same_values() {
        set_test_now(Some(302));
        let auth = Auth::installation_token("test-only");
        let (_queue, _work, command) = ready_merge_after_unfreeze();
        let (session, mut context) = merge_session_with_source(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                config_absent: false,
                ..Default::default()
            },
            Config::inferred("main", vec!["build".into()]),
            ConfigSource::Inferred,
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ),
            "{outcome:?}"
        );
        assert!(session
            .api
            .transport()
            .requests
            .borrow()
            .iter()
            .any(|(method, url)| *method == Method::Get
                && url.ends_with("/contents/.github/mergespan.toml")));
    }

    #[test]
    fn successful_put_still_checks_actual_merge_target() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            merged_base: Some("release"),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert_eq!(session.api.transport().sent.get(), 1);
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::PostMergeMismatch { .. })
        ));
    }

    #[test]
    fn unfrozen_ready_candidate_reads_fresh_pr_and_base_before_merge() {
        set_test_now(Some(302));
        let (_queue, _work, command) = ready_merge_after_unfreeze();
        let auth = Auth::installation_token("test-only");

        // A healthy release still starts with fresh PR and base reads before
        // the PUT. This is the path a frozen ready candidate takes.
        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                ..Default::default()
            },
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ),
            "{outcome:?}"
        );
        let transport = session.api.transport();
        assert_eq!(transport.sent.get(), 1);
        let requests = transport.requests.borrow();
        let pull = requests
            .iter()
            .position(|(method, url)| *method == Method::Get && url.ends_with("/pulls/7"))
            .expect("fresh pull request read");
        let base = requests
            .iter()
            .position(|(method, url)| *method == Method::Get && url.ends_with("/branches/main"))
            .expect("fresh base read");
        let put = requests
            .iter()
            .position(|(method, url)| *method == Method::Put && url.ends_with("/pulls/7/merge"))
            .expect("guarded squash");
        assert!(
            pull < put,
            "the PR must be read before any merge: {requests:?}"
        );
        assert!(
            base < put,
            "the base must be read before any merge: {requests:?}"
        );
        drop(requests);

        // A stale PR observed after the release fails closed without a PUT.
        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                stale_pr: true,
                ..Default::default()
            },
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            2,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::Failed {
                    kind: FailureKind::Stale,
                    ref message,
                }) if message.contains("head changed")
            ),
            "{outcome:?}"
        );
        assert_eq!(session.api.transport().sent.get(), 0);
        assert!(session
            .api
            .transport()
            .requests
            .borrow()
            .iter()
            .all(|(method, _)| *method != Method::Put));

        // A moved base is likewise detected by the fresh base read.
        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                stale_base: true,
                ..Default::default()
            },
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            3,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::Failed {
                    kind: FailureKind::Stale,
                    ref message,
                }) if message.contains("moved")
            ),
            "{outcome:?}"
        );
        assert_eq!(session.api.transport().sent.get(), 0);
        let requests = session.api.transport().requests.borrow();
        assert!(requests
            .iter()
            .any(|(method, url)| *method == Method::Get && url.ends_with("/pulls/7")));
        assert!(requests
            .iter()
            .any(|(method, url)| *method == Method::Get && url.ends_with("/branches/main")));
        assert!(requests.iter().all(|(method, _)| *method != Method::Put));
        drop(requests);
        set_test_now(None);
    }

    #[test]
    fn squash_merge_attributes_the_bot_after_the_attribution_reads_and_gate() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            merged_base: Some("main"),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let _ = take_test_logs();
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ),
            "{outcome:?}"
        );
        let transport = session.api.transport();
        assert_eq!(transport.sent.get(), 1);
        let puts = transport.merge_puts.borrow();
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0]["merge_method"], "squash");
        assert_eq!(puts[0]["sha"], "b".repeat(40));
        assert_eq!(puts[0]["commit_title"], "Test PR (#7)");
        assert_eq!(
            puts[0]["commit_message"],
            "Test body\n\n---------\n\nCo-authored-by: mergespan[bot] \
             <4242+mergespan[bot]@users.noreply.github.com>"
        );
        drop(puts);

        let sequence = transport.sequence.borrow();
        let position = |label: &str| {
            sequence
                .iter()
                .position(|candidate| *candidate == label)
                .unwrap_or_else(|| panic!("missing {label}: {sequence:?}"))
        };
        let app = position("app");
        let user = position("user");
        let commits = position("commits");
        let checks = position("checks");
        let config = position("config");
        let gate = position("gate:success");
        let put = position("put");
        assert!(
            app < user && user < commits,
            "attribution reads must precede the final revalidation: {sequence:?}"
        );
        assert!(
            commits < checks && checks < config,
            "attribution must finish before the final check and policy revalidation, not just \
             the gate PATCH: {sequence:?}"
        );
        assert!(
            commits < gate && config < gate && gate < put,
            "attribution must finish before the gate and PUT: {sequence:?}"
        );
        assert!(
            sequence[gate..]
                .iter()
                .all(|label| !matches!(*label, "app" | "user" | "commits")),
            "no attribution read may follow the green gate: {sequence:?}"
        );
        let requests = transport.requests.borrow();
        let patch = requests
            .iter()
            .position(|(method, _)| *method == Method::Patch)
            .unwrap();
        let put = requests
            .iter()
            .position(|(method, _)| *method == Method::Put)
            .unwrap();
        assert_eq!(
            requests[patch..=put]
                .iter()
                .map(|(method, url)| (
                    *method,
                    url.strip_prefix("https://api.github.com/repos/acme/demo")
                        .unwrap()
                ))
                .collect::<Vec<_>>(),
            [
                (Method::Patch, "/check-runs/99"),
                (Method::Get, "/pulls/7"),
                (Method::Get, "/branches/mergespan%2Fqueue%2F7"),
                (Method::Get, "/branches/main"),
                (Method::Get, ""),
                (Method::Put, "/pulls/7/merge"),
            ]
        );
        assert!(
            context.bot_identity.is_some(),
            "the verified bot identity must be cached in the durable context"
        );
        let logs = take_test_logs();
        assert!(
            logs.iter()
                .all(|line| !line.contains("squash_attribution_unavailable")),
            "no attribution failure is expected: {logs:?}"
        );
    }

    #[test]
    fn shared_app_identity_429_sets_the_slice_backoff() {
        let budget = Rc::new(crate::orchestration::Budget::default());
        let fixture = Rc::new(MergeFixture {
            app_status: Some(429),
            ..Default::default()
        });
        let (session, _, _) = merge_fixture_with(crate::orchestration::Budgeted::new(
            budget.clone(),
            SharedFixture(fixture.clone()),
        ));
        set_test_now(Some(1_000));
        let error = run_ready(session.app_identity()).unwrap_err();
        set_test_now(None);
        assert!(matches!(error, QueueError::GitHub(error) if error.is_rate_limited()));
        assert_eq!(budget.retry_at(), 61_000);
        assert_eq!(budget.calls(), 1);
        assert!(budget.exhausted());
        assert_eq!(fixture.advisory_requests.get(), 0);
    }

    #[test]
    fn advisory_attribution_429_never_poisons_the_merge_budget() {
        for stage in ["app", "user", "commits"] {
            let budget = std::rc::Rc::new(crate::orchestration::Budget::default());
            let fixture = std::rc::Rc::new(MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                app_status: (stage == "app").then_some(429),
                user_status: (stage == "user").then_some(429),
                commits_status: (stage == "commits").then_some(429),
                ..Default::default()
            });
            let (session, command, mut context) = merge_fixture_with(
                crate::orchestration::Budgeted::new(budget.clone(), SharedFixture(fixture.clone())),
            );
            let auth = Auth::installation_token("test-only");
            let _ = take_test_logs();
            let outcome = run_ready(session.execute_guarded(
                &auth,
                &command,
                1,
                &mut context,
                false,
                async |_, _| true,
            ))
            .unwrap();
            assert!(
                matches!(
                    outcome,
                    CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
                ),
                "{stage}: {outcome:?}"
            );
            assert_eq!(
                budget.retry_at(),
                0,
                "{stage}: an advisory 429 must not set the shared retry deadline"
            );
            assert!(
                fixture
                    .gate_writes
                    .borrow()
                    .iter()
                    .any(|line| line == "success"),
                "{stage}: the gate must still turn green: {:?}",
                fixture.gate_writes.borrow()
            );
            assert_eq!(
                fixture.sent.get(),
                1,
                "{stage}: the guarded PUT must still happen"
            );
            assert_eq!(
                budget.calls() as usize,
                fixture.requests.borrow().len() - fixture.advisory_requests.get(),
                "{stage}: advisory reads must not spend the critical call budget"
            );
            assert!(
                fixture.advisory_requests.get() > 0,
                "{stage}: attribution reads must travel as advisory requests"
            );
            let puts = fixture.merge_puts.borrow();
            assert_eq!(puts.len(), 1, "{stage}");
            assert!(
                puts[0].get("commit_title").is_none(),
                "{stage}: a failed attribution falls back to the default body: {:?}",
                puts[0]
            );
        }
    }

    #[test]
    fn attribution_identity_failure_logs_and_merges_without_a_custom_body() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            merged_base: Some("main"),
            app_status: Some(500),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let _ = take_test_logs();
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ),
            "{outcome:?}"
        );
        let transport = session.api.transport();
        assert_eq!(transport.sent.get(), 1);
        let puts = transport.merge_puts.borrow();
        assert_eq!(puts.len(), 1);
        assert!(puts[0].get("commit_title").is_none(), "{:?}", puts[0]);
        assert!(puts[0].get("commit_message").is_none(), "{:?}", puts[0]);
        drop(puts);
        assert!(
            transport
                .sequence
                .borrow()
                .iter()
                .all(|label| *label != "user"),
            "a failed App lookup must not continue to the bot user read"
        );

        let logs: Vec<serde_json::Value> = take_test_logs()
            .iter()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let failure = logs
            .iter()
            .find(|log| log["event"] == "squash_attribution_unavailable")
            .unwrap_or_else(|| panic!("missing attribution failure log: {logs:?}"));
        assert_eq!(failure["stage"], "identity");
        assert_eq!(failure["pr"], 7);
        let detail = failure["detail"].as_str().unwrap();
        assert!(detail.contains("app lookup failed"), "{detail}");
        assert!(!detail.contains("test-only"), "the token must be redacted");
    }

    #[test]
    fn attribution_commit_failure_logs_and_merges_without_a_custom_body() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            merged_base: Some("main"),
            commits_status: Some(500),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let _ = take_test_logs();
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ),
            "{outcome:?}"
        );
        let transport = session.api.transport();
        assert_eq!(transport.sent.get(), 1);
        let puts = transport.merge_puts.borrow();
        assert_eq!(puts.len(), 1);
        assert!(puts[0].get("commit_title").is_none(), "{:?}", puts[0]);
        assert!(puts[0].get("commit_message").is_none(), "{:?}", puts[0]);
        drop(puts);

        let failure = take_test_logs()
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|log| log["event"] == "squash_attribution_unavailable")
            .unwrap_or_else(|| panic!("missing attribution failure log"));
        assert_eq!(failure["stage"], "commits");
        assert!(failure["detail"]
            .as_str()
            .unwrap()
            .contains("commit list lookup failed"));
    }

    #[test]
    fn incomplete_commit_list_fails_open_without_discarding_the_commit_body() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            merged_base: Some("main"),
            pr_commit_count: Some(2),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let _ = take_test_logs();
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ),
            "{outcome:?}"
        );
        let transport = session.api.transport();
        assert_eq!(transport.sent.get(), 1);
        let puts = transport.merge_puts.borrow();
        assert_eq!(puts.len(), 1);
        assert!(puts[0].get("commit_title").is_none(), "{:?}", puts[0]);
        assert!(puts[0].get("commit_message").is_none(), "{:?}", puts[0]);
        drop(puts);

        let failure = take_test_logs()
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|log| log["event"] == "squash_attribution_unavailable")
            .unwrap_or_else(|| panic!("missing attribution failure log"));
        assert_eq!(failure["stage"], "commits");
        assert!(
            failure["detail"]
                .as_str()
                .unwrap()
                .contains("received 1 commits but GitHub reported 2"),
            "{failure:?}"
        );
    }

    #[test]
    fn a_pull_request_above_the_commit_cap_fails_open_without_reading_commits() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            merged_base: Some("main"),
            pr_commit_count: Some(300),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let _ = take_test_logs();
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ),
            "{outcome:?}"
        );
        let transport = session.api.transport();
        assert_eq!(transport.sent.get(), 1, "the guarded PUT must still happen");
        let puts = transport.merge_puts.borrow();
        assert_eq!(puts.len(), 1);
        assert!(puts[0].get("commit_title").is_none(), "{:?}", puts[0]);
        drop(puts);
        assert!(
            transport
                .sequence
                .borrow()
                .iter()
                .all(|label| !matches!(*label, "app" | "user" | "commits")),
            "a known >250-commit request must fail open before any advisory read"
        );

        let failure = take_test_logs()
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|log| log["event"] == "squash_attribution_unavailable")
            .unwrap_or_else(|| panic!("missing attribution failure log"));
        assert_eq!(failure["stage"], "commits");
        let detail = failure["detail"].as_str().unwrap();
        assert!(detail.contains("300"), "{detail}");
        assert!(detail.contains("250"), "{detail}");
        assert!(
            detail.contains("complete PR-scoped list is unavailable"),
            "{detail}"
        );
    }

    #[test]
    fn cached_bot_identity_is_scoped_to_the_app_id() {
        let (session, _command, mut context) = merge_fixture(MergeFixture::default());
        let auth = Auth::installation_token("test-only");
        let first = run_ready(session.cached_bot_identity(&auth, &mut context)).unwrap();
        assert_eq!(first.login(), "mergespan[bot]");
        assert_eq!(
            first.email(),
            "4242+mergespan[bot]@users.noreply.github.com"
        );
        assert_eq!(
            context.bot_identity.as_ref().unwrap().app_id,
            5,
            "cache is keyed by the configured App id"
        );
        assert_eq!(session.api.transport().sequence.borrow().len(), 2);
        let second = run_ready(session.cached_bot_identity(&auth, &mut context)).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            session.api.transport().sequence.borrow().len(),
            2,
            "a fresh cache hit must not read GitHub again"
        );
        context.bot_identity.as_mut().unwrap().app_id = 6;
        let third = run_ready(session.cached_bot_identity(&auth, &mut context)).unwrap();
        assert_eq!(first, third);
        assert_eq!(
            session.api.transport().sequence.borrow().len(),
            4,
            "an identity cached for another App id must be re-resolved"
        );
        assert_eq!(context.bot_identity.as_ref().unwrap().app_id, 5);
    }

    #[test]
    fn deployment_bot_identity_cache_is_shared_and_ttl_scoped() {
        let cache = std::rc::Rc::new(BotIdentityCache::default());
        let auth = Auth::installation_token("test-only");
        set_test_now(Some(1_000));

        let (mut first_session, _command, mut first_context) =
            merge_fixture(MergeFixture::default());
        first_session.set_bot_identity_cache(Some(cache.clone()));
        let first =
            run_ready(first_session.cached_bot_identity(&auth, &mut first_context)).unwrap();
        assert_eq!(first_session.api.transport().sequence.borrow().len(), 2);
        assert_eq!(
            first_context.bot_identity.as_ref().unwrap().verified_at_ms,
            1_000,
            "the durable copy keeps the shared verification instant"
        );

        // Another repository in the same deployment hits the shared entry and
        // spends no `/app` or `/users` read.
        let (mut second_session, _command, mut second_context) =
            merge_fixture(MergeFixture::default());
        second_session.set_bot_identity_cache(Some(cache.clone()));
        set_test_now(Some(1_001));
        let second =
            run_ready(second_session.cached_bot_identity(&auth, &mut second_context)).unwrap();
        assert_eq!(first, second);
        assert_eq!(second_session.api.transport().sequence.borrow().len(), 0);
        assert_eq!(
            second_context.bot_identity.as_ref().unwrap().verified_at_ms,
            1_000,
            "a shared hit must not extend or reset the TTL"
        );

        let newer = CachedBotIdentity {
            app_id: 5,
            identity: BotIdentity::new(4747, "newer-app-slug").unwrap(),
            verified_at_ms: 1_001,
        };
        second_context.bot_identity = Some(newer.clone());
        assert_eq!(
            run_ready(second_session.cached_bot_identity(&auth, &mut second_context)).unwrap(),
            newer.identity,
            "an older shared hit cannot overwrite the verified durable entry"
        );
        assert_eq!(second_context.bot_identity, Some(newer));
        assert!(second_session.api.transport().sequence.borrow().is_empty());

        // At the five-minute TTL boundary the shared entry is stale.
        set_test_now(Some(1_000 + crate::coordinator::APP_IDENTITY_CACHE_MS));
        let (mut third_session, _command, mut third_context) =
            merge_fixture(MergeFixture::default());
        third_session.set_bot_identity_cache(Some(cache.clone()));
        let third =
            run_ready(third_session.cached_bot_identity(&auth, &mut third_context)).unwrap();
        assert_eq!(first, third);
        assert_eq!(third_session.api.transport().sequence.borrow().len(), 2);
        set_test_now(None);
    }

    #[test]
    fn lost_response_never_repeats_put_after_handoff() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            lose_response: true,
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let transport = session.api.transport();
        let denied = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |stage, _| stage == SquashCheckpoint::Gate,
        ))
        .unwrap();
        assert!(matches!(denied, CommandExecution::SquashPreflightVetoed));
        assert_eq!(transport.sent.get(), 0);
        let _ = take_test_logs();
        let result = run_ready(session.execute_guarded(
            &auth,
            &command,
            2,
            &mut context,
            false,
            async |_, _| {
                assert_eq!(transport.sent.get(), 0);
                true
            },
        ))
        .unwrap();
        assert!(matches!(result, CommandExecution::Retry(_)));
        assert!(context.squash_refusals.is_empty());
        let logs = take_test_logs();
        assert_eq!(logs.len(), 1);
        let log: serde_json::Value = serde_json::from_str(&logs[0]).unwrap();
        assert_eq!(log["event"], "outbox_result");
        assert_eq!(log["result"], "retry");
        // No non-2xx record for the PUT: the adapter returned no response.
        // The result can still carry metadata from another request in the work.
        assert_ne!(log["http_status"], 405);
        assert_ne!(log["http_status"], 422);
        for seq in 3..6 {
            let result = run_ready(session.execute_guarded(
                &auth,
                &command,
                seq,
                &mut context,
                true,
                async |_, _| {
                    panic!("recovery attempted a second handoff");
                },
            ))
            .unwrap();
            // No PUT can be repeated, but a conclusive open/unmerged read
            // returns to validation instead of burning the retry cap.
            assert_eq!(
                result,
                CommandExecution::Settle(CommandOutcome::RevalidateChecks)
            );
        }
        assert_eq!(transport.sent.get(), 1);
    }

    #[test]
    fn five_xx_read_back_returns_to_real_validation_then_next_put_merges() {
        use crate::coordinator::{OutboxPhase, PullRequestFetch, WorkOp};

        set_test_now(Some(302));
        let (mut queue, work, merge) = ready_merge_after_unfreeze();
        crate::coordinator::coordinator_tests::record_merge_intent(&mut queue, &merge);
        let auth = Auth::installation_token("test-only");
        let (session, mut context) = merge_session(
            &merge,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                refuse_puts: std::cell::Cell::new(1),
                refuse_status: std::cell::Cell::new(500),
                refuse_message: std::cell::Cell::new("temporary server failure"),
                ..Default::default()
            },
        );
        let transport = session.api.transport();
        let pending = BTreeSet::new();

        // The real first attempt reaches Gate and Handoff, then the PUT
        // returns 5xx. The coordinator persists the ambiguous result exactly
        // as production does.
        let first = run_ready(session.execute_guarded(
            &auth,
            &merge,
            work.seq,
            &mut context,
            false,
            async |stage, checkpoint_context| {
                queue.checkpoint_squash(merge.id, work.seq, stage, &pending, checkpoint_context)
            },
        ))
        .unwrap();
        assert!(matches!(first, CommandExecution::Retry(_)));
        assert_eq!(transport.sent.get(), 0);
        assert_eq!(transport.merge_puts.borrow().len(), 1);
        assert_eq!(*transport.gate_writes.borrow(), ["success", "failure"]);
        assert!(!context.merges[&merge.id].gate_may_be_green);
        queue.merge_squash_result_context(&merge, &context);
        queue.session_mut().branches.clone_from(&context.branches);
        queue
            .session_mut()
            .check_runs
            .clone_from(&context.check_runs);
        queue
            .apply_work(302, work.key, WorkResult::Command(Ok(first)))
            .unwrap();
        assert_eq!(
            queue.state().outbox[&merge.id].phase,
            OutboxPhase::Ambiguous
        );

        // The next alarm issues the real read-first recovery. Its real
        // queue_api result is applied to the same coordinator.
        let mut at = 302;
        let (recovery_work, recovery_command) = loop {
            let Some(work) = queue.on_alarm(at) else {
                at = queue
                    .next_alarm_at_ms(at)
                    .expect("recovery work must stay wakeable");
                continue;
            };
            match &work.op {
                WorkOp::Command(command) if command.id == merge.id => {
                    assert!(work.recovery);
                    let command = command.clone();
                    break (work, command);
                }
                WorkOp::Command(_) => {
                    queue
                        .apply_work(
                            at,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Settle(
                                CommandOutcome::Completed,
                            ))),
                        )
                        .unwrap();
                }
                WorkOp::VerifyDefaultBranch => {
                    let bound = queue.state().config.base.clone();
                    queue
                        .apply_work(at, work.key, WorkResult::DefaultBranch(Ok(bound)))
                        .unwrap();
                }
                WorkOp::ObserveQueue => {
                    queue
                        .apply_work(at, work.key, WorkResult::Queue(Ok(Vec::new())))
                        .unwrap();
                }
                WorkOp::ObservePullRequest { number } => {
                    let active = queue.state().core.active.as_ref().expect("active PR");
                    let observation = PullRequestObservation {
                        number: *number,
                        state: PrState::Open,
                        draft: false,
                        base_ref: queue.state().config.base.clone(),
                        base_repo_full_name: "acme/demo".into(),
                        head_repo_full_name: "acme/demo".into(),
                        head_sha: active.pr_head_sha.clone(),
                        base_sha: active.base_sha.clone().unwrap_or_default(),
                        labels: BTreeSet::from(["queue".to_owned()]),
                        head_actor: HeadActor::External,
                        seq: work.seq,
                    };
                    queue
                        .apply_work(
                            at,
                            work.key,
                            WorkResult::PullRequest(PullRequestFetch::Found(observation)),
                        )
                        .unwrap();
                }
                other => panic!("unexpected work while awaiting recovery: {other:?}"),
            }
        };
        let mut context = queue.session().clone();
        let replayed = run_ready(session.execute_guarded(
            &auth,
            &recovery_command,
            recovery_work.seq,
            &mut context,
            true,
            async |stage, checkpoint_context| {
                queue.checkpoint_squash(
                    recovery_command.id,
                    recovery_work.seq,
                    stage,
                    &pending,
                    checkpoint_context,
                )
            },
        ))
        .unwrap();
        assert_eq!(
            replayed,
            CommandExecution::Settle(CommandOutcome::RevalidateChecks)
        );
        assert_eq!(transport.sent.get(), 0, "recovery must not repeat the PUT");
        assert_eq!(transport.merge_puts.borrow().len(), 1);
        queue.merge_squash_result_context(&recovery_command, &context);
        queue
            .apply_work(at, recovery_work.key, WorkResult::Command(Ok(replayed)))
            .unwrap();
        assert!(!queue.is_blocked());
        assert!(queue.state().core.paused.is_none());
        assert!(matches!(
            queue.state().core.active.as_ref().unwrap().phase,
            mergespan_core::CandidatePhase::Validating
        ));
        assert!(!queue.state().outbox.contains_key(&merge.id));

        // Fresh validation must issue its own command. Drive the real
        // coordinator phases; the read commands only deliver synthetic
        // observations because their queue_api counterparts are covered
        // separately.
        let tree = "d".repeat(40);
        let (next_work, next) = loop {
            let Some(work) = queue.on_alarm(at) else {
                at = queue
                    .next_alarm_at_ms(at)
                    .expect("validation work must stay wakeable");
                continue;
            };
            match &work.op {
                WorkOp::Command(command)
                    if matches!(command.action, Action::MergePullRequest { .. }) =>
                {
                    assert_ne!(
                        command.id, merge.id,
                        "validation must issue a fresh merge command"
                    );
                    let command = command.clone();
                    break (work, command);
                }
                WorkOp::Command(command)
                    if matches!(&command.action, Action::VerifyCandidateChecks { .. }) =>
                {
                    let Action::VerifyCandidateChecks { candidate_sha } = &command.action else {
                        unreachable!("matched verify candidate checks")
                    };
                    let event = Event::ChecksObserved(ChecksObservation {
                        pr: command.pr,
                        generation: command.generation,
                        candidate_sha: candidate_sha.clone(),
                        checks: vec![CheckObservation {
                            name: "build".into(),
                            head_sha: candidate_sha.clone(),
                            source: CheckSource::GitHubActions,
                            started_at_ms: 0,
                            status: CoreCheckStatus::Completed {
                                conclusion: CoreConclusion::Success,
                            },
                            details_url: None,
                        }],
                        seq: work.seq,
                    });
                    queue
                        .apply_work(
                            at,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Event(event))),
                        )
                        .unwrap();
                }
                WorkOp::Command(command)
                    if matches!(&command.action, Action::VerifyMergeReadiness { .. }) =>
                {
                    let Action::VerifyMergeReadiness {
                        head_sha,
                        base_sha,
                        candidate_sha,
                        ..
                    } = &command.action
                    else {
                        unreachable!("matched verify merge readiness")
                    };
                    let observation = PullRequestObservation {
                        number: command.pr,
                        state: PrState::Open,
                        draft: false,
                        base_ref: "main".into(),
                        base_repo_full_name: "acme/demo".into(),
                        head_repo_full_name: "acme/demo".into(),
                        head_sha: head_sha.clone(),
                        base_sha: base_sha.clone(),
                        labels: BTreeSet::from(["queue".to_owned()]),
                        head_actor: HeadActor::External,
                        seq: work.seq,
                    };
                    let event = Event::MergeReadinessObserved(MergeReadinessObservation {
                        request_id: command.id,
                        pr: command.pr,
                        generation: command.generation,
                        pull_request: observation,
                        base_sha: base_sha.clone(),
                        candidate_ref_sha: candidate_sha.clone(),
                        candidate_tree_sha: tree.clone(),
                    });
                    queue
                        .apply_work(
                            at,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Event(event))),
                        )
                        .unwrap();
                }
                WorkOp::Command(_) => {
                    queue
                        .apply_work(
                            at,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Settle(
                                CommandOutcome::Completed,
                            ))),
                        )
                        .unwrap();
                }
                WorkOp::VerifyDefaultBranch => {
                    let bound = queue.state().config.base.clone();
                    queue
                        .apply_work(at, work.key, WorkResult::DefaultBranch(Ok(bound)))
                        .unwrap();
                }
                WorkOp::ObserveQueue => {
                    queue
                        .apply_work(at, work.key, WorkResult::Queue(Ok(Vec::new())))
                        .unwrap();
                }
                WorkOp::ObservePullRequest { number } => {
                    let active = queue.state().core.active.as_ref().expect("active PR");
                    let observation = PullRequestObservation {
                        number: *number,
                        state: PrState::Open,
                        draft: false,
                        base_ref: queue.state().config.base.clone(),
                        base_repo_full_name: "acme/demo".into(),
                        head_repo_full_name: "acme/demo".into(),
                        head_sha: active.pr_head_sha.clone(),
                        base_sha: active.base_sha.clone().unwrap_or_default(),
                        labels: BTreeSet::from(["queue".to_owned()]),
                        head_actor: HeadActor::External,
                        seq: work.seq,
                    };
                    queue
                        .apply_work(
                            at,
                            work.key,
                            WorkResult::PullRequest(PullRequestFetch::Found(observation)),
                        )
                        .unwrap();
                }
                other => panic!("unexpected work during validation: {other:?}"),
            }
        };

        // The fresh command from the real coordinator publishes the gate,
        // re-reads PR/refs, and sends the successful PUT.
        assert_eq!(transport.sent.get(), 0);
        assert_eq!(transport.merge_puts.borrow().len(), 1);
        let requests_before = transport.requests.borrow().len();
        session.record_intent(&next, queue.session_mut()).unwrap();
        let mut next_context = queue.session().clone();
        let merged = run_ready(session.execute_guarded(
            &auth,
            &next,
            next_work.seq,
            &mut next_context,
            false,
            async |stage, checkpoint_context| {
                queue.checkpoint_squash(next.id, next_work.seq, stage, &pending, checkpoint_context)
            },
        ))
        .unwrap();
        assert!(
            matches!(
                merged,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged {
                    ref merge_sha,
                    ref parent_sha,
                    ref tree_sha,
                }) if merge_sha == &"e".repeat(40)
                    && parent_sha == &"a".repeat(40)
                    && tree_sha == &"d".repeat(40)
            ),
            "{merged:?}"
        );
        assert_eq!(transport.sent.get(), 1);
        assert_eq!(transport.merge_puts.borrow().len(), 2);
        assert_eq!(
            *transport.gate_writes.borrow(),
            ["success", "failure", "success"]
        );
        // The gate PATCH is immediately followed by the PR, candidate-ref and
        // base freshness reads, and only then by the replayed PUT.
        let requests = transport.requests.borrow();
        let fresh = &requests[requests_before..];
        let put = fresh
            .iter()
            .position(|(method, _)| *method == Method::Put)
            .expect("fresh command must send a PUT");
        assert_eq!(fresh[put - 5].0, Method::Patch);
        assert!(fresh[put - 5].1.ends_with("/check-runs/99"));
        assert_eq!(fresh[put - 4].0, Method::Get);
        assert!(fresh[put - 4].1.ends_with("/pulls/7"));
        assert_eq!(fresh[put - 3].0, Method::Get);
        assert!(fresh[put - 3]
            .1
            .ends_with("/branches/mergespan%2Fqueue%2F7"));
        assert_eq!(fresh[put - 2].0, Method::Get);
        assert!(fresh[put - 2].1.ends_with("/branches/main"));
        assert_eq!(fresh[put - 1].0, Method::Get);
        assert!(fresh[put - 1].1.ends_with("/repos/acme/demo"));
        *queue.session_mut() = next_context;
        queue
            .apply_work(at, next_work.key, WorkResult::Command(Ok(merged)))
            .unwrap();
        assert!(queue.state().core.active.is_none());
        assert_eq!(queue.state().core.pull_requests[&7].state, PrState::Merged);
        assert!(!queue.is_blocked());
        set_test_now(None);
    }

    #[test]
    fn recovery_read_back_that_is_not_conclusive_stays_read_back_only() {
        let auth = Auth::installation_token("test-only");

        // An acknowledged merge SHA with the PR still unmerged can converge.
        let (session, command, mut context) = merge_fixture(MergeFixture {
            merged_base: Some("main"),
            ..Default::default()
        });
        context.merges.get_mut(&command.id).unwrap().accepted_sha = Some("f".repeat(40));
        let transport = session.api.transport();
        let result =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, true))
                .unwrap();
        assert!(
            matches!(result, CommandExecution::Retry(ref message) if message.contains("only read-back"))
        );
        assert_eq!(transport.sent.get(), 0);

        // A closed but unmerged PR is not proof that a new squash is safe.
        let (session, command, mut context) = merge_fixture(MergeFixture {
            pr_state: Some("closed"),
            ..Default::default()
        });
        let transport = session.api.transport();
        let result =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, true))
                .unwrap();
        assert!(
            matches!(result, CommandExecution::Retry(ref message) if message.contains("only read-back"))
        );
        assert_eq!(transport.sent.get(), 0);

        // A possibly green gate must be revoked before a conclusive read can
        // return to validation; an unconfirmed revocation stays fail-closed.
        let (session, command, mut context) = merge_fixture(MergeFixture {
            fail_revoke: std::cell::Cell::new(true),
            ..Default::default()
        });
        context
            .merges
            .get_mut(&command.id)
            .unwrap()
            .gate_may_be_green = true;
        let transport = session.api.transport();
        let result =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, true))
                .unwrap();
        assert!(
            matches!(result, CommandExecution::Retry(ref message) if message.contains("Could not confirm"))
        );
        assert_eq!(transport.sent.get(), 0);

        // A failed read cannot rule out a merge by another actor.
        let (session, command, mut context) = merge_fixture(MergeFixture::default());
        session.api.transport().fail_next_pull.set(true);
        let result =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, true))
                .unwrap();
        assert!(
            matches!(result, CommandExecution::Retry(ref message) if message.contains("only read-back"))
        );
        assert_eq!(session.api.transport().sent.get(), 0);
    }

    #[test]
    fn crash_after_green_revokes_first_even_if_a_rerun_is_pending() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            crash_after_green: true,
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let transport = session.api.transport();
        let mut persisted = String::new();
        {
            let mut future = std::pin::pin!(session.execute_guarded(
                &auth,
                &command,
                1,
                &mut context,
                false,
                async |stage, context| {
                    assert_eq!(stage, SquashCheckpoint::Gate);
                    assert!(transport.gate_writes.borrow().is_empty());
                    let mut checkpoint = context.clone();
                    checkpoint
                        .merges
                        .get_mut(&command.id)
                        .unwrap()
                        .gate_may_be_green = true;
                    persisted = serde_json::to_string(&checkpoint).unwrap();
                    true
                }
            ));
            assert_eq!(
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            );
        }
        assert_eq!(*transport.gate_writes.borrow(), ["success"]);
        let mut restored: SessionContext = serde_json::from_str(&persisted).unwrap();
        transport.rerun.set(true);
        transport.fail_revoke.set(true);
        transport.expect_revoke_first.set(true);
        let failed =
            run_ready(session.execute_with_recovery(&auth, &command, 2, &mut restored, false))
                .unwrap();
        assert!(matches!(failed, CommandExecution::Retry(_)));
        assert!(restored.merges[&command.id].gate_may_be_green);

        transport.expect_revoke_first.set(true);
        let revoked =
            run_ready(session.execute_with_recovery(&auth, &command, 3, &mut restored, false))
                .unwrap();
        assert!(matches!(revoked, CommandExecution::SquashPreflightVetoed));
        assert!(!restored.merges[&command.id].gate_may_be_green);
        let pending = run_ready(session.execute_guarded(
            &auth,
            &command,
            4,
            &mut restored,
            false,
            async |_, _| {
                panic!("queued replacement reached authorization");
            },
        ))
        .unwrap();
        assert!(matches!(
            pending,
            CommandExecution::Settle(CommandOutcome::RevalidateChecks)
        ));
        assert_eq!(
            *transport.gate_writes.borrow(),
            ["success", "failure", "failure"]
        );
        assert_eq!(transport.sent.get(), 0);
    }

    #[test]
    fn gate_success_patch_carries_validation_passed_text_and_full_output() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            merged_base: Some("main"),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
        ));
        let transport = session.api.transport();
        assert_eq!(*transport.gate_writes.borrow(), ["success"]);
        let updates = transport.gate_updates.borrow();
        assert_eq!(updates.len(), 1);
        let success = &updates[0];
        assert_eq!(success["status"], "completed");
        assert_eq!(success["conclusion"], "success");
        assert_eq!(
            success["output"]["title"],
            "Validation passed; merge pending"
        );
        assert_eq!(
            success["output"]["summary"],
            "Candidate verified; authorizing the guarded squash"
        );
        assert_eq!(
            success["details_url"], "https://github.com/acme/demo/pull/7",
            "a PATCH replaces a stale link with a legitimate PR URL, never null"
        );
        assert_eq!(transport.sent.get(), 1);
    }

    #[test]
    fn candidate_change_denial_never_leaves_green_or_sends_put() {
        for interrupted_at in [SquashCheckpoint::Gate, SquashCheckpoint::Handoff] {
            let (session, command, mut context) = merge_fixture(MergeFixture {
                attempt: 1,
                ..Default::default()
            });
            let auth = Auth::installation_token("test-only");
            let transport = session.api.transport();
            let outcome = run_ready(session.execute_guarded(
                &auth,
                &command,
                1,
                &mut context,
                false,
                async |stage, _| stage != interrupted_at,
            ))
            .unwrap();
            assert!(matches!(outcome, CommandExecution::SquashPreflightVetoed));
            assert!(!context.merges[&command.id].gate_may_be_green);
            let expected: &[&str] = if interrupted_at == SquashCheckpoint::Gate {
                &[]
            } else {
                &["success", "failure"]
            };
            assert_eq!(*transport.gate_writes.borrow(), expected);
            assert_eq!(transport.sent.get(), 0);
        }

        // The same veto through the real coordinator checkpoints: an
        // unprocessed new-push or urgent-label hint observed before the
        // handoff blocks the old green gate and persists that revocation
        // without ever sending a PUT. Once processed, an urgent label only
        // queues behind the active candidate.
        for urgent in [false, true] {
            set_test_now(Some(302));
            let (mut queue, work, command) = ready_merge_after_unfreeze();
            crate::coordinator::coordinator_tests::record_merge_intent(&mut queue, &command);
            let (session, mut context) = merge_session(
                &command,
                MergeFixture {
                    attempt: 1,
                    merged_base: Some("main"),
                    ..Default::default()
                },
            );
            let transport = session.api.transport();
            let auth = Auth::installation_token("test-only");
            let pending = std::collections::BTreeSet::new();
            let outcome = run_ready(session.execute_guarded(
                &auth,
                &command,
                work.seq,
                &mut context,
                false,
                async |stage, checkpoint_context| {
                    if stage == SquashCheckpoint::Handoff {
                        if urgent {
                            queue.on_webhook_hint(
                                303,
                                WebhookHint::PullRequestLabel {
                                    number: 2,
                                    activity: crate::coordinator::LabelActivity {
                                        login: Some("alice".into()),
                                        added: true,
                                        head_sha: "b".repeat(40),
                                        label: Some("urgent".into()),
                                    },
                                },
                            );
                        } else {
                            queue.on_webhook_hint(303, WebhookHint::PullRequest { number: 7 });
                        }
                    }
                    queue.checkpoint_squash(
                        command.id,
                        work.seq,
                        stage,
                        &pending,
                        checkpoint_context,
                    )
                },
            ))
            .unwrap();
            assert!(
                matches!(outcome, CommandExecution::SquashPreflightVetoed),
                "urgent={urgent}: {outcome:?}"
            );
            assert_eq!(
                *transport.gate_writes.borrow(),
                ["success".to_owned(), "failure".to_owned()],
                "urgent={urgent}: the old green must be overwritten with failure"
            );
            assert_eq!(transport.sent.get(), 0);
            assert!(transport.merge_puts.borrow().is_empty());
            *queue.session_mut() = context;
            assert!(
                !queue.session().merges[&command.id].gate_may_be_green,
                "urgent={urgent}: the revoked gate must be persisted before handoff"
            );
            set_test_now(None);
        }
    }

    #[test]
    fn replay_of_uncertain_squash_revokes_green_without_another_merge() {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        let api = GitHubApi::new(UnmergedTransport(Default::default()), NeverSign);
        let session = QueueSession::new(
            api,
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let (a, b, c, tree) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        );
        let branch = candidate_branch(7);
        let command = Command {
            id: 4,
            pr: 7,
            generation: 2,
            action: Action::MergePullRequest {
                branch: branch.clone(),
                head_sha: b.clone(),
                base_sha: a.clone(),
                candidate_sha: c.clone(),
                candidate_tree_sha: tree.clone(),
                validation_deadline_at_ms: Some(u64::MAX),
                reuse_pr_head: false,
            },
        };
        let mut context = SessionContext::default();
        context.branches.insert(
            branch,
            BranchIntent {
                pr: 7,
                generation: 2,
                base_sha: a,
                head_sha: b.clone(),
                candidate_sha: Some(c),
                candidate_tree_sha: Some(tree),
            },
        );
        context
            .check_runs
            .insert(check_external_id(5, 7, 2, &b), 99);
        session.record_intent(&command, &mut context).unwrap();
        // The lost Handoff checkpoint left the intent possibly green.
        context
            .merges
            .get_mut(&command.id)
            .unwrap()
            .gate_may_be_green = true;
        let auth = Auth::installation_token("test-only");
        let result = {
            use std::future::Future;
            use std::task::{Context, Poll, Waker};
            let mut future = std::pin::pin!(session.execute_with_recovery(
                &auth,
                &command,
                1,
                &mut context,
                true
            ));
            let Poll::Ready(result) = future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("test transport yielded");
            };
            result.unwrap()
        };
        assert_eq!(
            result,
            CommandExecution::Settle(CommandOutcome::RevalidateChecks)
        );
        assert_eq!(
            *session.api.transport().0.borrow(),
            vec![Method::Get, Method::Patch]
        );
    }

    fn commit(sha: &str, parents: &[&str], tree: &str) -> GitCommit {
        GitCommit {
            sha: sha.into(),
            node_id: None,
            url: None,
            tree: GitShaRef {
                sha: tree.into(),
                url: None,
            },
            message: String::new(),
            parents: parents
                .iter()
                .map(|sha| GitShaRef {
                    sha: (*sha).into(),
                    url: None,
                })
                .collect(),
            author: None,
            committer: None,
        }
    }

    #[test]
    fn external_ids_are_stable_per_attempt_pr_head_and_app() {
        let head = "a".repeat(40);
        assert_eq!(
            check_external_id(123, 7, 3, &head),
            format!("mergespan:123:7:3:{head}")
        );
        assert_ne!(
            check_external_id(123, 7, 3, &head),
            check_external_id(123, 7, 4, &head),
            "a same-head requeue must get a fresh durable identity"
        );
        assert_ne!(
            check_external_id(123, 7, 3, &head),
            check_external_id(124, 7, 3, &head)
        );
        assert_ne!(
            check_external_id(123, 7, 3, &head),
            check_external_id(123, 8, 3, &head)
        );
        assert_eq!(
            legacy_check_external_id(123, 7, &head),
            format!("mergespan:123:7:{head}")
        );
        assert_eq!(
            parse_check_external_id(&check_external_id(123, 7, 3, &head)),
            Some((7, Some(3), head.as_str()))
        );
        assert_eq!(
            parse_check_external_id(&legacy_check_external_id(123, 7, &head)),
            Some((7, None, head.as_str()))
        );
        assert_eq!(parse_check_external_id("mergespan:123:7"), None);
        assert_eq!(parse_check_external_id("other:123:7:3:abc"), None);
    }

    #[test]
    fn pending_legacy_merge_revokes_its_pre_attempt_gate_run() {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        let api = GitHubApi::new(UnmergedTransport(Default::default()), NeverSign);
        let session = QueueSession::new(
            api,
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let (a, b, c, tree) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        );
        let branch = candidate_branch(7);
        let command = Command {
            id: 4,
            pr: 7,
            generation: 2,
            action: Action::MergePullRequest {
                branch: branch.clone(),
                head_sha: b.clone(),
                base_sha: a.clone(),
                candidate_sha: c.clone(),
                candidate_tree_sha: tree.clone(),
                validation_deadline_at_ms: Some(u64::MAX),
                reuse_pr_head: false,
            },
        };
        let mut context = SessionContext::default();
        context.branches.insert(
            branch.clone(),
            BranchIntent {
                pr: 7,
                generation: 2,
                base_sha: a.clone(),
                head_sha: b.clone(),
                candidate_sha: Some(c.clone()),
                candidate_tree_sha: Some(tree.clone()),
            },
        );
        // A checkpoint written before attempt fencing: the intent has no
        // attempt identity and only the pre-attempt gate run id is cached.
        context.merges.insert(
            command.id,
            MergeIntent {
                pr: 7,
                generation: 2,
                branch,
                head_sha: b.clone(),
                base_sha: a,
                candidate_sha: c,
                candidate_tree_sha: tree,
                accepted_sha: None,
                gate_may_be_green: true,
                deadline_skipped_put: false,
                attempt_check_identity: false,
                reuse_pr_head: false,
            },
        );
        context
            .check_runs
            .insert(legacy_check_external_id(5, 7, &b), 99);
        let auth = Auth::installation_token("test-only");
        let result =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, true))
                .unwrap();
        assert_eq!(
            result,
            CommandExecution::Settle(CommandOutcome::RevalidateChecks)
        );
        assert_eq!(
            *session.api.transport().0.borrow(),
            vec![Method::Get, Method::Patch],
            "the exact legacy gate run is revoked, never a latest same-head run"
        );
        assert!(!context.merges[&command.id].gate_may_be_green);
    }

    fn check_run_page(id: u64, external_id: &str, head_sha: &str) -> TransportResponse {
        TransportResponse {
            status: 200,
            body: serde_json::to_vec(&serde_json::json!({
                "total_count": 1,
                "check_runs": [{
                    "id": id,
                    "name": "mergespan",
                    "head_sha": head_sha,
                    "external_id": external_id,
                    "status": "in_progress",
                    "app": {"id": 5, "slug": "mergespan"}
                }]
            }))
            .unwrap(),
            headers: vec![],
        }
    }

    fn empty_check_run_page() -> TransportResponse {
        TransportResponse {
            status: 200,
            body: serde_json::to_vec(&serde_json::json!({"total_count": 0, "check_runs": []}))
                .unwrap(),
            headers: vec![],
        }
    }

    fn publish_command(generation: Generation, state: CheckState, summary: &str) -> Command {
        Command {
            id: generation,
            pr: 7,
            generation,
            action: Action::PublishCheckRun {
                name: CHECK_NAME.into(),
                head_sha: "b".repeat(40),
                state,
                title: None,
                summary: summary.into(),
                details_url: None,
            },
        }
    }

    #[test]
    fn same_head_requeue_gets_a_fresh_check_attempt() {
        let auth = Auth::installation_token("test-only");
        let head = "b".repeat(40);
        let old_external = check_external_id(5, 7, 1, &head);
        let transport = LabelTransport::new(vec![
            // Generation 1: no prior run.
            empty_check_run_page(),
            TransportResponse {
                status: 201,
                body: serde_json::to_vec(&serde_json::json!({
                    "id": 90, "name": "mergespan", "head_sha": head,
                    "external_id": old_external,
                    "status": "in_progress"
                }))
                .unwrap(),
                headers: vec![],
            },
            // Generation 2 at the same head: the reconcile list sees the old
            // attempt run, but its external id is not this attempt's identity.
            check_run_page(90, &old_external, &head),
            TransportResponse {
                status: 201,
                body: serde_json::to_vec(&serde_json::json!({
                    "id": 91, "name": "mergespan", "head_sha": head,
                    "external_id": check_external_id(5, 7, 2, &head),
                    "status": "in_progress"
                }))
                .unwrap(),
                headers: vec![],
            },
        ]);
        let session = label_session(transport);
        let mut context = SessionContext::default();
        assert_eq!(
            run_ready(session.execute(
                &auth,
                &publish_command(1, CheckState::Validating, "Validating merge candidate"),
                1,
                &mut context
            ))
            .unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        assert_eq!(
            run_ready(session.execute(
                &auth,
                &publish_command(2, CheckState::Validating, "Validating merge candidate"),
                2,
                &mut context
            ))
            .unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests.len(), 4, "list/create then list/create");
        assert_eq!(requests[1].method, Method::Post);
        assert_eq!(requests[3].method, Method::Post);
        let first: serde_json::Value =
            serde_json::from_slice(requests[1].body.as_ref().unwrap()).unwrap();
        let second: serde_json::Value =
            serde_json::from_slice(requests[3].body.as_ref().unwrap()).unwrap();
        assert_eq!(first["external_id"], old_external);
        assert_eq!(
            second["external_id"],
            check_external_id(5, 7, 2, &head),
            "a same-head requeue must not reuse the previous attempt's check"
        );
        assert_ne!(first["external_id"], second["external_id"]);
    }

    #[test]
    fn completed_legacy_check_is_not_reused_by_a_same_head_requeue() {
        let auth = Auth::installation_token("test-only");
        let head = "b".repeat(40);
        let legacy = legacy_check_external_id(5, 7, &head);
        let transport = LabelTransport::new(vec![
            // The pre-attempt run is already terminal. It is history: the
            // requeue must neither PATCH it nor adopt it as its own.
            TransportResponse {
                status: 200,
                body: serde_json::to_vec(&serde_json::json!({
                    "total_count": 1,
                    "check_runs": [{
                        "id": 42, "name": "mergespan", "head_sha": head,
                        "external_id": legacy, "status": "completed",
                        "conclusion": "success",
                        "app": {"id": 5, "slug": "mergespan"}
                    }]
                }))
                .unwrap(),
                headers: vec![],
            },
            TransportResponse {
                status: 201,
                body: serde_json::to_vec(&serde_json::json!({
                    "id": 90, "name": "mergespan", "head_sha": head,
                    "external_id": check_external_id(5, 7, 2, &head),
                    "status": "in_progress"
                }))
                .unwrap(),
                headers: vec![],
            },
        ]);
        let session = label_session(transport);
        let mut context = SessionContext {
            check_runs: [(legacy.clone(), 42)].into(),
            ..Default::default()
        };
        assert_eq!(
            run_ready(session.execute(
                &auth,
                &publish_command(2, CheckState::Validating, "Validating merge candidate"),
                2,
                &mut context
            ))
            .unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests.len(), 2, "one list, then create");
        assert_eq!(requests[0].method, Method::Get);
        assert_eq!(requests[1].method, Method::Post);
        let created: serde_json::Value =
            serde_json::from_slice(requests[1].body.as_ref().unwrap()).unwrap();
        assert_eq!(
            created["external_id"],
            check_external_id(5, 7, 2, &head),
            "the requeue keeps its own generation-scoped check"
        );
        assert_eq!(context.check_runs[&check_external_id(5, 7, 2, &head)], 90);
    }

    #[test]
    fn failure_publish_patches_full_output_and_clears_stale_details() {
        let auth = Auth::installation_token("test-only");
        let head = "b".repeat(40);
        let external = check_external_id(5, 7, 1, &head);
        let transport = LabelTransport::new(vec![
            empty_check_run_page(),
            TransportResponse {
                status: 201,
                body: serde_json::to_vec(&serde_json::json!({
                    "id": 90, "name": "mergespan", "head_sha": head,
                    "external_id": external, "status": "completed"
                }))
                .unwrap(),
                headers: vec![],
            },
            // Same generation: the cached attempt run is patched in place.
            TransportResponse {
                status: 200,
                body: serde_json::to_vec(&serde_json::json!({
                    "id": 90, "name": "mergespan", "head_sha": head,
                    "external_id": external, "status": "in_progress"
                }))
                .unwrap(),
                headers: vec![],
            },
        ]);
        let session = label_session(transport);
        let failed = {
            let mut command =
                publish_command(1, CheckState::Failure, "required check `build` failed");
            let Action::PublishCheckRun { details_url, .. } = &mut command.action else {
                unreachable!()
            };
            *details_url = Some("https://ci.example/run/9".into());
            command
        };
        assert_eq!(
            run_ready(session.execute(&auth, &failed, 1, &mut SessionContext::default())).unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        let mut context = SessionContext {
            check_runs: [(check_external_id(5, 7, 1, &head), 90)].into(),
            ..Default::default()
        };
        assert_eq!(
            run_ready(session.execute(
                &auth,
                &publish_command(1, CheckState::Validating, "Validating merge candidate"),
                2,
                &mut context
            ))
            .unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        let requests = session.api.transport().requests.borrow();
        let created: serde_json::Value =
            serde_json::from_slice(requests[1].body.as_ref().unwrap()).unwrap();
        assert_eq!(created["status"], "completed");
        assert_eq!(created["conclusion"], "failure");
        assert_eq!(created["output"]["title"], "Failure");
        assert_eq!(
            created["output"]["summary"],
            "required check `build` failed"
        );
        assert_eq!(created["details_url"], "https://ci.example/run/9");

        assert_eq!(requests[2].method, Method::Patch);
        assert!(requests[2].url.ends_with("/check-runs/90"));
        let patched: serde_json::Value =
            serde_json::from_slice(requests[2].body.as_ref().unwrap()).unwrap();
        assert_eq!(patched["status"], "in_progress");
        assert!(
            patched.get("conclusion").is_none(),
            "an in-progress PATCH omits the non-null conclusion field: {patched}"
        );
        assert_eq!(patched["output"]["title"], "Validating");
        assert_eq!(patched["output"]["summary"], "Validating merge candidate");
        assert_eq!(
            patched["details_url"], "https://github.com/acme/demo/pull/7",
            "the PATCH replaces the stale failure link with a legitimate URL, never null: {patched}"
        );
    }

    #[test]
    fn comment_markers_are_deterministic_and_body_specific() {
        let first = comment_marker(9, 4, "check failed");
        assert_eq!(first, comment_marker(9, 4, "check failed"));
        assert_ne!(first, comment_marker(9, 4, "check timed out"));
        assert_ne!(first, comment_marker(9, 5, "check failed"));
        let marked = marked_comment("check failed", &first);
        assert!(marked.ends_with(&first));
        assert_eq!(marked, marked_comment("check failed", &first));
    }

    #[test]
    fn command_reply_markers_include_the_trigger_comment_not_only_the_body() {
        let body = "@alice Commands: queue, urgent, dequeue, refresh, help.";
        let first = comment_reply_marker(9, 4, 11, body);
        assert_eq!(first, comment_reply_marker(9, 4, 11, body));
        assert_ne!(first, comment_reply_marker(9, 4, 12, body));
        assert_ne!(first, comment_marker(9, 4, body));
        let marked = marked_comment(body, &first);
        assert!(marked.starts_with(body));
        assert!(marked.ends_with(&first));
    }

    struct StatusTransport {
        responses: std::cell::RefCell<
            std::collections::VecDeque<Result<TransportResponse, TransportError>>,
        >,
        requests: std::cell::RefCell<Vec<TransportRequest>>,
    }

    impl StatusTransport {
        fn new(responses: Vec<Result<TransportResponse, TransportError>>) -> Self {
            Self {
                responses: std::cell::RefCell::new(responses.into()),
                requests: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl Transport for StatusTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.requests.borrow_mut().push(request);
            self.responses
                .borrow_mut()
                .pop_front()
                .expect("unexpected status comment request")
        }
    }

    fn status_session(transport: StatusTransport) -> QueueSession<StatusTransport, NeverSign> {
        QueueSession::new(
            GitHubApi::new(transport, NeverSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            Config::from_toml("required_checks=['build']\nsame_repo_only=true").unwrap(),
        )
        .unwrap()
    }

    fn status_body(updated_at_ms: u64) -> String {
        mergespan_core::StatusSnapshot {
            pr: 7,
            state: mergespan_core::StatusState::Queued,
            reason: mergespan_core::StatusReason::Queued,
            head_sha: "b".repeat(40),
            candidate_sha: None,
            merge_sha: None,
            merge_verified: false,
            position: Some(1),
            urgent: false,
            wait_reason: None,
            checks: Vec::new(),
            failures: Vec::new(),
            check_failure: None,
            base_check_failure: None,
            reason_summary: None,
            next_action: None,
            hold: None,
            updated_at_ms,
        }
        .comment_body()
    }

    fn status_command(generation: Generation, body: String) -> Command {
        Command {
            id: generation,
            pr: 7,
            generation,
            action: Action::Comment {
                body,
                reply_to: None,
                check_failure: None,
            },
        }
    }

    fn issue_comment(id: u64, app_id: u64, body: &str) -> serde_json::Value {
        // Real REST responses never make the bot user id equal the App id.
        // Authorship is proven only by `performed_via_github_app`.
        serde_json::json!({
            "id": id,
            "body": body,
            "user": {"id": 9000 + app_id, "login": if app_id == 5 { "mergespan[bot]" } else { "someone" }},
            "performed_via_github_app": if app_id == 0 { serde_json::Value::Null } else { serde_json::json!({"id": app_id}) }
        })
    }

    fn issue_comment_user_only(id: u64, user_id: u64, body: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "body": body,
            "user": {"id": user_id, "login": "mergespan[bot]"},
            "performed_via_github_app": null
        })
    }

    fn comments_page(comments: Vec<serde_json::Value>) -> TransportResponse {
        TransportResponse {
            status: 200,
            body: serde_json::to_vec(&comments).unwrap(),
            headers: vec![],
        }
    }

    fn comment_ok(id: u64, body: &str) -> TransportResponse {
        TransportResponse {
            status: 200,
            body: serde_json::to_vec(&serde_json::json!({"id": id, "body": body})).unwrap(),
            headers: vec![],
        }
    }

    fn execute_status_test(
        session: &QueueSession<StatusTransport, NeverSign>,
        auth: &Auth,
        command: &Command,
        context: &mut SessionContext,
    ) -> CommandExecution {
        run_ready(session.execute_dispatch(
            auth,
            command,
            1,
            context,
            false,
            async |_, _| false,
            async |_| true,
        ))
        .unwrap()
    }

    #[test]
    fn status_comment_edits_the_real_app_authored_marker() {
        let auth = Auth::installation_token("test-only");
        let old = status_body(1);
        let new = status_body(2);
        let transport = StatusTransport::new(vec![
            Ok(comments_page(vec![issue_comment(100, 5, &old)])),
            Ok(comment_ok(100, &new)),
        ]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        assert_eq!(
            run_ready(session.execute(&auth, &status_command(1, new.clone()), 1, &mut context))
                .unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, Method::Get);
        assert_eq!(requests[1].method, Method::Patch);
        assert!(requests[1].url.ends_with("/issues/comments/100"));
        let posted: serde_json::Value =
            serde_json::from_slice(requests[1].body.as_ref().unwrap()).unwrap();
        assert_eq!(posted["body"], new);
        let intent = &context.status_comments[&7];
        assert_eq!(intent.comment_id, Some(100));
        assert_eq!(intent.generation, 1);
    }

    #[test]
    fn status_comment_reuses_the_comment_when_the_create_response_is_lost() {
        let auth = Auth::installation_token("test-only");
        let body = status_body(1);
        let transport = StatusTransport::new(vec![
            Ok(comments_page(vec![])),
            Err(TransportError::new("create response lost")),
            Ok(comments_page(vec![issue_comment(100, 5, &body)])),
            Ok(comment_ok(100, &body)),
        ]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        let command = status_command(1, body.clone());
        assert!(matches!(
            execute_status_test(&session, &auth, &command, &mut context),
            CommandExecution::Retry(_)
        ));
        assert_eq!(
            context.status_comments[&7].ambiguous_create,
            Some(1),
            "the lost create stays durably claimed"
        );
        assert_eq!(
            run_ready(session.execute(&auth, &command, 2, &mut context)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        assert_eq!(context.status_comments[&7].comment_id, Some(100));
        assert_eq!(context.status_comments[&7].ambiguous_create, None);
        let requests = session.api.transport().requests.borrow();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.method == Method::Post)
                .count(),
            1,
            "the second attempt must reconcile the lost create instead of posting again"
        );
        assert_eq!(requests.last().unwrap().method, Method::Patch);
    }

    #[test]
    fn legacy_gate_revocation_targets_the_pre_attempt_run() {
        let auth = Auth::installation_token("test-only");
        let head = "b".repeat(40);
        let legacy = legacy_check_external_id(5, 7, &head);
        let merge_command_id = 41;
        let revocation_id = 77;
        let intent = MergeIntent {
            pr: 7,
            generation: 2,
            branch: candidate_branch(7),
            head_sha: head.clone(),
            base_sha: "a".repeat(40),
            candidate_sha: "c".repeat(40),
            candidate_tree_sha: "d".repeat(40),
            accepted_sha: None,
            gate_may_be_green: true,
            deadline_skipped_put: false,
            // A pending merge persisted before attempt fencing owns the
            // pre-attempt run, not the generation-fenced key.
            attempt_check_identity: false,
            reuse_pr_head: false,
        };
        let mut context = SessionContext::default();
        context.merges.insert(merge_command_id, intent);
        context.check_runs.insert(legacy.clone(), 42);
        context
            .revocation_merges
            .insert(revocation_id, merge_command_id);
        let run = |status, conclusion| TransportResponse {
            status: 200,
            body: serde_json::to_vec(&serde_json::json!({
                "id": 42, "name": "mergespan", "head_sha": head, "status": status,
                "conclusion": conclusion, "external_id": legacy, "app": {"id": 5}
            }))
            .unwrap(),
            headers: vec![],
        };
        let transport = LabelTransport::new(vec![
            run("completed", "success"),
            run("completed", "failure"),
        ]);
        let session = label_session(transport);
        let command = Command {
            id: revocation_id,
            pr: 7,
            generation: 2,
            action: Action::PublishCheckRun {
                name: CHECK_NAME.into(),
                head_sha: head.clone(),
                state: CheckState::Failure,
                title: None,
                summary: "MergeSpan revoked the merge authorization before resuming the queue"
                    .into(),
                details_url: None,
            },
        };
        assert_eq!(
            run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        let requests = session.api.transport().requests.borrow();
        assert_eq!(
            requests.len(),
            2,
            "verify the cached legacy id, then patch it"
        );
        assert_eq!(requests[0].method, Method::Get);
        assert_eq!(requests[1].method, Method::Patch);
        assert!(
            requests
                .iter()
                .all(|request| request.url.ends_with("/check-runs/42")),
            "must revoke the exact legacy gate run"
        );
        assert!(
            context.check_runs.contains_key(&legacy),
            "the legacy identity is retained after revocation"
        );
    }

    #[test]
    fn legacy_gate_revocation_with_a_missing_intent_fails_closed() {
        let auth = Auth::installation_token("test-only");
        let mut context = SessionContext::default();
        context.revocation_merges.insert(77, 41);
        let transport = LabelTransport::new(vec![]);
        let session = label_session(transport);
        let command = Command {
            id: 77,
            pr: 7,
            generation: 2,
            action: Action::PublishCheckRun {
                name: CHECK_NAME.into(),
                head_sha: "b".repeat(40),
                state: CheckState::Failure,
                title: None,
                summary: "revoked".into(),
                details_url: None,
            },
        };
        assert!(matches!(
            run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap(),
            CommandExecution::Blocked(_)
        ));
        assert!(
            session.api.transport().requests.borrow().is_empty(),
            "a missing identity never falls back to a new key"
        );
    }

    #[test]
    fn status_comment_never_duplicates_after_a_lost_create_with_an_empty_read() {
        let auth = Auth::installation_token("test-only");
        let body = status_body(1);
        // The POST reaches GitHub but the response is lost; the next complete
        // list is still empty. Missing comment is preferred to a duplicate.
        let transport = StatusTransport::new(vec![
            Ok(comments_page(vec![])),
            Err(TransportError::new("create response lost")),
            Ok(comments_page(vec![])),
        ]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        let command = status_command(1, body);
        assert!(matches!(
            execute_status_test(&session, &auth, &command, &mut context),
            CommandExecution::Retry(_)
        ));
        assert_eq!(context.status_comments[&7].ambiguous_create, Some(1));
        assert!(matches!(
            run_ready(session.execute(&auth, &command, 2, &mut context)).unwrap(),
            CommandExecution::Retry(_)
        ));
        assert_eq!(context.status_comments[&7].ambiguous_create, Some(1));
        let requests = session.api.transport().requests.borrow();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.method == Method::Post)
                .count(),
            1,
            "an empty follow-up list must never trigger a second POST"
        );
        assert_eq!(requests.len(), 3, "create then reconcile read only");
    }

    #[test]
    fn status_comment_recovery_replay_never_creates_from_an_empty_list() {
        let auth = Auth::installation_token("test-only");
        let body = status_body(1);
        // A restart replays the command as recovery. Even with no persisted
        // claim, an empty list is not proof the earlier POST did not land.
        let transport = StatusTransport::new(vec![Ok(comments_page(vec![]))]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        assert!(matches!(
            run_ready(session.execute_with_recovery(
                &auth,
                &status_command(1, body),
                1,
                &mut context,
                true
            ))
            .unwrap(),
            CommandExecution::Retry(_)
        ));
        assert_eq!(
            session.api.transport().requests.borrow().len(),
            1,
            "recovery only lists; it never creates"
        );
        assert!(context.status_comments.is_empty());
    }

    #[test]
    fn status_comment_requires_app_authorship_not_the_bot_user_id() {
        let auth = Auth::installation_token("test-only");
        let body = status_body(1);
        // The bot user id equals the configured App id, but the comment has no
        // App metadata. It must not be adopted or duplicated.
        let user_only = issue_comment_user_only(100, 5, &body);
        let transport = StatusTransport::new(vec![Ok(comments_page(vec![user_only]))]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        assert!(matches!(
            run_ready(session.execute(&auth, &status_command(1, body), 1, &mut context)).unwrap(),
            CommandExecution::Retry(_)
        ));
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, Method::Get);
        assert!(
            requests
                .iter()
                .all(|request| request.method != Method::Post && request.method != Method::Patch),
            "unknown ownership never edits or creates: {requests:?}"
        );
    }

    #[test]
    fn status_comment_edits_a_different_bot_user_id_with_the_app_field() {
        let auth = Auth::installation_token("test-only");
        let old = status_body(1);
        let new = status_body(2);
        // Real REST: the App field carries the App id; user.id is the bot id.
        let transport = StatusTransport::new(vec![
            Ok(comments_page(vec![issue_comment(100, 5, &old)])),
            Ok(comment_ok(100, &new)),
        ]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        assert_eq!(
            run_ready(session.execute(&auth, &status_command(1, new), 1, &mut context)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        assert_eq!(
            session.api.transport().requests.borrow()[1].method,
            Method::Patch
        );
        assert_eq!(context.status_comments[&7].comment_id, Some(100));
    }

    #[test]
    fn status_comment_retry_is_deduplicated_by_confirmed_body() {
        let auth = Auth::installation_token("test-only");
        let body = status_body(1);
        let transport =
            StatusTransport::new(vec![Ok(comments_page(vec![])), Ok(comment_ok(100, &body))]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        let command = status_command(1, body);
        assert_eq!(
            execute_status_test(&session, &auth, &command, &mut context),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        assert_eq!(
            run_ready(session.execute(&auth, &command, 2, &mut context)).unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        assert_eq!(
            session.api.transport().requests.borrow().len(),
            2,
            "an unchanged body is not rewritten"
        );
    }

    #[test]
    fn status_comment_ignores_forged_and_legacy_markers() {
        let auth = Auth::installation_token("test-only");
        let body = status_body(1);
        let forged = status_body(9);
        let legacy = "legacy\n\n<!-- mergespan:5:7:deadbeef -->".to_owned();
        let transport = StatusTransport::new(vec![
            Ok(comments_page(vec![
                issue_comment(90, 9, &forged),
                issue_comment(91, 5, &legacy),
                serde_json::json!({
                    "id": 92, "body": forged,
                    "user": {"id": 42, "login": "human", "type": "User"},
                    "performed_via_github_app": null
                }),
            ])),
            Ok(comment_ok(101, &body)),
        ]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        assert_eq!(
            execute_status_test(&session, &auth, &status_command(1, body), &mut context),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests[1].method, Method::Post);
        assert!(
            requests
                .iter()
                .all(|request| request.method != Method::Patch),
            "forged and legacy comments are never edited"
        );
        assert_eq!(context.status_comments[&7].comment_id, Some(101));
    }

    #[test]
    fn status_comment_with_check_failure_uses_the_upsert_path_not_evidence_preparation() {
        let auth = Auth::installation_token("test-only");
        let notice = mergespan_core::command::CheckFailureNotice {
            name: "build".into(),
            base_ref: "main".into(),
            queue_label: "queue".into(),
            summary: "required check `build` failed".into(),
            details_url: Some("https://ci.example/run/9".into()),
        };
        let body = mergespan_core::StatusSnapshot {
            pr: 7,
            state: mergespan_core::StatusState::Removed,
            reason: mergespan_core::StatusReason::CheckFailed,
            head_sha: "b".repeat(40),
            candidate_sha: Some("c".repeat(40)),
            merge_sha: None,
            merge_verified: false,
            position: None,
            urgent: false,
            wait_reason: None,
            checks: Vec::new(),
            failures: vec![mergespan_core::StatusFailure {
                name: "build".into(),
                url: Some("https://ci.example/run/9".into()),
            }],
            check_failure: Some(notice.clone()),
            base_check_failure: None,
            reason_summary: Some("required check `build` failed".into()),
            next_action: None,
            hold: None,
            updated_at_ms: 1,
        }
        .comment_body();
        let transport =
            StatusTransport::new(vec![Ok(comments_page(vec![])), Ok(comment_ok(103, &body))]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        let command = Command {
            id: 1,
            pr: 7,
            generation: 1,
            action: Action::Comment {
                body,
                reply_to: None,
                check_failure: Some(notice),
            },
        };
        assert_eq!(
            execute_status_test(&session, &auth, &command, &mut context),
            CommandExecution::Settle(CommandOutcome::Completed),
            "a status upsert must not return CheckFailureEvidence"
        );
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests[0].method, Method::Get);
        assert!(requests[0].url.contains("/issues/7/comments"));
        assert_eq!(requests[1].method, Method::Post);
    }

    #[test]
    fn status_comment_never_creates_from_an_incomplete_read() {
        let auth = Auth::installation_token("test-only");
        let mut looped = comments_page(vec![]);
        looped.headers.push((
            "link".into(),
            "<https://api.github.com/repos/acme/demo/issues/7/comments?page=1>; rel=\"next\""
                .into(),
        ));
        let transport = StatusTransport::new(vec![Ok(looped)]);
        let session = status_session(transport);
        let mut context = SessionContext::default();
        assert!(matches!(
            run_ready(session.execute(&auth, &status_command(1, status_body(1)), 1, &mut context))
                .unwrap(),
            CommandExecution::Retry(_)
        ));
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, Method::Get);
        assert!(context.status_comments.is_empty());
    }

    #[test]
    fn status_comment_never_creates_after_a_deleted_cached_comment_without_a_list() {
        let auth = Auth::installation_token("test-only");
        let body = status_body(1);
        let transport = StatusTransport::new(vec![
            Ok(empty_response(404)),
            Ok(comments_page(vec![])),
            Ok(comment_ok(102, &body)),
        ]);
        let session = status_session(transport);
        let mut context = SessionContext {
            status_comments: [(
                7,
                StatusCommentIntent {
                    generation: 1,
                    marker_prefix: STATUS_COMMENT_MARKER_PREFIX.into(),
                    comment_id: Some(100),
                    body_hash: None,
                    ambiguous_create: None,
                },
            )]
            .into(),
            ..Default::default()
        };
        assert_eq!(
            execute_status_test(&session, &auth, &status_command(1, body), &mut context),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests[0].method, Method::Patch);
        assert_eq!(requests[1].method, Method::Get);
        assert_eq!(requests[2].method, Method::Post);
        assert_eq!(context.status_comments[&7].comment_id, Some(102));
    }

    #[test]
    fn status_comment_generation_fence_ignores_an_older_attempt() {
        let auth = Auth::installation_token("test-only");
        let transport = StatusTransport::new(vec![]);
        let session = status_session(transport);
        let mut context = SessionContext {
            status_comments: [(
                7,
                StatusCommentIntent {
                    generation: 5,
                    marker_prefix: STATUS_COMMENT_MARKER_PREFIX.into(),
                    comment_id: Some(100),
                    body_hash: None,
                    ambiguous_create: None,
                },
            )]
            .into(),
            ..Default::default()
        };
        assert_eq!(
            run_ready(session.execute(&auth, &status_command(2, status_body(2)), 1, &mut context))
                .unwrap(),
            CommandExecution::Settle(CommandOutcome::Completed)
        );
        assert!(
            session.api.transport().requests.borrow().is_empty(),
            "an out-of-order retry must not touch the newer status surface"
        );
        assert_eq!(context.status_comments[&7].generation, 5);
    }

    #[test]
    fn identical_command_replies_to_different_comments_both_send() {
        let auth = Auth::installation_token("test-only");
        let body = "@alice Commands: queue, urgent, dequeue, refresh, help.";
        let execute = |comment_id: u64, responses: Vec<TransportResponse>| {
            let session = label_session(LabelTransport::new(responses));
            let command = Command {
                id: 1,
                pr: 7,
                generation: 0,
                action: Action::Comment {
                    body: body.into(),
                    reply_to: Some(comment_id),
                    check_failure: None,
                },
            };
            run_ready(session.execute(&auth, &command, 1, &mut SessionContext::default())).unwrap()
        };
        let first_marker = comment_reply_marker(5, 7, 11, body);
        let existing = serde_json::json!([{
            "id": 100,
            "body": format!("an earlier reply\n\n{first_marker}")
        }]);
        let mut deduped = empty_response(200);
        deduped.body = serde_json::to_vec(&existing).unwrap();
        assert_eq!(
            execute(11, vec![deduped]),
            CommandExecution::Settle(CommandOutcome::Completed)
        );

        // The same body for comment 12 has a different marker, so the old
        // comment-11 reply must not suppress it.
        let mut listed = empty_response(200);
        listed.body = serde_json::to_vec(&existing).unwrap();
        let posted = serde_json::json!({"id": 101, "body": body});
        let mut created = empty_response(201);
        created.body = serde_json::to_vec(&posted).unwrap();
        assert_eq!(
            execute(12, vec![listed, created]),
            CommandExecution::Settle(CommandOutcome::Completed)
        );

        // Core notifications use the body-only marker and are unaffected.
        assert_ne!(first_marker, comment_marker(5, 7, body));
    }

    #[test]
    fn comment_permission_requires_matching_user_and_recognized_role() {
        let auth = Auth::installation_token("test-only");
        let permission_for = |login: &str, status: u16, value: &str, user_id: u64| {
            let session = label_session(LabelTransport::new(vec![TransportResponse {
                status,
                body: serde_json::to_vec(&serde_json::json!({
                    "permission": value,
                    "user": {"id": user_id}
                }))
                .unwrap(),
                headers: vec![],
            }]));
            run_ready(session.comment_permission(&auth, login, 9001)).unwrap()
        };
        for allowed in ["write", "maintain", "admin"] {
            assert_eq!(
                permission_for("alice", 200, allowed, 9001),
                CommentPermission::Allowed,
                "{allowed} must be accepted"
            );
        }
        for denied in ["read", "triage", "none"] {
            assert_eq!(
                permission_for("alice", 200, denied, 9001),
                CommentPermission::Denied,
                "{denied} is a recognized low role for the matching user"
            );
        }
        for unknown in ["unknown", "", "pull"] {
            assert_eq!(
                permission_for("alice", 200, unknown, 9001),
                CommentPermission::Unknown,
                "{unknown} does not prove a denial"
            );
        }
        assert_eq!(
            permission_for("alice", 200, "write", 9002),
            CommentPermission::Unknown,
            "a different numeric user does not prove a denial"
        );
        assert_eq!(
            permission_for("alice", 404, "write", 9001),
            CommentPermission::Unknown,
            "404 is a generic resource-not-found, not proof of denial"
        );
        let missing_user = label_session(LabelTransport::new(vec![TransportResponse {
            status: 200,
            body: serde_json::to_vec(&serde_json::json!({"permission": "admin"})).unwrap(),
            headers: vec![],
        }]));
        assert_eq!(
            run_ready(missing_user.comment_permission(&auth, "alice", 9001)).unwrap(),
            CommentPermission::Unknown
        );
        let invalid_id = label_session(LabelTransport::new(vec![]));
        assert_eq!(
            run_ready(invalid_id.comment_permission(&auth, "alice", 0)).unwrap(),
            CommentPermission::Invalid
        );
        let invalid_login = label_session(LabelTransport::new(vec![]));
        assert_eq!(
            run_ready(invalid_login.comment_permission(&auth, "alice/", 9001)).unwrap(),
            CommentPermission::Invalid
        );
    }

    #[test]
    fn comment_permission_accepts_a_path_safe_emu_username() {
        let auth = Auth::installation_token("test-only");
        let session = label_session(LabelTransport::new(vec![TransportResponse {
            status: 200,
            body: serde_json::to_vec(&serde_json::json!({
                "permission": "write",
                "user": {"id": 9001}
            }))
            .unwrap(),
            headers: vec![],
        }]));
        assert_eq!(
            run_ready(session.comment_permission(&auth, "octo_emu_user_7", 9001)).unwrap(),
            CommentPermission::Allowed,
            "a legitimate Enterprise Managed User writer must pass the path check"
        );
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests.len(), 1);
        assert!(requests[0]
            .url
            .ends_with("/repos/acme/demo/collaborators/octo_emu_user_7/permission"));
    }

    #[test]
    fn react_accepts_only_acknowledgement_and_confused_content() {
        let auth = Auth::installation_token("test-only");
        let session = label_session(LabelTransport::new(vec![TransportResponse {
            status: 201,
            body: br#"{"id": 1}"#.to_vec(),
            headers: vec![],
        }]));
        let command = Command {
            id: 1,
            pr: 7,
            generation: 1,
            action: Action::React {
                comment_id: 42,
                content: "confused".into(),
            },
        };
        let outcome =
            run_ready(session.execute(&auth, &command, 1, &mut SessionContext::default())).unwrap();
        assert_eq!(outcome, CommandExecution::Settle(CommandOutcome::Completed));
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, Method::Post);
        assert!(requests[0]
            .url
            .ends_with("/repos/acme/demo/issues/comments/42/reactions"));
        let body: serde_json::Value =
            serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["content"], "confused");

        let unexpected = label_session(LabelTransport::new(vec![]));
        let command = Command {
            id: 2,
            pr: 7,
            generation: 1,
            action: Action::React {
                comment_id: 42,
                content: "-1".into(),
            },
        };
        assert!(
            run_ready(unexpected.execute(&auth, &command, 1, &mut SessionContext::default()))
                .is_err()
        );
        assert!(unexpected.api.transport().requests.borrow().is_empty());
    }

    #[test]
    fn confused_reaction_recovery_reissues_an_idempotent_post_but_plus_one_settles() {
        let auth = Auth::installation_token("test-only");

        // Recovery from a persisted `Sending` cannot know whether the POST
        // landed. GitHub documents the issue-comment reaction POST as
        // idempotent for the same author and content, answering 200 when the
        // reaction already exists, so re-issuing `confused` is safe.
        let session = label_session(LabelTransport::new(vec![empty_response(200)]));
        let command = Command {
            id: 3,
            pr: 7,
            generation: 1,
            action: Action::React {
                comment_id: 42,
                content: "confused".into(),
            },
        };
        let outcome = run_ready(session.execute_with_recovery(
            &auth,
            &command,
            1,
            &mut SessionContext::default(),
            true,
        ))
        .unwrap();
        assert_eq!(outcome, CommandExecution::Settle(CommandOutcome::Completed));
        let requests = session.api.transport().requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, Method::Post);
        assert!(requests[0]
            .url
            .ends_with("/repos/acme/demo/issues/comments/42/reactions"));
        let body: serde_json::Value =
            serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["content"], "confused");

        // The `+1` acknowledgement keeps its existing at-most-once semantics:
        // a persisted Sending settles without a second POST.
        let ack = label_session(LabelTransport::new(vec![]));
        let command = Command {
            id: 4,
            pr: 7,
            generation: 1,
            action: Action::React {
                comment_id: 42,
                content: "+1".into(),
            },
        };
        let outcome = run_ready(ack.execute_with_recovery(
            &auth,
            &command,
            2,
            &mut SessionContext::default(),
            true,
        ))
        .unwrap();
        assert_eq!(outcome, CommandExecution::Settle(CommandOutcome::Completed));
        assert!(ack.api.transport().requests.borrow().is_empty());
    }

    #[test]
    fn neutral_and_skipped_are_not_successes() {
        assert_eq!(
            map_failed_conclusion(Some(GitHubConclusion::Neutral)),
            CoreConclusion::Failure
        );
        assert_eq!(
            map_failed_conclusion(Some(GitHubConclusion::Skipped)),
            CoreConclusion::Failure
        );
        assert_eq!(
            map_failed_conclusion(Some(GitHubConclusion::Success)),
            CoreConclusion::Success
        );
        assert_eq!(map_failed_conclusion(None), CoreConclusion::Failure);
    }

    #[test]
    fn candidate_requires_exactly_parents_a_and_b() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let tree = "d".repeat(40);
        assert_eq!(
            verified_candidate(&commit(&c, &[&a, &b], &tree), &a, &b),
            Some(tree.clone())
        );
        assert_eq!(
            verified_candidate(&commit(&c, &[&b, &a], &tree), &a, &b),
            Some(tree.clone())
        );
        assert_eq!(verified_candidate(&commit(&c, &[&a], &tree), &a, &b), None);
        assert_eq!(
            verified_candidate(&commit(&c, &[&a, "e".repeat(40).as_str()], &tree), &a, &b),
            None
        );
        assert_eq!(verified_candidate(&commit(&a, &[], &tree), &a, &b), None);
        assert_eq!(verified_candidate(&commit(&b, &[&a], &tree), &a, &b), None);
    }

    #[test]
    fn merge_outcome_pauses_on_parent_count_mismatch() {
        let merge_sha = "c".repeat(40);
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let tree = "d".repeat(40);
        let outcome = merged_outcome(merge_sha.clone(), &commit(&merge_sha, &[&a, &b], &tree));
        match outcome {
            CommandOutcome::PullRequestMerged {
                parent_sha,
                tree_sha,
                ..
            } => {
                assert!(parent_sha.is_empty());
                assert_eq!(tree_sha, tree);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn only_sha_and_branch_shapes_pass_validation() {
        assert!(ensure_candidate_branch(12, "mergespan/queue/12").is_ok());
        assert!(ensure_candidate_branch(12, "mergespan/queue/12-r4").is_ok());
        assert!(ensure_candidate_branch(12, "mergespan/queue/13").is_err());
        assert!(ensure_candidate_branch(12, "mergespan/queue/12-r").is_err());
        assert!(ensure_candidate_branch(12, "mergespan/queue/12/extra").is_err());
        assert!(ensure_commit_sha(&"a".repeat(40), "sha").is_ok());
        assert!(ensure_commit_sha(&"a".repeat(64), "sha").is_ok());
        assert!(ensure_commit_sha("main", "sha").is_err());
    }

    fn next_merge_command(
        session: &QueueSession<MergeFixture, TestMergeSign>,
        command: &Command,
        context: &mut SessionContext,
        id: CommandId,
    ) -> Command {
        let mut next = command.clone();
        next.id = id;
        session.record_intent(&next, context).unwrap();
        next
    }

    fn set_merge_deadline(command: &mut Command, deadline: Option<u64>) {
        let Action::MergePullRequest {
            validation_deadline_at_ms,
            ..
        } = &mut command.action
        else {
            unreachable!()
        };
        *validation_deadline_at_ms = deadline;
    }

    #[test]
    fn known_refusal_recovery_revokes_gate_then_classifies_conflict() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            refuse_puts: std::cell::Cell::new(1),
            refuse_status: std::cell::Cell::new(405),
            refuse_message: std::cell::Cell::new("Pull Request is not mergeable"),
            mergeable: Some(false),
            fail_revoke: std::cell::Cell::new(true),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let mut handoff_snapshot = context.clone();
        let mut refused_snapshot = None;
        let first = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |stage, context| {
                if stage == SquashCheckpoint::Gate {
                    handoff_snapshot
                        .merges
                        .get_mut(&command.id)
                        .unwrap()
                        .gate_may_be_green = true;
                }
                handoff_snapshot.check_runs.clone_from(&context.check_runs);
                if context.squash_refusals.contains_key("7:2") {
                    assert_eq!(*session.api.transport().gate_writes.borrow(), ["success"]);
                    refused_snapshot = Some(serde_json::to_string(context).unwrap());
                }
                true
            },
        ))
        .unwrap();
        assert!(matches!(first, CommandExecution::Retry(_)));
        let refusal = &context.squash_refusals[&refusal_key(7, 2)];
        assert_eq!(refusal.attempts, 1);
        assert_eq!(refusal.command_id, Some(command.id));
        assert!(refusal.message.contains("Pull Request is not mergeable"));
        assert!(context.merges[&command.id].gate_may_be_green);

        // Simulate losing the whole slice after the response checkpoint.
        let persisted = refused_snapshot.expect("proof must be checkpointed before revocation");
        let mut context: SessionContext = serde_json::from_str(&persisted).unwrap();
        let transport = session.api.transport();
        transport.expect_revoke_first.set(true);
        let resumed = run_ready(session.execute_guarded(
            &auth,
            &command,
            2,
            &mut context,
            true,
            async |_, _| panic!("known refusal must not hand off another PUT"),
        ))
        .unwrap();
        assert!(matches!(
            resumed,
            CommandExecution::Settle(CommandOutcome::Failed { kind: FailureKind::MergeConflict, ref message })
                if message.contains("mergeable=false") && message.contains("Pull Request is not mergeable")
        ));
        assert_eq!(
            *transport.gate_writes.borrow(),
            ["success", "failure", "failure"]
        );
        assert_eq!(transport.sent.get(), 0);

        // A crash before the end-of-slice write leaves only Handoff, which
        // can't prove a refused PUT even when the PR now reports a conflict.
        let replayed = run_ready(session.execute_guarded(
            &auth,
            &command,
            3,
            &mut handoff_snapshot,
            true,
            async |_, _| panic!("handed-off PUT must not be repeated"),
        ))
        .unwrap();
        // The read-back is conclusive (open, unmerged, no acknowledged SHA)
        // and the gate revocation is confirmed, so this attempt returns to
        // validation instead of spending the retry cap on more read-backs.
        assert_eq!(
            replayed,
            CommandExecution::Settle(CommandOutcome::RevalidateChecks)
        );
        assert_eq!(transport.sent.get(), 0);
    }

    #[test]
    fn squash_405_with_mergeable_true_or_unknown_revalidates_then_new_command_merges() {
        for mergeable in [Some(true), None] {
            let (session, command, mut context) = merge_fixture(MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                refuse_puts: std::cell::Cell::new(1),
                refuse_status: std::cell::Cell::new(405),
                refuse_message: std::cell::Cell::new("Required status check \"ci\" is expected."),
                mergeable,
                ..Default::default()
            });
            let auth = Auth::installation_token("test-only");
            let first = run_ready(session.execute_guarded(
                &auth,
                &command,
                1,
                &mut context,
                false,
                async |_, _| true,
            ))
            .unwrap();
            assert!(matches!(
                first,
                CommandExecution::Settle(CommandOutcome::SquashRefused { ref message, .. })
                    if message.starts_with("squash refused: ")
            ));
            let refusal = &context.squash_refusals[&refusal_key(7, 2)];
            assert_eq!(refusal.attempts, 1);
            assert_eq!(refusal.command_id, Some(command.id));
            assert!(refusal.message.contains("Required status check"));

            let next = next_merge_command(&session, &command, &mut context, 5);
            let merged = run_ready(session.execute_guarded(
                &auth,
                &next,
                2,
                &mut context,
                false,
                async |_, _| true,
            ))
            .unwrap();
            assert!(matches!(
                merged,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ));
            assert_eq!(session.api.transport().sent.get(), 1);
            assert_eq!(
                context.squash_refusals[&refusal_key(7, 2)].command_id,
                None,
                "handoff must invalidate the old refusal proof"
            );
        }
    }

    #[test]
    fn squash_405_with_mergeable_false_dequeues_as_conflict_with_details() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            refuse_puts: std::cell::Cell::new(1),
            refuse_status: std::cell::Cell::new(405),
            refuse_message: std::cell::Cell::new("Pull Request is not mergeable"),
            mergeable: Some(false),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let transport = session.api.transport();
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        match outcome {
            CommandExecution::Settle(CommandOutcome::Failed { kind, message }) => {
                assert_eq!(kind, FailureKind::MergeConflict);
                assert!(message.contains("mergeable=false"));
                assert!(message.contains("Pull Request is not mergeable"));
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(*transport.gate_writes.borrow(), ["success", "failure"]);
        assert_eq!(transport.sent.get(), 0);
        assert_eq!(
            context.squash_refusals[&refusal_key(7, 2)].command_id,
            Some(command.id)
        );
    }

    #[test]
    fn squash_422_with_mergeable_true_is_squash_refused_for_core_deadline() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            refuse_puts: std::cell::Cell::new(1),
            refuse_status: std::cell::Cell::new(422),
            refuse_message: std::cell::Cell::new("Validation Failed: required check is pending"),
            mergeable: Some(true),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let first = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        match first {
            CommandExecution::Settle(CommandOutcome::SquashRefused { message, .. }) => {
                assert!(message.starts_with("squash refused: "));
                assert!(message.contains("Validation Failed"));
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        let restored = serde_json::to_string(&context).unwrap();
        let context: SessionContext = serde_json::from_str(&restored).unwrap();
        let key = refusal_key(7, 2);
        assert_eq!(context.squash_refusals[&key].attempts, 1);
        assert_eq!(context.squash_refusals[&key].command_id, Some(command.id));
        assert!(context.squash_refusals[&key]
            .message
            .contains("Validation Failed"));
        assert!(!context.merges[&command.id].gate_may_be_green);
        assert_eq!(session.api.transport().sent.get(), 0);
    }

    #[test]
    fn definitive_refusal_retries_read_back_only_until_deadline() {
        let (session, mut command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            refuse_puts: std::cell::Cell::new(1),
            refuse_status: std::cell::Cell::new(422),
            refuse_message: std::cell::Cell::new("Required check *build* is pending opaque!secret"),
            fail_pull_after_refusal: std::cell::Cell::new(2),
            ..Default::default()
        });
        let auth = Auth::installation_token("opaque!secret");
        set_test_now(Some(99));
        set_merge_deadline(&mut command, Some(100));
        let mut checkpoint = None;
        let retry = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |stage, context| {
                if stage == SquashCheckpoint::Refused {
                    checkpoint = Some(serde_json::to_string(context).unwrap());
                }
                true
            },
        ))
        .unwrap();
        assert!(matches!(retry, CommandExecution::Retry(_)));
        let mut context = serde_json::from_str(&checkpoint.unwrap()).unwrap();
        session.api.transport().expect_revoke_first.set(true);
        set_test_now(Some(100));
        let settled = run_ready(session.execute_guarded(
            &auth,
            &command,
            2,
            &mut context,
            true,
            async |_, _| panic!("known refusal cannot repeat PUT"),
        ))
        .unwrap();
        set_test_now(None);
        assert_eq!(
            settled,
            settle_failed(
                FailureKind::Other,
                "squash refused: Required check build is pending".into()
            )
        );
        assert_eq!(session.api.transport().sent.get(), 0);
    }

    #[test]
    fn later_ambiguous_handoff_cannot_reuse_an_older_refusal_proof() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            refuse_puts: std::cell::Cell::new(1),
            refuse_status: std::cell::Cell::new(405),
            refuse_message: std::cell::Cell::new("Required status check is expected"),
            mergeable: Some(true),
            ..Default::default()
        });
        let auth = Auth::installation_token("test-only");
        let first = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(matches!(
            first,
            CommandExecution::Settle(CommandOutcome::SquashRefused { .. })
        ));
        assert_eq!(
            context.squash_refusals[&refusal_key(7, 2)].command_id,
            Some(command.id)
        );

        let transport = session.api.transport();
        transport.refuse_status.set(500);
        transport.refuse_message.set("temporary server failure");
        transport.refuse_puts.set(1);
        let next = next_merge_command(&session, &command, &mut context, 5);
        // Also exercise recovery from a legacy snapshot with the old binding.
        let mut handoff_snapshot = context.clone();
        let ambiguous = run_ready(session.execute_guarded(
            &auth,
            &next,
            2,
            &mut context,
            false,
            async |stage, context| {
                if stage == SquashCheckpoint::Gate {
                    handoff_snapshot
                        .merges
                        .get_mut(&next.id)
                        .unwrap()
                        .gate_may_be_green = true;
                }
                handoff_snapshot.check_runs.clone_from(&context.check_runs);
                true
            },
        ))
        .unwrap();
        assert!(matches!(ambiguous, CommandExecution::Retry(_)));
        assert_eq!(
            context.squash_refusals[&refusal_key(7, 2)].command_id,
            None,
            "B's handoff must invalidate A's refusal proof before its PUT"
        );

        let persisted = serde_json::to_string(&handoff_snapshot).unwrap();
        let mut context: SessionContext = serde_json::from_str(&persisted).unwrap();
        assert_eq!(
            context.squash_refusals[&refusal_key(7, 2)].command_id,
            Some(command.id)
        );
        let replayed = run_ready(session.execute_guarded(
            &auth,
            &next,
            3,
            &mut context,
            true,
            async |_, _| panic!("ambiguous handoff must stay read-only"),
        ))
        .unwrap();
        // The older refusal proof stays unused, but a conclusive successful
        // read now returns to validation rather than another read-back retry.
        assert_eq!(
            replayed,
            CommandExecution::Settle(CommandOutcome::RevalidateChecks)
        );
        assert_eq!(transport.sent.get(), 0);
    }

    #[test]
    fn deadline_blocks_put_and_uses_saved_refusal_detail() {
        let (session, mut command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            merged_base: Some("main"),
            ..Default::default()
        });
        set_merge_deadline(&mut command, Some(0));
        let key = refusal_key(7, 2);
        context.squash_refusals.insert(
            key.clone(),
            SquashRefusal {
                attempts: 1,
                message: "Required status check is expected".into(),
                command_id: Some(3),
            },
        );
        let auth = Auth::installation_token("test-only");
        let transport = session.api.transport();
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        match outcome {
            CommandExecution::Settle(CommandOutcome::Failed { kind, message }) => {
                assert_eq!(kind, FailureKind::Other);
                assert_eq!(message, "squash refused: Required status check is expected");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(transport.sent.get(), 0);
        assert_eq!(*transport.gate_writes.borrow(), ["success", "failure"]);
        assert_eq!(context.squash_refusals[&key].command_id, Some(3));
    }

    #[test]
    fn deadline_crossed_at_handoff_revokes_gate_without_put() {
        for fail_revoke in [false, true] {
            let (session, mut command, mut context) = merge_fixture(MergeFixture {
                attempt: 1,
                fail_revoke: std::cell::Cell::new(fail_revoke),
                ..Default::default()
            });
            set_test_now(Some(99));
            set_merge_deadline(&mut command, Some(100));
            if fail_revoke {
                context.squash_refusals.insert(
                    refusal_key(command.pr, command.generation),
                    SquashRefusal {
                        attempts: 1,
                        message: "HTTP 422: Required status check is expected".into(),
                        command_id: Some(command.id - 1),
                    },
                );
            }
            let auth = Auth::installation_token("test-only");
            let transport = session.api.transport();
            let mut skipped_snapshot = None;
            let outcome = run_ready(session.execute_guarded(
                &auth,
                &command,
                1,
                &mut context,
                false,
                async |stage, context| {
                    if stage == SquashCheckpoint::Handoff {
                        set_test_now(Some(100));
                    }
                    if stage == SquashCheckpoint::DeadlineSkippedPut {
                        assert!(context.merges[&command.id].deadline_skipped_put);
                        assert_eq!(*transport.gate_writes.borrow(), ["success"]);
                        skipped_snapshot = Some(serde_json::to_string(context).unwrap());
                    }
                    true
                },
            ))
            .unwrap();
            assert_eq!(transport.sent.get(), 0);
            assert_eq!(*transport.gate_writes.borrow(), ["success", "failure"]);
            assert_eq!(crate::platform::now_ms(), Some(100));
            let saved =
                skipped_snapshot.expect("skipped PUT must be checkpointed before revocation");
            let outcome = if fail_revoke {
                assert!(matches!(outcome, CommandExecution::Retry(_)));
                let mut context: SessionContext = serde_json::from_str(&saved).unwrap();
                transport.expect_revoke_first.set(true);
                run_ready(session.execute_guarded(
                    &auth,
                    &command,
                    2,
                    &mut context,
                    true,
                    async |_, _| panic!("expired handoff must not be repeated"),
                ))
                .unwrap()
            } else {
                outcome
            };
            if fail_revoke {
                assert!(matches!(outcome,
                    CommandExecution::Settle(CommandOutcome::Failed { kind: FailureKind::Other, message })
                    if message.contains("Required status check is expected")
                ));
            } else {
                assert!(matches!(
                    outcome,
                    CommandExecution::Settle(CommandOutcome::RevalidateChecks)
                ));
            }
            assert_eq!(transport.sent.get(), 0);
        }
        set_test_now(None);
    }

    #[test]
    fn skipped_put_with_unreadable_merge_commit_retries_without_republishing_gate() {
        let (session, command, mut context) = merge_fixture(MergeFixture {
            merged_base: Some("main"),
            externally_merged: true,
            unreadable_merge_commit: true,
            ..Default::default()
        });
        let transport = session.api.transport();
        let intent = context.merges.get_mut(&command.id).unwrap();
        intent.deadline_skipped_put = true;
        intent.gate_may_be_green = true;
        let auth = Auth::installation_token("test-only");
        transport.expect_revoke_first.set(true);
        let result =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, true))
                .unwrap();
        assert!(
            matches!(result, CommandExecution::Retry(ref message) if message.contains("commit"))
        );
        assert!(!context.merges[&command.id].gate_may_be_green);
        transport.fail_next_pull.set(true);
        let result =
            run_ready(session.execute_with_recovery(&auth, &command, 2, &mut context, true))
                .unwrap();
        assert!(matches!(result, CommandExecution::Retry(_)));
        assert_eq!(*transport.gate_writes.borrow(), ["failure"]);
        assert_eq!(transport.sent.get(), 0);
    }

    #[test]
    fn crash_before_skipped_put_checkpoint_resumes_read_back_only() {
        let (session, mut command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            ..Default::default()
        });
        set_test_now(Some(99));
        set_merge_deadline(&mut command, Some(100));
        let auth = Auth::installation_token("test-only");
        let transport = session.api.transport();
        let mut handoff_snapshot = None;
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |stage, context| {
                if stage == SquashCheckpoint::Handoff {
                    handoff_snapshot = Some(serde_json::to_string(context).unwrap());
                    set_test_now(Some(100));
                }
                if stage == SquashCheckpoint::DeadlineSkippedPut {
                    return false;
                }
                true
            },
        ))
        .unwrap();
        assert!(matches!(outcome, CommandExecution::Retry(_)));
        assert_eq!(transport.sent.get(), 0);
        assert_eq!(*transport.gate_writes.borrow(), ["success", "failure"]);

        // The skip proof never reached the checkpoint. Only the armed handoff
        // survives, so a restart must read back instead of trusting the clock.
        let mut context: SessionContext =
            serde_json::from_str(&handoff_snapshot.expect("handoff was armed")).unwrap();
        assert!(!context.merges[&command.id].deadline_skipped_put);
        assert!(context.merges[&command.id].gate_may_be_green);
        let resumed = run_ready(session.execute_guarded(
            &auth,
            &command,
            2,
            &mut context,
            true,
            async |_, _| panic!("a missing skip proof must not hand off another PUT"),
        ))
        .unwrap();
        set_test_now(None);
        // The conclusive read allows fresh validation; the core's existing
        // validation deadline still owns the timeout, so no PUT is sent here.
        assert_eq!(
            resumed,
            CommandExecution::Settle(CommandOutcome::RevalidateChecks)
        );
        assert_eq!(transport.sent.get(), 0);
        assert_eq!(
            *transport.gate_writes.borrow(),
            ["success", "failure", "failure"]
        );
    }

    #[test]
    fn structured_logs_redact_credentials_and_keep_request_id() {
        const OPAQUE_TOKEN: &str = "opaque-active-bearer-value";
        let _ = take_test_logs();
        let (session, command, mut context) = merge_fixture(MergeFixture {
            attempt: 1,
            refuse_puts: std::cell::Cell::new(1),
            refuse_status: std::cell::Cell::new(405),
            refuse_message: std::cell::Cell::new(
                "Refused for *markdown* opaque-active-bearer-value \
                 https://user:password@example.com/x?token=leaked `ghs_synthetic_marker`",
            ),
            mergeable: Some(true),
            ..Default::default()
        });
        let auth = Auth::installation_token(OPAQUE_TOKEN);
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::SquashRefused { .. })
        ));

        let logs = take_test_logs();
        assert_eq!(
            logs.iter()
                .filter(|line| line.contains("\"event\":\"github_non_2xx\""))
                .count(),
            1
        );
        assert_eq!(
            logs.iter()
                .filter(|line| line.contains("\"event\":\"outbox_result\""))
                .count(),
            1
        );
        for line in &logs {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(value["command_kind"], "merge_pull_request");
            assert_eq!(value["command_id"], command.id);
            assert_eq!(value["pr"], 7);
            assert_eq!(value["generation"], 2);
            assert_eq!(value["http_status"], 405);
            assert_eq!(value["x_github_request_id"], "req:refusal-1");
        }
        let joined = logs.join("\n");
        assert!(!joined.contains(OPAQUE_TOKEN));
        assert!(
            !joined.contains("synthetic_marker"),
            "Markdown-wrapped credential was not redacted"
        );
        assert!(!joined.contains("password"));
        assert!(!joined.contains("leaked"));
        assert!(!joined.contains("example.com"));
        assert!(!joined.contains("user:"));
        assert!(!joined.contains("*markdown*"));
        assert!(!joined.to_ascii_lowercase().contains("authorization"));
        assert!(joined.contains("REDACTED-CREDENTIAL"));
        assert!(joined.contains("REDACTED-URL"));
    }

    #[test]
    fn sanitize_detail_redacts_credentials_urls_and_markdown() {
        let output = sanitize_detail(
            "ghs_secret_token https://user:pass@example.com/x?token=leaked *markdown*",
        );
        assert!(!output.contains("secret_token"));
        assert!(!output.contains("pass"));
        assert!(!output.contains("user:"));
        assert!(output.contains("REDACTED-CREDENTIAL"));
        assert!(output.contains("REDACTED-URL"));
        assert!(!output.contains("*markdown*"));
    }

    #[test]
    fn synthetic_poll_result_is_not_labeled_as_outbox() {
        let _ = take_test_logs();
        let mut command = Command {
            id: SYNTHETIC_COMMAND_ID_BASE,
            pr: 7,
            generation: 2,
            action: Action::VerifyCandidateChecks {
                candidate_sha: "c".repeat(40),
            },
        };
        emit_command_result(
            &command,
            &Ok::<_, QueueError>(CommandExecution::Event(Event::Timer { now_ms: 0 })),
            "test-only",
            1,
            CommandHttp::default(),
        );
        let logs = take_test_logs();
        let value: serde_json::Value = serde_json::from_str(&logs[0]).unwrap();
        assert_eq!(value["event"], "poll_result");
        assert_eq!(value["synthetic"], true);
        assert_eq!(value["command_id"], SYNTHETIC_COMMAND_ID_BASE);

        command.id = 7;
        let _ = take_test_logs();
        emit_command_result(
            &command,
            &Ok::<_, QueueError>(CommandExecution::Event(Event::Timer { now_ms: 0 })),
            "test-only",
            1,
            CommandHttp::default(),
        );
        let value: serde_json::Value = serde_json::from_str(&take_test_logs()[0]).unwrap();
        assert_eq!(value["event"], "outbox_result");
        assert_eq!(value["synthetic"], false);
    }

    #[test]
    fn request_ids_allow_github_colon_form_and_reject_unsafe_values() {
        assert_eq!(
            safe_request_id(Some("req:abc-123_DEF"), "some-secret"),
            Some("req:abc-123_DEF".into())
        );
        assert_eq!(safe_request_id(Some("req abc"), ""), None);
        assert_eq!(safe_request_id(Some("req\nvalue"), ""), None);
        assert_eq!(safe_request_id(Some(""), ""), None);
        assert_eq!(
            safe_request_id(Some("req:some-secret"), "some-secret"),
            None
        );
    }

    struct CreateFixture {
        merge_status: u16,
        merge_message: &'static str,
        prebuild_failure: Option<(&'static str, u16)>,
        comparison: Option<CompareFixture>,
        requests: std::cell::RefCell<Vec<(Method, String)>>,
    }

    #[derive(Clone)]
    struct CompareFixture {
        status: &'static str,
        behind_by: u64,
        merge_base: String,
        /// `None` omits the entire `files` field.
        head_files: Option<Vec<serde_json::Value>>,
        /// `None` omits the entire `files` field.
        base_files: Option<Vec<serde_json::Value>>,
        fail_head: bool,
        fail_base: bool,
    }

    impl CreateFixture {
        fn comparison(
            merge_base: &str,
            status: &'static str,
            behind_by: u64,
            head_files: Option<Vec<serde_json::Value>>,
            base_files: Option<Vec<serde_json::Value>>,
        ) -> Self {
            Self {
                merge_status: 409,
                merge_message: "Repository rule violations found refusing to allow a GitHub App \
                                to create or update workflow .github/workflows/verify.yml \
                                without workflows permission",
                prebuild_failure: None,
                comparison: Some(CompareFixture {
                    status,
                    behind_by,
                    merge_base: merge_base.into(),
                    head_files,
                    base_files,
                    fail_head: false,
                    fail_base: false,
                }),
                requests: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    fn compare_response(
        base_commit: &str,
        merge_base: &str,
        status: &str,
        ahead_by: u64,
        behind_by: u64,
        files: &Option<Vec<serde_json::Value>>,
    ) -> serde_json::Value {
        let mut body = serde_json::json!({
            "status": status,
            "ahead_by": ahead_by,
            "behind_by": behind_by,
            "total_commits": ahead_by + behind_by,
            "base_commit": {"sha": base_commit},
            "merge_base_commit": {"sha": merge_base},
            "commits": []
        });
        if let Some(files) = files {
            body["files"] = serde_json::Value::Array(files.clone());
        }
        body
    }

    impl Transport for CreateFixture {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            let url = request.url.split('?').next().unwrap();
            self.requests
                .borrow_mut()
                .push((request.method, url.to_owned()));
            if let Some((path, status)) = self
                .prebuild_failure
                .filter(|(path, _)| url.ends_with(path))
            {
                return Ok(TransportResponse {
                    status,
                    body: br#"{"message":"outage for [opaque!secret]"}"#.to_vec(),
                    headers: if path == "/pulls/7" {
                        vec![("x-github-request-id".into(), "ABCD:1234".into())]
                    } else {
                        vec![]
                    },
                });
            }
            if let Some(comparison) = &self.comparison {
                if let Some(requested) = url.split_once("/compare/").map(|(_, rest)| rest) {
                    let Some((left, right)) = requested.split_once("...") else {
                        panic!("unexpected compare shape {requested}");
                    };
                    let base_side = left == comparison.merge_base
                        && right == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
                    if (base_side && comparison.fail_base) || (!base_side && comparison.fail_head) {
                        return Ok(TransportResponse {
                            status: 500,
                            body: br#"{"message":"comparison unavailable"}"#.to_vec(),
                            headers: vec![],
                        });
                    }
                    let body = if base_side {
                        compare_response(left, left, "ahead", 1, 0, &comparison.base_files)
                    } else {
                        compare_response(
                            left,
                            &comparison.merge_base,
                            comparison.status,
                            1,
                            comparison.behind_by,
                            &comparison.head_files,
                        )
                    };
                    return Ok(TransportResponse {
                        status: 200,
                        body: serde_json::to_vec(&body).unwrap(),
                        headers: vec![],
                    });
                }
            }
            if url.contains("/compare/") {
                return Ok(TransportResponse {
                    status: 500,
                    body: br#"{"message":"comparison unavailable"}"#.to_vec(),
                    headers: vec![],
                });
            }
            let a = "a".repeat(40);
            let b = "b".repeat(40);
            let body = if url.ends_with("/pulls/7") {
                serde_json::json!({"number": 7, "state": "open", "draft": false, "merged": false,
                    "labels": [{"name": "queue"}],
                    "head": {"sha": b, "ref": "topic", "repo": {"id": 1, "full_name": "acme/demo"}},
                    "base": {"sha": a, "ref": "main", "repo": {"id": 1, "full_name": "acme/demo"}}})
            } else if url.ends_with("/contents/.github/mergespan.toml") {
                serde_json::json!({"type": "file", "encoding": "base64",
                    "content": "cmVxdWlyZWRfY2hlY2tzID0gWydidWlsZCddCnNhbWVfcmVwb19vbmx5ID0gdHJ1ZQo=",
                    "sha": "f".repeat(40), "path": ".github/mergespan.toml", "size": 51})
            } else if url.ends_with("/branches/main")
                || url.ends_with("/branches/mergespan%2Fqueue%2F7")
            {
                serde_json::json!({"name": url.rsplit('/').next().unwrap(), "commit": {"sha": a}})
            } else if request.method == Method::Post && url.ends_with("/merges") {
                return Ok(TransportResponse {
                    status: self.merge_status,
                    body: serde_json::to_vec(&serde_json::json!({"message": self.merge_message}))
                        .unwrap(),
                    headers: vec![],
                });
            } else {
                panic!("unexpected request {url}");
            };
            Ok(TransportResponse {
                status: 200,
                body: serde_json::to_vec(&body).unwrap(),
                headers: vec![],
            })
        }
    }

    /// Serves the deterministic candidate ref as an old, unverified SHA and a
    /// fresh `-r<nonce>` sibling once the runtime creates it.
    struct RecoveryRefFixture {
        merge_status: u16,
        deterministic: String,
        /// Scripted reads of the deterministic ref. GitHub can serve the
        /// pre-write SHA for a short window after a ref update, so tests pop
        /// one entry per read; an empty script keeps serving `deterministic`.
        deterministic_reads: std::cell::RefCell<std::collections::VecDeque<String>>,
        deterministic_missing: std::cell::Cell<bool>,
        create_ref_failure: std::cell::Cell<Option<u16>>,
        /// Scripted merge statuses, one per merge POST; an empty script keeps
        /// answering `merge_status`.
        merge_script: std::cell::RefCell<std::collections::VecDeque<u16>>,
        /// A scripted 404 merge also deletes the deterministic ref.
        missing_after_merge_404: std::cell::Cell<bool>,
        sibling: std::cell::RefCell<Option<String>>,
        requests: std::cell::RefCell<Vec<(Method, String)>>,
    }

    impl RecoveryRefFixture {
        fn new(merge_status: u16) -> Self {
            Self::with_deterministic(merge_status, "9".repeat(40))
        }

        fn with_deterministic(merge_status: u16, deterministic: String) -> Self {
            Self {
                merge_status,
                deterministic,
                deterministic_reads: std::cell::RefCell::new(std::collections::VecDeque::new()),
                deterministic_missing: std::cell::Cell::new(false),
                create_ref_failure: std::cell::Cell::new(None),
                merge_script: std::cell::RefCell::new(std::collections::VecDeque::new()),
                missing_after_merge_404: std::cell::Cell::new(false),
                sibling: std::cell::RefCell::new(None),
                requests: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl Transport for RecoveryRefFixture {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            let url = request.url.split('?').next().unwrap().to_owned();
            self.requests
                .borrow_mut()
                .push((request.method, url.clone()));
            let a = "a".repeat(40);
            let b = "b".repeat(40);
            let c = "c".repeat(40);
            let d = "d".repeat(40);
            let old = self.deterministic.clone();
            let sibling = self.sibling.borrow().clone();
            let (status, body) = if url.ends_with("/pulls/7") {
                (
                    200,
                    serde_json::json!({
                        "number": 7, "state": "open", "draft": false, "merged": false,
                        "labels": [{"name": "queue"}],
                        "head": {"sha": b, "ref": "topic", "repo": {"id": 1, "full_name": "acme/demo"}},
                        "base": {"sha": a, "ref": "main", "repo": {"id": 1, "full_name": "acme/demo"}}
                    }),
                )
            } else if url.ends_with("/contents/.github/mergespan.toml") {
                (
                    200,
                    serde_json::json!({
                        "type": "file", "encoding": "base64",
                        "content": "cmVxdWlyZWRfY2hlY2tzID0gWydidWlsZCddCnNhbWVfcmVwb19vbmx5ID0gdHJ1ZQo=",
                        "sha": "f".repeat(40), "path": ".github/mergespan.toml", "size": 51
                    }),
                )
            } else if url.ends_with("/branches/main") {
                (
                    200,
                    serde_json::json!({"name": "main", "commit": {"sha": a}}),
                )
            } else if url.ends_with("/branches/mergespan%2Fqueue%2F7")
                && self.deterministic_missing.get()
            {
                (404, serde_json::json!({"message": "Not Found"}))
            } else if url.ends_with("/branches/mergespan%2Fqueue%2F7") {
                let sha = self
                    .deterministic_reads
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| self.deterministic.clone());
                (
                    200,
                    serde_json::json!({
                        "name": "mergespan/queue/7",
                        "commit": {"sha": sha}
                    }),
                )
            } else if request.method == Method::Post && url.ends_with("/git/refs") {
                if let Some(status) = self.create_ref_failure.take() {
                    return Ok(TransportResponse {
                        status,
                        body: br#"{"message":"ref creation failed"}"#.to_vec(),
                        headers: vec![],
                    });
                }
                let payload: serde_json::Value =
                    serde_json::from_slice(request.body.as_deref().unwrap_or_default()).unwrap();
                let ref_name = payload["ref"]
                    .as_str()
                    .and_then(|name| name.strip_prefix("refs/heads/"))
                    .expect("branch ref")
                    .to_owned();
                assert!(
                    ref_name.starts_with("mergespan/queue/7-r"),
                    "recovery must not create or move the deterministic ref: {ref_name}"
                );
                *self.sibling.borrow_mut() = Some(ref_name.clone());
                (
                    201,
                    serde_json::json!({"ref": payload["ref"], "object": {"sha": a}}),
                )
            } else if url.ends_with(&format!("/git/commits/{c}")) {
                (
                    200,
                    serde_json::json!({
                        "sha": c, "tree": {"sha": d},
                        "parents": [{"sha": a}, {"sha": b}]
                    }),
                )
            } else if request.method == Method::Post && url.ends_with("/merges") {
                let payload: serde_json::Value =
                    serde_json::from_slice(request.body.as_deref().unwrap_or_default()).unwrap();
                let base = payload["base"].as_str().unwrap_or_default();
                if let Some(sibling) = &sibling {
                    assert_eq!(
                        base,
                        sibling.as_str(),
                        "the merge must target the recovered sibling ref"
                    );
                } else {
                    assert_eq!(
                        base, "mergespan/queue/7",
                        "the merge must target the deterministic ref"
                    );
                }
                let status = self
                    .merge_script
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or(self.merge_status);
                if status == 201 {
                    (201, serde_json::json!({"sha": c}))
                } else if status == 404 {
                    if self.missing_after_merge_404.get() {
                        self.deterministic_missing.set(true);
                    }
                    (404, serde_json::json!({"message": "Base does not exist"}))
                } else {
                    (
                        status,
                        serde_json::json!({"message": "candidate merge conflicted"}),
                    )
                }
            } else if let Some(sibling) = &sibling {
                let encoded = sibling.replace('/', "%2F");
                if url.ends_with(&format!("/branches/{encoded}")) {
                    (
                        200,
                        serde_json::json!({"name": sibling, "commit": {"sha": c}}),
                    )
                } else if url.ends_with("/actions/runs") {
                    (
                        200,
                        serde_json::json!({"total_count": 0, "workflow_runs": []}),
                    )
                } else if request.method == Method::Delete
                    && url.ends_with(&format!("/git/refs/heads/{sibling}"))
                {
                    *self.sibling.borrow_mut() = None;
                    (204, serde_json::json!({}))
                } else {
                    panic!("unexpected request {url}");
                }
            } else if let Some(requested) = url.split_once("/git/commits/").map(|(_, sha)| sha) {
                // Another immutable commit, such as an unrelated ref target.
                (
                    200,
                    serde_json::json!({
                        "sha": requested, "tree": {"sha": d},
                        "parents": [{"sha": "7".repeat(40)}, {"sha": "8".repeat(40)}]
                    }),
                )
            } else if url.ends_with("/branches/mergespan%2Fqueue%2F7-r4") {
                // A stale sibling from an earlier retired episode must be
                // skipped rather than claimed.
                (
                    200,
                    serde_json::json!({
                        "name": "mergespan/queue/7-r4",
                        "commit": {"sha": old}
                    }),
                )
            } else if url.contains("/branches/mergespan%2Fqueue%2F7-r") {
                (404, serde_json::json!({"message": "Not Found"}))
            } else {
                panic!("unexpected request {url}");
            };
            Ok(TransportResponse {
                status,
                body: serde_json::to_vec(&body).unwrap(),
                headers: vec![],
            })
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum TreeProof {
        #[default]
        Absent,
        Present,
        Unreadable,
        Malformed,
        Truncated,
        NonDirectory,
    }

    struct ConfigDriftTransport {
        file: std::cell::RefCell<Option<&'static str>>,
        rules: std::cell::RefCell<Vec<&'static str>>,
        calls: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        proof: TreeProof,
        /// Actual repository default served by `GET /repos/acme/demo`.
        default_branch: Option<&'static str>,
        /// Base branch served by the branch and rules routes.
        base_branch: Option<&'static str>,
    }

    impl Transport for ConfigDriftTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            let url = request.url.split('?').next().unwrap();
            self.calls.borrow_mut().push(url.to_owned());
            let a = "a".repeat(40);
            let b = "b".repeat(40);
            let (status, body) = if url.ends_with("/repos/acme/demo") {
                (
                    200,
                    serde_json::json!({"id": 1, "full_name": "acme/demo",
                        "default_branch": self.default_branch.unwrap_or("main")}),
                )
            } else if url.ends_with("/pulls/7") {
                (
                    200,
                    serde_json::json!({
                        "number": 7, "state": "open", "draft": false, "merged": false,
                        "labels": [{"name": "queue"}],
                        "head": {"sha": b, "ref": "topic", "repo": {"id": 1, "full_name": "acme/demo"}},
                        "base": {"sha": a, "ref": "main", "repo": {"id": 1, "full_name": "acme/demo"}}
                    }),
                )
            } else if url.ends_with("/contents/.github/mergespan.toml") {
                match *self.file.borrow() {
                    Some(content) => (
                        200,
                        serde_json::json!({
                            "type": "file",
                            "encoding": "base64",
                            "content": content,
                            "sha": "f".repeat(40),
                            "path": ".github/mergespan.toml",
                            "size": 51
                        }),
                    ),
                    None => (404, serde_json::json!({"message": "Not Found"})),
                }
            } else if url.contains("/git/trees/") {
                let requested = url.rsplit('/').next().unwrap();
                let github_tree = "c".repeat(40);
                if self.proof == TreeProof::Unreadable {
                    (404, serde_json::json!({"message": "Not Found"}))
                } else if requested == a {
                    if self.proof == TreeProof::Malformed {
                        (200, serde_json::json!({"sha": a}))
                    } else if self.proof == TreeProof::Truncated {
                        (
                            200,
                            serde_json::json!({"sha": a, "truncated": true, "tree": []}),
                        )
                    } else if self.proof == TreeProof::NonDirectory {
                        (
                            200,
                            serde_json::json!({
                                "sha": a,
                                "truncated": false,
                                "tree": [{
                                    "path": ".github",
                                    "mode": "100644",
                                    "type": "blob",
                                    "sha": "d".repeat(40)
                                }]
                            }),
                        )
                    } else {
                        (
                            200,
                            serde_json::json!({
                                "sha": a,
                                "truncated": false,
                                "tree": [{
                                    "path": ".github",
                                    "mode": "040000",
                                    "type": "tree",
                                    "sha": github_tree
                                }]
                            }),
                        )
                    }
                } else if requested == github_tree {
                    let tree = if self.proof == TreeProof::Present {
                        vec![serde_json::json!({
                            "path": "mergespan.toml",
                            "mode": "100644",
                            "type": "blob",
                            "sha": "e".repeat(40)
                        })]
                    } else {
                        Vec::new()
                    };
                    (
                        200,
                        serde_json::json!({
                            "sha": github_tree,
                            "truncated": false,
                            "tree": tree
                        }),
                    )
                } else {
                    (404, serde_json::json!({"message": "Not Found"}))
                }
            } else if url.ends_with(&format!(
                "/rules/branches/{}",
                self.base_branch.unwrap_or("main")
            )) {
                (
                    200,
                    serde_json::json!([{
                        "type": "required_status_checks",
                        "parameters": {
                            "required_status_checks": self.rules.borrow().iter().map(|name| {
                                serde_json::json!({
                                    "context": name,
                                    "integration_id": GITHUB_ACTIONS_APP_ID
                                })
                            }).collect::<Vec<_>>(),
                            "strict_required_status_checks_policy": false
                        }
                    }]),
                )
            } else if url.ends_with(&format!("/branches/{}", self.base_branch.unwrap_or("main"))) {
                (
                    200,
                    serde_json::json!({"name": self.base_branch.unwrap_or("main"), "commit": {"sha": a}}),
                )
            } else if url.contains("/branches/mergespan%2Fqueue%2F7") {
                (
                    500,
                    serde_json::json!({"message": "stop after config preflight"}),
                )
            } else {
                panic!("unexpected request {url}");
            };
            Ok(TransportResponse {
                status,
                headers: vec![],
                body: serde_json::to_vec(&body).unwrap(),
            })
        }
    }

    const BUILD_CONFIG_BASE64: &str =
        "cmVxdWlyZWRfY2hlY2tzID0gWydidWlsZCddCnNhbWVfcmVwb19vbmx5ID0gdHJ1ZQo=";
    const LINT_CONFIG_BASE64: &str =
        "cmVxdWlyZWRfY2hlY2tzID0gWydsaW50J10Kc2FtZV9yZXBvX29ubHkgPSB0cnVlCg==";
    const INVALID_CONFIG_BASE64: &str = "cmVxdWlyZWRfY2hlY2tzID0gW10=";

    fn drift_fixture() -> (
        QueueSession<ConfigDriftTransport, NeverSign>,
        Command,
        SessionContext,
    ) {
        let session = QueueSession::new_with_source(
            GitHubApi::new(
                ConfigDriftTransport {
                    file: std::cell::RefCell::new(None),
                    rules: std::cell::RefCell::new(vec!["build"]),
                    calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                    proof: TreeProof::Absent,
                    default_branch: None,
                    base_branch: None,
                },
                NeverSign,
            ),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            Config::inferred("main", vec!["build".into()]),
            ConfigSource::Inferred,
        )
        .unwrap();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let branch = candidate_branch(7);
        let command = Command {
            id: 4,
            pr: 7,
            generation: 2,
            action: Action::CreateCandidate {
                branch: branch.clone(),
                base_ref: "main".into(),
                base_sha: a.clone(),
                head_sha: b.clone(),
            },
        };
        let mut context = SessionContext::default();
        context.branches.insert(
            branch,
            BranchIntent {
                pr: 7,
                generation: 2,
                base_sha: a,
                head_sha: b,
                candidate_sha: None,
                candidate_tree_sha: None,
            },
        );
        (session, command, context)
    }

    fn create_fixture(
        merge_status: u16,
        merge_message: &'static str,
    ) -> (
        QueueSession<CreateFixture, NeverSign>,
        Command,
        SessionContext,
    ) {
        create_session(CreateFixture {
            merge_status,
            merge_message,
            prebuild_failure: None,
            comparison: None,
            requests: std::cell::RefCell::new(Vec::new()),
        })
    }

    fn create_session(
        fixture: CreateFixture,
    ) -> (
        QueueSession<CreateFixture, NeverSign>,
        Command,
        SessionContext,
    ) {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        let session = QueueSession::new(
            GitHubApi::new(fixture, NeverSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let branch = candidate_branch(7);
        let command = Command {
            id: 4,
            pr: 7,
            generation: 2,
            action: Action::CreateCandidate {
                branch: branch.clone(),
                base_ref: "main".into(),
                base_sha: a.clone(),
                head_sha: b.clone(),
            },
        };
        let mut context = SessionContext::default();
        context
            .recovery_branches
            .insert(branch.clone(), branch.clone());
        context.branches.insert(
            branch,
            BranchIntent {
                pr: 7,
                generation: 2,
                base_sha: a,
                head_sha: b,
                candidate_sha: None,
                candidate_tree_sha: None,
            },
        );
        session.record_intent(&command, &mut context).unwrap();
        (session, command, context)
    }

    fn recovery_fixture(
        merge_status: u16,
    ) -> (
        QueueSession<RecoveryRefFixture, NeverSign>,
        Command,
        SessionContext,
        Sha,
        Sha,
    ) {
        recovery_session(RecoveryRefFixture::new(merge_status))
    }

    fn recovery_session(
        fixture: RecoveryRefFixture,
    ) -> (
        QueueSession<RecoveryRefFixture, NeverSign>,
        Command,
        SessionContext,
        Sha,
        Sha,
    ) {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        let session = QueueSession::new(
            GitHubApi::new(fixture, NeverSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let branch = candidate_branch(7);
        let command = Command {
            id: 4,
            pr: 7,
            generation: 2,
            action: Action::CreateCandidate {
                branch: branch.clone(),
                base_ref: "main".into(),
                base_sha: a.clone(),
                head_sha: b.clone(),
            },
        };
        let mut context = SessionContext::default();
        session.record_intent(&command, &mut context).unwrap();
        (session, command, context, a, b)
    }

    #[test]
    fn unowned_deterministic_ref_is_left_alone_and_uses_a_fresh_sibling() {
        let auth = Auth::installation_token("opaque!secret");
        let (session, command, mut context, a, b) = recovery_fixture(201);
        let branch = candidate_branch(7);
        let outcome = run_ready(session.create_candidate(
            &auth,
            &command,
            &branch,
            "main",
            &a,
            &b,
            &mut context,
        ))
        .unwrap();
        let CommandExecution::Settle(CommandOutcome::CandidateCreatedOnBranch {
            base_sha,
            candidate_sha,
            candidate_tree_sha,
            branch: recovered,
        }) = outcome
        else {
            panic!("expected a recovered candidate, got {outcome:?}");
        };
        assert_eq!(base_sha, a);
        assert_eq!(candidate_sha, "c".repeat(40));
        assert_eq!(candidate_tree_sha, "d".repeat(40));
        assert_eq!(recovered, "mergespan/queue/7-r5");
        assert_eq!(
            session.api.transport().sibling.borrow().as_deref(),
            Some(recovered.as_str())
        );
        let requests = session.api.transport().requests.borrow();
        assert!(
            !requests
                .iter()
                .any(|(method, _)| matches!(method, Method::Delete | Method::Patch | Method::Put)),
            "recovery must never move or delete the pre-existing ref: {requests:?}"
        );
        assert!(requests.iter().any(|(method, url)| *method == Method::Get
            && url.ends_with("/branches/mergespan%2Fqueue%2F7")));
        assert_eq!(
            context
                .branches
                .get(&recovered)
                .and_then(|intent| intent.candidate_sha.as_deref()),
            Some(candidate_sha.as_str())
        );
        assert_eq!(
            context.recovery_branches.get(&branch).map(String::as_str),
            Some(recovered.as_str())
        );
    }

    #[test]
    fn exact_base_deterministic_ref_without_ownership_evidence_is_untouched() {
        let auth = Auth::installation_token("opaque!secret");
        let (session, command, mut context, a, b) =
            recovery_session(RecoveryRefFixture::with_deterministic(201, "a".repeat(40)));
        let branch = candidate_branch(7);
        let outcome = run_ready(session.create_candidate(
            &auth,
            &command,
            &branch,
            "main",
            &a,
            &b,
            &mut context,
        ))
        .unwrap();
        let CommandExecution::Settle(CommandOutcome::CandidateCreatedOnBranch {
            branch: recovered,
            ..
        }) = outcome
        else {
            panic!("an exact-base ref without durable ownership must use a sibling");
        };
        assert_eq!(recovered, "mergespan/queue/7-r5");
        let requests = session.api.transport().requests.borrow();
        assert!(
            !requests
                .iter()
                .any(|(method, _)| matches!(method, Method::Delete | Method::Patch | Method::Put)),
            "the pre-existing exact-base ref must stay untouched: {requests:?}"
        );
    }

    #[test]
    fn recorded_ownership_replays_an_exact_base_ref_without_a_sibling() {
        // `create_fixture` seeds the durable create-ownership record and only
        // serves the deterministic ref. A sibling attempt would panic.
        let (session, command, mut context) =
            create_fixture(409, "Merge conflict between base and head");
        assert!(context.recovery_branches.contains_key(&candidate_branch(7)));
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::Failed {
                kind: FailureKind::MergeConflict,
                ..
            })
        ));
    }

    #[test]
    fn missing_owned_ref_revokes_evidence_before_ambiguous_recreate() {
        let auth = Auth::installation_token("test-only");
        let c = "c".repeat(40);
        let (session, create, mut context, _, _) =
            recovery_session(RecoveryRefFixture::with_deterministic(201, c.clone()));
        let branch = candidate_branch(7);
        let prior = context.branches.get_mut(&branch).unwrap();
        prior.candidate_sha = Some(c.clone());
        prior.candidate_tree_sha = Some("d".repeat(40));
        context
            .recovery_branches
            .insert(branch.clone(), branch.clone());
        let transport = session.api.transport();
        transport.deterministic_missing.set(true);
        transport.create_ref_failure.set(Some(503));

        let missing = run_ready(session.execute(&auth, &create, 1, &mut context)).unwrap();
        assert!(matches!(missing, CommandExecution::Retry(_)));
        assert!(
            transport
                .requests
                .borrow()
                .iter()
                .all(|(method, _)| *method == Method::Get),
            "revocation must be checkpointed before attempting to recreate"
        );
        assert!(!context.recovery_branches.contains_key(&branch));
        assert!(context.branches[&branch].candidate_sha.is_none());
        assert!(context.branches[&branch].candidate_tree_sha.is_none());

        let reload = |context: &SessionContext| -> SessionContext {
            serde_json::from_slice(&serde_json::to_vec(context).unwrap()).unwrap()
        };
        let mut context = reload(&context);
        let ambiguous =
            run_ready(session.execute_with_recovery(&auth, &create, 2, &mut context, true))
                .unwrap();
        assert!(matches!(ambiguous, CommandExecution::Retry(_)));
        assert!(transport.create_ref_failure.get().is_none());
        // Someone else restores the old exact candidate, not just its parents or tree.
        transport.deterministic_missing.set(false);
        let mut context = reload(&context);
        transport.requests.borrow_mut().clear();
        let cleanup = Command {
            id: 9,
            pr: 7,
            generation: 2,
            action: Action::CleanupCandidate {
                branch: branch.clone(),
                candidate_sha: Some(c),
                reuse_pr_head: false,
            },
        };
        let cleaned = run_ready(session.execute(&auth, &cleanup, 3, &mut context.clone())).unwrap();
        assert!(matches!(
            cleaned,
            CommandExecution::Settle(CommandOutcome::CandidateCleaned)
        ));
        assert!(transport
            .requests
            .borrow()
            .iter()
            .all(|(method, url)| { *method == Method::Get && !url.contains("/actions/") }));

        let replay =
            run_ready(session.execute_with_recovery(&auth, &create, 4, &mut context, true))
                .unwrap();
        assert!(matches!(
            replay,
            CommandExecution::Settle(CommandOutcome::CandidateCreatedOnBranch { branch, .. })
                if branch == "mergespan/queue/7-r5"
        ));
    }

    /// A recovery fixture whose deterministic ref was already created by this
    /// runtime, so the owned ref (not a sibling) is the merge target.
    fn owned_recovery_session(
        fixture: RecoveryRefFixture,
    ) -> (
        QueueSession<RecoveryRefFixture, NeverSign>,
        Command,
        SessionContext,
        Sha,
        Sha,
    ) {
        let (session, command, mut context, a, b) = recovery_session(fixture);
        let branch = candidate_branch(7);
        context.recovery_branches.insert(branch.clone(), branch);
        (session, command, context, a, b)
    }

    /// Counts merge POSTs without holding a `RefCell` borrow across awaits.
    fn merge_posts(session: &QueueSession<RecoveryRefFixture, NeverSign>) -> usize {
        session
            .api
            .transport()
            .requests
            .borrow()
            .iter()
            .filter(|(method, url)| *method == Method::Post && url.ends_with("/merges"))
            .count()
    }

    #[test]
    fn merged_but_stale_ref_read_retries_then_reuses_the_original_branch() {
        let auth = Auth::installation_token("test-only");
        let (a, c, d) = ("a".repeat(40), "c".repeat(40), "d".repeat(40));
        let fixture = RecoveryRefFixture::with_deterministic(201, a.clone());
        // Read 1 (initial) and read 2 (after the merge) still see the
        // pre-write base; only the replay sees the merge commit.
        fixture
            .deterministic_reads
            .borrow_mut()
            .extend([a.clone(), a.clone(), c.clone()]);
        let (session, command, mut context, _, _) = owned_recovery_session(fixture);
        let branch = candidate_branch(7);

        let first =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, false))
                .unwrap();
        let CommandExecution::Retry(message) = first else {
            panic!("a stale ref after a created merge must retry, got {first:?}");
        };
        assert!(
            message.contains("pre-merge base") && message.contains(&a),
            "{message}"
        );
        assert_eq!(merge_posts(&session), 1);
        assert_eq!(
            session
                .api
                .transport()
                .requests
                .borrow()
                .iter()
                .filter(|(method, _)| *method == Method::Post)
                .count(),
            1,
            "a stale read must not create another ref or retry the merge"
        );
        assert!(context.branches[&branch].candidate_sha.is_none());

        // The platform persists the context between attempts.
        let mut context: SessionContext =
            serde_json::from_slice(&serde_json::to_vec(&context).unwrap()).unwrap();
        let replay =
            run_ready(session.execute_with_recovery(&auth, &command, 2, &mut context, true))
                .unwrap();
        assert!(
            matches!(
                replay,
                CommandExecution::Settle(CommandOutcome::CandidateCreated {
                    ref base_sha,
                    ref candidate_sha,
                    ref candidate_tree_sha,
                }) if base_sha == &a && candidate_sha == &c && candidate_tree_sha == &d
            ),
            "{replay:?}"
        );
        assert_eq!(
            context.branches[&branch].candidate_sha.as_deref(),
            Some(c.as_str())
        );
        // The replay adopted C from the original branch: no second merge and
        // no `-r<nonce>` sibling.
        assert_eq!(merge_posts(&session), 1);
        assert!(
            !session
                .api
                .transport()
                .requests
                .borrow()
                .iter()
                .any(|(method, url)| *method == Method::Post && url.ends_with("/git/refs")),
            "the replay must reuse the original branch"
        );
    }

    #[test]
    fn already_up_to_date_with_stale_base_ref_retries() {
        let auth = Auth::installation_token("test-only");
        let a = "a".repeat(40);
        let fixture = RecoveryRefFixture::with_deterministic(204, a.clone());
        fixture
            .deterministic_reads
            .borrow_mut()
            .extend([a.clone(), a.clone()]);
        let (session, command, mut context, _, _) = owned_recovery_session(fixture);

        let outcome =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, true))
                .unwrap();
        let CommandExecution::Retry(message) = outcome else {
            panic!(
                "a stale base read after an already-up-to-date merge must retry, got {outcome:?}"
            );
        };
        assert!(
            message.contains("already up to date") && message.contains("pre-merge base"),
            "{message}"
        );
        assert_eq!(merge_posts(&session), 1);
    }

    #[test]
    fn candidate_merge_404_on_a_fresh_base_ref_retries_then_creates_the_candidate() {
        let auth = Auth::installation_token("test-only");
        let (a, c, d) = ("a".repeat(40), "c".repeat(40), "d".repeat(40));
        let fixture = RecoveryRefFixture::with_deterministic(201, a.clone());
        // GitHub just confirmed the ref at A, but the merge endpoint cannot
        // see it yet. Reads: initial, after the 404, replay, after the merge.
        fixture.merge_script.borrow_mut().push_back(404);
        fixture.deterministic_reads.borrow_mut().extend([
            a.clone(),
            a.clone(),
            a.clone(),
            c.clone(),
        ]);
        let (session, command, mut context, _, _) = owned_recovery_session(fixture);
        let branch = candidate_branch(7);

        let first =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, false))
                .unwrap();
        let CommandExecution::Retry(message) = first else {
            panic!("a 404 merge into a ref still at the base must retry, got {first:?}");
        };
        assert!(
            message.contains("HTTP 404") && message.contains(&a),
            "{message}"
        );
        assert_eq!(merge_posts(&session), 1);
        assert_eq!(
            context.recovery_branches.get(&branch),
            Some(&branch),
            "the verified create keeps its ownership across the retry"
        );

        let mut context: SessionContext =
            serde_json::from_slice(&serde_json::to_vec(&context).unwrap()).unwrap();
        let replay =
            run_ready(session.execute_with_recovery(&auth, &command, 2, &mut context, true))
                .unwrap();
        assert!(
            matches!(
                replay,
                CommandExecution::Settle(CommandOutcome::CandidateCreated {
                    ref base_sha,
                    ref candidate_sha,
                    ref candidate_tree_sha,
                }) if base_sha == &a && candidate_sha == &c && candidate_tree_sha == &d
            ),
            "{replay:?}"
        );
        assert_eq!(merge_posts(&session), 2);
        assert!(
            !session
                .api
                .transport()
                .requests
                .borrow()
                .iter()
                .any(|(method, url)| *method == Method::Post && url.ends_with("/git/refs")),
            "the replay must merge into the original ref"
        );
    }

    #[test]
    fn candidate_merge_404_with_the_ref_gone_revokes_ownership_and_retries() {
        let auth = Auth::installation_token("test-only");
        let a = "a".repeat(40);
        let fixture = RecoveryRefFixture::with_deterministic(404, a.clone());
        fixture.missing_after_merge_404.set(true);
        let (session, command, mut context, _, _) = owned_recovery_session(fixture);
        let branch = candidate_branch(7);

        let outcome =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, false))
                .unwrap();
        let CommandExecution::Retry(message) = outcome else {
            panic!("a 404 merge into a vanished ref must retry, got {outcome:?}");
        };
        assert!(message.contains("is missing"), "{message}");
        assert!(!context.recovery_branches.contains_key(&branch));
        assert_eq!(merge_posts(&session), 1);
    }

    #[test]
    fn candidate_merge_404_with_the_ref_moved_still_fails() {
        let auth = Auth::installation_token("test-only");
        let (a, e) = ("a".repeat(40), "e".repeat(40));
        let fixture = RecoveryRefFixture::with_deterministic(404, a.clone());
        fixture
            .deterministic_reads
            .borrow_mut()
            .extend([a.clone(), e]);
        let (session, command, mut context, _, _) = owned_recovery_session(fixture);

        let outcome =
            run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, false))
                .unwrap();
        match outcome {
            CommandExecution::Settle(CommandOutcome::Failed { kind, message }) => {
                assert_eq!(kind, FailureKind::Other);
                assert!(
                    message.contains("candidate merge failed (HTTP 404)"),
                    "{message}"
                );
                assert!(message.contains("Base does not exist"), "{message}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn unrelated_ref_sha_after_a_merge_still_blocks() {
        let auth = Auth::installation_token("test-only");
        let (a, b, d) = ("a".repeat(40), "b".repeat(40), "d".repeat(40));
        for (merge_status, reads, expected) in [
            (201_u16, vec![a.clone(), d.clone()], d.clone()),
            (204_u16, vec![a.clone(), b.clone()], b.clone()),
        ] {
            let fixture = RecoveryRefFixture::with_deterministic(merge_status, a.clone());
            fixture.deterministic_reads.borrow_mut().extend(reads);
            let (session, command, mut context, _, _) = owned_recovery_session(fixture);
            let outcome =
                run_ready(session.execute_with_recovery(&auth, &command, 1, &mut context, true))
                    .unwrap();
            let CommandExecution::Blocked(message) = outcome else {
                panic!("an unrelated ref read must fail closed, got {outcome:?}");
            };
            assert!(message.contains(&expected), "{merge_status}: {message}");
        }
    }

    #[test]
    fn stale_ref_retries_are_bounded_by_the_outbox_attempt_cap() {
        use crate::coordinator::{
            Coordinator, OutboxPhase, PullRequestFetch, WorkOp, MAX_ATTEMPTS,
        };

        let auth = Auth::installation_token("test-only");
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        // Every merge creates C, but every read of the branch still returns
        // the pre-write base: the eventually-consistent read never converges.
        let fixture = RecoveryRefFixture::with_deterministic(201, a.clone());
        let session = QueueSession::new(
            GitHubApi::new(fixture, NeverSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config.clone(),
        )
        .unwrap();
        let mut queue = Coordinator::new("acme/demo", config, Some(a.clone()));
        let branch = candidate_branch(7);
        let now0 = 100u64;
        queue.on_webhook_hint(now0, WebhookHint::PullRequest { number: 7 });
        let observe = queue.on_alarm(now0).expect("observe work");
        assert!(matches!(
            observe.op,
            WorkOp::ObservePullRequest { number: 7 }
        ));
        queue
            .apply_work(
                now0,
                observe.key,
                WorkResult::PullRequest(PullRequestFetch::Found(PullRequestObservation {
                    number: 7,
                    state: PrState::Open,
                    draft: false,
                    base_ref: "main".into(),
                    base_repo_full_name: "acme/demo".into(),
                    head_repo_full_name: "acme/demo".into(),
                    head_sha: b.clone(),
                    base_sha: a.clone(),
                    labels: BTreeSet::from(["queue".to_owned()]),
                    head_actor: HeadActor::External,
                    seq: observe.seq,
                })),
            )
            .unwrap();
        // The command assumes this runtime already created the deterministic
        // ref, exactly as a prior verified create would have recorded.
        queue
            .session_mut()
            .recovery_branches
            .insert(branch.clone(), branch.clone());

        let mut now = now0;
        let create_id = loop {
            let work = queue.on_alarm(now).expect("candidate work");
            match &work.op {
                WorkOp::VerifyDefaultBranch => {
                    let bound = queue.state().config.base.clone();
                    queue
                        .apply_work(now, work.key, WorkResult::DefaultBranch(Ok(bound)))
                        .unwrap();
                }
                WorkOp::Command(command)
                    if matches!(command.action, Action::PublishCheckRun { .. }) =>
                {
                    // Display-only check publications are not what this test
                    // exercises; settle them exactly as the real adapter does.
                    queue
                        .apply_work(
                            now,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Settle(
                                CommandOutcome::Completed,
                            ))),
                        )
                        .unwrap();
                }
                WorkOp::Command(command)
                    if matches!(command.action, Action::VerifyPullRequestHeadReuse { .. }) =>
                {
                    queue
                        .apply_work(
                            now,
                            work.key,
                            WorkResult::Command(Ok(CommandExecution::Settle(
                                CommandOutcome::PullRequestHeadReuseUnavailable,
                            ))),
                        )
                        .unwrap();
                }
                WorkOp::Command(command)
                    if matches!(command.action, Action::CreateCandidate { .. }) =>
                {
                    let id = command.id;
                    let attempts = queue.state().outbox[&id].attempts;
                    if attempts > 1 {
                        assert!(
                            work.recovery,
                            "attempt {attempts} must be a read-first replay"
                        );
                        assert_eq!(
                            queue.state().outbox[&id].phase,
                            OutboxPhase::Recovering,
                            "attempt {attempts}"
                        );
                    }
                    session.record_intent(command, queue.session_mut()).unwrap();
                    let result = run_ready(session.execute_with_recovery(
                        &auth,
                        command,
                        work.seq,
                        queue.session_mut(),
                        work.recovery,
                    ))
                    .map_err(|error| error.to_string());
                    assert!(
                        matches!(&result, Ok(CommandExecution::Retry(_))),
                        "attempt {attempts}: {result:?}"
                    );
                    queue
                        .apply_work(now, work.key, WorkResult::Command(result))
                        .unwrap();
                    if attempts == 1 {
                        let state = queue.state();
                        assert!(
                            state.blocked.is_none(),
                            "the first Retry must not populate state.blocked"
                        );
                        let entry = &state.outbox[&id];
                        assert_eq!(entry.phase, OutboxPhase::Ambiguous);
                        assert!(
                            entry
                                .last_error
                                .as_deref()
                                .is_some_and(|message| message.contains("pre-merge base")),
                            "{:?}",
                            entry.last_error
                        );
                        now = entry.next_attempt_at_ms;
                    } else if attempts >= MAX_ATTEMPTS {
                        break id;
                    } else {
                        now = queue.state().outbox[&id].next_attempt_at_ms;
                    }
                }
                other => panic!("unexpected work {other:?}"),
            }
        };
        let state = queue.state();
        let blocked = state
            .blocked
            .as_ref()
            .expect("attempt cap must fail closed");
        assert_eq!(blocked.command_id, Some(create_id));
        assert_eq!(state.outbox[&create_id].attempts, MAX_ATTEMPTS);
        assert_eq!(state.outbox[&create_id].phase, OutboxPhase::Blocked);
        assert_eq!(merge_posts(&session), MAX_ATTEMPTS as usize);
    }

    #[test]
    fn terminal_create_refusal_retires_local_generation_without_remote_cleanup() {
        let auth = Auth::installation_token("test-only");
        let (session, mut create, mut context, _, _) = recovery_fixture(201);
        let deterministic = candidate_branch(7);
        let old_sibling = "mergespan/queue/7-r4".to_owned();
        let prior = context.branches[&deterministic].clone();
        context.branches.insert(old_sibling.clone(), prior);
        context
            .recovery_branches
            .insert(deterministic.clone(), old_sibling);
        let transport = session.api.transport();
        transport.create_ref_failure.set(Some(403));

        let refusal = run_ready(session.execute(&auth, &create, 1, &mut context)).unwrap();
        assert!(matches!(
            refusal,
            CommandExecution::Settle(CommandOutcome::CandidateCreationFailed {
                kind: FailureKind::Other,
                branch: None,
                ..
            })
        ));
        assert!(transport.requests.borrow().iter().all(|(method, url)| {
            !matches!(method, Method::Delete | Method::Patch | Method::Put)
                && !url.contains("/actions/")
        }));

        let mut context: SessionContext =
            serde_json::from_slice(&serde_json::to_vec(&context).unwrap()).unwrap();
        create.id = 10;
        create.generation = 3;
        session.record_intent(&create, &mut context).unwrap();
        assert!(!context.recovery_branches.contains_key(&deterministic));
        assert!(context
            .branches
            .values()
            .all(|intent| intent.generation != 2));
        let next = run_ready(session.execute(&auth, &create, 2, &mut context)).unwrap();
        assert!(matches!(
            next,
            CommandExecution::Settle(CommandOutcome::CandidateCreatedOnBranch { branch, .. })
                if branch == "mergespan/queue/7-r10"
        ));
    }

    #[test]
    fn prebuild_retirement_leaves_an_unowned_exact_base_orphan_untouched() {
        let auth = Auth::installation_token("opaque!secret");
        let (session, _create, mut context, a, b) =
            recovery_session(RecoveryRefFixture::with_deterministic(201, "a".repeat(40)));
        let branch = candidate_branch(7);
        let cleanup = Command {
            id: 9,
            pr: 7,
            generation: 2,
            action: Action::CleanupCandidate {
                branch: branch.clone(),
                candidate_sha: None,
                reuse_pr_head: false,
            },
        };
        let outcome = run_ready(session.cleanup_candidate(
            &auth,
            &cleanup,
            &branch,
            None,
            &mut context,
            false,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::CandidateCleaned)
        ));
        assert!(!context.branches.contains_key(&branch));
        let requests = session.api.transport().requests.borrow();
        assert!(
            !requests
                .iter()
                .any(|(method, _)| matches!(method, Method::Delete | Method::Patch | Method::Put)),
            "the unowned orphan must not be deleted: {requests:?}"
        );
        assert!(
            !requests
                .iter()
                .any(|(_, url)| url.ends_with("/actions/runs")),
            "the unowned orphan's runs must not be read or cancelled: {requests:?}"
        );
        drop(requests);

        // The next generation can record its own intent and re-reconcile.
        let create = Command {
            id: 10,
            pr: 7,
            generation: 3,
            action: Action::CreateCandidate {
                branch: branch.clone(),
                base_ref: "main".into(),
                base_sha: a.clone(),
                head_sha: b.clone(),
            },
        };
        session.record_intent(&create, &mut context).unwrap();
        let outcome = run_ready(session.create_candidate(
            &auth,
            &create,
            &branch,
            "main",
            &a,
            &b,
            &mut context,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::CandidateCreatedOnBranch { .. })
        ));
    }

    #[test]
    fn prebuild_retirement_leaves_a_matching_parents_orphan_untouched() {
        let auth = Auth::installation_token("opaque!secret");
        let (session, _create, mut context, _a, _b) =
            recovery_session(RecoveryRefFixture::with_deterministic(201, "c".repeat(40)));
        let branch = candidate_branch(7);
        let cleanup = Command {
            id: 9,
            pr: 7,
            generation: 2,
            action: Action::CleanupCandidate {
                branch: branch.clone(),
                candidate_sha: None,
                reuse_pr_head: false,
            },
        };
        let outcome = run_ready(session.cleanup_candidate(
            &auth,
            &cleanup,
            &branch,
            None,
            &mut context,
            false,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::CandidateCleaned)
        ));
        let requests = session.api.transport().requests.borrow();
        assert!(!requests
            .iter()
            .any(|(method, _)| matches!(method, Method::Delete | Method::Patch | Method::Put)));
        assert!(!requests
            .iter()
            .any(|(_, url)| url.ends_with("/actions/runs")));
    }

    #[test]
    fn sibling_cleanup_retires_its_alias_and_intents_for_the_next_generation() {
        let auth = Auth::installation_token("opaque!secret");
        let (session, _create, mut context, a, b) = recovery_session(RecoveryRefFixture::new(201));
        let branch = candidate_branch(7);
        let sibling = "mergespan/queue/7-r5".to_owned();
        *session.api.transport().sibling.borrow_mut() = Some(sibling.clone());
        context.branches.insert(
            sibling.clone(),
            BranchIntent {
                pr: 7,
                generation: 2,
                base_sha: a.clone(),
                head_sha: b.clone(),
                candidate_sha: Some("c".repeat(40)),
                candidate_tree_sha: Some("d".repeat(40)),
            },
        );
        context
            .recovery_branches
            .insert(branch.clone(), sibling.clone());
        let other = candidate_branch(8);
        context.branches.insert(
            other.clone(),
            BranchIntent {
                pr: 8,
                generation: 2,
                base_sha: a.clone(),
                head_sha: b.clone(),
                candidate_sha: Some("e".repeat(40)),
                candidate_tree_sha: Some("f".repeat(40)),
            },
        );

        let cleanup = Command {
            id: 9,
            pr: 7,
            generation: 2,
            action: Action::CleanupCandidate {
                branch: sibling.clone(),
                candidate_sha: Some("c".repeat(40)),
                reuse_pr_head: false,
            },
        };
        let outcome = run_ready(session.cleanup_candidate(
            &auth,
            &cleanup,
            &sibling,
            Some(&"c".repeat(40)),
            &mut context,
            false,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::CandidateCleaned)
        ));
        assert!(!context.branches.contains_key(&branch));
        assert!(!context.branches.contains_key(&sibling));
        assert!(!context.recovery_branches.contains_key(&branch));
        assert!(
            context.branches.contains_key(&other),
            "unaffected PR intent must survive sibling retirement"
        );

        let create = Command {
            id: 11,
            pr: 7,
            generation: 3,
            action: Action::CreateCandidate {
                branch: branch.clone(),
                base_ref: "main".into(),
                base_sha: a.clone(),
                head_sha: b.clone(),
            },
        };
        session.record_intent(&create, &mut context).unwrap();
        let outcome = run_ready(session.create_candidate(
            &auth,
            &create,
            &branch,
            "main",
            &a,
            &b,
            &mut context,
        ))
        .unwrap();
        let CommandExecution::Settle(CommandOutcome::CandidateCreatedOnBranch {
            branch: recovered,
            ..
        }) = outcome
        else {
            panic!("the next generation must create its own sibling");
        };
        assert_eq!(recovered, "mergespan/queue/7-r11");
    }

    #[test]
    fn recovery_merge_conflict_reports_the_owned_sibling_for_cleanup() {
        let auth = Auth::installation_token("opaque!secret");
        let (session, command, mut context, a, b) = recovery_fixture(409);
        let branch = candidate_branch(7);
        let outcome = run_ready(session.create_candidate(
            &auth,
            &command,
            &branch,
            "main",
            &a,
            &b,
            &mut context,
        ))
        .unwrap();
        let CommandExecution::Settle(CommandOutcome::CandidateCreationFailed {
            kind,
            branch: Some(recovered),
            ..
        }) = outcome
        else {
            panic!("expected an owned recovery failure, got {outcome:?}");
        };
        assert_eq!(kind, FailureKind::MergeConflict);
        assert_eq!(recovered, "mergespan/queue/7-r5");
        assert!(
            !session
                .api
                .transport()
                .requests
                .borrow()
                .iter()
                .any(|(method, _)| matches!(method, Method::Delete | Method::Patch | Method::Put)),
            "the old deterministic ref must not be moved or deleted"
        );
    }

    #[test]
    fn absent_file_loads_defaults_and_checks_from_branch_rules() {
        let auth = Auth::installation_token("opaque!secret");
        let (session, bootstrap) = run_ready(QueueSession::load(
            GitHubApi::new(
                ConfigDriftTransport {
                    file: std::cell::RefCell::new(None),
                    rules: std::cell::RefCell::new(vec!["build", "lint"]),
                    calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                    proof: TreeProof::Absent,
                    default_branch: None,
                    base_branch: None,
                },
                NeverSign,
            ),
            "acme/demo",
            5,
            &auth,
        ))
        .unwrap();
        assert_eq!(bootstrap.config_source, ConfigSource::Inferred);
        assert_eq!(bootstrap.config.base, "main");
        assert_eq!(bootstrap.config.queue_label, "queue");
        assert_eq!(bootstrap.config.urgent_label, "urgent");
        assert_eq!(bootstrap.config.timeout_minutes, 60);
        assert!(bootstrap.config.same_repo_only);
        assert_eq!(
            bootstrap.config.required_checks,
            vec!["build".to_string(), "lint".to_string()]
        );
        assert_eq!(session.config(), &bootstrap.config);
        assert!(session
            .api
            .transport()
            .calls
            .borrow()
            .iter()
            .any(|url| url.ends_with("/rules/branches/main")));
    }

    #[test]
    fn absent_file_without_useful_rules_fails_closed_at_load() {
        let auth = Auth::installation_token("opaque!secret");
        for rules in [vec![], vec!["mergespan"]] {
            let result = run_ready(QueueSession::load(
                GitHubApi::new(
                    ConfigDriftTransport {
                        file: std::cell::RefCell::new(None),
                        rules: std::cell::RefCell::new(rules),
                        calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                        proof: TreeProof::Absent,
                        default_branch: None,
                        base_branch: None,
                    },
                    NeverSign,
                ),
                "acme/demo",
                5,
                &auth,
            ));
            assert!(matches!(result, Err(QueueError::ConfigInference(_))));
        }
    }

    #[test]
    fn a_contents_404_without_tree_proof_never_infers() {
        let auth = Auth::installation_token("opaque!secret");
        for proof in [
            TreeProof::Unreadable,
            TreeProof::Malformed,
            TreeProof::Truncated,
            TreeProof::NonDirectory,
        ] {
            let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let result = run_ready(QueueSession::load(
                GitHubApi::new(
                    ConfigDriftTransport {
                        file: std::cell::RefCell::new(None),
                        rules: std::cell::RefCell::new(vec!["build"]),
                        calls: std::rc::Rc::clone(&calls),
                        proof,
                        default_branch: None,
                        base_branch: None,
                    },
                    NeverSign,
                ),
                "acme/demo",
                5,
                &auth,
            ));
            assert!(
                matches!(result, Err(QueueError::ConfigInferenceAmbiguous(_))),
                "{proof:?}: an unproven contents 404 must not infer"
            );
            assert!(
                !calls.borrow().iter().any(|url| url.contains("/rules/")),
                "{proof:?}: rules must not be read without proof of absence"
            );
        }

        // A proved regular-directory path with the file absent is a terminal
        // 'not a regular file' inference failure, not an ambiguous read.
        let result = run_ready(QueueSession::load(
            GitHubApi::new(
                ConfigDriftTransport {
                    file: std::cell::RefCell::new(None),
                    rules: std::cell::RefCell::new(vec!["build"]),
                    calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                    proof: TreeProof::Present,
                    default_branch: None,
                    base_branch: None,
                },
                NeverSign,
            ),
            "acme/demo",
            5,
            &auth,
        ));
        assert!(matches!(result, Err(QueueError::ConfigInference(_))));
    }

    #[test]
    fn an_existing_file_wins_and_an_invalid_file_never_falls_back() {
        let auth = Auth::installation_token("opaque!secret");
        let (_, bootstrap) = run_ready(QueueSession::load(
            GitHubApi::new(
                ConfigDriftTransport {
                    file: std::cell::RefCell::new(Some(LINT_CONFIG_BASE64)),
                    rules: std::cell::RefCell::new(vec![]),
                    calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                    proof: TreeProof::Absent,
                    default_branch: None,
                    base_branch: None,
                },
                NeverSign,
            ),
            "acme/demo",
            5,
            &auth,
        ))
        .unwrap();
        assert_eq!(bootstrap.config_source, ConfigSource::File);
        assert_eq!(bootstrap.config.required_checks, vec!["lint".to_string()]);

        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let transport = ConfigDriftTransport {
            file: std::cell::RefCell::new(Some(INVALID_CONFIG_BASE64)),
            rules: std::cell::RefCell::new(vec!["build"]),
            calls: std::rc::Rc::clone(&calls),
            proof: TreeProof::Absent,
            default_branch: None,
            base_branch: None,
        };
        let result = run_ready(QueueSession::load(
            GitHubApi::new(transport, NeverSign),
            "acme/demo",
            5,
            &auth,
        ));
        assert!(matches!(result, Err(QueueError::Config(_))));
        assert!(
            !calls.borrow().iter().any(|url| url.contains("/rules/")),
            "an invalid existing file must be a hard stop, not an inference fallback"
        );
    }

    #[test]
    fn candidate_start_rederives_inferred_rules_and_retires_on_same_sha_drift() {
        let auth = Auth::installation_token("opaque!secret");
        let (session, command, mut context) = drift_fixture();
        *session.api.transport().rules.borrow_mut() = vec!["build", "lint"];
        let Action::CreateCandidate {
            branch,
            base_ref,
            base_sha,
            head_sha,
        } = &command.action
        else {
            panic!("create command");
        };
        let outcome = run_ready(session.create_candidate(
            &auth,
            &command,
            branch,
            base_ref,
            base_sha,
            head_sha,
            &mut context,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::Failed {
                kind: FailureKind::Stale,
                ..
            })
        ));
        assert!(!session
            .api
            .transport()
            .calls
            .borrow()
            .iter()
            .any(|url| url.contains("/branches/mergespan%2Fqueue%2F7")));
    }

    #[test]
    fn candidate_start_file_appearance_wins_without_a_value_change() {
        let auth = Auth::installation_token("opaque!secret");
        let (session, command, mut context) = drift_fixture();
        *session.api.transport().file.borrow_mut() = Some(BUILD_CONFIG_BASE64);
        let Action::CreateCandidate {
            branch,
            base_ref,
            base_sha,
            head_sha,
        } = &command.action
        else {
            panic!("create command");
        };
        let outcome = run_ready(session.create_candidate(
            &auth,
            &command,
            branch,
            base_ref,
            base_sha,
            head_sha,
            &mut context,
        ));
        assert!(
            session
                .api
                .transport()
                .calls
                .borrow()
                .iter()
                .any(|url| url.contains("/branches/mergespan%2Fqueue%2F7")),
            "an identical file takes effect without invalidating the candidate"
        );
        assert!(outcome.is_err(), "the fixture stops after config preflight");

        let (session, command, mut context) = drift_fixture();
        *session.api.transport().file.borrow_mut() = Some(LINT_CONFIG_BASE64);
        let Action::CreateCandidate {
            branch,
            base_ref,
            base_sha,
            head_sha,
        } = &command.action
        else {
            panic!("create command");
        };
        let outcome = run_ready(session.create_candidate(
            &auth,
            &command,
            branch,
            base_ref,
            base_sha,
            head_sha,
            &mut context,
        ))
        .unwrap();
        assert!(matches!(
            outcome,
            CommandExecution::Settle(CommandOutcome::Failed {
                kind: FailureKind::Stale,
                ..
            })
        ));
    }

    #[test]
    fn command_logging_covers_prebuild_reads_and_early_results() {
        let (session, command, _) = create_fixture(200, "");
        let auth = Auth::installation_token("opaque!secret");
        for (path, status, request_id) in [
            ("/pulls/7", 503, Some("ABCD:1234")),
            ("/contents/.github/mergespan.toml", 404, None),
        ] {
            let _ = take_test_logs();
            let session = QueueSession::new(
                GitHubApi::new(
                    CreateFixture {
                        merge_status: 200,
                        merge_message: "",
                        prebuild_failure: Some((path, status)),
                        comparison: None,
                        requests: std::cell::RefCell::new(Vec::new()),
                    },
                    NeverSign,
                ),
                session.repo().clone(),
                5,
                session.config().clone(),
            )
            .unwrap();
            let result = run_ready(session.log_command(&auth, &command, 1, async |session| {
                match session
                    .observe_pull_request(&auth, 7, 1, HeadActor::Unknown)
                    .await
                {
                    Ok(_) => assert!(session.load_config(&auth, &"a".repeat(40)).await.is_err()),
                    Err(_) => assert_eq!(path, "/pulls/7"),
                }
                Ok::<_, String>(CommandExecution::Retry("prebuild unavailable".into()))
            }));
            assert!(matches!(result, Ok(CommandExecution::Retry(_))));
            let logs = take_test_logs();
            assert_eq!(logs.len(), 2);
            for (line, event) in logs.iter().zip(["github_non_2xx", "outbox_result"]) {
                assert!(!line.contains(auth.bearer()));
                let json: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(json["event"], event);
                assert_eq!(json["command_kind"], "create_candidate");
                assert_eq!(json["pr"], 7);
                assert_eq!(json["generation"], 2);
                assert_eq!(json["http_status"], status);
                assert_eq!(json["x_github_request_id"].as_str(), request_id);
            }
        }
        let result = run_ready(session.log_command(&auth, &command, 2, async |_| {
            Err::<CommandExecution, _>("could not persist a valid command intent")
        }));
        assert!(result.is_err());
        let logs = take_test_logs();
        assert_eq!(logs.len(), 1);
        let json: serde_json::Value = serde_json::from_str(&logs[0]).unwrap();
        assert_eq!(json["event"], "outbox_result");
        assert_eq!(json["result"], "error");
        assert!(json["http_status"].is_null());
        assert!(json["x_github_request_id"].is_null());
    }

    #[test]
    fn workflow_permission_refusal_matches_only_the_actual_sample() {
        let exact = "Repository rule violations found refusing to allow a GitHub App to create or \
                     update workflow .github/workflows/verify.yml without workflows permission";
        assert_eq!(
            workflow_permission_refusal(&api_conflict(409, exact)),
            Some(".github/workflows/verify.yml".into())
        );
        assert_eq!(
            workflow_permission_refusal(&api_conflict(
                409,
                "Repository rule violations found refusing to allow a GitHub App to create or \
                 update workflow `.github/workflows/verify.yml` without workflows permission"
            )),
            Some(".github/workflows/verify.yml".into())
        );

        assert_eq!(
            workflow_permission_refusal(&api_conflict(
                409,
                "Repository rule violations found refusing to allow a GitHub App to create or \
                 update workflow .github/workflows/x.yml without workflows permission"
            )),
            Some(".github/workflows/x.yml".into())
        );
        assert_eq!(
            workflow_permission_refusal(&api_conflict(
                409,
                "Repository rule violations found refusing to allow a GitHub App to create or \
                 update workflow .github/workflows/x.yaml without workflows permission"
            )),
            Some(".github/workflows/x.yaml".into())
        );

        assert!(workflow_permission_refusal(&api_conflict(
            409,
            "Merge conflict between base and head"
        ))
        .is_none());
        assert!(workflow_permission_refusal(&api_conflict(
            409,
            "Repository rule violations found refusing to allow a GitHub App to create or \
                 update workflow .github/actions/verify.yml without workflows permission"
        ))
        .is_none());
        assert!(workflow_permission_refusal(&api_conflict(
            409,
            "refusing to allow a GitHub App to create or update workflow \
                 .github/workflows/verify.yml without workflows permission"
        ))
        .is_none());
        assert!(
            workflow_permission_refusal(&api_error(403, ApiErrorKind::Forbidden, exact)).is_none(),
            "a non-409 response keeps its existing classification"
        );
        assert!(
            workflow_permission_refusal(&api_error(422, ApiErrorKind::Unprocessable, exact))
                .is_none()
        );
    }

    fn api_error(status: u16, kind: ApiErrorKind, message: &str) -> GitHubError {
        GitHubError::Api(ApiError {
            status,
            kind,
            message: message.into(),
            documentation_url: None,
            retry_after_seconds: None,
            rate_limit_reset: None,
        })
    }

    fn api_conflict(status: u16, message: &str) -> GitHubError {
        api_error(status, ApiErrorKind::Conflict, message)
    }

    fn workflow_files(paths: &[&str]) -> Vec<serde_json::Value> {
        paths
            .iter()
            .map(|path| serde_json::json!({"filename": path, "status": "modified"}))
            .collect()
    }

    #[test]
    fn workflow_permission_advisory_compare_skips_expired_and_zero_budget() {
        let api = GitHubApi::new(LabelTransport::new(vec![]), NeverSign);
        let repo = mergespan_github::model::Repo::new("acme", "demo").unwrap();
        let auth = Auth::installation_token("test-only");
        set_test_now(Some(1_000));
        for deadline in [999, 1_000] {
            assert!(run_ready(advisory_compare(
                &api,
                &repo,
                &"a".repeat(40),
                &"b".repeat(40),
                deadline,
                &auth,
            ))
            .is_none());
        }
        set_test_now(None);
        assert!(api.transport().requests.borrow().is_empty());
    }

    #[test]
    fn recognized_workflow_permission_refusal_compares_and_reports_overlap() {
        let merge_base = "e".repeat(40);
        let fixture = CreateFixture::comparison(
            &merge_base,
            "diverged",
            2,
            Some(workflow_files(&[
                ".github/workflows/verify.yml",
                ".github/workflows/only-head.yml",
                "src/lib.rs",
            ])),
            Some(workflow_files(&[
                ".github/workflows/verify.yml",
                ".github/workflows/only-base.yml",
            ])),
        );
        let (session, command, mut context) = create_session(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        match outcome {
            CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
                branch,
                evidence,
            }) => {
                assert_eq!(branch.as_deref(), Some("mergespan/queue/7"));
                assert_eq!(evidence.refused_path, ".github/workflows/verify.yml");
                assert_eq!(evidence.behind_by, Some(2));
                assert_eq!(evidence.overlap, WorkflowOverlap::Confirmed);
                assert_eq!(
                    evidence.overlapping_workflows,
                    [".github/workflows/verify.yml"]
                );
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        let requests = session.api.transport().requests.borrow();
        let compares: Vec<&str> = requests
            .iter()
            .filter_map(|(_, url)| url.split_once("/compare/").map(|(_, rest)| rest))
            .collect();
        assert_eq!(
            compares,
            [
                format!("{}...{}", "a".repeat(40), "b".repeat(40)),
                format!("{}...{}", merge_base, "a".repeat(40)),
            ]
        );
        assert!(
            requests
                .iter()
                .filter(|(_, url)| url.contains("/compare/"))
                .count()
                == 2,
            "both directions were compared"
        );
    }

    #[test]
    fn workflow_permission_refusal_with_a_capped_head_is_unknown_not_the_refused_path() {
        let merge_base = "e".repeat(40);
        let mut capped = workflow_files(&[".github/workflows/three-hundred.yml"]);
        capped.resize(
            300,
            serde_json::json!({"filename": "file.txt", "status": "modified"}),
        );
        let fixture = CreateFixture::comparison(
            &merge_base,
            "diverged",
            1,
            Some(capped),
            Some(workflow_files(&[".github/workflows/verify.yml"])),
        );
        let (session, command, mut context) = create_session(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        let CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
            evidence, ..
        }) = outcome
        else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert_eq!(evidence.behind_by, Some(1));
        assert_eq!(
            evidence.overlap,
            WorkflowOverlap::Unknown,
            "the refused path alone is not evidence that the head changed it"
        );
        assert!(evidence.overlapping_workflows.is_empty());
    }

    #[test]
    fn workflow_permission_refusal_with_a_capped_base_is_unknown() {
        let merge_base = "e".repeat(40);
        let mut capped = workflow_files(&[".github/workflows/three-hundred.yml"]);
        capped.resize(
            300,
            serde_json::json!({"filename": "file.txt", "status": "modified"}),
        );
        let fixture = CreateFixture::comparison(
            &merge_base,
            "diverged",
            1,
            Some(workflow_files(&[".github/workflows/verify.yml"])),
            Some(capped),
        );
        let (session, command, mut context) = create_session(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        let CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
            evidence, ..
        }) = outcome
        else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert_eq!(evidence.overlap, WorkflowOverlap::Unknown);
        assert!(evidence.overlapping_workflows.is_empty());
    }

    #[test]
    fn workflow_permission_refused_path_alone_is_disjoint_when_both_lists_are_complete() {
        let merge_base = "e".repeat(40);
        let fixture = CreateFixture::comparison(
            &merge_base,
            "diverged",
            1,
            Some(workflow_files(&[".github/workflows/head-only.yml"])),
            Some(workflow_files(&[".github/workflows/verify.yml"])),
        );
        let (session, command, mut context) = create_session(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        let CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
            evidence, ..
        }) = outcome
        else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert_eq!(evidence.overlap, WorkflowOverlap::Disjoint);
        assert!(evidence.overlapping_workflows.is_empty());
    }

    #[test]
    fn workflow_permission_overlap_uses_actual_paths_in_both_directions() {
        let merge_base = "e".repeat(40);
        let fixture = CreateFixture::comparison(
            &merge_base,
            "diverged",
            1,
            Some(vec![serde_json::json!({
                "filename": ".github/workflows/renamed.yml",
                "previous_filename": ".github/workflows/shared.yml",
                "status": "renamed"
            })]),
            Some(workflow_files(&[".github/workflows/shared.yml"])),
        );
        let (session, command, mut context) = create_session(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        let CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
            evidence, ..
        }) = outcome
        else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert_eq!(evidence.overlap, WorkflowOverlap::Confirmed);
        assert_eq!(
            evidence.overlapping_workflows,
            [".github/workflows/shared.yml"]
        );
    }

    #[test]
    fn workflow_permission_refusal_with_unknown_comparisons_never_fabricates_overlap_or_ancestry() {
        let merge_base = "e".repeat(40);
        let mut fixture = CreateFixture::comparison(
            &merge_base,
            "diverged",
            2,
            Some(workflow_files(&[".github/workflows/verify.yml"])),
            None,
        );
        fixture.comparison.as_mut().unwrap().fail_base = true;
        let (session, command, mut context) = create_session(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        let CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
            evidence, ..
        }) = outcome
        else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert_eq!(evidence.behind_by, Some(2));
        assert_eq!(evidence.overlap, WorkflowOverlap::Unknown);
        assert!(evidence.overlapping_workflows.is_empty());

        let mut fixture = CreateFixture::comparison(
            &merge_base,
            "diverged",
            2,
            Some(workflow_files(&[".github/workflows/verify.yml"])),
            Some(workflow_files(&[".github/workflows/verify.yml"])),
        );
        fixture.comparison.as_mut().unwrap().fail_head = true;
        let (session, command, mut context) = create_session(fixture);
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        let CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
            evidence, ..
        }) = outcome
        else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert_eq!(evidence.behind_by, None);
        assert_eq!(evidence.overlap, WorkflowOverlap::Unknown);
        assert!(evidence.overlapping_workflows.is_empty());
    }

    #[test]
    fn workflow_permission_refusal_with_complete_disjoint_lists_is_disjoint() {
        let merge_base = "e".repeat(40);
        let fixture = CreateFixture::comparison(
            &merge_base,
            "diverged",
            1,
            Some(workflow_files(&[".github/workflows/head.yml"])),
            Some(workflow_files(&[".github/workflows/base.yml"])),
        );
        let (session, command, mut context) = create_session(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        let CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
            evidence, ..
        }) = outcome
        else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert_eq!(evidence.overlap, WorkflowOverlap::Disjoint);
        assert!(evidence.overlapping_workflows.is_empty());
    }

    #[test]
    fn workflow_permission_refusal_with_current_head_records_zero_without_a_second_compare() {
        let fixture = CreateFixture::comparison(
            &"a".repeat(40),
            "ahead",
            0,
            Some(workflow_files(&[".github/workflows/verify.yml"])),
            None,
        );
        let (session, command, mut context) = create_session(fixture);
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        let CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
            evidence, ..
        }) = outcome
        else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert_eq!(evidence.behind_by, Some(0));
        assert_eq!(evidence.overlap, WorkflowOverlap::Unknown);
        let requests = session.api.transport().requests.borrow();
        assert_eq!(
            requests
                .iter()
                .filter(|(_, url)| url.contains("/compare/"))
                .count(),
            1,
            "an identical/ahead comparison proves zero without a base-side compare"
        );
    }

    #[test]
    fn unrecognized_409_keeps_the_existing_conflict_class_without_comparing() {
        let (session, command, mut context) = create_fixture(
            409,
            "Repository rule violations found refusing to allow a GitHub App to create or update \
             workflow .github/actions/verify.yml without workflows permission",
        );
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        match outcome {
            CommandExecution::Settle(CommandOutcome::Failed { kind, message }) => {
                assert_eq!(kind, FailureKind::MergeConflict);
                assert!(message.contains("candidate merge conflicted (HTTP 409)"));
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert!(session
            .api
            .transport()
            .requests
            .borrow()
            .iter()
            .all(|(_, url)| !url.contains("/compare/")));
    }

    #[test]
    fn recognized_workflow_permission_refusal_without_comparison_evidence_stays_a_refusal() {
        let exact = "Repository rule violations found refusing to allow a GitHub App to create or \
                     update workflow .github/workflows/verify.yml without workflows permission";
        let (session, command, mut context) = create_fixture(409, exact);
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        let CommandExecution::Settle(CommandOutcome::WorkflowPermissionRefused {
            evidence, ..
        }) = outcome
        else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert!(
            evidence.behind_by.is_none(),
            "recognized refusal without a compare mock remains unknown, not a conflict"
        );
    }

    #[test]
    fn candidate_merge_409_is_the_only_conflict_status() {
        let (session, command, mut context) =
            create_fixture(409, "Merge conflict between base and head");
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        match outcome {
            CommandExecution::Settle(CommandOutcome::Failed { kind, message }) => {
                assert_eq!(kind, FailureKind::MergeConflict);
                assert!(message.contains("candidate merge conflicted (HTTP 409)"));
                assert!(message.contains("Merge conflict between base and head"));
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        let logs = take_test_logs();
        let non_2xx: Vec<serde_json::Value> = logs
            .iter()
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|value: &serde_json::Value| value["event"] == "github_non_2xx")
            .collect();
        assert_eq!(non_2xx.len(), 1);
        assert_eq!(non_2xx[0]["http_status"], 409);
    }

    #[test]
    fn candidate_merge_422_is_not_a_conflict() {
        let (session, command, mut context) =
            create_fixture(422, "Validation Failed: tree is not mergeable");
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute(&auth, &command, 1, &mut context)).unwrap();
        match outcome {
            CommandExecution::Settle(CommandOutcome::Failed { kind, message }) => {
                assert_eq!(kind, FailureKind::Other);
                assert!(message.contains("candidate merge failed (HTTP 422)"));
                assert!(message.contains("Validation Failed"));
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn session_context_accepts_legacy_json_without_refusals() {
        let legacy = r#"{"branches":{},"merges":{},"check_runs":{}}"#;
        let context: SessionContext = serde_json::from_str(legacy).unwrap();
        assert!(context.squash_refusals.is_empty());
        assert!(context.recovery_branches.is_empty());
        let encoded = serde_json::to_string(&context).unwrap();
        assert!(encoded.contains("\"squash_refusals\":{}"));
        assert!(!encoded.contains("recovery_branches"));
    }

    #[test]
    fn legacy_merge_and_refusal_entries_default_new_proof_fields() {
        let sha = "a".repeat(40);
        let legacy = serde_json::json!({
            "branches": {},
            "merges": {
                "4": {
                    "pr": 7,
                    "generation": 2,
                    "branch": "mergespan/queue/7",
                    "head_sha": sha,
                    "base_sha": sha,
                    "candidate_sha": sha,
                    "candidate_tree_sha": sha,
                }
            },
            "check_runs": {},
            "squash_refusals": {"7:2": {}},
        });
        let context: SessionContext = serde_json::from_value(legacy).unwrap();
        let merge = &context.merges[&4];
        assert!(merge.accepted_sha.is_none());
        assert!(
            merge.gate_may_be_green,
            "legacy prepared checkpoints are treated as possibly green"
        );
        assert!(!merge.deadline_skipped_put);
        let refusal = &context.squash_refusals["7:2"];
        assert_eq!(refusal.attempts, 0);
        assert!(refusal.message.is_empty());
        assert_eq!(refusal.command_id, None);
    }

    #[test]
    fn advisory_base_evidence_is_optional_and_uses_the_named_base_run() {
        for (mode, expect_evidence) in [
            (BaseEvidenceMode::Failure, true),
            (BaseEvidenceMode::NoRunUrl, true),
            (BaseEvidenceMode::Success, false),
            (BaseEvidenceMode::OngoingOnly, false),
            (BaseEvidenceMode::NoRuns, false),
            (BaseEvidenceMode::UnreadableHead, false),
            (BaseEvidenceMode::UnreadableRuns, false),
        ] {
            let (session, _, _, _) = evidence_fixture(mode);
            let auth = Auth::installation_token("test-only");
            let evidence = run_ready(session.base_check_failure_evidence(&auth, "main", "build"));
            if expect_evidence {
                let evidence = evidence.expect("base failure evidence");
                assert_eq!(evidence.name, "build");
                assert_eq!(evidence.base_sha, "e".repeat(40));
                let expected_url = if matches!(mode, BaseEvidenceMode::NoRunUrl) {
                    format!("https://github.com/acme/demo/commit/{}", "e".repeat(40))
                } else {
                    "https://ci.example/base/20".to_owned()
                };
                assert_eq!(evidence.details_url.as_deref(), Some(expected_url.as_str()));
            } else {
                assert_eq!(evidence, None, "{mode:?}");
            }

            let requests = session.api.transport().requests.borrow();
            assert!(
                requests.iter().any(|url| url.ends_with("/branches/main")),
                "{mode:?}: base head was read"
            );
            let base_url = format!("/commits/{}/check-runs?", "e".repeat(40));
            let read_base_checks = requests.iter().find(|url| url.contains(&base_url));
            if matches!(mode, BaseEvidenceMode::UnreadableHead) {
                assert!(read_base_checks.is_none());
            } else {
                let url = read_base_checks.expect("must read check runs on the current base head");
                assert!(url.contains("check_name=build"), "{url}");
                assert!(url.contains("filter=all"), "{url}");
            }
        }
    }

    #[test]
    fn candidate_failure_is_returned_without_reading_base_evidence() {
        let (session, command, mut context, candidate) =
            evidence_fixture(BaseEvidenceMode::Failure);
        let auth = Auth::installation_token("test-only");
        let outcome =
            run_ready(session.observe_checks(&auth, &command, &candidate, 1, &mut context))
                .unwrap();
        let CommandExecution::Event(Event::ChecksObserved(observation)) = outcome else {
            panic!("expected candidate checks observation, got {outcome:?}");
        };
        assert!(matches!(
            observation.checks[0].status,
            CoreCheckStatus::Completed {
                conclusion: CoreConclusion::Failure
            }
        ));
        assert!(!session
            .api
            .transport()
            .requests
            .borrow()
            .iter()
            .any(|url| url.ends_with("/branches/main")));
    }

    #[derive(Clone, Copy, Debug)]
    enum BaseEvidenceMode {
        Failure,
        NoRunUrl,
        Success,
        OngoingOnly,
        NoRuns,
        UnreadableHead,
        UnreadableRuns,
    }

    struct ChecksEvidenceFixture {
        mode: BaseEvidenceMode,
        requests: std::cell::RefCell<Vec<String>>,
    }

    impl Transport for ChecksEvidenceFixture {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            assert_eq!(request.method, Method::Get);
            let url = request.url.split('?').next().unwrap();
            self.requests.borrow_mut().push(request.url.clone());
            let base = "e".repeat(40);
            let c = "c".repeat(40);
            let body = if url.ends_with("/branches/mergespan%2Fqueue%2F7") {
                serde_json::json!({"name": "mergespan/queue/7", "commit": {"sha": c}})
            } else if url.ends_with("/branches/main") {
                if matches!(self.mode, BaseEvidenceMode::UnreadableHead) {
                    return Err(TransportError::new("base read lost"));
                }
                serde_json::json!({"name": "main", "commit": {"sha": base}})
            } else if url.ends_with("/actions/runs") {
                serde_json::json!({"total_count": 1, "workflow_runs": [{
                    "id": 10,
                    "workflow_id": 100,
                    "check_suite_id": 20,
                    "head_sha": c,
                    "head_branch": "mergespan/queue/7",
                    "event": "push",
                    "status": "completed",
                    "conclusion": "success",
                    "run_attempt": 1
                }]})
            } else if url.ends_with("/actions/runs/10/attempts/1/jobs") {
                serde_json::json!({"total_count": 1, "jobs": [{
                    "name": "build",
                    "run_id": 10,
                    "run_attempt": 1,
                    "head_sha": c,
                    "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/3"
                }]})
            } else if url.ends_with(&format!("/commits/{c}/check-runs")) {
                serde_json::json!({"total_count": 1, "check_runs": [{
                    "id": 3,
                    "name": "build",
                    "head_sha": c,
                    "app": {"id": GITHUB_ACTIONS_APP_ID},
                    "check_suite": {"id": 20},
                    "status": "completed",
                    "conclusion": "failure",
                    "started_at": "2026-12-01T00:00:01Z",
                    "completed_at": "2026-12-01T00:00:02Z",
                    "details_url": "https://ci.example/candidate/3"
                }]})
            } else if url.ends_with(&format!("/commits/{base}/check-runs")) {
                if matches!(self.mode, BaseEvidenceMode::UnreadableRuns) {
                    return Err(TransportError::new("base check runs read lost"));
                }
                let check =
                    |id, conclusion: Option<&str>, status: &str, completed_at: Option<&str>| {
                        serde_json::json!({
                            "id": id,
                            "name": "build",
                            "head_sha": base,
                            "app": {"id": GITHUB_ACTIONS_APP_ID},
                            "status": status,
                            "conclusion": conclusion,
                            "started_at": "2026-12-01T00:00:01Z",
                            "completed_at": completed_at,
                            "details_url": (!matches!(self.mode, BaseEvidenceMode::NoRunUrl))
                                .then(|| format!("https://ci.example/base/{id}"))
                        })
                    };
                let checks = match self.mode {
                    BaseEvidenceMode::Failure | BaseEvidenceMode::NoRunUrl => vec![check(
                        20,
                        Some("failure"),
                        "completed",
                        Some("2026-12-01T00:00:02Z"),
                    )],
                    BaseEvidenceMode::Success => vec![check(
                        21,
                        Some("success"),
                        "completed",
                        Some("2026-12-01T00:00:02Z"),
                    )],
                    BaseEvidenceMode::OngoingOnly => {
                        vec![check(22, None, "in_progress", None)]
                    }
                    BaseEvidenceMode::NoRuns => Vec::new(),
                    BaseEvidenceMode::UnreadableHead | BaseEvidenceMode::UnreadableRuns => {
                        unreachable!()
                    }
                };
                serde_json::json!({"total_count": checks.len(), "check_runs": checks})
            } else {
                panic!("unexpected request {url}");
            };
            let body = serde_json::to_vec(&body).unwrap();
            Ok(TransportResponse {
                status: 200,
                body,
                headers: vec![],
            })
        }
    }

    fn evidence_fixture(
        mode: BaseEvidenceMode,
    ) -> (
        QueueSession<ChecksEvidenceFixture, TestMergeSign>,
        Command,
        SessionContext,
        String,
    ) {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        let transport = ChecksEvidenceFixture {
            mode,
            requests: std::cell::RefCell::new(Vec::new()),
        };
        let session = QueueSession::new(
            GitHubApi::new(transport, TestMergeSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let (a, b, c, tree) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        );
        let branch = candidate_branch(7);
        let command = Command {
            id: 4,
            pr: 7,
            generation: 2,
            action: Action::VerifyCandidateChecks {
                candidate_sha: c.clone(),
            },
        };
        let mut context = SessionContext::default();
        context.branches.insert(
            branch,
            BranchIntent {
                pr: 7,
                generation: 2,
                base_sha: a,
                head_sha: b,
                candidate_sha: Some(c.clone()),
                candidate_tree_sha: Some(tree),
            },
        );
        session.record_intent(&command, &mut context).unwrap();
        (session, command, context, c)
    }

    #[test]
    fn workflow_attempt_jobs_request_is_fixed_to_github() {
        let repo = mergespan_github::model::Repo::new("acme", "demo").unwrap();
        let request = endpoints::list_workflow_attempt_jobs(&repo, 99, 2).unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/acme/demo/actions/runs/99/attempts/2/jobs?per_page=100"
        );
        assert!(endpoints::list_workflow_attempt_jobs(&repo, 0, 2).is_err());
    }

    fn base_run(
        id: u64,
        name: &str,
        head_sha: &str,
        status: GitHubCheckStatus,
        conclusion: Option<GitHubConclusion>,
        started_at: Option<&str>,
        completed_at: Option<&str>,
    ) -> CheckRun {
        CheckRun {
            id,
            name: name.into(),
            head_sha: head_sha.into(),
            external_id: None,
            status,
            conclusion,
            started_at: started_at.map(str::to_owned),
            completed_at: completed_at.map(str::to_owned),
            app: Some(mergespan_github::model::CheckApp {
                id: GITHUB_ACTIONS_APP_ID,
                slug: Some("github-actions".into()),
                name: None,
            }),
            check_suite: None,
            details_url: Some(format!("https://ci.example/run/{id}")),
            output: None,
            pull_requests: Vec::new(),
        }
    }

    #[test]
    fn base_evidence_uses_completion_order_and_ignores_ongoing_reruns() {
        let base = "a".repeat(40);
        // The success started later but completed earlier. The in-progress
        // attempt is newer still. Actual completion order picks the failure.
        let runs = vec![
            base_run(
                4,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Failure),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:05Z"),
            ),
            base_run(
                5,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Success),
                Some("2026-12-01T00:00:02Z"),
                Some("2026-12-01T00:00:03Z"),
            ),
            base_run(
                6,
                "build",
                &base,
                GitHubCheckStatus::InProgress,
                None,
                Some("2026-12-01T00:00:06Z"),
                None,
            ),
        ];
        let evidence = latest_completed_failure(&runs, "build", &base).expect("evidence");
        assert_eq!(evidence.name, "build");
        assert_eq!(evidence.base_sha, base);
        assert_eq!(
            evidence.details_url.as_deref(),
            Some("https://ci.example/run/4")
        );

        // A newer completed success wins over an older completed failure.
        let runs = vec![
            base_run(
                7,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Failure),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
            base_run(
                8,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Success),
                Some("2026-12-01T00:00:03Z"),
                Some("2026-12-01T00:00:04Z"),
            ),
        ];
        assert_eq!(latest_completed_failure(&runs, "build", &base), None);
    }

    #[test]
    fn base_evidence_requires_exact_name_sha_actions_app_and_failure() {
        let base = "a".repeat(40);
        let other = "b".repeat(40);
        let mut foreign_app = base_run(
            1,
            "build",
            &base,
            GitHubCheckStatus::Completed,
            Some(GitHubConclusion::Failure),
            Some("2026-12-01T00:00:01Z"),
            Some("2026-12-01T00:00:02Z"),
        );
        foreign_app.app = Some(mergespan_github::model::CheckApp {
            id: 1,
            slug: None,
            name: None,
        });
        let cases = vec![
            base_run(
                2,
                "lint",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Failure),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
            base_run(
                3,
                "build",
                &other,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Failure),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
            foreign_app,
            base_run(
                4,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Neutral),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
            base_run(
                5,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Skipped),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
            base_run(
                6,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Cancelled),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
            base_run(
                7,
                "build",
                &base,
                GitHubCheckStatus::InProgress,
                None,
                Some("2026-12-01T00:00:01Z"),
                None,
            ),
        ];
        for run in cases {
            assert_eq!(
                latest_completed_failure(std::slice::from_ref(&run), "build", &base),
                None,
                "{run:?}"
            );
        }
    }

    #[test]
    fn base_evidence_rejects_ambiguous_or_untimestamped_completion() {
        let base = "a".repeat(40);
        let missing_completion = base_run(
            1,
            "build",
            &base,
            GitHubCheckStatus::Completed,
            Some(GitHubConclusion::Failure),
            Some("2026-12-01T00:00:01Z"),
            None,
        );
        assert_eq!(
            latest_completed_failure(&[missing_completion], "build", &base),
            None
        );

        let same_instant_disagreement = vec![
            base_run(
                2,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Failure),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
            base_run(
                3,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Success),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
        ];
        assert_eq!(
            latest_completed_failure(&same_instant_disagreement, "build", &base),
            None
        );

        let same_instant_agreement = vec![
            base_run(
                4,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Failure),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
            base_run(
                5,
                "build",
                &base,
                GitHubCheckStatus::Completed,
                Some(GitHubConclusion::Failure),
                Some("2026-12-01T00:00:01Z"),
                Some("2026-12-01T00:00:02Z"),
            ),
        ];
        let evidence = latest_completed_failure(&same_instant_agreement, "build", &base)
            .expect("same-result tie is safe");
        assert_eq!(
            evidence.details_url.as_deref(),
            Some("https://ci.example/run/5")
        );
    }

    // -----------------------------------------------------------------------
    // Full CI A: I1 through the production merge preflight/read-back path.
    //
    // `execute_guarded` drives `merge_pull_request` exactly as the runtime
    // does: it reads the base immediately before the guarded PUT, sends the
    // PUT with the PR head as GitHub's expected `sha`, then reads the squash
    // commit back and compares its actual parent/tree. The fixture never
    // skips that path for a lower-level helper.
    // -----------------------------------------------------------------------

    fn merge_fixture_for_ids(
        transport: MergeFixture,
        a: &str,
        b: &str,
        c: &str,
        tree: &str,
    ) -> (
        QueueSession<MergeFixture, TestMergeSign>,
        Command,
        SessionContext,
    ) {
        let config =
            Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
        let session = QueueSession::new(
            GitHubApi::new(transport, TestMergeSign),
            mergespan_github::model::Repo::new("acme", "demo").unwrap(),
            5,
            config,
        )
        .unwrap();
        let branch = candidate_branch(7);
        let command = Command {
            id: 4,
            pr: 7,
            generation: 2,
            action: Action::MergePullRequest {
                branch: branch.clone(),
                head_sha: b.into(),
                base_sha: a.into(),
                candidate_sha: c.into(),
                candidate_tree_sha: tree.into(),
                validation_deadline_at_ms: Some(u64::MAX),
                reuse_pr_head: false,
            },
        };
        let mut context = SessionContext::default();
        context.branches.insert(
            branch,
            BranchIntent {
                pr: 7,
                generation: 2,
                base_sha: a.into(),
                head_sha: b.into(),
                candidate_sha: Some(c.into()),
                candidate_tree_sha: Some(tree.into()),
            },
        );
        context.check_runs.insert(check_external_id(5, 7, 2, b), 99);
        session.record_intent(&command, &mut context).unwrap();
        (session, command, context)
    }

    #[test]
    fn full_ci_i1_base_moved_before_the_last_read_never_sends_a_put() {
        set_test_now(Some(302));
        let (_queue, work, command) = ready_merge_after_unfreeze();
        let Action::MergePullRequest { base_sha, .. } = &command.action else {
            unreachable!()
        };
        let auth = Auth::installation_token("test-only");
        // The gate is published first, then the existing final freshness reads
        // run. A base move during the gate PATCH is caught before any merge
        // request: that order is the authorization contract.
        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                move_base_after_green: true,
                ..Default::default()
            },
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            work.seq,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                &outcome,
                CommandExecution::Settle(CommandOutcome::Failed {
                    kind: FailureKind::Stale,
                    message,
                }) if message == "PR, candidate, or base changed before squash"
            ),
            "{outcome:?}"
        );
        let transport = session.api.transport();
        assert_eq!(
            *transport.base_reads.borrow(),
            [base_sha.clone(), "f".repeat(40)],
            "the final base read runs after the gate PATCH"
        );
        assert_eq!(*transport.gate_writes.borrow(), ["success", "failure"]);
        assert!(!context.merges[&command.id].gate_may_be_green);
        assert_eq!(transport.sent.get(), 0);
        assert!(transport.merge_puts.borrow().is_empty());
        set_test_now(None);
    }

    #[test]
    fn full_ci_i1_correct_parent_wrong_tree_pauses_after_one_put() {
        set_test_now(Some(302));
        let (mut queue, work, command) = ready_merge_after_unfreeze();
        let Action::MergePullRequest {
            head_sha, base_sha, ..
        } = &command.action
        else {
            unreachable!()
        };
        let wrong_tree = "1".repeat(40);
        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                merge_tree_sha: Some(wrong_tree.clone()),
                ..Default::default()
            },
        );
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            work.seq,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        let transport = session.api.transport();
        assert_eq!(transport.sent.get(), 1);
        assert_eq!(transport.merge_puts.borrow().len(), 1);
        assert_eq!(transport.merge_puts.borrow()[0]["sha"], *head_sha);
        let CommandExecution::Settle(CommandOutcome::PullRequestMerged {
            parent_sha,
            tree_sha,
            ..
        }) = &outcome
        else {
            panic!("expected the read-back outcome, got {outcome:?}");
        };
        assert_eq!(parent_sha, base_sha);
        assert_eq!(tree_sha, &wrong_tree);

        queue
            .apply_work(302, work.key, WorkResult::Command(Ok(outcome)))
            .unwrap();
        let paused = queue.state().core.paused.as_ref().expect("queue paused");
        assert_eq!(
            paused.reason,
            mergespan_core::PauseReason::PostMergeMismatch
        );
        assert_eq!(paused.expected.as_ref().unwrap().tree.len(), 40);
        assert_eq!(paused.actual.as_ref().unwrap().tree, wrong_tree);
        set_test_now(None);
    }

    #[test]
    fn full_ci_i1_base_race_after_last_read_is_detected_from_the_squash_commit() {
        set_test_now(Some(302));
        let (mut queue, work, command) = ready_merge_after_unfreeze();
        let Action::MergePullRequest {
            head_sha, base_sha, ..
        } = &command.action
        else {
            unreachable!()
        };
        let raced_base = "f".repeat(40);
        assert_ne!(&raced_base, base_sha, "the race must move the base");

        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                // Everything read before the PUT still says `a`; only the
                // squash commit GitHub writes at the very end exposes that
                // the base advanced in the meantime.
                merge_parent_sha: Some(raced_base.clone()),
                ..Default::default()
            },
        );
        let auth = Auth::installation_token("test-only");
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            work.seq,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();

        let transport = session.api.transport();
        let puts = transport.merge_puts.borrow();
        assert_eq!(puts.len(), 1, "exactly one guarded squash");
        assert_eq!(
            puts[0]["sha"], *head_sha,
            "GitHub's expected sha pins the PR head, not the base"
        );
        assert!(
            puts[0].get("base").is_none(),
            "the merge API has no base CAS field: {puts:?}"
        );
        assert_eq!(puts[0]["merge_method"], "squash");
        drop(puts);

        assert!(
            matches!(
                &outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged {
                    parent_sha,
                    ..
                }) if parent_sha == &raced_base
            ),
            "read_squash must report the actual commit parent: {outcome:?}"
        );

        // The coordinator is the layer that stops the queue. The merge is
        // already committed, but the actual parent is not the verified A, so
        // the result is detection (pause), never success.
        queue
            .apply_work(302, work.key, WorkResult::Command(Ok(outcome)))
            .unwrap();
        let paused = queue.state().core.paused.as_ref().expect("queue paused");
        assert_eq!(
            paused.reason,
            mergespan_core::PauseReason::PostMergeMismatch
        );
        assert_eq!(paused.expected.as_ref().unwrap().parent, *base_sha);
        assert_eq!(paused.actual.as_ref().unwrap().parent, raced_base);
        let events = queue.take_events();
        assert!(
            events.iter().any(|event| matches!(
                &event.detail,
                mergespan_core::EventDetail::Merged { matched: false, .. }
            )),
            "the actual parent/tree mismatch must be recorded as an unmatched merge: {events:?}"
        );
        assert!(
            events.iter().all(|event| !matches!(
                &event.detail,
                mergespan_core::EventDetail::Merged { matched: true, .. }
            )),
            "a raced base must never be reported as a matched success"
        );
        set_test_now(None);
    }

    fn run_i1_matrix_case(seed: u64, variant: u64) -> Result<(), String> {
        let mut rng = crate::coordinator::full_ci_tests::Rng::new(seed);
        let a = rng.sha();
        let b = rng.sha();
        let c = rng.sha();
        let tree = rng.sha();
        let merge = rng.sha();
        let other = rng.sha();
        let other_tree = rng.sha();
        let auth = Auth::installation_token("test-only");

        let mut fixture = MergeFixture {
            attempt: 1,
            merged_base: Some("main"),
            base_sha: Some(a.clone()),
            head_sha: Some(b.clone()),
            candidate_sha: Some(c.clone()),
            candidate_tree_sha: Some(tree.clone()),
            merge_sha: Some(merge.clone()),
            ..Default::default()
        };
        match variant {
            1 => fixture.stale_pr = true,
            2 => fixture.stale_base = true,
            3 => fixture.candidate_ref_sha = Some(other.clone()),
            4 => fixture.candidate_parents = Some(vec![a.clone(), other.clone()]),
            5 => fixture.candidate_commit_tree_sha = Some(other.clone()),
            6 => fixture.candidate_conclusion = Some("failure"),
            7 => {
                fixture.merge_parent_sha = Some(other.clone());
                fixture.merge_tree_sha = Some(other_tree.clone());
            }
            _ => {}
        }
        let (session, command, mut context) = merge_fixture_for_ids(fixture, &a, &b, &c, &tree);
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .map_err(|error| {
            format!("seed={seed} variant={variant}: production merge path errored: {error:?}")
        })?;
        let puts = session.api.transport().merge_puts.borrow();
        let sent = session.api.transport().sent.get();
        let describe = format!(
            "seed={seed} variant={variant} a={a} b={b} c={c} tree={tree} outcome={outcome:?}"
        );
        match variant {
            0..=5 => {
                if variant == 0 {
                    assert!(
                        matches!(
                            &outcome,
                            CommandExecution::Settle(CommandOutcome::PullRequestMerged {
                                parent_sha,
                                tree_sha,
                                ..
                            }) if parent_sha == &a && tree_sha == &tree
                        ),
                        "{describe}"
                    );
                } else {
                    assert!(
                        matches!(
                            &outcome,
                            CommandExecution::Settle(CommandOutcome::Failed {
                                kind: FailureKind::Stale,
                                ..
                            })
                        ),
                        "{describe}"
                    );
                }
                assert_eq!(sent, u32::from(variant == 0), "{describe}");
            }
            6 => {
                assert!(
                    matches!(
                        &outcome,
                        CommandExecution::Settle(CommandOutcome::RevalidateChecks)
                    ),
                    "{describe}"
                );
                assert_eq!(sent, 0, "{describe}");
            }
            7 => {
                assert!(
                    matches!(
                        &outcome,
                        CommandExecution::Settle(CommandOutcome::PullRequestMerged {
                            parent_sha,
                            tree_sha,
                            ..
                        }) if parent_sha == &other && tree_sha == &other_tree
                    ),
                    "{describe}"
                );
                assert_eq!(sent, 1, "{describe}");
            }
            _ => unreachable!(),
        }
        if sent == 0 {
            assert!(puts.is_empty(), "{describe}: no PUT on a preflight failure");
        } else {
            assert_eq!(puts.len(), 1, "{describe}");
            assert_eq!(puts[0]["sha"], b, "{describe}: expected sha must be B");
            assert_eq!(puts[0]["merge_method"], "squash", "{describe}");
        }
        Ok(())
    }

    fn run_i1_seeds(test_name: &str, default_max: u64, ignored: bool) {
        let limit = std::env::var("MERGESPAN_FULL_CI_SEEDS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(default_max);
        let seeds: Vec<u64> = match std::env::var("MERGESPAN_FULL_CI_SEED") {
            Ok(seed) => vec![seed
                .parse()
                .expect("MERGESPAN_FULL_CI_SEED must be an integer")],
            Err(_) => (1..=limit).collect(),
        };
        let variants = match std::env::var("MERGESPAN_FULL_CI_VARIANT") {
            Ok(value) => {
                let variant = value
                    .parse::<u64>()
                    .expect("invalid MERGESPAN_FULL_CI_VARIANT");
                assert!(variant < 8, "MERGESPAN_FULL_CI_VARIANT must be in 0..8");
                assert!(
                    std::env::var_os("MERGESPAN_FULL_CI_SEED").is_some(),
                    "MERGESPAN_FULL_CI_VARIANT requires a seed"
                );
                variant..variant + 1
            }
            Err(_) => 0..8,
        };
        for seed in seeds {
            for variant in variants.clone() {
                let error = match std::panic::catch_unwind(|| run_i1_matrix_case(seed, variant)) {
                    Ok(Ok(())) => continue,
                    Ok(Err(error)) => error,
                    Err(payload) => payload
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| payload.downcast_ref::<&str>().copied())
                        .unwrap_or("non-string panic")
                        .to_owned(),
                };
                let test = format!(
                    "{}::{test_name}",
                    module_path!().split_once("::").unwrap().1
                );
                let exact_case = format!("MERGESPAN_FULL_CI_VARIANT={variant}");
                let repro = crate::coordinator::full_ci_tests::repro_command(
                    &test,
                    seed,
                    &exact_case,
                    ignored,
                );
                panic!("{test_name} failed seed={seed} variant={variant}\n{error}\nrepro: {repro}");
            }
        }
    }

    #[test]
    fn full_ci_i1_seeded_sha_checks_base_parent_tree() {
        run_i1_seeds("full_ci_i1_seeded_sha_checks_base_parent_tree", 6, false);
    }

    #[test]
    #[ignore = "nightly Full CI A long I1 matrix; run with --ignored"]
    fn full_ci_i1_seeded_long() {
        run_i1_seeds("full_ci_i1_seeded_long", 40, true);
    }

    #[test]
    fn full_ci_i2_duplicate_readback_does_not_repeat_the_put() {
        let (a, b, c, tree) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        );
        let auth = Auth::installation_token("test-only");
        for _ in 0..2 {
            let fixture = MergeFixture {
                attempt: 1,
                externally_merged: true,
                merged_base: Some("main"),
                base_sha: Some(a.clone()),
                head_sha: Some(b.clone()),
                candidate_sha: Some(c.clone()),
                candidate_tree_sha: Some(tree.clone()),
                ..Default::default()
            };
            let (session, command, mut context) = merge_fixture_for_ids(fixture, &a, &b, &c, &tree);
            let outcome = run_ready(session.execute_guarded(
                &auth,
                &command,
                2,
                &mut context,
                false,
                async |_, _| true,
            ))
            .unwrap();
            assert!(matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ));
            assert_eq!(
                session.api.transport().sent.get(),
                0,
                "a duplicate read-back must not send another squash PUT"
            );
            assert!(session.api.transport().merge_puts.borrow().is_empty());
        }
    }

    #[test]
    fn load_discovers_non_main_default_for_omitted_and_explicit_base() {
        let auth = Auth::installation_token("opaque!secret");

        // Omitted TOML base resolves to the repository's actual default and
        // fileless inference reads that branch's rules.
        let transport = ConfigDriftTransport {
            file: std::cell::RefCell::new(None),
            rules: std::cell::RefCell::new(vec!["build"]),
            calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            proof: TreeProof::Absent,
            default_branch: Some("trunk"),
            base_branch: Some("trunk"),
        };
        let (_, bootstrap) = run_ready(QueueSession::load(
            GitHubApi::new(transport, NeverSign),
            "acme/demo",
            5,
            &auth,
        ))
        .unwrap();
        assert_eq!(bootstrap.config_source, ConfigSource::Inferred);
        assert_eq!(bootstrap.config.base, "trunk");
        assert_eq!(bootstrap.base_ref, "trunk");
        assert_eq!(bootstrap.config.required_checks, vec!["build".to_string()]);

        // An explicit file without `base` resolves the same way.
        let transport = ConfigDriftTransport {
            file: std::cell::RefCell::new(Some(LINT_CONFIG_BASE64)),
            rules: std::cell::RefCell::new(vec![]),
            calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            proof: TreeProof::Absent,
            default_branch: Some("trunk"),
            base_branch: Some("trunk"),
        };
        let (_, bootstrap) = run_ready(QueueSession::load(
            GitHubApi::new(transport, NeverSign),
            "acme/demo",
            5,
            &auth,
        ))
        .unwrap();
        assert_eq!(bootstrap.config_source, ConfigSource::File);
        assert_eq!(bootstrap.config.base, "trunk");
    }

    #[test]
    fn explicit_base_mismatch_against_the_actual_default_fails_closed() {
        let auth = Auth::installation_token("opaque!secret");
        let transport = ConfigDriftTransport {
            file: std::cell::RefCell::new(Some("YmFzZSA9ICdtYWluJwpyZXF1aXJlZF9jaGVja3MgPSBbJ2J1aWxkJ10Kc2FtZV9yZXBvX29ubHkgPSB0cnVlCg==")),
            rules: std::cell::RefCell::new(vec!["build"]),
            calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            proof: TreeProof::Absent,
            default_branch: Some("trunk"),
            base_branch: Some("trunk"),
        };
        let result = run_ready(QueueSession::load(
            GitHubApi::new(transport, NeverSign),
            "acme/demo",
            5,
            &auth,
        ));
        match result {
            Err(QueueError::ConfigMismatch { declared, expected }) => {
                assert_eq!(declared, "main");
                assert_eq!(expected, "trunk");
            }
            other => panic!(
                "expected a config mismatch, got {}",
                other
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_default()
            ),
        }
    }

    #[test]
    fn non_main_default_merges_only_after_a_fresh_default_proof() {
        set_test_now(Some(302));
        let auth = Auth::installation_token("test-only");
        let (_queue, _work, command) = ready_merge_after_unfreeze();
        let config = Config::inferred("trunk", vec!["build".into()]);

        let (session, mut context) = merge_session_with_source(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("trunk"),
                config_absent: true,
                inferred_checks: Some(vec!["build"]),
                default_branch: Some("trunk"),
                base_branch: Some("trunk"),
                ..Default::default()
            },
            config,
            ConfigSource::Inferred,
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(
                outcome,
                CommandExecution::Settle(CommandOutcome::PullRequestMerged { .. })
            ),
            "{outcome:?} {:?}",
            session.api.transport().requests.borrow()
        );
        assert_eq!(session.api.transport().sent.get(), 1);
        assert!(session
            .api
            .transport()
            .requests
            .borrow()
            .iter()
            .any(|(_, url)| url.ends_with("/repos/acme/demo")));
    }

    #[test]
    fn renamed_default_branch_blocks_the_merge_even_with_the_old_ref_present() {
        set_test_now(Some(302));
        let auth = Auth::installation_token("test-only");
        let (_queue, _work, command) = ready_merge_after_unfreeze();
        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                default_branch: Some("trunk"),
                ..Default::default()
            },
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert_eq!(
            outcome,
            CommandExecution::DefaultBranchDrift {
                bound: "main".into(),
                current: "trunk".into()
            }
        );
        assert_eq!(
            session.api.transport().sent.get(),
            0,
            "no squash PUT is issued after drift"
        );
        assert!(
            session.api.transport().gate_writes.borrow().is_empty(),
            "the gate must not go green before the default proof"
        );
    }

    #[test]
    fn default_branch_read_failure_retries_instead_of_guessing_drift() {
        set_test_now(Some(302));
        let auth = Auth::installation_token("test-only");
        let (_queue, _work, command) = ready_merge_after_unfreeze();
        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                default_branch_status: Some(401),
                ..Default::default()
            },
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(&outcome, CommandExecution::Retry(message) if message.contains("default branch")),
            "{outcome:?}"
        );
        assert_eq!(session.api.transport().sent.get(), 0);
        assert!(session.api.transport().gate_writes.borrow().is_empty());
    }

    #[test]
    fn default_change_after_gate_revokes_and_never_sends_the_squash() {
        set_test_now(Some(302));
        let auth = Auth::installation_token("test-only");
        let (_queue, _work, command) = ready_merge_after_unfreeze();
        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                default_after_green: Some("trunk"),
                ..Default::default()
            },
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert_eq!(
            outcome,
            CommandExecution::DefaultBranchDrift {
                bound: "main".into(),
                current: "trunk".into()
            }
        );
        assert_eq!(
            *session.api.transport().gate_writes.borrow(),
            vec!["success".to_string(), "failure".to_string()],
            "the green gate is revoked after the post-gate proof"
        );
        assert_eq!(
            session.api.transport().sent.get(),
            0,
            "no squash is sent after the default changes"
        );
        assert!(session.api.transport().merge_puts.borrow().is_empty());
        // The rename is the only change: the old pull request target, ref and
        // head were never reported as moved by the fixture.
        assert!(
            session
                .api
                .transport()
                .base_reads
                .borrow()
                .iter()
                .all(|sha| sha == &"a".repeat(40)),
            "the bound base head stayed unchanged: {:?}",
            session.api.transport().base_reads.borrow()
        );
        assert!(session
            .api
            .transport()
            .requests
            .borrow()
            .iter()
            .any(|(_, url)| url.ends_with("/pulls/7")));
    }

    #[test]
    fn default_read_failure_after_gate_revokes_and_retries() {
        set_test_now(Some(302));
        let auth = Auth::installation_token("test-only");
        let (_queue, _work, command) = ready_merge_after_unfreeze();
        let (session, mut context) = merge_session(
            &command,
            MergeFixture {
                attempt: 1,
                merged_base: Some("main"),
                default_after_green_status: Some(503),
                ..Default::default()
            },
        );
        let outcome = run_ready(session.execute_guarded(
            &auth,
            &command,
            1,
            &mut context,
            false,
            async |_, _| true,
        ))
        .unwrap();
        assert!(
            matches!(&outcome, CommandExecution::Retry(message)
                if message.contains("re-verified before handoff")),
            "{outcome:?}"
        );
        assert_eq!(
            *session.api.transport().gate_writes.borrow(),
            vec!["success".to_string(), "failure".to_string()],
            "an unconfirmed default read revokes the green gate"
        );
        assert_eq!(session.api.transport().sent.get(), 0);
        assert!(session.api.transport().merge_puts.borrow().is_empty());
    }
}
