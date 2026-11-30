//! Runtime-neutral orchestration for one repository Durable Object.
//!
//! Everything here is portable: no Workers types, no clock, no console. The
//! Cloudflare runtime supplies the GitHub API client ([`Connector`]), the
//! slice [`Budget`] transport and the console sink; [`durable`] supplies the
//! SQLite checkpoint and the alarm.
//!
//! [`execute`] is the single place that turns one coordinator [`Work`] into a
//! [`WorkResult`]. It keeps the pre-build re-observation, the intent-error
//! short circuit and the adapter-error classification that the coordinator's
//! retry/block policy depends on.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;

use mergespan_core::{
    config::DEFAULT_BASE, Action, CommandOutcome, Event, FailureKind, HeadActor, PrState,
};
use mergespan_github::api::{GitHubApi, Transport, TransportRequest, TransportResponse};
use mergespan_github::auth::{Auth, Signer};
use mergespan_github::error::TransportError;
use mergespan_github::model::{CreateInstallationTokenRequest, Repo};
use serde::{Deserialize, Serialize};

use crate::coordinator::{
    Coordinator, CoordinatorState, PullRequestFetch, Signal, WebhookHint, Work, WorkOp, WorkResult,
};
use crate::hint::HintEnvelope;
use crate::platform;
use crate::queue_api::{
    CommandExecution, QueueError, QueueSession, SessionContext, SquashCheckpoint,
};

/// Hard ceiling on GitHub calls in one alarm slice. One coordinator work item
/// per slice, with room below the Workers Free subrequest limit.
pub const MAX_SLICE_CALLS: u8 = 45;

/// Verified repository identity for one Durable Object. It binds the numeric
/// repository ID, the installation that may act on it and the canonical
/// `owner/name`; a hint for any other repository is rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    id: u64,
    installation: u64,
    repo: String,
}

impl Identity {
    /// Derives the identity from a verified hint. Rejects zero IDs and
    /// repository names that GitHub cannot round-trip.
    pub fn from_hint(hint: &HintEnvelope) -> Result<Self, IdentityError> {
        let repo = Repo::new(&hint.repository_owner, &hint.repository_name)
            .map_err(|_| IdentityError::InvalidRepository)?;
        if hint.repository_id == 0 || hint.installation_id == 0 {
            return Err(IdentityError::InvalidIdentity);
        }
        Ok(Self {
            id: hint.repository_id,
            installation: hint.installation_id,
            repo: repo.full_name().to_ascii_lowercase(),
        })
    }

    /// Numeric repository ID.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Installation allowed to mint tokens for this repository.
    pub fn installation(&self) -> u64 {
        self.installation
    }

    /// Canonical lower-case `owner/name`.
    pub fn repo(&self) -> &str {
        &self.repo
    }
}

/// Why an identity could not be derived. Kept separate from the runtime error
/// type so callers decide whether it is a 4xx rejection or a 5xx fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityError {
    InvalidRepository,
    InvalidIdentity,
}

impl IdentityError {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidRepository => "invalid repository",
            Self::InvalidIdentity => "invalid identity",
        }
    }
}

/// Durable per-repository state: identity, coordinator document, pending
/// signals folded in at the next slice boundary, and failure backoff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub identity: Identity,
    pub coordinator: Option<CoordinatorState>,
    pub pending: BTreeSet<Signal>,
    pub retry_at: u64,
    pub failures: u32,
}

impl Snapshot {
    pub fn new(identity: Identity) -> Self {
        Self {
            identity,
            coordinator: None,
            pending: BTreeSet::new(),
            retry_at: 0,
            failures: 0,
        }
    }

