//! The signaling state machine: turns client messages and disconnects into
//! the messages to deliver.

use serde_json::Value;
use videotelefono_protocol::{ClientMsg, PeerId, PeerInfo, ServerMsg, clean_name, valid_room};

use crate::{Config, JoinOutcome, JoinRequest, RoomStore, StoreError};

/// A message to deliver to one connection.
#[derive(Debug, Clone, PartialEq)]
pub struct Outgoing {
    pub to: PeerId,
    pub msg: ServerMsg,
}

impl Outgoing {
    /// Whether the adapter should close the `to` connection after delivery.
    pub fn closes_connection(&self) -> bool {
        self.msg.is_terminal()
    }
}

fn to_peer(peer: &str, msg: ServerMsg) -> Outgoing {
    Outgoing {
        to: peer.to_owned(),
        msg,
    }
}

fn denied(peer: &str, reason: &str) -> Vec<Outgoing> {
    let reason = reason.to_owned();
    vec![to_peer(peer, ServerMsg::Denied { reason })]
}

/// The signaling state machine. Cheap to share behind an `Arc`.
pub struct Signaling<S> {
    store: S,
    config: Config,
}

impl<S: RoomStore> Signaling<S> {
    pub fn new(store: S, config: Config) -> Self {
        Self { store, config }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Handles one text frame from connection `from`. Malformed frames are
    /// ignored.
    pub async fn handle_text(&self, from: &str, text: &str) -> Result<Vec<Outgoing>, StoreError> {
        match ClientMsg::from_json(text) {
            Ok(msg) => self.handle(from, msg).await,
            Err(_) => Ok(Vec::new()),
        }
    }

    pub async fn handle(&self, from: &str, msg: ClientMsg) -> Result<Vec<Outgoing>, StoreError> {
        match msg {
            ClientMsg::Join { room, name, ticket } => {
                let request = JoinRequest {
                    peer: from,
                    room: &room,
                    name: &name,
                    ticket: ticket.as_deref(),
                };
                self.join(&request).await
            }
            ClientMsg::Signal { to, data } => self.relay(from, to, data).await,
            ClientMsg::Ping => {
                self.store.touch(from).await?;
                Ok(Vec::new())
            }
        }
    }

    /// Call when a connection closes (or turns out to be gone). Returns the
    /// notifications for the remaining members of its room.
    pub async fn disconnect(&self, peer: &str) -> Result<Vec<Outgoing>, StoreError> {
        let Some(left) = self.store.leave(peer).await? else {
            return Ok(Vec::new());
        };
        let id = peer.to_owned();
        Ok(left
            .remaining
            .iter()
            .map(|other| to_peer(other, ServerMsg::PeerLeft { id: id.clone() }))
            .collect())
    }

    /// Relays only within a room, so a client can't reach connections it
    /// was never introduced to.
    async fn relay(
        &self,
        from: &str,
        to: PeerId,
        data: Value,
    ) -> Result<Vec<Outgoing>, StoreError> {
        if to == from || !self.share_a_room(from, &to).await? {
            return Ok(Vec::new());
        }
        let from = from.to_owned();
        Ok(vec![to_peer(&to, ServerMsg::Signal { from, data })])
    }

    async fn share_a_room(&self, a: &str, b: &str) -> Result<bool, StoreError> {
        let Some(room) = self.store.room_of(a).await? else {
            return Ok(false);
        };
        Ok(self.store.room_of(b).await?.as_ref() == Some(&room))
    }

    /// The display name to join under, or the reason for refusal.
    fn admit(&self, request: &JoinRequest<'_>) -> Result<String, String> {
        if !valid_room(request.room) {
            return Err("invalid room name".to_owned());
        }
        let participant = self.config.authorizer.authorize(request)?;
        Ok(clean_name(&participant.name))
    }

    async fn join(&self, request: &JoinRequest<'_>) -> Result<Vec<Outgoing>, StoreError> {
        let peer = request.peer;
        let name = match self.admit(request) {
            Ok(name) => name,
            Err(reason) => return Ok(denied(peer, &reason)),
        };
        let max = self.config.max_peers;
        Ok(
            match self.store.join(request.room, peer, &name, max).await? {
                JoinOutcome::Joined { others } => self.welcome(peer, name, others),
                JoinOutcome::Full => vec![to_peer(peer, ServerMsg::Full { max })],
                JoinOutcome::AlreadyJoined => denied(peer, "already joined"),
            },
        )
    }

    /// The newcomer's welcome first, then a notification per existing member.
    fn welcome(&self, peer: &str, name: String, others: Vec<PeerInfo>) -> Vec<Outgoing> {
        let joined = ServerMsg::PeerJoined {
            id: peer.to_owned(),
            name: name.clone(),
        };
        let notices: Vec<Outgoing> = others
            .iter()
            .map(|other| to_peer(&other.id, joined.clone()))
            .collect();
        let welcome = ServerMsg::Welcome {
            id: peer.to_owned(),
            name,
            peers: others,
            ice_servers: self.config.ice.ice_servers(peer),
        };
        std::iter::once(to_peer(peer, welcome))
            .chain(notices)
            .collect()
    }
}

#[cfg(all(test, feature = "memory"))]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{Authorizer, MemoryStore, Participant};
    use serde_json::json;
    use videotelefono_protocol::PeerInfo;

