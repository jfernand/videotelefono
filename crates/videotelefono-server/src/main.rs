//! `videotelefono`: a standalone video-call server. Serves the lobby page and
//! the `<video-call>` component, and runs signaling at `/ws`.
//!
//! Usage: `videotelefono [port]` (default 8443). Configuration comes from the
//! environment; see `videotelefono_room::env` for the signaling variables.
//! In addition:
//!
//! - `VT_TLS=off` serves plain HTTP, for running behind a TLS-terminating
//!   reverse proxy. Otherwise a self-signed certificate is generated in
//!   `./cert/` (browsers only allow camera and microphone on secure origins).
//! - `VT_DYNAMODB_TABLE` (feature `dynamodb`) keeps rooms in that table.

use std::{net::SocketAddr, sync::Arc};

use axum::Router;
use axum_server::tls_rustls::RustlsAcceptor;
use videotelefono_room::{RoomStore, Signaling, env};

mod qr;
mod tls;

const DEFAULT_PORT: u16 = 8443;

type BoxError = Box<dyn std::error::Error>;

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let port = match std::env::args().nth(1) {
        Some(arg) => arg
            .parse()
            .map_err(|_| format!("invalid port {arg:?}; usage: videotelefono [port]"))?,
        None => DEFAULT_PORT,
    };
    let env::EnvConfig {
        config,
        tickets_required,
    } = env::config_from_env()?;
    if tickets_required {
        println!("Join tickets are required (VT_TICKET_SECRET is set).");
    }

    #[cfg(feature = "dynamodb")]
    if let Ok(table) = std::env::var("VT_DYNAMODB_TABLE") {
        let aws = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
        let store = videotelefono_room::DynamoStore::new(
            videotelefono_room::aws_sdk_dynamodb::Client::new(&aws),
            table,
        );
        println!("Rooms are stored in DynamoDB.");
        return serve(port, Signaling::new(store, config)).await;
    }

    serve(
        port,
        Signaling::new(videotelefono_room::MemoryStore::default(), config),
    )
    .await
}

async fn serve<S: RoomStore + 'static>(port: u16, signaling: Signaling<S>) -> Result<(), BoxError> {
    let app = Router::new()
        .merge(videotelefono_web::router())
        .merge(videotelefono_server::router(Arc::new(signaling)));
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    if std::env::var("VT_TLS").is_ok_and(|v| v == "off") {
        println!("videotelefono is serving plain HTTP on port {port} (VT_TLS=off).");
        print_join_qr(
            tls::lan_ips()
                .first()
                .map(|ip| format!("http://{ip}:{port}")),
        );
        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, app).await?;
        return Ok(());
    }

    let lan_ips = tls::lan_ips();
    let tls_config =
        tls::load_or_create_cert(std::path::Path::new(tls::CERT_DIR), &lan_ips).await?;
    println!("videotelefono is running. Open one of:");
    println!("  https://localhost:{port}");
    for ip in &lan_ips {
        println!("  https://{ip}:{port}");
    }
    println!("The certificate is self-signed: accept the browser warning once.");
    print_join_qr(lan_ips.first().map(|ip| format!("https://{ip}:{port}")));
    axum_server::bind(addr)
        .acceptor(RustlsAcceptor::new(tls_config).acceptor(tls::RedirectPlainHttp))
        .serve(app.into_make_service())
        .await?;
    Ok(())
}

/// Prints a scannable code for the first LAN address, if there is one.
fn print_join_qr(url: Option<String>) {
    let Some(url) = url else {
        return;
    };
    if let Some(image) = qr::render(&url) {
        println!("\nScan to join from a phone on this network ({url}):\n{image}");
    }
}
