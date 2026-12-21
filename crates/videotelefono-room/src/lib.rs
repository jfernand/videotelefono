//! Room membership and signaling logic for videotelefono, independent of any
//! web framework or transport.
//!
//! An adapter (an axum server, a Lambda handler, your own framework) owns the
//! WebSocket connections. For every text frame it calls
//! [`Signaling::handle_text`], for every closed connection
//! [`Signaling::disconnect`], and delivers the returned [`Outgoing`] messages
//! to the connections they name. Room state lives behind the [`RoomStore`]
//! trait: [`MemoryStore`] for one long-running process, or
//! [`DynamoStore`] (feature `dynamodb`) when connections are held by API
//! Gateway and handlers are stateless.
//!
//! Who may join which room is decided by an [`Authorizer`]; with feature
//! `ticket`, [`ticket::TicketAuthorizer`] accepts join tickets minted by the
//! embedding application.

#![forbid(unsafe_code)]

pub use videotelefono_protocol as protocol;

mod auth;
mod config;
mod error;
mod signaling;
mod store;

pub use auth::{AllowAll, Authorizer, JoinRequest, Participant};
pub use config::{Config, DEFAULT_MAX_PEERS, DEFAULT_MAX_PRESENCE, IceProvider, MuteOthers};
pub use error::StoreError;
pub use signaling::{Outgoing, Signaling};
pub use store::{JoinOutcome, Left, Member, Ring, RingStart, RoomStore};

#[cfg(feature = "memory")]
mod memory;
#[cfg(feature = "memory")]
pub use memory::MemoryStore;

#[cfg(feature = "dynamodb")]
mod dynamodb;
/// The SDK version [`DynamoStore`] is built against, to construct its client.
#[cfg(feature = "dynamodb")]
pub use aws_sdk_dynamodb;
#[cfg(feature = "dynamodb")]
pub use dynamodb::DynamoStore;

#[cfg(feature = "ticket")]
pub mod ticket;

#[cfg(feature = "turn")]
pub mod turn;

#[cfg(feature = "env")]
pub mod env;
