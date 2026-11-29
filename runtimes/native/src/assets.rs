// SPDX-License-Identifier: AGPL-3.0-only
//! Native static asset table generated from `web/` at build time.
//!
//! The generated module is empty when task B has not landed. In that case the
//! engine's placeholder page is served and API/auth endpoints stay available
//! only when the dashboard is configured, exactly as with real assets.

use mergespan_engine::dashboard::{Asset, StaticAssets};

include!(concat!(env!("OUT_DIR"), "/static_assets.rs"));

/// The compiled-in `web/` table.
#[derive(Clone, Copy, Debug, Default)]
pub struct EmbeddedAssets;

impl StaticAssets for EmbeddedAssets {
    fn get(&self, path: &str) -> Option<Asset> {
        FILES
            .iter()
            .find(|(candidate, _, _)| *candidate == path)
            .map(|(_, body, content_type)| Asset { body, content_type })
    }

    fn index(&self) -> Option<Asset> {
        INDEX.map(|(body, content_type)| Asset { body, content_type })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_assets_are_a_clean_404_and_no_path_escapes() {
        assert!(EmbeddedAssets.get("/../../etc/passwd").is_none());
        assert!(EmbeddedAssets.get("/").is_none());
        // This assertion flips when task B lands and `web/index.html` is
        // compiled in; both states must pass without editing the test.
        assert_eq!(EmbeddedAssets.get("/index.html").is_some(), INDEX.is_some());
    }

    #[test]
    fn every_generated_asset_is_reachable_by_its_url_path() {
        for (path, body, content_type) in FILES {
            let asset = EmbeddedAssets
                .get(path)
                .expect("generated asset must be found");
            assert_eq!(asset.body, *body);
            assert_eq!(asset.content_type, *content_type);
        }
    }
}
