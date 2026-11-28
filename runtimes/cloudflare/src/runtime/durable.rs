//! One SQLite checkpoint and one alarm driver per numeric repository identity.
use crate::config::{DO_NOTIFY_PATH, GITHUB_WEBHOOK_SECRET, REPOSITORY_BINDING};
use crate::coordinator::Signal;
use crate::hint::HintEnvelope;
use crate::internal::InternalSigner;
use crate::runtime::body::{read_bounded, BodyError, MAX_INTERNAL_BODY_BYTES};
use crate::runtime::orchestration::{self, now, unavailable, CloudflareConnector, Identity};
use crate::runtime::sql::WorkerSql;
use crate::store::SqlStore;
use futures_util::lock::Mutex;
use mergespan_engine::durable::{
    AcceptOutcome, Alarm, Durable, Exclusive, RuntimeError, BACKSTOP_MS,
};
use std::cell::Cell;
use wasm_bindgen::JsValue;
use worker::{DurableObject, Env, Request, Response, ScheduledTime, State, Storage};

#[worker::durable_object(alarm)]
pub struct RepositoryObject {
    env: Env,
    state: State,
    store: SqlStore<WorkerSql>,
    checkpoint_lock: Mutex<()>,
    running: Cell<bool>,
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

    async fn arm(&self, at_ms: u64, only_earlier: bool) -> Result<(), CfRuntimeError> {
        arm(&self.state.storage(), at_ms, only_earlier)
            .await
            .map_err(CfRuntimeError::from)
    }
}

impl DurableObject for RepositoryObject {
    fn new(state: State, env: Env) -> Self {
        orchestration::install_adapters();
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
        }
    }

    async fn fetch(&self, mut request: Request) -> worker::Result<Response> {
        let url = request.url()?;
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
            let _lock = self.checkpoint_lock.lock().await;
            arm(
                &self.state.storage(),
                now()?.saturating_add(BACKSTOP_MS),
                true,
            )
            .await?;
            return Response::empty();
        }
        let _running = Running(&self.running);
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
        let delivery_id = hint.delivery_id.clone();
        let Some(signal) = Signal::from_hint(&hint) else {
            return Response::empty();
        };
        let durable = Durable {
            store: &self.store,
            gate: self,
            alarm: self,
        };
        let outcome = durable
            .accept(identity, &delivery_id, Some(signal), time)
            .await
            .map_err(CfRuntimeError::into_inner)?;
        match outcome {
            AcceptOutcome::IdentityMismatch => Response::error("identity mismatch", 403),
            AcceptOutcome::Accepted | AcceptOutcome::Duplicate | AcceptOutcome::Ignored => {
                Response::empty()
            }
        }
    }
}

async fn arm(storage: &Storage, at: u64, only_earlier: bool) -> worker::Result<()> {
    let at = at.min(8_640_000_000_000_000);
    if only_earlier
        && storage
            .get_alarm()
            .await?
            .is_some_and(|existing| existing <= at as i64)
    {
        return Ok(());
    }
    storage
        .set_alarm(ScheduledTime::new(js_sys::Date::new(&JsValue::from_f64(
            at as f64,
        ))))
        .await
}
