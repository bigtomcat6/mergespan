//! GitHub App private-key handling and WebCrypto RS256 signing.
//!
//! GitHub distributes App private keys as PEM. Historically these are PKCS#1
//! (`RSA PRIVATE KEY`); newer downloads may be PKCS#8 (`PRIVATE KEY`).
//! WebCrypto only imports PKCS#8, so PKCS#1 input is wrapped in a minimal
//! PKCS#8 `PrivateKeyInfo` before import.
//!
//! This module never formats or logs key material. Error variants are static
//! categories, and parsed DER is kept private.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use std::fmt;

/// PEM label for the PKCS#1 form GitHub historically returns.
pub const PEM_LABEL_PKCS1: &str = "RSA PRIVATE KEY";
/// PEM label for the PKCS#8 form.
pub const PEM_LABEL_PKCS8: &str = "PRIVATE KEY";
/// PEM label that this runtime intentionally does not support.
pub const PEM_LABEL_ENCRYPTED: &str = "ENCRYPTED PRIVATE KEY";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CryptoError {
    EmptyPem,
    MissingBegin,
    UnsupportedPemLabel,
    EncryptedKeyUnsupported,
    MalformedPem,
    InvalidBase64,
    InvalidDer,
    WebCryptoImport,
    WebCryptoSign,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPem => f.write_str("private key PEM is empty"),
            Self::MissingBegin => f.write_str("private key PEM has no BEGIN line"),
            Self::UnsupportedPemLabel => f.write_str("private key PEM label is not supported"),
            Self::EncryptedKeyUnsupported => {
                f.write_str("encrypted private keys are not supported")
            }
            Self::MalformedPem => f.write_str("private key PEM is malformed"),
            Self::InvalidBase64 => f.write_str("private key PEM body is not valid base64"),
            Self::InvalidDer => f.write_str("private key DER is malformed"),
            Self::WebCryptoImport => f.write_str("WebCrypto rejected the private key"),
            Self::WebCryptoSign => f.write_str("WebCrypto signature failed"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// A parsed PKCS#8 DER key. Deliberately has no `Debug`/`Display` impl so it
/// cannot be accidentally printed with `{:?}`.
pub(crate) struct ParsedPrivateKey {
    pkcs8_der: Vec<u8>,
}

impl fmt::Debug for ParsedPrivateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedPrivateKey")
            .field("pkcs8_der", &"<redacted>")
            .finish()
    }
}

impl ParsedPrivateKey {
    pub(crate) fn from_github_pem(pem: &str) -> Result<Self, CryptoError> {
        let normalized = normalize_pem_input(pem);
        if normalized.trim().is_empty() {
            return Err(CryptoError::EmptyPem);
        }

        let mut lines = normalized
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty());
        let begin = lines.next().ok_or(CryptoError::EmptyPem)?;
        let label = begin
            .strip_prefix("-----BEGIN ")
            .and_then(|rest| rest.strip_suffix("-----"))
            .ok_or(CryptoError::MissingBegin)?;
        match label {
            PEM_LABEL_PKCS1 | PEM_LABEL_PKCS8 => {}
            PEM_LABEL_ENCRYPTED => return Err(CryptoError::EncryptedKeyUnsupported),
            _ => return Err(CryptoError::UnsupportedPemLabel),
        }

        let expected_end = format!("-----END {label}-----");
        let mut body = String::new();
        let mut saw_end = false;
        for line in lines {
            if line == expected_end {
                saw_end = true;
                break;
            }
            if line.starts_with("-----") {
                return Err(CryptoError::MalformedPem);
            }
            body.push_str(line);
        }
        if !saw_end || body.is_empty() {
            return Err(CryptoError::MalformedPem);
        }

        let der = BASE64
            .decode(body.as_bytes())
            .map_err(|_| CryptoError::InvalidBase64)?;
        validate_der_sequence(&der)?;

        let pkcs8_der = if label == PEM_LABEL_PKCS1 {
            pkcs1_to_pkcs8(&der)
        } else {
            der
        };
        validate_der_sequence(&pkcs8_der)?;
        Ok(Self { pkcs8_der })
    }
}

