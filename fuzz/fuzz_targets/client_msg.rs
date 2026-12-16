//! Any text a browser sends either fails to parse or round-trips unchanged,
//! and never panics the signaling state machine.
#![no_main]

use libfuzzer_sys::fuzz_target;
use videotelefono_protocol::{ClientMsg, ServerMsg};

fuzz_target!(|text: &str| {
    if let Ok(msg) = ClientMsg::from_json(text) {
        let again = ClientMsg::from_json(&msg.to_json()).expect("own output parses");
        assert_eq!(msg, again);
    }
    if let Ok(msg) = ServerMsg::from_json(text) {
        let again = ServerMsg::from_json(&msg.to_json()).expect("own output parses");
        assert_eq!(msg, again);
    }
});
