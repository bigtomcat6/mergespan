//! Workers-runtime glue. This module is compiled only for
//! `wasm32-unknown-unknown`; the platform modules it wraps are portable and
//! have native unit tests.

pub mod body;
mod durable;
pub(crate) mod orchestration;
mod sql;
mod worker;

pub use body::{read_bounded, BodyError, MAX_INTERNAL_BODY_BYTES, MAX_WEBHOOK_BODY_BYTES};
pub use durable::RepositoryObject;
