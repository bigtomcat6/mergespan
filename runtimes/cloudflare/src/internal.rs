//! HMAC-SHA256 authentication for Worker -> Durable Object internal calls.
//!
//! The Worker never exposes the Durable Object namespace publicly. The
//! gateway obtains a stub from the private `REPOSITORY` binding and signs each
//! internal request. The DO rejects anything without a current, valid
//! signature.
//!
//! The canonical string is:
//!
//! ```text
//! mergespan/internal/v1\n
//! <unix timestamp in milliseconds>\n
//! <HTTP method>\n
//! <path and query>\n
//! <lowercase hex SHA-256 of the body>
//! ```
//!
//! Implementations must use a fresh random secret of at least 32 bytes. The
//! module intentionally has no logging path.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::fmt;

pub const HEADER_TIMESTAMP: &str = "x-mergespan-internal-timestamp";
pub const HEADER_SIGNATURE: &str = "x-mergespan-internal-signature";
pub const MIN_KEY_BYTES: usize = 32;
/// Maximum accepted clock skew for a signed internal request.
pub const MAX_CLOCK_SKEW_MS: u64 = 60_000;

const DOMAIN: &[u8] = b"mergespan/internal/v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthError {
    WeakKey,
    MissingTimestamp,
    MissingSignature,
    InvalidTimestamp,
    TimestampOutsideWindow,
    InvalidSignature,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WeakKey => f.write_str("internal signing key must be at least 32 bytes"),
            Self::MissingTimestamp => f.write_str("internal timestamp header is missing"),
            Self::MissingSignature => f.write_str("internal signature header is missing"),
            Self::InvalidTimestamp => f.write_str("internal timestamp header is invalid"),
            Self::TimestampOutsideWindow => {
                f.write_str("internal request timestamp is outside the allowed window")
            }
            Self::InvalidSignature => f.write_str("internal request signature is invalid"),
        }
    }
}

impl std::error::Error for AuthError {}

/// A shared HMAC key. Debug output is redacted.
#[derive(Clone)]
pub struct InternalSigner {
    key: Vec<u8>,
}

impl fmt::Debug for InternalSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InternalSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl InternalSigner {
    pub fn for_webhook_secret(secret: &str) -> Option<Self> {
        if secret.is_empty() {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(b"mergespan/internal/key/v1\0");
        hash.update(secret.as_bytes());
        Self::new(hash.finalize()).ok()
    }

    pub fn new(key: impl AsRef<[u8]>) -> Result<Self, AuthError> {
        let key = key.as_ref();
        if key.len() < MIN_KEY_BYTES {
            return Err(AuthError::WeakKey);
        }
        Ok(Self { key: key.to_vec() })
    }

    /// Returns the lowercase hex HMAC-SHA256 signature.
    pub fn sign(
        &self,
        method: &str,
        path_and_query: &str,
        timestamp_ms: u64,
        body: &[u8],
    ) -> String {
        let canonical = canonical_message(method, path_and_query, timestamp_ms, body);
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC accepts any key size");
        mac.update(canonical.as_bytes());
        hex_lower(&mac.finalize().into_bytes())
    }

    /// Verifies a signature and requires the timestamp to be within
    /// [`MAX_CLOCK_SKEW_MS`] of `now_ms`.
    pub fn verify(
        &self,
        method: &str,
        path_and_query: &str,
        timestamp_ms: u64,
        body: &[u8],
        signature_hex: &str,
        now_ms: u64,
    ) -> Result<(), AuthError> {
        if timestamp_ms.abs_diff(now_ms) > MAX_CLOCK_SKEW_MS {
            return Err(AuthError::TimestampOutsideWindow);
        }
        let signature = hex_decode(signature_hex).ok_or(AuthError::InvalidSignature)?;
        let canonical = canonical_message(method, path_and_query, timestamp_ms, body);
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC accepts any key size");
        mac.update(canonical.as_bytes());
        mac.verify_slice(&signature)
            .map_err(|_| AuthError::InvalidSignature)
    }

    /// Convenience wrapper for request handlers.
    pub fn verify_headers<F>(
        &self,
        header: F,
        method: &str,
        path_and_query: &str,
        body: &[u8],
        now_ms: u64,
    ) -> Result<(), AuthError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let timestamp = header(HEADER_TIMESTAMP).ok_or(AuthError::MissingTimestamp)?;
        let timestamp_ms = timestamp
            .parse::<u64>()
            .map_err(|_| AuthError::InvalidTimestamp)?;
        let signature = header(HEADER_SIGNATURE).ok_or(AuthError::MissingSignature)?;
        self.verify(
            method,
            path_and_query,
            timestamp_ms,
            body,
            &signature,
            now_ms,
        )
    }
}

