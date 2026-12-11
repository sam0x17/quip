//! The pipe to one `CODEX_HOME`'s daemon (CP §4.1, §5.4, §13, §14.2): its
//! connection, its session threads, its leases and the sweep.
//!
//! - **Connection.** One per pipe, opened on first use. Each new connection
//!   gets the next epoch; sessions from an earlier one are dropped, and the
//!   sweep runs on the new one before any step uses it. Once no session
//!   lives and no step runs, the connection closes after
//!   [`PipeOptions::connection_idle`].
//! - **Sessions.** At most [`PipeOptions::max_live_threads`] live session
//!   threads; a parked one unused for [`PipeOptions::idle_ttl`] is released.
//!   A background task does both, and stops with the pipe.
//! - **Sweep.** Every lease of this `CODEX_HOME` that no live pipe holds,
//!   the leftovers of a Quip that crashed or of a connection that was lost,
//!   gets `turn/interrupt` when it names a turn, then `thread/unsubscribe`,
//!   then is deleted. "Thread not found" and `notLoaded` count as done: an
//!   interrupted thread with no subscriber unloads by itself.

use super::{
    lease::{self, Leases},
    session::{LiveThread, PipeOptions, Pool, Session, watch},
};
use quip_codex_pipe::{
    ConnectOptions, Connection, Error as PipeError, ThreadId, TurnId,
    socket::{self, TrustedSocket},
};
use std::{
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
    /// Leftovers whose release failed on the connection; their leases stay
    /// for the next sweep.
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
            }),
        }
    }

    pub fn codex_home(&self) -> &Path {
        &self.inner.codex_home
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

    /// Releases the threads Quip left in the daemon (CP §14.2): connects if
    /// needed, which sweeps, and sweeps once more. Doctor's `--release` and
    /// the daemon's start run it.
    pub async fn sweep(&self) -> Result<SweepReport, PipeError> {
        let (live, swept) = self.inner.connection().await?;
        let again = self.inner.sweep_on(&live).await;
        let swept = swept.unwrap_or_default();
        Ok(SweepReport {
            released: swept.released + again.released,
            kept: again.kept,
        })
    }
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
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl PipeInner {
    pub(crate) fn pool(&self) -> MutexGuard<'_, Pool> {
        lock(&self.pool)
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
                match watch(
                    connection,
                    rpc,
                    "turn/interrupt request",
                    connection.turn_interrupt(&thread, &turn),
                )
                .await
                {
                    // Interrupted, or no such thread or turn.
                    Ok(()) | Err(PipeError::Rpc { .. }) => {}
                    Err(_) => {
                        report.kept += 1;
                        continue;
                    }
                }
            }
            match watch(
                connection,
                rpc,
                "thread/unsubscribe request",
                connection.thread_unsubscribe(&thread),
            )
            .await
            {
                Ok(_) | Err(PipeError::Rpc { .. }) => {
                    lease::remove(&leftover.path);
                    report.released += 1;
                }
                Err(_) => report.kept += 1,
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
