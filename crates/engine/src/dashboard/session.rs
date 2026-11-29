// SPDX-License-Identifier: AGPL-3.0-only
//! HMAC-signed session cookies for the dashboard.
//!
//! Sessions carry only the identity needed to re-authorize requests; the
//! GitHub user token is discarded immediately after the OAuth callback. The
//! cookie value is `base64url(payload).base64url(hmac)` where the payload is
//! `user_id|login|csrf_token|expires_at_ms`. The HMAC covers the literal
//! payload string so a truncated or reordered field cannot be accepted.
//!
//! The signing key must be at least 32 bytes of cryptographic randomness. The
//! runtime loads it from a credential file or secret store; this module never
//! reads the filesystem itself.

use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::base64url;

/// Minimum session-secret length (bytes). Matches the internal signer rule.
pub const MIN_SESSION_SECRET_BYTES: usize = 32;
/// Session lifetime. Chosen to match the spec's 12-hour bound.
pub const SESSION_LIFETIME_MS: u64 = 12 * 60 * 60 * 1000;
/// Cookie name used by every runtime.
pub const SESSION_COOKIE_NAME: &str = "mergespan_session";
/// Maximum signed repository cursor accepted from a query string.
pub const MAX_REPOSITORY_CURSOR_BYTES: usize = 3072;
/// Maximum adapter continuation state embedded in one signed cursor.
///
/// The state is embedded once and the complete payload is base64url-encoded
/// once, so this bound keeps the emitted cursor comfortably below
/// [`MAX_REPOSITORY_CURSOR_BYTES`] and the query-string limits of both
/// runtimes. [`CursorSigner::issue`] refuses a larger state rather than emit a
/// cursor the service would reject on the next request.
pub const MAX_REPOSITORY_CURSOR_STATE_BYTES: usize = 2000;

type HmacSha256 = Hmac<Sha256>;

/// Errors returned when a session cookie cannot be trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// The signing key is too short or empty.
    WeakSecret,
    /// The cookie value is missing, malformed or has an invalid signature.
    InvalidCookie,
    /// The session has expired according to the embedded timestamp.
    Expired,
}

/// A verified dashboard identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    /// GitHub numeric user ID. Stable across renames.
    pub user_id: u64,
    /// GitHub login at the time the session was issued. Display-only.
    pub login: String,
    /// Per-session CSRF token. Rotated on login; verified on every POST.
    pub csrf_token: String,
    /// Absolute expiry in milliseconds since the Unix epoch.
    pub expires_at_ms: u64,
}

/// Issues and verifies signed session cookies.
#[derive(Clone)]
pub struct SessionSigner {
    key: Vec<u8>,
}

impl std::fmt::Debug for SessionSigner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SessionSigner(***)")
    }
}

impl SessionSigner {
    /// Build a signer from a secret that is at least [`MIN_SESSION_SECRET_BYTES`].
    pub fn new(secret: &[u8]) -> Result<Self, SessionError> {
        if secret.len() < MIN_SESSION_SECRET_BYTES {
            return Err(SessionError::WeakSecret);
        }
        Ok(Self {
            key: secret.to_vec(),
        })
    }

    /// Issue a signed cookie value for the given identity.
    pub fn issue(&self, session: &Session) -> String {
        let payload = format!(
            "{}|{}|{}|{}",
            session.user_id, session.login, session.csrf_token, session.expires_at_ms
        );
        let signature = self.sign(&payload);
        format!("{}.{}", base64url::encode(payload.as_bytes()), signature)
    }

    /// Verify a cookie value and return the embedded session when valid.
    pub fn verify(&self, cookie: &str, now_ms: u64) -> Result<Session, SessionError> {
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
        let user_id: u64 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or(SessionError::InvalidCookie)?;
        let login = parts.next().ok_or(SessionError::InvalidCookie)?.to_owned();
        let csrf_token = parts.next().ok_or(SessionError::InvalidCookie)?.to_owned();
        let expires_at_ms: u64 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or(SessionError::InvalidCookie)?;
        if parts.next().is_some() {
            return Err(SessionError::InvalidCookie);
        }
        if user_id == 0 || login.is_empty() || csrf_token.is_empty() {
            return Err(SessionError::InvalidCookie);
        }
        if now_ms >= expires_at_ms {
            return Err(SessionError::Expired);
        }
        Ok(Session {
            user_id,
            login,
            csrf_token,
            expires_at_ms,
        })
    }

    fn sign(&self, payload: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC accepts any key size");
        mac.update(b"mergespan/session/v1\0");
        mac.update(payload.as_bytes());
        base64url::encode(&mac.finalize().into_bytes())
    }

