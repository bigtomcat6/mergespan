//! MergeSpan Cloudflare runtime platform layer.
//!
//! The default build is the complete single Worker: the Durable Object runs
//! one coordinator and persists its state and outbox together in SQLite.
//!
//! * [`store`] — atomic SQLite state/outbox persistence with delivery
//!   deduplication, fencing generations, leases, and restart-safe scheduling.
//! * [`crypto`] — GitHub PEM parsing (PKCS#1 -> PKCS#8) and WebCrypto
//!   RS256/SHA-256 signing.
//! * [`http`] — bounded, HTTPS-only fetch with controlled redirects and typed
//!   rate-limit errors.
//! * [`internal`] — signed Worker -> Durable Object requests.
//! * [`dashboard`] — authenticated GitHub login/API, Workers Static Assets
//!   fallback, and the signed Worker -> repository DO dashboard relay.
//! * [`config`] — binding/secret names and public route paths.
//! * [`owners`] — optional limit on the accounts this deployment serves.
//!
//! The coordinator, GitHub command adapter, hint envelope, internal signer and
//! durable persistence live in the runtime-neutral `mergespan-engine` crate and
//! are re-exported here. The Worker entrypoint and Durable Object class live
//! under [`runtime`] and are compiled only for wasm32. The default Worker
//! adds dashboard pages, `/auth/*` and `/api/v1/*`; only those authenticated
//! API requests reach a repository DO, through a signed internal request. The
//! ordinary webhook and `/health` routes are unchanged.
//!
//! The optional split ingress Worker is the zero-npm JavaScript module in
//! `runtimes/cloudflare-ingress`; it is not built from this crate.
pub mod config;
pub mod crypto;
pub mod dashboard;
pub mod http;
pub mod owners;
pub mod routes;
#[cfg(any(test, target_arch = "wasm32"))]
mod token_marker;
pub use mergespan_engine::{coordinator, hint, internal};
pub use mergespan_engine::{queue_api, store};
pub mod ingress;
#[cfg(target_arch = "wasm32")]
pub mod runtime;
