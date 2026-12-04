//! Workers SQLite backend for [`crate::store`].
//!
//! workers-rs 0.9.0 exposes the synchronous SQL cursor but not
//! `DurableObjectStorage.transactionSync`. SQL `BEGIN`/`SAVEPOINT` statements
//! are explicitly rejected by the Durable Object SQL regulator, so this module
//! binds the documented `transactionSync` method directly. The callback is
//! synchronous, borrows the SQL storage only for the duration of the call, and
//! throws on error so the runtime rolls back.

use crate::store::{SqlExecutor, SqlRow, SqlSession, SqlValue, StoreError};
use js_sys::{Function, Reflect};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use worker::{SqlStorage, SqlStorageValue};

#[derive(Clone)]
pub struct WorkerSql {
    sql: SqlStorage,
    raw_storage: JsValue,
    /// Cursor `rowsWritten` summed for this object lifetime. Shared by every
    /// transaction-scoped clone so the engine can fold real billed write rows
    /// into a checkpoint it is already making.
    written: Rc<Cell<u64>>,
}

impl WorkerSql {
    /// `storage` is `ctx.storage`; `sql` is `ctx.storage.sql`.
    pub fn new(sql: SqlStorage, raw_storage: JsValue) -> Self {
        Self {
            sql,
            raw_storage,
            written: Rc::new(Cell::new(0)),
        }
    }
}

fn bindings(params: &[SqlValue]) -> Vec<SqlStorageValue> {
    params
        .iter()
        .map(|value| match value {
            SqlValue::Null => SqlStorageValue::Null,
            SqlValue::Integer(value) => SqlStorageValue::Integer(*value),
            SqlValue::Text(value) => SqlStorageValue::String(value.clone()),
            SqlValue::Blob(value) => SqlStorageValue::Blob(value.clone()),
        })
        .collect()
}

fn from_worker_value(value: SqlStorageValue) -> SqlValue {
    match value {
        SqlStorageValue::Null => SqlValue::Null,
        SqlStorageValue::Boolean(value) => SqlValue::Integer(i64::from(value)),
        SqlStorageValue::Integer(value) => SqlValue::Integer(value),
        SqlStorageValue::Float(value) => SqlValue::Integer(value as i64),
        SqlStorageValue::String(value) => SqlValue::Text(value),
        SqlStorageValue::Blob(value) => SqlValue::Blob(value),
    }
}

impl SqlSession for WorkerSql {
    fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<usize, StoreError> {
        let cursor = self
            .sql
            .exec(sql, Some(bindings(params)))
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        let rows = cursor.rows_written();
        self.written
            .set(self.written.get().saturating_add(rows as u64));
        Ok(rows)
    }

    fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StoreError> {
        let cursor = self
            .sql
            .exec(sql, Some(bindings(params)))
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        let mut rows = Vec::new();
        for row in cursor.raw() {
            let values = row.map_err(|error| StoreError::Backend(error.to_string()))?;
            rows.push(SqlRow::new(
                values.into_iter().map(from_worker_value).collect(),
            ));
        }
        Ok(rows)
    }
}

impl SqlExecutor for WorkerSql {
    fn total_changes(&self) -> u64 {
        self.written.get()
    }

    fn transaction<T>(
        &self,
        body: &mut dyn FnMut(&dyn SqlSession) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let function = Reflect::get(&self.raw_storage, &JsValue::from_str("transactionSync"))
            .map_err(|_| StoreError::Backend("transactionSync is unavailable".into()))?;
        let function: Function = function
            .dyn_into()
            .map_err(|_| StoreError::Backend("transactionSync is not a function".into()))?;

        let result_slot: Rc<RefCell<Option<T>>> = Rc::new(RefCell::new(None));
        let error_slot: Rc<RefCell<Option<StoreError>>> = Rc::new(RefCell::new(None));
        let session = WorkerSql {
            sql: self.sql.clone(),
            raw_storage: self.raw_storage.clone(),
            written: self.written.clone(),
        };

        let mut callback = || -> Result<JsValue, JsValue> {
            match body(&session) {
                Ok(value) => {
                    *result_slot.borrow_mut() = Some(value);
                    Ok(JsValue::UNDEFINED)
                }
                Err(error) => {
                    *error_slot.borrow_mut() = Some(error);
                    Err(JsValue::from_str("mergespan SQL transaction failed"))
                }
            }
        };
        let closure = Closure::borrow_mut_assert_unwind_safe(&mut callback);
        function
            .call1(&self.raw_storage, closure.as_js_value())
            .map_err(|_| {
                error_slot
                    .borrow_mut()
                    .take()
                    .unwrap_or_else(|| StoreError::Backend("transactionSync failed".into()))
            })?;

        let output = result_slot.borrow_mut().take();
        output.ok_or_else(|| StoreError::Backend("transactionSync published no result".into()))
    }
}
