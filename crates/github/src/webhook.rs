//! Webhook signature verification and payload parsing.
//!
//! Verification always runs over the raw request body, exactly as received.
//! Parsing reads the authoritative repository and installation IDs from the
//! signed top-level payload. Everything else exposed here is a routing *hint*:
//! it may be replayed, delayed, or stale and must be re-read from REST before a
//! merge decision.

use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;

use crate::error::WebhookError;
use crate::model::{CheckConclusion, CheckStatus, Repo};
use crate::validate::{
    is_git_sha, validate_action, validate_delivery_id, validate_full_ref, validate_ref_path,
    validate_repo_full_name,
};

/// Event header name.
pub const HEADER_EVENT: &str = "x-github-event";
/// Delivery ID header name.
pub const HEADER_DELIVERY: &str = "x-github-delivery";
/// HMAC-SHA256 signature header name.
pub const HEADER_SIGNATURE_256: &str = "x-hub-signature-256";

/// Verify an `X-Hub-Signature-256` header against the raw payload.
///
/// The comparison is constant-time (`hmac`'s `verify_slice`). Empty secrets,
/// missing headers, malformed hex, and mismatching HMACs are all rejected.
pub fn verify_webhook_signature(
    secret: &[u8],
    payload: &[u8],
    signature_header: &str,
) -> Result<(), WebhookError> {
    if secret.is_empty() {
        return Err(WebhookError::EmptySecret);
    }
    let header = signature_header.trim();
    if header.is_empty() {
        return Err(WebhookError::MissingSignature);
    }
    let Some((prefix, hex)) = header.split_once('=') else {
        return Err(WebhookError::MalformedSignature);
    };
    if !prefix.eq_ignore_ascii_case("sha256") {
        return Err(WebhookError::MalformedSignature);
    }
    let expected = decode_hex_32(hex).ok_or(WebhookError::MalformedSignature)?;

    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret).map_err(|_| WebhookError::InvalidSignature)?;
    mac.update(payload);
    mac.verify_slice(&expected)
        .map_err(|_| WebhookError::InvalidSignature)
}

/// Compute the header value GitHub would send for a payload. Useful for local
/// fixtures and tests; production code should only verify.
pub fn webhook_signature_256(secret: &[u8], payload: &[u8]) -> Result<String, WebhookError> {
    if secret.is_empty() {
        return Err(WebhookError::EmptySecret);
    }
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret).map_err(|_| WebhookError::InvalidSignature)?;
    mac.update(payload);
    let bytes = mac.finalize().into_bytes();
    Ok(format!("sha256={}", hex_encode(&bytes)))
}

/// Verify the signature and then parse the body.
///
/// Signature verification happens before JSON parsing so attacker-controlled
/// bodies never reach the parser.
pub fn verify_and_parse_webhook(
    secret: &[u8],
    event_header: &str,
    delivery_id: &str,
    signature_header: &str,
    payload: &[u8],
) -> Result<Webhook, WebhookError> {
    verify_webhook_signature(secret, payload, signature_header)?;
    parse_webhook(event_header, delivery_id, payload)
}

/// Event name from `X-GitHub-Event`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebhookEvent {
    /// `ping`.
    Ping,
    /// `pull_request`.
    PullRequest,
    /// `push`.
    Push,
    /// `check_run`.
    CheckRun,
    /// `check_suite`.
    CheckSuite,
    /// `workflow_run`.
    WorkflowRun,
    /// `issue_comment`.
    IssueComment,
    /// `installation`.
    Installation,
    /// `installation_repositories`.
    InstallationRepositories,
}

impl WebhookEvent {
    /// Wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ping => "ping",
            Self::PullRequest => "pull_request",
            Self::Push => "push",
            Self::CheckRun => "check_run",
            Self::CheckSuite => "check_suite",
            Self::WorkflowRun => "workflow_run",
            Self::IssueComment => "issue_comment",
            Self::Installation => "installation",
            Self::InstallationRepositories => "installation_repositories",
        }
    }

    /// Parse the header value.
    pub fn from_header(value: &str) -> Option<Self> {
        match value {
            "ping" => Some(Self::Ping),
            "pull_request" => Some(Self::PullRequest),
            "push" => Some(Self::Push),
            "check_run" => Some(Self::CheckRun),
            "check_suite" => Some(Self::CheckSuite),
            "workflow_run" => Some(Self::WorkflowRun),
            "issue_comment" => Some(Self::IssueComment),
            "installation" => Some(Self::Installation),
            "installation_repositories" => Some(Self::InstallationRepositories),
            _ => None,
        }
    }
}

/// The two GitHub App lifecycle deliveries that can remove repository state.
///
/// Only these exact event/action pairs are parsed. Other installation actions,
/// such as `created`, `suspend`, or `unsuspend`, are not removal lifecycle
/// events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallationLifecycleKind {
    /// `installation` with action `deleted`: the App was uninstalled.
    Uninstalled,
    /// `installation_repositories` with action `removed`: repository access was
    /// revoked for the installation.
    RepositoriesRemoved,
}

/// Signed installation repository selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallationRepositorySelection {
    /// The installation can access all repositories.
    All,
    /// The installation can access a selected set of repositories.
    Selected,
}

/// Repository IDs named by a removal lifecycle delivery.
///
/// A present, nonempty list of signed repository IDs is preserved exactly as
/// [`Self::Explicit`], regardless of the accompanying repository selection.
/// Only an omitted or empty list is [`Self::Unspecified`]. That means the body
/// did not identify a safe set of repositories and the caller must fall back to
/// an authoritative read before removing any repository state. This is not a
/// purge-all signal, and a fallback must not be expanded to every repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallationRepositoryScope {
    /// A non-empty explicit list of signed repository IDs. Only these IDs may be
    /// affected.
    Explicit(Vec<u64>),
    /// An omitted or empty repository list. Never purge from this delivery
    /// alone and never expand the fallback to every repository.
    Unspecified,
}

