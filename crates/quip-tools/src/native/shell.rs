mod private;
pub use private::private_command;

use super::shell_guard::ShellGuard;
use super::tool_process::{MARKER, ToolGroup};
use super::{
    Cancellation, DisplayMode, JobFuture, OutputCapture, ProcessObserver, ToolContext,
    check_cancelled,
};
use crate::{BashArgs, ToolError, ToolResult};
use quip_types::{BlobRef, ContentBlock, ProcessIdentity, ToolDisplay};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde_json::json;
use std::{
    collections::BTreeSet,
    io,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::{ffi::OsStrExt, process::CommandExt, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{ChildStderr, ChildStdin, ChildStdout},
    time::{Instant, interval, sleep_until},
};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// How often a spooled job checks whether it ended or reached its limit.
const JOB_POLL: Duration = Duration::from_millis(50);
const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const INSPECTION_TIMEOUT: Duration = Duration::from_secs(1);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);

/// Owns an unreaped PID until its process group has been signaled. This matters:
/// signaling after reaping could target a newly reused PID/process-group ID.
pub(super) struct OwnedProcess {
    child: Child,
    pid: Pid,
    reaped: bool,
    // EOF grants execution, so Drop must kill/reap while this stays open.
    gate: Option<ChildStdin>,
    guard: Option<ShellGuard>,
    // Keep this last so group cleanup also runs under registration.
    _tool_group: Option<ToolGroup>,
}

#[derive(Default)]
struct CleanupReport {
    background_interrupted: bool,
    inspection_failed: bool,
}

/// Keep the last failed check for diagnosis, without recording process
/// names, paths or error messages from outside the tool.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CleanupFailure {
    LeaderStatus,
    ProcessEntryUnavailable,
    InspectionPermissionDenied,
    InspectionFailed,
    SignalFailed,
    QuiescenceTimeout,
}

impl CleanupFailure {
    fn note(&self) -> String {
        let detail = match self {
            Self::LeaderStatus => "The shell's exit status was unavailable.",
            Self::ProcessEntryUnavailable => "A process entry was unavailable during inspection.",
            Self::InspectionPermissionDenied => "The OS denied process inspection.",
            Self::InspectionFailed => "Process inspection was incomplete.",
            Self::SignalFailed => "The stop signal failed.",
            Self::QuiescenceTimeout => "The process group did not settle in time.",
        };
        format!("{detail} {CLEANUP_FAILED}")
    }

    fn inspection(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::ProcessEntryUnavailable,
            io::ErrorKind::PermissionDenied => Self::InspectionPermissionDenied,
            _ if error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => {
                Self::ProcessEntryUnavailable
            }
            _ => Self::InspectionFailed,
        }
    }
}

impl CleanupReport {
    /// A report is returned only after two matching snapshots show no
    /// runnable group members. A signal during inspection can still have
    /// interrupted work. Return that as a failed call the model can inspect.
    fn exit_warning(&self, stop: Stop, output_complete: bool) -> Option<&'static str> {
        if !output_complete {
            return None;
        }
        self.cleanup_warning(stop)
    }

    fn cleanup_warning(&self, stop: Stop) -> Option<&'static str> {
        if stop != Stop::Finished {
            return None;
        }
        if self.background_interrupted {
            Some(
                "Background work remained after the shell exited. Quip stopped the process group. Check for partial effects. To run a job, use background=true and keep the command in the foreground inside the shell.",
            )
        } else if self.inspection_failed {
            Some(
                "The shell exited. Quip verified that its process group stopped after an inconclusive check. Cleanup may have interrupted background work.",
            )
        } else {
            None
        }
    }
}

