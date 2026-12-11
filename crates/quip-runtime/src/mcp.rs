//! Daemon-owned sessions with the MCP servers in global settings.
//!
//! Each root chat gets at most one session per enabled server. A turn opens
//! it when it collects tool definitions, and the `/mcp` manager can connect,
//! reconnect or close it. Each server has its own slot in the chat, whose
//! lock covers that server's discovery and calls only, so a slow server
//! never delays another. A connect the manager starts runs outside every
//! lock: a turn waits at most the discovery timeout for it and otherwise
//! skips the server for that request. A session closes when its settings
//! change or it is disabled, when its connection has ended or it has been
//! idle for the idle timeout while no turn holds the chat, or when the
//! daemon stops. A client that keeps the chat open marks its sessions used.
//! A chat's status for a server lives while a turn holds the chat or the
//! server's slot exists, and for the idle timeout after it was last
//! observed, which such a client also refreshes. A failed connect stays in
//! it until a successful connect, a settings change, a reconnect or
//! applying the saved enabled flag clears it.

pub(crate) mod view;

use crate::{
    Result, RuntimeError, SettingsError, SettingsStore,
    browser::Browsers,
    settings::{AgentsRead, McpServerSettings},
};
use quip_agent::executor::{Cause, ExternalToolFuture, ExternalTools, permission_refusal};
use quip_tools::{
    ToolError, ToolResult,
    native::{
        Cancellation, ToolContext,
        mcp::{McpEndpoint, McpError, McpSession},
    },
};
use quip_types::{
    AgentCapability, AgentPermissions, MAX_MCP_VIEW_TOOLS, McpConnectionState, McpServerRef,
    McpServerScope, McpServerStatus, McpServerView, McpSessionAction, McpSessionView, McpToolView,
    ResourceSource, RunLease, SessionId, ToolDefinition,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc, Mutex as SyncMutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a connect started from the `/mcp` manager may take.
pub(crate) const PANEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OPEN_SERVERS: usize = 64;
const MAX_TRACKED_CHATS: usize = 128;
const NOT_ADVERTISED: &str = "MCP tool was not advertised for this run.";
const CONNECTION_LIMIT: &str = "MCP server connection limit reached";
const DISCOVERY_TIMED_OUT: &str = "MCP tool discovery timed out";

type ServerSettings = BTreeMap<String, McpServerSettings>;

/// Chats that have used an enabled server or that a client connected,
/// shared with their turns' adapters. A chat with nothing enabled has no
/// entry, so the daemon's reap tick stays off.
type Chats = Arc<SyncMutex<HashMap<SessionId, Arc<Chat>>>>;

/// The time source for idle and retention checks. Tests drive a fake one.
#[derive(Clone)]
pub(crate) struct Clock(Arc<dyn Fn() -> Instant + Send + Sync>);

impl Clock {
    fn system() -> Self {
        Self(Arc::new(Instant::now))
    }

    fn now(&self) -> Instant {
        (self.0)()
    }
}

/// What `/reload` did with a chat's MCP connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChatReload {
    /// The chat's sessions are closing; its next use connects again.
    Restarted,
    /// A turn holds the chat, so its sessions stay.
    TurnRunning,
}

/// What a chat may do with its MCP servers, as the supervisor found it.
pub(crate) enum Access {
    /// An unrestricted root chat, with the environment its servers inherit.
    Full {
        environment: Vec<(OsString, OsString)>,
        ephemeral: bool,
    },
    /// Every row is unavailable for this reason.
    Restricted(String),
}

pub(crate) struct McpServers {
    settings: SettingsStore,
    settings_path: String,
    agents_from_settings: bool,
    chats: Chats,
    /// Notified when a turn adds a chat, so the daemon starts its reap tick.
    added: Arc<Notify>,
    server_admission: Arc<Semaphore>,
    /// The last attempt number given out. It increases across the daemon,
    /// so a slot created again never repeats one.
    last_attempt: u64,
    clock: Clock,
    idle_timeout: Duration,
    cleanup: Option<JoinHandle<()>>,
    /// Connects and closes that clients started. They are not supervisor
    /// work, so a stop aborts them instead of waiting.
    tasks: JoinSet<()>,
}

#[derive(Default)]
struct Chat {
    /// One slot per server the chat has used.
    slots: SyncMutex<BTreeMap<String, Arc<Slot>>>,
    health: SyncMutex<BTreeMap<String, Health>>,
    /// Turns whose tool adapter holds this chat. Their sessions stay open.
    turns: AtomicUsize,
}

/// One server in one chat. The `open` lock covers that server's discovery
/// and calls only.
struct Slot {
    open: Mutex<Option<ServerSession>>,
    /// What the open session's last discovery advertised. It changes only
    /// under `open` and can be read without it.
    shared: SyncMutex<Advertisement>,
    /// The latest connect a client started for this server, and whether it
    /// or a rediscovery still runs.
    attempt: watch::Sender<Attempt>,
    /// Cancelled once the chat dropped this slot. A connect or rediscovery
    /// still running stops, closes what it opened and records nothing.
    retired: Cancellation,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            open: Mutex::default(),
            shared: SyncMutex::default(),
            attempt: watch::Sender::new(Attempt::default()),
            retired: Cancellation::new(),
        }
    }
}

/// The latest connect or reconnect a client started for a server, and
/// whether work for it still runs. Number 0 means none has started. A
/// rediscovery of the open session's tools runs under the current number,
/// since it is no connect attempt: a reconnect that names the attempt the
/// client last saw stays current.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Attempt {
    id: u64,
    running: bool,
    /// The running work rediscovers an open session's tools. Views do not
    /// show it as connecting, and a turn waits for it through the server's
    /// lock.
    rediscovery: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Connect when the slot has no live session.
    Missing,
    /// Close the slot's session and connect again.
    Replace,
    /// List the open session's tools again after the server changed them.
    Rediscover,
}

#[derive(Default)]
struct Advertisement {
    definitions: Vec<ToolDefinition>,
    /// The run that last received `definitions`.
    lease: Option<RunLease>,
    /// The tools under the names their server gave, for views.
    tools: Vec<McpToolView>,
}