    fn signaling(max_peers: usize) -> Signaling<MemoryStore> {
        Signaling::new(
            MemoryStore::default(),
            Config {
                max_peers,
                ..Config::default()
            },
        )
    }

    fn join(room: &str, name: &str) -> ClientMsg {
        ClientMsg::Join {
            room: room.into(),
            name: name.into(),
            ticket: None,
        }
    }

    #[tokio::test]
    async fn join_signal_leave() {
        let s = signaling(5);
        let out = s.handle("a", join("r", "Ana")).await.unwrap();
        assert!(
            matches!(&out[..], [Outgoing { to, msg: ServerMsg::Welcome { peers, .. } }]
            if to == "a" && peers.is_empty())
        );

        let out = s.handle("b", join("r", "Bea")).await.unwrap();
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0].msg, ServerMsg::Welcome { peers, .. }
            if peers == &vec![PeerInfo { id: "a".into(), name: "Ana".into() }]));
        assert_eq!(
            out[1],
            Outgoing {
                to: "a".into(),
                msg: ServerMsg::PeerJoined {
                    id: "b".into(),
                    name: "Bea".into()
                }
            }
        );

        let data = json!({"candidate": null});
        let out = s
            .handle(
                "a",
                ClientMsg::Signal {
                    to: "b".into(),
                    data: data.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            out,
            vec![Outgoing {
                to: "b".into(),
                msg: ServerMsg::Signal {
                    from: "a".into(),
                    data
                }
            }]
        );

        let out = s.disconnect("a").await.unwrap();
        assert_eq!(
            out,
            vec![Outgoing {
                to: "b".into(),
                msg: ServerMsg::PeerLeft { id: "a".into() }
            }]
        );
        assert!(s.disconnect("a").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rooms_are_isolated_and_capped() {
        let s = signaling(2);
        s.handle("a", join("one", "A")).await.unwrap();
        s.handle("b", join("one", "B")).await.unwrap();
        s.handle("x", join("two", "X")).await.unwrap();

        let out = s.handle("c", join("one", "C")).await.unwrap();
        assert!(out[0].closes_connection());
        assert_eq!(out[0].msg, ServerMsg::Full { max: 2 });

        // No relaying across rooms or to strangers.
        let cross = ClientMsg::Signal {
            to: "a".into(),
            data: json!(1),
        };
        assert!(s.handle("x", cross.clone()).await.unwrap().is_empty());
        assert!(s.handle("c", cross).await.unwrap().is_empty());

        // A slot frees up when someone leaves.
        s.disconnect("b").await.unwrap();
        let out = s.handle("c", join("one", "C")).await.unwrap();
        assert!(matches!(out[0].msg, ServerMsg::Welcome { .. }));
    }

    #[tokio::test]
    async fn denied_joins() {
        struct Nobody;
        impl Authorizer for Nobody {
            fn authorize(&self, _: &JoinRequest<'_>) -> Result<Participant, String> {
                Err("no ticket".into())
            }
        }
        let s = signaling(5);
        let out = s.handle("a", join("bad room", "A")).await.unwrap();
        assert!(matches!(&out[0].msg, ServerMsg::Denied { .. }));
        s.handle("a", join("r", "A")).await.unwrap();
        let out = s.handle("a", join("r", "A")).await.unwrap();
        assert!(matches!(&out[0].msg, ServerMsg::Denied { reason } if reason == "already joined"));

        let s = Signaling::new(
            MemoryStore::default(),
            Config {
                authorizer: Arc::new(Nobody),
                ..Config::default()
            },
        );
        let out = s.handle("a", join("r", "A")).await.unwrap();
        assert_eq!(
            out[0].msg,
            ServerMsg::Denied {
                reason: "no ticket".into()
            }
        );
        assert!(s.store().room_of("a").await.unwrap().is_none());
    }

    #[test]
    fn accessors_and_errors() {
        let s = signaling(3);
        assert_eq!(s.config().max_peers, 3);
        assert!(format!("{:?}", s.config()).contains("max_peers: 3"));

        let err = crate::StoreError::new("disk on fire");
        assert_eq!(err.to_string(), "room store: disk on fire");
        let source = std::error::Error::source(&err).unwrap();
        assert_eq!(source.to_string(), "disk on fire");
    }
}
