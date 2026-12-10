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
    fs,
    io::{BufRead, BufReader, ErrorKind},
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
pub fn adopt(paths: &RuntimePaths) -> Result<(), Error> {
    let state = &paths.state;
    if !needs_adoption(state) {
        return Err(Error::Fixture(format!(
            "{} is not an unbound fixture copy",
            state.display()
        )));
    }
    let parent = state
        .parent()
        .ok_or_else(|| Error::Fixture(format!("{} has no parent", state.display())))?;
    let staging = tempfile::Builder::new()
        .prefix(".quip-perf-adopt-")
        .tempdir_in(parent)?;
    move_entries(state, staging.path())?;
    drop(JournalDaemon::start(paths.clone())?);
    for entry in fs::read_dir(state)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "binding.json" || name == "daemon.lock" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    move_entries(staging.path(), state)?;
    Ok(())
}

fn move_entries(from: &Path, to: &Path) -> Result<(), Error> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        fs::rename(entry.path(), to.join(entry.file_name()))?;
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
    use std::{collections::HashMap, ffi::OsStr};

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
