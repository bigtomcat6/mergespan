// SPDX-License-Identifier: AGPL-3.0-only
//! Worker -> repository Durable Object dashboard protocol.
//!
//! The public Worker authenticates the browser session and resolves the
//! GitHub collaborator permission before it signs one of these requests with
//! the dashboard-only relay key. The Durable Object verifies the signature
//! and re-checks that the claimed permission covers the operation, then
//! answers with the section-3 JSON or a backend status.
//!
//! This is intentionally an internal, versioned contract owned by task C.
//! The DO dispatches to the shared durable read/action API.

use mergespan_engine::dashboard::backend::{
    BackendError, ConflictReason, EventQuery, EventQueryNeedle, PanelAction,
};
use mergespan_engine::dashboard::gateway::RepoGrant;
use mergespan_engine::dashboard::model::EventKind;
use mergespan_engine::dashboard::policy::Permission;
use serde::{Deserialize, Serialize};

/// Wire protocol version. The DO rejects anything else.
pub const PROTOCOL_VERSION: u8 = 1;

/// One authenticated dashboard operation sent to a repository DO.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardRequest {
    pub version: u8,
    /// Signed numeric GitHub user id from the verified grant.
    pub user_id: u64,
    /// Installation that owns the repository, from the exact grant.
    pub installation_id: u64,
    /// Numeric GitHub repository id, which is also the DO object name.
    pub repository_id: u64,
    pub owner: String,
    pub repo: String,
    /// Resolved collaborator permission. The DO enforces at least the
    /// operation's minimum even though the Worker already checked it.
    pub permission: Permission,
    /// Display-only login for the current request (state/actions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub operation: DashboardOperation,
}

impl DashboardRequest {
    /// The constructor mirrors the coherent grant fields one-for-one; all
    /// production callers use [`Self::for_grant`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        user_id: u64,
        installation_id: u64,
        repository_id: u64,
        owner: impl Into<String>,
        repo: impl Into<String>,
        permission: Permission,
        actor: Option<String>,
        operation: DashboardOperation,
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            user_id,
            installation_id,
            repository_id,
            owner: owner.into(),
            repo: repo.into(),
            permission,
            actor,
            operation,
        }
    }

    /// Build the relay request from one verified grant.
    ///
    /// The numeric repository id and canonical owner/repo come from the same
    /// GitHub grant; no slug lookup or cache is involved.
    pub fn for_grant(
        grant: &RepoGrant,
        actor: Option<String>,
        operation: DashboardOperation,
    ) -> Self {
        Self::new(
            grant.user_id,
            grant.installation_id,
            grant.repository_id,
            grant.repo.owner.clone(),
            grant.repo.repo.clone(),
            grant.permission,
            actor,
            operation,
        )
    }
}

/// Operation selected by the engine service's backend call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DashboardOperation {
    Summary {
        now_ms: u64,
    },
    State {
        now_ms: u64,
    },
    Events {
        query: WireEventQuery,
    },
    PrEvents {
        pr: u64,
    },
    EventById {
        id: u64,
    },
    Diagnostics {
        now_ms: u64,
    },
    Stats {
        since_ms: u64,
        until_ms: u64,
        priority: String,
    },
    Setup {
        now_ms: u64,
    },
    RawState,
    Action {
        action: WireAction,
        request_id: String,
        actor: String,
        acknowledged: bool,
    },
}

impl DashboardOperation {
    /// Minimum permission the DO will enforce for this operation.
    pub fn required_permission(&self) -> Permission {
        match self {
            Self::Summary { .. }
            | Self::State { .. }
            | Self::Events { .. }
            | Self::PrEvents { .. }
            | Self::EventById { .. }
            | Self::Diagnostics { .. }
            | Self::Stats { .. }
            | Self::Setup { .. } => Permission::Read,
            Self::RawState => Permission::Write,
            Self::Action { action, .. } => action.required_permission(),
        }
    }
}

/// Serializable form of [`EventQuery`]; `q` is the original search text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireEventQuery {
    pub kinds: Vec<EventKind>,
    pub cursor: Option<String>,
    pub limit: usize,
    pub q: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub since_ms: Option<u64>,
    #[serde(default)]
    pub until_ms: Option<u64>,
}

