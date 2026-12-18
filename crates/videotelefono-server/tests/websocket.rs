//! Drives the axum adapter over real WebSockets.

use std::{sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use videotelefono_room::{Config, MemoryStore, Signaling};
use videotelefono_server::{Limits, router_with};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

const WAIT: Duration = Duration::from_secs(5);

async fn serve(max_peers: usize, limits: Limits) -> String {
    let config = Config {
        max_peers,
        ..Config::default()
    };
    let signaling = Arc::new(Signaling::new(MemoryStore::default(), config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, router_with(signaling, limits))
            .await
            .unwrap()
    });
    url
}

async fn connect(url: &str) -> Client {
    connect_async(url).await.unwrap().0
}

async fn send(client: &mut Client, msg: Value) {
    client.send(Message::text(msg.to_string())).await.unwrap();
}

/// The next signaling message, skipping pings. `None` once closed.
async fn next(client: &mut Client) -> Option<Value> {
    loop {
        let frame = tokio::time::timeout(WAIT, client.next()).await;
        match frame.expect("timed out waiting for the server") {
            Some(Ok(Message::Text(text))) => return Some(serde_json::from_str(&text).unwrap()),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
            Some(Ok(_)) => {}
        }
    }
}

async fn join(url: &str, name: &str) -> (Client, Value) {
    let mut client = connect(url).await;
    send(
        &mut client,
        json!({"type": "join", "room": "r", "name": name}),
    )
    .await;
    let reply = next(&mut client).await.expect("a reply to join");
    (client, reply)
}

#[tokio::test]
async fn two_clients_meet_signal_and_part() {
    let url = serve(5, Limits::default()).await;
    let (mut ana, welcome) = join(&url, "Ana").await;
    assert_eq!(welcome["type"], "welcome");
    assert_eq!(welcome["peers"], json!([]));
    let ana_id = welcome["id"].as_str().unwrap().to_owned();
    assert_eq!(ana_id.len(), 24, "peer ids are 12 random bytes in hex");

    let (mut bea, welcome) = join(&url, "Bea").await;
    assert_eq!(welcome["peers"], json!([{"id": ana_id, "name": "Ana"}]));
    let bea_id = welcome["id"].as_str().unwrap().to_owned();
    assert_ne!(ana_id, bea_id);
    assert_eq!(
        next(&mut ana).await.unwrap(),
        json!({"type": "peer-joined", "id": bea_id, "name": "Bea"})
    );

    send(
        &mut ana,
        json!({"type": "signal", "to": bea_id, "data": {"sdp": "x"}}),
    )
    .await;
    assert_eq!(
        next(&mut bea).await.unwrap(),
        json!({"type": "signal", "from": ana_id, "data": {"sdp": "x"}})
    );

    // Garbage and binary frames are ignored without dropping the client.
    send(&mut ana, json!("not a message")).await;
    ana.send(Message::binary(vec![1, 2, 3])).await.unwrap();
    send(&mut ana, json!({"type": "signal", "to": bea_id, "data": 2})).await;
    assert_eq!(next(&mut bea).await.unwrap()["data"], 2);

    ana.close(None).await.unwrap();
    assert_eq!(
        next(&mut bea).await.unwrap(),
        json!({"type": "peer-left", "id": ana_id})
    );
}

#[tokio::test]
async fn a_refused_client_gets_the_reason_and_is_closed() {
    let url = serve(1, Limits::default()).await;
    let (_ana, welcome) = join(&url, "Ana").await;
    assert_eq!(welcome["type"], "welcome");

    let (mut bea, reply) = join(&url, "Bea").await;
    assert_eq!(reply, json!({"type": "full", "max": 1}));
    assert_eq!(next(&mut bea).await, None, "closed after the refusal");
}

