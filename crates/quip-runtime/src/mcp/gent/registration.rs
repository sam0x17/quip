//! Automatic chat registration uses the same native binding as a later
//! model call. Never send a session ID to a server selected by name alone.
use super::{Discovery, McpServerSettings};
use crate::mcp::Slot;
use crate::{SettingsError, SettingsStamp, SettingsStore, settings::AgentsRead};
use quip_agent::bridge::StoredArtifacts;
use quip_store::BlobStore;
use quip_tools::{
    Cancellation, ObserverFuture, ProcessObserver, ToolContext, ToolError, ToolResult,
    mcp::McpSession,
};
use quip_types::{
    AgentPermissions, ContentBlock, GentFileStamp as FileStamp, ProcessIdentity, SessionId,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{io::AsyncReadExt, process::Command, sync::Semaphore, time::timeout};

const IDENTITY: &str = "mcp__gent__gent_identity";
const REGISTER: &str = "mcp__gent__gent_register";

/// Node status includes the discovery catalog, bounded by Gent at 8 MiB.
const STATUS_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct Status {
    chat_discovery: bool,
    enabled: bool,
}

/// Only retain identity and change stamps. Neither the discovery catalog
/// nor the Gent configuration belongs in a chat's tools or journal.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Registration {
    target: Target,
    // Every settings edit invalidates an in-flight permission check, but
    // unrelated edits cannot undo an already confirmed native binding.
    policy: Option<SettingsStamp>,
}

#[derive(Clone, PartialEq, Eq)]
struct Target {
    discovery: Discovery,
    server: McpServerSettings,
    binary: FileStamp,
    node_config: FileStamp,
    profile: PathBuf,
    database: Option<Database>,
}

// Gent can replace its database without changing the executable or node
// configuration. Its ordinary transactions change size and timestamps, so
// compare the file identity only. Never open the database.
#[derive(Clone, PartialEq, Eq)]
struct Database {
    device: u64,
    inode: u64,
    created: Option<SystemTime>,
}

/// A failed probe cannot authorize a registration. It also says nothing
/// about which chats the node has already registered.
pub(in crate::mcp) struct Unavailable;

impl Discovery {
    pub(in crate::mcp) fn candidate(&self, settings: &SettingsStore) -> Option<Registration> {
        let (mcp, profile, policy) = match settings.load_cached() {
            Ok(snapshot) if snapshot.settings.agents.permissions == AgentPermissions::FULL => (
                snapshot.settings.mcp.clone(),
                snapshot.origin.clone(),
                Some(snapshot.stamp.clone()),
            ),
            // An owner who has never changed a setting still gets the built-in
            // server. Honor the settings reader's grace period during edits.
            Err(SettingsError::Missing)
                if matches!(settings.load_agents(), AgentsRead::Missing) =>
            {
                (
                    settings.read_mcp().ok()?,
                    settings.requested().canonicalize().ok()?,
                    None,
                )
            }
            _ => return None,
        };
        let mut server = self.server(true)?;
        let McpServerSettings::Stdio {
            executable,
            inherit_environment,
            ..
        } = &mut server
        else {
            return None;
        };
        let binary = fs::symlink_metadata(executable).ok()?;
        if let Some(explicit) = mcp.servers.get("gent") {
            // The managed install also names the four variables that
            // Quip overrides unconditionally. No other differences allowed.
            let McpServerSettings::Stdio {
                inherit_environment: Some(vars),
                ..
            } = explicit
            else {
                return None;
            };
            if !vars.iter().all(|var| {
                matches!(
                    var.as_str(),
                    "HOME"
                        | "QUIP_SESSION_ID"
                        | "QUIP_HOME"
                        | "QUIP_CONFIG_HOME"
                        | "QUIP_MCP_SCOPE"
                )
            }) {
                return None;
            }
            *inherit_environment = Some(vars.clone());
            if explicit != &server {
                return None;
            }
        } else if !mcp.auto_gent {
            return None;
        }

        // Require an existing private node. Only Gent reads its configuration.
        let config = fs::symlink_metadata(self.node.join("config.toml")).ok()?;
        if !config.is_file()
            || config.nlink() != 1
            || config.uid() != rustix::process::geteuid().as_raw()
            || config.mode() & 0o077 != 0
        {
            return None;
        }
        let database = match fs::symlink_metadata(self.node.join("state.sqlite3")) {
            Ok(file) if file.is_file() => Some(Database {
                device: file.dev(),
                inode: file.ino(),
                created: file.created().ok(),
            }),
            // Keep supporting installations with a different storage layout.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            _ => return None,
        };
        Some(Registration {
            target: Target {
                discovery: self.clone(),
                server,
                binary: binary.into(),
                node_config: config.into(),
                profile,
                database,
            },
            policy,
        })
    }

    pub(in crate::mcp) async fn registration(
        &self,
        settings: &SettingsStore,
    ) -> Result<Option<Registration>, Unavailable> {
        let Some(candidate) = self.candidate(settings) else {
            return Ok(None);
        };
        let enabled = timeout(Duration::from_secs(3), candidate.opted_in())
            .await
            .ok()
            .flatten()
            .ok_or(Unavailable)?;
        if !enabled {
            return Ok(None);
        }
        if self.candidate(settings).as_ref() != Some(&candidate) {
            return Err(Unavailable);
        }
        Ok(Some(candidate))
    }
}

impl Registration {
    pub(super) fn binary(&self) -> FileStamp {
        self.target.binary
    }

