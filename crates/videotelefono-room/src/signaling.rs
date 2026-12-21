//! The signaling state machine: turns client messages and disconnects into
//! the messages to deliver.

use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use videotelefono_protocol::{
    ClientMsg, PeerId, PeerInfo, PresenceMember, RingStatus, RoomId, ServerMsg, clean_name,
    clean_place, is_presence_room, presence_room, valid_room,
};

use crate::{
    Config, JoinOutcome, JoinRequest, Member, MuteOthers, Ring, RingStart, RoomStore, StoreError,
};

/// How long a ring rings; the caller's client cancels it with `timeout`
/// then.
pub const RING_TTL_SECS: u64 = 40;
/// The store keeps a ring answerable this much longer, so a timeout sent
/// at the deadline still lands.
const RING_SLACK_SECS: u64 = 5;
/// A caller can start at most one ring this often.
pub const MIN_RING_GAP_SECS: u64 = 5;

fn unix_now() -> (u64, u128) {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (since.as_secs(), since.as_millis())
}

/// A presence connection: its room, its person's name, and everyone in
/// the room.
struct Present {
    room: RoomId,
    name: String,
    members: Vec<Member>,
}

impl Present {
    /// Every connection of person `name`.
    fn connections_of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.members
            .iter()
            .filter(move |m| m.name == name)
            .map(|m| m.id.as_str())
    }
}

