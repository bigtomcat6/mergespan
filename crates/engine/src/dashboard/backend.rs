// SPDX-License-Identifier: AGPL-3.0-only
//! Backend boundary for dashboard data.
//!
//! Production adapters dispatch through the durable bridge; the test double
//! exercises auth, routing and permissions independently of persistence.

use std::future::Future;
use std::pin::Pin;

use super::gateway::{RepoGrant, RepoRef};
use super::http::RequestError;
use super::model::{DiagnosticsView, EventKind, EventView, RepoSummary, StateView, Status};
use super::policy::Permission;
use super::session::Session;
use super::setup::SetupContext;
use crate::stats::{StatsQuery, StatsView};

/// Query parameters for `GET .../events`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventQuery {
    pub kinds: Vec<EventKind>,
    pub cursor: Option<String>,
    pub limit: usize,
    pub q: Option<EventQueryNeedle>,
    pub source: Option<String>,
    pub result: Option<String>,
    pub actor: Option<String>,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
}

/// Search needle accepted by the events endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventQueryNeedle {
    PullRequest(u64),
    Sha(String),
}

/// One page of events.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EventPage {
    pub events: Vec<EventView>,
    pub next_cursor: Option<String>,
}

/// Panel mutations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelAction {
    Urgent { pr: u64 },
    Dequeue { pr: u64 },
    Reconcile,
    Resume { pr: u64 },
    Enqueue { pr: u64, urgent: bool },
    Pause { reason: String },
    Unpause,
    Freeze { reason: String },
    Unfreeze,
}

/// Successful mutation result. The `request_id` is the value supplied by the
/// caller and is echoed in the 202 response.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct ActionOutcome {
    pub request_id: String,
}

/// Everything task A's `Durable::panel` needs from the authenticated request.
///
/// `permission` is the freshly resolved collaborator level (never a cached
/// write decision). `acknowledged` is true only when the client submitted the
/// two resume checkboxes; the service validates the JSON body and passes the
/// value here so task A can apply `acknowledgment_required` atomically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionContext<'a> {
    pub actor: &'a str,
    pub request_id: &'a str,
    pub permission: Permission,
    pub acknowledged: bool,
}

/// Stable reason for a conflict.
///
/// These are cases where persisted state proves the requested operation cannot
/// proceed. [`Self::message`] is static so the public API never reflects
/// backend or GitHub details.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictReason {
    DraftPullRequest,
    PullRequestClosed,
    BaseMismatch,
    ForkNotSupported,
    /// A dashboard write arrived before the repository had any durable
    /// coordinator. Reconcile is the only action that may initialize it.
    NotInitialized,
}

impl ConflictReason {
    /// User-facing explanation rendered with the public `conflict` code.
    pub const fn message(self) -> &'static str {
        match self {
            Self::DraftPullRequest => "the pull request is a draft and cannot be queued",
            Self::PullRequestClosed => "the pull request is closed or merged and cannot be queued",
            Self::BaseMismatch => "the pull request targets a different base branch",
            Self::ForkNotSupported => "pull requests from forks are not supported",
            Self::NotInitialized => {
                "MergeSpan has not received any events for this repository yet. \
                 Try Reconcile first."
            }
        }
    }
}

/// Backend failures. The service maps these to HTTP statuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendError {
    /// The current state does not allow the requested action (for example
    /// resuming when the queue is not paused). Maps to 409.
    Conflict,
    /// The same 409 with a stable, user-facing admission reason. Every other
    /// genuine conflict stays the generic [`Self::Conflict`].
    ConflictWith(ConflictReason),
    /// A repository, pull request or snapshot was not found. Maps to 404.
    NotFound,
    /// The grant does not match the durable repository binding. Unlike an
    /// absent snapshot, this must not be converted to an idle or empty view.
    RepositoryMismatch,
    /// The current permission does not allow the action (a race after the
    /// service's fresh check). Maps to 403.
    Forbidden,
    /// The request was structurally invalid. Maps to 400.
    Invalid,
    /// The backend could not complete the request. Maps to 503.
    Unavailable,
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict => formatter.write_str("backend conflict"),
            Self::ConflictWith(reason) => formatter.write_str(reason.message()),
            Self::NotFound | Self::RepositoryMismatch => formatter.write_str("backend not found"),
            Self::Forbidden => formatter.write_str("backend forbidden"),
            Self::Invalid => formatter.write_str("backend invalid request"),
            Self::Unavailable => formatter.write_str("backend unavailable"),
        }
    }
}

