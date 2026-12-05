//! Durable SQLite persistence for one repository Durable Object.
//!
//! The platform layer deliberately treats repository state as opaque JSON. It
//! does not know the core state machine's types, and it does not make network
//! calls. Every operation in this module is synchronous: SQLite-backed Durable
//! Objects expose a synchronous SQL API, and holding a transaction across an
//! `await` is forbidden by the runtime.
//!
//! # Invariants
//!
//! * A webhook delivery is accepted at most once. The deduplication marker,
//!   the new state, and the outbox rows are written by one transaction.
//! * State writes are fenced by an explicit generation. A stale writer either
//!   supplies the wrong `expected_generation` or attempts to move the
//!   generation backwards; both fail without changing state.
//! * Outbox rows survive restarts. A claimed row has a lease, so a crashed
//!   executor's work becomes claimable again after the lease expires instead of
//!   disappearing or being retried immediately.
//!
//! Outbox payloads are opaque JSON strings. The core/pipeline decides their
//! meaning; this module only guarantees at-least-once delivery with durable
//! scheduling and idempotent enqueue keys.

use std::fmt;

/// Maximum accepted size of the opaque state document.
pub const MAX_STATE_JSON_BYTES: usize = 1024 * 1024;
/// Maximum pending transitions accepted by one commit.
pub const MAX_OUTBOX_ITEMS_PER_COMMIT: usize = 32;
/// Hard upper bound on rows returned by one claim call.
pub const MAX_CLAIM_BATCH: usize = 100;

/// A value that can cross the SQLite binding boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<i64> for SqlValue {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl From<&str> for SqlValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<String> for SqlValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

/// One result row, addressed by column position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlRow(Vec<SqlValue>);

impl SqlRow {
    pub fn new(values: Vec<SqlValue>) -> Self {
        Self(values)
    }

    pub(crate) fn value(&self, index: usize) -> Result<&SqlValue, StoreError> {
        self.0
            .get(index)
            .ok_or_else(|| StoreError::Backend(format!("missing SQL column {index}")))
    }

    pub(crate) fn integer(&self, index: usize) -> Result<i64, StoreError> {
        match self.value(index)? {
            SqlValue::Integer(value) => Ok(*value),
            other => Err(StoreError::Backend(format!(
                "expected INTEGER at column {index}, got {other:?}"
            ))),
        }
    }

    pub(crate) fn optional_integer(&self, index: usize) -> Result<Option<i64>, StoreError> {
        match self.value(index)? {
            SqlValue::Null => Ok(None),
            SqlValue::Integer(value) => Ok(Some(*value)),
            other => Err(StoreError::Backend(format!(
                "expected INTEGER or NULL at column {index}, got {other:?}"
            ))),
        }
    }

    pub(crate) fn text(&self, index: usize) -> Result<&str, StoreError> {
        match self.value(index)? {
            SqlValue::Text(value) => Ok(value),
            other => Err(StoreError::Backend(format!(
                "expected TEXT at column {index}, got {other:?}"
            ))),
        }
    }

    pub(crate) fn optional_text(&self, index: usize) -> Result<Option<&str>, StoreError> {
        match self.value(index)? {
            SqlValue::Null => Ok(None),
            SqlValue::Text(value) => Ok(Some(value)),
            other => Err(StoreError::Backend(format!(
                "expected TEXT or NULL at column {index}, got {other:?}"
            ))),
        }
    }
}

/// Minimal synchronous SQL session used inside a transaction.
///
/// Implementations must not await. The workers-rs SQL cursor is synchronous,
/// and a Durable Object transaction callback must finish synchronously.
pub trait SqlSession {
    fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<usize, StoreError>;
    fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StoreError>;
}

/// A backend that can also run a synchronous transaction.
///
/// The closure receives a session that is valid only for the duration of the
/// call. Do not retain it beyond the closure and do not perform I/O inside.
pub trait SqlExecutor: SqlSession {
    fn transaction<T>(
        &self,
        body: &mut dyn FnMut(&dyn SqlSession) -> Result<T, StoreError>,
    ) -> Result<T, StoreError>;

    /// Cumulative rows written by this backend. The native rusqlite backend
    /// reports cumulative logical changes; the Workers SQL cursor reports
    /// `rowsWritten`. The engine samples the delta around each write.
    fn total_changes(&self) -> u64 {
        0
    }
}

impl<T: SqlSession + ?Sized> SqlSession for &T {
    fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<usize, StoreError> {
        (*self).execute(sql, params)
    }

    fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StoreError> {
        (*self).query(sql, params)
    }
}

impl<T: SqlExecutor + ?Sized> SqlExecutor for &T {
    fn transaction<U>(
        &self,
        body: &mut dyn FnMut(&dyn SqlSession) -> Result<U, StoreError>,
    ) -> Result<U, StoreError> {
        (*self).transaction(body)
    }

    fn total_changes(&self) -> u64 {
        (*self).total_changes()
    }
}

/// One append-only queue-event row ready to bind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueEventRow {
    pub at_ms: i64,
    pub kind: String,
    pub pr: Option<i64>,
    pub generation: Option<i64>,
    pub source: String,
    pub actor: Option<String>,
    pub request_id: Option<String>,
    pub a: Option<String>,
    pub b: Option<String>,
    pub c: Option<String>,
    pub s: Option<String>,
    pub detail_json: String,
}

/// One diagnostic delivery attempt. Kept separate from the unique
/// `delivery_receipts` row so a duplicate attempt never overwrites the
/// original acceptance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryAttempt {
    pub delivery_id: String,
    pub at_ms: i64,
    pub event: Option<String>,
    pub action: Option<String>,
    pub result: String,
}

/// Original webhook metadata written with the acceptance receipt. Passing it
/// through the same transaction means a committed receipt always carries its
/// event/action; a crash cannot strand a metadata-less receipt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReceiptMeta {
    pub event: Option<String>,
    pub action: Option<String>,
}

/// The persisted repository snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateRecord {
    pub generation: u64,
    pub state_json: String,
    pub updated_at_ms: i64,
}

/// A transition that must be delivered after the state commit is durable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTransition {
    /// Idempotency key. A second enqueue with the same key is ignored.
    pub dedupe_key: String,
    /// Opaque command kind consumed by the pipeline.
    pub kind: String,
    /// Opaque command payload consumed by the pipeline.
    pub payload_json: String,
    /// Earliest time at which the command may be claimed.
    pub available_at_ms: i64,
}

/// One atomic inbound-event commit.
///
/// `delivery_id` is the GitHub webhook delivery UUID. It is the deduplication
/// key: after a successful commit, replaying the same delivery returns
/// [`CommitOutcome::DuplicateDelivery`] and changes nothing.
#[derive(Clone, Debug)]
pub struct InboundCommit {
    pub delivery_id: String,
    pub received_at_ms: i64,
    /// `None` skips the fence check (used only for the first event / bootstrap).
    pub expected_generation: Option<u64>,
    pub new_generation: u64,
    pub state_json: String,
    pub outbox: Vec<PendingTransition>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    Committed { generation: u64, enqueued: usize },
    DuplicateDelivery,
}