    fn verify_signature(&self, payload: &str, signature: &str) -> bool {
        let expected = self.sign(payload);
        constant_time_eq(expected.as_bytes(), signature.as_bytes())
    }
}

/// Errors returned when a signed repository cursor cannot be trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorError {
    /// The token is malformed, tampered with, or bound to another user.
    Invalid,
    /// The token is well formed but past its expiry.
    Expired,
    /// The adapter continuation is too large to fit a signed cursor.
    TooLarge,
}

/// Issues and verifies signed, expiring, user-bound repository cursors.
///
/// The cursor is query-string state, not persistence: the adapter's opaque
/// continuation is embedded in the signed token and never written to KV, D1 or
/// a Durable Object. The wire format is
/// `base64url(user_id|expires_at_ms|state).base64url(hmac)`: the state is
/// the final field and may contain `|`, and the HMAC covers the literal
/// payload. The state is encoded once, as part of the payload, rather than a
/// second time inside it; this keeps a maximum-size adapter continuation below
/// [`MAX_REPOSITORY_CURSOR_BYTES`].
#[derive(Clone)]
pub struct CursorSigner {
    key: Vec<u8>,
}

impl std::fmt::Debug for CursorSigner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CursorSigner(***)")
    }
}

impl CursorSigner {
    pub fn new(secret: &[u8]) -> Result<Self, SessionError> {
        if secret.len() < MIN_SESSION_SECRET_BYTES {
            return Err(SessionError::WeakSecret);
        }
        Ok(Self {
            key: secret.to_vec(),
        })
    }

    /// Sign the adapter's continuation state for one user.
    ///
    /// Returns [`CursorError::TooLarge`] when the state or resulting cursor
    /// would exceed the inbound bound, so a caller can never emit a `Link`
    /// that its own verifier rejects on the next request.
    pub fn issue(
        &self,
        user_id: u64,
        expires_at_ms: u64,
        state: &str,
    ) -> Result<String, CursorError> {
        if state.len() > MAX_REPOSITORY_CURSOR_STATE_BYTES {
            return Err(CursorError::TooLarge);
        }
        let payload = format!("{user_id}|{expires_at_ms}|{state}");
        let signature = self.sign(&payload);
        let cursor = format!("{}.{}", base64url::encode(payload.as_bytes()), signature);
        if cursor.len() > MAX_REPOSITORY_CURSOR_BYTES {
            return Err(CursorError::TooLarge);
        }
        Ok(cursor)
    }

    /// Verify a cursor, require the signed user to match and return the
    /// adapter state.
    pub fn verify(&self, cursor: &str, user_id: u64, now_ms: u64) -> Result<String, CursorError> {
        if cursor.len() > MAX_REPOSITORY_CURSOR_BYTES {
            return Err(CursorError::Invalid);
        }
        let Some((payload_b64, signature)) = cursor.rsplit_once('.') else {
            return Err(CursorError::Invalid);
        };
        let payload_bytes = base64url::decode(payload_b64).ok_or(CursorError::Invalid)?;
        let payload = std::str::from_utf8(&payload_bytes).map_err(|_| CursorError::Invalid)?;
        if !self.verify_signature(payload, signature) {
            return Err(CursorError::Invalid);
        }
        // The state is the remainder of the payload: only the first two
        // separators are structural, so an adapter state containing `|` is
        // preserved instead of requiring a redundant inner encoding.
        let mut parts = payload.splitn(3, '|');
        let signed_user: u64 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or(CursorError::Invalid)?;
        let expires_at_ms: u64 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or(CursorError::Invalid)?;
        let state = parts.next().ok_or(CursorError::Invalid)?;
        if signed_user == 0 || signed_user != user_id {
            return Err(CursorError::Invalid);
        }
        if now_ms >= expires_at_ms {
            return Err(CursorError::Expired);
        }
        if state.len() > MAX_REPOSITORY_CURSOR_STATE_BYTES {
            return Err(CursorError::Invalid);
        }
        Ok(state.to_owned())
    }

    fn sign(&self, payload: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC accepts any key size");
        mac.update(b"mergespan/repositories-cursor/v2\0");
        mac.update(payload.as_bytes());
        base64url::encode(&mac.finalize().into_bytes())
    }

    fn verify_signature(&self, payload: &str, signature: &str) -> bool {
        let expected = self.sign(payload);
        constant_time_eq(expected.as_bytes(), signature.as_bytes())
    }
}

