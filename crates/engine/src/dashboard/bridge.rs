// SPDX-License-Identifier: AGPL-3.0-only
//! Runtime-neutral bridge from the dashboard service to task A's durable API.
//!
//! Both runtimes own one engine [`Durable`] per numeric repository. They send
//! the requested operation here instead of re-implementing the read model or
//! panel semantics in an adapter:
//!
//! * reads call the sync read-model/event helpers and serialize task A's
//!   canonical JSON;
//! * actions call [`Durable::panel`], so a replayed request id returns the
//!   original acceptance without enqueueing a second command or event;
//! * rejections become [`BackendError`], the status the service already maps.
//!
//! The bridge never takes an extra Durable Object hop: in Cloudflare it runs
//! inside the repository DO; in native it runs inside the repository actor.

use serde_json::Value;

use crate::durable::{Alarm, Durable};
use crate::events::EventQuery as EngineEventQuery;
use crate::panel::{PanelAction, PanelOutcome, PanelRejection, PanelRequest, Permission};
use crate::store::SqlExecutor;

use super::backend::{BackendError, EventQueryNeedle, PanelAction as WireAction};
use super::gateway::RepoRef;
use super::model::{
    DiagnosticsView as WireDiagnosticsView, EventKind as WireEventKind, RepoSummary,
    StateView as WireStateView, Status,
};

/// One dashboard operation as the service requested it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DashboardOperation {
    Summary {
        repo: RepoRef,
        permission: Permission,
        now_ms: u64,
    },
    State {
        permission: Permission,
        now_ms: u64,
    },
    Events {
        query: super::backend::EventQuery,
    },
    PrEvents {
        pr: u64,
    },
    Diagnostics {
        permission: Permission,
        now_ms: u64,
    },
    RawState,
    Action {
        action: PanelAction,
        pr: Option<u64>,
        actor: String,
        request_id: String,
        permission: Permission,
        acknowledged: bool,
        now_ms: u64,
    },
}

impl DashboardOperation {
    /// Convert the runtime wire action plus its target PR into task A's
    /// PR-less action.
    pub fn action(
        action: WireAction,
        actor: String,
        request_id: String,
        permission: Permission,
        acknowledged: bool,
        now_ms: u64,
    ) -> Self {
        let (action, pr) = match action {
            WireAction::Urgent { pr } => (PanelAction::Urgent, Some(pr)),
            WireAction::Dequeue { pr } => (PanelAction::Dequeue, Some(pr)),
            WireAction::Reconcile => (PanelAction::Reconcile, None),
            WireAction::Resume { pr } => (PanelAction::Resume, Some(pr)),
            WireAction::Enqueue { pr, urgent } => (PanelAction::Enqueue { urgent }, Some(pr)),
            WireAction::Pause { reason } => (PanelAction::Pause { reason }, None),
            WireAction::Unpause => (PanelAction::Unpause, None),
            WireAction::Freeze { reason } => (PanelAction::Freeze { reason }, None),
            WireAction::Unfreeze => (PanelAction::Unfreeze, None),
        };
        Self::Action {
            action,
            pr,
            actor,
            request_id,
            permission,
            acknowledged,
            now_ms,
        }
    }
}

pub fn idle_summary(repo: RepoRef, permission: super::Permission) -> RepoSummary {
    RepoSummary {
        owner: repo.owner,
        repo: repo.repo,
        base: "main".into(),
        status: Status::Idle,
        permission,
    }
}

/// Execute one dashboard operation against task A's durable driver.
pub async fn dispatch<B, G, A>(
    durable: &Durable<'_, B, G, A>,
    operation: DashboardOperation,
) -> Result<Value, BackendError>
where
    B: SqlExecutor,
    G: crate::durable::Exclusive,
    A: Alarm<Error = <G as crate::durable::Exclusive>::Error>,
{
    let unavailable = |_| BackendError::Unavailable;
    match operation {
        DashboardOperation::Summary {
            repo,
            permission,
            now_ms,
        } => {
            let mut summary = idle_summary(repo, permission.into());
            let snapshot = durable.load().map_err(|_| BackendError::Unavailable)?;
            if let Some(state) = snapshot.and_then(|(_, snapshot)| snapshot.coordinator) {
                summary.base = state.config.base.clone();
                summary.status =
                    match crate::read_model::state_view(&state, permission, now_ms).status {
                        crate::read_model::Status::Idle => Status::Idle,
                        crate::read_model::Status::Running => Status::Running,
                        crate::read_model::Status::Paused => Status::Paused,
                    };
            }
            serde_json::to_value(summary).map_err(unavailable)
        }
        DashboardOperation::State { permission, now_ms } => {
            match durable.state_view(permission, now_ms) {
                Ok(Some(view)) => serde_json::to_value(view).map_err(unavailable),
                Ok(None) => serde_json::to_value(WireStateView::idle(permission.into()))
                    .map_err(unavailable),
                Err(_) => Err(BackendError::Unavailable),
            }
        }
        DashboardOperation::Events { query } => {
            let query = task_a_query(query);
            match durable.events(&query) {
                Ok(page) => serde_json::to_value(page).map_err(unavailable),
                Err(_) => Err(BackendError::Unavailable),
            }
        }
        DashboardOperation::PrEvents { pr } => match durable.pr_timeline(pr) {
            Ok(events) => serde_json::to_value(events).map_err(unavailable),
            Err(_) => Err(BackendError::Unavailable),
        },
        DashboardOperation::Diagnostics { permission, now_ms } => {
            match durable.diagnostics(permission, now_ms) {
                Ok(Some(view)) => serde_json::to_value(view).map_err(unavailable),
                Ok(None) => {
                    serde_json::to_value(WireDiagnosticsView::default()).map_err(unavailable)
                }
                Err(_) => Err(BackendError::Unavailable),
            }
        }
        DashboardOperation::RawState => match durable.store.load_state() {
            Ok(Some(record)) => Ok(Value::String(record.state_json)),
            Ok(None) => Ok(Value::Null),
            Err(_) => Err(BackendError::Unavailable),
        },
        DashboardOperation::Action {
            action,
            pr,
            actor,
            request_id,
            permission,
            acknowledged,
            now_ms,
        } => {
            let request = PanelRequest {
                request_id,
                action,
                pr,
                actor,
                permission,
                acknowledged,
            };
            match durable.panel(now_ms, request).await {
                Ok(PanelOutcome::Accepted(accepted)) => {
                    Ok(serde_json::json!({ "request_id": accepted.request_id }))
                }
                Ok(PanelOutcome::Rejected(reason)) => Err(rejection(reason)),
                Err(_) => Err(BackendError::Unavailable),
            }
        }
    }
}

