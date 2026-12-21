//! Runs against a real DynamoDB endpoint, e.g. DynamoDB Local:
//!
//! ```sh
//! docker run --rm -p 8000:8000 amazon/dynamodb-local
//! VT_TEST_DYNAMODB_ENDPOINT=http://localhost:8000 \
//!     cargo test -p videotelefono-room --features dynamodb --test dynamodb -- --ignored
//! ```
//!
//! Ignored by default, because they need that endpoint.
//!
//! Races are forced rather than hoped for: [`interrupted`] gives a store
//! whose first commit waits while another operation runs to completion, so
//! each test pins down one interleaving exactly.
#![cfg(feature = "dynamodb")]

use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use aws_sdk_dynamodb::{
    Client,
    config::{
        BehaviorVersion, ConfigBag, Credentials, Intercept, Region,
        interceptors::BeforeSerializationInterceptorContextRef,
    },
    error::BoxError,
    operation::transact_write_items::TransactWriteItemsInput,
    types::{
        AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
        ScalarAttributeType,
    },
};
use videotelefono_room::{DynamoStore, JoinOutcome, Member, Ring, RingStart, RoomStore};

type Meanwhile = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Runs `meanwhile` to completion just before the client's first commit
/// (`TransactWriteItems`) is sent, after the store has read what it needs.
struct BeforeFirstCommit(Mutex<Option<Meanwhile>>);

impl fmt::Debug for BeforeFirstCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BeforeFirstCommit")
    }
}

impl Intercept for BeforeFirstCommit {
    fn name(&self) -> &'static str {
        "BeforeFirstCommit"
    }

    fn read_before_execution(
        &self,
        context: &BeforeSerializationInterceptorContextRef<'_>,
        _: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        if context
            .input()
            .downcast_ref::<TransactWriteItemsInput>()
            .is_none()
        {
            return Ok(());
        }
        let Some(meanwhile) = self.0.lock().unwrap().take() else {
            return Ok(());
        };
        // Hooks are synchronous: run the other operation on its own runtime.
        std::thread::spawn(move || tokio::runtime::Runtime::new().unwrap().block_on(meanwhile))
            .join()
            .map_err(|_| "the interleaved operation panicked".into())
    }
}

fn endpoint() -> String {
    std::env::var("VT_TEST_DYNAMODB_ENDPOINT").expect("VT_TEST_DYNAMODB_ENDPOINT not set")
}

fn client(interceptor: Option<BeforeFirstCommit>) -> Client {
    let mut config = aws_sdk_dynamodb::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("eu-west-1"))
        .credentials_provider(Credentials::for_tests())
        .endpoint_url(endpoint());
    if let Some(interceptor) = interceptor {
        config = config.interceptor(interceptor);
    }
    Client::from_conf(config.build())
}

/// A fresh table.
async fn table() -> String {
    let table = format!(
        "vt-test-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let key = |name: &str, kind| {
        KeySchemaElement::builder()
            .attribute_name(name)
            .key_type(kind)
            .build()
            .unwrap()
    };
    let attr = |name: &str| {
        AttributeDefinition::builder()
            .attribute_name(name)
            .attribute_type(ScalarAttributeType::S)
            .build()
            .unwrap()
    };
    client(None)
        .create_table()
        .table_name(&table)
        .key_schema(key("pk", KeyType::Hash))
        .key_schema(key("sk", KeyType::Range))
        .attribute_definitions(attr("pk"))
        .attribute_definitions(attr("sk"))
        .billing_mode(BillingMode::PayPerRequest)
        .send()
        .await
        .expect("create table");
    table
}

async fn store() -> DynamoStore {
    DynamoStore::new(client(None), table().await)
}

/// A store on `table` whose first commit waits until `meanwhile` is done.
fn interrupted(table: &str, meanwhile: impl Future<Output = ()> + Send + 'static) -> DynamoStore {
    let interceptor = BeforeFirstCommit(Mutex::new(Some(Box::pin(meanwhile))));
    DynamoStore::new(client(Some(interceptor)), table)
}

/// Records that the interleaved operation ran, so a test cannot pass by
/// never exercising its race.
fn witness() -> (Arc<Mutex<bool>>, impl Fn()) {
    let ran = Arc::new(Mutex::new(false));
    let mark = ran.clone();
    (ran, move || *mark.lock().unwrap() = true)
}

