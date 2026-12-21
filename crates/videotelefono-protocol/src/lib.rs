//! Signaling messages exchanged between the `<video-call>` browser component
//! and a videotelefono signaling backend, as JSON text frames over a
//! WebSocket.
//!
//! The signaling backend never looks inside [`ClientMsg::Signal`] payloads:
//! they are WebRTC session descriptions and ICE candidates that it relays
//! between members of the same room. Media flows directly between browsers
//! (or through a TURN relay), never through signaling.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Identifies one connection for the lifetime of its signaling session.
/// Clients order peers by comparing ids as strings.
pub type PeerId = String;

/// Room names are chosen by the embedding application (for example derived
/// from a page path). See [`valid_room`].
pub type RoomId = String;

pub const MAX_NAME_CHARS: usize = 32;
pub const MAX_ROOM_CHARS: usize = 64;
pub const MAX_WHERE_CHARS: usize = 128;

/// Presence spaces live in the room namespace under this prefix: a ticket
/// for room `presence:<space>` admits to that space, and call joins to
/// rooms with this prefix are refused.
pub const PRESENCE_PREFIX: &str = "presence:";

/// Messages sent by a browser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum ClientMsg {
    /// Must be the first message on a connection.
    Join {
        room: RoomId,
        /// Display name; an authorizer may replace it (for example with the
        /// name inside a ticket).
        #[serde(default)]
        name: String,
        /// Opaque credential checked by the backend's authorizer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<String>,
    },
    /// A WebRTC description or candidate for another member of the room.
    Signal { to: PeerId, data: Value },
    /// Mutes or unmutes member `id`'s microphone for the whole room: your
    /// own id always, another member's if the backend allows it.
    Mute { id: PeerId, muted: bool },
    /// Keepalive with no reply. Clients send one periodically because some
    /// gateways (API Gateway: 10 minutes) close idle WebSockets, and
    /// signaling is silent during an established call.
    Ping,
    /// Must be the first message on a presence connection, instead of
    /// `join`. The ticket (if the backend requires tickets) is for room
    /// `presence:<space>`.
    Present {
        space: String,
        /// Display name; replaced by the ticket's name when tickets are
        /// required.
        #[serde(default)]
        name: String,
        /// Where this connection is, e.g. the page path; up to
        /// [`MAX_WHERE_CHARS`].
        #[serde(default, rename = "where")]
        place: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<String>,
    },
    /// Moves a presence connection.
    Where {
        #[serde(rename = "where")]
        place: String,
    },
    /// From a presence connection: ring person `to` in the same space,
    /// optionally inviting them to call room `room`.
    Ring {
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        room: Option<RoomId>,
    },
    /// Accept or decline ring `id` from `from`.
    Answer {
        id: String,
        from: String,
        accept: bool,
    },
    /// The caller withdraws ring `id`; `timeout` when it went unanswered.
    Cancel {
        id: String,
        #[serde(default)]
        timeout: bool,
    },
}

/// Messages sent by the signaling backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum ServerMsg {
    /// Accepted into the room. `peers` are the members already present; the
    /// client connects to each of them using `ice_servers`.
    Welcome {
        id: PeerId,
        name: String,
        peers: Vec<PeerInfo>,
        ice_servers: Vec<IceServer>,
        /// Whether this member may mute and unmute others (`mute` with
        /// another member's id).
        #[serde(default, skip_serializing_if = "is_false")]
        mute_others: bool,
        /// Members whose microphone is muted.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        muted: Vec<PeerId>,
    },
    PeerJoined {
        id: PeerId,
        name: String,
    },
    PeerLeft {
        id: PeerId,
    },
    /// Member `id`'s microphone was muted or unmuted; sent to the whole
    /// room. When `id` is yours, switch your microphone accordingly.
    Muted {
        id: PeerId,
        muted: bool,
    },
    Signal {
        from: PeerId,
        data: Value,
    },
    /// The room is at capacity; the backend closes the connection.
    Full {
        max: usize,
    },
    /// The join was refused (bad room name, invalid ticket, …); the backend
    /// closes the connection.
    Denied {
        reason: String,
    },
    /// Everyone in a presence space, sent to every connection in it on each
    /// arrival, departure or move.
    Presence {
        members: Vec<PresenceMember>,
    },
    /// Someone is ringing you; sent to each of your presence connections.
    /// Stop showing it after `ttl_ms` even if no update arrives.
    Ring {
        id: String,
        from: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        room: Option<RoomId>,
        ttl_ms: u64,
    },
    /// What happened to a ring. `id` is empty when the ring was refused
    /// before it started.
    RingUpdate {
        id: String,
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        room: Option<RoomId>,
        status: RingStatus,
    },
}

