use crate::{
    Result, RuntimeError, SettingsError, SettingsStore,
    mcp::{PANEL_CONNECT_TIMEOUT, view},
    settings::{AgentTables, AgentsRead},
};
use quip_agent::executor::{BrowserFuture, BrowserTools, Cause, permission_refusal};
use quip_tools::{
    ToolError, ToolResult,
    native::{
        Cancellation, ToolContext,
        browser::{BrowserError, LIGHTPANDA_TOOL_PREFIX, LightpandaSession},
    },
};
use quip_types::{
    AgentCapability, McpConnectionState, McpServerRef, McpServerView, McpSessionAction, SessionId,
    ToolDefinition,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex as SyncMutex},
    time::Duration,
};
use tokio::{
    sync::Mutex,
    task::{JoinHandle, JoinSet},
    time::timeout,
};

/// A trusted, configured browser binary and the idle lifetime of a chat browser.
#[derive(Clone, Debug)]
pub struct LightpandaConfig {
    pub executable: PathBuf,
    pub idle_timeout: Duration,
}

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
/// How many chats' last catalog checks are remembered.
const MAX_TRACKED_ATTEMPTS: usize = 128;

pub(crate) struct Browsers {
    shared: Arc<Shared>,
    sessions: HashMap<SessionId, Arc<SessionBrowser>>,
    attempts: Attempts,
    cleanup: Option<JoinHandle<()>>,
    /// Catalog checks and browser closes that clients started. A stop
    /// aborts them.
    tasks: JoinSet<()>,
}

struct Shared {
    config: LightpandaConfig,
    settings: SettingsStore,
    agents_from_settings: bool,
    /// Held while the tool catalog is discovered.
    discovery: Mutex<()>,
    catalog: SyncMutex<Catalog>,
}

/// The daemon's Lightpanda tool catalog, which it discovers once unless a
/// client reconnects Lightpanda.
#[derive(Default)]
struct Catalog {
    tools: Option<Arc<[ToolDefinition]>>,
    /// Why the last discovery failed. A success, a reconnect or applying
    /// the enabled flag clears it.
    last_error: Option<String>,
    /// Discoveries running or waiting for one.
    checking: usize,
    /// The reconnects that cleared the catalog, which the revision reports
    /// so a waiting request discovers the tools again.
    generation: u64,
}

/// The last catalog check each chat started. The numbers increase across
/// the daemon, so a chat's number changes only with its own checks and a
/// retried reconnect from one chat is told apart from another chat's.
#[derive(Default)]
struct Attempts {
    chats: HashMap<SessionId, u64>,
    last: u64,
}

impl Attempts {
    /// The chat's last check, or 0 when it started none.
    fn get(&self, session: SessionId) -> u64 {
        self.chats.get(&session).copied().unwrap_or(0)
    }

    /// Numbers a new check for the chat. Past the limit, the chat whose last
    /// check is the oldest is forgotten and shows none.
    fn start(&mut self, session: SessionId) -> u64 {
        if self.chats.len() >= MAX_TRACKED_ATTEMPTS && !self.chats.contains_key(&session) {
            let oldest = self
                .chats
                .iter()
                .min_by_key(|(_, attempt)| **attempt)
                .map(|(chat, _)| *chat);
            if let Some(oldest) = oldest {
                self.chats.remove(&oldest);
            }
        }
        self.last += 1;
        self.chats.insert(session, self.last);
        self.last
    }
}

/// Counts a running or waiting discovery while it lives.
struct Checking(Arc<Shared>);

impl Checking {
    fn new(shared: &Arc<Shared>) -> Self {
        shared.catalog().checking += 1;
        Self(shared.clone())
    }
}

impl Drop for Checking {
    fn drop(&mut self) {
        self.0.catalog().checking -= 1;
    }
}

