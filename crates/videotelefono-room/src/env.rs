//! Builds a [`Config`] from environment variables, shared by the bundled
//! server and Lambda binaries.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `VT_MAX_PEERS` | Room capacity (default 8) |
//! | `VT_PRESENCE_MAX` | Connections per presence space (default 256) |
//! | `VT_MUTE_OTHERS` | Who may mute other call members: `everyone` (default) or `nobody` |
//! | `VT_TICKET_SECRET` | Joins need a ticket signed with this secret ([`TicketAuthorizer`]), at least 16 bytes. Unset: anyone may join |
//! | `VT_STUN_URLS` | Comma-separated `stun:` URLs |
//! | `VT_TURN_URLS` | Comma-separated `turn:`/`turns:` URLs; requires `VT_TURN_SECRET` and `VT_TICKET_SECRET` |
//! | `VT_TURN_SECRET` | Shared secret configured on the TURN server |
//! | `VT_TURN_TTL_SECS` | TURN credential lifetime (default 86400) |
//!
//! A variable that is set but blank is an error rather than "unset", so a
//! deployment that fails to fill in a secret does not silently run open.

use std::{sync::Arc, time::Duration};

use videotelefono_protocol::IceServer;

use crate::{
    AllowAll, Authorizer, Config, DEFAULT_MAX_PEERS, DEFAULT_MAX_PRESENCE, IceProvider, MuteOthers,
    ticket::TicketAuthorizer, turn::TurnRest,
};

pub const MIN_SECRET_BYTES: usize = 16;
const DEFAULT_TURN_TTL_SECS: u64 = 86_400;

/// A [`Config`] and what was decided while building it.
#[derive(Debug)]
pub struct EnvConfig {
    pub config: Config,
    /// Whether joins require tickets.
    pub tickets_required: bool,
}

pub fn config_from_env() -> Result<EnvConfig, String> {
    config_from(|name| std::env::var(name).ok())
}

/// Like [`config_from_env`], reading variables through `lookup`.
pub fn config_from(lookup: impl Fn(&str) -> Option<String>) -> Result<EnvConfig, String> {
    let env = Env(&lookup);
    let secret = env.secret("VT_TICKET_SECRET")?;
    let tickets_required = secret.is_some();
    let ice = env.ice(tickets_required)?;
    let authorizer: Arc<dyn Authorizer> = match secret {
        Some(secret) => Arc::new(TicketAuthorizer::new(secret)),
        None => Arc::new(AllowAll),
    };
    let config = Config {
        max_peers: env.count("VT_MAX_PEERS", DEFAULT_MAX_PEERS)?,
        max_presence: env.count("VT_PRESENCE_MAX", DEFAULT_MAX_PRESENCE)?,
        mute_others: env.mute_others()?,
        authorizer,
        ice,
    };
    Ok(EnvConfig {
        config,
        tickets_required,
    })
}

struct Env<'a>(&'a dyn Fn(&str) -> Option<String>);

impl Env<'_> {
    /// `None` if unset; an error if set but blank.
    fn var(&self, name: &str) -> Result<Option<String>, String> {
        match (self.0)(name) {
            Some(value) if value.trim().is_empty() => Err(format!("{name} is set but empty")),
            value => Ok(value),
        }
    }

    fn list(&self, name: &str) -> Result<Vec<String>, String> {
        let value = self.var(name)?.unwrap_or_default();
        let items = value.split(',').map(str::trim).filter(|s| !s.is_empty());
        Ok(items.map(str::to_owned).collect())
    }

    fn number(&self, name: &str, default: u64) -> Result<u64, String> {
        match self.var(name)? {
            Some(value) => value
                .trim()
                .parse()
                .map_err(|_| format!("{name} must be a whole number, got {value:?}")),
            None => Ok(default),
        }
    }

    fn secret(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
        match self.var(name)? {
            Some(value) if value.len() < MIN_SECRET_BYTES => {
                Err(format!("{name} must be at least {MIN_SECRET_BYTES} bytes"))
            }
            value => Ok(value.map(String::into_bytes)),
        }
    }

    fn mute_others(&self) -> Result<MuteOthers, String> {
        match self.var("VT_MUTE_OTHERS")?.as_deref().map(str::trim) {
            None | Some("everyone") => Ok(MuteOthers::Everyone),
            Some("nobody") => Ok(MuteOthers::Nobody),
            Some(other) => Err(format!(
                "VT_MUTE_OTHERS must be everyone or nobody, got {other:?}"
            )),
        }
    }

    /// A capacity: a whole number of at least 1.
    fn count(&self, name: &str, default: usize) -> Result<usize, String> {
        match self.number(name, default as u64)? {
            0 => Err(format!("{name} must be at least 1")),
            max => usize::try_from(max).map_err(|_| format!("{name} is too large")),
        }
    }

    fn ice(&self, tickets_required: bool) -> Result<Arc<dyn IceProvider>, String> {
        let stun_urls = self.list("VT_STUN_URLS")?;
        let turn_urls = self.list("VT_TURN_URLS")?;
        if turn_urls.is_empty() {
            return Ok(Arc::new(stun_only(stun_urls)));
        }
        if !tickets_required {
            // Otherwise anyone could join and collect relay credentials.
            return Err("VT_TURN_URLS requires VT_TICKET_SECRET".to_owned());
        }
        let secret = self
            .secret("VT_TURN_SECRET")?
            .ok_or("VT_TURN_URLS is set but VT_TURN_SECRET is not")?;
        let ttl = self.number("VT_TURN_TTL_SECS", DEFAULT_TURN_TTL_SECS)?;
        Ok(Arc::new(TurnRest {
            stun_urls,
            turn_urls,
            secret,
            ttl: Duration::from_secs(ttl),
        }))
    }
}

