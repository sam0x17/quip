//! The pipe to one `CODEX_HOME`'s daemon (CP §4.1, §5.4, §13, §14.2): its
//! connection, its session threads, its leases and the sweep.
//!
//! - **Connection.** One per pipe, opened on first use. Each new connection
//!   gets the next epoch; sessions from an earlier one are dropped, and the
//!   sweep runs on the new one before any step uses it. Once no session
//!   lives and no step or sweep runs, the connection closes after
//!   [`PipeOptions::connection_idle`].
//! - **Sessions.** At most [`PipeOptions::max_live_threads`] live session
//!   threads; a parked one unused for [`PipeOptions::idle_ttl`] is released.
//!   A background task does both, and stops with the pipe.
//! - **Login.** `account/read {refreshToken: false}` is asked once per
//!   connection and kept: its type and plan only (CP §3.1). An
//!   `account/updated` notification, an unauthorized step or the
//!   connection's end forgets it. `account/rateLimits/updated` keeps the
//!   plan's usage for `/login` and `/model` (CP §11.3).
//! - **Sweep.** Every lease of this `CODEX_HOME` that no live pipe holds,
//!   the leftovers of a Quip that crashed or of a connection that was lost,
//!   gets `turn/interrupt` when it names a turn, then `thread/unsubscribe`,
//!   then is deleted. "Thread not found", "no active turn to interrupt" and
//!   `notLoaded` count as done: an interrupted thread with no subscriber
//!   unloads by itself. A request refused as overloaded is sent again, at
//!   most [`super::session::OVERLOAD_RETRIES`] more times; any other
//!   refusal, or a failed connection, keeps the lease for the next sweep.

use super::calibrate::{
    CalibrationStore, CalibrationTarget, MIN_CODEX_PIPE, VERSION_LIMIT, calibrate, search_binary,
    tested, too_old,
};
use super::{
    lease::{self, Leases},
    session::{self, CALIBRATION_RETRY_MAX, Interrupt, LiveThread, PipeOptions, Pool, Session},
};
use crate::{ErrorKind, ModelError};
use quip_codex_pipe::CodexVersion;
use quip_codex_pipe::{
    AccountSummary, ConnectOptions, Connection, ConnectionEvent, Error as PipeError, ServerInfo,
    ThreadId, TurnId,
    socket::{self, TrustedSocket},
};
use std::{
    collections::{BTreeSet, HashSet},
    fmt, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::{sync::Notify, time::Instant};

/// The connection to one `CODEX_HOME`'s daemon, shared by every provider
/// for that home, with the home's session threads. Quip never starts, stops
/// or reconfigures the daemon.
pub struct CodexPipe {
    pub(crate) inner: Arc<PipeInner>,
}

impl fmt::Debug for CodexPipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexPipe")
            .field("codex_home", &self.inner.codex_home)
            .finish_non_exhaustive()
    }
}

/// What a sweep did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Leftover threads released, their leases deleted.
    pub released: usize,
    /// Leftovers whose release failed: the daemon refused it, or the
    /// connection failed. Their leases stay for the next sweep.
    pub kept: usize,
}

impl CodexPipe {
    /// The pipe to `codex_home`'s daemon. `state_dir` is Quip's
    /// `$QUIP_STATE/codex-pipe`, which holds the threads' neutral working
    /// directory and the leases; `client_version` is Quip's version, for
    /// `initialize`.
    pub fn new(
        codex_home: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        client_version: &str,
    ) -> Self {
        Self::build(
            codex_home.into(),
            state_dir.into(),
            None,
            client_version,
            PipeOptions::default(),
        )
    }

    /// The pipe through a socket already verified for `codex_home`, such as
    /// one a test lays out under a stand-in for `/tmp`.
    pub fn with_socket(
        codex_home: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        socket: TrustedSocket,
        client_version: &str,
    ) -> Self {
        Self::build(
            codex_home.into(),
            state_dir.into(),
            Some(socket),
            client_version,
            PipeOptions::default(),
        )
    }

    /// The same pipe with other lifetimes and limits. Call it before the
    /// pipe's first step.
    pub fn with_options(self, options: PipeOptions) -> Self {
        let inner = &self.inner;
        Self::build(
            inner.codex_home.clone(),
            inner.state_dir.clone(),
            inner.socket.clone(),
            &inner.connect.client_version,
            options,
        )
    }

