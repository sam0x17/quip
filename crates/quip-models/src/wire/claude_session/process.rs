//! One step's `claude -p` (CT §5, §8.2, §8.3, §14.1).
//!
//! [`ClaudeSessionHost::launch`] writes the step's files, builds the command
//! line and environment, and starts `claude` in a new process group, with
//! its working directory the neutral cwd and its stdin, stdout and stderr
//! Quip's pipes. The group's id and the leader's start time go to the step's
//! `pid` file for the start-up sweep.
//!
//! - **Reading.** [`StepProcess::next_line`] reads one stdout line at a time
//!   under the startup and idle watchdogs and the size caps. A watchdog or a
//!   cap kills the group. It is cancel safe: a partial line waits in the
//!   step for the next call, and the watchdogs count from the spawn or the
//!   last line, not from the call.
//! - **Writing.** [`StepProcess::send`] writes one stdin line under the
//!   same watchdog, so a `claude` that stops reading is killed too. Lines
//!   wait in the step until they are written whole ([`StepProcess::queue`],
//!   [`StepProcess::flush`]), so a dropped write tears no line: the next
//!   write finishes it first.
//! - **Cancel.** Dropping a [`StepProcess`] that hasn't finished kills its
//!   group with `SIGKILL`, removes the step directory, and reaps the child in
//!   the background, removing the directory again once it is gone. No
//!   `interrupt` control request is sent.
//! - **Finishing.** [`StepProcess::finish`] closes stdin and waits for the
//!   leader to exit, killing the group if it overstays
//!   [`Limits::exit_grace`]. The group is killed again before the leader is
//!   reaped, so no child of `claude` outlives the step, and its id can't
//!   have been reused meanwhile.
//! - **Daemon death.** The workspace forbids `unsafe`, so there is no
//!   `PR_SET_PDEATHSIG`. When Quip's daemon dies, `claude`'s stdin closes;
//!   Claude Code then finishes the request it is making, if any, and exits
//!   (CT §8.3). The start-up sweep kills what is still running.
//! - **Memory.** The kernel's high-water mark of the leader's memory is
//!   sampled while it runs, and the peak is reported ([`StepExit::peak_rss`],
//!   CT §13).

use super::{
    command::{Audit, Controls, Overlay, Profile, StepArgs, args, control_variables, environment},
    step::{ClaudeSessionHost, MAX_SOCKET_PATH, StepDir, socket_path_len},
};
use crate::wire::common::ProviderScrub;
use quip_external_config::{EnvView, claude::transport::SettingSources, scrub::Scrubber};
use quip_external_session::claude::write::RenderedSession;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fmt, io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    task::JoinHandle,
    time::Instant,
};

/// No stdout line within this long of the start kills the step (CT §8.2).
pub const STARTUP_LIMIT: Duration = Duration::from_secs(20);
/// No stdout line for this long kills the step (CT §8.2, EP §5.1).
pub const IDLE_LIMIT: Duration = Duration::from_secs(120);
/// How long `claude` may take to exit once its stdin is closed.
pub const EXIT_GRACE: Duration = Duration::from_secs(3);
/// The longest stdout line (CT §8.2).
pub const MAX_LINE: usize = 32 * 1024 * 1024;
/// The most stdout one step may print (CT §8.2).
pub const MAX_OUTPUT: usize = 64 * 1024 * 1024;
/// Standard error kept after scrubbing (CT §8.2, EP §10.4).
pub const MAX_STDERR: usize = 512;
/// Standard error read before the scrub, so a secret that straddles the
/// cut to [`MAX_STDERR`] is still recognised whole.
const STDERR_WINDOW: usize = 4096;
/// How often the leader's peak memory is sampled.
pub const RSS_INTERVAL: Duration = Duration::from_millis(50);
/// How often [`StepProcess::finish`] looks for the leader's exit.
const EXIT_POLL: Duration = Duration::from_millis(5);
/// How long a killed leader is waited for before it is left to tokio.
const KILLED_WAIT: Duration = Duration::from_secs(5);
/// How long the end of standard error is waited for once the group is gone.
const STDERR_WAIT: Duration = Duration::from_millis(500);

/// The `pid` file's format version.
const PID_VERSION: u32 = 1;

/// One step's watchdogs and caps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub startup: Duration,
    pub idle: Duration,
    pub exit_grace: Duration,
    pub max_line: usize,
    pub max_output: usize,
    pub rss_interval: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            startup: STARTUP_LIMIT,
            idle: IDLE_LIMIT,
            exit_grace: EXIT_GRACE,
            max_line: MAX_LINE,
            max_output: MAX_OUTPUT,
            rss_interval: RSS_INTERVAL,
        }
    }
}

/// Why Quip killed a step's process group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillReason {
    /// The step was dropped before it finished: Esc, a revoked route.
    Cancelled,
    /// No stdout line within [`Limits::startup`].
    StartupTimeout,
    /// No stdout line for [`Limits::idle`].
    IdleTimeout,
    /// A stdout line longer than [`Limits::max_line`].
    LineTooLong,
    /// More stdout than [`Limits::max_output`].
    OutputTooLarge,
    /// It didn't exit within [`Limits::exit_grace`] of its stdin closing.
    ExitTimeout,
    /// The caller stopped it for a reason of its own ([`StepProcess::kill`]).
    Stopped,
}

/// Why a step couldn't start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LaunchError {
    /// The session has fewer than two entries, so no line comes before the
    /// final user line for `--resume-session-at`, or none at all.
    #[error("the session has no line before its final message to resume at")]
    NoResumePoint,
    /// The step directory or one of its files couldn't be written.
    #[error("the step directory could not be prepared ({0})")]
    StepDir(io::ErrorKind),
    /// `claude` couldn't be started.
    #[error("claude could not be started ({0})")]
    Start(io::ErrorKind),
    /// Claude Code's messaging socket, `<scratch>/cc-socks/<pid>.sock`, would
    /// be this many bytes, more than [`MAX_SOCKET_PATH`], so it would bind
    /// the socket in a shared directory instead (CT §5.1).
    #[error("the step's scratch directory is too long for claude's socket ({0} bytes)")]
    ScratchTooLong(usize),
}

/// How long a spawn that met a binary being replaced waits before its one
/// retry (CT §11.1).
pub const BUSY_RETRY: Duration = Duration::from_millis(200);

/// Runs `spawn`, and once more after [`BUSY_RETRY`] when it fails with
/// `ETXTBSY`: an update is replacing the `claude` binary.
pub(crate) async fn spawn_retrying<T>(mut spawn: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    match spawn() {
        Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => {
            tokio::time::sleep(BUSY_RETRY).await;
            spawn()
        }
        other => other,
    }
}