/// Normalizes common secret-storage forms: CRLF line endings, and literal
/// `\n`/`\r\n` escapes when the whole value is stored on one line.
fn normalize_pem_input(input: &str) -> String {
    let trimmed = input.trim();
    if !trimmed.contains('\n') && trimmed.contains("\\n") {
        trimmed
            .replace("\\r\\n", "\n")
            .replace("\\n", "\n")
            .replace("\\r", "\n")
    } else {
        trimmed.replace("\r\n", "\n").replace('\r', "\n")
    }
}

/// Wraps a PKCS#1 `RSAPrivateKey` in a PKCS#8 `PrivateKeyInfo`:
/// `SEQUENCE { INTEGER 0, AlgorithmIdentifier(rsaEncryption, NULL), OCTET STRING key }`.
fn pkcs1_to_pkcs8(pkcs1_der: &[u8]) -> Vec<u8> {
    // AlgorithmIdentifier for rsaEncryption (1.2.840.113549.1.1.1).
    const RSA_ALGORITHM_IDENTIFIER: &[u8] = &[
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];

    let mut body = Vec::with_capacity(pkcs1_der.len() + 32);
    body.extend_from_slice(&[0x02, 0x01, 0x00]); // version 0
    body.extend_from_slice(RSA_ALGORITHM_IDENTIFIER);
    der_tlv(0x04, pkcs1_der, &mut body); // privateKey OCTET STRING
    let mut out = Vec::with_capacity(body.len() + 4);
    der_tlv(0x30, &body, &mut out); // outer PrivateKeyInfo
    out
}

fn der_tlv(tag: u8, content: &[u8], out: &mut Vec<u8>) {
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let first = bytes
            .iter()
            .position(|byte| *byte != 0)
            .unwrap_or(bytes.len() - 1);
        let significant = &bytes[first..];
        out.push(0x80 | significant.len() as u8);
        out.extend_from_slice(significant);
    }
    out.extend_from_slice(content);
}

fn validate_der_sequence(der: &[u8]) -> Result<(), CryptoError> {
    if der.first() != Some(&0x30) {
        return Err(CryptoError::InvalidDer);
    }
    let (content_len, header_len) = read_der_length(der, 1)?;
    if header_len + content_len != der.len() {
        return Err(CryptoError::InvalidDer);
    }
    Ok(())
}

fn read_der_length(der: &[u8], offset: usize) -> Result<(usize, usize), CryptoError> {
    let first = *der.get(offset).ok_or(CryptoError::InvalidDer)?;
    if first < 0x80 {
        return Ok((first as usize, offset + 1));
    }
    let count = (first & 0x7f) as usize;
    if count == 0 || count > std::mem::size_of::<usize>() {
        return Err(CryptoError::InvalidDer);
    }
    let start = offset + 1;
    let end = start.checked_add(count).ok_or(CryptoError::InvalidDer)?;
    let bytes = der.get(start..end).ok_or(CryptoError::InvalidDer)?;
    if bytes.first() == Some(&0) {
        return Err(CryptoError::InvalidDer);
    }
    let mut len = 0usize;
    for byte in bytes {
        len = len
            .checked_mul(256)
            .and_then(|value| value.checked_add(*byte as usize))
            .ok_or(CryptoError::InvalidDer)?;
    }
    if len < 0x80 {
        return Err(CryptoError::InvalidDer);
    }
    Ok((len, end))
}

/// RSA/SHA-256 signer backed by the Workers WebCrypto binding.
///
/// GitHub App JWTs use RS256 (`RSASSA-PKCS1-v1_5` + SHA-256). The caller
/// imports the key once per Durable Object instance.
#[cfg(target_arch = "wasm32")]
pub struct RsaSigner {
    key: web_sys::CryptoKey,
}

