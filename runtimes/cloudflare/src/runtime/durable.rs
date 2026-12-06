//! One SQLite checkpoint and one alarm driver per numeric repository identity.
use crate::config::{
    DO_DASHBOARD_PATH, DO_NOTIFY_PATH, GITHUB_WEBHOOK_SECRET, REPOSITORY_BINDING, SESSION_SECRET,
};
use crate::dashboard::classify::valid_segment;
use crate::dashboard::protocol::{
    DashboardError, DashboardOperation, DashboardRequest, PROTOCOL_VERSION,
};
use crate::hint::HintEnvelope;
use crate::internal::InternalSigner;
use crate::runtime::body::{read_bounded, BodyError, MAX_INTERNAL_BODY_BYTES};
use crate::runtime::orchestration::{now, unavailable, CloudflareConnector, Identity};
use crate::runtime::sql::WorkerSql;
use crate::store::SqlStore;
use futures_util::lock::Mutex;
use mergespan_engine::dashboard::backend::BackendError;
use mergespan_engine::dashboard::bridge::{self, DashboardOperation as BridgeOperation};
use mergespan_engine::dashboard::relay::do_relay_signer;
use mergespan_engine::dashboard::RepoRef;
use mergespan_engine::durable::{
    AcceptOutcome, Alarm, AlarmSchedule, Durable, Exclusive, RuntimeError,
};
use std::cell::Cell;
use wasm_bindgen::JsValue;
use worker::{DurableObject, Env, Request, Response, ScheduledTime, State};

#[worker::durable_object(alarm)]
pub struct RepositoryObject {
    env: Env,
    state: State,
    store: SqlStore<WorkerSql>,
    checkpoint_lock: Mutex<()>,
    running: Cell<bool>,
    /// Successful `setAlarm` calls, one billed storage row each.
    provisional_alarm: Cell<Option<u64>>,
}

/// Runtime error passed through the engine's durable driver. The wrapped
/// message matches the previous `unavailable(...)` calls exactly.
pub struct CfRuntimeError(worker::Error);

impl CfRuntimeError {
    fn into_inner(self) -> worker::Error {
        self.0
    }
}

impl RuntimeError for CfRuntimeError {
    fn from_static(message: &'static str) -> Self {
        Self(unavailable(message))
    }
}

impl From<worker::Error> for CfRuntimeError {
    fn from(error: worker::Error) -> Self {
        Self(error)
    }
}

impl Exclusive for RepositoryObject {
    type Error = CfRuntimeError;

    async fn exclusive<R, F>(&self, body: F) -> Result<R, CfRuntimeError>
    where
        F: AsyncFnOnce() -> Result<R, CfRuntimeError>,
    {
        let _lock = self.checkpoint_lock.lock().await;
        body().await
    }
}

impl Alarm for RepositoryObject {
    type Error = CfRuntimeError;

    async fn arm(&self, at_ms: u64, _: bool) -> Result<(), CfRuntimeError> {
        self.schedule(at_ms, AlarmSchedule::Earlier).await
    }

    async fn backstop(&self, at_ms: u64) -> Result<(), CfRuntimeError> {
        self.schedule(at_ms, AlarmSchedule::Backstop).await
    }

    async fn settle(&self, at_ms: u64, retry_floor: u64) -> Result<(), CfRuntimeError> {
        self.schedule(at_ms, AlarmSchedule::Settle { retry_floor })
            .await
    }

    fn consumed(&self) {
        self.provisional_alarm.set(None);
    }

    async fn disarm(&self) -> Result<(), CfRuntimeError> {
        self.state
            .storage()
            .delete_alarm()
            .await
            .map_err(CfRuntimeError::from)?;
        self.provisional_alarm.set(None);
        Ok(())
    }

    async fn purge_store(&self) -> Result<(), CfRuntimeError> {
        // `delete_all` is one atomic operation over the object's storage keys
        // AND its SQLite tables, and it clears the alarm with them. Nothing is
        // deleted or disarmed beforehand. Recreate the schema only on the
        // next request, not as a second fallible step of the purge.
        self.state
            .storage()
            .delete_all()
            .await
            .map_err(CfRuntimeError::from)
    }

    fn purge_owns_store(&self) -> bool {
        // `deleteAll` removed the SQL tables and the alarm with the keys.
        // The store recreates its idempotent schema on the next read, so the
        // engine must not run a separate row purge or disarm first.
        true
    }
}

impl RepositoryObject {
    async fn schedule(&self, at: u64, mode: AlarmSchedule) -> Result<(), CfRuntimeError> {
        let storage = self.state.storage();
        let existing = storage.get_alarm().await?.map(|at| at as u64);
        let (next, owned) = mode.choose(existing, self.provisional_alarm.get(), at);
        let next = next.min(8_640_000_000_000_000);
        if existing != Some(next) {
            storage
                .set_alarm(ScheduledTime::new(js_sys::Date::new(&JsValue::from_f64(
                    next as f64,
                ))))
                .await?;
            if let Ok(wall) = now() {
                self.store.record_alarm_set(wall);
            }
        }
        self.provisional_alarm.set(owned.map(|at| at.min(next)));
        Ok(())
    }