/// A leased outbox row. The lease makes execution restart-safe: if the process
/// dies after claiming, the row becomes claimable again after `lease_until_ms`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxItem {
    pub seq: i64,
    pub dedupe_key: String,
    pub kind: String,
    pub payload_json: String,
    pub available_at_ms: i64,
    pub attempts: u32,
    pub lease_until_ms: i64,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    Backend(String),
    DuplicateDelivery,
    GenerationMismatch { expected: u64, actual: u64 },
    GenerationRegression { current: u64, requested: u64 },
    TooLarge { field: &'static str, limit: usize },
    InvalidValue(&'static str),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backend(message) => write!(f, "sqlite backend error: {message}"),
            Self::DuplicateDelivery => write!(f, "duplicate webhook delivery"),
            Self::GenerationMismatch { expected, actual } => {
                write!(
                    f,
                    "generation mismatch: expected {expected}, actual {actual}"
                )
            }
            Self::GenerationRegression { current, requested } => {
                write!(
                    f,
                    "generation regression: current {current}, requested {requested}"
                )
            }
            Self::TooLarge { field, limit } => {
                write!(f, "{field} exceeds the {limit}-byte limit")
            }
            Self::InvalidValue(field) => write!(f, "invalid {field}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// Storage facade. The backend is injected so the SQL logic can be tested
/// against a native SQLite connection while production uses Durable Object
/// SQLite.
pub struct SqlStore<B> {
    backend: B,
    meter: std::sync::Mutex<crate::orchestration::WriteMeter>,
    /// Replay-safe read progress, valid only against the exact SQLite revision.
    pub(crate) observed: std::sync::Mutex<Option<(u64, crate::orchestration::Snapshot)>>,
}

impl<B: SqlExecutor> SqlStore<B> {
    /// Opens (or reopens) the store and applies idempotent schema migrations.
    pub fn open(backend: B) -> Result<Self, StoreError> {
        let store = Self {
            backend,
            meter: Default::default(),
            observed: Default::default(),
        };
        store.ensure_schema()?;
        Ok(store)
    }

    /// Applies the idempotent schema. Exposed so a runtime that drops the whole
    /// store (Cloudflare `deleteAll`) can leave empty tables behind for the
    /// next request instead of a transient missing-table error.
    pub fn ensure_schema(&self) -> Result<(), StoreError> {
        for statement in SCHEMA {
            self.backend.execute(statement, &[])?;
        }
        for statement in DROPPED_INDEXES {
            self.backend.execute(statement, &[])?;
        }
        for (table, column, declaration) in MIGRATION_COLUMNS {
            add_column_if_missing(&self.backend, table, column, declaration)?;
        }
        Ok(())
    }

    pub(crate) fn sample_writes(
        &self,
        previous: Option<crate::orchestration::WriteBudget>,
        now: u64,
    ) -> crate::orchestration::WriteBudget {
        self.meter.lock().unwrap().sample(previous, now)
    }

    /// A genuine provider alarm write (not a native in-process timer).
    pub fn record_alarm_set(&self, now: u64) {
        self.meter.lock().unwrap().record(now, 0, 1, "alarm");
    }

    pub(crate) fn record_sql(&self, now: u64, before: u64, operation: &str, folded: bool) {
        let rows = self.total_changes().saturating_sub(before);
        let mut meter = self.meter.lock().unwrap();
        if folded {
            meter.committed();
        }
        meter.record(now, rows, 0, operation);
    }

    /// Returns the persisted snapshot, or `None` before the first commit.
    ///
    /// A Cloudflare retention purge deletes the Durable Object's whole
    /// storage, which also drops the SQL tables. Recreate the idempotent
    /// schema once on a read failure so the next delivery starts a fresh
    /// repository instead of failing on a missing table.
    pub fn load_state(&self) -> Result<Option<StateRecord>, StoreError> {
        match self.query_state() {
            Ok(state) => Ok(state),
            Err(_) => {
                self.ensure_schema()?;
                self.query_state()
            }
        }
    }

    fn query_state(&self) -> Result<Option<StateRecord>, StoreError> {
        let rows = self.backend.query(
            "SELECT generation, state_json, updated_at_ms \
             FROM repository_state WHERE singleton = 1",
            &[],
        )?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        Ok(Some(StateRecord {
            generation: to_u64(row.integer(0)?, "generation")?,
            state_json: row.text(1)?.to_string(),
            updated_at_ms: row.integer(2)?,
        }))
    }

    /// Alarm-only checkpoint. The caller serializes access with inbound commits.
    pub fn save_checkpoint(&self, record: StateRecord) -> Result<(), StoreError> {
        if record.state_json.len() > MAX_STATE_JSON_BYTES {
            return Err(StoreError::TooLarge {
                field: "state_json",
                limit: MAX_STATE_JSON_BYTES,
            });
        }
        let written = self.backend.execute(
            "UPDATE repository_state SET generation = ?, state_json = ?, updated_at_ms = ? \
             WHERE singleton = 1 AND generation < ?",
            &[
                to_i64(record.generation, "generation")?.into(),
                record.state_json.into(),
                record.updated_at_ms.into(),
                to_i64(record.generation, "generation")?.into(),
            ],
        )?;
        if written != 1 {
            return Err(StoreError::Backend("checkpoint fence failed".into()));
        }
        Ok(())
    }

    /// Atomically accepts an inbound delivery and stores state plus outbox.
    ///
    /// Order inside the transaction:
    /// 1. `INSERT OR IGNORE` the delivery marker; zero inserted rows means the
    ///    delivery was already committed, so the whole transaction is rolled
    ///    back as [`StoreError::DuplicateDelivery`].
    /// 2. Check the state generation fence.
    /// 3. Upsert the opaque state document.
    /// 4. Insert outbox rows with unique `dedupe_key`s.
    ///
    /// The delivery marker and state write are therefore inseparable: a crash
    /// cannot record a delivery without committing its state, or commit state
    /// without recording the delivery.
    pub fn commit_inbound(&self, commit: InboundCommit) -> Result<CommitOutcome, StoreError> {
        self.commit_inbound_inner(commit, None, false)
    }

    /// Accept an inbound delivery and write its event/action plus the
    /// `processed` diagnostic attempt in the same transaction as the receipt
    /// and state. A replay never updates the original receipt.
    ///
    /// The runtime no longer calls this path: generic receipt/diagnostic rows
    /// are not part of the write budget. The legacy tables and this helper are
    /// retained for older readers and for upgrade fixtures.
    pub fn commit_inbound_meta(
        &self,
        commit: InboundCommit,
        meta: &ReceiptMeta,
    ) -> Result<CommitOutcome, StoreError> {
        self.commit_inbound_inner(commit, Some(meta), false)
    }

    /// Commit accepted state without creating a delivery receipt or attempt
    /// row. Ingress deduplication now relies on the encoded snapshot bytes:
    /// an exact replay that changes nothing never reaches this call.
    pub fn commit_state(&self, commit: InboundCommit) -> Result<CommitOutcome, StoreError> {
        self.commit_inbound_inner(commit, None, true)
    }

    fn commit_inbound_inner(
        &self,
        commit: InboundCommit,
        meta: Option<&ReceiptMeta>,
        receipt_free: bool,
    ) -> Result<CommitOutcome, StoreError> {
        validate_commit(&commit)?;
        let new_generation = to_i64(commit.new_generation, "new_generation")?;
        let received_at_ms = commit.received_at_ms;

        self.backend.transaction(&mut |tx| {
            if !receipt_free {
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO delivery_receipts \
                     (delivery_id, received_at_ms, event, action, result) \
                     VALUES (?, ?, ?, ?, 'processed')",
                    &[
                        SqlValue::Text(commit.delivery_id.clone()),
                        SqlValue::Integer(received_at_ms),
                        optional_text(meta.and_then(|meta| meta.event.as_deref())),
                        optional_text(meta.and_then(|meta| meta.action.as_deref())),
                    ],
                )?;
                if inserted == 0 {
                    return Err(StoreError::DuplicateDelivery);
                }
                if let Some(meta) = meta {
                    // Diagnostic only, but written atomically so an accepted
                    // delivery never appears in the log without its metadata.
                    tx.execute(
                        "INSERT INTO delivery_attempts \
                         (delivery_id, at_ms, event, action, result) \
                         VALUES (?, ?, ?, ?, 'processed')",
                        &[
                            SqlValue::Text(commit.delivery_id.clone()),
                            SqlValue::Integer(received_at_ms),
                            optional_text(meta.event.as_deref()),
                            optional_text(meta.action.as_deref()),
                        ],
                    )?;
                }
            }
            let actual = current_generation(tx)?;
            if let Some(expected) = commit.expected_generation {
                if actual != expected {
                    return Err(StoreError::GenerationMismatch { expected, actual });
                }
            }
            if new_generation < to_i64(actual, "current_generation")? {
                return Err(StoreError::GenerationRegression {
                    current: actual,
                    requested: commit.new_generation,
                });
            }

            tx.execute(
                "INSERT INTO repository_state \
                 (singleton, generation, state_json, updated_at_ms) VALUES (1, ?, ?, ?) \
                 ON CONFLICT(singleton) DO UPDATE SET \
                 generation = excluded.generation, \
                 state_json = excluded.state_json, \
                 updated_at_ms = excluded.updated_at_ms",
                &[
                    SqlValue::Integer(new_generation),
                    SqlValue::Text(commit.state_json.clone()),
                    SqlValue::Integer(received_at_ms),
                ],
            )?;

            let mut enqueued = 0usize;
            for item in &commit.outbox {
                let rows = tx.execute(
                    "INSERT OR IGNORE INTO outbox \
                     (dedupe_key, kind, payload_json, available_at_ms, attempts, \
                      lease_until_ms, last_error, created_at_ms) \
                     VALUES (?, ?, ?, ?, 0, NULL, NULL, ?)",
                    &[
                        SqlValue::Text(item.dedupe_key.clone()),
                        SqlValue::Text(item.kind.clone()),
                        SqlValue::Text(item.payload_json.clone()),
                        SqlValue::Integer(item.available_at_ms),
                        SqlValue::Integer(received_at_ms),
                    ],
                )?;
                // A duplicate dedupe_key means a retried event already
                // enqueued the same command; ignoring it is intentional and
                // keeps the retry idempotent.
                enqueued += rows;
            }

            Ok(CommitOutcome::Committed {
                generation: commit.new_generation,
                enqueued,
            })
        })
    }

    /// Claims up to `limit` due outbox rows and leases them until
    /// `now_ms + lease_ms`. A row currently leased by another execution is
    /// skipped until its lease expires.
    ///
    /// The SELECT and UPDATEs run in one synchronous transaction, so two
    /// concurrent claim calls cannot take the same row.
    pub fn claim_due(
        &self,
        now_ms: i64,
        limit: usize,
        lease_ms: i64,
    ) -> Result<Vec<OutboxItem>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if lease_ms <= 0 {
            return Err(StoreError::InvalidValue("lease_ms"));
        }
        let limit = limit.min(MAX_CLAIM_BATCH);
        let lease_until_ms = now_ms
            .checked_add(lease_ms)
            .ok_or(StoreError::InvalidValue("lease_ms"))?;

        self.backend.transaction(&mut |tx| {
            let rows = tx.query(
                "SELECT seq, dedupe_key, kind, payload_json, available_at_ms, attempts, \
                        last_error \
                 FROM outbox \
                 WHERE available_at_ms <= ? \
                   AND (lease_until_ms IS NULL OR lease_until_ms <= ?) \
                 ORDER BY available_at_ms ASC, seq ASC \
                 LIMIT ?",
                &[
                    SqlValue::Integer(now_ms),
                    SqlValue::Integer(now_ms),
                    SqlValue::Integer(limit as i64),
                ],
            )?;

            let mut items = Vec::with_capacity(rows.len());
            for row in rows {
                let seq = row.integer(0)?;
                let attempts = to_u32(row.integer(5)?, "attempts")?;
                let updated = tx.execute(
                    "UPDATE outbox SET lease_until_ms = ?, attempts = attempts + 1 \
                     WHERE seq = ? AND (lease_until_ms IS NULL OR lease_until_ms <= ?)",
                    &[
                        SqlValue::Integer(lease_until_ms),
                        SqlValue::Integer(seq),
                        SqlValue::Integer(now_ms),
                    ],
                )?;
                if updated != 1 {
                    // The row was claimed by a nested/reentrant caller; skip
                    // it rather than returning an unleased item.
                    continue;
                }
                items.push(OutboxItem {
                    seq,
                    dedupe_key: row.text(1)?.to_string(),
                    kind: row.text(2)?.to_string(),
                    payload_json: row.text(3)?.to_string(),
                    available_at_ms: row.integer(4)?,
                    attempts: attempts
                        .checked_add(1)
                        .ok_or(StoreError::InvalidValue("attempts"))?,
                    lease_until_ms,
                    last_error: row.optional_text(6)?.map(str::to_string),
                });
            }
            Ok(items)
        })
    }

    /// Removes a completed outbox row. Returns false if it was already gone.
    pub fn complete(&self, seq: i64) -> Result<bool, StoreError> {
        let rows = self.backend.execute(
            "DELETE FROM outbox WHERE seq = ?",
            &[SqlValue::Integer(seq)],
        )?;
        Ok(rows == 1)
    }

    /// Releases a failed attempt and makes it claimable again at
    /// `retry_at_ms`. The attempt counter was already incremented by
    /// [`Self::claim_due`], so callers can implement their own backoff.
    pub fn reschedule(&self, seq: i64, retry_at_ms: i64, error: &str) -> Result<bool, StoreError> {
        let rows = self.backend.execute(
            "UPDATE outbox SET lease_until_ms = NULL, available_at_ms = ?, last_error = ? \
             WHERE seq = ?",
            &[
                SqlValue::Integer(retry_at_ms),
                SqlValue::Text(error.to_string()),
                SqlValue::Integer(seq),
            ],
        )?;
        Ok(rows == 1)
    }

    /// The earliest time at which the DO should wake. Leased rows wake at
    /// lease expiry; otherwise the next `available_at_ms` is used.
    pub fn next_scheduled_at(&self) -> Result<Option<i64>, StoreError> {
        let rows = self.backend.query(
            "SELECT MIN(CASE \
                 WHEN lease_until_ms IS NOT NULL AND lease_until_ms > available_at_ms \
                 THEN lease_until_ms \
                 ELSE available_at_ms \
              END) FROM outbox",
            &[],
        )?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        row.optional_integer(0)
    }

    /// Read-only access to the SQL backend for the read-model queries.
    pub(crate) fn backend(&self) -> &B {
        &self.backend
    }

    /// Cumulative backend write counter, used only to fold diagnostics into a
    /// checkpoint that is already being written.
    pub fn total_changes(&self) -> u64 {
        self.backend.total_changes()
    }

    /// True when the stored operational document already equals `state_json`.
    /// Lets a caller skip work that would only rewrite identical bytes.
    pub fn state_json_equals(&self, state_json: &str) -> Result<bool, StoreError> {
        Ok(self
            .load_state()?
            .is_some_and(|record| record.state_json == state_json))
    }

    /// Number of rows still waiting for successful delivery.
    pub fn pending_count(&self) -> Result<u64, StoreError> {
        let rows = self.backend.query("SELECT COUNT(*) FROM outbox", &[])?;
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        to_u64(row.integer(0)?, "pending_count")
    }
}

impl<B: SqlExecutor> SqlStore<B> {
    /// One atomic state checkpoint plus the events produced by the transition
    /// that produced the state. The caller serializes access with inbound
    /// commits and must not hold this across an `await`.
    pub fn checkpoint_with_events(
        &self,
        record: StateRecord,
        events: &[QueueEventRow],
    ) -> Result<(), StoreError> {
        self.checkpoint_with_evidence(record, events, None)
    }

    pub(crate) fn checkpoint_with_evidence(
        &self,
        record: StateRecord,
        events: &[QueueEventRow],
        evidence: Option<(u64, u64, &mergespan_core::BaseCheckFailure)>,
    ) -> Result<(), StoreError> {
        if record.state_json.len() > MAX_STATE_JSON_BYTES {
            return Err(StoreError::TooLarge {
                field: "state_json",
                limit: MAX_STATE_JSON_BYTES,
            });
        }
        let generation = to_i64(record.generation, "generation")?;
        let at_ms = record.updated_at_ms;

        self.backend.transaction(&mut |tx| {
            // Operational state that is byte-identical does not need a new
            // generation or timestamp. Events and check-failure evidence are
            // never suppressed: they still force the write below.
            if events.is_empty() && evidence.is_none() {
                let current = tx.query(
                    "SELECT state_json FROM repository_state WHERE singleton = 1",
                    &[],
                )?;
                if current.first().is_some_and(|row| {
                    row.text(0)
                        .is_ok_and(|json| json == record.state_json.as_str())
                }) {
                    return Ok(());
                }
            }
            // Upsert so the first console reconcile can create the state row;
            // the generation predicate keeps the same monotonic fence once it
            // exists.
            let written = tx.execute(
                "INSERT INTO repository_state \
                 (singleton, generation, state_json, updated_at_ms) VALUES (1, ?, ?, ?) \
                 ON CONFLICT(singleton) DO UPDATE SET \
                 generation = excluded.generation, \
                 state_json = excluded.state_json, \
                 updated_at_ms = excluded.updated_at_ms \
                 WHERE excluded.generation > repository_state.generation",
                &[
                    SqlValue::Integer(generation),
                    SqlValue::Text(record.state_json.clone()),
                    SqlValue::Integer(at_ms),
                ],
            )?;
            if written != 1 {
                return Err(StoreError::Backend("checkpoint fence failed".into()));
            }
            for event in events {
                tx.execute(
                    "INSERT INTO queue_events \
                     (at_ms, kind, pr, generation, source, actor, request_id, a, b, c, s, \
                      detail_json) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    &[
                        SqlValue::Integer(event.at_ms),
                        SqlValue::Text(event.kind.clone()),
                        optional_integer(event.pr),
                        optional_integer(event.generation),
                        SqlValue::Text(event.source.clone()),
                        optional_text(event.actor.as_deref()),
                        optional_text(event.request_id.as_deref()),
                        optional_text(event.a.as_deref()),
                        optional_text(event.b.as_deref()),
                        optional_text(event.c.as_deref()),
                        optional_text(event.s.as_deref()),
                        SqlValue::Text(event.detail_json.clone()),
                    ],
                )?;
            }
            if let Some((pr, generation, evidence)) = evidence {
                // Only enrich the named failed-check decision for this candidate.
                tx.execute(
                    "UPDATE queue_events \
                     SET detail_json = json_set(detail_json, '$.base_check_failure', json(?)) \
                     WHERE pr = ? AND generation = ? AND kind = 'dequeued' AND source = 'system' \
                       AND json_extract(detail_json, '$.reason') = 'check_failed' \
                       AND json_extract(detail_json, '$.failing_check') = ? \
                       AND json_type(detail_json, '$.base_check_failure') IS NULL",
                    &[
                        SqlValue::Text(
                            serde_json::to_string(evidence)
                                .map_err(|_| StoreError::InvalidValue("base_check_failure"))?,
                        ),
                        SqlValue::Integer(to_i64(pr, "pr")?),
                        SqlValue::Integer(to_i64(generation, "generation")?),
                        SqlValue::Text(evidence.name.clone()),
                    ],
                )?;
            }
            Ok(())
        })
    }

    /// Fill the receipt's event and action columns after an acceptance. Only
    /// null columns are filled: a replay or a legacy row is never rewritten.
    pub fn record_receipt_metadata(
        &self,
        delivery_id: &str,
        event: Option<&str>,
        action: Option<&str>,
    ) -> Result<(), StoreError> {
        self.backend.execute(
            "UPDATE delivery_receipts SET event = COALESCE(event, ?), \
             action = COALESCE(action, ?) WHERE delivery_id = ?",
            &[
                optional_text(event),
                optional_text(action),
                SqlValue::Text(delivery_id.to_owned()),
            ],
        )?;
        Ok(())
    }

    /// True when an acceptance receipt already records `delivery_id`.
    ///
    /// Used by comment acceptance to preserve idempotent replay even when the
    /// pending-comment capacity is currently full.
    pub fn delivery_receipt_exists(&self, delivery_id: &str) -> Result<bool, StoreError> {
        let rows = self.backend.query(
            "SELECT 1 FROM delivery_receipts WHERE delivery_id = ? LIMIT 1",
            &[SqlValue::Text(delivery_id.to_owned())],
        )?;
        Ok(!rows.is_empty())
    }

    /// Append-only diagnostic log for a delivery attempt that was not
    /// accepted. The acceptance receipt keeps its own unique row; a duplicate
    /// attempt never overwrites it.
    pub fn record_delivery_attempt(&self, attempt: DeliveryAttempt) -> Result<(), StoreError> {
        validate_delivery_attempt(&attempt)?;
        self.backend.execute(
            "INSERT INTO delivery_attempts \
             (delivery_id, at_ms, event, action, result) VALUES (?, ?, ?, ?, ?)",
            &[
                SqlValue::Text(attempt.delivery_id),
                SqlValue::Integer(attempt.at_ms),
                optional_text(attempt.event.as_deref()),
                optional_text(attempt.action.as_deref()),
                SqlValue::Text(attempt.result),
            ],
        )?;
        Ok(())
    }

    /// Delete at most `limit` retained events and delivery attempts older
    /// than their cutoffs. Idempotent and safe to run in small alarm batches.
    pub fn prune_history(
        &self,
        events_before_ms: i64,
        attempts_before_ms: i64,
        limit: usize,
    ) -> Result<u64, StoreError> {
        if limit == 0 {
            return Ok(0);
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.backend.transaction(&mut |tx| {
            let events = tx.execute(
                "DELETE FROM queue_events WHERE id IN \
                 (SELECT id FROM queue_events WHERE at_ms < ? ORDER BY at_ms ASC, id ASC LIMIT ?)",
                &[
                    SqlValue::Integer(events_before_ms),
                    SqlValue::Integer(limit),
                ],
            )?;
            let attempts = tx.execute(
                "DELETE FROM delivery_attempts WHERE id IN \
                 (SELECT id FROM delivery_attempts WHERE at_ms < ? ORDER BY at_ms ASC, id ASC \
                  LIMIT ?)",
                &[
                    SqlValue::Integer(attempts_before_ms),
                    SqlValue::Integer(limit),
                ],
            )?;
            // Receipts are the dedupe source of truth and are not history: a
            // receipt is never deleted by this maintenance pass.
            Ok((events + attempts) as u64)
        })
    }

    /// Removes all repository data in one transaction. Used at the retention
    /// deadline when an authoritative check confirms the App is absent. After
    /// this call, `load_state()` returns `None` and a fresh event will
    /// initialize a new snapshot.
    pub fn purge_repository(&self) -> Result<(), StoreError> {
        self.backend.transaction(&mut |tx| {
            tx.execute("DELETE FROM outbox", &[])?;
            tx.execute("DELETE FROM queue_events", &[])?;
            tx.execute("DELETE FROM delivery_attempts", &[])?;
            tx.execute("DELETE FROM delivery_receipts", &[])?;
            tx.execute("DELETE FROM repository_state", &[])?;
            Ok(())
        })
    }
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS repository_state (
         singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
         generation INTEGER NOT NULL,
         state_json TEXT NOT NULL,
         updated_at_ms INTEGER NOT NULL
     )",
    "CREATE TABLE IF NOT EXISTS delivery_receipts (
         delivery_id TEXT PRIMARY KEY,
         received_at_ms INTEGER NOT NULL
     ) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS delivery_attempts (
         id INTEGER PRIMARY KEY AUTOINCREMENT,
         delivery_id TEXT NOT NULL,
         at_ms INTEGER NOT NULL,
         event TEXT,
         action TEXT,
         result TEXT NOT NULL
     )",
    "CREATE TABLE IF NOT EXISTS queue_events (
         id INTEGER PRIMARY KEY AUTOINCREMENT,
         at_ms INTEGER NOT NULL,
         kind TEXT NOT NULL,
         pr INTEGER,
         generation INTEGER,
         source TEXT NOT NULL,
         actor TEXT,
         request_id TEXT,
         a TEXT,
         b TEXT,
         c TEXT,
         s TEXT,
         detail_json TEXT NOT NULL
     )",
    "CREATE INDEX IF NOT EXISTS queue_events_at_idx ON queue_events (at_ms)",
    "CREATE INDEX IF NOT EXISTS queue_events_at_id_idx ON queue_events (at_ms, id)",
    "CREATE INDEX IF NOT EXISTS queue_events_pr_at_idx ON queue_events (pr, at_ms)",
    "CREATE INDEX IF NOT EXISTS queue_events_pr_at_id_desc_idx      ON queue_events (pr, at_ms DESC, id DESC)",
    "CREATE TABLE IF NOT EXISTS outbox (
         seq INTEGER PRIMARY KEY AUTOINCREMENT,
         dedupe_key TEXT NOT NULL UNIQUE,
         kind TEXT NOT NULL,
         payload_json TEXT NOT NULL,
         available_at_ms INTEGER NOT NULL,
         attempts INTEGER NOT NULL DEFAULT 0,
         lease_until_ms INTEGER,
         last_error TEXT,
         created_at_ms INTEGER NOT NULL
     )",
    "CREATE INDEX IF NOT EXISTS outbox_due_idx \
     ON outbox (available_at_ms, lease_until_ms)",
    "CREATE INDEX IF NOT EXISTS delivery_attempts_at_idx ON delivery_attempts (at_ms)",
];

