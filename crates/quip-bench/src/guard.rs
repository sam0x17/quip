//! Keeps the harness away from live installations.
//!
//! Before the harness creates, writes or copies into a directory, it asks a
//! [`Guard`]. The guard refuses the state and configuration directories of a
//! live or legacy installation (`~/.local/share/quip`, `~/.quip`,
//! `~/.local/share/strapon`, `~/.strapon`), the previous install's runtime
//! and configuration, the directories the environment overrides name, anything
//! inside or above one of those, any directory with a `service/owner.json`
//! in it or an ancestor, any `binding.json` the harness did not create, and a
//! socket that a live daemon answers on. Paths are judged after resolving
//! symbolic links in their nearest existing ancestor, so a link or a missing
//! directory cannot hide a protected one.
//!
//! The harness starts its own processes without the override variables
//! (`daemon::harness_command`), so that they cannot reach a live
//! installation, and passes their values on under [`PROTECT_PREFIX`]: a child
//! guards what its parent guards.

use crate::Error;
use quip_runtime::migration;
use std::{
    env,
    ffi::OsString,
    io,
    os::unix::net::UnixStream,
    path::{Component, Path, PathBuf},
};

/// The file the harness writes into every state directory it prepares. A
/// `binding.json` beside it was written by a daemon the harness started.
pub const HARNESS_MARKER: &str = "quip-perf-state";

/// Directories under `HOME` that belong to live or legacy installations. The
/// earlier install's two are the ones the daemon's migration reads.
const HOME_DIRECTORIES: [&str; 6] = [
    ".local/share/quip",
    ".quip",
    ".local/share/strapon",
    ".strapon",
    migration::RUNTIME_DIR,
    migration::CONFIG_DIR,
];

/// Environment variables that move those directories. The earlier
/// launcher's are the ones the daemon's migration reads.
pub const OVERRIDES: [&str; 8] = [
    "QUIP_HOME",
    "QUIP_CONFIG_HOME",
    "STRAPON_HOME",
    "STRAPON_CONFIG_HOME",
    migration::RUNTIME_VARS[0],
    migration::RUNTIME_VARS[1],
    migration::RUNTIME_VARS[2],
    migration::CONFIG_VAR,
];

/// The prefix of the variables that carry a parent harness's overrides to a
/// process it starts: `QUIP_PERF_PROTECT_0`, `QUIP_PERF_PROTECT_1` and so on.
/// Their values are protected as the overrides themselves are.
pub const PROTECT_PREFIX: &str = "QUIP_PERF_PROTECT_";

