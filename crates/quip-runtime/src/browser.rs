use crate::{
    Result, RuntimeError, SettingsError, SettingsStore,
    settings::{AgentTables, AgentsRead},
};
use quip_agent::executor::{BrowserFuture, BrowserTools, Cause, permission_refusal};
use quip_tools::{
    ToolError, ToolResult,
    native::{Cancellation, ToolContext, browser::LightpandaSession},
};
use quip_types::{AgentCapability, SessionId, ToolDefinition};
use serde_json::Value;
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{Mutex, OnceCell},
    task::JoinHandle,
    time::timeout,
};

/// A trusted, configured browser binary and the idle lifetime of a chat browser.
#[derive(Clone, Debug)]
pub struct LightpandaConfig {
    pub executable: PathBuf,
    pub idle_timeout: Duration,
}

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct Browsers {
    shared: Arc<Shared>,
    sessions: HashMap<SessionId, Arc<SessionBrowser>>,
    cleanup: Option<JoinHandle<()>>,
}

struct Shared {
    config: LightpandaConfig,
    settings: SettingsStore,
    agents_from_settings: bool,
    catalog: OnceCell<Vec<ToolDefinition>>,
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
                catalog: OnceCell::new(),
            }),
            sessions: HashMap::new(),
            cleanup: None,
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

    pub(crate) fn reap_idle(&mut self) {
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
                self.shared.catalog.get_or_try_init(|| async {
                    let mut browser = LightpandaSession::new(&self.shared.config.executable)?;
                    browser.definitions(cancellation).await.map(<[_]>::to_vec)
                }),
            );
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Vec::new(),
                catalog = discovered => match catalog {
                    Ok(Ok(catalog)) if self.shared.enabled() => catalog.clone(),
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

    /// Lightpanda's catalog is fixed, so only whether it is enabled and
    /// allowed matters.
    fn revision(&self) -> Option<u64> {
        self.shared.enabled().then_some(0)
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
