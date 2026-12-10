//! Versioned data shared by the journal, agent executor, and local clients.
//!
//! Environment values never belong in these types. Only opaque references to
//! the private environment store may cross the journal/client boundary.

mod agent;
mod appearance;
mod capacity;
mod chat_models;
mod command;
mod goal;
mod ids;
mod journal;
mod lifecycle;
mod live;
mod message;
mod protocol;
mod transfer;

pub use agent::*;
pub use appearance::Appearance;
pub use capacity::*;
pub use chat_models::*;
pub use command::*;
pub use goal::*;
pub use ids::*;
pub use journal::*;
pub use lifecycle::*;
pub use live::*;
pub use message::*;
pub use protocol::*;
pub use transfer::*;

pub const JOURNAL_VERSION: u32 = 1;
/// Version 3 added chat deletion, transfer, and extension requests and the
/// journal events they write, which earlier clients cannot decode.
///
/// Capacity requests did not change it: an older daemon answers one with a
/// decodable `invalid_request`, a newer client reads an older daemon's
/// engine status without the probe, and an older client ignores it. A bump
/// would instead refuse every request between a new client and an older
/// daemon.
pub const PROTOCOL_VERSION: u32 = 3;
/// Lifecycle requests must also work while replacing the previous executable.
pub const LIFECYCLE_PROTOCOL_VERSION: u32 = 1;

/// Milliseconds since the Unix epoch; supplied by the caller for deterministic tests.
pub type TimestampMs = u64;
/// Revision of one explicitly named resource, not a global event cursor.
pub type Revision = u64;
/// Durable audit-log cursor. Zero means before the first event.
pub type EventSequence = u64;
/// A sequence local to a single recipient mailbox. Zero means no messages.
pub type MailSequence = u64;