    fn build(
        codex_home: PathBuf,
        state_dir: PathBuf,
        socket: Option<TrustedSocket>,
        client_version: &str,
        options: PipeOptions,
    ) -> Self {
        Self {
            inner: Arc::new(PipeInner {
                codex_home,
                state_dir,
                socket,
                connect: ConnectOptions::new(client_version),
                options,
                connection: tokio::sync::Mutex::new(None),
                epoch: AtomicU64::new(0),
                leases: Mutex::new(None),
                pool: Mutex::new(Pool::default()),
                activity: Mutex::new(Activity {
                    steps: 0,
                    last: Instant::now(),
                }),
                notify: Arc::new(Notify::new()),
                reaper: AtomicBool::new(false),
                extra_disabled: Mutex::new(BTreeSet::new()),
                notices: Mutex::new((Vec::new(), HashSet::new())),
                gate: tokio::sync::Mutex::new(None),
                drifted: AtomicBool::new(false),
                account: Arc::new(Mutex::new(AccountState::default())),
            }),
        }
    }

    pub fn codex_home(&self) -> &Path {
        &self.inner.codex_home
    }

    /// The version gate's standing refusal of the daemon's Codex, as its
    /// reason code ([`CALIBRATION_FAILED`], [`CALIBRATION_UNFINISHED`] or
    /// [`VERSION_BLOCKED`]) and message: what the next step would be
    /// refused with. `None` before a step decided, while a decision is
    /// under way, when the version runs, and once an unfinished
    /// calibration may run again. Listings show it before a turn fails.
    pub fn standing_refusal(&self) -> Option<(String, String)> {
        let gate = self.inner.gate.try_lock().ok()?;
        let gate = gate.as_ref()?;
        if gate.retry.is_some_and(|(at, _)| Instant::now() >= at) {
            return None;
        }
        let error = gate.verdict.as_ref().err()?;
        Some((error.provider_code.clone()?, error.message.clone()))
    }

    /// The notices queued since the last call, each once per pipe.
    pub fn take_notices(&self) -> Vec<PipeNotice> {
        std::mem::take(&mut lock(&self.inner.notices).0)
    }

    pub fn options(&self) -> &PipeOptions {
        &self.inner.options
    }

    /// The working directory every pipe thread gets: an empty owner-only
    /// directory under Quip's state, never the chat's (CP §4.2).
    pub fn neutral_dir(&self) -> PathBuf {
        self.inner.state_dir.join("neutral")
    }

    /// How many session threads are live: parked between steps, or held by
    /// a running step.
    pub fn live_sessions(&self) -> usize {
        self.inner.pool().live()
    }

    /// Whether the state directory holds leases of this `CODEX_HOME` that no
    /// live pipe holds, which [`Self::sweep`] would release. Creates
    /// nothing.
    pub fn has_leftovers(&self) -> bool {
        lease::has_leftovers(&self.inner.state_dir, &self.inner.codex_home)
    }

    /// Forgets the calibration records of the daemon's last seen Codex
    /// version and its verdict, so the next step calibrates it again: for a
    /// version blocked by a failed calibration that the user wants checked
    /// once more. Nothing else is touched.
    pub async fn recalibrate(&self) {
        let mut gate = self.inner.gate.lock().await;
        if let Some(gate) = gate.take() {
            CalibrationStore::new(&self.inner.state_dir).forget(&gate.version.to_string());
        }
    }

    /// The login's type and plan, from `account/read {refreshToken:
    /// false}`, which never refreshes a token (CP §3.1): asked once per
    /// connection, which this opens if needed (it counts as a step, so the
    /// connection closes once idle), and kept until an
    /// `account/updated` notification, an unauthorized step or the
    /// connection's end. `None` when Codex has no login.
    pub async fn account(&self) -> Result<Option<AccountSummary>, PipeError> {
        let _step = self.inner.begin_step();
        let (live, _) = self.inner.connection().await?;
        if let Some(answer) = self.inner.kept_account(live.epoch) {
            return Ok(answer);
        }
        let answer = session::watch(
            &live.connection,
            self.inner.options.rpc_watchdog,
            "account/read request",
            live.connection.account(),
        )
        .await?;
        let mut account = lock(&self.inner.account);
        if account.epoch == live.epoch && account.open {
            account.login = Some(answer.clone());
        }
        Ok(answer)
    }

    /// The login [`Self::account`] read on the open connection, without
    /// connecting: `None` when nothing is kept.
    pub fn cached_account(&self) -> Option<Option<AccountSummary>> {
        let account = lock(&self.inner.account);
        account.open.then(|| account.login.clone()).flatten()
    }

    /// Forgets the kept login, so the next [`Self::account`] asks again.
    pub fn forget_account(&self) {
        lock(&self.inner.account).login = None;
    }

