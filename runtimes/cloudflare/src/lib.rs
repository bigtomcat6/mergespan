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
//!
//! The coordinator, GitHub command adapter, hint envelope, internal signer and
//! durable persistence live in the runtime-neutral `mergespan-engine` crate and
//! are re-exported here. The Worker entrypoint and Durable Object class live
//! under [`runtime`] and are compiled only for wasm32. The default Worker
//! adds dashboard pages, `/auth/*` and `/api/v1/*`; only those authenticated
//! API requests reach a repository DO, through a signed internal request. The
//! ordinary webhook and `/health` routes are unchanged.
//!
//! With the `ingress-only` feature the artifact is the optional split ingress
//! Worker: the Durable Object class, SQLite store, GitHub orchestration, and
//! RSA signing are compiled out. The public routes, body cap, status mapping,
//! and signed `/internal/notify` contract are unchanged.
pub mod config;
#[cfg(not(feature = "ingress-only"))]
pub mod crypto;
#[cfg(not(feature = "ingress-only"))]
pub mod dashboard;
#[cfg(not(feature = "ingress-only"))]
pub mod http;
pub mod routes;
#[cfg(all(not(feature = "ingress-only"), any(test, target_arch = "wasm32")))]
mod token_marker;
pub use mergespan_engine::{coordinator, hint, internal};
#[cfg(not(feature = "ingress-only"))]
pub use mergespan_engine::{queue_api, store};
#[cfg(any(test, target_arch = "wasm32"))]
mod ingress;
#[cfg(target_arch = "wasm32")]
pub mod runtime;
