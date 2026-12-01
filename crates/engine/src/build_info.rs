// SPDX-License-Identifier: AGPL-3.0-only
//! Compile-time build identity for the dashboard.
//!
//! [`VERSION`] comes from the workspace package version and [`GIT_COMMIT`]
//! from `build.rs` at compile time. Neither is read from the filesystem or
//! environment while a process is running, so a running binary cannot report
//! a commit different from the sources it was built from.

/// Root workspace version compiled into this engine.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Full Git commit compiled into this engine, or `unknown` when the workspace
/// is not its repository top-level or has no Git metadata.
pub const GIT_COMMIT: &str = match option_env!("MERGESPAN_GIT_COMMIT") {
    Some(commit) => commit,
    None => "unknown",
};

/// Version and commit shape shared by the native runtime and the Worker.
pub fn version() -> &'static str {
    VERSION
}

/// Full Git commit, or `unknown` when it was unavailable at build time.
pub fn git_commit() -> &'static str {
    GIT_COMMIT
}