/// Parsed GitHub App removal lifecycle metadata.
///
/// The installation and repository IDs come from the signed top-level payload.
/// Signature verification is the caller's responsibility; use
/// [`verify_and_parse_installation_lifecycle`] to verify the raw body first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallationLifecycle {
    /// Delivery ID, for deduplication.
    pub delivery_id: String,
    /// Exact lifecycle action.
    pub kind: InstallationLifecycleKind,
    /// Authoritative installation ID.
    pub installation_id: u64,
    /// Signed repository selection, retained for the fallback path.
    pub repository_selection: Option<InstallationRepositorySelection>,
    /// Signed repository scope. [`InstallationRepositoryScope::Unspecified`]
    /// when the delivery did not name a nonempty explicit list.
    pub repositories: InstallationRepositoryScope,
}

impl InstallationLifecycle {
    /// The explicit signed repository IDs, or an empty slice when the delivery
    /// did not name a nonempty list. Never interpret the empty slice as every
    /// repository.
    pub fn repository_ids(&self) -> &[u64] {
        match &self.repositories {
            InstallationRepositoryScope::Explicit(ids) => ids,
            InstallationRepositoryScope::Unspecified => &[],
        }
    }
}

/// Authoritative repository context from the signed envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryRef {
    /// Numeric repository ID.
    pub id: u64,
    /// `owner/name`.
    pub full_name: String,
    /// Owner login.
    pub owner: String,
    /// Repository name.
    pub name: String,
    /// Default branch, when present.
    pub default_branch: Option<String>,
    /// Whether the repository is private.
    pub private: bool,
}

impl RepositoryRef {
    /// Build an API repository handle from this signed context.
    pub fn repo(&self) -> Result<Repo, crate::error::Error> {
        Repo::new(&self.owner, &self.name)
    }
}

/// A parsed webhook delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Webhook {
    /// Delivery ID, for deduplication.
    pub delivery_id: String,
    /// Event name from the header.
    pub event: WebhookEvent,
    /// Action from the payload, when the event has one.
    pub action: Option<String>,
    /// Authoritative repository context.
    pub repository: Option<RepositoryRef>,
    /// Authoritative installation ID.
    pub installation_id: Option<u64>,
    /// Repositories this delivery proves have left the installation. Only
    /// `installation.deleted` and `installation_repositories.removed` fill
    /// this; every other event leaves it empty.
    pub removals: Vec<RepositoryRef>,
    /// Sender login, when present.
    pub sender_login: Option<String>,
    /// Event-specific routing hints.
    pub payload: WebhookPayload,
}

/// Event-specific, non-authoritative hints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookPayload {
    /// Ping hint.
    Ping(PingHint),
    /// Pull request hint.
    PullRequest(PullRequestHint),
    /// Push hint.
    Push(PushHint),
    /// Check run hint.
    CheckRun(CheckRunHint),
    /// Check suite hint.
    CheckSuite(CheckSuiteHint),
    /// Workflow run hint.
    WorkflowRun(WorkflowRunHint),
    /// Parsed issue-comment command hint. The raw comment body is never
    /// retained: only the signed author identity and the first command line's
    /// bounded mention/command tokens leave the ingress.
    IssueComment(IssueCommentHint),
    /// Installation-level removal. The parsed repositories live on
    /// [`Webhook::removals`]; this variant tells routing this is not an
    /// ordinary repository event.
    Installation(InstallationHint),
    /// Installation repository removal. `repositories_added` is deliberately
    /// ignored: a new binding is established only by verified access.
    InstallationRepositories(InstallationRepositoriesHint),
}

/// Installation-level hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallationHint {
    /// `created`, `deleted`, `new_permissions_accepted`, ...
    pub action: Option<String>,
}

/// Installation repository hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallationRepositoriesHint {
    /// `added` or `removed`.
    pub action: Option<String>,
}

/// Ping details.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PingHint {
    /// Zen text.
    pub zen: Option<String>,
    /// Hook ID.
    pub hook_id: Option<u64>,
}

/// Pull request routing hint. Re-read the PR through REST before acting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestHint {
    /// Pull request number.
    pub number: u64,
    /// `open` or `closed`.
    pub state: String,
    /// Draft flag.
    pub draft: bool,
    /// Merged flag.
    pub merged: bool,
    /// Head commit SHA.
    pub head_sha: String,
    /// Head branch name.
    pub head_ref: String,
    /// Base commit SHA.
    pub base_sha: String,
    /// Base branch name.
    pub base_ref: String,
    /// Source repository ID, when the repository still exists.
    pub head_repo_id: Option<u64>,
    /// Target repository ID.
    pub base_repo_id: Option<u64>,
    /// Label names.
    pub labels: Vec<String>,
    /// Last update timestamp.
    pub updated_at: Option<String>,
    /// Merge timestamp.
    pub merged_at: Option<String>,
    /// Author login.
    pub user_login: Option<String>,
}

/// Push routing hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushHint {
    /// Full ref, such as `refs/heads/mergespan/queue/42`.
    pub ref_name: String,
    /// SHA before the push. All-zero when the ref was created.
    pub before: String,
    /// SHA after the push. All-zero when the ref was deleted.
    pub after: String,
    /// Ref was created.
    pub created: bool,
    /// Ref was deleted.
    pub deleted: bool,
    /// Push was forced.
    pub forced: bool,
    /// Head commit ID, when present.
    pub head_commit_id: Option<String>,
}

