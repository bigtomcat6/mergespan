// SPDX-License-Identifier: AGPL-3.0-only
//! Cloudflare adapters for the runtime-neutral dashboard.
//!
//! This module supplies the platform boundaries the engine dashboard cannot
//! implement itself:
//!
//! * [`config`] — reads the App id/private key and the dashboard OAuth/session
//!   bindings from the Worker environment;
//! * [`entropy`] — fills OAuth state and CSRF values from WebCrypto
//!   `crypto.getRandomValues()` and fails closed when it is unavailable;
//! * [`gateway`] — exchanges the OAuth code, discovers installed repositories
//!   and verifies collaborator permissions through the existing GitHub App
//!   signer and bounded HTTPS transport;
//! * [`repository`] — forwards already-authorized reads/actions to the
//!   repository's Durable Object over the existing signed internal request;
//! * [`handler`] — converts Workers requests/responses and owns the isolate
//!   cache for the composed dashboard service;
//! * [`classify`] and [`protocol`] — pure, host-testable validation and the
//!   versioned Worker -> DO wire contract.
//!
//! This module is registered only in the default single-Worker build:
//!
//! ```ignore
//! #[cfg(not(feature = "ingress-only"))]
//! pub mod dashboard;
//! ```
//!
//! The ingress-only artifact keeps its existing `/health` + `/webhook` surface
//! and does not compile dashboard, crypto or GitHub orchestration code.

pub mod classify;
#[cfg(test)]
mod guard;
#[cfg(target_arch = "wasm32")]
pub mod local;
pub mod protocol;

#[cfg(target_arch = "wasm32")]
pub mod config;
#[cfg(target_arch = "wasm32")]
pub mod entropy;
#[cfg(target_arch = "wasm32")]
pub mod gateway;
#[cfg(target_arch = "wasm32")]
pub mod handler;
#[cfg(target_arch = "wasm32")]
pub mod repository;

#[cfg(target_arch = "wasm32")]
pub use config::{DashboardSettings, SettingsError};
#[cfg(target_arch = "wasm32")]
pub use entropy::WebCryptoEntropy;
#[cfg(target_arch = "wasm32")]
pub use gateway::CloudflareGateway;
#[cfg(target_arch = "wasm32")]
pub use handler::{handle_request, handle_static};
