//! Secret masking that is byte-for-byte compatible with 0.3.0.

/// Mask a secret for display while keeping enough characters to identify it.
///
/// Mirrors `gitee_key_scan.util.mask_key` / the panel's `security.mask_key`:
///
/// * up to 8 characters: every character becomes `*`;
/// * up to 16 characters: first 3 and last 3 characters are kept;
/// * longer secrets: first 6 and last 4 characters are kept.
///
/// Length is measured in Unicode scalar values, matching Python's `len(str)`.
/// The result has the same number of characters as the input.
pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let len = chars.len();

    if len <= 8 {
        return "*".repeat(len);
    }

    let mut masked = String::with_capacity(key.len());
    if len <= 16 {
        masked.extend(chars.iter().take(3).copied());
        masked.push_str(&"*".repeat(len - 6));
        masked.extend(chars.iter().skip(len - 3).copied());
    } else {
        masked.extend(chars.iter().take(6).copied());
        masked.push_str(&"*".repeat(len - 10));
        masked.extend(chars.iter().skip(len - 4).copied());
    }
    masked
}