/// Check run routing hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRunHint {
    /// Check run ID.
    pub id: u64,
    /// Check name.
    pub name: String,
    /// Exact commit SHA.
    pub head_sha: String,
    /// Status.
    pub status: CheckStatus,
    /// Conclusion.
    pub conclusion: Option<CheckConclusion>,
    /// Caller-defined correlation value.
    pub external_id: Option<String>,
    /// Producing app ID.
    pub app_id: Option<u64>,
    /// Producing app slug.
    pub app_slug: Option<String>,
    /// Check suite ID.
    pub check_suite_id: Option<u64>,
    /// Associated pull request numbers.
    pub pull_request_numbers: Vec<u64>,
    /// Details URL.
    pub details_url: Option<String>,
    /// Start timestamp.
    pub started_at: Option<String>,
    /// Completion timestamp.
    pub completed_at: Option<String>,
}

/// Check suite routing hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckSuiteHint {
    /// Check suite ID.
    pub id: u64,
    /// Exact commit SHA.
    pub head_sha: String,
    /// Head branch, when present.
    pub head_branch: Option<String>,
    /// Status.
    pub status: CheckStatus,
    /// Conclusion.
    pub conclusion: Option<CheckConclusion>,
    /// Producing app ID.
    pub app_id: Option<u64>,
    /// Producing app slug.
    pub app_slug: Option<String>,
    /// Associated pull request numbers.
    pub pull_request_numbers: Vec<u64>,
}

/// Workflow run routing hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowRunHint {
    /// Run ID.
    pub id: u64,
    /// Workflow name.
    pub name: String,
    /// Exact commit SHA.
    pub head_sha: String,
    /// Branch.
    pub head_branch: Option<String>,
    /// Triggering event.
    pub event: String,
    /// Status.
    pub status: Option<CheckStatus>,
    /// Conclusion.
    pub conclusion: Option<CheckConclusion>,
    /// Workflow ID.
    pub workflow_id: u64,
    /// Attempt number.
    pub run_attempt: Option<u64>,
    /// Run number.
    pub run_number: Option<u64>,
    /// Workflow file path.
    pub path: Option<String>,
}

/// Parsed `issue_comment` command hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueCommentHint {
    /// Pull request number from the issue.
    pub number: u64,
    /// Comment ID, the durable execution key.
    pub comment_id: u64,
    /// Comment author login.
    pub user_login: String,
    /// Comment author numeric ID.
    pub user_id: u64,
    /// Comment author account type when GitHub supplied one.
    pub user_type: Option<String>,
    /// True only when the issue carries GitHub's `pull_request` marker.
    pub is_pull_request: bool,
    /// Optional leading `@slug` mention without the `@`.
    pub mention: Option<String>,
    /// Bounded parsed command token, or `invalid` when the line is not one
    /// directed command.
    pub command: String,
}

/// Maximum characters accepted from the first nonempty comment line.
pub const MAX_COMMENT_COMMAND_LINE_CHARS: usize = 200;
/// Maximum accepted command token length.
pub const MAX_COMMENT_COMMAND_CHARS: usize = 32;

fn parse_comment_command(body: &str) -> (Option<String>, String) {
    let line = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if line.is_empty() || line.chars().count() > MAX_COMMENT_COMMAND_LINE_CHARS {
        return (None, "invalid".to_owned());
    }
    let mut tokens = line.split_whitespace();
    let first = tokens.next().unwrap_or("");
    let Some(slug) = first.strip_prefix('@') else {
        return (None, "invalid".to_owned());
    };
    let mention = (!slug.is_empty()).then(|| slug.to_owned());
    let Some(command) = tokens.next() else {
        return (mention, "invalid".to_owned());
    };
    if tokens.next().is_some()
        || command.is_empty()
        || command.len() > MAX_COMMENT_COMMAND_CHARS
        || !command
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return (mention, "invalid".to_owned());
    }
    (mention, command.to_ascii_lowercase())
}

/// Parse a webhook after the caller has verified the signature.
pub fn parse_webhook(
    event_header: &str,
    delivery_id: &str,
    payload: &[u8],
) -> Result<Webhook, WebhookError> {
    validate_delivery_id(delivery_id).map_err(|_| WebhookError::InvalidDeliveryId)?;
    if event_header.len() > 64
        || !event_header
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(WebhookError::UnsupportedEvent(event_header.to_owned()));
    }
    let event = WebhookEvent::from_header(event_header)
        .ok_or_else(|| WebhookError::UnsupportedEvent(event_header.to_owned()))?;

    match event {
        WebhookEvent::Ping => parse_ping(delivery_id, payload),
        WebhookEvent::PullRequest => parse_pull_request(delivery_id, payload),
        WebhookEvent::Push => parse_push(delivery_id, payload),
        WebhookEvent::CheckRun => parse_check_run(delivery_id, payload),
        WebhookEvent::CheckSuite => parse_check_suite(delivery_id, payload),
        WebhookEvent::WorkflowRun => parse_workflow_run(delivery_id, payload),
        WebhookEvent::IssueComment => parse_issue_comment(delivery_id, payload),
        WebhookEvent::Installation => parse_installation_event(delivery_id, payload),
        WebhookEvent::InstallationRepositories => {
            parse_installation_repositories(delivery_id, payload)
        }
    }
}

/// Verify the signature over the exact raw body, then parse a GitHub App
/// removal lifecycle delivery.
///
/// Signature verification always runs before JSON parsing, so an unsigned or
/// forged body can never escape as lifecycle metadata.
pub fn verify_and_parse_installation_lifecycle(
    secret: &[u8],
    event_header: &str,
    delivery_id: &str,
    signature_header: &str,
    payload: &[u8],
) -> Result<Option<InstallationLifecycle>, WebhookError> {
    verify_webhook_signature(secret, payload, signature_header)?;
    parse_installation_lifecycle(event_header, delivery_id, payload)
}