impl Browsers {
    /// `settings` are the daemon's settings readers.
    pub(crate) fn new(
        mut config: LightpandaConfig,
        settings: SettingsStore,
        agents_from_settings: bool,
    ) -> Result<Self> {
        if !config.executable.is_absolute() || config.idle_timeout.is_zero() {
            return Err(RuntimeError::State(
                "invalid Lightpanda configuration".into(),
            ));
        }
        match settings.load() {
            Ok(_) | Err(SettingsError::Missing) => {}
            Err(error) => return Err(settings_error(error)),
        }
        if let Ok(executable) = config.executable.canonicalize() {
            config.executable = executable;
        }
        Ok(Self {
            shared: Arc::new(Shared {
                config,
                settings,
                agents_from_settings,
                discovery: Mutex::new(()),
                catalog: SyncMutex::default(),
            }),
            sessions: HashMap::new(),
            attempts: Attempts::default(),
            cleanup: None,
            tasks: JoinSet::new(),
        })
    }

    pub(crate) fn session(&mut self, id: SessionId) -> Arc<dyn BrowserTools> {
        self.sessions
            .entry(id)
            .or_insert_with(|| {
                Arc::new(SessionBrowser {
                    shared: self.shared.clone(),
                    browser: Mutex::new(None),
                })
            })
            .clone()
    }

