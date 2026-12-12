//! Stable key fingerprints compatible with 0.3.0.
//!
//! 0.3.0's `util.fingerprint()` is `HMAC-SHA256(pepper, raw_key)` truncated to
//! the first 32 hex characters (128 bits). The task brief calls this "sha256
//! hex"; reading the baseline shows the pepper is used as an HMAC key, not
//! concatenated. Reproducing that exactly is required for existing panel rows
//! and deduplication to keep matching.

use sha2::{Digest, Sha256};

use crate::config::DEV_PEPPER;

/// Number of hex characters retained from the HMAC digest (0.3.0 behavior).
pub const FINGERPRINT_HEX_LEN: usize = 32;

/// SHA-256 HMAC block size in bytes.
const HMAC_BLOCK_SIZE: usize = 64;

/// Resolve a configured pepper, falling back to [`DEV_PEPPER`].
///
/// An empty string is treated as "not configured", matching Python truthiness
/// in `(pepper or get_pepper())`.
pub fn resolve_pepper(pepper: Option<&str>) -> &str {
    match pepper {
        Some(value) if !value.is_empty() => value,
        _ => DEV_PEPPER,
    }
}

/// Fingerprint a raw key with an optional pepper.
///
/// With `pepper = None` (or `Some("")`) the development pepper is used, so the
/// result matches 0.3.0's `util.fingerprint(key)` byte for byte. The returned
/// value is 32 lowercase hex characters.
pub fn fingerprint(raw_key: &str, pepper: Option<&str>) -> String {
    let digest = hmac_sha256(resolve_pepper(pepper).as_bytes(), raw_key.as_bytes());
    let hex = hex_lower(&digest);
    hex.get(..FINGERPRINT_HEX_LEN)
        .unwrap_or(hex.as_str())
        .to_owned()
}

/// HMAC-SHA256 as defined by RFC 2104.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0_u8; HMAC_BLOCK_SIZE];
    if key.len() > HMAC_BLOCK_SIZE {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Sha256::new();
    for byte in key_block.iter() {
        inner.update([*byte ^ 0x36]);
    }
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    for byte in key_block.iter() {
        outer.update([*byte ^ 0x5c]);
    }
    outer.update(inner_digest);

    let digest = outer.finalize();
    let mut output = [0_u8; 32];
    output.copy_from_slice(&digest);
    output
}

/// Lowercase hex encoding without allocating a formatting layer.
fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(*byte >> 4) as usize] as char);
        output.push(HEX[(*byte & 0x0f) as usize] as char);
    }
    output
}