impl std::error::Error for BackendError {}

/// Read and mutate model used by the dashboard service.
pub trait DashboardBackend: Send + Sync {
    /// Every method receives the verified [`RepoGrant`] rather than a bare
    /// slug. The numeric `repository_id` in the grant is the relay identity;
    /// implementations must never re-resolve a slug to a numeric id.
    fn state<'a>(
        &'a self,
        grant: &'a RepoGrant,
        session: &'a Session,
        now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<StateView, BackendError>> + Send + 'a>>;

    fn events<'a>(
        &'a self,
        grant: &'a RepoGrant,
        query: &'a EventQuery,
    ) -> Pin<Box<dyn Future<Output = Result<EventPage, BackendError>> + Send + 'a>>;

    fn pr_events<'a>(
        &'a self,
        grant: &'a RepoGrant,
        pr: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<EventView>, BackendError>> + Send + 'a>>;

    fn event_by_id<'a>(
        &'a self,
        grant: &'a RepoGrant,
        id: u64,
    ) -> Pin<Box<dyn Future<Output = Result<EventView, BackendError>> + Send + 'a>>;

    fn diagnostics<'a>(
        &'a self,
        grant: &'a RepoGrant,
        now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<DiagnosticsView, BackendError>> + Send + 'a>>;

    fn stats<'a>(
        &'a self,
        grant: &'a RepoGrant,
        query: &'a StatsQuery,
        now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<StatsView, BackendError>> + Send + 'a>>;

    /// Durable setup facts. Remote GitHub evidence is gathered separately by
    /// the gateway so this read stays inside the repository Durable Object.
    fn setup_context<'a>(
        &'a self,
        grant: &'a RepoGrant,
        now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<SetupContext, BackendError>> + Send + 'a>>;

    fn raw_state<'a>(
        &'a self,
        grant: &'a RepoGrant,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, BackendError>> + Send + 'a>>;

    fn action<'a>(
        &'a self,
        grant: &'a RepoGrant,
        action: PanelAction,
        context: ActionContext<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ActionOutcome, BackendError>> + Send + 'a>>;

    fn repositories<'a>(
        &'a self,
        session: &'a Session,
        grants: &'a [RepoGrant],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<RepoSummary>, BackendError>> + Send + 'a>>;
}

/// Test double for the dashboard's auth and routing tests.
pub mod stub {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    pub struct RecordedAction {
        pub repo: RepoRef,
        pub action: PanelAction,
        pub actor: String,
        pub request_id: String,
        pub permission: Permission,
        pub acknowledged: bool,
    }

    #[derive(Clone)]
    pub struct StubBackend {
        inner: Arc<Mutex<StubState>>,
    }

    #[derive(Clone)]
    pub struct StubState {
        pub state: StateView,
        pub paused: bool,
        pub events: Vec<EventView>,
        pub diagnostics: DiagnosticsView,
        pub raw_state: Option<String>,
        pub actions: Vec<RecordedAction>,
        pub missing: bool,
    }

    impl StubBackend {
        pub fn idle(permission: Permission) -> Self {
            Self::with_state(StateView::idle(permission), false)
        }

        pub fn paused(permission: Permission) -> Self {
            let mut state = StateView::idle(permission);
            state.status = Status::Paused;
            Self::with_state(state, true)
        }

        /// Simulate a repository whose durable snapshot does not exist yet.
        pub fn missing(permission: Permission) -> Self {
            let backend = Self::idle(permission);
            backend.inner.lock().unwrap().missing = true;
            backend
        }

