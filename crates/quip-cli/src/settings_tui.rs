//! Settings persistence and service activation for the terminal settings editor.

use quip_models::catalog::MODEL_CATALOG;
use quip_runtime::{
    ApplyClass, Client, CredentialMode, ExecutionSettings, RuntimeError, RuntimePaths, Settings,
    SettingsError, SettingsSnapshot, SettingsStamp, SettingsStore, applied_state,
    engine::omlx::maximum_instances,
    lifecycle_status,
    service::{ServiceError, ServiceManager, ServiceSpec, SystemCommandRunner},
    settings::apply::changes,
};
use quip_tui::settings::{
    Applied, Backend, BackendMode, Configured, Draft, ManagedOmlxDraft, ModelSummary, Overview,
    PreferenceFuture, PreferenceRefusal, Preferences, ProfileFuture, ReplaceFuture, SaveControl,
    SaveFuture, Session, Snapshot, Source,
};
use quip_types::{ClientAction, DisplayProfile, LifecycleStatus, McpTransport, ServerResult};
use std::{io, path::PathBuf, sync::Arc, time::Duration};

pub(crate) struct SettingsSource;

/// How many times a preference write reads the settings again after
/// another writer saved first.
const PREFERENCE_RETRIES: usize = 3;

/// The end of the queue of preference writes: it closes when the newest
/// write so far has finished or was dropped. Each write waits for the one
/// made before it, as Pi's `enqueueWrite` chains its settings writes, so
/// two Ctrl+S presses save the second level even when the first write
/// waits for the settings lock.
static PREFERENCE_QUEUE: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>> =
    std::sync::Mutex::new(None);

impl Source for SettingsSource {
    fn set_preference(
        &self,
        paths: &RuntimePaths,
        path: &str,
        value: Option<&str>,
    ) -> PreferenceFuture {
        let write = queue_preference(paths, path, Expect::Any, value);
        Box::pin(async move { write.await.map(|_| ()) })
    }

    fn replace_preference(
        &self,
        paths: &RuntimePaths,
        path: &str,
        expected: Option<&str>,
        value: Option<&str>,
    ) -> ReplaceFuture {
        let write = queue_preference(
            paths,
            path,
            Expect::Holds(expected.map(str::to_owned)),
            value,
        );
        Box::pin(async move {
            match write.await {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err(PreferenceRefusal::Changed),
                Err(error) => Err(PreferenceRefusal::Failed(error)),
            }
        })
    }

    fn display_profile(&self, paths: &RuntimePaths) -> ProfileFuture {
        let paths = paths.clone();
        Box::pin(async move { current_profile(&paths).await })
    }

