use clap::Subcommand;
use quip_runtime::{RuntimePaths, Settings, SettingsError, SettingsSnapshot, SettingsStore};
use quip_types::{ClientAction, McpServerRef, McpTransport, ServerResult};
use serde_json::{Value, json};
use std::{fmt, time::Duration};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub(crate) enum McpAction {
    /// List saved MCP server names, transports, and enabled settings.
    List,
    /// Show daemon connections and the latest error, if any.
    Status {
        /// Show the servers of one name: the global one and each project's.
        name: Option<String>,
    },
    /// Serve image and song tools over stdio with ComfyUI or ACE Music (<https://acemusic.ai>).
    Media(crate::media::Options),
    /// Enable a configured server.
    Enable { name: String },
    /// Disable a configured server.
    Disable { name: String },
}

pub(crate) async fn run(paths: RuntimePaths, action: McpAction) -> Result<()> {
    let output = match action {
        McpAction::Media(_) => unreachable!("media runs before profile discovery"),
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
        // A project server can share its name with the global server and
        // with other projects' servers, so every row of the name is shown.
        Some(name) => {
            let servers: Vec<_> = servers
                .into_iter()
                .filter(|server| server.name == name)
                .collect();
            if servers.is_empty() {
                return Err("unknown MCP server".into());
            }
            Ok(serde_json::to_value(servers)?)
        }
        None => Ok(serde_json::to_value(servers)?),
    }
}

fn set_enabled(paths: &RuntimePaths, name: &str, enabled: bool) -> Result<Value> {
    let store = SettingsStore::open(&paths.config)?;
    let saved = save_enabled(&store, &McpServerRef::Configured(name.to_owned()), enabled)?;
    let transport = match saved.settings.mcp.servers.get(name) {
        Some(server) => server.transport(),
        None if name == "gent" => McpTransport::Stdio,
        None => return Err(EnableError::UnknownServer.into()),
    };
    let mut entry = saved_entry(name, transport, enabled);
    entry["settings_revision"] = json!(saved.stamp.revision);
    Ok(entry)
}

/// Why an MCP enabled flag was not saved.
#[derive(Debug)]
pub(crate) enum EnableError {
    UnknownServer,
    NoLightpandaExecutable,
    Settings(SettingsError),
}

impl fmt::Display for EnableError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownServer => formatter.write_str("unknown MCP server"),
            Self::NoLightpandaExecutable => {
                formatter.write_str("configure the Lightpanda executable before enabling it")
            }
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

/// Saves whether one configured MCP server, or Lightpanda through the
/// top-level `lightpanda` flag, is enabled in the global settings, and returns
/// the snapshot that holds the flag. Only that leaf changes, so comments and
/// other keys stay; a flag that already has the value is not written. When
/// another writer saved between the read and the write, the file is read again
/// and the write retried once, since setting the flag twice is harmless.
///
/// Enabling Lightpanda is refused while the file names no
/// `lightpanda_executable`, as in `/settings`. A daemon that started with an
/// executable still lists Lightpanda then, but the saved flag would not start
/// it after the daemon restarts.
pub(crate) fn save_enabled(
    store: &SettingsStore,
    server: &McpServerRef,
    enabled: bool,
) -> std::result::Result<SettingsSnapshot, EnableError> {
    save_enabled_with(store, server, enabled, || {})
}

/// [`save_enabled`] with a hook that runs before each write, so tests can save
/// a competing edit first.
fn save_enabled_with(
    store: &SettingsStore,
    server: &McpServerRef,
    enabled: bool,
    mut before_write: impl FnMut(),
) -> std::result::Result<SettingsSnapshot, EnableError> {
    let mut retried = false;
    loop {
        let mut snapshot = match store.load() {
            Ok(snapshot) => snapshot,
            Err(SettingsError::Missing) if matches!(server, McpServerRef::Configured(name) if name == "gent") =>
            {
                // Automatic Gent is available even before the first settings save.
                let mut settings = Settings::default();
                settings.mcp.auto_gent = enabled;
                before_write();
                match store.initialize(settings) {
                    Err(SettingsError::AlreadyExists) if !retried => {
                        retried = true;
                        continue;
                    }
                    result => return Ok(result?),
                }
            }
            Err(error) => return Err(error.into()),
        };
        if !set_flag(&mut snapshot.settings, server, enabled)? {
            return Ok(snapshot);
        }
        before_write();
        match store.update(&snapshot.stamp, snapshot.settings) {
            Err(SettingsError::Conflict) if !retried => retried = true,
            result => return Ok(result?),
        }
    }
}

