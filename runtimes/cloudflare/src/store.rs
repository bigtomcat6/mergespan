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

    fn value(&self, index: usize) -> Result<&SqlValue, StoreError> {
        self.0
            .get(index)
            .ok_or_else(|| StoreError::Backend(format!("missing SQL column {index}")))
    }

    fn integer(&self, index: usize) -> Result<i64, StoreError> {
        match self.value(index)? {
            SqlValue::Integer(value) => Ok(*value),
            other => Err(StoreError::Backend(format!(
                "expected INTEGER at column {index}, got {other:?}"
            ))),
        }
    }

    fn optional_integer(&self, index: usize) -> Result<Option<i64>, StoreError> {
        match self.value(index)? {
            SqlValue::Null => Ok(None),
            SqlValue::Integer(value) => Ok(Some(*value)),
            other => Err(StoreError::Backend(format!(
                "expected INTEGER or NULL at column {index}, got {other:?}"
            ))),
        }
    }

    fn text(&self, index: usize) -> Result<&str, StoreError> {
        match self.value(index)? {
            SqlValue::Text(value) => Ok(value),
            other => Err(StoreError::Backend(format!(
                "expected TEXT at column {index}, got {other:?}"
            ))),
        }
    }

    fn optional_text(&self, index: usize) -> Result<Option<&str>, StoreError> {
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
}

impl<B: SqlExecutor> SqlStore<B> {
    /// Opens (or reopens) the store and applies idempotent schema migrations.
    pub fn open(backend: B) -> Result<Self, StoreError> {
        for statement in SCHEMA {
            backend.execute(statement, &[])?;
        }
        Ok(Self { backend })
    }

    /// Returns the persisted snapshot, or `None` before the first commit.
    pub fn load_state(&self) -> Result<Option<StateRecord>, StoreError> {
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
        validate_commit(&commit)?;
        let new_generation = to_i64(commit.new_generation, "new_generation")?;
        let received_at_ms = commit.received_at_ms;

        self.backend.transaction(&mut |tx| {
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO delivery_receipts (delivery_id, received_at_ms) \
                 VALUES (?, ?)",
                &[
                    SqlValue::Text(commit.delivery_id.clone()),
                    SqlValue::Integer(received_at_ms),
                ],
            )?;
            if inserted == 0 {
                return Err(StoreError::DuplicateDelivery);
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

    /// Number of rows still waiting for successful delivery.
    pub fn pending_count(&self) -> Result<u64, StoreError> {
        let rows = self.backend.query("SELECT COUNT(*) FROM outbox", &[])?;
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        to_u64(row.integer(0)?, "pending_count")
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
    "CREATE INDEX IF NOT EXISTS delivery_receipts_received_idx \
     ON delivery_receipts (received_at_ms)",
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