/// The state of a ring, as told to caller and callee.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RingStatus {
    /// Started; to the caller's connections. The callee's get `ring`.
    Ringing,
    /// The remaining statuses end the ring and go to both people's
    /// connections, except where noted.
    Accepted,
    Declined,
    Cancelled,
    Timeout,
    /// Refusals, to the requesting connection only: the callee is not in
    /// the space,
    Unavailable,
    /// the caller already has a ring outstanding,
    Busy,
    /// the caller rang too recently,
    TooSoon,
    /// or the request was malformed (yourself, a bad room, not present).
    Invalid,
    /// An answer or cancel for a ring that is no longer ringing; to the
    /// requesting connection only.
    Ended,
}

/// One person in a presence space, over all of their connections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceMember {
    pub name: String,
    /// Open connections (tabs, devices).
    pub connections: usize,
    /// The distinct non-empty `where` values of those connections.
    #[serde(rename = "where")]
    pub places: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub id: PeerId,
    pub name: String,
}

/// Serializes as a browser `RTCIceServer` dictionary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl ClientMsg {
    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("client messages always serialize")
    }
}

impl ServerMsg {
    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("server messages always serialize")
    }

    /// Whether the backend should close the connection after sending this.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Full { .. } | Self::Denied { .. })
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// Room names are 1–64 characters of ASCII letters, digits and `-_.:/`.
pub fn valid_room(room: &str) -> bool {
    (1..=MAX_ROOM_CHARS).contains(&room.len())
        && room
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c))
}

/// The room that holds presence space `space`, if `space` is a valid room
/// name and the result fits [`MAX_ROOM_CHARS`].
pub fn presence_room(space: &str) -> Option<RoomId> {
    let room = format!("{PRESENCE_PREFIX}{space}");
    (valid_room(space) && valid_room(&room)).then_some(room)
}

/// Whether `room` holds a presence space rather than a call.
pub fn is_presence_room(room: &str) -> bool {
    room.starts_with(PRESENCE_PREFIX)
}

/// Strips deceptive characters, trims, and truncates to
/// [`MAX_WHERE_CHARS`]. May be empty.
pub fn clean_place(raw: &str) -> String {
    let place: String = raw
        .chars()
        .filter(|c| !is_deceptive(*c))
        .take(MAX_WHERE_CHARS)
        .collect();
    place.trim().to_owned()
}

