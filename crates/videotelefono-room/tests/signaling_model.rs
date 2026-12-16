//! Property test: random operation sequences behave exactly like the
//! reference model in `tests/model/mod.rs`.
#![cfg(feature = "memory")]

mod model;

use model::{Op, PEERS, ROOMS, check};
use proptest::prelude::*;

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..PEERS, 0..ROOMS).prop_map(|(peer, room)| Op::Join { peer, room }),
        3 => (0..PEERS, 0..PEERS).prop_map(|(from, to)| Op::Signal { from, to }),
        1 => (0..PEERS).prop_map(|peer| Op::Disconnect { peer }),
        1 => (0..PEERS).prop_map(|peer| Op::Ping { peer }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn signaling_matches_the_model(ops in prop::collection::vec(op(), 0..80)) {
        check(&ops);
    }
}

#[test]
fn byte_decoding_covers_every_operation() {
    let kinds: Vec<Op> = (0..8).map(|kind| Op::from_bytes([kind, 1, 2])).collect();
    assert!(kinds.iter().any(|op| matches!(op, Op::Join { .. })));
    assert!(kinds.iter().any(|op| matches!(op, Op::Signal { .. })));
    assert!(kinds.iter().any(|op| matches!(op, Op::Disconnect { .. })));
    assert!(kinds.iter().any(|op| matches!(op, Op::Ping { .. })));
    check(&kinds);
}
