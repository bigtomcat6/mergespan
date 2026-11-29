// SPDX-License-Identifier: AGPL-3.0-only
//! Unpadded base64url encoding for signed cookies.
//!
//! The dashboard deliberately avoids adding a base64 dependency to the
//! runtime-neutral engine. The alphabet and padding rules are the RFC 4648
//! URL-safe variant without `=` padding, which is what a cookie value needs:
//! no characters that require quoting in `Set-Cookie` or in a query string.

/// Encode bytes with the URL-safe alphabet and no padding.
pub fn encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        output.push(ALPHABET[(first >> 2) as usize] as char);
        output.push(ALPHABET[(((first & 0b11) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            output.push(ALPHABET[(((second & 0b1111) << 2) | (third >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            output.push(ALPHABET[(third & 0b11_1111) as usize] as char);
        }
    }
    output
}

/// Decode unpadded base64url. Trailing bits must be zero, so there is exactly
/// one canonical encoding for every byte string.
pub fn decode(input: &str) -> Option<Vec<u8>> {
    if input.len() % 4 == 1 {
        return None;
    }
    let mut output = Vec::with_capacity(input.len() / 4 * 3 + 2);
    let bytes = input.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let remaining = bytes.len() - index;
        let first = value(bytes[index])?;
        let second = value(*bytes.get(index + 1)?)?;
        output.push((first << 2) | (second >> 4));
        if remaining > 2 {
            let third = value(bytes[index + 2])?;
            output.push(((second & 0b1111) << 4) | (third >> 2));
            if remaining > 3 {
                let fourth = value(bytes[index + 3])?;
                output.push(((third & 0b11) << 6) | fourth);
            } else if third & 0b11 != 0 {
                // Non-canonical trailing bits would allow token malleability.
                return None;
            }
        } else if second & 0b1111 != 0 {
            return None;
        }
        index += 4;
    }
    Some(output)
}

fn value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_vectors_round_trip() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg"),
            ("fo", "Zm8"),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg"),
            ("fooba", "Zm9vYmE"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(plain.as_bytes()), encoded);
            assert_eq!(decode(encoded).as_deref(), Some(plain.as_bytes()));
        }
    }

    #[test]
    fn url_safe_alphabet_and_rejections() {
        assert_eq!(encode(&[0xfb, 0xff]), "-_8");
        assert_eq!(decode("-_8"), Some(vec![0xfb, 0xff]));
        assert_eq!(decode("Zg=="), None);
        assert_eq!(decode("Z"), None);
        assert_eq!(decode("Zh"), None);
        assert_eq!(decode("Zg!"), None);
    }
}