impl OwnedProcess {
    pub(super) fn new(mut child: Child) -> io::Result<Self> {
        let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("child returned an invalid process ID"));
        };
        Ok(Self {
            child,
            pid,
            reaped: false,
            gate: None,
            guard: None,
            _tool_group: None,
        })
    }

    /// Launch a model tool with its own stdio connection and process
    /// group. The caller has already applied any captured environment.
    pub(super) fn start_tool(command: &mut Command) -> io::Result<Self> {
        let (child, group) = super::spawning::exclusive(|| {
            command
                .env(MARKER, "1")
                .process_group(0)
                .spawn()
                .map(|child| {
                    let group = ToolGroup::register(child.id());
                    (child, group)
                })
        })?;
        let mut process = Self::new(child)?;
        process._tool_group = Some(group);
        Ok(process)
    }

    pub(super) fn take_pipes(&mut self) -> io::Result<(ChildStdin, ChildStdout)> {
        let stdin = self
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("child has no stdin pipe"))?;
        let stdout = self
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("child has no stdout pipe"))?;
        Ok((ChildStdin::from_std(stdin)?, ChildStdout::from_std(stdout)?))
    }

    /// True once the leader exited. The PID stays reserved until Drop reaps it.
    pub(super) fn has_exited(&mut self) -> bool {
        self.exited().unwrap_or(true)
    }

    pub(super) fn group(&self) -> Pid {
        self.guard.as_ref().map_or(self.pid, |guard| guard.group)
    }

    fn signal_group(&mut self) -> io::Result<()> {
        let guarded = self.guard.as_mut().map_or(Ok(()), ShellGuard::kill_group);
        // A guarded command can exec a terminal driver that calls setsid.
        // Its new process group is named by our still-unreaped child PID.
        // Never signal a different group a command happened to join.
        let command = match kill_process_group(self.pid, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        };
        guarded.and(command)
    }

    fn exited(&mut self) -> io::Result<bool> {
        if self.reaped {
            return Err(io::Error::from_raw_os_error(
                rustix::io::Errno::CHILD.raw_os_error(),
            ));
        }
        match waitid(
            WaitId::Pid(self.pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            // Darwin can return a pending stop event despite the EXITED filter.
            // A stopped leader still needs a signal before blocking reaping.
            Ok(status) => {
                Ok(status
                    .is_some_and(|status| status.exited() || status.killed() || status.dumped()))
            }
            Err(rustix::io::Errno::INTR) => Ok(false),
            Err(rustix::io::Errno::CHILD) => {
                // The caller must not install an external child reaper. If one
                // nevertheless consumed this child, its PID is no longer ours.
                self.reaped = true;
                Err(rustix::io::Errno::CHILD.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Darwin signals a snapshot of group members. Forks during that traversal
    /// can miss one signal, so rescan/re-signal before releasing our PID reservation.
    fn kill_group(&mut self, force: bool) -> Result<CleanupReport, CleanupFailure> {
        // waitid below inspects the command itself, including its zombie state.
        // Darwin cannot return BSDInfo for an exited, unreaped command.
        let command = self.pid;
        self.kill_group_with(
            force,
            |group| group_snapshot(group, command),
            std::time::Instant::now,
        )
    }

    fn kill_group_with(
        &mut self,
        force: bool,
        mut inspect: impl FnMut(Pid) -> io::Result<Vec<GroupMember>>,
        mut now: impl FnMut() -> std::time::Instant,
    ) -> Result<CleanupReport, CleanupFailure> {
        if self.reaped {
            return Ok(CleanupReport::default());
        }
        let started = now();
        let inspection_deadline = started + INSPECTION_TIMEOUT;
        let mut cleanup_deadline = force.then_some(started + CLEANUP_TIMEOUT);
        let mut quiescent = None;
        let mut report = CleanupReport::default();
        loop {
            // ECHILD disarms before any further signal. The runtime must own
            // child reaping exclusively during the syscall gap that remains.
            let leader_exited = self.exited().map_err(|_| CleanupFailure::LeaderStatus)?;
            let mut should_signal = true;
            let inspection_error = match inspect(self.group()) {
                Ok(snapshot) => {
                    let running = snapshot.iter().any(|member| member.runnable);
                    report.background_interrupted |= running;
                    if leader_exited && !running {
                        // Two equal complete snapshots close the interval where
                        // a member forks after enumeration, then becomes a zombie
                        // before its state is read. Start identity also detects reuse.
                        if quiescent.as_ref() == Some(&snapshot) {
                            return Ok(report);
                        }
                        quiescent = Some(snapshot);
                        // A signal here could kill an omitted child before the
                        // next snapshot, hiding that background work was interrupted.
                        should_signal = false;
                    } else {
                        quiescent = None;
                    }
                    None
                }
                Err(error) => {
                    quiescent = None;
                    // Unrelated /proc churn does not establish group activity.
                    // Keep inspecting until proof or the classification deadline.
                    should_signal = !leader_exited || cleanup_deadline.is_some();
                    Some(error)
                }
            };
            let observed_at = now();
            if cleanup_deadline.is_none() && observed_at >= inspection_deadline {
                // Inspection was inconclusive. Forced cleanup gets its own full
                // budget; a busy host cannot consume that budget before signaling.
                report.inspection_failed = true;
                should_signal = true;
            }
            let deadline_reached = cleanup_deadline.is_some_and(|end| observed_at >= end);
            should_signal |= force || deadline_reached;
            let signal_error = if should_signal {
                cleanup_deadline.get_or_insert(observed_at + CLEANUP_TIMEOUT);
                // A signal after failed inspection may interrupt unseen work.
                // Preserve that uncertainty even if later snapshots succeed.
                report.inspection_failed |= inspection_error.is_some();
                self.signal_group().err()
            } else {
                None
            };
            if deadline_reached {
                return Err(if let Some(error) = inspection_error {
                    CleanupFailure::inspection(error)
                } else if signal_error.is_some() {
                    CleanupFailure::SignalFailed
                } else {
                    CleanupFailure::QuiescenceTimeout
                });
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// A durable job now owns the group. Only the empty placeholder is
    /// ours to stop, even if signaling or waiting for it fails. A stopped
    /// placeholder cannot observe EOF on its input pipe.
    pub(super) fn retire_placeholder(mut self) -> io::Result<()> {
        self.reaped = true;
        self.child.kill()?;
        self.child.wait().map(drop)
    }

    fn release_job(mut self) {
        // Disarm Drop and hand group cleanup to the guard. An embedded
        // daemon can stop while its parent process stays alive. Reap both
        // children there without holding up shutdown of the Tokio runtime.
        self.reaped = true;
        let guard = self.guard.take().map(ShellGuard::release);
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = self.child.wait();
            if let Some(mut guard) = guard {
                let _ = guard.wait();
            }
        });
    }

    pub(super) fn reap(&mut self) -> io::Result<ExitStatus> {
        if self.reaped {
            return Err(rustix::io::Errno::CHILD.into());
        }
        match self.child.wait() {
            Ok(status) => {
                self.reaped = true;
                Ok(status)
            }
            Err(error) => {
                if error.raw_os_error() == Some(rustix::io::Errno::CHILD.raw_os_error()) {
                    self.reaped = true;
                }
                Err(error)
            }
        }
    }
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if !self.reaped {
            if self.kill_group(true).is_err() && !self.reaped {
                let _ = self.child.kill();
            }
            // A dropped execution future leaves no detached cleanup task. As
            // with any SIGKILL, a kernel-uninterruptible child can delay wait.
            let _ = self.reap();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Finished,
    Cancelled,
    TimedOut,
    OutputLimit,
    BindFailed,
    CaptureFailed,
    /// The runtime wants the call's turn back; the command may detach.
    Detach,
}

/// The most output a detached call shows of what its command printed so
/// far, and the most a job's exit report quotes, in bytes.
pub const JOB_TAIL_BYTES: usize = 2 * 1024;

pub(super) enum Shell {
    User,
    Agent { guarded: bool },
}

pub(super) async fn bash(
    args: BashArgs,
    context: &ToolContext,
    cancellation: Cancellation,
    shell: Shell,
) -> Result<ToolResult, ToolError> {
    let timeout = if let Some(label) = &args.monitor {
        if label.trim().is_empty()
            || label.len() > 120
            || label
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(refusal(
                "Use a single-line monitor label of 1 to 120 bytes".into(),
            ));
        }
        if args.command.trim().is_empty() {
            return Err(refusal("Give the monitor a command".into()));
        }
        let seconds = args.timeout.unwrap_or(300.0);
        if !(1.0..=1800.0).contains(&seconds) || seconds.fract() != 0.0 {
            return Err(refusal(
                "Use a whole monitor timeout from 1 to 1800 seconds".into(),
            ));
        }
        if args
            .every_seconds
            .is_some_and(|n| n == 0 || f64::from(n) > seconds)
        {
            return Err(refusal(
                "Use positive every_seconds at most the monitor timeout".into(),
            ));
        }
        if !matches!(shell, Shell::Agent { .. })
            || !context
                .jobs
                .as_ref()
                .is_some_and(|host| host.allows_monitor())
        {
            return Err(refusal("This chat cannot run command monitors".into()));
        }
        Some(Duration::from_secs(seconds as u64))
    } else {
        if args.every_seconds.is_some() {
            return Err(refusal(
                "Set monitor to a short label when using every_seconds".into(),
            ));
        }
        if args.report_each {
            return Err(refusal(
                "Set monitor to a short label when using report_each".into(),
            ));
        }
        args.timeout.map(timeout_duration).transpose()?
    };
    if args.command.contains('\0') || args.command.len() > 1024 * 1024 {
        return Err(refusal(
            "shell command contains NUL or exceeds 1 MiB".into(),
        ));
    }
    if !context.shell.is_absolute() || !context.shell.is_file() {
        return Err(refusal(
            "shell must be an existing absolute executable path".into(),
        ));
    }
    let (guarded, source) = match shell {
        Shell::User => (true, GateSource::User),
        Shell::Agent { guarded } => (guarded || args.monitor.is_some(), GateSource::Agent(&args)),
    };
    let frame = match (args.every_seconds, timeout) {
        (Some(interval), Some(duration)) => {
            super::gate::encode_repeat_gate(&context.shell, &args.command, interval, duration)
        }
        _ => super::encode_exec_gate(&context.shell, &args.command, guarded),
    }
    .map_err(preflight_error)?;
    execute_gated(frame, context, cancellation, timeout, guarded, source).await
}

pub(super) enum GateSource<'a> {
    User,
    Agent(&'a BashArgs),
    Git,
}

fn gate_directory(context: &ToolContext) -> Result<PathBuf, ToolError> {
    validate_environment(context).map_err(preflight_error)?;
    let cwd = std::fs::canonicalize(&context.cwd)
        .map_err(ToolError::from)
        .map_err(preflight_error)?;
    if !context.exec_helper.is_absolute() || !context.exec_helper.is_file() {
        return Err(refusal(
            "execution helper must be an existing absolute executable path".into(),
        ));
    }
    Ok(cwd)
}

enum ErrorPipe {
    Separate,
    Merged,
    Discard,
}

fn spawn_gate(
    context: &ToolContext,
    cwd: PathBuf,
    guard: Option<ShellGuard>,
    model_tool: bool,
    errors: ErrorPipe,
) -> Result<(OwnedProcess, ChildStdout, Option<ChildStderr>), ToolError> {
    let group = guard
        .as_ref()
        .map_or(0, |guard| guard.group.as_raw_nonzero().get());
    // The pipes are made while no process starts, so no other start of this
    // crate inherits them, and the command starts while no pipe is made, so
    // it inherits no other call's; it would keep that call's output open.
    let ((gate_reader, gate), (stdout, stdout_writer), stderr) =
        super::spawning::exclusive(|| -> io::Result<_> {
            // A call that may detach writes stdout and stderr to one pipe,
            // which a spooler can take over whole.
            let stderr = match errors {
                ErrorPipe::Separate => Some(io::pipe()?),
                ErrorPipe::Merged | ErrorPipe::Discard => None,
            };
            Ok((io::pipe()?, io::pipe()?, stderr))
        })
        .map_err(startup_io)?;
    let (stderr, stderr_writer) = match stderr {
        Some((reader, writer)) => (Some(reader), Stdio::from(writer)),
        None if matches!(errors, ErrorPipe::Discard) => (None, Stdio::null()),
        None => (
            None,
            Stdio::from(stdout_writer.try_clone().map_err(startup_io)?),
        ),
    };
    // The command takes the only ends it writes to: those the parent held
    // close with the `Command`, or the pipes would never end.
    let (child, tool_group) = super::spawning::shared(|| {
        let mut command = Command::new(&context.exec_helper);
        command
            .arg("__exec-gate")
            .env_clear()
            .envs(context.environment.iter().map(|(key, value)| (key, value)))
            .env("PWD", &cwd)
            .current_dir(cwd)
            .stdin(Stdio::from(gate_reader))
            .stdout(Stdio::from(stdout_writer))
            .stderr(stderr_writer)
            .process_group(group);
        if model_tool {
            command.env(MARKER, "1");
        }
        command.spawn().map(|child| {
            // A guarded command joins the placeholder's group. That
            // leader, not the shell, reserves its group number.
            let group = if group == 0 { child.id() } else { group as u32 };
            (child, model_tool.then(|| ToolGroup::register(group)))
        })
    })
    .map_err(startup_io)?;
    // Install ownership before converting stdio to async handles: registration
    // can fail after spawn, and std::process::Child does not kill on drop.
    let mut process = OwnedProcess::new(child).map_err(startup_io)?;
    process.guard = guard;
    process._tool_group = tool_group;
    process.gate = Some(
        ChildStdin::from_std(std::process::ChildStdin::from(OwnedFd::from(gate)))
            .map_err(|_| refusal("could not register execution gate stdin".into()))?,
    );
    let stdout = ChildStdout::from_std(std::process::ChildStdout::from(OwnedFd::from(stdout)))
        .map_err(|_| refusal("could not register shell stdout".into()))?;
    let stderr = stderr
        .map(|reader| ChildStderr::from_std(std::process::ChildStderr::from(OwnedFd::from(reader))))
        .transpose()
        .map_err(|_| refusal("could not register shell stderr".into()))?;

    Ok((process, stdout, stderr))
}

/// No command can run while the observer is binding its identity.
/// Keep the grant separate from this public frame in every guarded mode.
async fn send_gate_frame(
    process: &mut OwnedProcess,
    gate_payload: &[u8],
    observer: &dyn ProcessObserver,
    cancellation: &Cancellation,
    deadline: Instant,
) -> (Option<ProcessIdentity>, Stop, bool) {
    let mut recorded = None;
    let mut stop = match process_identity(process.pid, process.group()) {
        Ok(identity) => {
            recorded = Some(identity.clone());
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Stop::Cancelled,
                _ = sleep_until(deadline) => Stop::TimedOut,
                result = observer.spawned(identity) => {
                    if result.is_ok() { Stop::Finished } else { Stop::BindFailed }
                }
            }
        }
        Err(_) => Stop::BindFailed,
    };
    let bind_failed_before_frame = stop == Stop::BindFailed;
    if stop == Stop::Finished {
        // The observer may itself cancel the token and still return Ok in the
        // same poll. Do not release a command after that cancellation.
        if cancellation.is_cancelled() {
            stop = Stop::Cancelled;
        } else if Instant::now() >= deadline {
            stop = Stop::TimedOut;
        }
    }
    if stop == Stop::Finished {
        stop = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Stop::Cancelled,
            _ = sleep_until(deadline) => Stop::TimedOut,
            write = process.gate.as_mut().expect("gate is owned until release").write_all(gate_payload) => {
                if write.is_ok() { Stop::Finished } else { Stop::BindFailed }
            }
        };
    }
    if stop == Stop::Finished {
        if cancellation.is_cancelled() {
            stop = Stop::Cancelled;
        } else if Instant::now() >= deadline {
            stop = Stop::TimedOut;
        }
    }
    (recorded, stop, bind_failed_before_frame)
}

/// Only model shell commands can detach into a background job.
pub(super) async fn execute_gated(
    gate_payload: Vec<u8>,
    context: &ToolContext,
    cancellation: Cancellation,
    timeout: Option<Duration>,
    guarded: bool,
    source: GateSource<'_>,
) -> Result<ToolResult, ToolError> {
    let model_tool = !matches!(source, GateSource::User);
    let (detachable, background, monitor) = match source {
        GateSource::Agent(args) => (
            Some(args.command.as_str()),
            args.background,
            args.monitor.as_deref().map(|label| (label, args)),
        ),
        GateSource::User | GateSource::Git => (None, false, None),
    };
    // Until the gate receives a frame the helper has no command to execute.
    // A cancelled model invocation here is a known refusal. User shells
    // and Git retain their existing cancellation result.
    let startup_error = |error| match error {
        ToolError::Cancelled if detachable.is_some() => {
            refusal("Command cancelled before launch".into())
        }
        other => preflight_error(other),
    };
    check_cancelled(&cancellation).map_err(startup_error)?;
    let started = Instant::now();
    let execution_deadline = timeout
        .map(|limit| {
            started.checked_add(limit).ok_or_else(|| {
                refusal("timeout is too large. Omit timeout to wait for completion".into())
            })
        })
        .transpose()?;
    // Setup has its own bound. After the grant only a caller-supplied
    // timeout may stop a command for elapsed time.
    let setup_limit = timeout.map_or(context.limits.max_execution_time, |limit| {
        limit.min(context.limits.max_execution_time)
    });
    let deadline = started
        .checked_add(setup_limit)
        .ok_or_else(|| refusal("execution setup timeout is too large".into()))?;
    let cwd = gate_directory(context)?;
    let capture = OutputCapture::new(context, DisplayMode::Tail).map_err(preflight_error)?;
    let guard = if guarded {
        Some(
            ShellGuard::start(&context.exec_helper, &cancellation, deadline)
                .await
                .map_err(startup_error)?,
        )
    } else {
        None
    };
    let host = detachable.and(context.jobs.clone());
    let errors = if host.is_some() {
        ErrorPipe::Merged
    } else {
        ErrorPipe::Separate
    };
    let (mut process, stdout, stderr) = spawn_gate(context, cwd, guard, model_tool, errors)?;
    let (recorded, mut stop, failed_before_frame) = send_gate_frame(
        &mut process,
        &gate_payload,
        &*context.process_observer,
        &cancellation,
        deadline,
    )
    .await;
    // Later writes to the gate can also report BindFailed. Only here,
    // before sending any part of a model command, do we know the helper
    // never received it. User shells and Git have their own recovery.
    let bind_failed_before_frame = detachable.is_some() && failed_before_frame;
    let mut running = Running {
        process,
        stdout,
        stderr_open: stderr.is_some(),
        stderr,
        capture,
        stdout_open: true,
        shell_exited: false,
    };
    // A monitor must be recorded and have an output reader before its first
    // byte. Keep the grant here while the host takes over the process and
    // its output pipe. Even a complete frame cannot execute on owner loss.
    if stop == Stop::Finished
        && let Some((label, args)) = monitor
    {
        let mut grant = running.process.gate.take().expect("monitor gate");
        let identity = recorded.expect("monitor process recorded");
        let pid = identity.pid;
        let job = BackgroundJob {
            running,
            identity,
            command: detachable.expect("monitor command").into(),
            monitor: Some(label.into()),
            every_seconds: args.every_seconds,
            report_each: args.report_each,
            deadline: execution_deadline,
            timeout,
            started,
            helper: context.exec_helper.clone(),
            slot: None,
        };
        let id = host.expect("monitor host").adopt(job).await.map_err(|_| {
            refusal("Quip could not start a monitor job. Check available background slots".into())
        })?;
        if Instant::now() >= deadline {
            return Err(refusal("Monitor setup timed out before launch".into()));
        }
        let granted = tokio::select! {
            biased;
            _ = cancellation.cancelled() => false,
            _ = sleep_until(deadline) => false,
            written = grant.write(&[super::gate::SHELL_GRANT]) => matches!(written, Ok(1)),
        };
        drop(grant);
        if !granted {
            return Err(refusal("Monitor cancelled before launch".into()));
        }
        return Ok(detached(id, pid, String::new(), started));
    }
    if stop == Stop::Finished && guarded {
        // EOF can also mean the daemon died. A guarded shell needs this
        // explicit grant after its complete frame before EOF may release it.
        stop = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Stop::Cancelled,
            _ = sleep_until(deadline) => Stop::TimedOut,
            write = running.process.gate.as_mut().expect("owned execution gate").write_all(&[super::gate::SHELL_GRANT]) => {
                if write.is_ok() { Stop::Finished } else { Stop::BindFailed }
            }
        };
    }
    if stop == Stop::Finished {
        // A complete, authorized frame plus EOF grants execution. On cancellation the pipe
        // stays in OwnedProcess until its Drop/cleanup has stopped the helper.
        drop(running.process.gate.take());
    }
    let running_setup = stop != Stop::Finished;
    if stop == Stop::Finished {
        let mut wanted: Option<JobFuture<'_, ()>> = host.as_ref().map(|host| {
            if background && host.allows_background_request() {
                return Box::pin(std::future::ready(())) as JobFuture<'_, ()>;
            }
            host.wanted_after(started + host.detach_after())
        });
        loop {
            stop = running
                .pump(
                    &cancellation,
                    execution_deadline,
                    Some(&*context.process_observer),
                    wanted.as_mut(),
                )
                .await;
            if stop != Stop::Detach {
                break;
            }
            // The ready detach branch can race a cancellation or deadline.
            // Honor a stop before handing ownership to the job monitor.
            if cancellation.is_cancelled() {
                stop = Stop::Cancelled;
                break;
            }
            if execution_deadline.is_some_and(|end| Instant::now() >= end) {
                stop = Stop::TimedOut;
                break;
            }
            wanted = None;
            let (Some(host), Some(command), Some(identity)) =
                (host.as_ref(), detachable, recorded.clone())
            else {
                return Err(ToolError::Uncertain(
                    "a command without a job host asked to detach".into(),
                ));
            };
            let mut output_so_far = running.capture.tail(JOB_TAIL_BYTES);
            let cut_start = running.capture.omits(output_so_far.len());
            let pid = identity.pid;
            let job = BackgroundJob {
                running,
                identity,
                command: command.into(),
                monitor: None,
                every_seconds: None,
                report_each: false,
                deadline: execution_deadline,
                started,
                timeout,
                helper: context.exec_helper.clone(),
                slot: None,
            };
            match host.adopt(job).await {
                Ok(job) => {
                    host.filter_preview(&mut output_so_far, cut_start);
                    return Ok(detached(job, pid, output_so_far, started));
                }
                Err(job) => {
                    running = job.running;
                    context.process_observer.retained_in_foreground();
                    if let Some(mut slot) = job.slot {
                        // Keep draining output and honor the original deadline
                        // while waiting. Steering may have been withdrawn.
                        wanted = Some(Box::pin(async move {
                            if slot.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                            if !(background && host.allows_background_request()) {
                                host.wanted().await;
                            }
                        }));
                    }
                }
            }
        }
    }

    let Settled {
        status,
        capture,
        shell_exited,
        cleanup,
        drain,
        output_complete,
    } = running.settle(stop).await?;
    let drained = drain == Drain::Complete;
    // A short command can already have exited when we first poll it.
    // Its last pipe buffer is still subject to the output limit.
    if stop == Stop::Finished && capture.is_limited() {
        stop = Stop::OutputLimit;
    }
    let cleanup_failed = cleanup.is_err();
    let background_interrupted = stop == Stop::Finished
        && cleanup
            .as_ref()
            .is_ok_and(|report| report.background_interrupted);
    let group_inspection_failed = cleanup
        .as_ref()
        .is_ok_and(|report| report.inspection_failed);
    let exit_warning = cleanup
        .as_ref()
        .ok()
        .and_then(|report| report.exit_warning(stop, output_complete));
    let exit_code = exit_code(status);
    // Quip chose to stop a command at its timeout or output limit. Forced
    // cleanup succeeds only after two equal snapshots show the leader exited
    // and no member runnable, and the group signal also reaches members no
    // snapshot saw, so a failed inspection is not a reason for doubt here.
    // A model timeout with a surviving pipe holder is handled separately.
    let verified_stop = !cleanup_failed
        && drained
        && (matches!(stop, Stop::TimedOut | Stop::OutputLimit)
            || (bind_failed_before_frame && output_complete));
    // Transient inspection errors before the verified final snapshots do
    // not change the eventual stop. Only the executor can establish that
    // this was a user's durable pause of the same attempt.
    let cancelled_group_stopped =
        stop == Stop::Cancelled && !running_setup && !cleanup_failed && drained && output_complete;
    let cancelled_before_launch = running_setup
        && stop == Stop::Cancelled
        && !cleanup_failed
        && drained
        && !group_inspection_failed;
    let recovered = exit_warning.filter(|_| model_tool && shell_exited);
    // A known failure of the local invocation is actionable even when a
    // separate process inherited the pipe. The model must inspect external
    // effects before retrying. Never replay the command on its behalf.
    let timed_out_with_open_pipe = detachable.is_some()
        && !running_setup
        && verified_timeout_with_open_pipe(stop, &cleanup, drain);
    let uncertain = !verified_stop
        && !timed_out_with_open_pipe
        && recovered.is_none()
        && !cancelled_before_launch
        && (stop != Stop::Finished
            || cleanup_failed
            || !output_complete
            || background_interrupted
            || group_inspection_failed);
    let mut metadata = json!({
        "exit_code": exit_code,
        "wall_time_seconds": started.elapsed().as_secs_f64(),
        "timed_out": !running_setup && stop == Stop::TimedOut,
        "setup_timed_out": running_setup && stop == Stop::TimedOut,
        "cancelled": stop == Stop::Cancelled,
        "cancelled_group_stopped": cancelled_group_stopped,
        "binding_failed": stop == Stop::BindFailed,
        "capture_failed": stop == Stop::CaptureFailed || drain == Drain::Failed,
        "cleanup_failed": cleanup_failed,
        "background_interrupted": background_interrupted,
        "group_inspection_failed": group_inspection_failed,
        "output_complete": output_complete,
        "outcome_unknown": uncertain,
        "shell_exited_before_stop": shell_exited,
        "display": super::display(ToolDisplay {
            lines: Some(capture.captured_lines()),
            ..ToolDisplay::default()
        }),
    });
    if let Err(reason) = &cleanup {
        metadata["cleanup_failure"] = json!(reason);
    }
    if timed_out_with_open_pipe {
        metadata["output_pipe_open"] = true.into();
    }
    // Losing the attachment does not erase the verified exit of a model
    // command. Keep the bounded preview, never a passing goal check.
    let retain_on_failure = detachable.is_some() && !uncertain && !cleanup_failed && drained;
    let mut result = capture
        .finish_with_storage(
            metadata,
            !status.success() || uncertain || recovered.is_some() || stop != Stop::Finished,
            retain_on_failure,
        )
        .map_err(|_| {
            ToolError::Uncertain(
                "shell finished but its captured output could not be stored".into(),
            )
        })?;
    let timeout = if running_setup {
        setup_limit
    } else {
        timeout.unwrap_or_default()
    };
    let note = match stop {
        Stop::Finished => None,
        Stop::Cancelled if cancelled_before_launch => Some("Cancelled before the command started.".to_owned()),
        Stop::Cancelled if cancelled_group_stopped => Some("Command cancelled. The process group was stopped. Check for partial changes and any processes that left the group before retrying.".to_owned()),
        Stop::Cancelled => Some("Command cancelled. Check for partial effects before continuing.".to_owned()),
        Stop::TimedOut if running_setup && verified_stop => Some(format!("Shell startup timed out after {} seconds. No command was started.", setup_limit.as_secs_f64())),
        Stop::TimedOut if running_setup => Some("Shell startup timed out. Check the helper process before retrying.".to_owned()),
        Stop::TimedOut if timed_out_with_open_pipe => Some(format!("Command timed out after {} seconds. Quip stopped the local process group. A separate process still held an output pipe. Remote work may still be running or may already have taken effect. Continue debugging with a read-only status check. Verify any effects before repeating the command.", timeout.as_secs_f64())),
        Stop::TimedOut if verified_stop => Some(format!("Command timed out after {} seconds and its process group was stopped. Changes made before the stop remain, and a process that left the group may still be running; check both before re-running.", timeout.as_secs_f64())),
        Stop::TimedOut => Some(format!("Command timed out after {} seconds; partial external effects may require reconciliation.", timeout.as_secs_f64())),
        Stop::OutputLimit if verified_stop => Some("Command reached its output capture limit and its process group was stopped. Changes made before the stop remain, and a process that left the group may still be running; check both before re-running.".to_owned()),
        Stop::OutputLimit => Some("Command stopped at its output capture limit; captured bytes are available, and external effects may require reconciliation.".to_owned()),
        Stop::BindFailed if verified_stop => Some("Quip could not record the shell process. No command was started.".to_owned()),
        Stop::BindFailed => Some("The spawned process identity could not be recorded; its group was stopped before releasing the command.".to_owned()),
        Stop::CaptureFailed | Stop::Detach => Some("Shell output capture failed; external effects require reconciliation.".to_owned()),
    };
    if let Some(note) = note {
        result.content.push(ContentBlock::text(note));
    }
    if stop == Stop::Finished
        && !status.success()
        && !context.artifacts.is_ephemeral()
        && result.content.iter().any(|block| {
            matches!(block, ContentBlock::Text { text, .. }
            if text.contains("Permission denied (publickey")
                || text.contains("Could not open a connection to your authentication agent")
                || text.contains("Error connecting to agent:"))
        })
    {
        let id = context
            .environment
            .iter()
            .find(|(key, _)| key == super::SESSION_ID_VARIABLE)
            .and_then(|(_, value)| value.to_str()?.parse::<quip_types::SessionId>().ok())
            .map_or_else(|| "<chat-id>".to_owned(), |id| id.to_string());
        result.content.push(ContentBlock::text(format!(
            "If SSH works in a terminal on this host, this chat may have an outdated SSH agent. \
             Run `quip session refresh-env {id}` from that terminal outside Quip. \
             The change applies on the next turn. Keep keys and environment values private."
        )));
    }
    if let Err(reason) = cleanup {
        result.content.push(ContentBlock::text(reason.note()));
    }
    if let Some(warning) = recovered {
        result.content.push(ContentBlock::text(format!(
            "{warning} The shell exit code was {exit_code}. Use the captured output and check for partial effects or processes outside the group before retrying. Continue with the remaining work."
        )));
    } else {
        if background_interrupted {
            result.content.push(ContentBlock::text("Background work remained after the shell exited. Its owned process group was stopped. Check for partial effects before continuing."));
        }
        if group_inspection_failed
            && !verified_stop
            && !timed_out_with_open_pipe
            && !cancelled_group_stopped
        {
            result.content.push(ContentBlock::text("The shell exited, but remaining process-group activity could not be verified. Inspect the recorded process identity before continuing."));
        }
    }
    if !output_complete && stop != Stop::OutputLimit {
        result
            .content
            .push(ContentBlock::text("Captured output is incomplete."));
        if drain == Drain::Failed {
            result.content.push(ContentBlock::text(
                "Quip could not finish reading or recording the command output.",
            ));
        } else if drain == Drain::Open && !cleanup_failed && !timed_out_with_open_pipe {
            result.content.push(ContentBlock::text(
                "A process outside the stopped group may still hold the output pipes. Check for a surviving command before retrying. Run terminal captures in the foreground and make the program inside the terminal exit on its own deadline.",
            ));
        }
    }
    Ok(result)
}