    /// The plan's usage windows from the last `account/rateLimits/updated`
    /// Codex sent on the pipe's connection, if any (CP §11.3). A login
    /// change forgets them.
    pub fn plan_usage(&self) -> Option<PlanUsage> {
        lock(&self.inner.account).usage
    }

    /// `initialize`'s answer on the open connection, without connecting.
    pub fn connected_info(&self) -> Option<ServerInfo> {
        let account = lock(&self.inner.account);
        account.open.then(|| account.info.clone()).flatten()
    }

    /// `initialize`'s answer: the daemon's user agent, from which its Codex
    /// version and originator come, and its `CODEX_HOME`. Connects if
    /// needed, which sweeps.
    pub async fn server_info(&self) -> Result<ServerInfo, PipeError> {
        let _step = self.inner.begin_step();
        let (live, _) = self.inner.connection().await?;
        Ok(live.connection.info().clone())
    }

    /// Releases the threads Quip left in the daemon (CP §14.2): connects if
    /// needed, which sweeps, and sweeps once more. Doctor's `--release` and
    /// the daemon's start run it. It counts as a step, so a connection it
    /// opened closes once nothing has used it for
    /// [`PipeOptions::connection_idle`].
    pub async fn sweep(&self) -> Result<SweepReport, PipeError> {
        let _step = self.inner.begin_step();
        let (live, swept) = self.inner.connection().await?;
        let again = self.inner.sweep_on(&live).await;
        let swept = swept.unwrap_or_default();
        Ok(SweepReport {
            released: swept.released + again.released,
            kept: again.kept,
        })
    }
}

/// Whether `codex_home`'s daemon socket is there, by the checks Codex's own
/// clients make (CP §3.3): files only, no connect, so a socket that is
/// there may still not answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonPresence {
    Running,
    NotRunning,
    /// The socket fails a check; the label says which.
    Untrusted(String),
}

impl DaemonPresence {
    pub fn of(codex_home: &Path) -> Self {
        match socket::verify(codex_home) {
            Ok(_) => Self::Running,
            Err(PipeError::SocketUntrusted(reason)) => Self::Untrusted(reason.to_string()),
            Err(_) => Self::NotRunning,
        }
    }
}

/// The plan's usage windows, in percent (CP §11.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlanUsage {
    /// The short window's, such as five hours.
    pub primary_percent: Option<u8>,
    /// The long window's, such as a week.
    pub secondary_percent: Option<u8>,
}

/// What the open connection said about the daemon and the login.
#[derive(Default)]
struct AccountState {
    /// The connection these answers belong to.
    epoch: u64,
    /// Whether that connection is still open.
    open: bool,
    info: Option<ServerInfo>,
    /// `account/read`'s answer, until something forgets it.
    login: Option<Option<AccountSummary>>,
    usage: Option<PlanUsage>,
}

/// A percentage Codex reported, clamped to 0-100; `None` for a negative
/// one.
fn percent(value: Option<i64>) -> Option<u8> {
    value
        .filter(|value| *value >= 0)
        .map(|value| u8::try_from(value.min(100)).unwrap_or(100))
}

/// Reads `connection`'s connection-wide events until it closes: a login
/// change forgets the kept login and usage, a rate-limit update keeps the
/// usage, and the end forgets what the connection said.
fn watch_events(connection: &Connection, epoch: u64, account: &Arc<Mutex<AccountState>>) {
    {
        let mut state = lock(account);
        state.epoch = epoch;
        state.open = true;
        state.info = Some(connection.info().clone());
        state.login = None;
    }
    let Some(mut events) = connection.events() else {
        return;
    };
    let account = Arc::clone(account);
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            let mut state = lock(&account);
            if state.epoch != epoch {
                return;
            }
            match event {
                ConnectionEvent::AccountUpdated { .. } => {
                    state.login = None;
                    state.usage = None;
                }
                ConnectionEvent::RateLimits {
                    primary_used_percent,
                    secondary_used_percent,
                } => {
                    state.usage = Some(PlanUsage {
                        primary_percent: percent(primary_used_percent),
                        secondary_percent: percent(secondary_used_percent),
                    });
                }
                ConnectionEvent::Closed(_) => break,
                _ => {}
            }
        }
        let mut state = lock(&account);
        if state.epoch == epoch {
            state.open = false;
            state.info = None;
            state.login = None;
        }
    });
}

/// A connection and its epoch.
#[derive(Clone)]
pub(crate) struct Live {
    pub(crate) connection: Arc<Connection>,
    pub(crate) epoch: u64,
    /// The daemon's socket, for the leases.
    pub(crate) socket: PathBuf,
}

struct Activity {
    /// Steps running: from the start of a stream until it ends.
    steps: usize,
    /// When the last step ended.
    last: Instant,
}

