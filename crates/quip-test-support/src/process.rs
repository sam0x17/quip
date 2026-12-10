//! Child processes that cannot outlive their test.

use rustix::process::{Pid, Signal, kill_process_group};
use std::{
    io,
    os::unix::process::CommandExt,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output},
    time::{Duration, Instant},
};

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
