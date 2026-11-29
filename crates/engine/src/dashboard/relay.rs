// SPDX-License-Identifier: AGPL-3.0-only
//! Signing key for the authenticated Worker -> repository DO dashboard relay.
//!
//! The relay key is derived from the dashboard's `SESSION_SECRET` with HMAC
//! and the fixed purpose label below. It is deliberately separate from
//! `GITHUB_WEBHOOK_SECRET`: the split ingress Worker receives only the webhook
//! secret and must not be able to sign dashboard operations, and a dashboard
//! signature must never authenticate a webhook or notify hop.
//!
//! There is no fallback. If `SESSION_SECRET` is missing or too short, the
//! dashboard relay is unavailable and must fail closed.

use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::dashboard::session::MIN_SESSION_SECRET_BYTES;
use crate::internal::InternalSigner;

/// Fixed domain-separation label for the dashboard relay MAC key.
pub const DASHBOARD_DO_KEY_LABEL: &[u8] = b"mergespan/dashboard-do/v1";

/// Derive the repository-DO relay signer from `SESSION_SECRET`.
///
/// The returned signer uses the existing internal-request canonical string
/// with the derived 32-byte key. Callers must pass the same value to the
/// Worker signer and the Durable Object verifier.
pub fn do_relay_signer(session_secret: &[u8]) -> Option<InternalSigner> {
    if session_secret.len() < MIN_SESSION_SECRET_BYTES {
        return None;
    }
    let mut mac =
        Hmac::<Sha256>::new_from_slice(session_secret).expect("HMAC accepts any key size");
    mac.update(DASHBOARD_DO_KEY_LABEL);
    InternalSigner::new(mac.finalize().into_bytes()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internal::HEADER_SIGNATURE;

    const SESSION_SECRET: &[u8] = &[0x5au8; 32];

    #[test]
    fn the_relay_key_is_not_the_webhook_key() {
        let secret = std::str::from_utf8(SESSION_SECRET).unwrap();
        let relay = do_relay_signer(secret.as_bytes()).unwrap();
        let webhook = InternalSigner::for_webhook_secret(secret).unwrap();
        let signature = relay.sign("POST", "/internal/dashboard", 1_000, b"{}");
        assert_eq!(
            webhook.verify(
                "POST",
                "/internal/dashboard",
                1_000,
                b"{}",
                &signature,
                1_000
            ),
            Err(crate::internal::AuthError::InvalidSignature),
            "a webhook key must not verify a dashboard relay request"
        );

        let webhook_signature = webhook.sign("POST", "/internal/notify", 1_000, b"{}");
        assert_eq!(
            relay.verify(
                "POST",
                "/internal/notify",
                1_000,
                b"{}",
                &webhook_signature,
                1_000
            ),
            Err(crate::internal::AuthError::InvalidSignature),
            "a dashboard key must not verify a notify hop"
        );
    }

    #[test]
    fn the_relay_signer_round_trips_and_rejects_other_secrets() {
        let relay = do_relay_signer(SESSION_SECRET).unwrap();
        let signature = relay.sign("POST", "/internal/dashboard", 1_000, b"{\"a\":1}");
        relay
            .verify(
                "POST",
                "/internal/dashboard",
                1_000,
                b"{\"a\":1}",
                &signature,
                1_000,
            )
            .unwrap();

        let other = do_relay_signer(&[0x11u8; 32]).unwrap();
        assert_eq!(
            other.verify(
                "POST",
                "/internal/dashboard",
                1_000,
                b"{\"a\":1}",
                &signature,
                1_000,
            ),
            Err(crate::internal::AuthError::InvalidSignature)
        );
    }

    #[test]
    fn a_short_or_missing_session_secret_has_no_fallback() {
        assert!(do_relay_signer(&[0u8; 31]).is_none());
        assert!(do_relay_signer(b"").is_none());
        assert!(do_relay_signer(SESSION_SECRET).is_some());
        assert!(format!("{:?}", do_relay_signer(SESSION_SECRET).unwrap()).contains("<redacted>"));
        assert_eq!(HEADER_SIGNATURE, "x-mergespan-internal-signature");
    }
}