    /// Folds every signal accepted during the slice into the coordinator.
    /// Signals are drained, so a checkpoint taken after this call cannot
    /// replay them.
    pub fn apply_signals(&mut self, coordinator: &mut Coordinator, now_ms: u64) {
        for signal in std::mem::take(&mut self.pending) {
            let hint = match signal {
                Signal::Pull(number) => WebhookHint::PullRequest { number },
                Signal::PullLabel { number, activity } => {
                    WebhookHint::PullRequestLabel { number, activity }
                }
                Signal::Checks(head_sha) => WebhookHint::Checks { head_sha },
                Signal::Reconcile => WebhookHint::Reconcile,
                Signal::Comment(command) => WebhookHint::Comment(command),
            };
            coordinator.on_webhook_hint(now_ms, hint);
        }
    }

    /// Exponential failure backoff, capped at five minutes and never earlier
    /// than the budget's rate-limit retry instant.
    pub fn delay(&mut self, now_ms: u64, retry_at: u64) {
        self.failures = self.failures.saturating_add(1);
        let seconds = (10_u64 << self.failures.saturating_sub(1).min(6)).min(300);
        self.retry_at = retry_at.max(now_ms.saturating_add(seconds * 1000));
    }
}

/// Per-slice GitHub call budget. The runtime's transport consults
/// [`Budget::admit`] before every request and [`Budget::note`] after every
/// response so a 429/403 rate-limit signal defers the rest of the slice.
#[derive(Default)]
pub struct Budget {
    calls: Cell<u8>,
    retry_at: Cell<u64>,
}

impl Budget {
    /// True when this slice may not issue another GitHub request.
    pub fn exhausted(&self) -> bool {
        self.calls.get() >= MAX_SLICE_CALLS || self.retry_at.get() != 0
    }

    /// Records one admitted request.
    pub fn admit(&self) {
        self.calls.set(self.calls.get().saturating_add(1));
    }

    /// Instant at which the slice may resume after a rate-limit response.
    pub fn retry_at(&self) -> u64 {
        self.retry_at.get()
    }

    /// Parses rate-limit headers and, on 429 or a 403 that carries
    /// `retry-after`/`x-ratelimit-remaining: 0`, defers the slice. Returns
    /// `Err` only when the clock is unavailable.
    pub fn note(&self, status: u16, headers: &[(String, String)]) -> Result<(), TransportError> {
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let retry_after = header("retry-after").and_then(|value| value.parse::<u64>().ok());
        let remaining = header("x-ratelimit-remaining");
        if status == 429 || (status == 403 && (retry_after.is_some() || remaining == Some("0"))) {
            let current =
                platform::now_ms().ok_or_else(|| TransportError::new("clock unavailable"))?;
            let reset = header("x-ratelimit-reset")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0)
                .saturating_mul(1000);
            let retry = current.saturating_add(retry_after.unwrap_or(60).saturating_mul(1000));
            self.retry_at
                .set(retry.max(reset).min(current.saturating_add(86_400_000)));
        }
        Ok(())
    }
}

/// Transport decorator that enforces the per-slice call budget and rate-limit
/// backoff. The inner transport owns the actual I/O.
pub struct Budgeted<T> {
    budget: Rc<Budget>,
    inner: T,
}

impl<T> Budgeted<T> {
    pub fn new(budget: Rc<Budget>, inner: T) -> Self {
        Self { budget, inner }
    }
}

impl<T: Transport> Transport for Budgeted<T> {
    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
        // One coordinator work item per alarm, with room below the Free limit.
        if self.budget.exhausted() || request.follow_redirects {
            return Err(TransportError::new("GitHub slice budget exhausted"));
        }
        self.budget.admit();
        let response = self.inner.send(request).await?;
        self.budget.note(response.status, &response.headers)?;
        Ok(response)
    }
}

/// Supplies the GitHub API client and App ID for one slice.
///
/// Implementations own credential handling: they read the App ID, parse the
/// private key and mint nothing themselves. Everything after the client is
/// built is neutral and lives in [`connect`].
pub trait Connector {
    /// Runtime-specific failure while building the client.
    type Error;
    /// HTTP transport, for example the Cloudflare fetch budget.
    type Transport: Transport;
    /// RS256 signer, for example WebCrypto.
    type Signer: Signer;

    /// Builds the API client for this slice. Called once per slice.
    fn api(
        &self,
    ) -> impl std::future::Future<Output = Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error>>;

