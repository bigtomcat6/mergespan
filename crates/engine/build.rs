// SPDX-License-Identifier: AGPL-3.0-only
//! Embed the full Git commit that produced this engine build.
//!
//! The native runtime and the Cloudflare Worker both depend on this crate, so
//! one build script gives both artifacts the same version and commit identity.
//! The commit is resolved from the repository's actual `HEAD` at compile time;
//! there is no runtime `git` call and no cached value that can go stale while
//! a process is running.
//!
//! Every mutable Git path that can change `HEAD` is registered with Cargo:
//! the worktree-specific `HEAD`, the branch ref when `HEAD` is symbolic, and
//! `packed-refs` for repos that keep branches packed. This makes a normal
//! commit, a branch update in a linked worktree, a tag checkout, or a
//! packed-ref update rebuilds the crate and the binaries that depend on it.
//!
//! If Git is unavailable, the workspace root is not the Git top-level (for
//! example a source export extracted inside another repository), or `HEAD`
//! does not resolve, the build still succeeds with `unknown`; source archives
//! remain buildable and dashboard diagnostics report the fallback honestly.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let repo = Path::new(&manifest).join("../..");
    let repo = std::fs::canonicalize(&repo).unwrap_or(repo);

    // Only trust Git metadata when the workspace root itself is the Git
    // top-level. A source export extracted inside some unrelated repository
    // must fall back to `unknown` instead of embedding the enclosing repo's
    // commit.
    let git_root = git(&repo, &["rev-parse", "--show-toplevel"])
        .and_then(|path| std::fs::canonicalize(path).ok());
    let trusted_git_root = git_root.as_deref() == Some(repo.as_path());

    let commit = if trusted_git_root {
        git(&repo, &["rev-parse", "--verify", "HEAD^{commit}"])
    } else {
        None
    }
    .filter(|value| is_full_commit(value))
    .unwrap_or_else(|| "unknown".to_owned());
    // Always emit the value, including the fallback: an ambient environment
    // variable must not be able to make a build claim a different commit.
    println!("cargo:rustc-env=MERGESPAN_GIT_COMMIT={commit}");

    // Watch every file whose contents decide what `HEAD` resolves to. Use the
    // paths Git reports rather than assuming `.git/` is a directory: linked
    // worktrees (including a tag checkout in a temporary worktree) keep HEAD
    // in the worktree's own gitdir and refs in the common gitdir. Do not
    // register an enclosing repository's paths for a rejected export.
    if trusted_git_root {
        track_git_path(&repo, "HEAD");
        if let Some(branch) = git(&repo, &["symbolic-ref", "-q", "HEAD"]) {
            track_git_path(&repo, &branch);
        }
        track_git_path(&repo, "packed-refs");
    }
}

fn track_git_path(repo: &Path, name: &str) {
    let Some(path) = git(repo, &["rev-parse", "--git-path", name]) else {
        return;
    };
    let path = PathBuf::from(path);
    let path = if path.is_absolute() {
        path
    } else {
        repo.join(path)
    };
    println!("cargo:rerun-if-changed={}", path.display());
}

fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn is_full_commit(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
