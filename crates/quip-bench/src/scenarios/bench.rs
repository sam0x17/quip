//! One fixture served by the real `quip` daemon, and terminals attached to
//! it (performance design 4.6.3).
//!
//! A [`Bench`] copies a cached fixture's state into a private root under
//! `/tmp` whose name contains a space, binds the copy ([`daemon::adopt`]),
//! starts the fake backend and runs `quip daemon run` against it with an
//! empty environment apart from `PATH`, `SHELL` and a temporary `HOME`.
//! In live mode the daemon talks to an engine through the recording proxy
//! instead ([`Upstream::Engine`]), and the bench starts no fake backend.
//! Terminals run `quip` under a new pseudo-terminal through
//! `quip-perf __pty-exec`, in the fixture's project directory. In the
//! traced pass the daemon and terminals also get `QUIP_PERF_TRACE`.

use crate::{
    Error, daemon,
    fake_backend::{BackendConfig, FakeBackend, Response},
    fixtures::{Fixture, FixtureCache, admission},
    synth::{MODEL_CONTEXT_TOKENS, Profile},
};
use quip_runtime::{Client, RuntimePaths};
use quip_test_support::pty::{Replies, Size, Spawn, Terminal};
use quip_types::{ClientAction, Run, RunId, ServerResult, Session, SessionCursor, SessionId};
use std::{
    ffi::OsString,
    fmt,
    fs::{self, DirBuilder, File},
    io::{self, Read, Seek, SeekFrom},
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// The output limit the daemon is started with.
pub const OUTPUT_TOKENS: u32 = 32_768;
/// How long the daemon may take to accept clients.
const DAEMON_START: Duration = Duration::from_secs(15);
/// How long the daemon may take to stop after SIGTERM.
const DAEMON_STOP: Duration = Duration::from_secs(10);
/// The `PATH` every process the harness starts gets.
const PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
/// Bytes of a log's end that a report keeps.
const LOG_TAIL: u64 = 4 * 1024;

/// How the terminal client draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuiMode {
    Fullscreen,
    Regular,
}

impl TuiMode {
    pub fn as_str(self) -> &'static str {
        match self {
            TuiMode::Fullscreen => "fullscreen",
            TuiMode::Regular => "regular",
        }
    }
}

/// Where a bench's daemon sends its model requests.
#[derive(Clone, Debug, Default)]
pub enum Upstream {
    /// A fake backend of the bench's own, with the synthetic model's window
    /// and output limit.
    #[default]
    Fake,
    /// An engine behind the live mode's recording proxy.
    Engine(Engine),
}

/// The model flags of a daemon whose engine is behind the recording proxy.
#[derive(Clone, Debug)]
pub struct Engine {
    /// The proxy's chat-completions URL (`--endpoint`).
    pub endpoint: String,
    /// The proxy's tokenizer URL (`--tokenizer-endpoint`).
    pub tokenizer: Option<String>,
    /// The engine's model name (`--model`).
    pub model: Option<String>,
    /// `--context-tokens`; the daemon's default when absent.
    pub context_tokens: Option<u64>,
    /// `--output-tokens`; the daemon's default when absent.
    pub output_tokens: Option<u32>,
    pub auth: Option<Auth>,
}

/// How a daemon authenticates to its engine.
#[derive(Clone)]
pub enum Auth {
    /// `--auth-env NAME`, with the harness's own value of `NAME` passed on
    /// in the daemon's otherwise empty environment.
    Environment { name: String, value: OsString },
    /// `--auth-file PATH`, which the daemon reads itself.
    File(PathBuf),
}

impl fmt::Debug for Auth {
    /// Never shows the credential.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Auth::Environment { name, .. } => f
                .debug_struct("Environment")
                .field("name", name)
                .finish_non_exhaustive(),
            Auth::File(path) => f.debug_tuple("File").field(path).finish(),
        }
    }
}

/// What a bench needs from the run.
#[derive(Clone, Debug)]
pub struct BenchOptions {
    pub quip_bin: PathBuf,
    /// The harness binary, whose `__pty-exec` starts each terminal.
    pub quip_perf: PathBuf,
    pub replies: Replies,
    pub seed: u64,
    /// The directory the daemon and every terminal write their performance
    /// traces to (`QUIP_PERF_TRACE`), in the traced pass only.
    pub trace: Option<PathBuf>,
    pub upstream: Upstream,
}