/// The values of the [`OVERRIDES`] and the [`PROTECT_PREFIX`] variables among
/// `variables`, in their order.
pub fn override_values(variables: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<OsString> {
    variables
        .into_iter()
        .filter(|(name, _)| {
            name.to_str()
                .is_some_and(|name| OVERRIDES.contains(&name) || name.starts_with(PROTECT_PREFIX))
        })
        .map(|(_, value)| value)
        .collect()
}

#[derive(Clone, Debug)]
pub struct Guard {
    protected: Vec<PathBuf>,
}

impl Guard {
    /// Protects the installations of this process's `HOME` and the
    /// directories its environment overrides name, including those a parent
    /// harness passed on ([`override_values`]).
    pub fn from_environment() -> Result<Self, Error> {
        let home = env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| refuse("HOME is unset, so live installations cannot be located"))?;
        Self::with_home(&home, override_values(env::vars_os()))
    }

    /// Protects the installations under `home` and the `overrides`
    /// directories.
    pub fn with_home(
        home: &Path,
        overrides: impl IntoIterator<Item = OsString>,
    ) -> Result<Self, Error> {
        if !home.is_absolute() {
            return Err(refuse("HOME must be an absolute path"));
        }
        let mut protected = Vec::new();
        for directory in HOME_DIRECTORIES {
            protected.push(resolve(&home.join(directory))?);
        }
        for value in overrides {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                protected.push(resolve(&path)?);
            }
        }
        protected.sort();
        protected.dedup();
        Ok(Self { protected })
    }

    /// The resolved directories this guard protects.
    pub fn protected(&self) -> &[PathBuf] {
        &self.protected
    }

    /// Refuses a directory the harness would create, write or copy into, and
    /// returns its resolved form.
    pub fn check_directory(&self, path: &Path) -> Result<PathBuf, Error> {
        let resolved = resolve(path)?;
        for protected in &self.protected {
            if resolved.starts_with(protected) || protected.starts_with(&resolved) {
                return Err(refuse(&format!(
                    "{} overlaps the live installation directory {}",
                    resolved.display(),
                    protected.display()
                )));
            }
        }
        for ancestor in resolved.ancestors() {
            let owner = ancestor.join("service/owner.json");
            if owner.try_exists()? {
                return Err(refuse(&format!(
                    "{} belongs to a managed installation ({})",
                    resolved.display(),
                    owner.display()
                )));
            }
        }
        Ok(resolved)
    }

    /// Refuses a state directory: [`Guard::check_directory`], a
    /// `binding.json` without [`HARNESS_MARKER`], and a socket a live daemon
    /// answers on.
    pub fn check_state(&self, state: &Path) -> Result<PathBuf, Error> {
        let state = self.check_directory(state)?;
        if state.join("binding.json").try_exists()? && !state.join(HARNESS_MARKER).is_file() {
            return Err(refuse(&format!(
                "{} holds a binding.json the harness did not create",
                state.display()
            )));
        }
        self.check_socket(&state.join("daemon.sock"))?;
        Ok(state)
    }

    /// Refuses a fixture copy that the harness did not prepare or that a
    /// daemon serves: [`Guard::check_state`] and no [`HARNESS_MARKER`]. A
    /// process may write into such a copy itself.
    pub fn check_copy(&self, state: &Path) -> Result<PathBuf, Error> {
        let state = self.check_state(state)?;
        require_marker(&state)?;
        Ok(state)
    }

    /// Refuses a state directory that no daemon the harness started serves:
    /// [`Guard::check_directory`], and no [`HARNESS_MARKER`] or no
    /// `binding.json` beside it. A client that commits through the daemon
    /// on such a directory writes only into a harness copy. The directory's
    /// socket answers, so [`Guard::check_state`] would refuse it.
    pub fn check_served(&self, state: &Path) -> Result<PathBuf, Error> {
        let state = self.check_directory(state)?;
        require_marker(&state)?;
        if !state.join("binding.json").is_file() {
            return Err(refuse(&format!(
                "{} has no binding.json, so no daemon the harness started serves it",
                state.display()
            )));
        }
        Ok(state)
    }

    /// Refuses a socket path that a daemon accepts connections on. A stale
    /// socket file is fine.
    pub fn check_socket(&self, socket: &Path) -> Result<(), Error> {
        if let Some(parent) = socket.parent() {
            self.check_directory(parent)?;
        }
        if socket.try_exists()? && UnixStream::connect(socket).is_ok() {
            return Err(refuse(&format!(
                "a live daemon answers on {}",
                socket.display()
            )));
        }
        Ok(())
    }
}

/// Writes [`HARNESS_MARKER`] into a state directory the harness prepared.
pub fn mark_state(state: &Path) -> io::Result<()> {
    std::fs::write(
        state.join(HARNESS_MARKER),
        "State prepared by quip-perf from a synthetic fixture.\n",
    )
}

fn require_marker(state: &Path) -> Result<(), Error> {
    if !state.join(HARNESS_MARKER).is_file() {
        return Err(refuse(&format!(
            "{} has no {HARNESS_MARKER}, so the harness did not prepare it",
            state.display()
        )));
    }
    Ok(())
}

fn refuse(message: &str) -> Error {
    Error::Refused(message.into())
}