/// Parse one of the two GitHub App removal lifecycle deliveries.
///
/// Recognizes only `installation`/`deleted` and
/// `installation_repositories`/`removed`. Any other event or action returns
/// `Ok(None)`; malformed payloads for a recognized lifecycle event fail closed.
///
/// Signature verification is the caller's responsibility. Use
/// [`verify_and_parse_installation_lifecycle`] to verify the raw body first.
pub fn parse_installation_lifecycle(
    event_header: &str,
    delivery_id: &str,
    payload: &[u8],
) -> Result<Option<InstallationLifecycle>, WebhookError> {
    validate_delivery_id(delivery_id).map_err(|_| WebhookError::InvalidDeliveryId)?;

    let kind = match event_header {
        "installation" => InstallationLifecycleKind::Uninstalled,
        "installation_repositories" => InstallationLifecycleKind::RepositoriesRemoved,
        _ => return Ok(None),
    };

    let InstallationLifecyclePayload {
        action,
        installation,
        repository_selection,
        repositories,
        repositories_removed,
    } = serde_json::from_slice(payload).map_err(json_error)?;

    let action = action.ok_or(WebhookError::MissingField("action"))?;
    validate_action(&action).map_err(|_| WebhookError::InvalidField("action"))?;
    let (repositories, repository_id_field) = match (kind, action.as_str()) {
        (InstallationLifecycleKind::Uninstalled, "deleted") => (repositories, "repositories.id"),
        (InstallationLifecycleKind::RepositoriesRemoved, "removed") => {
            (repositories_removed, "repositories_removed.id")
        }
        _ => return Ok(None),
    };

    let installation = installation.ok_or(WebhookError::MissingField("installation"))?;
    validate_positive_id(installation.id, "installation.id")?;

    let payload_selection =
        parse_installation_repository_selection(repository_selection, "repository_selection")?;
    let installation_selection = parse_installation_repository_selection(
        installation.repository_selection,
        "installation.repository_selection",
    )?;
    let repository_selection = match (payload_selection, installation_selection) {
        (Some(payload), Some(installation)) if payload != installation => {
            return Err(WebhookError::InvalidField("repository_selection"));
        }
        (Some(selection), _) | (_, Some(selection)) => Some(selection),
        (None, None) => None,
    };

    let repositories = match parse_lifecycle_repository_ids(repositories, repository_id_field)? {
        // A present nonempty signed list is preserved exactly as the explicit
        // scope, regardless of the accompanying selection metadata. Only an
        // omitted or empty list falls back to `Unspecified`, which requires an
        // authoritative read and never expands to every repository.
        Some(ids) if !ids.is_empty() => InstallationRepositoryScope::Explicit(ids),
        _ => InstallationRepositoryScope::Unspecified,
    };

    Ok(Some(InstallationLifecycle {
        delivery_id: delivery_id.to_owned(),
        kind,
        installation_id: installation.id,
        repository_selection,
        repositories,
    }))
}

fn parse_installation_repository_selection(
    value: Option<String>,
    field: &'static str,
) -> Result<Option<InstallationRepositorySelection>, WebhookError> {
    match value.as_deref() {
        None => Ok(None),
        Some("all") => Ok(Some(InstallationRepositorySelection::All)),
        Some("selected") => Ok(Some(InstallationRepositorySelection::Selected)),
        Some(_) => Err(WebhookError::InvalidField(field)),
    }
}

fn parse_lifecycle_repository_ids(
    repositories: Option<Vec<InstallationLifecycleRepositoryPayload>>,
    id_field: &'static str,
) -> Result<Option<Vec<u64>>, WebhookError> {
    let Some(repositories) = repositories else {
        return Ok(None);
    };
    let mut ids = Vec::with_capacity(repositories.len());
    for repository in repositories {
        validate_positive_id(repository.id, id_field)?;
        if !ids.contains(&repository.id) {
            ids.push(repository.id);
        }
    }
    Ok(Some(ids))
}

fn parse_ping(delivery_id: &str, payload: &[u8]) -> Result<Webhook, WebhookError> {
    let parsed: PingPayload = serde_json::from_slice(payload).map_err(json_error)?;
    let repository = parse_repository(parsed.repository)?;
    let installation_id = parse_installation(parsed.installation)?;
    let sender_login = parse_sender(parsed.sender)?;
    Ok(Webhook {
        delivery_id: delivery_id.to_owned(),
        event: WebhookEvent::Ping,
        action: None,
        repository,
        installation_id,
        removals: Vec::new(),
        sender_login,
        payload: WebhookPayload::Ping(PingHint {
            zen: parsed.zen,
            hook_id: parsed.hook_id,
        }),
    })
}

fn parse_pull_request(delivery_id: &str, payload: &[u8]) -> Result<Webhook, WebhookError> {
    let parsed: PullRequestPayload = serde_json::from_slice(payload).map_err(json_error)?;
    let action = require_action(parsed.action)?;
    let repository = require_repository(parse_repository(parsed.repository)?)?;
    let installation_id = require_installation(parse_installation(parsed.installation)?)?;
    let sender_login = parse_sender(parsed.sender)?;
    let pull = parsed.pull_request;

    if pull.number == 0 {
        return Err(WebhookError::InvalidField("pull_request.number"));
    }
    if pull.state.trim().is_empty() {
        return Err(WebhookError::InvalidField("pull_request.state"));
    }
    validate_sha(&pull.head.sha, "pull_request.head.sha")?;
    validate_sha(&pull.base.sha, "pull_request.base.sha")?;
    validate_branch(&pull.head.ref_name, "pull_request.head.ref")?;
    validate_branch(&pull.base.ref_name, "pull_request.base.ref")?;
    if let Some(repo) = &pull.head.repo {
        validate_positive_id(repo.id, "pull_request.head.repo.id")?;
    }
    if let Some(repo) = &pull.base.repo {
        validate_positive_id(repo.id, "pull_request.base.repo.id")?;
    }
    let mut labels = Vec::with_capacity(pull.labels.len());
    for label in pull.labels {
        if !label.name.trim().is_empty() {
            labels.push(label.name);
        }
    }

    Ok(Webhook {
        delivery_id: delivery_id.to_owned(),
        event: WebhookEvent::PullRequest,
        action: Some(action),
        repository: Some(repository),
        installation_id: Some(installation_id),
        removals: Vec::new(),
        sender_login,
        payload: WebhookPayload::PullRequest(PullRequestHint {
            number: pull.number,
            state: pull.state,
            draft: pull.draft,
            merged: pull.merged,
            head_sha: pull.head.sha,
            head_ref: pull.head.ref_name,
            base_sha: pull.base.sha,
            base_ref: pull.base.ref_name,
            head_repo_id: pull.head.repo.map(|repo| repo.id),
            base_repo_id: pull.base.repo.map(|repo| repo.id),
            labels,
            updated_at: pull.updated_at,
            merged_at: pull.merged_at,
            user_login: pull.user.map(|user| user.login),
        }),
    })
}

