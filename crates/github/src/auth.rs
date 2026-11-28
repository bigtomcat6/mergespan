//! GitHub App authentication: secret handling, RS256 signing, and app JWTs.

use std::fmt;

use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::{Error, SignerError};
use crate::validate::is_ascii_token;

/// A string that must not appear in logs.
///
/// `Debug` and `Display` always print `***`; use [`SecretString::expose`] only
/// at the point where the value is placed into an authorization header.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// Wrap a secret value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the secret. Avoid formatting this value.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether the secret is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn validate_header_value(&self) -> Result<(), Error> {
        if self.0.is_empty() {
            return Err(Error::InvalidRequest("credential is empty".into()));
        }
        if !is_ascii_token(&self.0) {
            return Err(Error::InvalidRequest(
                "credential contains an invalid character".into(),
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("***")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("***")
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self)
    }
}

/// Authentication for one REST request.
#[derive(Clone)]
pub enum Auth {
    /// App JWT, used for `/app/...` endpoints.
    AppJwt(SecretString),
    /// Installation access token, used for repository endpoints.
    InstallationToken(SecretString),
}

impl Auth {
    /// Create app-JWT authentication.
    pub fn app_jwt(jwt: impl Into<String>) -> Self {
        Self::AppJwt(SecretString::new(jwt))
    }

    /// Create installation-token authentication.
    pub fn installation_token(token: impl Into<String>) -> Self {
        Self::InstallationToken(SecretString::new(token))
    }

    /// The bearer value. Do not log or serialize it.
    pub fn bearer(&self) -> &str {
        match self {
            Self::AppJwt(secret) | Self::InstallationToken(secret) => secret.expose(),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        match self {
            Self::AppJwt(secret) | Self::InstallationToken(secret) => {
                secret.validate_header_value()
            }
        }
    }
}

impl fmt::Debug for Auth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AppJwt(_) => formatter.write_str("Auth::AppJwt(***)"),
            Self::InstallationToken(_) => formatter.write_str("Auth::InstallationToken(***)"),
        }
    }
}

/// Creates an RS256 signature for a JWT signing input.
///
/// The Cloudflare runtime implements this with WebCrypto. Tests can use a mock.
/// Implementations must not log the signing input, which is public for a JWT
/// but may be mistaken for a secret, and must not include key material in
/// [`SignerError`].
#[allow(async_fn_in_trait)]
pub trait Signer {
    /// Sign `message` with RSASSA-PKCS1-v1_5/SHA-256 and return the raw
    /// 256-byte signature.
    async fn sign_rs256(&self, message: &[u8]) -> Result<Vec<u8>, SignerError>;
}

/// Claims accepted by GitHub for an App JWT.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppJwtClaims {
    /// Issued-at time, 60 seconds in the past to tolerate clock drift.
    pub iat: u64,
    /// Expiry time, at most ten minutes after `iat`.
    pub exp: u64,
    /// GitHub App ID or client ID.
    pub iss: u64,
}

impl AppJwtClaims {
    /// Backdate applied to `iat`.
    pub const IAT_BACKDATE_SECS: u64 = 60;
    /// JWT lifetime after `now`.
    pub const LIFETIME_SECS: u64 = 540;
    /// GitHub's maximum `exp - iat`.
    pub const MAX_LIFETIME_SECS: u64 = 600;

    /// Build claims for an App JWT.
    pub fn new(app_id: u64, now_unix: u64) -> Self {
        Self {
            iat: now_unix.saturating_sub(Self::IAT_BACKDATE_SECS),
            exp: now_unix.saturating_add(Self::LIFETIME_SECS),
            iss: app_id,
        }
    }

    /// Validate the claim window for a given current time.
    pub fn is_valid_at(&self, now_unix: u64) -> bool {
        now_unix >= self.iat
            && now_unix < self.exp
            && self.exp.saturating_sub(self.iat) <= Self::MAX_LIFETIME_SECS
    }
}

#[derive(Serialize)]
struct JwtHeader {
    alg: &'static str,
    typ: &'static str,
}

/// Create a GitHub App JWT.
///
/// The signer returns a raw 256-byte RS256 signature. The output is a
/// base64url-without-padding JWT and contains no JSON whitespace.
pub async fn create_app_jwt<S: Signer + ?Sized>(
    app_id: u64,
    now_unix: u64,
    signer: &S,
) -> Result<String, Error> {
    if app_id == 0 {
        return Err(Error::InvalidRequest("app id is zero".into()));
    }

    let header = serde_json::to_vec(&JwtHeader {
        alg: "RS256",
        typ: "JWT",
    })
    .map_err(|error| Error::Serialization(error.to_string()))?;
    let claims = AppJwtClaims::new(app_id, now_unix);
    let payload =
        serde_json::to_vec(&claims).map_err(|error| Error::Serialization(error.to_string()))?;

    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let signing_input = format!("{}.{}", engine.encode(header), engine.encode(payload));
    let signature = signer
        .sign_rs256(signing_input.as_bytes())
        .await
        .map_err(Error::Signing)?;
    if signature.len() != 256 {
        return Err(Error::Signing(SignerError::new(
            "RS256 signer returned the wrong signature length",
        )));
    }

    Ok(format!("{signing_input}.{}", engine.encode(signature)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_window_is_within_github_limits() {
        let claims = AppJwtClaims::new(123, 1_800_000_000);
        assert_eq!(claims.iat, 1_800_000_000 - 60);
        assert_eq!(claims.exp, 1_800_000_000 + 540);
        assert!(claims.is_valid_at(1_800_000_000));
        assert_eq!(claims.exp - claims.iat, 600);
    }

    #[test]
    fn secret_debug_is_redacted() {
        let secret = SecretString::new("ghs_top_secret");
        assert_eq!(format!("{secret:?}"), "***");
        assert_eq!(format!("{secret}"), "***");
        assert!(!format!("{:?}", Auth::installation_token("abc")).contains("abc"));
    }
}
