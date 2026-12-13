//! The one spawn allowlist for Claude Code and Codex.
//!
//! Quip runs exactly three commands, each with a fresh, empty, owner-only
//! temporary home that is deleted afterwards, so no credential or
//! configuration is ever loaded or refreshed:
//!
//! | Command | Home variable |
//! | --- | --- |
//! | `claude --version` | `CLAUDE_CONFIG_DIR` |
//! | `codex --version` | `CODEX_HOME` |
//! | `codex debug models --bundled` | `CODEX_HOME` |
//!
//! A home that a signal or crash left behind is removed by a later process's
//! next spawn ([`ProcessSpawner`]).
//!
//! Two more commands, [`ExplicitQuery::ClaudeAuthStatus`] (`claude auth
//! status --json`) and [`ExplicitQuery::CodexLoginStatus`] (`codex login
//! status`), run with the user's real configuration. They refine a verdict
//! on an explicit user action (`quip provider`, doctor), never during
//! resolution, and `claude auth status` also settles an Anthropic profile on
//! disk, which Claude Code puts after its claude.ai login, wherever Quip
//! resolves Claude (EP §4.2.4 step 3; the daemon keeps that answer for ten
//! minutes). Only a spawner built with
//! [`ProcessSpawner::allow_explicit_queries`] runs them, and
//! [`Spawner::run`] and [`Spawner::run_argv`] refuse them.
//!
//! Anything else is refused before a process starts: no session mode, no
//! `-p`, no `exec`, no `app-server`, no login commands, no `auth status
//! --text` (it prints the base URL) and no catalog fetch without `--bundled`.

use crate::{EnvView, scrub::Scrubber};
use std::{
    collections::hash_map::RandomState,
    ffi::{OsStr, OsString},
    fmt,
    hash::{BuildHasher, Hasher},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Each command is stopped after this long.
pub const SPAWN_TIMEOUT: Duration = Duration::from_secs(5);
/// A version query's output beyond this is refused.
pub const MAX_STDOUT_BYTES: usize = 64 * 1024;
/// The bundled catalog's output beyond this is refused. Codex 0.175 prints
/// about 900 KB: every model carries its base instructions and messages.
pub const MAX_CATALOG_STDOUT_BYTES: usize = crate::codex::catalog::MAX_CATALOG_BYTES as usize;

/// Standard error kept from an explicit query, after scrubbing.
pub const MAX_EXPLICIT_STDERR_BYTES: usize = 512;
/// Standard error scrubbed before the cut to
/// [`MAX_EXPLICIT_STDERR_BYTES`], so a secret that straddles that cut is
/// still recognised whole. The rest is read and discarded; when there was
/// more, the window's last word is dropped before scrubbing
/// ([`Scrubber::scrub_cut`]), so a secret across the window's own end never
/// survives in part.
const STDERR_SCRUB_WINDOW: usize = 4096;

/// Variables that make a CLI think it runs inside another session. They are
/// removed, along with every `CLAUDE_CODE_CHILD_*` variable.
pub const CHILD_SESSION_VARIABLES: [&str; 4] = [
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_PID",
];

/// An allowlisted command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CliQuery {
    ClaudeVersion,
    CodexVersion,
    CodexBundledModels,
}

impl CliQuery {
    pub const ALL: [Self; 3] = [
        Self::ClaudeVersion,
        Self::CodexVersion,
        Self::CodexBundledModels,
    ];

