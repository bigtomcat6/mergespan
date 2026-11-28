//! One SQLite checkpoint and one alarm driver per numeric repository identity.
use crate::config::{DO_NOTIFY_PATH, GITHUB_WEBHOOK_SECRET, REPOSITORY_BINDING};
use crate::coordinator::{Coordinator, Signal, Work, WorkKey, WorkOp};
use crate::hint::HintEnvelope;
use crate::internal::InternalSigner;
use crate::queue_api::{SessionContext, SquashCheckpoint};
use crate::runtime::body::{read_bounded, BodyError, MAX_INTERNAL_BODY_BYTES};
use crate::runtime::orchestration::{self, now, unavailable, Budget, Identity, Snapshot};
use crate::runtime::sql::WorkerSql;
use crate::store::{InboundCommit, SqlStore, StateRecord, StoreError};
use futures_util::lock::Mutex;
use std::cell::Cell;
use wasm_bindgen::JsValue;
use worker::{DurableObject, Env, Request, Response, ScheduledTime, State, Storage};

const BACKSTOP_MS: u64 = 120_000;
const SLICE_MS: u64 = 1_000;

#[worker::durable_object(alarm)]
pub struct RepositoryObject {
    env: Env,
    state: State,
    store: SqlStore<WorkerSql>,
    checkpoint_lock: Mutex<()>,
    running: Cell<bool>,
}

