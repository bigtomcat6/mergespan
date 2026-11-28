//! Portable process-local adapters supplied by the hosting runtime.
//!
//! The engine never links a platform API directly. Runtimes install a
//! [`Clock`] and a [`LogSink`] at startup; native builds fall back to the
//! system clock and discard logs unless a sink is installed. Both hooks are
//! immutable function tables, so nothing here needs locking or await.

use std::cell::Cell;

/// Milliseconds since an arbitrary epoch. `None` means the clock is
/// temporarily unavailable; callers must fail closed rather than guess.
pub trait Clock {
    fn now_ms(&self) -> Option<u64>;
}

/// Structured log sink. Records are single-line JSON supplied by the engine;
/// redaction happens before the sink sees them. Implementations must not
/// block or await.
pub trait LogSink {
    fn emit(&self, record: &str);
}

#[derive(Clone, Copy, Default)]
struct Adapters {
    clock: Option<&'static dyn Clock>,
    log: Option<&'static dyn LogSink>,
}

std::thread_local! {
    static ADAPTERS: Cell<Adapters> = const { Cell::new(Adapters { clock: None, log: None }) };
}

/// Installs the runtime clock. Later installs replace earlier ones, which
/// keeps re-installation in a reused isolate idempotent.
pub fn install_clock(clock: &'static dyn Clock) {
    ADAPTERS.with(|adapters| {
        let mut current = adapters.get();
        current.clock = Some(clock);
        adapters.set(current);
    });
}

/// Installs the runtime log sink. Later installs replace earlier ones.
pub fn install_log_sink(sink: &'static dyn LogSink) {
    ADAPTERS.with(|adapters| {
        let mut current = adapters.get();
        current.log = Some(sink);
        adapters.set(current);
    });
}

/// Current time in milliseconds. Uses the platform clock when installed.
pub fn now_ms() -> Option<u64> {
    #[cfg(test)]
    if let Some(now) = TEST_NOW_MS.with(Cell::get) {
        return Some(now);
    }
    if let Some(clock) = ADAPTERS.with(Cell::get).clock {
        return clock.now_ms();
    }
    system_now_ms()
}

#[cfg(not(target_arch = "wasm32"))]
fn system_now_ms() -> Option<u64> {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    u64::try_from(millis).ok()
}

#[cfg(target_arch = "wasm32")]
fn system_now_ms() -> Option<u64> {
    None
}

/// Emits one already-redacted structured record.
pub fn log(record: String) {
    #[cfg(test)]
    TEST_LOGS.with(|logs| logs.borrow_mut().push(record.clone()));
    if let Some(sink) = ADAPTERS.with(Cell::get).log {
        sink.emit(&record);
        return;
    }
    let _ = record;
}

#[cfg(test)]
std::thread_local! {
    static TEST_NOW_MS: Cell<Option<u64>> = const { Cell::new(None) };
    static TEST_LOGS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Test-only deterministic clock override.
#[cfg(test)]
pub(crate) fn set_test_now(now: Option<u64>) {
    TEST_NOW_MS.with(|current| current.set(now));
}

/// Test-only log capture drain.
#[cfg(test)]
pub(crate) fn take_test_logs() -> Vec<String> {
    TEST_LOGS.with(|logs| std::mem::take(&mut *logs.borrow_mut()))
}
