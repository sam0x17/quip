//! A shell's process group must remain identifiable if its daemon is killed.
//! The guard owns an unreaped group leader outside the daemon, including
//! while a replacement daemon watches a detached command.
use super::{Cancellation, process::SystemInspector, shell::OwnedProcess};
use crate::ToolError;
use quip_types::ProcessIdentity;
use rustix::process::{Pid, Signal, kill_process_group};
use std::{
    io::{self, Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::ChildStdout,
    time::{Instant, sleep_until},
};

const KILL_GROUP: u8 = b'K';
const KEEP_JOB: u8 = b'J';
const WATCH_JOB: u8 = b'W';
// A complete handoff fits in one atomic pipe write even at POSIX PIPE_BUF.
const MAX_HANDOFF: usize = 512;

pub(super) struct ShellGuard {
    owner: GuardChild,
    pub(super) group: Pid,
}

struct GuardChild {
    process: Option<Child>,
    ready: bool,
}

impl Drop for GuardChild {
    fn drop(&mut self) {
        let Some(mut process) = self.process.take() else {
            return; // released to watch a recorded job
        };
        if self.ready {
            // The owning daemon finished cleanup. Disarm any job watch
            // before closing the lifeline so Drop cannot wait on a probe.
            if let Some(mut control) = process.stdin.take() {
                let _ = control.write_all(&[KILL_GROUP]);
            }
        } else {
            // No user command can have joined an unacknowledged group. Its
            // empty gate also exits on EOF if the guard spawned it already.
            let _ = process.kill();
        }
        let _ = process.wait();
    }
}

impl ShellGuard {
    pub(super) async fn start(
        helper: &Path,
        cancel: &Cancellation,
        deadline: Instant,
    ) -> Result<Self, ToolError> {
        let mut process = super::spawning::exclusive(|| {
            Command::new(helper)
                .arg("__shell-guard")
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
        })?;
        let ready = process.stdout.take().expect("piped guard stdout");
        let mut owner = GuardChild {
            ready: false,
            process: Some(process),
        };
        let mut ready = ChildStdout::from_std(ready)?;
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
        self.control(&[KILL_GROUP])
    }

    pub(super) fn keep_job(&mut self, job: &ProcessIdentity) -> io::Result<()> {
        let mut frame = vec![WATCH_JOB, 0, 0];
        serde_json::to_writer(&mut frame, job)?;
        if frame.len() > MAX_HANDOFF {
            return Err(io::Error::other("shell job identity exceeds its limit"));
        }
        let length = (frame.len() - 3) as u16;
        frame[1..3].copy_from_slice(&length.to_be_bytes());
        self.control(&frame)
    }

    fn control(&mut self, command: &[u8]) -> io::Result<()> {
        self.owner
            .process
            .as_mut()
            .expect("owned guard")
            .stdin
            .as_mut()
            .expect("open guard lifeline")
            .write_all(command)
    }

    pub(super) fn release(mut self) -> Child {
        let mut guard = self.owner.process.take().expect("owned guard");
        drop(guard.stdin.take());
        guard
    }
}

enum OnEof {
    Stop,
    Release,
    Watch(ProcessIdentity),
}

fn read_job(input: &mut impl Read, group: Pid) -> io::Result<ProcessIdentity> {
    let mut length = [0; 2];
    input.read_exact(&mut length)?;
    let mut buffer = [0; MAX_HANDOFF - 3];
    let bytes = buffer
        .get_mut(..usize::from(u16::from_be_bytes(length)))
        .ok_or_else(|| io::Error::other("shell job identity exceeds its limit"))?;
    input.read_exact(bytes)?;
    let job: ProcessIdentity = serde_json::from_slice(bytes)?;
    if job.process_group != Some(group.as_raw_nonzero().get() as u32)
        || !(1..=i32::MAX as u32).contains(&job.pid)
        || Some(job.pid) == job.process_group
    {
        return Err(io::Error::other("invalid guarded job identity"));
    }
    Ok(job)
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
    let mut on_eof = OnEof::Stop;
    loop {
        match stdin.read(&mut control) {
            Ok(0) => break,
            Ok(_) if control[0] == KEEP_JOB => on_eof = OnEof::Release,
            Ok(_) if control[0] == WATCH_JOB => on_eof = OnEof::Watch(read_job(&mut stdin, group)?),
            Ok(_) if control[0] == KILL_GROUP => {
                on_eof = OnEof::Stop;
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
    match on_eof {
        OnEof::Stop => {}
        // A legacy one-byte handoff supplied no command identity.
        OnEof::Release => return leader.retire_placeholder(),
        OnEof::Watch(job) => {
            // Only observe the command. Once it is gone, the unreaped
            // placeholder still reserves the group for Drop to stop any
            // remaining pipe holders. Never signal the observed PID.
            let inspector = SystemInspector::default();
            while !inspector.job_ended(&job) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Ok(())
}