fn parse_push(delivery_id: &str, payload: &[u8]) -> Result<Webhook, WebhookError> {
    let parsed: PushPayload = serde_json::from_slice(payload).map_err(json_error)?;
    let repository = require_repository(parse_repository(parsed.repository)?)?;
    let installation_id = require_installation(parse_installation(parsed.installation)?)?;
    let sender_login = parse_sender(parsed.sender)?;

    validate_full_ref(&parsed.ref_name).map_err(|_| WebhookError::InvalidField("ref"))?;
    validate_sha(&parsed.before, "before")?;
    validate_sha(&parsed.after, "after")?;
    let head_commit_id = match parsed.head_commit {
        Some(commit) => {
            validate_sha(&commit.id, "head_commit.id")?;
            Some(commit.id)
        }
        None => None,
    };

    Ok(Webhook {
        delivery_id: delivery_id.to_owned(),
        event: WebhookEvent::Push,
        action: None,
        repository: Some(repository),
        installation_id: Some(installation_id),
        removals: Vec::new(),
        sender_login,
        payload: WebhookPayload::Push(PushHint {
            ref_name: parsed.ref_name,
            before: parsed.before,
            after: parsed.after,
            created: parsed.created,
            deleted: parsed.deleted,
            forced: parsed.forced,
            head_commit_id,
        }),
    })
}

fn parse_check_run(delivery_id: &str, payload: &[u8]) -> Result<Webhook, WebhookError> {
    let parsed: CheckRunPayload = serde_json::from_slice(payload).map_err(json_error)?;
    let action = require_action(parsed.action)?;
    let repository = require_repository(parse_repository(parsed.repository)?)?;
    let installation_id = require_installation(parse_installation(parsed.installation)?)?;
    let sender_login = parse_sender(parsed.sender)?;
    let check = parsed.check_run;

    validate_positive_id(check.id, "check_run.id")?;
    if check.name.trim().is_empty() {
        return Err(WebhookError::InvalidField("check_run.name"));
    }
    validate_sha(&check.head_sha, "check_run.head_sha")?;
    let app = parse_app(check.app)?;
    let check_suite_id = match check.check_suite {
        Some(suite) => {
            validate_positive_id(suite.id, "check_run.check_suite.id")?;
            Some(suite.id)
        }
        None => None,
    };
    let mut pull_request_numbers = Vec::with_capacity(check.pull_requests.len());
    for pull in check.pull_requests {
        if pull.number == 0 {
            return Err(WebhookError::InvalidField("check_run.pull_requests.number"));
        }
        pull_request_numbers.push(pull.number);
    }

    Ok(Webhook {
        delivery_id: delivery_id.to_owned(),
        event: WebhookEvent::CheckRun,
        action: Some(action),
        repository: Some(repository),
        installation_id: Some(installation_id),
        removals: Vec::new(),
        sender_login,
        payload: WebhookPayload::CheckRun(CheckRunHint {
            id: check.id,
            name: check.name,
            head_sha: check.head_sha,
            status: check.status,
            conclusion: check.conclusion,
            external_id: check.external_id,
            app_id: app.as_ref().map(|app| app.id),
            app_slug: app.as_ref().and_then(|app| app.slug.clone()),
            check_suite_id,
            pull_request_numbers,
            details_url: check.details_url,
            started_at: check.started_at,
            completed_at: check.completed_at,
        }),
    })
}

fn parse_check_suite(delivery_id: &str, payload: &[u8]) -> Result<Webhook, WebhookError> {
    let parsed: CheckSuitePayload = serde_json::from_slice(payload).map_err(json_error)?;
    let action = require_action(parsed.action)?;
    let repository = require_repository(parse_repository(parsed.repository)?)?;
    let installation_id = require_installation(parse_installation(parsed.installation)?)?;
    let sender_login = parse_sender(parsed.sender)?;
    let suite = parsed.check_suite;

    validate_positive_id(suite.id, "check_suite.id")?;
    validate_sha(&suite.head_sha, "check_suite.head_sha")?;
    if let Some(branch) = &suite.head_branch {
        validate_branch(branch, "check_suite.head_branch")?;
    }
    let app = parse_app(suite.app)?;
    let mut pull_request_numbers = Vec::with_capacity(suite.pull_requests.len());
    for pull in suite.pull_requests {
        if pull.number == 0 {
            return Err(WebhookError::InvalidField(
                "check_suite.pull_requests.number",
            ));
        }
        pull_request_numbers.push(pull.number);
    }

    Ok(Webhook {
        delivery_id: delivery_id.to_owned(),
        event: WebhookEvent::CheckSuite,
        action: Some(action),
        repository: Some(repository),
        installation_id: Some(installation_id),
        removals: Vec::new(),
        sender_login,
        payload: WebhookPayload::CheckSuite(CheckSuiteHint {
            id: suite.id,
            head_sha: suite.head_sha,
            head_branch: suite.head_branch,
            status: suite.status,
            conclusion: suite.conclusion,
            app_id: app.as_ref().map(|app| app.id),
            app_slug: app.as_ref().and_then(|app| app.slug.clone()),
            pull_request_numbers,
        }),
    })
}