impl Slot {
    fn shared(&self) -> std::sync::MutexGuard<'_, Advertisement> {
        self.shared.lock().expect("MCP advertisement lock")
    }

    /// Forgets a closed session's tools.
    fn clear(&self) {
        *self.shared() = Advertisement::default();
    }

    /// Takes the tools back from the run that last received them.
    fn withdraw(&self) {
        self.shared().lease = None;
    }

    fn advertise(&self, lease: RunLease, definitions: &[ToolDefinition], tools: Vec<McpToolView>) {
        let mut shared = self.shared();
        shared.definitions = definitions.to_vec();
        shared.lease = Some(lease);
        shared.tools = tools;
    }

    /// Records a discovery made outside a turn. The run that received the
    /// earlier tools keeps them only if they are unchanged.
    fn install(&self, definitions: Vec<ToolDefinition>, tools: Vec<McpToolView>) {
        let mut shared = self.shared();
        if shared.definitions != definitions {
            shared.definitions = definitions;
            shared.lease = None;
        }
        shared.tools = tools;
    }

    /// The tools advertised to `lease`, if it was the last run to receive them.
    fn advertised(&self, lease: RunLease) -> Option<Vec<ToolDefinition>> {
        let shared = self.shared();
        (shared.lease == Some(lease)).then(|| shared.definitions.clone())
    }

    /// Whether `lease` was the last run to receive a tool named `name`.
    fn offers(&self, lease: RunLease, name: &str) -> bool {
        let shared = self.shared();
        shared.lease == Some(lease)
            && shared
                .definitions
                .iter()
                .any(|definition| definition.name == name)
    }

    fn retired(&self) -> bool {
        self.retired.is_cancelled()
    }
}

struct ServerSession {
    settings: McpServerSettings,
    endpoint: McpEndpoint,
    session: McpSession,
    last_used: Instant,
    _admission: OwnedSemaphorePermit,
}

/// A chat's last known state of one server, under the settings it was
/// observed with.
struct Health {
    settings: McpServerSettings,
    connected: bool,
    /// The last tool call's error. A successful call or connect clears it.
    error: Option<String>,
    /// Why the last connect or discovery failed. A successful connect, a
    /// settings change, a reconnect or applying the enabled flag clears
    /// it, however long ago it was recorded.
    failure: Option<String>,
    observed: Instant,
}

impl Health {
    fn new(settings: &McpServerSettings, observed: Instant) -> Self {
        Self {
            settings: settings.clone(),
            connected: false,
            error: None,
            failure: None,
            observed,
        }
    }
}

/// What a request learned about a server, besides whether it is connected.
enum Outcome {
    /// Discovery succeeded.
    Connected,
    /// Connecting or discovery failed.
    Failed(String),
    /// A tool call ended, with its error if it failed.
    Called(Option<String>),
    /// Discovery was cancelled, which says nothing about the server.
    Cancelled,
}

impl Chat {
    fn slot(&self, name: &str) -> Arc<Slot> {
        self.slots
            .lock()
            .expect("MCP slots lock")
            .entry(name.to_owned())
            .or_default()
            .clone()
    }

    fn existing_slot(&self, name: &str) -> Option<Arc<Slot>> {
        self.slots
            .lock()
            .expect("MCP slots lock")
            .get(name)
            .cloned()
    }

