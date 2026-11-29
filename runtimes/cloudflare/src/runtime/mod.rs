//! Cloudflare runtime pieces.
//!
//! `body`, `clock`, and `response` are shared by both entrypoints. The
//! Durable Object, its SQL/orchestration adapters, and the complete Worker
//! entrypoint are only compiled in the default build; `ingress-only` links a
//! small `health` + `webhook` entrypoint instead.
pub mod body;
mod clock;
#[cfg(not(feature = "ingress-only"))]
mod durable;
#[cfg(not(feature = "ingress-only"))]
pub(crate) mod orchestration;
mod response;
#[cfg(not(feature = "ingress-only"))]
mod sql;
#[cfg(not(feature = "ingress-only"))]
mod worker;
#[cfg(feature = "ingress-only")]
mod worker_ingress;

pub use body::{read_bounded, BodyError, MAX_INTERNAL_BODY_BYTES, MAX_WEBHOOK_BODY_BYTES};
pub(crate) use clock::now;
#[cfg(not(feature = "ingress-only"))]
pub use durable::RepositoryObject;

/// Installs the platform adapters the active build needs. Idempotent.
pub fn install_adapters() {
    clock::install();
    #[cfg(not(feature = "ingress-only"))]
    orchestration::install_log_sink();
}
