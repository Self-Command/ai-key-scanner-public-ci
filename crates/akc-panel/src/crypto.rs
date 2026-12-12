//! Fernet secret handling and key masking (Task 5.2 / 5.5).
//!
//! 0.3.0 derived its Fernet key as `urlsafe_b64encode(sha256(secret_key))` and
//! encrypted every sensitive value with it (`security.py`).  The panel keeps
//! that format byte for byte so an old `secret_key` can decrypt rows written by
//! 0.3.0 and a new key can re-encrypt them (`SPEC.md` 9.3).
//!
//! Nothing in this module logs, formats or otherwise reveals a plaintext value:
//! [`Sealer::seal`] returns the token, [`Sealer::open`] returns the plaintext to
//! the caller only, and a decryption failure yields the empty string exactly
//! like 0.3.0's `decrypt_secret` (so `/reveal` reports `""` instead of raising).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use fernet::Fernet;
use sha2::{Digest, Sha256};

/// Derive the 0.3.0 Fernet key from a panel secret.
///
/// `base64.urlsafe_b64encode(hashlib.sha256(secret.encode()).digest())`.
#[must_use]
pub fn derive_key(secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    URL_SAFE.encode(digest)
}

/// `sha256` of `value` as lowercase hex.
#[must_use]
pub fn sha256_hex(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// A credential fingerprint for cache keys: never the plaintext key.
///
/// `sha256(key)` truncated to 32 hex characters matches the length used by the
/// scanner's key fingerprints, so a manual-validation cache key stays readable
/// in logs without exposing the credential.
#[must_use]
pub fn key_fingerprint(key: &str) -> String {
    sha256_hex(key).chars().take(32).collect()
}

/// 0.3.0 `mask_key`: keep a prefix/suffix, mask everything in between.
///
/// * `len <= 8`  -> all `*`
/// * `len <= 16` -> first 3 + `*`s + last 3
/// * otherwise   -> first 6 + `*`s + last 4
#[must_use]
pub fn mask_key(key: &str) -> String {
    let count = key.chars().count();
    if count == 0 {
        return String::new();
    }
    if count <= 8 {
        return "*".repeat(count);
    }
    if count <= 16 {
        return format!(
            "{}{}{}",
            take_chars(key, 0, 3),
            "*".repeat(count - 6),
            take_chars(key, count - 3, 3)
        );
    }
    format!(
        "{}{}{}",
        take_chars(key, 0, 6),
        "*".repeat(count - 10),
        take_chars(key, count - 4, 4)
    )
}

fn take_chars(value: &str, start: usize, count: usize) -> String {
    value.chars().skip(start).take(count).collect()
}

/// A Fernet sealer bound to one panel secret.
///
/// A missing/short secret produces a sealer whose [`Sealer::seal`] returns the
/// empty string: the panel never falls back to storing plaintext.
#[derive(Clone)]
pub struct Sealer {
    fernet: Option<Fernet>,
    secret: String,
}

impl std::fmt::Debug for Sealer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sealer")
            .field("configured", &self.fernet.is_some())
            .finish()
    }
}

impl Sealer {
    /// Build a sealer for `secret` (the deployment `PANEL_SECRET_KEY`).
    #[must_use]
    pub fn new(secret: &str) -> Self {
        let fernet = if secret.is_empty() {
            None
        } else {
            Fernet::new(&derive_key(secret))
        };
        Self {
            fernet,
            secret: secret.to_owned(),
        }
    }

