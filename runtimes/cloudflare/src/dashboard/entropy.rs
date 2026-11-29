// SPDX-License-Identifier: AGPL-3.0-only
//! WebCrypto entropy for OAuth state and session CSRF values.
//!
//! The dashboard never falls back to a counter or the wall clock when the
//! platform CSPRNG is unavailable: a failed `/auth/login` is safer than a
//! predictable state cookie.

use mergespan_engine::dashboard::{Entropy, EntropyError};
use wasm_bindgen::JsCast;

/// Entropy backed by the Workers WebCrypto binding.
#[derive(Clone, Copy, Debug, Default)]
pub struct WebCryptoEntropy;

impl Entropy for WebCryptoEntropy {
    fn fill(&self, dest: &mut [u8]) -> Result<(), EntropyError> {
        if dest.is_empty() {
            return Ok(());
        }
        let crypto = crypto().ok_or(EntropyError)?;
        crypto
            .get_random_values_with_u8_array(dest)
            .map(|_| ())
            .map_err(|_| EntropyError)
    }
}

fn crypto() -> Option<web_sys::Crypto> {
    let value = js_sys::Reflect::get(
        &js_sys::global(),
        &wasm_bindgen::JsValue::from_str("crypto"),
    )
    .ok()?;
    value.dyn_into::<web_sys::Crypto>().ok()
}
