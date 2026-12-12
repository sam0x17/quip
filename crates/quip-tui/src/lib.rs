//! Upstream-inspired terminal client. Execution always belongs to the daemon.

mod agent_lines;
mod agents;
mod app;
/// The headless client the performance harness drives (hidden and unstable).
#[cfg(feature = "bench")]
#[doc(hidden)]
pub use app::bench;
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
mod row_source;
pub mod settings;
mod terminal;
mod theme;
pub mod theme_files;
mod transcript;
pub mod update_prompt;

pub use agent_lines::resume_badges;
pub use theme::setting::parse_use_theme;

use quip_runtime::{RuntimePaths, chat_setup::PreparedSetup};
use quip_types::SessionId;
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Debug)]
pub enum LaunchMode {
    New {
        ephemeral: bool,
        cwd: PathBuf,
        initial_prompt: Option<quip_runtime::prompt::UserPrompt>,
    },
    Resume {
        session: Option<SessionId>,
    },
    Continue {
        cwd: PathBuf,
    },
}

/// What a terminal client opens, and the launch flags it applies there.
#[derive(Clone, Debug)]
pub struct Launch {
    pub mode: LaunchMode,
    /// `--model` and `--thinking`, resolved before the terminal starts. The
    /// first chat the client attaches to gets them: the new, resumed or
    /// continued chat, or the one chosen in the picker.
    pub setup: PreparedSetup,
}

impl From<LaunchMode> for Launch {
    fn from(mode: LaunchMode) -> Self {
        Self {
            mode,
            setup: PreparedSetup::default(),
        }
    }
}

/// Theme options for one run of the terminal client, as the upstream `--theme`, `--use-theme` and
/// `--no-themes` set them. None of them is saved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Presentation {
    /// Theme files or directories to load after every other theme source, in order. A name
    /// another source already defined keeps that source's theme. Each path is trimmed, a
    /// leading `~` expands and a relative path starts at the working directory, as the upstream
    /// resource loader reads them, every time the themes load.
    pub theme_paths: Vec<PathBuf>,
    /// The theme setting for this run, a name or `light/dark`, in place of the saved one, as
    /// [`parse_use_theme`] accepts it. Saving a theme chosen in `/settings` ends it.
    pub use_theme: Option<String>,
    /// Load no themes from `theme_paths` or the theme directories. `theme_paths` above still
    /// load.
    pub no_themes: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerminalMode {
    #[default]
    Fullscreen,
    Regular,
}

impl From<quip_types::TuiMode> for TerminalMode {
    fn from(mode: quip_types::TuiMode) -> Self {
        match mode {
            quip_types::TuiMode::Fullscreen => Self::Fullscreen,
            quip_types::TuiMode::Regular => Self::Regular,
        }
    }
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
    /// The upstream error for a launch that cannot continue, with its own `Error: `
    /// prefix. Upstream prints it in red on stderr and exits 1.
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
    app::run(
        paths,
        mode.into(),
        Some(TerminalMode::Fullscreen),
        None,
        Presentation::default(),
    )
    .await
}

/// Run chat with a provider for global settings and this run's theme
/// options. `terminal` is the layout the command line asked for; without one,
/// chat uses the saved `[ui].tui_mode`, and fullscreen when the settings
/// cannot be read.
pub async fn run_with_settings(
    paths: RuntimePaths,
    launch: Launch,
    terminal: Option<TerminalMode>,
    source: Arc<dyn settings::Source>,
    presentation: Presentation,
) -> Result<(), TuiError> {
    app::run(paths, launch, terminal, Some(source), presentation).await
}

/// Identify a slash command that a prompt template can provide: a
/// [`quip_runtime::turn::template_candidate`] that names none of the
/// terminal's built-in commands.
pub fn prompt_template_name(input: &str) -> Option<&str> {
    quip_runtime::turn::template_candidate(input).filter(|name| !app::completion::is_builtin(name))
}
