//! Daemon-owned sessions with the MCP servers in global settings.
//!
//! Each root chat gets at most one session per enabled server, opened when a
//! turn collects tool definitions. Each server has its own slot in the chat,
//! whose lock covers that server's discovery and calls only, so a slow server
//! never delays another. A session closes when its settings change or it is
//! disabled, after the idle timeout without use while no turn holds the chat,
//! or when the daemon stops. A chat's status for a server lives while a turn
//! holds the chat or the server's slot exists, and for the idle timeout after
//! it was last observed. A failed connect stays in it until a successful
//! connect or a settings change clears it.

pub(crate) mod view;

use crate::{
    Result, RuntimeError, RuntimePaths, SettingsError, SettingsStore, settings::McpServerSettings,
};
use quip_agent::executor::{ExternalToolFuture, ExternalTools};
use quip_tools::{
    ToolError, ToolResult,
    native::{
        Cancellation, ToolContext,
        mcp::{McpEndpoint, McpSession},
    },
};
use quip_types::{McpServerStatus, RunLease, SessionId, ToolDefinition};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    sync::{
        Arc, Mutex as SyncMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::timeout,
};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OPEN_SERVERS: usize = 64;
const MAX_TRACKED_CHATS: usize = 128;
const NOT_ADVERTISED: &str = "MCP tool was not advertised for this run.";

type ServerSettings = BTreeMap<String, McpServerSettings>;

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

pub(crate) struct McpServers {
    settings: SettingsStore,
    agents_from_settings: bool,
    chats: HashMap<SessionId, Arc<Chat>>,
    server_admission: Arc<Semaphore>,
    clock: Clock,
    idle_timeout: Duration,
    cleanup: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Chat {
    /// One slot per server the chat has used.
    slots: SyncMutex<BTreeMap<String, Arc<Slot>>>,
    health: SyncMutex<BTreeMap<String, Health>>,
    /// Turns holding this chat's tool adapter. Their sessions stay open.
    turns: AtomicUsize,
}

/// One server in one chat. The `open` lock covers that server's discovery
/// and calls only.
#[derive(Default)]
struct Slot {
    open: Mutex<Option<ServerSession>>,
    /// What the open session's last discovery advertised. It changes only
    /// under `open` and can be read without it.
    shared: SyncMutex<Advertisement>,
}

#[derive(Default)]
struct Advertisement {
    definitions: Vec<ToolDefinition>,
    /// The run that last received `definitions`.
    lease: Option<RunLease>,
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