/// Why a stdout line couldn't be read or a stdin line written. The
/// timeouts and caps killed the group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StepError {
    #[error("claude printed nothing within {} s of starting", .0.as_secs_f64())]
    StartupTimeout(Duration),
    #[error("claude printed nothing for {} s", .0.as_secs_f64())]
    IdleTimeout(Duration),
    #[error("claude printed a line longer than {0} bytes")]
    LineTooLong(usize),
    #[error("claude printed more than {0} bytes")]
    OutputTooLarge(usize),
    #[error("reading from or writing to claude failed ({0})")]
    Io(io::ErrorKind),
}

/// Everything one step runs: the program, its arguments, its whole
/// environment and its working directory.
///
/// The environment's values can be credentials, so its `Debug` names the
/// variables only, as [`EnvView`]'s does, and it has no `PartialEq`, whose
/// failed assertions would print them.
#[derive(Clone)]
pub struct StepCommand {
    /// `claude`'s realpath.
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// The child's whole environment: nothing else is inherited.
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
}

impl fmt::Debug for StepCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&OsString> = self.env.iter().map(|(name, _)| name).collect();
        f.debug_struct("StepCommand")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &names)
            .field("cwd", &self.cwd)
            .finish()
    }
}

/// The inputs of one step. Its `Debug` shows the session's file name and
/// sizes, not the conversation or the system prompt.
#[derive(Clone)]
pub struct Launch<'a> {
    /// `claude`'s realpath ([`find_claude`]).
    pub program: &'a Path,
    /// The rendered session; its last entry is the final user message.
    pub session: &'a RenderedSession,
    /// Whether Claude Code resumes at the final user message itself rather
    /// than the line before it ([`crate::wire::claude_session::Encoded::final_in_file`]).
    pub resume_at_final: bool,
    pub system_prompt: &'a str,
    /// The exact wire model id.
    pub model: &'a str,
    pub controls: &'a Controls,
    pub profile: Profile,
    pub setting_sources: SettingSources,
    pub audit: Audit,
    /// The user's effective `cleanupPeriodDays`.
    pub cleanup_period_days: Option<u64>,
    /// The plugins user settings enable, turned off in the overlay when the
    /// step loads user settings.
    pub enabled_plugins: &'a [String],
    /// The chat's environment snapshot.
    pub snapshot: &'a EnvView,
}

impl fmt::Debug for Launch<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Launch")
            .field("program", &self.program)
            .field("session", &self.session.file_name)
            .field("session_bytes", &self.session.bytes.len())
            .field("resume_at_final", &self.resume_at_final)
            .field("system_prompt_bytes", &self.system_prompt.len())
            .field("model", &self.model)
            .field("controls", &self.controls)
            .field("profile", &self.profile)
            .field("setting_sources", &self.setting_sources)
            .field("audit", &self.audit)
            .field("cleanup_period_days", &self.cleanup_period_days)
            .field("enabled_plugins", &self.enabled_plugins)
            .field("snapshot", &self.snapshot)
            .finish()
    }
}

/// `claude`'s realpath on the snapshot's `PATH`.
pub fn find_claude(snapshot: &EnvView) -> Option<PathBuf> {
    let found = quip_external_config::spawn::find_program("claude", snapshot)?;
    std::fs::canonicalize(found).ok()
}

impl ClaudeSessionHost {
    /// Writes a new step directory for `launch` and starts its `claude`.
    pub async fn launch(
        &self,
        launch: Launch<'_>,
        limits: Limits,
    ) -> Result<StepProcess, LaunchError> {
        let (step, command) = self.prepare(&launch)?;
        StepProcess::spawn(command, step, limits).await
    }

    /// Writes a new step directory for `launch` and builds its command,
    /// without starting anything.
    pub fn prepare(&self, launch: &Launch<'_>) -> Result<(StepDir, StepCommand), LaunchError> {
        let uuids = &launch.session.entry_uuids;
        let resume_at = *uuids
            .len()
            .checked_sub(if launch.resume_at_final { 1 } else { 2 })
            .and_then(|index| uuids.get(index))
            .ok_or(LaunchError::NoResumePoint)?;
        let failed = |error: io::Error| LaunchError::StepDir(error.kind());
        let step = self.step().map_err(failed)?;
        let socket = socket_path_len(&step.cc_tmp());
        if socket > MAX_SOCKET_PATH {
            return Err(LaunchError::ScratchTooLong(socket));
        }
        let session_file = step.write_session(launch.session).map_err(failed)?;
        let system_file = step.write_system(launch.system_prompt).map_err(failed)?;
        let control = control_variables(launch.controls, &step.cc_tmp());
        let overlay = Overlay {
            cleanup_period_days: launch.cleanup_period_days,
            disabled_plugins: match launch.setting_sources {
                SettingSources::None => Vec::new(),
                SettingSources::User => launch.enabled_plugins.to_vec(),
            },
            env: control.clone(),
        };
        let overlay_file = step.write_overlay(&overlay.to_bytes()).map_err(failed)?;
        let debug_file = match launch.audit {
            Audit::DebugLog => step.create_debug_file().map_err(failed)?,
            Audit::Records => step.debug_file(),
        };
        let args = args(&StepArgs {
            session_file: &session_file,
            resume_at,
            overlay_file: &overlay_file,
            system_file: &system_file,
            debug_file: &debug_file,
            model: launch.model,
            thinking_display: launch.controls.thinking_display,
            setting_sources: launch.setting_sources,
            audit: launch.audit,
        });
        let command = StepCommand {
            program: launch.program.to_owned(),
            args,
            env: environment(launch.snapshot, &launch.profile, &control),
            cwd: self.neutral_cwd().to_owned(),
        };
        Ok((step, command))
    }
}

/// What a step's `pid` file holds: enough for the sweep to find the group
/// and to tell its leader from a process that reused the id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PidRecord {
    #[serde(default)]
    pub version: u32,
    pub pid: u32,
    /// The process group, the leader's own id.
    pub pgid: u32,
    /// [`start_identity`], or `None` where it can't be read, in which case
    /// the sweep never signals the group.
    pub start: Option<String>,
}

/// A running step. Its `Debug` gives sizes, not the output it holds.
pub struct StepProcess {
    /// `None` once reaped by [`Self::finish`].
    child: Option<Child>,
    pid: u32,
    group: Pid,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    /// The stdout line read so far, kept here so that a dropped
    /// [`Self::next_line`] loses none of it.
    partial: Vec<u8>,
    /// When the current watchdog period began: the spawn, then each line.
    last_line: Instant,
    /// Lines queued for stdin, kept here so that a dropped [`Self::flush`]
    /// loses and repeats none of them.
    outbox: Vec<u8>,
    /// How many of the outbox's bytes are written.
    written: usize,
    /// [`Self::close_stdin`] waits for the outbox.
    closing: bool,
    stderr: Option<JoinHandle<(Vec<u8>, bool)>>,
    sampler: JoinHandle<()>,
    peak_rss: Arc<AtomicU64>,
    limits: Limits,
    idle: Duration,
    lines: usize,
    output: usize,
    killed: Option<KillReason>,
    /// `None` once handed to [`StepExit`] or the background reaper.
    step: Option<StepDir>,
}