const CLEANUP_FAILED: &str = "Quip could not verify that the process group stopped. Check for surviving work before continuing.";

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// The provisional result of a call whose command detached into `job`.
fn detached(job: String, pid: u32, output_so_far: String, started: Instant) -> ToolResult {
    let shown = json!({
        "status": "detached",
        "job": job,
        "pid": pid,
        "output_so_far": output_so_far,
        "note": quip_types::JOB_DETACHED_NOTE,
    });
    let text = serde_json::to_string_pretty(&shown).unwrap_or_else(|_| shown.to_string());
    let mut structured_content = shown;
    structured_content["outcome_unknown"] = false.into();
    structured_content["wall_time_seconds"] = started.elapsed().as_secs_f64().into();
    ToolResult {
        content: vec![ContentBlock::text(text)],
        is_error: false,
        full_output: None,
        structured_content,
    }
}

/// A released command: its process, its pipes and the output so far. A
/// command that may detach writes all its output to `stdout`.
struct Running {
    process: OwnedProcess,
    stdout: ChildStdout,
    stderr: Option<ChildStderr>,
    capture: OutputCapture,
    stdout_open: bool,
    stderr_open: bool,
    shell_exited: bool,
}

/// What stopping a command observed.
struct Settled {
    status: ExitStatus,
    capture: OutputCapture,
    shell_exited: bool,
    cleanup: Result<CleanupReport, CleanupFailure>,
    drain: Drain,
    output_complete: bool,
}