        pub fn with_state(state: StateView, paused: bool) -> Self {
            Self {
                inner: Arc::new(Mutex::new(StubState {
                    state,
                    paused,
                    events: Vec::new(),
                    diagnostics: DiagnosticsView::default(),
                    raw_state: None,
                    actions: Vec::new(),
                    missing: false,
                })),
            }
        }

        pub fn with_events(self, events: Vec<EventView>) -> Self {
            {
                let mut state = self.inner.lock().unwrap();
                state.events = events;
            }
            self
        }

        pub fn with_raw_state(self, raw: Option<String>) -> Self {
            {
                let mut state = self.inner.lock().unwrap();
                state.raw_state = raw;
            }
            self
        }

        pub fn with_diagnostics(self, diagnostics: DiagnosticsView) -> Self {
            {
                let mut state = self.inner.lock().unwrap();
                state.diagnostics = diagnostics;
            }
            self
        }

        pub fn actions(&self) -> Vec<RecordedAction> {
            self.inner.lock().unwrap().actions.clone()
        }

        pub fn set_paused(&self, paused: bool) {
            let mut state = self.inner.lock().unwrap();
            state.paused = paused;
            state.state.status = if paused { Status::Paused } else { Status::Idle };
        }
    }

    impl DashboardBackend for StubBackend {
        fn state<'a>(
            &'a self,
            _grant: &'a RepoGrant,
            session: &'a Session,
            _now_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<StateView, BackendError>> + Send + 'a>> {
            Box::pin(async move {
                // Permission is overwritten by the service after the gateway
                // check; the stored placeholder is never rendered.
                let _ = session;
                let state = self.inner.lock().unwrap();
                if state.missing {
                    return Err(BackendError::NotFound);
                }
                Ok(state.state.clone())
            })
        }

