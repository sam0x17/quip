//! Child processes that cannot outlive their test, signals, and re-executed
//! test helpers.

use rustix::process::{
    Pid, Signal, getpgid, getpid, kill_process, kill_process_group, test_kill_process,
};
use std::{
    env, fs, io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio},
    time::{Duration, Instant},
};

/// The variable that names the helper a re-executed test binary runs.
pub const HELPER_VARIABLE: &str = "QUIP_TEST_HELPER";

/// What a guard signals besides the child itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    /// The child shares the test's process group: signal only the child.
    Shared,
    /// The child leads, or is about to lead, the process group whose ID is
    /// its PID: the guard spawned it that way, or the child calls `setsid`.
    Leader,
}

/// Kills its child, and the child's process group when it leads one, then
/// reaps it, on drop or [`ChildGuard::kill`].
///
/// The guard tracks whether it has reaped the child, and never signals a
/// reaped PID or process group, which the system may have reused.
#[derive(Debug)]
pub struct ChildGuard {
    child: Option<Child>,
    group: Group,
    reaped: bool,
}

impl ChildGuard {
    /// Spawns `command` as the leader of a new process group, so the guard
    /// kills its descendants too.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let child = command.process_group(0).spawn()?;
        Ok(Self::with_group(child, Group::Leader))
    }

    /// Adopts a child that stays in the test's process group; the guard kills
    /// only the child.
    pub fn new(child: Child) -> Self {
        Self::with_group(child, Group::Shared)
    }

    /// Adopts a child that starts its own session or process group, such as
    /// one launched through `quip-pty-exec`. The guard kills the process
    /// group whose ID is the child's PID, if there is one, and the child,
    /// even when the child has already exited and only its group remains.
    pub fn leader(child: Child) -> Self {
        Self::with_group(child, Group::Leader)
    }

    fn with_group(child: Child, group: Group) -> Self {
        Self {
            child: Some(child),
            group,
            reaped: false,
        }
    }

    fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("guarded child")
    }

    /// The child's PID.
    pub fn id(&self) -> u32 {
        self.child.as_ref().expect("guarded child").id()
    }

    /// Takes the child's standard input pipe.
    pub fn stdin(&mut self) -> Option<ChildStdin> {
        self.child().stdin.take()
    }

    /// Takes the child's standard output pipe.
    pub fn stdout(&mut self) -> Option<ChildStdout> {
        self.child().stdout.take()
    }

    /// Takes the child's standard error pipe.
    pub fn stderr(&mut self) -> Option<ChildStderr> {
        self.child().stderr.take()
    }

    /// Reaps the child if it has exited.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child().try_wait()?;
        self.reaped |= status.is_some();
        Ok(status)
    }

    /// Waits for the child to exit and reaps it.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child().wait()?;
        self.reaped = true;
        Ok(status)
    }

    /// Waits up to `timeout` for the child to exit. On timeout the guard
    /// kills it and panics.
    pub fn wait_within(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait().expect("poll the child") {
                return status;
            }
            if Instant::now() >= deadline {
                let pid = self.id();
                self.kill();
                panic!("child {pid} did not exit within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits for the child to exit, collecting its piped output.
    pub fn wait_with_output(mut self) -> io::Result<Output> {
        self.reaped = true;
        self.child.take().expect("guarded child").wait_with_output()
    }

    /// Kills the child (and its group, when it leads one) and reaps it. Does
    /// nothing once the child has been reaped.
    pub fn kill(&mut self) {
        if self.reaped {
            return;
        }
        let Some(child) = self.child.as_mut() else {
            return;
        };
        // The child is not reaped, so it still holds its PID, even as a
        // zombie, and the system cannot have given that ID to another process
        // group: a group with this ID is one the child created. Signal it
        // without asking first, because macOS getpgid fails for a zombie, and
        // ESRCH only means the child has not created the group yet.
        if self.group == Group::Leader
            && let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw)
        {
            let _ = kill_process_group(pid, Signal::KILL);
        }
        let _ = child.kill();
        let _ = child.wait();
        self.reaped = true;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A process ID that names one other process, never this one, its process
/// group, `init` or every process.
fn target(raw: u32, what: &str) -> Pid {
    let pid = i32::try_from(raw)
        .ok()
        .and_then(Pid::from_raw)
        .unwrap_or_else(|| panic!("{what} {raw} is not a process ID"));
    assert!(raw > 1, "refusing to signal {what} {raw}");
    pid
}

/// Sends SIGKILL to process `pid`. Panics if it is this process or `init`, or
/// if the signal cannot be sent, for example because the process is gone.
pub fn sigkill(pid: u32) {
    let target = target(pid, "process");
    assert_ne!(target, getpid(), "refusing to kill the test process");
    kill_process(target, Signal::KILL)
        .unwrap_or_else(|error| panic!("cannot kill process {pid}: {error}"));
}

/// Sends SIGKILL to every process in group `pgid`. Panics if it is this
/// process's group, or if the signal cannot be sent.
pub fn sigkill_group(pgid: u32) {
    let target = target(pgid, "process group");
    assert_ne!(
        Some(target),
        getpgid(None).ok(),
        "refusing to kill the test's own process group"
    );
    kill_process_group(target, Signal::KILL)
        .unwrap_or_else(|error| panic!("cannot kill process group {pgid}: {error}"));
}

/// Waits until no process has the PID recorded in `pid_file`, panicking after
/// `within`. The process must not be an unreaped child of the test, whose
/// zombie keeps the PID: wait for those through their [`ChildGuard`].
pub fn assert_gone(pid_file: &Path, within: Duration) {
    let text = fs::read_to_string(pid_file)
        .unwrap_or_else(|error| panic!("cannot read PID file {pid_file:?}: {error}"));
    let raw: u32 = text
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("PID file {pid_file:?} holds {text:?}"));
    let pid = target(raw, "process");
    let deadline = Instant::now() + within;
    while test_kill_process(pid).is_ok() {
        assert!(
            Instant::now() < deadline,
            "process {raw} from {pid_file:?} is still running after {within:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The name libtest gives function `name` in module `module_path`
/// (`module_path!()`, whose first segment is the crate).
pub fn test_name(module_path: &str, name: &str) -> String {
    match module_path.split_once("::") {
        Some((_, module)) => format!("{module}::{name}"),
        None => name.to_owned(),
    }
}

/// Whether this process was started by [`reexec`] to run helper `name` of
/// module `module_path`. [`helper!`](crate::helper) uses it.
pub fn is_helper(module_path: &str, name: &str) -> bool {
    env::var_os(HELPER_VARIABLE).is_some_and(|helper| helper == *test_name(module_path, name))
}

/// A command that runs the current test binary's helper test `helper` (its
/// full libtest name) alone, with output shown, and sets [`HELPER_VARIABLE`]
/// so that the helper's body runs. Prefer [`reexec!`](crate::reexec), which
/// derives the name and checks that the helper exists.
///
/// libtest exits successfully when no test matches, so the caller must check
/// something only the helper does: an exit code, a file or a marker.
pub fn reexec(helper: &str) -> Command {
    let executable = env::current_exe().expect("locate the test executable");
    let mut command = Command::new(executable);
    command
        .args([
            "--exact",
            helper,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HELPER_VARIABLE, helper);
    command
}

/// Declares a test helper: an ignored test whose body runs only in a process
/// started by [`reexec!`](crate::reexec) for it, so a plain `--ignored` or
/// `--include-ignored` run passes over it.
///
/// ```ignore
/// quip_test_support::helper!(crashing_writer, {
///     std::process::exit(73);
/// });
///
/// #[test]
/// fn a_crash_leaves_no_partial_file() {
///     let status = quip_test_support::reexec!(crashing_writer).status().unwrap();
///     assert_eq!(status.code(), Some(73));
/// }
/// ```
#[macro_export]
macro_rules! helper {
    ($name:ident, $body:block) => {
        #[test]
        #[ignore = "subprocess helper; quip_test_support::reexec! runs it"]
        fn $name() {
            if !$crate::process::is_helper(::core::module_path!(), ::core::stringify!($name)) {
                return;
            }
            $body
        }
    };
}

/// [`reexec`] for a [`helper!`](crate::helper) declared in the calling module,
/// which must exist.
#[macro_export]
macro_rules! reexec {
    ($helper:ident) => {{
        let _: fn() = $helper;
        $crate::process::reexec(&$crate::process::test_name(
            ::core::module_path!(),
            ::core::stringify!($helper),
        ))
    }};
}

/// A long-running process whose PID a test can record, for checks that a
/// recorded PID is left alone. It runs `sh -c 'echo $$ > FILE; exec sleep
/// 600'`, so the PID in the file is the sleeping process, and the guard kills
/// it on drop.
#[derive(Debug)]
pub struct PidHolder {
    guard: ChildGuard,
    pid_file: PathBuf,
}

impl PidHolder {
    /// Starts the holder and waits until `pid_file` names it.
    pub fn spawn(pid_file: impl Into<PathBuf>) -> Self {
        let pid_file = pid_file.into();
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1" && exec sleep 600"#,
                "sh",
            ])
            .arg(&pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let mut guard = ChildGuard::spawn(&mut command).expect("start a PID holder");
        let expected = guard.id().to_string();
        let deadline = Instant::now() + crate::bounded::DEFAULT;
        while fs::read_to_string(&pid_file).map_or(true, |text| text.trim() != expected) {
            if let Some(status) = guard.try_wait().expect("poll the PID holder") {
                panic!("PID holder exited early: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "PID holder did not write {pid_file:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        Self { guard, pid_file }
    }

    /// The holder's PID.
    pub fn pid(&self) -> u32 {
        self.guard.id()
    }

    /// The file that records [`Self::pid`].
    pub fn pid_file(&self) -> &Path {
        &self.pid_file
    }

    /// Whether the holder is still running. A holder that was killed is
    /// reaped here, so this never reports a zombie as running.
    pub fn alive(&mut self) -> bool {
        self.guard
            .try_wait()
            .expect("poll the PID holder")
            .is_none()
    }

    /// Waits for a killed holder to exit and returns its status.
    pub fn wait(&mut self) -> ExitStatus {
        self.guard.wait_within(crate::bounded::DEFAULT)
    }
}