impl Running {
    /// Capture output until the command finishes, `stop_token` is cancelled,
    /// the deadline passes, capture fails or reaches its limit, or `detach`
    /// resolves.
    async fn pump(
        &mut self,
        stop_token: &Cancellation,
        deadline: Option<Instant>,
        observer: Option<&dyn ProcessObserver>,
        mut detach: Option<&mut JobFuture<'_, ()>>,
    ) -> Stop {
        let mut stdout_chunk = [0_u8; 8192];
        let mut stderr_chunk = [0_u8; 8192];
        let mut poll = interval(POLL_INTERVAL);
        loop {
            let detach_wait = async {
                match detach.as_deref_mut() {
                    Some(wanted) => wanted.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = stop_token.cancelled() => return Stop::Cancelled,
                _ = wait_deadline(deadline) => return Stop::TimedOut,
                _ = detach_wait => return Stop::Detach,
                _ = poll.tick() => {
                    match self.process.exited() {
                        // A background child may have inherited either writer.
                        // Stop the group first, then drain the buffered output
                        // with a deadline in settle, even for an untimed call.
                        Ok(true) => {
                            self.shell_exited = true;
                            return Stop::Finished;
                        }
                        Ok(false) => {}
                        Err(_) => return Stop::CaptureFailed,
                    }
                }
                read = self.stdout.read(&mut stdout_chunk), if self.stdout_open => {
                    match read {
                        Ok(0) => self.stdout_open = false,
                        Ok(length) => if let Some(stop) = self.captured(&stdout_chunk[..length], observer) {
                            return stop;
                        },
                        Err(_) => return Stop::CaptureFailed,
                    }
                }
                read = drain_one(self.stderr.as_mut(), &mut stderr_chunk), if self.stderr_open => {
                    match read {
                        Ok(0) => self.stderr_open = false,
                        Ok(length) => if let Some(stop) = self.captured(&stderr_chunk[..length], observer) {
                            return stop;
                        },
                        Err(_) => return Stop::CaptureFailed,
                    }
                }
            }
        }
    }

    fn captured(&mut self, bytes: &[u8], observer: Option<&dyn ProcessObserver>) -> Option<Stop> {
        match self.capture.push(bytes) {
            Ok(keep_going) => {
                if let Some(observer) = observer {
                    observer.output(bytes);
                }
                (!keep_going).then_some(Stop::OutputLimit)
            }
            Err(_) => Some(Stop::CaptureFailed),
        }
    }

    /// Stop remaining members of the process group, drain the pipes
    /// briefly and reap the shell. Cleanup can block this thread for about
    /// two seconds.
    async fn settle(mut self, stop: Stop) -> Result<Settled, ToolError> {
        // Keep the unreaped group leader reserved until every signal is sent.
        let cleanup = self.process.kill_group(stop != Stop::Finished);
        if cleanup.is_err() && !self.process.reaped {
            let _ = self.process.child.kill();
        }
        let stderr_open = self.stderr_open;
        let drain = drain_pipes(
            self.stdout_open.then_some(&mut self.stdout),
            self.stderr.as_mut().filter(|_| stderr_open),
            &mut self.capture,
            Instant::now() + DRAIN_TIMEOUT,
        )
        .await;
        let status = self
            .process
            .reap()
            .map_err(|_| ToolError::Uncertain("could not reap the shell process".into()))?;
        let output_complete =
            drain == Drain::Complete && !self.capture.is_limited() && stop != Stop::CaptureFailed;
        Ok(Settled {
            cleanup,
            status,
            capture: self.capture,
            shell_exited: self.shell_exited,
            drain,
            output_complete,
        })
    }
}

/// A `bash` command that keeps running after its call settled. Dropping it
/// stops its process group, as dropping a running call does.
pub struct BackgroundJob {
    running: Running,
    identity: ProcessIdentity,
    command: String,
    monitor: Option<String>,
    every_seconds: Option<u32>,
    report_each: bool,
    deadline: Option<Instant>,
    timeout: Option<Duration>,
    started: Instant,
    /// Runs the spooler.
    helper: PathBuf,
    slot: Option<tokio::sync::watch::Receiver<()>>,
}

/// How a background job ended.
#[derive(Clone, Debug, PartialEq)]
pub struct JobEnd {
    /// The shell's exit code, or 128 plus the signal that ended it; `None`
    /// when it could not be observed.
    pub exit_code: Option<i32>,
    /// The call's timeout stopped it.
    pub timed_out: bool,
    /// It was killed on request.
    pub killed: bool,
    /// The newest output, at most 2 KiB.
    pub tail: String,
    /// Every captured byte, when the tail leaves some out.
    pub output: Option<BlobRef>,
    /// What the stop could not verify or keep, for the reader.
    pub notes: Vec<String>,
}

impl BackgroundJob {
    /// Return the same command to the foreground until a slot opens. Use
    /// only after confirming no job was recorded, with a subscription
    /// established before checking the limit.
    pub fn wait_for_slot(mut self, slot: tokio::sync::watch::Receiver<()>) -> Self {
        self.slot = Some(slot);
        self
    }

    /// Call only after the journal has committed the job. Ordinary jobs may
    /// continue for a replacement daemon. Monitors need the original event
    /// reader, credential filter and deadline, so the guard stops those
    /// groups as soon as the daemon's lifeline closes.
    pub fn keep_on_restart(&mut self) {
        if self.monitor.is_none()
            && let Some(guard) = &mut self.running.process.guard
        {
            // If the guard already exited, its cleanup is underway and
            // the monitor must still report the recorded job's outcome.
            let _ = guard.keep_job(&self.identity);
        }
    }

    /// The process identity recorded when the command started.
    pub fn identity(&self) -> &ProcessIdentity {
        &self.identity
    }

    /// The command's text.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The requested event label, only for a monitored command.
    pub fn monitor(&self) -> Option<&str> {
        self.monitor.as_deref()
    }

    /// Seconds between checks, absent for a streaming command.
    pub fn every_seconds(&self) -> Option<u32> {
        self.every_seconds
    }

