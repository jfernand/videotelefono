use std::{
    collections::HashMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aws_sdk_dynamodb::{
    Client,
    error::SdkError,
    operation::transact_write_items::TransactWriteItemsError,
    types::{
        AttributeValue, Delete, Put, ReturnValue, ReturnValuesOnConditionCheckFailure,
        TransactWriteItem, Update,
    },
};
use videotelefono_protocol::{PeerInfo, RoomId};

use crate::{JoinOutcome, Left, Member, Ring, RingStart, RoomStore, StoreError};

const META: &str = "#meta";
const PEER: &str = "#peer";
/// Clients ping every minute; five missed pings and a member is stale.
const DEFAULT_TTL: Duration = Duration::from_secs(5 * 60);
const ATTEMPTS: usize = 8;

type Item = HashMap<String, AttributeValue>;
type TransactError = Box<SdkError<TransactWriteItemsError>>;

/// Room state in a DynamoDB table, for deployments where several stateless
/// handlers (e.g. Lambda behind an API Gateway WebSocket API) share rooms.
///
/// Table: partition key `pk` (String), sort key `sk` (String). Items:
///
/// | pk | sk | attributes |
/// |---|---|---|
/// | `room#<room>` | `#meta` | `v`: version, `expires` |
/// | `room#<room>` | `peer#<peer>` | `name`, `expires`, `where` (presence), `muted` |
/// | `peer#<peer>` | `#peer` | `room`, `expires` |
/// | `ring#<room>` | `from#<caller>` | `id`, `to`, `callRoom`, `deadline`, `started`, `open`, `expires` |
///
/// Every join and leave bumps the room's version, and a join commits only
/// if the version is still the one it read. So the capacity check holds
/// under concurrent joins, and a newcomer is never told about a member who
/// left in the meantime.
///
/// Members whose `expires` has passed are ignored, so a connection that
/// vanished without a disconnect frees its seat after the TTL. Live
/// connections stay members by pinging ([`RoomStore::touch`]). Enable
/// DynamoDB TTL on `expires` to have the stale items deleted.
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

fn ring_pk(room: &str) -> String {
    format!("ring#{room}")
}

fn caller_sk(from: &str) -> String {
    format!("from#{from}")
}

/// Kept a minute past its deadline, for the gap between rings.
const RING_KEEP_SECS: u64 = 60;

fn ring_of(item: &Item, room: &str, from: &str) -> Option<Ring> {
    Some(Ring {
        id: text(item, "id")?.to_owned(),
        room: room.to_owned(),
        from: from.to_owned(),
        to: text(item, "to")?.to_owned(),
        call_room: text(item, "callRoom").map(str::to_owned),
        deadline: number(item, "deadline")?,
    })
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn number(item: &Item, attribute: &str) -> Option<u64> {
    item.get(attribute)?.as_n().ok()?.parse().ok()
}

fn text<'a>(item: &'a Item, attribute: &str) -> Option<&'a str> {
    item.get(attribute)?.as_s().ok().map(String::as_str)
}

fn put(put: Put) -> TransactWriteItem {
    TransactWriteItem::builder().put(put).build()
}

fn update(update: Update) -> TransactWriteItem {
    TransactWriteItem::builder().update(update).build()
}

fn delete(delete: Delete) -> TransactWriteItem {
    TransactWriteItem::builder().delete(delete).build()
}

/// Why each item of a cancelled transaction failed, in request order.
/// `None` if the error is not a cancellation.
fn cancellation_codes(err: &TransactError) -> Option<Vec<&str>> {
    match err.as_service_error()? {
        TransactWriteItemsError::TransactionCanceledException(cancel) => Some(
            cancel
                .cancellation_reasons()
                .iter()
                .map(|reason| reason.code().unwrap_or("None"))
                .collect(),
        ),
        _ => None,
    }
}

/// Lost a race with another writer; reading again and retrying can succeed.
fn is_contention(code: &str) -> bool {
    matches!(code, "ConditionalCheckFailed" | "TransactionConflict")
}

/// A consistent read of one room.
struct RoomSnapshot {
    version: Option<u64>,
    /// Unexpired members.
    members: Vec<Member>,
}

