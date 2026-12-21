use std::future::Future;

use videotelefono_protocol::{PeerId, PeerInfo, RoomId};

use crate::StoreError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinOutcome {
    /// The peer is now a member; `others` were already in the room.
    Joined { others: Vec<PeerInfo> },
    /// The room already has `max_peers` members.
    Full,
    /// This peer id is already a member of some room.
    AlreadyJoined,
}

/// Result of a successful [`RoomStore::leave`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    pub room: RoomId,
    /// Members still in the room, to be told about the departure.
    pub remaining: Vec<PeerId>,
}

/// A room member with its presence location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: PeerId,
    pub name: String,
    /// Set by [`RoomStore::set_place`]; empty until then.
    pub place: String,
    /// Microphone muted for the room ([`RoomStore::set_muted`]).
    pub muted: bool,
}

/// A ring from one person to another in a presence space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ring {
    pub id: String,
    /// The presence room both people are in.
    pub room: RoomId,
    pub from: String,
    pub to: String,
    /// The call room the callee is invited to, if any.
    pub call_room: Option<RoomId>,
    /// Unix seconds after which it is no longer ringing.
    pub deadline: u64,
}

/// Result of [`RoomStore::start_ring`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingStart {
    Started,
    /// The caller has a ring that is still ringing.
    Busy,
    /// The caller's previous ring started less than the minimum gap ago.
    TooSoon,
}

/// Room membership storage. Implementations must make `join` atomic with
/// respect to the capacity check.
pub trait RoomStore: Send + Sync {
    fn join(
        &self,
        room: &str,
        peer: &str,
        name: &str,
        max_peers: usize,
    ) -> impl Future<Output = Result<JoinOutcome, StoreError>> + Send;

    /// Removes `peer` from its room. `None` if it was not a member.
    fn leave(&self, peer: &str) -> impl Future<Output = Result<Option<Left>, StoreError>> + Send;

    /// The room `peer` belongs to, if any.
    fn room_of(
        &self,
        peer: &str,
    ) -> impl Future<Output = Result<Option<RoomId>, StoreError>> + Send;

    /// Records that `peer` is still connected (it sent a keepalive). Stores
    /// that expire silent members must extend its membership here.
    fn touch(&self, _peer: &str) -> impl Future<Output = Result<(), StoreError>> + Send {
        async { Ok(()) }
    }

    /// Records where `peer` is (presence). Returns its room, or `None` if it
    /// is not a member.
    fn set_place(
        &self,
        peer: &str,
        place: &str,
    ) -> impl Future<Output = Result<Option<RoomId>, StoreError>> + Send;

    /// Records `ring` as its caller's one ring, unless the caller's previous
    /// ring is still ringing at `now` or started less than `min_gap` seconds
    /// before `now` (unix seconds).
    fn start_ring(
        &self,
        ring: &Ring,
        now: u64,
        min_gap: u64,
    ) -> impl Future<Output = Result<RingStart, StoreError>> + Send;

    /// Stops ring `id` by `from` in `room` and returns it, if it is still
    /// ringing at `now` and, when `callee` is given, addressed to them.
    /// `None` otherwise; only one caller of this wins.
    fn end_ring(
        &self,
        room: &str,
        from: &str,
        id: &str,
        callee: Option<&str>,
        now: u64,
    ) -> impl Future<Output = Result<Option<Ring>, StoreError>> + Send;

    /// Records whether `peer`'s microphone is muted. Returns its room, or
    /// `None` if it is not a member.
    fn set_muted(
        &self,
        peer: &str,
        muted: bool,
    ) -> impl Future<Output = Result<Option<RoomId>, StoreError>> + Send;

    /// The current members of `room`, with their places.
    fn members(&self, room: &str) -> impl Future<Output = Result<Vec<Member>, StoreError>> + Send;
}
