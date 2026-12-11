//! The state/config binding in `<state>/binding.json`.
//!
//! The first daemon to own a state directory records the canonical state and
//! config paths there, and every later daemon must use the same pair. Moving
//! the state directory or choosing another config home is an explicit offline
//! rebind (`quip daemon rebind --offline`).
//!
//! Clients read the binding without locking it, so a client that finds no
//! daemon can show the rebind command instead of a generic start failure.

use crate::{RuntimeError, RuntimePaths};
use quip_types::TimestampMs;
use serde::{Deserialize, Serialize};
use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

pub(crate) const BINDING_FILE: &str = "binding.json";
pub(crate) const MAX_BINDING_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstallationName {
    Quip,
    Strapon,
}

impl InstallationName {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Quip => "quip",
            Self::Strapon => "strapon",
        }
    }

    fn parse(application: &str) -> Option<Self> {
        [Self::Quip, Self::Strapon]
            .into_iter()
            .find(|name| name.as_str() == application)
    }
}

/// The recorded pair. Version 1 readers ignore fields they do not know, so
/// the rebind fields are optional additions to version 1.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub(crate) application: String,
    pub(crate) version: u32,
    pub(crate) state: PathBuf,
    pub(crate) config: PathBuf,
    /// The pair an offline rebind replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rebound_from: Option<BoundPaths>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rebound_at: Option<TimestampMs>,
}

/// A state directory and the config directory it is bound to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundPaths {
    pub state: PathBuf,
    pub config: PathBuf,
}

impl Binding {
    #[cfg(any(feature = "server", test))]
    pub(crate) fn new(name: InstallationName, state: PathBuf, config: PathBuf) -> Self {
        Self {
            application: name.as_str().into(),
            version: 1,
            state,
            config,
            rebound_from: None,
            rebound_at: None,
        }
    }

    /// The installation that wrote this binding, if this build can use it.
    pub(crate) fn installation(&self) -> Option<InstallationName> {
        (self.version == 1)
            .then(|| InstallationName::parse(&self.application))
            .flatten()
    }

    #[cfg(feature = "server")]
    pub(crate) fn installation_name(
        &self,
        state: &Path,
        config: &Path,
    ) -> Option<InstallationName> {
        self.installation()
            .filter(|_| self.state == state && self.config == config)
    }

    /// The paths this binding names, when they are not `state` and `config`.
    pub(crate) fn mismatch(&self, state: &Path, config: &Path) -> Option<BindingMismatch> {
        (self.state != state || self.config != config).then(|| BindingMismatch {
            bound_state: self.state.clone(),
            bound_config: self.config.clone(),
            state: state.to_owned(),
            config: config.to_owned(),
        })
    }
}

/// What a daemon starting on these directories would find in `binding.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingCheck {
    /// No binding yet; the first daemon records one.
    Absent,
    /// The binding names these directories.
    Bound,
    /// The binding names other directories, so a daemon would refuse to start.
    Mismatch(Box<BindingMismatch>),
    /// The binding cannot be used. The text names the problem, never the
    /// file's contents.
    Unusable(String),
}

/// A state directory bound to other paths than the ones a command uses.
/// Displays the offline rebind command that changes the binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingMismatch {
    pub bound_state: PathBuf,
    pub bound_config: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
}

impl BindingMismatch {
    /// The command that binds `state` to `config`.
    pub fn rebind_command(&self) -> String {
        format!(
            "quip --state-dir {} --config-dir {} daemon rebind --offline",
            shell_word(&self.state),
            shell_word(&self.config)
        )
    }
}

impl fmt::Display for BindingMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.bound_state == self.state {
            write!(
                formatter,
                "state directory {} is bound to config {} (this command uses {}).",
                self.state.display(),
                self.bound_config.display(),
                self.config.display()
            )?;
        } else {
            write!(
                formatter,
                "state directory {} was bound as {} with config {} (this command uses {}).",
                self.state.display(),
                self.bound_state.display(),
                self.bound_config.display(),
                self.config.display()
            )?;
        }
        write!(
            formatter,
            " If you moved it, stop Quip and run: {}",
            self.rebind_command()
        )
    }
}