    fn source_revision(&self, paths: &RuntimePaths) -> Option<String> {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
        let launcher = crate::update_cli::default_install_entry(&home).ok()?;
        let installation =
            crate::source_update::Installation::detect(&launcher, &paths.config).ok()??;
        let running = std::env::current_exe().ok()?;
        installation.revision_of(&running).map(str::to_owned)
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

    fn open(&self, paths: &RuntimePaths) -> Result<Snapshot, String> {
        let store = SettingsStore::open(&paths.config).map_err(|error| error.to_string())?;
        let (stamp, original) = match store.load() {
            Ok(snapshot) => (Some(snapshot.stamp), snapshot.settings),
            Err(SettingsError::Missing) => (None, Settings::default()),
            Err(error) => return Err(error.to_string()),
        };
        let (model_alias, managed_omlx, max_instances) = match &original.execution {
            ExecutionSettings::ExternalQwen(external) => (Some(external.model.clone()), None, None),
            ExecutionSettings::ManagedOmlx(managed) => (
                Some(managed.model.clone()),
                Some(ManagedOmlxDraft {
                    instances: managed.instances,
                    idle_timeout_seconds: managed.idle_timeout_seconds,
                }),
                maximum_instances().ok(),
            ),
            ExecutionSettings::ManagedLlamaCpp(managed) => (
                Some(managed.model.clone()),
                Some(ManagedOmlxDraft {
                    instances: std::num::NonZeroU32::MIN,
                    idle_timeout_seconds: managed.idle_timeout_seconds,
                }),
                Some(1),
            ),
            ExecutionSettings::JournalOnly => (None, None, None),
        };
        let draft = Draft {
            model_alias,
            managed_omlx,
            lightpanda: original
                .lightpanda_executable
                .as_ref()
                .map(|_| original.lightpanda),
            auto_update: original.auto_update,
            agents: original.agents,
            system_prompt: original.system_prompt.clone(),
            appearance: original.appearance,
            skills_enabled: original.skills.enabled,
            codex_skills: original.skills.codex,
            claude_skills: original.skills.claude,
            additional_skill_dirs: original.skills.additional_dirs.clone(),
            context: original.context,
            thinking_default: original.thinking.default,
            goals: original.goals,
        };
        let models = MODEL_CATALOG
            .iter()
            .map(|entry| ModelSummary {
                id: entry.id,
                name: crate::model_cli::model_name(entry),
            })
            .collect();
        let preferences = Preferences {
            ui: original.ui,
            images: original.images,
            context: original.context,
            thinking: original.thinking.clone(),
        };
        let overview = overview(&original);
        Ok(Snapshot {
            draft,
            models,
            max_instances,
            preferences,
            overview,
            session: Arc::new(EditSession {
                paths: paths.clone(),
                store,
                stamp,
                original,
                max_instances,
            }),
        })
    }
}

/// What `/settings` shows read-only: the backend with its configured window,
/// and the MCP servers and extensions with whether each is enabled.
fn overview(settings: &Settings) -> Overview {
    let backend = match &settings.execution {
        ExecutionSettings::JournalOnly => Backend::default(),
        ExecutionSettings::ExternalQwen(external) => Backend {
            mode: BackendMode::ExternalQwen,
            model: Some(external.model.clone()),
            endpoint: Some(external.endpoint.clone()),
            context_tokens: Some(external.context_tokens),
            output_tokens: Some(u64::from(external.output_tokens)),
        },
        ExecutionSettings::ManagedOmlx(managed) => {
            let profile =
                quip_models::catalog::catalog_entry(&managed.model).map(|entry| entry.mac_profile);
            Backend {
                mode: BackendMode::ManagedOmlx,
                model: Some(managed.model.clone()),
                endpoint: None,
                context_tokens: profile.map(|profile| u64::from(profile.context_tokens)),
                output_tokens: profile.map(|profile| u64::from(profile.max_output_tokens)),
            }
        }
        ExecutionSettings::ManagedLlamaCpp(managed) => Backend {
            mode: BackendMode::ManagedLlamaCpp,
            model: Some(managed.model.clone()),
            endpoint: None,
            context_tokens: Some(u64::from(managed.context_tokens)),
            output_tokens: Some(u64::from(managed.output_tokens)),
        },
    };
    Overview {
        backend,
        mcp_servers: settings
            .mcp
            .servers
            .iter()
            .map(|(name, server)| Configured {
                name: name.clone(),
                transport: Some(match server.transport() {
                    McpTransport::Stdio => "stdio",
                    McpTransport::StreamableHttp => "http",
                }),
                enabled: server.enabled(),
            })
            .collect(),
        extensions: settings
            .extensions
            .0
            .iter()
            .map(|(name, extension)| Configured {
                name: name.clone(),
                transport: None,
                enabled: extension.enabled,
            })
            .collect(),
    }
}

/// What a preference write requires of the saved setting before it writes.
enum Expect {
    /// Writes over whatever is saved, as Ctrl+S in `/thinking` does.
    Any,
    /// Writes only while the setting holds this value (`None`: absent or
    /// at its default), as `/pi-settings` saves over the value it showed.
    Holds(Option<String>),
}

/// Queues one preference write behind the writes made before it, as Pi's
/// `enqueueWrite` chains its settings writes. `Ok(None)` means the setting
/// no longer held the expected value, and nothing was written.
fn queue_preference(
    paths: &RuntimePaths,
    path: &str,
    expect: Expect,
    value: Option<&str>,
) -> impl std::future::Future<Output = Result<Option<SettingsSnapshot>, String>> + Send + 'static {
    let config = paths.config.clone();
    let path = path.to_owned();
    let value = value.map(str::to_owned);
    let (finished, next) = tokio::sync::oneshot::channel::<()>();
    let previous = PREFERENCE_QUEUE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replace(next);
    async move {
        if let Some(previous) = previous {
            // Only the sender's drop matters, never a value.
            let _ = previous.await;
        }
        tokio::task::spawn_blocking(move || {
            // Dropped when this write ends, which lets the next one run.
            let _finished = finished;
            let store = SettingsStore::open(&config)?;
            write_preference(&store, &path, &expect, value.as_deref(), || {})
        })
        .await
        .map_err(|error| format!("the settings write stopped: {error}"))?
        .map_err(|error| error.to_string())
    }
}

/// Writes one leaf on the newest saved revision with
/// [`SettingsStore::set`], which keeps the file's comments. When another
/// writer saves between the read and the write, the store refuses the stale
/// revision, and the write reads again, up to [`PREFERENCE_RETRIES`] times.
/// With [`Expect::Holds`], each read first checks that the setting still
/// holds the expected value, and returns `Ok(None)` without writing when it
/// does not: another writer changed that setting, not just another one.
/// Without a file it refuses and creates none: only an explicit save from
/// `/settings` or the settings commands creates the file. `interleave` runs
/// between each read and its write, for tests.
fn write_preference(
    store: &SettingsStore,
    path: &str,
    expect: &Expect,
    value: Option<&str>,
    mut interleave: impl FnMut(),
) -> Result<Option<SettingsSnapshot>, SettingsError> {
    let mut retries = 0;
    loop {
        let current = store.load()?;
        if let Expect::Holds(expected) = expect
            && !current.holds(path, expected.as_deref())?
        {
            return Ok(None);
        }
        interleave();
        match store.set(&current.stamp, path, value) {
            Err(SettingsError::Conflict) if retries < PREFERENCE_RETRIES => retries += 1,
            result => return result.map(Some),
        }
    }
}