#[tokio::test]
async fn a_connection_that_never_joins_is_closed() {
    let limits = Limits {
        join_deadline: Duration::from_millis(200),
        ..Limits::default()
    };
    let url = serve(5, limits).await;

    let mut idle = connect(&url).await;
    // Pings and unknown frames do not count as joining.
    send(&mut idle, json!({"type": "ping"})).await;
    assert_eq!(next(&mut idle).await, None);

    // Joining in time, even late in the window, lifts the deadline.
    let mut ana = connect(&url).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    send(
        &mut ana,
        json!({"type": "join", "room": "r", "name": "Ana"}),
    )
    .await;
    assert_eq!(next(&mut ana).await.unwrap()["type"], "welcome");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (_bea, _) = join(&url, "Bea").await;
    assert_eq!(next(&mut ana).await.unwrap()["type"], "peer-joined");
}

#[tokio::test]
async fn a_silent_client_is_dropped_and_its_room_told() {
    let limits = Limits {
        idle_timeout: Duration::from_millis(300),
        ping_interval: Duration::from_millis(50),
        ..Limits::default()
    };
    let url = serve(5, limits).await;
    let (ana, _) = join(&url, "Ana").await;
    let (mut bea, _) = join(&url, "Bea").await;

    // Ana stops reading, so she never answers pings; Bea keeps answering.
    let _stalled = ana;
    assert_eq!(next(&mut bea).await.unwrap()["type"], "peer-left");
}

#[tokio::test]
async fn a_client_that_does_not_keep_up_is_dropped() {
    let limits = Limits {
        outbound_queue: 4,
        ..Limits::default()
    };
    let url = serve(5, limits).await;
    let (slow, welcome) = join(&url, "Slow").await;
    let slow_id = welcome["id"].as_str().unwrap().to_owned();
    let (mut fast, _) = join(&url, "Fast").await;

    // Slow never reads. Enough large signals fill its socket, then its queue.
    let _stalled = slow;
    let blob = "x".repeat(200 * 1024);
    for _ in 0..200 {
        let signal = json!({"type": "signal", "to": slow_id, "data": blob});
        if fast.send(Message::text(signal.to_string())).await.is_err() {
            break;
        }
    }
    assert_eq!(
        next(&mut fast).await.unwrap(),
        json!({"type": "peer-left", "id": slow_id})
    );
}

#[tokio::test]
async fn the_default_router_serves_signaling_at_ws() {
    let signaling = Arc::new(Signaling::new(MemoryStore::default(), Config::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, videotelefono_server::router(signaling))
            .await
            .unwrap()
    });
    let (_ana, welcome) = join(&url, "Ana").await;
    assert_eq!(welcome["type"], "welcome");
}

#[tokio::test]
async fn presence_connections_stay_past_the_join_deadline() {
    let limits = Limits {
        join_deadline: Duration::from_millis(200),
        ..Limits::default()
    };
    let url = serve(5, limits).await;
    let present = |name: &str, place: &str| json!({"type": "present", "space": "operar", "name": name, "where": place});

    let mut ana = connect(&url).await;
    send(&mut ana, present("Ana", "/plan/T-12")).await;
    let list = next(&mut ana).await.unwrap();
    assert_eq!(
        list,
        json!({"type": "presence",
               "members": [{"name": "Ana", "connections": 1, "where": ["/plan/T-12"]}]})
    );

    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut bea = connect(&url).await;
    send(&mut bea, present("Bea", "")).await;
    assert_eq!(next(&mut bea).await.unwrap()["members"][1]["name"], "Bea");
    assert_eq!(next(&mut ana).await.unwrap()["members"][1]["name"], "Bea");

    send(&mut bea, json!({"type": "where", "where": "/panel"})).await;
    assert_eq!(
        next(&mut ana).await.unwrap()["members"][1]["where"],
        json!(["/panel"])
    );
    next(&mut bea).await.unwrap();

    drop(bea);
    let list = next(&mut ana).await.unwrap();
    assert_eq!(list["members"].as_array().unwrap().len(), 1);
}
