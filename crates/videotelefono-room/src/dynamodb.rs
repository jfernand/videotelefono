use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_dynamodb::{
    Client,
    operation::transact_write_items::TransactWriteItemsError,
    types::{AttributeValue, Delete, Put, TransactWriteItem, Update},
};
use videotelefono_protocol::{PeerInfo, RoomId};

use crate::{JoinOutcome, Left, RoomStore, StoreError};

const META: &str = "#meta";
const PEER: &str = "#peer";
const DEFAULT_TTL: Duration = Duration::from_secs(12 * 3600);
const JOIN_ATTEMPTS: usize = 8;

/// Room state in a DynamoDB table, for deployments where several stateless
/// handlers (e.g. Lambda behind an API Gateway WebSocket API) share rooms.
///
/// Table: partition key `pk` (String), sort key `sk` (String). Items:
///
/// | pk | sk | attributes |
/// |---|---|---|
/// | `room#<room>` | `#meta` | `v`: version, bumped on every join |
/// | `room#<room>` | `peer#<peer>` | `name`, `expires` |
/// | `peer#<peer>` | `#peer` | `room`, `expires` |
///
/// Joins read the room and write conditionally on its version, so the
/// capacity check holds under concurrent joins. Enable DynamoDB TTL on the
/// `expires` attribute so members of crashed connections that never
/// disconnected eventually disappear.
#[derive(Debug, Clone)]
pub struct DynamoStore {
    client: Client,
    table: String,
    ttl: Duration,
}

fn s(value: impl Into<String>) -> AttributeValue {
    AttributeValue::S(value.into())
}

fn n(value: u64) -> AttributeValue {
    AttributeValue::N(value.to_string())
}

fn room_pk(room: &str) -> String {
    format!("room#{room}")
}

fn member_sk(peer: &str) -> String {
    format!("peer#{peer}")
}

fn peer_pk(peer: &str) -> String {
    format!("peer#{peer}")
}

struct RoomSnapshot {
    version: Option<u64>,
    members: Vec<PeerInfo>,
}

impl DynamoStore {
    pub fn new(client: Client, table: impl Into<String>) -> Self {
        Self {
            client,
            table: table.into(),
            ttl: DEFAULT_TTL,
        }
    }

    /// How long membership items live if their connection never
    /// disconnects cleanly (default 12 hours).
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    fn expires(&self) -> AttributeValue {
        let at = SystemTime::now() + self.ttl;
        n(at.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0))
    }

    async fn snapshot(&self, room: &str) -> Result<RoomSnapshot, StoreError> {
        let mut snapshot = RoomSnapshot {
            version: None,
            members: Vec::new(),
        };
        let mut pages = self
            .client
            .query()
            .table_name(&self.table)
            .key_condition_expression("pk = :pk")
            .expression_attribute_values(":pk", s(room_pk(room)))
            .consistent_read(true)
            .into_paginator()
            .items()
            .send();
        while let Some(item) = pages.next().await {
            let item = item.map_err(StoreError::new)?;
            let sk = item.get("sk").and_then(|v| v.as_s().ok());
            match sk.map(String::as_str) {
                Some(META) => {
                    snapshot.version = item
                        .get("v")
                        .and_then(|v| v.as_n().ok())
                        .and_then(|v| v.parse().ok());
                }
                Some(sk) => {
                    if let Some(id) = sk.strip_prefix("peer#") {
                        let name = item
                            .get("name")
                            .and_then(|v| v.as_s().ok())
                            .cloned()
                            .unwrap_or_default();
                        snapshot.members.push(PeerInfo {
                            id: id.to_owned(),
                            name,
                        });
                    }
                }
                None => {}
            }
        }
        Ok(snapshot)
    }
}

