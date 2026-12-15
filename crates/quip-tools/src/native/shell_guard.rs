//! A shell's process group must remain identifiable if its daemon is killed.
//! The guard owns an unreaped group leader outside the daemon. Until a
//! recorded job detaches, the guard alone signals the group.
use super::{Cancellation, shell::OwnedProcess};
use crate::ToolError;
use rustix::process::{Pid, Signal, kill_process_group};
use std::{
    io::{self, Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
};
use tokio::{
    io::AsyncReadExt,
    process::ChildStdout,
    time::{Instant, sleep_until},
};

const KILL_GROUP: u8 = b'K';
const KEEP_JOB: u8 = b'J';

pub(super) struct ShellGuard {
    owner: GuardChild,
    pub(super) group: Pid,
}

struct GuardChild {
    process: Child,
    ready: bool,
}

impl Drop for GuardChild {
    fn drop(&mut self) {
        // EOF stops the group unless a recorded job may survive. Waiting
        // here ensures a normally exiting daemon leaves no guard behind.
        drop(self.process.stdin.take());
        if !self.ready {
            // No user command can have joined an unacknowledged group. Its
            // empty gate also exits on EOF if the guard spawned it already.
            let _ = self.process.kill();
        }
        let _ = self.process.wait();
    }
}

impl ShellGuard {
    pub(super) async fn start(
        helper: &Path,
        cancel: &Cancellation,
        deadline: Instant,
    ) -> Result<Self, ToolError> {
        let mut owner = GuardChild {
            ready: false,
            process: super::spawning::exclusive(|| {
                Command::new(helper)
                    .arg("__shell-guard")
                    .env_clear()
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn()
            })?,
        };
        let mut ready =
            ChildStdout::from_std(owner.process.stdout.take().expect("piped guard stdout"))?;
        let group = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
            _ = sleep_until(deadline) => return Err(io::Error::new(io::ErrorKind::TimedOut, "shell guard startup timed out").into()),
            value = ready.read_u32() => value?,
        };
        let group = i32::try_from(group)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("invalid shell guard group"))?;
        owner.ready = true;
        Ok(Self { owner, group })
    }

    pub(super) fn kill_group(&mut self) -> io::Result<()> {
        self.control(KILL_GROUP)
    }

    pub(super) fn keep_job(&mut self) -> io::Result<()> {
        self.control(KEEP_JOB)
    }

    fn control(&mut self, command: u8) -> io::Result<()> {
        self.owner
            .process
            .stdin
            .as_mut()
            .expect("open guard lifeline")
            .write_all(&[command])
    }
}

/// Private helper entry point, run before starting an async runtime. The daemon
/// owns the only write end of stdin. Its death closes the pipe even on SIGKILL.
pub fn run_shell_guard() -> io::Result<()> {
    let child = Command::new(std::env::current_exe()?)
        .arg("__exec-gate")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    // This gate receives no payload. Even after a KILL, its unreaped PID
    // reserves the group's identity until cleanup finishes. The guard stays
    // outside that group so it can rescan after signaling a forking tree.
    let leader = OwnedProcess::new(child)?;
    let group = leader.group();
    let mut stdout = io::stdout().lock();
    stdout.write_all(&group.as_raw_nonzero().get().to_be_bytes())?;
    stdout.flush()?;
    drop(stdout);
    let mut stdin = io::stdin().lock();
    let mut control = [0u8];
    let mut keep_job = false;
    loop {
        match stdin.read(&mut control) {
            Ok(0) if keep_job => return leader.retire_placeholder(),
            Ok(0) => return Ok(()), // the owned leader's Drop completes cleanup
            Ok(_) if control[0] == KEEP_JOB => keep_job = true,
            Ok(_) if control[0] == KILL_GROUP => {
                keep_job = false;
                match kill_process_group(group, Signal::KILL) {
                    Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(_) => return Err(io::Error::other("invalid shell guard command")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}
