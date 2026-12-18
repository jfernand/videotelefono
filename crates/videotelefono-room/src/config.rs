use std::{fmt, sync::Arc};

use videotelefono_protocol::IceServer;

use crate::{AllowAll, Authorizer};

pub const DEFAULT_MAX_PEERS: usize = 8;
/// Connections per presence space.
pub const DEFAULT_MAX_PRESENCE: usize = 256;

/// Supplies the ICE servers a newly joined peer should use.
pub trait IceProvider: Send + Sync {
    fn ice_servers(&self, peer: &str) -> Vec<IceServer>;
}

/// A fixed list, e.g. public STUN servers. Empty works on a single LAN.
impl IceProvider for Vec<IceServer> {
    fn ice_servers(&self, _peer: &str) -> Vec<IceServer> {
        self.clone()
    }
}

#[derive(Clone)]
pub struct Config {
    pub max_peers: usize,
    /// Capacity of each presence space, in connections.
    pub max_presence: usize,
    pub authorizer: Arc<dyn Authorizer>,
    pub ice: Arc<dyn IceProvider>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_peers: DEFAULT_MAX_PEERS,
            max_presence: DEFAULT_MAX_PRESENCE,
            authorizer: Arc::new(AllowAll),
            ice: Arc::new(Vec::<IceServer>::new()),
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("max_peers", &self.max_peers)
            .field("max_presence", &self.max_presence)
            .finish_non_exhaustive()
    }
}
