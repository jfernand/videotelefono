//! Room membership and signaling logic for videotelefono, independent of any
//! web framework or transport.
//!
//! An adapter (an axum server, a Lambda handler, your own framework) owns the
//! WebSocket connections. For every text frame it calls
//! [`Signaling::handle_text`], for every closed connection
//! [`Signaling::disconnect`], and delivers the returned [`Outgoing`] messages
//! to the connections they name. Room state lives behind the [`RoomStore`]
//! trait: [`MemoryStore`] for one long-running process, or
//! [`DynamoStore`] (feature `dynamodb`) when connections are held by API
//! Gateway and handlers are stateless.
//!
//! Who may join which room is decided by an [`Authorizer`]; with feature
//! `ticket`, [`ticket::TicketAuthorizer`] accepts join tickets minted by the
//! embedding application.

#![forbid(unsafe_code)]

use std::{error::Error, fmt, sync::Arc};

pub use videotelefono_protocol as protocol;
use videotelefono_protocol::{
    ClientMsg, IceServer, PeerId, ServerMsg, clean_name, valid_room,
};

mod store;
pub use store::{JoinOutcome, Left, RoomStore};

#[cfg(feature = "memory")]
mod memory;
#[cfg(feature = "memory")]
pub use memory::MemoryStore;

#[cfg(feature = "dynamodb")]
mod dynamodb;
#[cfg(feature = "dynamodb")]
pub use dynamodb::DynamoStore;
/// The SDK version [`DynamoStore`] is built against, to construct its client.
#[cfg(feature = "dynamodb")]
pub use aws_sdk_dynamodb;

#[cfg(feature = "ticket")]
pub mod ticket;

#[cfg(feature = "turn")]
pub mod turn;

#[cfg(feature = "env")]
pub mod env;

pub const DEFAULT_MAX_PEERS: usize = 5;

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

/// What a client asked for when joining.
#[derive(Debug, Clone, Copy)]
pub struct JoinRequest<'a> {
    pub peer: &'a str,
    pub room: &'a str,
    pub name: &'a str,
    pub ticket: Option<&'a str>,
}

/// Who the authorizer says the joining client is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Participant {
    pub name: String,
}

/// Decides whether a join is allowed and under which display name.
pub trait Authorizer: Send + Sync {
    /// `Err` carries a reason that is sent to the client.
    fn authorize(&self, request: &JoinRequest<'_>) -> Result<Participant, String>;
}

/// Lets anyone join any room under the name they chose. Suitable only when
/// access is controlled elsewhere (a private network, an authenticating
/// proxy in front of the WebSocket).
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

impl Authorizer for AllowAll {
    fn authorize(&self, request: &JoinRequest<'_>) -> Result<Participant, String> {
        Ok(Participant {
            name: request.name.to_owned(),
        })
    }
}

/// Supplies the ICE servers a newly joined peer should use.
pub trait IceProvider: Send + Sync {
    fn ice_servers(&self, peer: &str) -> Vec<IceServer>;
}

/// A fixed list, e.g. public STUN servers. Empty works on a single LAN.
impl IceProvider for Vec<IceServer> {
    fn ice_servers(&self, _peer: &str) -> Vec<IceServer> {
        self.clone()
    }
}

#[derive(Clone)]
pub struct Config {
    pub max_peers: usize,
    pub authorizer: Arc<dyn Authorizer>,
    pub ice: Arc<dyn IceProvider>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_peers: DEFAULT_MAX_PEERS,
            authorizer: Arc::new(AllowAll),
            ice: Arc::new(Vec::<IceServer>::new()),
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("max_peers", &self.max_peers)
            .finish_non_exhaustive()
    }
}

/// A storage failure. Signaling cannot proceed; adapters should log it and
/// may close the connection.
#[derive(Debug)]
pub struct StoreError(pub Box<dyn Error + Send + Sync>);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "room store: {}", self.0)
    }
}

impl Error for StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.0)
    }
}

impl StoreError {
    pub fn new(err: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self(err.into())
    }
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
                self.join(from, &room, &name, ticket.as_deref()).await
            }
            ClientMsg::Ping => Ok(Vec::new()),
            ClientMsg::Signal { to, data } => {
                // Relay only within a room, so a client can't reach
                // connections it was never introduced to.
                let Some(room) = self.store.room_of(from).await? else {
                    return Ok(Vec::new());
                };
                if self.store.room_of(&to).await?.as_ref() != Some(&room) || to == from {
                    return Ok(Vec::new());
                }
                Ok(vec![Outgoing {
                    to,
                    msg: ServerMsg::Signal {
                        from: from.to_owned(),
                        data,
                    },
                }])
            }
        }
    }

    async fn join(
        &self,
        peer: &str,
        room: &str,
        name: &str,
        ticket: Option<&str>,
    ) -> Result<Vec<Outgoing>, StoreError> {
        let deny = |reason: &str| {
            Ok(vec![Outgoing {
                to: peer.to_owned(),
                msg: ServerMsg::Denied {
                    reason: reason.to_owned(),
                },
            }])
        };
        if !valid_room(room) {
            return deny("invalid room name");
        }
        let request = JoinRequest {
            peer,
            room,
            name,
            ticket,
        };
        let participant = match self.config.authorizer.authorize(&request) {
            Ok(participant) => participant,
            Err(reason) => return deny(&reason),
        };
        let name = clean_name(&participant.name);

        match self
            .store
            .join(room, peer, &name, self.config.max_peers)
            .await?
        {
            JoinOutcome::Joined { others } => {
                let mut out: Vec<Outgoing> = others
                    .iter()
                    .map(|other| Outgoing {
                        to: other.id.clone(),
                        msg: ServerMsg::PeerJoined {
                            id: peer.to_owned(),
                            name: name.clone(),
                        },
                    })
                    .collect();
                out.insert(
                    0,
                    Outgoing {
                        to: peer.to_owned(),
                        msg: ServerMsg::Welcome {
                            id: peer.to_owned(),
                            name,
                            peers: others,
                            ice_servers: self.config.ice.ice_servers(peer),
                        },
                    },
                );
                Ok(out)
            }
            JoinOutcome::Full => Ok(vec![Outgoing {
                to: peer.to_owned(),
                msg: ServerMsg::Full {
                    max: self.config.max_peers,
                },
            }]),
            JoinOutcome::AlreadyJoined => deny("already joined"),
        }
    }

    /// Call when a connection closes (or turns out to be gone). Returns the
    /// notifications for the remaining members of its room.
    pub async fn disconnect(&self, peer: &str) -> Result<Vec<Outgoing>, StoreError> {
        Ok(match self.store.leave(peer).await? {
            Some(Left { remaining, .. }) => remaining
                .into_iter()
                .map(|to| Outgoing {
                    to,
                    msg: ServerMsg::PeerLeft {
                        id: peer.to_owned(),
                    },
                })
                .collect(),
            None => Vec::new(),
        })
    }
}

#[cfg(all(test, feature = "memory"))]
mod tests {
    use super::*;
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
        assert!(matches!(&out[..], [Outgoing { to, msg: ServerMsg::Welcome { peers, .. } }]
            if to == "a" && peers.is_empty()));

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
}
