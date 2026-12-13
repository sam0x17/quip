//! Journal-only daemons on copies of fixture state.
//!
//! A daemon binds only an empty state directory, and a fixture's copy is not
//! empty, so [`adopt`] binds the directory first and then moves the copy in.
//! [`JournalDaemon`] serves a state directory on a thread of this process;
//! [`DaemonProcess`] runs `quip-perf __daemon` in a process of its own, so
//! that what a measured client allocates or spends is not mixed with the
//! daemon's. Neither has a model endpoint: they serve the journal, as
//! `quip_runtime::serve` does.

use crate::{
    Error,
    fixtures::Fixture,
    guard::{HARNESS_MARKER, PROTECT_PREFIX, override_values},
};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_test_support::dirs::RuntimeDirs;
use std::{
    ffi::OsString,
    fs::{self, DirBuilder},
    io::{BufRead, BufReader, ErrorKind},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

/// The line `quip-perf __daemon` prints once it accepts clients.
pub const READY: &str = "ready";

/// How long a daemon may take to accept its first client.
const START_LIMIT: Duration = Duration::from_secs(60);

/// A journal-only daemon serving a state directory on a thread of its own
/// until dropped.
pub struct JournalDaemon {
    paths: RuntimePaths,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<quip_runtime::Result<()>>>,
}

impl JournalDaemon {
    /// Starts serving `paths` and waits until the daemon accepts a client.
    pub fn start(paths: RuntimePaths) -> Result<Self, Error> {
        let (shutdown, stop) = oneshot::channel();
        let serving = paths.clone();
        let thread = std::thread::Builder::new()
            .name("quip-bench-daemon".into())
            .spawn(move || {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .enable_all()
                    .build()?
                    .block_on(quip_runtime::serve(serving, async {
                        let _ = stop.await;
                    }))
            })?;
        let mut daemon = Self {
            paths,
            shutdown: Some(shutdown),
            thread: Some(thread),
        };
        let paths = daemon.paths.clone();
        wait_until_accepting(&paths, || {
            if daemon.thread.as_ref().is_some_and(JoinHandle::is_finished) {
                let result = daemon.thread.take().expect("checked").join();
                return Some(format!(
                    "the daemon stopped before it accepted a client: {result:?}"
                ));
            }
            None
        })?;
        Ok(daemon)
    }

    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }
}

