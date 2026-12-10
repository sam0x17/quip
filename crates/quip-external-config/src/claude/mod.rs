//! Claude Code: the config directory, settings layers, the effective
//! environment, models and windows, the explicit `auth status` check and the
//! transport rule.

pub mod auth_status;
#[cfg(feature = "credentials")]
pub mod credentials;
pub mod env;
pub mod knobs;
pub mod models;
pub mod settings;
pub mod transport;
pub mod windows;

use crate::{DirSource, EnvView, HomeError, home_dir};
use std::path::PathBuf;

/// Claude Code's configuration directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeConfigDir {
    pub path: PathBuf,
    pub source: DirSource,
}

/// `CLAUDE_CONFIG_DIR` when set and not empty, else `$HOME/.claude`. The
/// directory may not exist; callers decide what that means. A relative
/// `CLAUDE_CONFIG_DIR` is returned as given: this crate knows no working
/// folder, so callers that need an absolute path resolve it against theirs.
pub fn config_dir(env: &EnvView) -> Result<ClaudeConfigDir, HomeError> {
    if let Some(dir) = env.non_empty("CLAUDE_CONFIG_DIR") {
        return Ok(ClaudeConfigDir {
            path: PathBuf::from(dir),
            source: DirSource::Variable,
        });
    }
    home_dir(env)
        .map(|home| ClaudeConfigDir {
            path: home.join(".claude"),
            source: DirSource::HomeDefault,
        })
        .ok_or(HomeError::NoHome {
            variable: "CLAUDE_CONFIG_DIR",
        })
}