    pub const fn program(self) -> &'static str {
        match self {
            Self::ClaudeVersion => "claude",
            Self::CodexVersion | Self::CodexBundledModels => "codex",
        }
    }

    pub const fn args(self) -> &'static [&'static str] {
        match self {
            Self::ClaudeVersion | Self::CodexVersion => &["--version"],
            Self::CodexBundledModels => &["debug", "models", "--bundled"],
        }
    }

    /// The most standard output the command may print.
    pub const fn max_stdout(self) -> usize {
        match self {
            Self::ClaudeVersion | Self::CodexVersion => MAX_STDOUT_BYTES,
            Self::CodexBundledModels => MAX_CATALOG_STDOUT_BYTES,
        }
    }

    /// The variable pointed at the temporary home.
    pub const fn home_variable(self) -> &'static str {
        match self {
            Self::ClaudeVersion => "CLAUDE_CONFIG_DIR",
            Self::CodexVersion | Self::CodexBundledModels => "CODEX_HOME",
        }
    }

    /// Matches an argv against the allowlist. `argv[0]` may be a path; its
    /// file name must be the program. The arguments must match exactly.
    pub fn from_argv<S: AsRef<OsStr>>(argv: &[S]) -> Result<Self, SpawnError> {
        let (program, args) = argv.split_first().ok_or(SpawnError::NotAllowed)?;
        let program = Path::new(program.as_ref())
            .file_name()
            .ok_or(SpawnError::NotAllowed)?;
        Self::ALL
            .into_iter()
            .find(|query| {
                program == OsStr::new(query.program())
                    && args.len() == query.args().len()
                    && args
                        .iter()
                        .zip(query.args())
                        .all(|(given, allowed)| given.as_ref() == OsStr::new(allowed))
            })
            .ok_or(SpawnError::NotAllowed)
    }
}

/// A command that reads the user's real configuration and runs only on an
/// explicit user action (EP §4.1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExplicitQuery {
    /// `claude auth status --json`, the cross-check of the credential kind
    /// and login state. Never `--text`, which prints the base URL.
    ClaudeAuthStatus,
    /// `codex login status`, the cross-check of Codex's login mode, with the
    /// real `CODEX_HOME`. Only the leading phrase of its first stderr line is
    /// kept ([`crate::codex::login::leading_phrase`]); its stdout is dropped.
    CodexLoginStatus,
}

impl ExplicitQuery {
    pub const ALL: [Self; 2] = [Self::ClaudeAuthStatus, Self::CodexLoginStatus];

    pub const fn program(self) -> &'static str {
        match self {
            Self::ClaudeAuthStatus => "claude",
            Self::CodexLoginStatus => "codex",
        }
    }

    pub const fn args(self) -> &'static [&'static str] {
        match self {
            Self::ClaudeAuthStatus => &["auth", "status", "--json"],
            Self::CodexLoginStatus => &["login", "status"],
        }
    }

    /// Matches an argv exactly, as [`CliQuery::from_argv`] does.
    pub fn from_argv<S: AsRef<OsStr>>(argv: &[S]) -> Result<Self, SpawnError> {
        let (program, args) = argv.split_first().ok_or(SpawnError::NotAllowed)?;
        let program = Path::new(program.as_ref())
            .file_name()
            .ok_or(SpawnError::NotAllowed)?;
        Self::ALL
            .into_iter()
            .find(|query| {
                program == OsStr::new(query.program())
                    && args.len() == query.args().len()
                    && args
                        .iter()
                        .zip(query.args())
                        .all(|(given, allowed)| given.as_ref() == OsStr::new(allowed))
            })
            .ok_or(SpawnError::NotAllowed)
    }
}

/// A finished explicit query. A non-zero exit is not an error here: Claude
/// Code 2.1.340 prints its JSON and exits 1 when signed out.
#[derive(Clone, PartialEq, Eq)]
pub struct ExplicitOutput {
    /// The exit status; `None` when a signal stopped the command.
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    /// At most [`MAX_EXPLICIT_STDERR_BYTES`] of standard error, with the
    /// caller's known secrets, the environment's and token shapes redacted.
    pub stderr: String,
}

impl fmt::Debug for ExplicitOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExplicitOutput")
            .field("status", &self.status)
            .field("stdout_bytes", &self.stdout.len())
            .field("stderr_bytes", &self.stderr.len())
            .finish()
    }
}

/// A completed command's standard output.
#[derive(Clone, PartialEq, Eq)]
pub struct SpawnOutput {
    pub stdout: Vec<u8>,
}

