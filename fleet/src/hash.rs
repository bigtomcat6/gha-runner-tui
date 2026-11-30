//! Lowercase SHA-256 helpers shared by snapshots and deferred apply.
//!
//! The node contract uses lower-hex digests and the literal `absent` for a
//! missing profile file. Both sides must agree on the exact byte string.

use sha2::{Digest, Sha256};

pub const ABSENT_SHA: &str = "absent";

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn is_absent_or_sha256(value: &str) -> bool {
    value == ABSENT_SHA || is_sha256(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_lower_hex_and_validate() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(is_sha256(&sha256_hex(b"x")));
        assert!(!is_sha256(&"A".repeat(64)));
        assert!(!is_sha256(&"a".repeat(63)));
        assert!(is_absent_or_sha256(ABSENT_SHA));
        assert!(!is_absent_or_sha256(""));
    }
}