impl RoomSnapshot {
    fn read(items: Vec<Item>, now: u64) -> Self {
        let mut snapshot = Self {
            version: None,
            members: Vec::new(),
        };
        for item in &items {
            match text(item, "sk") {
                Some(META) => snapshot.version = number(item, "v"),
                Some(sk) => snapshot.members.extend(member(item, sk, now)),
                None => {}
            }
        }
        snapshot
    }
}

fn member(item: &Item, sk: &str, now: u64) -> Option<Member> {
    let id = sk.strip_prefix("peer#")?;
    if number(item, "expires").is_some_and(|expires| expires <= now) {
        return None;
    }
    Some(Member {
        id: id.to_owned(),
        name: text(item, "name").unwrap_or_default().to_owned(),
        place: text(item, "where").unwrap_or_default().to_owned(),
        muted: matches!(item.get("muted"), Some(AttributeValue::Bool(true))),
    })
}

enum Attempt<T> {
    Done(T),
    Retry,
}

impl DynamoStore {
    pub fn new(client: Client, table: impl Into<String>) -> Self {
        Self {
            client,
            table: table.into(),
            ttl: DEFAULT_TTL,
        }
    }

    /// How long a member stays in its room without pinging (default 5
    /// minutes). Must comfortably exceed the clients' ping interval.
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    fn expires(&self) -> AttributeValue {
        n(unix_now() + self.ttl.as_secs())
    }

    async fn snapshot(&self, room: &str) -> Result<RoomSnapshot, StoreError> {
        let items = self
            .client
            .query()
            .table_name(&self.table)
            .key_condition_expression("pk = :pk")
            .expression_attribute_values(":pk", s(room_pk(room)))
            .consistent_read(true)
            .into_paginator()
            .items()
            .send()
            .collect::<Result<Vec<Item>, _>>()
            .await
            .map_err(StoreError::new)?;
        Ok(RoomSnapshot::read(items, unix_now()))
    }

    async fn transact(&self, items: Vec<TransactWriteItem>) -> Result<(), TransactError> {
        let sent = self
            .client
            .transact_write_items()
            .set_transact_items(Some(items))
            .send()
            .await;
        sent.map(drop).map_err(Box::new)
    }

    /// Sets the room's version to `seen + 1`, only if it is still `seen`.
    fn bump_if_unchanged(&self, room: &str, seen: Option<u64>) -> Result<Update, StoreError> {
        let update = Update::builder()
            .table_name(&self.table)
            .key("pk", s(room_pk(room)))
            .key("sk", s(META))
            .update_expression("SET #v = :next, #e = :expires")
            .expression_attribute_names("#v", "v")
            .expression_attribute_names("#e", "expires")
            .expression_attribute_values(":next", n(seen.unwrap_or(0) + 1))
            .expression_attribute_values(":expires", self.expires());
        let update = match seen {
            Some(version) => update
                .condition_expression("#v = :seen")
                .expression_attribute_values(":seen", n(version)),
            None => update.condition_expression("attribute_not_exists(pk)"),
        };
        update.build().map_err(StoreError::new)
    }

    /// Bumps the room's version whatever it is, invalidating joins in flight.
    fn bump(&self, room: &str) -> Result<Update, StoreError> {
        Update::builder()
            .table_name(&self.table)
            .key("pk", s(room_pk(room)))
            .key("sk", s(META))
            .update_expression("ADD #v :one SET #e = :expires")
            .expression_attribute_names("#v", "v")
            .expression_attribute_names("#e", "expires")
            .expression_attribute_values(":one", n(1))
            .expression_attribute_values(":expires", self.expires())
            .build()
            .map_err(StoreError::new)
    }

    fn put_peer(&self, room: &str, peer: &str) -> Result<Put, StoreError> {
        Put::builder()
            .table_name(&self.table)
            .item("pk", s(peer_pk(peer)))
            .item("sk", s(PEER))
            .item("room", s(room))
            .item("expires", self.expires())
            .condition_expression("attribute_not_exists(pk)")
            .build()
            .map_err(StoreError::new)
    }

    fn put_member(&self, room: &str, peer: &str, name: &str) -> Result<Put, StoreError> {
        Put::builder()
            .table_name(&self.table)
            .item("pk", s(room_pk(room)))
            .item("sk", s(member_sk(peer)))
            .item("name", s(name))
            .item("expires", self.expires())
            .build()
            .map_err(StoreError::new)
    }

