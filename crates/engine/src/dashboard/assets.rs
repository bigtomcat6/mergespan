// SPDX-License-Identifier: AGPL-3.0-only
//! Static asset boundary for the dashboard.
//!
//! Task B produces `web/`. Each runtime embeds that directory at build time
//! and supplies a [`StaticAssets`] implementation. The engine never reads the
//! filesystem: Cloudflare Workers Static Assets and the native `include_bytes!`
//! build step are the two adapters.
//!
//! When task B has not landed yet, the native build emits an empty table and
//! the service serves [`PLACEHOLDER_INDEX`] with status 200. This keeps the
//! branch buildable and makes the missing frontend visible without exposing
//! any API or authentication surface.

/// One embedded file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Asset {
    pub body: &'static [u8],
    pub content_type: &'static str,
}

/// Lookup interface implemented by a runtime's embedded asset table.
pub trait StaticAssets: Send + Sync {
    /// Exact path lookup, including the leading slash.
    fn get(&self, path: &str) -> Option<Asset>;

    /// The SPA document. `None` means the build did not include task B assets.
    fn index(&self) -> Option<Asset>;
}

/// Asset source with no files. Used by tests and by builds without `web/`.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoAssets;

impl StaticAssets for NoAssets {
    fn get(&self, _path: &str) -> Option<Asset> {
        None
    }

    fn index(&self) -> Option<Asset> {
        None
    }
}

/// Minimal document served until the real `web/index.html` is available.
///
/// It has no scripts and no inline styles, so it stays inside the strict CSP.
pub const PLACEHOLDER_INDEX: &[u8] = br#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>MergeSpan</title>
</head>
<body>
<h1>MergeSpan</h1>
<p>The dashboard frontend is not installed in this build.</p>
<p><a href="/auth/login">Sign in with GitHub</a></p>
</body>
</html>
"#;

/// Content type used for the placeholder document.
pub const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_assets_is_empty_and_placeholder_is_script_free() {
        assert!(NoAssets.get("/index.html").is_none());
        assert!(NoAssets.index().is_none());
        assert!(!PLACEHOLDER_INDEX
            .windows(7)
            .any(|window| window == b"<script"));
    }
}