    fn health(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Health>> {
        self.health.lock().expect("MCP health lock")
    }

    /// Updates the chat's status for a server.
    fn record(
        &self,
        now: Instant,
        ephemeral: bool,
        name: &str,
        settings: &McpServerSettings,
        connected: bool,
        outcome: Outcome,
    ) {
        record(
            &mut self.health(),
            now,
            ephemeral,
            name,
            settings,
            connected,
            outcome,
        );
    }

    fn forget_failure(&self, name: &str) {
        if let Some(status) = self.health().get_mut(name) {
            status.failure = None;
        }
    }

    /// Whether a client's connect should start for this server: it has no
    /// recorded failure, no running attempt and no live session.
    fn may_connect(&self, name: &str, settings: &McpServerSettings) -> bool {
        let failed = self
            .health()
            .get(name)
            .is_some_and(|status| status.settings == *settings && status.failure.is_some());
        if failed {
            return false;
        }
        let Some(slot) = self.existing_slot(name) else {
            return true;
        };
        if slot.attempt.borrow().running {
            return false;
        }
        slot.open.try_lock().is_ok_and(|open| {
            !open
                .as_ref()
                .is_some_and(|entry| entry.settings == *settings && entry.session.is_connected())
        })
    }
}

/// Updates a chat's status for a server. A status recorded under other
/// settings starts over. An ephemeral chat's errors keep no text, since
/// `quip mcp status` shows them to every client.
fn record(
    health: &mut BTreeMap<String, Health>,
    now: Instant,
    ephemeral: bool,
    name: &str,
    settings: &McpServerSettings,
    connected: bool,
    outcome: Outcome,
) {
    let redact = |error: String| {
        if ephemeral {
            "ephemeral tool request failed".to_owned()
        } else {
            error
        }
    };
    let status = health
        .entry(name.to_owned())
        .or_insert_with(|| Health::new(settings, now));
    if status.settings != *settings {
        *status = Health::new(settings, now);
    }
    status.connected = connected;
    status.observed = now;
    match outcome {
        Outcome::Connected => {
            status.error = None;
            status.failure = None;
        }
        Outcome::Failed(error) => status.failure = Some(redact(error)),
        Outcome::Called(error) => status.error = error.map(redact),
        Outcome::Cancelled => {}
    }
}

struct TurnTools {
    ephemeral: bool,
    settings: SettingsStore,
    agents_from_settings: bool,
    chats: Chats,
    session: SessionId,
    /// This chat's entry: the one the chat had when the turn started, or
    /// the one added the first time a definition list finds a server
    /// enabled.
    chat: OnceLock<Arc<Chat>>,
    added: Arc<Notify>,
    lease: RunLease,
    environment: Vec<(OsString, OsString)>,
    server_admission: Arc<Semaphore>,
    clock: Clock,
    /// The client attempt this run already waited for, per server. The run
    /// waits for each attempt once.
    waited: SyncMutex<BTreeMap<String, u64>>,
}

impl Drop for TurnTools {
    fn drop(&mut self) {
        if let Some(chat) = self.chat.get() {
            chat.turns.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl McpServers {
    /// `settings` are the daemon's settings readers, and `settings_path` is
    /// the file a view names as the servers' source. `added` is notified
    /// each time a turn adds a chat to the table.
    pub(crate) fn new(
        settings: SettingsStore,
        settings_path: String,
        agents_from_settings: bool,
        added: Arc<Notify>,
    ) -> Self {
        Self::with_clock(
            settings,
            settings_path,
            agents_from_settings,
            added,
            Clock::system(),
            IDLE_TIMEOUT,
        )
    }

    /// As `new`, with the clock and idle timeout that reaping uses.
    pub(crate) fn with_clock(
        settings: SettingsStore,
        settings_path: String,
        agents_from_settings: bool,
        added: Arc<Notify>,
        clock: Clock,
        idle_timeout: Duration,
    ) -> Self {
        Self {
            settings,
            settings_path,
            agents_from_settings,
            chats: Chats::default(),
            added,
            server_admission: Arc::new(Semaphore::new(MAX_OPEN_SERVERS)),
            last_attempt: 0,
            clock,
            idle_timeout,
            cleanup: None,
            tasks: JoinSet::new(),
        }
    }

    /// A root chat's adapter for one turn. It has no tools while no server is
    /// enabled, and serves one enabled later from the turn's next request.
    pub(crate) fn for_turn(
        &self,
        session: SessionId,
        lease: RunLease,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
    ) -> Arc<dyn ExternalTools> {
        Arc::new(self.turn(session, lease, environment, ephemeral))
    }

    /// The chat's adapter for one run. A chat that has an entry already is
    /// held at once, so its sessions stay open while the turn runs; any
    /// other chat is added when the turn first finds a server enabled.
    fn turn(
        &self,
        session: SessionId,
        lease: RunLease,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
    ) -> TurnTools {
        let chat = OnceLock::new();
        let existing = self.chats().get(&session).cloned();
        if let Some(existing) = existing {
            existing.turns.fetch_add(1, Ordering::AcqRel);
            let _ = chat.set(existing);
        }
        TurnTools {
            ephemeral,
            settings: self.settings.clone(),
            agents_from_settings: self.agents_from_settings,
            chats: self.chats.clone(),
            session,
            chat,
            added: self.added.clone(),
            lease,
            environment: environment.to_vec(),
            server_admission: self.server_admission.clone(),
            clock: self.clock.clone(),
            waited: SyncMutex::default(),
        }
    }

    fn chats(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Arc<Chat>>> {
        self.chats.lock().expect("MCP chats lock")
    }

    /// The chat's entry, added if the table has room.
    fn insert(&mut self, session: SessionId) -> std::result::Result<Arc<Chat>, &'static str> {
        let full = |chats: &HashMap<SessionId, Arc<Chat>>| {
            chats.len() >= MAX_TRACKED_CHATS && !chats.contains_key(&session)
        };
        let before = full(&self.chats());
        if before {
            self.reap();
            let after = full(&self.chats());
            if after {
                return Err(view::TOO_MANY_CHATS);
            }
        }
        Ok(self.chats().entry(session).or_default().clone())
    }

    pub(crate) fn has_chats(&self) -> bool {
        !self.chats().is_empty()
    }

    /// Each server as the file has it now: one that cannot be read is an
    /// error that names its key, though turns keep the servers last read.
    pub(crate) fn status(&self) -> Result<Vec<McpServerStatus>> {
        let settings = self
            .settings
            .read_mcp()
            .map(|mcp| mcp.servers)
            .map_err(settings_error)?;
        let mut statuses = Vec::with_capacity(settings.len());
        for (name, server) in settings {
            let mut status = McpServerStatus {
                name,
                enabled: server.enabled(),
                transport: server.transport(),
                connected_sessions: 0,
                last_error: None,
                source: ResourceSource::Global,
                project_root: None,
            };
            let mut latest = None;
            if status.enabled {
                for chat in self.chats().values() {
                    let health = chat.health();
                    let Some(health) = health.get(&status.name).filter(|x| x.settings == server)
                    else {
                        continue;
                    };
                    status.connected_sessions += u32::from(health.connected);
                    if latest.is_none_or(|last| last < health.observed) {
                        latest = Some(health.observed);
                        status.last_error = health.failure.clone().or_else(|| health.error.clone());
                    }
                }
            }
            statuses.push(status);
        }
        Ok(statuses)
    }

    /// Applies a client's request for one chat and returns the chat's view
    /// afterwards. Only a chat with full access connects, and the view never
    /// waits for a server's lock. `browsers` is the daemon's Lightpanda, if
    /// it started with one.
    pub(crate) fn control(
        &mut self,
        session: SessionId,
        action: &McpSessionAction,
        access: &Access,
        browsers: Option<&mut Browsers>,
    ) -> McpSessionView {
        let mut notices = Vec::new();
        // The servers in force, which turns use: while `[mcp]` cannot be
        // read, those last read, with the reason as a notice.
        if let Err(error) = self.settings.read_mcp() {
            notices.push(view::cut(&format!("config: {error}"), view::MAX_TEXT_BYTES));
        }
        let servers = load_servers(&self.settings).unwrap_or_default();
        // Only a daemon started without Lightpanda reads the executable
        // here, to name the restart it needs.
        let lightpanda = match (&browsers, self.settings.load_cached()) {
            (None, Ok(snapshot)) => snapshot
                .settings
                .lightpanda_executable
                .clone()
                .map(|executable| (executable, snapshot.settings.lightpanda)),
            _ => None,
        };
        let (restriction, unavailable) = match access {
            Access::Restricted(reason) => (Some(reason.clone()), Some(reason.as_str())),
            Access::Full {
                environment,
                ephemeral,
            } => (
                None,
                self.act(session, action, &servers, environment, *ephemeral)
                    .err(),
            ),
        };
        let chat = self.chats().get(&session).cloned();
        let mut rows: Vec<_> = servers
            .iter()
            .map(|(name, settings)| self.row(chat.as_deref(), name, settings, unavailable))
            .collect();
        match browsers {
            Some(browsers) => {
                if matches!(access, Access::Full { .. }) {
                    browsers.act(session, action);
                }
                rows.push(browsers.row(session, &self.settings_path, restriction.as_deref()));
            }
            // Settings name an executable the daemon did not start with.
            None => {
                if let Some((executable, enabled)) = lightpanda {
                    let state = view::derive_state(&view::Observed {
                        enabled,
                        unavailable: Some(
                            restriction
                                .as_deref()
                                .unwrap_or(view::RESTART_FOR_LIGHTPANDA),
                        ),
                        ..view::Observed::default()
                    });
                    rows.push(view::lightpanda(
                        &executable,
                        &self.settings_path,
                        enabled,
                        state,
                    ));
                }
            }
        }
        let mut view = McpSessionView {
            session_id: session,
            settings_path: self.settings_path.clone(),
            notices,
            restriction,
            servers: rows,
        };
        view::fit(&mut view);
        view
    }

    /// Starts what the request asks for. Fails only when the chat table is
    /// full.
    fn act(
        &mut self,
        session: SessionId,
        action: &McpSessionAction,
        servers: &ServerSettings,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
    ) -> std::result::Result<(), &'static str> {
        match action {
            McpSessionAction::View { connect, keepalive } => {
                let existing = self.chats().get(&session).cloned();
                if *keepalive && let Some(chat) = existing {
                    self.keepalive(&chat, servers, environment, ephemeral);
                }
                if *connect {
                    let chat = self.insert(session)?;
                    for (name, settings) in servers {
                        if settings.enabled() && chat.may_connect(name, settings) {
                            self.connect(
                                &chat,
                                name,
                                settings,
                                environment,
                                ephemeral,
                                Kind::Missing,
                            );
                        }
                    }
                }
            }
            McpSessionAction::Reconnect {
                server: McpServerRef::Configured(name),
                expected_attempt,
            } => {
                let Some(settings) = servers.get(name).filter(|settings| settings.enabled()) else {
                    return Ok(());
                };
                let chat = self.insert(session)?;
                // A retried request finds the attempt it started.
                let current = chat
                    .existing_slot(name)
                    .map_or(0, |slot| slot.attempt.borrow().id);
                if expected_attempt.is_some_and(|expected| expected < current) {
                    return Ok(());
                }
                // The attempt forgets the server's failure when it starts.
                self.connect(&chat, name, settings, environment, ephemeral, Kind::Replace);
            }
            McpSessionAction::Sync {
                server: McpServerRef::Configured(name),
            } => match servers.get(name) {
                Some(settings) if settings.enabled() => {
                    let chat = self.insert(session)?;
                    chat.forget_failure(name);
                    if chat.may_connect(name, settings) {
                        self.connect(&chat, name, settings, environment, ephemeral, Kind::Missing);
                    }
                }
                _ => {
                    let existing = self.chats().get(&session).cloned();
                    if let Some(chat) = existing {
                        self.disconnect(&chat, name);
                    }
                }
            },
            McpSessionAction::Reconnect {
                server: McpServerRef::Lightpanda,
                ..
            }
            | McpSessionAction::Sync {
                server: McpServerRef::Lightpanda,
            } => {}
        }
        Ok(())
    }

    /// Marks the chat's live sessions used and its statuses observed, and
    /// lists a session's tools again when its server said they changed.
    fn keepalive(
        &mut self,
        chat: &Arc<Chat>,
        servers: &ServerSettings,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
    ) {
        let now = self.clock.now();
        let slots: Vec<_> = chat
            .slots
            .lock()
            .expect("MCP slots lock")
            .iter()
            .map(|(name, slot)| (name.clone(), slot.clone()))
            .collect();
        let mut changed = Vec::new();
        {
            let mut health = chat.health();
            for status in health.values_mut() {
                status.observed = now;
            }
            for (name, slot) in slots {
                // A busy slot is in use already.
                let Ok(mut open) = slot.open.try_lock() else {
                    continue;
                };
                let Some(entry) = open.as_mut() else {
                    continue;
                };
                let connected = entry.session.is_connected();
                if let Some(status) = health.get_mut(&name) {
                    status.connected = connected;
                }
                if !connected {
                    continue;
                }
                entry.last_used = now;
                if entry.session.needs_discovery()
                    && !slot.attempt.borrow().running
                    && servers.get(&name) == Some(&entry.settings)
                {
                    changed.push((
                        name,
                        entry.settings.clone(),
                        entry.endpoint.clone(),
                        slot.clone(),
                    ));
                }
            }
        }
        for (name, settings, endpoint, slot) in changed {
            self.spawn_attempt(
                chat,
                slot,
                &name,
                &settings,
                endpoint,
                environment,
                ephemeral,
                Kind::Rediscover,
            );
        }
    }

    fn connect(
        &mut self,
        chat: &Arc<Chat>,
        name: &str,
        settings: &McpServerSettings,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
        kind: Kind,
    ) {
        let endpoint = match settings.chat_endpoint(name, environment) {
            Ok(endpoint) => endpoint,
            Err(error) => {
                let now = self.clock.now();
                chat.record(
                    now,
                    ephemeral,
                    name,
                    settings,
                    false,
                    Outcome::Failed(error),
                );
                return;
            }
        };
        let slot = chat.slot(name);
        self.spawn_attempt(
            chat,
            slot,
            name,
            settings,
            endpoint,
            environment,
            ephemeral,
            kind,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "an attempt captures one server's whole context"
    )]
    fn spawn_attempt(
        &mut self,
        chat: &Arc<Chat>,
        slot: Arc<Slot>,
        name: &str,
        settings: &McpServerSettings,
        endpoint: McpEndpoint,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
        kind: Kind,
    ) {
        let id = {
            // Under the chat's status lock, which an attempt holds while it
            // checks that it is still the newest and records its outcome.
            // So a reconnect forgets the failure in the same step that
            // replaces the older attempt, which cannot record one after it.
            let mut health = chat.health();
            if kind == Kind::Replace
                && let Some(status) = health.get_mut(name)
            {
                status.failure = None;
            }
            let mut attempt = *slot.attempt.borrow();
            if kind != Kind::Rediscover {
                self.last_attempt += 1;
                attempt.id = self.last_attempt;
            }
            attempt.running = true;
            attempt.rediscovery = kind == Kind::Rediscover;
            slot.attempt.send_replace(attempt);
            attempt.id
        };
        let attempt = AttemptJob {
            chat: chat.clone(),
            slot,
            id,
            kind,
            name: name.to_owned(),
            settings: settings.clone(),
            endpoint,
            store: self.settings.clone(),
            agents_from_settings: self.agents_from_settings,
            environment: environment.to_vec(),
            admission: self.server_admission.clone(),
            clock: self.clock.clone(),
            ephemeral,
        };
        self.tasks.spawn(attempt.run());
    }

    /// Closes the chat's session with a server that is no longer enabled.
    fn disconnect(&mut self, chat: &Chat, name: &str) {
        if let Some(status) = chat.health().get_mut(name) {
            status.connected = false;
        }
        let Some(slot) = chat.existing_slot(name) else {
            return;
        };
        self.tasks.spawn(async move {
            let previous = {
                let mut open = slot.open.lock().await;
                slot.clear();
                open.take()
            };
            close(previous).await;
        });
    }

    /// One configured server as the chat sees it now.
    fn row(
        &self,
        chat: Option<&Chat>,
        name: &str,
        settings: &McpServerSettings,
        unavailable: Option<&str>,
    ) -> McpServerView {
        let slot = chat.and_then(|chat| chat.existing_slot(name));
        let health = chat.and_then(|chat| {
            chat.health()
                .get(name)
                .filter(|status| status.settings == *settings)
                .map(|status| (status.connected, status.failure.clone()))
        });
        let attempt = slot
            .as_ref()
            .map_or_else(Attempt::default, |slot| *slot.attempt.borrow());
        let known = health.as_ref().map(|(connected, _)| *connected);
        let connected = match &slot {
            None => known.map(|_| false),
            Some(slot) => match slot.open.try_lock() {
                Ok(open) => match open.as_ref().filter(|entry| entry.settings == *settings) {
                    Some(entry) => Some(entry.session.is_connected()),
                    None => known.map(|_| false),
                },
                // A turn is using the session.
                Err(_) => known,
            },
        };
        let state = view::derive_state(&view::Observed {
            enabled: settings.enabled(),
            unavailable,
            connecting: attempt.running && !attempt.rediscovery,
            failure: health.as_ref().and_then(|(_, failure)| failure.as_deref()),
            connected,
        });
        let mut tools = match (&state, &slot) {
            (McpConnectionState::Connected, Some(slot)) => slot.shared().tools.clone(),
            _ => Vec::new(),
        };
        let omitted = tools.len().saturating_sub(MAX_MCP_VIEW_TOOLS);
        tools.truncate(MAX_MCP_VIEW_TOOLS);
        McpServerView {
            server: McpServerRef::Configured(name.to_owned()),
            name: name.to_owned(),
            scope: McpServerScope::Global,
            source: self.settings_path.clone(),
            override_source: None,
            transport: Some(settings.transport()),
            target: view::target(settings),
            enabled: settings.enabled(),
            state,
            attempt: attempt.id,
            tools,
            tools_omitted: u32::try_from(omitted).unwrap_or(u32::MAX),
        }
    }

    /// Closes sessions whose settings changed or that are disabled, and,
    /// while no turn holds their chat, sessions whose connection ended or
    /// that were unused for the idle timeout. A session answering a request
    /// is checked again later. A kept session whose connection has ended
    /// counts as disconnected. A chat's status for a server is kept while a
    /// turn holds the chat or the server's slot exists, and for the idle
    /// timeout after it was last observed, unless the server's settings
    /// changed. A failure recorded before any session opened is kept the
    /// same way.
    pub(crate) fn reap(&mut self) {
        while self.tasks.try_join_next().is_some() {}
        if self
            .cleanup
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        // Servers stay as they are while `[mcp]` cannot be read.
        let Ok(settings) = load_servers(&self.settings) else {
            return;
        };
        let (now, idle_timeout) = (self.clock.now(), self.idle_timeout);
        let idle = |since: Instant| now.saturating_duration_since(since) >= idle_timeout;
        let mut closed = Vec::new();
        self.chats().retain(|_, chat| {
            let turn_running = chat.turns.load(Ordering::Acquire) > 0;
            let mut slots = chat.slots.lock().expect("MCP slots lock");
            let mut health = chat.health.lock().expect("MCP health lock");
            slots.retain(|name, slot| {
                let Ok(mut open) = slot.open.try_lock() else {
                    return true;
                };
                let Some(entry) = open.as_ref() else {
                    // An empty slot keeps its attempt number while the
                    // chat's status for the server lasts.
                    return Arc::strong_count(slot) > 1
                        || turn_running
                        || health
                            .get(name)
                            .is_some_and(|status| !idle(status.observed));
                };
                let alive = entry.session.is_connected();
                let close = settings.get(name) != Some(&entry.settings)
                    || (!turn_running && (!alive || idle(entry.last_used)));
                // A kept session counts as connected only while its
                // connection lasts.
                let connected = !close && alive;
                if let Some(status) = health.get_mut(name) {
                    status.connected = connected;
                }
                if close {
                    closed.extend(open.take());
                    slot.clear();
                    return Arc::strong_count(slot) > 1;
                }
                true
            });
            health.retain(|name, status| {
                settings.get(name) == Some(&status.settings)
                    && (turn_running || slots.contains_key(name) || !idle(status.observed))
            });
            !health.is_empty() || !slots.is_empty() || Arc::strong_count(chat) > 1
        });
        if !closed.is_empty() {
            self.cleanup = Some(tokio::task::spawn_blocking(move || drop(closed)));
        }
    }

    /// Restarts one chat's MCP connections for `/reload`, unless a turn holds
    /// the chat. The chat forgets its sessions, statuses and failures, and a
    /// task closes the sessions after any call they are answering. A connect
    /// or rediscovery a client started that still runs stops at once, closes
    /// the server it started and records nothing, so no connection still
    /// connecting outlives the reload. Lightpanda is left alone.
    pub(crate) fn reload_chat(&mut self, session: SessionId) -> ChatReload {
        let Some(chat) = self.chats().get(&session).cloned() else {
            return ChatReload::Restarted;
        };
        if chat.turns.load(Ordering::Acquire) > 0 {
            return ChatReload::TurnRunning;
        }
        let slots = std::mem::take(&mut *chat.slots.lock().expect("MCP slots lock"));
        // Retired before the statuses are cleared, so an attempt that
        // records later finds its slot retired.
        for slot in slots.values() {
            slot.retired.cancel();
        }
        chat.health().clear();
        if slots.is_empty() {
            return ChatReload::Restarted;
        }
        self.tasks.spawn(async move {
            for slot in slots.into_values() {
                let previous = {
                    let mut open = slot.open.lock().await;
                    slot.clear();
                    open.take()
                };
                close(previous).await;
            }
        });
        ChatReload::Restarted
    }

    /// Stops client-started attempts first, so a server that never answers
    /// cannot hold up the stop.
    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        self.tasks.shutdown().await;
        let chats = std::mem::take(&mut *self.chats());
        let close = tokio::task::spawn_blocking(move || drop(chats));
        let previous = match self.cleanup.take() {
            Some(task) => task.await.map_err(|_| RuntimeError::WorkerStopped),
            None => Ok(()),
        };
        close.await.map_err(|_| RuntimeError::WorkerStopped)?;
        previous
    }
}

/// A connect, reconnect or rediscovery that a client started. It holds no
/// slot lock while it connects.
struct AttemptJob {
    chat: Arc<Chat>,
    slot: Arc<Slot>,
    id: u64,
    kind: Kind,
    name: String,
    settings: McpServerSettings,
    endpoint: McpEndpoint,
    store: SettingsStore,
    agents_from_settings: bool,
    environment: Vec<(OsString, OsString)>,
    admission: Arc<Semaphore>,
    clock: Clock,
    ephemeral: bool,
}

impl AttemptJob {
    async fn run(self) {
        let learned = match self.kind {
            Kind::Missing | Kind::Replace => self.connect().await,
            Kind::Rediscover => self.rediscover().await,
        };
        if let Some((connected, outcome)) = learned {
            let mut health = self.chat.health();
            // Only the newest attempt decides the server's state.
            if self.current() {
                record(
                    &mut health,
                    self.clock.now(),
                    self.ephemeral,
                    &self.name,
                    &self.settings,
                    connected,
                    outcome,
                );
            }
        }
        self.slot.attempt.send_if_modified(|attempt| {
            let current = attempt.id == self.id && attempt.running;
            if current {
                attempt.running = false;
                attempt.rediscovery = false;
            }
            current
        });
    }

