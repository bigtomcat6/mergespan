// SPDX-License-Identifier: AGPL-3.0-only
//! Short-lived signed OAuth state and runtime entropy.
//!
//! The OAuth state cookie prevents a cross-site login CSRF: the callback must
//! present both the `state` query parameter and a cookie signed by this
//! process. The cookie is intentionally short-lived (10 minutes) and is
//! cleared on every callback, successful or not.

use std::sync::atomic::{AtomicU64, Ordering};

use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::base64url;
use super::session::SessionError;

/// OAuth state cookie name.
pub const OAUTH_STATE_COOKIE_NAME: &str = "mergespan_oauth_state";
/// Ten minutes is long enough for a slow login and short enough to bound replay.
pub const OAUTH_STATE_LIFETIME_MS: u64 = 10 * 60 * 1000;
/// Number of random bytes in the state value.
const STATE_BYTES: usize = 32;

type HmacSha256 = Hmac<Sha256>;

/// A verified OAuth state cookie.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthState {
    pub state: String,
    pub expires_at_ms: u64,
}

/// Entropy failure. Production runtimes must fail the login rather than fall
/// back to a predictable value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntropyError;

/// Cryptographically secure random bytes supplied by the runtime.
pub trait Entropy: Send + Sync {
    fn fill(&self, dest: &mut [u8]) -> Result<(), EntropyError>;
}

/// Deterministic entropy for tests. Never use outside test code.
#[derive(Debug, Default)]
pub struct CounterEntropy {
    next: AtomicU64,
}

impl CounterEntropy {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Entropy for CounterEntropy {
    fn fill(&self, dest: &mut [u8]) -> Result<(), EntropyError> {
        let mut offset = 0;
        while offset < dest.len() {
            let value = self.next.fetch_add(1, Ordering::Relaxed).to_le_bytes();
            let take = (dest.len() - offset).min(value.len());
            dest[offset..offset + take].copy_from_slice(&value[..take]);
            offset += take;
        }
        Ok(())
    }
}

/// Issues and verifies OAuth state cookies.
#[derive(Clone)]
pub struct OAuthStateSigner {
    key: Vec<u8>,
}

impl OAuthStateSigner {
    /// Reuse the session secret with a distinct domain separator.
    pub fn new(secret: &[u8]) -> Result<Self, SessionError> {
        if secret.len() < super::session::MIN_SESSION_SECRET_BYTES {
            return Err(SessionError::WeakSecret);
        }
        Ok(Self {
            key: secret.to_vec(),
        })
    }

    /// Generate a fresh state and its signed cookie.
    pub fn issue(
        &self,
        now_ms: u64,
        entropy: &dyn Entropy,
    ) -> Result<(OAuthState, String), EntropyError> {
        let mut bytes = [0u8; STATE_BYTES];
        entropy.fill(&mut bytes)?;
        let state = base64url::encode(&bytes);
        let expires_at_ms = now_ms.saturating_add(OAUTH_STATE_LIFETIME_MS);
        let payload = format!("{}|{}", state, expires_at_ms);
        let signature = self.sign(&payload);
        let cookie = format!("{}.{}", base64url::encode(payload.as_bytes()), signature);
        Ok((
            OAuthState {
                state,
                expires_at_ms,
            },
            cookie,
        ))
    }

    /// Verify a cookie and return its state. Expiry is inclusive of the
    /// current millisecond: at `expires_at_ms` the state is no longer valid.
    pub fn verify(&self, cookie: &str, now_ms: u64) -> Result<OAuthState, SessionError> {
        if cookie.len() > 4096 {
            return Err(SessionError::InvalidCookie);
        }
        let Some((payload_b64, signature)) = cookie.rsplit_once('.') else {
            return Err(SessionError::InvalidCookie);
        };
        let payload_bytes = base64url::decode(payload_b64).ok_or(SessionError::InvalidCookie)?;
        let payload =
            std::str::from_utf8(&payload_bytes).map_err(|_| SessionError::InvalidCookie)?;
        if !self.verify_signature(payload, signature) {
            return Err(SessionError::InvalidCookie);
        }
        let mut parts = payload.split('|');
        let state = parts.next().ok_or(SessionError::InvalidCookie)?.to_owned();
        let expires_at_ms: u64 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or(SessionError::InvalidCookie)?;
        if parts.next().is_some() || state.is_empty() {
            return Err(SessionError::InvalidCookie);
        }
        if now_ms >= expires_at_ms {
            return Err(SessionError::Expired);
        }
        Ok(OAuthState {
            state,
            expires_at_ms,
        })
    }

    fn sign(&self, payload: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC accepts any key size");
        mac.update(b"mergespan/oauth-state/v1\0");
        mac.update(payload.as_bytes());
        base64url::encode(&mac.finalize().into_bytes())
    }

    fn verify_signature(&self, payload: &str, signature: &str) -> bool {
        let expected = self.sign(payload);
        expected.len() == signature.len()
            && expected
                .bytes()
                .zip(signature.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
    }
}

/// Compare two state strings without leaking the matching prefix length.
pub fn state_matches(expected: &str, actual: &str) -> bool {
    expected.len() == actual.len()
        && expected
            .bytes()
            .zip(actual.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signer() -> OAuthStateSigner {
        OAuthStateSigner::new(&[0x11u8; 32]).unwrap()
    }

    #[test]
    fn state_round_trip_and_uniqueness() {
        let signer = signer();
        let entropy = CounterEntropy::new();
        let (first, cookie) = signer.issue(1_000, &entropy).unwrap();
        let (second, _) = signer.issue(1_000, &entropy).unwrap();
        assert_ne!(first.state, second.state);
        assert_eq!(signer.verify(&cookie, 2_000).unwrap(), first);
    }

    #[test]
    fn state_expires_and_is_tamper_evident() {
        let signer = signer();
        let (_, cookie) = signer.issue(1_000, &CounterEntropy::new()).unwrap();
        assert_eq!(
            signer
                .verify(&cookie, 1_000 + OAUTH_STATE_LIFETIME_MS)
                .unwrap_err(),
            SessionError::Expired
        );
        let mut tampered = cookie.into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
        assert_eq!(
            signer
                .verify(std::str::from_utf8(&tampered).unwrap(), 2_000)
                .unwrap_err(),
            SessionError::InvalidCookie
        );
    }

    #[test]
    fn state_comparison_is_exact() {
        assert!(state_matches("abc", "abc"));
        assert!(!state_matches("abc", "abd"));
        assert!(!state_matches("abc", "ab"));
    }
}
