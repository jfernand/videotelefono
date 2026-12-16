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
}
