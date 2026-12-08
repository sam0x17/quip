//! Pi-inspired terminal client. Execution always belongs to the daemon.

mod app;
mod editor;
mod markdown;
mod network;
mod terminal;
mod transcript;

use quip_runtime::RuntimePaths;
use quip_types::SessionId;
use std::path::PathBuf;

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
    Runtime(#[from] quip_runtime::RuntimeError),
    #[error("{0}")]
    Message(String),
}

impl From<quip_types::ProtocolError> for TuiError {
    fn from(value: quip_types::ProtocolError) -> Self {
        Self::Runtime(quip_runtime::RuntimeError::Remote(value))
    }
}

/// Attach a terminal without moving model/tool ownership into the client.
/// Returning or dropping this future detaches; an explicit pause is separate.
pub async fn run(paths: RuntimePaths, mode: LaunchMode) -> Result<(), TuiError> {
    app::run(paths, mode).await
}