        fn events<'a>(
            &'a self,
            _grant: &'a RepoGrant,
            query: &'a EventQuery,
        ) -> Pin<Box<dyn Future<Output = Result<EventPage, BackendError>> + Send + 'a>> {
            Box::pin(async move {
                let state = self.inner.lock().unwrap();
                if state.missing {
                    return Err(BackendError::NotFound);
                }
                let mut events = state.events.clone();
                if let Some(kind) = query.kinds.first() {
                    events.retain(|event| event.kind == *kind);
                }
                if let Some(source) = query.source.as_deref() {
                    let source = match source {
                        "system" => Some(crate::dashboard::model::EventSource::System),
                        "label" => Some(crate::dashboard::model::EventSource::Label),
                        "panel" => Some(crate::dashboard::model::EventSource::Panel),
                        "comment" => Some(crate::dashboard::model::EventSource::Comment),
                        _ => None,
                    };
                    if let Some(source) = source {
                        events.retain(|event| event.source == source);
                    }
                }
                if let Some(result) = query.result.as_deref() {
                    events.retain(|event| event.result.as_deref() == Some(result));
                }
                if let Some(actor) = query.actor.as_deref() {
                    events.retain(|event| event.actor.as_deref() == Some(actor));
                }
                Ok(EventPage {
                    events,
                    next_cursor: None,
                })
            })
        }

        fn pr_events<'a>(
            &'a self,
            _grant: &'a RepoGrant,
            pr: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<EventView>, BackendError>> + Send + 'a>>
        {
            Box::pin(async move {
                let state = self.inner.lock().unwrap();
                if state.missing {
                    return Err(BackendError::NotFound);
                }
                Ok(state
                    .events
                    .iter()
                    .filter(|event| event.pr == Some(pr))
                    .cloned()
                    .collect())
            })
        }

        fn event_by_id<'a>(
            &'a self,
            _grant: &'a RepoGrant,
            id: u64,
        ) -> Pin<Box<dyn Future<Output = Result<EventView, BackendError>> + Send + 'a>> {
            Box::pin(async move {
                let state = self.inner.lock().unwrap();
                if state.missing {
                    return Err(BackendError::NotFound);
                }
                state
                    .events
                    .iter()
                    .find(|event| event.id == id.to_string())
                    .cloned()
                    .ok_or(BackendError::NotFound)
            })
        }

        fn diagnostics<'a>(
            &'a self,
            _grant: &'a RepoGrant,
            _now_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<DiagnosticsView, BackendError>> + Send + 'a>>
        {
            Box::pin(async move {
                let state = self.inner.lock().unwrap();
                if state.missing {
                    return Err(BackendError::NotFound);
                }
                Ok(state.diagnostics.clone())
            })
        }

        fn stats<'a>(
            &'a self,
            _grant: &'a RepoGrant,
            _query: &'a StatsQuery,
            _now_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<StatsView, BackendError>> + Send + 'a>> {
            Box::pin(async move { Ok(crate::stats::empty(_query, _now_ms)) })
        }

        fn setup_context<'a>(
            &'a self,
            _grant: &'a RepoGrant,
            now_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<SetupContext, BackendError>> + Send + 'a>> {
            Box::pin(async move {
                let _ = now_ms;
                Ok(SetupContext::default())
            })
        }

        fn raw_state<'a>(
            &'a self,
            _grant: &'a RepoGrant,
        ) -> Pin<Box<dyn Future<Output = Result<Option<String>, BackendError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(self.inner.lock().unwrap().raw_state.clone()) })
        }

        fn action<'a>(
            &'a self,
            repo: &'a RepoGrant,
            action: PanelAction,
            context: ActionContext<'a>,
        ) -> Pin<Box<dyn Future<Output = Result<ActionOutcome, BackendError>> + Send + 'a>>
        {
            Box::pin(async move {
                let mut state = self.inner.lock().unwrap();
                match action {
                    PanelAction::Resume { .. } if !state.paused => {
                        return Err(BackendError::Conflict);
                    }
                    PanelAction::Resume { .. } => {
                        state.paused = false;
                        state.state.status = Status::Idle;
                    }
                    _ => {}
                }
                state.actions.push(RecordedAction {
                    repo: repo.repo.clone(),
                    action,
                    actor: context.actor.to_owned(),
                    request_id: context.request_id.to_owned(),
                    permission: context.permission,
                    acknowledged: context.acknowledged,
                });
                Ok(ActionOutcome {
                    request_id: context.request_id.to_owned(),
                })
            })
        }

        fn repositories<'a>(
            &'a self,
            _session: &'a Session,
            grants: &'a [RepoGrant],
        ) -> Pin<Box<dyn Future<Output = Result<Vec<RepoSummary>, BackendError>> + Send + 'a>>
        {
            Box::pin(async move {
                // The stub does not read engine state; it simply echoes each
                // grant with a placeholder base branch and idle status so the
                // frontend can render. Task A replaces this with real data.
                Ok(grants
                    .iter()
                    .map(|grant| RepoSummary {
                        owner: grant.repo.owner.clone(),
                        repo: grant.repo.repo.clone(),
                        base: "main".into(),
                        status: Status::Idle,
                        permission: grant.permission,
                    })
                    .collect())
            })
        }
    }
}

/// Re-export for convenience.
pub use stub::StubBackend;

/// Parse the statistics window. The window itself is clamped to the 90-day
/// retention floor by [`crate::stats::compute`]; a malformed value is a 400.
pub fn parse_stats_query(
    request: &super::http::Request,
    now_ms: u64,
) -> Result<StatsQuery, RequestError> {
    let until_ms = match request.query_param("until_ms")? {
        Some(value) if value.is_empty() => now_ms,
        Some(value) => value.parse().map_err(|_| RequestError::InvalidQuery)?,
        None => now_ms,
    };
    let effective_until = until_ms.min(now_ms);
    let since_ms = match request.query_param("since_ms")? {
        Some(value) if value.is_empty() => {
            effective_until.saturating_sub(crate::stats::DEFAULT_STATS_WINDOW_MS)
        }
        Some(value) => value.parse().map_err(|_| RequestError::InvalidQuery)?,
        None => effective_until.saturating_sub(crate::stats::DEFAULT_STATS_WINDOW_MS),
    };
    let priority = match request.query_param("priority")? {
        Some(value) if value.is_empty() => crate::stats::PriorityFilter::All,
        Some(value) => {
            crate::stats::PriorityFilter::parse(&value).ok_or(RequestError::InvalidQuery)?
        }
        None => crate::stats::PriorityFilter::All,
    };
    Ok(StatsQuery {
        since_ms,
        until_ms,
        priority,
    })
}