    /// Whether the monitor requested commentary on every reading.
    pub fn report_each(&self) -> bool {
        self.report_each
    }

    /// The call’s timeout, or no execution deadline.
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// How long the job may still run before its timeout stops it.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|end| end.saturating_duration_since(Instant::now()))
    }

    /// Time since the call started, including time in the foreground.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// After spooling fails, take a reader before calling [`Self::finish`].
    /// Each call returns up to 8192 recent raw bytes and whether earlier
    /// bytes are missing. The reader does not keep the process or pipes open.
    /// Filter the bytes before showing them, including any partial first line.
    pub fn watch_tail(&mut self) -> impl Fn() -> (Vec<u8>, bool) + Send + Sync + 'static + use<> {
        self.running.capture.watch_tail()
    }

    /// Run until the command exits, its timeout or output limit stops it, or
    /// `kill` is cancelled; then stop its process group and report. When
    /// `release` is cancelled first, release the command, as
    /// [`BackgroundJob::release`] does, and report nothing. Cleanup can block
    /// this thread for about two seconds.
    pub async fn finish(mut self, kill: Cancellation, release: Cancellation) -> Option<JobEnd> {
        let mut released: JobFuture<'_, ()> = Box::pin(release.cancelled_owned());
        let stop = self
            .running
            .pump(&kill, self.deadline, None, Some(&mut released))
            .await;
        drop(released);
        if stop == Stop::Detach {
            self.release();
            return None;
        }
        let mut notes = Vec::new();
        let (exit_code, mut capture) = match self.running.settle(stop).await {
            Ok(settled) => {
                match settled.cleanup {
                    Err(reason) => notes.push(reason.note()),
                    Ok(report) => {
                        if let Some(warning) = report.cleanup_warning(stop) {
                            notes.push(warning.to_owned());
                        }
                    }
                }
                match settled.drain {
                    Drain::Complete => {}
                    Drain::Open => notes.push(
                        "Output capture was incomplete. Another process may still hold the output pipes."
                            .to_owned(),
                    ),
                    Drain::Failed => notes.push(
                        "Quip could not finish reading or recording the command output.".to_owned(),
                    ),
                }
                (Some(exit_code(settled.status)), Some(settled.capture))
            }
            Err(error) => {
                notes.push(error.to_string());
                (None, None)
            }
        };
        // A cancellation or timeout can win the race with output waiting
        // in the pipe. The final drain can still exceed the limit.
        if stop == Stop::OutputLimit || capture.as_ref().is_some_and(OutputCapture::is_limited) {
            notes.push(super::spool::CAPTURE_LIMIT_NOTE.to_owned());
        }
        if stop == Stop::CaptureFailed {
            notes.push("Quip could not verify the process or save all its output.".to_owned());
        }
        let tail = capture
            .as_ref()
            .map(|capture| capture.tail(JOB_TAIL_BYTES))
            .unwrap_or_default();
        let output = match capture.as_mut() {
            Some(capture) if capture.omits(tail.len()) => match capture.store_all() {
                Ok(reference) => Some(reference),
                Err(_) => {
                    notes.push("The full output could not be stored.".to_owned());
                    None
                }
            },
            _ => None,
        };
        Some(JobEnd {
            exit_code,
            timed_out: stop == Stop::TimedOut,
            killed: stop == Stop::Cancelled,
            tail,
            output,
            notes,
        })
    }

    /// Release the command when the daemon stops. The guard stops monitors.
    /// The output pipes close, so a command that writes again ends.
    /// A spooled job keeps its output; see [`BackgroundJob::spool`].
    pub fn release(self) {
        self.running.process.release_job();
    }

    /// Hand the command's output to a spooler process that appends it,
    /// after the output so far, to a new file at `path`. The command then
    /// writes while its guard permits, and the daemon that watches it
    /// reads its output from the file. Gives the job back
    /// unchanged, with the file removed, when that fails.
    #[allow(clippy::result_large_err)]
    pub fn spool(mut self, path: &Path) -> Result<SpooledJob, (BackgroundJob, io::Error)> {
        let (artifacts, limit) = self.running.capture.storage();
        let started = if self.running.stderr.is_some() {
            Err(io::Error::other("the command's output is not on one pipe"))
        } else {
            self.running
                .stdout
                .as_fd()
                .try_clone_to_owned()
                .and_then(|reader| {
                    let reader = self.running.stdout_open.then_some(reader);
                    let capture = &mut self.running.capture;
                    super::spool::start(
                        path,
                        |file| capture.copy_to(file),
                        reader,
                        &self.helper,
                        limit,
                    )
                })
        };
        let (spool, spooler) = match started {
            Ok(started) => started,
            Err(error) => {
                // A duplicate of the pipe shares its blocking mode.
                let _ = rustix::io::ioctl_fionbio(self.running.stdout.as_fd(), true);
                if !error
                    .raw_os_error()
                    .is_some_and(|code| code == rustix::io::Errno::EXIST.raw_os_error())
                {
                    let _ = std::fs::remove_file(path);
                }
                return Err((self, error));
            }
        };
        let BackgroundJob {
            running,
            identity,
            command,
            monitor,
            every_seconds: _,
            report_each: _,
            deadline,
            timeout,
            helper: _,
            slot: _,
            started: _,
        } = self;
        Ok(SpooledJob {
            process: running.process,
            spool,
            spooler,
            identity,
            capture_all: monitor.is_some(),
            command,
            deadline,
            timeout,
            artifacts,
            limit,
        })
    }
}

/// A background job whose output a spooler writes to a file. Dropping it
/// stops its process group, as dropping a running call does.
pub struct SpooledJob {
    process: OwnedProcess,
    spool: super::Spool,
    spooler: Option<tokio::process::Child>,
    capture_all: bool,
    identity: ProcessIdentity,
    command: String,
    deadline: Option<Instant>,
    timeout: Option<Duration>,
    artifacts: Arc<dyn super::ArtifactSink>,
    limit: u64,
}

impl SpooledJob {
    /// The process identity recorded when the command started.
    pub fn identity(&self) -> &ProcessIdentity {
        &self.identity
    }

    /// The command's text.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The call’s timeout, or no execution deadline.
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// The spool its output goes to.
    pub fn spool_path(&self) -> &Path {
        self.spool.path()
    }

    /// A handle to the original spool for positional reads only. The
    /// monitor must leave the output collector's file offset untouched.
    pub fn monitor_reader(&self) -> std::sync::Arc<std::fs::File> {
        self.spool.reader()
    }

    /// Run until the command exits and its output is spooled, its timeout
    /// or output limit stops it, or `kill` is cancelled; then stop its
    /// process group and report. When `release` is cancelled first, release
    /// the command and its spooler, as [`SpooledJob::release`]
    /// does, and report nothing. Cleanup can block this thread for about
    /// two seconds.
    pub async fn finish(mut self, kill: Cancellation, release: Cancellation) -> Option<JobEnd> {
        let mut poll = interval(JOB_POLL);
        let stop = loop {
            tokio::select! {
                biased;
                _ = kill.cancelled() => break Stop::Cancelled,
                _ = release.cancelled() => {
                    self.release();
                    return None;
                }
                _ = wait_deadline(self.deadline) => break Stop::TimedOut,
                // Only a restarted daemon has to infer completion from
                // the file lock. This daemon can await its own helper.
                status = async {
                    match &mut self.spooler {
                        Some(child) => child.wait().await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.spooler = None;
                    if !status.is_ok_and(|exit| exit.success()) {
                        break Stop::CaptureFailed;
                    }
                }
                _ = poll.tick() => {
                    match self.process.exited() {
                        // Waiting for the spooler first can deadlock if a
                        // descendant holds the pipe until we stop the group.
                        Ok(true) => break Stop::Finished,
                        Ok(false) => {}
                        Err(_) => break Stop::CaptureFailed,
                    }
                    if self.spool.len().is_ok_and(|length| length >= self.limit) {
                        break Stop::OutputLimit;
                    }
                }
            }
        };
        let mut notes = Vec::new();
        // Keep the unreaped group leader reserved until every signal is sent.
        let cleanup = self.process.kill_group(stop != Stop::Finished);
        match &cleanup {
            Ok(report) => {
                if let Some(warning) = report.cleanup_warning(stop) {
                    notes.push(warning.to_owned());
                }
            }
            Err(reason) => {
                notes.push(reason.note());
                if !self.process.reaped {
                    let _ = self.process.child.kill();
                }
            }
        }
        // The helper exits after EOF and the last write. Wait for that
        // event directly. A descendant outside the group can keep its
        // output open past the deadline, so never wait without a bound.
        if let Some(mut spooler) = self.spooler.take() {
            match wait_for_spooler(&mut spooler, DRAIN_TIMEOUT).await {
                Ok(Some(status)) if status.success() => {}
                Ok(None) => {
                    notes.push(
                        "A process outside the stopped group may still hold its output.".to_owned(),
                    );
                    // The monitor is settling this job, not releasing it for
                    // restart. Close our helper's read end and spool lock.
                    if spooler.kill().await.is_err() {
                        notes.push("Quip could not stop the output spooler.".to_owned());
                    }
                }
                _ => notes.push("The job's output could not be saved completely.".to_owned()),
            }
        }
        let exit_code = match self.process.reap() {
            Ok(status) => Some(exit_code(status)),
            Err(_) => {
                notes.push("Quip could not reap the shell process.".to_owned());
                None
            }
        };
        if stop == Stop::CaptureFailed {
            notes.push("Quip could not verify the process or save all its output.".to_owned());
        }
        // Monitors never repeat the tail in exit mail. Preserve even a
        // short reading that arrived just before a stop or delivery error.
        let tail = if self.capture_all { 0 } else { JOB_TAIL_BYTES };
        let output = self.spool.output(&*self.artifacts, self.limit, tail);
        if stop == Stop::OutputLimit && !output.limited {
            // The final read failed or the file shrank since the limit poll.
            notes.push(super::spool::CAPTURE_LIMIT_NOTE.to_owned());
        }
        notes.extend(output.notes);
        Some(JobEnd {
            exit_code,
            timed_out: stop == Stop::TimedOut,
            killed: stop == Stop::Cancelled,
            tail: output.tail,
            output: output.output,
            notes,
        })
    }

    /// Release the command and its spooler when the daemon stops. The guard
    /// stops monitors. Other commands can keep writing to the spool.
    pub fn release(mut self) {
        self.process.release_job();
        // The spooler runs on; whoever outlives this daemon reaps it.
        drop(self.spooler.take());
    }
}

/// Wait for the output helper to finish draining, leaving it owned by
/// the caller if the pipe remains open.
async fn wait_for_spooler(
    child: &mut tokio::process::Child,
    limit: Duration,
) -> io::Result<Option<ExitStatus>> {
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(status) => status.map(Some),
        // The reactor may wake after the timer even though the child has
        // already exited. Check once without blocking before reporting it.
        Err(_) => child.try_wait(),
    }
}

