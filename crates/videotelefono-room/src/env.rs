//! Builds a [`Config`] from environment variables, shared by the bundled
//! server and Lambda binaries.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `VT_MAX_PEERS` | Room capacity (default 5) |
//! | `VT_TICKET_SECRET` | If set, joins need a ticket signed with this secret ([`TicketAuthorizer`]); otherwise anyone may join |
//! | `VT_STUN_URLS` | Comma-separated `stun:` URLs |
//! | `VT_TURN_URLS` | Comma-separated `turn:`/`turns:` URLs; requires `VT_TURN_SECRET` |
//! | `VT_TURN_SECRET` | Shared secret configured on the TURN server |
//! | `VT_TURN_TTL_SECS` | TURN credential lifetime (default 86400) |

use std::{sync::Arc, time::Duration};

use videotelefono_protocol::IceServer;

use crate::{AllowAll, Config, DEFAULT_MAX_PEERS, ticket::TicketAuthorizer, turn::TurnRest};

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn list(name: &str) -> Vec<String> {
    var(name)
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn number(name: &str, default: u64) -> Result<u64, String> {
    match var(name) {
        Some(v) => v
            .trim()
            .parse()
            .map_err(|_| format!("{name} must be a whole number, got {v:?}")),
        None => Ok(default),
    }
}

pub fn config_from_env() -> Result<Config, String> {
    let max_peers = number("VT_MAX_PEERS", DEFAULT_MAX_PEERS as u64)? as usize;
    if max_peers == 0 {
        return Err("VT_MAX_PEERS must be at least 1".into());
    }
    let authorizer: Arc<dyn crate::Authorizer> = match var("VT_TICKET_SECRET") {
        Some(secret) => Arc::new(TicketAuthorizer::new(secret.into_bytes())),
        None => Arc::new(AllowAll),
    };

    let stun_urls = list("VT_STUN_URLS");
    let turn_urls = list("VT_TURN_URLS");
    let ice: Arc<dyn crate::IceProvider> = if turn_urls.is_empty() {
        let servers = if stun_urls.is_empty() {
            Vec::new()
        } else {
            vec![IceServer {
                urls: stun_urls,
                username: None,
                credential: None,
            }]
        };
        Arc::new(servers)
    } else {
        let secret = var("VT_TURN_SECRET").ok_or("VT_TURN_URLS is set but VT_TURN_SECRET is not")?;
        Arc::new(TurnRest {
            stun_urls,
            turn_urls,
            secret: secret.into_bytes(),
            ttl: Duration::from_secs(number("VT_TURN_TTL_SECS", 86_400)?),
        })
    };

    Ok(Config {
        max_peers,
        authorizer,
        ice,
    })
}

/// Whether joins require tickets under the current environment.
pub fn tickets_required() -> bool {
    var("VT_TICKET_SECRET").is_some()
}