    fn delete_item(&self, pk: String, sk: String, must_exist: bool) -> Result<Delete, StoreError> {
        let delete = Delete::builder()
            .table_name(&self.table)
            .key("pk", s(pk))
            .key("sk", s(sk));
        let delete = if must_exist {
            delete.condition_expression("attribute_exists(pk)")
        } else {
            delete
        };
        delete.build().map_err(StoreError::new)
    }

    /// Extends an item's life, only if it still exists.
    fn refresh(&self, pk: String, sk: String) -> Result<Update, StoreError> {
        Update::builder()
            .table_name(&self.table)
            .key("pk", s(pk))
            .key("sk", s(sk))
            .update_expression("SET #e = :expires")
            .condition_expression("attribute_exists(pk)")
            .expression_attribute_names("#e", "expires")
            .expression_attribute_values(":expires", self.expires())
            .build()
            .map_err(StoreError::new)
    }

    async fn try_join(
        &self,
        room: &str,
        peer: &str,
        name: &str,
        max_peers: usize,
    ) -> Result<Attempt<JoinOutcome>, StoreError> {
        let RoomSnapshot { version, members } = self.snapshot(room).await?;
        if members.iter().any(|m| m.id == peer) {
            return Ok(Attempt::Done(JoinOutcome::AlreadyJoined));
        }
        if members.len() >= max_peers {
            return Ok(Attempt::Done(JoinOutcome::Full));
        }
        let items = vec![
            update(self.bump_if_unchanged(room, version)?),
            put(self.put_peer(room, peer)?),
            put(self.put_member(room, peer, name)?),
        ];
        let Err(err) = self.transact(items).await else {
            let others = members
                .into_iter()
                .map(|m| PeerInfo {
                    id: m.id,
                    name: m.name,
                })
                .collect();
            return Ok(Attempt::Done(JoinOutcome::Joined { others }));
        };
        match cancellation_codes(&err).as_deref() {
            // The peer item already exists: this connection is in a room.
            Some([_, "ConditionalCheckFailed", ..]) => {
                Ok(Attempt::Done(JoinOutcome::AlreadyJoined))
            }
            Some([meta, ..]) if is_contention(meta) => Ok(Attempt::Retry),
            _ => Err(StoreError::new(err)),
        }
    }

    async fn try_leave(&self, room: &str, peer: &str) -> Result<Attempt<bool>, StoreError> {
        let items = vec![
            delete(self.delete_item(peer_pk(peer), PEER.to_owned(), true)?),
            delete(self.delete_item(room_pk(room), member_sk(peer), false)?),
            update(self.bump(room)?),
        ];
        let Err(err) = self.transact(items).await else {
            return Ok(Attempt::Done(true));
        };
        match cancellation_codes(&err).as_deref() {
            // A concurrent disconnect already removed this peer.
            Some(["ConditionalCheckFailed", ..]) => Ok(Attempt::Done(false)),
            Some(codes) if codes.iter().any(|code| is_contention(code)) => Ok(Attempt::Retry),
            _ => Err(StoreError::new(err)),
        }
    }

    /// Sets one attribute of `peer`'s member item. Returns its room, or
    /// `None` if it is not (or no longer) a member.
    async fn set_member_attribute(
        &self,
        peer: &str,
        attribute: &str,
        value: AttributeValue,
    ) -> Result<Option<RoomId>, StoreError> {
        let Some(room) = self.room_of(peer).await? else {
            return Ok(None);
        };
        let sent = self
            .client
            .update_item()
            .table_name(&self.table)
            .key("pk", s(room_pk(&room)))
            .key("sk", s(member_sk(peer)))
            .update_expression("SET #a = :v")
            .condition_expression("attribute_exists(pk)")
            .expression_attribute_names("#a", attribute)
            .expression_attribute_values(":v", value)
            .send()
            .await;
        match sent {
            Ok(_) => Ok(Some(room)),
            // Left in the meantime.
            Err(err)
                if err
                    .as_service_error()
                    .is_some_and(|e| e.is_conditional_check_failed_exception()) =>
            {
                Ok(None)
            }
            Err(err) => Err(StoreError::new(err)),
        }
    }