impl fmt::Debug for SpawnOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpawnOutput")
            .field("stdout_bytes", &self.stdout.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnError {
    /// The argv is outside the allowlist; nothing ran.
    NotAllowed,
    /// The program is not on the view's `PATH`.
    NotFound,
    /// The temporary home could not be created.
    TempHome(io::ErrorKind),
    Start(io::ErrorKind),
    TimedOut,
    OutputTooLarge,
    /// The command exited unsuccessfully (`None` for a signal).
    Failed(Option<i32>),
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowed => f.write_str("command is not on Quip's spawn allowlist"),
            Self::NotFound => f.write_str("command not found on PATH"),
            Self::TempHome(kind) => write!(f, "could not create a temporary home ({kind})"),
            Self::Start(kind) => write!(f, "could not start the command ({kind})"),
            Self::TimedOut => f.write_str("command timed out"),
            Self::OutputTooLarge => f.write_str("command output exceeded the limit"),
            Self::Failed(Some(code)) => write!(f, "command exited with status {code}"),
            Self::Failed(None) => f.write_str("command was stopped by a signal"),
        }
    }
}

impl std::error::Error for SpawnError {}

/// Runs allowlisted commands. Implementations must refuse anything else.
pub trait Spawner {
    /// Runs one allowlisted command with the view's environment.
    fn run(&self, query: CliQuery, env: &EnvView) -> Result<SpawnOutput, SpawnError>;

    /// Runs an argv only when it is on the static allowlist. Explicit
    /// queries are never matched here.
    fn run_argv(&self, argv: &[&OsStr], env: &EnvView) -> Result<SpawnOutput, SpawnError> {
        self.run(CliQuery::from_argv(argv)?, env)
    }

    /// Runs an explicit-only query. Refused unless the implementation was
    /// built for an explicit user action. Its stderr is scrubbed with
    /// `scrubber` (the resolution's secrets, such as
    /// `ClaudeConfig::scrubber`) as well as the view's own.
    fn run_explicit(
        &self,
        query: ExplicitQuery,
        env: &EnvView,
        scrubber: &Scrubber<'_>,
    ) -> Result<ExplicitOutput, SpawnError> {
        let _ = (query, env, scrubber);
        Err(SpawnError::NotAllowed)
    }
}

/// Runs the real programs found on the view's `PATH`.
///
/// Each run creates a fresh owner-only directory under `temp_root`, points
/// the query's home variable at it, runs there with stdin from `/dev/null`,
/// a timeout and output capped at [`CliQuery::max_stdout`], and deletes the
/// directory afterwards. The
/// child gets the view's variables minus the child-session ones;
/// `claude --version` also gets `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`.
///
/// A process stopped by a signal, such as Ctrl-C during `quip provider
/// check`, exits without deleting its directory. Before creating one, each
/// run therefore removes this user's directories under `temp_root` whose
/// names carry the id of a process that no longer runs.
///
/// Explicit queries are refused unless [`Self::allow_explicit_queries`] was
/// called. They keep the view's own `CLAUDE_CONFIG_DIR` or `CODEX_HOME` (the
/// user's real configuration), and run in a fresh empty directory, so no
/// project settings apply and nothing is written into a project. `claude
/// auth status` also gets `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`;
/// `codex login status` keeps only its leading phrase.
#[derive(Clone, Debug)]
pub struct ProcessSpawner {
    temp_root: PathBuf,
    timeout: Duration,
    explicit: bool,
}

