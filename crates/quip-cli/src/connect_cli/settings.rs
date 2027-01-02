//! The remote CLI owns settings validation, persistence and activation.
//! Only the editable fields cross the existing SSH control connection.
use super::{Link, Options};
use crate::settings_tui::SettingsSource;
use quip_runtime::{RuntimePaths, SettingsError, SettingsStamp, SettingsStore, binding};
use quip_tui::settings::{
    Applied, Backend, BackendMode, Configured, Draft, GpuDraft, GpuEstimate, GpuFuture,
    InstanceReport, MemoryChoices, ModelSummary, Overview, PreferenceRefusal, Preferences,
    RemotePreparation, RemoteSettings, ReplaceFuture, SaveFuture, Session, Snapshot,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Mutex, time::timeout};

// The prompt can be 1 MiB and JSON escapes a control byte to six bytes.
pub(super) const MAX_PACKET: usize = 8 * 1024 * 1024;
pub(super) const RECORD: &str = "QUIP_SETTINGS_1 ";
const UNAVAILABLE: &str =
    "Could not read remote settings. Check the connection and update Quip on both machines.";
const UNCERTAIN: &str = "Could not confirm the remote save. Reopen /settings before retrying.";
const STALE: &str = "Remote settings changed. Reopen /settings to load the latest values.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Packet {
    socket: PathBuf,
    profile: Option<Identity>,
    settings_v1: Operation,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "action", rename_all = "snake_case")]
enum Operation {
    Read,
    EngineProfile,
    PrepareModel {
        stamp: SettingsStamp,
        model: String,
    },
    Save {
        stamp: Option<SettingsStamp>,
        draft: Option<Box<Draft>>,
    },
    Preference {
        stamp: SettingsStamp,
        path: String,
        expected: Option<String>,
        value: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    EngineProfile {
        profile: Identity,
        stamp: SettingsStamp,
    },
    Prepared,
    Open(Box<View>),
    Saved(String),
    Partial {
        stamp: SettingsStamp,
        saved: Box<Draft>,
    },
    Preference(SettingsStamp),
    Changed,
    Refused(String),
}

// The host knows the download format and the installed tier. Match its
// label against the client's static catalog before displaying it.
#[derive(Serialize, Deserialize)]
struct HostModel {
    id: String,
    name: String,
    installed: bool,
}

impl From<ModelSummary> for HostModel {
    fn from(model: ModelSummary) -> Self {
        Self {
            id: model.id.to_owned(),
            name: model.name.to_owned(),
            installed: model.installed,
        }
    }
}

impl HostModel {
    fn summary(self) -> Option<ModelSummary> {
        use quip_runtime::models::storage::{linux_tier_name, mac_model_name};

        let entry = quip_models::catalog::catalog_entry(&self.id)?;
        let tiers = quip_models::catalog::linux_ladder(entry)
            .iter()
            .map(|tier| linux_tier_name(entry, tier.id));
        let name = [entry.name, mac_model_name(entry)]
            .into_iter()
            .chain(tiers)
            .find(|&label| label == self.name.as_str())
            .unwrap_or(entry.id);
        Some(ModelSummary {
            id: entry.id,
            name,
            installed: self.installed,
        })
    }
}

// Exclude raw TOML, credentials, MCP commands, theme paths and editor commands.
#[derive(Serialize, Deserialize)]
struct View {
    profile: Identity,
    stamp: Option<SettingsStamp>,
    draft: Draft,
    models: Vec<HostModel>,
    max_instances: Option<u32>,
    instance_report: Option<InstanceReport>,
    memory: Option<MemoryChoices>,
    hardware_probe: Option<String>,
    preferences: Preferences,
    backend: Backend,
    servers: Vec<(String, Option<String>, bool)>,
}

impl View {
    fn from_host(mut snapshot: Snapshot, stamp: Option<SettingsStamp>, profile: Identity) -> Self {
        // A custom endpoint may contain user information or a query token.
        snapshot.overview.backend.endpoint = None;
        Self {
            profile,
            stamp,
            draft: snapshot.draft,
            models: snapshot.models.into_iter().map(HostModel::from).collect(),
            max_instances: snapshot.max_instances,
            instance_report: snapshot.instance_report,
            memory: snapshot.memory,
            hardware_probe: snapshot.hardware_probe,
            preferences: snapshot.preferences,
            backend: snapshot.overview.backend,
            servers: snapshot
                .overview
                .mcp_servers
                .into_iter()
                .map(|server| {
                    (
                        server.name,
                        server.transport.map(str::to_owned),
                        server.enabled,
                    )
                })
                .collect(),
        }
    }

