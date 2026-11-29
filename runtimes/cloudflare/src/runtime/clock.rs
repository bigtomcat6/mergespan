//! Millisecond clock shared by both Worker entrypoints and the Durable Object.
//!
//! The Workers runtime has no platform clock, so `Date.now()` is the only
//! source. It is range-checked exactly as the alarm scheduler requires, and
//! installed into the engine's thread-local platform clock for the durable
//! queue. `now` reads that same source directly, so it also works in the
//! ingress-only artifact, which does not install the log sink.

use mergespan_engine::platform::{self, Clock};
use worker::{Error, Result};

/// Largest millisecond value accepted by the Workers alarm scheduler.
pub const MAX_CLOCK_MS: f64 = 8_640_000_000_000_000.0;

/// `js_sys::Date::now()` clock, including the original range check.
pub struct JsClock;

impl Clock for JsClock {
    fn now_ms(&self) -> Option<u64> {
        let value = js_sys::Date::now();
        (0.0..=MAX_CLOCK_MS)
            .contains(&value)
            .then_some(value as u64)
    }
}

static JS_CLOCK: JsClock = JsClock;

/// Installs the JS clock into the engine platform. Idempotent.
pub fn install() {
    platform::install_clock(&JS_CLOCK);
}

/// Current millisecond time, failing closed when the clock is unavailable.
pub fn now() -> Result<u64> {
    JS_CLOCK
        .now_ms()
        .ok_or_else(|| Error::RustError("clock unavailable".into()))
}
