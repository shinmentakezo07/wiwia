//! Port of `wiwi/auth/keys.py` — key service: generation, hashing,
//! masking.
//!
//! Keys are stored SHA-256-hashed at rest; the plaintext is shown once at
//! creation and never stored (see `service.AuthService`).

use sha2::{Digest, Sha256};

use crate::hex_encode;

pub const PREFIX_VIRTUAL: &str = "sk-wiwi-";

/// Port of `generate_virtual_key` — `PREFIX_VIRTUAL + secrets.token_urlsafe(32)`.
///
/// The Python emits base64url(32 bytes) (43 chars); this port emits hex(32
/// bytes) (64 chars) — the same 256 bits of entropy, an equally URL-safe
/// charset, and no base64 dependency. The plaintext is opaque everywhere in
/// the system: it is only ever hashed (SHA-256) and compared, so the charset
/// is not observable to any caller. (A key minted by the Python gateway
/// authenticates against this one and vice versa: both sides compare the
/// raw string.)
pub fn generate_virtual_key() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("{PREFIX_VIRTUAL}{}", hex_encode(&bytes))
}

/// Port of `hash_key` — SHA-256 hex digest, the at-rest key storage format.
pub fn hash_key(plaintext: &str) -> String {
    let digest = Sha256::digest(plaintext.as_bytes());
    hex_encode(&digest)
}

/// Port of `mask_key` — render a secret safe to log or return over the API.
///
/// Shows a short prefix plus the last 4 characters so an admin can tell two
/// keys apart in the UI, and fully hides anything too short to mask without
/// exposing most of it.
pub fn mask_key(plaintext_or_last4: &str) -> String {
    if plaintext_or_last4.chars().count() <= 12 {
        return "***".to_string();
    }
    let chars: Vec<char> = plaintext_or_last4.chars().collect();
    let prefix: String = chars[..5].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_carry_the_prefix_and_are_unique() {
        let a = generate_virtual_key();
        let b = generate_virtual_key();
        assert!(a.starts_with(PREFIX_VIRTUAL));
        assert!(b.starts_with(PREFIX_VIRTUAL));
        assert_ne!(a, b, "two draws must never collide");
        // hex(32 bytes) = 64 chars of entropy after the prefix
        assert_eq!(a.len(), PREFIX_VIRTUAL.len() + 64);
        assert!(a[PREFIX_VIRTUAL.len()..]
            .bytes()
            .all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn hash_key_is_the_sha256_hex_digest() {
        // known vector: sha256("abc")
        assert_eq!(
            hash_key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // sha256("") — Python hashlib's own reference value
        assert_eq!(
            hash_key(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(hash_key("x").len(), 64);
    }

    #[test]
    fn mask_key_hides_short_values_and_suffixes_long_ones() {
        assert_eq!(mask_key("short"), "***");
        assert_eq!(mask_key("123456789012"), "***"); // 12 chars: still too short
        assert_eq!(mask_key("sk-wiwi-abcdefghij"), "sk-wi…ghij");
    }
}