impl fmt::Debug for StepProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StepProcess")
            .field("pid", &self.pid)
            .field("running", &self.child.is_some())
            .field("killed", &self.killed)
            .field("limits", &self.limits)
            .field("idle", &self.idle)
            .field("lines", &self.lines)
            .field("output", &self.output)
            .field("partial_bytes", &self.partial.len())
            .field("queued_bytes", &(self.outbox.len() - self.written))
            .field("step", &self.step)
            .finish()
    }
}

/// How a step's process ended. Its `Debug` gives standard error's size,
/// never its bytes, which are unscrubbed.
pub struct StepExit {
    /// The leader's exit status; `None` only if waiting for it failed.
    pub status: Option<ExitStatus>,
    /// Why Quip killed the group, if it did.
    pub killed: Option<KillReason>,
    /// The leader's peak memory while it ran, in bytes, from the kernel's
    /// high-water mark: the resident size on Linux, the physical footprint
    /// on macOS (or the resident size, if larger). Sampled every
    /// [`Limits::rss_interval`] and when [`StepProcess::finish`] starts; a
    /// leader that grows after that is undercounted. `None` when no sample
    /// was taken.
    pub peak_rss: Option<u64>,
    pub pid: u32,
    /// The step directory, which goes when this is dropped. Claude Code's
    /// records in the session file are read from it first.
    pub step: StepDir,
    stderr: Vec<u8>,
    stderr_cut: bool,
}

impl fmt::Debug for StepExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StepExit")
            .field("status", &self.status)
            .field("killed", &self.killed)
            .field("peak_rss", &self.peak_rss)
            .field("pid", &self.pid)
            .field("step", &self.step)
            .field("stderr_bytes", &self.stderr.len())
            .field("stderr_cut", &self.stderr_cut)
            .finish()
    }
}

impl StepExit {
    /// The start of standard error, scrubbed with `scrubber` and cut to
    /// [`MAX_STDERR`] bytes. Never logged unscrubbed.
    pub fn stderr(&self, scrubber: &Scrubber<'_>) -> String {
        self.stderr_with(scrubber, None)
    }

    /// [`Self::stderr`], scrubbed with `also` too, such as a resolution's
    /// scrubber that knows values the snapshot's doesn't, before the cut.
    pub fn stderr_with(&self, scrubber: &Scrubber<'_>, also: Option<&ProviderScrub>) -> String {
        let text = String::from_utf8_lossy(&self.stderr);
        let text = if self.stderr_cut {
            scrubber.scrub_cut(&text)
        } else {
            scrubber.scrub(&text)
        };
        let text = match also {
            Some(also) => also.scrub(&text),
            None => text,
        };
        let mut end = text.len().min(MAX_STDERR);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text[..end].to_owned()
    }
}