/// The absolute form of `path` with symbolic links resolved in its nearest
/// existing ancestor. A missing remainder may not climb with `..`.
pub fn resolve(path: &Path) -> Result<PathBuf, Error> {
    let absolute = std::path::absolute(path)?;
    let mut existing = absolute.as_path();
    let mut rest = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(canonical) => {
                let mut resolved = canonical;
                for component in rest.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = existing.parent() else {
                    return Err(error.into());
                };
                match existing.components().next_back() {
                    Some(Component::Normal(name)) => rest.push(name.to_owned()),
                    _ => {
                        return Err(refuse(&format!(
                            "{} climbs out of a missing directory",
                            path.display()
                        )));
                    }
                }
                existing = parent;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    struct Home {
        _root: tempfile::TempDir,
        home: PathBuf,
        other: PathBuf,
    }

    fn home() -> Home {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let home = base.join("home");
        let other = base.join("other");
        std::fs::create_dir_all(home.join(".local/share")).unwrap();
        std::fs::create_dir(&other).unwrap();
        Home {
            _root: root,
            home,
            other,
        }
    }

    fn refused(result: Result<PathBuf, Error>) -> String {
        match result {
            Err(Error::Refused(message)) => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn live_and_legacy_installations_are_refused() {
        let home = home();
        let guard = Guard::with_home(&home.home, []).unwrap();
        for directory in HOME_DIRECTORIES {
            let live = home.home.join(directory);
            refused(guard.check_directory(&live));
            refused(guard.check_directory(&live.join("fixtures")));
            std::fs::create_dir_all(&live).unwrap();
            refused(guard.check_directory(&live));
            refused(guard.check_state(&live.join("state")));
        }
        // An ancestor of a live directory would put the harness's files
        // beside it.
        refused(guard.check_directory(&home.home));
        refused(guard.check_directory(&home.home.join(".local")));
        let fixtures = home.home.join("workspace/quip/.local/perf/fixtures");
        assert_eq!(guard.check_directory(&fixtures).unwrap(), fixtures);
        assert_eq!(
            guard.check_directory(&home.other).unwrap(),
            home.other.canonicalize().unwrap()
        );
    }

    #[test]
    fn environment_overrides_are_refused() {
        let home = home();
        let live = home.other.join("custom state");
        let guard = Guard::with_home(&home.home, [live.clone().into_os_string()]).unwrap();
        refused(guard.check_directory(&live));
        refused(guard.check_directory(&live.join("journal")));
        guard
            .check_directory(&home.other.join("custom state 2"))
            .unwrap();
        // Relative overrides cannot be located and are ignored.
        Guard::with_home(&home.home, [OsString::from("relative")]).unwrap();
        assert!(Guard::with_home(Path::new("relative"), []).is_err());
    }

    #[test]
    fn links_and_missing_directories_do_not_hide_a_live_directory() {
        let home = home();
        let guard = Guard::with_home(&home.home, []).unwrap();
        std::fs::create_dir(home.home.join(".quip")).unwrap();
        let link = home.other.join("link");
        std::os::unix::fs::symlink(home.home.join(".quip"), &link).unwrap();
        refused(guard.check_directory(&link));
        refused(guard.check_directory(&link.join("missing/state")));
        refused(guard.check_directory(&home.other.join("missing/../../home/.quip")));
        let message = refused(guard.check_directory(&home.other.join("a/b/../../c")));
        assert!(message.contains("climbs"), "{message}");
    }

    #[test]
    fn managed_installations_and_foreign_bindings_are_refused() {
        let home = home();
        let guard = Guard::with_home(&home.home, []).unwrap();
        let config = home.other.join("config");
        std::fs::create_dir_all(config.join("service")).unwrap();
        std::fs::write(config.join("service/owner.json"), "{}").unwrap();
        refused(guard.check_directory(&config));
        refused(guard.check_directory(&config.join("nested/deeper")));

        let state = home.other.join("state");
        std::fs::create_dir(&state).unwrap();
        guard.check_state(&state).unwrap();
        std::fs::write(state.join("binding.json"), "{}").unwrap();
        let message = refused(guard.check_state(&state));
        assert!(message.contains("binding.json"), "{message}");
        mark_state(&state).unwrap();
        guard.check_state(&state).unwrap();
    }

    #[test]
    fn copies_and_served_directories_need_the_harness_marker() {
        let home = home();
        let guard = Guard::with_home(&home.home, []).unwrap();
        let state = home.other.join("state");
        std::fs::create_dir(&state).unwrap();
        // Neither kind without the marker.
        let message = refused(guard.check_copy(&state));
        assert!(message.contains(HARNESS_MARKER), "{message}");
        refused(guard.check_served(&state));
        mark_state(&state).unwrap();
        assert_eq!(guard.check_copy(&state).unwrap(), state);
        // A served directory also has the binding its daemon wrote.
        let message = refused(guard.check_served(&state));
        assert!(message.contains("binding.json"), "{message}");
        std::fs::write(state.join("binding.json"), "{}").unwrap();
        assert_eq!(guard.check_served(&state).unwrap(), state);
        // A binding without the marker is a foreign daemon's.
        std::fs::remove_file(state.join(HARNESS_MARKER)).unwrap();
        refused(guard.check_served(&state));
        refused(guard.check_copy(&state));
        // A live directory is refused before either looks inside it.
        let live = home.home.join(".quip");
        std::fs::create_dir(&live).unwrap();
        mark_state(&live).unwrap();
        std::fs::write(live.join("binding.json"), "{}").unwrap();
        let message = refused(guard.check_served(&live));
        assert!(message.contains("overlaps"), "{message}");
    }

    #[test]
    fn a_served_directory_may_have_a_live_socket_but_a_copy_may_not() {
        let home = home();
        let guard = Guard::with_home(&home.home, []).unwrap();
        let state = home.other.join("state");
        std::fs::create_dir(&state).unwrap();
        mark_state(&state).unwrap();
        std::fs::write(state.join("binding.json"), "{}").unwrap();
        let _listener = UnixListener::bind(state.join("daemon.sock")).unwrap();
        guard.check_served(&state).unwrap();
        let message = refused(guard.check_copy(&state));
        assert!(message.contains("live daemon"), "{message}");
    }

    #[test]
    fn overrides_a_parent_passed_on_are_protected() {
        let os = |text: &str| OsString::from(text);
        let values = override_values([
            (os("QUIP_HOME"), os("/live/quip")),
            (os("PATH"), os("/usr/bin")),
            (os("QUIP_PERF_PROTECT_0"), os("/parent/strapon")),
            (os("QUIP_OTHER"), os("/not/an/override")),
            // The previous install's configuration override.
            (os(OVERRIDES[7]), os("/live/qwen config")),
        ]);
        assert_eq!(
            values,
            [
                os("/live/quip"),
                os("/parent/strapon"),
                os("/live/qwen config")
            ]
        );
        let home = home();
        let passed = home.other.join("relocated");
        let guard = Guard::with_home(
            &home.home,
            override_values([(os("QUIP_PERF_PROTECT_7"), passed.clone().into_os_string())]),
        )
        .unwrap();
        refused(guard.check_directory(&passed.join("state")));
    }

    #[test]
    fn a_socket_a_daemon_answers_on_is_refused() {
        let home = home();
        let guard = Guard::with_home(&home.home, []).unwrap();
        let state = home.other.join("state");
        std::fs::create_dir(&state).unwrap();
        let socket = state.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        assert!(guard.check_socket(&socket).is_err());
        refused(guard.check_state(&state));
        drop(listener);
        assert!(socket.exists(), "the stale socket file stays");
        // A process another test spawns holds a copy of the listener until it
        // execs, and the socket answers until then.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while UnixStream::connect(&socket).is_ok() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        guard.check_socket(&socket).unwrap();
        guard.check_state(&state).unwrap();
    }

    #[test]
    fn the_process_environment_names_a_home() {
        let guard = Guard::from_environment().unwrap();
        let home = resolve(Path::new(&env::var_os("HOME").unwrap())).unwrap();
        assert!(guard.protected().contains(&home.join(".quip")));
        assert!(guard.protected().contains(&home.join(".local/share/quip")));
    }
}