    /// GitHub App numeric ID, or `None` when it is missing or zero.
    fn app_id(&self) -> Option<u64>;

    /// Rate-limit retry instant recorded by this slice's transport.
    fn retry_at(&self) -> u64;
}

/// Why [`connect`] could not build a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectError {
    InvalidAppId,
    ApiUnavailable,
    InstallationTokenUnavailable,
    InvalidRepository,
    InvalidStoredConfig,
    BaseConfigurationUnavailable,
    SameRepoOnlyRequired,
}

impl ConnectError {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidAppId => "invalid App ID",
            Self::ApiUnavailable => "App signing unavailable",
            Self::InstallationTokenUnavailable => "installation token unavailable",
            Self::InvalidRepository => "invalid repository",
            Self::InvalidStoredConfig => "invalid stored configuration",
            Self::BaseConfigurationUnavailable => "base configuration unavailable",
            Self::SameRepoOnlyRequired => "same_repo_only must be true",
        }
    }
}

/// Builds the per-slice session and, on first discovery, the coordinator.
///
/// A stored coordinator keeps its own configuration; a fresh repository reads
/// the base branch head and `.github/mergespan.toml` at that exact commit.
pub async fn connect<C: Connector>(
    source: &C,
    snapshot: &Snapshot,
    time_ms: u64,
) -> Result<
    (
        QueueSession<C::Transport, C::Signer>,
        Auth,
        Option<Coordinator>,
    ),
    ConnectError,
> {
    let app_id = source.app_id().ok_or(ConnectError::InvalidAppId)?;
    let api = source
        .api()
        .await
        .map_err(|_| ConnectError::ApiUnavailable)?;
    let token = api
        .create_installation_token(
            app_id,
            snapshot.identity.installation,
            &CreateInstallationTokenRequest {
                repository_ids: Some(vec![snapshot.identity.id]),
                ..Default::default()
            },
            time_ms / 1000,
        )
        .await
        .map_err(|_| ConnectError::InstallationTokenUnavailable)?;
    let auth = Auth::InstallationToken(token.token);
    let (session, coordinator) = if let Some(state) = &snapshot.coordinator {
        let repo = Repo::from_full_name(&snapshot.identity.repo)
            .map_err(|_| ConnectError::InvalidRepository)?;
        let session = QueueSession::new(api, repo, app_id, state.config.clone())
            .map_err(|_| ConnectError::InvalidStoredConfig)?;
        (session, None)
    } else {
        let (session, base) =
            QueueSession::load(api, &snapshot.identity.repo, app_id, DEFAULT_BASE, &auth)
                .await
                .map_err(|_| ConnectError::BaseConfigurationUnavailable)?;
        let coordinator =
            Coordinator::new(&snapshot.identity.repo, base.config, Some(base.base_sha));
        (session, Some(coordinator))
    };
    if !session.config().same_repo_only {
        return Err(ConnectError::SameRepoOnlyRequired);
    }
    Ok((session, auth, coordinator))
}

