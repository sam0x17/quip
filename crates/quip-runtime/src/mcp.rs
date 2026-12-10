//! Daemon-owned sessions with the MCP servers in global settings.
//!
//! Each root chat gets at most one session per enabled server, opened when a
//! turn collects tool definitions. Each server has its own slot in the chat,
//! whose lock covers that server's discovery and calls only, so a slow server
//! never delays another. A session closes when its settings change or it is
//! disabled, after the idle timeout without use, or when the daemon stops.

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
    sync::{Arc, Mutex as SyncMutex},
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

pub(crate) struct McpServers {
    settings: SettingsStore,
    agents_from_settings: bool,
    chats: HashMap<SessionId, Arc<Chat>>,
    server_admission: Arc<Semaphore>,
    cleanup: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Chat {
    /// One slot per server the chat has used.
    slots: SyncMutex<BTreeMap<String, Arc<Slot>>>,
    health: SyncMutex<BTreeMap<String, Health>>,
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

struct Health {
    settings: McpServerSettings,
    connected: bool,
    error: Option<String>,
    observed: Instant,
}

struct TurnTools {
    ephemeral: bool,
    settings: SettingsStore,
    agents_from_settings: bool,
    chat: Arc<Chat>,
    lease: RunLease,
    environment: Vec<(OsString, OsString)>,
    server_admission: Arc<Semaphore>,
}

impl McpServers {
    pub(crate) fn new(paths: &RuntimePaths, agents_from_settings: bool) -> Result<Self> {
        let settings = SettingsStore::open(&paths.config).map_err(settings_error)?;
        Ok(Self {
            settings,
            agents_from_settings,
            chats: HashMap::new(),
            server_admission: Arc::new(Semaphore::new(MAX_OPEN_SERVERS)),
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
        Some(TurnTools {
            ephemeral,
            settings: self.settings.clone(),
            agents_from_settings: self.agents_from_settings,
            chat: self.chats.entry(session).or_default().clone(),
            lease,
            environment: environment.to_vec(),
            server_admission: self.server_admission.clone(),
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
                        status.last_error.clone_from(&health.error);
                    }
                }
            }
            statuses.push(status);
        }
        Ok(statuses)
    }

    /// Closes sessions whose settings changed or that are disabled, and
    /// sessions unused for the idle timeout. A session answering a request is
    /// checked again later.
    pub(crate) fn reap(&mut self) {
        if self
            .cleanup
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let settings = load_servers(&self.settings).unwrap_or_default();
        let mut closed = Vec::new();
        self.chats.retain(|_, chat| {
            let mut slots = chat.slots.lock().expect("MCP slots lock");
            let mut health = chat.health.lock().expect("MCP health lock");
            slots.retain(|name, slot| {
                let Ok(mut open) = slot.open.try_lock() else {
                    return true;
                };
                if open.as_ref().is_some_and(|entry| {
                    settings.get(name) != Some(&entry.settings)
                        || entry.last_used.elapsed() >= IDLE_TIMEOUT
                }) {
                    closed.extend(open.take());
                    slot.clear();
                    if let Some(status) = health.get_mut(name) {
                        status.connected = false;
                    }
                }
                open.is_some() || Arc::strong_count(slot) > 1
            });
            health.retain(|name, status| {
                settings.get(name) == Some(&status.settings)
                    && status.observed.elapsed() < IDLE_TIMEOUT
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

    fn record(
        &self,
        name: &str,
        settings: &McpServerSettings,
        connected: bool,
        error: Option<String>,
    ) {
        self.chat.health.lock().expect("MCP health lock").insert(
            name.to_owned(),
            Health {
                settings: settings.clone(),
                connected,
                error: error.map(|error| {
                    if self.ephemeral {
                        "ephemeral tool request failed".into()
                    } else {
                        error
                    }
                }),
                observed: Instant::now(),
            },
        );
    }

    /// Opens or reuses the server's session and returns the tools this run
    /// may call. Waits only for this server's slot.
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
                last_used: Instant::now(),
                _admission: admission,
            });
        }
        let entry = open.as_mut().expect("MCP session created");
        if !self.permission_matches(name, &entry.settings, &entry.endpoint) {
            return Ok(Vec::new());
        }
        entry.last_used = Instant::now();
        if !entry.session.needs_discovery()
            && let Some(definitions) = slot.advertised(self.lease)
        {
            return Ok(definitions);
        }
        slot.withdraw();
        let result = timeout(DISCOVERY_TIMEOUT, entry.session.definitions(cancellation)).await;
        let connected = entry.session.is_connected();
        let definitions = result
            .map_err(|_| "MCP tool discovery timed out".to_owned())?
            .map_err(|error| error.to_string())?;
        if !self.permission_matches(name, &entry.settings, &entry.endpoint) {
            return Ok(Vec::new());
        }
        self.record(name, settings, connected, None);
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
                        Err(error) => self.record(&name, &settings, false, Some(error)),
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
            entry.last_used = Instant::now();
            let settings = &entry.settings;
            let endpoint = &entry.endpoint;
            let result = entry
                .session
                .call_advertised_if(name, arguments, context, cancellation, || {
                    self.permission_matches(server, settings, endpoint)
                })
                .await;
            entry.last_used = Instant::now();
            let message = result.as_ref().err().map(ToString::to_string);
            self.record(server, settings, entry.session.is_connected(), message);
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
