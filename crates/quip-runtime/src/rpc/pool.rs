//! The daemon connections of one RPC binding.
//!
//! - The control connection carries the chat's creation or binding, control
//!   commands and a keepalive `Status` whenever it has been idle for
//!   [`RpcTuning::keepalive`], whatever stdout is doing. For an ephemeral
//!   chat it is the anchor: the daemon keeps the chat while a connection
//!   bound to it is open. Its requests are never dropped part way, so a
//!   cancelled control command stops only its own wait.
//! - At most [`RPC_GENERAL_CONNECTIONS`] general connections, opened when a
//!   read needs one and closed after [`RpcTuning::general_idle`] unused.
//!   Cancelling a read drops its request, which closes its connection.
//!
//! Every new connection first sends `Status` and must answer within
//! [`RpcTuning::handshake`]; a daemon at its connection cap leaves the request
//! unanswered, which is reported as `busy`. A connection to an ephemeral chat
//! binds by replaying the exact `OpenEphemeral` that created it, which the
//! daemon answers from the chat's stored receipt, after checking that the
//! daemon is the one that holds the chat. A chat whose journal head is behind
//! what the process already saw was created again, as after the anchor was
//! lost, so the binding is lost and chat commands fail with
//! `session_unavailable`.

use super::{RpcTuning, daemon_error, incompatible, session_unavailable};
use crate::{Client, RuntimeError, RuntimePaths};
use quip_types::{
    ClientAction, CommandResult, EventSequence, ServerResult, SessionId,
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
    sync::{OwnedSemaphorePermit, Semaphore},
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

/// The chat a pool's connections reach.
pub(crate) struct Binding {
    pub session_id: SessionId,
    /// The `OpenEphemeral` that created an ephemeral chat, replayed to bind
    /// more connections. It holds the creating environment, so it is never
    /// logged. `None` for a saved chat, which requests name explicitly.
    open: Option<ClientAction>,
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

    pub fn ephemeral(
        session_id: SessionId,
        open: ClientAction,
        daemon_pid: u32,
        cursor: EventSequence,
    ) -> Self {
        debug_assert!(matches!(open, ClientAction::OpenEphemeral { .. }));
        Self::new(session_id, Some(open), daemon_pid, cursor)
    }

    fn new(
        session_id: SessionId,
        open: Option<ClientAction>,
        daemon_pid: u32,
        cursor: EventSequence,
    ) -> Self {
        Self {
            session_id,
            open,
            daemon_pid,
            cursor: AtomicU64::new(cursor),
            lost: AtomicBool::new(false),
        }
    }

    pub fn ephemeral_chat(&self) -> bool {
        self.open.is_some()
    }

    /// The chat's journal head the process has seen.
    pub fn cursor(&self) -> EventSequence {
        self.cursor.load(Ordering::Acquire)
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
    paths: RuntimePaths,
    tuning: RpcTuning,
    pub binding: Binding,
    control: Arc<tokio::sync::Mutex<Option<Client>>>,
    control_used: Mutex<Instant>,
    idle: Mutex<Vec<(Client, Instant)>>,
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
            general: Arc::new(Semaphore::new(RPC_GENERAL_CONNECTIONS)),
            opened: AtomicU64::new(0),
        })
    }

    /// Sends a request on the control connection, opening it again if it
    /// broke. A request the daemon closed the connection on before answering
    /// is sent once more on a new connection, as journaled commands carry
    /// their own IDs. The request runs in its own task: dropping the returned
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
                if fresh || error.code != RpcErrorCode::DaemonUnavailable {
                    return Err(error);
                }
            }
        })
        .await
        .map_err(|_| RpcError::new(RpcErrorCode::Internal, "a control request stopped"))?
    }

    /// Sends `Status` on the control connection whenever it has been idle for
    /// the keepalive time, until the pool is dropped. Stdout plays no part.
    pub fn keep_alive(self: &Arc<Self>) -> JoinHandle<()> {
        let pool: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let due = {
                    let Some(pool) = pool.upgrade() else { return };
                    let used = *pool.control_used.lock().expect("control clock lock");
                    used + pool.tuning.keepalive
                };
                tokio::time::sleep_until(due).await;
                let Some(pool) = pool.upgrade() else { return };
                let used = *pool.control_used.lock().expect("control clock lock");
                if used.elapsed() >= pool.tuning.keepalive {
                    // A failed keepalive leaves the connection to be opened
                    // again by the next one.
                    let _ = pool.control(ClientAction::Status).await;
                }
            }
        })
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
        let idle = {
            let mut idle = self.idle.lock().expect("idle connection lock");
            idle.retain(|(_, since)| since.elapsed() < self.tuning.general_idle);
            idle.pop()
        };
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
        })
    }

    /// General connections opened so far.
    #[cfg(test)]
    pub fn opened(&self) -> u64 {
        self.opened.load(Ordering::Relaxed)
    }

    /// A new connection, bound to an ephemeral chat by replay. Once the chat
    /// is gone, the connection stays unbound, for control commands that name
    /// no chat; [`Pool::general`] then fails with `session_unavailable`.
    async fn open(&self) -> Result<Client, RpcError> {
        let opening = async {
            let (mut client, pid) = handshake(&self.paths, self.tuning.handshake).await?;
            match self.bind(&mut client, pid).await {
                Ok(()) => Ok(client),
                // Closing the connection releases a chat the replay created
                // again.
                Err(error) if error.code == RpcErrorCode::SessionUnavailable => {
                    drop(client);
                    Ok(handshake(&self.paths, self.tuning.handshake).await?.0)
                }
                Err(error) => Err(error),
            }
        };
        let client = tokio::time::timeout(self.tuning.request, opening)
            .await
            .map_err(|_| daemon_timeout())??;
        self.opened.fetch_add(1, Ordering::Relaxed);
        Ok(client)
    }

    async fn bind(&self, client: &mut Client, pid: u32) -> Result<(), RpcError> {
        // A lost binding leaves later connections unbound, for control
        // commands that name no chat.
        let Some(open) = &self.binding.open else {
            return Ok(());
        };
        if self.binding.check().is_err() {
            return Ok(());
        }
        if pid != self.binding.daemon_pid {
            return Err(self.binding.lose());
        }
        let session_id = self.binding.session_id;
        match client.request(open.clone()).await {
            Ok(ServerResult::Command(outcome)) if matches!(&outcome.result, CommandResult::Session(session) if session.id == session_id) =>
                {}
            Ok(_) | Err(RuntimeError::Remote(_)) => return Err(self.binding.lose()),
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
}

impl Lease {
    /// Sends one read. The first read on a reused connection the daemon has
    /// since closed is sent once more on a new connection.
    pub async fn request(&mut self, action: ClientAction) -> Result<ServerResult, RpcError> {
        loop {
            let client = self.client.as_mut().expect("a lease holds its connection");
            self.broken = true;
            let result =
                tokio::time::timeout(self.pool.tuning.request, client.request(action.clone()))
                    .await;
            let error = match result {
                Err(_) => return Err(daemon_timeout()),
                Ok(Ok(result)) => {
                    self.broken = false;
                    self.answered = true;
                    return Ok(result);
                }
                Ok(Err(RuntimeError::Remote(error))) => {
                    self.broken = false;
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing;
    use quip_types::{
        BranchId, ClientRequest, Command, CommandOutcome, CommandRequest, ErrorCode, EventWait,
        InlineEnvironment, PROTOCOL_VERSION, ProtocolError, ServerResponse, Session,
    };
    use std::sync::atomic::AtomicUsize;
    use tokio::{io::BufReader, net::UnixListener};

    /// A daemon that answers `Status` and the binding requests, counting
    /// connections and requests. `silent` connections are accepted and
    /// never answered, as at the daemon's connection cap.
    #[derive(Clone, Default)]
    struct FakeDaemon {
        connections: Arc<AtomicUsize>,
        statuses: Arc<AtomicUsize>,
        silent: Arc<AtomicBool>,
        head: Arc<AtomicU64>,
        pid: Arc<AtomicU64>,
    }

    fn session(id: SessionId) -> Session {
        Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: "/".into(),
            name: String::new(),
            environment: None,
            active_branch: BranchId::new(),
            metadata_revision: 0,
            created_at: 0,
            updated_at: 0,
            archived: false,
        }
    }

    impl FakeDaemon {
        fn start(&self, paths: &RuntimePaths) {
            std::fs::create_dir_all(&paths.state).unwrap();
            let listener = UnixListener::bind(paths.socket()).unwrap();
            let daemon = self.clone();
            tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    daemon.connections.fetch_add(1, Ordering::SeqCst);
                    let daemon = daemon.clone();
                    tokio::spawn(async move {
                        let mut stream = BufReader::new(stream);
                        while let Ok(Some(frame)) = framing::read_frame(&mut stream).await {
                            if daemon.silent.load(Ordering::SeqCst) {
                                std::future::pending::<()>().await;
                            }
                            let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
                            let result = match request.action {
                                ClientAction::Status => {
                                    daemon.statuses.fetch_add(1, Ordering::SeqCst);
                                    Ok(ServerResult::Status {
                                        journal_version: 1,
                                        last_event: 0,
                                        daemon_pid: daemon.pid.load(Ordering::SeqCst) as u32,
                                    })
                                }
                                ClientAction::OpenEphemeral { request, .. } => {
                                    let Command::CreateSession { id, .. } = request.command else {
                                        panic!("expected a creation");
                                    };
                                    Ok(ServerResult::Command(Box::new(CommandOutcome {
                                        command_id: request.id,
                                        first_event: 1,
                                        last_event: 1,
                                        result: CommandResult::Session(session(id)),
                                    })))
                                }
                                ClientAction::WaitEvents { .. } => {
                                    Ok(ServerResult::EventWait(Box::new(EventWait {
                                        events: Vec::new(),
                                        head: 9,
                                        session_head: daemon.head.load(Ordering::SeqCst),
                                        preview: None,
                                        timed_out: false,
                                    })))
                                }
                                _ => Err(ProtocolError {
                                    code: ErrorCode::NotFound,
                                    message: "nothing here".into(),
                                }),
                            };
                            let response = ServerResponse {
                                version: PROTOCOL_VERSION,
                                request_id: request.request_id,
                                result,
                            };
                            framing::write_frame(stream.get_mut(), &response)
                                .await
                                .unwrap();
                        }
                    });
                }
            });
        }
    }

    fn tuning() -> RpcTuning {
        RpcTuning {
            handshake: Duration::from_millis(200),
            request: Duration::from_secs(5),
            keepalive: Duration::from_millis(100),
            general_idle: Duration::from_millis(300),
            ..RpcTuning::default()
        }
    }

    struct Fixture {
        _root: tempfile::TempDir,
        paths: RuntimePaths,
        daemon: FakeDaemon,
    }

    fn fixture() -> Fixture {
        let root = tempfile::Builder::new()
            .prefix("quip-pool-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let daemon = FakeDaemon::default();
        daemon.pid.store(77, Ordering::SeqCst);
        daemon.start(&paths);
        Fixture {
            _root: root,
            paths,
            daemon,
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
            Binding::ephemeral(id, open_ephemeral(id), pid, 5),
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
            Binding::ephemeral(id, open_ephemeral(id), 77, 0),
            control,
        );
        assert_eq!(
            pool.general().await.err().unwrap().code,
            RpcErrorCode::SessionUnavailable
        );
    }
}
