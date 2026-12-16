//! Arbitrary operation sequences must match the reference model shared with
//! the property test.
#![no_main]

#[path = "../../crates/videotelefono-room/tests/model/mod.rs"]
mod model;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let ops: Vec<model::Op> = data
        .chunks_exact(3)
        .map(|chunk| model::Op::from_bytes([chunk[0], chunk[1], chunk[2]]))
        .collect();
    model::check(&ops);
});
