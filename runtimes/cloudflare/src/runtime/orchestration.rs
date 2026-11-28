//! Single alarm driver for the coordinator's durable outbox.
use std::cell::Cell;
use std::collections::BTreeSet;

use mergespan_core::{
    config::DEFAULT_BASE, Action, CommandOutcome, Event, FailureKind, HeadActor, PrState,
};
use mergespan_github::api::{GitHubApi, Method, Transport, TransportRequest, TransportResponse};
use mergespan_github::auth::{Auth, Signer};
use mergespan_github::error::{SignerError, TransportError};
use mergespan_github::model::{CreateInstallationTokenRequest, Repo};
use serde::{Deserialize, Serialize};
use worker::{Env, Error, Result};

use crate::config::{GITHUB_APP_ID, GITHUB_APP_PRIVATE_KEY};
use crate::coordinator::{
    Coordinator, CoordinatorState, PullRequestFetch, Signal, WebhookHint, Work, WorkOp, WorkResult,
};
use crate::crypto::RsaSigner;
use crate::hint::HintEnvelope;
use crate::http::{github_once, HttpMethod, HttpRequest};
use crate::queue_api::{
    CommandExecution, QueueError, QueueSession, SessionContext, SquashCheckpoint,
};

pub fn now() -> Result<u64> {
    let value = js_sys::Date::now();
    if !(0.0..=8_640_000_000_000_000.0).contains(&value) {
        return Err(unavailable("clock unavailable"));
    }
    Ok(value as u64)
}

pub fn unavailable(message: &str) -> Error {
    Error::RustError(message.into())
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    id: u64,
    installation: u64,
    repo: String,
}

impl Identity {
    pub fn from_hint(hint: &HintEnvelope) -> Result<Self> {
        let repo = Repo::new(&hint.repository_owner, &hint.repository_name)
            .map_err(|_| unavailable("invalid repository"))?;
        if hint.repository_id == 0 || hint.installation_id == 0 {
            return Err(unavailable("invalid identity"));
        }
        Ok(Self {
            id: hint.repository_id,
            installation: hint.installation_id,
            repo: repo.full_name().to_ascii_lowercase(),
        })
    }
}

#[derive(Serialize, Deserialize)]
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

    pub fn apply_signals(&mut self, coordinator: &mut Coordinator, now: u64) {
        for signal in std::mem::take(&mut self.pending) {
            coordinator.on_webhook_hint(
                now,
                match signal {
                    Signal::Pull(number) => WebhookHint::PullRequest { number },
                    Signal::Checks(head_sha) => WebhookHint::Checks { head_sha },
                    Signal::Reconcile => WebhookHint::Reconcile,
                },
            );
        }
    }

    pub fn delay(&mut self, now: u64, retry_at: u64) {
        self.failures = self.failures.saturating_add(1);
        let seconds = (10_u64 << self.failures.saturating_sub(1).min(6)).min(300);
        self.retry_at = retry_at.max(now.saturating_add(seconds * 1000));
    }
}

#[derive(Default)]
pub struct Budget {
    calls: Cell<u8>,
    pub retry_at: Cell<u64>,
}

impl Transport for &Budget {
    async fn send(
        &self,
        request: TransportRequest,
    ) -> std::result::Result<TransportResponse, TransportError> {
        // One coordinator work item per alarm, with room below the Free limit.
        if self.calls.get() >= 45 || self.retry_at.get() != 0 || request.follow_redirects {
            return Err(TransportError::new("GitHub slice budget exhausted"));
        }
        self.calls.set(self.calls.get() + 1);
        let response = github_once(&HttpRequest {
            method: match request.method {
                Method::Get => HttpMethod::Get,
                Method::Post => HttpMethod::Post,
                Method::Put => HttpMethod::Put,
                Method::Patch => HttpMethod::Patch,
                Method::Delete => HttpMethod::Delete,
            },
            url: request.url,
            headers: request.headers,
            body: request.body,
        })
        .await
        .map_err(|_| TransportError::new("GitHub transport failed"))?;
        let retry_after = response
            .header("retry-after")
            .and_then(|v| v.parse::<u64>().ok());
        let remaining = response.header("x-ratelimit-remaining");
        if response.status == 429
            || (response.status == 403 && (retry_after.is_some() || remaining == Some("0")))
        {
            let current = now().map_err(|_| TransportError::new("clock unavailable"))?;
            let reset = response
                .header("x-ratelimit-reset")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
                .saturating_mul(1000);
            let retry = current.saturating_add(retry_after.unwrap_or(60).saturating_mul(1000));
            self.retry_at
                .set(retry.max(reset).min(current.saturating_add(86_400_000)));
        }
        Ok(TransportResponse {
            status: response.status,
            headers: response.headers,
            body: response.body,
        })
    }
}

