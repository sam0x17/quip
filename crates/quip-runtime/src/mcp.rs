use crate::{
    Result, RuntimeError, SettingsError, SettingsStore,
    settings::{AgentsRead, McpServerSettings},
};
use quip_agent::executor::{Cause, ExternalToolFuture, ExternalTools, permission_refusal};
use quip_tools::{
    ToolError, ToolResult,
    native::{
        Cancellation, ToolContext,
        mcp::{McpEndpoint, McpSession},
    },
};
use quip_types::{
    AgentCapability, AgentPermissions, McpServerStatus, RunLease, SessionId, ToolDefinition,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Mutex as SyncMutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::timeout,
};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OPEN_SERVERS: usize = 64;
const MAX_TRACKED_CHATS: usize = 128;
const NOT_ADVERTISED: &str = "MCP tool was not advertised for this run.";

type ServerSettings = BTreeMap<String, McpServerSettings>;

/// Chats that have used an enabled server, shared with their turns'
/// adapters. A chat with nothing enabled has no entry, so the daemon's reap
/// tick stays off.
type Chats = Arc<SyncMutex<HashMap<SessionId, Arc<Chat>>>>;

pub(crate) struct McpServers {
    settings: SettingsStore,
    agents_from_settings: bool,
    chats: Chats,
    /// Notified when a turn adds a chat, so the daemon starts its reap tick.
    added: Arc<Notify>,
    server_admission: Arc<Semaphore>,
    cleanup: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Chat {
    connections: Mutex<BTreeMap<String, ServerSession>>,
    health: SyncMutex<BTreeMap<String, Health>>,
}

struct ServerSession {
    settings: McpServerSettings,
    endpoint: McpEndpoint,
    session: McpSession,
    advertised: Option<RunLease>,
    definitions: Vec<ToolDefinition>,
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
    chats: Chats,
    session: SessionId,
    /// This chat's entry, added the first time a definition list finds a
    /// server enabled.
    chat: OnceLock<Arc<Chat>>,
    added: Arc<Notify>,
    lease: RunLease,
    environment: Vec<(OsString, OsString)>,
    server_admission: Arc<Semaphore>,
}

impl McpServers {
    /// `settings` are the daemon's settings readers. `added` is notified
    /// each time a turn adds a chat to the table.
    pub(crate) fn new(
        settings: SettingsStore,
        agents_from_settings: bool,
        added: Arc<Notify>,
    ) -> Self {
        Self {
            settings,
            agents_from_settings,
            chats: Chats::default(),
            added,
            server_admission: Arc::new(Semaphore::new(MAX_OPEN_SERVERS)),
            cleanup: None,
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
        Arc::new(TurnTools {
            ephemeral,
            settings: self.settings.clone(),
            agents_from_settings: self.agents_from_settings,
            chats: self.chats.clone(),
            session,
            chat: OnceLock::new(),
            added: self.added.clone(),
            lease,
            environment: environment.to_vec(),
            server_admission: self.server_admission.clone(),
        })
    }

    fn chats(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Arc<Chat>>> {
        self.chats.lock().expect("MCP chats lock")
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
            };
            let mut latest = None;
            if status.enabled {
                for chat in self.chats().values() {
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

    pub(crate) fn reap(&mut self) {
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
        let mut closed = Vec::new();
        self.chats().retain(|_, chat| {
            let Ok(mut connections) = chat.connections.try_lock() else {
                return true;
            };
            let removed: Vec<_> = connections
                .iter()
                .filter_map(|(name, open)| {
                    (settings.get(name) != Some(&open.settings)
                        || open.last_used.elapsed() >= IDLE_TIMEOUT)
                        .then_some(name.clone())
                })
                .collect();
            let mut health = chat.health.lock().expect("MCP health lock");
            for name in removed {
                closed.extend(connections.remove(&name));
                if let Some(status) = health.get_mut(&name) {
                    status.connected = false;
                }
            }
            health.retain(|name, status| {
                settings.get(name) == Some(&status.settings)
                    && status.observed.elapsed() < IDLE_TIMEOUT
            });
            !health.is_empty() || !connections.is_empty() || Arc::strong_count(chat) > 1
        });
        if !closed.is_empty() {
            self.cleanup = Some(tokio::task::spawn_blocking(move || drop(closed)));
        }
    }

    pub(crate) async fn shutdown(&mut self) -> Result<()> {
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

impl TurnTools {
    /// This chat's entry, added to the shared table on first use. `None` while
    /// the table is full; the daemon's reap tick frees entries of idle chats.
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
        Some(self.chat.get_or_init(|| chat))
    }

    /// Whether the agent permissions in force allow MCP tools, which need
    /// full access. Settings that cannot be read leave those last in force,
    /// so they neither offer nor withdraw a tool; a call refuses on its own.
    fn allowed(&self) -> bool {
        !self.agents_from_settings
            || self
                .settings
                .agents_in_force()
                .is_ok_and(|tables| tables.agents.permissions == quip_types::AgentPermissions::FULL)
    }

    fn permission_matches(
        &self,
        name: &str,
        settings: &McpServerSettings,
        endpoint: &McpEndpoint,
    ) -> bool {
        if !self.allowed() {
            return false;
        }
        let Ok(servers) = load_servers(&self.settings) else {
            return false;
        };
        servers.get(name).is_some_and(|live| {
            live.enabled()
                && live == settings
                && live
                    .endpoint(&self.environment)
                    .is_ok_and(|live| &live == endpoint)
        })
    }

    fn record(
        &self,
        chat: &Chat,
        name: &str,
        settings: &McpServerSettings,
        connected: bool,
        error: Option<String>,
    ) {
        chat.health.lock().expect("MCP health lock").insert(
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

    async fn server_definitions(
        &self,
        chat: &Chat,
        name: &str,
        settings: &McpServerSettings,
        cancellation: &Cancellation,
    ) -> std::result::Result<Vec<ToolDefinition>, String> {
        let endpoint = settings
            .chat_endpoint(name, &self.environment)
            .map_err(|error| error.to_string())?;
        let mut connections = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(Vec::new()),
            connections = chat.connections.lock() => connections,
        };
        if !connections
            .get(name)
            .is_some_and(|open| open.settings == *settings && open.endpoint == endpoint)
        {
            if let Some(previous) = connections.remove(name) {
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
            connections.insert(
                name.to_owned(),
                ServerSession {
                    settings: settings.clone(),
                    endpoint,
                    session,
                    advertised: None,
                    definitions: Vec::new(),
                    last_used: Instant::now(),
                    _admission: admission,
                },
            );
        }
        let open = connections.get_mut(name).expect("MCP session created");
        if !self.permission_matches(name, &open.settings, &open.endpoint) {
            return Ok(Vec::new());
        }
        open.last_used = Instant::now();
        if open.advertised == Some(self.lease) && !open.session.needs_discovery() {
            return Ok(open.definitions.clone());
        }
        open.advertised = None;
        let result = timeout(DISCOVERY_TIMEOUT, open.session.definitions(cancellation)).await;
        let connected = open.session.is_connected();
        let definitions = result
            .map_err(|_| "MCP tool discovery timed out".to_owned())?
            .map_err(|error| error.to_string())?;
        if !self.permission_matches(name, &open.settings, &open.endpoint) {
            return Ok(Vec::new());
        }
        self.record(chat, name, settings, connected, None);
        open.advertised = Some(self.lease);
        open.definitions.clone_from(&definitions);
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
                        Err(error) => self.record(chat, &name, &settings, false, Some(error)),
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
            let mut connections = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return refusal("MCP request was cancelled before dispatch."),
                connections = chat.connections.lock() => connections,
            };
            let Some(open) = connections.get_mut(server) else {
                return refusal(NOT_ADVERTISED);
            };
            if open.advertised != Some(self.lease)
                || !open
                    .definitions
                    .iter()
                    .any(|definition| definition.name == name)
                || !self.permission_matches(server, &open.settings, &open.endpoint)
            {
                return refusal("MCP tool configuration changed or access was disabled.");
            }
            open.last_used = Instant::now();
            let settings = &open.settings;
            let endpoint = &open.endpoint;
            let result = open
                .session
                .call_advertised_if(name, arguments, context, cancellation, || {
                    self.permission_matches(server, settings, endpoint)
                })
                .await;
            open.last_used = Instant::now();
            let message = result.as_ref().err().map(ToString::to_string);
            self.record(chat, server, settings, open.session.is_connected(), message);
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
