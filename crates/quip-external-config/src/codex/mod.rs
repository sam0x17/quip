//! Codex: `CODEX_HOME`, configuration layers, the provider, the model
//! catalog, the models Quip lists, the context-window formula of Codex 0.175
//! and the transport rule (direct or the Codex pipe); with the `credentials`
//! feature, the provider's endpoint and credential and the destination
//! guards.

pub mod catalog;
#[cfg(feature = "credentials")]
pub mod credentials;
#[cfg(feature = "credentials")]
pub mod guards;
pub mod layers;
pub mod login;
pub mod models;
pub mod provider;
pub mod transport;

use crate::{DirSource, EnvView, FileKind, Fs, HomeError, home_dir, label};
use std::path::PathBuf;

/// The Codex version the layer, provider and window rules were checked
/// against.
pub const TESTED_CODEX_VERSION: &str = "0.175.0";

/// The oldest Codex whose configuration Quip reads without a drift notice
/// (EP §4.7).
pub const MIN_CODEX_VERSION: &str = "0.170.0";

/// Codex's home directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexHome {
    pub path: PathBuf,
    pub source: DirSource,
}

/// Codex's rule: `CODEX_HOME`, when set and not empty, must name an existing
/// directory and is canonicalized; there is no fallback. Unset means
/// `$HOME/.codex`, which may not exist.
pub fn home(env: &EnvView, fs: &dyn Fs) -> Result<CodexHome, HomeError> {
    if let Some(value) = env.non_empty("CODEX_HOME") {
        let path = PathBuf::from(value);
        let missing = || HomeError::CodexHomeMissing {
            path: label(&path, env),
        };
        if !matches!(fs.kind(&path), Ok(FileKind::Directory)) {
            return Err(missing());
        }
        let canonical = fs.canonicalize(&path).map_err(|_| missing())?;
        return Ok(CodexHome {
            path: canonical,
            source: DirSource::Variable,
        });
    }
    home_dir(env)
        .map(|home| CodexHome {
            path: home.join(".codex"),
            source: DirSource::HomeDefault,
        })
        .ok_or(HomeError::NoHome {
            variable: "CODEX_HOME",
        })
}