    async fn remaining(&self, room: &str) -> Result<Vec<String>, StoreError> {
        let members = self.snapshot(room).await?.members;
        Ok(members.into_iter().map(|m| m.id).collect())
    }
}

fn contended(what: &str) -> StoreError {
    StoreError::new(format!("{what}: still contended after {ATTEMPTS} attempts"))
}

impl RoomStore for DynamoStore {
    async fn join(
        &self,
        room: &str,
        peer: &str,
        name: &str,
        max_peers: usize,
    ) -> Result<JoinOutcome, StoreError> {
        for _ in 0..ATTEMPTS {
            if let Attempt::Done(outcome) = self.try_join(room, peer, name, max_peers).await? {
                return Ok(outcome);
            }
        }
        Err(contended("join"))
    }

    async fn leave(&self, peer: &str) -> Result<Option<Left>, StoreError> {
        let Some(room) = self.room_of(peer).await? else {
            return Ok(None);
        };
        for _ in 0..ATTEMPTS {
            match self.try_leave(&room, peer).await? {
                Attempt::Done(false) => return Ok(None),
                Attempt::Done(true) => {
                    let remaining = self.remaining(&room).await?;
                    return Ok(Some(Left { room, remaining }));
                }
                Attempt::Retry => {}
            }
        }
        Err(contended("leave"))
    }

    async fn room_of(&self, peer: &str) -> Result<Option<RoomId>, StoreError> {
        let found = self
            .client
            .get_item()
            .table_name(&self.table)
            .key("pk", s(peer_pk(peer)))
            .key("sk", s(PEER))
            .consistent_read(true)
            .send()
            .await
            .map_err(StoreError::new)?;
        Ok(found
            .item()
            .and_then(|item| text(item, "room"))
            .map(str::to_owned))
    }

    async fn touch(&self, peer: &str) -> Result<(), StoreError> {
        let Some(room) = self.room_of(peer).await? else {
            return Ok(());
        };
        let items = vec![
            update(self.refresh(peer_pk(peer), PEER.to_owned())?),
            update(self.refresh(room_pk(&room), member_sk(peer))?),
            update(self.refresh(room_pk(&room), META.to_owned())?),
        ];
        match self.transact(items).await {
            Ok(()) => Ok(()),
            // Left or mid-change: the next ping will do.
            Err(err) if cancellation_codes(&err).is_some() => Ok(()),
            Err(err) => Err(StoreError::new(err)),
        }
    }

    async fn set_place(&self, peer: &str, place: &str) -> Result<Option<RoomId>, StoreError> {
        self.set_member_attribute(peer, "where", s(place)).await
    }

    async fn set_muted(&self, peer: &str, muted: bool) -> Result<Option<RoomId>, StoreError> {
        self.set_member_attribute(peer, "muted", AttributeValue::Bool(muted))
            .await
    }

    async fn members(&self, room: &str) -> Result<Vec<Member>, StoreError> {
        Ok(self.snapshot(room).await?.members)
    }

    async fn start_ring(
        &self,
        ring: &Ring,
        now: u64,
        min_gap: u64,
    ) -> Result<RingStart, StoreError> {
        let mut put = self
            .client
            .put_item()
            .table_name(&self.table)
            .item("pk", s(ring_pk(&ring.room)))
            .item("sk", s(caller_sk(&ring.from)))
            .item("id", s(&ring.id))
            .item("to", s(&ring.to))
            .item("deadline", n(ring.deadline))
            .item("started", n(now))
            .item("open", AttributeValue::Bool(true))
            .item("expires", n(ring.deadline + RING_KEEP_SECS))
            .condition_expression(
                "attribute_not_exists(pk) OR \
                 ((#open = :false OR #deadline <= :now) AND #started <= :gap_ago)",
            )
            .expression_attribute_names("#open", "open")
            .expression_attribute_names("#deadline", "deadline")
            .expression_attribute_names("#started", "started")
            .expression_attribute_values(":false", AttributeValue::Bool(false))
            .expression_attribute_values(":now", n(now))
            .expression_attribute_values(":gap_ago", n(now.saturating_sub(min_gap)))
            .return_values_on_condition_check_failure(ReturnValuesOnConditionCheckFailure::AllOld);
        if let Some(room) = &ring.call_room {
            put = put.item("callRoom", s(room));
        }
        let err = match put.send().await {
            Ok(_) => return Ok(RingStart::Started),
            Err(err) => err,
        };
        let Some(old) = err.as_service_error().and_then(|e| {
            match e {
            aws_sdk_dynamodb::operation::put_item::PutItemError::ConditionalCheckFailedException(
                failed,
            ) => failed.item(),
            _ => None,
        }
        }) else {
            return Err(StoreError::new(err));
        };
        let open = matches!(old.get("open"), Some(AttributeValue::Bool(true)));
        let ringing = open && number(old, "deadline").is_some_and(|d| d > now);
        Ok(if ringing {
            RingStart::Busy
        } else {
            RingStart::TooSoon
        })
    }

