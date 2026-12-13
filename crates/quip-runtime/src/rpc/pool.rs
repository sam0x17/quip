//! The daemon connections of one RPC binding.
//!
//! - The control connection carries the chat's creation or binding, control
//!   commands and a keepalive `Status` whenever it has been idle for
//!   [`RpcTuning::keepalive`], whatever stdout is doing. For an ephemeral
//!   chat it is the anchor: the daemon keeps the chat while a connection
//!   bound to it is open. Its requests are never dropped part way, so a
//!   cancelled control command stops only its own wait.
//! - At most [`RPC_GENERAL_CONNECTIONS`] general connections, opened when a
//!   read needs one and closed after [`RpcTuning::general_idle`] unused, by
//!   the keepalive task, before the daemon's own idle limit closes them.
//!   Cancelling a read drops its request, which closes its connection.
//!
//! Every new connection first sends `Status` and must answer within
//! [`RpcTuning::handshake`]; a daemon at its connection cap leaves the request
//! unanswered, which is reported as `busy`. A connection to an ephemeral chat
//! binds by replaying the exact `OpenEphemeral` that created it, which the
//! daemon answers from the chat's stored receipt, after checking that the
//! daemon is the one that holds the chat. A replay answered with another
//! creation time, or with a journal head behind what the process already
//! saw, created the chat again, as after the anchor was lost, so the binding
//! is lost and chat commands fail with `session_unavailable`; so is a replay
//! the daemon refuses as a conflict. A refusal that may pass, such as `busy`
//! while the daemon prepares a shutdown, fails only the read that opened the
//! connection.

use super::{RpcTuning, daemon_error, incompatible, session_unavailable};
use crate::{Client, RuntimeError, RuntimePaths};
use quip_types::{
    ClientAction, CommandResult, ErrorCode, EventSequence, ServerResult, Session, SessionId,
    TimestampMs,
    rpc::{RPC_GENERAL_CONNECTIONS, RpcError, RpcErrorCode},
};
use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::Instant,
};

/// Opens a connection and checks the daemon with `Status`. Returns the
/// connection and the daemon's process ID.
pub(crate) async fn handshake(
    paths: &RuntimePaths,
    limit: Duration,
) -> Result<(Client, u32), RpcError> {
    let attempt = async {
        let mut client = Client::connect(paths).await?;
        let status = client.request(ClientAction::Status).await?;
        Ok::<_, RuntimeError>((client, status))
    };
    match tokio::time::timeout(limit, attempt).await {
        Err(_) => Err(RpcError::new(
            RpcErrorCode::Busy,
            format!(
                "the quip daemon did not answer within {}; it may be at its 64-connection limit",
                seconds(limit)
            ),
        )),
        Ok(Err(error)) => Err(daemon_error(error)),
        Ok(Ok((client, ServerResult::Status { daemon_pid, .. }))) => Ok((client, daemon_pid)),
        Ok(Ok(_)) => Err(incompatible()),
    }
}

fn seconds(duration: Duration) -> String {
    if duration.subsec_millis() == 0 {
        format!("{} s", duration.as_secs())
    } else {
        format!("{} ms", duration.as_millis())
    }
}

/// How more connections bind to an ephemeral chat.
struct Replay {
    /// The `OpenEphemeral` that created the chat. It holds the creating
    /// environment, so it is never logged.
    open: ClientAction,
    /// When the chat was created. The daemon answers a replay from the
    /// chat's stored receipt, which has this time; a chat the replay creates
    /// again has the time of the replay.
    created_at: TimestampMs,
}

/// The chat a pool's connections reach.
pub(crate) struct Binding {
    pub session_id: SessionId,
    /// Which binding of the process this is: 0 for the chat it started
    /// with, and one more for each chat it binds after.
    pub generation: u64,
    /// `None` for a saved chat, which requests name explicitly.
    replay: Option<Replay>,
    /// The daemon that holds an ephemeral chat. Another daemon would create
    /// a fresh chat on replay.
    pub daemon_pid: u32,
    cursor: AtomicU64,
    lost: AtomicBool,
}

impl Binding {
    pub fn saved(session_id: SessionId, daemon_pid: u32, cursor: EventSequence) -> Self {
        Self::new(session_id, None, daemon_pid, cursor)
    }