impl ProcessSpawner {
    /// `temp_root` must be an existing directory, such as the platform's
    /// temporary directory.
    pub fn new(temp_root: impl Into<PathBuf>) -> Self {
        Self {
            temp_root: temp_root.into(),
            timeout: SPAWN_TIMEOUT,
            explicit: false,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Lets this spawner run [`ExplicitQuery`] rows. Only explicit user
    /// actions (`quip provider`, doctor) and the settling of an Anthropic
    /// profile on disk build one.
    pub fn allow_explicit_queries(mut self) -> Self {
        self.explicit = true;
        self
    }
}

impl Spawner for ProcessSpawner {
    fn run(&self, query: CliQuery, env: &EnvView) -> Result<SpawnOutput, SpawnError> {
        let program = find_program(query.program(), env).ok_or(SpawnError::NotFound)?;
        let home = TempHome::create(&self.temp_root)
            .map_err(|error| SpawnError::TempHome(error.kind()))?;
        let mut command = Command::new(program);
        command
            .args(query.args())
            .env_clear()
            .envs(env.iter().filter(|(name, _)| keep_variable(name, query)))
            .env(query.home_variable(), home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if query == CliQuery::ClaudeVersion {
            command.env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
        }
        let result = run_bounded(&mut command, self.timeout, query.max_stdout());
        drop(home);
        result
    }

    fn run_explicit(
        &self,
        query: ExplicitQuery,
        env: &EnvView,
        scrubber: &Scrubber<'_>,
    ) -> Result<ExplicitOutput, SpawnError> {
        if !self.explicit {
            return Err(SpawnError::NotAllowed);
        }
        let program = find_program(query.program(), env).ok_or(SpawnError::NotFound)?;
        let cwd = TempHome::create(&self.temp_root)
            .map_err(|error| SpawnError::TempHome(error.kind()))?;
        let mut command = Command::new(program);
        command
            .args(query.args())
            .env_clear()
            .envs(
                env.iter()
                    .filter(|(name, _)| !is_child_session_variable(name)),
            )
            .current_dir(cwd.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if query == ExplicitQuery::ClaudeAuthStatus {
            command.env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
        }
        let finished = run_process(
            &mut command,
            self.timeout,
            MAX_STDOUT_BYTES,
            STDERR_SCRUB_WINDOW,
        );
        drop(cwd);
        let finished = finished?;
        if finished.stdout.len() > MAX_STDOUT_BYTES {
            return Err(SpawnError::OutputTooLarge);
        }
        let Some(status) = finished.status else {
            return Err(SpawnError::TimedOut);
        };
        if query == ExplicitQuery::CodexLoginStatus {
            // The rest of the line can hold a masked key: keep the phrase.
            let text = String::from_utf8_lossy(&finished.stderr);
            return Ok(ExplicitOutput {
                status: status.code(),
                stdout: Vec::new(),
                stderr: crate::codex::login::leading_phrase(&text).to_owned(),
            });
        }
        Ok(ExplicitOutput {
            status: status.code(),
            stdout: finished.stdout,
            stderr: scrubbed_stderr(&finished.stderr, finished.stderr_cut, env, scrubber),
        })
    }
}

fn keep_variable(name: &OsStr, query: CliQuery) -> bool {
    name.to_str() != Some(query.home_variable()) && !is_child_session_variable(name)
}

pub(crate) fn is_child_session_variable(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        CHILD_SESSION_VARIABLES.contains(&name) || name.starts_with("CLAUDE_CODE_CHILD_")
    })
}

/// Scrubs the captured window with the caller's secrets and the view's, then
/// cuts it to [`MAX_EXPLICIT_STDERR_BYTES`] on a character boundary. `cut`
/// says the stream went on past the window.
fn scrubbed_stderr(bytes: &[u8], cut: bool, env: &EnvView, scrubber: &Scrubber<'_>) -> String {
    let mut known = Scrubber::from_env(env);
    known.extend(scrubber);
    let text = String::from_utf8_lossy(bytes);
    let text = if cut {
        known.scrub_cut(&text)
    } else {
        known.scrub(&text)
    };
    let mut end = text.len().min(MAX_EXPLICIT_STDERR_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// How many times a start that fails with "text file busy" is tried. Linux
/// will not execute a file that any process holds open for writing: an
/// updater rewriting the CLI, or a child forked by another thread that has
/// not reached exec yet and still holds a descriptor opened for writing.
const BUSY_ATTEMPTS: u64 = 5;

/// Starts `command`, retrying a busy executable after 10, 20, 30 and 40 ms.
/// The credential command runner starts its commands this way too.
pub(crate) fn spawn_retrying_busy(command: &mut Command) -> io::Result<Child> {
    let mut attempt = 1;
    loop {
        match quip_types::spawning::exclusive(|| command.spawn()) {
            Err(error)
                if error.kind() == io::ErrorKind::ExecutableFileBusy && attempt < BUSY_ATTEMPTS =>
            {
                thread::sleep(Duration::from_millis(10 * attempt));
                attempt += 1;
            }
            result => return result,
        }
    }
}

fn run_bounded(
    command: &mut Command,
    timeout: Duration,
    max_stdout: usize,
) -> Result<SpawnOutput, SpawnError> {
    let finished = run_process(command, timeout, max_stdout, 0)?;
    if finished.stdout.len() > max_stdout {
        return Err(SpawnError::OutputTooLarge);
    }
    match finished.status {
        None => Err(SpawnError::TimedOut),
        Some(status) if status.success() => Ok(SpawnOutput {
            stdout: finished.stdout,
        }),
        Some(status) => Err(SpawnError::Failed(status.code())),
    }
}

/// A process that exited or was stopped at the deadline.
struct Finished {
    /// `None` when the deadline stopped it.
    status: Option<ExitStatus>,
    /// Up to one byte more than the cap, so the caller can refuse it.
    stdout: Vec<u8>,
    /// The first `keep_stderr` bytes of standard error, when it is piped.
    stderr: Vec<u8>,
    /// Whether standard error went on past `stderr`.
    stderr_cut: bool,
}

/// Reads the whole of `stream` on a thread, keeping at most `keep` bytes,
/// so a chatty child never blocks on a full pipe. Sends the kept bytes and
/// whether more were read.
fn drain<R: Read + Send + 'static>(mut stream: R, keep: usize) -> mpsc::Receiver<(Vec<u8>, bool)> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut cut = false;
        let mut chunk = [0_u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    let room = keep.saturating_sub(kept.len());
                    kept.extend_from_slice(&chunk[..read.min(room)]);
                    cut |= read > room;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = sender.send((kept, cut));
    });
    receiver
}

fn run_process(
    command: &mut Command,
    timeout: Duration,
    max_stdout: usize,
    keep_stderr: usize,
) -> Result<Finished, SpawnError> {
    let mut child =
        spawn_retrying_busy(command).map_err(|error| SpawnError::Start(error.kind()))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(SpawnError::Start(io::ErrorKind::BrokenPipe));
    };
    let stderr = child.stderr.take().map(|stderr| drain(stderr, keep_stderr));
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = (&mut stdout)
            .take(max_stdout as u64 + 1)
            .read_to_end(&mut buffer);
        let _ = sender.send(buffer);
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SpawnError::Start(error.kind()));
            }
        }
    };
    // A grandchild holding a pipe open must not hang the caller.
    let stdout = receiver
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or_default();
    let (stderr, stderr_cut) = match stderr {
        Some(receiver) => receiver
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or_default(),
        None => (Vec::new(), false),
    };
    Ok(Finished {
        status,
        stdout,
        stderr,
        stderr_cut,
    })
}