    async fn end_ring(
        &self,
        room: &str,
        from: &str,
        id: &str,
        callee: Option<&str>,
        now: u64,
    ) -> Result<Option<Ring>, StoreError> {
        let mut condition = "#open = :true AND #id = :id AND #deadline > :now".to_owned();
        let mut update = self
            .client
            .update_item()
            .table_name(&self.table)
            .key("pk", s(ring_pk(room)))
            .key("sk", s(caller_sk(from)))
            .update_expression("SET #open = :false")
            .expression_attribute_names("#open", "open")
            .expression_attribute_names("#id", "id")
            .expression_attribute_names("#deadline", "deadline")
            .expression_attribute_values(":true", AttributeValue::Bool(true))
            .expression_attribute_values(":false", AttributeValue::Bool(false))
            .expression_attribute_values(":id", s(id))
            .expression_attribute_values(":now", n(now))
            .return_values(ReturnValue::AllNew);
        if let Some(callee) = callee {
            condition.push_str(" AND #to = :to");
            update = update
                .expression_attribute_names("#to", "to")
                .expression_attribute_values(":to", s(callee));
        }
        match update.condition_expression(condition).send().await {
            Ok(out) => Ok(out.attributes().and_then(|item| ring_of(item, room, from))),
            Err(err)
                if err
                    .as_service_error()
                    .is_some_and(|e| e.is_conditional_check_failed_exception()) =>
            {
                Ok(None)
            }
            Err(err) => Err(StoreError::new(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(pairs: &[(&str, AttributeValue)]) -> Item {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    }

    #[test]
    fn snapshot_reads_version_and_skips_expired_members() {
        let items = vec![
            item(&[("sk", s(META)), ("v", n(7))]),
            item(&[
                ("sk", s("peer#live")),
                ("name", s("Ana")),
                ("where", s("/plan")),
                ("muted", AttributeValue::Bool(true)),
                ("expires", n(101)),
            ]),
            item(&[
                ("sk", s("peer#edge")),
                ("name", s("Edge")),
                ("expires", n(100)),
            ]),
            item(&[("sk", s("peer#old")), ("name", s("Old")), ("expires", n(5))]),
            item(&[("sk", s("peer#eternal"))]),
            item(&[("sk", s("other"))]),
        ];
        let snapshot = RoomSnapshot::read(items, 100);
        assert_eq!(snapshot.version, Some(7));
        let ana = Member {
            id: "live".into(),
            name: "Ana".into(),
            place: "/plan".into(),
            muted: true,
        };
        let eternal = Member {
            id: "eternal".into(),
            name: String::new(),
            place: String::new(),
            muted: false,
        };
        assert_eq!(snapshot.members, vec![ana, eternal]);
        assert_eq!(RoomSnapshot::read(Vec::new(), 100).version, None);
    }

    #[test]
    fn keys_and_contention_codes() {
        assert_eq!(room_pk("a/b"), "room#a/b");
        assert_eq!(member_sk("c1"), "peer#c1");
        assert_eq!(peer_pk("c1"), "peer#c1");
        assert!(is_contention("ConditionalCheckFailed"));
        assert!(is_contention("TransactionConflict"));
        assert!(!is_contention("ThrottlingError"));
        assert!(!is_contention("None"));
    }
}