    fn snapshot(self, link: Arc<Link>, master: Identity) -> Snapshot {
        let models = self
            .models
            .into_iter()
            .filter_map(HostModel::summary)
            .collect();
        let mcp_servers = self
            .servers
            .into_iter()
            .map(|(name, kind, enabled)| Configured {
                name,
                enabled,
                transport: match kind.as_deref() {
                    Some("stdio") => Some("stdio"),
                    Some("http") => Some("http"),
                    _ => None,
                },
            })
            .collect();
        let exists = self.stamp.is_some();
        Snapshot {
            session: Arc::new(Editor {
                link,
                master,
                profile: self.profile,
                backend: self.backend.mode,
                stamp: Arc::new(Mutex::new(self.stamp)),
                exists,
            }),
            draft: self.draft,
            models,
            max_instances: self.max_instances,
            instance_report: self.instance_report,
            memory: self.memory,
            hardware_probe: self.hardware_probe,
            theme_paths: Vec::new(),
            preferences: self.preferences,
            overview: Overview {
                backend: self.backend,
                mcp_servers,
            },
        }
    }
}

pub(super) async fn serve(paths: &RuntimePaths, packet: Packet) -> super::Result<()> {
    let response = apply(paths, packet)
        .await
        .unwrap_or_else(|message| Reply::Refused(message.to_owned()));
    let mut text = serde_json::to_string(&response)?;
    if text.len() + RECORD.len() + 1 > MAX_PACKET {
        text = serde_json::to_string(&Reply::Refused(
            "Remote settings exceed the SSH editor limit. Run /settings on the host.".into(),
        ))?;
    }
    println!("{RECORD}{text}");
    Ok(())
}

// A config can move while a panel is open, even when both files have
// identical bytes and use the same state socket. Leave paths on the host.
pub(super) type Identity = [u8; 32];

pub(super) fn identity(path: &Path) -> Result<Identity, &'static str> {
    let metadata = path.symlink_metadata().map_err(|_| UNAVAILABLE)?;
    let mut id = Sha256::new();
    id.update(metadata.dev().to_be_bytes());
    id.update(metadata.ino().to_be_bytes());
    id.update(metadata.ctime().to_be_bytes());
    id.update(metadata.ctime_nsec().to_be_bytes());
    Ok(id.finalize().into())
}

pub(super) fn bound(paths: &RuntimePaths, socket: &Path) -> Result<Identity, &'static str> {
    if paths.is_remote()
        || paths.socket() != socket
        || binding::check(paths) != binding::BindingCheck::Bound
    {
        return Err(
            "The connected daemon and settings profile no longer match. Reconnect to the remote host.",
        );
    }
    // The state binding is replaced by an offline rebind. Include the
    // config location so a copied binding cannot redirect an open editor.
    let mut digest = Sha256::new();
    digest.update(identity(&paths.state.join("binding.json"))?);
    digest.update(paths.config.as_os_str().as_encoded_bytes());
    Ok(digest.finalize().into())
}

async fn apply(paths: &RuntimePaths, packet: Packet) -> Result<Reply, &'static str> {
    let profile = bound(paths, &packet.socket)?;
    if !matches!(
        packet.settings_v1,
        Operation::Read | Operation::EngineProfile
    ) && packet.profile != Some(profile)
    {
        return Ok(Reply::Changed);
    }
    let check = || {
        if bound(paths, &packet.socket)? == profile {
            Ok(())
        } else {
            Err(STALE)
        }
    };
    match packet.settings_v1 {
        Operation::EngineProfile => {
            let stamp = SettingsStore::open(&paths.config)
                .and_then(|s| s.load())
                .map_err(|_| UNAVAILABLE)?
                .stamp;
            check()?;
            Ok(Reply::EngineProfile { profile, stamp })
        }
        Operation::PrepareModel { stamp, model } => {
            crate::settings_tui::prepare::model(paths, &model, Some(&stamp), check).await?;
            Ok(Reply::Prepared)
        }
        Operation::Read => {
            let (snapshot, session) =
                SettingsSource::open_stamped(paths).map_err(|_| UNAVAILABLE)?;
            check()?;
            Ok(Reply::Open(Box::new(View::from_host(
                snapshot,
                session.stamp(),
                profile,
            ))))
        }
        Operation::Save { stamp, draft } => {
            let (editor, session) = SettingsSource::open_stamped(paths).map_err(|_| UNAVAILABLE)?;
            if stamp != session.stamp() {
                return Ok(Reply::Changed);
            }
            let draft = draft.map(|d| *d);
            if let Some(draft) = &draft {
                validate_edit(editor.overview.backend.mode, draft)?;
                editor.session.validate(draft).map_err(|_| {
                    "The remote host rejected these settings. Check the values and installed models."
                })?;
            }
            check()?;
            let applied = editor.session.save(draft).await.map_err(|_| UNCERTAIN)?;
            if let Some(saved) = applied.retry {
                // A fresh read here could incorrectly authorize overwriting a
                // subsequent edit. Pair the saved draft with its own revision.
                check()?;
                return Ok(Reply::Partial {
                    stamp: session.stamp().ok_or(UNCERTAIN)?,
                    saved: Box::new(saved),
                });
            }
            // Service diagnostics can contain host paths or endpoint details.
            // Report the outcome without returning those details over SSH.
            let message = if applied.message.contains("pending") {
                "Remote settings saved. Application pending. Check quip status on the host."
            } else if applied.message.contains("Restart the foreground daemon") {
                "Remote settings saved. Restart the foreground daemon on the host to apply them."
            } else {
                "Remote settings saved."
            };
            Ok(Reply::Saved(message.into()))
        }
        Operation::Preference {
            stamp,
            path,
            expected,
            value,
        } => {
            if !quip_tui::settings::is_immediate_preference(&path) {
                return Err("This key cannot be changed as a single preference.");
            }
            let store = SettingsStore::open(&paths.config).map_err(|_| UNAVAILABLE)?;
            let current = store.load().map_err(|_| UNAVAILABLE)?;
            if current.stamp != stamp
                || !current
                    .holds(&path, expected.as_deref())
                    .map_err(|_| UNAVAILABLE)?
            {
                return Ok(Reply::Changed);
            }
            check()?;
            match store.set(&stamp, &path, value.as_deref()) {
                Ok(result) => Ok(Reply::Preference(result.stamp)),
                Err(SettingsError::Conflict) => Ok(Reply::Changed),
                Err(_) => Err(UNCERTAIN),
            }
        }
    }
}