fn canonical_message(method: &str, path_and_query: &str, timestamp_ms: u64, body: &[u8]) -> String {
    let body_hash = Sha256::digest(body);
    format!(
        "{}\n{}\n{}\n{}\n{}",
        std::str::from_utf8(DOMAIN).expect("ASCII domain"),
        timestamp_ms,
        method,
        path_and_query,
        hex_lower(&body_hash)
    )
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(input.len() / 2);
    let bytes = input.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let high = hex_nibble(pair[0])?;
        let low = hex_nibble(pair[1])?;
        out.push((high << 4) | low);
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signer() -> InternalSigner {
        InternalSigner::new([0x5au8; MIN_KEY_BYTES]).unwrap()
    }

    #[test]
    fn round_trip_and_request_binding() {
        let signer = signer();
        let signature = signer.sign("POST", "/internal/event?x=1", 1_000, b"{\"a\":1}");
        signer
            .verify(
                "POST",
                "/internal/event?x=1",
                1_000,
                b"{\"a\":1}",
                &signature,
                1_000,
            )
            .unwrap();

        for (method, path, body) in [
            ("GET", "/internal/event?x=1", b"{\"a\":1}".as_slice()),
            ("POST", "/internal/event?x=2", b"{\"a\":1}".as_slice()),
            ("POST", "/internal/event?x=1", b"{\"a\":2}".as_slice()),
        ] {
            assert_eq!(
                signer
                    .verify(method, path, 1_000, body, &signature, 1_000)
                    .unwrap_err(),
                AuthError::InvalidSignature
            );
        }
    }

    #[test]
    fn timestamp_window_is_enforced_both_directions() {
        let signer = signer();
        let signature = signer.sign("POST", "/x", 100_000, b"");
        assert_eq!(
            signer
                .verify(
                    "POST",
                    "/x",
                    100_000,
                    b"",
                    &signature,
                    100_000 + MAX_CLOCK_SKEW_MS + 1
                )
                .unwrap_err(),
            AuthError::TimestampOutsideWindow
        );
        assert_eq!(
            signer
                .verify(
                    "POST",
                    "/x",
                    100_000,
                    b"",
                    &signature,
                    100_000 - MAX_CLOCK_SKEW_MS - 1
                )
                .unwrap_err(),
            AuthError::TimestampOutsideWindow
        );
        signer
            .verify(
                "POST",
                "/x",
                100_000,
                b"",
                &signature,
                100_000 + MAX_CLOCK_SKEW_MS,
            )
            .unwrap();
    }

    #[test]
    fn wrong_key_and_malformed_signature_are_rejected() {
        let signer = signer();
        let other = InternalSigner::new([0x11u8; MIN_KEY_BYTES]).unwrap();
        let signature = signer.sign("POST", "/x", 1_000, b"");
        assert_eq!(
            other
                .verify("POST", "/x", 1_000, b"", &signature, 1_000)
                .unwrap_err(),
            AuthError::InvalidSignature
        );
        for malformed in ["", "abc", "zz", "00"] {
            assert_eq!(
                signer
                    .verify("POST", "/x", 1_000, b"", malformed, 1_000)
                    .unwrap_err(),
                AuthError::InvalidSignature
            );
        }
    }

    #[test]
    fn headers_are_required() {
        let signer = signer();
        assert_eq!(
            signer
                .verify_headers(|_| None, "GET", "/x", b"", 0)
                .unwrap_err(),
            AuthError::MissingTimestamp
        );
        assert_eq!(
            signer
                .verify_headers(
                    |name| (name == HEADER_TIMESTAMP).then(|| "1".to_string()),
                    "GET",
                    "/x",
                    b"",
                    1,
                )
                .unwrap_err(),
            AuthError::MissingSignature
        );
        assert_eq!(
            signer
                .verify_headers(
                    |name| match name {
                        HEADER_TIMESTAMP => Some("not-a-number".to_string()),
                        _ => None,
                    },
                    "GET",
                    "/x",
                    b"",
                    1,
                )
                .unwrap_err(),
            AuthError::InvalidTimestamp
        );
    }

    #[test]
    fn weak_key_is_rejected_and_debug_redacts() {
        assert_eq!(
            InternalSigner::new([0u8; MIN_KEY_BYTES - 1]).unwrap_err(),
            AuthError::WeakKey
        );
        assert!(format!("{:?}", signer()).contains("<redacted>"));
        assert!(!format!("{:?}", signer()).contains("5a"));
    }

    #[test]
    fn hex_helpers_are_strict() {
        assert_eq!(hex_decode("00ffA0").unwrap(), vec![0x00, 0xff, 0xa0]);
        assert_eq!(hex_decode("0"), None);
        assert_eq!(hex_decode("gg"), None);
        assert_eq!(hex_lower(&[0x00, 0xff, 0xa0]), "00ffa0");
    }
}
