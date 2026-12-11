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
//! Anything else is refused before a process starts: no session mode, no
//! `-p`, no `exec`, no `app-server`, no login commands and no catalog fetch
//! without `--bundled`.

use crate::EnvView;
use std::{
    collections::hash_map::RandomState,
    ffi::{OsStr, OsString},
    fmt,
    hash::{BuildHasher, Hasher},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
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

    /// Runs an argv only when it is on the allowlist.
    fn run_argv(&self, argv: &[&OsStr], env: &EnvView) -> Result<SpawnOutput, SpawnError> {
        self.run(CliQuery::from_argv(argv)?, env)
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
#[derive(Clone, Debug)]
pub struct ProcessSpawner {
    temp_root: PathBuf,
    timeout: Duration,
}

impl ProcessSpawner {
    /// `temp_root` must be an existing directory, such as the platform's
    /// temporary directory.
    pub fn new(temp_root: impl Into<PathBuf>) -> Self {
        Self {
            temp_root: temp_root.into(),
            timeout: SPAWN_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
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
}

fn keep_variable(name: &OsStr, query: CliQuery) -> bool {
    let Some(name) = name.to_str() else {
        return true;
    };
    name != query.home_variable()
        && !CHILD_SESSION_VARIABLES.contains(&name)
        && !name.starts_with("CLAUDE_CODE_CHILD_")
}

/// How many times a start that fails with "text file busy" is tried. Linux
/// will not execute a file that any process holds open for writing: an
/// updater rewriting the CLI, or a child forked by another thread that has
/// not reached exec yet and still holds a descriptor opened for writing.
const BUSY_ATTEMPTS: u64 = 5;

/// Starts `command`, retrying a busy executable after 10, 20, 30 and 40 ms.
fn spawn(command: &mut Command) -> io::Result<Child> {
    let mut attempt = 1;
    loop {
        match command.spawn() {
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
    let mut child = spawn(command).map_err(|error| SpawnError::Start(error.kind()))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(SpawnError::Start(io::ErrorKind::BrokenPipe));
    };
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
    // A grandchild holding the pipe open must not hang the caller.
    let stdout = receiver
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or_default();
    if stdout.len() > max_stdout {
        return Err(SpawnError::OutputTooLarge);
    }
    match status {
        None => Err(SpawnError::TimedOut),
        Some(status) if status.success() => Ok(SpawnOutput { stdout }),
        Some(status) => Err(SpawnError::Failed(status.code())),
    }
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

/// A fresh owner-only directory, deleted on drop.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn create(root: &Path) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
        for _ in 0..16 {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
            let name: OsString = format!(
                "quip-cli-home-{}-{:016x}",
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