fn others(outcome: JoinOutcome) -> Vec<String> {
    match outcome {
        JoinOutcome::Joined { others } => others.into_iter().map(|p| p.id).collect(),
        other => panic!("expected Joined, got {other:?}"),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

async fn expires(table: &str, pk: &str, sk: &str) -> u64 {
    let item = client(None)
        .get_item()
        .table_name(table)
        .key("pk", AttributeValue::S(pk.into()))
        .key("sk", AttributeValue::S(sk.into()))
        .consistent_read(true)
        .send()
        .await
        .unwrap();
    item.item().unwrap()["expires"]
        .as_n()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn join_leave_and_capacity() {
    let store = store().await;
    assert!(others(store.join("r", "a", "Ana", 2).await.unwrap()).is_empty());
    assert_eq!(others(store.join("r", "b", "Bea", 2).await.unwrap()), ["a"]);
    assert_eq!(
        store.join("r", "c", "Cy", 2).await.unwrap(),
        JoinOutcome::Full
    );
    assert_eq!(
        store.join("other", "a", "Ana", 2).await.unwrap(),
        JoinOutcome::AlreadyJoined
    );
    assert_eq!(store.room_of("b").await.unwrap().as_deref(), Some("r"));
    assert_eq!(store.room_of("c").await.unwrap(), None);

    let left = store.leave("a").await.unwrap().unwrap();
    assert_eq!(
        (left.room.as_str(), left.remaining),
        ("r", vec!["b".to_owned()])
    );
    assert!(store.leave("a").await.unwrap().is_none());
    assert_eq!(store.room_of("a").await.unwrap(), None);

    // The freed seat can be taken.
    assert_eq!(others(store.join("r", "c", "Cy", 2).await.unwrap()), ["b"]);
}

#[tokio::test]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn places_are_kept_per_member_until_they_leave() {
    let store = store().await;
    store.join("presence:s", "a", "Ana", 9).await.unwrap();
    store.join("presence:s", "b", "Bea", 9).await.unwrap();
    assert_eq!(
        store.set_place("a", "/plan/T-12").await.unwrap().as_deref(),
        Some("presence:s")
    );
    assert_eq!(store.set_place("nobody", "/x").await.unwrap(), None);
    // A ping keeps the place.
    store.touch("a").await.unwrap();
    let member = |id: &str, name: &str, place: &str| Member {
        id: id.into(),
        name: name.into(),
        place: place.into(),
        muted: false,
    };
    assert_eq!(
        store.members("presence:s").await.unwrap(),
        vec![member("a", "Ana", "/plan/T-12"), member("b", "Bea", "")]
    );
    store.leave("a").await.unwrap();
    assert_eq!(store.set_place("a", "/y").await.unwrap(), None);
    assert_eq!(
        store.members("presence:s").await.unwrap(),
        vec![member("b", "Bea", "")]
    );
    assert!(store.members("empty").await.unwrap().is_empty());
}

#[tokio::test]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn rings_are_one_at_a_time_spaced_out_and_answered_once() {
    let store = store().await;
    let ring = Ring {
        id: "1".into(),
        room: "presence:s".into(),
        from: "ana".into(),
        to: "bea".into(),
        call_room: Some("operar".into()),
        deadline: 145,
    };
    let room = "presence:s";
    assert_eq!(
        store.start_ring(&ring, 100, 5).await.unwrap(),
        RingStart::Started
    );
    assert_eq!(
        store.start_ring(&ring, 144, 5).await.unwrap(),
        RingStart::Busy
    );
    assert_eq!(
        store
            .end_ring(room, "ana", "1", Some("bea"), 145)
            .await
            .unwrap(),
        None
    );

    let next = Ring {
        id: "2".into(),
        deadline: 190,
        call_room: None,
        ..ring.clone()
    };
    assert_eq!(
        store.start_ring(&next, 145, 5).await.unwrap(),
        RingStart::Started
    );
    assert_eq!(
        store.end_ring(room, "ana", "1", None, 150).await.unwrap(),
        None
    );
    assert_eq!(
        store
            .end_ring(room, "ana", "2", Some("cy"), 150)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .end_ring(room, "ana", "2", Some("bea"), 150)
            .await
            .unwrap(),
        Some(next.clone())
    );
    assert_eq!(
        store.end_ring(room, "ana", "2", None, 150).await.unwrap(),
        None
    );
    assert_eq!(
        store.start_ring(&ring, 149, 5).await.unwrap(),
        RingStart::TooSoon
    );
    assert_eq!(
        store.start_ring(&ring, 150, 5).await.unwrap(),
        RingStart::Started
    );
    assert_eq!(
        store.end_ring(room, "ana", "1", None, 150).await.unwrap(),
        Some(ring)
    );
}

#[tokio::test]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn concurrent_joins_respect_capacity() {
    let store = store().await;
    let store = Arc::new(store);
    let joins = (0..12).map(|i| {
        let store = store.clone();
        tokio::spawn(async move { store.join("busy", &format!("p{i:02}"), "x", 5).await })
    });
    let mut joined = 0;
    let mut full = 0;
    for join in joins {
        match join.await.unwrap() {
            Ok(JoinOutcome::Joined { .. }) => joined += 1,
            Ok(JoinOutcome::Full) => full += 1,
            // Heavy contention may exhaust retries; that is a refusal, not
            // an over-admission.
            Ok(JoinOutcome::AlreadyJoined) => panic!("unexpected AlreadyJoined"),
            Err(_) => {}
        }
    }
    assert_eq!(
        joined, 5,
        "exactly the capacity is admitted ({full} saw Full)"
    );
}

