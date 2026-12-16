//! Signed join tickets.
//!
//! The embedding application authenticates its users (passkeys, sessions…)
//! and, when a user opens a call, mints a short-lived ticket naming the room
//! and the user's display name. The browser passes it to `<video-call
//! ticket="…">`, and the signaling backend verifies it with
//! [`TicketAuthorizer`]. Both sides share only an HMAC secret, so the
//! signaling backend can run on another host than the application.
//!
//! Format: `v1.<base64url(json {room, name, exp})>.<base64url(hmac-sha256)>`,
//! where the MAC covers `v1.<payload>` and `exp` is a Unix timestamp.
//!
//! ```
//! use std::time::Duration;
//! use videotelefono_room::ticket::{mint, TicketAuthorizer};
//!
//! let secret = b"a long random secret shared with the signaling backend";
//! let ticket = mint(secret, "plan/T-12", "ana", Duration::from_secs(300));
//! let authorizer = TicketAuthorizer::new(secret.to_vec());
//! assert_eq!(authorizer.verify(&ticket, "plan/T-12").unwrap(), "ana");
//! assert!(authorizer.verify(&ticket, "plan/T-13").is_err());
//! ```

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::{Authorizer, JoinRequest, Participant};

const VERSION: &str = "v1";

#[derive(Serialize, Deserialize)]
struct Claims {
    room: String,
    name: String,
    exp: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn mac(secret: &[u8]) -> Hmac<Sha256> {
    Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts keys of any length")
}

/// Mints a ticket allowing `name` into `room` for `ttl` from now.
pub fn mint(secret: &[u8], room: &str, name: &str, ttl: Duration) -> String {
    let claims = Claims {
        room: room.to_owned(),
        name: name.to_owned(),
        exp: now() + ttl.as_secs(),
    };
    sign(secret, &claims)
}

fn sign(secret: &[u8], claims: &Claims) -> String {
    let payload = B64.encode(serde_json::to_vec(claims).expect("claims serialize"));
    let signed = format!("{VERSION}.{payload}");
    let mut mac = mac(secret);
    mac.update(signed.as_bytes());
    let tag = B64.encode(mac.finalize().into_bytes());
    format!("{signed}.{tag}")
}

/// Accepts joins that carry a valid, unexpired ticket for the requested
/// room. The display name comes from the ticket, not from the client.
#[derive(Clone)]
pub struct TicketAuthorizer {
    secret: Vec<u8>,
}

impl std::fmt::Debug for TicketAuthorizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TicketAuthorizer { .. }")
    }
}

impl TicketAuthorizer {
    pub fn new(secret: Vec<u8>) -> Self {
        Self { secret }
    }

    /// Returns the display name inside a valid ticket for `room`.
    pub fn verify(&self, ticket: &str, room: &str) -> Result<String, String> {
        let invalid = || "invalid ticket".to_owned();
        let (signed, tag) = ticket.rsplit_once('.').ok_or_else(invalid)?;
        let (version, payload) = signed.split_once('.').ok_or_else(invalid)?;
        if version != VERSION {
            return Err(invalid());
        }
        let tag = B64.decode(tag).map_err(|_| invalid())?;
        let mut mac = mac(&self.secret);
        mac.update(signed.as_bytes());
        mac.verify_slice(&tag).map_err(|_| invalid())?;

        let claims: Claims = B64
            .decode(payload)
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .ok_or_else(invalid)?;
        if claims.exp <= now() {
            return Err("ticket expired".to_owned());
        }
        if claims.room != room {
            return Err("ticket is for another room".to_owned());
        }
        Ok(claims.name)
    }
}

impl Authorizer for TicketAuthorizer {
    fn authorize(&self, request: &JoinRequest<'_>) -> Result<Participant, String> {
        let ticket = request.ticket.ok_or_else(|| "ticket required".to_owned())?;
        let name = self.verify(ticket, request.room)?;
        Ok(Participant { name })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"secret";

    #[test]
    fn rejects_tampering_expiry_and_other_secrets() {
        let auth = TicketAuthorizer::new(SECRET.to_vec());
        let ticket = mint(SECRET, "r", "ana", Duration::from_secs(60));
        assert_eq!(auth.verify(&ticket, "r").unwrap(), "ana");

        let other = mint(b"other", "r", "ana", Duration::from_secs(60));
        assert!(auth.verify(&other, "r").is_err());

        // Swap in a payload naming someone else, keeping the old MAC.
        let forged_payload = B64.encode(br#"{"room":"r","name":"eve","exp":99999999999}"#);
        let tag = ticket.rsplit_once('.').unwrap().1;
        assert!(
            auth.verify(&format!("v1.{forged_payload}.{tag}"), "r")
                .is_err()
        );

        let expired = mint(SECRET, "r", "ana", Duration::ZERO);
        assert_eq!(auth.verify(&expired, "r").unwrap_err(), "ticket expired");

        assert!(auth.verify("garbage", "r").is_err());
        let request = JoinRequest {
            peer: "p",
            room: "r",
            name: "x",
            ticket: None,
        };
        assert!(auth.authorize(&request).is_err());
    }

    fn claims(ticket: &str) -> Claims {
        let payload = ticket.split('.').nth(1).unwrap();
        serde_json::from_slice(&B64.decode(payload).unwrap()).unwrap()
    }

    #[test]
    fn expiry_is_wall_clock_time_plus_ttl() {
        let before = now();
        let exp = claims(&mint(SECRET, "r", "ana", Duration::from_secs(600))).exp;
        assert!(before > 1_700_000_000, "the clock reads a real date");
        assert!((before + 600..=before + 602).contains(&exp));
    }

    #[test]
    fn expiry_is_checked_against_the_clock() {
        let auth = TicketAuthorizer::new(SECRET.to_vec());
        let ticket = |exp| {
            let claims = Claims {
                room: "r".into(),
                name: "ana".into(),
                exp,
            };
            sign(SECRET, &claims)
        };
        assert_eq!(
            auth.verify(&ticket(1_000), "r").unwrap_err(),
            "ticket expired"
        );
        assert_eq!(
            auth.verify(&ticket(now()), "r").unwrap_err(),
            "ticket expired"
        );
        assert_eq!(auth.verify(&ticket(now() + 60), "r").unwrap(), "ana");
    }

    #[test]
    fn debug_output_hides_the_secret() {
        let shown = format!("{:?}", TicketAuthorizer::new(b"hunter2hunter2".to_vec()));
        assert!(shown.contains("TicketAuthorizer"));
        assert!(!shown.contains("hunter2") && !shown.contains("104"));
    }
}
