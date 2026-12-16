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
    /// Keepalive with no reply. Clients send one periodically because some
    /// gateways (API Gateway: 10 minutes) close idle WebSockets, and
    /// signaling is silent during an established call.
    Ping,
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
    },
    PeerJoined {
        id: PeerId,
        name: String,
    },
    PeerLeft {
        id: PeerId,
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

/// Room names are 1–64 characters of ASCII letters, digits and `-_.:/`.
pub fn valid_room(room: &str) -> bool {
    (1..=MAX_ROOM_CHARS).contains(&room.len())
        && room
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c))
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