fn ring_update(ring: &Ring, status: RingStatus) -> ServerMsg {
    ServerMsg::RingUpdate {
        id: ring.id.clone(),
        from: ring.from.clone(),
        to: ring.to.clone(),
        room: ring.call_room.clone(),
        status,
    }
}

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
            ClientMsg::Mute { id, muted } => self.mute(from, id, muted).await,
            ClientMsg::Ping => {
                self.store.touch(from).await?;
                Ok(Vec::new())
            }
            ClientMsg::Present {
                space,
                name,
                place,
                ticket,
            } => {
                let room = presence_room(&space).unwrap_or_default();
                let request = JoinRequest {
                    peer: from,
                    room: &room,
                    name: &name,
                    ticket: ticket.as_deref(),
                };
                self.present(&request, &place).await
            }
            ClientMsg::Where { place } => self.relocate(from, &place).await,
            ClientMsg::Ring { to, room } => self.ring(from, to, room).await,
            ClientMsg::Answer {
                id,
                from: caller,
                accept,
            } => {
                let status = if accept {
                    RingStatus::Accepted
                } else {
                    RingStatus::Declined
                };
                self.finish_ring(from, &caller, &id, true, status).await
            }
            ClientMsg::Cancel { id, timeout } => {
                let status = if timeout {
                    RingStatus::Timeout
                } else {
                    RingStatus::Cancelled
                };
                self.finish_ring(from, "", &id, false, status).await
            }
        }
    }

    /// Call when a connection closes (or turns out to be gone). Returns the
    /// notifications for the remaining members of its room.
    pub async fn disconnect(&self, peer: &str) -> Result<Vec<Outgoing>, StoreError> {
        let Some(left) = self.store.leave(peer).await? else {
            return Ok(Vec::new());
        };
        if is_presence_room(&left.room) {
            return self.broadcast_presence(&left.room).await;
        }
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
        // Presence members are not in a call with each other.
        if is_presence_room(&room) {
            return Ok(false);
        }
        Ok(self.store.room_of(b).await?.as_ref() == Some(&room))
    }

    /// The display name to join under, or the reason for refusal.
    fn admit(&self, request: &JoinRequest<'_>) -> Result<String, String> {
        if !valid_room(request.room) || is_presence_room(request.room) {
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
                JoinOutcome::Joined { others } => {
                    let muted = self.muted_among(request.room, &others).await?;
                    self.welcome(peer, name, others, muted)
                }
                JoinOutcome::Full => vec![to_peer(peer, ServerMsg::Full { max })],
                JoinOutcome::AlreadyJoined => denied(peer, "already joined"),
            },
        )
    }

    /// Admits `request.peer` to the presence room `request.room` (empty if
    /// the space name was invalid) and sends everyone in it the member list.
    async fn present(
        &self,
        request: &JoinRequest<'_>,
        place: &str,
    ) -> Result<Vec<Outgoing>, StoreError> {
        let (peer, room) = (request.peer, request.room);
        if room.is_empty() {
            return Ok(denied(peer, "invalid presence space"));
        }
        let name = match self.config.authorizer.authorize(request) {
            Ok(participant) => clean_name(&participant.name),
            Err(reason) => return Ok(denied(peer, &reason)),
        };
        let max = self.config.max_presence;
        match self.store.join(room, peer, &name, max).await? {
            JoinOutcome::Joined { .. } => {}
            JoinOutcome::Full => return Ok(vec![to_peer(peer, ServerMsg::Full { max })]),
            JoinOutcome::AlreadyJoined => return Ok(denied(peer, "already joined")),
        }
        self.store.set_place(peer, &clean_place(place)).await?;
        self.broadcast_presence(room).await
    }

    /// Moves a presence connection; ignored for call members.
    async fn relocate(&self, peer: &str, place: &str) -> Result<Vec<Outgoing>, StoreError> {
        match self.store.room_of(peer).await? {
            Some(room) if is_presence_room(&room) => {}
            _ => return Ok(Vec::new()),
        }
        match self.store.set_place(peer, &clean_place(place)).await? {
            Some(room) => self.broadcast_presence(&room).await,
            None => Ok(Vec::new()),
        }
    }

    /// `peer` as a presence connection, if it is one.
    async fn present_as(&self, peer: &str) -> Result<Option<Present>, StoreError> {
        let Some(room) = self.store.room_of(peer).await? else {
            return Ok(None);
        };
        if !is_presence_room(&room) {
            return Ok(None);
        }
        let members = self.store.members(&room).await?;
        let Some(me) = members.iter().find(|m| m.id == peer) else {
            return Ok(None);
        };
        let name = me.name.clone();
        Ok(Some(Present {
            room,
            name,
            members,
        }))
    }

    /// `peer` rings person `to` in its presence space.
    async fn ring(
        &self,
        peer: &str,
        to: String,
        call_room: Option<RoomId>,
    ) -> Result<Vec<Outgoing>, StoreError> {
        let present = self.present_as(peer).await?;
        let (now, now_ms) = unix_now();
        let mut ring = Ring {
            id: String::new(),
            room: String::new(),
            from: present.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
            to,
            call_room,
            deadline: now + RING_TTL_SECS + RING_SLACK_SECS,
        };
        let refuse = |ring: &Ring, status| Ok(vec![to_peer(peer, ring_update(ring, status))]);
        let bad_room = ring
            .call_room
            .as_deref()
            .is_some_and(|r| !valid_room(r) || is_presence_room(r));
        let Some(present) = present.filter(|p| p.name != ring.to && !bad_room) else {
            return refuse(&ring, RingStatus::Invalid);
        };
        let callee: Vec<&str> = present.connections_of(&ring.to).collect();
        if callee.is_empty() {
            return refuse(&ring, RingStatus::Unavailable);
        }
        ring.room = present.room.clone();
        ring.id = format!("{peer}-{now_ms}");
        match self.store.start_ring(&ring, now, MIN_RING_GAP_SECS).await? {
            RingStart::Started => {}
            RingStart::Busy => return refuse(&ring, RingStatus::Busy),
            RingStart::TooSoon => return refuse(&ring, RingStatus::TooSoon),
        }
        let incoming = ServerMsg::Ring {
            id: ring.id.clone(),
            from: ring.from.clone(),
            room: ring.call_room.clone(),
            ttl_ms: RING_TTL_SECS * 1000,
        };
        let ringing = ring_update(&ring, RingStatus::Ringing);
        Ok(callee
            .into_iter()
            .map(|c| to_peer(c, incoming.clone()))
            .chain(
                present
                    .connections_of(&ring.from)
                    .map(|c| to_peer(c, ringing.clone())),
            )
            .collect())
    }

    /// Ends ring `id` with `status`: answered by its callee (`answering`,
    /// ring from `caller`) or withdrawn by its caller. Both people hear it.
    async fn finish_ring(
        &self,
        peer: &str,
        caller: &str,
        id: &str,
        answering: bool,
        status: RingStatus,
    ) -> Result<Vec<Outgoing>, StoreError> {
        let Some(present) = self.present_as(peer).await? else {
            return Ok(Vec::new());
        };
        let (from, callee) = if answering {
            (caller, Some(present.name.as_str()))
        } else {
            (present.name.as_str(), None)
        };
        let (now, _) = unix_now();
        let ended = self
            .store
            .end_ring(&present.room, from, id, callee, now)
            .await?;
        let Some(ring) = ended else {
            let gone = ServerMsg::RingUpdate {
                id: id.to_owned(),
                from: from.to_owned(),
                to: callee.unwrap_or_default().to_owned(),
                room: None,
                status: RingStatus::Ended,
            };
            return Ok(vec![to_peer(peer, gone)]);
        };
        let update = ring_update(&ring, status);
        Ok(present
            .connections_of(&ring.from)
            .chain(present.connections_of(&ring.to))
            .map(|c| to_peer(c, update.clone()))
            .collect())
    }

    /// The member list of a presence room, to each of its connections.
    async fn broadcast_presence(&self, room: &str) -> Result<Vec<Outgoing>, StoreError> {
        let members = self.store.members(room).await?;
        let msg = ServerMsg::Presence {
            members: presence_members(&members),
        };
        Ok(members
            .iter()
            .map(|m| to_peer(&m.id, msg.clone()))
            .collect())
    }

    /// Which of `others` in `room` are muted (no lookup in an empty room).
    async fn muted_among(
        &self,
        room: &str,
        others: &[PeerInfo],
    ) -> Result<Vec<PeerId>, StoreError> {
        if others.is_empty() {
            return Ok(Vec::new());
        }
        let members = self.store.members(room).await?;
        Ok(members
            .into_iter()
            .filter(|m| m.muted && others.iter().any(|o| o.id == m.id))
            .map(|m| m.id)
            .collect())
    }

    /// `from` mutes or unmutes `target` for the whole room, if allowed:
    /// always for themselves, for others per [`Config::mute_others`].
    async fn mute(
        &self,
        from: &str,
        target: PeerId,
        muted: bool,
    ) -> Result<Vec<Outgoing>, StoreError> {
        let allowed = target == from
            || (self.config.mute_others == MuteOthers::Everyone
                && self.share_a_room(from, &target).await?);
        if !allowed {
            return Ok(Vec::new());
        }
        let Some(room) = self.store.room_of(&target).await? else {
            return Ok(Vec::new());
        };
        if is_presence_room(&room) || self.store.set_muted(&target, muted).await?.is_none() {
            return Ok(Vec::new());
        }
        let msg = ServerMsg::Muted { id: target, muted };
        Ok(self
            .store
            .members(&room)
            .await?
            .iter()
            .map(|m| to_peer(&m.id, msg.clone()))
            .collect())
    }

    /// The newcomer's welcome first, then a notification per existing member.
    fn welcome(
        &self,
        peer: &str,
        name: String,
        others: Vec<PeerInfo>,
        muted: Vec<PeerId>,
    ) -> Vec<Outgoing> {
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
            mute_others: self.config.mute_others == MuteOthers::Everyone,
            muted,
        };
        std::iter::once(to_peer(peer, welcome))
            .chain(notices)
            .collect()
    }
}