/// Read from `reader`, or never finish without one.
async fn drain_one(
    reader: Option<&mut (impl AsyncRead + Unpin)>,
    buffer: &mut [u8],
) -> io::Result<usize> {
    match reader {
        Some(reader) => reader.read(buffer).await,
        None => std::future::pending().await,
    }
}

/// An I/O failure takes precedence over an open writer on the other pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Drain {
    Complete,
    Open,
    Failed,
}

fn verified_timeout_with_open_pipe(
    stop: Stop,
    cleanup: &Result<CleanupReport, CleanupFailure>,
    drain: Drain,
) -> bool {
    // A transient inspection error resets the snapshot count. Success
    // proves two complete checks agreed afterwards, just as for a timeout
    // with closed pipes. Keep the earlier error in the diagnostic record.
    stop == Stop::TimedOut && cleanup.is_ok() && drain == Drain::Open
}

/// Read what the pipes of a stopped command still hold into `capture`,
/// until each ends. `None` is a pipe that already has.
/// A pipe still open at `deadline` means that a process outside the
/// stopped group may hold it.
///
/// Once the group is stopped, the end of a pipe that only the group held
/// is already there to read, however late this task runs. On a busy
/// machine it can run after the deadline, when the deadline and a read
/// that would end the pipe are ready together, so the deadline does not
/// decide alone: the pipes are swept once more without waiting, and only
/// one that is still open then counts as held.
async fn drain_pipes(
    mut stdout: Option<&mut ChildStdout>,
    mut stderr: Option<&mut ChildStderr>,
    capture: &mut OutputCapture,
    deadline: Instant,
) -> Drain {
    let mut stdout_chunk = [0_u8; 8192];
    let mut stderr_chunk = [0_u8; 8192];
    let mut drained = Drain::Complete;
    while stdout.is_some() || stderr.is_some() {
        tokio::select! {
            _ = sleep_until(deadline) => {
                if let Some(pipe) = stdout {
                    drained = drained.max(sweep(pipe.as_fd(), capture));
                }
                if let Some(pipe) = stderr {
                    drained = drained.max(sweep(pipe.as_fd(), capture));
                }
                break;
            }
            read = drain_one(stdout.as_deref_mut(), &mut stdout_chunk), if stdout.is_some() => {
                match read {
                    Ok(0) => stdout = None,
                    Ok(length) => {
                        if capture.push(&stdout_chunk[..length]).is_err() { return Drain::Failed; }
                    }
                    Err(_) => { drained = Drain::Failed; stdout = None; }
                }
            }
            read = drain_one(stderr.as_deref_mut(), &mut stderr_chunk), if stderr.is_some() => {
                match read {
                    Ok(0) => stderr = None,
                    Ok(length) => {
                        if capture.push(&stderr_chunk[..length]).is_err() { return Drain::Failed; }
                    }
                    Err(_) => { drained = Drain::Failed; stderr = None; }
                }
            }
        }
    }
    drained
}

/// The most one sweep reads from a pipe. Once every writer has closed it, a
/// pipe holds at most its buffer, 1 MiB at the most that Linux lets an
/// unprivileged process give one, so a pipe that gives more is still being
/// written.
const SWEEP_LIMIT: usize = 2 << 20;

/// Read what the pipe at `fd` holds now into `capture`, without waiting.
/// Only a would-block result or continued writing shows an open pipe.
fn sweep(fd: BorrowedFd<'_>, capture: &mut OutputCapture) -> Drain {
    // A blocking read would wait for whatever process still holds the pipe.
    if rustix::io::ioctl_fionbio(fd, true).is_err() {
        return Drain::Failed;
    }
    let mut chunk = [0_u8; 8192];
    let mut swept = 0;
    while swept <= SWEEP_LIMIT {
        match rustix::io::read(fd, &mut chunk) {
            Ok(0) => return Drain::Complete,
            Ok(length) => {
                swept += length;
                if capture.push(&chunk[..length]).is_err() {
                    return Drain::Failed;
                }
            }
            Err(rustix::io::Errno::INTR) => {}
            // Nothing to read now: a process still holds the pipe open.
            Err(rustix::io::Errno::AGAIN) => return Drain::Open,
            Err(_) => return Drain::Failed,
        }
    }
    Drain::Open
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(end) => sleep_until(end).await,
        None => std::future::pending().await,
    }
}

fn startup_io(error: io::Error) -> ToolError {
    refusal(format!("Could not start the execution helper: {error}"))
}

fn refusal(reason: String) -> ToolError {
    ToolError::Refused(format!("{reason}. No command was started."))
}

pub(super) fn preflight_error(error: ToolError) -> ToolError {
    match error {
        ToolError::Invalid(reason) => refusal(reason),
        ToolError::Io(error) => refusal(error.to_string()),
        other => other,
    }
}

fn timeout_duration(value: f64) -> Result<Duration, ToolError> {
    Duration::try_from_secs_f64(value)
        .ok()
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| {
            refusal(
                "Use a positive timeout in seconds or omit timeout to wait for completion".into(),
            )
        })
}

fn validate_environment(context: &ToolContext) -> Result<(), ToolError> {
    let mut names = BTreeSet::new();
    for (name, value) in &context.environment {
        let name = name.as_bytes();
        if name.is_empty()
            || name.contains(&b'=')
            || name.contains(&0)
            || value.as_bytes().contains(&0)
            || !names.insert(name)
        {
            return Err(ToolError::Invalid(
                "chat environment contains an invalid or duplicate variable".into(),
            ));
        }
    }
    Ok(())
}

