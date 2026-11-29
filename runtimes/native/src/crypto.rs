//! RS256 signing for GitHub App JWTs, backed by the pure-Rust `rsa` crate.
//!
//! Accepts PKCS#1 (`BEGIN RSA PRIVATE KEY`) or PKCS#8 (`BEGIN PRIVATE KEY`)
//! PEM. No key material is ever logged; errors are static strings.

use std::fmt;

use rsa::RsaPrivateKey;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::SignatureEncoding;
use sha2::Sha256;

/// Errors from key parsing or signing. Never contains key material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CryptoError {
    EmptyPem,
    MissingBegin,
    UnsupportedPemLabel,
    MalformedPem,
    InvalidBase64,
    InvalidDer,
    SigningFailed,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPem => f.write_str("private key PEM is empty"),
            Self::MissingBegin => f.write_str("private key PEM has no BEGIN line"),
            Self::UnsupportedPemLabel => f.write_str("unsupported PEM label"),
            Self::MalformedPem => f.write_str("malformed private key PEM"),
            Self::InvalidBase64 => f.write_str("invalid base64 in private key PEM"),
            Self::InvalidDer => f.write_str("invalid DER in private key PEM"),
            Self::SigningFailed => f.write_str("RS256 signing failed"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// A parsed RSA private key, ready for RS256 signing.
#[derive(Clone)]
pub struct SigningKey {
    key: RsaPrivateKey,
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SigningKey(***)")
    }
}

impl SigningKey {
    /// Parse a GitHub App private key from PEM (PKCS#1 or PKCS#8).
    pub fn from_pem(pem: &str) -> Result<Self, CryptoError> {
        let trimmed = pem.trim();
        if trimmed.is_empty() {
            return Err(CryptoError::EmptyPem);
        }
        if !trimmed.starts_with("-----BEGIN") {
            return Err(CryptoError::MissingBegin);
        }
        // Try PKCS#8 first, then PKCS#1. GitHub distributes both forms.
        if let Ok(key) = RsaPrivateKey::from_pkcs8_pem(trimmed) {
            return Ok(Self { key });
        }
        if let Ok(key) = RsaPrivateKey::from_pkcs1_pem(trimmed) {
            return Ok(Self { key });
        }
        Err(CryptoError::InvalidDer)
    }

    /// Sign `message` with RSASSA-PKCS1-v1_5/SHA-256, returning raw bytes.
    pub fn sign_sha256(&self, message: &[u8]) -> Result<Vec<u8>, CryptoError> {
        use rsa::signature::Signer as _;
        let signing_key = rsa::pkcs1v15::SigningKey::<Sha256>::new(self.key.clone());
        let signature = signing_key
            .try_sign(message)
            .map_err(|_| CryptoError::SigningFailed)?;
        Ok(signature.to_bytes().to_vec())
    }
}

// Implement the GitHub crate's async Signer trait so the key plugs directly
// into `GitHubApi` without an adapter.
impl mergespan_github::auth::Signer for SigningKey {
    async fn sign_rs256(
        &self,
        message: &[u8],
    ) -> Result<Vec<u8>, mergespan_github::error::SignerError> {
        self.sign_sha256(message)
            .map_err(|_| mergespan_github::error::SignerError::new("native RS256 signing failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rsa::pkcs8::EncodePrivateKey;

    /// Synthetic 1024-bit key generated at test time. Too small for a real
    /// GitHub App, but enough to exercise PEM parsing and RS256 signing.
    /// No key material is committed to the repository.
    fn test_key() -> RsaPrivateKey {
        let mut rng = rand::thread_rng();
        RsaPrivateKey::new(&mut rng, 1024).expect("generate test key")
    }

    #[test]
    fn parses_pkcs8_and_pkcs1() {
        let key = test_key();
        let pkcs8 = key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).unwrap();
        let parsed = SigningKey::from_pem(pkcs8.as_str()).unwrap();
        let sig = parsed.sign_sha256(b"hello").unwrap();
        assert_eq!(sig.len(), 128); // 1024-bit key

        let pkcs1 = key.to_pkcs1_pem(rsa::pkcs1::LineEnding::LF).unwrap();
        let parsed = SigningKey::from_pem(pkcs1.as_str()).unwrap();
        let sig2 = parsed.sign_sha256(b"hello").unwrap();
        assert_eq!(sig2.len(), 128);
    }

    #[test]
    fn rejects_empty_and_malformed_pem() {
        assert_eq!(SigningKey::from_pem("").unwrap_err(), CryptoError::EmptyPem);
        assert_eq!(
            SigningKey::from_pem("not a pem").unwrap_err(),
            CryptoError::MissingBegin
        );
        assert_eq!(
            SigningKey::from_pem("-----BEGIN PRIVATE KEY-----\n!!!!\n-----END PRIVATE KEY-----")
                .unwrap_err(),
            CryptoError::InvalidDer
        );
    }
}