    pub(super) fn matches(&self, server: &McpServerSettings) -> bool {
        &self.target.server == server
    }

    pub(super) fn paths(&self) -> (&Path, &Path) {
        let McpServerSettings::Stdio {
            executable, cwd, ..
        } = &self.target.server
        else {
            unreachable!("native registration requires stdio")
        };
        (executable, cwd)
    }

    pub(in crate::mcp) fn same_target(&self, other: &Self) -> bool {
        self.target == other.target
    }

    async fn opted_in(&self) -> Option<bool> {
        let McpServerSettings::Stdio {
            executable, cwd, ..
        } = &self.target.server
        else {
            return None;
        };
        let mut command = Command::new(executable);
        command.env_clear();
        if let Some(home) = &self.target.discovery.home {
            command.env("HOME", home);
        }
        let mut child = command
            .current_dir(cwd)
            .arg("--home")
            .arg(cwd)
            .args(["--json", "node", "discovery", "status"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()?
            .take(STATUS_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() > STATUS_BYTES || !child.wait().await.ok()?.success() {
            return None;
        }
        let status: Status = serde_json::from_slice(&bytes).ok()?;
        Some(status.chat_discovery && status.enabled)
    }

    pub(in crate::mcp) async fn register<F: Future<Output = bool>>(
        &self,
        session: SessionId,
        state_dir: &Path,
        config_dir: &Path,
        slot: Option<&Slot>,
        admission: &Semaphore,
        eligible: impl Fn() -> F,
    ) -> bool {
        timeout(
            Duration::from_secs(8),
            self.bind(session, state_dir, config_dir, slot, admission, eligible),
        )
        .await
        .is_ok_and(|result| result.is_some())
    }

    async fn bind<F: Future<Output = bool>>(
        &self,
        session: SessionId,
        state_dir: &Path,
        config_dir: &Path,
        slot: Option<&Slot>,
        admission: &Semaphore,
        eligible: impl Fn() -> F,
    ) -> Option<()> {
        if !state_dir.is_absolute() || config_dir != self.target.profile {
            return None;
        }
        let settings = SettingsStore::open(config_dir).ok()?;
        let current = || {
            !slot.is_some_and(Slot::retired)
                && self.target.discovery.candidate(&settings).as_ref() == Some(self)
        };
        if !current() || !eligible().await || !current() {
            return None;
        }
        let mut context = ToolContext {
            cwd: self.target.discovery.node.clone(),
            shell: PathBuf::new(),
            exec_helper: PathBuf::new(),
            environment: Vec::new(),
            limits: Default::default(),
            artifacts: Arc::new(StoredArtifacts(Arc::new(BlobStore::in_memory()))),
            process_observer: Arc::new(NoShell),
            jobs: None,
        };
        if let Some(home) = &self.target.discovery.home {
            context.environment.push(("HOME".into(), home.into()));
        }
        context.set_session_id(&session.to_string());
        context.set_quip_dirs(state_dir, config_dir);
        let endpoint = self.target.server.endpoint(&context.environment).ok()?;
        // A Gent server that has handled a tool owns this chat's binding
        // until it exits. Reuse that exact session without changing its
        // advertisements, keeping it alive or waiting behind a model call.
        let mut open = slot.map(|slot| slot.open.try_lock()).transpose().ok()?;
        let cancellation = Cancellation::new();
        let _permit;
        let mut temporary;
        let client = if let Some(entry) = open.as_mut().and_then(|guard| guard.as_mut()) {
            if entry.config != self.target.server || entry.endpoint != endpoint {
                return None;
            }
            &mut entry.session
        } else {
            _permit = admission.try_acquire().ok()?;
            temporary = McpSession::new("gent".into(), endpoint).ok()?;
            temporary.definitions(&cancellation).await.ok()?;
            &mut temporary
        };
        if !client
            .offered_tools()
            .any(|pair| pair == (IDENTITY, "gent_identity"))
            || !client
                .offered_tools()
                .any(|pair| pair == (REGISTER, "gent_register"))
        {
            return None;
        }
        // The handshake or identity read can race a change to the chat's
        // flags, its project, or an archive in a second terminal.
        if !eligible().await {
            return None;
        }
        let identity = client
            .call_advertised_if(IDENTITY, &json!({}), &context, &cancellation, current)
            .await
            .ok()?;
        // A revoked, unavailable or busy binding must never become a
        // registration attempt. Only the native first-use refusal qualifies.
        if !identity.is_error {
            return confirmed(&identity);
        }
        if !matches!(identity.content.as_slice(), [ContentBlock::Text { text, .. }] if text == "register this connection first")
        {
            return None;
        }
        if !eligible().await {
            return None;
        }
        let result = client
            .call_advertised_if(
                REGISTER,
                &json!({"provider": "quip"}),
                &context,
                &cancellation,
                current,
            )
            .await
            .ok()?;
        confirmed(&result)
    }
}

fn confirmed(result: &ToolResult) -> Option<()> {
    let [ContentBlock::Text { text, .. }] = result.content.as_slice() else {
        return None;
    };
    let value: Value = serde_json::from_str(text).ok()?;
    let agent = &value["agent"];
    (!result.is_error
        && value["access_route"]["mode"] == "native_stdio"
        && agent["provider"] == "quip"
        && agent["revoked"] == false
        && agent["id"].as_str().is_some_and(|id| !id.is_empty()))
    .then_some(())
}

pub(super) struct NoShell;

impl ProcessObserver for NoShell {
    fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async { Err(ToolError::Refused("No shell in chat discovery".into())) })
    }
}
