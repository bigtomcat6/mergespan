// SPDX-License-Identifier: AGPL-3.0-only
//! Worker-side dashboard backend.
//!
//! The Worker cannot read the Durable Object's SQLite state directly. Every
//! repository read or panel action is sent to the repository's DO through the
//! private `REPOSITORY` binding using the signed internal request.
//!
//! The public service has already authenticated the session and resolved one
//! coherent [`RepoGrant`]: signed numeric user, installation id, exact numeric
//! repository id, canonical owner/repo and permission. The numeric repository
//! id from that grant is the DO object name and the relay identity; this
//! adapter never re-resolves a slug or consults a slug -> id cache.
//!
//! The relay MAC key is derived from `SESSION_SECRET` with the purpose label
//! `mergespan/dashboard-do/v1` (see [`mergespan_engine::dashboard::relay`]).
//! It is deliberately not the webhook secret, so the ingress-only Worker and
//! the `/webhook` or `/internal/notify` hops can never sign a dashboard relay.
//!
//! The DO answers from its durable state and event log.

use std::future::Future;
use std::pin::Pin;

use mergespan_engine::dashboard::backend::{
    ActionContext, ActionOutcome, BackendError, DashboardBackend, EventPage, EventQuery,
    PanelAction,
};
use mergespan_engine::dashboard::gateway::RepoGrant;
use mergespan_engine::dashboard::model::{DiagnosticsView, RepoSummary, StateView};
use mergespan_engine::dashboard::relay::do_relay_signer;
use mergespan_engine::dashboard::setup::SetupContext;
use mergespan_engine::dashboard::Session;
use mergespan_engine::stats::{StatsQuery, StatsView};
use serde::de::DeserializeOwned;
use worker::{Env, Headers, Method, Request, RequestInit};

use crate::config::{DO_DASHBOARD_PATH, REPOSITORY_BINDING, SESSION_SECRET};
use crate::internal::{HEADER_SIGNATURE, HEADER_TIMESTAMP};
use crate::runtime::now;

use super::local;
use super::protocol::{
    ActionResponse, DashboardOperation, DashboardRequest, WireAction, WireEventQuery,
};

/// Upper bound on a DO dashboard reply (well above a 100-event page).
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Authenticated Worker -> repository DO backend.
#[derive(Clone)]
pub struct CloudflareRepository {
    env: Env,
}

impl CloudflareRepository {
    pub fn new(env: Env) -> Self {
        Self { env }
    }

    async fn call(
        &self,
        grant: &RepoGrant,
        actor: Option<String>,
        operation: DashboardOperation,
    ) -> Result<Vec<u8>, BackendError> {
        let secret = self
            .env
            .secret(SESSION_SECRET)
            .map(|value| value.to_string())
            .unwrap_or_default();
        let signer = do_relay_signer(secret.as_bytes()).ok_or(BackendError::Unavailable)?;
        let now_ms = now().map_err(|_| BackendError::Unavailable)?;

        let request = DashboardRequest::for_grant(grant, actor, operation);
        let body = serde_json::to_vec(&request).map_err(|_| BackendError::Invalid)?;

        let namespace = self
            .env
            .durable_object(REPOSITORY_BINDING)
            .map_err(|_| BackendError::Unavailable)?;
        let object_id = namespace
            .id_from_name(&grant.repository_id.to_string())
            .map_err(|_| BackendError::Unavailable)?;
        let stub = object_id
            .get_stub()
            .map_err(|_| BackendError::Unavailable)?;

        let headers = Headers::new();
        headers
            .set("content-type", "application/json")
            .map_err(|_| BackendError::Unavailable)?;
        headers
            .set(HEADER_TIMESTAMP, &now_ms.to_string())
            .map_err(|_| BackendError::Unavailable)?;
        headers
            .set(
                HEADER_SIGNATURE,
                &signer.sign("POST", DO_DASHBOARD_PATH, now_ms, &body),
            )
            .map_err(|_| BackendError::Unavailable)?;

        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_body(Some(wasm_bindgen::JsValue::from_str(
                std::str::from_utf8(&body).map_err(|_| BackendError::Invalid)?,
            )));
        let request =
            Request::new_with_init(&format!("https://internal{DO_DASHBOARD_PATH}"), &init)
                .map_err(|_| BackendError::Unavailable)?;
        let mut response = stub
            .fetch_with_request(request)
            .await
            .map_err(|_| BackendError::Unavailable)?;
        let status = response.status_code();
        let body = response
            .bytes()
            .await
            .map_err(|_| BackendError::Unavailable)?;
        if body.len() > MAX_RESPONSE_BYTES {
            return Err(BackendError::Unavailable);
        }
        match status {
            200..=299 => Ok(body),
            400 => Err(BackendError::Invalid),
            403 => Err(BackendError::Forbidden),
            404 => Err(BackendError::NotFound),
            409 => Err(BackendError::Conflict),
            _ => Err(BackendError::Unavailable),
        }
    }

    fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, BackendError> {
        serde_json::from_slice(body).map_err(|_| BackendError::Unavailable)
    }
}