impl WireEventQuery {
    pub fn from_query(query: &EventQuery) -> Self {
        Self {
            kinds: query.kinds.clone(),
            cursor: query.cursor.clone(),
            limit: query.limit,
            q: query.q.as_ref().map(search_text),
            source: query.source.clone(),
            result: query.result.clone(),
            actor: query.actor.clone(),
            since_ms: query.since_ms,
            until_ms: query.until_ms,
        }
    }

    /// Rebuild the engine query. Invalid search text is a 400 at the DO; the
    /// Worker's parser already rejected it once.
    pub fn into_query(self) -> Option<EventQuery> {
        let q = match self.q {
            Some(value) if !value.is_empty() => Some(parse_search(&value)?),
            _ => None,
        };
        Some(EventQuery {
            kinds: self.kinds,
            cursor: self.cursor,
            limit: self.limit,
            q,
            source: self.source,
            result: self.result,
            actor: self.actor,
            since_ms: self.since_ms,
            until_ms: self.until_ms,
        })
    }
}

fn search_text(needle: &EventQueryNeedle) -> String {
    match needle {
        EventQueryNeedle::PullRequest(pr) => pr.to_string(),
        EventQueryNeedle::Sha(sha) => sha.clone(),
    }
}

fn parse_search(value: &str) -> Option<EventQueryNeedle> {
    if value.chars().all(|ch| ch.is_ascii_digit()) {
        let pr: u64 = value.parse().ok()?;
        return (pr != 0).then_some(EventQueryNeedle::PullRequest(pr));
    }
    if (7..=mergespan_engine::queue_api::MAX_COMMIT_SHA_LEN).contains(&value.len())
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Some(EventQueryNeedle::Sha(value.to_ascii_lowercase()));
    }
    None
}

/// Serializable form of [`PanelAction`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WireAction {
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

impl WireAction {
    pub fn from_action(action: &PanelAction) -> Self {
        match action {
            PanelAction::Urgent { pr } => Self::Urgent { pr: *pr },
            PanelAction::Dequeue { pr } => Self::Dequeue { pr: *pr },
            PanelAction::Reconcile => Self::Reconcile,
            PanelAction::Resume { pr } => Self::Resume { pr: *pr },
            PanelAction::Enqueue { pr, urgent } => Self::Enqueue {
                pr: *pr,
                urgent: *urgent,
            },
            PanelAction::Pause { reason } => Self::Pause {
                reason: reason.clone(),
            },
            PanelAction::Unpause => Self::Unpause,
            PanelAction::Freeze { reason } => Self::Freeze {
                reason: reason.clone(),
            },
            PanelAction::Unfreeze => Self::Unfreeze,
        }
    }

    pub fn into_action(self) -> PanelAction {
        match self {
            Self::Urgent { pr } => PanelAction::Urgent { pr },
            Self::Dequeue { pr } => PanelAction::Dequeue { pr },
            Self::Reconcile => PanelAction::Reconcile,
            Self::Resume { pr } => PanelAction::Resume { pr },
            Self::Enqueue { pr, urgent } => PanelAction::Enqueue { pr, urgent },
            Self::Pause { reason } => PanelAction::Pause { reason },
            Self::Unpause => PanelAction::Unpause,
            Self::Freeze { reason } => PanelAction::Freeze { reason },
            Self::Unfreeze => PanelAction::Unfreeze,
        }
    }

    pub fn required_permission(&self) -> Permission {
        match self {
            Self::Urgent { .. }
            | Self::Dequeue { .. }
            | Self::Reconcile
            | Self::Enqueue { .. }
            | Self::Pause { .. }
            | Self::Unpause
            | Self::Freeze { .. }
            | Self::Unfreeze => Permission::Write,
            Self::Resume { .. } => Permission::Admin,
        }
    }
}

/// 202 body returned by the DO after an accepted panel action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResponse {
    pub request_id: String,
}

/// Internal DO -> Worker failure body.
///
/// The Worker never forwards this body. It rebuilds the typed
/// [`BackendError`] from the status (and, for a 409, the optional reason) and
/// the shared dashboard service renders the public error. An older DO omits
/// `reason`, so an upgraded Worker still answers the generic conflict. An
/// older Worker ignores it, so a new DO is safe during rollout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardError {
    pub error: String,
    /// Present only for the typed conflicts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ConflictReason>,
}