/// Idempotent removal of indexes with no query plan that uses them against a
/// populated database. Constraint-backed indexes are untouched and no table
/// is rebuilt. `queue_events_at_id_idx` and `queue_events_pr_at_id_desc_idx`
/// stay: stats names them with `INDEXED BY`. `queue_events_pr_at_idx` serves
/// the events page. The four sha/hint indexes and the receipt timestamp index
/// are not referenced by any retained query.
const DROPPED_INDEXES: &[&str] = &[
    "DROP INDEX IF EXISTS queue_events_a_idx",
    "DROP INDEX IF EXISTS queue_events_b_idx",
    "DROP INDEX IF EXISTS queue_events_c_idx",
    "DROP INDEX IF EXISTS queue_events_s_idx",
    "DROP INDEX IF EXISTS delivery_receipts_received_idx",
];

/// Columns added to pre-existing tables. SQLite has no `ADD COLUMN IF NOT
/// EXISTS`, so each is applied only when `pragma_table_info` lacks it.
const MIGRATION_COLUMNS: &[(&str, &str, &str)] = &[
    ("delivery_receipts", "event", "TEXT"),
    ("delivery_receipts", "action", "TEXT"),
    ("delivery_receipts", "result", "TEXT"),
];

fn validate_commit(commit: &InboundCommit) -> Result<(), StoreError> {
    if commit.delivery_id.is_empty() || commit.delivery_id.len() > 128 {
        return Err(StoreError::InvalidValue("delivery_id"));
    }
    if commit.state_json.len() > MAX_STATE_JSON_BYTES {
        return Err(StoreError::TooLarge {
            field: "state_json",
            limit: MAX_STATE_JSON_BYTES,
        });
    }
    if commit.outbox.len() > MAX_OUTBOX_ITEMS_PER_COMMIT {
        return Err(StoreError::TooLarge {
            field: "outbox",
            limit: MAX_OUTBOX_ITEMS_PER_COMMIT,
        });
    }
    for item in &commit.outbox {
        if item.dedupe_key.is_empty() || item.dedupe_key.len() > 256 {
            return Err(StoreError::InvalidValue("dedupe_key"));
        }
        if item.kind.is_empty() || item.kind.len() > 64 {
            return Err(StoreError::InvalidValue("kind"));
        }
        if item.payload_json.len() > MAX_STATE_JSON_BYTES {
            return Err(StoreError::TooLarge {
                field: "outbox.payload_json",
                limit: MAX_STATE_JSON_BYTES,
            });
        }
    }
    Ok(())
}

