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

/// The Codex version whose source the layer, provider and window rules
/// follow, and whose behaviour `fixtures/codex-0.175.0` and the fake `codex`
/// record.
pub const FIXTURE_CODEX_VERSION: &str = "0.175.0";

/// The Codex versions whose configuration reading Quip calls tested, oldest
/// first: `quip provider check`'s version line and the real-binary profiles
/// gate's `checked_with` (`fixtures/codex-0.175.0/profiles.json`) share it.
/// 0.175.0 is [`FIXTURE_CODEX_VERSION`]; on 0.177.3 the profiles gate passed
/// against the real binary, offline. A newer version gets an "untested"
/// note. The Codex pipe keeps its own list, of the versions its calibration
/// gate passed on (CP §12.3).
pub const TESTED_CODEX_VERSIONS: &[&str] = &[FIXTURE_CODEX_VERSION, "0.177.3"];

/// The newest of [`TESTED_CODEX_VERSIONS`].
pub const NEWEST_TESTED_CODEX_VERSION: &str =
    TESTED_CODEX_VERSIONS[TESTED_CODEX_VERSIONS.len() - 1];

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