impl StepProcess {
    /// Starts `command` in a new process group, owning `step`.
    pub async fn spawn(
        command: StepCommand,
        step: StepDir,
        limits: Limits,
    ) -> Result<Self, LaunchError> {
        let mut child = spawn_retrying(|| {
            quip_types::spawning::exclusive(|| {
                tokio::process::Command::new(&command.program)
                    .args(&command.args)
                    .env_clear()
                    .envs(command.env.iter().map(|(name, value)| (name, value)))
                    .current_dir(&command.cwd)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .process_group(0)
                    .kill_on_drop(false)
                    .spawn()
            })
        })
        .await
        .map_err(|error| LaunchError::Start(error.kind()))?;
        let pid = child.id().unwrap_or_default();
        let Some(group) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
            let _ = child.start_kill();
            return Err(LaunchError::Start(io::ErrorKind::Other));
        };
        let peak_rss = Arc::new(AtomicU64::new(0));
        let sampler = tokio::spawn(sample_rss(pid, limits.rss_interval, Arc::clone(&peak_rss)));
        let record = PidRecord {
            version: PID_VERSION,
            pid,
            pgid: pid,
            start: start_identity(pid),
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(BufReader::new);
        let stderr = child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(read_window(stderr)));
        let process = Self {
            child: Some(child),
            pid,
            group,
            stdin,
            stdout,
            partial: Vec::new(),
            last_line: Instant::now(),
            outbox: Vec::new(),
            written: 0,
            closing: false,
            stderr,
            sampler,
            peak_rss,
            limits,
            idle: limits.idle,
            lines: 0,
            output: 0,
            killed: None,
            step: Some(step),
        };
        let written = serde_json::to_vec(&record)
            .map_err(io::Error::other)
            .and_then(|bytes| process.step_dir().write_pid(&bytes));
        if let Err(error) = written {
            // Dropping the process kills the group and removes the step.
            return Err(LaunchError::StepDir(error.kind()));
        }
        if process.stdin.is_none() || process.stdout.is_none() {
            return Err(LaunchError::Start(io::ErrorKind::BrokenPipe));
        }
        Ok(process)
    }

    fn sample_rss(&self) {
        if let Some(bytes) = resident_bytes(self.pid) {
            self.peak_rss.fetch_max(bytes, Ordering::Relaxed);
        }
    }

    fn step_dir(&self) -> &StepDir {
        self.step
            .as_ref()
            .expect("a running step owns its directory")
    }

    /// The step's directory.
    pub fn step(&self) -> &Path {
        self.step_dir().path()
    }

    /// The step's scratch directory, its `CLAUDE_CODE_TMPDIR`.
    pub fn cc_tmp(&self) -> PathBuf {
        self.step_dir().cc_tmp()
    }

    /// The leader's id, which is also its group's.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Why Quip killed the group, if it did.
    pub fn killed(&self) -> Option<KillReason> {
        self.killed
    }

    /// Changes the idle watchdog for the lines still to come, such as the
    /// grace after `message_stop` (CT §8.2). It counts from the last line.
    pub fn set_idle(&mut self, idle: Duration) {
        self.idle = idle;
    }

    /// The watchdog in force: [`Limits::startup`] until the first stdout
    /// line, then the idle limit, each counted from [`Self::last_line`].
    fn watchdog(&self) -> (Instant, StepError, KillReason) {
        if self.lines == 0 {
            (
                self.last_line + self.limits.startup,
                StepError::StartupTimeout(self.limits.startup),
                KillReason::StartupTimeout,
            )
        } else {
            (
                self.last_line + self.idle,
                StepError::IdleTimeout(self.idle),
                KillReason::IdleTimeout,
            )
        }
    }

    /// Writes one stdin line, after any line queued before it; `line` must
    /// not hold a newline. The write must finish under the watchdog
    /// [`Self::next_line`] uses, the startup limit before the first stdout
    /// line and the idle limit after it: a `claude` that stops reading its
    /// stdin while Quip writes a large frame is killed as one that stops
    /// printing is.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. Once first polled, the call has queued the whole line,
    /// and a call dropped before the line is written leaves the rest of it
    /// queued: the next [`Self::send`] or [`Self::flush`] writes it first,
    /// so no line is torn or written twice. A call dropped before its first
    /// poll queued nothing.
    pub async fn send(&mut self, line: &[u8]) -> Result<(), StepError> {
        if !self.queue(line) {
            return Err(StepError::Io(io::ErrorKind::BrokenPipe));
        }
        self.flush().await
    }

    /// Queues one stdin line for [`Self::flush`]; `line` must not hold a
    /// newline. `false` once stdin is closed or closing, or a write failed:
    /// the line is dropped.
    pub fn queue(&mut self, line: &[u8]) -> bool {
        if self.stdin.is_none() || self.closing {
            return false;
        }
        self.outbox.extend_from_slice(line);
        self.outbox.push(b'\n');
        true
    }

    /// Writes the queued lines under the watchdog [`Self::send`] uses, then
    /// closes stdin if [`Self::close_stdin`] asked for it. A missed
    /// watchdog kills the group; it and a failed write drop what is still
    /// queued and close stdin, so later lines are refused.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. Bytes leave the queue only once written, so a dropped
    /// call loses and repeats none; the next call goes on where it stopped.
    pub async fn flush(&mut self) -> Result<(), StepError> {
        if self.written < self.outbox.len() {
            let (deadline, timed_out, reason) = self.watchdog();
            let Some(stdin) = self.stdin.as_mut() else {
                self.drop_stdin();
                return Err(StepError::Io(io::ErrorKind::BrokenPipe));
            };
            let (outbox, written) = (&self.outbox, &mut self.written);
            let write = async {
                while *written < outbox.len() {
                    // `write` is cancel safe: a dropped call wrote nothing.
                    match stdin.write(&outbox[*written..]).await? {
                        0 => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                        bytes => *written += bytes,
                    }
                }
                stdin.flush().await
            };
            let failed = match tokio::time::timeout_at(deadline, write).await {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(StepError::Io(error.kind())),
                Err(_) => {
                    self.kill(reason);
                    Some(timed_out)
                }
            };
            if let Some(error) = failed {
                self.drop_stdin();
                return Err(error);
            }
            self.outbox.clear();
            self.written = 0;
        }
        if self.closing {
            self.stdin = None;
        }
        Ok(())
    }

    /// Closes stdin and drops whatever is still queued for it.
    fn drop_stdin(&mut self) {
        self.stdin = None;
        self.outbox = Vec::new();
        self.written = 0;
    }

    /// Closes stdin once the queued lines are written, at once when none
    /// are; [`Self::flush`] writes them. Claude Code exits once it has
    /// finished what it is doing. No line is queued after this.
    pub fn close_stdin(&mut self) {
        self.closing = true;
        if self.written >= self.outbox.len() {
            self.drop_stdin();
        }
    }

    /// Kills the group with `SIGKILL`, keeping the first reason. Does
    /// nothing once the leader is reaped.
    pub fn kill(&mut self, reason: KillReason) {
        if self.child.is_none() {
            return;
        }
        let _ = kill_process_group(self.group, Signal::KILL);
        self.killed.get_or_insert(reason);
    }

    /// The next stdout line, without its newline, or `None` at the end of
    /// stdout. The first line must come within [`Limits::startup`] of the
    /// spawn, each later one within the idle limit of the line before; a
    /// missed watchdog, a line over [`Limits::max_line`] or output over
    /// [`Limits::max_output`] kills the group.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. A dropped call, such as a `select!` branch that lost or
    /// an outer timeout, loses nothing: the part of a line already read is
    /// kept for the next call, and the watchdogs keep counting from the
    /// spawn or the last line, whatever calls came between.
    pub async fn next_line(&mut self) -> Result<Option<Vec<u8>>, StepError> {
        let (deadline, timed_out, reason) = self.watchdog();
        let Some(stdout) = self.stdout.as_mut() else {
            return Ok(None);
        };
        let max_line = self.limits.max_line;
        let read =
            tokio::time::timeout_at(deadline, read_line(stdout, &mut self.partial, max_line)).await;
        let line = match read {
            Err(_) => {
                self.kill(reason);
                return Err(timed_out);
            }
            Ok(Err(ReadError::TooLong)) => {
                self.partial = Vec::new();
                self.kill(KillReason::LineTooLong);
                return Err(StepError::LineTooLong(max_line));
            }
            Ok(Err(ReadError::Io(kind))) => return Err(StepError::Io(kind)),
            Ok(Ok(None)) => return Ok(None),
            Ok(Ok(Some(line))) => line,
        };
        self.last_line = Instant::now();
        self.lines += 1;
        self.output = self.output.saturating_add(line.len() + 1);
        if self.output > self.limits.max_output {
            self.kill(KillReason::OutputTooLarge);
            return Err(StepError::OutputTooLarge(self.limits.max_output));
        }
        Ok(Some(line))
    }

    /// Closes stdin, dropping any line still queued, and waits for the
    /// leader to exit, killing the group if it takes longer than
    /// [`Limits::exit_grace`]; then kills whatever is left of the group and
    /// reaps the leader. The step directory comes back in the result, for
    /// the audit to read before it goes.
    ///
    /// # Cancel safety
    ///
    /// Not cancel safe: the process moves into the call, and a dropped call
    /// kills the group and removes the step directory, as dropping a
    /// [`StepProcess`] does. Keep the future to resume it.
    pub async fn finish(mut self) -> StepExit {
        // A high-water mark taken now, while the leader is still alive, sees
        // the whole request, however short it was next to the interval.
        self.sample_rss();
        // Lines still queued are dropped: the step is over.
        self.drop_stdin();
        // Unread output must not hold the leader up on a full pipe.
        let drain = self.stdout.take().map(|mut stdout| {
            tokio::spawn(async move {
                let mut sink = tokio::io::sink();
                let _ = tokio::io::copy(&mut stdout, &mut sink).await;
            })
        });
        let deadline = Instant::now() + self.limits.exit_grace;
        let give_up = deadline + KILLED_WAIT;
        let leader = loop {
            let state = leader_state(self.group);
            let now = Instant::now();
            if !matches!(state, Leader::Running) || now >= give_up {
                break state;
            }
            if now >= deadline {
                self.kill(KillReason::ExitTimeout);
            }
            tokio::time::sleep(EXIT_POLL).await;
        };
        self.sampler.abort();
        // Once more for whatever came after: macOS still answers for a
        // zombie, Linux no longer does.
        self.sample_rss();
        if matches!(leader, Leader::Exited) {
            // The leader is a zombie, so the group's id is still this step's:
            // kill any child `claude` left behind before reaping it.
            let _ = kill_process_group(self.group, Signal::KILL);
        }
        let mut child = self.child.take().expect("finish reaps once");
        // A leader that outlived even SIGKILL is left to tokio to reap.
        let status = tokio::time::timeout(KILLED_WAIT, child.wait())
            .await
            .ok()
            .and_then(Result::ok);
        if let Some(drain) = drain {
            drain.abort();
        }
        let (stderr, stderr_cut) = match self.stderr.take() {
            Some(task) => tokio::time::timeout(STDERR_WAIT, task)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default(),
            None => (Vec::new(), false),
        };
        let peak = self.peak_rss.load(Ordering::Relaxed);
        StepExit {
            status,
            killed: self.killed,
            peak_rss: (peak > 0).then_some(peak),
            pid: self.pid,
            step: self
                .step
                .take()
                .expect("finish hands the directory over once"),
            stderr,
            stderr_cut,
        }
    }
}