/// Executes exactly one coordinator [`Work`] and maps it to a [`WorkResult`].
///
/// `intent_error` reports that the command's intent could not be persisted;
/// the command is then failed closed rather than sent. `checkpoint` is the
/// platform's durable squash checkpoint callback.
pub async fn execute<T: Transport, S: Signer>(
    session: &QueueSession<T, S>,
    auth: &Auth,
    coordinator: &mut Coordinator,
    work: &Work,
    intent_error: bool,
    checkpoint: impl AsyncFnMut(SquashCheckpoint, &SessionContext) -> bool,
) -> WorkResult {
    match &work.op {
        WorkOp::Command(command) => WorkResult::Command(
            session
                .log_command(auth, command, work.seq, async |session| {
                    if intent_error {
                        return Err("could not persist a valid command intent".into());
                    }
                    if let Action::CreateCandidate {
                        base_sha,
                        head_sha,
                        base_ref,
                        ..
                    } = &command.action
                    {
                        let read = session
                            .observe_pull_request_detailed(
                                auth,
                                command.pr,
                                work.seq,
                                HeadActor::Unknown,
                            )
                            .await;
                        match read {
                            Ok(read) if read.observation.number == command.pr => {
                                let pr = read.observation;
                                if let Some(time) = platform::now_ms() {
                                    coordinator.note_pull_request_info(
                                        time,
                                        pr.number,
                                        read.title,
                                        read.author,
                                    );
                                }
                                let config = session.config();
                                if pr.base_sha != *base_sha
                                    || pr.head_sha != *head_sha
                                    || pr.state != PrState::Open
                                    || pr.draft
                                    || pr.base_ref != *base_ref
                                    || !pr.has_label(&config.queue_label)
                                    || !pr
                                        .head_repo_full_name
                                        .eq_ignore_ascii_case(&session.repo().full_name())
                                    || !pr
                                        .base_repo_full_name
                                        .eq_ignore_ascii_case(&session.repo().full_name())
                                {
                                    return Ok(CommandExecution::Event(
                                        Event::PullRequestObserved(pr),
                                    ));
                                }
                                if session.load_config(auth, base_sha).await.is_ok_and(
                                    |new_config| {
                                        new_config != *config
                                            && new_config.same_repo_only
                                            && new_config.base == *base_ref
                                            && platform::now_ms().is_some_and(|time| {
                                                coordinator
                                                    .on_config(
                                                        time,
                                                        new_config,
                                                        Some(base_sha.clone()),
                                                    )
                                                    .is_ok()
                                            })
                                    },
                                ) {
                                    return Ok(CommandExecution::Settle(CommandOutcome::Failed {
                                        kind: FailureKind::Stale,
                                        message: "Baseline configuration changed".into(),
                                    }));
                                }
                            }
                            Err(QueueError::GitHub(error)) if error.is_not_found() => {
                                if let Some(pr) =
                                    coordinator.state().core.pull_requests.get(&command.pr)
                                {
                                    return Ok(CommandExecution::Event(
                                        Event::PullRequestObserved(
                                            mergespan_core::PullRequestObservation {
                                                number: command.pr,
                                                state: PrState::Closed,
                                                draft: pr.draft,
                                                base_ref: pr.base_ref.clone(),
                                                base_repo_full_name: pr.base_repo_full_name.clone(),
                                                head_repo_full_name: pr.head_repo_full_name.clone(),
                                                head_sha: pr.head_sha.clone(),
                                                base_sha: pr.base_sha.clone(),
                                                labels: BTreeSet::new(),
                                                head_actor: HeadActor::Unknown,
                                                seq: work.seq,
                                            },
                                        ),
                                    ));
                                }
                            }
                            _ => {
                                return Ok(CommandExecution::Retry(
                                    "Pre-build PR observation unavailable".into(),
                                ));
                            }
                        }
                    }
                    let outcome = session
                        .execute_dispatch(
                            auth,
                            command,
                            work.seq,
                            coordinator.session_mut(),
                            work.recovery,
                            checkpoint,
                        )
                        .await;
                    match outcome {
                        Ok(outcome) => Ok(outcome),
                        Err(QueueError::GitHub(_)) => Ok(CommandExecution::Retry(
                            "GitHub command could not be verified".into(),
                        )),
                        Err(_) if matches!(command.action, Action::MergePullRequest { .. }) => Ok(
                            CommandExecution::Retry("merge could not be verified".into()),
                        ),
                        Err(_) => Err("invalid command state".into()),
                    }
                })
                .await,
        ),
        WorkOp::Comment { comment_id } => WorkResult::Comment({
            match coordinator
                .state()
                .pending_comments
                .get(comment_id)
                .cloned()
            {
                None => Err("comment command is missing".to_string()),
                Some(pending) => {
                    let now = match platform::now_ms() {
                        Some(now) => now,
                        None => return WorkResult::Comment(Err("clock unavailable".into())),
                    };
                    let app = match coordinator.cached_app_identity(now) {
                        Some(app) => Some(app),
                        None => match session.app_identity().await {
                            Ok(app) => {
                                coordinator.remember_app_identity(now, app.clone());
                                Some(app)
                            }
                            Err(_) => None,
                        },
                    };
                    let Some(app) = app else {
                        return WorkResult::Comment(Err("GitHub App identity unavailable".into()));
                    };
                    if pending.command.login.eq_ignore_ascii_case(&app.login)
                        || !pending.command.mention.eq_ignore_ascii_case(&app.slug)
                    {
                        return WorkResult::Comment(Ok(crate::coordinator::CommentWork::Ignored));
                    }
                    let permission = match session
                        .comment_permission(auth, &pending.command.login, pending.command.user_id)
                        .await
                    {
                        Ok(permission) => permission,
                        Err(_) => {
                            return WorkResult::Comment(Ok(
                                crate::coordinator::CommentWork::PermissionUnavailable,
                            ));
                        }
                    };
                    if !permission {
                        return WorkResult::Comment(Ok(crate::coordinator::CommentWork::Read {
                            app,
                            permission,
                            pull: Box::new(PullRequestFetch::Gone),
                        }));
                    }
                    let pull = match session
                        .observe_pull_request_detailed(
                            auth,
                            pending.command.number,
                            work.seq,
                            HeadActor::Unknown,
                        )
                        .await
                    {
                        Ok(read) => {
                            coordinator.note_pull_request_info(
                                now,
                                pending.command.number,
                                read.title,
                                read.author,
                            );
                            PullRequestFetch::Found(read.observation)
                        }
                        Err(QueueError::GitHub(error)) if error.is_not_found() => {
                            PullRequestFetch::Gone
                        }
                        Err(_) => {
                            PullRequestFetch::Failed("comment pull request read failed".into())
                        }
                    };
                    Ok(crate::coordinator::CommentWork::Read {
                        app,
                        permission,
                        pull: Box::new(pull),
                    })
                }
            }
        }),
        WorkOp::ObservePullRequest { number } => WorkResult::PullRequest(
            match session
                .observe_pull_request_detailed(auth, *number, work.seq, HeadActor::Unknown)
                .await
            {
                Ok(read) if read.observation.number == *number => {
                    if let Some(time) = platform::now_ms() {
                        coordinator.note_pull_request_info(time, *number, read.title, read.author);
                    }
                    let observation = read.observation;
                    if matches!(work.key, crate::coordinator::WorkKey::Hint(_))
                        && coordinator.app_echo_candidate(&observation).is_some()
                    {
                        let now = platform::now_ms().unwrap_or(0);
                        let cached = coordinator.cached_app_identity(now);
                        let login = match cached {
                            Some(app) => Some(app.login),
                            None => match session.app_identity().await {
                                Ok(app) => {
                                    coordinator.remember_app_identity(now, app.clone());
                                    Some(app.login)
                                }
                                Err(_) => session.app_sender_login().await,
                            },
                        };
                        if let Some(sender) = login {
                            return WorkResult::PullRequest(PullRequestFetch::FoundFromApp(
                                observation,
                                sender,
                            ));
                        }
                    }
                    PullRequestFetch::Found(observation)
                }
                Err(QueueError::GitHub(error)) if error.is_not_found() => PullRequestFetch::Gone,
                _ => PullRequestFetch::Failed("PR observation unavailable".into()),
            },
        ),
        WorkOp::ObserveQueue => WorkResult::Queue({
            match session
                .observe_pull_requests_detailed(
                    auth,
                    Some(&session.config().queue_label),
                    work.seq,
                    HeadActor::Unknown,
                )
                .await
            {
                Ok(reads) => {
                    if let Some(time) = platform::now_ms() {
                        for read in &reads {
                            coordinator.note_pull_request_info(
                                time,
                                read.observation.number,
                                read.title.clone(),
                                read.author.clone(),
                            );
                        }
                    }
                    Ok(reads.into_iter().map(|read| read.observation).collect())
                }
                Err(_) => Err("queue observation unavailable".into()),
            }
        }),
    }
}