impl DashboardError {
    /// Status and body for one backend failure.
    pub fn from_backend(error: BackendError) -> (u16, Self) {
        let (status, code, reason) = match error {
            BackendError::Conflict => (409, "conflict", None),
            BackendError::ConflictWith(reason) => (409, "conflict", Some(reason)),
            BackendError::NotFound => (404, "not_found", None),
            BackendError::RepositoryMismatch => (404, "repository_mismatch", None),
            BackendError::Forbidden => (403, "forbidden", None),
            BackendError::Invalid => (400, "invalid_request", None),
            BackendError::Unavailable => (503, "unavailable", None),
        };
        (
            status,
            Self {
                error: code.into(),
                reason,
            },
        )
    }

    /// Rebuild a failure from a non-2xx DO response.
    ///
    /// A missing, unknown or malformed reason on a 409 stays the generic
    /// conflict, never a broader error.
    pub fn decode(status: u16, body: &[u8]) -> BackendError {
        match status {
            409 => serde_json::from_slice::<Self>(body)
                .ok()
                .and_then(|error| error.reason)
                .map(BackendError::ConflictWith)
                .unwrap_or(BackendError::Conflict),
            400 => BackendError::Invalid,
            403 => BackendError::Forbidden,
            404 => match serde_json::from_slice::<Self>(body) {
                Ok(error) if error.error == "repository_mismatch" => {
                    BackendError::RepositoryMismatch
                }
                _ => BackendError::NotFound,
            },
            _ => BackendError::Unavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(request: &DashboardRequest) {
        let json = serde_json::to_vec(request).unwrap();
        let decoded: DashboardRequest = serde_json::from_slice(&json).unwrap();
        assert_eq!(&decoded, request);
    }

    #[test]
    fn request_round_trips_for_every_operation() {
        let base = |operation| {
            DashboardRequest::new(
                7,
                11,
                42,
                "acme",
                "demo",
                Permission::Write,
                Some("alice".into()),
                operation,
            )
        };
        round_trip(&base(DashboardOperation::State { now_ms: 1 }));
        round_trip(&base(DashboardOperation::Events {
            query: WireEventQuery {
                kinds: vec![EventKind::Enqueued, EventKind::Merged],
                cursor: Some("7".into()),
                limit: 50,
                q: Some("127".into()),
                source: Some("label".into()),
                result: Some("merged".into()),
                actor: Some("alice".into()),
                since_ms: Some(1),
                until_ms: Some(2),
            },
        }));
        round_trip(&base(DashboardOperation::PrEvents { pr: 127 }));
        round_trip(&base(DashboardOperation::EventById { id: 44 }));
        round_trip(&base(DashboardOperation::Diagnostics { now_ms: 2 }));
        round_trip(&base(DashboardOperation::Stats {
            since_ms: 1,
            until_ms: 2,
            priority: "all".into(),
        }));
        round_trip(&base(DashboardOperation::Setup { now_ms: 3 }));
        round_trip(&base(DashboardOperation::RawState));
        round_trip(&base(DashboardOperation::Action {
            action: WireAction::Urgent { pr: 127 },
            request_id: "req-1".into(),
            actor: "alice".into(),
            acknowledged: false,
        }));
    }

    #[test]
    fn operation_minimum_permission_is_monotonic() {
        assert_eq!(
            DashboardOperation::State { now_ms: 0 }.required_permission(),
            Permission::Read
        );
        assert_eq!(
            DashboardOperation::RawState.required_permission(),
            Permission::Write
        );
        assert_eq!(
            DashboardOperation::Action {
                action: WireAction::Reconcile,
                request_id: "r".into(),
                actor: "a".into(),
                acknowledged: false,
            }
            .required_permission(),
            Permission::Write
        );
        assert_eq!(
            DashboardOperation::Action {
                action: WireAction::Resume { pr: 1 },
                request_id: "r".into(),
                actor: "a".into(),
                acknowledged: true,
            }
            .required_permission(),
            Permission::Admin
        );
    }

    #[test]
    fn relay_uses_the_verified_grant_numeric_id_and_canonical_names() {
        let grant = RepoGrant {
            user_id: 7,
            installation_id: 11,
            repository_id: 42,
            repo: mergespan_engine::dashboard::gateway::RepoRef::new("acme", "renamed.repository"),
            permission: Permission::Write,
        };
        let request =
            DashboardRequest::for_grant(&grant, Some("alice".into()), DashboardOperation::RawState);
        assert_eq!(request.user_id, 7);
        assert_eq!(request.installation_id, 11);
        assert_eq!(request.repository_id, 42);
        assert_eq!(request.owner, "acme");
        assert_eq!(request.repo, "renamed.repository");
        assert_eq!(request.permission, Permission::Write);
    }

    #[test]
    fn event_search_text_rebuilds_pr_or_sha() {
        let query = EventQuery {
            kinds: vec![EventKind::Enqueued],
            cursor: None,
            limit: 50,
            q: Some(EventQueryNeedle::PullRequest(127)),
            source: None,
            result: None,
            actor: None,
            since_ms: None,
            until_ms: None,
        };
        let wire = WireEventQuery::from_query(&query);
        assert_eq!(wire.q.as_deref(), Some("127"));
        assert_eq!(wire.clone().into_query().unwrap().q, query.q);

        let mut sha = query.clone();
        sha.q = Some(EventQueryNeedle::Sha("abcdef0".into()));
        let wire = WireEventQuery::from_query(&sha);
        assert_eq!(wire.into_query().unwrap().q, sha.q);

        // A full SHA-256 commit ID (64 hex) is a valid search; longer is not.
        let mut sha256 = query.clone();
        sha256.q = Some(EventQueryNeedle::Sha("d".repeat(64)));
        let wire = WireEventQuery::from_query(&sha256);
        assert_eq!(wire.into_query().unwrap().q, sha256.q);
        let mut too_long = WireEventQuery::from_query(&query);
        too_long.q = Some("e".repeat(65));
        assert!(too_long.into_query().is_none());

        let invalid = WireEventQuery {
            kinds: Vec::new(),
            cursor: None,
            limit: 50,
            q: Some("not a sha!".into()),
            source: None,
            result: None,
            actor: None,
            since_ms: None,
            until_ms: None,
        };
        assert!(invalid.into_query().is_none());
    }

    #[test]
    fn repository_mismatch_stays_distinct_from_a_missing_snapshot_through_the_relay() {
        let (status, error) = DashboardError::from_backend(BackendError::RepositoryMismatch);
        assert_eq!(status, 404);
        let body = serde_json::to_vec(&error).unwrap();
        assert_eq!(
            DashboardError::decode(status, &body),
            BackendError::RepositoryMismatch
        );
        assert_eq!(
            DashboardError::decode(404, br#"{"error":"not_found"}"#),
            BackendError::NotFound
        );
    }

    #[test]
    fn typed_admission_conflicts_survive_the_do_relay() {
        let cases = [
            (ConflictReason::DraftPullRequest, "draft_pull_request"),
            (ConflictReason::PullRequestClosed, "pull_request_closed"),
            (ConflictReason::BaseMismatch, "base_mismatch"),
            (ConflictReason::ForkNotSupported, "fork_not_supported"),
            (ConflictReason::NotInitialized, "not_initialized"),
        ];
        for (reason, wire) in cases {
            let (status, error) = DashboardError::from_backend(BackendError::ConflictWith(reason));
            assert_eq!(status, 409);
            let body = serde_json::to_vec(&error).unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["reason"],
                serde_json::json!(wire)
            );
            assert_eq!(
                DashboardError::decode(status, &body),
                BackendError::ConflictWith(reason)
            );
        }

        let (status, error) = DashboardError::from_backend(BackendError::Conflict);
        assert_eq!(status, 409);
        let body = serde_json::to_vec(&error).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["reason"],
            serde_json::Value::Null
        );
        assert_eq!(
            DashboardError::decode(status, &body),
            BackendError::Conflict
        );

        // A Worker upgraded before its DO (or a malformed reply) keeps the
        // existing generic conflict rather than losing the status.
        assert_eq!(
            DashboardError::decode(409, br#"{"error":"conflict"}"#),
            BackendError::Conflict
        );
        assert_eq!(
            DashboardError::decode(409, b"not json"),
            BackendError::Conflict
        );
        assert_eq!(
            DashboardError::decode(409, br#"{"error":"conflict","reason":"unknown"}"#),
            BackendError::Conflict
        );
    }

    #[test]
    fn versions_are_explicit_and_stable() {
        assert_eq!(PROTOCOL_VERSION, 1);
        let request = DashboardRequest::new(
            7,
            11,
            42,
            "acme",
            "demo",
            Permission::Read,
            None,
            DashboardOperation::RawState,
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap()["version"],
            serde_json::json!(1)
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap()["repository_id"],
            serde_json::json!(42)
        );
    }
}