impl DurableObject for RepositoryObject {
    fn new(state: State, env: Env) -> Self {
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
        self.run_slice().await?;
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
    fn load(&self) -> worker::Result<Option<(u64, Snapshot)>> {
        self.store
            .load_state()
            .map_err(|_| unavailable("SQLite checkpoint read failed"))?
            .map(|row| {
                let snapshot = serde_json::from_str(&row.state_json)
                    .map_err(|_| unavailable("invalid stored queue"))?;
                Ok((row.generation, snapshot))
            })
            .transpose()
    }

    fn checkpoint(&self, revision: u64, snapshot: &Snapshot, time: u64) -> worker::Result<()> {
        self.store
            .save_checkpoint(StateRecord {
                generation: revision + 1,
                state_json: serde_json::to_string(snapshot)?,
                updated_at_ms: time as i64,
            })
            .map_err(|_| unavailable("SQLite checkpoint write failed"))
    }

    async fn checkpoint_squash(
        &self,
        work: &Work,
        stage: SquashCheckpoint,
        context: &SessionContext,
    ) -> worker::Result<bool> {
        let WorkKey::Command(id) = work.key else {
            return Ok(false);
        };
        let _lock = self.checkpoint_lock.lock().await;
        let (revision, mut latest) = self.load()?.ok_or_else(|| unavailable("queue missing"))?;
        let state = latest
            .coordinator
            .take()
            .ok_or_else(|| unavailable("coordinator missing"))?;
        let mut coordinator =
            Coordinator::from_state(state).map_err(|_| unavailable("invalid coordinator state"))?;
        if !coordinator.checkpoint_squash(id, work.seq, stage, &latest.pending, context) {
            return Ok(false);
        }
        coordinator
            .session_mut()
            .check_runs
            .clone_from(&context.check_runs);
        latest.coordinator = Some(coordinator.state().clone());
        self.checkpoint(revision, &latest, now()?)?;
        Ok(true)
    }

    async fn accept(&self, hint: HintEnvelope, time: u64) -> worker::Result<Response> {
        let identity = Identity::from_hint(&hint)?;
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
        let _lock = self.checkpoint_lock.lock().await;
        let (revision, mut snapshot) = match self.load()? {
            Some((revision, snapshot)) if snapshot.identity == identity => (revision, snapshot),
            Some(_) => return Response::error("identity mismatch", 403),
            None => (0, Snapshot::new(identity)),
        };
        snapshot.pending.insert(signal);
        // An acknowledged receipt always has a durable wakeup, even if this
        // isolate dies before returning the HTTP response.
        arm(
            &self.state.storage(),
            snapshot.retry_at.max(time.saturating_add(SLICE_MS)),
            true,
        )
        .await?;
        match self.store.commit_inbound(InboundCommit {
            delivery_id,
            received_at_ms: time as i64,
            expected_generation: Some(revision),
            new_generation: revision + 1,
            state_json: serde_json::to_string(&snapshot)?,
            outbox: Vec::new(), // Commands live only in the coordinator document.
        }) {
            Ok(_) | Err(StoreError::DuplicateDelivery) => Response::empty(),
            Err(_) => Err(unavailable("SQLite delivery commit failed")),
        }
    }

    async fn run_slice(&self) -> worker::Result<()> {
        let time = now()?;
        let storage = self.state.storage();
        let snapshot = {
            let _lock = self.checkpoint_lock.lock().await;
            let Some((_, snapshot)) = self.load()? else {
                return Ok(());
            };
            if snapshot.retry_at > time {
                arm(&storage, snapshot.retry_at, false).await?;
                return Ok(());
            }
            if snapshot
                .coordinator
                .as_ref()
                .is_some_and(|state| state.blocked.is_some())
            {
                return Ok(());
            }
            arm(&storage, time.saturating_add(BACKSTOP_MS), false).await?;
            snapshot
        };
        let budget = Budget::default();
        let (session, auth, new_coordinator) =
            match orchestration::connect(&self.env, &snapshot, &budget, time).await {
                Ok(connected) => connected,
                Err(_) => {
                    let _lock = self.checkpoint_lock.lock().await;
                    let (revision, mut latest) =
                        self.load()?.ok_or_else(|| unavailable("queue missing"))?;
                    let time = now()?;
                    latest.delay(time, budget.retry_at.get());
                    arm(&storage, latest.retry_at, false).await?;
                    self.checkpoint(revision, &latest, time)?;
                    return Ok(());
                }
            };
        let (mut coordinator, work, intent_error) = {
            let _lock = self.checkpoint_lock.lock().await;
            let (revision, mut latest) =
                self.load()?.ok_or_else(|| unavailable("queue missing"))?;
            let time = now()?;
            let mut coordinator = match latest.coordinator.take() {
                Some(state) => Coordinator::from_state(state)
                    .map_err(|_| unavailable("invalid coordinator state"))?,
                None => new_coordinator.ok_or_else(|| unavailable("coordinator missing"))?,
            };
            latest.apply_signals(&mut coordinator, time);
            let work = coordinator.on_alarm(time);
            let intent_error = if let Some(crate::coordinator::Work {
                op: WorkOp::Command(command),
                ..
            }) = &work
            {
                session
                    .record_intent(command, coordinator.session_mut())
                    .is_err()
            } else {
                false
            };
            latest.coordinator = Some(coordinator.state().clone());
            self.checkpoint(revision, &latest, time)?;
            (coordinator, work, intent_error)
        };
        if let Some(work) = &work {
            let handed_off = Cell::new(false);
            let result = orchestration::execute(
                &session,
                &auth,
                &mut coordinator,
                work,
                intent_error,
                async |stage, context| {
                    let saved = self
                        .checkpoint_squash(work, stage, context)
                        .await
                        .unwrap_or(false);
                    if stage == SquashCheckpoint::Handoff {
                        handed_off.set(saved);
                    }
                    saved
                },
            )
            .await;
            if handed_off.get() {
                let WorkKey::Command(id) = work.key else {
                    unreachable!()
                };
                if !coordinator.mark_squash_sent(id) {
                    return Err(unavailable("could not apply persisted squash handoff"));
                }
            }
            coordinator
                .apply_work(now()?, work.key, result)
                .map_err(|_| unavailable("invalid command settlement"))?;
        }
        let _lock = self.checkpoint_lock.lock().await;
        let (revision, mut latest) = self.load()?.ok_or_else(|| unavailable("queue missing"))?;
        if let Some(work) = &work {
            if latest
                .coordinator
                .as_ref()
                .is_none_or(|state| state.next_seq != work.seq)
            {
                return Err(unavailable("stale work checkpoint"));
            }
        }
        let time = now()?;
        // Merge webhooks accepted during network awaits into the new snapshot.
        coordinator.apply_pending_config(time);
        latest.apply_signals(&mut coordinator, time);
        latest.failures = 0;
        latest.retry_at = budget.retry_at.get();
        if let Some(next) = coordinator.next_alarm_at_ms(time) {
            arm(
                &storage,
                next.max(latest.retry_at).max(time.saturating_add(SLICE_MS)),
                false,
            )
            .await?;
        }
        latest.coordinator = Some(coordinator.state().clone());
        self.checkpoint(revision, &latest, time)?;
        Ok(())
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
