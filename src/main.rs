//! videotelefono: serves the browser client over HTTPS and relays WebRTC
//! signaling between the members of a single room. Media never touches this
//! process; browsers send it to each other directly.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::header,
    response::{Html, IntoResponse},
    routing::get,
};
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{io::AsyncWriteExt, net::TcpStream, sync::mpsc};

const MAX_PEERS: usize = 5;
const DEFAULT_PORT: u16 = 8443;
const MAX_NAME_CHARS: usize = 32;
const MAX_MESSAGE_BYTES: usize = 256 * 1024;
const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(5);
/// A client that has sent nothing (not even a pong) for this long is gone.
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const CERT_DIR: &str = "cert";

type PeerId = u64;

struct Peer {
    name: String,
    tx: mpsc::UnboundedSender<String>,
}

#[derive(Default)]
struct Room {
    next_id: PeerId,
    peers: HashMap<PeerId, Peer>,
}

type SharedRoom = Arc<Mutex<Room>>;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum ClientMsg {
    Join { name: String },
    Signal { to: PeerId, data: Value },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum ServerMsg<'a> {
    Welcome { id: PeerId, peers: Vec<PeerInfo> },
    PeerJoined { id: PeerId, name: &'a str },
    PeerLeft { id: PeerId },
    Signal { from: PeerId, data: &'a Value },
    Full { max: usize },
}

#[derive(Serialize)]
struct PeerInfo {
    id: PeerId,
    name: String,
}

impl ServerMsg<'_> {
    fn json(&self) -> String {
        serde_json::to_string(self).expect("server messages always serialize")
    }
}

impl Room {
    fn broadcast_except(&self, except: PeerId, msg: &ServerMsg) {
        let text = msg.json();
        for (id, peer) in &self.peers {
            if *id != except {
                let _ = peer.tx.send(text.clone());
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port = match std::env::args().nth(1) {
        Some(arg) => arg
            .parse()
            .map_err(|_| format!("invalid port {arg:?}; usage: videotelefono [port]"))?,
        None => DEFAULT_PORT,
    };

    let lan_ips = lan_ips();
    let tls = load_or_create_cert(&lan_ips).await?;

    let app = Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/style.css", get(style_css))
        .route("/ws", get(ws_upgrade))
        .with_state(SharedRoom::default());

    println!("videotelefono is running. Open one of:");
    println!("  https://localhost:{port}");
    for ip in &lan_ips {
        println!("  https://{ip}:{port}");
    }
    println!("The certificate is self-signed: accept the browser warning once.");

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    axum_server::bind(addr)
        .acceptor(RustlsAcceptor::new(tls).acceptor(RedirectPlainHttp))
        .serve(app.into_make_service())
        .await?;
    Ok(())
}

// --- static client, embedded so the binary runs from any directory ---------

async fn index() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

async fn app_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../static/app.js"),
    )
}

async fn style_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../static/style.css"),
    )
}

// --- signaling --------------------------------------------------------------

async fn ws_upgrade(ws: WebSocketUpgrade, State(room): State<SharedRoom>) -> impl IntoResponse {
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, room))
}