/// A fixture copy, the fake backend and the daemon serving them.
pub struct Bench {
    pub profile: Profile,
    pub fixture: Fixture,
    pub target: SessionId,
    pub marker: String,
    paths: RuntimePaths,
    home: PathBuf,
    /// The bench's own fake backend; none when its daemon talks to an engine.
    backend: Option<FakeBackend>,
    daemon: Option<Child>,
    daemon_log: PathBuf,
    options: BenchOptions,
    runtime: tokio::runtime::Runtime,
    _root: tempfile::TempDir,
}

/// `profile`'s fixture at `seed` from `cache`, admitted against the
/// daemon's default context when its scenarios run turns.
pub(crate) fn fixture(cache: &FixtureCache, profile: Profile, seed: u64) -> Result<Fixture, Error> {
    if admission::runs_turns(profile) {
        cache.fixture_at(profile, seed, MODEL_CONTEXT_TOKENS)
    } else {
        cache.fixture(profile, seed)
    }
}

impl Bench {
    /// Copies `profile`'s fixture from `cache` and starts its daemon, with a
    /// `HOME` unless `home` is false.
    pub fn start(
        cache: &FixtureCache,
        profile: Profile,
        options: &BenchOptions,
        home: bool,
    ) -> Result<Self, Error> {
        Self::start_on(
            fixture(cache, profile, options.seed)?,
            profile,
            options,
            home,
        )
    }

