//! Per-user daemon and bounded local IPC transport.

#[cfg(not(unix))]
compile_error!("strapon-runtime currently supports macOS and Linux");

mod environment;
mod framing;
mod paths;

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "server")]
mod execution;
#[cfg(feature = "server")]
mod journal;
#[cfg(feature = "server")]
mod live;
#[cfg(feature = "server")]
mod preparation;
#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
mod state;

#[cfg(feature = "client")]
pub use client::{Client, proxy_rpc};
pub use environment::EnvironmentStore;
#[cfg(feature = "server")]
pub use execution::ExecutionConfig;
pub use paths::RuntimePaths;
#[cfg(feature = "server")]
pub use server::{serve, serve_with_executor};
#[cfg(feature = "server")]
pub use state::StateGuard;

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid local protocol data: {0}")]
    Json(#[from] serde_json::Error),
    #[error("local protocol frame exceeds the size limit")]
    FrameTooLarge,
    #[error("local peer belongs to another user")]
    ForeignPeer,
    #[error("{0}")]
    State(String),
    #[error(transparent)]
    Remote(#[from] strapon_types::ProtocolError),
    #[error("daemon worker stopped")]
    WorkerStopped,
}

pub type Result<T> = std::result::Result<T, RuntimeError>;

pub fn now_ms() -> strapon_types::TimestampMs {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}
