//! Pi-inspired terminal client. Execution always belongs to the daemon.

mod app;
mod editor;
mod markdown;
mod network;
mod terminal;
mod transcript;

use std::path::PathBuf;
use strapon_runtime::RuntimePaths;
use strapon_types::SessionId;

#[derive(Clone, Debug)]
pub enum LaunchMode {
    New {
        cwd: PathBuf,
        initial_prompt: Option<String>,
    },
    Resume {
        session: Option<SessionId>,
    },
    Continue {
        cwd: PathBuf,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Runtime(#[from] strapon_runtime::RuntimeError),
    #[error("{0}")]
    Message(String),
}

impl From<strapon_types::ProtocolError> for TuiError {
    fn from(value: strapon_types::ProtocolError) -> Self {
        Self::Runtime(strapon_runtime::RuntimeError::Remote(value))
    }
}

/// Attach a terminal without moving model/tool ownership into the client.
/// Returning or dropping this future detaches; an explicit pause is separate.
pub async fn run(paths: RuntimePaths, mode: LaunchMode) -> Result<(), TuiError> {
    app::run(paths, mode).await
}