/// Translate the dashboard query (which parses against the public contract)
/// into task A's storage query. `q` is already one typed needle.
fn task_a_query(query: super::backend::EventQuery) -> EngineEventQuery {
    let (pr, sha) = match query.q {
        Some(EventQueryNeedle::PullRequest(pr)) => (Some(pr), None),
        Some(EventQueryNeedle::Sha(sha)) => (None, Some(sha)),
        None => (None, None),
    };
    EngineEventQuery {
        kinds: query
            .kinds
            .iter()
            .map(|kind| WireEventKind::as_str(*kind).to_owned())
            .collect(),
        pr,
        sha,
        since_ms: query.since_ms,
        until_ms: None,
        cursor: query.cursor,
        limit: query.limit,
    }
}

/// Convert a rejection into the backend status the service already renders.
fn rejection(reason: PanelRejection) -> BackendError {
    match reason {
        PanelRejection::InvalidRequest => BackendError::Invalid,
        PanelRejection::PermissionDenied => BackendError::Forbidden,
        PanelRejection::NotInitialized => BackendError::NotFound,
        PanelRejection::NotPaused
        | PanelRejection::PausedPullRequestMismatch
        | PanelRejection::NotQueued
        | PanelRejection::MergeInProgress
        | PanelRejection::AcknowledgmentRequired
        | PanelRejection::QueueBlocked
        | PanelRejection::IdempotencyConflict
        | PanelRejection::GateIdentityUnavailable => BackendError::Conflict,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_wire_shape_maps_to_task_a() {
        let op = DashboardOperation::action(
            WireAction::Urgent { pr: 17 },
            "alice".into(),
            "req-1".into(),
            Permission::Write,
            false,
            1_000,
        );
        match op {
            DashboardOperation::Action { action, pr, .. } => {
                assert_eq!(action, PanelAction::Urgent);
                assert_eq!(pr, Some(17));
            }
            _ => panic!("expected an action"),
        }
    }

    #[test]
    fn query_needle_maps_to_pr_or_sha() {
        let query = super::super::backend::EventQuery {
            kinds: vec![WireEventKind::Merged],
            cursor: Some("9".into()),
            limit: 0,
            q: Some(EventQueryNeedle::PullRequest(17)),
            since_ms: Some(5),
        };
        let translated = task_a_query(query);
        assert_eq!(translated.kinds, vec!["merged".to_owned()]);
        assert_eq!(translated.pr, Some(17));
        assert_eq!(translated.sha, None);

        let query = super::super::backend::EventQuery {
            kinds: Vec::new(),
            cursor: None,
            limit: 101,
            q: Some(EventQueryNeedle::Sha("abcdef0".into())),
            since_ms: None,
        };
        let translated = task_a_query(query);
        assert_eq!(translated.pr, None);
        assert_eq!(translated.sha.as_deref(), Some("abcdef0"));
    }

    #[test]
    fn rejections_map_to_the_existing_http_statuses() {
        assert_eq!(
            rejection(PanelRejection::InvalidRequest),
            BackendError::Invalid
        );
        assert_eq!(
            rejection(PanelRejection::PermissionDenied),
            BackendError::Forbidden
        );
        assert_eq!(
            rejection(PanelRejection::NotInitialized),
            BackendError::NotFound
        );
        for conflict in [
            PanelRejection::NotPaused,
            PanelRejection::PausedPullRequestMismatch,
            PanelRejection::NotQueued,
            PanelRejection::MergeInProgress,
            PanelRejection::AcknowledgmentRequired,
            PanelRejection::QueueBlocked,
            PanelRejection::IdempotencyConflict,
            PanelRejection::GateIdentityUnavailable,
        ] {
            assert_eq!(rejection(conflict), BackendError::Conflict);
        }
    }
}
