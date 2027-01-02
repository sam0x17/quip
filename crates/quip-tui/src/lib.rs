//! Upstream-inspired terminal client. Execution always belongs to the daemon.

mod agent_lines;
mod agents;
mod app;
/// The headless client the performance harness drives (hidden and unstable).
#[cfg(feature = "bench")]
#[doc(hidden)]
pub use app::bench;
mod clipboard;
pub mod dashboard;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use clipboard::macos::write_macos_clipboard;
mod editor;
pub mod external_editor;
mod goal;
mod images;
mod keymap;
mod links;
mod markdown;
mod network;
mod palette;
pub mod presentation;
mod probe_eta;
mod row_source;
pub mod settings;
mod terminal;
mod terminal_caps;
mod theme;
pub mod theme_files;
mod transcript;
pub mod update_prompt;

pub use agent_lines::resume_badges;
#[cfg(feature = "native-secrets")]
pub use app::run_native_secrets;
pub use app::upgrade::{Drafts, Reopen};
pub use probe_eta::{PROBE_QUIET_SECONDS, probe_eta_text};
pub use theme::setting::parse_use_theme;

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
    /// The caller must first release any terminal or SSH resources.
    #[error("Reopening with the updated Quip client…")]
    Reopen(Box<Reopen>),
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
        ClientOptions::default(),
    )
    .await
}

/// Connect to the remote daemon via a private local socket. A local
/// settings source would edit the wrong installation.
pub async fn run_connected(
    paths: RuntimePaths,
    session: Option<SessionId>,
    terminal: Option<TerminalMode>,
) -> Result<(), TuiError> {
    run_connected_with_login(paths, session, terminal, None).await
}

/// Requests a foreground SSH login. The supervisor signals when OpenSSH
/// has released the terminal. Credentials never pass through this channel.
pub struct SshLogin {
    pub request: tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<()>>,
    /// Read only the local terminal's keybindings here. The socket and
    /// daemon settings remain isolated from the local installation.
    pub keybindings_dir: PathBuf,
}

/// Attach to a remote chat with optional interactive reauthentication.
pub async fn run_connected_with_login(
    paths: RuntimePaths,
    session: Option<SessionId>,
    terminal: Option<TerminalMode>,
    login: Option<SshLogin>,
) -> Result<(), TuiError> {
    run_connected_with_gpus(paths, session, terminal, login, None).await
}

/// Attach with an optional host-scoped GPU editor, independent of local preferences.
pub async fn run_connected_with_gpus(
    paths: RuntimePaths,
    session: Option<SessionId>,
    terminal: Option<TerminalMode>,
    login: Option<SshLogin>,
    gpus: Option<Arc<settings::GpuOpen>>,
) -> Result<(), TuiError> {
    let mode = LaunchMode::Resume {
        session,
        initial_prompt: None,
    };
    app::run(
        paths,
        mode.into(),
        terminal,
        ClientOptions {
            login,
            gpus,
            ..Default::default()
        },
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
    app::run(
        paths,
        launch,
        terminal,
        ClientOptions {
            source: Some(source),
            presentation,
            ..Default::default()
        },
    )
    .await
}

/// What a terminal launch says when it could not reach the daemon, or
/// waited for it and gave up: the error, as the chat's own launch reports
/// it, so a step the CLI runs before the chat opens exits as the chat
/// would. A missing daemon, or one that does not accept within the
/// attempt's limit, is `Unreachable` (exit 8).
pub fn launch_unavailable(
    paths: &RuntimePaths,
    error: quip_runtime::daemon_state::DaemonUnavailableOr,
) -> TuiError {
    network::binding::launch_unavailable(paths, error)
}

/// Identify a slash command that a prompt template can provide: a
/// [`quip_runtime::turn::template_candidate`] that names none of the
/// terminal's built-in commands.
pub fn prompt_template_name(input: &str) -> Option<&str> {
    quip_runtime::turn::template_candidate(input).filter(|name| !app::completion::is_builtin(name))
}

/// Check a replacement from the local installation off the UI thread.
pub type ClientVerifier = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// Start an explicit installation check and report locally generated notices.
/// The last sender closes when all requested checks have settled.
pub type UpdateCheck = Arc<dyn Fn() -> tokio::sync::watch::Receiver<String> + Send + Sync>;

/// The launching client's local profile owns dismissals, including over SSH.
/// Editions advance independently of the package version on source installs.
pub trait UpdateNotesStore: Send + Sync {
    fn dismissed_through(&self) -> Result<u64, String>;
    fn dismiss_through(&self, edition: u64) -> Result<(), String>;
}

/// Terminal launch services.
#[derive(Default)]
pub struct ClientOptions {
    pub update_notes: Option<Arc<dyn UpdateNotesStore>>,
    pub source: Option<Arc<dyn settings::Source>>,
    pub presentation: Presentation,
    pub login: Option<SshLogin>,
    /// Shell-quoted local SSH invocation without the original chat selector.
    /// Display only. The active session ID is added when showing a hint.
    pub connect_command: Option<String>,
    pub gpus: Option<Arc<settings::GpuOpen>>,
    /// Available only over an authenticated connection to the settings host.
    pub remote_settings: Option<Arc<settings::RemoteSettings>>,
    /// Local updates and recovery after a protocol refusal on either host.
    pub updated_client: Option<ClientVerifier>,
    /// Available to ordinary interactive clients launched online.
    pub manual_update: Option<UpdateCheck>,
    /// Optional replacement of a working SSH client. The caller must also
    /// confirm compatibility with the daemon on this connection.
    pub remote_refresh: Option<ClientVerifier>,
    /// Short, locally generated update notices from the SSH connection.
    /// The terminal never needs to read the remote service's files.
    pub update_status: Option<tokio::sync::watch::Receiver<Option<String>>>,
    /// This client was launched from this daemon's registered generation.
    pub registered_client: bool,
    pub drafts: Option<Drafts>,
}

fn reconnect_hint(command: Option<&str>, session: SessionId) -> String {
    let command = command
        .filter(|text| !text.contains(char::is_control))
        .unwrap_or("quip connect HOST");
    format!("{command} {session}")
}

impl ClientOptions {
    pub async fn open(
        self,
        paths: RuntimePaths,
        launch: Launch,
        terminal: Option<TerminalMode>,
    ) -> Result<(), TuiError> {
        app::run(paths, launch, terminal, self).await
    }
}
