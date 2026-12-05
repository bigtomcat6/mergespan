//! Runtime-neutral platform adapters for the engine.
//!
//! [`SystemClock`] maps `SystemTime::now()` to Unix-epoch milliseconds and
//! returns `None` if the clock is before the epoch. [`JsonLogSink`] writes the
//! engine's already-redacted JSON records to stdout, one per line.
//! [`SqliteBackend`] wraps a `rusqlite::Connection` and implements the
//! engine's `SqlExecutor`/`SqlSession` traits so the coordinator persists
//! state atomically with the exact schema the Worker uses.
//!
//! Every database operation is synchronous and must not await; the engine
//! calls them inside a critical section that may not yield.

use std::fmt;
use std::io::Write;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use mergespan_engine::platform::{Clock, LogSink};
use mergespan_engine::store::{SqlExecutor, SqlRow, SqlSession, SqlValue, StoreError};
use rusqlite::types::{Value as RusqliteValue, ValueRef};
use rusqlite::{Connection, TransactionBehavior, params_from_iter};

/// Clock backed by wall time as Unix-epoch milliseconds.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> Option<u64> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
    }
}

/// Structured log sink. The engine has already redacted credentials and URLs.
#[derive(Clone, Copy, Debug, Default)]
pub struct JsonLogSink;

impl LogSink for JsonLogSink {
    fn emit(&self, record: &str) {
        write_line(record);
    }
}

/// Emit one compact JSON diagnostic line to stdout.
pub fn diagnostic(value: &serde_json::Value) {
    write_line(&value.to_string());
}

fn write_line(line: &str) {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = lock.write_all(line.as_bytes());
    let _ = lock.write_all(b"\n");
    let _ = lock.flush();
}

/// The persisted SQLite connection. Guarded by a mutex so the engine can hold
/// it by shared reference; transactions are `IMMEDIATE` and never span awaits.
pub struct SqliteBackend {
    conn: Mutex<Connection>,
}

impl SqliteBackend {
    /// Open (or create) the database and apply native pragmas.
    pub fn open(path: &std::path::Path) -> Result<Self, SqlError> {
        let conn = Connection::open(path)?;
        Self::configure(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Open an in-memory database (tests only).
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, SqlError> {
        let conn = Connection::open_in_memory()?;
        Self::configure(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn configure(conn: &Connection) -> Result<(), SqlError> {
        // WAL keeps checkpoints short and survives an abrupt process exit.
        // FULL synchronous makes an acknowledged durable write survive power
        // loss rather than only process death.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(())
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.conn
            .lock()
            .map_err(|_| StoreError::Backend("SQLite connection poisoned".into()))
    }

    fn query_rows(
        stmt: &mut rusqlite::Statement<'_>,
        params: &[RusqliteValue],
    ) -> Result<Vec<SqlRow>, StoreError> {
        let mut rows = Vec::new();
        let mut cursor = stmt
            .query(params_from_iter(params))
            .map_err(map_sql_error)?;
        while let Some(row) = cursor.next().map_err(map_sql_error)? {
            let mut values = Vec::with_capacity(row.as_ref().column_count());
            for index in 0..row.as_ref().column_count() {
                let value = row.get_ref(index).map_err(map_sql_error)?;
                values.push(match value {
                    ValueRef::Null => SqlValue::Null,
                    ValueRef::Integer(n) => SqlValue::Integer(n),
                    ValueRef::Real(f) => SqlValue::Text(f.to_string()),
                    ValueRef::Text(s) => SqlValue::Text(String::from_utf8_lossy(s).into_owned()),
                    ValueRef::Blob(b) => SqlValue::Blob(b.to_vec()),
                });
            }
            rows.push(SqlRow::new(values));
        }
        Ok(rows)
    }
}

fn map_sql_error(error: rusqlite::Error) -> StoreError {
    StoreError::Backend(error.to_string())
}

fn bind_params(params: &[SqlValue]) -> Vec<RusqliteValue> {
    params
        .iter()
        .map(|p| match p {
            SqlValue::Null => RusqliteValue::Null,
            SqlValue::Integer(n) => RusqliteValue::Integer(*n),
            SqlValue::Text(s) => RusqliteValue::Text(s.clone()),
            SqlValue::Blob(b) => RusqliteValue::Blob(b.clone()),
        })
        .collect()
}

fn execute_on(
    connection: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<usize, StoreError> {
    let mut stmt = connection.prepare(sql).map_err(map_sql_error)?;
    stmt.execute(params_from_iter(bind_params(params)))
        .map_err(map_sql_error)
}

fn query_on(
    connection: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<Vec<SqlRow>, StoreError> {
    let mut stmt = connection.prepare(sql).map_err(map_sql_error)?;
    SqliteBackend::query_rows(&mut stmt, &bind_params(params))
}

impl SqlSession for SqliteBackend {
    fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<usize, StoreError> {
        let guard = self.lock()?;
        execute_on(&guard, sql, params)
    }

    fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StoreError> {
        let guard = self.lock()?;
        query_on(&guard, sql, params)
    }
}

impl SqlExecutor for SqliteBackend {
    fn total_changes(&self) -> u64 {
        self.lock().map(|guard| guard.total_changes()).unwrap_or(0)
    }

    fn transaction<T>(
        &self,
        body: &mut dyn FnMut(&dyn SqlSession) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut guard = self.lock()?;
        // `unchecked_transaction` needs `&Connection`; exclusive access is
        // guaranteed by this mutex and by the engine's single-threaded driver.
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_error)?;
        let session = SqliteSession { tx: &tx };
        match body(&session) {
            Ok(value) => {
                tx.commit().map_err(map_sql_error)?;
                Ok(value)
            }
            Err(error) => {
                // Drop rolls the transaction back.
                Err(error)
            }
        }
    }
}

/// A transaction-scoped session that implements `SqlSession`.
struct SqliteSession<'a> {
    tx: &'a rusqlite::Transaction<'a>,
}

impl SqlSession for SqliteSession<'_> {
    fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<usize, StoreError> {
        execute_on(self.tx, sql, params)
    }

    fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StoreError> {
        query_on(self.tx, sql, params)
    }
}

/// Why database setup failed.
#[derive(Debug)]
pub enum SqlError {
    Rusqlite(rusqlite::Error),
}

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rusqlite(e) => write!(f, "sqlite error: {e}"),
        }
    }
}

impl std::error::Error for SqlError {}

impl From<rusqlite::Error> for SqlError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Rusqlite(e)
    }
}
