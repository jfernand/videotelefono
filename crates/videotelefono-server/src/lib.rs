//! WebSocket signaling for videotelefono on axum.
//!
//! [`router`] returns a `Router` with a single `/ws` route that speaks the
//! videotelefono protocol, backed by any [`RoomStore`]. Mount it in your own
//! application, behind whatever authentication middleware you use, and
//! serve the `<video-call>` component (crate `videotelefono-web`) from the
//! same or another origin.
//!
//! ```no_run
//! use std::sync::Arc;
//! use videotelefono_room::{Config, MemoryStore, Signaling};
//!
//! # async fn run() {
//! let signaling = Arc::new(Signaling::new(MemoryStore::default(), Config::default()));
//! let app = axum::Router::new().merge(videotelefono_server::router(signaling));
//! let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await.unwrap();
//! axum::serve(listener, app).await.unwrap();
//! # }
//! ```
//!
//! Rooms live in this process when using `MemoryStore`, so run a single
//! instance. A shared store (`DynamoStore`) does not by itself make several
//! instances work: each instance can only deliver to the WebSockets it holds.

#![forbid(unsafe_code)]

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::IntoResponse,
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
pub use videotelefono_room as room;
use videotelefono_room::{Outgoing, RoomStore, Signaling};

/// Large enough for SDP with many candidates and codecs.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;
const PING_INTERVAL: Duration = Duration::from_secs(5);
/// A client that sends nothing (not even a pong) for this long is gone.
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);

type Hub = Mutex<HashMap<String, mpsc::UnboundedSender<Message>>>;

struct Shared<S> {
    signaling: Arc<Signaling<S>>,
    hub: Hub,
}

/// A router with the signaling WebSocket at `/ws`.
pub fn router<S: RoomStore + 'static>(signaling: Arc<Signaling<S>>) -> Router {
    Router::new()
        .route("/ws", get(upgrade::<S>))
        .with_state(Arc::new(Shared {
            signaling,
            hub: Hub::default(),
        }))
}

async fn upgrade<S: RoomStore + 'static>(
    ws: WebSocketUpgrade,
    State(shared): State<Arc<Shared<S>>>,
) -> impl IntoResponse {
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| connection(socket, shared))
}

fn new_peer_id() -> String {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).expect("OS random number generator");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn deliver<S>(shared: &Shared<S>, outgoing: Vec<Outgoing>) {
    let hub = shared.hub.lock().unwrap_or_else(|e| e.into_inner());
    for out in outgoing {
        if let Some(tx) = hub.get(&out.to) {
            let _ = tx.send(Message::Text(out.msg.to_json().into()));
            if out.closes_connection() {
                let _ = tx.send(Message::Close(None));
            }
        }
    }
}

async fn connection<S: RoomStore + 'static>(socket: WebSocket, shared: Arc<Shared<S>>) {
    let id = new_peer_id();
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    shared
        .hub
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), tx);

    // Writer: queued messages plus pings, so dead clients are noticed.
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        loop {
            let msg = tokio::select! {
                queued = rx.recv() => match queued {
                    Some(msg) => msg,
                    None => break,
                },
                _ = ping.tick() => Message::Ping(Default::default()),
            };
            let closing = matches!(msg, Message::Close(_));
            if sink.send(msg).await.is_err() || closing {
                break;
            }
        }
    });

    while let Ok(Some(Ok(msg))) = tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await {
        match msg {
            Message::Text(text) => match shared.signaling.handle_text(&id, &text).await {
                Ok(outgoing) => deliver(&shared, outgoing),
                Err(err) => {
                    eprintln!("videotelefono: {err}");
                    break;
                }
            },
            Message::Close(_) => break,
            _ => {}
        }
        if writer.is_finished() {
            break;
        }
    }

    shared
        .hub
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    match shared.signaling.disconnect(&id).await {
        Ok(outgoing) => deliver(&shared, outgoing),
        Err(err) => eprintln!("videotelefono: {err}"),
    }
    writer.abort();
}
