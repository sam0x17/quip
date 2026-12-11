//! Pi-inspired terminal client. Execution always belongs to the daemon.

mod agent_lines;
mod agents;
mod app;
mod clipboard;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use clipboard::macos::write_macos_clipboard;
mod editor;
pub mod external_editor;
mod goal;
mod keymap;
mod markdown;
mod network;
mod palette;
mod presentation;
pub mod settings;
mod terminal;
mod theme;
mod transcript;
pub mod update_prompt;

pub use agent_lines::resume_badges;

use quip_runtime::{RuntimePaths, chat_setup::PreparedSetup};
use quip_types::SessionId;
use std::{path::PathBuf, sync::Arc};

/// The chat a terminal client opens first. A launch's `initial_prompt` goes
/// to that chat once it is shown and the chat flags have applied, as if it
/// was typed there: the new chat, the chat `--session` names or
/// `--continue` finds, or the chat chosen in the startup picker.
#[derive(Clone, Debug)]
pub enum LaunchMode {
    New {
        ephemeral: bool,
        cwd: PathBuf,
        initial_prompt: Option<quip_runtime::prompt::UserPrompt>,
    },
    /// The chat `session` names, or the startup picker without one.
    Resume {
        session: Option<SessionId>,
        initial_prompt: Option<quip_runtime::prompt::UserPrompt>,
    },
    /// The most recent root chat in `cwd`, or a new chat there when it has
    /// none.
    Continue {
        cwd: PathBuf,
        initial_prompt: Option<quip_runtime::prompt::UserPrompt>,
    },
}

/// What a terminal client opens, and the launch flags it applies there.
#[derive(Clone, Debug)]
pub struct Launch {
    pub mode: LaunchMode,
    /// The chat flags, resolved before the terminal starts. The first chat
    /// the client shows gets them: the new, resumed or continued chat, or
    /// the one chosen in the picker. Each root chat that `/new`, `/fork`,
    /// `/clone`, `/resume`, the picker or `/import` opens later gets them
    /// again, all but the name. Default flags still apply, so a chat that
    /// keeps a saved tool selection says so.
    pub setup: PreparedSetup,
    /// Warnings from resolving the flags, such as a model pattern's, shown
    /// after the first chat with the warnings applying them gives.
    pub warnings: Vec<String>,
}

impl From<LaunchMode> for Launch {
    fn from(mode: LaunchMode) -> Self {
        Self {
            mode,
            setup: PreparedSetup::default(),
            warnings: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerminalMode {
    #[default]
    Fullscreen,
    Regular,
}

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Runtime(#[from] quip_runtime::RuntimeError),
    #[error("{0}")]
    Message(String),
    /// No daemon answered when the chat opened.
    #[error("{0}")]
    Unreachable(String),
    /// Pi's error for a launch that cannot continue, with its own `Error: `
    /// prefix. Pi prints it in red on stderr and exits 1.
    #[error("{0}")]
    Failure(String),
}

impl From<quip_types::ProtocolError> for TuiError {
    fn from(value: quip_types::ProtocolError) -> Self {
        Self::Runtime(quip_runtime::RuntimeError::Remote(value))
    }
}

/// Attach a terminal without moving model/tool ownership into the client.
/// Returning or dropping this future detaches; an explicit pause is separate.
pub async fn run(paths: RuntimePaths, mode: LaunchMode) -> Result<(), TuiError> {
    app::run(paths, mode.into(), TerminalMode::Fullscreen, None).await
}

/// Run chat with the selected terminal layout and a provider for global settings.
pub async fn run_with_settings(
    paths: RuntimePaths,
    launch: Launch,
    terminal: TerminalMode,
    source: Arc<dyn settings::Source>,
) -> Result<(), TuiError> {
    app::run(paths, launch, terminal, Some(source)).await
}

/// Identify a slash command that a prompt template can provide: a
/// [`quip_runtime::turn::template_candidate`] that names none of the
/// terminal's built-in commands.
pub fn prompt_template_name(input: &str) -> Option<&str> {
    quip_runtime::turn::template_candidate(input).filter(|name| !app::completion::is_builtin(name))
}