fn process_identity(pid: Pid, group: Pid) -> io::Result<ProcessIdentity> {
    let (start_identity, boot_identity) =
        super::process::platform_identity(pid.as_raw_nonzero().get())?;
    Ok(ProcessIdentity {
        pid: pid.as_raw_nonzero().get() as u32,
        start_identity,
        boot_identity,
        process_group: Some(group.as_raw_nonzero().get() as u32),
    })
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct GroupMember {
    pid: u32,
    start_identity: String,
    runnable: bool,
}

/// A group leader by itself is not a writer. In particular the command
/// can leave its original group and exit while a separate leader remains.
/// As in owned cleanup, require two matching snapshots with no live members
/// before releasing the workspace. Inspection never signals the group.
pub(super) fn group_idle(group: Pid) -> io::Result<bool> {
    let first = group_snapshot(group, group)?;
    Ok(!first.iter().any(|member| member.runnable) && first == group_snapshot(group, group)?)
}

/// The repeat gate just reaped the shell. Only the guard's placeholder
/// and this gate may still run in the group. As in ordinary shell cleanup,
/// require two complete, matching snapshots before allowing more work.
/// Returning an error ends the gate so its owner can stop the whole group.
pub(super) fn check_monitor_group() -> io::Result<()> {
    let placeholder = rustix::process::getpgrp();
    let gate = rustix::process::getpid();
    let deadline = std::time::Instant::now() + INSPECTION_TIMEOUT;
    let mut previous = None;
    loop {
        match group_snapshot(placeholder, gate) {
            Ok(members) if members.iter().any(|member| member.runnable) => {
                return Err(io::Error::other(
                    "Monitor stopped because a check left a process running. Keep checks in the foreground.",
                ));
            }
            Ok(members) if previous.as_ref() == Some(&members) => return Ok(()),
            Ok(members) => previous = Some(members),
            // A disappearing unrelated process can invalidate a scan.
            Err(_) => previous = None,
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::other(
                "Monitor stopped because Quip could not verify that the previous check ended.",
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(target_os = "linux")]
fn group_snapshot(group: Pid, command: Pid) -> io::Result<Vec<GroupMember>> {
    linux_group_snapshot(group, command, std::path::Path::new("/proc"))
}

/// Reading a directory in large batches lets many short-lived processes
/// disappear between listing their PIDs and opening their stat files.
/// Fetch one numeric entry at a time and inspect it before reading ahead.
#[cfg(target_os = "linux")]
fn visit_proc_entries(
    root: &Path,
    mut visit: impl FnMut(&std::ffi::OsStr) -> io::Result<()>,
) -> io::Result<()> {
    use rustix::fs::RawDir;
    use std::mem::MaybeUninit;

    // Linux dirent64 records are at least 24 bytes. Even after alignment,
    // 47 bytes fit one PID (at most 32 bytes) and never two records.
    const SINGLE: usize = 47;
    // A 255-byte name plus the dirent header, padding and buffer alignment.
    const FULL: usize = 288;
    let directory = std::fs::File::open(root)?;
    let mut buf = [MaybeUninit::uninit(); FULL];
    let mut size = SINGLE;
    loop {
        let mut entries = RawDir::new(&directory, &mut buf[..size]);
        loop {
            let Some(entry) = entries.next() else {
                return Ok(());
            };
            let entry = match entry {
                Ok(entry) => entry,
                // A long non-PID name can need more room. Retry that
                // read on the same descriptor, consuming every record.
                Err(rustix::io::Errno::INVAL) if size == SINGLE => {
                    size = FULL;
                    break;
                }
                Err(error) => return Err(error.into()),
            };
            let name = entry.file_name().to_bytes();
            if !matches!(name, b"." | b"..") {
                visit(std::ffi::OsStr::from_bytes(name))?;
            }
            debug_assert!(size != SINGLE || entries.is_buffer_empty());
            if entries.is_buffer_empty() {
                size = SINGLE;
                break;
            }
        }
    }
}

#[cfg(all(test, not(target_os = "linux")))]
fn visit_proc_entries(
    root: &Path,
    mut visit: impl FnMut(&std::ffi::OsStr) -> io::Result<()>,
) -> io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        visit(&entry?.file_name())?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn linux_group_snapshot(
    group: Pid,
    command: Pid,
    proc_root: &std::path::Path,
) -> io::Result<Vec<GroupMember>> {
    use std::io::Read;
    let mut members = Vec::new();
    let mut count = 0;
    visit_proc_entries(proc_root, |name| {
        if count >= 100_000 {
            return Err(io::Error::other("process inspection limit reached"));
        }
        count += 1;
        let Some(pid) = name
            .to_str()
            .and_then(|value| value.parse::<i32>().ok())
            .and_then(Pid::from_raw)
        else {
            return Ok(());
        };
        if pid == group || pid == command {
            return Ok(());
        }
        // Kernel threads can have group zero. Rustix getpgid assumes a positive
        // result; read the signed group field from stat with the other identity
        // fields instead. Unreadable entries remain an inspection failure.
        // A disappearing process may have forked a child after enumeration.
        // Skipping it could make successive incomplete scans look quiescent.
        let file = std::fs::File::open(proc_root.join(name).join("stat"))?;
        let mut stat = Vec::new();
        file.take(16_385).read_to_end(&mut stat)?;
        if stat.len() > 16_384 {
            return Err(io::Error::other("process stat exceeds its limit"));
        }
        let stat = parse_linux_stat(&stat)?;
        // Linux can emit -1 during exit when task signal state is unavailable.
        if stat.process_group < 0 {
            return Err(io::Error::other("process group identity is unavailable"));
        }
        if stat.process_group == group.as_raw_nonzero().get()
            || stat.process_group == command.as_raw_nonzero().get()
        {
            members.push(GroupMember {
                pid: pid.as_raw_nonzero().get() as u32,
                start_identity: stat.start_ticks.to_string(),
                // The main thread may be a zombie while worker threads run.
                runnable: stat.threads > 1 || !matches!(stat.state, b'Z' | b'X'),
            });
        }
        Ok(())
    })?;
    members.sort_unstable();
    Ok(members)
}

#[cfg(target_os = "macos")]
fn group_snapshot(group: Pid, command: Pid) -> io::Result<Vec<GroupMember>> {
    use libproc::processes::{ProcFilter, pids_by_type};
    // Usually the command never created its own group. Avoid asking
    // libproc for an absent group, where an empty result and an error
    // share a return value and can be confused by a stale errno.
    let list = |leader: Pid| {
        if rustix::process::test_kill_process_group(leader) == Err(rustix::io::Errno::SRCH) {
            return Ok(Vec::new());
        }
        pids_by_type(ProcFilter::ByProgramGroup {
            pgrpid: leader.as_raw_nonzero().get() as u32,
        })
    };
    let mut pids = list(group)?;
    if group != command {
        pids.extend(list(command)?);
    }
    let mut members = Vec::new();
    let group = group.as_raw_nonzero().get() as u32;
    let child = command.as_raw_nonzero().get() as u32;
    for pid in pids {
        if pid == 0 || pid == group || pid == child {
            continue;
        }
        // A member can disappear after listing. Retry an unresolved snapshot;
        // never count unknown process state as evidence of completed cleanup.
        match libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(pid as i32, 0) {
            Ok(info) if info.pbi_pgid == group || info.pbi_pgid == child => {
                members.push(GroupMember {
                    pid,
                    start_identity: format!("{}:{}", info.pbi_start_tvsec, info.pbi_start_tvusec),
                    runnable: info.pbi_status != 5, // Darwin sys/proc.h: SZOMB.
                })
            }
            Ok(_) => {}
            Err(_) => {
                return Err(io::Error::other(
                    "process-group member identity is unavailable",
                ));
            }
        }
    }
    members.sort_unstable();
    Ok(members)
}

#[cfg(any(target_os = "linux", test))]
pub(super) struct LinuxStat {
    pub(super) state: u8,
    pub(super) process_group: i32,
    pub(super) threads: u64,
    pub(super) start_ticks: u64,
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_linux_stat(raw: &[u8]) -> io::Result<LinuxStat> {
    let tail = raw
        .iter()
        .rposition(|byte| *byte == b')')
        .map(|end| &raw[end + 1..])
        .ok_or_else(|| io::Error::other("process stat has no command boundary"))?;
    let tail = std::str::from_utf8(tail)
        .map_err(|_| io::Error::other("process stat fields are invalid"))?;
    let fields: Vec<_> = tail.split_whitespace().take(20).collect();
    if fields.len() < 20 || fields[0].len() != 1 {
        return Err(io::Error::other("process stat fields are missing"));
    }
    Ok(LinuxStat {
        state: fields[0].as_bytes()[0],
        process_group: fields[2]
            .parse()
            .map_err(|_| io::Error::other("process group is invalid"))?,
        threads: fields[17]
            .parse()
            .map_err(|_| io::Error::other("process thread count is invalid"))?,
        start_ticks: fields[19]
            .parse()
            .map_err(|_| io::Error::other("process start identity is invalid"))?,
    })
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn spool_drain_waits_for_eof_and_leaves_a_live_writer_alone_on_timeout() {
        use super::*;
        let mut child = quip_types::spawning::exclusive(|| {
            tokio::process::Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .spawn()
        })
        .unwrap();
        let mut writer = child.stdin.take().unwrap();
        assert!(
            wait_for_spooler(&mut child, Duration::from_millis(10))
                .await
                .unwrap()
                .is_none()
        );
        writer.write_all(b"last chunk").await.unwrap();
        drop(writer);
        assert!(
            wait_for_spooler(&mut child, Duration::from_secs(5))
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(
            wait_for_spooler(&mut child, Duration::ZERO)
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn terminal_leader_inspection_is_separate_from_forced_cleanup() {
        use super::*;

        for (force, expire_inspection) in [(false, false), (false, true), (true, false)] {
            let child = quip_types::spawning::shared(|| {
                Command::new("/bin/sh")
                    .args(["-c", "exit 0"])
                    .process_group(0)
                    .spawn()
            })
            .unwrap();
            let mut process = OwnedProcess::new(child).unwrap();
            assert!(
                waitid(
                    WaitId::Pid(process.pid),
                    WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
                )
                .unwrap()
                .unwrap()
                .exited()
            );
            let calls = std::cell::Cell::new(0);
            let fixed_time = std::time::Instant::now();
            let report = process
                .kill_group_with(
                    force,
                    |_| {
                        calls.set(calls.get() + 1);
                        if calls.get() <= 5 {
                            Err(io::Error::other("simulated incomplete process snapshot"))
                        } else {
                            Ok(Vec::new())
                        }
                    },
                    || {
                        if expire_inspection && calls.get() >= 2 {
                            fixed_time + INSPECTION_TIMEOUT
                        } else {
                            fixed_time
                        }
                    },
                )
                .unwrap();
            process.reap().unwrap();
            assert_eq!(calls.get(), 7);
            assert_eq!(report.inspection_failed, force || expire_inspection);
            assert!(!report.background_interrupted);
            let stop = if force {
                Stop::Cancelled
            } else {
                Stop::Finished
            };
            let note = report.exit_warning(stop, true);
            assert_eq!(note.is_some(), expire_inspection);
            if let Some(note) = note {
                assert!(note.contains("inconclusive check"));
            }
            assert_eq!(report.exit_warning(stop, false), None);
            assert_eq!(report.exit_warning(Stop::CaptureFailed, true), None);
            if force {
                let cleanup = Ok(report);
                assert!(verified_timeout_with_open_pipe(
                    Stop::TimedOut,
                    &cleanup,
                    Drain::Open
                ));
                assert!(!verified_timeout_with_open_pipe(
                    Stop::TimedOut,
                    &cleanup,
                    Drain::Failed
                ));
                assert!(!verified_timeout_with_open_pipe(
                    Stop::Cancelled,
                    &cleanup,
                    Drain::Open
                ));
            }
        }
    }

    #[test]
    fn forced_cleanup_gets_a_fresh_deadline_that_does_not_extend() {
        use super::*;

        let child = quip_types::spawning::shared(|| {
            Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .process_group(0)
                .spawn()
        })
        .unwrap();
        let mut process = OwnedProcess::new(child).unwrap();
        waitid(
            WaitId::Pid(process.pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        )
        .unwrap();
        let calls = std::cell::Cell::new(0);
        let started = std::time::Instant::now();
        let result = process.kill_group_with(
            false,
            |_| {
                calls.set(calls.get() + 1);
                if calls.get() <= 3 {
                    Err(io::Error::other("persistent incomplete process snapshot"))
                } else {
                    Ok(Vec::new())
                }
            },
            || match calls.get() {
                0 => started,
                count => started + INSPECTION_TIMEOUT + CLEANUP_TIMEOUT * (count - 1),
            },
        );
        process.reap().unwrap();
        assert!(!verified_timeout_with_open_pipe(
            Stop::TimedOut,
            &result,
            Drain::Open
        ));
        assert_eq!(result.err(), Some(CleanupFailure::InspectionFailed));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn incomplete_inspection_cannot_confirm_an_earlier_empty_group() {
        use super::*;

        let child = quip_types::spawning::shared(|| {
            Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .process_group(0)
                .spawn()
        })
        .unwrap();
        let mut process = OwnedProcess::new(child).unwrap();
        waitid(
            WaitId::Pid(process.pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        )
        .unwrap();
        let mut calls = 0;
        let fixed = std::time::Instant::now();
        let report = process
            .kill_group_with(
                false,
                |_| {
                    calls += 1;
                    match calls {
                        1 | 3 => Ok(Vec::new()),
                        2 => Err(io::ErrorKind::NotFound.into()),
                        // A member appeared after the interrupted scan. Its
                        // PID is then reused between two zombie snapshots.
                        4..=7 => Ok(vec![GroupMember {
                            pid: 1234,
                            start_identity: if calls <= 5 { "1" } else { "2" }.into(),
                            runnable: calls == 4,
                        }]),
                        _ => panic!("expected two matching, complete snapshots"),
                    }
                },
                || fixed,
            )
            .unwrap();
        process.reap().unwrap();
        assert_eq!(calls, 7);
        assert!(report.background_interrupted);
        assert!(!report.inspection_failed);
    }

    #[test]
    fn inspection_failure_metadata_excludes_error_details() {
        use super::*;
        for (kind, expected) in [
            (
                io::ErrorKind::PermissionDenied,
                "inspection_permission_denied",
            ),
            (io::ErrorKind::NotFound, "process_entry_unavailable"),
            (io::ErrorKind::InvalidData, "inspection_failed"),
        ] {
            let error = io::Error::new(kind, "private inspection details");
            let failure = CleanupFailure::inspection(error);
            assert_eq!(json!(failure), expected);
            assert!(!failure.note().contains("private inspection details"));
            assert!(failure.note().ends_with(CLEANUP_FAILED));
        }
        let vanished = io::Error::from_raw_os_error(rustix::io::Errno::SRCH.raw_os_error());
        assert_eq!(
            CleanupFailure::inspection(vanished),
            CleanupFailure::ProcessEntryUnavailable
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn small_proc_reads_visit_every_entry_even_across_long_names() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let mut expected: Vec<_> = (100..150).map(|id| id.to_string()).collect();
        expected.insert(10, "x".repeat(255));
        expected.insert(20, "y".repeat(64));
        for name in &expected {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let mut visited = Vec::new();
        visit_proc_entries(dir.path(), |name| {
            visited.push(name.to_str().unwrap().to_owned());
            Ok(())
        })
        .unwrap();
        visited.sort();
        expected.sort();
        assert_eq!(visited, expected);
    }

    #[test]
    fn linux_group_snapshot_handles_zero_groups_and_rejects_incomplete_scans() {
        use super::*;

        let proc_root = tempfile::tempdir().unwrap();
        for (pid, group, state, threads, start) in [
            (2, 0, 'S', 1, 1),
            (100, 100, 'Z', 1, 10),
            (101, 100, 'S', 1, 11),
            (102, 100, 'Z', 1, 12),
            (104, 100, 'Z', 2, 14),
            (200, 200, 'S', 1, 20),
            (201, 200, 'S', 1, 21),
            (301, 300, 'S', 1, 31),
        ] {
            let entry = proc_root.path().join(pid.to_string());
            std::fs::create_dir(&entry).unwrap();
            std::fs::write(
                entry.join("stat"),
                format!(
                    "{pid} (fixture (command)) {state} 1 {group} {group} 0 0 0 0 0 0 0 0 0 0 0 0 0 {threads} 0 {start} 0\n"
                ),
            )
            .unwrap();
        }
        let group = Pid::from_raw(100).unwrap();
        let members = linux_group_snapshot(group, group, proc_root.path()).unwrap();
        assert_eq!(members.len(), 3);
        assert_eq!(members[0].pid, 101);
        assert_eq!(members[0].start_identity, "11");
        assert!(members[0].runnable);
        assert_eq!(members[1].pid, 102);
        assert_eq!(members[1].start_identity, "12");
        assert!(!members[1].runnable);
        assert_eq!(members[2].pid, 104);
        assert_eq!(members[2].start_identity, "14");
        assert!(
            members[2].runnable,
            "worker threads can outlive their leader"
        );
        let command = Pid::from_raw(200).unwrap();
        let members = linux_group_snapshot(group, command, proc_root.path()).unwrap();
        assert_eq!(
            members.iter().map(|member| member.pid).collect::<Vec<_>>(),
            [101, 102, 104, 201],
            "a guarded command's own group is also reserved"
        );

        // A process can disappear between enumerating and opening its stat file.
        // That incomplete snapshot cannot prove that no descendants remain.
        std::fs::create_dir(proc_root.path().join("103")).unwrap();
        assert!(linux_group_snapshot(group, group, proc_root.path()).is_err());
        // A malformed stat file also cannot prove quiescence.
        std::fs::write(proc_root.path().join("103/stat"), b"invalid").unwrap();
        assert!(linux_group_snapshot(group, group, proc_root.path()).is_err());
        // A readable process in the middle of exit can have an unknown group.
        std::fs::write(
            proc_root.path().join("103/stat"),
            b"103 (exiting) Z 1 -1 100 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 13 0\n",
        )
        .unwrap();
        assert!(linux_group_snapshot(group, group, proc_root.path()).is_err());
    }

    #[test]
    fn stopped_child_is_not_reported_as_exited() {
        use super::*;

        let child = quip_types::spawning::shared(|| {
            Command::new("/bin/sh")
                .args(["-c", "kill -STOP $$; exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
        })
        .unwrap();
        let mut process = OwnedProcess::new(child).unwrap();
        let stopped = waitid(
            WaitId::Pid(process.pid),
            WaitIdOptions::STOPPED | WaitIdOptions::NOWAIT,
        )
        .unwrap()
        .unwrap();
        assert!(stopped.stopped());
        let observation = process.exited().unwrap();
        // Ensure this regression test can fail without leaving a stopped child.
        kill_process_group(process.pid, Signal::KILL).unwrap();
        process.reap().unwrap();
        assert!(!observation, "a stop event is not a terminal process state");
    }

    #[test]
    fn linux_stat_handles_parentheses_spaces_and_non_utf8_command_names() {
        let raw =
            b"123 (name (with) spaces \xff) S 1 123 123 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 987654 0";
        let value = super::parse_linux_stat(raw).unwrap();
        assert_eq!(value.state, b'S');
        assert_eq!(value.process_group, 123);
        assert_eq!(value.threads, 1);
        assert_eq!(value.start_ticks, 987654);
        assert!(super::parse_linux_stat(b"123 no command fields").is_err());
    }

    /// Output kept in memory; nothing is stored.
    struct Unstored;

    impl crate::ArtifactSink for Unstored {
        fn is_ephemeral(&self) -> bool {
            true
        }
        fn store(
            &self,
            _: &str,
            _: &mut dyn std::io::Read,
            _: u64,
        ) -> Result<quip_types::BlobRef, crate::ToolError> {
            unreachable!("the drain stores nothing")
        }
        fn open(
            &self,
            _: &quip_types::BlobRef,
        ) -> Result<Box<dyn std::io::Read + Send>, crate::ToolError> {
            unreachable!("the drain stores nothing")
        }
    }

    impl crate::ProcessObserver for Unstored {
        fn spawned(&self, _: quip_types::ProcessIdentity) -> crate::ObserverFuture<'_> {
            Box::pin(async { Ok(()) })
        }
    }

    fn capture() -> super::OutputCapture {
        let context = crate::ToolContext {
            cwd: "/".into(),
            shell: "/bin/sh".into(),
            exec_helper: "/nonexistent".into(),
            environment: Vec::new(),
            limits: crate::ToolLimits::default(),
            artifacts: std::sync::Arc::new(Unstored),
            process_observer: std::sync::Arc::new(Unstored),
            jobs: None,
        };
        super::OutputCapture::new(&context, super::DisplayMode::Head).unwrap()
    }

    #[test]
    fn a_pending_character_cannot_hide_an_omitted_job_prefix() {
        let limit = super::JOB_TAIL_BYTES;
        for size in [limit + 1, limit + 2] {
            let mut output = capture();
            let mut bytes = b"example-credential".to_vec();
            bytes.resize(size - 1, b'x');
            bytes.push(0xc3);
            assert!(output.push(&bytes).unwrap());
            let preview = output.tail(limit);
            assert!(preview.starts_with(&"example-credential"[size - limit..]));
            assert!(preview.len() >= size);
            assert!(output.omits(preview.len()));
        }
        let mut output = capture();
        assert!(output.push(&[0xc3]).unwrap());
        assert!(output.omits(output.tail(limit).len()));
        assert!(output.push(&[0xa9]).unwrap());
        assert!(!output.omits(output.tail(limit).len()));
    }

    /// The read ends of a command's two pipes, as a call holds them, and
    /// their write ends.
    fn pipes() -> (
        (super::ChildStdout, super::ChildStderr),
        (std::io::PipeWriter, std::io::PipeWriter),
    ) {
        use std::os::fd::OwnedFd;
        let (stdout, stdout_writer) = std::io::pipe().unwrap();
        let (stderr, stderr_writer) = std::io::pipe().unwrap();
        let stdout = std::process::ChildStdout::from(OwnedFd::from(stdout));
        let stderr = std::process::ChildStderr::from(OwnedFd::from(stderr));
        (
            (
                super::ChildStdout::from_std(stdout).unwrap(),
                super::ChildStderr::from_std(stderr).unwrap(),
            ),
            (stdout_writer, stderr_writer),
        )
    }

    /// How long a drain may take before a test calls it hung.
    const HANG: std::time::Duration = std::time::Duration::from_secs(60);

    #[tokio::test]
    async fn a_drain_that_runs_after_its_deadline_reads_the_pipes_that_ended() {
        use std::io::Write;

        // Close both writers before any other test can start a process.
        // Even a close-on-exec writer stays open between fork and exec.
        let (mut stdout, mut stderr) = quip_types::spawning::exclusive(|| {
            let (readers, (mut out, mut err)) = pipes();
            out.write_all(&[b'o'; 8192]).unwrap();
            err.write_all(&[b'e'; 4096]).unwrap();
            readers
        });
        let mut capture = capture();
        // The drain ran late: its deadline passed before it first polled
        // the pipes, and the runtime has not yet seen that they ended.
        let deadline = tokio::time::Instant::now() - std::time::Duration::from_secs(1);
        let drained = tokio::time::timeout(
            HANG,
            super::drain_pipes(Some(&mut stdout), Some(&mut stderr), &mut capture, deadline),
        )
        .await
        .expect("the drain hung");
        assert_eq!(drained, super::Drain::Complete);
        assert_eq!(capture.captured_bytes(), 8192 + 4096);
        let text = capture.tail(usize::MAX);
        assert_eq!(text.bytes().filter(|&byte| byte == b'o').count(), 8192);
        assert_eq!(text.bytes().filter(|&byte| byte == b'e').count(), 4096);
    }

    #[tokio::test]
    async fn a_pipe_still_held_at_the_deadline_is_not_drained() {
        use std::io::Write;

        let ((mut stdout, mut stderr), (mut stdout_writer, stderr_writer)) =
            quip_types::spawning::exclusive(pipes);
        stdout_writer.write_all(b"partial").unwrap();
        // A process outside the stopped group may still hold a pipe and
        // write to it all the while; the silent case follows below.
        let flooding = std::thread::spawn(
            move || {
                while stdout_writer.write_all(&[b'o'; 8192]).is_ok() {}
            },
        );
        let mut capture = capture();
        let drained = tokio::time::timeout(
            HANG,
            super::drain_pipes(
                Some(&mut stdout),
                Some(&mut stderr),
                &mut capture,
                tokio::time::Instant::now() + std::time::Duration::from_millis(50),
            ),
        )
        .await
        .expect("the drain hung");
        assert_eq!(drained, super::Drain::Open);
        assert!(capture.tail(usize::MAX).starts_with("partial"));
        // Closing the read end ends the writer.
        drop(stdout);
        flooding.join().unwrap();
        drop(stderr_writer);
    }

    /// A pipe that a process outside the stopped group holds and writes
    /// nothing to has nothing to read when the deadline passes, which is
    /// not its end, whether the other pipe ends during the drain or ended
    /// before it.
    #[tokio::test]
    async fn a_silent_pipe_still_held_at_the_deadline_is_not_drained() {
        use std::io::Write;
        use tokio::io::AsyncReadExt;

        for stdout_ended in [false, true] {
            let ((mut stdout, mut stderr), (mut stdout_writer, stderr_writer)) =
                quip_types::spawning::exclusive(pipes);
            stdout_writer.write_all(b"done").unwrap();
            drop(stdout_writer);
            let mut chunk = [0_u8; 16];
            if stdout_ended {
                while stdout.read(&mut chunk).await.unwrap() > 0 {}
            }
            let mut capture = capture();
            let drained = tokio::time::timeout(
                HANG,
                super::drain_pipes(
                    (!stdout_ended).then_some(&mut stdout),
                    Some(&mut stderr),
                    &mut capture,
                    tokio::time::Instant::now() + std::time::Duration::from_millis(50),
                ),
            )
            .await
            .expect("the drain hung");
            assert_eq!(drained, super::Drain::Open);
            let expected = if stdout_ended { "" } else { "done" };
            assert_eq!(capture.tail(usize::MAX), expected);
            drop(stderr_writer);
        }
    }
}