struct EditSession {
    paths: RuntimePaths,
    store: SettingsStore,
    stamp: Option<SettingsStamp>,
    original: Settings,
    max_instances: Option<u32>,
}

impl Session for EditSession {
    fn validate(&self, draft: &Draft) -> Result<(), String> {
        self.candidate(draft).map(|_| ())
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
            // Changes the daemon reads after it starts are saved without a
            // restart. A daemon that predates live settings reads the prompt
            // and skills only at startup, so those still go through apply.
            let changes = settings
                .as_ref()
                .map(|candidate| changes(&self.original, candidate))
                .transpose()
                .map_err(|error| error.to_string())?
                .unwrap_or_default();
            let slowest = changes.iter().map(|change| change.class).max();
            let changed = |table: &str| {
                changes
                    .iter()
                    .any(|change| change.path.split('.').next() == Some(table))
            };
            // Only a draft that changed something has a slowest change.
            if let Some(slowest) = slowest
                && slowest < ApplyClass::DaemonStart
            {
                let reads_turn_settings = if slowest < ApplyClass::NextTurn {
                    Ok(true)
                } else {
                    self.daemon_reads_turn_settings().await
                };
                // A save of one table names it; Goal recovery reads its
                // setting only when a daemon starts.
                let only = |table: &str| {
                    changes
                        .iter()
                        .all(|change| change.path.split('.').next() == Some(table))
                };
                let message = if slowest == ApplyClass::NextTurn {
                    "Settings saved. New turns use them."
                } else if only("goals") {
                    "Settings saved. Goal recovery uses it at the next daemon start."
                } else if only("appearance") {
                    "Appearance saved."
                } else if only("lightpanda") {
                    "Lightpanda setting saved."
                } else if only("agents") {
                    "Agent settings saved."
                } else {
                    "Settings saved."
                }
                .to_owned();
                // The display profile shows the saved compaction and default
                // level, so the terminal reads it again from a daemon that
                // answered, as a turn starting now reads them.
                let refresh = matches!(reads_turn_settings, Ok(true))
                    && (changed("context") || changed("thinking"));
                // A daemon that could not be inspected may predate live
                // settings, so the save cannot say the prompt is in effect.
                let message = match reads_turn_settings {
                    Ok(true) => Some(message),
                    Ok(false) => None,
                    Err(error) => Some(format!("Settings saved. Application pending. {error}")),
                };
                if let Some(message) = message {
                    control.begin_apply()?;
                    self.persist(settings).await?;
                    let profile = if refresh {
                        current_profile(&self.paths).await
                    } else {
                        None
                    };
                    return Ok(Applied { message, profile });
                }
            }
            if self.original.execution.managed_model().is_some() {
                return self.save_managed(settings, &control).await;
            }
            control.begin_apply()?;
            let snapshot = self.persist(settings).await?;
            Ok(self.apply(&snapshot).await)
        })
    }
}