impl Drop for StepProcess {
    /// A cancel: kills the group, removes the step directory, and reaps the
    /// leader in the background, removing the directory again after it.
    fn drop(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        self.sampler.abort();
        let _ = kill_process_group(self.group, Signal::KILL);
        self.killed.get_or_insert(KillReason::Cancelled);
        self.stdin = None;
        let step = self.step.take();
        if let Some(step) = &step {
            // A process killed mid-write can finish that one write, so the
            // reaper removes the directory again.
            let _ = step.remove();
        }
        if let Some(stderr) = self.stderr.take() {
            stderr.abort();
        }
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    let mut child = child;
                    let _ = child.wait().await;
                    drop(step);
                });
            }
            // Without a runtime, tokio reaps the dropped child itself.
            Err(_) => drop((child, step)),
        }
    }
}

enum ReadError {
    TooLong,
    Io(io::ErrorKind),
}

/// Reads one line into `line`, which may already hold its start, and takes
/// it without its newline, refusing one longer than `max`. A last line
/// without a newline is returned as it is. Bytes leave the reader only once
/// they are in `line`, so a dropped call loses none.
async fn read_line(
    reader: &mut BufReader<ChildStdout>,
    line: &mut Vec<u8>,
    max: usize,
) -> Result<Option<Vec<u8>>, ReadError> {
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|error| ReadError::Io(error.kind()))?;
        if available.is_empty() {
            return Ok((!line.is_empty()).then(|| std::mem::take(line)));
        }
        let (taken, done) = match available.iter().position(|&byte| byte == b'\n') {
            Some(end) => (end, true),
            None => (available.len(), false),
        };
        if line.len() + taken > max {
            return Err(ReadError::TooLong);
        }
        line.extend_from_slice(&available[..taken]);
        reader.consume(taken + usize::from(done));
        if done {
            return Ok(Some(std::mem::take(line)));
        }
    }
}

/// Reads all of standard error, keeping the first [`STDERR_WINDOW`] bytes,
/// and whether more followed.
async fn read_window(mut stderr: tokio::process::ChildStderr) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut cut = false;
    let mut chunk = [0_u8; 4096];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let room = STDERR_WINDOW.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..read.min(room)]);
                cut |= read > room;
            }
        }
    }
    (kept, cut)
}

/// Whether a step's leader is still running, has exited but isn't reaped,
/// or is gone.
enum Leader {
    Running,
    Exited,
    Gone,
}

/// Looks for the leader's exit without reaping it.
fn leader_state(leader: Pid) -> Leader {
    match waitid(
        WaitId::Pid(leader),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
    ) {
        Ok(Some(_)) => Leader::Exited,
        Ok(None) => Leader::Running,
        Err(_) => Leader::Gone,
    }
}

/// Samples `pid`'s peak memory every `interval`, keeping the largest.
async fn sample_rss(pid: u32, interval: Duration, peak: Arc<AtomicU64>) {
    loop {
        if let Some(bytes) = resident_bytes(pid) {
            peak.fetch_max(bytes, Ordering::Relaxed);
        }
        tokio::time::sleep(interval).await;
    }
}

/// `pid`'s peak resident size on Linux: the kernel's high-water mark.
#[cfg(target_os = "linux")]
fn resident_bytes(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?;
    let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kilobytes.checked_mul(1024)
}