pub(crate) struct PipeInner {
    pub(crate) codex_home: PathBuf,
    pub(crate) state_dir: PathBuf,
    /// `None`: `codex_home`'s control socket is verified at each connect.
    socket: Option<TrustedSocket>,
    connect: ConnectOptions,
    pub(crate) options: PipeOptions,
    connection: tokio::sync::Mutex<Option<Live>>,
    epoch: AtomicU64,
    leases: Mutex<Option<Arc<Leases>>>,
    pool: Mutex<Pool>,
    activity: Mutex<Activity>,
    notify: Arc<Notify>,
    reaper: AtomicBool,
    /// MCP servers found starting for a thread although Quip's list didn't
    /// name them, turned off for this pipe's later threads (CP §12.1).
    extra_disabled: Mutex<BTreeSet<String>>,
    /// Notices not yet shown, and every notice ever queued, so each shows
    /// once.
    notices: Mutex<(Vec<PipeNotice>, HashSet<PipeNotice>)>,
    /// The version policy's verdict for the daemon's version (CP §12.3).
    gate: tokio::sync::Mutex<Option<Gate>>,
    /// Drift was seen (CP §12.4): the next step recalibrates, once per
    /// version.
    drifted: AtomicBool,
    /// The open connection's server info, login and plan usage.
    account: Arc<Mutex<AccountState>>,
}

/// The version policy's verdict for one Codex version.
#[derive(Clone, Debug)]
struct Gate {
    version: CodexVersion,
    verdict: std::result::Result<GateRun, ModelError>,
    /// Whether drift already made this version recalibrate.
    recalibrated: bool,
    /// Calibrations in a row that failed for their surroundings.
    unfinished: u32,
    /// After such a failure: when calibration may run again, and whether
    /// that run is drift's recalibration.
    retry: Option<(Instant, bool)>,
}

/// What [`PipeInner::decide`] found.
enum Decision {
    Verdict(std::result::Result<GateRun, ModelError>),
    /// Calibration failed for its surroundings, as it says.
    Unfinished(String),
}

/// How steps run on a version the policy lets run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GateRun {
    /// Calibration's word on raw events; `None` when not calibrated.
    pub(crate) raw_events: Option<bool>,
}

/// EP's reason code for a Codex version the pipe won't run on.
pub const VERSION_BLOCKED: &str = "codex.pipe_version";

/// EP's reason code for a version that failed calibration.
pub const CALIBRATION_FAILED: &str = "codex.pipe_calibration_failed";

/// EP's reason code for a version whose calibration failed for its
/// surroundings, and runs again later.
pub const CALIBRATION_UNFINISHED: &str = "codex.pipe_calibration_unfinished";

pub(crate) fn version_blocked(message: String) -> ModelError {
    ModelError {
        provider_code: Some(VERSION_BLOCKED.into()),
        ..ModelError::new(ErrorKind::Refused, message)
    }
}

/// Something the pipe tells the user once (CP §12.3, §12.4), for the
/// surfaces to show.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PipeNotice {
    /// The daemon's Codex version isn't one Quip has tested; requests are
    /// checked one by one.
    UntestedVersion { version: String },
    /// Codex refused raw events, so the pipe runs without the pre-flight
    /// audit and exact reasoning replay across thread rebuilds.
    Degraded { version: String },
    /// An MCP server the user's Codex starts for threads was missing from
    /// Quip's list; the pipe turned it off for its threads and retried.
    McpServerDisabled { name: String },
}

impl std::fmt::Display for PipeNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UntestedVersion { version } => write!(
                f,
                "Codex {version} hasn't been tested with Quip's Codex pipe; requests are checked one by one"
            ),
            Self::Degraded { version } => write!(
                f,
                "Codex {version} doesn't report raw events, so Quip's Codex pipe runs without its pre-flight check; calibration stands in for it"
            ),
            Self::McpServerDisabled { name } => write!(
                f,
                "Quip turned off the MCP server {name} for its Codex pipe threads"
            ),
        }
    }
}

/// The wait before calibration runs again after `unfinished` calibrations
/// in a row failed for their surroundings: `base`, doubled for each one
/// after the first, at most [`CALIBRATION_RETRY_MAX`].
fn retry_wait(base: std::time::Duration, unfinished: u32) -> std::time::Duration {
    base.saturating_mul(1 << unfinished.saturating_sub(1).min(16))
        .min(CALIBRATION_RETRY_MAX)
}