    /// An ephemeral chat, `created` by `open`.
    pub fn ephemeral(
        created: &Session,
        open: ClientAction,
        daemon_pid: u32,
        cursor: EventSequence,
    ) -> Self {
        debug_assert!(matches!(open, ClientAction::OpenEphemeral { .. }));
        let replay = Replay {
            open,
            created_at: created.created_at,
        };
        Self::new(created.id, Some(replay), daemon_pid, cursor)
    }

    fn new(
        session_id: SessionId,
        replay: Option<Replay>,
        daemon_pid: u32,
        cursor: EventSequence,
    ) -> Self {
        Self {
            session_id,
            generation: 0,
            replay,
            daemon_pid,
            cursor: AtomicU64::new(cursor),
            lost: AtomicBool::new(false),
        }
    }

    /// The binding as the process's `generation`th.
    pub fn at_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    pub fn ephemeral_chat(&self) -> bool {
        self.replay.is_some()
    }

    /// The chat's journal head the process has seen.
    pub fn cursor(&self) -> EventSequence {
        self.cursor.load(Ordering::Acquire)
    }

    /// Records that the process has seen the chat's journal up to `cursor`.
    pub fn advance(&self, cursor: EventSequence) {
        self.cursor.fetch_max(cursor, Ordering::AcqRel);
    }

    /// Fails with `session_unavailable` once the bound ephemeral chat is gone.
    pub fn check(&self) -> Result<(), RpcError> {
        if self.lost.load(Ordering::Acquire) {
            Err(session_unavailable())
        } else {
            Ok(())
        }
    }

    fn lose(&self) -> RpcError {
        self.lost.store(true, Ordering::Release);
        session_unavailable()
    }
}

pub(crate) struct Pool {
    pub paths: RuntimePaths,
    tuning: RpcTuning,
    pub binding: Binding,
    control: Arc<tokio::sync::Mutex<Option<Client>>>,
    control_used: Mutex<Instant>,
    idle: Mutex<Vec<(Client, Instant)>>,
    /// Wakes the keepalive task when a general connection becomes idle.
    returned: Arc<Notify>,
    general: Arc<Semaphore>,
    opened: AtomicU64,
}

impl Pool {
    /// A pool whose control connection, already bound, is `control`.
    pub fn new(
        paths: RuntimePaths,
        tuning: RpcTuning,
        binding: Binding,
        control: Client,
    ) -> Arc<Self> {
        Arc::new(Self {
            paths,
            tuning,
            binding,
            control: Arc::new(tokio::sync::Mutex::new(Some(control))),
            control_used: Mutex::new(Instant::now()),
            idle: Mutex::new(Vec::new()),
            returned: Arc::default(),
            general: Arc::new(Semaphore::new(RPC_GENERAL_CONNECTIONS)),
            opened: AtomicU64::new(0),
        })
    }

    /// Sends a request on the control connection, opening it again if it
    /// broke. A request the daemon closed the connection on before answering
    /// is sent once more on a new connection, as journaled commands carry
    /// their own IDs. A conditional retry pause is sent only once, since a
    /// second attempt could find a new backoff. The request runs in its own
    /// task: dropping the returned
    /// future stops the wait, never the request.
    pub async fn control(self: &Arc<Self>, action: ClientAction) -> Result<ServerResult, RpcError> {
        let pool = self.clone();
        tokio::spawn(async move {
            let mut control = pool.control.lock().await;
            let mut fresh = false;
            loop {
                if control.is_none() {
                    *control = Some(pool.open().await?);
                    fresh = true;
                }
                // A failed replay deliberately leaves an unbound connection
                // for ping and keepalive. Never submit chat work on it.
                if !matches!(action, ClientAction::Status) {
                    pool.binding.check()?;
                }
                let result = control
                    .as_mut()
                    .expect("opened above")
                    .request(action.clone())
                    .await;
                *pool.control_used.lock().expect("control clock lock") = Instant::now();
                let error = match result {
                    Ok(result) => return Ok(result),
                    Err(RuntimeError::Remote(error)) => return Err(error.into()),
                    Err(error) => daemon_error(error),
                };
                *control = None;
                if fresh
                    || error.code != RpcErrorCode::DaemonUnavailable
                    || matches!(action, ClientAction::CancelScheduledRetry { .. })
                {
                    return Err(error);
                }
            }
        })
        .await
        .map_err(|_| RpcError::new(RpcErrorCode::Internal, "a control request stopped"))?
    }