    /// Connects and swaps the session in, unless a newer attempt replaced
    /// this one meanwhile. A replaced attempt closes what it opened and
    /// leaves the slot to the newer one.
    async fn connect(&self) -> Option<(bool, Outcome)> {
        if self.kind == Kind::Replace {
            let previous = {
                let mut open = self.slot.open.lock().await;
                if !self.current() {
                    return None;
                }
                self.slot.clear();
                open.take()
            };
            close(previous).await;
        }
        let Ok(admission) = self.admission.clone().try_acquire_owned() else {
            return Some((false, Outcome::Failed(CONNECTION_LIMIT.to_owned())));
        };
        let mut session = match McpSession::new(self.name.clone(), self.endpoint.clone()) {
            Ok(session) => session,
            Err(error) => return Some((false, Outcome::Failed(error.to_string()))),
        };
        let cancellation = Cancellation::new();
        // The server starts when discovery is first polled, so a slot
        // retired before then starts nothing.
        let discovered = tokio::select! {
            biased;
            () = self.slot.retired.cancelled() => Err(None),
            discovered = timeout(PANEL_CONNECT_TIMEOUT, session.definitions(&cancellation)) => {
                match discovered {
                    Ok(Ok(definitions)) => Ok(definitions),
                    Ok(Err(error)) => Err(Some(error.to_string())),
                    Err(_) => Err(Some(McpError::Timeout.to_string())),
                }
            }
        };
        let definitions = match discovered {
            Ok(definitions) => definitions,
            Err(failure) => {
                // Dropping the session waits for its server to exit.
                close(Some((session, admission))).await;
                return failure.map(|error| (false, Outcome::Failed(error)));
            }
        };
        let tools = tool_views(&session, &definitions);
        let fresh = ServerSession {
            settings: self.settings.clone(),
            endpoint: self.endpoint.clone(),
            session,
            last_used: self.clock.now(),
            _admission: admission,
        };
        let mut open = self.slot.open.lock().await;
        // A newer attempt started, or the settings, the chat's access or
        // the chat's slots changed while connecting.
        if !self.current() || !self.admitted() {
            drop(open);
            close(Some(fresh)).await;
            return None;
        }
        // A turn that connected meanwhile keeps its session.
        let keep = self.kind == Kind::Missing
            && open.as_ref().is_some_and(|entry| {
                entry.settings == self.settings
                    && entry.endpoint == self.endpoint
                    && entry.session.is_connected()
            });
        let unused = if keep {
            Some(fresh)
        } else {
            let previous = open.replace(fresh);
            self.slot.install(definitions, tools);
            previous
        };
        drop(open);
        close(unused).await;
        Some((true, Outcome::Connected))
    }