fn current_generation(session: &dyn SqlSession) -> Result<u64, StoreError> {
    let rows = session.query(
        "SELECT generation FROM repository_state WHERE singleton = 1",
        &[],
    )?;
    match rows.first() {
        Some(row) => to_u64(row.integer(0)?, "generation"),
        None => Ok(0),
    }
}

fn to_i64(value: u64, field: &'static str) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidValue(field))
}

fn to_u64(value: i64, field: &'static str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::InvalidValue(field))
}

fn to_u32(value: i64, field: &'static str) -> Result<u32, StoreError> {
    u32::try_from(value).map_err(|_| StoreError::InvalidValue(field))
}

fn optional_integer(value: Option<i64>) -> SqlValue {
    value.map_or(SqlValue::Null, SqlValue::Integer)
}

fn optional_text(value: Option<&str>) -> SqlValue {
    value.map_or(SqlValue::Null, |value| SqlValue::Text(value.to_owned()))
}

fn add_column_if_missing(
    backend: &impl SqlSession,
    table: &str,
    column: &str,
    declaration: &str,
) -> Result<(), StoreError> {
    let rows = backend.query(&format!("PRAGMA table_info({table})"), &[])?;
    let exists = rows
        .iter()
        .any(|row| row.optional_text(1).is_ok_and(|name| name == Some(column)));
    if exists {
        return Ok(());
    }
    backend.execute(
        &format!("ALTER TABLE {table} ADD COLUMN {column} {declaration}"),
        &[],
    )?;
    Ok(())
}

