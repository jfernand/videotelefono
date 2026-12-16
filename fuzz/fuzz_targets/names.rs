//! Sanitised names and accepted room names always satisfy their documented
//! limits.
#![no_main]

use libfuzzer_sys::fuzz_target;
use videotelefono_protocol::{MAX_NAME_CHARS, MAX_ROOM_CHARS, clean_name, valid_room};

fuzz_target!(|text: &str| {
    let name = clean_name(text);
    assert!(!name.is_empty());
    assert!(name.chars().count() <= MAX_NAME_CHARS);
    assert!(!name.chars().any(char::is_control));
    assert_eq!(name, name.trim());
    assert_eq!(clean_name(&name), name, "cleaning is idempotent");

    if valid_room(text) {
        assert!((1..=MAX_ROOM_CHARS).contains(&text.len()));
        assert!(text.is_ascii());
        assert!(!text.chars().any(|c| c.is_whitespace() || c.is_control()));
    }
});