/// Helper for runtimes that need to parse query parameters. Kept here so the
/// engine remains the only place that knows the contract.
pub fn parse_event_query(request: &super::http::Request) -> Result<EventQuery, RequestError> {
    let mut kinds = Vec::new();
    if let Some(value) = request.query_param("kinds")? {
        for part in value.split(',').filter(|part| !part.is_empty()) {
            let kind = EventKind::parse(part).ok_or(RequestError::InvalidQuery)?;
            kinds.push(kind);
        }
    }
    let cursor = match request.query_param("cursor")? {
        Some(value) if value.is_empty() => None,
        Some(value)
            if value.len() <= 512
                && value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'=')
                }) =>
        {
            Some(value)
        }
        Some(_) => return Err(RequestError::InvalidQuery),
        None => None,
    };
    let limit = match request.query_param("limit")? {
        None => 50,
        Some(value) => {
            let parsed: usize = value.parse().map_err(|_| RequestError::InvalidQuery)?;
            if parsed == 0 || parsed > 100 {
                return Err(RequestError::InvalidQuery);
            }
            parsed
        }
    };
    let source = match request.query_param("source")? {
        Some(value) if value.is_empty() => None,
        Some(value) if matches!(value.as_str(), "system" | "label" | "panel" | "comment") => {
            Some(value)
        }
        Some(_) => return Err(RequestError::InvalidQuery),
        None => None,
    };
    let result = match request.query_param("result")? {
        Some(value) if value.is_empty() => None,
        Some(value)
            if value.len() <= 64
                && value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
                }) =>
        {
            Some(value)
        }
        Some(_) => return Err(RequestError::InvalidQuery),
        None => None,
    };
    let actor = match request.query_param("actor")? {
        Some(value) if value.is_empty() => None,
        Some(value) if value.len() <= 100 && !value.bytes().any(|byte| byte.is_ascii_control()) => {
            Some(value)
        }
        Some(_) => return Err(RequestError::InvalidQuery),
        None => None,
    };
    let since_ms = match request.query_param("since_ms")? {
        Some(value) if value.is_empty() => None,
        Some(value) => Some(value.parse().map_err(|_| RequestError::InvalidQuery)?),
        None => None,
    };
    let until_ms = match request.query_param("until_ms")? {
        Some(value) if value.is_empty() => None,
        Some(value) => Some(value.parse().map_err(|_| RequestError::InvalidQuery)?),
        None => None,
    };
    let q = match request.query_param("q")? {
        Some(value) if value.is_empty() => None,
        Some(value) => {
            if value.chars().all(|ch| ch.is_ascii_digit()) {
                let pr: u64 = value.parse().map_err(|_| RequestError::InvalidQuery)?;
                if pr == 0 {
                    return Err(RequestError::InvalidQuery);
                }
                Some(EventQueryNeedle::PullRequest(pr))
            } else if (7..=crate::queue_api::MAX_COMMIT_SHA_LEN).contains(&value.len())
                && value.chars().all(|ch| ch.is_ascii_hexdigit())
            {
                Some(EventQueryNeedle::Sha(value.to_ascii_lowercase()))
            } else {
                return Err(RequestError::InvalidQuery);
            }
        }
        None => None,
    };
    Ok(EventQuery {
        kinds,
        cursor,
        limit,
        q,
        source,
        result,
        actor,
        since_ms,
        until_ms,
    })
}
