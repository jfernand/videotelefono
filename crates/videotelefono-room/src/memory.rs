use std::{collections::HashMap, sync::Mutex};

use videotelefono_protocol::{PeerInfo, RoomId};

use crate::{JoinOutcome, Left, RoomStore, StoreError};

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
}