async fn handle_socket(socket: WebSocket, room: SharedRoom) {
    let (mut sink, mut stream) = socket.split();

    // The first message must be a join.
    let name = match tokio::time::timeout(JOIN_TIMEOUT, stream.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => match serde_json::from_str(&text) {
            Ok(ClientMsg::Join { name }) => clean_name(&name),
            _ => return,
        },
        _ => return,
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let joined = {
        let mut room = room.lock().unwrap();
        if room.peers.len() >= MAX_PEERS {
            None
        } else {
            room.next_id += 1;
            let id = room.next_id;
            let peers = room
                .peers
                .iter()
                .map(|(id, p)| PeerInfo {
                    id: *id,
                    name: p.name.clone(),
                })
                .collect();
            let _ = tx.send(ServerMsg::Welcome { id, peers }.json());
            room.broadcast_except(id, &ServerMsg::PeerJoined { id, name: &name });
            room.peers.insert(id, Peer { name, tx });
            Some(id)
        }
    };
    let Some(id) = joined else {
        let full = ServerMsg::Full { max: MAX_PEERS }.json();
        let _ = sink.send(Message::Text(full.into())).await;
        let _ = sink.close().await;
        return;
    };

    // Writer: queued messages plus periodic pings so dead clients are noticed.
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        loop {
            let msg = tokio::select! {
                queued = rx.recv() => match queued {
                    Some(text) => Message::Text(text.into()),
                    None => break,
                },
                _ = ping.tick() => Message::Ping(Default::default()),
            };
            if sink.send(msg).await.is_err() {
                break;
            }
        }
    });

    // Reader: route signals to their target. Pongs count as activity.
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await {
        match msg {
            Message::Text(text) => {
                if let Ok(ClientMsg::Signal { to, data }) = serde_json::from_str(&text) {
                    let room = room.lock().unwrap();
                    if let Some(peer) = room.peers.get(&to) {
                        let _ = peer.tx.send(
                            ServerMsg::Signal {
                                from: id,
                                data: &data,
                            }
                            .json(),
                        );
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    {
        let mut room = room.lock().unwrap();
        room.peers.remove(&id);
        room.broadcast_except(id, &ServerMsg::PeerLeft { id });
    }
    writer.abort();
}

fn clean_name(raw: &str) -> String {
    let name: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        "Guest".to_owned()
    } else {
        name.to_owned()
    }
}

// --- TLS --------------------------------------------------------------------

fn lan_ips() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|iface| !iface.is_loopback())
        .map(|iface| iface.ip())
        .filter(IpAddr::is_ipv4)
        .collect();
    ips.sort();
    ips.dedup();
    ips
}

/// Browsers only expose camera and microphone on secure origins, so even a
/// LAN-only server needs TLS. The certificate is kept on disk so the browser
/// exception survives restarts, and is regenerated when the LAN addresses
/// change.
async fn load_or_create_cert(lan_ips: &[IpAddr]) -> Result<RustlsConfig, Box<dyn std::error::Error>> {
    let dir = Path::new(CERT_DIR);
    let (cert_path, key_path, sans_path) =
        (dir.join("cert.pem"), dir.join("key.pem"), dir.join("sans.txt"));

    let mut sans = vec!["localhost".to_owned(), "127.0.0.1".to_owned()];
    sans.extend(lan_ips.iter().map(IpAddr::to_string));
    let sans_text = sans.join("\n");

    let reusable = cert_path.exists()
        && key_path.exists()
        && std::fs::read_to_string(&sans_path).is_ok_and(|saved| saved == sans_text);
    if !reusable {
        let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(sans)?;
        std::fs::create_dir_all(dir)?;
        std::fs::write(&cert_path, cert.pem())?;
        write_private(&key_path, &signing_key.serialize_pem())?;
        std::fs::write(&sans_path, &sans_text)?;
        println!("Generated a new self-signed certificate in ./{CERT_DIR}/");
    }
    Ok(RustlsConfig::from_pem_file(cert_path, key_path).await?)
}

/// Runs before the TLS handshake. Typing the address without `https://`
/// (the default on phones) sends plain HTTP to the TLS port, which browsers
/// report as an invalid response; answer those with a redirect instead.
#[derive(Clone)]
struct RedirectPlainHttp;

impl<S: Send + 'static> axum_server::accept::Accept<TcpStream, S> for RedirectPlainHttp {
    type Stream = TcpStream;
    type Service = S;
    type Future = Pin<Box<dyn Future<Output = std::io::Result<(TcpStream, S)>> + Send>>;

    fn accept(&self, mut stream: TcpStream, service: S) -> Self::Future {
        Box::pin(async move {
            let mut buf = [0u8; 2048];
            let n = tokio::time::timeout(JOIN_TIMEOUT, stream.peek(&mut buf))
                .await
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
            // Every TLS connection starts with a handshake record (type 0x16).
            if n == 0 || buf[0] == 0x16 {
                return Ok((stream, service));
            }
            if let Some(location) = https_location(&String::from_utf8_lossy(&buf[..n])) {
                let response = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
            Err(std::io::Error::other("plain HTTP on the TLS port"))
        })
    }
}

/// Builds the `https://` equivalent of a plain HTTP request's target.
fn https_location(request: &str) -> Option<String> {
    let mut lines = request.lines();
    let path = lines.next()?.split_whitespace().nth(1)?;
    let host = lines.find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case("host").then(|| value.trim())
    })?;
    let valid = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_graphic());
    (valid(host) && valid(path) && path.starts_with('/')).then(|| format!("https://{host}{path}"))
}

fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents.as_bytes())
}