#[cfg(target_arch = "wasm32")]
impl RsaSigner {
    /// Imports a GitHub App PEM (PKCS#1 or PKCS#8).
    pub async fn from_github_pem(pem: &str) -> Result<Self, CryptoError> {
        let parsed = ParsedPrivateKey::from_github_pem(pem)?;
        let subtle = subtle_crypto()?;

        let key_data = js_sys::Uint8Array::new_with_length(parsed.pkcs8_der.len() as u32);
        key_data.copy_from(&parsed.pkcs8_der);
        let key_data: &js_sys::Object = key_data.unchecked_ref();

        let algorithm = js_sys::Object::new();
        set_property(&algorithm, "name", "RSASSA-PKCS1-v1_5")?;
        set_property(&algorithm, "hash", "SHA-256")?;

        let usages = js_sys::Array::new();
        usages.push(&wasm_bindgen::JsValue::from_str("sign"));

        let promise = subtle
            .import_key_with_object("pkcs8", key_data, &algorithm, false, usages.as_ref())
            .map_err(|_| CryptoError::WebCryptoImport)?;
        let key = wasm_bindgen_futures::JsFuture::from(promise)
            .await
            .map_err(|_| CryptoError::WebCryptoImport)?
            .dyn_into::<web_sys::CryptoKey>()
            .map_err(|_| CryptoError::WebCryptoImport)?;
        Ok(Self { key })
    }

    /// Returns the raw RSASSA-PKCS1-v1_5/SHA-256 signature bytes.
    pub async fn sign_sha256(&self, message: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let subtle = subtle_crypto()?;
        let algorithm = js_sys::Object::new();
        set_property(&algorithm, "name", "RSASSA-PKCS1-v1_5")?;
        let promise = subtle
            .sign_with_object_and_u8_array(&algorithm, &self.key, message)
            .map_err(|_| CryptoError::WebCryptoSign)?;
        let signature = wasm_bindgen_futures::JsFuture::from(promise)
            .await
            .map_err(|_| CryptoError::WebCryptoSign)?;
        let bytes = js_sys::Uint8Array::new(&signature);
        let mut out = vec![0u8; bytes.length() as usize];
        bytes.copy_to(&mut out);
        Ok(out)
    }
}

#[cfg(target_arch = "wasm32")]
fn subtle_crypto() -> Result<web_sys::SubtleCrypto, CryptoError> {
    let value = js_sys::Reflect::get(
        &js_sys::global(),
        &wasm_bindgen::JsValue::from_str("crypto"),
    )
    .map_err(|_| CryptoError::WebCryptoImport)?;
    let crypto: web_sys::Crypto = value.dyn_into().map_err(|_| CryptoError::WebCryptoImport)?;
    Ok(crypto.subtle())
}