    /// Lists the tools of the session this attempt was started for, unless
    /// a turn has done so meanwhile. Holds the server's lock for at most the
    /// discovery timeout.
    async fn rediscover(&self) -> Option<(bool, Outcome)> {
        let mut open = self.slot.open.lock().await;
        let entry = open
            .as_mut()
            .filter(|entry| entry.settings == self.settings && entry.endpoint == self.endpoint)?;
        if !entry.session.is_connected()
            || !entry.session.needs_discovery()
            || !self.current()
            || !self.admitted()
        {
            return None;
        }
        let cancellation = Cancellation::new();
        let result = tokio::select! {
            biased;
            // The reload's task closes the session once this lets go of it.
            () = self.slot.retired.cancelled() => return None,
            result = timeout(DISCOVERY_TIMEOUT, entry.session.definitions(&cancellation)) => result,
        };
        let connected = entry.session.is_connected();
        let error = match result {
            Ok(Ok(definitions)) => {
                let tools = tool_views(&entry.session, &definitions);
                self.slot.install(definitions, tools);
                return Some((connected, Outcome::Connected));
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => DISCOVERY_TIMED_OUT.to_owned(),
        };
        self.slot.clear();
        Some((connected, Outcome::Failed(error)))
    }

    /// Whether this is still the slot's newest attempt and the chat still
    /// has the slot.
    fn current(&self) -> bool {
        !self.slot.retired() && self.slot.attempt.borrow().id == self.id
    }

    fn admitted(&self) -> bool {
        admitted(
            &self.store,
            self.agents_from_settings,
            &self.environment,
            &self.name,
            &self.settings,
            &self.endpoint,
        )
    }
}

impl TurnTools {
    /// This chat's entry, added to the shared table on first use and held
    /// until the turn ends. `None` while the table is full; the daemon's
    /// reap tick frees entries of idle chats.
    fn chat(&self) -> Option<&Arc<Chat>> {
        if let Some(chat) = self.chat.get() {
            return Some(chat);
        }
        let chat = {
            let mut chats = self.chats.lock().expect("MCP chats lock");
            let full = chats.len() >= MAX_TRACKED_CHATS;
            match chats.entry(self.session) {
                Entry::Occupied(entry) => entry.get().clone(),
                Entry::Vacant(_) if full => return None,
                Entry::Vacant(entry) => {
                    // A turn adds its chat from its own task, so this wakes
                    // the daemon's loop to start the reap tick.
                    self.added.notify_one();
                    entry.insert(Arc::default()).clone()
                }
            }
        };
        Some(self.chat.get_or_init(|| {
            chat.turns.fetch_add(1, Ordering::AcqRel);
            chat
        }))
    }

