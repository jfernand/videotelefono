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
    sync::{Arc, Mutex, MutexGuard},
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
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use tokio::{sync::mpsc, time::Instant};
pub use videotelefono_room as room;
use videotelefono_room::{Outgoing, RoomStore, Signaling, protocol::ServerMsg};

/// Large enough for SDP with many candidates and codecs.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Per-connection limits that keep misbehaving clients from holding
/// resources.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// A connection must join a room within this time of opening.
    pub join_deadline: Duration,
    /// A client that sends nothing (not even a pong) for this long is gone.
    pub idle_timeout: Duration,
    /// How often the server pings.
    pub ping_interval: Duration,
    /// Messages that may wait for a slow client before it is dropped.
    pub outbound_queue: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            join_deadline: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(20),
            ping_interval: Duration::from_secs(5),
            outbound_queue: 256,
        }
    }
}

/// A router with the signaling WebSocket at `/ws`, with default [`Limits`].
pub fn router<S: RoomStore + 'static>(signaling: Arc<Signaling<S>>) -> Router {
    router_with(signaling, Limits::default())
}

pub fn router_with<S: RoomStore + 'static>(signaling: Arc<Signaling<S>>, limits: Limits) -> Router {
    let shared = Shared {
        signaling,
        limits,
        hub: Mutex::default(),
    };
    Router::new()
        .route("/ws", get(upgrade::<S>))
        .with_state(Arc::new(shared))
}

async fn upgrade<S: RoomStore + 'static>(
    ws: WebSocketUpgrade,
    State(shared): State<Arc<Shared<S>>>,
) -> impl IntoResponse {
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| connection(socket, shared))
}

type Outbox = mpsc::Sender<Message>;

struct Shared<S> {
    signaling: Arc<Signaling<S>>,
    limits: Limits,
    /// The outbound queue of every open connection, by peer id.
    hub: Mutex<HashMap<String, Outbox>>,
}

impl<S> Shared<S> {
    fn hub(&self) -> MutexGuard<'_, HashMap<String, Outbox>> {
        self.hub.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues messages for their connections. A connection whose queue is
    /// full is not keeping up and is dropped, as is one sent a refusal.
    fn deliver(&self, outgoing: Vec<Outgoing>) {
        let mut hub = self.hub();
        for out in outgoing {
            let Some(outbox) = hub.get(&out.to) else {
                continue;
            };
            let text = Message::Text(out.msg.to_json().into());
            if outbox.try_send(text).is_err() || out.closes_connection() {
                // Dropping the outbox ends that connection's writer.
                hub.remove(&out.to);
            }
        }
    }
}

fn new_peer_id() -> String {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).expect("OS random number generator");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `id` was just admitted: to a call (its welcome) or to a
/// presence space (a member list addressed to it).
fn admitted(id: &str, outgoing: &[Outgoing]) -> bool {
    outgoing.iter().any(|out| {
        out.to == id
            && matches!(
                out.msg,
                ServerMsg::Welcome { .. } | ServerMsg::Presence { .. }
            )
    })
}

async fn connection<S: RoomStore + 'static>(socket: WebSocket, shared: Arc<Shared<S>>) {
    let id = new_peer_id();
    let (sink, stream) = socket.split();
    let (outbox, queued) = mpsc::channel(shared.limits.outbound_queue);
    shared.hub().insert(id.clone(), outbox);

    let mut writer = tokio::spawn(write_loop(sink, queued, shared.limits.ping_interval));
    let writer_finished = tokio::select! {
        _ = &mut writer => true,
        _ = read_loop(stream, &id, &shared) => false,
    };
    shared.hub().remove(&id);
    if !writer_finished {
        // Lets the writer flush what is queued (a refusal, say) and close.
        let _ = tokio::time::timeout(2 * CLOSE_TIMEOUT, &mut writer).await;
        writer.abort();
    }

    match shared.signaling.disconnect(&id).await {
        Ok(outgoing) => shared.deliver(outgoing),
        Err(err) => eprintln!("videotelefono: {err}"),
    }
}

/// Sends queued messages and periodic pings until the queue is closed, then
/// closes the socket.
async fn write_loop(
    mut sink: SplitSink<WebSocket, Message>,
    mut queued: mpsc::Receiver<Message>,
    ping_interval: Duration,
) {
    let mut ping = tokio::time::interval(ping_interval);
    loop {
        let msg = tokio::select! {
            queued = queued.recv() => queued,
            _ = ping.tick() => Some(Message::Ping(Default::default())),
        };
        let Some(msg) = msg else {
            break;
        };
        if sink.send(msg).await.is_err() {
            return;
        }
    }
    // A stalled client must not keep the writer alive.
    let close = sink.send(Message::Close(None));
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, close).await;
}

/// Feeds incoming frames to signaling until the client leaves, goes quiet,
/// or fails to join in time.
async fn read_loop<S: RoomStore>(mut stream: SplitStream<WebSocket>, id: &str, shared: &Shared<S>) {
    let limits = shared.limits;
    let join_by = Instant::now() + limits.join_deadline;
    let mut joined = false;
    loop {
        let wait = if joined {
            limits.idle_timeout
        } else {
            join_by.saturating_duration_since(Instant::now())
        };
        let text = match tokio::time::timeout(wait, stream.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => text,
            Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) | Err(_) => return,
            Ok(Some(Ok(_))) => continue,
        };
        match shared.signaling.handle_text(id, &text).await {
            Ok(outgoing) => {
                joined |= admitted(id, &outgoing);
                shared.deliver(outgoing);
            }
            Err(err) => {
                eprintln!("videotelefono: {err}");
                return;
            }
        }
    }
}