    pub(crate) fn has_sessions(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// Starts what a client's MCP request asks of Lightpanda for one chat.
    /// A view's connect checks the catalog only and starts no browser for
    /// the chat; it does not retry a failed check.
    pub(crate) fn act(&mut self, session: SessionId, action: &McpSessionAction) {
        if !self.shared.enabled() {
            if let McpSessionAction::Sync {
                server: McpServerRef::Lightpanda,
            } = action
                && let Some(browser) = self.sessions.get(&session).cloned()
            {
                self.tasks.spawn(close(browser));
            }
            return;
        }
        match action {
            McpSessionAction::View { connect: true, .. } => {
                let catalog = self.shared.catalog();
                let idle = catalog.tools.is_none()
                    && catalog.checking == 0
                    && catalog.last_error.is_none();
                drop(catalog);
                if idle {
                    self.check(session, None);
                }
            }
            McpSessionAction::Reconnect {
                server: McpServerRef::Lightpanda,
                expected_attempt,
            } => {
                // A retried request finds the check it started.
                if expected_attempt.is_some_and(|expected| expected < self.attempts.get(session)) {
                    return;
                }
                let mut catalog = self.shared.catalog();
                catalog.tools = None;
                catalog.last_error = None;
                catalog.generation += 1;
                drop(catalog);
                let browser = self.sessions.get(&session).cloned();
                self.check(session, browser);
            }
            McpSessionAction::Sync {
                server: McpServerRef::Lightpanda,
            } => {
                let mut catalog = self.shared.catalog();
                catalog.last_error = None;
                let idle = catalog.tools.is_none() && catalog.checking == 0;
                drop(catalog);
                if idle {
                    self.check(session, None);
                }
            }
            _ => {}
        }
    }

    /// Discovers the catalog in the background for up to the panel's
    /// connect timeout, after closing the chat's browser when given. The
    /// check counts as the chat's next attempt.
    fn check(&mut self, session: SessionId, browser: Option<Arc<SessionBrowser>>) {
        let checking = Checking::new(&self.shared);
        self.attempts.start(session);
        let shared = self.shared.clone();
        self.tasks.spawn(async move {
            let _checking = checking;
            if let Some(browser) = browser {
                close(browser).await;
            }
            let cancellation = Cancellation::new();
            if timeout(
                PANEL_CONNECT_TIMEOUT,
                Shared::discover(&shared, &cancellation),
            )
            .await
            .is_err()
            {
                shared.catalog().last_error = Some(BrowserError::Timeout.to_string());
            }
        });
    }

    /// Lightpanda as a chat's MCP view lists it. `source` is the settings
    /// file that names it. The state follows the daemon's catalog; the
    /// attempt is the chat's own last check.
    pub(crate) fn row(
        &self,
        session: SessionId,
        source: &str,
        unavailable: Option<&str>,
    ) -> McpServerView {
        let enabled = self.shared.switched_on();
        let catalog = self.shared.catalog();
        let state = view::derive_state(&view::Observed {
            enabled,
            unavailable,
            connecting: catalog.checking > 0,
            failure: catalog.last_error.as_deref(),
            connected: catalog.tools.as_ref().map(|_| true),
        });
        let tools = match (&state, &catalog.tools) {
            (McpConnectionState::Connected, Some(tools)) => tools
                .iter()
                .map(|tool| {
                    let name = tool
                        .name
                        .strip_prefix(LIGHTPANDA_TOOL_PREFIX)
                        .unwrap_or(&tool.name);
                    view::tool(name, &tool.description)
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut row = view::lightpanda(&self.shared.config.executable, source, enabled, state);
        row.attempt = self.attempts.get(session);
        row.tools = tools;
        row
    }

    pub(crate) fn reap_idle(&mut self) {
        while self.tasks.try_join_next().is_some() {}
        if self
            .cleanup
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        // Settings that cannot be read leave open browsers to their idle
        // timeout.
        let enabled = self.shared.switch().unwrap_or(true);
        let mut closed = Vec::new();
        self.sessions.retain(|_, session| {
            let Ok(mut open) = session.browser.try_lock() else {
                return true;
            };
            if open.as_ref().is_some_and(|browser| {
                !enabled || browser.idle_for() >= self.shared.config.idle_timeout
            }) {
                closed.extend(open.take());
            }
            open.is_some() || Arc::strong_count(session) > 1
        });
        if !closed.is_empty() {
            self.cleanup = Some(tokio::task::spawn_blocking(move || drop(closed)));
        }
    }

    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        self.tasks.shutdown().await;
        let sessions = std::mem::take(&mut self.sessions);
        let close = tokio::task::spawn_blocking(move || drop(sessions));
        let previous = if let Some(task) = self.cleanup.take() {
            task.await.map_err(|_| RuntimeError::WorkerStopped)
        } else {
            Ok(())
        };
        close.await.map_err(|_| RuntimeError::WorkerStopped)?;
        previous
    }
}

impl Shared {
    fn catalog(&self) -> std::sync::MutexGuard<'_, Catalog> {
        self.catalog.lock().expect("Lightpanda catalog lock")
    }

    /// The catalog, discovered unless it is known. A failed discovery is
    /// recorded; a cancelled one is not.
    async fn discover(
        shared: &Arc<Self>,
        cancellation: &Cancellation,
    ) -> Option<Arc<[ToolDefinition]>> {
        let _checking = Checking::new(shared);
        if let Some(tools) = shared.catalog().tools.clone() {
            return Some(tools);
        }
        let _discovery = shared.discovery.lock().await;
        if let Some(tools) = shared.catalog().tools.clone() {
            return Some(tools);
        }
        let discovered = async {
            let mut browser = LightpandaSession::new(&shared.config.executable)?;
            browser.definitions(cancellation).await.map(Arc::from)
        }
        .await;
        let mut catalog = shared.catalog();
        match discovered {
            Ok(tools) => {
                catalog.tools = Some(Arc::clone(&tools));
                catalog.last_error = None;
                Some(tools)
            }
            Err(BrowserError::Cancelled) => None,
            Err(error) => {
                catalog.last_error = Some(error.to_string());
                None
            }
        }
    }

    /// The saved `lightpanda` flag, without the agents' browser permission.
    /// Settings that cannot be read leave the switch last in force, as
    /// [`Shared::enabled`] does.
    fn switched_on(&self) -> bool {
        self.settings
            .agents_in_force()
            .is_ok_and(|tables| tables.lightpanda == Some(true))
    }

    /// Whether Lightpanda's tools are offered. Settings that cannot be read
    /// leave the switch and permissions last in force, so they neither offer
    /// nor withdraw the tools; a call is refused on its own.
    fn enabled(&self) -> bool {
        self.settings
            .agents_in_force()
            .is_ok_and(|tables| self.allows(tables))
    }

    fn allows(&self, tables: AgentTables) -> bool {
        tables.lightpanda == Some(true)
            && (!self.agents_from_settings || tables.agents.permissions.browser)
    }

    /// Reads only the Lightpanda switch and the agent permissions, so a
    /// problem elsewhere in the file leaves the browser as it was. No file
    /// means the defaults, which enable it. `Err` names the keys of agent
    /// tables that cannot be read.
    fn switch(&self) -> std::result::Result<bool, String> {
        match self.settings.load_agents() {
            AgentsRead::Ready { tables, .. } => Ok(self.allows(tables)),
            AgentsRead::Missing => Ok(true),
            AgentsRead::Held(keys) => Err(keys),
        }
    }

    /// The refusal of a call to `name` while the settings forbid it: the
    /// switch is off, the agent permissions turn browser tools off, or the
    /// agent tables cannot be read.
    fn refusal(&self, name: &str) -> Option<std::result::Result<ToolResult, ToolError>> {
        let cause = match self.settings.load_agents() {
            AgentsRead::Ready { tables, .. } if tables.lightpanda != Some(true) => {
                return Some(refusal("Lightpanda is disabled in global settings."));
            }
            AgentsRead::Ready { tables, .. } if !self.allows(tables) => Cause::Settings,
            AgentsRead::Ready { .. } | AgentsRead::Missing => return None,
            AgentsRead::Held(keys) => Cause::SettingsUnreadable(keys),
        };
        Some(Ok(permission_refusal(
            name,
            AgentCapability::Browser,
            &cause,
        )))
    }
}

struct SessionBrowser {
    shared: Arc<Shared>,
    browser: Mutex<Option<LightpandaSession>>,
}

impl BrowserTools for SessionBrowser {
    fn definitions<'a>(
        &'a self,
        cancellation: &'a Cancellation,
    ) -> BrowserFuture<'a, Vec<ToolDefinition>> {
        Box::pin(async move {
            if !self.shared.enabled() || cancellation.is_cancelled() {
                return Vec::new();
            }
            let discovered = timeout(
                DISCOVERY_TIMEOUT,
                Shared::discover(&self.shared, cancellation),
            );
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Vec::new(),
                catalog = discovered => match catalog {
                    Ok(Some(catalog)) if self.shared.enabled() => catalog.to_vec(),
                    _ => Vec::new(),
                }
            }
        })
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: &'a Value,
        context: &'a ToolContext,
        cancellation: &'a Cancellation,
    ) -> BrowserFuture<'a, std::result::Result<ToolResult, ToolError>> {
        Box::pin(async move {
            if let Some(refused) = self.shared.refusal(name) {
                return refused;
            }
            let mut open = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return refusal("Lightpanda was cancelled before dispatch."),
                open = self.browser.lock() => open,
            };
            if let Some(refused) = self.shared.refusal(name) {
                return refused;
            }
            if open.is_none() {
                match LightpandaSession::new(&self.shared.config.executable) {
                    Ok(browser) => *open = Some(browser),
                    Err(error) => return refusal(error.to_string()),
                }
            }
            let mut admitted = false;
            match open
                .as_mut()
                .expect("created browser")
                .call_if(name, arguments, context, cancellation, || {
                    admitted = self.shared.enabled();
                    admitted
                })
                .await
            {
                Ok(result) => Ok(result),
                Err(error) if admitted => Err(ToolError::Uncertain(error.to_string())),
                Err(error) => self
                    .shared
                    .refusal(name)
                    .unwrap_or_else(|| refusal(error.to_string())),
            }
        })
    }

    /// Whether Lightpanda is enabled and allowed, and how many reconnects
    /// cleared its catalog, which may then change.
    fn revision(&self) -> Option<u64> {
        self.shared
            .enabled()
            .then(|| self.shared.catalog().generation)
    }
}

/// Closes a chat's browser, after any call it is answering.
async fn close(browser: Arc<SessionBrowser>) {
    let open = browser.browser.lock().await.take();
    if let Some(open) = open {
        let _ = tokio::task::spawn_blocking(move || drop(open)).await;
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