/// Groups connections by name, sorted by name; places are distinct and
/// non-empty, in connection order.
pub(crate) fn presence_members(members: &[Member]) -> Vec<PresenceMember> {
    let mut by_name: BTreeMap<&str, PresenceMember> = BTreeMap::new();
    for m in members {
        let entry = by_name.entry(&m.name).or_insert_with(|| PresenceMember {
            name: m.name.clone(),
            connections: 0,
            places: Vec::new(),
        });
        entry.connections += 1;
        if !m.place.is_empty() && !entry.places.contains(&m.place) {
            entry.places.push(m.place.clone());
        }
    }
    by_name.into_values().collect()
}

#[cfg(all(test, feature = "memory"))]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{Authorizer, MemoryStore, MuteOthers, Participant, Ring, RingStart};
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

    fn present(space: &str, name: &str, place: &str) -> ClientMsg {
        ClientMsg::Present {
            space: space.into(),
            name: name.into(),
            place: place.into(),
            ticket: None,
        }
    }

    type Roster = Vec<(String, usize, Vec<String>)>;

    /// Recipients (sorted) and the one member list they all receive.
    fn roster(out: &[Outgoing]) -> (Vec<&str>, Roster) {
        let mut to: Vec<&str> = out.iter().map(|o| o.to.as_str()).collect();
        to.sort_unstable();
        let ServerMsg::Presence { members } = &out[0].msg else {
            panic!("not presence: {out:?}");
        };
        assert!(out.iter().all(|o| o.msg == out[0].msg));
        let members = members
            .iter()
            .map(|m| (m.name.clone(), m.connections, m.places.clone()))
            .collect();
        (to, members)
    }

    fn person(name: &str, connections: usize, places: &[&str]) -> (String, usize, Vec<String>) {
        let places = places.iter().map(|p| (*p).to_owned()).collect();
        (name.to_owned(), connections, places)
    }

    #[tokio::test]
    async fn presence_tracks_people_across_connections() {
        // The call cap (2) does not apply to presence.
        let s = signaling(2);
        let out = s
            .handle("a1", present("operar", "ana", "/plan/T-12"))
            .await
            .unwrap();
        assert_eq!(
            roster(&out),
            (vec!["a1"], vec![person("ana", 1, &["/plan/T-12"])])
        );

        s.handle("b1", present("operar", "bea", "")).await.unwrap();
        let out = s
            .handle("a2", present("operar", "ana", "/panel"))
            .await
            .unwrap();
        assert_eq!(
            roster(&out),
            (
                vec!["a1", "a2", "b1"],
                vec![
                    person("ana", 2, &["/plan/T-12", "/panel"]),
                    person("bea", 1, &[])
                ]
            )
        );

        // Moving, with deceptive characters cleaned.
        let out = s
            .handle(
                "b1",
                ClientMsg::Where {
                    place: " /plan/T-12\u{202E}".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            roster(&out).1,
            vec![
                person("ana", 2, &["/plan/T-12", "/panel"]),
                person("bea", 1, &["/plan/T-12"])
            ]
        );

        // One of two tabs closing keeps the person; the last one removes them.
        let out = s.disconnect("a1").await.unwrap();
        assert_eq!(
            roster(&out),
            (
                vec!["a2", "b1"],
                vec![
                    person("ana", 1, &["/panel"]),
                    person("bea", 1, &["/plan/T-12"])
                ]
            )
        );
        let out = s.disconnect("a2").await.unwrap();
        assert_eq!(
            roster(&out),
            (vec!["b1"], vec![person("bea", 1, &["/plan/T-12"])])
        );
        assert!(s.disconnect("b1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn presence_and_calls_stay_apart() {
        let s = signaling(5);
        // Spaces are separate.
        s.handle("a", present("one", "ana", "")).await.unwrap();
        let out = s.handle("x", present("two", "xia", "")).await.unwrap();
        assert_eq!(roster(&out).0, vec!["x"]);

        // No call joins into presence rooms, no relaying between presence
        // members, and `where` from a call member is ignored.
        let out = s.handle("c", join("presence:one", "C")).await.unwrap();
        assert!(
            matches!(&out[0].msg, ServerMsg::Denied { reason } if reason == "invalid room name")
        );
        s.handle("b", present("one", "bea", "")).await.unwrap();
        let signal = ClientMsg::Signal {
            to: "b".into(),
            data: json!(1),
        };
        assert!(s.handle("a", signal).await.unwrap().is_empty());
        s.handle("c", join("one", "C")).await.unwrap();
        let moved = ClientMsg::Where { place: "/x".into() };
        assert!(s.handle("c", moved.clone()).await.unwrap().is_empty());
        assert!(s.handle("stranger", moved).await.unwrap().is_empty());

        // Bad space names, repeats, and a full space.
        let out = s.handle("d", present("bad space", "D", "")).await.unwrap();
        assert!(
            matches!(&out[0].msg, ServerMsg::Denied { reason } if reason == "invalid presence space")
        );
        let out = s.handle("a", present("one", "ana", "")).await.unwrap();
        assert!(matches!(&out[0].msg, ServerMsg::Denied { reason } if reason == "already joined"));
        let small = Signaling::new(
            MemoryStore::default(),
            Config {
                max_presence: 1,
                ..Config::default()
            },
        );
        small.handle("a", present("one", "ana", "")).await.unwrap();
        let out = small.handle("b", present("one", "bea", "")).await.unwrap();
        assert_eq!(
            out,
            vec![Outgoing {
                to: "b".into(),
                msg: ServerMsg::Full { max: 1 }
            }]
        );
    }

    #[tokio::test]
    async fn presence_names_come_from_the_authorizer() {
        struct Fixed;
        impl Authorizer for Fixed {
            fn authorize(&self, request: &JoinRequest<'_>) -> Result<Participant, String> {
                assert_eq!(request.room, "presence:operar");
                match request.ticket {
                    Some("good") => Ok(Participant { name: "ana".into() }),
                    _ => Err("invalid ticket".into()),
                }
            }
        }
        let s = Signaling::new(
            MemoryStore::default(),
            Config {
                authorizer: Arc::new(Fixed),
                ..Config::default()
            },
        );
        let msg = |ticket: Option<&str>| ClientMsg::Present {
            space: "operar".into(),
            name: "impostor".into(),
            place: String::new(),
            ticket: ticket.map(str::to_owned),
        };
        let out = s.handle("a", msg(None)).await.unwrap();
        assert!(out[0].closes_connection());
        let out = s.handle("a", msg(Some("good"))).await.unwrap();
        assert_eq!(roster(&out).1, vec![person("ana", 1, &[])]);
    }

    /// `(recipient, type, status)` for each message, sorted.
    fn summary(out: &[Outgoing]) -> Vec<(String, &'static str, String)> {
        let mut rows: Vec<_> = out
            .iter()
            .map(|o| match &o.msg {
                ServerMsg::Ring { from, .. } => (o.to.clone(), "ring", from.clone()),
                ServerMsg::RingUpdate { status, .. } => {
                    let status = serde_json::to_value(status).unwrap();
                    (o.to.clone(), "update", status.as_str().unwrap().to_owned())
                }
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        rows.sort();
        rows
    }

    fn row(to: &str, kind: &'static str, detail: &str) -> (String, &'static str, String) {
        (to.into(), kind, detail.into())
    }

    fn ring_id(out: &[Outgoing]) -> String {
        out.iter()
            .find_map(|o| match &o.msg {
                ServerMsg::Ring { id, .. } => Some(id.clone()),
                _ => None,
            })
            .unwrap()
    }

    fn ring(to: &str) -> ClientMsg {
        ClientMsg::Ring {
            to: to.into(),
            room: Some("operar".into()),
        }
    }

    fn answer(id: &str, accept: bool) -> ClientMsg {
        ClientMsg::Answer {
            id: id.into(),
            from: "ana".into(),
            accept,
        }
    }

    /// Ana on one tab ("a"), Bea on two ("b1", "b2").
    async fn ringing_space() -> Signaling<MemoryStore> {
        let s = signaling(5);
        s.handle("a", present("s", "ana", "")).await.unwrap();
        s.handle("b1", present("s", "bea", "")).await.unwrap();
        s.handle("b2", present("s", "bea", "/panel")).await.unwrap();
        s
    }

    #[tokio::test]
    async fn a_ring_reaches_every_tab_and_its_answer_reaches_both_people() {
        let s = ringing_space().await;
        let out = s.handle("a", ring("bea")).await.unwrap();
        assert_eq!(
            summary(&out),
            [
                row("a", "update", "ringing"),
                row("b1", "ring", "ana"),
                row("b2", "ring", "ana")
            ]
        );
        assert!(
            matches!(&out[0].msg, ServerMsg::Ring { room: Some(r), ttl_ms: 40_000, .. } if r == "operar")
        );
        let id = ring_id(&out);

        // Only one more ring at a time.
        let out = s.handle("a", ring("bea")).await.unwrap();
        assert_eq!(summary(&out), [row("a", "update", "busy")]);

        let out = s.handle("b2", answer(&id, true)).await.unwrap();
        assert_eq!(
            summary(&out),
            [
                row("a", "update", "accepted"),
                row("b1", "update", "accepted"),
                row("b2", "update", "accepted")
            ]
        );
        // The other tab is too late, and so is the caller.
        let out = s.handle("b1", answer(&id, false)).await.unwrap();
        assert_eq!(summary(&out), [row("b1", "update", "ended")]);
        let cancel = ClientMsg::Cancel {
            id: id.clone(),
            timeout: false,
        };
        assert_eq!(
            summary(&s.handle("a", cancel).await.unwrap()),
            [row("a", "update", "ended")]
        );

        // Ringing again straight away is too soon.
        let out = s.handle("a", ring("bea")).await.unwrap();
        assert_eq!(summary(&out), [row("a", "update", "too-soon")]);
    }

    #[tokio::test]
    async fn the_caller_cancels_or_times_out() {
        for (timeout, status) in [(false, "cancelled"), (true, "timeout")] {
            let s = ringing_space().await;
            let id = ring_id(&s.handle("a", ring("bea")).await.unwrap());
            // Only the caller can cancel, and only the callee can answer.
            let not_theirs = ClientMsg::Cancel {
                id: id.clone(),
                timeout,
            };
            assert_eq!(
                summary(&s.handle("b1", not_theirs).await.unwrap())[0].2,
                "ended"
            );
            assert_eq!(
                summary(&s.handle("a", answer(&id, true)).await.unwrap())[0].2,
                "ended"
            );

            let out = s
                .handle("a", ClientMsg::Cancel { id, timeout })
                .await
                .unwrap();
            assert_eq!(
                summary(&out),
                [
                    row("a", "update", status),
                    row("b1", "update", status),
                    row("b2", "update", status)
                ]
            );
        }
    }

    #[tokio::test]
    async fn rings_that_cannot_start() {
        let s = ringing_space().await;
        assert_eq!(
            summary(&s.handle("a", ring("ana")).await.unwrap()),
            [row("a", "update", "invalid")]
        );
        assert_eq!(
            summary(&s.handle("a", ring("cy")).await.unwrap()),
            [row("a", "update", "unavailable")]
        );
        let bad_room = |room: &str| ClientMsg::Ring {
            to: "bea".into(),
            room: Some(room.into()),
        };
        for room in ["presence:s", "bad room"] {
            let out = s.handle("a", bad_room(room)).await.unwrap();
            assert_eq!(summary(&out), [row("a", "update", "invalid")]);
        }
        // Not present, or in a call: no ringing.
        assert_eq!(
            summary(&s.handle("x", ring("bea")).await.unwrap()),
            [row("x", "update", "invalid")]
        );
        s.handle("c", join("r", "C")).await.unwrap();
        assert_eq!(
            summary(&s.handle("c", ring("bea")).await.unwrap()),
            [row("c", "update", "invalid")]
        );
        assert!(s.handle("c", answer("x", true)).await.unwrap().is_empty());
        // Other spaces can't be rung.
        s.handle("z", present("other", "zoe", "")).await.unwrap();
        assert_eq!(
            summary(&s.handle("z", ring("bea")).await.unwrap())[0].2,
            "unavailable"
        );
    }

    #[tokio::test]
    async fn memory_rings_expire_and_space_out() {
        let store = MemoryStore::default();
        let ring = Ring {
            id: "1".into(),
            room: "presence:s".into(),
            from: "ana".into(),
            to: "bea".into(),
            call_room: None,
            deadline: 145,
        };
        assert_eq!(
            store.start_ring(&ring, 100, 5).await.unwrap(),
            RingStart::Started
        );
        assert_eq!(
            store.start_ring(&ring, 144, 5).await.unwrap(),
            RingStart::Busy
        );
        // Past its deadline it can't be answered, and a new ring may start.
        assert_eq!(
            store
                .end_ring("presence:s", "ana", "1", Some("bea"), 145)
                .await
                .unwrap(),
            None
        );
        let next = Ring {
            id: "2".into(),
            deadline: 190,
            ..ring.clone()
        };
        assert_eq!(
            store.start_ring(&next, 145, 5).await.unwrap(),
            RingStart::Started
        );
        assert_eq!(
            store
                .end_ring("presence:s", "ana", "1", None, 150)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .end_ring("presence:s", "ana", "2", Some("cy"), 150)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .end_ring("presence:s", "ana", "2", Some("bea"), 150)
                .await
                .unwrap(),
            Some(next.clone())
        );
        assert_eq!(
            store.start_ring(&ring, 149, 5).await.unwrap(),
            RingStart::TooSoon
        );
        assert_eq!(
            store.start_ring(&ring, 150, 5).await.unwrap(),
            RingStart::Started
        );
    }

    fn mute(id: &str, muted: bool) -> ClientMsg {
        ClientMsg::Mute {
            id: id.into(),
            muted,
        }
    }

    fn muted_to(out: &[Outgoing], id: &str, muted: bool) -> Vec<String> {
        let mut to: Vec<String> = out
            .iter()
            .map(|o| {
                assert_eq!(
                    o.msg,
                    ServerMsg::Muted {
                        id: id.into(),
                        muted
                    }
                );
                o.to.clone()
            })
            .collect();
        to.sort();
        to
    }

    #[tokio::test]
    async fn everyone_mutes_and_unmutes_everyone_for_the_whole_room() {
        let s = signaling(5);
        s.handle("a", join("r", "Ana")).await.unwrap();
        s.handle("b", join("r", "Bea")).await.unwrap();
        s.handle("x", join("other", "Xia")).await.unwrap();

        let out = s.handle("a", mute("b", true)).await.unwrap();
        assert_eq!(muted_to(&out, "b", true), ["a", "b"]);
        let out = s.handle("b", mute("b", false)).await.unwrap();
        assert_eq!(muted_to(&out, "b", false), ["a", "b"]);
        let out = s.handle("b", mute("a", true)).await.unwrap();
        assert_eq!(muted_to(&out, "a", true), ["a", "b"]);

        // A newcomer learns who is muted, and that it may mute others.
        let out = s.handle("c", join("r", "Cy")).await.unwrap();
        assert!(
            matches!(&out[0].msg, ServerMsg::Welcome { muted, mute_others: true, .. }
            if muted == &vec!["a".to_owned()])
        );

        // Not across rooms, not from strangers, not presence members.
        assert!(s.handle("x", mute("a", false)).await.unwrap().is_empty());
        assert!(
            s.handle("nobody", mute("a", false))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(s.handle("a", mute("ghost", true)).await.unwrap().is_empty());
        s.handle("p", present("s", "Pat", "")).await.unwrap();
        assert!(s.handle("p", mute("p", true)).await.unwrap().is_empty());

        // Leaving clears the state.
        s.disconnect("a").await.unwrap();
        s.handle("a", join("r", "Ana")).await.unwrap();
        let out = s.handle("d", join("r", "Dee")).await.unwrap();
        assert!(matches!(&out[0].msg, ServerMsg::Welcome { muted, .. } if muted.is_empty()));
    }

    #[tokio::test]
    async fn with_mute_others_off_people_mute_only_themselves() {
        let s = Signaling::new(
            MemoryStore::default(),
            Config {
                mute_others: MuteOthers::Nobody,
                ..Config::default()
            },
        );
        let out = s.handle("a", join("r", "Ana")).await.unwrap();
        assert!(matches!(
            &out[0].msg,
            ServerMsg::Welcome {
                mute_others: false,
                ..
            }
        ));
        s.handle("b", join("r", "Bea")).await.unwrap();
        assert!(s.handle("a", mute("b", true)).await.unwrap().is_empty());
        let out = s.handle("a", mute("a", true)).await.unwrap();
        assert_eq!(muted_to(&out, "a", true), ["a", "b"]);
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
