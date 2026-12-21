use std::{collections::HashMap, sync::Mutex};

use videotelefono_protocol::{PeerInfo, RoomId};

use crate::{JoinOutcome, Left, Member, Ring, RingStart, RoomStore, StoreError};

/// Room state in process memory. Correct only when every connection is
/// handled by this one process.
#[derive(Debug, Default)]
pub struct MemoryStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    /// Members of each room, in join order.
    rooms: HashMap<RoomId, Vec<PeerInfo>>,
    peer_rooms: HashMap<String, RoomId>,
    places: HashMap<String, String>,
    muted: std::collections::HashSet<String>,
    /// Each caller's latest ring, by (room, caller): the ring, when it
    /// started, and whether it is still open.
    rings: HashMap<(RoomId, String), (Ring, u64, bool)>,
}

impl RoomStore for MemoryStore {
    async fn join(
        &self,
        room: &str,
        peer: &str,
        name: &str,
        max_peers: usize,
    ) -> Result<JoinOutcome, StoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.peer_rooms.contains_key(peer) {
            return Ok(JoinOutcome::AlreadyJoined);
        }
        let members = inner.rooms.entry(room.to_owned()).or_default();
        if members.len() >= max_peers {
            return Ok(JoinOutcome::Full);
        }
        let others = members.clone();
        members.push(PeerInfo {
            id: peer.to_owned(),
            name: name.to_owned(),
        });
        inner.peer_rooms.insert(peer.to_owned(), room.to_owned());
        Ok(JoinOutcome::Joined { others })
    }

    async fn leave(&self, peer: &str) -> Result<Option<Left>, StoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(room) = inner.peer_rooms.remove(peer) else {
            return Ok(None);
        };
        inner.places.remove(peer);
        inner.muted.remove(peer);
        let members = inner.rooms.entry(room.clone()).or_default();
        members.retain(|m| m.id != peer);
        let remaining = members.iter().map(|m| m.id.clone()).collect();
        if members.is_empty() {
            inner.rooms.remove(&room);
        }
        Ok(Some(Left { room, remaining }))
    }

    async fn room_of(&self, peer: &str) -> Result<Option<RoomId>, StoreError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(inner.peer_rooms.get(peer).cloned())
    }

    async fn set_place(&self, peer: &str, place: &str) -> Result<Option<RoomId>, StoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(room) = inner.peer_rooms.get(peer).cloned() else {
            return Ok(None);
        };
        inner.places.insert(peer.to_owned(), place.to_owned());
        Ok(Some(room))
    }

    async fn set_muted(&self, peer: &str, muted: bool) -> Result<Option<RoomId>, StoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(room) = inner.peer_rooms.get(peer).cloned() else {
            return Ok(None);
        };
        if muted {
            inner.muted.insert(peer.to_owned());
        } else {
            inner.muted.remove(peer);
        }
        Ok(Some(room))
    }

    async fn members(&self, room: &str) -> Result<Vec<Member>, StoreError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let members = inner.rooms.get(room).map(Vec::as_slice).unwrap_or_default();
        Ok(members
            .iter()
            .map(|m| Member {
                id: m.id.clone(),
                name: m.name.clone(),
                place: inner.places.get(&m.id).cloned().unwrap_or_default(),
                muted: inner.muted.contains(&m.id),
            })
            .collect())
    }

    async fn start_ring(
        &self,
        ring: &Ring,
        now: u64,
        min_gap: u64,
    ) -> Result<RingStart, StoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = (ring.room.clone(), ring.from.clone());
        if let Some((last, started, open)) = inner.rings.get(&key) {
            if *open && last.deadline > now {
                return Ok(RingStart::Busy);
            }
            if now < started + min_gap {
                return Ok(RingStart::TooSoon);
            }
        }
        inner.rings.insert(key, (ring.clone(), now, true));
        Ok(RingStart::Started)
    }

    async fn end_ring(
        &self,
        room: &str,
        from: &str,
        id: &str,
        callee: Option<&str>,
        now: u64,
    ) -> Result<Option<Ring>, StoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some((ring, _, open)) = inner.rings.get_mut(&(room.to_owned(), from.to_owned())) else {
            return Ok(None);
        };
        let matches = ring.id == id && callee.is_none_or(|c| c == ring.to);
        if !*open || !matches || ring.deadline <= now {
            return Ok(None);
        }
        *open = false;
        Ok(Some(ring.clone()))
    }
}