    /// Sends `Status` on the control connection whenever it has been idle for
    /// the keepalive time, and closes general connections unused for
    /// [`RpcTuning::general_idle`], until the pool is dropped. Stdout plays no
    /// part.
    pub fn keep_alive(self: &Arc<Self>) -> JoinHandle<()> {
        let pool: Weak<Self> = Arc::downgrade(self);
        let returned = self.returned.clone();
        tokio::spawn(async move {
            loop {
                let due = {
                    let Some(pool) = pool.upgrade() else { return };
                    let used = *pool.control_used.lock().expect("control clock lock");
                    let keepalive = used + pool.tuning.keepalive;
                    pool.close_idle()
                        .map_or(keepalive, |close| close.min(keepalive))
                };
                tokio::select! {
                    () = tokio::time::sleep_until(due) => {}
                    // A connection just became idle; work out when it closes.
                    () = returned.notified() => continue,
                }
                let Some(pool) = pool.upgrade() else { return };
                pool.close_idle();
                let used = *pool.control_used.lock().expect("control clock lock");
                if used.elapsed() >= pool.tuning.keepalive {
                    // A failed keepalive leaves the connection to be opened
                    // again by the next one.
                    let _ = pool.control(ClientAction::Status).await;
                }
            }
        })
    }

    /// Closes the general connections unused for the idle time. Returns when
    /// the next of the others is due to close.
    fn close_idle(&self) -> Option<Instant> {
        let mut idle = self.idle.lock().expect("idle connection lock");
        idle.retain(|(_, since)| since.elapsed() < self.tuning.general_idle);
        idle.iter()
            .map(|(_, since)| *since + self.tuning.general_idle)
            .min()
    }

    /// A general connection for a read of the bound chat, reused while it
    /// has been idle less than the idle time, else opened and bound. Waits
    /// while all are in use. Fails with `session_unavailable` once the bound
    /// ephemeral chat is gone.
    pub async fn general(self: &Arc<Self>) -> Result<Lease, RpcError> {
        self.binding.check()?;
        let lease = self.lease().await?;
        // Opening may have found the chat gone.
        self.binding.check()?;
        Ok(lease)
    }

    /// A general connection for a read that names no chat, which works
    /// after the bound chat is gone.
    pub async fn general_without_chat(self: &Arc<Self>) -> Result<Lease, RpcError> {
        self.lease().await
    }

    async fn lease(self: &Arc<Self>) -> Result<Lease, RpcError> {
        let permit = self
            .general
            .clone()
            .acquire_owned()
            .await
            .expect("the general connection semaphore is never closed");
        self.close_idle();
        let idle = self.idle.lock().expect("idle connection lock").pop();
        let (client, reused) = match idle {
            Some((client, _)) => (client, true),
            None => (self.open().await?, false),
        };
        Ok(Lease {
            pool: self.clone(),
            client: Some(client),
            _permit: permit,
            broken: false,
            reused,
            answered: false,
            dedicated: false,
        })
    }

    /// A general connection of its own for a transfer, whose staged bytes
    /// the daemon keeps per connection: newly opened, and closed when the
    /// lease is dropped, so a stopped transfer leaves nothing staged behind.
    pub async fn dedicated(self: &Arc<Self>) -> Result<Lease, RpcError> {
        self.binding.check()?;
        let permit = self
            .general
            .clone()
            .acquire_owned()
            .await
            .expect("the general connection semaphore is never closed");
        let client = self.open().await?;
        self.binding.check()?;
        Ok(Lease {
            pool: self.clone(),
            client: Some(client),
            _permit: permit,
            broken: true,
            reused: false,
            answered: false,
            dedicated: true,
        })
    }

    /// General connections opened so far.
    #[cfg(test)]
    pub fn opened(&self) -> u64 {
        self.opened.load(Ordering::Relaxed)
    }

    /// The event stream's connection, opened and bound, and the process ID
    /// of the daemon it reaches. Fails with `session_unavailable` once the
    /// bound ephemeral chat is gone, as when it went with its daemon.
    pub async fn event_connection(&self) -> Result<(Client, u32), RpcError> {
        self.binding.check()?;
        let opened = self.connect().await?;
        self.binding.check()?;
        Ok(opened)
    }