/// `wait` for a message: whole seconds under two minutes, else minutes.
fn wait_text(wait: std::time::Duration) -> String {
    let seconds = wait.as_secs();
    if seconds < 120 {
        format!("{seconds} s")
    } else {
        format!("{} min", seconds.div_ceil(60))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl PipeInner {
    pub(crate) fn pool(&self) -> MutexGuard<'_, Pool> {
        lock(&self.pool)
    }

    /// Queues `notice` unless it was queued before.
    pub(crate) fn notice(&self, notice: PipeNotice) {
        let mut notices = lock(&self.notices);
        if notices.1.insert(notice.clone()) {
            notices.0.push(notice);
        }
    }

    /// The login kept for connection `epoch`, if any.
    fn kept_account(&self, epoch: u64) -> Option<Option<AccountSummary>> {
        let account = lock(&self.account);
        (account.epoch == epoch && account.open)
            .then(|| account.login.clone())
            .flatten()
    }

    /// Forgets the kept login: a step found it unauthorized (CP §3.1).
    pub(crate) fn forget_account(&self) {
        lock(&self.account).login = None;
    }

    /// Quip's version, as it introduces itself to Codex.
    pub(crate) fn client_version(&self) -> &str {
        &self.connect.client_version
    }

    /// Records drift (CP §12.4): the next step recalibrates the version,
    /// once, and a failure blocks it.
    pub(crate) fn drift(&self) {
        self.drifted.store(true, Ordering::Relaxed);
    }

    /// The version policy for the daemon `live` is connected to (CP §12.3):
    /// a version older than [`MIN_CODEX_PIPE`] is blocked; a tested one
    /// runs; an untested one calibrates first when a `codex` of its
    /// version is found ([`super::find_binary`]), runs with a notice on a pass and
    /// is blocked on a failure, and runs on the per-step audit alone, with
    /// the notice, when none is found. Drift makes the next step
    /// recalibrate, once per version, even a tested one. The verdict is
    /// kept per version; records are kept in the [`CalibrationStore`]. A
    /// calibration that fails for its surroundings refuses the step with
    /// `codex.pipe_calibration_unfinished` and keeps nothing; the first step
    /// after [`PipeOptions::calibration_retry`], doubled for each such
    /// failure in a row up to [`CALIBRATION_RETRY_MAX`], calibrates again.
    pub(crate) async fn check_version(
        &self,
        live: &Live,
        target: CalibrationTarget<'_>,
        codex_path: Option<&std::ffi::OsStr>,
    ) -> Result<GateRun, ModelError> {
        let Some(version) = live.connection.info().codex_version() else {
            return Err(version_blocked(
                "Quip couldn't read the Codex daemon's version, so the Codex pipe won't use it"
                    .into(),
            ));
        };
        let mut gate = self.gate.lock().await;
        let same = gate.as_ref().filter(|gate| gate.version == version);
        let recalibrated = same.is_some_and(|gate| gate.recalibrated);
        let unfinished = same.map_or(0, |gate| gate.unfinished);
        let retry = same.and_then(|gate| gate.retry);
        let due = retry.is_some_and(|(at, _)| Instant::now() >= at);
        let drifted =
            same.is_some() && !recalibrated && self.drifted.swap(false, Ordering::Relaxed);
        let force = drifted || (due && retry.is_some_and(|(_, forced)| forced));
        if let Some(gate) = same
            && !force
            && !due
        {
            return gate.verdict.clone();
        }
        let (verdict, unfinished, retry) = match self
            .decide(&version, target, codex_path, force)
            .await
        {
            Decision::Verdict(verdict) => (verdict, 0, None),
            Decision::Unfinished(failure) => {
                let unfinished = unfinished.saturating_add(1);
                let wait = retry_wait(self.options.calibration_retry, unfinished);
                let error = ModelError {
                    provider_code: Some(CALIBRATION_UNFINISHED.into()),
                    ..ModelError::new(
                        ErrorKind::Refused,
                        format!(
                            "Quip couldn't finish calibrating Codex {version} ({failure}), so the Codex pipe won't use it yet; Quip tries again {} after the failure",
                            wait_text(wait)
                        ),
                    )
                };
                (Err(error), unfinished, Some((Instant::now() + wait, force)))
            }
        };
        *gate = Some(Gate {
            version,
            verdict: verdict.clone(),
            recalibrated: recalibrated || drifted,
            unfinished,
            retry,
        });
        verdict
    }

    /// `codex_path` is the step's `PATH` for the binary search, or
    /// [`PipeOptions::codex_path`] when it has none.
    async fn decide(
        &self,
        version: &CodexVersion,
        target: CalibrationTarget<'_>,
        codex_path: Option<&std::ffi::OsStr>,
        force: bool,
    ) -> Decision {
        if too_old(version) {
            return Decision::Verdict(Err(version_blocked(format!(
                "Codex {version} is older than the Codex pipe supports ({MIN_CODEX_PIPE}). Update Codex."
            ))));
        }
        let tested = tested(version);
        if tested && !force {
            return Decision::Verdict(Ok(GateRun::default()));
        }
        let store = CalibrationStore::new(&self.state_dir);
        let scratch = store.directory().join("scratch");
        let binary = match search_binary(
            self.options.codex_binary.as_deref(),
            codex_path.or(self.options.codex_path.as_deref()),
            version,
            &scratch,
            VERSION_LIMIT,
        )
        .await
        {
            Ok(binary) => binary,
            Err(failure) => return Decision::Unfinished(failure.to_owned()),
        };
        let untested = || {
            if !tested {
                self.notice(PipeNotice::UntestedVersion {
                    version: version.to_string(),
                });
            }
        };
        let Some(binary) = binary else {
            untested();
            return Decision::Verdict(Ok(GateRun::default()));
        };
        let kept = (!force)
            .then(|| {
                store.load(
                    &binary.version.to_string(),
                    &binary.sha16,
                    target.client_version,
                )
            })
            .flatten();
        let record = match kept {
            Some(record) => record,
            None => {
                let record = calibrate(&binary, target, &scratch).await;
                if record.environmental {
                    return Decision::Unfinished(record.failures.join("; "));
                }
                let _ = store.save(&record);
                record
            }
        };
        if !record.passed {
            return Decision::Verdict(Err(ModelError {
                provider_code: Some(CALIBRATION_FAILED.into()),
                ..ModelError::new(
                    ErrorKind::Refused,
                    format!(
                        "Codex {version} failed Quip's calibration ({}), so the Codex pipe stays off until Codex changes",
                        record.failures.join("; ")
                    ),
                )
            }));
        }
        untested();
        Decision::Verdict(Ok(GateRun {
            raw_events: Some(record.raw_events),
        }))
    }

    /// The MCP servers this pipe turned off besides the route's.
    pub(crate) fn extra_disabled(&self) -> Vec<String> {
        lock(&self.extra_disabled).iter().cloned().collect()
    }

    /// Turns `name` off for later threads; `false` when it already was, or
    /// when no thread's config can address it ([`quip_codex_pipe::addressable`]),
    /// which every later `thread/start` would then fail on.
    pub(crate) fn disable_mcp(&self, name: &str) -> bool {
        if !quip_codex_pipe::addressable(name) {
            return false;
        }
        let added = lock(&self.extra_disabled).insert(name.to_owned());
        if added {
            self.notice(PipeNotice::McpServerDisabled {
                name: name.to_owned(),
            });
        }
        added
    }

    /// The open connection, or a new one, with the report of the sweep a new
    /// one runs. Sessions of an earlier connection are dropped.
    pub(crate) async fn connection(&self) -> Result<(Live, Option<SweepReport>), PipeError> {
        let mut slot = self.connection.lock().await;
        if let Some(live) = slot.as_ref()
            && live.connection.closed().is_none()
        {
            return Ok((live.clone(), None));
        }
        *slot = None;
        let socket = match &self.socket {
            Some(socket) => socket.clone(),
            None => socket::verify(&self.codex_home)?,
        };
        let connection =
            Connection::connect_to(&socket, &self.codex_home, self.connect.clone()).await?;
        let epoch = self.epoch.fetch_add(1, Ordering::Relaxed) + 1;
        watch_events(&connection, epoch, &self.account);
        let live = Live {
            connection: Arc::new(connection),
            epoch,
            socket: socket.path().to_owned(),
        };
        // Their connection is gone; dropping them keeps their leases for
        // the sweep below.
        let gone = self.pool().before(epoch);
        drop(gone);
        let report = self.sweep_on(&live).await;
        *slot = Some(live.clone());
        Ok((live, Some(report)))
    }

    /// The pipe's leases, opened on first use.
    pub(crate) fn leases(&self) -> io::Result<Arc<Leases>> {
        let mut slot = lock(&self.leases);
        if let Some(leases) = slot.as_ref() {
            return Ok(Arc::clone(leases));
        }
        let leases = Arc::new(Leases::open(&self.state_dir, &self.codex_home)?);
        *slot = Some(Arc::clone(&leases));
        Ok(leases)
    }

    /// Releases every leftover lease of this home on `live` (CP §14.2).
    pub(crate) async fn sweep_on(&self, live: &Live) -> SweepReport {
        let mut report = SweepReport::default();
        let leftovers = match self.leases() {
            Ok(leases) => leases.leftovers(live.epoch),
            Err(_) => return report,
        };
        let connection = &live.connection;
        let rpc = self.options.rpc_watchdog;
        for leftover in leftovers {
            if connection.closed().is_some() {
                report.kept += 1;
                continue;
            }
            let thread = ThreadId::new(&leftover.record.thread_id);
            if let Some(turn) = &leftover.record.turn_id {
                let turn = TurnId::new(turn);
                if session::interrupt(connection, rpc, &thread, &turn).await == Interrupt::Failed {
                    report.kept += 1;
                    continue;
                }
            }
            if session::unsubscribe(connection, rpc, &thread).await {
                lease::remove(&leftover.path);
                report.released += 1;
            } else {
                report.kept += 1;
            }
        }
        report
    }

    /// Counts a step as running until the guard drops.
    pub(crate) fn begin_step(self: &Arc<Self>) -> StepGuard {
        lock(&self.activity).steps += 1;
        self.ensure_reaper();
        StepGuard {
            inner: Arc::clone(self),
        }
    }

    /// Takes `key`'s session for a step: `None` when another step holds the
    /// key, else the guard that keeps the key busy and the parked session,
    /// if any.
    pub(crate) fn checkout(self: &Arc<Self>, key: &str) -> Option<(Busy, Option<Session>)> {
        let session = self.pool().checkout(key)?;
        Some((
            Busy {
                inner: Arc::clone(self),
                key: Some(key.to_owned()),
            },
            session,
        ))
    }

    /// Makes room for a new session thread; `false` when every live one is
    /// busy, so the step runs on a thread released when it ends.
    pub(crate) fn make_room(&self) -> bool {
        let (room, evicted) = self.pool().make_room(self.options.max_live_threads);
        release(evicted);
        room
    }

    /// Parks a step's session for its chat's next step, evicting sessions
    /// over the cap.
    fn park(&self, key: &str, session: Session) {
        let evicted = self
            .pool()
            .park(key, session, self.options.max_live_threads);
        release(evicted);
        self.notify.notify_one();
    }

    /// Starts the task that releases expired sessions and closes the idle
    /// connection, once a runtime is there to run it.
    fn ensure_reaper(self: &Arc<Self>) {
        if self.reaper.swap(true, Ordering::AcqRel) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.reaper.store(false, Ordering::Release);
            return;
        };
        let pipe = Arc::downgrade(self);
        let notify = Arc::clone(&self.notify);
        runtime.spawn(async move {
            loop {
                let next = match pipe.upgrade() {
                    Some(pipe) => pipe.reap(),
                    None => return,
                };
                let notified = notify.notified();
                match next {
                    Some(at) => {
                        tokio::select! {
                            () = tokio::time::sleep_until(at) => {}
                            () = notified => {}
                        }
                    }
                    None => notified.await,
                }
            }
        });
    }

    /// Releases the sessions past their TTL, and drops the connection once
    /// no session has lived and no step has run for the connection's idle
    /// time. Returns when to look again.
    fn reap(&self) -> Option<Instant> {
        let now = Instant::now();
        let ttl = self.options.idle_ttl;
        let (expired, next, empty) = {
            let mut pool = self.pool();
            let expired = pool.expired(now, ttl);
            (expired, pool.next_expiry(ttl), pool.is_empty())
        };
        release(expired);
        let (steps, last) = {
            let activity = lock(&self.activity);
            (activity.steps, activity.last)
        };
        let mut close_at = None;
        if empty
            && steps == 0
            && let Ok(mut slot) = self.connection.try_lock()
            && slot.is_some()
        {
            let at = last + self.options.connection_idle;
            if at <= now {
                // The connection closes once the releases still running on
                // it are done with it.
                *slot = None;
            } else {
                close_at = Some(at);
            }
        }
        match (next, close_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

impl Drop for PipeInner {
    fn drop(&mut self) {
        // Wakes the reaper, which then finds the pipe gone and stops.
        self.notify.notify_one();
        let parked = lock(&self.pool).drain();
        release(parked);
    }
}

/// Releases sessions in the background.
fn release(sessions: Vec<Session>) {
    for session in sessions {
        drop(session.thread);
    }
}

/// A running step. Dropping it records when the step ended.
pub(crate) struct StepGuard {
    inner: Arc<PipeInner>,
}

impl fmt::Debug for StepGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StepGuard")
    }
}

impl StepGuard {
    /// Forgets the pipe's kept login: the step was unauthorized.
    pub(crate) fn forget_account(&self) {
        self.inner.forget_account();
    }

    /// The pipe's notices queued since they were last handed out, for the
    /// step's stream to report.
    pub(crate) fn take_notices(&self) -> Vec<PipeNotice> {
        std::mem::take(&mut lock(&self.inner.notices).0)
    }
}

impl Drop for StepGuard {
    fn drop(&mut self) {
        {
            let mut activity = lock(&self.inner.activity);
            activity.steps = activity.steps.saturating_sub(1);
            activity.last = Instant::now();
        }
        self.inner.notify.notify_one();
    }
}

/// A chat key a running step holds. Dropping it without parking frees the
/// key; the step's thread is released by its own [`LiveThread`].
pub(crate) struct Busy {
    inner: Arc<PipeInner>,
    key: Option<String>,
}

impl fmt::Debug for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Busy").field("key", &self.key).finish()
    }
}