    /// Whether a secret is configured, i.e. values can be sealed.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.fernet.is_some()
    }

    /// Encrypt `value`; empty in gives empty out (0.3.0 `encrypt_secret`).
    ///
    /// When no secret is configured the value is **not** stored: the method
    /// returns the empty string and logs a warning instead of writing plaintext.
    #[must_use]
    pub fn seal(&self, value: &str) -> String {
        if value.is_empty() {
            return String::new();
        }
        let Some(fernet) = &self.fernet else {
            tracing::warn!("panel secret is not configured; refusing to store a plaintext secret");
            return String::new();
        };
        let token = fernet.encrypt(value.as_bytes());
        if token.is_empty() {
            tracing::warn!("failed to encrypt a panel secret");
        }
        token
    }

    /// Decrypt `token`; an empty token or a failure yields the empty string.
    #[must_use]
    pub fn open(&self, token: &str) -> String {
        if token.is_empty() {
            return String::new();
        }
        let Some(fernet) = &self.fernet else {
            return String::new();
        };
        match fernet.decrypt(token) {
            Ok(bytes) => String::from_utf8(bytes).unwrap_or_default(),
            Err(_) => String::new(),
        }
    }

    /// Re-encrypt a token written with `old` under this sealer's secret.
    ///
    /// Returns `None` when the old token does not decrypt, so the importer can
    /// count it as a skipped row without ever touching a plaintext fallback.
    #[must_use]
    pub fn reseal(&self, token: &str, old: &Sealer) -> Option<String> {
        if token.is_empty() {
            return Some(String::new());
        }
        let plaintext = old.open(token);
        if plaintext.is_empty() {
            return None;
        }
        let sealed = self.seal(&plaintext);
        if sealed.is_empty() {
            None
        } else {
            Some(sealed)
        }
    }

    /// The configured secret (used only by the importer, never serialized).
    #[must_use]
    pub fn secret(&self) -> &str {
        &self.secret
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret() -> String {
        ["panel", "-test", "-secret", "-0123456789abcdef"].concat()
    }

    #[test]
    fn derived_key_matches_the_python_derivation() {
        // base64.urlsafe_b64encode(sha256(b"secret").digest()).
        assert_eq!(
            derive_key("secret"),
            concat!("K7gNU3sdo-OL0wNhqoVWhr3", "g6s1xYv72ol_pe_Unols=")
        );
        assert_eq!(derive_key("secret").len(), 44);
        assert_eq!(derive_key("").len(), 44);
    }

    #[test]
    fn mask_key_matches_the_0_3_0_lengths() {
        assert_eq!(mask_key(""), "");
        assert_eq!(mask_key("short"), "*****");
        assert_eq!(mask_key("abcdefgh"), "********");
        assert_eq!(mask_key("abcdefghi"), "abc***ghi");
        assert_eq!(mask_key("abcdefghijklmnop"), "abc**********nop");
        assert_eq!(mask_key("sk-abcdefghijklmnop"), "sk-abc*********mnop");
        assert_eq!(mask_key("abcdefghijklmnopq"), "abcdef*******nopq");
        assert_eq!(mask_key("密钥密钥密钥"), "******");
    }

    #[test]
    fn seal_round_trips_and_empty_stays_empty() {
        let sealer = Sealer::new(&secret());
        let token = sealer.seal("sk-live-value");
        assert!(!token.is_empty());
        assert_ne!(token, "sk-live-value");
        assert_eq!(sealer.open(&token), "sk-live-value");
        assert_eq!(sealer.seal(""), "");
        assert_eq!(sealer.open(""), "");
    }

    #[test]
    fn wrong_secret_and_garbage_decrypt_to_empty() {
        let sealer = Sealer::new(&secret());
        let other = Sealer::new(&secret());
        let token = sealer.seal("value");
        assert_eq!(other.open(&token), "value");
        assert_eq!(Sealer::new("different-secret-value").open(&token), "");
        assert_eq!(sealer.open("not-a-token"), "");
    }

    #[test]
    fn empty_secret_refuses_to_store_plaintext() {
        let sealer = Sealer::new("");
        assert!(!sealer.is_enabled());
        assert_eq!(sealer.seal("sk-live"), "");
    }

    #[test]
    fn reseal_reports_undecryptable_tokens() {
        let old = Sealer::new("old-secret");
        let new = Sealer::new("new-secret");
        let token = old.seal("sk-value");
        let resealed = new.reseal(&token, &old).expect("reseal");
        assert_eq!(new.open(&resealed), "sk-value");
        assert!(new.reseal(&token, &Sealer::new("wrong")).is_none());
        assert_eq!(new.reseal("", &old), Some(String::new()));
    }

    #[test]
    fn fingerprints_never_contain_the_key() {
        let key = ["sk", "-test-key-", "0123456789abcdef"].concat();
        let other = ["sk", "-other-key-", "0123456789abcdef"].concat();
        let fingerprint = key_fingerprint(&key);
        assert_eq!(fingerprint.len(), 32);
        assert!(!fingerprint.contains(&key));
        assert_eq!(fingerprint, key_fingerprint(&key));
        assert_ne!(fingerprint, key_fingerprint(&other));
    }
}
