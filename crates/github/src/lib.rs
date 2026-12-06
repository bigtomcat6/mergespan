//! MergeSpan's GitHub App adapter.
//!
//! This crate is platform-neutral and compiles to `wasm32-unknown-unknown`. It
//! contains no runtime, network stack, filesystem access, or random number
//! source. Hosts inject:
//!
//! - [`api::Transport`] for HTTP requests to the fixed `https://api.github.com`
//!   host;
//! - [`auth::Signer`] for RS256 App JWT signatures (WebCrypto on Cloudflare).
//!
//! What it provides:
//!
//! - constant-time HMAC-SHA256 verification of the raw webhook body;
//! - a typed webhook parser that treats repository/installation IDs as
//!   authoritative and every other field as a replayable hint;
//! - GitHub App JWT claims and signing input;
//! - installation access-token creation with repository/permission scope;
//! - validated REST request builders for pull requests, refs, merge-branch,
//!   commits/trees, check runs, workflow runs, labels, comments, contents, and
//!   squash merges;
//! - fail-closed pagination and required-check evaluation for GitHub Actions
//!   (app ID 15368) on the exact candidate SHA;
//! - checked post-merge reconciliation of the squash commit's parent and tree.
//!
//! Build a client with [`api::GitHubApi::new`], send request builders from
//! [`endpoints`], and use the certificate-free response models in [`model`].
//! The `.github/mergespan.toml` schema is owned by `mergespan-core`; this crate
//! only fetches the file (see [`api::GitHubApi::get_file_bytes`] and
//! [`model::MERGESPAN_CONFIG_PATH`]).
//!
//! # Security notes
//!
//! Webhook signatures must be verified over the exact raw body. The parser's
//! `*Hint` values are deliberately not authoritative: labels, head SHAs, and
//! check conclusions from a delivery may be stale or replayed. Re-read the pull
//! request, refs, and check runs through REST before merging.
//!
//! Request URLs are fixed to `api.github.com`, credentials are only placed in
//! the `Authorization` header, redirects are refused except bounded
//! same-origin redirects for an explicitly opted-in documented GET, request/
//! response debug output redacts credentials, and API error messages are
//! sanitized with the active token removed.

#![forbid(unsafe_code)]

pub mod api;
pub mod attribution;
pub mod auth;
pub mod checks;
pub mod endpoints;
pub mod error;
pub mod model;
pub mod webhook;

mod validate;

pub use api::{
    API_BASE_URL, API_HOST, ApiRequest, ApiResponse, DEFAULT_USER_AGENT, GITHUB_API_VERSION,
    GitHubApi, MAX_PAGINATION_PAGES, Method, PageInfo, Transport, TransportRequest,
    TransportResponse,
};
pub use attribution::{
    BotIdentity, MAX_ATTRIBUTION_MESSAGE_CHARS, SquashAttribution, TRAILER_SEPARATOR,
    build_squash_attribution, parse_coauthor_trailers,
};
pub use auth::{AppJwtClaims, Auth, SecretString, Signer, create_app_jwt};
pub use checks::{
    GITHUB_ACTIONS_APP_ID, RequiredCheckOutcome, RequiredCheckState, RequiredChecksInferenceError,
    RequiredChecksReport, evaluate_required_checks, infer_required_checks, plan_check_run_upsert,
    reconcile_check_run_id,
};
pub use error::{ApiError, ApiErrorKind, Error, SignerError, TransportError, WebhookError};
pub use model::{
    Branch, BranchCommit, BranchRule, CheckApp, CheckConclusion, CheckRun, CheckRunIdentity,
    CheckRunOutput, CheckRunOutputSummary, CheckRunQuery, CheckRunUpsert, CheckRunsAll,
    CheckRunsPage, CheckStatus, CheckSuiteRef, CommitComparison, CommitFile, CreateCheckRun,
    CreateInstallationTokenRequest, CreateRefRequest, FileContent, GitCommit, GitObjectRef,
    GitPerson, GitRef, GitShaRef, GitTree, GitTreeEntry, InstallationTokenPresence, IssueComment,
    IssueCommentRequest, Label, MERGESPAN_CONFIG_PATH, MergeBranchRequest, MergeCommitDetails,
    MergeCommitResponse, MergeMethod, MergeOutcome, MergePullRequest, MergePullResult,
    PermissionLevel, PullRequest, PullRequestBranch, PullRequestCommit, PullRequestCommitDetails,
    Repo, RepositoryInstallation, RepositoryInstallationLookup, RepositoryInstallationRoute,
    RepositorySummary, SquashExpectation, SquashReconciliation, UpdateCheckRun, User, WorkflowRun,
    WorkflowRunQuery, WorkflowRunsPage,
};
pub use webhook::{
    CheckRunHint, CheckSuiteHint, HEADER_DELIVERY, HEADER_EVENT, HEADER_SIGNATURE_256, PingHint,
    PullRequestHint, PushHint, RepositoryRef, Webhook, WebhookEvent, WebhookPayload,
    WorkflowRunHint, parse_webhook, verify_and_parse_webhook, verify_webhook_signature,
    webhook_signature_256,
};
