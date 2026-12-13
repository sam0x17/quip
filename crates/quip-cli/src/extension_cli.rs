use clap::Subcommand;
use quip_runtime::{RuntimePaths, SettingsError, SettingsStore};
use quip_types::{ClientAction, ServerResult};
use serde_json::{Value, json};
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub(crate) enum ExtensionAction {
    /// List configured extension names, commands, and enabled settings.
    List,
    /// Show how many chats run a process, the latest manifest, and the latest error.
    Status {
        /// Show the extensions of one name: the global one and each project's.
        name: Option<String>,
    },
    /// Enable a configured extension.
    Enable { name: String },
    /// Disable a configured extension. Running processes stop at the next check.
    Disable { name: String },
}

pub(crate) async fn run(paths: RuntimePaths, action: ExtensionAction) -> Result<()> {
    let output = match action {
        ExtensionAction::List => list(&SettingsStore::open(&paths.config)?)?,
        ExtensionAction::Status { name } => status(&paths, name.as_deref()).await?,
        ExtensionAction::Enable { name } => set_enabled(&paths, &name, true)?,
        ExtensionAction::Disable { name } => set_enabled(&paths, &name, false)?,
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn list(store: &SettingsStore) -> Result<Value> {
    let entries = match store.load() {
        Ok(snapshot) => snapshot
            .settings
            .extensions
            .iter()
            .map(|(name, extension)| {
                json!({
                    "name": name,
                    "enabled": extension.enabled,
                    "command": extension.command,
                    "args": extension.args,
                    "timeout_seconds": extension.timeout_seconds,
                })
            })
            .collect(),
        Err(SettingsError::Missing) => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    Ok(Value::Array(entries))
}

async fn status(paths: &RuntimePaths, name: Option<&str>) -> Result<Value> {
    let response = tokio::time::timeout(Duration::from_secs(5), async {
        let mut client = crate::exit::connect(paths).await?;
        Ok::<_, Box<dyn std::error::Error>>(client.request(ClientAction::GetExtensionStatus).await?)
    })
    .await
    .map_err(|_| "timed out waiting for extension status from the daemon")??;
    let ServerResult::ExtensionStatuses(extensions) = response else {
        return Err("daemon returned the wrong extension status response".into());
    };
    match name {
        // A project extension can share its name with the global one and
        // with other projects' extensions, so every row of the name is shown.
        Some(name) => {
            let extensions: Vec<_> = extensions
                .into_iter()
                .filter(|extension| extension.name == name)
                .collect();
            if extensions.is_empty() {
                return Err("unknown extension".into());
            }
            Ok(serde_json::to_value(extensions)?)
        }
        None => Ok(serde_json::to_value(extensions)?),
    }
}

fn set_enabled(paths: &RuntimePaths, name: &str, enabled: bool) -> Result<Value> {
    let store = SettingsStore::open(&paths.config)?;
    let mut snapshot = store.load()?;
    let extension = snapshot
        .settings
        .extensions
        .get_mut(name)
        .ok_or("unknown extension")?;
    let stamp = if extension.enabled == enabled {
        snapshot.stamp
    } else {
        extension.enabled = enabled;
        store.update(&snapshot.stamp, snapshot.settings)?.stamp
    };
    Ok(json!({"name": name, "enabled": enabled, "settings_revision": stamp.revision}))
}
