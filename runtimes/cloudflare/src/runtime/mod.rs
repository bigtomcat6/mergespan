//! Cloudflare runtime pieces: the Worker entrypoint, the Durable Object, and
//! their SQL/orchestration adapters, plus the shared `body`, `clock`, and
//! `response` helpers.
pub mod body;
mod clock;
mod durable;
pub(crate) mod orchestration;
mod response;
mod sql;
mod worker;

pub use body::{read_bounded, BodyError, MAX_INTERNAL_BODY_BYTES, MAX_WEBHOOK_BODY_BYTES};
pub(crate) use clock::now;
pub use durable::RepositoryObject;

/// Installs the platform adapters the Worker needs. Idempotent.
pub fn install_adapters() {
    clock::install();
    orchestration::install_log_sink();
}
