//! Runtime-neutral durable driver: accept, checkpoint and one alarm slice.
//!
//! The Cloudflare Durable Object and future runtimes share this module. The
//! runtime supplies three things only:
//!
//! * a synchronous [`SqlExecutor`] backend (Durable Object SQLite or native
//!   rusqlite),
//! * an [`Exclusive`] gate that holds the short checkpoint lock,
//! * an [`Alarm`] adapter that arms the next wakeup.
//!
//! Everything else — delivery deduplication, generation fencing, squash
//! checkpoints, outbox replay and the alarm ordering — is implemented once
//! here. The caller must not serialize around these functions itself; the
//! gate is entered exactly where the Cloudflare runner entered it.

use std::future::Future;

use crate::coordinator::{Coordinator, Signal, Work, WorkKey, WorkOp};
use crate::orchestration::{connect, execute, Connector, Identity, Snapshot};
use crate::platform;
use crate::queue_api::{SessionContext, SquashCheckpoint};
use crate::store::{InboundCommit, SqlExecutor, SqlStore, StateRecord, StoreError};

/// Alarm backstop armed before every network call.
pub const BACKSTOP_MS: u64 = 120_000;
/// Minimum wakeup delay after a durable write, so a burst of accepted hints
/// cannot spin the isolate.
pub const SLICE_MS: u64 = 1_000;

/// A runtime error category that can be rebuilt from a static message.
/// Implementations must keep every message stable: the messages are part of
/// the observable failure contract.
pub trait RuntimeError: Sized {
    fn from_static(message: &'static str) -> Self;
}

/// Serializes the short checkpoint critical section.
///
/// The closure may await the [`Alarm`] adapter, exactly like the original
/// Durable Object runner. Implementations must not hold the gate across the
/// command's outbound GitHub call: [`Durable::run_slice`] only enters it for
/// the read-modify-write steps around each checkpoint.
pub trait Exclusive {
    type Error: RuntimeError;

    fn exclusive<R, F>(&self, body: F) -> impl Future<Output = Result<R, Self::Error>>
    where
        F: AsyncFnOnce() -> Result<R, Self::Error>;
}

/// Arms the repository wakeup at an absolute millisecond instant.
///
/// `only_earlier` keeps an already-earlier alarm rather than moving it later.
pub trait Alarm {
    type Error: RuntimeError;

    fn arm(&self, at_ms: u64, only_earlier: bool) -> impl Future<Output = Result<(), Self::Error>>;
}

/// Result of accepting one internal delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcceptOutcome {
    /// The delivery was new and its state + signal are durable.
    Accepted,
    /// The delivery ID was already committed; nothing changed.
    Duplicate,
    /// The stored snapshot belongs to a different repository identity.
    IdentityMismatch,
    /// The hint carried no routable signal; nothing was persisted.
    Ignored,
}

/// The portable durable driver for one repository.
pub struct Durable<'a, B, G, A> {
    pub store: &'a SqlStore<B>,
    pub gate: &'a G,
    pub alarm: &'a A,
}