fn parse_workflow_run(delivery_id: &str, payload: &[u8]) -> Result<Webhook, WebhookError> {
    let parsed: WorkflowRunPayload = serde_json::from_slice(payload).map_err(json_error)?;
    let action = require_action(parsed.action)?;
    let repository = require_repository(parse_repository(parsed.repository)?)?;
    let installation_id = require_installation(parse_installation(parsed.installation)?)?;
    let sender_login = parse_sender(parsed.sender)?;
    let run = parsed.workflow_run;

    validate_positive_id(run.id, "workflow_run.id")?;
    if run.name.trim().is_empty() {
        return Err(WebhookError::InvalidField("workflow_run.name"));
    }
    validate_sha(&run.head_sha, "workflow_run.head_sha")?;
    if let Some(branch) = &run.head_branch {
        validate_branch(branch, "workflow_run.head_branch")?;
    }
    if run.event.trim().is_empty() {
        return Err(WebhookError::InvalidField("workflow_run.event"));
    }
    validate_positive_id(run.workflow_id, "workflow_run.workflow_id")?;

    Ok(Webhook {
        delivery_id: delivery_id.to_owned(),
        event: WebhookEvent::WorkflowRun,
        action: Some(action),
        repository: Some(repository),
        installation_id: Some(installation_id),
        removals: Vec::new(),
        sender_login,
        payload: WebhookPayload::WorkflowRun(WorkflowRunHint {
            id: run.id,
            name: run.name,
            head_sha: run.head_sha,
            head_branch: run.head_branch,
            event: run.event,
            status: run.status,
            conclusion: run.conclusion,
            workflow_id: run.workflow_id,
            run_attempt: run.run_attempt,
            run_number: run.run_number,
            path: run.path,
        }),
    })
}

fn parse_issue_comment(delivery_id: &str, payload: &[u8]) -> Result<Webhook, WebhookError> {
    let parsed: IssueCommentPayload = serde_json::from_slice(payload).map_err(json_error)?;
    let action = require_action(parsed.action)?;
    let repository = require_repository(parse_repository(parsed.repository)?)?;
    let installation_id = require_installation(parse_installation(parsed.installation)?)?;
    let sender_login = parse_sender(parsed.sender)?;

    validate_positive_id(parsed.issue.number, "issue.number")?;
    validate_positive_id(parsed.comment.id, "comment.id")?;
    if parsed.comment.user.login.trim().is_empty() || parsed.comment.user.login.len() > 100 {
        return Err(WebhookError::InvalidField("comment.user.login"));
    }
    validate_positive_id(parsed.comment.user.id, "comment.user.id")?;
    let (mention, command) = parse_comment_command(&parsed.comment.body);

    Ok(Webhook {
        delivery_id: delivery_id.to_owned(),
        event: WebhookEvent::IssueComment,
        action: Some(action),
        repository: Some(repository),
        installation_id: Some(installation_id),
        removals: Vec::new(),
        sender_login,
        payload: WebhookPayload::IssueComment(IssueCommentHint {
            number: parsed.issue.number,
            comment_id: parsed.comment.id,
            user_login: parsed.comment.user.login,
            user_id: parsed.comment.user.id,
            user_type: parsed.comment.user.user_type,
            is_pull_request: parsed.issue.pull_request.is_some(),
            mention,
            command,
        }),
    })
}

fn parse_installation_event(delivery_id: &str, payload: &[u8]) -> Result<Webhook, WebhookError> {
    let parsed: InstallationEventPayload = serde_json::from_slice(payload).map_err(json_error)?;
    let action = require_action(parsed.action)?;
    let installation_id = require_installation(parse_installation(parsed.installation)?)?;
    let sender_login = parse_sender(parsed.sender)?;
    // Only a deletion tells us the installation is gone. `deleted` may carry
    // the remaining repository list; every other action is a no-op hint.
    let removals = if action == "deleted" {
        parse_removal_repositories(parsed.repositories)?
    } else {
        Vec::new()
    };
    Ok(Webhook {
        delivery_id: delivery_id.to_owned(),
        event: WebhookEvent::Installation,
        action: Some(action.clone()),
        repository: None,
        installation_id: Some(installation_id),
        removals,
        sender_login,
        payload: WebhookPayload::Installation(InstallationHint {
            action: Some(action),
        }),
    })
}

fn parse_installation_repositories(
    delivery_id: &str,
    payload: &[u8],
) -> Result<Webhook, WebhookError> {
    let parsed: InstallationRepositoriesPayload =
        serde_json::from_slice(payload).map_err(json_error)?;
    let action = require_action(parsed.action)?;
    let installation_id = require_installation(parse_installation(parsed.installation)?)?;
    let sender_login = parse_sender(parsed.sender)?;
    // `repositories_added` never creates a binding: only verified access can.
    let removals = if action == "removed" {
        parse_removal_repositories(parsed.repositories_removed)?
    } else {
        Vec::new()
    };
    Ok(Webhook {
        delivery_id: delivery_id.to_owned(),
        event: WebhookEvent::InstallationRepositories,
        action: Some(action.clone()),
        repository: None,
        installation_id: Some(installation_id),
        removals,
        sender_login,
        payload: WebhookPayload::InstallationRepositories(InstallationRepositoriesHint {
            action: Some(action),
        }),
    })
}

fn parse_removal_repositories(
    repositories: Vec<RepositoryPayload>,
) -> Result<Vec<RepositoryRef>, WebhookError> {
    let mut removals = Vec::with_capacity(repositories.len());
    for repository in repositories {
        removals.push(
            parse_repository(Some(repository))?.ok_or(WebhookError::MissingField("repository"))?,
        );
    }
    Ok(removals)
}

