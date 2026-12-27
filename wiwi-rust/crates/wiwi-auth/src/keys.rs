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
/// Python's `token_urlsafe(32)` is unpadded base64url over 32 random bytes:
/// 43 URL-safe characters (`[A-Za-z0-9_-]`), 51 characters including the
/// `sk-wiwi-` prefix. Hand-rolled base64url avoids a new crate dependency.
pub fn generate_virtual_key() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("{PREFIX_VIRTUAL}{}", base64url_unpadded(&bytes))
}

/// Unpadded base64url (`base64.urlsafe_b64encode(b).rstrip(b"=")`), the exact
/// encoding `secrets.token_urlsafe` uses.
fn base64url_unpadded(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() >= 2 {
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() == 3 {
            out.push(ALPHABET[(n & 0x3f) as usize] as char);
        }
    }
    out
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
        // token_urlsafe(32) = unpadded base64url(32 bytes) = 43 chars
        assert_eq!(a.len(), PREFIX_VIRTUAL.len() + 43);
        assert!(a[PREFIX_VIRTUAL.len()..]
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
        // Python: base64.urlsafe_b64encode(bytes(range(32))).rstrip(b"=")
        let seq: Vec<u8> = (0u8..32).collect();
        assert_eq!(
            base64url_unpadded(&seq),
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        );
        assert_eq!(base64url_unpadded(&[0xff, 0xee]), "_-4");
        assert_eq!(base64url_unpadded(&[]), "");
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