/// Sets the flag and reports whether that changed it.
fn set_flag(
    settings: &mut Settings,
    server: &McpServerRef,
    enabled: bool,
) -> std::result::Result<bool, EnableError> {
    match server {
        McpServerRef::Configured(name)
            if name == "gent" && !settings.mcp.servers.contains_key(name) =>
        {
            if settings.mcp.auto_gent == enabled {
                return Ok(false);
            }
            settings.mcp.auto_gent = enabled;
        }
        McpServerRef::Configured(name) => {
            let server = settings
                .mcp
                .servers
                .get_mut(name)
                .ok_or(EnableError::UnknownServer)?;
            if server.enabled() == enabled {
                return Ok(false);
            }
            server.set_enabled(enabled);
        }
        McpServerRef::Lightpanda => {
            if enabled && settings.lightpanda_executable.is_none() {
                return Err(EnableError::NoLightpandaExecutable);
            }
            if settings.lightpanda == enabled {
                return Ok(false);
            }
            settings.lightpanda = enabled;
        }
    }
    Ok(true)
}

fn saved_entry(name: &str, transport: McpTransport, enabled: bool) -> Value {
    json!({"name": name, "transport": transport, "enabled": enabled})
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn notes() -> McpServerRef {
        McpServerRef::Configured("notes".into())
    }

    fn edit_prompt(store: &SettingsStore, prompt: &str) {
        let current = store.load().unwrap();
        let mut settings = current.settings;
        settings.system_prompt = prompt.into();
        store.update(&current.stamp, settings).unwrap();
    }

    #[test]
    fn gent_can_be_disabled_before_setup_and_preserves_a_concurrent_setup() {
        for concurrent in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let store = SettingsStore::open(root.path().join("config")).unwrap();
            let mut setup = concurrent;
            let result = save_enabled_with(
                &store,
                &McpServerRef::Configured("gent".into()),
                false,
                || {
                    if std::mem::take(&mut setup) {
                        let settings = Settings {
                            system_prompt: "concurrent".into(),
                            ..Default::default()
                        };
                        store.initialize(settings).unwrap();
                    }
                },
            )
            .unwrap();
            assert!(!result.settings.mcp.auto_gent);
            let saved = store.load().unwrap();
            assert_eq!(saved.stamp, result.stamp);
            assert_eq!(saved.settings.system_prompt == "concurrent", concurrent);
        }
    }

    #[test]
    fn gent_switch_controls_automatic_discovery_or_the_explicit_server() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = store(root.path(), DOCUMENT);
        let entry = set_enabled(&paths, "gent", false).unwrap();
        assert_eq!(entry["enabled"], false);
        assert_eq!(entry["transport"], "stdio");
        let off = store.load().unwrap();
        assert!(!off.settings.mcp.auto_gent);
        assert!(!off.settings.mcp.servers.contains_key("gent"));
        let mut settings = off.settings;
        let server = settings.mcp.servers["notes"].clone();
        settings.mcp.servers.insert("gent".into(), server);
        store.update(&off.stamp, settings).unwrap();
        set_enabled(&paths, "gent", true).unwrap();
        let saved = store.load().unwrap();
        assert!(saved.settings.mcp.servers["gent"].enabled());
        assert!(!saved.settings.mcp.auto_gent);
    }

    #[test]
    fn saving_a_server_flag_changes_only_that_leaf() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), DOCUMENT);
        let saved = save_enabled(&store, &notes(), true).unwrap();
        assert_eq!(saved.stamp, store.load().unwrap().stamp);
        assert_eq!(saved.stamp.revision, 2);
        assert_eq!(
            saved.toml,
            DOCUMENT
                .replace("revision = 0", "revision = 2")
                .replace("enabled = false # switched", "enabled = true # switched")
        );

        let again = save_enabled(&store, &notes(), true).unwrap();
        assert_eq!(again.stamp, saved.stamp);
        let off = save_enabled(&store, &McpServerRef::Configured("remote".into()), false).unwrap();
        assert_eq!(off.stamp.revision, 3);
        assert!(!off.settings.mcp.servers["remote"].enabled());
        assert!(off.settings.mcp.servers["notes"].enabled());
    }

    #[test]
    fn lightpanda_flips_the_top_level_flag_and_needs_an_executable_to_enable() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), DOCUMENT);
        let off = save_enabled(&store, &McpServerRef::Lightpanda, false).unwrap();
        assert!(!off.settings.lightpanda);
        assert_eq!(off.stamp.revision, 2);
        assert!(off.toml.contains("lightpanda = false"));
        assert!(off.toml.contains("# Shared by every chat"));
        assert!(off.toml.contains("# Off until reviewed"));
        assert_eq!(
            save_enabled(&store, &McpServerRef::Lightpanda, false)
                .unwrap()
                .stamp,
            off.stamp
        );
        let on = save_enabled(&store, &McpServerRef::Lightpanda, true).unwrap();
        assert!(on.settings.lightpanda);
        assert_eq!(on.stamp.revision, 3);
        assert!(!on.toml.contains("lightpanda = "));
        assert!(
            on.toml
                .contains("lightpanda_executable = \"/bin/true\" # checked build")
        );

        let bare = tempfile::tempdir().unwrap();
        let store = self::store(
            bare.path(),
            &DOCUMENT.replace(
                "lightpanda_executable = \"/bin/true\" # checked build\n",
                "",
            ),
        );
        let before = store.load().unwrap();
        assert!(before.settings.lightpanda);
        let error = save_enabled(&store, &McpServerRef::Lightpanda, true).unwrap_err();
        assert!(matches!(error, EnableError::NoLightpandaExecutable));
        assert_eq!(
            error.to_string(),
            "configure the Lightpanda executable before enabling it"
        );
        assert_eq!(store.load().unwrap().toml, before.toml);
        let saved = save_enabled(&store, &McpServerRef::Lightpanda, false).unwrap();
        assert!(!saved.settings.lightpanda);

        // A view from a daemon started with an executable still offers Enable
        // once the file names none; the refusal leaves the file as it is.
        let error = save_enabled(&store, &McpServerRef::Lightpanda, true).unwrap_err();
        assert!(matches!(error, EnableError::NoLightpandaExecutable));
        assert_eq!(store.load().unwrap().toml, saved.toml);
    }

    #[test]
    fn enabling_lightpanda_removes_its_default_key_and_keeps_the_keys_comments_at_the_end() {
        let root = tempfile::tempdir().unwrap();
        let store = store(
            root.path(),
            &DOCUMENT.replace(
                "lightpanda_executable",
                "# Browser switch\nlightpanda = false # off for now\nlightpanda_executable",
            ),
        );
        // On is the default, which the settings file omits, so the store
        // removes the line and moves its comments to the end of the file, as
        // a /settings save does.
        let on = save_enabled(&store, &McpServerRef::Lightpanda, true).unwrap();
        assert!(on.settings.lightpanda);
        assert_eq!(
            on.toml,
            DOCUMENT.replace("revision = 0", "revision = 2") + "# Browser switch\n# off for now\n"
        );
    }

    #[test]
    fn a_competing_save_is_read_again_and_the_flag_written_once_more() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), DOCUMENT);
        let mut writes = 0;
        let saved = save_enabled_with(&store, &notes(), true, || {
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
        let error = save_enabled_with(&store, &McpServerRef::Lightpanda, false, || {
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
        assert!(current.settings.lightpanda);
        assert_eq!(current.settings.system_prompt, "Saved by another client 2");
    }

    #[test]
    fn an_unknown_server_or_missing_file_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), DOCUMENT);
        let before = store.load().unwrap();
        let unknown = McpServerRef::Configured("missing".into());
        let error = save_enabled(&store, &unknown, true).unwrap_err();
        assert!(matches!(error, EnableError::UnknownServer));
        assert_eq!(error.to_string(), "unknown MCP server");
        assert_eq!(store.load().unwrap().toml, before.toml);

        let empty = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(empty.path().join("config")).unwrap();
        for server in [notes(), McpServerRef::Lightpanda] {
            let error = save_enabled(&store, &server, false).unwrap_err();
            assert!(matches!(
                error,
                EnableError::Settings(SettingsError::Missing)
            ));
            assert_eq!(error.to_string(), SettingsError::Missing.to_string());
        }
        assert!(!empty.path().join("config").exists());
    }
}
