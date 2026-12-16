//! Time-limited TURN credentials using the shared-secret scheme supported by
//! coturn (`use-auth-secret` / `static-auth-secret`) and most managed TURN
//! services: the username is `<expiry>:<peer>` and the password is
//! `base64(HMAC-SHA1(secret, username))`. The TURN server verifies them with
//! the same secret, so nothing is stored per user.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use videotelefono_protocol::IceServer;

use crate::IceProvider;

#[derive(Clone)]
pub struct TurnRest {
    /// Credential-less servers handed out as-is, typically STUN.
    pub stun_urls: Vec<String>,
    /// `turn:`/`turns:` URLs of the relay.
    pub turn_urls: Vec<String>,
    pub secret: Vec<u8>,
    /// How long credentials stay valid; covers the whole call because
    /// allocations are refreshed with the same credentials.
    pub ttl: Duration,
}

impl std::fmt::Debug for TurnRest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnRest")
            .field("stun_urls", &self.stun_urls)
            .field("turn_urls", &self.turn_urls)
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

impl TurnRest {
    pub fn credentials(&self, peer: &str, now: SystemTime) -> (String, String) {
        let expiry = now
            .checked_add(self.ttl)
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let username = format!("{expiry}:{peer}");
        let mut mac =
            Hmac::<Sha1>::new_from_slice(&self.secret).expect("HMAC accepts keys of any length");
        mac.update(username.as_bytes());
        (username, B64.encode(mac.finalize().into_bytes()))
    }
}

impl IceProvider for TurnRest {
    fn ice_servers(&self, peer: &str) -> Vec<IceServer> {
        let mut servers = Vec::new();
        if !self.stun_urls.is_empty() {
            servers.push(IceServer {
                urls: self.stun_urls.clone(),
                username: None,
                credential: None,
            });
        }
        if !self.turn_urls.is_empty() {
            let (username, credential) = self.credentials(peer, SystemTime::now());
            servers.push(IceServer {
                urls: self.turn_urls.clone(),
                username: Some(username),
                credential: Some(credential),
            });
        }
        servers
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_coturn_scheme() {
        let turn = TurnRest {
            stun_urls: vec![],
            turn_urls: vec!["turn:example.org:3478".into()],
            secret: b"north".to_vec(),
            ttl: Duration::from_secs(3600),
        };
        let (user, pass) = turn.credentials("p", UNIX_EPOCH + Duration::from_secs(1_000));
        assert_eq!(user, "4600:p");
        // printf '4600:p' | openssl dgst -sha1 -hmac north -binary | base64
        assert_eq!(pass, "O5DgGxFvg8j8+dEdVxuS3USsMXM=");
    }

    #[test]
    fn debug_output_hides_the_secret() {
        let turn = TurnRest {
            stun_urls: vec!["stun:s".into()],
            turn_urls: vec![],
            secret: b"hunter2".to_vec(),
            ttl: Duration::from_secs(60),
        };
        let shown = format!("{turn:?}");
        assert!(shown.contains("stun:s") && shown.contains("60"));
        assert!(!shown.contains("hunter2") && !shown.contains("104"));
    }
}