    /// Whether the agent permissions in force allow MCP tools, which need
    /// full access. Settings that cannot be read leave those last in force,
    /// so they neither offer nor withdraw a tool; a call refuses on its own.
    fn allowed(&self) -> bool {
        allowed(&self.settings, self.agents_from_settings)
    }

    fn permission_matches(
        &self,
        name: &str,
        settings: &McpServerSettings,
        endpoint: &McpEndpoint,
    ) -> bool {
        admitted(
            &self.settings,
            self.agents_from_settings,
            &self.environment,
            name,
            settings,
            endpoint,
        )
    }

    /// Waits up to the discovery timeout for a connect a client started for
    /// this server, unless this run already waited for it. False when it is
    /// still running or the request was cancelled. A rediscovery holds the
    /// server's lock, which the run waits for next.
    async fn settled(&self, name: &str, slot: &Slot, cancellation: &Cancellation) -> bool {
        let mut attempt = slot.attempt.subscribe();
        let current = *attempt.borrow_and_update();
        if !current.running || current.rediscovery {
            return true;
        }
        if self.waited().get(name) == Some(&current.id) {
            return false;
        }
        let settled = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return false,
            settled = timeout(DISCOVERY_TIMEOUT, attempt.wait_for(|attempt| !attempt.running)) => {
                settled.is_ok_and(|settled| settled.is_ok())
            }
        };
        if !settled {
            self.waited().insert(name.to_owned(), current.id);
        }
        settled
    }