impl Drop for JournalDaemon {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Polls until a client connects to the daemon at `paths`. `stopped` names
/// why the daemon can no longer start, which ends the wait early.
fn wait_until_accepting(
    paths: &RuntimePaths,
    mut stopped: impl FnMut() -> Option<String>,
) -> Result<(), Error> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let deadline = Instant::now() + START_LIMIT;
    loop {
        match runtime.block_on(Client::connect(paths)) {
            Ok(_) => return Ok(()),
            Err(RuntimeError::Io(error))
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                if let Some(reason) = stopped() {
                    return Err(Error::Fixture(reason));
                }
                if Instant::now() >= deadline {
                    return Err(Error::Fixture(format!(
                        "no daemon accepted a client on {} within {} s",
                        paths.socket().display(),
                        START_LIMIT.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Whether `state` holds a fixture copy that no daemon has bound yet: the
/// harness's marker and no `binding.json`.
pub fn needs_adoption(state: &Path) -> bool {
    state.join(HARNESS_MARKER).is_file() && !state.join("binding.json").exists()
}

/// Makes the fixture copy in `paths.state` (from [`Fixture::copy_state`])
/// servable: moves it aside, lets a daemon bind the empty directory, clears
/// what that daemon created there apart from its binding and lock, and moves
/// the copy back. The copy must not be bound yet.
///
/// The state and config directories must be private ([`check_private`]), as
/// the daemon requires, before anything moves. When binding fails, whatever
/// the daemon created goes and the copy moves back, so it can be adopted
/// again; if even that fails, the copy stays in its staging directory, which
/// the error names.
pub fn adopt(paths: &RuntimePaths) -> Result<(), Error> {
    let state = &paths.state;
    if !needs_adoption(state) {
        return Err(Error::Fixture(format!(
            "{} is not an unbound fixture copy",
            state.display()
        )));
    }
    check_private(state)?;
    check_private(&paths.config)?;
    let parent = state
        .parent()
        .ok_or_else(|| Error::Fixture(format!("{} has no parent", state.display())))?;
    let staging = tempfile::Builder::new()
        .prefix(".quip-perf-adopt-")
        .tempdir_in(parent)?;
    let mut bound = false;
    let result = (|| {
        move_entries(state, staging.path())?;
        bound = true;
        drop(JournalDaemon::start(paths.clone())?);
        clear(state, &["binding.json", "daemon.lock"])
    })();
    let restored = match &result {
        Ok(()) => move_entries(staging.path(), state),
        // Only the daemon wrote into the emptied directory.
        Err(_) if bound => clear(state, &[]).and_then(|()| move_entries(staging.path(), state)),
        Err(_) => move_entries(staging.path(), state),
    };
    match (result, restored) {
        (result, Ok(())) => result,
        (result, Err(error)) => {
            let kept = staging.keep();
            let failure = match result {
                Ok(()) => String::new(),
                Err(failure) => format!("{failure}; then "),
            };
            Err(Error::Fixture(format!(
                "{failure}moving the copy back into {} failed ({error}); what did not move \
                 is kept in {}",
                state.display(),
                kept.display()
            )))
        }
    }
}

/// Checks that `path`, when it exists, is a directory that the current
/// user owns and only that user can use, as a daemon requires of its state
/// and config directories.
pub fn check_private(path: &Path) -> Result<(), Error> {
    let metadata = match fs::metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        metadata => metadata?,
    };
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(Error::Fixture(format!(
            "{} must be a directory owned by the current user with mode 0700",
            path.display()
        )));
    }
    Ok(())
}

/// Creates `path` and any missing parents with mode 0700, and checks it
/// with [`check_private`].
pub fn private_directory(path: &Path) -> Result<(), Error> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    check_private(path)
}

fn move_entries(from: &Path, to: &Path) -> Result<(), Error> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        fs::rename(entry.path(), to.join(entry.file_name()))?;
    }
    Ok(())
}

/// Removes everything in `directory` but the entries named in `keep`.
fn clear(directory: &Path, keep: &[&str]) -> Result<(), Error> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if keep.iter().any(|name| entry.file_name() == *name) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// A command for `quip_perf` with this process's environment minus its
/// `QUIP_*`, `STRAPON_*` and `QWEN*` variables, which could point it at a
/// live installation or change what it does. The directories those
/// variables move stay protected: their values, and those a parent harness
/// passed on to this process, reach the child's [`crate::guard::Guard`] as
/// `QUIP_PERF_PROTECT_<N>` ([`PROTECT_PREFIX`]).
pub fn harness_command(quip_perf: &Path) -> Command {
    command_with(quip_perf, std::env::vars_os().collect())
}

fn command_with(quip_perf: &Path, variables: Vec<(OsString, OsString)>) -> Command {
    let mut command = Command::new(quip_perf);
    for (name, _) in &variables {
        let text = name.to_string_lossy();
        if ["QUIP_", "STRAPON_", "QWEN"]
            .iter()
            .any(|prefix| text.starts_with(prefix))
        {
            command.env_remove(name);
        }
    }
    for (index, value) in override_values(variables).into_iter().enumerate() {
        command.env(format!("{PROTECT_PREFIX}{index}"), value);
    }
    command
}

/// `quip-perf __daemon` serving a copy of a fixture's state, in a process of
/// its own, until dropped.
///
/// The copy lives in a private root under `/tmp`, which keeps the socket path
/// within macOS's limit. The process starts from [`harness_command`] and
/// stops when its standard input closes, so it never outlives the harness.
pub struct DaemonProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    paths: RuntimePaths,
    _dirs: RuntimeDirs,
}

impl DaemonProcess {
    /// Copies `fixture`'s state and starts `quip_perf __daemon` on it,
    /// waiting until it accepts clients.
    pub fn start(quip_perf: &Path, fixture: &Fixture) -> Result<Self, Error> {
        let dirs = RuntimeDirs::new("perf");
        fixture.copy_state(&dirs.state)?;
        let paths = RuntimePaths::new(&dirs.state, &dirs.config)?;
        let mut command = harness_command(quip_perf);
        command
            .arg("__daemon")
            .arg("--state-dir")
            .arg(&paths.state)
            .arg("--config-dir")
            .arg(&paths.config)
            .arg("--until-stdin-closes")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped");
        let (lines, ready) = mpsc::channel();
        std::thread::Builder::new()
            .name("quip-bench-daemon-out".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if lines.send(line).is_err() {
                        break;
                    }
                }
            })?;
        let mut daemon = Self {
            child,
            stdin,
            paths,
            _dirs: dirs,
        };
        let deadline = Instant::now() + START_LIMIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match ready.recv_timeout(left) {
                Ok(line) if line == READY => return Ok(daemon),
                Ok(_) => continue,
                Err(_) => {
                    let status = daemon.child.try_wait()?;
                    return Err(Error::Fixture(match status {
                        Some(status) => format!("quip-perf __daemon exited with {status}"),
                        None => format!(
                            "quip-perf __daemon did not accept clients within {} s",
                            START_LIMIT.as_secs()
                        ),
                    }));
                }
            }
        }
    }

    /// The canonical state and config directories the daemon serves.
    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    /// The daemon's process ID.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Closes the daemon's standard input and waits for it to exit.
    pub fn stop(mut self) -> Result<std::process::ExitStatus, Error> {
        self.finish()
    }

    fn finish(&mut self) -> Result<std::process::ExitStatus, Error> {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                self.child.kill()?;
                return Ok(self.child.wait()?);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::mark_state;
    use std::{collections::HashMap, ffi::OsStr};

    /// The names in `directory`, sorted.
    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// An unbound copy with a file and a directory beside the marker, in a
    /// state directory named `name` under a new private root.
    fn copy(name: &str) -> (tempfile::TempDir, RuntimePaths) {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let (state, config) = (base.join(name), base.join("config"));
        private_directory(&state).unwrap();
        private_directory(&config).unwrap();
        mark_state(&state).unwrap();
        fs::write(state.join("journal.sqlite3"), "the copy's journal").unwrap();
        fs::create_dir(state.join("blobs")).unwrap();
        fs::write(state.join("blobs/one"), "a blob").unwrap();
        (root, RuntimePaths::new(&state, &config).unwrap())
    }

    fn assert_unbound_copy(paths: &RuntimePaths) {
        assert_eq!(
            names(&paths.state),
            ["blobs", "journal.sqlite3", HARNESS_MARKER]
        );
        assert_eq!(
            fs::read_to_string(paths.state.join("journal.sqlite3")).unwrap(),
            "the copy's journal"
        );
        assert_eq!(
            fs::read_to_string(paths.state.join("blobs/one")).unwrap(),
            "a blob"
        );
        assert!(needs_adoption(&paths.state));
        // No staging directory is left beside it.
        let parent = paths.state.parent().unwrap();
        let state = paths.state.file_name().unwrap().to_string_lossy();
        assert_eq!(names(parent), ["config", &*state]);
    }

    #[test]
    fn directories_a_daemon_would_refuse_are_refused_before_the_copy_moves() {
        let (_root, paths) = copy("state");
        fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o755)).unwrap();
        let message = adopt(&paths).unwrap_err().to_string();
        assert!(message.contains("mode 0700"), "{message}");
        assert_unbound_copy(&paths);
        fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&paths.state, fs::Permissions::from_mode(0o750)).unwrap();
        let message = adopt(&paths).unwrap_err().to_string();
        assert!(message.contains("mode 0700"), "{message}");
        fs::set_permissions(&paths.state, fs::Permissions::from_mode(0o700)).unwrap();
        assert_unbound_copy(&paths);
        // A missing directory is the daemon's to create.
        check_private(&paths.config.join("missing")).unwrap();
        let file = paths.config.join("file");
        fs::write(&file, "").unwrap();
        assert!(check_private(&file).is_err());
    }

    #[test]
    fn a_copy_whose_daemon_fails_moves_back_unbound() {
        // No platform takes a socket path this long, so the daemon fails
        // after the copy has moved aside and the directory is empty.
        let (_root, paths) = copy(&"s".repeat(120));
        let error = adopt(&paths).unwrap_err();
        assert!(
            matches!(error, Error::Fixture(_) | Error::Io(_) | Error::Runtime(_)),
            "{error}"
        );
        assert_unbound_copy(&paths);
    }

    #[test]
    fn private_directories_are_created_with_mode_0700() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("a/b");
        private_directory(&nested).unwrap();
        for directory in [root.path().join("a"), nested] {
            let mode = fs::metadata(&directory).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", directory.display());
        }
    }

    #[test]
    fn a_harness_child_loses_the_overrides_but_keeps_their_protection() {
        let os = |text: &str| OsString::from(text);
        let command = command_with(
            Path::new("quip-perf"),
            vec![
                (os("PATH"), os("/usr/bin")),
                (os("QUIP_HOME"), os("/relocated/quip")),
                (os("QUIP_DEBUG"), os("1")),
                (os("QWEN4_HARNESS_HOME"), os("/relocated/qwen")),
                // From the harness that started this process.
                (os("QUIP_PERF_PROTECT_0"), os("/grandparent/strapon")),
                (os("HARNESS_RUNTIME_DIR"), os("/relocated/runtime")),
            ],
        );
        let envs: HashMap<&OsStr, Option<&OsStr>> = command.get_envs().collect();
        for removed in ["QUIP_HOME", "QUIP_DEBUG", "QWEN4_HARNESS_HOME"] {
            assert_eq!(envs[OsStr::new(removed)], None, "{removed}");
        }
        let passed = |index: usize| envs[OsStr::new(&format!("{PROTECT_PREFIX}{index}"))];
        assert_eq!(passed(0), Some(OsStr::new("/relocated/quip")));
        assert_eq!(passed(1), Some(OsStr::new("/relocated/qwen")));
        assert_eq!(passed(2), Some(OsStr::new("/grandparent/strapon")));
        assert_eq!(passed(3), Some(OsStr::new("/relocated/runtime")));
        assert!(!envs.contains_key(OsStr::new("PATH")));
        assert_eq!(envs.len(), 7, "{envs:?}");
    }
}
