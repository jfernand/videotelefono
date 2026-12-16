//! No input verifies as a ticket unless it was minted with the secret, and
//! damaging a real ticket anywhere invalidates it.
#![no_main]

use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use videotelefono_room::ticket::{TicketAuthorizer, mint};

const SECRET: &[u8] = b"fuzz secret";

fuzz_target!(|data: (&str, u16, u8)| {
    let (text, position, flip) = data;
    let authorizer = TicketAuthorizer::new(SECRET.to_vec());
    assert!(authorizer.verify(text, "room").is_err(), "forged: {text:?}");

    // `text` doubles as the display name of a genuine ticket.
    let ticket = mint(SECRET, "room", text, Duration::from_secs(600));
    assert_eq!(authorizer.verify(&ticket, "room").as_deref(), Ok(text));
    assert!(authorizer.verify(&ticket, "other").is_err());

    let mut bytes = ticket.into_bytes();
    let index = position as usize % bytes.len();
    bytes[index] ^= flip | 1;
    if let Ok(damaged) = String::from_utf8(bytes) {
        assert!(authorizer.verify(&damaged, "room").is_err(), "accepted {damaged:?}");
    }
});