/// Read the binding of `paths.state` without locking it or creating anything.
pub fn check(paths: &RuntimePaths) -> BindingCheck {
    let state = match fs::canonicalize(&paths.state) {
        Ok(state) => state,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return BindingCheck::Absent,
        Err(_) => return BindingCheck::Unusable("the state directory cannot be read".into()),
    };
    let binding = match read(&state) {
        Ok(Some(binding)) => binding,
        Ok(None) => return BindingCheck::Absent,
        Err(problem) => return BindingCheck::Unusable(problem.into()),
    };
    if binding.installation().is_none() {
        return BindingCheck::Unusable(NEWER_BINDING.into());
    }
    match binding.mismatch(&state, &canonical_future(&paths.config)) {
        Some(mismatch) => BindingCheck::Mismatch(Box::new(mismatch)),
        None => BindingCheck::Bound,
    }
}

/// The binding a daemon would refuse at `paths`, when `error` says that no
/// daemon listens there. A client shows its rebind command instead of
/// suggesting a start.
pub fn unreachable_mismatch(paths: &RuntimePaths, error: &RuntimeError) -> Option<BindingMismatch> {
    let RuntimeError::Io(error) = error else {
        return None;
    };
    if !matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ) {
        return None;
    }
    match check(paths) {
        BindingCheck::Mismatch(mismatch) => Some(*mismatch),
        _ => None,
    }
}

pub(crate) const NEWER_BINDING: &str =
    "this state directory's binding was written by a newer Quip; use that version";

/// The binding in a state directory, if there is one. Only a regular file
/// within the size limit is read. Errors are fixed sentences, so a damaged
/// file's bytes never reach a message.
pub(crate) fn read(state: &Path) -> Result<Option<Binding>, &'static str> {
    let path = state.join(BINDING_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() => return Err("binding.json is not a regular file"),
        Ok(metadata) if metadata.len() > MAX_BINDING_BYTES => {
            return Err("binding.json exceeds its size limit");
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("binding.json cannot be read"),
    }
    let bytes = fs::read(&path).map_err(|_| "binding.json cannot be read")?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "binding.json is not a valid binding")
}

/// The canonical form of a directory that may not exist yet: its deepest
/// existing ancestor resolved, with the missing names appended. A daemon
/// creates the directory and records exactly this path.
pub(crate) fn canonical_future(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if let Ok(canonical) = fs::canonicalize(current) {
            return missing
                .into_iter()
                .rev()
                .fold(canonical, |path, name| path.join(name));
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name);
                current = parent;
            }
            _ => return path.to_owned(),
        }
    }
}