    fn waited(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, u64>> {
        self.waited.lock().expect("MCP wait lock")
    }

    fn record(
        &self,
        chat: &Chat,
        name: &str,
        settings: &McpServerSettings,
        connected: bool,
        outcome: Outcome,
    ) {
        chat.record(
            self.clock.now(),
            self.ephemeral,
            name,
            settings,
            connected,
            outcome,
        );
    }

    /// Opens or reuses the server's session and returns the tools this run
    /// may call. Waits only for this server's slot. A run waits at most the
    /// discovery timeout for each connect a client started, and skips the
    /// server until it finishes. A cancelled request returns no tools and
    /// records no failure.
    async fn server_definitions(
        &self,
        chat: &Chat,
        name: &str,
        settings: &McpServerSettings,
        cancellation: &Cancellation,
    ) -> std::result::Result<Vec<ToolDefinition>, String> {
        let endpoint = settings.chat_endpoint(name, &self.environment)?;
        let slot = chat.slot(name);
        if !self.settled(name, &slot, cancellation).await {
            return Ok(Vec::new());
        }
        let mut open = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(Vec::new()),
            open = slot.open.lock() => open,
        };
        if !open
            .as_ref()
            .is_some_and(|entry| entry.settings == *settings && entry.endpoint == endpoint)
        {
            if let Some(previous) = open.take() {
                slot.clear();
                tokio::task::spawn_blocking(move || drop(previous))
                    .await
                    .map_err(|_| "previous MCP server could not be closed".to_owned())?;
            }
            let admission = self
                .server_admission
                .clone()
                .try_acquire_owned()
                .map_err(|_| CONNECTION_LIMIT.to_owned())?;
            let session = McpSession::new(name.to_owned(), endpoint.clone())
                .map_err(|error| error.to_string())?;
            *open = Some(ServerSession {
                settings: settings.clone(),
                endpoint,
                session,
                last_used: self.clock.now(),
                _admission: admission,
            });
        }
        let entry = open.as_mut().expect("MCP session created");
        if !self.permission_matches(name, &entry.settings, &entry.endpoint) {
            return Ok(Vec::new());
        }
        entry.last_used = self.clock.now();
        if !entry.session.needs_discovery()
            && let Some(definitions) = slot.advertised(self.lease)
        {
            return Ok(definitions);
        }
        slot.withdraw();
        let result = timeout(DISCOVERY_TIMEOUT, entry.session.definitions(cancellation)).await;
        let connected = entry.session.is_connected();
        let error = match result {
            Ok(Ok(definitions)) => {
                if !self.permission_matches(name, &entry.settings, &entry.endpoint) {
                    return Ok(Vec::new());
                }
                self.record(chat, name, settings, connected, Outcome::Connected);
                let tools = tool_views(&entry.session, &definitions);
                slot.advertise(self.lease, &definitions, tools);
                return Ok(definitions);
            }
            Ok(Err(_)) if cancellation.is_cancelled() => {
                self.record(chat, name, settings, connected, Outcome::Cancelled);
                return Ok(Vec::new());
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => DISCOVERY_TIMED_OUT.to_owned(),
        };
        slot.clear();
        // A session left without a connection gives its connection permit
        // back; the next request starts a new one.
        if let Some(dead) = open.take_if(|entry| !entry.session.is_connected()) {
            tokio::task::spawn_blocking(move || drop(dead));
        }
        Err(error)
    }
}

impl ExternalTools for TurnTools {
    fn definitions<'a>(
        &'a self,
        cancellation: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Vec<ToolDefinition>> {
        Box::pin(async move {
            let mut definitions = Vec::new();
            let servers = load_servers(&self.settings).unwrap_or_default();
            if !servers.values().any(McpServerSettings::enabled) {
                return definitions;
            }
            let Some(chat) = self.chat() else {
                return definitions;
            };
            for (name, settings) in servers {
                if cancellation.is_cancelled() {
                    break;
                }
                if settings.enabled() {
                    match self
                        .server_definitions(chat, &name, &settings, cancellation)
                        .await
                    {
                        Ok(tools) => definitions.extend(tools),
                        Err(error) => {
                            self.record(chat, &name, &settings, false, Outcome::Failed(error));
                        }
                    }
                }
            }
            definitions
        })
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: &'a Value,
        context: &'a ToolContext,
        cancellation: &'a Cancellation,
    ) -> ExternalToolFuture<'a, std::result::Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let Some((server, _)) = name
                .strip_prefix("mcp__")
                .and_then(|name| name.split_once("__"))
            else {
                return refusal("Unknown MCP tool.");
            };
            if self.agents_from_settings {
                let cause = match self.settings.load_agents() {
                    AgentsRead::Held(keys) => Some(Cause::SettingsUnreadable(keys)),
                    AgentsRead::Ready { tables, .. }
                        if tables.agents.permissions != AgentPermissions::FULL =>
                    {
                        Some(Cause::Settings)
                    }
                    AgentsRead::Ready { .. } | AgentsRead::Missing => None,
                };
                if let Some(cause) = cause {
                    return Ok(permission_refusal(
                        name,
                        AgentCapability::FullAccess,
                        &cause,
                    ));
                }
            }
            if !load_servers(&self.settings)
                .is_ok_and(|servers| servers.get(server).is_some_and(McpServerSettings::enabled))
            {
                return refusal("MCP server is disabled in global settings.");
            }
            let Some(chat) = self.chat.get() else {
                return refusal(NOT_ADVERTISED);
            };
            let Some(slot) = chat.existing_slot(server) else {
                return refusal(NOT_ADVERTISED);
            };
            let mut open = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return refusal("MCP request was cancelled before dispatch."),
                open = slot.open.lock() => open,
            };
            let Some(entry) = open.as_mut() else {
                return refusal(NOT_ADVERTISED);
            };
            if !slot.offers(self.lease, name)
                || !self.permission_matches(server, &entry.settings, &entry.endpoint)
            {
                return refusal("MCP tool configuration changed or access was disabled.");
            }
            entry.last_used = self.clock.now();
            let settings = &entry.settings;
            let endpoint = &entry.endpoint;
            let result = entry
                .session
                .call_advertised_if(name, arguments, context, cancellation, || {
                    self.permission_matches(server, settings, endpoint)
                })
                .await;
            entry.last_used = self.clock.now();
            let message = result.as_ref().err().map(ToString::to_string);
            self.record(
                chat,
                server,
                settings,
                entry.session.is_connected(),
                Outcome::Called(message),
            );
            match result {
                Ok(result) => Ok(result),
                Err(error) if error.effect_uncertain() => {
                    Err(ToolError::Uncertain(error.to_string()))
                }
                Err(error) => refusal(error.to_string()),
            }
        })
    }

    /// The enabled servers' settings, while this chat may use them.
    fn revision(&self) -> Option<u64> {
        if !self.allowed() {
            return None;
        }
        let servers = load_servers(&self.settings).ok()?;
        let enabled: Vec<_> = servers
            .iter()
            .filter(|(_, server)| server.enabled())
            .collect();
        if enabled.is_empty() {
            return None;
        }
        let mut hasher = DefaultHasher::new();
        enabled.hash(&mut hasher);
        Some(hasher.finish())
    }
}