/// `pid`'s peak memory on macOS: the kernel's lifetime high-water mark of
/// its physical footprint, which, unlike its resident size, a late sample
/// still sees.
#[cfg(target_os = "macos")]
fn resident_bytes(pid: u32) -> Option<u64> {
    use libproc::pid_rusage::{RUsageInfoV4, pidrusage};
    let usage = pidrusage::<RUsageInfoV4>(i32::try_from(pid).ok()?).ok()?;
    let peak = usage
        .ri_lifetime_max_phys_footprint
        .max(usage.ri_resident_size);
    (peak > 0).then_some(peak)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn resident_bytes(_pid: u32) -> Option<u64> {
    None
}

/// When `pid` started, in a form that a later process with the same id
/// can't share: the boot and the start time in clock ticks on Linux, the
/// start time to the microsecond on macOS. `None` for a process that
/// doesn't exist or can't be read.
#[cfg(target_os = "linux")]
pub(crate) fn start_identity(pid: u32) -> Option<String> {
    use std::io::Read;
    let mut stat = Vec::new();
    std::fs::File::open(format!("/proc/{pid}/stat"))
        .ok()?
        .take(16 * 1024)
        .read_to_end(&mut stat)
        .ok()?;
    let end = stat.iter().rposition(|&byte| byte == b')')?;
    let tail = std::str::from_utf8(&stat[end + 1..]).ok()?;
    // After the command come the state (field 3) and on to the start time
    // (field 22).
    let start: u64 = tail.split_whitespace().nth(19)?.parse().ok()?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let boot = boot.trim();
    (!boot.is_empty() && boot.len() <= 64).then(|| format!("linux:{boot}:{start}"))
}

#[cfg(target_os = "macos")]
pub(crate) fn start_identity(pid: u32) -> Option<String> {
    let info =
        libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(i32::try_from(pid).ok()?, 0)
            .ok()?;
    (info.pbi_start_tvsec != 0).then(|| {
        format!(
            "macos:{}.{:06}",
            info.pbi_start_tvsec, info.pbi_start_tvusec
        )
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn start_identity(_pid: u32) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{
        anthropic::model::ThinkingDisplay,
        claude_session::step::{STATE_DIR, testing::Layout},
    };
    use quip_external_config::scrub::REDACTED;
    use std::fs;

    /// A binary being replaced gets one respawn after 200 ms; a second
    /// `ETXTBSY`, or any other error, stands.
    #[tokio::test]
    async fn a_busy_binary_is_spawned_once_more() {
        let busy = || io::Error::from(io::ErrorKind::ExecutableFileBusy);
        let mut calls = 0;
        let started = std::time::Instant::now();
        let spawned = spawn_retrying(|| {
            calls += 1;
            if calls == 1 { Err(busy()) } else { Ok(calls) }
        })
        .await;
        assert_eq!(spawned.unwrap(), 2);
        assert!(started.elapsed() >= BUSY_RETRY);
        let mut calls = 0;
        let spawned: io::Result<()> = spawn_retrying(|| {
            calls += 1;
            Err(busy())
        })
        .await;
        assert_eq!(
            spawned.unwrap_err().kind(),
            io::ErrorKind::ExecutableFileBusy
        );
        assert_eq!(calls, 2);
        let mut calls = 0;
        let spawned: io::Result<()> = spawn_retrying(|| {
            calls += 1;
            Err(io::Error::from(io::ErrorKind::NotFound))
        })
        .await;
        assert_eq!(spawned.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(calls, 1);
    }

    #[test]
    fn this_process_has_a_stable_start_identity() {
        let own = std::process::id();
        let first = start_identity(own).expect("readable");
        assert_eq!(start_identity(own).as_deref(), Some(first.as_str()));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert_eq!(start_identity(pid), None, "a reaped process has none");
    }

    #[test]
    fn this_process_has_a_resident_size() {
        assert!(resident_bytes(std::process::id()).unwrap() > 1024 * 1024);
    }

    /// The exit of a step that printed `stderr`, the first
    /// [`STDERR_WINDOW`] bytes of a longer stream when `cut`.
    fn exit_with_stderr(stderr: &str, cut: bool) -> (Layout, StepExit) {
        let (dir, step) = scratch_step();
        let exit = StepExit {
            status: None,
            killed: None,
            peak_rss: None,
            pid: 1,
            step,
            stderr: stderr.as_bytes().to_vec(),
            stderr_cut: cut,
        };
        (dir, exit)
    }

    /// Standard error is scrubbed whole before it is cut to [`MAX_STDERR`]
    /// bytes: no part of a secret across that cut shows, whether the
    /// scrubber knows it by value or by its shape.
    #[test]
    fn standard_error_is_scrubbed_before_the_cut() {
        let token = format!("SENTINEL{}", "0123456789abcdef".repeat(12));
        let key = "sk-ant-api03-SENTINELSENTINELSENTINEL";
        let env = EnvView::from_vars([
            ("ANTHROPIC_AUTH_TOKEN", token.as_str()),
            ("ANTHROPIC_API_KEY", key),
        ]);
        let scrubber = Scrubber::from_env(&env);
        for (secret, fragment) in [(token.as_str(), "SENTINEL"), (key, "sk-ant")] {
            // The secret starts 11 bytes before the cut, so the cut alone
            // would leave its first 11 bytes.
            let text = format!("{} {secret}", "x".repeat(MAX_STDERR - 12));
            assert!(text[..MAX_STDERR].ends_with(&secret[..11]));
            let (_dir, exit) = exit_with_stderr(&text, false);
            let shown = exit.stderr(&scrubber);
            assert!(shown.len() <= MAX_STDERR);
            assert!(!shown.contains(fragment), "{shown}");
            assert!(shown.ends_with(REDACTED), "{shown}");
        }
    }

    /// When standard error ran past the kept window, the secret the window
    /// ends inside is not whole, so exact matching can't see it; scrubbed
    /// secrets before it shrink the text until that fragment would show.
    /// The unfinished last word is dropped instead.
    #[test]
    fn a_secret_cut_by_the_kept_window_never_shows() {
        let token = format!("SENTINEL{}", "0123456789abcdef".repeat(12));
        let env = EnvView::from_vars([("ANTHROPIC_AUTH_TOKEN", token.as_str())]);
        let scrubber = Scrubber::from_env(&env);
        let text = format!(
            "{} {}{}",
            "x".repeat(45),
            format!("{token} ").repeat(20),
            &token[..30]
        );
        assert_eq!(text.len(), STDERR_WINDOW);
        let (_dir, exit) = exit_with_stderr(&text, true);
        let shown = exit.stderr(&scrubber);
        assert!(shown.len() < MAX_STDERR, "the window's end is in view");
        assert!(!shown.contains("SENTINEL"), "{shown}");
        assert_eq!(shown.matches(REDACTED).count(), 20);

        // The same bytes, when they are the whole stream, end in a whole
        // word that isn't a secret, and are kept.
        let whole = format!("{} {token} done", "x".repeat(45));
        let (_dir, exit) = exit_with_stderr(&whole, false);
        assert_eq!(
            exit.stderr(&scrubber),
            format!("{} {REDACTED} done", "x".repeat(45))
        );
    }

    /// A two-entry session whose text is `PRIVATE-CONVERSATION`.
    fn private_session(host: &ClaudeSessionHost) -> RenderedSession {
        use quip_external_session::claude::write::{
            AssistantBlock, Entry, Entrypoint, LineIds, SessionHeader, SingleText, StopReason,
            UserBlock, render,
        };
        let header = SessionHeader {
            session_id: uuid::Uuid::new_v4(),
            cwd: host.neutral_cwd().display().to_string(),
            version: Some("2.1.341".into()),
            git_branch: Some(String::new()),
            entrypoint: Entrypoint::SdkCli,
            single_text: SingleText::Block,
            title: None,
            started_at_ms: 1_765_000_000_000,
            ids: LineIds::Random,
        };
        render(
            &header,
            &[
                Entry::User(vec![UserBlock::Text("PRIVATE-CONVERSATION".into())]),
                Entry::Assistant {
                    message_id: None,
                    model: Some("claude-opus-5-5".into()),
                    content: vec![AssistantBlock::Text("PRIVATE-CONVERSATION".into())],
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                },
                Entry::User(vec![UserBlock::Text("PRIVATE-CONVERSATION".into())]),
            ],
        )
        .unwrap()
    }

    /// The `Debug` of a launch, its command and its exit names variables
    /// and gives sizes, never a credential, standard error's bytes, the
    /// conversation or the system prompt.
    #[test]
    fn debug_output_never_shows_a_credential_or_the_conversation() {
        let key = "SENTINEL-api-key-0123456789abcdef";
        let token = "SENTINEL-oauth-token-0123456789abcdef";
        let snapshot = EnvView::from_vars([
            ("PATH", "/usr/bin:/bin"),
            ("ANTHROPIC_API_KEY", key),
            ("CLAUDE_CODE_OAUTH_TOKEN", token),
        ]);
        let layout = Layout::new();
        let (host, _) = layout.open();
        let session = private_session(&host);
        let controls = Controls::default();
        let launch = Launch {
            program: Path::new("/usr/bin/true"),
            session: &session,
            resume_at_final: false,
            system_prompt: "PRIVATE-SYSTEM-PROMPT",
            model: "claude-opus-5-5",
            controls: &controls,
            profile: Profile::UserConfig,
            setting_sources: SettingSources::None,
            audit: Audit::Records,
            cleanup_period_days: None,
            enabled_plugins: &[],
            snapshot: &snapshot,
        };
        let private = |shown: &str| {
            [key, token, "SENTINEL", "PRIVATE-"]
                .iter()
                .find(|value| shown.contains(*value))
                .map(|value| (*value).to_owned())
        };
        let shown = format!("{launch:?}");
        assert_eq!(private(&shown), None, "{shown}");
        assert!(shown.contains(&session.file_name));

        let (step, command) = host.prepare(&launch).unwrap();
        assert!(
            command.env.iter().any(|(_, value)| value == key),
            "the child gets the credential"
        );
        let shown = format!("{command:?}");
        assert_eq!(private(&shown), None, "{shown}");
        assert!(shown.contains("ANTHROPIC_API_KEY") && shown.contains("CLAUDE_CODE_OAUTH_TOKEN"));

        let stderr = format!("auth failed for {key}").into_bytes();
        let list = format!("{:?}", &stderr[..16]);
        let exit = StepExit {
            status: None,
            killed: None,
            peak_rss: None,
            pid: 1,
            step,
            stderr,
            stderr_cut: false,
        };
        let shown = format!("{exit:?}");
        assert_eq!(private(&shown), None, "{shown}");
        assert!(!shown.contains(&list[1..list.len() - 1]), "{shown}");
        assert!(shown.contains("stderr_bytes"));
    }

    /// Under a long home the step directory alone is longer than a socket
    /// path can be, but the step's `CLAUDE_CODE_TMPDIR` is in the scratch
    /// and leaves room for Claude Code's socket. A scratch root too long for
    /// it is refused before anything starts, and nothing is left.
    #[test]
    fn the_socket_fits_under_a_long_home_and_a_long_scratch_is_refused() {
        let layout = Layout::new();
        let home = layout
            .state
            .path()
            .join("Users/firstname.lastname-in-a-directory-service");
        let root = home.join(".local/share/quip").join(STATE_DIR);
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        let (host, _) = layout.open_at(&root);
        let session = private_session(&host);
        let snapshot = EnvView::from_vars([("PATH", "/usr/bin:/bin")]);
        let controls = Controls::default();
        let launch = Launch {
            program: Path::new("/usr/bin/true"),
            session: &session,
            resume_at_final: false,
            system_prompt: "You are Quip.",
            model: "claude-opus-5-5",
            controls: &controls,
            profile: Profile::UserConfig,
            setting_sources: SettingSources::None,
            audit: Audit::Records,
            cleanup_period_days: None,
            enabled_plugins: &[],
            snapshot: &snapshot,
        };
        let (step, command) = host.prepare(&launch).unwrap();
        assert!(
            socket_path_len(step.path()) > MAX_SOCKET_PATH,
            "the step directory is too long for the socket"
        );
        assert!(socket_path_len(&step.cc_tmp()) <= MAX_SOCKET_PATH);
        let tmp = command
            .env
            .iter()
            .find(|(name, _)| name == "CLAUDE_CODE_TMPDIR")
            .map(|(_, value)| PathBuf::from(value))
            .unwrap();
        assert_eq!(tmp, step.cc_tmp());
        assert!(tmp.starts_with(host.instance_scratch()));
        drop((step, host));

        let long = fs::canonicalize(layout.scratch_parent.path())
            .unwrap()
            .join("x".repeat(MAX_SOCKET_PATH - 60));
        let (host, _) = ClaudeSessionHost::open_with_scratch(&root, &long).unwrap();
        let refused = host.prepare(&launch).unwrap_err();
        assert!(
            matches!(refused, LaunchError::ScratchTooLong(bytes) if bytes > MAX_SOCKET_PATH),
            "{refused:?}"
        );
        assert_eq!(fs::read_dir(host.instance_dir()).unwrap().count(), 0);
        assert_eq!(fs::read_dir(host.instance_scratch()).unwrap().count(), 0);
    }

    /// The command `prepare` builds under a long home, with credentials in
    /// the environment and a large prompt, holds the fixed flags, the model,
    /// a uuid and the four step files only: no credential, conversation,
    /// prompt or control value reaches the command line, in any profile.
    #[test]
    fn a_prepared_command_line_holds_only_flags_and_step_files() {
        use crate::wire::claude_session::command::FIXED_ARGUMENTS;
        let layout = Layout::new();
        let home = layout
            .state
            .path()
            .join("Users")
            .join("firstname.lastname-in-a-directory-service".repeat(3));
        let root = home
            .join("Library/Application Support/quip/state")
            .join(STATE_DIR);
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        let (host, _) = layout.open_at(&root);
        let session = private_session(&host);
        let secret = format!("QUIP-SENTINEL-{}", uuid::Uuid::new_v4());
        let snapshot = EnvView::from_vars([
            ("PATH", "/usr/bin:/bin".to_owned()),
            ("HOME", home.display().to_string()),
            ("ANTHROPIC_AUTH_TOKEN", secret.clone()),
            ("ANTHROPIC_API_KEY", secret.clone()),
            ("CLAUDE_CODE_OAUTH_TOKEN", secret.clone()),
            ("ANTHROPIC_CUSTOM_HEADERS", format!("x-api-key: {secret}")),
        ]);
        let prompt = format!("PRIVATE-PROMPT {}", "words ".repeat(20_000));
        let controls = Controls {
            effort: Some("xhigh".into()),
            max_output_tokens: 31_999,
            thinking_display: ThinkingDisplay::Omitted,
        };
        let profiles = [
            (Profile::UserConfig, SettingSources::None, Audit::Records),
            (Profile::UserConfig, SettingSources::User, Audit::DebugLog),
            (
                Profile::Isolated {
                    config_dir: host.isolated_config_dir().to_owned(),
                },
                SettingSources::None,
                Audit::DebugLog,
            ),
        ];
        for (profile, setting_sources, audit) in profiles {
            let launch = Launch {
                program: Path::new("/usr/bin/true"),
                session: &session,
                resume_at_final: false,
                system_prompt: &prompt,
                model: "claude-opus-5-5",
                controls: &controls,
                profile,
                setting_sources,
                audit,
                cleanup_period_days: Some(30),
                enabled_plugins: &[],
                snapshot: &snapshot,
            };
            let (step, command) = host.prepare(&launch).unwrap();
            let files = [step.overlay_file(), step.system_file(), step.debug_file()];
            let mut fixed = 0;
            for arg in &command.args {
                let path = Path::new(arg);
                let session_file = path.parent() == Some(&step.path().join("s"))
                    && path
                        .extension()
                        .is_some_and(|extension| extension == "jsonl");
                if session_file || files.iter().any(|file| file == path) {
                    continue;
                }
                let arg = arg.to_str().unwrap();
                assert!(
                    FIXED_ARGUMENTS.contains(&arg)
                        || arg == launch.model
                        || uuid::Uuid::parse_str(arg).is_ok(),
                    "{arg:?} is not a fixed flag, the model, a uuid or a step file"
                );
                fixed += arg.len();
            }
            assert!(fixed < 1024, "the fixed command line is {fixed} bytes");
            let line = format!("{:?}", command.args);
            for fragment in [&secret[..], &secret[..8], &secret[secret.len() - 8..]] {
                assert!(
                    !line.contains(fragment),
                    "a credential is on the command line"
                );
            }
            assert!(
                !line.contains("PRIVATE-"),
                "the conversation is on the command line"
            );
            for (name, value) in control_variables(&controls, &step.cc_tmp()) {
                if value.len() >= 5 {
                    assert!(!line.contains(&value), "{name} is on the command line");
                }
            }
            assert!(
                command.args.iter().map(|arg| arg.len()).sum::<usize>() < 4 * 1024,
                "the command line grew with the prompt"
            );
        }
    }

    /// `/bin/sh -c script` as a step, in a scratch step directory.
    async fn shell(script: &str, limits: Limits) -> (Layout, StepProcess) {
        let (dir, step) = scratch_step();
        let command = StepCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            cwd: dir.state.path().to_owned(),
        };
        let process = StepProcess::spawn(command, step, limits).await.unwrap();
        (dir, process)
    }

    /// A `next_line` dropped mid-line, as an outer timeout or a lost
    /// `select!` branch drops it, loses nothing: the next call returns the
    /// whole line.
    #[tokio::test]
    async fn a_dropped_read_keeps_the_partial_line() {
        let (_dir, mut process) = shell(
            r#"printf '{"type":"stream_event","n":'; sleep 1; printf '1}\nlast'"#,
            Limits::default(),
        )
        .await;
        let dropped = tokio::time::timeout(Duration::from_millis(300), process.next_line()).await;
        assert!(dropped.is_err(), "the line isn't finished yet");
        assert_eq!(
            process.next_line().await.unwrap().as_deref(),
            Some(&br#"{"type":"stream_event","n":1}"#[..])
        );
        assert_eq!(
            process.next_line().await.unwrap().as_deref(),
            Some(&b"last"[..])
        );
        assert_eq!(process.next_line().await.unwrap(), None);
        assert!(process.finish().await.status.unwrap().success());
    }

    /// Calls `next_line` under a 200 ms timeout until one returns: its
    /// result, and how long that took.
    async fn read_until_done(
        process: &mut StepProcess,
    ) -> (Result<Option<Vec<u8>>, StepError>, Duration) {
        let started = Instant::now();
        loop {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the watchdog never fired"
            );
            let read = tokio::time::timeout(Duration::from_millis(200), process.next_line()).await;
            if let Ok(result) = read {
                break (result, started.elapsed());
            }
        }
    }

    /// The watchdogs count from the spawn and from the last line, so reads
    /// that an outer timeout keeps dropping still end in the watchdog's
    /// kill.
    #[tokio::test]
    async fn dropped_reads_do_not_restart_the_watchdogs() {
        let limit = Duration::from_millis(500);
        let limits = Limits {
            startup: limit,
            ..Limits::default()
        };
        let (_dir, mut process) = shell("sleep 30", limits).await;
        let (result, after) = read_until_done(&mut process).await;
        assert_eq!(result.unwrap_err(), StepError::StartupTimeout(limit));
        assert!(after < Duration::from_secs(2), "{after:?}");
        assert_eq!(
            process.finish().await.killed,
            Some(KillReason::StartupTimeout)
        );

        let limits = Limits {
            idle: limit,
            ..Limits::default()
        };
        let (_dir, mut process) = shell("echo first; sleep 30", limits).await;
        assert_eq!(
            process.next_line().await.unwrap().as_deref(),
            Some(&b"first"[..])
        );
        let (result, after) = read_until_done(&mut process).await;
        assert_eq!(result.unwrap_err(), StepError::IdleTimeout(limit));
        assert!(after < Duration::from_secs(2), "{after:?}");
        assert_eq!(process.finish().await.killed, Some(KillReason::IdleTimeout));
    }

    /// A `claude` that stops reading its stdin can't hold a large write up
    /// past the watchdog: the group is killed as for a missed line.
    #[tokio::test]
    async fn a_write_nobody_reads_ends_at_the_watchdog() {
        let limit = Duration::from_millis(300);
        let limits = Limits {
            startup: limit,
            ..Limits::default()
        };
        let (_dir, mut process) = shell("sleep 30", limits).await;
        let line = vec![b'x'; 1024 * 1024];
        let started = Instant::now();
        let sent = tokio::time::timeout(Duration::from_secs(5), process.send(&line))
            .await
            .expect("the watchdog ends the write");
        assert_eq!(sent.unwrap_err(), StepError::StartupTimeout(limit));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(process.killed(), Some(KillReason::StartupTimeout));
        assert_eq!(
            process.finish().await.killed,
            Some(KillReason::StartupTimeout)
        );
    }

    /// Lines are written whole and once: a send dropped partway leaves the
    /// rest of its line queued, and the next write finishes it before its
    /// own. Closing stdin waits for the queued lines, and nothing is queued
    /// after it.
    #[tokio::test]
    async fn a_dropped_write_is_finished_by_the_next() {
        let (_dir, mut process) = shell(
            r#"read -r line; echo "got $line"; sleep 1; wc -l -c"#,
            Limits::default(),
        )
        .await;
        process.send(b"hello").await.unwrap();
        assert_eq!(
            process.next_line().await.unwrap().as_deref(),
            Some(&b"got hello"[..])
        );
        let line = vec![b'x'; 1024 * 1024];
        let dropped = tokio::time::timeout(Duration::from_millis(200), process.send(&line)).await;
        assert!(dropped.is_err(), "nobody reads yet");
        process.send(b"{}").await.unwrap();
        assert!(process.queue(b"last"));
        process.close_stdin();
        assert!(!process.queue(b"late"), "stdin is closing");
        process.flush().await.unwrap();
        assert_eq!(
            process.send(b"later").await.unwrap_err(),
            StepError::Io(io::ErrorKind::BrokenPipe)
        );
        let counts = process.next_line().await.unwrap().unwrap();
        let counts: Vec<usize> = String::from_utf8(counts)
            .unwrap()
            .split_whitespace()
            .map(|count| count.parse().unwrap())
            .collect();
        assert_eq!(
            counts,
            [3, line.len() + 1 + "{}\n".len() + "last\n".len()],
            "three whole lines, each written once"
        );
        assert_eq!(process.next_line().await.unwrap(), None);
        let exit = process.finish().await;
        assert!(exit.status.unwrap().success());
        assert_eq!(exit.killed, None);
    }

    fn scratch_step() -> (Layout, StepDir) {
        let layout = Layout::new();
        let (host, _) = layout.open();
        let step = host.step().unwrap();
        (layout, step)
    }
}
