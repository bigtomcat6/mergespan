//! MergeSpan native Linux runtime.
//!
//! A systemd-first static binary that hosts one repository queue per process
//! instance, backed by a local SQLite database with WAL mode. This crate
//! implements the engine's [`Clock`], [`LogSink`], [`SqlExecutor`],
//! [`Exclusive`] and [`Alarm`] traits using only portable POSIX/Rust APIs so
//! the resulting binary links against musl and requires no system libraries.
//!
//! # Modules
//!
//! * [`platform`] — clock, log sink and SQLite backend for the engine.
//! * [`crypto`] — PKCS#8 PEM parsing and RS256 signing via the `rsa` crate.
//! * [`http`] — HTTPS-only reqwest transport with body/response limits.
//! * [`ingress`] — `/webhook` HMAC verification and durable acceptance.
//! * [`config`] — CLI/config-file loading and credential path resolution.
//! * [`lock`] — advisory data-directory lock to prevent double-instance.
//! * [`service`] — Tokio LocalSet driver: alarm loop, SIGTERM drain, restart.
//! * [`dashboard`] — GitHub OAuth/session gateway for the runtime-neutral
//!   dashboard service.
//! * [`assets`] — the compile-time `web/` table (empty until task B lands).
//! * [`entropy`] — `/dev/urandom` adapter for OAuth state and CSRF tokens.

#![forbid(unsafe_code)]

pub mod assets;
pub mod config;
pub mod crypto;
pub mod dashboard;
pub mod entropy;
pub mod http;
pub mod ingress;
pub mod lock;
pub mod platform;
pub mod service;

// Re-export engine types used by the public API surface so downstream
// integration tests do not need a direct mergespan-engine dependency.
pub use mergespan_engine::{coordinator, hint, orchestration, queue_api, store};
