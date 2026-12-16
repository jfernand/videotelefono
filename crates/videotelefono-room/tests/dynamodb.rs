//! Runs against a real DynamoDB endpoint, e.g. DynamoDB Local:
//!
//! ```sh
//! docker run --rm -p 8000:8000 amazon/dynamodb-local
//! VT_TEST_DYNAMODB_ENDPOINT=http://localhost:8000 \
//!     cargo test -p videotelefono-room --features dynamodb --test dynamodb
//! ```
//!
//! Skipped (passes trivially) when the variable is not set.
#![cfg(feature = "dynamodb")]

use std::sync::Arc;

use aws_sdk_dynamodb::{
    Client,
    config::{BehaviorVersion, Credentials, Region},
    types::{AttributeDefinition, BillingMode, KeySchemaElement, KeyType, ScalarAttributeType},
};
use videotelefono_room::{DynamoStore, JoinOutcome, RoomStore};

async fn store() -> Option<DynamoStore> {
    let endpoint = std::env::var("VT_TEST_DYNAMODB_ENDPOINT").ok()?;
    let config = aws_sdk_dynamodb::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("eu-west-1"))
        .credentials_provider(Credentials::for_tests())
        .endpoint_url(endpoint)
        .build();
    let client = Client::from_conf(config);
    let table = format!(
        "vt-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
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
    client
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
    Some(DynamoStore::new(client, table))
}

fn others(outcome: JoinOutcome) -> Vec<String> {
    match outcome {
        JoinOutcome::Joined { others } => others.into_iter().map(|p| p.id).collect(),
        other => panic!("expected Joined, got {other:?}"),
    }
}

#[tokio::test]
async fn join_leave_and_capacity() {
    let Some(store) = store().await else {
        eprintln!("VT_TEST_DYNAMODB_ENDPOINT not set; skipping");
        return;
    };
    assert!(others(store.join("r", "a", "Ana", 2).await.unwrap()).is_empty());
    assert_eq!(others(store.join("r", "b", "Bea", 2).await.unwrap()), ["a"]);
    assert_eq!(store.join("r", "c", "Cy", 2).await.unwrap(), JoinOutcome::Full);
    assert_eq!(
        store.join("other", "a", "Ana", 2).await.unwrap(),
        JoinOutcome::AlreadyJoined
    );
    assert_eq!(store.room_of("b").await.unwrap().as_deref(), Some("r"));
    assert_eq!(store.room_of("c").await.unwrap(), None);

    let left = store.leave("a").await.unwrap().unwrap();
    assert_eq!((left.room.as_str(), left.remaining), ("r", vec!["b".to_owned()]));
    assert!(store.leave("a").await.unwrap().is_none());
    assert_eq!(store.room_of("a").await.unwrap(), None);

    // The freed seat can be taken.
    assert_eq!(others(store.join("r", "c", "Cy", 2).await.unwrap()), ["b"]);
}

#[tokio::test]
async fn concurrent_joins_respect_capacity() {
    let Some(store) = store().await else {
        eprintln!("VT_TEST_DYNAMODB_ENDPOINT not set; skipping");
        return;
    };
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
    assert_eq!(joined, 5, "exactly the capacity is admitted ({full} saw Full)");
}