/// The first executable regular file named `program` in an absolute entry
/// of the view's `PATH`.
pub fn find_program(program: &str, env: &EnvView) -> Option<PathBuf> {
    let path = env.get_os("PATH")?;
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|candidate| {
            std::fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
}

/// The start of a temporary home's name, which goes on with the creating
/// process's id, a dash and 16 hex digits.
const TEMP_HOME_PREFIX: &str = "quip-cli-home-";

/// A fresh owner-only directory, deleted on drop.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    /// Sweeps `root` ([`sweep_stale_homes`]), then creates a home in it.
    fn create(root: &Path) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        sweep_stale_homes(root);
        let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
        for _ in 0..16 {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
            let name: OsString = format!(
                "{TEMP_HOME_PREFIX}{}-{:016x}",
                std::process::id(),
                hasher.finish()
            )
            .into();
            let path = root.join(name);
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = error,
                Err(error) => return Err(error),
            }
        }
        Err(last)
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Removes the temporary homes in `root` that a process which no longer
/// runs left behind: a signal ends a process without running [`Drop`].
/// Only a real directory (not a symlink) owned by this user, whose name is a
/// home's with the id of a process that no longer exists, is removed.
/// Errors are ignored: the sweep is best effort.
fn sweep_stale_homes(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let own = std::process::id();
    let uid = rustix::process::geteuid().as_raw();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(home_pid) else {
            continue;
        };
        if pid == own || process_exists(pid) {
            continue;
        }
        let path = entry.path();
        let owned_directory = std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
            use std::os::unix::fs::MetadataExt;
            metadata.file_type().is_dir() && metadata.uid() == uid
        });
        if owned_directory {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// The process id in a temporary home's name, or `None` for any other name.
fn home_pid(name: &str) -> Option<u32> {
    let (pid, suffix) = name.strip_prefix(TEMP_HOME_PREFIX)?.split_once('-')?;
    let digits = |text: &str, hex: bool| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (hex && matches!(byte, b'a'..=b'f')))
    };
    (digits(pid, false) && suffix.len() == 16 && digits(suffix, true))
        .then(|| pid.parse().ok())
        .flatten()
}

