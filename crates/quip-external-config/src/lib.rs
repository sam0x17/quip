//! What the user's Claude Code and Codex would pick up, resolved without
//! credentials.
//!
//! Every resolver is a pure function over injected inputs: [`Fs`] for file
//! reads, [`EnvView`] for the environment and [`Spawner`] for the three
//! allowlisted version and catalog commands. The crate reads no environment of
//! its own and has no clock, no Tokio and no HTTP.
//!
//! Configuration files are read through allowlists. Keys that can hold
//! credentials are skipped unread, and parse errors are reduced to
//! [`ConfigError`] values that never carry source text.
//!
//! The `credentials` feature adds credential selection for the external
//! providers: `Secret`, `claude::credentials`, the settings pass that
//! reads credential `env` entries straight into secrets, and the credential
//! commands with their cache (`command`), which run only on the request
//! path. Client builds (the TUI and the runtime's `client` feature) never
//! enable it.

pub mod capacity;
pub mod claude;
pub mod codex;
#[cfg(feature = "credentials")]
pub mod command;
mod error;
pub mod guidance;
mod io;
pub mod scrub;
#[cfg(feature = "credentials")]
pub mod secret;
pub mod spawn;

pub use error::{ConfigError, ConfigErrorKind, HomeError, PathLabel, ProfileLabel};
pub use io::{EnvView, FileKind, Fs, Platform, ReadError, RealFs, RootedFs};
#[cfg(feature = "credentials")]
pub use secret::Secret;
pub use spawn::{
    CliQuery, ExplicitOutput, ExplicitQuery, ProcessSpawner, SpawnError, SpawnOutput, Spawner,
};

use std::path::{Path, PathBuf};

/// A note for the user about configuration Quip saw but did not apply. The
/// text holds labels (paths and key names), never values.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Notice {
    /// A stable reason code, such as `claude.project_settings_ignored`.
    pub code: &'static str,
    /// The rendered guidance text.
    pub text: String,
}

/// Where a configuration directory came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DirSource {
    /// The tool's own variable (`CLAUDE_CONFIG_DIR` or `CODEX_HOME`).
    Variable,
    /// The default under `HOME`.
    HomeDefault,
}

/// `HOME` from the view, when it is set to an absolute path.
pub fn home_dir(env: &EnvView) -> Option<PathBuf> {
    env.non_empty("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// A display label for `path`, with `HOME` shortened to `~`.
pub fn label(path: &Path, env: &EnvView) -> PathLabel {
    PathLabel::new(path, home_dir(env).as_deref())
}
