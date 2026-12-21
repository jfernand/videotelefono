//! A reference model of the signaling state machine, and a checker that
//! replays a sequence of operations against both the model and the real
//! [`Signaling`] and demands identical output. Shared by the property test
//! (`tests/model.rs`) and the fuzz target (`fuzz/fuzz_targets/signaling.rs`).

use std::{
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};

use serde_json::json;
use videotelefono_room::{
    Config, MemoryStore, Outgoing, Signaling,
    protocol::{ClientMsg, PeerInfo, ServerMsg},
};

pub const PEERS: u8 = 8;
pub const ROOMS: u8 = 4;
pub const MAX_PEERS: usize = 3;

#[derive(Debug, Clone, Copy)]
pub enum Op {
    Join { peer: u8, room: u8 },
    Signal { from: u8, to: u8 },
    Disconnect { peer: u8 },
    Ping { peer: u8 },
}

impl Op {
    /// Decodes three bytes into an operation, for byte-oriented fuzzers.
    pub fn from_bytes(bytes: [u8; 3]) -> Self {
        let [kind, a, b] = bytes;
        match kind % 8 {
            0..=2 => Op::Join {
                peer: a % PEERS,
                room: b % ROOMS,
            },
            3..=5 => Op::Signal {
                from: a % PEERS,
                to: b % PEERS,
            },
            6 => Op::Disconnect { peer: a % PEERS },
            _ => Op::Ping { peer: a % PEERS },
        }
    }
}

fn peer_id(peer: u8) -> String {
    format!("p{peer}")
}

/// The last room name is invalid, to exercise refusals.
fn room_name(room: u8) -> String {
    if room == ROOMS - 1 {
        "not a valid room".to_owned()
    } else {
        format!("room/{room}")
    }
}

/// Rooms as ordered member lists: the whole specification of the store.
#[derive(Default)]
struct Model {
    rooms: Vec<(String, Vec<String>)>,
}

impl Model {
    fn room_of(&self, peer: &str) -> Option<usize> {
        self.rooms
            .iter()
            .position(|(_, members)| members.iter().any(|m| m == peer))
    }

    fn to_peer(peer: &str, msg: ServerMsg) -> Outgoing {
        Outgoing {
            to: peer.to_owned(),
            msg,
        }
    }

    fn denied(peer: &str, reason: &str) -> Vec<Outgoing> {
        vec![Self::to_peer(
            peer,
            ServerMsg::Denied {
                reason: reason.to_owned(),
            },
        )]
    }

    fn join(&mut self, peer: &str, room: &str, valid: bool) -> Vec<Outgoing> {
        if !valid {
            return Self::denied(peer, "invalid room name");
        }
        if self.room_of(peer).is_some() {
            return Self::denied(peer, "already joined");
        }
        let index = match self.rooms.iter().position(|(name, _)| name == room) {
            Some(index) => index,
            None => {
                self.rooms.push((room.to_owned(), Vec::new()));
                self.rooms.len() - 1
            }
        };
        let members = &mut self.rooms[index].1;
        if members.len() >= MAX_PEERS {
            return vec![Self::to_peer(peer, ServerMsg::Full { max: MAX_PEERS })];
        }
        let name = format!("name-{peer}");
        let peers = members
            .iter()
            .map(|id| PeerInfo {
                id: id.clone(),
                name: format!("name-{id}"),
            })
            .collect();
        let mut out = vec![Self::to_peer(
            peer,
            ServerMsg::Welcome {
                id: peer.to_owned(),
                name: name.clone(),
                peers,
                ice_servers: vec![],
                mute_others: true,
                muted: vec![],
            },
        )];
        out.extend(members.iter().map(|other| {
            Self::to_peer(
                other,
                ServerMsg::PeerJoined {
                    id: peer.to_owned(),
                    name: name.clone(),
                },
            )
        }));
        members.push(peer.to_owned());
        out
    }

    fn signal(&self, from: &str, to: &str) -> Vec<Outgoing> {
        let same_room = self.room_of(from).is_some() && self.room_of(from) == self.room_of(to);
        if !same_room || from == to {
            return Vec::new();
        }
        vec![Self::to_peer(
            to,
            ServerMsg::Signal {
                from: from.to_owned(),
                data: json!({"n": 1}),
            },
        )]
    }

    fn disconnect(&mut self, peer: &str) -> Vec<Outgoing> {
        let Some(index) = self.room_of(peer) else {
            return Vec::new();
        };
        let members = &mut self.rooms[index].1;
        members.retain(|m| m != peer);
        members
            .iter()
            .map(|other| {
                Self::to_peer(
                    other,
                    ServerMsg::PeerLeft {
                        id: peer.to_owned(),
                    },
                )
            })
            .collect()
    }
}

/// `MemoryStore` futures never wait, so one poll completes them.
fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("in-memory signaling should never wait"),
    }
}

/// Replays `ops`, panicking on the first divergence from the model or
/// violation of a room invariant.
pub fn check(ops: &[Op]) {
    let config = Config {
        max_peers: MAX_PEERS,
        ..Config::default()
    };
    let real = Signaling::new(MemoryStore::default(), config);
    let mut model = Model::default();

    for (step, op) in ops.iter().enumerate() {
        let (actual, expected) = match *op {
            Op::Join { peer, room } => {
                let (peer, room_name) = (peer_id(peer), room_name(room));
                let msg = ClientMsg::Join {
                    room: room_name.clone(),
                    name: format!("name-{peer}"),
                    ticket: None,
                };
                let expected = model.join(&peer, &room_name, room != ROOMS - 1);
                (now(real.handle(&peer, msg)), expected)
            }
            Op::Signal { from, to } => {
                let (from, to) = (peer_id(from), peer_id(to));
                let msg = ClientMsg::Signal {
                    to: to.clone(),
                    data: json!({"n": 1}),
                };
                (now(real.handle(&from, msg)), model.signal(&from, &to))
            }
            Op::Disconnect { peer } => {
                let peer = peer_id(peer);
                (now(real.disconnect(&peer)), model.disconnect(&peer))
            }
            Op::Ping { peer } => (
                now(real.handle(&peer_id(peer), ClientMsg::Ping)),
                Vec::new(),
            ),
        };
        assert_eq!(actual.unwrap(), expected, "step {step}: {op:?}");
        for (name, members) in &model.rooms {
            assert!(
                members.len() <= MAX_PEERS,
                "room {name} over capacity at step {step}"
            );
        }
    }
}