impl Signer for RsaSigner {
    async fn sign_rs256(&self, message: &[u8]) -> std::result::Result<Vec<u8>, SignerError> {
        self.sign_sha256(message)
            .await
            .map_err(|_| SignerError::new("WebCrypto signing failed"))
    }
}

pub type Session<'a> = QueueSession<&'a Budget, RsaSigner>;

pub async fn connect<'a>(
    env: &Env,
    snapshot: &Snapshot,
    budget: &'a Budget,
    time: u64,
) -> Result<(Session<'a>, Auth, Option<Coordinator>)> {
    let app_id = env
        .var(GITHUB_APP_ID)
        .or_else(|_| env.secret(GITHUB_APP_ID))?
        .to_string()
        .parse::<u64>()
        .ok()
        .filter(|id| *id != 0)
        .ok_or_else(|| unavailable("invalid App ID"))?;
    let signer = RsaSigner::from_github_pem(&env.secret(GITHUB_APP_PRIVATE_KEY)?.to_string())
        .await
        .map_err(|_| unavailable("App signing unavailable"))?;
    let api = GitHubApi::new(budget, signer);
    let token = api
        .create_installation_token(
            app_id,
            snapshot.identity.installation,
            &CreateInstallationTokenRequest {
                repository_ids: Some(vec![snapshot.identity.id]),
                ..Default::default()
            },
            time / 1000,
        )
        .await
        .map_err(|_| unavailable("installation token unavailable"))?;
    let auth = Auth::InstallationToken(token.token);
    let (session, coordinator) = if let Some(state) = &snapshot.coordinator {
        let repo = Repo::from_full_name(&snapshot.identity.repo)
            .map_err(|_| unavailable("invalid repository"))?;
        let session = QueueSession::new(api, repo, app_id, state.config.clone())
            .map_err(|_| unavailable("invalid stored configuration"))?;
        (session, None)
    } else {
        let (session, base) =
            QueueSession::load(api, &snapshot.identity.repo, app_id, DEFAULT_BASE, &auth)
                .await
                .map_err(|_| unavailable("base configuration unavailable"))?;
        let coordinator =
            Coordinator::new(&snapshot.identity.repo, base.config, Some(base.base_sha));
        (session, Some(coordinator))
    };
    if !session.config().same_repo_only {
        return Err(unavailable("same_repo_only must be true"));
    }
    Ok((session, auth, coordinator))
}

pub async fn execute(
    session: &Session<'_>,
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
                            .observe_pull_request(auth, command.pr, work.seq, HeadActor::Unknown)
                            .await;
                        match read {
                            Ok(pr) if pr.number == command.pr => {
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
                                            && now().is_ok_and(|time| {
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
        WorkOp::ObservePullRequest { number } => WorkResult::PullRequest(
            match session
                .observe_pull_request(auth, *number, work.seq, HeadActor::Unknown)
                .await
            {
                Ok(observation) if observation.number == *number => {
                    PullRequestFetch::Found(observation)
                }
                Err(QueueError::GitHub(error)) if error.is_not_found() => PullRequestFetch::Gone,
                _ => PullRequestFetch::Failed("PR observation unavailable".into()),
            },
        ),
        WorkOp::ObserveQueue => WorkResult::Queue(
            session
                .observe_queue(auth, work.seq, HeadActor::Unknown)
                .await
                .map_err(|_| "queue observation unavailable".into()),
        ),
    }
}