/// Whether the agent permissions in force allow MCP tools, which need full
/// access. They decide only for a daemon that reads its agent settings from
/// the file. Settings that cannot be read leave those last in force.
fn allowed(store: &SettingsStore, agents_from_settings: bool) -> bool {
    !agents_from_settings
        || store
            .agents_in_force()
            .is_ok_and(|tables| tables.agents.permissions == AgentPermissions::FULL)
}

/// Whether the servers in force still enable this server as connected, and
/// the agent permissions in force still allow MCP servers.
fn admitted(
    store: &SettingsStore,
    agents_from_settings: bool,
    environment: &[(OsString, OsString)],
    name: &str,
    settings: &McpServerSettings,
    endpoint: &McpEndpoint,
) -> bool {
    if !allowed(store, agents_from_settings) {
        return false;
    }
    let Ok(servers) = load_servers(store) else {
        return false;
    };
    servers.get(name).is_some_and(|live| {
        live.enabled()
            && live == settings
            && live
                .endpoint(environment)
                .is_ok_and(|live| &live == endpoint)
    })
}

/// The tools a discovery found, under the names their server gave.
fn tool_views(session: &McpSession, definitions: &[ToolDefinition]) -> Vec<McpToolView> {
    let raw: HashMap<&str, &str> = session.offered_tools().collect();
    definitions
        .iter()
        .map(|definition| {
            let name = raw
                .get(definition.name.as_str())
                .copied()
                .unwrap_or(&definition.name);
            view::tool(name, &definition.description)
        })
        .collect()
}

/// Drops sessions on a blocking worker, since closing one reaps its
/// process.
async fn close<T: Send + 'static>(value: Option<T>) {
    if let Some(value) = value {
        let _ = tokio::task::spawn_blocking(move || drop(value)).await;
    }
}

/// Reads only `[mcp]`, so a problem elsewhere in the file leaves the
/// servers as they are. While `[mcp]` cannot be read, the servers last read
/// stay in force.
fn load_servers(settings: &SettingsStore) -> std::result::Result<ServerSettings, SettingsError> {
    settings.load_mcp().map(|mcp| mcp.servers)
}

fn refusal(message: impl Into<String>) -> std::result::Result<ToolResult, ToolError> {
    let mut result = ToolResult::text(message);
    result.is_error = true;
    Ok(result)
}

fn settings_error(error: SettingsError) -> RuntimeError {
    RuntimeError::State(error.to_string())
}

#[cfg(test)]
mod tests;