#[tokio::test]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn silent_members_lose_their_seat_and_pings_keep_it() {
    let store = store().await;
    // With no time to live, a member is stale as soon as it has joined.
    let fleeting = store.clone().with_ttl(std::time::Duration::ZERO);
    assert!(others(fleeting.join("r", "ghost", "Ghost", 1).await.unwrap()).is_empty());
    assert!(others(store.join("r", "a", "Ana", 1).await.unwrap()).is_empty());

    // A ping through a store with a real TTL makes the ghost count again.
    store.touch("ghost").await.unwrap();
    assert_eq!(
        store.join("r", "b", "Bea", 2).await.unwrap(),
        JoinOutcome::Full
    );
    store.touch("nobody").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn items_expire_five_minutes_after_the_last_write() {
    let table = table().await;
    let store = DynamoStore::new(client(None), &table);
    let before = unix_now();
    store.join("r", "a", "Ana", 5).await.unwrap();
    for (pk, sk) in [
        ("peer#a", "#peer"),
        ("room#r", "peer#a"),
        ("room#r", "#meta"),
    ] {
        let at = expires(&table, pk, sk).await;
        assert!(
            (before + 300..=unix_now() + 300).contains(&at),
            "{pk} {sk}: {at}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn a_join_overtaken_by_a_leave_never_sees_the_leaver() {
    let table = table().await;
    let store = DynamoStore::new(client(None), &table);
    store.join("r", "old", "Old", 5).await.unwrap();

    let (ran, mark) = witness();
    let leaver = store.clone();
    let joiner = interrupted(&table, async move {
        let left = leaver.leave("old").await.unwrap().unwrap();
        assert!(left.remaining.is_empty());
        mark();
    });
    let seen = others(joiner.join("r", "new", "New", 5).await.unwrap());
    assert!(*ran.lock().unwrap());
    // The leave finished before the join committed, so nobody will ever tell
    // the newcomer that "old" is gone: it must not have been told it is there.
    assert!(seen.is_empty(), "ghost member: newcomer saw {seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn a_join_overtaken_by_a_join_rechecks_capacity() {
    let table = table().await;
    let store = DynamoStore::new(client(None), &table);
    store.join("r", "a", "Ana", 2).await.unwrap();

    let (ran, mark) = witness();
    let rival = store.clone();
    let late = interrupted(&table, async move {
        assert_eq!(others(rival.join("r", "b", "Bea", 2).await.unwrap()), ["a"]);
        mark();
    });
    assert_eq!(
        late.join("r", "c", "Cy", 2).await.unwrap(),
        JoinOutcome::Full
    );
    assert!(*ran.lock().unwrap());
    assert_eq!(store.room_of("c").await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn a_leave_overtaken_by_the_same_leave_reports_nothing() {
    let table = table().await;
    let store = DynamoStore::new(client(None), &table);
    store.join("r", "a", "Ana", 5).await.unwrap();

    let (ran, mark) = witness();
    let first = store.clone();
    let second = interrupted(&table, async move {
        assert!(first.leave("a").await.unwrap().is_some());
        mark();
    });
    // Both a disconnect frame and connection cleanup may report the same
    // departure; only one of them may announce it.
    assert!(second.leave("a").await.unwrap().is_none());
    assert!(*ran.lock().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn a_ping_overtaken_by_a_leave_does_not_bring_the_member_back() {
    let table = table().await;
    let store = DynamoStore::new(client(None), &table);
    store.join("r", "a", "Ana", 5).await.unwrap();

    let (ran, mark) = witness();
    let leaver = store.clone();
    let pinger = interrupted(&table, async move {
        leaver.leave("a").await.unwrap().unwrap();
        mark();
    });
    pinger.touch("a").await.unwrap();
    assert!(*ran.lock().unwrap());
    assert_eq!(store.room_of("a").await.unwrap(), None);
    assert!(others(store.join("r", "b", "Bea", 1).await.unwrap()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs VT_TEST_DYNAMODB_ENDPOINT"]
async fn a_ping_that_cannot_be_stored_is_an_error() {
    let table = table().await;
    let store = DynamoStore::new(client(None), &table);
    store.join("r", "a", "Ana", 5).await.unwrap();

    let doomed = table.clone();
    let pinger = interrupted(&table, async move {
        client(None)
            .delete_table()
            .table_name(doomed)
            .send()
            .await
            .unwrap();
    });
    assert!(pinger.touch("a").await.is_err());
}
