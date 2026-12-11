//! Settings persistence and service activation for the terminal settings editor.

mod live;
#[cfg(test)]
mod live_tests;
mod machine;

use live::{Rest, Unapplied};
use machine::Machine;
use quip_models::catalog::MODEL_CATALOG;
use quip_runtime::{
    Client, CredentialMode, ExecutionSettings, RuntimeError, RuntimePaths, Settings, SettingsError,
    SettingsSnapshot, SettingsStamp, SettingsStore, applied_state,
    engine::omlx::maximum_instances,
    lifecycle_status,
    service::{ServiceError, ServiceManager, ServiceSpec, SystemCommandRunner},
};
use quip_tui::settings::{
    Applied, Draft, ManagedOmlxDraft, ModelSummary, PermissionsProblem, PermissionsSaved,
    SaveControl, SaveFuture, Session, Snapshot, Source,
};
use quip_types::{
    ClientAction, DisplayProfile, LifecycleStatus, McpServerRef, Revision, ServerResult,
};
use std::{
    io,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

pub(crate) struct SettingsSource;

impl Source for SettingsSource {
    fn source_revision(&self, paths: &RuntimePaths) -> Option<String> {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
        let launcher = crate::update_cli::default_install_entry(&home).ok()?;
        let installation =
            crate::source_update::Installation::detect(&launcher, &paths.config).ok()??;
        let running = std::env::current_exe().ok()?;
        installation.revision_of(&running).map(str::to_owned)
    }

    fn agent_permissions(&self, paths: &RuntimePaths) -> Option<quip_types::AgentPermissions> {
        saved_agent_permissions(paths).ok()
    }

    fn agent_permissions_problem(&self, paths: &RuntimePaths) -> Option<PermissionsProblem> {
        saved_agent_permissions(paths).err().flatten()
    }

    fn set_agent_permissions(
        &self,
        paths: &RuntimePaths,
        permissions: quip_types::AgentPermissions,
    ) -> Result<PermissionsSaved, String> {
        let store = SettingsStore::open(&paths.config).map_err(|error| error.to_string())?;
        let written = store
            .set_agent_permissions(permissions)
            .map_err(|error| error.to_string())?;
        Ok(PermissionsSaved {
            previous: written.previous,
            changed: written.changed,
            problem: permissions_problem(written.unread, written.held),
        })
    }

    fn external_editor(&self, paths: &RuntimePaths) -> Result<Option<String>, String> {
        let store = SettingsStore::open(&paths.config).map_err(|error| error.to_string())?;
        match store.load() {
            Ok(snapshot) => Ok(snapshot
                .settings
                .external_editor
                .filter(|command| !command.trim().is_empty())),
            Err(SettingsError::Missing) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn set_mcp_enabled(
        &self,
        paths: &RuntimePaths,
        server: &McpServerRef,
        enabled: bool,
    ) -> Result<Revision, String> {
        let store = SettingsStore::open(&paths.config).map_err(|error| error.to_string())?;
        crate::mcp_cli::save_enabled(&store, server, enabled)
            .map(|saved| saved.stamp.revision)
            .map_err(|error| error.to_string())
    }

    fn open(&self, paths: &RuntimePaths) -> Result<Snapshot, String> {
        let store = SettingsStore::open(&paths.config).map_err(|error| error.to_string())?;
        let (stamp, original) = match store.load() {
            Ok(snapshot) => (Some(snapshot.stamp), snapshot.settings),
            Err(SettingsError::Missing) => (None, Settings::default()),
            Err(error) => return Err(error.to_string()),
        };
        let max_instances = match &original.execution {
            ExecutionSettings::ManagedOmlx(_) => maximum_instances().ok(),
            ExecutionSettings::ManagedLlamaCpp(_) => Some(1),
            ExecutionSettings::ExternalQwen(_) | ExecutionSettings::JournalOnly => None,
        };
        let draft = draft(&original);
        let models = MODEL_CATALOG
            .iter()
            .map(|entry| ModelSummary {
                id: entry.id,
                name: crate::model_cli::model_name(entry),
            })
            .collect();
        Ok(Snapshot {
            draft,
            models,
            max_instances,
            session: Arc::new(EditSession::new(
                paths.clone(),
                store,
                stamp,
                original,
                max_instances,
            )),
        })
    }
}

/// The agent permissions the saved settings allow, as the daemon reads them
/// before each check. While they cannot be read whole, `Err` says why when
/// the user can fix it in the file.
pub(crate) fn saved_agent_permissions(
    paths: &RuntimePaths,
) -> Result<quip_types::AgentPermissions, Option<PermissionsProblem>> {
    use quip_runtime::settings::AgentsRead;
    let store = SettingsStore::open(&paths.config).map_err(|_| None)?;
    // A file read only in part, or saved by a newer Quip, is bounded by
    // tables the daemon read before, which a store opened here has not.
    match store.load_agents() {
        AgentsRead::Ready {
            tables,
            newer: None,
            unread: None,
        } => Ok(tables.agents.permissions),
        AgentsRead::Missing => Ok(quip_types::AgentSettings::default().permissions),
        AgentsRead::Ready { newer: Some(_), .. } => Err(None),
        AgentsRead::Ready { unread, .. } => Err(permissions_problem(unread, None)),
        // A daemon keeps the tables last in force on a file another Quip
        // version saved, which a store that read none before cannot.
        AgentsRead::Held(_)
            if matches!(
                store.agent_permissions_refusal(),
                Some(quip_runtime::settings::AgentPermissionsError::OtherVersion)
            ) =>
        {
            Err(None)
        }
        AgentsRead::Held(keys) => Err(permissions_problem(None, Some(keys))),
    }
}

/// What keeps saved agent permissions from applying as the file says: the
/// daemon holding on the agent settings first, then a file it reads in part.
fn permissions_problem(unread: Option<String>, held: Option<String>) -> Option<PermissionsProblem> {
    held.map(PermissionsProblem::Held)
        .or(unread.map(PermissionsProblem::Unread))
}

/// The editor's view of saved settings.
fn draft(settings: &Settings) -> Draft {
    let (model_alias, managed_omlx) = match &settings.execution {
        ExecutionSettings::ExternalQwen(external) => (Some(external.model.clone()), None),
        ExecutionSettings::ManagedOmlx(managed) => (
            Some(managed.model.clone()),
            Some(ManagedOmlxDraft {
                instances: managed.instances,
                idle_timeout_seconds: managed.idle_timeout_seconds,
            }),
        ),
        ExecutionSettings::ManagedLlamaCpp(managed) => (
            Some(managed.model.clone()),
            Some(ManagedOmlxDraft {
                instances: std::num::NonZeroU32::MIN,
                idle_timeout_seconds: managed.idle_timeout_seconds,
            }),
        ),
        ExecutionSettings::JournalOnly => (None, None),
    };
    Draft {
        model_alias,
        managed_omlx,
        lightpanda: settings
            .lightpanda_executable
            .as_ref()
            .map(|_| settings.lightpanda),
        auto_update: settings.auto_update,
        agents: settings.agents,
        system_prompt: settings.system_prompt.clone(),
        appearance: settings.appearance,
        skills_enabled: settings.skills.enabled,
        codex_skills: settings.skills.codex,
        claude_skills: settings.skills.claude,
        user_skills: settings.skills.user,
        project_skills: settings.skills.project,
        additional_skill_dirs: settings.skills.additional_dirs.clone(),
    }
}

struct EditSession {
    paths: RuntimePaths,
    store: SettingsStore,
    /// The saved revision this session edits and the settings it holds. A
    /// save that writes its live part first moves it there, so a retry
    /// compares only what is still unsaved.
    baseline: Mutex<(Option<SettingsStamp>, Settings)>,
    max_instances: Option<u32>,
    machine: Arc<dyn Machine>,
}

impl Session for EditSession {
    fn validate(&self, draft: &Draft) -> Result<(), String> {
        self.candidate(draft).map(|_| ())
    }

    fn exists(&self) -> bool {
        self.baseline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .is_some()
    }

    fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
        self.save_with_progress(draft, SaveControl::new().0)
    }

    fn save_with_progress(
        self: Arc<Self>,
        draft: Option<Draft>,
        control: SaveControl,
    ) -> SaveFuture {
        Box::pin(async move {
            let settings = draft
                .as_ref()
                .map(|draft| self.candidate(draft))
                .transpose()?;
            self.save_candidate(settings, &control, |session, settings, control| {
                Box::pin(session.save_rest(settings, control))
            })
            .await
        })
    }
}

impl EditSession {
    fn new(
        paths: RuntimePaths,
        store: SettingsStore,
        stamp: Option<SettingsStamp>,
        original: Settings,
        max_instances: Option<u32>,
    ) -> Self {
        Self {
            paths,
            store,
            baseline: Mutex::new((stamp, original)),
            max_instances,
            machine: Arc::new(machine::System),
        }
    }

    fn baseline(&self) -> (Option<SettingsStamp>, Settings) {
        self.baseline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn move_baseline(&self, saved: &SettingsSnapshot) {
        *self.baseline.lock().unwrap_or_else(PoisonError::into_inner) =
            (Some(saved.stamp.clone()), saved.settings.clone());
    }

    /// Saves and applies the changes a live write does not cover, or with
    /// `None` applies the saved revision.
    async fn save_rest(
        &self,
        settings: Option<Settings>,
        control: &SaveControl,
    ) -> Result<Rest, Unapplied> {
        if self.baseline().1.execution.managed_model().is_some() {
            return self.save_managed(settings, control).await;
        }
        control.begin_apply()?;
        let snapshot = self.persist(settings).await?;
        Ok(self.apply(&snapshot).await)
    }

    async fn persist(&self, settings: Option<Settings>) -> Result<SettingsSnapshot, String> {
        let store = self.store.clone();
        let (stamp, _) = self.baseline();
        let edited = settings.is_some();
        let snapshot = tokio::task::spawn_blocking(move || match (stamp, settings) {
            (Some(stamp), Some(settings)) => store.update(&stamp, settings),
            (None, Some(settings)) => store.initialize(settings),
            (Some(stamp), None) => {
                let snapshot = store.load()?;
                if snapshot.stamp != stamp {
                    return Err(SettingsError::Conflict);
                }
                Ok(snapshot)
            }
            (None, None) => Err(SettingsError::Missing),
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
        if edited {
            self.move_baseline(&snapshot);
        }
        Ok(snapshot)
    }

    async fn save_managed(
        &self,
        settings: Option<Settings>,
        control: &SaveControl,
    ) -> Result<Rest, Unapplied> {
        let current = self.persist(None).await?;
        let edited = settings.is_some();
        let desired = settings.unwrap_or_else(|| current.settings.clone());
        let model = local_managed_model(&desired.execution)?.to_owned();
        let (mut client, status) = connect(&self.paths).await?;
        if !edited && self.is_applied(&status, &current.stamp)? {
            return Ok(Rest::Applied(display_profile(&mut client).await));
        }

        // Use the setup lock order and keep the model pinned through startup.
        let _setup = self.store.lock_setup().map_err(staging_error)?;
        let _model = self
            .store
            .lock_model_download(&model)
            .map_err(staging_error)?;
        let desired = self
            .machine
            .ready(self, &current, desired, &model, &status, control)
            .await?;

        control.begin_apply()?;
        if status.identity.service_id.is_none() {
            self.persist(edited.then_some(desired)).await?;
            return Ok(Rest::ForegroundRestart);
        }

        let activated = self
            .machine
            .activate(self, &current.stamp, desired, &status.identity)
            .await?
            .map_err(|error| match error {
                ServiceError::Busy(_) => Unapplied::Busy,
                ServiceError::SettingsRestored(_) => {
                    format!("{error}. Reopen /settings before retrying.").into()
                }
                _ => error.to_string().into(),
            })?;
        // The transaction checked the exact saved revision before committing.
        // A reconnect is only needed to refresh the terminal's display profile.
        let profile = if let Ok((mut client, live)) = connect(&self.paths).await
            && activated.daemon.as_ref() == Some(&live.identity)
        {
            display_profile(&mut client).await
        } else {
            None
        };
        Ok(Rest::Applied(profile))
    }

    fn candidate(&self, draft: &Draft) -> Result<Settings, String> {
        let (_, mut settings) = self.baseline();
        match (
            &mut settings.execution,
            &draft.model_alias,
            draft.managed_omlx,
        ) {
            (ExecutionSettings::ExternalQwen(external), Some(alias), None) => {
                external.model.clone_from(alias);
            }
            (ExecutionSettings::ManagedOmlx(managed), Some(model), Some(preferences)) => {
                if preferences.instances != managed.instances {
                    let limit = self
                        .max_instances
                        .ok_or("Could not determine the RAM limit for separate model instances.")?;
                    if preferences.instances.get() > limit {
                        return Err(format!(
                            "This Mac supports at most {limit} separate model instances."
                        ));
                    }
                }
                managed.model.clone_from(model);
                managed.instances = preferences.instances;
                managed.idle_timeout_seconds = preferences.idle_timeout_seconds;
            }
            (ExecutionSettings::ManagedLlamaCpp(managed), Some(model), Some(preferences)) => {
                if preferences.instances.get() != 1 {
                    return Err("The Linux CUDA candidate supports one model instance.".into());
                }
                managed.model.clone_from(model);
                managed.idle_timeout_seconds = preferences.idle_timeout_seconds;
            }
            (ExecutionSettings::JournalOnly, None, None) => {}
            _ => return Err("Model settings must match the configured inference backend.".into()),
        }
        if let Some(enabled) = draft.lightpanda {
            if settings.lightpanda_executable.is_none() {
                return Err("Configure the Lightpanda executable before enabling it.".into());
            }
            settings.lightpanda = enabled;
        }
        settings.system_prompt.clone_from(&draft.system_prompt);
        settings.auto_update = draft.auto_update;
        settings.agents = draft.agents;
        settings.appearance = draft.appearance;
        settings.skills.enabled = draft.skills_enabled;
        settings.skills.codex = draft.codex_skills;
        settings.skills.claude = draft.claude_skills;
        settings.skills.user = draft.user_skills;
        settings.skills.project = draft.project_skills;
        settings
            .skills
            .additional_dirs
            .clone_from(&draft.additional_skill_dirs);
        settings.validate().map_err(|error| error.to_string())?;
        Ok(settings)
    }

    async fn apply(&self, snapshot: &SettingsSnapshot) -> Rest {
        match self.activate(snapshot).await {
            Ok(Activation::Applied(profile)) => Rest::Applied(profile),
            Ok(Activation::ForegroundRestartRequired) => Rest::ForegroundRestart,
            Err(error) => Rest::Pending(error),
        }
    }

    async fn activate(&self, snapshot: &SettingsSnapshot) -> Result<Activation, String> {
        let (mut client, status) = connect(&self.paths).await?;
        if !self.is_applied(&status, &snapshot.stamp)? {
            let mode = if status.identity.service_id.is_some() {
                CredentialMode::Service
            } else {
                CredentialMode::Foreground
            };
            if mode == CredentialMode::Service {
                crate::daemon_cli::prepare_execution(
                    &self.paths,
                    &snapshot.settings,
                    status.identity.executable.clone(),
                    mode,
                )
                .map_err(|error| error.to_string())?;
            }
            if mode == CredentialMode::Foreground {
                return Ok(Activation::ForegroundRestartRequired);
            }
            self.service(status.identity.executable)?
                .restart(false)
                .await
                .map_err(|error| error.to_string())?;
            let status;
            (client, status) = connect(&self.paths).await?;
            if !self.is_applied(&status, &snapshot.stamp)? {
                return Err("The active daemon has a different settings revision.".into());
            }
        }
        Ok(Activation::Applied(display_profile(&mut client).await))
    }

    fn service(&self, executable: PathBuf) -> Result<ServiceManager, String> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "HOME is unset.".to_owned())?;
        let spec = ServiceSpec::for_current_user(self.paths.clone(), executable, home)
            .map_err(|error| error.to_string())?;
        ServiceManager::new(spec, Arc::new(SystemCommandRunner)).map_err(|error| error.to_string())
    }

    /// The saved settings are in effect: the daemon started from them, or it
    /// applied every change since startup without a restart.
    fn is_applied(&self, status: &LifecycleStatus, stamp: &SettingsStamp) -> Result<bool, String> {
        let applied = self
            .store
            .load_applied(&self.paths.state)
            .map_err(|error| error.to_string())?;
        Ok(status.admission_open
            && applied_state(Some(stamp), applied.as_ref(), status).is_applied())
    }

    /// Whether a running daemon reads the prompt and skills at each turn. With
    /// no daemon listening, the next one reads them when it starts. Any other
    /// failure, such as a timeout or a refused peer, is an error: the daemon
    /// may predate live settings.
    async fn daemon_reads_turn_settings(&self) -> Result<bool, String> {
        let inspected = tokio::time::timeout(Duration::from_secs(2), async {
            let mut client = match Client::connect(&self.paths).await {
                Ok(client) => client,
                Err(RuntimeError::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            lifecycle_status(&mut client).await.map(Some)
        })
        .await
        .map_err(|_| "Daemon connection timed out.".to_owned())?
        .map_err(|error| error.to_string())?;
        Ok(inspected.is_none_or(|status| status.settings.is_some()))
    }
}

/// Only inspect or stage weights for the backend this executable can run.
fn local_managed_model(execution: &ExecutionSettings) -> Result<&str, String> {
    match execution {
        ExecutionSettings::ManagedOmlx(managed)
            if cfg!(all(target_os = "macos", target_arch = "aarch64")) =>
        {
            Ok(&managed.model)
        }
        ExecutionSettings::ManagedLlamaCpp(managed)
            if cfg!(all(target_os = "linux", target_arch = "x86_64")) =>
        {
            Ok(&managed.model)
        }
        ExecutionSettings::ManagedOmlx(_) => {
            Err("Managed oMLX requires an Apple Silicon Mac.".into())
        }
        ExecutionSettings::ManagedLlamaCpp(_) => {
            Err("Managed llama.cpp requires x86_64 Linux with NVIDIA CUDA.".into())
        }
        _ => Err("Managed model settings are required.".into()),
    }
}

fn staging_error(error: SettingsError) -> Unapplied {
    match error {
        SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => Unapplied::Staging,
        _ => error.to_string().into(),
    }
}

fn settings_applied(profile: Option<DisplayProfile>) -> Applied {
    Applied {
        message: "Shared settings applied.".into(),
        profile,
        retry: None,
    }
}

async fn display_profile(client: &mut Client) -> Option<DisplayProfile> {
    let request = client.request(ClientAction::GetDisplayProfile);
    match tokio::time::timeout(Duration::from_secs(2), request).await {
        Ok(Ok(ServerResult::DisplayProfile(profile))) => profile,
        _ => None,
    }
}

enum Activation {
    ForegroundRestartRequired,
    Applied(Option<DisplayProfile>),
}

async fn connect(paths: &RuntimePaths) -> Result<(Client, LifecycleStatus), String> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut client = Client::connect(paths).await?;
        let status = lifecycle_status(&mut client).await?;
        Ok::<_, quip_runtime::RuntimeError>((client, status))
    })
    .await
    .map_err(|_| "Daemon connection timed out.".to_owned())?
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::{AuthReference, ExternalQwenSettings, ManagedOmlxSettings, ServeOptions};
    use std::num::NonZeroU32;

    #[test]
    fn a_session_says_whether_a_settings_file_exists() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        assert!(!SettingsSource.open(&paths).unwrap().session.exists());
        assert!(!paths.config.join("settings.toml").exists());
        SettingsStore::open(&paths.config)
            .unwrap()
            .initialize(Settings::default())
            .unwrap();
        assert!(SettingsSource.open(&paths).unwrap().session.exists());
    }

    #[tokio::test]
    async fn browser_only_edit_saves_without_service_restart() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        store
            .initialize(Settings {
                lightpanda_executable: Some("/bin/true".into()),
                ..Settings::default()
            })
            .unwrap();
        let Snapshot {
            mut draft, session, ..
        } = SettingsSource.open(&paths).unwrap();
        assert_eq!(draft.lightpanda, Some(true));
        draft.lightpanda = Some(false);
        let result = session.save(Some(draft)).await.unwrap();
        assert_eq!(result.message, "Lightpanda setting saved.");
        let saved = store.load().unwrap().settings;
        assert!(!saved.lightpanda);
        assert_eq!(saved.lightpanda_executable, Some("/bin/true".into()));
    }

    #[test]
    fn mcp_switches_save_one_leaf_and_keep_comments_and_other_settings() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        assert_eq!(
            SettingsSource
                .set_mcp_enabled(&paths, &McpServerRef::Lightpanda, false)
                .unwrap_err(),
            SettingsError::Missing.to_string()
        );
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        let document = r#"# Reviewed settings
schema_version = 1
revision = 0
system_prompt = "Keep this prompt"
lightpanda_executable = "/bin/true"

[execution]
mode = "journal_only"

[appearance]
hide_thinking = true

# Disabled until reviewed
[mcp.servers.notes]
transport = "stdio"
enabled = false # flipped from /mcp
executable = "/bin/sh"
cwd = "/tmp"

[mcp.servers.remote]
transport = "streamable_http"
enabled = false
url = "https://example.invalid/mcp"
"#;
        let before = store.update_document(&initial.stamp, document).unwrap();
        let notes = McpServerRef::Configured("notes".into());

        assert_eq!(SettingsSource.set_mcp_enabled(&paths, &notes, true), Ok(2));
        let saved = store.load().unwrap();
        assert_eq!(
            saved.toml,
            document
                .replace("revision = 0", "revision = 2")
                .replace("enabled = false # flipped", "enabled = true # flipped")
        );
        assert_eq!(saved.settings.appearance, before.settings.appearance);
        assert!(!saved.settings.mcp.servers["remote"].enabled());
        assert_eq!(SettingsSource.set_mcp_enabled(&paths, &notes, true), Ok(2));

        assert_eq!(
            SettingsSource.set_mcp_enabled(&paths, &McpServerRef::Lightpanda, false),
            Ok(3)
        );
        let saved = store.load().unwrap();
        assert!(!saved.settings.lightpanda);
        assert!(saved.toml.contains("# Disabled until reviewed"));
        assert!(saved.settings.mcp.servers["notes"].enabled());
        assert_eq!(saved.settings.system_prompt, "Keep this prompt");
        assert_eq!(
            SettingsSource.set_mcp_enabled(&paths, &McpServerRef::Lightpanda, true),
            Ok(4)
        );
        assert!(store.load().unwrap().settings.lightpanda);

        assert_eq!(
            SettingsSource.set_mcp_enabled(
                &paths,
                &McpServerRef::Configured("missing".into()),
                true
            ),
            Err("unknown MCP server".into())
        );
        assert_eq!(store.load().unwrap().stamp.revision, 4);

        // The executable applies at the next daemon start, so a file that no
        // longer names one refuses Enable, as /settings does.
        let current = store.load().unwrap();
        let mut settings = current.settings;
        settings.lightpanda = false;
        settings.lightpanda_executable = None;
        store.update(&current.stamp, settings).unwrap();
        assert_eq!(
            SettingsSource.set_mcp_enabled(&paths, &McpServerRef::Lightpanda, true),
            Err("configure the Lightpanda executable before enabling it".into())
        );
        assert_eq!(store.load().unwrap().stamp.revision, 5);
        assert!(!root.path().join("state").exists());
    }

    /// `/agents list` reads the agent permissions as the daemon does: the
    /// defaults without a file and the saved ones. While the file cannot be
    /// read whole, as with an unknown key, it reads none, since the daemon
    /// bounds such a file by one it read before.
    #[test]
    fn agent_permissions_are_read_as_the_daemon_reads_them() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let full = quip_types::AgentPermissions::FULL;
        assert_eq!(SettingsSource.agent_permissions(&paths), Some(full));
        let mut settings = Settings::default();
        settings.agents.permissions = quip_types::AgentPermissions::RESEARCH;
        store.initialize(settings).unwrap();
        assert_eq!(
            SettingsSource.agent_permissions(&paths),
            Some(quip_types::AgentPermissions::RESEARCH)
        );
        let saved = std::fs::read_to_string(paths.config.join("settings.toml")).unwrap();
        let unknown = format!("{saved}\n[misspelled]\nkey = true\n");
        std::fs::write(paths.config.join("settings.toml"), unknown).unwrap();
        assert_eq!(SettingsSource.agent_permissions(&paths), None);
        assert_eq!(
            SettingsSource.agent_permissions_problem(&paths),
            Some(PermissionsProblem::Unread("misspelled is unknown".into()))
        );
        std::fs::write(paths.config.join("settings.toml"), "[agents\n").unwrap();
        assert_eq!(SettingsSource.agent_permissions(&paths), None);
        assert_eq!(
            SettingsSource.agent_permissions_problem(&paths),
            Some(PermissionsProblem::Held("invalid TOML at line 1".into()))
        );
        std::fs::write(
            paths.config.join("settings.toml"),
            saved.replace("schema_version = 1", "schema_version = 99"),
        )
        .unwrap();
        assert_eq!(SettingsSource.agent_permissions(&paths), None);
        assert_eq!(SettingsSource.agent_permissions_problem(&paths), None);
    }

    /// `/permissions` writes only the agent permissions, so it works on a
    /// file with a key this version does not know, keeps that key, and
    /// refuses a file that is not TOML with the doctor hint.
    #[test]
    fn permissions_command_writes_a_file_a_whole_save_refuses() {
        use quip_types::AgentPermissions;
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(Settings::default()).unwrap();
        let file = paths.config.join("settings.toml");
        let saved = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{saved}\n[misspelled]\nkey = true\n")).unwrap();
        let written = SettingsSource
            .set_agent_permissions(&paths, AgentPermissions::NO_SHELL)
            .unwrap();
        assert_eq!(
            written,
            PermissionsSaved {
                previous: Some(AgentPermissions::FULL),
                changed: true,
                problem: Some(PermissionsProblem::Unread("misspelled is unknown".into())),
            }
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("[misspelled]\nkey = true\n"), "{text}");
        assert!(text.contains("shell = false"), "{text}");

        std::fs::write(&file, "[agents\n").unwrap();
        assert_eq!(
            SettingsSource.set_agent_permissions(&paths, AgentPermissions::FULL),
            Err("settings.toml has a syntax error; fix it first (quip doctor shows where).".into())
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[agents\n");
    }

    #[tokio::test]
    async fn auto_update_round_trips_without_a_daemon_and_preserves_unrelated_settings() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store
            .initialize(Settings {
                system_prompt: "Keep the prompt".into(),
                execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(
                    root.path().join("python"),
                )),
                ..Settings::default()
            })
            .unwrap();
        assert!(!initial.toml.contains("auto_update"));
        let annotated = format!("# Keep this note\n{}", initial.toml);
        store.update_document(&initial.stamp, &annotated).unwrap();

        for enabled in [false, true] {
            let mut panel = SettingsSource.open(&paths).unwrap();
            assert_eq!(panel.draft.auto_update, !enabled);
            panel.draft.auto_update = enabled;
            panel.session.save(Some(panel.draft)).await.unwrap();
            let saved = store.load().unwrap();
            assert_eq!(saved.settings.auto_update, enabled);
            assert_eq!(saved.toml.contains("auto_update = false"), !enabled);
            assert!(!saved.toml.contains("auto_update = true"));
            assert!(saved.toml.contains("# Keep this note"));
            assert_eq!(saved.settings.system_prompt, initial.settings.system_prompt);
            assert_eq!(saved.settings.execution, initial.settings.execution);
            if enabled {
                assert!(saved.toml.contains("# User update policy"));
                assert!(saved.toml.contains("# Set on this machine"));
            } else {
                let annotated = saved.toml.replace(
                    "auto_update = false",
                    "# User update policy\nauto_update = false # Set on this machine",
                );
                store.update_document(&saved.stamp, &annotated).unwrap();
            }
        }
        assert!(SettingsSource.open(&paths).unwrap().draft.auto_update);
    }

    #[tokio::test]
    async fn agent_settings_save_in_place_and_reject_a_stale_draft() {
        use quip_types::{AgentPermissions, AgentWorkspaceChoice};
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let original = Settings {
            execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(
                "/fixture/python".into(),
            )),
            ..Settings::default()
        };
        store.initialize(original.clone()).unwrap();
        let mut panel = SettingsSource.open(&paths).unwrap();
        let mut stale = SettingsSource.open(&paths).unwrap();
        panel.draft.agents.permissions = AgentPermissions::RESEARCH;
        panel.draft.agents.permissions.spawn = false;
        panel.draft.agents.max_depth = 5u16.try_into().unwrap();
        panel.draft.agents.max_fan_out = 12u16.try_into().unwrap();
        panel.draft.agents.default_workspace = AgentWorkspaceChoice::Research;
        let desired = panel.draft.agents;
        assert_eq!(
            panel.session.save(Some(panel.draft)).await.unwrap().message,
            "Agent settings saved. Permissions apply at the next tool call. Commands already running are not stopped."
        );
        let saved = store.load().unwrap();
        assert_eq!(saved.settings.agents, desired);
        assert_eq!(saved.settings.execution, original.execution);
        assert_eq!(SettingsSource.open(&paths).unwrap().draft.agents, desired);
        stale.draft.agents.permissions.browser = false;
        assert_eq!(
            stale.session.save(Some(stale.draft)).await.err().unwrap(),
            SettingsError::Conflict.to_string()
        );
        assert_eq!(store.load().unwrap().stamp, saved.stamp);
    }

    #[tokio::test]
    async fn interactive_save_preserves_other_settings_and_detects_a_conflict() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut settings = Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                auth: Some(AuthReference::File {
                    path: root.path().join("credential"),
                }),
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        };
        settings.skills.disabled_skills = vec!["example".into()];
        settings.skills.claude_plugins = false;
        store.initialize(settings.clone()).unwrap();

        let mut first = SettingsSource.open(&paths).unwrap();
        let stale = SettingsSource.open(&paths).unwrap();
        assert_eq!(first.models.len(), 2);
        assert!(first.draft.managed_omlx.is_none());
        assert!(first.max_instances.is_none());
        assert!(first.draft.user_skills && first.draft.project_skills);
        first.draft.system_prompt = "Preserve the formatter's output.".into();
        first.draft.codex_skills = false;
        first.draft.project_skills = false;
        first.session.save(Some(first.draft.clone())).await.unwrap();
        let stored = store.load().unwrap();
        assert_eq!(stored.settings.system_prompt, first.draft.system_prompt);
        assert!(!stored.settings.skills.codex);
        assert!(stored.settings.skills.user && !stored.settings.skills.project);
        assert!(stored.toml.contains("project = false"), "{}", stored.toml);
        assert!(!stored.toml.contains("user ="), "{}", stored.toml);
        assert!(!SettingsSource.open(&paths).unwrap().draft.project_skills);
        assert_eq!(stored.settings.skills.disabled_skills, ["example"]);
        assert!(!stored.settings.skills.claude_plugins);
        assert_eq!(stored.settings.execution, settings.execution);
        let error = stale.session.save(None).await.err().unwrap();
        assert_eq!(error, SettingsError::Conflict.to_string());
    }

    #[test]
    fn managed_draft_validates_capacity_without_mutating_service_configuration() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let mut managed = ManagedOmlxSettings::new(root.path().join("python"));
        managed.port = std::num::NonZeroU16::new(41721);
        managed.max_active_runs = 7;
        let original = Settings {
            execution: ExecutionSettings::ManagedOmlx(managed.clone()),
            ..Settings::default()
        };
        let store = SettingsStore::open(&paths.config).unwrap();
        let session = EditSession::new(paths, store, None, original, Some(2));
        let mut draft = Draft {
            model_alias: Some("qwen4-standard".into()),
            managed_omlx: Some(ManagedOmlxDraft {
                instances: NonZeroU32::new(3).unwrap(),
                idle_timeout_seconds: 60,
            }),
            ..Draft::default()
        };
        assert!(session.validate(&draft).unwrap_err().contains("at most 2"));
        let preferences = draft.managed_omlx.as_mut().unwrap();
        preferences.instances = NonZeroU32::new(2).unwrap();
        preferences.idle_timeout_seconds = 59;
        assert!(session.validate(&draft).unwrap_err().contains("60"));
        draft.managed_omlx.as_mut().unwrap().idle_timeout_seconds = 0;
        let candidate = session.candidate(&draft).unwrap();
        managed.instances = NonZeroU32::new(2).unwrap();
        managed.model = "qwen4-standard".into();
        managed.idle_timeout_seconds = 0;
        assert_eq!(candidate.execution, ExecutionSettings::ManagedOmlx(managed));
    }

    #[tokio::test]
    async fn saving_a_foreign_backend_leaves_model_files_and_settings_untouched() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let (execution, diagnostic) = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            (
                ExecutionSettings::ManagedLlamaCpp(Default::default()),
                "x86_64 Linux",
            )
        } else {
            (
                ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new("/fixture/python".into())),
                "Apple Silicon",
            )
        };
        let original = store
            .initialize(Settings {
                execution,
                ..Settings::default()
            })
            .unwrap();
        let mut edit = SettingsSource.open(&paths).unwrap();
        edit.draft.model_alias = Some("qwen4-standard".into());
        let error = edit.session.save(Some(edit.draft)).await.err().unwrap();
        assert!(error.contains(diagnostic), "{error}");
        assert_eq!(store.load().unwrap().stamp, original.stamp);
        assert!(!paths.config.join("models").exists());
    }

    #[test]
    fn linux_model_edits_preserve_cuda_limits_and_reject_a_second_instance() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let managed = quip_runtime::settings::ManagedLlamaSettings {
            context_tokens: 12_288,
            max_active_runs: 4,
            ..Default::default()
        };
        let original = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(managed.clone()),
            ..Settings::default()
        };
        let stamp = store.initialize(original.clone()).unwrap().stamp;
        let opened = SettingsSource.open(&paths).unwrap();
        assert_eq!(opened.max_instances, Some(1));
        let mut draft = opened.draft;
        let fields = draft.managed_omlx.as_mut().unwrap();
        fields.instances = NonZeroU32::new(2).unwrap();
        assert!(
            opened
                .session
                .validate(&draft)
                .unwrap_err()
                .contains("one model instance")
        );
        draft.managed_omlx.as_mut().unwrap().instances = NonZeroU32::MIN;
        draft.managed_omlx.as_mut().unwrap().idle_timeout_seconds = 15;
        draft.model_alias = Some("qwen4-standard".into());
        let edit = EditSession::new(paths, store, Some(stamp), original, Some(1));
        let updated = edit.candidate(&draft).unwrap();
        assert_eq!(
            updated.execution,
            ExecutionSettings::ManagedLlamaCpp(quip_runtime::settings::ManagedLlamaSettings {
                model: "qwen4-standard".into(),
                idle_timeout_seconds: 15,
                ..managed
            })
        );
    }

    struct InProcessDaemon {
        instance: quip_types::CommandId,
        stop: tokio::sync::oneshot::Sender<()>,
        task: tokio::task::JoinHandle<quip_runtime::Result<()>>,
    }

    impl InProcessDaemon {
        /// A foreground daemon that records its applied settings, with or
        /// without reading saved settings after it starts.
        async fn start(paths: &RuntimePaths, store: &SettingsStore, live: bool) -> Self {
            let captured = store.load().unwrap();
            let (ready, listening) = tokio::sync::oneshot::channel();
            let (stop, shutdown) = tokio::sync::oneshot::channel();
            let (recorder, state, startup) = (store.clone(), paths.state.clone(), captured.clone());
            let task = tokio::spawn(quip_runtime::serve_with_options(
                paths.clone(),
                ServeOptions {
                    settings: live.then(|| {
                        quip_runtime::SettingsBaseline::new(
                            store.clone(),
                            Some(captured.clone()),
                            captured.settings.clone(),
                        )
                    }),
                    on_ready: Some(Box::new(move |identity| {
                        recorder
                            .record_applied(&state, Some(&startup), &startup.settings, identity, 1)
                            .map_err(|error| {
                                quip_runtime::RuntimeError::State(error.to_string())
                            })?;
                        let _ = ready.send(identity.instance_id);
                        Ok(())
                    })),
                    ..ServeOptions::default()
                },
                async move {
                    let _ = shutdown.await;
                },
            ));
            let instance = tokio::time::timeout(Duration::from_secs(5), listening)
                .await
                .unwrap()
                .unwrap();
            Self {
                instance,
                stop,
                task,
            }
        }

        async fn stop(self) {
            self.stop.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), self.task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_prompt_save_applies_without_restarting_the_daemon() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(Settings::default()).unwrap();
        let daemon = InProcessDaemon::start(&paths, &store, true).await;

        let mut edit = SettingsSource.open(&paths).unwrap();
        edit.draft.system_prompt = "Use the project style.".into();
        edit.draft.codex_skills = false;
        assert_eq!(
            edit.session.save(Some(edit.draft)).await.unwrap().message,
            "Settings saved. New turns use them."
        );
        // "Apply saved settings" finds both applied revisions current.
        let apply = SettingsSource.open(&paths).unwrap();
        assert_eq!(
            apply.session.save(None).await.unwrap().message,
            "Shared settings applied."
        );
        let (_, status) = connect(&paths).await.unwrap();
        assert_eq!(status.identity.instance_id, daemon.instance);
        let saved = store.load().unwrap();
        assert_eq!(
            status.settings.unwrap().hot,
            Some(saved.stamp.to_revision())
        );

        // A setting read only at startup still needs a restart.
        let mut settings = saved.settings.clone();
        settings.lightpanda_idle_timeout_seconds = 5;
        store.update(&saved.stamp, settings).unwrap();
        let apply = SettingsSource.open(&paths).unwrap();
        assert_eq!(
            apply.session.save(None).await.unwrap().message,
            "Settings saved. Restart the foreground daemon to apply them."
        );
        daemon.stop().await;
    }

    #[tokio::test]
    async fn a_daemon_without_live_settings_still_needs_a_restart_for_the_prompt() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(Settings::default()).unwrap();
        let daemon = InProcessDaemon::start(&paths, &store, false).await;
        let mut edit = SettingsSource.open(&paths).unwrap();
        edit.draft.system_prompt = "Use the project style.".into();
        assert_eq!(
            edit.session.save(Some(edit.draft)).await.unwrap().message,
            "Settings saved. Restart the foreground daemon to apply them."
        );
        assert_eq!(
            store.load().unwrap().settings.system_prompt,
            "Use the project style."
        );
        daemon.stop().await;
    }

    #[tokio::test]
    async fn a_prompt_save_is_pending_when_the_daemon_does_not_answer() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        std::fs::create_dir_all(&paths.state).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(Settings::default()).unwrap();

        // A socket left by a daemon that exited refuses connections, so no
        // daemon is listening and the next one reads the prompt. This one
        // never listens. A listener closed here would keep accepting while
        // another test's thread starts a process, which holds a copy of it
        // until its exec.
        tokio::net::UnixSocket::new_stream()
            .unwrap()
            .bind(paths.socket())
            .unwrap();
        let mut edit = SettingsSource.open(&paths).unwrap();
        edit.draft.system_prompt = "First prompt.".into();
        assert_eq!(
            edit.session.save(Some(edit.draft)).await.unwrap().message,
            "Settings saved. New turns use them."
        );

        // A daemon that accepts and never replies may predate live settings.
        std::fs::remove_file(paths.socket()).unwrap();
        let listener = tokio::net::UnixListener::bind(paths.socket()).unwrap();
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let mut edit = SettingsSource.open(&paths).unwrap();
        edit.draft.system_prompt = "Second prompt.".into();
        assert_eq!(
            edit.session.save(Some(edit.draft)).await.unwrap().message,
            "Settings saved. Application pending. Daemon connection timed out."
        );
        assert_eq!(
            store.load().unwrap().settings.system_prompt,
            "Second prompt."
        );
        silent.abort();
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[tokio::test]
    async fn concurrent_model_download_leaves_the_saved_settings_and_daemon_untouched() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let execution = if cfg!(target_os = "linux") {
            ExecutionSettings::ManagedLlamaCpp(Default::default())
        } else {
            ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(
                std::env::current_exe().unwrap(),
            ))
        };
        let original = store
            .initialize(Settings {
                execution,
                ..Settings::default()
            })
            .unwrap();

        let (ready, listening) = tokio::sync::oneshot::channel();
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let daemon = tokio::spawn(quip_runtime::serve_with_options(
            paths.clone(),
            ServeOptions {
                on_ready: Some(Box::new(move |identity| {
                    let _ = ready.send(identity.instance_id);
                    Ok(())
                })),
                ..ServeOptions::default()
            },
            async move {
                let _ = shutdown.await;
            },
        ));
        let instance = tokio::time::timeout(Duration::from_secs(5), listening)
            .await
            .unwrap()
            .unwrap();
        let mut edit = SettingsSource.open(&paths).unwrap();
        assert!(edit.draft.managed_omlx.is_some());
        edit.draft.model_alias = Some("qwen4-standard".into());
        let _download = store.lock_model_download("qwen4-standard").unwrap();
        let error = edit.session.save(Some(edit.draft)).await.err().unwrap();
        assert!(error.contains("running setup or model download"));
        assert_eq!(store.load().unwrap().toml, original.toml);
        assert_eq!(
            connect(&paths).await.unwrap().1.identity.instance_id,
            instance
        );
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), daemon)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