impl Busy {
    /// Parks `session` under the key, for the chat's next step.
    pub(crate) fn park(mut self, session: Session) {
        if let Some(key) = self.key.take() {
            self.inner.park(&key, session);
        }
    }

    /// Whether `epoch` is still the pipe's connection: a session from an
    /// earlier one is never parked.
    pub(crate) fn current(&self, epoch: u64) -> bool {
        self.inner.epoch.load(Ordering::Relaxed) == epoch
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.inner.pool().unbusy(&key);
            self.inner.notify.notify_one();
        }
    }
}

/// A live thread with the pipe's options: what [`LiveThread::new`] needs.
pub(crate) fn live_thread(
    inner: &PipeInner,
    live: &Live,
    route: quip_codex_pipe::ThreadEvents,
    lease: lease::Lease,
) -> LiveThread {
    LiveThread::new(Arc::clone(&live.connection), route, lease, &inner.options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The gate's refusal of the daemon's version stands until a step may
    /// calibrate again; a version that runs has none.
    #[tokio::test]
    async fn a_refused_version_stands_until_calibration_may_run_again() {
        let state = tempfile::tempdir().unwrap();
        let pipe = CodexPipe::new(state.path().join("codex"), state.path(), "0.0.0");
        assert_eq!(pipe.standing_refusal(), None);
        let version = CodexVersion {
            major: 0,
            minor: 177,
            patch: 3,
            pre: None,
        };
        let refused = |code: &str| ModelError {
            provider_code: Some(code.into()),
            ..ModelError::new(ErrorKind::Refused, "Quip couldn't finish calibrating Codex")
        };
        let set = |verdict, retry| {
            *pipe.inner.gate.try_lock().unwrap() = Some(Gate {
                version: version.clone(),
                verdict,
                recalibrated: false,
                unfinished: 1,
                retry,
            });
        };
        set(
            Err(refused(CALIBRATION_UNFINISHED)),
            Some((Instant::now() + Duration::from_secs(60), false)),
        );
        assert_eq!(
            pipe.standing_refusal(),
            Some((
                CALIBRATION_UNFINISHED.to_owned(),
                "Quip couldn't finish calibrating Codex".to_owned()
            ))
        );
        // Due again: the next step calibrates, so nothing stands.
        set(
            Err(refused(CALIBRATION_UNFINISHED)),
            Some((Instant::now(), false)),
        );
        assert_eq!(pipe.standing_refusal(), None);
        set(Err(refused(CALIBRATION_FAILED)), None);
        assert_eq!(
            pipe.standing_refusal().map(|(code, _)| code).as_deref(),
            Some(CALIBRATION_FAILED)
        );
        set(Ok(GateRun::default()), None);
        assert_eq!(pipe.standing_refusal(), None);
    }

    #[test]
    fn usage_percentages_are_clamped() {
        assert_eq!(percent(Some(42)), Some(42));
        assert_eq!(percent(Some(250)), Some(100));
        assert_eq!(percent(Some(-1)), None);
        assert_eq!(percent(None), None);
    }

    #[test]
    fn calibration_retries_wait_longer_each_time_up_to_an_hour() {
        let minute = Duration::from_secs(60);
        assert_eq!(retry_wait(minute, 1), minute);
        assert_eq!(retry_wait(minute, 2), 2 * minute);
        assert_eq!(retry_wait(minute, 4), 8 * minute);
        assert_eq!(retry_wait(minute, 7), CALIBRATION_RETRY_MAX);
        assert_eq!(retry_wait(minute, u32::MAX), CALIBRATION_RETRY_MAX);
        assert_eq!(retry_wait(Duration::ZERO, 9), Duration::ZERO);
        assert_eq!(wait_text(minute), "60 s");
        assert_eq!(wait_text(2 * minute), "2 min");
        assert_eq!(wait_text(Duration::from_secs(150)), "3 min");
    }
}