/// Constant-time byte comparison. Prevents timing side-channels on signatures.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b) {
        diff |= left ^ right;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signer() -> SessionSigner {
        SessionSigner::new(&[0x42u8; MIN_SESSION_SECRET_BYTES]).unwrap()
    }

    #[test]
    fn round_trip_within_lifetime() {
        let signer = signer();
        let session = Session {
            user_id: 123,
            login: "alice".into(),
            csrf_token: "tok-abc".into(),
            expires_at_ms: 1_700_000_000_000,
        };
        let cookie = signer.issue(&session);
        let verified = signer.verify(&cookie, 1_699_999_000_000).unwrap();
        assert_eq!(verified, session);
    }

    #[test]
    fn rejects_expired_session() {
        let signer = signer();
        let session = Session {
            user_id: 1,
            login: "bob".into(),
            csrf_token: "t".into(),
            expires_at_ms: 1_000,
        };
        let cookie = signer.issue(&session);
        assert_eq!(
            signer.verify(&cookie, 2_000).unwrap_err(),
            SessionError::Expired
        );
    }

    #[test]
    fn rejects_tampered_payload_or_signature() {
        let signer = signer();
        let session = Session {
            user_id: 1,
            login: "carol".into(),
            csrf_token: "csrf".into(),
            expires_at_ms: u64::MAX,
        };
        let cookie = signer.issue(&session);
        let (payload, _sig) = cookie.rsplit_once('.').unwrap();
        let tampered = format!("{}.{}", payload, "AAAAAAAAAAAAAAAAAAAAAA");
        assert_eq!(
            signer.verify(&tampered, 0).unwrap_err(),
            SessionError::InvalidCookie
        );
        let truncated = &cookie[..cookie.len() - 1];
        assert_eq!(
            signer.verify(truncated, 0).unwrap_err(),
            SessionError::InvalidCookie
        );
    }

    #[test]
    fn rejects_a_zero_numeric_identity() {
        let signer = signer();
        let session = Session {
            user_id: 0,
            login: "nobody".into(),
            csrf_token: "csrf".into(),
            expires_at_ms: u64::MAX,
        };
        let cookie = signer.issue(&session);
        assert_eq!(
            signer.verify(&cookie, 0).unwrap_err(),
            SessionError::InvalidCookie
        );
    }

    #[test]
    fn rejects_weak_secret() {
        assert_eq!(
            SessionSigner::new(&[0u8; MIN_SESSION_SECRET_BYTES - 1]).unwrap_err(),
            SessionError::WeakSecret
        );
    }

    #[test]
    fn cursor_round_trips_and_is_bound_to_user_and_expiry() {
        let signer = CursorSigner::new(&[0x42u8; MIN_SESSION_SECRET_BYTES]).unwrap();
        let state = "page=2|offset=13";
        let cursor = signer.issue(7, 1_000, state).unwrap();
        assert_eq!(signer.verify(&cursor, 7, 999).unwrap(), state);
        assert_eq!(
            signer.verify(&cursor, 8, 999).unwrap_err(),
            CursorError::Invalid,
            "a cursor from another session user is never accepted"
        );
        assert_eq!(
            signer.verify(&cursor, 7, 1_000).unwrap_err(),
            CursorError::Expired
        );
        let (payload, _) = cursor.rsplit_once('.').unwrap();
        let tampered = format!("{payload}.AAAAAAAAAAAAAAAAAAAAAA");
        assert_eq!(
            signer.verify(&tampered, 7, 999).unwrap_err(),
            CursorError::Invalid
        );
        assert_eq!(
            signer.verify("not-a-cursor", 7, 999).unwrap_err(),
            CursorError::Invalid
        );
    }

    #[test]
    fn a_near_limit_state_round_trips_below_the_inbound_cursor_limit() {
        let signer = CursorSigner::new(&[0x42u8; MIN_SESSION_SECRET_BYTES]).unwrap();
        let state = "x".repeat(MAX_REPOSITORY_CURSOR_STATE_BYTES);
        // The widest identity and expiry fields must still fit.
        let cursor = signer.issue(u64::MAX, u64::MAX, &state).unwrap();
        assert!(
            cursor.len() <= MAX_REPOSITORY_CURSOR_BYTES,
            "{} > {}",
            cursor.len(),
            MAX_REPOSITORY_CURSOR_BYTES
        );
        assert_eq!(
            signer.verify(&cursor, u64::MAX, u64::MAX - 1).unwrap(),
            state
        );
        assert_eq!(
            signer
                .verify(&cursor, u64::MAX - 1, u64::MAX - 1)
                .unwrap_err(),
            CursorError::Invalid,
            "the near-limit cursor stays user-bound"
        );
        assert_eq!(
            signer
                .issue(1, 1, &"x".repeat(MAX_REPOSITORY_CURSOR_STATE_BYTES + 1))
                .unwrap_err(),
            CursorError::TooLarge
        );
    }
}