fn stun_only(urls: Vec<String>) -> Vec<IceServer> {
    if urls.is_empty() {
        return Vec::new();
    }
    vec![IceServer {
        urls,
        username: None,
        credential: None,
    }]
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{JoinRequest, ticket::mint};

    const SECRET: &str = "0123456789abcdef";

    fn build(vars: &[(&str, &str)]) -> Result<EnvConfig, String> {
        config_from(|name| {
            let found = vars.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| (*value).to_owned())
        })
    }

    fn join<'a>(ticket: Option<&'a str>) -> JoinRequest<'a> {
        JoinRequest {
            peer: "p",
            room: "r",
            name: "typed",
            ticket,
        }
    }

    #[test]
    fn defaults_are_open_and_lan_only() {
        let env = build(&[]).unwrap();
        assert!(!env.tickets_required);
        assert_eq!(env.config.max_peers, DEFAULT_MAX_PEERS);
        assert!(env.config.ice.ice_servers("p").is_empty());
        assert_eq!(
            env.config.authorizer.authorize(&join(None)).unwrap().name,
            "typed"
        );
    }

    #[test]
    fn ticket_secret_turns_on_ticket_checks() {
        let env = build(&[("VT_TICKET_SECRET", SECRET)]).unwrap();
        assert!(env.tickets_required);
        let authorizer = &env.config.authorizer;
        assert!(authorizer.authorize(&join(None)).is_err());
        let ticket = mint(SECRET.as_bytes(), "r", "ana", Duration::from_secs(60));
        assert_eq!(
            authorizer.authorize(&join(Some(&ticket))).unwrap().name,
            "ana"
        );
    }

    #[test]
    fn blank_or_short_secrets_are_errors_not_open_access() {
        assert!(build(&[("VT_TICKET_SECRET", "")]).is_err());
        assert!(build(&[("VT_TICKET_SECRET", "   ")]).is_err());
        assert!(
            build(&[("VT_STUN_URLS", "  ")])
                .unwrap_err()
                .contains("empty")
        );
        assert!(build(&[("VT_TICKET_SECRET", "0123456789abcde")]).is_err());
        let turn = [("VT_TICKET_SECRET", SECRET), ("VT_TURN_URLS", "turn:t")];
        assert!(build(&[turn[0], turn[1], ("VT_TURN_SECRET", "short")]).is_err());
        assert!(build(&turn).unwrap_err().contains("VT_TURN_SECRET"));
    }

    #[test]
    fn max_peers_is_validated() {
        assert_eq!(
            build(&[("VT_MAX_PEERS", " 3 ")]).unwrap().config.max_peers,
            3
        );
        assert_eq!(build(&[("VT_MAX_PEERS", "1")]).unwrap().config.max_peers, 1);
        assert!(build(&[("VT_MAX_PEERS", "0")]).is_err());
        assert!(build(&[("VT_MAX_PEERS", "many")]).is_err());
        let presence = |v| build(&[("VT_PRESENCE_MAX", v)]).map(|e| e.config.max_presence);
        assert_eq!(
            build(&[]).unwrap().config.max_presence,
            DEFAULT_MAX_PRESENCE
        );
        assert_eq!(presence("20"), Ok(20));
        assert!(presence("0").is_err());
        let mute = |v| build(&[("VT_MUTE_OTHERS", v)]).map(|e| e.config.mute_others);
        assert_eq!(build(&[]).unwrap().config.mute_others, MuteOthers::Everyone);
        assert_eq!(mute(" nobody "), Ok(MuteOthers::Nobody));
        assert_eq!(mute("everyone"), Ok(MuteOthers::Everyone));
        assert!(mute("admins").is_err());
    }

    #[test]
    fn stun_and_turn_servers() {
        let env = build(&[("VT_STUN_URLS", "stun:a, stun:b,,")]).unwrap();
        let servers = env.config.ice.ice_servers("p");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].urls, ["stun:a", "stun:b"]);
        assert_eq!(servers[0].credential, None);

        let open_relay = build(&[("VT_TURN_URLS", "turn:t"), ("VT_TURN_SECRET", SECRET)]);
        assert!(open_relay.unwrap_err().contains("VT_TICKET_SECRET"));

        let vars = [
            ("VT_TICKET_SECRET", SECRET),
            ("VT_STUN_URLS", "stun:a"),
            ("VT_TURN_URLS", "turn:t"),
            ("VT_TURN_SECRET", SECRET),
            ("VT_TURN_TTL_SECS", "60"),
        ];
        let servers = build(&vars).unwrap().config.ice.ice_servers("p");
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[1].urls, ["turn:t"]);
        assert!(servers[1].username.as_deref().unwrap().ends_with(":p"));
        assert!(build(&[vars[0], vars[2], vars[3], ("VT_TURN_TTL_SECS", "x")]).is_err());
    }
}
