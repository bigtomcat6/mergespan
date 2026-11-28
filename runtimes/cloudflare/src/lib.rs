//! MergeSpan Cloudflare runtime platform layer.
//!
//! The Durable Object runs one coordinator and persists its state and outbox
//! together in SQLite.
//!
//! * [`store`] — atomic SQLite state/outbox persistence with delivery
//!   deduplication, fencing generations, leases, and restart-safe scheduling.
//! * [`crypto`] — GitHub PEM parsing (PKCS#1 -> PKCS#8) and WebCrypto
//!   RSASSA-PKCS1-v1_5/SHA-256 signing.
//! * [`http`] — bounded, HTTPS-only fetch with controlled redirects and typed
//!   rate-limit errors.
//! * [`internal`] — signed Worker -> Durable Object requests.
//! * [`config`] — binding/secret names and public route paths.
//!
//! The coordinator, GitHub command adapter, hint envelope, internal signer and
//! durable persistence live in the runtime-neutral `mergespan-engine` crate and
//! are re-exported here. The Worker entrypoint and Durable Object class live
//! under [`runtime`] and are compiled only for wasm32. No public request
//! reaches the DO namespace; only `GET /health` and `POST /webhook` are public
//! routes.

pub mod config;
pub mod crypto;
pub mod http;
pub mod routes;

pub use mergespan_engine::{coordinator, hint, internal, queue_api, store};

#[cfg(target_arch = "wasm32")]
mod ingress;
#[cfg(target_arch = "wasm32")]
pub mod runtime;