    /// [`start`](Self::start) on a fixture the caller built, such as an
    /// `active@N` admitted at a live chat's ceiling.
    pub fn start_on(
        mut fixture: Fixture,
        profile: Profile,
        options: &BenchOptions,
        home: bool,
    ) -> Result<Self, Error> {
        fixture.reset_cwd()?;
        let root = tempfile::Builder::new()
            .prefix("quip perf ")
            .tempdir_in("/tmp")?;
        let root_path = fs::canonicalize(root.path())?;
        let state = fixture.copy_state(&root_path.join("state"))?;
        let config = root_path.join("config");
        daemon::private_directory(&config)?;
        let home_dir = root_path.join("home");
        DirBuilder::new().mode(0o700).create(&home_dir)?;
        let paths = RuntimePaths::new(&state, &config)?;
        daemon::adopt(&paths)?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let backend = match options.upstream {
            Upstream::Fake => Some(runtime.block_on(FakeBackend::start(BackendConfig::default()))),
            Upstream::Engine(_) => None,
        };
        // The log stays in the private root; a run keeps its redacted end.
        let daemon_log = root_path.join("daemon.log");
        let log = File::create(&daemon_log)?;
        let mut command = Command::new(&options.quip_bin);
        command
            .arg("--state-dir")
            .arg(&paths.state)
            .arg("--config-dir")
            .arg(&paths.config)
            .args(["daemon", "run"])
            .args(model_arguments(&options.upstream, backend.as_ref()))
            .env_clear()
            .env("PATH", PATH)
            .env("SHELL", "/bin/sh")
            .current_dir(&root_path)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0);
        if home {
            command.env("HOME", &home_dir);
        }
        if let Some(trace) = &options.trace {
            command.env(quip_runtime::perf_trace::VARIABLE, trace);
        }
        if let Upstream::Engine(Engine {
            auth: Some(Auth::Environment { name, value }),
            ..
        }) = &options.upstream
        {
            command.env(name, value);
        }
        let child = command.spawn()?;
        let target = fixture.manifest.target.session_id;
        let marker = fixture.manifest.target.marker.clone();
        let mut bench = Self {
            profile,
            fixture,
            target,
            marker,
            paths,
            home: home_dir,
            backend,
            daemon: Some(child),
            daemon_log,
            options: options.clone(),
            runtime,
            _root: root,
        };
        bench.wait_until_accepting()?;
        Ok(bench)
    }

    fn wait_until_accepting(&mut self) -> Result<(), Error> {
        let deadline = Instant::now() + DAEMON_START;
        loop {
            if let Some(status) = self
                .daemon
                .as_mut()
                .and_then(|child| child.try_wait().ok()?)
            {
                return Err(Error::Fixture(format!(
                    "quip daemon run exited with {status} before it accepted clients\n{}",
                    self.daemon_log_tail()
                )));
            }
            let connected = self
                .runtime
                .block_on(async { Client::connect(&self.paths).await.is_ok() });
            if connected {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::Fixture(format!(
                    "quip daemon run did not accept clients within {} s\n{}",
                    DAEMON_START.as_secs(),
                    self.daemon_log_tail()
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The daemon's process ID.
    pub fn daemon_pid(&self) -> Option<u32> {
        self.daemon.as_ref().map(Child::id)
    }

    /// The project directory every fixture chat records as its cwd.
    pub fn project(&self) -> &Path {
        self.fixture.project()
    }

    /// A new connection to the daemon, for [`block_on`](Self::block_on).
    pub fn connect(&self) -> Result<Client, Error> {
        self.block_on(async { Ok(Client::connect(&self.paths).await?) })
    }

    /// Runs `future` on the bench's runtime, as its requests run.
    pub fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// Sends one request on a connection of its own.
    pub fn request(&self, action: ClientAction) -> Result<ServerResult, Error> {
        self.runtime.block_on(async {
            let mut client = Client::connect(&self.paths).await?;
            Ok(client.request(action).await?)
        })
    }

    /// Every listed chat, newest first, a page at a time.
    pub fn sessions(&self) -> Result<Vec<Session>, Error> {
        const PAGE: u32 = 1_000;
        let mut sessions: Vec<Session> = Vec::new();
        loop {
            let before = sessions.last().map(|session| SessionCursor {
                updated_at: session.updated_at,
                id: session.id,
            });
            let page = match self.request(ClientAction::ListSessionPage {
                before,
                limit: PAGE,
            })? {
                ServerResult::Sessions(page) => page,
                other => return Err(unexpected("ListSessionPage", &other)),
            };
            let last = page.len() < PAGE as usize;
            sessions.extend(page);
            if last {
                return Ok(sessions);
            }
        }
    }

    pub fn session(&self, session_id: SessionId) -> Result<Session, Error> {
        match self.request(ClientAction::GetSession { session_id })? {
            ServerResult::Session(session) => Ok(session),
            other => Err(unexpected("GetSession", &other)),
        }
    }

    /// The chat's active run, if any.
    pub fn active_run(&self, session_id: SessionId) -> Result<Option<Run>, Error> {
        match self.request(ClientAction::GetActiveRun { session_id })? {
            ServerResult::ActiveRun(run) => Ok(run),
            other => Err(unexpected("GetActiveRun", &other)),
        }
    }

    pub fn run(&self, run_id: RunId) -> Result<Run, Error> {
        match self.request(ClientAction::GetRun { run_id })? {
            ServerResult::Run(run) => Ok(run),
            other => Err(unexpected("GetRun", &other)),
        }
    }

    /// Waits up to `timeout` for the run to end (complete or be cancelled)
    /// and returns it as last seen. A timeout too long for the clock to
    /// express waits without a deadline.
    pub fn wait_run(&self, run_id: RunId, timeout: Duration) -> Result<Run, Error> {
        let deadline = deadline(timeout);
        loop {
            let run = self.run(run_id)?;
            if run.state.is_terminal() || passed(deadline) {
                return Ok(run);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Queues the fake backend's answers to the next completion requests.
    pub fn script(&self, responses: impl IntoIterator<Item = Response>) {
        self.backend().extend(responses);
    }

    /// Completion responses still queued.
    pub fn scripted(&self) -> usize {
        self.backend().remaining()
    }

    /// The bench's fake backend. Only scenarios on a bench started with
    /// [`Upstream::Fake`] script or read it.
    pub fn backend(&self) -> &FakeBackend {
        self.backend
            .as_ref()
            .expect("a bench whose daemon talks to an engine has no fake backend")
    }

    /// Starts `quip [--tui-mode regular] ARGS...` on a new terminal of
    /// `size`, in `cwd` (the fixture's project directory by default).
    pub fn terminal(
        &self,
        args: &[&str],
        size: Size,
        mode: TuiMode,
        cwd: Option<&Path>,
    ) -> io::Result<Terminal> {
        let mut quip_args: Vec<OsString> = vec![
            "--state-dir".into(),
            self.paths.state.clone().into(),
            "--config-dir".into(),
            self.paths.config.clone().into(),
        ];
        if mode == TuiMode::Regular {
            quip_args.extend(["--tui-mode".into(), "regular".into()]);
        }
        quip_args.extend(args.iter().map(OsString::from));
        let mut spawn = Spawn::new(&self.options.quip_perf, &self.options.quip_bin)
            .exec_args(["__pty-exec"])
            .args(quip_args)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("LANG", utf8_locale())
            .env("HOME", &self.home)
            .env("PATH", PATH)
            .env("SHELL", "/bin/sh")
            .cwd(cwd.unwrap_or(self.fixture.project()))
            .size(size)
            .replies(self.options.replies)
            .scrollback(match mode {
                TuiMode::Fullscreen => 0,
                TuiMode::Regular => 10_000,
            });
        if let Some(trace) = &self.options.trace {
            spawn = spawn.env(quip_runtime::perf_trace::VARIABLE, trace);
        }
        Terminal::spawn(spawn)
    }

    /// The end of the daemon's output, for a report.
    pub fn daemon_log_tail(&self) -> String {
        log_tail(&self.daemon_log)
    }

    /// Stops the daemon with SIGTERM, then kills its process group if it
    /// lingers.
    pub fn stop(&mut self) -> Option<std::process::ExitStatus> {
        let mut child = self.daemon.take()?;
        let pid = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw);
        if let Some(pid) = pid {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
        let deadline = Instant::now() + DAEMON_STOP;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    if let Some(pid) = pid {
                        let _ =
                            rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                    }
                    let _ = child.kill();
                    break child.wait().ok();
                }
            }
        };
        // Tools the daemon started stay in its group.
        if let Some(pid) = pid {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        status
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `quip daemon run`'s model flags for `upstream`; `backend` is the bench's
/// own fake backend for [`Upstream::Fake`].
fn model_arguments(upstream: &Upstream, backend: Option<&FakeBackend>) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = Vec::new();
    let mut flag = |name: &str, value: OsString| {
        arguments.push(name.into());
        arguments.push(value);
    };
    match (upstream, backend) {
        (Upstream::Engine(engine), _) => {
            flag("--endpoint", engine.endpoint.clone().into());
            if let Some(tokenizer) = &engine.tokenizer {
                flag("--tokenizer-endpoint", tokenizer.into());
            }
            if let Some(model) = &engine.model {
                flag("--model", model.into());
            }
            if let Some(tokens) = engine.context_tokens {
                flag("--context-tokens", tokens.to_string().into());
            }
            if let Some(tokens) = engine.output_tokens {
                flag("--output-tokens", tokens.to_string().into());
            }
            match &engine.auth {
                Some(Auth::Environment { name, .. }) => flag("--auth-env", name.into()),
                Some(Auth::File(path)) => flag("--auth-file", path.into()),
                None => {}
            }
        }
        (Upstream::Fake, Some(backend)) => {
            flag("--endpoint", backend.endpoint().into());
            flag("--tokenizer-endpoint", backend.tokenizer_endpoint().into());
            flag("--context-tokens", MODEL_CONTEXT_TOKENS.to_string().into());
            flag("--output-tokens", OUTPUT_TOKENS.to_string().into());
        }
        (Upstream::Fake, None) => {}
    }
    arguments
}

/// `timeout` from now, or `None` when the clock cannot express it (a
/// `--turn-timeout` of `u64::MAX` seconds): no deadline.
pub(crate) fn deadline(timeout: Duration) -> Option<Instant> {
    Instant::now().checked_add(timeout)
}

/// Whether a [`deadline`] has passed; never for no deadline.
pub(crate) fn passed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

fn unexpected(action: &str, result: &ServerResult) -> Error {
    Error::Fixture(format!("{action} answered {result:?}"))
}

/// A UTF-8 locale every host has.
fn utf8_locale() -> &'static str {
    if cfg!(target_os = "macos") {
        "en_US.UTF-8"
    } else {
        "C.UTF-8"
    }
}

/// `host@20` → `host-20`, for file names.
pub fn file_label(profile: Profile) -> String {
    profile.to_string().replace('@', "-")
}

/// The last 4 KiB of `path` (`LOG_TAIL`), from a line start.
pub fn log_tail(path: &Path) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let length = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    let start = length.saturating_sub(LOG_TAIL);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    match (start > 0, text.find('\n')) {
        (true, Some(newline)) => text[newline + 1..].to_owned(),
        _ => text.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_beyond_the_clock_has_no_deadline() {
        assert_eq!(deadline(Duration::from_secs(u64::MAX)), None);
        assert!(!passed(None));
        assert!(!passed(deadline(Duration::from_secs(3_600))));
        assert!(passed(deadline(Duration::ZERO)));
    }
}