impl Link {
    async fn settings_request(
        &self,
        profile: Option<Identity>,
        operation: Operation,
    ) -> Result<Reply, String> {
        let packet = Packet {
            socket: self.socket.clone(),
            profile,
            settings_v1: operation,
        };
        transmit(self.options.bootstrap(&self.control), packet).await
    }
}

async fn transmit(command: tokio::process::Command, packet: Packet) -> Result<Reply, String> {
    let (seconds, failed) = match packet.settings_v1 {
        Operation::Read | Operation::EngineProfile => (90, UNAVAILABLE),
        Operation::PrepareModel { .. } => (
            1800,
            "Could not confirm engine preparation. Check /model after reconnecting.",
        ),
        _ => (90, UNCERTAIN),
    };
    let mut bytes = RECORD.as_bytes().to_vec();
    serde_json::to_writer(&mut bytes, &packet).map_err(|_| UNAVAILABLE)?;
    if bytes.len() > MAX_PACKET {
        return Err("Remote settings are too large to send. No changes sent.".into());
    }
    // Never retry a write after losing the reply. A new read resolves
    // uncertainty without replaying edits on another revision.
    let exchange = async {
        let bytes = Options::exchange_packet(command, bytes, MAX_PACKET)
            .await
            .ok()?;
        let text = std::str::from_utf8(&bytes)
            .ok()?
            .lines()
            .last()?
            .strip_prefix(RECORD)?;
        serde_json::from_str::<Reply>(text).ok()
    };
    match timeout(Duration::from_secs(seconds), exchange)
        .await
        .ok()
        .flatten()
    {
        Some(Reply::Refused(message)) => Err(clean(message)),
        Some(response) => Ok(response),
        None => Err(failed.into()),
    }
}
fn clean(mut value: String) -> String {
    value.retain(|c| !c.is_control());
    value
}

pub(super) fn host(link: Arc<Link>) -> Arc<RemoteSettings> {
    let host = link.options.host.clone();
    let engine = link.clone();
    let control = link.control.clone();
    Arc::new(RemoteSettings {
        host,
        connection_id: Arc::new(move || identity(&control).ok()),
        prepare_model: Arc::new(move |model| {
            let link = engine.clone();
            let control = link.control.clone();
            let original = identity(&control);
            let task = Box::pin(async move {
                let master = original?;
                let Reply::EngineProfile { profile, stamp } = link
                    .settings_request(None, Operation::EngineProfile)
                    .await?
                else {
                    return Err(UNAVAILABLE.into());
                };
                if identity(&link.control)? != master {
                    return Err(STALE.into());
                }
                match link
                    .settings_request(Some(profile), Operation::PrepareModel { stamp, model })
                    .await?
                {
                    Reply::Prepared if identity(&link.control)? == master => Ok(()),
                    _ => Err("The remote profile changed. Reopen /model.".into()),
                }
            });
            RemotePreparation {
                task,
                same_connection: Box::new(move || {
                    original.is_ok() && identity(&control) == original
                }),
            }
        }),
        open: Arc::new(move || {
            let link = link.clone();
            Box::pin(async move {
                let master = identity(&link.control)?;
                match link.settings_request(None, Operation::Read).await? {
                    Reply::Open(view) if identity(&link.control)? == master => {
                        Ok(view.snapshot(link, master))
                    }
                    _ => Err(UNAVAILABLE.into()),
                }
            })
        }),
    })
}