fn parse_repository(
    payload: Option<RepositoryPayload>,
) -> Result<Option<RepositoryRef>, WebhookError> {
    let Some(payload) = payload else {
        return Ok(None);
    };
    validate_positive_id(payload.id, "repository.id")?;
    validate_repo_full_name(&payload.full_name)
        .map_err(|_| WebhookError::InvalidField("repository.full_name"))?;
    let (full_owner, full_name) = payload
        .full_name
        .split_once('/')
        .ok_or(WebhookError::InvalidField("repository.full_name"))?;

    let owner = match payload.owner {
        Some(owner) => {
            if !owner.login.eq_ignore_ascii_case(full_owner) {
                return Err(WebhookError::InvalidField("repository.owner.login"));
            }
            owner.login
        }
        None => full_owner.to_owned(),
    };
    let name = match payload.name {
        Some(name) => {
            if !name.eq_ignore_ascii_case(full_name) {
                return Err(WebhookError::InvalidField("repository.name"));
            }
            name
        }
        None => full_name.to_owned(),
    };
    if let Some(branch) = &payload.default_branch {
        validate_ref_path(branch)
            .map_err(|_| WebhookError::InvalidField("repository.default_branch"))?;
    }

    Ok(Some(RepositoryRef {
        id: payload.id,
        full_name: payload.full_name,
        owner,
        name,
        default_branch: payload.default_branch,
        private: payload.private,
    }))
}

fn parse_installation(payload: Option<InstallationPayload>) -> Result<Option<u64>, WebhookError> {
    match payload {
        Some(payload) => {
            validate_positive_id(payload.id, "installation.id")?;
            Ok(Some(payload.id))
        }
        None => Ok(None),
    }
}

fn parse_sender(payload: Option<SenderPayload>) -> Result<Option<String>, WebhookError> {
    match payload {
        Some(payload) => {
            if payload.login.trim().is_empty() || payload.login.len() > 100 {
                return Err(WebhookError::InvalidField("sender.login"));
            }
            Ok(Some(payload.login))
        }
        None => Ok(None),
    }
}

fn parse_app(payload: Option<AppPayload>) -> Result<Option<AppPayload>, WebhookError> {
    match payload {
        Some(payload) => {
            validate_positive_id(payload.id, "app.id")?;
            Ok(Some(payload))
        }
        None => Ok(None),
    }
}

fn require_repository(repository: Option<RepositoryRef>) -> Result<RepositoryRef, WebhookError> {
    repository.ok_or(WebhookError::MissingField("repository"))
}

fn require_installation(installation_id: Option<u64>) -> Result<u64, WebhookError> {
    installation_id.ok_or(WebhookError::MissingField("installation"))
}

fn require_action(action: Option<String>) -> Result<String, WebhookError> {
    let action = action.ok_or(WebhookError::MissingField("action"))?;
    validate_action(&action).map_err(|_| WebhookError::InvalidField("action"))?;
    Ok(action)
}

fn validate_sha(value: &str, field: &'static str) -> Result<(), WebhookError> {
    if is_git_sha(value) {
        Ok(())
    } else {
        Err(WebhookError::InvalidField(field))
    }
}

fn validate_branch(value: &str, field: &'static str) -> Result<(), WebhookError> {
    validate_ref_path(value).map_err(|_| WebhookError::InvalidField(field))
}

fn validate_positive_id(value: u64, field: &'static str) -> Result<(), WebhookError> {
    if value == 0 {
        Err(WebhookError::InvalidField(field))
    } else {
        Ok(())
    }
}

fn json_error(error: serde_json::Error) -> WebhookError {
    WebhookError::InvalidPayload(format!(
        "{} at line {}, column {}",
        error,
        error.line(),
        error.column()
    ))
}

fn decode_hex_32(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let mut output = [0_u8; 32];
    for (index, chunk) in value.as_bytes().chunks_exact(2).enumerate() {
        let high = hex_digit(chunk[0])?;
        let low = hex_digit(chunk[1])?;
        output[index] = (high << 4) | low;
    }
    Some(output)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        output.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    output
}

// ---- payload shapes (only fields MergeSpan needs) ---------------------------

#[derive(Deserialize)]
struct RepositoryPayload {
    id: u64,
    full_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    owner: Option<OwnerPayload>,
    #[serde(default)]
    default_branch: Option<String>,
    #[serde(default)]
    private: bool,
}

#[derive(Deserialize)]
struct OwnerPayload {
    login: String,
}

#[derive(Deserialize)]
struct InstallationPayload {
    id: u64,
}

#[derive(Deserialize)]
struct SenderPayload {
    login: String,
}

#[derive(Deserialize)]
struct UserPayload {
    login: String,
}

#[derive(Deserialize)]
struct LabelPayload {
    name: String,
}

#[derive(Deserialize)]
struct RepoBriefPayload {
    id: u64,
}

#[derive(Deserialize)]
struct PrRefPayload {
    sha: String,
    #[serde(rename = "ref")]
    ref_name: String,
    #[serde(default)]
    repo: Option<RepoBriefPayload>,
}

#[derive(Deserialize)]
struct PrPayload {
    number: u64,
    state: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    merged: bool,
    head: PrRefPayload,
    base: PrRefPayload,
    #[serde(default)]
    labels: Vec<LabelPayload>,
    #[serde(default)]
    user: Option<UserPayload>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    merged_at: Option<String>,
}

#[derive(Deserialize)]
struct InstallationEventPayload {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    installation: Option<InstallationPayload>,
    #[serde(default)]
    sender: Option<SenderPayload>,
    #[serde(default)]
    repositories: Vec<RepositoryPayload>,
}

#[derive(Deserialize)]
struct InstallationRepositoriesPayload {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    installation: Option<InstallationPayload>,
    #[serde(default)]
    sender: Option<SenderPayload>,
    #[serde(default)]
    repositories_removed: Vec<RepositoryPayload>,
}