impl<B, G, A> Durable<'_, B, G, A>
where
    B: SqlExecutor,
    G: Exclusive,
    A: Alarm<Error = <G as Exclusive>::Error>,
{
    /// Loads the checkpoint, or `None` before the first write.
    pub fn load(&self) -> Result<Option<(u64, Snapshot)>, G::Error> {
        self.store
            .load_state()
            .map_err(|_| G::Error::from_static("SQLite checkpoint read failed"))?
            .map(|row| {
                let snapshot = serde_json::from_str::<Snapshot>(&row.state_json)
                    .map_err(|_| G::Error::from_static("invalid stored queue"))?;
                Ok((row.generation, snapshot))
            })
            .transpose()
    }

    /// Writes the snapshot at the next generation.
    pub fn checkpoint(
        &self,
        revision: u64,
        snapshot: &Snapshot,
        time_ms: u64,
    ) -> Result<(), G::Error> {
        self.store
            .save_checkpoint(StateRecord {
                generation: revision + 1,
                state_json: serde_json::to_string(snapshot)
                    .map_err(|_| G::Error::from_static("invalid stored queue"))?,
                updated_at_ms: time_ms as i64,
            })
            .map_err(|_| G::Error::from_static("SQLite checkpoint write failed"))
    }

    /// Accepts one deduplicated internal hint.
    ///
    /// The platform has already verified the HMAC and routed the hint to this
    /// repository. This function keeps the original ordering: acquire the
    /// gate, load the checkpoint, fold the signal in, arm the wakeup and only
    /// then commit the delivery + state in one SQL transaction.
    pub async fn accept(
        &self,
        identity: Identity,
        delivery_id: &str,
        signal: Option<Signal>,
        time_ms: u64,
    ) -> Result<AcceptOutcome, G::Error> {
        let Some(signal) = signal else {
            return Ok(AcceptOutcome::Ignored);
        };
        let delivery_id = delivery_id.to_owned();
        self.gate
            .exclusive(async || {
                let (revision, mut snapshot) = match self.load()? {
                    Some((revision, snapshot)) if snapshot.identity == identity => {
                        (revision, snapshot)
                    }
                    Some(_) => return Ok(AcceptOutcome::IdentityMismatch),
                    None => (0, Snapshot::new(identity)),
                };
                snapshot.pending.insert(signal);
                // Acknowledged receipts always have a durable wakeup, even
                // if this isolate dies before returning the HTTP response.
                self.alarm
                    .arm(
                        snapshot.retry_at.max(time_ms.saturating_add(SLICE_MS)),
                        true,
                    )
                    .await?;
                let state_json = serde_json::to_string(&snapshot)
                    .map_err(|_| G::Error::from_static("invalid stored queue"))?;
                match self.store.commit_inbound(InboundCommit {
                    delivery_id,
                    received_at_ms: time_ms as i64,
                    expected_generation: Some(revision),
                    new_generation: revision + 1,
                    state_json,
                    outbox: Vec::new(), // Commands live only in the coordinator document.
                }) {
                    Ok(_) | Err(StoreError::DuplicateDelivery) => Ok(AcceptOutcome::Accepted),
                    Err(_) => Err(G::Error::from_static("SQLite delivery commit failed")),
                }
            })
            .await
    }

    /// Checkpoints the squash gate/handoff under the exclusive gate.
    pub async fn checkpoint_squash(
        &self,
        work: &Work,
        stage: SquashCheckpoint,
        context: &SessionContext,
    ) -> Result<bool, G::Error> {
        let WorkKey::Command(id) = work.key else {
            return Ok(false);
        };
        let seq = work.seq;
        self.gate
            .exclusive(async || {
                let (revision, mut latest) = self
                    .load()?
                    .ok_or_else(|| G::Error::from_static("queue missing"))?;
                let state = latest
                    .coordinator
                    .take()
                    .ok_or_else(|| G::Error::from_static("coordinator missing"))?;
                let mut coordinator = Coordinator::from_state(state)
                    .map_err(|_| G::Error::from_static("invalid coordinator state"))?;
                if !coordinator.checkpoint_squash(id, seq, stage, &latest.pending, context) {
                    return Ok(false);
                }
                coordinator
                    .session_mut()
                    .check_runs
                    .clone_from(&context.check_runs);
                latest.coordinator = Some(coordinator.state().clone());
                let time_ms =
                    platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                self.checkpoint(revision, &latest, time_ms)?;
                Ok(true)
            })
            .await
    }

    /// Runs exactly one alarm slice.
    pub async fn run_slice<C: Connector>(&self, connector: &C) -> Result<(), G::Error> {
        let time_ms =
            platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
        let snapshot = self
            .gate
            .exclusive(async || {
                let Some((_, snapshot)) = self.load()? else {
                    return Ok(None::<Snapshot>);
                };
                if snapshot.retry_at > time_ms {
                    self.alarm.arm(snapshot.retry_at, false).await?;
                    return Ok(None::<Snapshot>);
                }
                if snapshot
                    .coordinator
                    .as_ref()
                    .is_some_and(|state| state.blocked.is_some())
                {
                    return Ok(None::<Snapshot>);
                }
                self.alarm
                    .arm(time_ms.saturating_add(BACKSTOP_MS), false)
                    .await?;
                Ok(Some(snapshot))
            })
            .await?;
        let Some(snapshot) = snapshot else {
            return Ok(());
        };

        let connected = connect(connector, &snapshot, time_ms).await;
        let (session, auth, new_coordinator) = match connected {
            Ok(connected) => connected,
            Err(_) => {
                self.gate
                    .exclusive(async || {
                        let (revision, mut latest) = self
                            .load()?
                            .ok_or_else(|| G::Error::from_static("queue missing"))?;
                        let time_ms = platform::now_ms()
                            .ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                        latest.delay(time_ms, connector.retry_at());
                        self.alarm.arm(latest.retry_at, false).await?;
                        self.checkpoint(revision, &latest, time_ms)?;
                        Ok(())
                    })
                    .await?;
                return Ok(());
            }
        };

        let (mut coordinator, work, intent_error) = self
            .gate
            .exclusive(async || {
                let (revision, mut latest) = self
                    .load()?
                    .ok_or_else(|| G::Error::from_static("queue missing"))?;
                let time_ms =
                    platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                let mut coordinator = match latest.coordinator.take() {
                    Some(state) => Coordinator::from_state(state)
                        .map_err(|_| G::Error::from_static("invalid coordinator state"))?,
                    None => new_coordinator
                        .ok_or_else(|| G::Error::from_static("coordinator missing"))?,
                };
                latest.apply_signals(&mut coordinator, time_ms);
                let work = coordinator.on_alarm(time_ms);
                let intent_error = if let Some(Work {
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
                self.checkpoint(revision, &latest, time_ms)?;
                Ok((coordinator, work, intent_error))
            })
            .await?;

        if let Some(work) = &work {
            let handed_off = std::cell::Cell::new(false);
            let result = execute(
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
                    return Err(G::Error::from_static(
                        "could not apply persisted squash handoff",
                    ));
                }
            }
            let time_ms =
                platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
            coordinator
                .apply_work(time_ms, work.key, result)
                .map_err(|_| G::Error::from_static("invalid command settlement"))?;
        }

        self.gate
            .exclusive(async || {
                let (revision, mut latest) = self
                    .load()?
                    .ok_or_else(|| G::Error::from_static("queue missing"))?;
                if let Some(work) = &work {
                    if latest
                        .coordinator
                        .as_ref()
                        .is_none_or(|state| state.next_seq != work.seq)
                    {
                        return Err(G::Error::from_static("stale work checkpoint"));
                    }
                }
                let time_ms =
                    platform::now_ms().ok_or_else(|| G::Error::from_static("clock unavailable"))?;
                // Merge webhooks accepted during network awaits into the new snapshot.
                coordinator.apply_pending_config(time_ms);
                latest.apply_signals(&mut coordinator, time_ms);
                latest.failures = 0;
                latest.retry_at = connector.retry_at();
                if let Some(next) = coordinator.next_alarm_at_ms(time_ms) {
                    self.alarm
                        .arm(
                            next.max(latest.retry_at)
                                .max(time_ms.saturating_add(SLICE_MS)),
                            false,
                        )
                        .await?;
                }
                latest.coordinator = Some(coordinator.state().clone());
                self.checkpoint(revision, &latest, time_ms)?;
                Ok(())
            })
            .await
    }
}