fn validate_delivery_attempt(attempt: &DeliveryAttempt) -> Result<(), StoreError> {
    if attempt.delivery_id.is_empty() || attempt.delivery_id.len() > 128 {
        return Err(StoreError::InvalidValue("delivery_id"));
    }
    if !matches!(
        attempt.result.as_str(),
        "processed" | "duplicate" | "ignored" | "busy"
    ) {
        return Err(StoreError::InvalidValue("result"));
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use rusqlite::types::{Value as RusqliteValue, ValueRef};
    use rusqlite::{params_from_iter, Connection};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TestDb {
        conn: Connection,
        path: Option<PathBuf>,
    }

    impl TestDb {
        fn memory() -> Self {
            Self {
                conn: Connection::open_in_memory().expect("open in-memory sqlite"),
                path: None,
            }
        }

        fn file() -> Self {
            let path = temp_db_path();
            let conn = Connection::open(&path).expect("open file sqlite");
            Self {
                conn,
                path: Some(path),
            }
        }

        fn reopen(&self) -> Self {
            let path = self.path.as_ref().expect("file database");
            Self {
                conn: Connection::open(path).expect("reopen sqlite"),
                path: Some(path.clone()),
            }
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            if let Some(path) = self.path.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn temp_db_path() -> PathBuf {
        let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "mergespan-cloudflare-sql-{}-{n}.sqlite",
            std::process::id()
        ))
    }

    fn rusqlite_value(value: &SqlValue) -> RusqliteValue {
        match value {
            SqlValue::Null => RusqliteValue::Null,
            SqlValue::Integer(value) => RusqliteValue::Integer(*value),
            SqlValue::Text(value) => RusqliteValue::Text(value.clone()),
            SqlValue::Blob(value) => RusqliteValue::Blob(value.clone()),
        }
    }

    fn sql_value(value: ValueRef<'_>) -> SqlValue {
        match value {
            ValueRef::Null => SqlValue::Null,
            ValueRef::Integer(value) => SqlValue::Integer(value),
            ValueRef::Real(value) => SqlValue::Integer(value as i64),
            ValueRef::Text(value) => SqlValue::Text(String::from_utf8_lossy(value).into_owned()),
            ValueRef::Blob(value) => SqlValue::Blob(value.to_vec()),
        }
    }

    fn execute(conn: &Connection, sql: &str, params: &[SqlValue]) -> Result<usize, StoreError> {
        let mut statement = conn
            .prepare(sql)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        statement
            .execute(params_from_iter(params.iter().map(rusqlite_value)))
            .map_err(|error| StoreError::Backend(error.to_string()))
    }

    fn query(conn: &Connection, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StoreError> {
        let mut statement = conn
            .prepare(sql)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        let columns = statement.column_count();
        let rows = statement
            .query_map(params_from_iter(params.iter().map(rusqlite_value)), |row| {
                let mut values = Vec::with_capacity(columns);
                for index in 0..columns {
                    values.push(sql_value(row.get_ref(index)?));
                }
                Ok(SqlRow::new(values))
            })
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| StoreError::Backend(error.to_string()))
    }

    impl SqlSession for Connection {
        fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<usize, StoreError> {
            execute(self, sql, params)
        }

        fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StoreError> {
            query(self, sql, params)
        }
    }

    impl SqlSession for rusqlite::Transaction<'_> {
        fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<usize, StoreError> {
            execute(self, sql, params)
        }

        fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StoreError> {
            query(self, sql, params)
        }
    }

    impl SqlExecutor for Connection {
        fn total_changes(&self) -> u64 {
            Connection::total_changes(self)
        }

        fn transaction<T>(
            &self,
            body: &mut dyn FnMut(&dyn SqlSession) -> Result<T, StoreError>,
        ) -> Result<T, StoreError> {
            let tx = self
                .unchecked_transaction()
                .map_err(|error| StoreError::Backend(error.to_string()))?;
            match body(&tx) {
                Ok(value) => {
                    tx.commit()
                        .map_err(|error| StoreError::Backend(error.to_string()))?;
                    Ok(value)
                }
                Err(error) => {
                    drop(tx);
                    Err(error)
                }
            }
        }
    }

    impl SqlSession for TestDb {
        fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<usize, StoreError> {
            execute(&self.conn, sql, params)
        }

        fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StoreError> {
            query(&self.conn, sql, params)
        }
    }

    impl SqlExecutor for TestDb {
        fn total_changes(&self) -> u64 {
            self.conn.total_changes()
        }

        fn transaction<T>(
            &self,
            body: &mut dyn FnMut(&dyn SqlSession) -> Result<T, StoreError>,
        ) -> Result<T, StoreError> {
            self.conn.transaction(body)
        }
    }

    fn state(generation: u64, json: &str, now_ms: i64) -> StateRecord {
        StateRecord {
            generation,
            state_json: json.to_string(),
            updated_at_ms: now_ms,
        }
    }

    fn transition(key: &str, available_at_ms: i64) -> PendingTransition {
        PendingTransition {
            dedupe_key: key.to_string(),
            kind: "test.command".to_string(),
            payload_json: format!("{{\"key\":\"{key}\"}}"),
            available_at_ms,
        }
    }

    #[test]
    fn schema_is_idempotent() {
        let db = TestDb::memory();
        SqlStore::open(db).expect("first open");
        // The first store is gone; opening the same connection again is not
        // possible because it was moved, so use a file instead.
        let db = TestDb::file();
        {
            SqlStore::open(&db).expect("first file open");
        }
        SqlStore::open(&db).expect("second file open");
    }

    #[test]
    fn populated_old_schema_keeps_rows_and_drops_only_unused_indexes() {
        let db = TestDb::file();
        {
            SqlStore::open(&db).expect("create current schema");
        }
        // Recreate the indexes an older binary created, and add populated
        // history the old schema must keep readable.
        for sql in [
            "CREATE INDEX queue_events_a_idx ON queue_events (a)",
            "CREATE INDEX queue_events_b_idx ON queue_events (b)",
            "CREATE INDEX queue_events_c_idx ON queue_events (c)",
            "CREATE INDEX queue_events_s_idx ON queue_events (s)",
            "CREATE INDEX delivery_receipts_received_idx ON delivery_receipts (received_at_ms)",
        ] {
            execute(&db.conn, sql, &[]).expect("old index");
        }
        execute(
            &db.conn,
            "INSERT INTO queue_events (at_ms, kind, source, detail_json) VALUES (1, 'old', 'system', '{}')",
            &[],
        )
        .expect("old event");
        execute(
            &db.conn,
            "INSERT INTO queue_events (at_ms, kind, source, detail_json) VALUES (?, 'recent', 'system', '{}')",
            &[SqlValue::Integer(90 * 24 * 60 * 60 * 1000 + 1)],
        )
        .expect("recent event");

        let store = SqlStore::open(&db).expect("old database opens");
        let rows = query(&db.conn, "PRAGMA index_list(queue_events)", &[]).unwrap();
        let names: Vec<String> = rows
            .iter()
            .map(|row| row.text(1).unwrap().to_owned())
            .collect();
        for dropped in [
            "queue_events_a_idx",
            "queue_events_b_idx",
            "queue_events_c_idx",
            "queue_events_s_idx",
        ] {
            assert!(!names.iter().any(|name| name == dropped), "{names:?}");
        }
        assert!(names.iter().any(|name| name == "queue_events_at_id_idx"));
        assert!(names
            .iter()
            .any(|name| name == "queue_events_pr_at_id_desc_idx"));

        // Ninety-day retention still removes only the older row.
        let deleted = store
            .prune_history(90 * 24 * 60 * 60 * 1000, 90 * 24 * 60 * 60 * 1000, 100)
            .unwrap();
        assert_eq!(deleted, 1);
        let kept = query(&db.conn, "SELECT kind FROM queue_events ORDER BY id", &[]).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].text(0).unwrap(), "recent");
    }

    #[test]
    fn unused_non_constraint_indexes_are_dropped_idempotently() {
        let db = TestDb::file();
        {
            SqlStore::open(&db).expect("first open");
        }
        SqlStore::open(&db).expect("second open");
        for table in ["queue_events", "delivery_receipts"] {
            let rows = query(&db.conn, &format!("PRAGMA index_list({table})"), &[]).unwrap();
            let names: Vec<String> = rows
                .iter()
                .map(|row| row.text(1).unwrap().to_owned())
                .collect();
            for dropped in [
                "queue_events_a_idx",
                "queue_events_b_idx",
                "queue_events_c_idx",
                "queue_events_s_idx",
                "delivery_receipts_received_idx",
            ] {
                assert!(
                    !names.iter().any(|name| name == dropped),
                    "{dropped} must stay dropped on {table}: {names:?}"
                );
            }
        }
        // Stats names these two explicitly with INDEXED BY; they must survive.
        let rows = query(&db.conn, "PRAGMA index_list(queue_events)", &[]).unwrap();
        let names: Vec<String> = rows
            .iter()
            .map(|row| row.text(1).unwrap().to_owned())
            .collect();
        assert!(names.iter().any(|name| name == "queue_events_at_id_idx"));
        assert!(names
            .iter()
            .any(|name| name == "queue_events_pr_at_id_desc_idx"));
    }

    #[test]
    fn commit_persists_state_and_outbox() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        let outcome = store
            .commit_inbound(InboundCommit {
                delivery_id: "delivery-1".to_string(),
                received_at_ms: 100,
                expected_generation: None,
                new_generation: 1,
                state_json: "{\"queue\":[]}".to_string(),
                outbox: vec![transition("cmd-1", 150)],
            })
            .unwrap();
        assert_eq!(
            outcome,
            CommitOutcome::Committed {
                generation: 1,
                enqueued: 1
            }
        );
        assert_eq!(
            store.load_state().unwrap(),
            Some(state(1, "{\"queue\":[]}", 100))
        );
        assert_eq!(store.pending_count().unwrap(), 1);
        assert_eq!(store.next_scheduled_at().unwrap(), Some(150));
    }

    #[test]
    fn duplicate_delivery_does_not_touch_state_or_outbox() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        let first = InboundCommit {
            delivery_id: "delivery-1".to_string(),
            received_at_ms: 100,
            expected_generation: None,
            new_generation: 1,
            state_json: "{\"n\":1}".to_string(),
            outbox: vec![transition("cmd-1", 100)],
        };
        store.commit_inbound(first.clone()).unwrap();

        let mut retry = first.clone();
        retry.new_generation = 2;
        retry.state_json = "{\"n\":2}".to_string();
        retry.outbox = vec![transition("cmd-2", 200)];
        assert_eq!(
            store.commit_inbound(retry).unwrap_err(),
            StoreError::DuplicateDelivery
        );
        assert_eq!(
            store.load_state().unwrap(),
            Some(state(1, "{\"n\":1}", 100))
        );
        assert_eq!(store.pending_count().unwrap(), 1);
    }

    #[test]
    fn generation_mismatch_rolls_back_delivery_marker() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "delivery-1".to_string(),
                received_at_ms: 100,
                expected_generation: None,
                new_generation: 1,
                state_json: "{\"n\":1}".to_string(),
                outbox: vec![],
            })
            .unwrap();

        let stale = InboundCommit {
            delivery_id: "delivery-2".to_string(),
            received_at_ms: 200,
            expected_generation: Some(0),
            new_generation: 2,
            state_json: "{\"n\":2}".to_string(),
            outbox: vec![transition("cmd-2", 200)],
        };
        assert_eq!(
            store.commit_inbound(stale.clone()).unwrap_err(),
            StoreError::GenerationMismatch {
                expected: 0,
                actual: 1
            }
        );
        // The failed transaction must not leave the delivery marker behind.
        let retry = InboundCommit {
            delivery_id: "delivery-2".to_string(),
            expected_generation: Some(1),
            ..stale
        };
        assert_eq!(
            store.commit_inbound(retry).unwrap(),
            CommitOutcome::Committed {
                generation: 2,
                enqueued: 1
            }
        );
    }

    #[test]
    fn generation_regression_is_rejected() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "delivery-1".to_string(),
                received_at_ms: 100,
                expected_generation: None,
                new_generation: 5,
                state_json: "{}".to_string(),
                outbox: vec![],
            })
            .unwrap();
        let regression = store
            .commit_inbound(InboundCommit {
                delivery_id: "delivery-2".to_string(),
                received_at_ms: 200,
                expected_generation: Some(5),
                new_generation: 4,
                state_json: "{}".to_string(),
                outbox: vec![],
            })
            .unwrap_err();
        assert_eq!(
            regression,
            StoreError::GenerationRegression {
                current: 5,
                requested: 4
            }
        );
    }

    #[test]
    fn duplicate_dedupe_key_is_enqueued_once() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "delivery-1".to_string(),
                received_at_ms: 100,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".to_string(),
                outbox: vec![transition("same", 100), transition("same", 100)],
            })
            .unwrap();
        assert_eq!(store.pending_count().unwrap(), 1);
    }

    #[test]
    fn claim_due_leases_and_prevents_double_claim() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "delivery-1".to_string(),
                received_at_ms: 100,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".to_string(),
                outbox: vec![transition("future", 1_000), transition("now", 100)],
            })
            .unwrap();

        let claimed = store.claim_due(200, 10, 50).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].dedupe_key, "now");
        assert_eq!(claimed[0].attempts, 1);
        assert_eq!(claimed[0].lease_until_ms, 250);

        // The leased row is not claimable again before the lease expires.
        assert!(store.claim_due(200, 10, 50).unwrap().is_empty());
        // Future row is still not due.
        assert_eq!(store.next_scheduled_at().unwrap(), Some(250));

        // After the lease and the future row become due, both can be claimed.
        let claimed = store.claim_due(1_000, 10, 10).unwrap();
        assert_eq!(claimed.len(), 2);
        assert_eq!(claimed[0].dedupe_key, "now");
        assert_eq!(claimed[0].attempts, 2);
        assert_eq!(claimed[1].dedupe_key, "future");
    }

    #[test]
    fn claim_limit_is_bounded() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        let outbox = (0..MAX_OUTBOX_ITEMS_PER_COMMIT)
            .map(|index| transition(&format!("cmd-{index}"), 100))
            .collect();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "delivery-1".to_string(),
                received_at_ms: 100,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".to_string(),
                outbox,
            })
            .unwrap();
        let claimed = store.claim_due(100, 5, 1_000).unwrap();
        assert_eq!(claimed.len(), 5);
        // Limit 0 is a no-op and must not lease anything.
        assert!(store.claim_due(100, 0, 1_000).unwrap().is_empty());
    }

    #[test]
    fn complete_and_reschedule_round_trip() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "delivery-1".to_string(),
                received_at_ms: 100,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".to_string(),
                outbox: vec![transition("cmd-1", 100)],
            })
            .unwrap();
        let item = store.claim_due(100, 1, 10).unwrap().remove(0);
        assert!(store
            .reschedule(item.seq, 500, "temporary failure")
            .unwrap());
        assert_eq!(store.pending_count().unwrap(), 1);
        assert_eq!(store.next_scheduled_at().unwrap(), Some(500));
        // A second claim at 100 must not see the deferred row.
        assert!(store.claim_due(100, 1, 10).unwrap().is_empty());
        let retried = store.claim_due(500, 1, 10).unwrap().remove(0);
        assert_eq!(retried.last_error.as_deref(), Some("temporary failure"));
        assert!(store.complete(retried.seq).unwrap());
        assert_eq!(store.pending_count().unwrap(), 0);
        assert_eq!(store.next_scheduled_at().unwrap(), None);
        assert!(!store.complete(retried.seq).unwrap());
    }

    #[test]
    fn restart_preserves_state_outbox_and_releases_lease_after_expiry() {
        let db = TestDb::file();
        let seq = {
            let store = SqlStore::open(&db).unwrap();
            store
                .commit_inbound(InboundCommit {
                    delivery_id: "delivery-1".to_string(),
                    received_at_ms: 100,
                    expected_generation: None,
                    new_generation: 3,
                    state_json: "{\"persisted\":true}".to_string(),
                    outbox: vec![transition("cmd-1", 100)],
                })
                .unwrap();
            let claimed = store.claim_due(100, 1, 1_000).unwrap();
            assert_eq!(claimed.len(), 1);
            claimed[0].seq
        };

        // A new store instance sees the same database and the same lease.
        let store = SqlStore::open(db.reopen()).unwrap();
        assert_eq!(
            store.load_state().unwrap(),
            Some(state(3, "{\"persisted\":true}", 100))
        );
        assert_eq!(store.pending_count().unwrap(), 1);
        assert!(store.claim_due(500, 1, 10).unwrap().is_empty());
        let reclaimed = store.claim_due(1_100, 1, 10).unwrap();
        assert_eq!(reclaimed.len(), 1);
        assert_eq!(reclaimed[0].seq, seq);
    }

    #[test]
    fn oversized_state_or_outbox_is_rejected_before_sql() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        let too_big = "x".repeat(MAX_STATE_JSON_BYTES + 1);
        assert!(matches!(
            store
                .commit_inbound(InboundCommit {
                    delivery_id: "delivery-1".to_string(),
                    received_at_ms: 100,
                    expected_generation: None,
                    new_generation: 1,
                    state_json: too_big,
                    outbox: vec![],
                })
                .unwrap_err(),
            StoreError::TooLarge { .. }
        ));
        assert!(store.load_state().unwrap().is_none());
        assert!(!Path::new("/nonexistent").exists());
    }

    #[test]
    fn malformed_delivery_ids_are_rejected() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        for delivery_id in ["", &"x".repeat(129)] {
            assert_eq!(
                store
                    .commit_inbound(InboundCommit {
                        delivery_id: delivery_id.to_string(),
                        received_at_ms: 100,
                        expected_generation: None,
                        new_generation: 1,
                        state_json: "{}".to_string(),
                        outbox: vec![],
                    })
                    .unwrap_err(),
                StoreError::InvalidValue("delivery_id")
            );
        }
    }

    fn legacy_db(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        for statement in [
            "CREATE TABLE IF NOT EXISTS repository_state (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                 generation INTEGER NOT NULL,
                 state_json TEXT NOT NULL,
                 updated_at_ms INTEGER NOT NULL
             )",
            "CREATE TABLE IF NOT EXISTS delivery_receipts (
                 delivery_id TEXT PRIMARY KEY,
                 received_at_ms INTEGER NOT NULL
             ) WITHOUT ROWID",
        ] {
            conn.execute(statement, []).unwrap();
        }
        conn.execute(
            "INSERT INTO delivery_receipts (delivery_id, received_at_ms) VALUES ('legacy', 1)",
            [],
        )
        .unwrap();
        conn
    }

    fn event(
        at_ms: i64,
        pr: Option<i64>,
        generation: Option<i64>,
        kind: &str,
    ) -> crate::store::QueueEventRow {
        crate::store::QueueEventRow {
            at_ms,
            kind: kind.to_owned(),
            pr,
            generation,
            source: "system".to_owned(),
            actor: None,
            request_id: None,
            a: Some("a".repeat(40)),
            b: Some("b".repeat(40)),
            c: None,
            s: None,
            detail_json:
                "{\"type\":\"enqueued\",\"label\":\"queue\",\"urgent\":false,\"position\":1}"
                    .to_owned(),
        }
    }

    #[test]
    fn legacy_receipts_migrate_without_losing_rows() {
        let path = temp_db_path();
        let conn = legacy_db(&path);
        drop(conn);

        let db = TestDb {
            conn: Connection::open(&path).unwrap(),
            path: Some(path),
        };
        let store = SqlStore::open(&db).unwrap();
        // The legacy row is readable and keeps NULL metadata.
        let row = store
            .backend
            .query(
                "SELECT event, action, result FROM delivery_receipts WHERE delivery_id = 'legacy'",
                &[],
            )
            .unwrap();
        assert_eq!(row.len(), 1);
        assert!(matches!(row[0].value(0).unwrap(), SqlValue::Null));
        assert!(matches!(row[0].value(1).unwrap(), SqlValue::Null));
        assert!(matches!(row[0].value(2).unwrap(), SqlValue::Null));

        // A new receipt carries the processed result and stays deduplicated.
        store
            .commit_inbound(InboundCommit {
                delivery_id: "new".into(),
                received_at_ms: 2,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".into(),
                outbox: vec![],
            })
            .unwrap();
        let row = store
            .backend
            .query(
                "SELECT result FROM delivery_receipts WHERE delivery_id = 'new'",
                &[],
            )
            .unwrap();
        assert_eq!(row[0].text(0).unwrap(), "processed");
    }

    #[test]
    fn receipt_metadata_fills_nulls_once() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "d1".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".into(),
                outbox: vec![],
            })
            .unwrap();
        store
            .record_receipt_metadata("d1", Some("pull_request"), Some("labeled"))
            .unwrap();
        let row = store
            .backend
            .query(
                "SELECT event, action, result FROM delivery_receipts WHERE delivery_id = 'd1'",
                &[],
            )
            .unwrap();
        assert_eq!(row[0].text(0).unwrap(), "pull_request");
        assert_eq!(row[0].text(1).unwrap(), "labeled");
        assert_eq!(row[0].text(2).unwrap(), "processed");

        // A later call cannot overwrite the recorded metadata.
        store
            .record_receipt_metadata("d1", Some("check_run"), Some("completed"))
            .unwrap();
        let row = store
            .backend
            .query(
                "SELECT event, action FROM delivery_receipts WHERE delivery_id = 'd1'",
                &[],
            )
            .unwrap();
        assert_eq!(row[0].text(0).unwrap(), "pull_request");
        assert_eq!(row[0].text(1).unwrap(), "labeled");
    }

    #[test]
    fn checkpoint_and_events_are_one_transaction() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "d1".into(),
                received_at_ms: 10,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".into(),
                outbox: vec![],
            })
            .unwrap();

        // A stale fence rejects the whole checkpoint, events included.
        let stale = store.checkpoint_with_events(
            StateRecord {
                generation: 1,
                state_json: "{}".into(),
                updated_at_ms: 10,
            },
            &[event(10, Some(7), Some(1), "enqueued")],
        );
        assert!(stale.is_err());
        let count = store
            .backend
            .query("SELECT COUNT(*) FROM queue_events", &[])
            .unwrap();
        assert_eq!(count[0].integer(0).unwrap(), 0);

        let (rev, snapshot) = (1u64, "{\"n\":1}");
        store
            .checkpoint_with_events(
                StateRecord {
                    generation: rev + 1,
                    state_json: snapshot.into(),
                    updated_at_ms: 20,
                },
                &[
                    event(10, Some(7), Some(1), "enqueued"),
                    event(10, Some(7), Some(1), "verified"),
                ],
            )
            .unwrap();
        assert_eq!(store.load_state().unwrap().unwrap().state_json, snapshot);
        let rows = store
            .backend
            .query(
                "SELECT kind, pr, a, detail_json FROM queue_events ORDER BY id",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text(0).unwrap(), "enqueued");
        assert_eq!(rows[0].integer(1).unwrap(), 7);
        assert!(rows[0].optional_text(2).unwrap().is_some());
        assert!(rows[1].text(0).unwrap().contains("verified"));
    }

    #[test]
    fn checkpoint_persists_every_event_in_a_large_transition() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".into(),
                outbox: Vec::new(),
            })
            .unwrap();
        let rows: Vec<_> = (1..=300)
            .map(|pr| event(10, Some(pr), Some(1), "enqueued"))
            .collect();
        store
            .checkpoint_with_events(
                StateRecord {
                    generation: 2,
                    state_json: "{}".into(),
                    updated_at_ms: 10,
                },
                &rows,
            )
            .unwrap();
        assert_eq!(store.load_state().unwrap().unwrap().generation, 2);
        let count = store
            .backend
            .query("SELECT COUNT(*) FROM queue_events", &[])
            .unwrap();
        assert_eq!(count[0].integer(0).unwrap(), 300);
    }

    #[test]
    fn processed_receipt_metadata_and_attempt_roll_back_with_state() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        let mut commit = InboundCommit {
            delivery_id: "typed".into(),
            received_at_ms: 10,
            expected_generation: Some(42),
            new_generation: 43,
            state_json: "{}".into(),
            outbox: Vec::new(),
        };
        let meta = ReceiptMeta {
            event: Some("pull_request".into()),
            action: Some("unlabeled".into()),
        };
        assert!(store.commit_inbound_meta(commit.clone(), &meta).is_err());
        for table in ["delivery_receipts", "delivery_attempts"] {
            let count = store
                .backend
                .query(&format!("SELECT COUNT(*) FROM {table}"), &[])
                .unwrap();
            assert_eq!(count[0].integer(0).unwrap(), 0);
        }
        assert!(store.load_state().unwrap().is_none());
        commit.expected_generation = Some(0);
        commit.new_generation = 1;
        store.commit_inbound_meta(commit, &meta).unwrap();
        for table in ["delivery_receipts", "delivery_attempts"] {
            let rows = store
                .backend
                .query(&format!("SELECT event, action, result FROM {table}"), &[])
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].text(0).unwrap(), "pull_request");
            assert_eq!(rows[0].text(1).unwrap(), "unlabeled");
            assert_eq!(rows[0].text(2).unwrap(), "processed");
        }
    }

    #[test]
    fn duplicate_delivery_attempt_is_logged_without_overwriting() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        for result in ["processed", "duplicate"] {
            store
                .record_delivery_attempt(DeliveryAttempt {
                    delivery_id: "d1".into(),
                    at_ms: 10,
                    event: Some("pull_request".into()),
                    action: Some("labeled".into()),
                    result: result.into(),
                })
                .unwrap();
        }
        let rows = store
            .backend
            .query(
                "SELECT event, action, result FROM delivery_attempts ORDER BY id",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text(2).unwrap(), "processed");
        assert_eq!(rows[1].text(2).unwrap(), "duplicate");
        // A duplicate attempt never changed the receipt row (none exists here).
        let receipts = store
            .backend
            .query("SELECT COUNT(*) FROM delivery_receipts", &[])
            .unwrap();
        assert_eq!(receipts[0].integer(0).unwrap(), 0);

        assert!(matches!(
            store.record_delivery_attempt(DeliveryAttempt {
                delivery_id: "d2".into(),
                at_ms: 10,
                event: None,
                action: None,
                result: "bogus".into(),
            }),
            Err(StoreError::InvalidValue("result"))
        ));
    }

    #[test]
    fn history_prune_removes_only_rows_past_the_cutoff() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "d1".into(),
                received_at_ms: 10,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".into(),
                outbox: vec![],
            })
            .unwrap();
        store
            .checkpoint_with_events(
                StateRecord {
                    generation: 2,
                    state_json: "{}".into(),
                    updated_at_ms: 10,
                },
                &[event(10, Some(7), Some(1), "enqueued")],
            )
            .unwrap();
        // A second row with a much newer timestamp.
        store
            .checkpoint_with_events(
                StateRecord {
                    generation: 3,
                    state_json: "{}".into(),
                    updated_at_ms: 9_000,
                },
                &[event(9_000, Some(8), Some(2), "verified")],
            )
            .unwrap();
        store
            .record_delivery_attempt(DeliveryAttempt {
                delivery_id: "d-old".into(),
                at_ms: 10,
                event: None,
                action: None,
                result: "processed".into(),
            })
            .unwrap();

        let deleted = store.prune_history(1_000, 1_000, 100).unwrap();
        // One old queue event plus one delivery attempt. Receipts are kept.
        assert_eq!(deleted, 2);
        let rows = store
            .backend
            .query("SELECT kind FROM queue_events", &[])
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text(0).unwrap(), "verified");
        let attempts = store
            .backend
            .query("SELECT COUNT(*) FROM delivery_attempts", &[])
            .unwrap();
        assert_eq!(attempts[0].integer(0).unwrap(), 0);
        assert_eq!(store.prune_history(10_000, 10_000, 0).unwrap(), 0);
    }

    #[test]
    fn purge_removes_every_row_and_a_later_delivery_starts_fresh() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "before-purge".into(),
                received_at_ms: 100,
                expected_generation: None,
                new_generation: 1,
                state_json: "{\"n\":1}".into(),
                outbox: vec![transition("cmd-1", 100)],
            })
            .unwrap();
        store
            .record_delivery_attempt(DeliveryAttempt {
                delivery_id: "ignored-1".into(),
                at_ms: 100,
                event: None,
                action: None,
                result: "ignored".into(),
            })
            .unwrap();
        store
            .checkpoint_with_events(
                StateRecord {
                    generation: 2,
                    state_json: "{\"n\":2}".into(),
                    updated_at_ms: 200,
                },
                &[QueueEventRow {
                    at_ms: 200,
                    kind: "enqueued".into(),
                    pr: Some(7),
                    generation: Some(1),
                    source: "system".into(),
                    actor: None,
                    request_id: None,
                    a: None,
                    b: None,
                    c: None,
                    s: None,
                    detail_json: "{}".into(),
                }],
            )
            .unwrap();

        store.purge_repository().unwrap();
        assert_eq!(store.load_state().unwrap(), None);
        assert_eq!(store.pending_count().unwrap(), 0);
        for table in [
            "delivery_receipts",
            "delivery_attempts",
            "queue_events",
            "outbox",
            "repository_state",
        ] {
            let rows = store
                .backend
                .query(&format!("SELECT COUNT(*) FROM {table}"), &[])
                .unwrap();
            assert_eq!(rows[0].integer(0).unwrap(), 0, "{table} must be empty");
        }

        // The same store accepts a first-ever delivery with no stale fence.
        store
            .commit_inbound(InboundCommit {
                delivery_id: "after-purge".into(),
                received_at_ms: 300,
                expected_generation: Some(0),
                new_generation: 1,
                state_json: "{\"n\":3}".into(),
                outbox: vec![],
            })
            .unwrap();
        assert_eq!(
            store.load_state().unwrap(),
            Some(state(1, "{\"n\":3}", 300))
        );
    }

    #[test]
    fn a_missing_schema_is_recreated_on_the_next_state_read() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        // A Cloudflare `deleteAll` purge drops the tables as well as the rows.
        for table in [
            "outbox",
            "queue_events",
            "delivery_attempts",
            "delivery_receipts",
            "repository_state",
        ] {
            store
                .backend
                .execute(&format!("DROP TABLE {table}"), &[])
                .unwrap();
        }
        assert_eq!(store.load_state().unwrap(), None);
        // The read recreated the schema, so a fresh commit works.
        store
            .commit_inbound(InboundCommit {
                delivery_id: "fresh".into(),
                received_at_ms: 10,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".into(),
                outbox: vec![],
            })
            .unwrap();
        assert_eq!(store.load_state().unwrap(), Some(state(1, "{}", 10)));
    }

    #[test]
    fn invalid_lease_is_rejected() {
        let store = SqlStore::open(TestDb::memory()).unwrap();
        assert_eq!(
            store.claim_due(0, 1, 0).unwrap_err(),
            StoreError::InvalidValue("lease_ms")
        );
        assert_eq!(
            store.claim_due(0, 1, -1).unwrap_err(),
            StoreError::InvalidValue("lease_ms")
        );
    }
}