struct Editor {
    link: Arc<Link>,
    master: Identity,
    profile: Identity,
    backend: BackendMode,
    stamp: Arc<Mutex<Option<SettingsStamp>>>,
    exists: bool,
}

// Give feedback while the field is still open. Use the host's backend
// even when the connecting terminal is on a different platform. Inventory,
// hardware and the full candidate are validated on the host at save time.
fn validate_edit(backend: BackendMode, draft: &Draft) -> Result<(), &'static str> {
    crate::settings_tui::validate_dflash(backend == BackendMode::ManagedOmlx, draft)?;
    if let Some(managed) = draft.managed_omlx {
        let seconds = managed.idle_timeout_seconds;
        match backend {
            BackendMode::ManagedOmlx if seconds != 0 && !(60..=31_536_000).contains(&seconds) => {
                return Err("Enter 0 or 60 through 31536000 seconds for the oMLX idle timeout.");
            }
            BackendMode::ManagedLlamaCpp if seconds > i32::MAX as u32 => {
                return Err("Enter 0 through 2147483647 seconds for the CUDA idle timeout.");
            }
            _ => {}
        }
    }
    if backend == BackendMode::ExternalQwen
        && draft.model_alias.as_deref().is_none_or(|id| {
            id.trim().is_empty() || id.len() > 1024 || id.chars().any(char::is_control)
        })
    {
        return Err("Enter a model ID of 1 to 1024 bytes with no control characters.");
    }
    if draft.additional_skill_dirs.len() > 128 {
        return Err("Use at most 128 additional skill directories.");
    }
    if draft.additional_skill_dirs.iter().any(|path| {
        path.to_str().is_none_or(|text| {
            text.len() > 4096
                || text.contains('\0')
                || !(path.is_absolute() || text.starts_with("~/"))
        })
    }) {
        return Err("Use absolute paths or ~/ paths of at most 4096 bytes for skill directories.");
    }
    if draft.system_prompt.len() > quip_runtime::MAX_SYSTEM_PROMPT_BYTES
        || draft.system_prompt.contains('\0')
    {
        return Err("Use a system prompt of at most 1 MiB with no NUL characters.");
    }
    draft.appearance.validate()?;
    draft.context.validate()?;
    draft.reasoning.validate()?;
    if !draft.agents.valid() {
        return Err("Check the agent limits and permissions.");
    }
    Ok(())
}

impl Session for Editor {
    fn exists(&self) -> bool {
        self.exists
    }

    fn validate(&self, draft: &Draft) -> Result<(), String> {
        validate_edit(self.backend, draft).map_err(str::to_owned)
    }

    fn replace_preference(
        &self,
        path: &str,
        expected: Option<&str>,
        value: Option<&str>,
    ) -> Option<ReplaceFuture> {
        let link = self.link.clone();
        let baseline = self.stamp.clone();
        let (master, profile) = (self.master, self.profile);
        let path = path.to_owned();
        let expected = expected.map(str::to_owned);
        let value = value.map(str::to_owned);
        Some(Box::pin(async move {
            let mut latest = baseline.lock().await;
            if identity(&link.control) != Ok(master) {
                return Err(PreferenceRefusal::Changed);
            }
            let stamp = latest.clone().ok_or_else(|| {
                PreferenceRefusal::Failed("Save the remote settings file first.".into())
            })?;
            match link
                .settings_request(
                    Some(profile),
                    Operation::Preference {
                        stamp,
                        path,
                        expected,
                        value,
                    },
                )
                .await
                .map_err(PreferenceRefusal::Failed)?
            {
                Reply::Preference(stamp) => {
                    *latest = Some(stamp);
                    Ok(())
                }
                Reply::Changed => Err(PreferenceRefusal::Changed),
                _ => Err(PreferenceRefusal::Failed(UNCERTAIN.into())),
            }
        }))
    }

    fn gpus(&self) -> Option<GpuFuture> {
        let panel = super::allocation::SettingsPanel {
            master: self.master,
            profile: self.profile,
            stamp: self.stamp.clone(),
        };
        Some(panel.inventory(self.link.clone()))
    }

    fn estimate_gpus(&self, choice: &GpuDraft) -> Option<GpuEstimate> {
        let panel = super::allocation::SettingsPanel {
            master: self.master,
            profile: self.profile,
            stamp: self.stamp.clone(),
        };
        Some(panel.estimate(self.link.clone(), choice))
    }

    fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
        Box::pin(async move {
            let mut latest = self.stamp.lock().await;
            if identity(&self.link.control) != Ok(self.master) {
                return Err(STALE.into());
            }
            let reply = self
                .link
                .settings_request(
                    Some(self.profile),
                    Operation::Save {
                        stamp: latest.clone(),
                        draft: draft.map(Box::new),
                    },
                )
                .await?;
            save_outcome(reply, &mut latest)
        })
    }
}

fn save_outcome(reply: Reply, latest: &mut Option<SettingsStamp>) -> Result<Applied, String> {
    match reply {
        Reply::Saved(message) => Ok(Applied {
            message: clean(message),
            profile: None,
            retry: None,
        }),
        Reply::Partial { stamp, saved } => {
            *latest = Some(stamp);
            Ok(Applied {
                message: "Some remote settings were saved. Retry the remaining changes when the host is ready.".into(),
                profile: None,
                retry: Some(*saved),
            })
        }
        Reply::Changed => Err(STALE.into()),
        _ => Err(UNCERTAIN.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{HANDSHAKE_BYTES, remote::read_packet};
    use super::*;
    use quip_runtime::{
        AuthReference, ExecutionSettings, ExternalQwenSettings, Settings, StateGuard,
    };
    use std::process::Stdio;

    #[test]
    fn connected_settings_preserve_remote_download_format_and_installed_tier() {
        use quip_runtime::models::storage::{linux_tier_name, mac_model_name};

        let entry = quip_models::catalog::catalog_entry("qwen4-standard").unwrap();
        let muse = quip_models::catalog::catalog_entry("muse-glimmer-1-5-qad-abliterated").unwrap();
        for (entry, name, installed) in [
            (entry, entry.name, false),
            (entry, linux_tier_name(entry, "Q3_K_M"), false),
            (entry, linux_tier_name(entry, "Q4_K_M"), true),
            (muse, muse.name, true),
            (muse, mac_model_name(muse), false),
            (muse, mac_model_name(muse), true),
        ] {
            let model = HostModel::from(ModelSummary {
                id: entry.id,
                name,
                installed,
            });
            let wire = serde_json::to_string(&model).unwrap();
            let received: HostModel = serde_json::from_str(&wire).unwrap();
            let shown = received.summary().unwrap();
            assert_eq!(shown.id, entry.id);
            assert_eq!(shown.name, name);
            assert_eq!(shown.installed, installed);
        }
        let unrecognized = HostModel {
            id: entry.id.into(),
            name: "unexpected remote label".into(),
            installed: false,
        };
        assert_eq!(unrecognized.summary().unwrap().name, entry.id);
    }

    fn packet(paths: &RuntimePaths, settings_v1: Operation) -> Packet {
        Packet {
            socket: paths.socket(),
            profile: bound(paths, &paths.socket()).ok(),
            settings_v1,
        }
    }

    fn preference(stamp: &SettingsStamp) -> Operation {
        Operation::Preference {
            stamp: stamp.clone(),
            path: "ui.editor_padding_x".into(),
            expected: Some("2".into()),
            value: Some("3".into()),
        }
    }

    #[tokio::test]
    async fn connected_settings_keep_host_secrets_and_apply_both_kinds_of_edits() {
        let (_root, paths) = crate::fake_daemon::paths();
        drop(StateGuard::acquire(&paths).unwrap());
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut settings = Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                endpoint: "http://127.0.0.1:9/private-endpoint".into(),
                auth: Some(AuthReference::Environment {
                    name: "PRIVATE_HOST_AUTH".into(),
                }),
                ..Default::default()
            }),
            system_prompt: "Host instructions. ".repeat(5000),
            external_editor: Some("private-editor".into()),
            theme_paths: vec!["private-themes".into()],
            ..Default::default()
        };
        settings.ui.editor_padding_x = 2;
        let original = store.initialize(settings).unwrap();
        let response = apply(&paths, packet(&paths, Operation::Read))
            .await
            .unwrap();
        let wire = serde_json::to_string(&response).unwrap();
        assert!(wire.len() > HANDSHAKE_BYTES);
        for private in [
            "private-endpoint",
            "PRIVATE_HOST_AUTH",
            "private-themes",
            "private-editor",
        ] {
            assert!(!wire.contains(private));
        }
        let Reply::Open(open) = serde_json::from_str(&wire).unwrap() else {
            panic!()
        };
        assert_eq!(open.stamp.as_ref(), Some(&original.stamp));
        assert_eq!(open.preferences.ui.editor_padding_x, 2);
        assert_eq!(open.draft.system_prompt, original.settings.system_prompt);
        let mut draft = open.draft;
        draft.auto_retry = !draft.auto_retry;
        let Reply::Preference(stamp) = apply(&paths, packet(&paths, preference(&original.stamp)))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(stamp, original.stamp);
        let save = |stamp| {
            packet(
                &paths,
                Operation::Save {
                    stamp: Some(stamp),
                    draft: Some(Box::new(draft.clone())),
                },
            )
        };
        assert!(matches!(
            apply(&paths, save(original.stamp)).await,
            Ok(Reply::Changed)
        ));
        assert!(matches!(
            apply(&paths, save(stamp)).await,
            Ok(Reply::Saved(_))
        ));
        let mut expected = original.settings;
        expected.revision += 2;
        expected.ui.editor_padding_x = 3;
        expected.retry.enabled = draft.auto_retry;
        assert!(store.load().unwrap().settings == expected);
        assert!(!paths.database().exists());
    }

    #[tokio::test]
    async fn connected_dflash_uses_host_preferences_and_rejects_stale_or_unsupported_edits() {
        let (_root, paths) = crate::fake_daemon::paths();
        drop(StateGuard::acquire(&paths).unwrap());
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut mac = quip_runtime::ManagedOmlxSettings::new("/fixture/python".into());
        let id = "muse-glimmer-1-5-qad-abliterated";
        mac.dflash.insert(id.into(), false);
        let mut settings = Settings {
            execution: ExecutionSettings::ManagedOmlx(mac),
            ..Settings::default()
        };
        settings.ui.editor_padding_x = 2;
        let original = store.initialize(settings).unwrap();
        let response = apply(&paths, packet(&paths, Operation::Read))
            .await
            .unwrap();
        let wire = serde_json::to_vec(&response).unwrap();
        let Reply::Open(open) = serde_json::from_slice(&wire).unwrap() else {
            panic!()
        };
        let mut draft = open.draft;
        assert!(!draft.dflash[id]);
        assert!(draft.dflash["muse-glimmer-1-5-standard"]);
        draft.dflash.insert(id.into(), true);
        assert!(validate_edit(BackendMode::ManagedOmlx, &draft).is_ok());
        assert!(validate_edit(BackendMode::ManagedLlamaCpp, &draft).is_err());
        let save = |edit| {
            packet(
                &paths,
                Operation::Save {
                    stamp: open.stamp.clone(),
                    draft: Some(Box::new(edit)),
                },
            )
        };
        let mut unsupported = draft.clone();
        unsupported
            .dflash
            .insert("muse-glimmer-1-5-abliterated".into(), true);
        assert!(apply(&paths, save(unsupported)).await.is_err());
        assert_eq!(store.load().unwrap().stamp, original.stamp);
        let changed = packet(&paths, preference(&original.stamp));
        assert!(matches!(
            apply(&paths, changed).await,
            Ok(Reply::Preference(_))
        ));
        assert!(matches!(
            apply(&paths, save(draft)).await,
            Ok(Reply::Changed)
        ));
        assert_eq!(
            store.load().unwrap().settings.execution,
            original.settings.execution
        );
    }

    #[tokio::test]
    async fn connected_partial_save_keeps_the_written_revision_and_the_unsaved_edit() {
        let (_root, paths) = crate::fake_daemon::paths();
        drop(StateGuard::acquire(&paths).unwrap());
        let store = SettingsStore::open(&paths.config).unwrap();
        // The live permission change can commit. A backend unsupported
        // here cannot apply the idle timeout, without starting a daemon.
        let execution = if cfg!(target_os = "linux") {
            ExecutionSettings::ManagedOmlx(quip_runtime::ManagedOmlxSettings::new(
                "/fixture/python".into(),
            ))
        } else {
            ExecutionSettings::ManagedLlamaCpp(Default::default())
        };
        let mut settings = Settings {
            execution,
            ..Default::default()
        };
        settings.ui.editor_padding_x = 2;
        settings.agents.permissions = quip_types::AgentPermissions::FULL;
        let original = store.initialize(settings).unwrap();
        let Reply::Open(opened) = apply(&paths, packet(&paths, Operation::Read))
            .await
            .unwrap()
        else {
            panic!()
        };
        let mut latest = opened.stamp;
        let mut draft = opened.draft;
        let timeout = draft.managed_omlx.unwrap().idle_timeout_seconds;
        draft.managed_omlx.as_mut().unwrap().idle_timeout_seconds =
            if timeout == 60 { 120 } else { 60 };
        draft.agents.permissions = quip_types::AgentPermissions::RESEARCH;
        let save = Operation::Save {
            stamp: latest.clone(),
            draft: Some(Box::new(draft.clone())),
        };
        let response = apply(&paths, packet(&paths, save)).await.unwrap();
        let bytes = serde_json::to_vec(&response).unwrap();
        let outcome = save_outcome(serde_json::from_slice(&bytes).unwrap(), &mut latest).unwrap();
        let saved = outcome.retry.expect("saved part of the draft");
        assert_eq!(saved.agents.permissions, draft.agents.permissions);
        assert_eq!(saved.managed_omlx.unwrap().idle_timeout_seconds, timeout);
        assert!(saved != draft);
        let current = store.load().unwrap();
        assert_eq!(current.settings.execution, original.settings.execution);
        assert_eq!(
            current.settings.agents.permissions,
            draft.agents.permissions
        );
        assert_ne!(current.stamp, original.stamp);
        assert_eq!(latest.as_ref(), Some(&current.stamp));
        // A preference can still save without reopening the editor.
        let next = packet(&paths, preference(latest.as_ref().unwrap()));
        assert!(matches!(
            apply(&paths, next).await,
            Ok(Reply::Preference(_))
        ));
        // A later change still invalidates a retry with the older stamp.
        let stale = Operation::Save {
            stamp: latest,
            draft: Some(Box::new(draft)),
        };
        assert!(matches!(
            apply(&paths, packet(&paths, stale)).await,
            Ok(Reply::Changed)
        ));
    }

    #[test]
    fn connected_editor_identifies_invalid_fields_without_echoing_their_contents() {
        let mut draft = Draft {
            model_alias: Some(String::new()),
            ..Default::default()
        };
        let check = |draft: &Draft| validate_edit(BackendMode::ExternalQwen, draft);
        assert!(check(&draft).unwrap_err().contains("model ID"));
        draft.model_alias = Some("external-model".into());
        draft.additional_skill_dirs.push("private-path".into());
        let error = check(&draft).unwrap_err();
        assert!(error.contains("skill directories") && !error.contains("private-path"));
        draft.additional_skill_dirs[0] = "~/skills".into();
        draft.system_prompt = "private text\0".into();
        let error = check(&draft).unwrap_err();
        assert!(error.contains("system prompt") && !error.contains("private text"));
        draft.system_prompt.clear();
        assert!(check(&draft).is_ok());
    }

    #[test]
    fn connected_editor_checks_idle_limits_for_the_host_backend() {
        let mut draft = Draft {
            managed_omlx: Some(quip_tui::settings::ManagedOmlxDraft {
                instances: std::num::NonZeroU32::MIN,
                automatic: true,
                os_reserve_percent: 0,
                idle_timeout_seconds: 0,
                memory: quip_types::MemoryMode::Resident,
            }),
            ..Default::default()
        };
        for (seconds, mac, linux) in [
            (0, true, true),
            (30, false, true),
            (60, true, true),
            (31_536_000, true, true),
            (31_536_001, false, true),
            (i32::MAX as u32, false, true),
            (u32::MAX, false, false),
        ] {
            draft.managed_omlx.as_mut().unwrap().idle_timeout_seconds = seconds;
            for (backend, allowed) in [
                (BackendMode::ManagedOmlx, mac),
                (BackendMode::ManagedLlamaCpp, linux),
            ] {
                let result = validate_edit(backend, &draft);
                assert_eq!(result.is_ok(), allowed, "{backend:?}, {seconds}");
                if let Err(error) = result {
                    assert!(error.contains("idle timeout"), "{error}");
                }
            }
        }
    }

    #[tokio::test]
    async fn connected_settings_reject_other_profiles_stale_revisions_and_unrelated_keys() {
        let (root, paths) = crate::fake_daemon::paths();
        drop(StateGuard::acquire(&paths).unwrap());
        let paths = RuntimePaths::new(paths.state, paths.config).unwrap();
        let other = RuntimePaths::new(paths.state.clone(), root.path().join("other")).unwrap();
        assert_eq!(paths.socket(), other.socket());
        let store = SettingsStore::open(&paths.config).unwrap();
        let original = store.initialize(Settings::default()).unwrap();
        let second = SettingsStore::open(&other.config).unwrap();
        assert_eq!(
            second.initialize(Settings::default()).unwrap().stamp,
            original.stamp
        );
        let request = |action| packet(&paths, action);
        assert!(apply(&other, request(Operation::Read)).await.is_err());
        let mut wrong = request(Operation::Read);
        wrong.socket = root.path().join("wrong");
        assert!(apply(&paths, wrong).await.is_err());
        let write = |path: &str| {
            request(Operation::Preference {
                stamp: original.stamp.clone(),
                path: path.into(),
                expected: None,
                value: Some("false".into()),
            })
        };
        assert!(apply(&other, write("ui.skill_commands")).await.is_err());
        for key in [
            "auto_update",
            "external_editor",
            "thinking.models.\"id\".extra",
        ] {
            assert!(apply(&paths, write(key)).await.is_err());
        }
        assert!(matches!(
            apply(&paths, request(preference(&original.stamp))).await,
            Ok(Reply::Changed)
        ));
        assert_eq!(store.load().unwrap().stamp, original.stamp);
        let changed = store
            .set(&original.stamp, "ui.editor_padding_x", Some("1"))
            .unwrap();
        assert!(matches!(
            apply(&paths, write("ui.skill_commands")).await,
            Ok(Reply::Changed)
        ));
        assert_eq!(store.load().unwrap().stamp, changed.stamp);
        assert_eq!(second.load().unwrap().stamp, original.stamp);

        let Reply::Open(view) = apply(&paths, request(Operation::Read)).await.unwrap() else {
            panic!()
        };
        let mut stale = write("ui.skill_commands");
        if let Operation::Preference { stamp, .. } = &mut stale.settings_v1 {
            *stamp = changed.stamp.clone();
        }
        let save = request(Operation::Save {
            stamp: view.stamp,
            draft: Some(Box::new(view.draft)),
        });
        let Reply::EngineProfile { profile, stamp } =
            apply(&paths, request(Operation::EngineProfile))
                .await
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(stamp, changed.stamp);
        let prepare = request(Operation::PrepareModel {
            stamp,
            model: "muse-glimmer-1-5-qad-abliterated".into(),
        });
        assert_eq!(prepare.profile, Some(profile));
        // Simulate an offline rebind with identical settings at a new home.
        std::fs::copy(
            paths.config.join("settings.toml"),
            other.config.join("settings.toml"),
        )
        .unwrap();
        std::fs::remove_file(paths.state.join("binding.json")).unwrap();
        drop(StateGuard::acquire(&other).unwrap());
        assert_eq!(binding::check(&other), binding::BindingCheck::Bound);
        assert_eq!(second.load().unwrap().stamp, changed.stamp);
        for old_panel in [save, stale, prepare] {
            assert!(matches!(apply(&other, old_panel).await, Ok(Reply::Changed)));
        }
        assert_eq!(second.load().unwrap().stamp, changed.stamp);
    }

    #[tokio::test]
    async fn settings_channel_bounds_large_requests_and_never_repeats_an_uncertain_write() {
        let (root, paths) = crate::fake_daemon::paths();
        let calls = root.path().join("calls");
        let channel = |reply: &str, exit: &str| {
            let mut command = tokio::process::Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    r#"cat >> "$1"; echo >> "$1"; printf 'banner\n%s\n' "$2"; exit "$3""#,
                    "fixture",
                ])
                .arg(&calls)
                .arg(reply)
                .arg(exit)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            command
        };
        let save = |size| {
            packet(
                &paths,
                Operation::Save {
                    stamp: None,
                    draft: Some(Box::new(Draft {
                        system_prompt: "a".repeat(size),
                        ..Default::default()
                    })),
                },
            )
        };
        let ack = r#"QUIP_SETTINGS_1 {"Saved":"ok"}"#;
        for (reply, exit) in [("", "0"), (ack, "255"), ("QUIP_SETTINGS_1 {", "0")] {
            assert!(
                matches!(transmit(channel(reply,exit),save(0)).await,Err(reason) if reason==UNCERTAIN)
            );
        }
        assert!(matches!(
            transmit(channel(ack, "0"), save(HANDSHAKE_BYTES)).await,
            Ok(Reply::Saved(_))
        ));
        assert!(transmit(channel(ack, "0"), save(MAX_PACKET)).await.is_err());
        assert!(
            matches!(transmit(channel("QUIP_CONNECT_1 {}","0"),packet(&paths,Operation::Read)).await,Err(reason) if reason==UNAVAILABLE)
        );
        let requests = std::fs::read_to_string(calls).unwrap();
        assert_eq!(requests.lines().count(), 5);
        for request in requests.lines() {
            let bytes = read_packet(request.as_bytes()).unwrap();
            let body = bytes.strip_prefix(RECORD.as_bytes()).unwrap();
            let parsed = serde_json::from_slice::<Packet>(body).unwrap();
            assert_eq!(parsed.socket, paths.socket());
            assert!(serde_json::from_slice::<super::super::Selection>(body).is_err());
        }
        assert!(read_packet(&vec![0; HANDSHAKE_BYTES + 1][..]).is_err());
        let mut oversized = RECORD.as_bytes().to_vec();
        oversized.resize(MAX_PACKET + 1, b' ');
        assert!(read_packet(&oversized[..]).is_err());
    }
}