    /// A new connection, bound to an ephemeral chat by replay. Once the chat
    /// is gone, the connection stays unbound, for control commands that name
    /// no chat; [`Pool::general`] then fails with `session_unavailable`.
    async fn open(&self) -> Result<Client, RpcError> {
        let (client, _) = self.connect().await?;
        self.opened.fetch_add(1, Ordering::Relaxed);
        Ok(client)
    }

    async fn connect(&self) -> Result<(Client, u32), RpcError> {
        let opening = async {
            let (mut client, pid) = handshake(&self.paths, self.tuning.handshake).await?;
            match self.bind(&mut client, pid).await {
                Ok(()) => Ok((client, pid)),
                // Closing the connection releases a chat the replay created
                // again.
                Err(error) if error.code == RpcErrorCode::SessionUnavailable => {
                    drop(client);
                    Ok(handshake(&self.paths, self.tuning.handshake).await?)
                }
                Err(error) => Err(error),
            }
        };
        tokio::time::timeout(self.tuning.request, opening)
            .await
            .map_err(|_| daemon_timeout())?
    }

    async fn bind(&self, client: &mut Client, pid: u32) -> Result<(), RpcError> {
        // A lost binding leaves later connections unbound, for control
        // commands that name no chat.
        let Some(replay) = &self.binding.replay else {
            return Ok(());
        };
        if self.binding.check().is_err() {
            return Ok(());
        }
        if pid != self.binding.daemon_pid {
            return Err(self.binding.lose());
        }
        let session_id = self.binding.session_id;
        match client.request(replay.open.clone()).await {
            Ok(ServerResult::Command(outcome))
                if matches!(
                    &outcome.result,
                    CommandResult::Session(session)
                        if session.id == session_id && session.created_at == replay.created_at
                ) => {}
            // A chat created again, an answer for another chat, or a refusal
            // of the replay itself, as when another chat took the ID, means
            // the replay can never bind. Dropping this connection releases a
            // chat it created.
            Ok(_) => return Err(self.binding.lose()),
            Err(RuntimeError::Remote(error))
                if matches!(error.code, ErrorCode::Conflict | ErrorCode::InvalidRequest) =>
            {
                return Err(self.binding.lose());
            }
            // Anything else may pass, as `busy` while the daemon prepares a
            // shutdown it may still refuse, so the binding stays.
            Err(error) => return Err(daemon_error(error)),
        }
        let heads = ClientAction::WaitEvents {
            session_id,
            after: 0,
            limit: 0,
            preview: None,
            wait_ms: 0,
        };
        match client.request(heads).await.map_err(daemon_error)? {
            ServerResult::EventWait(wait) if wait.session_head >= self.binding.cursor() => Ok(()),
            // The replay created the chat again; dropping this connection
            // releases the new one.
            ServerResult::EventWait(_) => Err(self.binding.lose()),
            _ => Err(incompatible()),
        }
    }
}

fn daemon_timeout() -> RpcError {
    RpcError::new(
        RpcErrorCode::DaemonTimeout,
        "the quip daemon did not answer in time",
    )
}

/// A general connection in use. Dropped after a complete answer, it goes
/// back to the pool; dropped part way through a request, it is closed.
pub(crate) struct Lease {
    pool: Arc<Pool>,
    client: Option<Client>,
    _permit: OwnedSemaphorePermit,
    broken: bool,
    reused: bool,
    answered: bool,
    /// Closed when dropped, never reused.
    dedicated: bool,
}

impl Lease {
    /// The connection of a [`Pool::dedicated`] lease, for a transfer.
    pub fn client(&mut self) -> &mut Client {
        debug_assert!(self.dedicated);
        self.client.as_mut().expect("a lease holds its connection")
    }