    /// Signed, already-authorized dashboard read/action relay.
    ///
    /// The Worker resolves the browser session and collaborator permission
    /// first; this handler verifies the internal HMAC and re-checks the
    /// operation's minimum permission before dispatching on this repository.
    async fn handle_dashboard(&self, mut request: Request) -> worker::Result<Response> {
        let body = match read_bounded(&mut request, MAX_INTERNAL_BODY_BYTES).await {
            Ok(body) => body,
            Err(BodyError::TooLarge { .. }) => return Response::error("body too large", 413),
            Err(BodyError::Read) => return Response::error("invalid body", 400),
        };
        let Ok(time) = now() else {
            return Response::error("service unavailable", 503);
        };
        // The dashboard relay has its own key derived from SESSION_SECRET.
        // Never fall back to GITHUB_WEBHOOK_SECRET: the ingress-only Worker
        // must not be able to sign a dashboard operation.
        let Some(signer) = self
            .env
            .secret(SESSION_SECRET)
            .ok()
            .and_then(|secret| do_relay_signer(secret.to_string().as_bytes()))
        else {
            return Response::error("service unavailable", 503);
        };
        if signer
            .verify_headers(
                |name| request.headers().get(name).ok().flatten(),
                "POST",
                DO_DASHBOARD_PATH,
                &body,
                time,
            )
            .is_err()
        {
            return Response::error("unauthorized", 401);
        }
        let Ok(request) = serde_json::from_slice::<DashboardRequest>(&body) else {
            return Response::error("invalid dashboard request", 400);
        };
        if request.version != PROTOCOL_VERSION {
            return Response::error("unsupported dashboard protocol", 400);
        }
        if request.user_id == 0 || request.installation_id == 0 || request.repository_id == 0 {
            return Response::error("invalid repository", 400);
        }
        let Ok(binding) = self.env.durable_object(REPOSITORY_BINDING) else {
            return Response::error("service unavailable", 503);
        };
        let Ok(expected_id) = binding.id_from_name(&request.repository_id.to_string()) else {
            return Response::error("invalid repository", 400);
        };
        if expected_id.to_string() != self.state.id().to_string() {
            return Response::error("identity mismatch", 403);
        }
        if !valid_segment(&request.owner) || !valid_segment(&request.repo) {
            return Response::error("invalid repository", 400);
        }
        let Ok(identity) = Identity::from_parts(
            request.repository_id,
            request.installation_id,
            &request.owner,
            &request.repo,
        ) else {
            return Response::error("invalid repository", 400);
        };
        if !request
            .permission
            .allows(request.operation.required_permission())
        {
            return Response::error("forbidden", 403);
        }

        let durable = self.durable();
        durable
            .schedule_access_check(time)
            .await
            .map_err(CfRuntimeError::into_inner)?;
        let permission = request.permission;
        let operation = match request.operation {
            DashboardOperation::Summary { now_ms } => BridgeOperation::Summary {
                repo: RepoRef::new(request.owner, request.repo),
                permission: permission.into(),
                now_ms,
            },
            DashboardOperation::State { now_ms } => BridgeOperation::State {
                permission: permission.into(),
                now_ms,
            },
            DashboardOperation::Events { query } => {
                let Some(query) = query.into_query() else {
                    return Response::error("invalid dashboard query", 400);
                };
                if query.limit == 0 || query.limit > mergespan_engine::events::MAX_EVENT_PAGE {
                    return Response::error("invalid dashboard query", 400);
                }
                BridgeOperation::Events { query }
            }
            DashboardOperation::PrEvents { pr } => {
                if pr == 0 {
                    return Response::error("invalid dashboard query", 400);
                }
                BridgeOperation::PrEvents { pr }
            }
            DashboardOperation::EventById { id } => {
                if id == 0 {
                    return Response::error("invalid dashboard query", 400);
                }
                BridgeOperation::EventById { id }
            }
            DashboardOperation::Diagnostics { now_ms } => BridgeOperation::Diagnostics {
                permission: permission.into(),
                now_ms,
            },
            DashboardOperation::Stats {
                since_ms,
                until_ms,
                priority,
            } => {
                let Some(priority) = mergespan_engine::stats::PriorityFilter::parse(&priority)
                else {
                    return Response::error("invalid dashboard query", 400);
                };
                BridgeOperation::Stats {
                    query: mergespan_engine::stats::StatsQuery {
                        since_ms,
                        until_ms,
                        priority,
                    },
                    now_ms: time,
                }
            }
            DashboardOperation::Setup { now_ms } => BridgeOperation::Setup { now_ms },
            DashboardOperation::RawState => BridgeOperation::RawState,
            DashboardOperation::Action {
                action,
                request_id,
                actor,
                acknowledged,
            } => BridgeOperation::action(
                action.into_action(),
                identity,
                actor,
                request_id,
                permission.into(),
                acknowledged,
                time,
            ),
        };
        match bridge::dispatch(&durable, operation).await {
            Ok(value) => dashboard_response(value),
            Err(error) => backend_response(error),
        }
    }
}

