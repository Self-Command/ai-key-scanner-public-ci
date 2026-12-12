use akc_core::fingerprint::{fingerprint, resolve_pepper, FINGERPRINT_HEX_LEN};
use akc_core::DEV_PEPPER;

#[test]
fn matches_the_0_3_0_hmac_vectors() {
    // Expected values were produced with:
    //   hmac.new(pepper.encode(), key.encode(), hashlib.sha256).hexdigest()[:32]
    // using gitee_key_scan.util.fingerprint's default pepper.
    assert_eq!(
        fingerprint("unit-test-key-value", None),
        "3df5b01ac6e7b58d588bdc89d929c5b1"
    );
    assert_eq!(fingerprint("", None), "3a63be329a2a6e31ed77a16a873c376d");
    assert_eq!(
        fingerprint("测试密钥-key-value", None),
        "db154d8362d24999973264dcd77a07b4"
    );
    assert_eq!(fingerprint("abc", None), "1680ccea6310da4420cc8b18b947b17e");
}

#[test]
fn explicit_pepper_vector_and_default_fallback() {
    assert_eq!(
        fingerprint("unit-test-key-value", Some("custom-pepper")),
        "7f7fc24f98498ea6c44bcb7a267998a4"
    );
    assert_eq!(fingerprint("abc", Some("")), fingerprint("abc", None));
    assert_eq!(
        fingerprint("abc", Some(DEV_PEPPER)),
        fingerprint("abc", None)
    );
    assert_eq!(resolve_pepper(None), DEV_PEPPER);
    assert_eq!(resolve_pepper(Some("")), DEV_PEPPER);
    assert_eq!(resolve_pepper(Some("custom-pepper")), "custom-pepper");
}

#[test]
fn handles_keys_and_peppers_longer_than_the_hmac_block() {
    // HMAC hashes keys longer than 64 bytes before use.
    assert_eq!(
        fingerprint("abc", Some(&"x".repeat(100))),
        "c943ae4ba853256e0d741769bad8e015"
    );
    // Messages are not length-limited.
    assert_eq!(
        fingerprint(&"a".repeat(200), Some("pepper")),
        "d85e0efcbd4fdc4ddbe37af43c0819d5"
    );
}

#[test]
fn fingerprints_are_short_lowercase_hex_and_stable() {
    let value = fingerprint("unit-test-key-value", None);
    assert_eq!(value.len(), FINGERPRINT_HEX_LEN);
    assert_eq!(value.len(), 32);
    assert!(value
        .chars()
        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
    assert_eq!(value, fingerprint("unit-test-key-value", None));
    assert_ne!(
        fingerprint("unit-test-key-value", None),
        fingerprint("unit-test-key-value", Some("another-pepper"))
    );
}