impl RoomStore for DynamoStore {
    async fn join(
        &self,
        room: &str,
        peer: &str,
        name: &str,
        max_peers: usize,
    ) -> Result<JoinOutcome, StoreError> {
        for _ in 0..JOIN_ATTEMPTS {
            let RoomSnapshot { version, members } = self.snapshot(room).await?;
            if members.iter().any(|m| m.id == peer) {
                return Ok(JoinOutcome::AlreadyJoined);
            }
            if members.len() >= max_peers {
                return Ok(JoinOutcome::Full);
            }

            let mut bump = Update::builder()
                .table_name(&self.table)
                .key("pk", s(room_pk(room)))
                .key("sk", s(META))
                .update_expression("SET #v = :next")
                .expression_attribute_names("#v", "v")
                .expression_attribute_values(":next", n(version.unwrap_or(0) + 1));
            bump = match version {
                Some(v) => bump
                    .condition_expression("#v = :seen")
                    .expression_attribute_values(":seen", n(v)),
                None => bump.condition_expression("attribute_not_exists(pk)"),
            };
            let peer_item = Put::builder()
                .table_name(&self.table)
                .item("pk", s(peer_pk(peer)))
                .item("sk", s(PEER))
                .item("room", s(room))
                .item("expires", self.expires())
                .condition_expression("attribute_not_exists(pk)");
            let member_item = Put::builder()
                .table_name(&self.table)
                .item("pk", s(room_pk(room)))
                .item("sk", s(member_sk(peer)))
                .item("name", s(name))
                .item("expires", self.expires());

            let result = self
                .client
                .transact_write_items()
                .transact_items(
                    TransactWriteItem::builder()
                        .update(bump.build().map_err(StoreError::new)?)
                        .build(),
                )
                .transact_items(
                    TransactWriteItem::builder()
                        .put(peer_item.build().map_err(StoreError::new)?)
                        .build(),
                )
                .transact_items(
                    TransactWriteItem::builder()
                        .put(member_item.build().map_err(StoreError::new)?)
                        .build(),
                )
                .send()
                .await;

            match result {
                Ok(_) => return Ok(JoinOutcome::Joined { others: members }),
                Err(err) => match err.into_service_error() {
                    TransactWriteItemsError::TransactionCanceledException(cancel) => {
                        let failed = |i: usize| {
                            cancel
                                .cancellation_reasons()
                                .get(i)
                                .and_then(|r| r.code())
                                .is_some_and(|code| code == "ConditionalCheckFailed")
                        };
                        if failed(1) {
                            return Ok(JoinOutcome::AlreadyJoined);
                        }
                        // Lost a race with another join or leave (version
                        // changed) or a transaction conflict: re-read, retry.
                        continue;
                    }
                    other => return Err(StoreError::new(other)),
                },
            }
        }
        Err(StoreError::new(format!(
            "room {room}: too much contention after {JOIN_ATTEMPTS} attempts"
        )))
    }

    async fn leave(&self, peer: &str) -> Result<Option<Left>, StoreError> {
        let Some(room) = self.room_of(peer).await? else {
            return Ok(None);
        };
        let remove_peer = Delete::builder()
            .table_name(&self.table)
            .key("pk", s(peer_pk(peer)))
            .key("sk", s(PEER))
            .condition_expression("attribute_exists(pk)");
        let remove_member = Delete::builder()
            .table_name(&self.table)
            .key("pk", s(room_pk(&room)))
            .key("sk", s(member_sk(peer)));
        let result = self
            .client
            .transact_write_items()
            .transact_items(
                TransactWriteItem::builder()
                    .delete(remove_peer.build().map_err(StoreError::new)?)
                    .build(),
            )
            .transact_items(
                TransactWriteItem::builder()
                    .delete(remove_member.build().map_err(StoreError::new)?)
                    .build(),
            )
            .send()
            .await;
        if let Err(err) = result {
            return match err.into_service_error() {
                // Someone else (a concurrent disconnect) already removed it.
                TransactWriteItemsError::TransactionCanceledException(_) => Ok(None),
                other => Err(StoreError::new(other)),
            };
        }
        let remaining = self
            .snapshot(&room)
            .await?
            .members
            .into_iter()
            .map(|m| m.id)
            .collect();
        Ok(Some(Left { room, remaining }))
    }

    async fn room_of(&self, peer: &str) -> Result<Option<RoomId>, StoreError> {
        let item = self
            .client
            .get_item()
            .table_name(&self.table)
            .key("pk", s(peer_pk(peer)))
            .key("sk", s(PEER))
            .consistent_read(true)
            .send()
            .await
            .map_err(StoreError::new)?;
        Ok(item
            .item()
            .and_then(|item| item.get("room"))
            .and_then(|v| v.as_s().ok())
            .cloned())
    }
}