#[cfg(target_arch = "wasm32")]
fn set_property(object: &js_sys::Object, name: &str, value: &str) -> Result<(), CryptoError> {
    js_sys::Reflect::set(
        object,
        &wasm_bindgen::JsValue::from_str(name),
        &wasm_bindgen::JsValue::from_str(value),
    )
    .map(|_| ())
    .map_err(|_| CryptoError::WebCryptoImport)
}

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast as _;

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_pem(label: &str, body: &str) -> String {
        format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n")
    }

    fn pem(label: &str, der: &[u8]) -> String {
        let body = BASE64.encode(der);
        let mut out = format!("-----BEGIN {label}-----\n");
        for chunk in body.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(chunk).unwrap());
            out.push('\n');
        }
        out.push_str(&format!("-----END {label}-----\n"));
        out
    }

    // A structurally valid (not cryptographically meaningful) PKCS#1 blob.
    const PKCS1: &[u8] = &[0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01];

    #[test]
    fn wraps_pkcs1_in_exact_pkcs8_private_key_info() {
        let wrapped = pkcs1_to_pkcs8(PKCS1);
        let expected: &[u8] = &[
            0x30, 0x1c, // PrivateKeyInfo SEQUENCE, 28 bytes
            0x02, 0x01, 0x00, // version 0
            0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05,
            0x00, // rsaEncryption + NULL
            0x04, 0x08, // OCTET STRING, 8 bytes
            0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01,
        ];
        assert_eq!(wrapped, expected);
        validate_der_sequence(&wrapped).unwrap();
    }

    #[test]
    fn parses_pkcs1_and_pkcs8_pem_with_crlf_and_literal_newlines() {
        let pkcs1 = pem(PEM_LABEL_PKCS1, PKCS1);
        let parsed = ParsedPrivateKey::from_github_pem(&pkcs1).unwrap();
        assert_eq!(parsed.pkcs8_der, pkcs1_to_pkcs8(PKCS1));

        let pkcs8_pem = pem(PEM_LABEL_PKCS8, &parsed.pkcs8_der);
        let parsed8 = ParsedPrivateKey::from_github_pem(&pkcs8_pem).unwrap();
        assert_eq!(parsed8.pkcs8_der, parsed.pkcs8_der);

        let crlf = pkcs1.replace('\n', "\r\n");
        assert_eq!(
            ParsedPrivateKey::from_github_pem(&crlf).unwrap().pkcs8_der,
            parsed.pkcs8_der
        );

        let escaped = pkcs1.replace('\n', "\\n");
        assert_eq!(
            ParsedPrivateKey::from_github_pem(&escaped)
                .unwrap()
                .pkcs8_der,
            parsed.pkcs8_der
        );
    }

    #[test]
    fn rejects_encrypted_and_unknown_labels() {
        assert_eq!(
            ParsedPrivateKey::from_github_pem(&pem(PEM_LABEL_ENCRYPTED, PKCS1)).unwrap_err(),
            CryptoError::EncryptedKeyUnsupported
        );
        assert_eq!(
            ParsedPrivateKey::from_github_pem(&pem("EC PRIVATE KEY", PKCS1)).unwrap_err(),
            CryptoError::UnsupportedPemLabel
        );
        assert_eq!(
            ParsedPrivateKey::from_github_pem("").unwrap_err(),
            CryptoError::EmptyPem
        );
        assert_eq!(
            ParsedPrivateKey::from_github_pem("not a pem").unwrap_err(),
            CryptoError::MissingBegin
        );
    }

    #[test]
    fn rejects_malformed_bodies_and_der() {
        assert_eq!(
            ParsedPrivateKey::from_github_pem(&raw_pem(PEM_LABEL_PKCS8, "!!!!")).unwrap_err(),
            CryptoError::InvalidBase64
        );
        assert_eq!(
            ParsedPrivateKey::from_github_pem(&raw_pem(PEM_LABEL_PKCS8, "AAAA")).unwrap_err(),
            CryptoError::InvalidDer
        );
        // Missing END.
        let complete = pem(PEM_LABEL_PKCS8, PKCS1);
        let missing_end = complete.split("-----END").next().unwrap();
        assert_eq!(
            ParsedPrivateKey::from_github_pem(missing_end).unwrap_err(),
            CryptoError::MalformedPem
        );
    }

    #[test]
    fn errors_never_include_key_material() {
        let key = pem(PEM_LABEL_PKCS1, PKCS1);
        for error in [
            CryptoError::EncryptedKeyUnsupported,
            CryptoError::InvalidBase64,
            CryptoError::InvalidDer,
            CryptoError::WebCryptoImport,
        ] {
            let rendered = error.to_string();
            assert!(!rendered.contains("BEGIN"));
            assert!(!rendered.contains(&key[30..40]));
            assert!(!rendered.contains("PRIVATE KEY"));
        }
    }

    #[test]
    fn der_long_length_encoding_is_minimal() {
        let content = vec![0u8; 200];
        let mut encoded = Vec::new();
        der_tlv(0x04, &content, &mut encoded);
        assert_eq!(&encoded[..3], &[0x04, 0x81, 0xc8]);
        assert_eq!(encoded.len(), 3 + 200);
        let (len, header) = read_der_length(&encoded, 1).unwrap();
        assert_eq!(len, 200);
        assert_eq!(header, 3);
    }
}