    /// Sends one read. The first read on a reused connection the daemon has
    /// since closed is sent once more on a new connection.
    pub async fn request(&mut self, action: ClientAction) -> Result<ServerResult, RpcError> {
        loop {
            let client = self.client.as_mut().expect("a lease holds its connection");
            self.broken = true;
            let dedicated = self.dedicated;
            let result =
                tokio::time::timeout(self.pool.tuning.request, client.request(action.clone()))
                    .await;
            let error = match result {
                Err(_) => return Err(daemon_timeout()),
                Ok(Ok(result)) => {
                    self.broken = dedicated;
                    self.answered = true;
                    return Ok(result);
                }
                Ok(Err(RuntimeError::Remote(error))) => {
                    self.broken = dedicated;
                    self.answered = true;
                    return Err(error.into());
                }
                Ok(Err(error)) => daemon_error(error),
            };
            if !self.reused || self.answered || error.code != RpcErrorCode::DaemonUnavailable {
                return Err(error);
            }
            self.client = Some(self.pool.open().await?);
            self.reused = false;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.broken
            && let Some(client) = self.client.take()
        {
            self.pool
                .idle
                .lock()
                .expect("idle connection lock")
                .push((client, Instant::now()));
            self.pool.returned.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::test_daemon::{Fixture, fixture, session};
    use quip_types::{BranchId, Command, CommandRequest, InlineEnvironment};

    fn tuning() -> RpcTuning {
        RpcTuning {
            handshake: Duration::from_millis(200),
            request: Duration::from_secs(5),
            keepalive: Duration::from_millis(100),
            general_idle: Duration::from_millis(300),
            ..RpcTuning::default()
        }
    }

    async fn saved_pool(fixture: &Fixture) -> Arc<Pool> {
        let (control, pid) = handshake(&fixture.paths, Duration::from_secs(5))
            .await
            .unwrap();
        Pool::new(
            fixture.paths.clone(),
            tuning(),
            Binding::saved(SessionId::new(), pid, 0),
            control,
        )
    }

    fn open_ephemeral(id: SessionId) -> ClientAction {
        ClientAction::OpenEphemeral {
            request: Box::new(CommandRequest::new(Command::CreateSession {
                id,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: "/".into(),
                name: String::new(),
                environment: None,
                tools: None,
            })),
            environment: InlineEnvironment(String::new()),
        }
    }

    #[tokio::test]
    async fn a_daemon_that_never_answers_its_handshake_is_reported_busy() {
        let fixture = fixture();
        fixture.daemon.silent.store(true, Ordering::SeqCst);
        let error = handshake(&fixture.paths, Duration::from_millis(100))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, RpcErrorCode::Busy);
        assert_eq!(
            error.message,
            "the quip daemon did not answer within 100 ms; it may be at its 64-connection limit"
        );
    }

    #[tokio::test]
    async fn no_daemon_is_reported_unavailable() {
        let root = tempfile::Builder::new()
            .prefix("quip-pool-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let error = handshake(&paths, Duration::from_secs(1))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, RpcErrorCode::DaemonUnavailable);
        assert!(error.code.retryable());
    }

    #[tokio::test]
    async fn general_connections_open_when_needed_are_reused_and_close_when_idle() {
        let fixture = fixture();
        let pool = saved_pool(&fixture).await;
        assert_eq!(pool.opened(), 0, "no general connection before a read");
        let first = pool.general().await.unwrap();
        let second = pool.general().await.unwrap();
        assert_eq!(pool.opened(), 2);
        // A third waits for one of the two.
        let third = tokio::time::timeout(Duration::from_millis(50), pool.general());
        assert!(third.await.is_err());
        drop(first);
        let reused = pool.general().await.unwrap();
        assert_eq!(pool.opened(), 2, "an idle connection is reused");
        drop((second, reused));
        tokio::time::sleep(tuning().general_idle + Duration::from_millis(50)).await;
        drop(pool.general().await.unwrap());
        assert_eq!(
            pool.opened(),
            3,
            "idle connections close after the idle time"
        );
    }

    #[tokio::test]
    async fn a_lease_dropped_part_way_through_a_request_is_not_reused() {
        let fixture = fixture();
        let pool = saved_pool(&fixture).await;
        let mut lease = pool.general().await.unwrap();
        fixture.daemon.silent.store(true, Ordering::SeqCst);
        let request = tokio::time::timeout(
            Duration::from_millis(50),
            lease.request(ClientAction::Status),
        );
        assert!(request.await.is_err());
        drop(lease);
        fixture.daemon.silent.store(false, Ordering::SeqCst);
        drop(pool.general().await.unwrap());
        assert_eq!(pool.opened(), 2);
    }

    #[tokio::test]
    async fn a_dedicated_connection_is_new_and_closes_when_its_lease_ends() {
        let fixture = fixture();
        let pool = saved_pool(&fixture).await;
        drop(pool.general().await.unwrap());
        assert_eq!(pool.opened(), 1);
        let mut dedicated = pool.dedicated().await.unwrap();
        assert_eq!(pool.opened(), 2, "an idle connection is not taken");
        assert!(matches!(
            dedicated.request(ClientAction::Status).await.unwrap(),
            ServerResult::Status { .. }
        ));
        // It holds one of the two general places while it lasts.
        let other = pool.general().await.unwrap();
        let third = tokio::time::timeout(Duration::from_millis(50), pool.general());
        assert!(third.await.is_err());
        drop(other);
        drop(dedicated);
        tokio::time::timeout(Duration::from_secs(1), async {
            while fixture.daemon.closed.load(Ordering::SeqCst) < 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the dedicated connection closes");
        drop(pool.general().await.unwrap());
        assert_eq!(pool.opened(), 2, "the shared connection is reused");
    }

    #[tokio::test]
    async fn the_keepalive_pings_an_idle_control_connection_on_its_own_cadence() {
        let fixture = fixture();
        let pool = saved_pool(&fixture).await;
        let before = fixture.daemon.statuses.load(Ordering::SeqCst);
        let keepalive = pool.keep_alive();
        tokio::time::sleep(Duration::from_millis(550)).await;
        let pings = fixture.daemon.statuses.load(Ordering::SeqCst) - before;
        assert!(
            (3..=6).contains(&pings),
            "{pings} keepalives in 550 ms at 100 ms"
        );
        // Control traffic postpones the next keepalive.
        let before = fixture.daemon.statuses.load(Ordering::SeqCst);
        for _ in 0..5 {
            pool.control(ClientAction::Status).await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        // A keepalive can still slip in when the host is slow to schedule.
        let sent = fixture.daemon.statuses.load(Ordering::SeqCst) - before;
        assert!((5..=6).contains(&sent), "{sent} statuses for 5 requests");
        drop(pool);
        tokio::time::timeout(Duration::from_secs(1), keepalive)
            .await
            .expect("the keepalive ends with its pool")
            .unwrap();
    }

    #[tokio::test]
    async fn ephemeral_connections_bind_by_replay_on_the_daemon_that_holds_the_chat() {
        let fixture = fixture();
        fixture.daemon.head.store(5, Ordering::SeqCst);
        let id = SessionId::new();
        let (control, pid) = handshake(&fixture.paths, Duration::from_secs(5))
            .await
            .unwrap();
        let pool = Pool::new(
            fixture.paths.clone(),
            tuning(),
            Binding::ephemeral(&session(id, 0), open_ephemeral(id), pid, 5),
            control,
        );
        drop(pool.general().await.unwrap());
        // A chat created again starts a new journal, behind the cursor.
        fixture.daemon.head.store(2, Ordering::SeqCst);
        tokio::time::sleep(tuning().general_idle + Duration::from_millis(50)).await;
        let lost = pool.general().await.err().unwrap();
        assert_eq!(lost.code, RpcErrorCode::SessionUnavailable);
        assert_eq!(
            pool.general().await.err().unwrap().code,
            RpcErrorCode::SessionUnavailable
        );
        // Control commands still reach the daemon, unbound.
        assert!(matches!(
            pool.control(ClientAction::Status).await.unwrap(),
            ServerResult::Status { .. }
        ));

        // Another daemon would create a fresh chat on replay.
        let fixture = self::fixture();
        fixture.daemon.pid.store(78, Ordering::SeqCst);
        let (control, _) = handshake(&fixture.paths, Duration::from_secs(5))
            .await
            .unwrap();
        let pool = Pool::new(
            fixture.paths.clone(),
            tuning(),
            Binding::ephemeral(&session(id, 0), open_ephemeral(id), 77, 0),
            control,
        );
        assert_eq!(
            pool.general().await.err().unwrap().code,
            RpcErrorCode::SessionUnavailable
        );
    }

    #[tokio::test]
    async fn retry_abort_cannot_cross_a_failed_ephemeral_replay() {
        let fixture = fixture();
        let id = SessionId::new();
        let (control, pid) = handshake(&fixture.paths, Duration::from_secs(5))
            .await
            .unwrap();
        let pool = Pool::new(
            fixture.paths.clone(),
            tuning(),
            Binding::ephemeral(&session(id, 0), open_ephemeral(id), pid, 0),
            control,
        );
        pool.control.lock().await.take();
        fixture.daemon.refuse_replay(ErrorCode::Conflict);
        pool.binding.check().unwrap();
        let result = pool
            .control(ClientAction::CancelScheduledRetry { session_id: id })
            .await;
        assert_eq!(result.unwrap_err().code, RpcErrorCode::SessionUnavailable);
        assert!(matches!(
            pool.control(ClientAction::Status).await.unwrap(),
            ServerResult::Status { .. }
        ));
    }

    #[tokio::test]
    async fn a_replay_refused_while_the_daemon_is_busy_keeps_the_binding() {
        let fixture = fixture();
        let id = SessionId::new();
        let (control, pid) = handshake(&fixture.paths, Duration::from_secs(5))
            .await
            .unwrap();
        let pool = Pool::new(
            fixture.paths.clone(),
            tuning(),
            Binding::ephemeral(&session(id, 0), open_ephemeral(id), pid, 0),
            control,
        );
        // As while a shutdown the daemon then refuses is being prepared.
        fixture.daemon.refuse_replay(ErrorCode::Busy);
        let busy = pool.general().await.err().unwrap();
        assert_eq!(busy.code, RpcErrorCode::Busy);
        assert!(busy.code.retryable());
        fixture.daemon.refuse_replay(ErrorCode::Internal);
        let failed = pool.general().await.err().unwrap();
        assert_eq!(failed.code, RpcErrorCode::Internal);
        // Once the daemon admits work again, the next read binds.
        let held = pool.general().await.unwrap();
        assert!(pool.binding.check().is_ok());

        // A conflict, as when another chat took the ID, cannot pass.
        fixture.daemon.refuse_replay(ErrorCode::Conflict);
        let lost = pool.general().await.err().unwrap();
        assert_eq!(lost.code, RpcErrorCode::SessionUnavailable);
        drop(held);
        assert_eq!(
            pool.general().await.err().unwrap().code,
            RpcErrorCode::SessionUnavailable
        );
    }

    #[tokio::test]
    async fn a_chat_created_again_by_a_replay_is_told_by_its_creation_time() {
        let fixture = fixture();
        fixture.daemon.created_at.store(1_000, Ordering::SeqCst);
        let id = SessionId::new();
        let (control, pid) = handshake(&fixture.paths, Duration::from_secs(5))
            .await
            .unwrap();
        let pool = Pool::new(
            fixture.paths.clone(),
            tuning(),
            Binding::ephemeral(&session(id, 1_000), open_ephemeral(id), pid, 1),
            control,
        );
        fixture.daemon.head.store(1, Ordering::SeqCst);
        drop(pool.general().await.unwrap());
        // The chat is made again with a journal as long as the first, as
        // when nothing but its creation was written.
        fixture.daemon.created_at.store(2_000, Ordering::SeqCst);
        tokio::time::sleep(tuning().general_idle + Duration::from_millis(50)).await;
        assert_eq!(
            pool.general().await.err().unwrap().code,
            RpcErrorCode::SessionUnavailable
        );
    }

    #[tokio::test]
    async fn the_keepalive_task_closes_general_connections_unused_for_the_idle_time() {
        let fixture = fixture();
        let (control, pid) = handshake(&fixture.paths, Duration::from_secs(5))
            .await
            .unwrap();
        // A keepalive due long after the connections' idle time.
        let tuning = RpcTuning {
            keepalive: Duration::from_secs(30),
            general_idle: Duration::from_millis(600),
            ..tuning()
        };
        let pool = Pool::new(
            fixture.paths.clone(),
            tuning,
            Binding::saved(SessionId::new(), pid, 0),
            control,
        );
        let keepalive = pool.keep_alive();
        let first = pool.general().await.unwrap();
        let second = pool.general().await.unwrap();
        drop(first);
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(second);
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert_eq!(
            fixture.daemon.closed.load(Ordering::SeqCst),
            1,
            "the first connection closes after its idle time, without a read"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(fixture.daemon.closed.load(Ordering::SeqCst), 2);
        // The control connection stays open.
        assert!(matches!(
            pool.control(ClientAction::Status).await.unwrap(),
            ServerResult::Status { .. }
        ));
        assert_eq!(fixture.daemon.closed.load(Ordering::SeqCst), 2);
        keepalive.abort();
    }
}