    fn advertise(&self, lease: RunLease, definitions: &[ToolDefinition]) {
        let mut shared = self.shared();
        shared.definitions = definitions.to_vec();
        shared.lease = Some(lease);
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
    /// Why the last connect or discovery failed. Only a successful connect
    /// or a settings change clears it, however long ago it was recorded.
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

struct TurnTools {
    ephemeral: bool,
    settings: SettingsStore,
    agents_from_settings: bool,
    chat: Arc<Chat>,
    lease: RunLease,
    environment: Vec<(OsString, OsString)>,
    server_admission: Arc<Semaphore>,
    clock: Clock,
}

impl Drop for TurnTools {
    fn drop(&mut self) {
        self.chat.turns.fetch_sub(1, Ordering::AcqRel);
    }
}

impl McpServers {
    pub(crate) fn new(paths: &RuntimePaths, agents_from_settings: bool) -> Result<Self> {
        Self::with_clock(paths, agents_from_settings, Clock::system(), IDLE_TIMEOUT)
    }

    /// As `new`, with the clock and idle timeout that reaping uses.
    pub(crate) fn with_clock(
        paths: &RuntimePaths,
        agents_from_settings: bool,
        clock: Clock,
        idle_timeout: Duration,
    ) -> Result<Self> {
        let settings = SettingsStore::open(&paths.config).map_err(settings_error)?;
        Ok(Self {
            settings,
            agents_from_settings,
            chats: HashMap::new(),
            server_admission: Arc::new(Semaphore::new(MAX_OPEN_SERVERS)),
            clock,
            idle_timeout,
            cleanup: None,
        })
    }

    pub(crate) fn for_turn(
        &mut self,
        session: SessionId,
        lease: RunLease,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
    ) -> Option<Arc<dyn ExternalTools>> {
        let turn = self.turn(session, lease, environment, ephemeral)?;
        Some(Arc::new(turn))
    }

    /// The chat's adapter for one run. Returns `None` when no server is
    /// enabled or the chat table is full.
    fn turn(
        &mut self,
        session: SessionId,
        lease: RunLease,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
    ) -> Option<TurnTools> {
        if !load_servers(&self.settings)
            .is_ok_and(|servers| servers.values().any(McpServerSettings::enabled))
        {
            return None;
        }
        if self.chats.len() >= MAX_TRACKED_CHATS && !self.chats.contains_key(&session) {
            self.reap();
            if self.chats.len() >= MAX_TRACKED_CHATS {
                return None;
            }
        }
        let chat = self.chats.entry(session).or_default().clone();
        chat.turns.fetch_add(1, Ordering::AcqRel);
        Some(TurnTools {
            ephemeral,
            settings: self.settings.clone(),
            agents_from_settings: self.agents_from_settings,
            chat,
            lease,
            environment: environment.to_vec(),
            server_admission: self.server_admission.clone(),
            clock: self.clock.clone(),
        })
    }

    pub(crate) fn has_chats(&self) -> bool {
        !self.chats.is_empty()
    }

    pub(crate) fn status(&self) -> Result<Vec<McpServerStatus>> {
        let settings = load_servers(&self.settings).map_err(settings_error)?;
        let mut statuses = Vec::with_capacity(settings.len());
        for (name, server) in settings {
            let mut status = McpServerStatus {
                name,
                enabled: server.enabled(),
                transport: server.transport(),
                connected_sessions: 0,
                last_error: None,
            };
            let mut latest = None;
            if status.enabled {
                for chat in self.chats.values() {
                    let health = chat.health.lock().expect("MCP health lock");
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

    /// Closes sessions whose settings changed or that are disabled, and
    /// sessions unused for the idle timeout while no turn holds their chat.
    /// A session answering a request is checked again later. A kept session
    /// whose connection has ended counts as disconnected. A chat's status for
    /// a server is kept while a turn holds the chat or the server's slot
    /// exists, and for the idle timeout after it was last observed, unless
    /// the server's settings changed. A failure recorded before any session
    /// opened is kept the same way.
    pub(crate) fn reap(&mut self) {
        if self
            .cleanup
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let settings = load_servers(&self.settings).unwrap_or_default();
        let (now, idle_timeout) = (self.clock.now(), self.idle_timeout);
        let idle = |since: Instant| now.saturating_duration_since(since) >= idle_timeout;
        let mut closed = Vec::new();
        self.chats.retain(|_, chat| {
            let turn_running = chat.turns.load(Ordering::Acquire) > 0;
            let mut slots = chat.slots.lock().expect("MCP slots lock");
            let mut health = chat.health.lock().expect("MCP health lock");
            slots.retain(|name, slot| {
                let Ok(mut open) = slot.open.try_lock() else {
                    return true;
                };
                let Some(entry) = open.as_ref() else {
                    return Arc::strong_count(slot) > 1;
                };
                let close = settings.get(name) != Some(&entry.settings)
                    || (!turn_running && idle(entry.last_used));
                // A kept session counts as connected only while its
                // connection lasts.
                let connected = !close && entry.session.is_connected();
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

    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        let chats = std::mem::take(&mut self.chats);
        let close = tokio::task::spawn_blocking(move || drop(chats));
        let previous = match self.cleanup.take() {
            Some(task) => task.await.map_err(|_| RuntimeError::WorkerStopped),
            None => Ok(()),
        };
        close.await.map_err(|_| RuntimeError::WorkerStopped)?;
        previous
    }
}

impl TurnTools {
    fn permission_matches(
        &self,
        name: &str,
        settings: &McpServerSettings,
        endpoint: &McpEndpoint,
    ) -> bool {
        let Ok(snapshot) = self.settings.load() else {
            return false;
        };
        if self.agents_from_settings
            && snapshot.settings.agents.permissions != quip_types::AgentPermissions::FULL
        {
            return false;
        }
        snapshot.settings.mcp.servers.get(name).is_some_and(|live| {
            live.enabled()
                && live == settings
                && live
                    .endpoint(&self.environment)
                    .is_ok_and(|live| &live == endpoint)
        })
    }

    fn slot(&self, name: &str) -> Arc<Slot> {
        self.chat
            .slots
            .lock()
            .expect("MCP slots lock")
            .entry(name.to_owned())
            .or_default()
            .clone()
    }

    fn existing_slot(&self, name: &str) -> Option<Arc<Slot>> {
        self.chat
            .slots
            .lock()
            .expect("MCP slots lock")
            .get(name)
            .cloned()
    }

    /// Updates the chat's status for a server. A status recorded under other
    /// settings starts over.
    fn record(&self, name: &str, settings: &McpServerSettings, connected: bool, outcome: Outcome) {
        let redact = |error: String| {
            if self.ephemeral {
                "ephemeral tool request failed".to_owned()
            } else {
                error
            }
        };
        let now = self.clock.now();
        let mut health = self.chat.health.lock().expect("MCP health lock");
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

    /// Opens or reuses the server's session and returns the tools this run
    /// may call. Waits only for this server's slot. A cancelled request
    /// returns no tools and records no failure.
    async fn server_definitions(
        &self,
        name: &str,
        settings: &McpServerSettings,
        cancellation: &Cancellation,
    ) -> std::result::Result<Vec<ToolDefinition>, String> {
        let endpoint = settings
            .endpoint(&self.environment)
            .map_err(|error| error.to_string())?;
        let slot = self.slot(name);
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
                .map_err(|_| "MCP server connection limit reached".to_owned())?;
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
        let definitions = match result {
            Ok(Ok(definitions)) => definitions,
            Ok(Err(_)) if cancellation.is_cancelled() => {
                self.record(name, settings, connected, Outcome::Cancelled);
                return Ok(Vec::new());
            }
            Ok(Err(error)) => return Err(error.to_string()),
            Err(_) => return Err("MCP tool discovery timed out".to_owned()),
        };
        if !self.permission_matches(name, &entry.settings, &entry.endpoint) {
            return Ok(Vec::new());
        }
        self.record(name, settings, connected, Outcome::Connected);
        slot.advertise(self.lease, &definitions);
        Ok(definitions)
    }
}

impl ExternalTools for TurnTools {
    fn definitions<'a>(
        &'a self,
        cancellation: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Vec<ToolDefinition>> {
        Box::pin(async move {
            let mut definitions = Vec::new();
            for (name, settings) in load_servers(&self.settings).unwrap_or_default() {
                if cancellation.is_cancelled() {
                    break;
                }
                if settings.enabled() {
                    match self
                        .server_definitions(&name, &settings, cancellation)
                        .await
                    {
                        Ok(tools) => definitions.extend(tools),
                        Err(error) => {
                            self.record(&name, &settings, false, Outcome::Failed(error));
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
            if !load_servers(&self.settings)
                .is_ok_and(|servers| servers.get(server).is_some_and(McpServerSettings::enabled))
            {
                return refusal("MCP server is disabled in global settings.");
            }
            let Some(slot) = self.existing_slot(server) else {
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
}

fn load_servers(settings: &SettingsStore) -> std::result::Result<ServerSettings, SettingsError> {
    match settings.load() {
        Ok(snapshot) => Ok(snapshot.settings.mcp.servers),
        Err(SettingsError::Missing) => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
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
