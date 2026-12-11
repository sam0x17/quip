//! Agent execution, goals, and coordination for Quip.

pub mod bridge;
pub mod compaction;
pub mod context;
pub mod executor;
pub mod goals;
pub mod interchange;
pub mod redact;
pub mod untrusted;
pub use quip_secrets as secrets;