impl DurableObject for RepositoryObject {
    fn new(state: State, env: Env) -> Self {
        super::install_adapters();
        let storage = state.storage();
        let raw = AsRef::<JsValue>::as_ref(storage.as_raw()).clone();
        let store =
            SqlStore::open(WorkerSql::new(storage.sql(), raw)).expect("SQLite schema unavailable");
        Self {
            env,
            state,
            store,
            checkpoint_lock: Mutex::new(()),
            running: Cell::new(false),
            provisional_alarm: Cell::new(None),
        }
    }

    async fn fetch(&self, mut request: Request) -> worker::Result<Response> {
        let url = request.url()?;
        if request.method() == worker::Method::Post
            && url.path() == DO_DASHBOARD_PATH
            && url.query().is_none()
        {
            return self.handle_dashboard(request).await;
        }
        if request.method() != worker::Method::Post
            || url.path() != DO_NOTIFY_PATH
            || url.query().is_some()
        {
            return Response::error("not found", 404);
        }
        let body = match read_bounded(&mut request, MAX_INTERNAL_BODY_BYTES).await {
            Ok(body) => body,
            Err(BodyError::TooLarge { .. }) => return Response::error("body too large", 413),
            Err(BodyError::Read) => return Response::error("invalid body", 400),
        };
        let Ok(time) = now() else {
            return Response::error("service unavailable", 503);
        };
        let Some(signer) = self
            .env
            .secret(GITHUB_WEBHOOK_SECRET)
            .ok()
            .and_then(|secret| InternalSigner::for_webhook_secret(&secret.to_string()))
        else {
            return Response::error("service unavailable", 503);
        };
        if signer
            .verify_headers(
                |name| request.headers().get(name).ok().flatten(),
                "POST",
                DO_NOTIFY_PATH,
                &body,
                time,
            )
            .is_err()
        {
            return Response::error("unauthorized", 401);
        }
        let Ok(hint) = serde_json::from_slice::<HintEnvelope>(&body) else {
            return Response::error("invalid hint", 400);
        };
        self.accept(hint, time).await
    }

    async fn alarm(&self) -> worker::Result<Response> {
        if self.running.replace(true) {
            self.durable()
                .backstop_overlap(now()?)
                .await
                .map_err(CfRuntimeError::into_inner)?;
            return Response::empty();
        }
        let _running = Running(&self.running);
        {
            let _gate = self.checkpoint_lock.lock().await;
            self.consumed();
        }
        let durable = Durable {
            store: &self.store,
            gate: self,
            alarm: self,
        };
        durable
            .run_slice(&CloudflareConnector::new(&self.env))
            .await
            .map_err(CfRuntimeError::into_inner)?;
        Response::empty()
    }
}

fn dashboard_response(value: serde_json::Value) -> worker::Result<Response> {
    let mut response = Response::from_json(&value)?;
    response.headers_mut().set("cache-control", "no-store")?;
    response
        .headers_mut()
        .set("x-content-type-options", "nosniff")?;
    Ok(response)
}

fn backend_response(error: BackendError) -> worker::Result<Response> {
    let (status, error) = DashboardError::from_backend(error);
    let mut response = Response::from_json(&error)?;
    response.headers_mut().set("cache-control", "no-store")?;
    response
        .headers_mut()
        .set("x-content-type-options", "nosniff")?;
    Ok(response.with_status(status))
}

struct Running<'a>(&'a Cell<bool>);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl RepositoryObject {
    async fn accept(&self, hint: HintEnvelope, time: u64) -> worker::Result<Response> {
        let identity = Identity::from_hint(&hint).map_err(|error| unavailable(error.message()))?;
        let binding = self.env.durable_object(REPOSITORY_BINDING)?;
        if binding
            .id_from_name(&hint.repository_id.to_string())?
            .to_string()
            != self.state.id().to_string()
        {
            return Response::error("identity mismatch", 403);
        }
        let durable = self.durable();
        let outcome = durable
            .accept_hint(identity, &hint, time, &CloudflareConnector::new(&self.env))
            .await
            .map_err(CfRuntimeError::into_inner)?;
        match outcome {
            AcceptOutcome::IdentityMismatch => Response::error("identity mismatch", 403),
            AcceptOutcome::Busy => Response::error("queue busy", 503),
            AcceptOutcome::SlugUnverified => Response::error(
                "repository slug could not be verified; redeliver the webhook",
                503,
            ),
            AcceptOutcome::Accepted | AcceptOutcome::Duplicate | AcceptOutcome::Ignored => {
                Response::empty()
            }
        }
    }

    fn durable(&self) -> Durable<'_, WorkerSql, Self, Self> {
        Durable {
            store: &self.store,
            gate: self,
            alarm: self,
        }
    }
}
