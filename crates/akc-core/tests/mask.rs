use akc_core::mask_key;

#[test]
fn masks_short_keys_completely() {
    assert_eq!(mask_key(""), "");
    assert_eq!(mask_key("a"), "*");
    assert_eq!(mask_key("1234567"), "*******");
    assert_eq!(mask_key("12345678"), "********");
}

#[test]
fn masks_medium_keys_keeping_three_and_three() {
    assert_eq!(mask_key("123456789"), "123***789");
    assert_eq!(mask_key("1234567890"), "123****890");
    assert_eq!(mask_key("abcdefghijklmno"), "abc*********mno");
    assert_eq!(mask_key("abcdefghijklmnop"), "abc**********nop");
}

#[test]
fn masks_long_keys_keeping_six_and_four() {
    assert_eq!(mask_key("abcdefghijklmnopq"), "abcdef*******nopq");
    assert_eq!(mask_key("abcdefghijklmnopqrst"), "abcdef**********qrst");
    assert_eq!(
        mask_key("abcdefghijklmnopqrstuvwx"),
        "abcdef**************uvwx"
    );
}

#[test]
fn preserves_character_count_including_unicode() {
    for key in [
        "",
        "a",
        "12345678",
        "123456789",
        "abcdefghijklmnop",
        "abcdefghijklmnopq",
        "密钥ABCDEFGH",
        "unit-test-key-value-0123456789",
    ] {
        assert_eq!(
            mask_key(key).chars().count(),
            key.chars().count(),
            "masked length differs for {key:?}"
        );
    }
}

#[test]
fn masks_a_non_ascii_key_without_splitting_code_points() {
    // 2 non-ASCII characters + 8 ASCII characters = 10 characters.
    assert_eq!(mask_key("密钥ABCDEFGH"), "密钥A****FGH");
}