/// A path as one POSIX shell word, quoted only when it needs to be.
pub(crate) fn shell_word(path: &Path) -> String {
    let text = path.to_string_lossy();
    let plain = !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+:@%,=".contains(&byte));
    if plain {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, symlink};

    /// An existing state directory and a config directory not created yet,
    /// both under a canonical temporary root.
    fn directories() -> (tempfile::TempDir, PathBuf, RuntimePaths) {
        let root = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(root.path()).unwrap();
        let state = canonical.join("state");
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        let paths = RuntimePaths::new(&state, canonical.join("config")).unwrap();
        (root, canonical, paths)
    }

    fn write(paths: &RuntimePaths, binding: &Binding) {
        fs::write(
            paths.state.join(BINDING_FILE),
            serde_json::to_vec(binding).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn a_state_directory_without_a_binding_is_absent_and_stays_untouched() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        assert_eq!(check(&paths), BindingCheck::Absent);
        fs::create_dir(&paths.state).unwrap();
        assert_eq!(check(&paths), BindingCheck::Absent);
        assert_eq!(fs::read_dir(&paths.state).unwrap().count(), 0);
        assert!(!paths.config.exists());
    }

    #[test]
    fn a_binding_for_these_directories_matches_before_the_config_exists() {
        let (_root, canonical_root, paths) = directories();
        // The daemon records the canonical form of a config it has yet to create.
        write(
            &paths,
            &Binding::new(
                InstallationName::Quip,
                paths.state.clone(),
                canonical_root.join("config"),
            ),
        );
        let link = canonical_root.join("link");
        symlink(&canonical_root, &link).unwrap();
        let through_link = RuntimePaths::new(link.join("state"), link.join("config")).unwrap();
        assert_eq!(check(&through_link), BindingCheck::Bound);
        assert_eq!(check(&paths), BindingCheck::Bound);
    }

    #[test]
    fn another_config_or_a_moved_state_directory_names_the_rebind_command() {
        let (_root, root, paths) = directories();
        let old_config = root.join("old config");
        write(
            &paths,
            &Binding::new(
                InstallationName::Strapon,
                paths.state.clone(),
                old_config.clone(),
            ),
        );
        let BindingCheck::Mismatch(mismatch) = check(&paths) else {
            panic!("expected a mismatch");
        };
        assert_eq!(mismatch.bound_config, old_config);
        assert_eq!(
            mismatch.to_string(),
            format!(
                "state directory {state} is bound to config {old} (this command uses {config}). \
                 If you moved it, stop Quip and run: quip --state-dir {state} --config-dir {config} \
                 daemon rebind --offline",
                state = paths.state.display(),
                old = old_config.display(),
                config = paths.config.display(),
            )
        );

        let old_state = root.join("old-state");
        write(
            &paths,
            &Binding::new(
                InstallationName::Quip,
                old_state.clone(),
                paths.config.clone(),
            ),
        );
        let BindingCheck::Mismatch(mismatch) = check(&paths) else {
            panic!("expected a mismatch");
        };
        assert!(
            mismatch.to_string().starts_with(&format!(
                "state directory {} was bound as {} with config {}",
                paths.state.display(),
                old_state.display(),
                paths.config.display()
            )),
            "{mismatch}"
        );
    }

    #[test]
    fn unusable_bindings_are_reported_without_their_contents() {
        let (_root, _, paths) = directories();
        fs::write(
            paths.state.join(BINDING_FILE),
            b"{\"secret\": \"binding-private-marker\"",
        )
        .unwrap();
        let BindingCheck::Unusable(problem) = check(&paths) else {
            panic!("expected an unusable binding");
        };
        assert!(!problem.contains("binding-private-marker"), "{problem}");

        let mut newer = Binding::new(
            InstallationName::Quip,
            paths.state.clone(),
            paths.config.clone(),
        );
        newer.version = 2;
        write(&paths, &newer);
        assert_eq!(check(&paths), BindingCheck::Unusable(NEWER_BINDING.into()));
    }

    #[test]
    fn only_a_missing_daemon_on_a_mismatched_binding_names_the_rebind_command() {
        let (_root, root, paths) = directories();
        let missing = || RuntimeError::Io(io::ErrorKind::NotFound.into());
        let refused = || RuntimeError::Io(io::ErrorKind::ConnectionRefused.into());
        assert_eq!(unreachable_mismatch(&paths, &missing()), None);

        write(
            &paths,
            &Binding::new(
                InstallationName::Quip,
                root.join("old-state"),
                paths.config.clone(),
            ),
        );
        let mismatch = unreachable_mismatch(&paths, &missing()).unwrap();
        assert_eq!(mismatch.bound_state, root.join("old-state"));
        assert_eq!(unreachable_mismatch(&paths, &refused()), Some(mismatch));
        // A daemon that answers, or one this user cannot reach, is not missing.
        for error in [
            RuntimeError::Io(io::ErrorKind::PermissionDenied.into()),
            RuntimeError::ForeignPeer,
        ] {
            assert_eq!(unreachable_mismatch(&paths, &error), None);
        }
    }

    #[test]
    fn printed_commands_quote_only_paths_that_need_it() {
        assert_eq!(shell_word(Path::new("/tmp/state-1")), "/tmp/state-1");
        assert_eq!(shell_word(Path::new("/tmp/My State")), "'/tmp/My State'");
        assert_eq!(shell_word(Path::new("/tmp/it's")), r"'/tmp/it'\''s'");
    }
}
