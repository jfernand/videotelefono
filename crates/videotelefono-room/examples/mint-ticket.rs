//! Mints a join ticket, as an embedding application would.
//!
//! `cargo run -p videotelefono-room --features ticket --example mint-ticket -- <secret> <room> <name> [ttl-secs]`

use std::time::Duration;

use videotelefono_room::ticket::mint;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [secret, room, name, rest @ ..] = args.as_slice() else {
        eprintln!("usage: mint-ticket <secret> <room> <name> [ttl-secs]");
        std::process::exit(2);
    };
    let ttl = rest.first().and_then(|s| s.parse().ok()).unwrap_or(300);
    println!(
        "{}",
        mint(secret.as_bytes(), room, name, Duration::from_secs(ttl))
    );
}