/// Whether a process with this id exists. A process this user may not
/// signal exists too; only `ESRCH` says it does not.
fn process_exists(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return true;
    };
    rustix::process::test_kill_process(pid) != Err(rustix::io::Errno::SRCH)
}

/// The first version-shaped word: `2.1.340 (Claude Code)` gives `2.1.340`,
/// `codex-cli 0.175.0` gives `0.175.0`.
pub fn parse_version(stdout: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(stdout).ok()?;
    text.split_whitespace()
        .map(|word| word.trim_start_matches('v'))
        .find(|word| {
            word.starts_with(|c: char| c.is_ascii_digit())
                && word.contains('.')
                && word.len() <= 64
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        })
        .map(str::to_owned)
}

/// `claude --version`, or `None` when it is absent or fails.
pub fn claude_version(spawner: &dyn Spawner, env: &EnvView) -> Option<String> {
    spawner
        .run(CliQuery::ClaudeVersion, env)
        .ok()
        .and_then(|output| parse_version(&output.stdout))
}

/// `codex --version`, or `None` when it is absent or fails.
pub fn codex_version(spawner: &dyn Spawner, env: &EnvView) -> Option<String> {
    spawner
        .run(CliQuery::CodexVersion, env)
        .ok()
        .and_then(|output| parse_version(&output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The id of a process that ran and was reaped.
    fn dead_pid() -> u32 {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn home_names_parse_only_in_the_created_shape() {
        assert_eq!(home_pid("quip-cli-home-123-0123456789abcdef"), Some(123));
        for name in [
            "quip-cli-home-123-0123456789ABCDEF",
            "quip-cli-home-123-0123456789abcde",
            "quip-cli-home--0123456789abcdef",
            "quip-cli-home-12a-0123456789abcdef",
            "quip-cli-home-123-0123456789abcdef-x",
            "quip-cli-home-99999999999-0123456789abcdef",
            "other-123-0123456789abcdef",
        ] {
            assert_eq!(home_pid(name), None, "{name}");
        }
    }

    #[test]
    fn creating_a_home_removes_only_a_dead_processs_own_directories() {
        let root = tempfile::tempdir().unwrap();
        let dead = dead_pid();
        assert!(!process_exists(dead), "pid {dead} was reused");
        let name =
            |pid: u32, suffix: &str| root.path().join(format!("quip-cli-home-{pid}-{suffix}"));
        // Left by a signal: removed with what the CLI wrote into it.
        let stale = name(dead, "0123456789abcdef");
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join(".claude.json"), "{}").unwrap();
        // This process's, a live process's (pid 1, which this user may not
        // signal), a name in another shape, a symlink and a file stay.
        let own = name(std::process::id(), "1111111111111111");
        let live = name(1, "2222222222222222");
        let other = root.path().join(format!("quip-cli-home-{dead}-x"));
        for dir in [&own, &live, &other] {
            std::fs::create_dir(dir).unwrap();
        }
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), "").unwrap();
        let link = name(dead, "3333333333333333");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let file = name(dead, "4444444444444444");
        std::fs::write(&file, "").unwrap();

        let home = TempHome::create(root.path()).unwrap();
        assert!(!stale.exists());
        for kept in [&own, &live, &other, &file] {
            assert!(kept.exists(), "{}", kept.display());
        }
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(target.join("keep").exists());
        assert!(home.path().is_dir());
    }
}