/// Characters that are invisible or reorder the text around them, which
/// would let one participant's label imitate another's.
fn is_deceptive(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// Strips control, invisible and bidi-override characters, trims, and
/// truncates to [`MAX_NAME_CHARS`]. Empty names become `"Guest"`.
pub fn clean_name(raw: &str) -> String {
    let name: String = raw
        .chars()
        .filter(|c| !is_deceptive(*c))
        .take(MAX_NAME_CHARS)
        .collect();
    match name.trim() {
        "" => "Guest".to_owned(),
        trimmed => trimmed.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_format_matches_the_browser_client() {
        let join: ClientMsg =
            serde_json::from_value(json!({"type": "join", "room": "plan/T-12", "name": "ana"}))
                .unwrap();
        assert_eq!(
            join,
            ClientMsg::Join {
                room: "plan/T-12".into(),
                name: "ana".into(),
                ticket: None
            }
        );

        let welcome = ServerMsg::Welcome {
            id: "a".into(),
            name: "ana".into(),
            peers: vec![],
            ice_servers: vec![IceServer {
                urls: vec!["stun:example.org".into()],
                username: None,
                credential: None,
            }],
            mute_others: false,
            muted: vec![],
        };
        assert_eq!(
            serde_json::to_value(&welcome).unwrap(),
            json!({"type": "welcome", "id": "a", "name": "ana", "peers": [],
                   "iceServers": [{"urls": ["stun:example.org"]}]})
        );
        assert_eq!(
            serde_json::to_value(ServerMsg::PeerJoined {
                id: "b".into(),
                name: "x".into()
            })
            .unwrap()["type"],
            "peer-joined"
        );
    }

    #[test]
    fn room_names() {
        assert!(valid_room("plan/T-12"));
        assert!(!valid_room(""));
        assert!(!valid_room("has space"));
        assert!(!valid_room(&"x".repeat(65)));
        assert!(valid_room(&"x".repeat(64)));
        assert!(valid_room("a-b_c.d:e/9"));
        assert!(!valid_room("sala/ñ"));
    }

    #[test]
    fn presence_wire_format() {
        let present: ClientMsg = serde_json::from_value(
            json!({"type": "present", "space": "operar", "where": "/plan/T-12", "ticket": "t"}),
        )
        .unwrap();
        assert_eq!(
            present,
            ClientMsg::Present {
                space: "operar".into(),
                name: String::new(),
                place: "/plan/T-12".into(),
                ticket: Some("t".into())
            }
        );
        assert_eq!(
            ClientMsg::from_json(r#"{"type":"where","where":"/panel"}"#).unwrap(),
            ClientMsg::Where {
                place: "/panel".into()
            }
        );
        let presence = ServerMsg::Presence {
            members: vec![PresenceMember {
                name: "ana".into(),
                connections: 2,
                places: vec!["/panel".into()],
            }],
        };
        assert_eq!(
            serde_json::to_value(&presence).unwrap(),
            json!({"type": "presence",
                   "members": [{"name": "ana", "connections": 2, "where": ["/panel"]}]})
        );
        assert!(!presence.is_terminal());
    }

    #[test]
    fn ring_wire_format() {
        assert_eq!(
            ClientMsg::from_json(r#"{"type":"cancel","id":"x"}"#).unwrap(),
            ClientMsg::Cancel {
                id: "x".into(),
                timeout: false
            }
        );
        let ring = ServerMsg::Ring {
            id: "x".into(),
            from: "ana".into(),
            room: Some("operar".into()),
            ttl_ms: 40_000,
        };
        assert_eq!(
            serde_json::to_value(&ring).unwrap(),
            json!({"type": "ring", "id": "x", "from": "ana", "room": "operar", "ttlMs": 40000})
        );
        let update = ServerMsg::RingUpdate {
            id: "x".into(),
            from: "ana".into(),
            to: "bea".into(),
            room: None,
            status: RingStatus::TooSoon,
        };
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            json!({"type": "ring-update", "id": "x", "from": "ana", "to": "bea", "status": "too-soon"})
        );
    }

    #[test]
    fn presence_rooms_and_places() {
        assert_eq!(presence_room("operar").as_deref(), Some("presence:operar"));
        assert_eq!(presence_room(""), None);
        assert_eq!(presence_room("a b"), None);
        assert_eq!(
            presence_room(&"x".repeat(55)),
            Some(format!("presence:{}", "x".repeat(55)))
        );
        assert_eq!(presence_room(&"x".repeat(56)), None);
        assert!(is_presence_room("presence:operar"));
        assert!(!is_presence_room("operar"));
        assert_eq!(clean_place("  /plan/T-12\u{202E} "), "/plan/T-12");
        assert_eq!(clean_place(&"p".repeat(200)).len(), MAX_WHERE_CHARS);
    }

    #[test]
    fn names() {
        assert_eq!(clean_name("  "), "Guest");
        assert_eq!(clean_name("a\u{7}b"), "ab");
        assert_eq!(clean_name("ana\u{202E}\u{200B}\u{2066}\u{FEFF}x"), "anax");
        assert_eq!(clean_name("  José  "), "José");
        assert_eq!(clean_name(&"n".repeat(32)).len(), MAX_NAME_CHARS);
        assert_eq!(clean_name(&"n".repeat(40)).len(), MAX_NAME_CHARS);
    }

    #[test]
    fn messages_round_trip_through_json() {
        let client = [
            ClientMsg::Join {
                room: "r".into(),
                name: "n".into(),
                ticket: Some("t".into()),
            },
            ClientMsg::Signal {
                to: "p".into(),
                data: json!({"candidate": null}),
            },
            ClientMsg::Ping,
            ClientMsg::Mute {
                id: "p".into(),
                muted: true,
            },
            ClientMsg::Present {
                space: "s".into(),
                name: String::new(),
                place: "/p".into(),
                ticket: None,
            },
            ClientMsg::Where { place: "/q".into() },
            ClientMsg::Ring {
                to: "bea".into(),
                room: Some("operar".into()),
            },
            ClientMsg::Answer {
                id: "i".into(),
                from: "ana".into(),
                accept: true,
            },
            ClientMsg::Cancel {
                id: "i".into(),
                timeout: false,
            },
        ];
        for msg in client {
            assert_eq!(ClientMsg::from_json(&msg.to_json()).unwrap(), msg);
        }
        let server = [
            ServerMsg::PeerLeft { id: "p".into() },
            ServerMsg::Signal {
                from: "p".into(),
                data: json!(1),
            },
            ServerMsg::Full { max: 5 },
            ServerMsg::Denied {
                reason: "no".into(),
            },
            ServerMsg::Presence { members: vec![] },
            ServerMsg::Muted {
                id: "p".into(),
                muted: false,
            },
            ServerMsg::Welcome {
                id: "a".into(),
                name: "ana".into(),
                peers: vec![],
                ice_servers: vec![],
                mute_others: true,
                muted: vec!["b".into()],
            },
            ServerMsg::Ring {
                id: "i".into(),
                from: "ana".into(),
                room: None,
                ttl_ms: 40_000,
            },
            ServerMsg::RingUpdate {
                id: String::new(),
                from: "ana".into(),
                to: "bea".into(),
                room: None,
                status: RingStatus::TooSoon,
            },
        ];
        for msg in server {
            assert_eq!(ServerMsg::from_json(&msg.to_json()).unwrap(), msg);
        }
        assert_eq!(ClientMsg::Ping.to_json(), r#"{"type":"ping"}"#);
        assert!(ClientMsg::from_json("{}").is_err());
        assert!(ServerMsg::from_json(r#"{"type":"ping"}"#).is_err());
    }

    #[test]
    fn only_refusals_are_terminal() {
        assert!(ServerMsg::Full { max: 5 }.is_terminal());
        assert!(
            ServerMsg::Denied {
                reason: "no".into()
            }
            .is_terminal()
        );
        assert!(!ServerMsg::PeerLeft { id: "p".into() }.is_terminal());
    }
}