impl DashboardBackend for CloudflareRepository {
    fn state<'a>(
        &'a self,
        grant: &'a RepoGrant,
        session: &'a Session,
        now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<StateView, BackendError>> + Send + 'a>> {
        let this = self.clone();
        let grant = grant.clone();
        let actor = Some(session.login.clone());
        Box::pin(local::spawn(async move {
            let body = this
                .call(&grant, actor, DashboardOperation::State { now_ms })
                .await?;
            Self::parse(&body)
        }))
    }

    fn events<'a>(
        &'a self,
        grant: &'a RepoGrant,
        query: &'a EventQuery,
    ) -> Pin<Box<dyn Future<Output = Result<EventPage, BackendError>> + Send + 'a>> {
        let this = self.clone();
        let grant = grant.clone();
        let query = WireEventQuery::from_query(query);
        Box::pin(local::spawn(async move {
            let body = this
                .call(&grant, None, DashboardOperation::Events { query })
                .await?;
            Self::parse(&body)
        }))
    }

    fn pr_events<'a>(
        &'a self,
        grant: &'a RepoGrant,
        pr: u64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<mergespan_engine::dashboard::EventView>, BackendError>>
                + Send
                + 'a,
        >,
    > {
        let this = self.clone();
        let grant = grant.clone();
        Box::pin(local::spawn(async move {
            let body = this
                .call(&grant, None, DashboardOperation::PrEvents { pr })
                .await?;
            Self::parse(&body)
        }))
    }

    fn event_by_id<'a>(
        &'a self,
        grant: &'a RepoGrant,
        id: u64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<mergespan_engine::dashboard::EventView, BackendError>>
                + Send
                + 'a,
        >,
    > {
        let this = self.clone();
        let grant = grant.clone();
        Box::pin(local::spawn(async move {
            let body = this
                .call(&grant, None, DashboardOperation::EventById { id })
                .await?;
            Self::parse(&body)
        }))
    }

    fn diagnostics<'a>(
        &'a self,
        grant: &'a RepoGrant,
        now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<DiagnosticsView, BackendError>> + Send + 'a>> {
        let this = self.clone();
        let grant = grant.clone();
        Box::pin(local::spawn(async move {
            let body = this
                .call(&grant, None, DashboardOperation::Diagnostics { now_ms })
                .await?;
            Self::parse(&body)
        }))
    }

    fn stats<'a>(
        &'a self,
        grant: &'a RepoGrant,
        query: &'a StatsQuery,
        now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<StatsView, BackendError>> + Send + 'a>> {
        let this = self.clone();
        let grant = grant.clone();
        let query = query.clone();
        Box::pin(local::spawn(async move {
            let body = this
                .call(
                    &grant,
                    None,
                    DashboardOperation::Stats {
                        since_ms: query.since_ms,
                        until_ms: query.until_ms,
                        priority: query.priority.as_str().into(),
                    },
                )
                .await?;
            Self::parse(&body)
                .or_else(|_| Err(BackendError::Unavailable))
                .map(|view: StatsView| view)
                .map_err(|error| {
                    let _ = now_ms;
                    error
                })
        }))
    }

    fn setup_context<'a>(
        &'a self,
        grant: &'a RepoGrant,
        now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<SetupContext, BackendError>> + Send + 'a>> {
        let this = self.clone();
        let grant = grant.clone();
        Box::pin(local::spawn(async move {
            let body = this
                .call(&grant, None, DashboardOperation::Setup { now_ms })
                .await?;
            Self::parse(&body)
        }))
    }

    fn raw_state<'a>(
        &'a self,
        grant: &'a RepoGrant,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, BackendError>> + Send + 'a>> {
        let this = self.clone();
        let grant = grant.clone();
        Box::pin(local::spawn(async move {
            let body = this
                .call(&grant, None, DashboardOperation::RawState)
                .await?;
            Self::parse(&body)
        }))
    }

    fn action<'a>(
        &'a self,
        grant: &'a RepoGrant,
        action: PanelAction,
        context: ActionContext<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ActionOutcome, BackendError>> + Send + 'a>> {
        let this = self.clone();
        let grant = grant.clone();
        let request_id = context.request_id.to_owned();
        let actor = context.actor.to_owned();
        let acknowledged = context.acknowledged;
        Box::pin(local::spawn(async move {
            let body = this
                .call(
                    &grant,
                    Some(actor.clone()),
                    DashboardOperation::Action {
                        action: WireAction::from_action(&action),
                        request_id,
                        actor,
                        acknowledged,
                    },
                )
                .await?;
            let response: ActionResponse = Self::parse(&body)?;
            Ok(ActionOutcome {
                request_id: response.request_id,
            })
        }))
    }

    fn repositories<'a>(
        &'a self,
        _session: &'a Session,
        grants: &'a [RepoGrant],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<RepoSummary>, BackendError>> + Send + 'a>> {
        // Discovery leaves one subrequest per grant for these summaries.
        let this = self.clone();
        let grants = grants.to_vec();
        Box::pin(local::spawn(async move {
            let now_ms = now().map_err(|_| BackendError::Unavailable)?;
            let mut summaries = Vec::with_capacity(grants.len());
            for grant in grants {
                let body = this
                    .call(&grant, None, DashboardOperation::Summary { now_ms })
                    .await?;
                summaries.push(Self::parse(&body)?);
            }
            Ok(summaries)
        }))
    }
}
