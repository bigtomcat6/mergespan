//! Runtime-neutral MergeSpan coordinator, queue adapter and durable store.
//!
//! This crate contains the pure orchestration logic extracted from the
//! Cloudflare Workers runtime. It has no dependency on `worker`, `js-sys`,
//! `wasm-bindgen` or any other platform-specific API. Platform adapters
//! provide implementations of the [`Clock`] and [`LogSink`] traits plus the
//! [`store::SqlExecutor`] persistence backend; the engine itself remains
//! portable across native tests and future runtimes.
//!
//! # Modules
//!
//! * [`coordinator`] — durable queue state machine and alarm scheduler.
//! * [`queue_api`] — GitHub command execution, intent tracking and recovery.
//! * [`store`] — synchronous SQLite persistence facade and schema.
//! * [`hint`] — verified webhook hint envelope and signal routing.
//! * [`internal`] — HMAC-SHA256 authentication for Worker -> DO calls.
//! * [`platform`] — clock and log-sink injection points.

#![forbid(unsafe_code)]

pub mod build_info;
pub mod coordinator;
pub mod dashboard;
pub mod durable;
pub mod events;
pub mod hint;
pub mod internal;
pub mod orchestration;
pub mod panel;
pub mod platform;
pub mod queue_api;
pub mod read_model;
pub mod stats;
pub mod store;

pub use platform::{Clock, LogSink};

// Dashboard surface shared with task C.
pub use events::{EventPage, EventQuery, EventView};
pub use panel::{
    PanelAcceptance, PanelAction, PanelOutcome, PanelRejection, PanelRequest, Permission,
};
pub use read_model::{
    ActiveView, CheckView, DiagnosticsView, QueueEntryView, RepoStateView as StateView,
};

/// Re-export core types used in the public engine API so downstream crates
/// do not need a direct `mergespan-core` dependency for basic integration.
pub use mergespan_core::{
    Action, Command, CommandId, CommandOutcome, Config, Event, Generation, PrNumber, Seq, Sha,
    State,
};