impl EditSession {
    async fn persist(&self, settings: Option<Settings>) -> Result<SettingsSnapshot, String> {
        let store = self.store.clone();
        let stamp = self.stamp.clone();
        tokio::task::spawn_blocking(move || match (stamp, settings) {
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
        .map_err(|error| error.to_string())
    }

    async fn save_managed(
        &self,
        settings: Option<Settings>,
        control: &SaveControl,
    ) -> Result<Applied, String> {
        let current = self.persist(None).await?;
        let edited = settings.is_some();
        let desired = settings.unwrap_or_else(|| current.settings.clone());
        let model = local_managed_model(&desired.execution)?;
        let (mut client, status) = connect(&self.paths).await?;
        if !edited && self.is_applied(&status, &current.stamp)? {
            return Ok(settings_applied(display_profile(&mut client).await));
        }

        // Use the setup lock order and keep the model pinned through startup.
        let _setup = self.store.lock_setup().map_err(staging_error)?;
        let _model = self
            .store
            .lock_model_download(model)
            .map_err(staging_error)?;
        let directory = desired
            .model_storage
            .destination(&self.paths.config, model)
            .map_err(|error| error.to_string())?;
        crate::model_cli::check_model_destination(&desired, &self.paths.config, model, &directory)
            .map_err(|error| error.to_string())?;
        let verification = crate::model_cli::platform_weights::verified_model_path(
            &self.paths.config,
            model,
            &directory,
        );
        let desired = match verification {
            Ok(_) => desired,
            Err(error) => {
                let verify_message = format!(
                    "Model files need verification. Run `quip model download {model}` and retry. {error}"
                );
                #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                return Err(verify_message);

                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                {
                    if current.settings.execution.managed_model() == Some(model) {
                        return Err(verify_message);
                    }
                    let progress = control.clone();
                    let staged = crate::model_cli::stage_settings_model(
                        &self.paths.config,
                        &desired,
                        model,
                        control.cancellation(),
                        move |phase, sample| {
                            let (percent, detail) = crate::asset_download::progress_summary(sample);
                            progress.transfer(phase, percent, detail);
                        },
                    )
                    .await?;
                    // A concurrent edit or daemon replacement invalidates the reviewed operation.
                    self.persist(None).await?;
                    if connect(&self.paths).await?.1.identity != status.identity {
                        return Err(
                            "The daemon changed during the download. Retry Save and apply changes."
                                .into(),
                        );
                    }
                    let model = model.to_owned();
                    let mut staged_settings = desired;
                    if directory.canonicalize().ok().as_ref() != Some(&staged) {
                        staged_settings
                            .model_storage
                            .locations
                            .insert(model, staged);
                    }
                    staged_settings
                }
            }
        };
        let mode = if status.identity.service_id.is_some() {
            CredentialMode::Service
        } else {
            CredentialMode::Foreground
        };
        crate::daemon_cli::prepare_execution(
            &self.paths,
            &desired,
            status.identity.executable.clone(),
            mode,
        )
        .map_err(|error| error.to_string())?;

        control.begin_apply()?;
        if status.identity.service_id.is_none() {
            self.persist(edited.then_some(desired)).await?;
            return Ok(Applied {
                message: "Settings saved. Restart the foreground daemon to apply them.".into(),
                profile: None,
            });
        }

        let manager = self.service(status.identity.executable.clone())?;
        let activated = manager
            .activate_settings(&current.stamp, desired, &status.identity)
            .await
            .map_err(|error| match error {
                ServiceError::Busy(_) => {
                    "Settings application deferred. Retry after the current work finishes.".into()
                }
                ServiceError::SettingsRestored(_) => {
                    format!("{error}. Reopen /settings before retrying.")
                }
                _ => error.to_string(),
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
        Ok(settings_applied(profile))
    }

    fn candidate(&self, draft: &Draft) -> Result<Settings, String> {
        let mut settings = self.original.clone();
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
        settings
            .skills
            .additional_dirs
            .clone_from(&draft.additional_skill_dirs);
        settings.context = draft.context;
        settings.thinking.default = draft.thinking_default;
        settings.goals = draft.goals;
        settings.validate().map_err(|error| error.to_string())?;
        Ok(settings)
    }

    async fn apply(&self, snapshot: &SettingsSnapshot) -> Applied {
        let (message, profile) = match self.activate(snapshot).await {
            Ok(Activation::Applied(profile)) => return settings_applied(profile),
            Ok(Activation::ForegroundRestartRequired) => (
                "Settings saved. Restart the foreground daemon to apply them.".into(),
                None,
            ),
            Err(error) => (
                format!("Settings saved. Application pending. {error}"),
                None,
            ),
        };
        Applied { message, profile }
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

fn staging_error(error: SettingsError) -> String {
    match error {
        SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
            "Settings application deferred. Wait for the running setup or model download, then retry."
                .into()
        }
        _ => error.to_string(),
    }
}

fn settings_applied(profile: Option<DisplayProfile>) -> Applied {
    Applied {
        message: "Shared settings applied.".into(),
        profile,
    }
}

/// The running daemon's display profile, or `None` when none answers
/// within two seconds.
async fn current_profile(paths: &RuntimePaths) -> Option<DisplayProfile> {
    let mut client = tokio::time::timeout(Duration::from_secs(2), Client::connect(paths))
        .await
        .ok()?
        .ok()?;
    display_profile(&mut client).await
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

    /// Ctrl+S in `/thinking` writes one leaf in place: the rest of the file,
    /// its comments included, stays as it was, and `None` removes the key.
    #[tokio::test]
    async fn a_preference_write_changes_one_key_and_keeps_the_rest_of_the_file() {
        use quip_types::PiThinkingLevel;
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store
            .initialize(Settings {
                system_prompt: "Keep the prompt".into(),
                ..Settings::default()
            })
            .unwrap();
        let annotated = format!("# Keep this note\n{}", initial.toml);
        let annotated = store.update_document(&initial.stamp, &annotated).unwrap();

        SettingsSource
            .set_preference(&paths, "thinking.default", Some("xhigh"))
            .await
            .unwrap();
        let saved = store.load().unwrap();
        assert_eq!(
            saved.settings.thinking.default,
            Some(PiThinkingLevel::Xhigh)
        );
        assert_eq!(saved.settings.revision, annotated.settings.revision + 1);
        assert!(
            saved.toml.starts_with("# Keep this note\n"),
            "{}",
            saved.toml
        );
        assert_eq!(saved.settings.system_prompt, "Keep the prompt");
        let mut expected = annotated.settings.clone();
        expected.revision = saved.settings.revision;
        expected.thinking.default = Some(PiThinkingLevel::Xhigh);
        assert!(saved.settings == expected);

        SettingsSource
            .set_preference(&paths, "thinking.default", None)
            .await
            .unwrap();
        let removed = store.load().unwrap();
        assert_eq!(removed.settings.thinking.default, None);
        assert!(!removed.toml.contains("default ="), "{}", removed.toml);
        assert!(removed.toml.starts_with("# Keep this note\n"));

        let error = SettingsSource
            .set_preference(&paths, "thinking.default", Some("loud"))
            .await
            .unwrap_err();
        assert!(error.starts_with("invalid settings"), "{error}");
        assert_eq!(store.load().unwrap().stamp, removed.stamp);
    }

    /// A preference write never creates the settings file: that takes an
    /// explicit save.
    #[tokio::test]
    async fn a_preference_write_without_a_file_refuses_and_creates_none() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        assert_eq!(
            SettingsSource
                .set_preference(&paths, "thinking.default", Some("low"))
                .await,
            Err(SettingsError::Missing.to_string())
        );
        assert!(!root.path().join("config").exists());
        assert!(!root.path().join("state").exists());
    }

    /// Preference writes land in the order they were made, as Pi queues
    /// its settings writes: a later write that runs first waits for the
    /// earlier one, so the later value is the one kept.
    #[tokio::test]
    async fn preference_writes_land_in_the_order_they_were_made() {
        use quip_types::PiThinkingLevel;
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(Settings::default()).unwrap();

        let first = SettingsSource.set_preference(&paths, "thinking.default", Some("xhigh"));
        let second =
            tokio::spawn(SettingsSource.set_preference(&paths, "thinking.default", Some("low")));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!second.is_finished(), "the later write ran first");
        assert_eq!(store.load().unwrap().settings.thinking.default, None);

        first.await.unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(
            store.load().unwrap().settings.thinking.default,
            Some(PiThinkingLevel::Low)
        );

        // A write dropped before it ran does not hold up the next one.
        drop(SettingsSource.set_preference(&paths, "thinking.default", Some("high")));
        SettingsSource
            .set_preference(&paths, "thinking.default", Some("xhigh"))
            .await
            .unwrap();
        assert_eq!(
            store.load().unwrap().settings.thinking.default,
            Some(PiThinkingLevel::Xhigh)
        );
    }

    /// A save from another writer between the read and the write makes the
    /// write read again and keep both changes; after three retries it gives
    /// up and leaves the other writer's save in place.
    #[test]
    fn a_preference_write_retries_three_times_on_a_newer_revision() {
        use quip_types::PiThinkingLevel;
        /// Saves a new prompt elsewhere before each of the first `limit` writes.
        fn save_elsewhere(store: &SettingsStore, limit: usize) -> impl FnMut() + '_ {
            let mut writes = 0;
            move || {
                if writes < limit {
                    writes += 1;
                    let current = store.load().unwrap();
                    let prompt = format!("other writer {writes}");
                    store
                        .set(&current.stamp, "system_prompt", Some(&prompt))
                        .unwrap();
                }
            }
        }
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        store.initialize(Settings::default()).unwrap();
        let other = store.clone();

        let saved = write_preference(
            &store,
            "thinking.default",
            &Expect::Any,
            Some("high"),
            save_elsewhere(&other, 3),
        )
        .unwrap()
        .unwrap();
        assert_eq!(saved.settings.thinking.default, Some(PiThinkingLevel::High));
        assert_eq!(saved.settings.system_prompt, "other writer 3");
        assert_eq!(store.load().unwrap().stamp, saved.stamp);

        // The first try and three retries each meet a newer revision.
        let error = write_preference(
            &store,
            "thinking.default",
            &Expect::Any,
            Some("low"),
            save_elsewhere(&other, 8),
        )
        .unwrap_err();
        assert!(matches!(error, SettingsError::Conflict), "{error}");
        let current = store.load().unwrap().settings;
        assert_eq!(current.thinking.default, Some(PiThinkingLevel::High));
        assert_eq!(current.system_prompt, "other writer 4");
    }

    /// `/pi-settings` saves over the value it showed: a change made
    /// elsewhere to the same key is kept and refused, while a change to
    /// another key is kept beside the write.
    #[tokio::test]
    async fn a_replacing_write_saves_only_over_the_value_it_expects() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        assert_eq!(
            SettingsSource
                .replace_preference(&paths, "ui.editor_padding_x", Some("0"), Some("1"))
                .await,
            Err(PreferenceRefusal::Failed(
                SettingsError::Missing.to_string()
            ))
        );
        assert!(!root.path().join("config").exists());
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        let annotated = format!("# Keep this note\n{}", initial.toml);
        store.update_document(&initial.stamp, &annotated).unwrap();

        // A default holds as the value or as an absent key.
        SettingsSource
            .replace_preference(&paths, "ui.editor_padding_x", Some("0"), Some("2"))
            .await
            .unwrap();
        SettingsSource
            .replace_preference(&paths, "thinking.models.\"qwen3.5\"", None, Some("low"))
            .await
            .unwrap();
        let saved = store.load().unwrap();
        assert_eq!(saved.settings.ui.editor_padding_x, 2);
        assert_eq!(saved.settings.thinking.models["qwen3.5"], "low");
        assert!(saved.toml.starts_with("# Keep this note\n"));

        // Another client saves the same key: the write is refused and the
        // other client's value stays.
        store
            .set(&saved.stamp, "ui.editor_padding_x", Some("3"))
            .unwrap();
        let before = store.load().unwrap();
        assert_eq!(
            SettingsSource
                .replace_preference(&paths, "ui.editor_padding_x", Some("2"), Some("1"))
                .await,
            Err(PreferenceRefusal::Changed)
        );
        assert_eq!(store.load().unwrap().stamp, before.stamp);

        // A change to another key does not stop the write.
        store
            .set(&before.stamp, "ui.tree_filter_mode", Some("all"))
            .unwrap();
        SettingsSource
            .replace_preference(&paths, "thinking.models.\"qwen3.5\"", Some("low"), None)
            .await
            .unwrap();
        let cleared = store.load().unwrap();
        assert!(cleared.settings.thinking.models.is_empty());
        assert!(!cleared.toml.contains("[thinking"), "{}", cleared.toml);
        assert_eq!(
            cleared.settings.ui.tree_filter_mode,
            quip_types::TreeFilterMode::All
        );
        assert_eq!(cleared.settings.ui.editor_padding_x, 3);
    }

    /// The check and the write read the same revision: a save of the key
    /// between them makes the write read again and find the change.
    #[test]
    fn a_replacing_write_checks_the_value_again_after_a_newer_revision() {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        store.initialize(Settings::default()).unwrap();
        let other = store.clone();
        let mut saved = false;
        let result = write_preference(
            &store,
            "ui.double_escape_action",
            &Expect::Holds(Some("tree".into())),
            Some("fork"),
            || {
                if !std::mem::replace(&mut saved, true) {
                    let current = other.load().unwrap();
                    other
                        .set(&current.stamp, "ui.double_escape_action", Some("none"))
                        .unwrap();
                }
            },
        )
        .unwrap();
        assert!(result.is_none());
        assert_eq!(
            store.load().unwrap().settings.ui.double_escape_action,
            quip_types::DoubleEscapeAction::None
        );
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

    /// The terminal reads `[ui]` and the other preference tables from the
    /// snapshot it opens at startup; without a settings file they are the
    /// defaults, and an unreadable file is an error the terminal reports.
    #[test]
    fn a_snapshot_carries_the_saved_preference_tables() {
        use quip_types::{DoubleEscapeAction, QuietStartup, TreeFilterMode, TuiMode};
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        assert_eq!(
            SettingsSource.open(&paths).unwrap().preferences,
            Preferences::default()
        );

        let store = SettingsStore::open(&paths.config).unwrap();
        let mut settings = Settings::default();
        settings.ui.tui_mode = TuiMode::Regular;
        settings.ui.double_escape_action = DoubleEscapeAction::Fork;
        settings.ui.tree_filter_mode = TreeFilterMode::UserOnly;
        settings.ui.quiet_startup = QuietStartup::Header;
        settings.ui.editor_padding_x = 2;
        settings.ui.autocomplete_max_visible = 3;
        settings.images.block_images = true;
        settings.context.auto_compaction = false;
        settings
            .thinking
            .models
            .insert("qwen3.5".into(), "low".into());
        let saved = store.initialize(settings).unwrap().settings;
        let preferences = SettingsSource.open(&paths).unwrap().preferences;
        assert_eq!(
            preferences,
            Preferences {
                ui: saved.ui,
                images: saved.images,
                context: saved.context,
                thinking: saved.thinking,
            }
        );
        assert_eq!(preferences.ui.tree_filter_mode, TreeFilterMode::UserOnly);

        std::fs::write(
            paths.config.join("settings.toml"),
            "schema_version = 1\nrevision = 3\n[execution]\nmode = \"journal_only\"\n\
             [ui]\ntui_mode = \"sideways\"\n",
        )
        .unwrap();
        let error = SettingsSource.open(&paths).err().unwrap();
        assert!(error.starts_with("invalid settings"), "{error}");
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
            "Agent settings saved."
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
        first.draft.system_prompt = "Preserve the formatter's output.".into();
        first.draft.codex_skills = false;
        first.session.save(Some(first.draft.clone())).await.unwrap();
        let stored = store.load().unwrap();
        assert_eq!(stored.settings.system_prompt, first.draft.system_prompt);
        assert!(!stored.settings.skills.codex);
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
        let session = EditSession {
            paths,
            store,
            original,
            stamp: None,
            max_instances: Some(2),
        };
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
        let edit = EditSession {
            paths,
            store,
            stamp: Some(stamp),
            original,
            max_instances: Some(1),
        };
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
            // An external backend runs as `quip daemon run` would run it;
            // nothing reaches its endpoint until a turn starts.
            let execution = crate::daemon_cli::prepare_execution(
                paths,
                &captured.settings,
                std::env::current_exe().unwrap(),
                CredentialMode::Foreground,
            )
            .unwrap()
            .execution;
            let (ready, listening) = tokio::sync::oneshot::channel();
            let (stop, shutdown) = tokio::sync::oneshot::channel();
            let (recorder, state, startup) = (store.clone(), paths.state.clone(), captured.clone());
            let task = tokio::spawn(quip_runtime::serve_with_options(
                paths.clone(),
                ServeOptions {
                    execution,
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

    /// `/settings` edits `[context]`, `[thinking].default` and `[goals]` in
    /// its draft and shows the backend, MCP servers and extensions as saved.
    #[tokio::test]
    async fn the_panel_maps_its_new_rows_and_reports_each_save() {
        use quip_types::PiThinkingLevel;
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        let document = format!(
            "# Keep this note\n{}\n[thinking.models]\n\"qwen4-standard\" = \"low\"\n\n\
             [mcp.servers.files]\ntransport = \"stdio\"\nenabled = true\n\
             executable = \"/bin/cat\"\ncwd = \"/tmp\"\n\n\
             [mcp.servers.search]\ntransport = \"streamable_http\"\n\
             url = \"https://127.0.0.1:1/mcp\"\n\n\
             [extensions.hello]\ncommand = \"/bin/cat\"\n",
            initial.toml.trim_end()
        );
        store.update_document(&initial.stamp, &document).unwrap();

        let panel = SettingsSource.open(&paths).unwrap();
        assert_eq!(
            panel.overview,
            Overview {
                backend: Backend::default(),
                mcp_servers: vec![
                    Configured {
                        name: "files".into(),
                        transport: Some("stdio"),
                        enabled: true,
                    },
                    Configured {
                        name: "search".into(),
                        transport: Some("http"),
                        enabled: false,
                    },
                ],
                extensions: vec![Configured {
                    name: "hello".into(),
                    transport: None,
                    enabled: false,
                }],
            }
        );
        let mut draft = panel.draft;
        assert!(draft.context.auto_compaction && draft.goals.resume_after_restart);
        assert_eq!(draft.thinking_default, None);
        draft.context.auto_compaction = false;
        draft.context.reserve_tokens = Some(32_768);
        draft.thinking_default = Some(PiThinkingLevel::Xhigh);
        assert_eq!(
            panel.session.save(Some(draft)).await.unwrap().message,
            "Settings saved. New turns use them."
        );
        let saved = store.load().unwrap();
        assert!(
            saved.toml.starts_with("# Keep this note\n"),
            "{}",
            saved.toml
        );
        assert!(!saved.settings.context.auto_compaction);
        assert_eq!(saved.settings.context.reserve_tokens, Some(32_768));
        assert_eq!(saved.settings.context.keep_recent_tokens, None);
        assert_eq!(
            saved.settings.thinking.default,
            Some(PiThinkingLevel::Xhigh)
        );
        assert_eq!(saved.settings.thinking.models["qwen4-standard"], "low");
        assert_eq!(saved.settings.mcp.servers.len(), 2);

        // Goal recovery reads its setting only when a daemon starts.
        let panel = SettingsSource.open(&paths).unwrap();
        let mut draft = panel.draft;
        assert_eq!(draft.context.reserve_tokens, Some(32_768));
        assert_eq!(draft.thinking_default, Some(PiThinkingLevel::Xhigh));
        draft.goals.resume_after_restart = false;
        let applied = panel.session.save(Some(draft)).await.unwrap();
        assert_eq!(
            applied.message,
            "Settings saved. Goal recovery uses it at the next daemon start."
        );
        assert!(applied.profile.is_none());
        assert!(!store.load().unwrap().settings.goals.resume_after_restart);

        // Goals with anything else take the other change's message.
        let panel = SettingsSource.open(&paths).unwrap();
        let mut draft = panel.draft;
        draft.goals.resume_after_restart = true;
        draft.appearance.hide_thinking = !draft.appearance.hide_thinking;
        assert_eq!(
            panel.session.save(Some(draft)).await.unwrap().message,
            "Settings saved."
        );

        // A reserve out of range is refused before anything is written.
        let panel = SettingsSource.open(&paths).unwrap();
        let mut draft = panel.draft;
        draft.context.reserve_tokens = Some(0);
        assert!(
            panel
                .session
                .validate(&draft)
                .unwrap_err()
                .contains("between 1 and 16,777,216")
        );
    }

    /// The backend overview follows each execution mode's configured window.
    #[test]
    fn the_overview_reports_each_backends_configured_window() {
        let external = Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                endpoint: "http://127.0.0.1:9/v1/chat/completions".into(),
                context_tokens: 32_768,
                output_tokens: 2_048,
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        };
        assert_eq!(
            overview(&external).backend,
            Backend {
                mode: BackendMode::ExternalQwen,
                model: Some("local-qwen4".into()),
                endpoint: Some("http://127.0.0.1:9/v1/chat/completions".into()),
                context_tokens: Some(32_768),
                output_tokens: Some(2_048),
            }
        );
        let omlx = Settings {
            execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(
                "/fixture/python".into(),
            )),
            ..Settings::default()
        };
        let profile = quip_models::catalog::MAC_QWEN_PROFILE;
        assert_eq!(
            overview(&omlx).backend,
            Backend {
                mode: BackendMode::ManagedOmlx,
                model: Some(quip_models::catalog::DEFAULT_MODEL_ID.into()),
                endpoint: None,
                context_tokens: Some(u64::from(profile.context_tokens)),
                output_tokens: Some(u64::from(profile.max_output_tokens)),
            }
        );
        let llama = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        };
        assert_eq!(
            overview(&llama).backend,
            Backend {
                mode: BackendMode::ManagedLlamaCpp,
                model: Some(quip_models::catalog::DEFAULT_MODEL_ID.into()),
                endpoint: None,
                context_tokens: Some(32_768),
                output_tokens: Some(1_024),
            }
        );
        assert_eq!(overview(&Settings::default()), Overview::default());
    }

    /// The panel reads the running daemon's display profile, and a save of
    /// `[context]` or `[thinking]` returns the profile with it, so the
    /// footer's ` (auto)` and the context page follow the save at once.
    #[tokio::test]
    async fn a_context_save_returns_the_daemons_new_display_profile() {
        use quip_types::ContextClamp;
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        assert_eq!(SettingsSource.display_profile(&paths).await, None);
        let store = SettingsStore::open(&paths.config).unwrap();
        store
            .initialize(Settings {
                execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                    endpoint: "http://127.0.0.1:9/v1/chat/completions".into(),
                    context_tokens: 32_768,
                    output_tokens: 2_048,
                    ..ExternalQwenSettings::default()
                }),
                ..Settings::default()
            })
            .unwrap();
        let daemon = InProcessDaemon::start(&paths, &store, true).await;
        let before = SettingsSource.display_profile(&paths).await.unwrap();
        assert!(before.automatic_compaction);
        let policy = before.context_policy.unwrap();
        assert_eq!(policy.reserve.configured, None);

        let mut panel = SettingsSource.open(&paths).unwrap();
        assert_eq!(panel.overview.backend.mode, BackendMode::ExternalQwen);
        panel.draft.context.auto_compaction = false;
        panel.draft.context.reserve_tokens = Some(65_536);
        let applied = panel.session.save(Some(panel.draft)).await.unwrap();
        assert_eq!(applied.message, "Settings saved. New turns use them.");
        let profile = applied.profile.expect("the daemon answered");
        assert!(!profile.automatic_compaction);
        let reserve = profile.context_policy.unwrap().reserve;
        assert_eq!(reserve.configured, Some(65_536));
        assert_eq!(reserve.tokens, 8_192);
        assert_eq!(reserve.clamp, Some(ContextClamp::Backend));
        assert_eq!(SettingsSource.display_profile(&paths).await, Some(profile));

        // A save that leaves the profile's settings alone reads nothing.
        let mut panel = SettingsSource.open(&paths).unwrap();
        panel.draft.codex_skills = !panel.draft.codex_skills;
        let applied = panel.session.save(Some(panel.draft)).await.unwrap();
        assert_eq!(applied.message, "Settings saved. New turns use them.");
        assert!(applied.profile.is_none());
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
        // daemon is listening and the next one reads the prompt.
        drop(std::os::unix::net::UnixListener::bind(paths.socket()).unwrap());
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
