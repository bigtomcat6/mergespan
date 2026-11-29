// SPDX-License-Identifier: AGPL-3.0-only
//! OS entropy for OAuth state and session CSRF tokens.
//!
//! The dashboard's session signer never sees predictable randomness: a failed
//! `/dev/urandom` read aborts the login rather than falling back to time or a
//! counter. On non-Unix targets the runtime refuses to issue login material;
//! the native runtime targets Linux (and macOS in development).

use mergespan_engine::dashboard::{Entropy, EntropyError};

/// Entropy sourced from the operating system.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsEntropy;

impl Entropy for OsEntropy {
    fn fill(&self, dest: &mut [u8]) -> Result<(), EntropyError> {
        #[cfg(unix)]
        {
            use std::io::Read;
            let mut file = std::fs::File::open("/dev/urandom").map_err(|_| EntropyError)?;
            file.read_exact(dest).map_err(|_| EntropyError)?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = dest;
            Err(EntropyError)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_without_repeating_adjacent_requests() {
        let mut first = [0u8; 32];
        let mut second = [0u8; 32];
        OsEntropy.fill(&mut first).unwrap();
        OsEntropy.fill(&mut second).unwrap();
        assert_ne!(first, second);
        assert_ne!(first, [0u8; 32]);
    }
}
