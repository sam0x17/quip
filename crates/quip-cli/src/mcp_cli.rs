use clap::Subcommand;
use quip_runtime::{Client, RuntimePaths, SettingsError, SettingsSnapshot, SettingsStore};
use quip_types::{ClientAction, McpTransport, ServerResult};
use serde_json::{Value, json};
use std::{fmt, time::Duration};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub(crate) enum McpAction {
    /// List saved MCP server names, transports, and enabled settings.
    List,
    /// Show daemon connections and the latest error, if any.
    Status {
        /// Show one configured server.
        name: Option<String>,
    },
    /// Enable a configured server.
    Enable { name: String },
    /// Disable a configured server.
    Disable { name: String },
}

pub(crate) async fn run(paths: RuntimePaths, action: McpAction) -> Result<()> {
    let output = match action {
        McpAction::List => list(&SettingsStore::open(&paths.config)?)?,
        McpAction::Status { name } => status(&paths, name.as_deref()).await?,
        McpAction::Enable { name } => set_enabled(&paths, &name, true)?,
        McpAction::Disable { name } => set_enabled(&paths, &name, false)?,
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn list(store: &SettingsStore) -> Result<Value> {
    let entries = match store.load() {
        Ok(snapshot) => snapshot
            .settings
            .mcp
            .servers
            .into_iter()
            .map(|(name, server)| saved_entry(&name, server.transport(), server.enabled()))
            .collect(),
        Err(SettingsError::Missing) => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    Ok(Value::Array(entries))
}

async fn status(paths: &RuntimePaths, name: Option<&str>) -> Result<Value> {
    let response = tokio::time::timeout(Duration::from_secs(5), async {
        Client::connect(paths)
            .await?
            .request(ClientAction::GetMcpStatus)
            .await
    })
    .await
    .map_err(|_| "timed out waiting for MCP status from the daemon")??;
    let ServerResult::McpStatuses(servers) = response else {
        return Err("daemon returned the wrong MCP status response".into());
    };
    match name {
        Some(name) => {
            let server = servers
                .into_iter()
                .find(|server| server.name == name)
                .ok_or("unknown MCP server")?;
            Ok(serde_json::to_value(server)?)
        }
        None => Ok(serde_json::to_value(servers)?),
    }
}

fn set_enabled(paths: &RuntimePaths, name: &str, enabled: bool) -> Result<Value> {
    let store = SettingsStore::open(&paths.config)?;
    let saved = save_enabled(&store, name, enabled)?;
    let transport = saved
        .settings
        .mcp
        .servers
        .get(name)
        .ok_or(EnableError::UnknownServer)?
        .transport();
    let mut entry = saved_entry(name, transport, enabled);
    entry["settings_revision"] = json!(saved.stamp.revision);
    Ok(entry)
}

/// Why an MCP enabled flag was not saved.
#[derive(Debug)]
pub(crate) enum EnableError {
    UnknownServer,
    Settings(SettingsError),
}

impl fmt::Display for EnableError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownServer => formatter.write_str("unknown MCP server"),
            Self::Settings(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for EnableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Settings(error) => Some(error),
            _ => None,
        }
    }
}

impl From<SettingsError> for EnableError {
    fn from(error: SettingsError) -> Self {
        Self::Settings(error)
    }
}

/// Saves whether one configured MCP server is enabled in the global settings
/// and returns the snapshot that holds the flag. Only that leaf changes, so
/// comments and other keys stay; a flag that already has the value is not
/// written. When another writer saved between the read and the write, the file
/// is read again and the write retried once, since setting the flag twice is
/// harmless.
pub(crate) fn save_enabled(
    store: &SettingsStore,
    name: &str,
    enabled: bool,
) -> std::result::Result<SettingsSnapshot, EnableError> {
    save_enabled_with(store, name, enabled, || {})
}

/// [`save_enabled`] with a hook that runs before each write, so tests can save
/// a competing edit first.
fn save_enabled_with(
    store: &SettingsStore,
    name: &str,
    enabled: bool,
    mut before_write: impl FnMut(),
) -> std::result::Result<SettingsSnapshot, EnableError> {
    let mut retried = false;
    loop {
        let mut snapshot = store.load()?;
        let server = snapshot
            .settings
            .mcp
            .servers
            .get_mut(name)
            .ok_or(EnableError::UnknownServer)?;
        if server.enabled() == enabled {
            return Ok(snapshot);
        }
        server.set_enabled(enabled);
        before_write();
        match store.update(&snapshot.stamp, snapshot.settings) {
            Err(SettingsError::Conflict) if !retried => retried = true,
            result => return Ok(result?),
        }
    }
}

fn saved_entry(name: &str, transport: McpTransport, enabled: bool) -> Value {
    json!({"name": name, "transport": transport, "enabled": enabled})
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::Settings;

    const DOCUMENT: &str = r#"# Shared by every chat
schema_version = 1
revision = 0
system_prompt = "Keep this prompt"
lightpanda_executable = "/bin/true" # checked build

[execution]
mode = "journal_only"

# Off until reviewed
[mcp.servers.notes]
transport = "stdio"
enabled = false # switched from /mcp
executable = "/bin/sh"
cwd = "/tmp"

[mcp.servers.remote]
transport = "streamable_http"
enabled = true
url = "https://example.invalid/mcp"
"#;

    fn store(root: &std::path::Path, document: &str) -> SettingsStore {
        let store = SettingsStore::open(root.join("config")).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        store.update_document(&initial.stamp, document).unwrap();
        store
    }

    fn edit_prompt(store: &SettingsStore, prompt: &str) {
        let current = store.load().unwrap();
        let mut settings = current.settings;
        settings.system_prompt = prompt.into();
        store.update(&current.stamp, settings).unwrap();
    }

    #[test]
    fn saving_a_server_flag_changes_only_that_leaf() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), DOCUMENT);
        let saved = save_enabled(&store, "notes", true).unwrap();
        assert_eq!(saved.stamp, store.load().unwrap().stamp);
        assert_eq!(saved.stamp.revision, 2);
        assert_eq!(
            saved.toml,
            DOCUMENT
                .replace("revision = 0", "revision = 2")
                .replace("enabled = false # switched", "enabled = true # switched")
        );

        let again = save_enabled(&store, "notes", true).unwrap();
        assert_eq!(again.stamp, saved.stamp);
        let off = save_enabled(&store, "remote", false).unwrap();
        assert_eq!(off.stamp.revision, 3);
        assert!(!off.settings.mcp.servers["remote"].enabled());
        assert!(off.settings.mcp.servers["notes"].enabled());
    }

    #[test]
    fn a_competing_save_is_read_again_and_the_flag_written_once_more() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), DOCUMENT);
        let mut writes = 0;
        let saved = save_enabled_with(&store, "notes", true, || {
            writes += 1;
            if writes == 1 {
                edit_prompt(&store, "Saved by another client");
            }
        })
        .unwrap();
        assert_eq!(writes, 2);
        assert_eq!(saved.stamp, store.load().unwrap().stamp);
        assert_eq!(saved.stamp.revision, 3);
        assert_eq!(saved.settings.system_prompt, "Saved by another client");
        assert!(saved.settings.mcp.servers["notes"].enabled());
        assert!(saved.toml.contains("enabled = true # switched from /mcp"));

        let mut writes = 0;
        let error = save_enabled_with(&store, "remote", false, || {
            writes += 1;
            edit_prompt(&store, &format!("Saved by another client {writes}"));
        })
        .unwrap_err();
        assert_eq!(writes, 2);
        assert!(matches!(
            error,
            EnableError::Settings(SettingsError::Conflict)
        ));
        let current = store.load().unwrap();
        assert!(current.settings.mcp.servers["remote"].enabled());
        assert_eq!(current.settings.system_prompt, "Saved by another client 2");
    }

    #[test]
    fn an_unknown_server_or_missing_file_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), DOCUMENT);
        let before = store.load().unwrap();
        let error = save_enabled(&store, "missing", true).unwrap_err();
        assert!(matches!(error, EnableError::UnknownServer));
        assert_eq!(error.to_string(), "unknown MCP server");
        assert_eq!(store.load().unwrap().toml, before.toml);

        let empty = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(empty.path().join("config")).unwrap();
        let error = save_enabled(&store, "notes", false).unwrap_err();
        assert!(matches!(
            error,
            EnableError::Settings(SettingsError::Missing)
        ));
        assert_eq!(error.to_string(), SettingsError::Missing.to_string());
        assert!(!empty.path().join("config").exists());
    }
}
