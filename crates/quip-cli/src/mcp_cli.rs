use clap::Subcommand;
use quip_runtime::{RuntimePaths, SettingsError, SettingsStore};
use quip_types::{ClientAction, McpTransport, ServerResult};
use serde_json::{Value, json};
use std::time::Duration;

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
        let mut client = crate::exit::connect(paths).await?;
        Ok::<_, Box<dyn std::error::Error>>(client.request(ClientAction::GetMcpStatus).await?)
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
    let mut snapshot = store.load()?;
    let server = snapshot
        .settings
        .mcp
        .servers
        .get_mut(name)
        .ok_or("unknown MCP server")?;
    let transport = server.transport();
    let stamp = if server.enabled() == enabled {
        snapshot.stamp
    } else {
        server.set_enabled(enabled);
        store.update(&snapshot.stamp, snapshot.settings)?.stamp
    };
    let mut entry = saved_entry(name, transport, enabled);
    entry["settings_revision"] = json!(stamp.revision);
    Ok(entry)
}

fn saved_entry(name: &str, transport: McpTransport, enabled: bool) -> Value {
    json!({"name": name, "transport": transport, "enabled": enabled})
}