#[derive(Deserialize)]
struct PullRequestPayload {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    repository: Option<RepositoryPayload>,
    #[serde(default)]
    installation: Option<InstallationPayload>,
    #[serde(default)]
    sender: Option<SenderPayload>,
    pull_request: PrPayload,
}

#[derive(Deserialize)]
struct HeadCommitPayload {
    id: String,
}

#[derive(Deserialize)]
struct PushPayload {
    #[serde(rename = "ref")]
    ref_name: String,
    before: String,
    after: String,
    #[serde(default)]
    created: bool,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    forced: bool,
    #[serde(default)]
    repository: Option<RepositoryPayload>,
    #[serde(default)]
    installation: Option<InstallationPayload>,
    #[serde(default)]
    sender: Option<SenderPayload>,
    #[serde(default)]
    head_commit: Option<HeadCommitPayload>,
}

#[derive(Deserialize)]
struct AppPayload {
    id: u64,
    #[serde(default)]
    slug: Option<String>,
}

#[derive(Deserialize)]
struct CheckSuiteRefPayload {
    id: u64,
}

#[derive(Deserialize)]
struct PrNumberPayload {
    number: u64,
}

#[derive(Deserialize)]
struct CheckRunBody {
    id: u64,
    name: String,
    head_sha: String,
    status: CheckStatus,
    #[serde(default)]
    conclusion: Option<CheckConclusion>,
    #[serde(default)]
    external_id: Option<String>,
    #[serde(default)]
    app: Option<AppPayload>,
    #[serde(default)]
    check_suite: Option<CheckSuiteRefPayload>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
    #[serde(default)]
    pull_requests: Vec<PrNumberPayload>,
    #[serde(default)]
    details_url: Option<String>,
}

#[derive(Deserialize)]
struct CheckRunPayload {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    repository: Option<RepositoryPayload>,
    #[serde(default)]
    installation: Option<InstallationPayload>,
    #[serde(default)]
    sender: Option<SenderPayload>,
    check_run: CheckRunBody,
}

#[derive(Deserialize)]
struct CheckSuiteBody {
    id: u64,
    head_sha: String,
    #[serde(default)]
    head_branch: Option<String>,
    status: CheckStatus,
    #[serde(default)]
    conclusion: Option<CheckConclusion>,
    #[serde(default)]
    app: Option<AppPayload>,
    #[serde(default)]
    pull_requests: Vec<PrNumberPayload>,
}

#[derive(Deserialize)]
struct CheckSuitePayload {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    repository: Option<RepositoryPayload>,
    #[serde(default)]
    installation: Option<InstallationPayload>,
    #[serde(default)]
    sender: Option<SenderPayload>,
    check_suite: CheckSuiteBody,
}

#[derive(Deserialize)]
struct WorkflowRunBody {
    id: u64,
    name: String,
    head_sha: String,
    #[serde(default)]
    head_branch: Option<String>,
    event: String,
    #[serde(default)]
    status: Option<CheckStatus>,
    #[serde(default)]
    conclusion: Option<CheckConclusion>,
    workflow_id: u64,
    #[serde(default)]
    run_attempt: Option<u64>,
    #[serde(default)]
    run_number: Option<u64>,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Deserialize)]
struct WorkflowRunPayload {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    repository: Option<RepositoryPayload>,
    #[serde(default)]
    installation: Option<InstallationPayload>,
    #[serde(default)]
    sender: Option<SenderPayload>,
    workflow_run: WorkflowRunBody,
}

#[derive(Deserialize)]
struct CommentUserPayload {
    login: String,
    id: u64,
    #[serde(rename = "type", default)]
    user_type: Option<String>,
}

#[derive(Deserialize)]
struct IssuePayload {
    number: u64,
    #[serde(default)]
    pull_request: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct CommentPayload {
    id: u64,
    #[serde(default)]
    body: String,
    user: CommentUserPayload,
}

#[derive(Deserialize)]
struct IssueCommentPayload {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    repository: Option<RepositoryPayload>,
    #[serde(default)]
    installation: Option<InstallationPayload>,
    #[serde(default)]
    sender: Option<SenderPayload>,
    issue: IssuePayload,
    comment: CommentPayload,
}

#[derive(Deserialize)]
struct InstallationLifecyclePayload {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    installation: Option<InstallationLifecycleInstallationPayload>,
    #[serde(default)]
    repository_selection: Option<String>,
    #[serde(default)]
    repositories: Option<Vec<InstallationLifecycleRepositoryPayload>>,
    #[serde(default)]
    repositories_removed: Option<Vec<InstallationLifecycleRepositoryPayload>>,
}

#[derive(Deserialize)]
struct InstallationLifecycleInstallationPayload {
    id: u64,
    #[serde(default)]
    repository_selection: Option<String>,
}

#[derive(Deserialize)]
struct InstallationLifecycleRepositoryPayload {
    id: u64,
}

#[derive(Deserialize)]
struct PingPayload {
    #[serde(default)]
    zen: Option<String>,
    #[serde(default)]
    hook_id: Option<u64>,
    #[serde(default)]
    repository: Option<RepositoryPayload>,
    #[serde(default)]
    installation: Option<InstallationPayload>,
    #[serde(default)]
    sender: Option<SenderPayload>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_known_hmac_vector_mismatch() {
        let secret = b"key";
        let payload = b"The quick brown fox jumps over the lazy dog";
        let signature = webhook_signature_256(secret, payload).unwrap();
        // RFC 4231 test case 1 output for HMAC-SHA256.
        assert_eq!(
            signature,
            "sha256=f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
        assert!(verify_webhook_signature(secret, payload, &signature).is_ok());
        assert!(verify_webhook_signature(secret, b"different", &signature).is_err());
        assert!(verify_webhook_signature(b"", payload, &signature).is_err());
        assert!(verify_webhook_signature(secret, payload, "sha256=zz").is_err());
    }
}
