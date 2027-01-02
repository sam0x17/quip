//! Settings persistence and service activation for the terminal settings editor.

pub(crate) mod gpus;
mod live;
#[cfg(test)]
mod live_tests;
mod machine;
mod plans;
pub(crate) mod prepare;

use live::{Rest, Saved, Unapplied};
use machine::Machine;
use quip_models::catalog::{MODEL_CATALOG, catalog_entry, mac_dflash};
use quip_runtime::{
    Client, CredentialMode, ExecutionSettings, RuntimeError, RuntimePaths, Settings, SettingsError,
    SettingsSnapshot, SettingsStamp, SettingsStore, applied_state,
    capacity::{
        CapacityCandidate, CapacityProbeReport, CapacityReceipt, CapacityTarget, ReceiptLookup,
        alternative_candidate_id, grouped, plan::memory_mode_costs, read_candidate, read_report,
        utc_date,
    },
    engine::omlx::maximum_instances_with_reserve,
    lifecycle_status,
    service::{ServiceError, ServiceManager, ServiceSpec, SystemCommandRunner},
};
use quip_tui::settings::{
    Applied, Backend, BackendMode, Configured, Draft, FixedRows, InstanceReport, InstanceRow,
    InstancesCheck, ManagedOmlxDraft, MemoryChoices, MemoryOption, ModelSummary, Overview,
    PermissionsProblem, PermissionsSaved, PreferenceFuture, PreferenceRefusal, Preferences,
    ProfileFuture, ReplaceFuture, SaveControl, SaveFuture, Session, Snapshot, Source,
};
use quip_types::{
    CapacityApplyRequest, CapacityCommand, CapacityProbeRequest, CapacityScope, CapacityStart,
    CapacityTrigger, ClientAction, DisplayProfile, LifecycleStatus, McpServerRef, McpTransport,
    MemoryMode, Revision, ServerResult,
};
use std::{
    io,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

pub(crate) struct SettingsSource;

/// How many times a preference write reads the settings again after
/// another writer saved first.
const PREFERENCE_RETRIES: usize = 3;

/// The end of the queue of preference writes: it closes when the newest
/// write so far has finished or was dropped. Each write waits for the one
/// made before it, so two Ctrl+T presses save the second choice even when
/// the first write waits for the settings lock.
static PREFERENCE_QUEUE: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>> =
    std::sync::Mutex::new(None);

impl Source for SettingsSource {
    fn prepare_model(&self, paths: &RuntimePaths, model: String) -> Option<PreferenceFuture> {
        let paths = paths.clone();
        Some(Box::pin(async move {
            prepare::model(&paths, &model, None, || Ok(()))
                .await
                .map_err(str::to_owned)
        }))
    }

    fn terminal_download(&self) -> Option<&dyn quip_tui::settings::TerminalDownload> {
        Some(self)
    }

    fn catalog_commands(&self) -> Option<fn(&RuntimePaths, &mut quip_tui::settings::ModelCatalog)> {
        Some(crate::model_cli::catalog_commands)
    }

    fn model_catalog(&self, paths: &RuntimePaths) -> Option<quip_tui::settings::ModelCatalog> {
        let host = crate::model_cli::Host::current();
        host.inventory_for(paths).catalog()
    }

    fn instances_only(&self, paths: &RuntimePaths) -> Option<Result<InstancesCheck, String>> {
        Some(
            crate::probe_cli::instances_decision(paths)
                .map(|decision| InstancesCheck {
                    message: decision.message,
                    probe: decision.probe,
                })
                .map_err(|error| error.to_string()),
        )
    }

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

    fn security(&self, paths: &RuntimePaths) -> Option<quip_types::SecurityPreferences> {
        let store = SettingsStore::open(&paths.config).ok()?;
        match store.load() {
            Ok(snapshot) => Some(snapshot.settings.security),
            Err(SettingsError::Missing) => Some(quip_types::SecurityPreferences::default()),
            Err(_) => None,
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
        Self::open_stamped(paths).map(|(view, _)| view)
    }
}

impl SettingsSource {
    /// Retain the session for Connect so it can return the exact revision
    /// the editor opened or wrote, even when a save only partly succeeded.
    pub(crate) fn open_stamped(
        paths: &RuntimePaths,
    ) -> Result<(Snapshot, Arc<EditSession>), String> {
        let store = SettingsStore::open(&paths.config).map_err(|error| error.to_string())?;
        let (stamp, original) = match store.load() {
            Ok(snapshot) => (Some(snapshot.stamp), snapshot.settings),
            Err(SettingsError::Missing) => (None, Settings::default()),
            Err(error) => return Err(error.to_string()),
        };
        let max_instances = match &original.execution {
            ExecutionSettings::ManagedOmlx(mac) => {
                maximum_instances_with_reserve(mac.os_reserve_percent).ok()
            }
            ExecutionSettings::ManagedLlamaCpp(_) => Some(1),
            ExecutionSettings::ExternalQwen(_) | ExecutionSettings::JournalOnly => None,
        };
        let instance_report = instance_report(&original, paths, max_instances);
        let memory = memory_choices(&original, paths);
        let target = CapacityTarget::for_installation(&original, paths);
        let hardware_probe = hardware_probe(&original, paths, target.as_ref());
        let mut draft = draft(&original);
        // Show the measured count or, before a matching measurement, the
        // lazy copies that fit the automatic or pinned window.
        if let Some(managed) = &mut draft.managed_omlx
            && matches!(original.execution, ExecutionSettings::ManagedOmlx(_))
            && managed.automatic
            && draft.fixed_rows.is_none()
            && let Some(count) = instance_report
                .as_ref()
                .map(|report| report.measured)
                .or_else(|| target.as_ref().map(|target| target.profile.instances))
                .and_then(std::num::NonZeroU32::new)
        {
            managed.instances = count;
        }
        // The managed engine serves only the models whose files are
        // installed and verified; `/model` installs the others.
        let host = crate::model_cli::Host {
            platform: crate::model_cli::Platform::current(),
            legacy: None,
            defaults: None,
        };
        let inventory = crate::model_cli::inventory(&paths.config, &host);
        let models = MODEL_CATALOG
            .iter()
            .map(|entry| {
                let installed = inventory.models.iter().find(|model| {
                    model.entry.id == entry.id
                        && model.state == crate::model_cli::ModelState::Installed
                });
                ModelSummary {
                    id: entry.id,
                    name: installed
                        .map_or_else(|| crate::model_cli::model_name(entry), |model| model.name),
                    installed: installed.is_some(),
                }
            })
            .collect();
        let preferences = Preferences {
            ui: original.ui,
            queue: original.queue_modes(),
            images: original.images,
            context: original.context,
            thinking: original.thinking.clone(),
            default_project_trust: original.default_project_trust,
        };
        let overview = overview(&original, target.map(|t| t.fallback));
        let theme_paths = original.theme_paths.clone();
        let session = Arc::new(EditSession::new(
            paths.clone(),
            store,
            stamp,
            original,
            max_instances,
        ));
        Ok((
            Snapshot {
                draft,
                models,
                max_instances,
                theme_paths,
                instance_report,
                memory,
                hardware_probe,
                preferences,
                overview,
                session: session.clone(),
            },
            session,
        ))
    }
}

/// The backend with its configured window and the configured MCP servers.
fn overview(settings: &Settings, fallback: Option<u64>) -> Overview {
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
                context_tokens: managed
                    .context_tokens
                    .map(u64::from)
                    .or(fallback)
                    .or_else(|| profile.map(|p| u64::from(p.context_tokens))),
                output_tokens: profile.map(|profile| u64::from(profile.max_output_tokens)),
            }
        }
        ExecutionSettings::ManagedLlamaCpp(managed) => {
            // The live ceiling, which may include a measurement, is shown separately.
            let context = managed
                .context_tokens
                .or_else(|| fallback.and_then(|value| u32::try_from(value).ok()))
                .unwrap_or_else(|| managed.configured_context_tokens());
            Backend {
                mode: BackendMode::ManagedLlamaCpp,
                model: Some(managed.model.clone()),
                endpoint: None,
                context_tokens: Some(u64::from(context)),
                output_tokens: Some(u64::from(managed.output_tokens_for(context))),
            }
        }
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
    }
}

/// What a preference write requires of the saved setting before it writes.
enum Expect {
    /// Writes over whatever is saved, as Ctrl+T's choice does.
    Any,
    /// Writes only while the setting holds this value (`None`: absent or
    /// at its default), as `/settings` saves over the value it showed.
    Holds(Option<String>),
}

/// Queues one preference write behind the writes made before it.
/// `Ok(None)` means the setting no longer held the expected value, and
/// nothing was written.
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

/// Validation requires exactly one resident copy with both limits.
fn fixed_rows(settings: &Settings) -> Option<FixedRows> {
    let plan = settings.capacity.plan.as_ref()?;
    Some(FixedRows {
        requests: plan.copies.first()?.sequences?,
        window_tokens: plan.window_tokens?,
        remove: false,
    })
}

/// Older clients omit this field. Validate the keys the editor did send
/// against the service's backend and catalog before changing any setting.
pub(crate) fn validate_dflash(omlx: bool, edit: &Draft) -> Result<(), &'static str> {
    if edit
        .dflash
        .keys()
        .any(|id| !omlx || catalog_entry(id).and_then(mac_dflash).is_none())
    {
        return Err("DFlash-2 requires a supported Muse QAD model on managed oMLX.");
    }
    Ok(())
}

/// The editor's view of saved settings.
fn draft(settings: &Settings) -> Draft {
    let (model_alias, managed_omlx) = match &settings.execution {
        ExecutionSettings::ExternalQwen(external) => (Some(external.model.clone()), None),
        ExecutionSettings::ManagedOmlx(managed) => (
            Some(managed.model.clone()),
            Some(ManagedOmlxDraft {
                instances: managed.instance_count(),
                automatic: managed.instances.is_none(),
                os_reserve_percent: managed.os_reserve_percent,
                idle_timeout_seconds: managed.idle_timeout_seconds,
                memory: memory_mode(managed.qwen4_ple_ssd_offload),
            }),
        ),
        ExecutionSettings::ManagedLlamaCpp(managed) => (
            Some(managed.model.clone()),
            Some(ManagedOmlxDraft {
                instances: std::num::NonZeroU32::MIN,
                automatic: true,
                os_reserve_percent: managed.os_reserve_percent,
                idle_timeout_seconds: managed.idle_timeout_seconds,
                memory: MemoryMode::SsdPle,
            }),
        ),
        ExecutionSettings::JournalOnly => (None, None),
    };
    Draft {
        gpus: gpus::draft(settings),
        model_alias,
        managed_omlx,
        dflash: match &settings.execution {
            ExecutionSettings::ManagedOmlx(mac) => MODEL_CATALOG
                .iter()
                .filter(|entry| mac_dflash(entry).is_some())
                .map(|entry| (entry.id.to_owned(), mac.dflash_enabled(entry.id)))
                .collect(),
            _ => Default::default(),
        },
        fixed_rows: fixed_rows(settings),
        external_inference_slots: match &settings.execution {
            ExecutionSettings::ExternalQwen(external) => {
                std::num::NonZeroU32::new(external.inference_slots as u32)
            }
            _ => None,
        },
        lightpanda: settings
            .lightpanda_executable
            .as_ref()
            .map(|_| settings.lightpanda),
        gent_enabled: settings
            .mcp
            .servers
            .get("gent")
            .map_or(settings.mcp.auto_gent, |server| server.enabled()),
        extensions: settings
            .extensions
            .iter()
            .map(|(name, extension)| (name.clone(), extension.enabled))
            .collect(),
        auto_update: settings.auto_update,
        agents: settings.agents,
        system_prompt: settings.system_prompt.clone(),
        appearance: settings.appearance.clone(),
        skills_enabled: settings.skills.enabled,
        codex_skills: settings.skills.codex,
        claude_skills: settings.skills.claude,
        claude_plugin_skills: settings.skills.claude_plugins,
        user_skills: settings.skills.user,
        project_skills: settings.skills.project,
        builtin_skills: settings.skills.builtin,
        additional_skill_dirs: settings.skills.additional_dirs.clone(),
        disabled_skills: settings.skills.disabled_skills.clone(),
        context: settings.context,
        thinking_default: settings.thinking.default,
        reasoning: settings.reasoning,
        goals: settings.goals,
        auto_retry: settings.retry.enabled,
    }
}

pub(crate) struct EditSession {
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
    fn model_setup_command(&self, model: &str) -> Option<String> {
        crate::model_cli::Host::current().setup_command(&self.paths, model)
    }

    fn measured_plans(self: Arc<Self>) -> Option<Arc<quip_tui::settings::ReadPlans>> {
        plans::reader(self)
    }

    fn gpus(&self) -> Option<quip_tui::settings::GpuFuture> {
        gpus::inventory(self.paths.clone(), self.baseline().1)
    }

    fn gpus_for_draft(&self, draft: &Draft) -> Option<quip_tui::settings::GpuFuture> {
        gpus::inventory(self.paths.clone(), self.candidate(draft).ok()?)
    }

    fn mac_capacity(&self, draft: &Draft) -> Option<quip_tui::settings::MacCapacity> {
        let settings = self.candidate(draft).ok()?;
        let target = CapacityTarget::for_installation(&settings, &self.paths)?;
        let mac = draft.managed_omlx?;
        let maximum = maximum_instances_with_reserve(mac.os_reserve_percent).ok()?;
        let report = instance_report(&settings, &self.paths, Some(maximum));
        let copies = report
            .as_ref()
            .map_or(target.profile.instances, |value| value.measured);
        Some(quip_tui::settings::MacCapacity {
            maximum,
            automatic: std::num::NonZeroU32::new(copies)?,
            report,
            memory: memory_choices(&settings, &self.paths),
            hardware_probe: hardware_probe(&settings, &self.paths, Some(&target)),
        })
    }

    fn model_memory(&self, draft: &Draft) -> Option<MemoryChoices> {
        memory_choices(&self.candidate(draft).ok()?, &self.paths)
    }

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

    fn save_and_probe(self: Arc<Self>, draft: Option<Draft>, control: SaveControl) -> SaveFuture {
        Box::pin(async move {
            // update_live keeps concurrent edits to unrelated fields. A model
            // change can therefore be part of our saved revision.
            let target = self.probe_target(draft.as_ref());
            let (applied, stamp) = self.save_draft(draft, control).await?;
            if applied.retry.is_some() {
                // A mixed save may still be waiting for the new model.
                // Never measure a different one on the user's behalf.
                return Ok(applied);
            }
            Ok(self.probe_saved(applied, stamp, target).await)
        })
    }

    fn note_preference(&self, path: &str) {
        self.follow_preference(path);
    }

    fn save_with_progress(
        self: Arc<Self>,
        draft: Option<Draft>,
        control: SaveControl,
    ) -> SaveFuture {
        Box::pin(async move {
            self.save_draft(draft, control)
                .await
                .map(|(applied, _)| applied)
        })
    }
}

impl EditSession {
    async fn save_draft(
        &self,
        draft: Option<Draft>,
        control: SaveControl,
    ) -> Result<Saved<Applied>, String> {
        let settings = draft
            .as_ref()
            .map(|draft| self.candidate(draft))
            .transpose()?;
        if let Some(desired) = &settings {
            let (_, saved) = self.baseline();
            if desired.capacity.gpus != saved.capacity.gpus
                || (gpus::supported(desired) && desired.effective_gpus() != saved.effective_gpus())
            {
                gpus::validate(&self.paths, desired).await?;
            }
        }
        self.save_candidate(settings, &control, |session, settings, control| {
            Box::pin(session.save_rest(settings, control))
        })
        .await
    }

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

    pub(crate) fn stamp(&self) -> Option<SettingsStamp> {
        self.baseline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .clone()
    }

    fn move_baseline(&self, saved: &SettingsSnapshot) {
        *self.baseline.lock().unwrap_or_else(PoisonError::into_inner) =
            (Some(saved.stamp.clone()), saved.settings.clone());
    }

    /// Moves the baseline past the terminal's own write of `path`, which it
    /// saved at once, outside the draft, when the file differs from the
    /// baseline in that setting alone. A change saved elsewhere since keeps
    /// the baseline, so the next save still finds it.
    fn follow_preference(&self, path: &str) {
        let (Some(stamp), baseline) = self.baseline() else {
            return;
        };
        let Ok(current) = self.store.load() else {
            return;
        };
        if current.stamp == stamp {
            return;
        }
        let ours = quip_runtime::settings::apply::changes(&baseline, &current.settings).is_ok_and(
            |changed| {
                changed
                    .iter()
                    .all(|change| quip_runtime::settings::apply::same_path(&change.path, path))
            },
        );
        if ours {
            self.move_baseline(&current);
        }
    }

    /// Saves and applies the changes a live write does not cover, or with
    /// `None` applies the saved revision.
    async fn save_rest(
        &self,
        settings: Option<Settings>,
        control: &SaveControl,
    ) -> Result<Saved<Rest>, Unapplied> {
        if self.baseline().1.execution.managed_model().is_some() {
            return self.save_managed(settings, control).await;
        }
        control.begin_apply()?;
        let snapshot = self.persist(settings).await?;
        Ok((self.apply(&snapshot).await, Some(snapshot.stamp)))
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
    ) -> Result<Saved<Rest>, Unapplied> {
        let current = self.persist(None).await?;
        let edited = settings.is_some();
        let desired = settings.unwrap_or_else(|| current.settings.clone());
        let model = local_managed_model(&desired.execution)?.to_owned();
        let (mut client, status) = connect(&self.paths).await?;
        if !edited && self.is_applied(&status, &current.stamp)? {
            return Ok((
                Rest::Applied(display_profile(&mut client).await.map(Box::new), None),
                Some(current.stamp),
            ));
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
            let saved = self.persist(edited.then_some(desired)).await?;
            return Ok((Rest::ForegroundRestart, Some(saved.stamp)));
        }

        let activated = match self
            .machine
            .activate(self, &current.stamp, desired, &status.identity)
            .await?
        {
            Ok(activated) => activated,
            Err(ServiceError::Busy(_)) => {
                // A turn waiting for the GPU does not finish on its own.
                let wait = match connect(&self.paths).await {
                    Ok((mut client, _)) => crate::engine_gpu_wait(&mut client).await,
                    Err(_) => None,
                };
                return Err(wait.map_or(Unapplied::Busy, Unapplied::GpuWait));
            }
            Err(error @ ServiceError::SettingsRestored(_)) => {
                return Err(format!("{error}. Reopen /settings before retrying.").into());
            }
            Err(error) => return Err(error.to_string().into()),
        };
        // The transaction verified the new daemon's startup record under the
        // settings lock. A later read of the file alone could see another edit.
        let stamp = activated
            .daemon
            .as_ref()
            .and_then(|daemon| self.activated_stamp(daemon));
        let profile = if let Ok((mut client, live)) = connect(&self.paths).await
            && activated.daemon.as_ref() == Some(&live.identity)
        {
            display_profile(&mut client).await
        } else {
            None
        };
        // A switch to a memory mode the last probe validated applies its
        // ceiling without measuring again; a switch to one it did not runs
        // at the fallback, which the message says.
        let note = match self.store.load() {
            Ok(saved) if stamp.as_ref() == Some(&saved.stamp) => {
                self.move_baseline(&saved);
                match apply_measured_alternative(&self.paths, &saved.settings).await {
                    Some(note) => Some(note),
                    None => unmeasured_mode_note(&current.settings, &saved.settings, &self.paths),
                }
            }
            _ => None,
        };
        Ok((Rest::Applied(profile.map(Box::new), note), stamp))
    }

    fn activated_stamp(&self, daemon: &quip_types::DaemonIdentity) -> Option<SettingsStamp> {
        let record = self.store.load_applied(&self.paths.state).ok()??;
        if record.daemon != *daemon || record.has_overrides {
            return None;
        }
        record.captured
    }

    fn candidate(&self, draft: &Draft) -> Result<Settings, String> {
        let (_, mut settings) = self.baseline();
        validate_dflash(
            matches!(settings.execution, ExecutionSettings::ManagedOmlx(_)),
            draft,
        )?;
        gpus::apply(&mut settings, draft.gpus.as_ref())?;
        if let Some(rows) = draft.fixed_rows
            && rows.remove
        {
            let expected = FixedRows {
                remove: false,
                ..rows
            };
            if fixed_rows(&settings) != Some(expected) {
                return Err("The fixed plan changed. Reopen /settings to review it.".into());
            }
            settings.capacity.plan = None;
        }
        match (
            &mut settings.execution,
            &draft.model_alias,
            draft.managed_omlx,
        ) {
            (ExecutionSettings::ExternalQwen(external), Some(alias), None) => {
                external.model.clone_from(alias);
            }
            (ExecutionSettings::ManagedOmlx(managed), Some(model), Some(preferences)) => {
                let reserve = preferences.os_reserve_percent;
                let proposed = (!preferences.automatic).then_some(preferences.instances);
                if reserve != managed.os_reserve_percent {
                    crate::settings_cli::check_mac_reserve(reserve, proposed)?;
                } else if proposed != managed.instances
                    && let Some(count) = proposed
                {
                    let limit = self
                        .max_instances
                        .ok_or("Could not determine the RAM limit for separate model instances.")?;
                    if count.get() > limit {
                        return Err(format!(
                            "This Mac supports at most {limit} separate model instances."
                        ));
                    }
                }
                managed.instances = proposed;
                managed.os_reserve_percent = reserve;
                managed.model.clone_from(model);
                managed.idle_timeout_seconds = preferences.idle_timeout_seconds;
                for (id, &enabled) in &draft.dflash {
                    if enabled {
                        managed.dflash.remove(id);
                    } else {
                        managed.dflash.insert(id.clone(), false);
                    }
                }
                match preferences.memory {
                    MemoryMode::Resident => managed.qwen4_ple_ssd_offload = false,
                    MemoryMode::SsdPle => managed.qwen4_ple_ssd_offload = true,
                    MemoryMode::Unknown => {}
                }
            }
            (ExecutionSettings::ManagedLlamaCpp(managed), Some(model), Some(preferences)) => {
                if preferences.instances.get() != 1 {
                    return Err("Linux chooses model copies automatically. Remove the manual instance count.".into());
                }
                managed.os_reserve_percent = preferences.os_reserve_percent;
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
        if let Some(server) = settings.mcp.servers.get_mut("gent") {
            server.set_enabled(draft.gent_enabled);
        } else {
            settings.mcp.auto_gent = draft.gent_enabled;
        }
        // A draft can only toggle existing global entries. Keep commands,
        // arguments and timeouts in the host's copy of the configuration.
        let extensions = &mut settings.extensions.0;
        if extensions.keys().ne(draft.extensions.keys()) {
            return Err("Extensions changed. Reopen /settings before retrying.".into());
        }
        for (name, extension) in extensions {
            extension.enabled = draft.extensions[name];
        }
        settings.auto_update = draft.auto_update;
        settings.agents = draft.agents;
        // The terminal saves whether thinking shows and automatic
        // compaction at once, on its preference queue, which is their only
        // writer: the draft keeps the saved values.
        settings.appearance = quip_types::Appearance {
            hide_thinking: settings.appearance.hide_thinking,
            ..draft.appearance.clone()
        };
        settings.skills.enabled = draft.skills_enabled;
        settings.skills.codex = draft.codex_skills;
        settings.skills.claude = draft.claude_skills;
        settings.skills.claude_plugins = draft.claude_plugin_skills;
        settings.skills.user = draft.user_skills;
        settings.skills.project = draft.project_skills;
        settings.skills.builtin = draft.builtin_skills;
        settings
            .skills
            .disabled_skills
            .clone_from(&draft.disabled_skills);
        settings
            .skills
            .additional_dirs
            .clone_from(&draft.additional_skill_dirs);
        settings.context = quip_types::ContextPreferences {
            auto_compaction: settings.context.auto_compaction,
            ..draft.context
        };
        settings.thinking.default = draft.thinking_default;
        settings.reasoning = draft.reasoning;
        settings.goals = draft.goals;
        settings.retry.enabled = draft.auto_retry;
        settings.validate().map_err(|error| error.to_string())?;
        Ok(settings)
    }

    async fn apply(&self, snapshot: &SettingsSnapshot) -> Rest {
        match self.activate(snapshot).await {
            Ok(Activation::Applied(profile)) => Rest::Applied(profile, None),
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
        Ok(Activation::Applied(
            display_profile(&mut client).await.map(Box::new),
        ))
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

    /// Whether the running daemon lists `path` as waiting for a restart
    /// after a live save, as one from before `path` applied without a
    /// restart does. Without a daemon that answers, nothing waits for one.
    async fn daemon_restarts_for(&self, path: &str) -> bool {
        let inspected = tokio::time::timeout(Duration::from_secs(2), async {
            let mut client = Client::connect(&self.paths).await.ok()?;
            lifecycle_status(&mut client).await.ok()
        })
        .await;
        inspected.ok().flatten().is_some_and(|status| {
            status
                .settings
                .is_some_and(|live| live.restart_pending.iter().any(|pending| pending == path))
        })
    }
}

/// The target reviewed before saving. A concurrent edit must not turn
/// a fixed rows check into an ordinary probe, or the reverse.
enum ProbeTarget {
    Gpus(String, quip_tui::settings::GpuDraft),
    Mac(String, Option<FixedRows>),
}

impl EditSession {
    fn probe_target(&self, edit: Option<&Draft>) -> Option<ProbeTarget> {
        if let Some(edit) = edit {
            let model = edit.model_alias.clone()?;
            if let Some(choice) = &edit.gpus {
                return Some(ProbeTarget::Gpus(model, choice.clone()));
            }
            if !edit.managed_omlx?.automatic
                || !matches!(
                    self.baseline().1.execution,
                    ExecutionSettings::ManagedOmlx(_)
                )
            {
                return None;
            }
            return Some(ProbeTarget::Mac(
                model,
                edit.fixed_rows.filter(|rows| !rows.remove),
            ));
        }
        // Apply without edits uses the plan displayed when the editor opened.
        let (_, settings) = self.baseline();
        if probe_scope(&settings) != CapacityScope::Full {
            return None;
        }
        Some(ProbeTarget::Mac(
            settings.execution.managed_model()?.to_owned(),
            fixed_rows(&settings),
        ))
    }

    /// After a save, measure only the daemon that runs the saved settings.
    /// A fixed Mac plan needs both the ordinary and concurrency checks.
    async fn probe_saved(
        &self,
        mut applied: Applied,
        stamp: Option<SettingsStamp>,
        target: Option<ProbeTarget>,
    ) -> Applied {
        // Inspect first. A second editor can save while we await the daemon.
        let connection = connect(&self.paths).await;
        let snapshot = match self.store.load() {
            Ok(snapshot) if stamp.as_ref() == Some(&snapshot.stamp) => snapshot,
            Ok(_) if stamp.is_some() => {
                applied.message.push_str(
                    " Probe skipped because the settings changed after saving. \
                     Reopen /settings to review them.",
                );
                return applied;
            }
            _ => {
                applied.message.push_str(
                    " Probe skipped because Quip could not verify the saved settings. \
                     Reopen /settings to check them.",
                );
                return applied;
            }
        };
        if let Some(ProbeTarget::Gpus(model, choice)) = &target
            && (snapshot.settings.execution.managed_model() != Some(model.as_str())
                || gpus::draft(&snapshot.settings).as_ref() != Some(choice))
        {
            applied.message.push_str(
                " Probe skipped because the model or GPU selection changed during the save. Reopen /settings to review them.",
            );
            return applied;
        }
        let scope = probe_scope(&snapshot.settings);
        if let Some(ProbeTarget::Mac(model, rows)) = target {
            let note = if scope != CapacityScope::Full
                || snapshot.settings.execution.managed_model() != Some(model.as_str())
                || snapshot.settings.capacity.plan.is_some() != rows.is_some()
                || fixed_rows(&snapshot.settings) != rows
            {
                PLAN_CHANGED.into()
            } else {
                match connection {
                    Ok((mut client, status))
                        if self.is_applied(&status, &snapshot.stamp).unwrap_or(false) =>
                    {
                        check_saved_plan(&mut client, snapshot.stamp, model, rows).await
                    }
                    _ => "Reopen /settings to check the saved plan once the daemon runs these \
                          settings."
                        .into(),
                }
            };
            applied.message.push(' ');
            applied.message.push_str(&note);
            return applied;
        }
        if scope == CapacityScope::Full || snapshot.settings.capacity.plan.is_some() {
            applied.message.push(' ');
            applied.message.push_str(PLAN_CHANGED);
            return applied;
        }
        let linux = matches!(
            snapshot.settings.execution,
            ExecutionSettings::ManagedLlamaCpp(_)
        );
        let command = "quip probe --context-only";
        let measuring = if linux {
            "Measuring the context for the saved GPUs"
        } else {
            "Measuring the context for the new instance count"
        };
        applied.message = match connection {
            Ok((mut client, status))
                if self.is_applied(&status, &snapshot.stamp).unwrap_or(false) =>
            {
                match start_context_probe(&mut client, linux.then_some(snapshot.stamp)).await {
                    Ok(run) => format!(
                        "{} {measuring} (probe run {run}); `quip probe --status` shows its \
                         progress.",
                        applied.message
                    ),
                    Err(error) => format!(
                        "{} The probe did not start: {error}. Run `{command}` to measure.",
                        applied.message
                    ),
                }
            }
            _ => format!(
                "{} Run `{command}` once the daemon runs these settings.",
                applied.message
            ),
        };
        applied
    }
}

const PLAN_CHANGED: &str = "Probe skipped because the model or capacity plan changed during the save. \
     Reopen /settings to review them.";

/// Only the daemon that understands the exact plan may start this check.
/// An older daemon must never receive an ordinary probe as a fallback.
async fn check_saved_plan(
    client: &mut Client,
    stamp: SettingsStamp,
    model: String,
    rows: Option<FixedRows>,
) -> String {
    let SettingsStamp { revision, digest } = stamp;
    let request = match rows {
        Some(rows) => CapacityCommand::ProbePlan {
            revision,
            digest,
            model: model.clone(),
            sequences: rows.requests,
            window_tokens: rows.window_tokens,
        },
        None => CapacityCommand::ProbeAutomaticMac {
            revision,
            digest,
            model: model.clone(),
        },
    };
    let reply = client
        .request(ClientAction::Capacity(Box::new(request)))
        .await;
    if let Err(RuntimeError::Remote(error)) = &reply {
        if error.code == quip_types::ErrorCode::InvalidRequest {
            return format!(
                "The daemon refused the saved plan check. {} Update Quip if the daemon is older, \
                 then reopen /settings.",
                error.message
            );
        }
        return format!(
            "The daemon refused the saved plan check. {} Reopen /settings to review the plan.",
            error.message
        );
    }
    if let Ok(ServerResult::Capacity(status)) = reply
        && status.backend == quip_types::EngineBackend::Omlx
        && status.probe_model.as_deref() == Some(model.as_str())
        && let Some(run) = status.run
        && !run.automatic
        && !run.run_id.trim().is_empty()
        && !run.phase.is_finished()
        && run.phase != quip_types::CapacityPhase::Unknown
    {
        let Some(rows) = rows else {
            return format!(
                "Measuring this Mac’s capacity to choose the instance count (probe run {}). \
                 Use `quip probe --status` to follow progress.",
                run.run_id
            );
        };
        return format!(
            "Checking this Mac’s capacity and the saved plan for {} concurrent requests at {} \
             tokens each (probe run {}). Use `quip probe --status` to follow progress.",
            rows.requests,
            grouped(rows.window_tokens),
            run.run_id
        );
    }
    "Quip could not confirm the saved plan check. Use `quip probe --status` before retrying. \
     Make sure the client and daemon are up to date."
        .into()
}

/// What a probe after a save measures: everything when the oMLX instance
/// count is automatic, so the probe chooses it, and otherwise the context
/// at the saved count.
fn probe_scope(settings: &Settings) -> CapacityScope {
    match &settings.execution {
        ExecutionSettings::ManagedOmlx(managed) if managed.instances.is_none() => {
            CapacityScope::Full
        }
        _ => CapacityScope::ContextOnly,
    }
}

/// This legacy path never asks the daemon to select a Mac plan.
async fn start_context_probe(
    client: &mut Client,
    saved: Option<SettingsStamp>,
) -> Result<String, String> {
    let request = match saved {
        Some(SettingsStamp { revision, digest }) => {
            CapacityCommand::ProbeSavedGpus { revision, digest }
        }
        None => CapacityCommand::Start(CapacityProbeRequest {
            scope: CapacityScope::ContextOnly,
            start: CapacityStart::TurnBoundary,
            dry_run: false,
            wait_seconds: None,
            include_offload: false,
            trigger: CapacityTrigger::Explicit,
            allow_partial_offload: false,
            full_context: false,
        }),
    };
    match client
        .request(ClientAction::Capacity(Box::new(request)))
        .await
    {
        Ok(ServerResult::Capacity(status)) => status
            .run
            .map(|run| run.run_id)
            .ok_or_else(|| "the daemon started no probe run".into()),
        Ok(_) => Err("the daemon answered with something else".into()),
        Err(RuntimeError::Remote(error)) => Err(error.message),
        Err(error) => Err(error.to_string()),
    }
}

/// Estimate for a measurement after a settings change.
fn probe_duration(settings: &Settings) -> String {
    if settings.capacity.plan.is_some() && probe_scope(settings) == CapacityScope::Full {
        return "up to 45 minutes each for capacity and concurrency".into();
    }
    quip_runtime::capacity::plan::probe_duration(match settings.execution {
        ExecutionSettings::ManagedLlamaCpp(_) => "llama.cpp",
        _ => "omlx",
    })
}

fn memory_mode(ple_ssd_offload: bool) -> MemoryMode {
    if ple_ssd_offload {
        MemoryMode::SsdPle
    } else {
        MemoryMode::Resident
    }
}

/// `settings` with managed oMLX holding the embeddings in `mode`.
pub(crate) fn with_memory_mode(settings: &Settings, mode: MemoryMode) -> Settings {
    let mut settings = settings.clone();
    if let ExecutionSettings::ManagedOmlx(managed) = &mut settings.execution {
        managed.qwen4_ple_ssd_offload = mode == MemoryMode::SsdPle;
    }
    settings
}

/// The measurement that applies to managed oMLX `settings`: its receipt,
/// the capacity report of the run that validated it, which is the run's
/// own profile or, after a memory-mode switch applied it, the alternative
/// the run validated beside it, and the fallback an unmeasured profile
/// runs at.
struct Matching {
    report: CapacityProbeReport,
    receipt: CapacityReceipt,
    fallback: u64,
}

fn matching_report(settings: &Settings, paths: &RuntimePaths) -> Option<Matching> {
    let ExecutionSettings::ManagedOmlx(_) = &settings.execution else {
        return None;
    };
    let target = CapacityTarget::for_installation(settings, paths)?;
    let ReceiptLookup::Matched(receipt) = target.lookup(&paths.state) else {
        return None;
    };
    let report = read_report(&paths.state, &target.profile.backend, &target.profile.model)
        .ok()
        .flatten()
        .filter(|report| report.validated(&receipt.profile))?;
    Some(Matching {
        report,
        receipt,
        fallback: target.fallback,
    })
}

/// The candidate `report`'s run kept for the memory mode of managed oMLX
/// `settings`, while it still applies to them: switching to that mode
/// installs it without a probe. Candidates expire after a week, and a run
/// that could not write one only measured it.
pub(crate) fn mode_candidate(
    paths: &RuntimePaths,
    settings: &Settings,
    report: &CapacityProbeReport,
) -> Option<CapacityCandidate> {
    let ExecutionSettings::ManagedOmlx(_) = &settings.execution else {
        return None;
    };
    let target = CapacityTarget::for_installation(settings, paths)?;
    let id = alternative_candidate_id(&report.run_id, target.profile.ple_ssd_offload);
    read_candidate(&paths.state, &id)
        .ok()
        .flatten()
        .filter(|candidate| candidate.is_applicable(&target, quip_runtime::now_ms()))
}

/// The instance editor's rows from the capacity report of the measurement
/// that applies to `settings`, up to `limit`, the RAM limit, which stays
/// the upper bound. Without a matching measurement the editor keeps the
/// RAM-limit counts.
fn instance_report(
    settings: &Settings,
    paths: &RuntimePaths,
    limit: Option<u32>,
) -> Option<InstanceReport> {
    let limit = limit.filter(|limit| *limit > 0)?;
    let matching = matching_report(settings, paths)?;
    let receipt = &matching.receipt;
    Some(report_rows(
        &matching.report,
        (
            memory_mode(receipt.profile.ple_ssd_offload),
            receipt.profile.instances,
            receipt.context_tokens,
        ),
        matching.fallback,
        limit,
        probe_duration(settings),
    ))
}

/// Only Qwen4 has per-layer embeddings. Managed oMLX can choose whether
/// they stay resident. Managed llama.cpp maps them from the GGUF file.
fn memory_choices(settings: &Settings, paths: &RuntimePaths) -> Option<MemoryChoices> {
    let entry = quip_models::catalog::catalog_entry(settings.execution.managed_model()?)?;
    if entry.family != quip_models::catalog::QWEN4_FAMILY {
        return None;
    }
    match &settings.execution {
        ExecutionSettings::ManagedLlamaCpp(_) => Some(MemoryChoices {
            fixed: Some(
                "SSD-backed embeddings (always on with llama.cpp): llama.cpp maps the \
                 embeddings from the GGUF file."
                    .into(),
            ),
            options: Vec::new(),
            fallback_tokens: 0,
            probe_duration: probe_duration(settings),
        }),
        ExecutionSettings::ManagedOmlx(_) => {
            let target = CapacityTarget::for_installation(settings, paths);
            let fallback = target.as_ref().map_or(0, |target| target.fallback);
            let matching = matching_report(settings, paths);
            let modes = [MemoryMode::Resident, MemoryMode::SsdPle];
            let report = match &matching {
                Some(matching) => Some(matching.report.clone()),
                None => target.as_ref().and_then(|target| {
                    read_report(&paths.state, &target.profile.backend, &target.profile.model)
                        .ok()
                        .flatten()
                }),
            };
            // A mode is measured where its receipt applies, or where a
            // candidate of the run applies, which a switch to it installs;
            // any other mode, whatever the report says, runs at the
            // fallback until it is measured.
            let validated = modes.map(|mode| {
                if let Some(matching) = &matching
                    && memory_mode(matching.receipt.profile.ple_ssd_offload) == mode
                {
                    return Some((
                        matching.receipt.profile.instances,
                        matching.receipt.context_tokens,
                    ));
                }
                let candidate =
                    mode_candidate(paths, &with_memory_mode(settings, mode), report.as_ref()?)?;
                Some((
                    candidate.receipt.profile.instances,
                    candidate.receipt.context_tokens,
                ))
            });
            // Without a matching measurement, the last report still says
            // what each mode costs while a candidate of its run applies.
            let report =
                report.filter(|_| matching.is_some() || validated.iter().any(Option::is_some));
            Some(memory_rows(
                report.as_ref(),
                validated,
                fallback,
                probe_duration(settings),
            ))
        }
        _ => None,
    }
}

/// Both memory modes with what the report, or the benchmark, says of each.
/// `validated` holds, for resident and then SSD-backed embeddings, the
/// count and ceiling a switch to the mode applies without a probe: only
/// those read as measured ceilings.
fn memory_rows(
    report: Option<&CapacityProbeReport>,
    validated: [Option<(u32, u64)>; 2],
    fallback_tokens: u64,
    probe_duration: String,
) -> MemoryChoices {
    let costs = memory_mode_costs(report, None);
    MemoryChoices {
        fixed: None,
        options: costs
            .into_iter()
            .zip(validated)
            .map(|(mut cost, validated)| {
                cost.validated = validated;
                MemoryOption {
                    mode: cost.mode,
                    detail: cost.describe(),
                    measured_counts: validated.map(|(count, _)| count).into_iter().collect(),
                }
            })
            .collect(),
        fallback_tokens,
        probe_duration,
    }
}

/// What the hardware probe row says of the measurement the saved settings
/// use: `measured 2026-12-09, 589,824 tokens`, `stale: …` or `not
/// measured`.
fn hardware_probe(
    settings: &Settings,
    paths: &RuntimePaths,
    target: Option<&CapacityTarget>,
) -> Option<String> {
    if !matches!(
        settings.execution,
        ExecutionSettings::ManagedOmlx(_) | ExecutionSettings::ManagedLlamaCpp(_)
    ) {
        return None;
    }
    let target = target?;
    if target.gpus == quip_runtime::capacity::host::GpuFacts::Unknown && gpus::supported(settings) {
        return Some("checking GPUs…".into());
    }
    Some(match target.lookup(&paths.state) {
        ReceiptLookup::Matched(receipt) => format!(
            "measured {}, {} tokens",
            utc_date(receipt.measured_at_ms),
            grouped(receipt.context_tokens)
        ),
        ReceiptLookup::Stale { .. } => "stale: measured for another host or profile".into(),
        _ => "not measured".into(),
    })
}

/// The candidate of the last probe's validated profile for managed oMLX
/// `settings`, when no measurement applies to them yet: its run ID,
/// memory mode and ceiling.
pub(crate) fn measured_alternative(
    paths: &RuntimePaths,
    settings: &Settings,
) -> Option<(String, MemoryMode, u64)> {
    let ExecutionSettings::ManagedOmlx(_) = &settings.execution else {
        return None;
    };
    let target = CapacityTarget::for_installation(settings, paths)?;
    if matches!(target.lookup(&paths.state), ReceiptLookup::Matched(_)) {
        return None;
    }
    let report = read_report(&paths.state, &target.profile.backend, &target.profile.model)
        .ok()
        .flatten()?;
    let candidate = mode_candidate(paths, settings, &report)?;
    Some((
        candidate.run_id,
        memory_mode(target.profile.ple_ssd_offload),
        candidate.receipt.context_tokens,
    ))
}

/// What a save that switched the memory mode of managed oMLX from
/// `original` to `saved` says when no measurement applies to the new mode
/// and none was applied: it runs at the conservative fallback until a
/// probe measures it.
fn unmeasured_mode_note(
    original: &Settings,
    saved: &Settings,
    paths: &RuntimePaths,
) -> Option<String> {
    let (ExecutionSettings::ManagedOmlx(before), ExecutionSettings::ManagedOmlx(after)) =
        (&original.execution, &saved.execution)
    else {
        return None;
    };
    if before.qwen4_ple_ssd_offload == after.qwen4_ple_ssd_offload
        || quip_models::catalog::catalog_entry(&after.model)
            .is_none_or(|entry| entry.family != quip_models::catalog::QWEN4_FAMILY)
    {
        return None;
    }
    let target = CapacityTarget::for_installation(saved, paths)?;
    if !target.automatic || matches!(target.lookup(&paths.state), ReceiptLookup::Matched(_)) {
        return None;
    }
    Some(format!(
        "Quip estimates {} at {} tokens.",
        memory_mode(after.qwen4_ple_ssd_offload).label(),
        grouped(target.fallback)
    ))
}

/// After managed oMLX settings switch to a memory mode the last probe
/// validated, apply that measurement as a receipt-only generation switch:
/// the daemon that runs `settings` relaunches production with the measured
/// ceiling, with no further daemon restart. `None` when a measurement
/// already applies or none was validated; otherwise what happened.
pub(crate) async fn apply_measured_alternative(
    paths: &RuntimePaths,
    settings: &Settings,
) -> Option<String> {
    let (run_id, mode, tokens) = measured_alternative(paths, settings)?;
    let tokens = grouped(tokens);
    let request = CapacityCommand::Apply(CapacityApplyRequest {
        run_id: run_id.clone(),
        start: CapacityStart::TurnBoundary,
        wait_seconds: None,
    });
    let answer = match connect(paths).await {
        Ok((mut client, _)) => client
            .request(ClientAction::Capacity(Box::new(request)))
            .await
            .map_err(|error| match error {
                RuntimeError::Remote(error) => error.message,
                error => error.to_string(),
            }),
        Err(error) => Err(error),
    };
    Some(match answer {
        Ok(_) => format!(
            "Applying the measured {} ceiling of {tokens} tokens without a new probe; \
             `quip probe --status` shows it.",
            mode.label()
        ),
        Err(error) => format!(
            "The measured {} ceiling of {tokens} tokens did not apply: {error}. Run `quip \
             probe --apply {run_id}` to apply it.",
            mode.label()
        ),
    })
}

/// Each count up to `limit` in each memory mode `report` covers: the run's
/// count in its own mode with its validated context, and the others as the
/// report predicts them or says why they cannot run. `receipt` is the mode,
/// count and ceiling of the receipt that applies, the run's own or the
/// alternative a memory-mode switch applied.
fn report_rows(
    report: &CapacityProbeReport,
    receipt: (MemoryMode, u32, u64),
    fallback_tokens: u64,
    limit: u32,
    probe_duration: String,
) -> InstanceReport {
    let run = report.profile.instances;
    let memory = memory_mode(report.decision.ple_ssd_offload);
    let run_tokens = if receipt.0 == memory {
        receipt.2
    } else {
        report.decision.context_tokens
    };
    let mut rows: Vec<InstanceRow> = (1..=limit)
        .map(|count| {
            if count == run {
                return InstanceRow {
                    memory,
                    count,
                    detail: format!("{} measured", grouped(run_tokens)),
                    available: true,
                };
            }
            let alternative = report.alternatives.iter().find(|alternative| {
                alternative.instances == Some(count) && alternative.ple_ssd_offload.is_none()
            });
            match alternative {
                Some(alternative) if alternative.available => InstanceRow {
                    memory,
                    count,
                    detail: match (alternative.context_tokens, &alternative.reason) {
                        (Some(tokens), None) => format!("{} predicted", grouped(tokens)),
                        (Some(tokens), Some(reason)) => {
                            format!("{} predicted; {reason}", grouped(tokens))
                        }
                        (None, _) => "not measured".into(),
                    },
                    available: true,
                },
                Some(alternative) => InstanceRow {
                    memory,
                    count,
                    detail: format!(
                        "unavailable, {}",
                        alternative
                            .reason
                            .as_deref()
                            .unwrap_or("no context fits in memory")
                    ),
                    available: false,
                },
                None => InstanceRow {
                    memory,
                    count,
                    detail: "not measured".into(),
                    available: true,
                },
            }
        })
        .collect();
    // The other memory mode at each count, where the probe measured its
    // footprint: validated at the run's count, predicted at the others.
    let other = memory != MemoryMode::SsdPle;
    let others: Vec<_> = report
        .alternatives
        .iter()
        .filter(|alternative| alternative.ple_ssd_offload == Some(other))
        .filter(|alternative| alternative.resident_bytes.is_some())
        .filter_map(|alternative| {
            let count = alternative.instances.filter(|count| *count <= limit)?;
            let detail = match (alternative.available, alternative.context_tokens) {
                (true, Some(tokens)) if alternative.is_validated() => {
                    format!("{} measured", grouped(tokens))
                }
                (true, Some(tokens)) => format!("{} predicted", grouped(tokens)),
                (true, None) => "not measured".into(),
                (false, _) => format!(
                    "unavailable, {}",
                    alternative
                        .reason
                        .as_deref()
                        .unwrap_or("no context fits in memory")
                ),
            };
            Some(InstanceRow {
                memory: if other {
                    MemoryMode::SsdPle
                } else {
                    MemoryMode::Resident
                },
                count,
                detail,
                available: alternative.available,
            })
        })
        .collect();
    rows.extend(others);
    InstanceReport {
        recommended: report.recommended_instances().clamp(1, limit),
        measured: receipt.1,
        memory: receipt.0,
        rows,
        fallback_tokens,
        probe_duration,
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

/// Why applying settings was deferred while the daemon has active work.
fn deferred(gpu_wait: Option<&str>) -> String {
    match gpu_wait {
        Some(wait) => format!(
            "Settings application deferred: a turn is waiting for the GPU. {wait} Cancel that \
             turn, then retry."
        ),
        None => "Settings application deferred. Retry after the current work finishes.".into(),
    }
}

/// `note` says what the applied settings mean for capacity, such as a
/// memory mode that runs at the fallback until a probe measures it.
fn settings_applied(profile: Option<DisplayProfile>, note: Option<String>) -> Applied {
    let mut message = String::from("Shared settings applied.");
    if let Some(note) = note {
        message.push(' ');
        message.push_str(&note);
    }
    Applied {
        message,
        profile,
        retry: None,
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
    Applied(Option<Box<DisplayProfile>>),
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
        use quip_types::ThinkingLevel;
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
        assert_eq!(saved.settings.thinking.default, Some(ThinkingLevel::Xhigh));
        assert_eq!(saved.settings.revision, annotated.settings.revision + 1);
        assert!(
            saved.toml.starts_with("# Keep this note\n"),
            "{}",
            saved.toml
        );
        assert_eq!(saved.settings.system_prompt, "Keep the prompt");
        let mut expected = annotated.settings.clone();
        expected.revision = saved.settings.revision;
        expected.thinking.default = Some(ThinkingLevel::Xhigh);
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

    /// Preference writes land in the order they were made: a later write
    /// that runs first waits for the earlier one, so the later value is the
    /// one kept.
    #[tokio::test]
    async fn preference_writes_land_in_the_order_they_were_made() {
        use quip_types::ThinkingLevel;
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
            Some(ThinkingLevel::Low)
        );

        // A write dropped before it ran does not hold up the next one.
        drop(SettingsSource.set_preference(&paths, "thinking.default", Some("high")));
        SettingsSource
            .set_preference(&paths, "thinking.default", Some("xhigh"))
            .await
            .unwrap();
        assert_eq!(
            store.load().unwrap().settings.thinking.default,
            Some(ThinkingLevel::Xhigh)
        );
    }

    /// The terminal saves Show thinking and automatic compaction at once,
    /// outside the draft, and the panel's session moves past those writes:
    /// a draft saved after them neither conflicts with them nor writes the
    /// draft's stale copies over them. A change saved elsewhere since keeps
    /// the baseline, so the save still finds it.
    #[tokio::test]
    async fn a_draft_saved_after_a_preference_write_keeps_that_write() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(Settings::default()).unwrap();
        let panel = SettingsSource.open(&paths).unwrap();
        assert!(panel.draft.appearance.hide_thinking);
        assert!(panel.draft.context.auto_compaction);
        for (path, value) in [
            ("appearance.hide_thinking", "false"),
            ("context.auto_compaction", "false"),
        ] {
            SettingsSource
                .set_preference(&paths, path, Some(value))
                .await
                .unwrap();
            panel.session.note_preference(path);
        }
        let mut draft = panel.draft.clone();
        draft.appearance.expand_tool_output = true;
        draft.context.reserve_tokens = Some(32_768);
        panel.session.clone().save(Some(draft)).await.unwrap();
        let saved = store.load().unwrap().settings;
        assert!(!saved.appearance.hide_thinking);
        assert!(saved.appearance.expand_tool_output);
        assert!(!saved.context.auto_compaction);
        assert_eq!(saved.context.reserve_tokens, Some(32_768));

        // Another writer's change of the same table, saved between the
        // write and its note, is not the terminal's own.
        let panel = SettingsSource.open(&paths).unwrap();
        let current = store.load().unwrap();
        store
            .set(&current.stamp, "appearance.collapse.reads", Some("false"))
            .unwrap();
        SettingsSource
            .set_preference(&paths, "appearance.hide_thinking", Some("true"))
            .await
            .unwrap();
        panel.session.note_preference("appearance.hide_thinking");
        let mut draft = panel.draft.clone();
        draft.appearance.expand_tool_output = false;
        assert!(panel.session.clone().save(Some(draft)).await.is_err());
        let saved = store.load().unwrap().settings;
        assert!(saved.appearance.hide_thinking);
        assert!(!saved.appearance.collapse.reads);
        assert!(saved.appearance.expand_tool_output);
    }

    /// A save from another writer between the read and the write makes the
    /// write read again and keep both changes; after three retries it gives
    /// up and leaves the other writer's save in place.
    #[test]
    fn a_preference_write_retries_three_times_on_a_newer_revision() {
        use quip_types::ThinkingLevel;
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
        assert_eq!(saved.settings.thinking.default, Some(ThinkingLevel::High));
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
        assert_eq!(current.thinking.default, Some(ThinkingLevel::High));
        assert_eq!(current.system_prompt, "other writer 4");
    }

    /// `/settings` saves over the value it showed: a change made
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

    #[tokio::test]
    async fn interface_rows_save_queue_modes_and_nested_keys_beside_the_draft() {
        use quip_types::QueueMode;

        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(Settings::default()).unwrap();
        let panel = SettingsSource.open(&paths).unwrap();
        let rows = [
            ("ui.terminal.show_images", "true", "false"),
            ("ui.terminal.image_width_cells", "60", "120"),
            ("ui.skill_commands", "true", "false"),
            ("steering_mode", "all", "one-at-a-time"),
            ("follow_up_mode", "all", "one-at-a-time"),
            ("ui.copy_on_select", "true", "false"),
        ];
        for (path, default, value) in rows {
            SettingsSource
                .replace_preference(&paths, path, Some(default), Some(value))
                .await
                .unwrap();
            panel.session.note_preference(path);
        }
        let mut draft = panel.draft;
        draft.system_prompt = "Keep the prompt".into();
        panel.session.save(Some(draft)).await.unwrap();
        let saved = SettingsSource.open(&paths).unwrap();
        assert_eq!(saved.draft.system_prompt, "Keep the prompt");
        let preferences = saved.preferences;
        assert_eq!(preferences.queue.steering, QueueMode::OneAtATime);
        assert_eq!(preferences.queue.follow_up, QueueMode::OneAtATime);
        assert!(!preferences.ui.copy_on_select);
        assert!(!preferences.ui.skill_commands);
        assert!(!preferences.ui.terminal.show_images);
        assert_eq!(preferences.ui.terminal.image_width_cells, 120);

        for (path, default, value) in rows {
            SettingsSource
                .replace_preference(&paths, path, Some(value), Some(default))
                .await
                .unwrap();
        }
        let restored = store.load().unwrap();
        assert!(!restored.toml.contains("[ui"));
        assert!(!restored.toml.contains("steering_mode"));
        assert!(!restored.toml.contains("follow_up_mode"));
        assert_eq!(
            SettingsSource.open(&paths).unwrap().preferences,
            Preferences::default()
        );
    }

    /// The Default project trust row of `/settings` saves the top-level
    /// `default_project_trust` over the value it showed and keeps the file's
    /// comments; Ask, the default, removes the line. A draft saved after the
    /// row keeps its value, and another client's change is refused.
    #[tokio::test]
    async fn the_trust_fallback_row_saves_a_top_level_key_that_ask_removes() {
        use quip_types::DefaultProjectTrust::{Always, Ask, Never};
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        let annotated = format!("# Keep this note\n{}", initial.toml);
        store.update_document(&initial.stamp, &annotated).unwrap();
        let panel = SettingsSource.open(&paths).unwrap();
        assert_eq!(panel.preferences.default_project_trust, Ask);
        let path = "default_project_trust";

        for (expected, value, policy) in [("ask", "always", Always), ("always", "never", Never)] {
            SettingsSource
                .replace_preference(&paths, path, Some(expected), Some(value))
                .await
                .unwrap();
            panel.session.note_preference(path);
            let saved = store.load().unwrap();
            assert_eq!(saved.settings.default_project_trust, policy);
            assert!(
                saved.toml.starts_with("# Keep this note\n"),
                "{}",
                saved.toml
            );
            assert!(
                saved
                    .toml
                    .contains(&format!("\ndefault_project_trust = \"{value}\"\n")),
                "{}",
                saved.toml
            );
        }
        let mut draft = panel.draft.clone();
        draft.system_prompt = "Keep the prompt".into();
        panel.session.clone().save(Some(draft)).await.unwrap();
        let saved = store.load().unwrap().settings;
        assert_eq!(saved.default_project_trust, Never);
        assert_eq!(saved.system_prompt, "Keep the prompt");

        let before = store.load().unwrap();
        assert_eq!(
            SettingsSource
                .replace_preference(&paths, path, Some("always"), Some("ask"))
                .await,
            Err(PreferenceRefusal::Changed)
        );
        assert_eq!(store.load().unwrap().stamp, before.stamp);
        SettingsSource
            .replace_preference(&paths, path, Some("never"), Some("ask"))
            .await
            .unwrap();
        let cleared = store.load().unwrap();
        assert_eq!(cleared.settings.default_project_trust, Ask);
        assert!(!cleared.toml.contains(path), "{}", cleared.toml);
        assert!(cleared.toml.starts_with("# Keep this note\n"));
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

    #[test]
    fn deferred_settings_name_a_turn_waiting_for_the_gpu() {
        assert_eq!(
            deferred(Some(
                "GPU has 1,100 MiB free; the 184,320-token context needs 23,968 MiB."
            )),
            "Settings application deferred: a turn is waiting for the GPU. GPU has 1,100 MiB \
             free; the 184,320-token context needs 23,968 MiB. Cancel that turn, then retry."
        );
        assert_eq!(
            deferred(None),
            "Settings application deferred. Retry after the current work finishes."
        );
    }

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
    async fn gent_checkbox_preserves_the_explicit_server_and_automatic_default() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        let document = format!(
            "{}\n[mcp.servers.gent]\ntransport = \"stdio\"\nexecutable = \"/bin/sh\"\ncwd = \"/\"\nenabled = true\n",
            initial.toml
        );
        let original = store.update_document(&initial.stamp, &document).unwrap();
        for enabled in [false, true] {
            let Snapshot {
                mut draft, session, ..
            } = SettingsSource.open(&paths).unwrap();
            assert_ne!(draft.gent_enabled, enabled);
            draft.gent_enabled = enabled;
            session.save(Some(draft)).await.unwrap();
            let saved = store.load().unwrap();
            let mut expected = original.settings.mcp.clone();
            expected
                .servers
                .get_mut("gent")
                .unwrap()
                .set_enabled(enabled);
            assert!(saved.settings.mcp == expected);
        }
    }

    #[tokio::test]
    async fn automatic_gent_saves_without_a_server_or_restart() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        assert!(!initial.toml.contains("auto_gent"));
        for enabled in [false, true] {
            let Snapshot {
                mut draft, session, ..
            } = SettingsSource.open(&paths).unwrap();
            assert_ne!(draft.gent_enabled, enabled);
            draft.gent_enabled = enabled;
            session.save(Some(draft)).await.unwrap();
            let saved = store.load().unwrap();
            assert_eq!(saved.settings.mcp.auto_gent, enabled);
            assert!(saved.settings.mcp.servers.is_empty());
            assert_eq!(saved.toml.contains("auto_gent = false"), !enabled);
        }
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

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn settings_show_the_verified_tier_and_the_default_for_an_absent_model() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        SettingsStore::open(&paths.config).unwrap();
        let id = "qwen4-standard";
        let directory = paths.config.join("models").join(id);
        quip_runtime::engine::llama_weights::sparse_tier_fixture(
            &paths.config,
            id,
            &directory,
            "Q4_K_M",
        );
        let snapshot = SettingsSource.open(&paths).unwrap();
        let standard = snapshot.models.iter().find(|row| row.id == id).unwrap();
        assert!(standard.installed);
        assert_eq!(standard.name, "Qwen4 35B A3B Standard (Q4_K_M)");
        let other = snapshot
            .models
            .iter()
            .find(|row| row.id == "qwen4-abliterated")
            .unwrap();
        assert!(!other.installed);
        assert_eq!(other.name, "Qwen4 35B A3B Uncensored (Q3_K_M)");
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
        settings.follow_up_mode = quip_types::QueueMode::OneAtATime;
        settings.images.block_images = true;
        settings.context.auto_compaction = false;
        settings
            .thinking
            .models
            .insert("qwen3.5".into(), "low".into());
        settings.default_project_trust = quip_types::DefaultProjectTrust::Never;
        let saved = store.initialize(settings).unwrap().settings;
        let preferences = SettingsSource.open(&paths).unwrap().preferences;
        assert_eq!(
            preferences,
            Preferences {
                ui: saved.ui,
                queue: saved.queue_modes(),
                images: saved.images,
                context: saved.context,
                thinking: saved.thinking,
                default_project_trust: saved.default_project_trust,
            }
        );
        assert_eq!(preferences.ui.tree_filter_mode, TreeFilterMode::UserOnly);
        assert_eq!(preferences.queue.steering, quip_types::QueueMode::All);
        assert_eq!(
            preferences.queue.follow_up,
            quip_types::QueueMode::OneAtATime
        );
        assert_eq!(
            preferences.default_project_trust,
            quip_types::DefaultProjectTrust::Never
        );

        std::fs::write(
            paths.config.join("settings.toml"),
            "schema_version = 1\nrevision = 3\n[execution]\nmode = \"journal_only\"\n\
             [ui]\ntui_mode = \"sideways\"\n",
        )
        .unwrap();
        let error = SettingsSource.open(&paths).err().unwrap();
        assert!(error.starts_with("invalid settings"), "{error}");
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
    async fn an_appearance_save_keeps_the_theme_its_comment_and_the_theme_paths() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        let document = format!(
            "{}\n[appearance]\ntheme = \"light/dark\" # follow the terminal\n",
            initial.toml.replace(
                "revision = 0\n",
                "revision = 0\ntheme_paths = [\"~/themes\", \"work/solarized.json\"]\n"
            )
        );
        store.update_document(&initial.stamp, &document).unwrap();
        let Snapshot {
            mut draft,
            session,
            theme_paths,
            ..
        } = SettingsSource.open(&paths).unwrap();
        // The terminal gets the paths as written and resolves them itself.
        assert_eq!(
            theme_paths,
            [PathBuf::from("~/themes"), "work/solarized.json".into()]
        );
        assert_eq!(draft.appearance.theme.as_deref(), Some("light/dark"));
        // Show thinking saves at once, outside the draft.
        draft.appearance.expand_tool_output = true;
        let result = session.save(Some(draft)).await.unwrap();
        assert_eq!(result.message, "Appearance saved.");
        let saved = store.load().unwrap();
        assert!(saved.settings.appearance.expand_tool_output);
        assert_eq!(
            saved.settings.appearance.theme.as_deref(),
            Some("light/dark")
        );
        assert_eq!(saved.settings.theme_paths, theme_paths);
        assert!(
            saved
                .toml
                .contains("theme = \"light/dark\" # follow the terminal"),
            "{}",
            saved.toml
        );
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
            let result = panel.session.save(Some(panel.draft)).await.unwrap();
            assert_eq!(result.message.contains("Run quip update"), !enabled);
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
    async fn local_reasoning_edits_preserve_concurrent_settings_and_restore_defaults() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        let mut panel = SettingsSource.open(&paths).unwrap();
        assert!(panel.draft.reasoning.is_default());
        panel.draft.reasoning.budget_percent = 0;
        panel.draft.reasoning.loop_guard = false;
        panel.draft.reasoning.loop_window_bytes = 4096;
        store
            .set(&initial.stamp, "retry.enabled", Some("false"))
            .unwrap();
        let saved = panel.session.save(Some(panel.draft)).await.unwrap();
        assert!(saved.retry.is_none());
        assert_eq!(
            saved.message,
            "Local Qwen safeguards saved for the next request."
        );
        let mut panel = SettingsSource.open(&paths).unwrap();
        assert_eq!(
            panel.draft.reasoning,
            quip_types::ReasoningSettings {
                budget_percent: 0,
                loop_guard: false,
                loop_window_bytes: 4096,
            }
        );
        panel.draft.reasoning = quip_types::ReasoningSettings::default();
        panel.session.save(Some(panel.draft)).await.unwrap();
        let reset = store.load().unwrap();
        assert!(!reset.toml.contains("[reasoning]"));
        assert!(!reset.settings.retry.enabled);
    }

    /// Automatic model retry edits `[retry] enabled` alone: turning it off
    /// writes the table with that key, turning it back on removes the
    /// emptied table, and the other retry keys and settings stay.
    #[tokio::test]
    async fn automatic_model_retry_saves_retry_enabled_and_removes_the_emptied_table() {
        use quip_runtime::RetrySettings;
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
        assert!(!initial.toml.contains("retry"));
        let annotated = format!("# Keep this note\n{}", initial.toml);
        store.update_document(&initial.stamp, &annotated).unwrap();

        let toggle = |enabled: bool| {
            let paths = paths.clone();
            async move {
                let mut panel = SettingsSource.open(&paths).unwrap();
                assert_eq!(panel.draft.auto_retry, !enabled);
                panel.draft.auto_retry = enabled;
                let applied = panel.session.save(Some(panel.draft)).await.unwrap();
                assert_eq!(applied.message, "Retry setting saved.");
                assert!(applied.retry.is_none());
            }
        };
        toggle(false).await;
        let saved = store.load().unwrap();
        assert_eq!(
            saved.settings.retry,
            RetrySettings {
                enabled: false,
                ..RetrySettings::default()
            }
        );
        assert!(
            saved.toml.ends_with("\n[retry]\nenabled = false\n"),
            "{}",
            saved.toml
        );
        assert!(saved.toml.contains("# Keep this note"));
        assert_eq!(saved.settings.system_prompt, initial.settings.system_prompt);
        assert_eq!(saved.settings.execution, initial.settings.execution);

        toggle(true).await;
        let saved = store.load().unwrap();
        assert!(saved.settings.retry.is_default());
        assert!(!saved.toml.contains("retry"), "{}", saved.toml);
        assert!(saved.toml.contains("# Keep this note"));

        // The counts and delays are not on the panel, and a save keeps them.
        let mut edited = saved.settings.clone();
        edited.retry.max_retries = 5;
        store.update(&saved.stamp, edited).unwrap();
        toggle(false).await;
        let saved = store.load().unwrap();
        assert_eq!(
            saved.settings.retry,
            RetrySettings {
                enabled: false,
                max_retries: 5,
                ..RetrySettings::default()
            }
        );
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
        panel.draft.agents.encourage_side_agents = false;
        panel.draft.agents.job_reminder_minutes = 17;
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

    #[test]
    fn draft_carries_external_inference_slots_for_automatic_child_limits() {
        let settings = Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                inference_slots: 8,
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        };
        assert_eq!(draft(&settings).external_inference_slots.unwrap().get(), 8);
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
        assert!(
            first
                .models
                .iter()
                .map(|model| model.id)
                .eq(MODEL_CATALOG.iter().map(|entry| entry.id))
        );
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

    #[tokio::test]
    async fn skill_control_saves_round_trip_and_detect_conflicting_edits() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut initial = Settings::default();
        initial
            .skills
            .additional_dirs
            .push(root.path().join("skills"));
        initial.skills.claude = false;
        initial.skills.user = false;
        let first = store.initialize(initial.clone()).unwrap();
        let mut panel = SettingsSource.open(&paths).unwrap();
        let mut stale = SettingsSource.open(&paths).unwrap();
        assert!(panel.draft.claude_plugin_skills && panel.draft.builtin_skills);
        panel.draft.claude_plugin_skills = false;
        panel.draft.builtin_skills = false;
        panel.draft.disabled_skills = vec!["plugin:review".into(), "one name".into()];
        // An independent change since the panel opened must survive.
        initial.prompt_paths.push(root.path().join("prompts"));
        store.update(&first.stamp, initial.clone()).unwrap();
        let applied = panel.session.save(Some(panel.draft.clone())).await.unwrap();
        assert!(applied.retry.is_none());
        let saved = store.load().unwrap();
        let mut expected = initial.skills.clone();
        expected.builtin = false;
        expected.claude_plugins = false;
        expected
            .disabled_skills
            .clone_from(&panel.draft.disabled_skills);
        assert_eq!(saved.settings.skills, expected);
        assert_eq!(saved.settings.prompt_paths, initial.prompt_paths);
        assert!(saved.toml.contains("builtin = false"));
        let mut reopened = SettingsSource.open(&paths).unwrap();
        assert!(reopened.draft == panel.draft);
        stale.draft.disabled_skills.push("other".into());
        assert_eq!(
            stale.session.save(Some(stale.draft)).await.err().unwrap(),
            SettingsError::Conflict.to_string()
        );
        assert_eq!(store.load().unwrap().stamp, saved.stamp);
        reopened.draft.builtin_skills = true;
        reopened.draft.claude_plugin_skills = true;
        reopened.draft.disabled_skills.clear();
        reopened.session.save(Some(reopened.draft)).await.unwrap();
        let restored = store.load().unwrap();
        assert_eq!(restored.settings.skills, initial.skills);
        assert!(!restored.toml.contains("builtin ="));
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
                automatic: false,
                os_reserve_percent: 25,
                idle_timeout_seconds: 60,
                memory: MemoryMode::Resident,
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
        let mut expected = managed.clone();
        expected.instances = NonZeroU32::new(2);
        expected.model = "qwen4-standard".into();
        expected.idle_timeout_seconds = 0;
        assert_eq!(
            candidate.execution,
            ExecutionSettings::ManagedOmlx(expected)
        );

        // Automatic saves no count.
        let preferences = draft.managed_omlx.as_mut().unwrap();
        preferences.instances = managed.instance_count();
        preferences.automatic = true;
        let candidate = session.candidate(&draft).unwrap();
        let ExecutionSettings::ManagedOmlx(saved) = candidate.execution else {
            panic!("expected managed oMLX");
        };
        assert_eq!(saved.instances, None);
        draft.managed_omlx.as_mut().unwrap().os_reserve_percent = 20;
        let candidate = session.candidate(&draft).unwrap();
        let ExecutionSettings::ManagedOmlx(mac) = &candidate.execution else {
            panic!("expected managed oMLX");
        };
        assert_eq!(mac.os_reserve_percent, 20);
        assert_eq!(
            super::draft(&candidate)
                .managed_omlx
                .unwrap()
                .os_reserve_percent,
            20
        );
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
            context_tokens: Some(12_288),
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
        assert_eq!(fields.os_reserve_percent, 0);
        fields.os_reserve_percent = 15;
        fields.instances = NonZeroU32::new(2).unwrap();
        assert!(
            opened
                .session
                .validate(&draft)
                .unwrap_err()
                .contains("automatically")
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
                os_reserve_percent: 15,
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
        edit.draft.claude_plugin_skills = false;
        edit.draft.builtin_skills = false;
        edit.draft.disabled_skills.push("review".into());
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
        assert!(!saved.settings.skills.claude_plugins && !saved.settings.skills.builtin);
        assert_eq!(saved.settings.skills.disabled_skills, ["review"]);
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
    async fn extension_switches_only_write_the_selected_global_flags() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        let document = r#"schema_version = 1
revision = 0
system_prompt = "Keep this prompt"

[execution]
mode = "journal_only"

# Reviewed extension
[extensions.notes]
command = "/opt/quip/notes"
enabled = false # keep this
args = ["--quiet"]
timeout_seconds = 15

[extensions.other]
command = "/opt/quip/other"
enabled = true
"#;
        let mut before = store.update_document(&initial.stamp, document).unwrap();
        for enabled in [true, false] {
            let mut panel = SettingsSource.open(&paths).unwrap();
            assert_eq!(panel.draft.extensions["notes"], !enabled);
            assert!(panel.draft.extensions["other"]);
            *panel.draft.extensions.get_mut("notes").unwrap() = enabled;
            let applied = panel.session.save(Some(panel.draft)).await.unwrap();
            assert!(applied.retry.is_none());
            let saved = store.load().unwrap();
            assert_eq!(
                saved.toml,
                document
                    .replace(
                        "revision = 0",
                        &format!("revision = {}", before.stamp.revision + 1)
                    )
                    .replace("enabled = false", &format!("enabled = {enabled}"))
            );
            before = saved;
        }

        let mut panel = SettingsSource.open(&paths).unwrap();
        panel.draft.extensions.remove("other");
        assert!(panel.session.validate(&panel.draft).is_err());
        panel.draft.extensions.insert("project-only".into(), true);
        assert!(panel.session.save(Some(panel.draft)).await.is_err());
        assert_eq!(store.load().unwrap().stamp, before.stamp);
    }

    #[tokio::test]
    async fn extension_switches_reject_stale_settings() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(Settings::default()).unwrap();
        let document = format!(
            "{}\n[extensions.notes]\ncommand = \"/opt/quip/notes\"\n",
            initial.toml.trim_end()
        );
        let mut latest = store.update_document(&initial.stamp, &document).unwrap();
        for (path, value) in [
            ("extensions.notes.command", "/opt/quip/replaced"),
            ("system_prompt", "Saved elsewhere"),
        ] {
            let mut panel = SettingsSource.open(&paths).unwrap();
            *panel.draft.extensions.get_mut("notes").unwrap() = true;
            panel.draft.auto_update = !panel.draft.auto_update;
            latest = store.set(&latest.stamp, path, Some(value)).unwrap();
            let error = panel.session.save(Some(panel.draft)).await.err().unwrap();
            assert_eq!(error, SettingsError::Conflict.to_string());
            let saved = store.load().unwrap();
            assert_eq!(saved.stamp, latest.stamp);
            assert!(!saved.settings.extensions.get("notes").unwrap().enabled);
        }
    }

    #[tokio::test]
    async fn extension_switches_check_the_revision_when_a_model_change_is_deferred() {
        let mut settings = omlx_settings(None);
        settings.extensions.insert(
            "notes",
            quip_runtime::settings::ExtensionSettings::new("/opt/quip/notes"),
        );
        let (_root, session, initial) = saved_session(settings);
        let mut fields = draft(&initial.settings);
        *fields.extensions.get_mut("notes").unwrap() = true;
        fields.model_alias = Some("qwen4-standard".into());
        let desired = session.candidate(&fields).unwrap();
        // With a download pending the live writer still attempts to save
        // everything except the model. A stale switch must stop that write.
        let _download = session.store.lock_model_download("qwen4-standard").unwrap();
        let newer = session
            .store
            .set(&initial.stamp, "system_prompt", Some("Updated"))
            .unwrap();
        let error = session
            .save_live(&initial.settings, &desired)
            .await
            .err()
            .unwrap();
        assert_eq!(error, SettingsError::Conflict.to_string());
        assert_eq!(session.store.load().unwrap().stamp, newer.stamp);
    }

    /// `/settings` edits `[context]`, `[thinking].default` and `[goals]` in
    /// its draft and shows the backend, MCP servers and extensions as saved.
    #[tokio::test]
    async fn the_panel_maps_its_new_rows_and_reports_each_save() {
        use quip_types::ThinkingLevel;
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
            }
        );
        let mut draft = panel.draft;
        assert_eq!(draft.extensions.get("hello"), Some(&false));
        assert!(draft.context.auto_compaction && draft.goals.resume_after_restart);
        assert_eq!(draft.thinking_default, None);
        // The panel saves automatic compaction at once, never with the
        // draft, so the draft's copy is not written.
        draft.context.auto_compaction = false;
        draft.context.reserve_tokens = Some(32_768);
        draft.context.reconstruction_tokens = Some(24_000);
        draft.context.recent_tool_tokens = Some(2_500);
        draft.thinking_default = Some(ThinkingLevel::Xhigh);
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
        assert!(saved.settings.context.auto_compaction);
        assert_eq!(saved.settings.context.reserve_tokens, Some(32_768));
        assert_eq!(saved.settings.context.keep_recent_tokens, None);
        assert_eq!(saved.settings.context.reconstruction_tokens, Some(24_000));
        assert_eq!(saved.settings.context.recent_tool_tokens, Some(2_500));
        assert_eq!(saved.settings.thinking.default, Some(ThinkingLevel::Xhigh));
        assert_eq!(saved.settings.thinking.models["qwen4-standard"], "low");
        assert_eq!(saved.settings.mcp.servers.len(), 2);

        // Restoring automatic sizing removes the overrides on disk.
        let panel = SettingsSource.open(&paths).unwrap();
        let mut draft = panel.draft;
        assert_eq!(draft.context, saved.settings.context);
        draft.context.reconstruction_tokens = None;
        draft.context.recent_tool_tokens = None;
        assert_eq!(
            panel.session.save(Some(draft)).await.unwrap().message,
            "Settings saved. New turns use them."
        );
        let reset = store.load().unwrap();
        assert!(!reset.toml.contains("reconstruction_tokens"));
        assert!(!reset.toml.contains("recent_tool_tokens"));

        // Goal recovery reads its setting only when a daemon starts.
        let panel = SettingsSource.open(&paths).unwrap();
        let mut draft = panel.draft;
        assert_eq!(draft.context.reserve_tokens, Some(32_768));
        assert_eq!(draft.thinking_default, Some(ThinkingLevel::Xhigh));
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
        draft.appearance.expand_tool_output = true;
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
            overview(&external, None).backend,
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
            overview(&omlx, Some(262_144)).backend,
            Backend {
                mode: BackendMode::ManagedOmlx,
                model: Some(quip_models::catalog::DEFAULT_MODEL_ID.into()),
                endpoint: None,
                context_tokens: Some(262_144),
                output_tokens: Some(u64::from(profile.max_output_tokens)),
            }
        );
        let llama = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        };
        assert_eq!(
            overview(&llama, Some(131_072)).backend,
            Backend {
                mode: BackendMode::ManagedLlamaCpp,
                model: Some(quip_models::catalog::DEFAULT_MODEL_ID.into()),
                endpoint: None,
                // Without pins, use the hardware estimate and an eighth for output.
                context_tokens: Some(131_072),
                output_tokens: Some(16_384),
            }
        );
        assert_eq!(overview(&llama, None).backend.context_tokens, Some(32_768));
        let mut pinned = llama;
        let ExecutionSettings::ManagedLlamaCpp(managed) = &mut pinned.execution else {
            unreachable!()
        };
        managed.context_tokens = Some(65_536);
        let backend = overview(&pinned, Some(131_072)).backend;
        assert_eq!(backend.context_tokens, Some(65_536));
        assert_eq!(backend.output_tokens, Some(8_192));
        assert_eq!(overview(&Settings::default(), None), Overview::default());
    }

    /// The panel reads the running daemon's display profile, and a save of
    /// `[context]` or `[thinking]` returns the profile with it, so the
    /// footer's ` (auto-compact)` and the context page follow the save at once.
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
        panel.draft.context.reserve_tokens = Some(65_536);
        let applied = panel.session.save(Some(panel.draft)).await.unwrap();
        assert_eq!(applied.message, "Settings saved. New turns use them.");
        let profile = applied.profile.expect("the daemon answered");
        assert!(profile.automatic_compaction);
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
            quip_runtime::ServeOptions {
                on_ready: Some(Box::new(move |identity| {
                    let _ = ready.send(identity.instance_id);
                    Ok(())
                })),
                ..quip_runtime::ServeOptions::default()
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

    fn mac_report(
        measured: u32,
        alternatives: Vec<quip_runtime::capacity::ProbeAlternative>,
    ) -> CapacityProbeReport {
        CapacityProbeReport {
            rows: None,
            schema_version: quip_runtime::capacity::CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: "r1".into(),
            probe_version: 1,
            build: "quip 0.1.0 (0123456789ab)".into(),
            measured_at_ms: 1,
            duration_ms: 1,
            profile: quip_runtime::capacity::CapacityProfile {
                host: "sha256:host".into(),
                backend: "omlx".into(),
                backend_revision: "omlx 0.3.4".into(),
                model: "qwen4-abliterated".into(),
                weights: "fixture/weights@1".into(),
                instances: measured,
                ple_ssd_offload: false,
            },
            host_facts: Vec::new(),
            conditions: Default::default(),
            steps: Vec::new(),
            memory_model: None,
            vram_model: None,
            decision: quip_runtime::capacity::ProbeDecision {
                context_tokens: 589_824,
                output_tokens: 32_768,
                instances: measured,
                parallel: 1,
                quantization: None,
                ple_ssd_offload: false,
                limited_by: "guard admission".into(),
                reasons: Vec::new(),
            },
            alternatives,
            quantizations: Vec::new(),
            devices: Vec::new(),
            tensor_split: Vec::new(),
            pipeline: None,
        }
    }

    fn alternative(
        instances: u32,
        context_tokens: Option<u64>,
        reason: Option<&str>,
    ) -> quip_runtime::capacity::ProbeAlternative {
        quip_runtime::capacity::ProbeAlternative {
            instances: Some(instances),
            ple_ssd_offload: None,
            quantization: None,
            available: context_tokens.is_some(),
            measured: true,
            context_tokens,
            reason: reason.map(Into::into),
            resident_bytes: None,
        }
    }

    /// The editor's rows come from the report, and the RAM limit still caps
    /// them: a count the report predicts beyond it is not offered.
    #[test]
    fn instance_rows_follow_the_report_within_the_ram_limit() {
        let report = mac_report(
            1,
            vec![
                alternative(1, Some(589_824), None),
                alternative(2, Some(403_456), None),
                alternative(3, Some(212_992), Some("below 262,144 or half of 589,824")),
                alternative(
                    4,
                    None,
                    Some("4 resident copies need 234.0 GiB of the 220.8 GiB budget"),
                ),
            ],
        );
        let rows = report_rows(
            &report,
            (MemoryMode::Resident, 1, 589_824),
            262_144,
            4,
            mac(),
        );
        let details: Vec<(u32, &str, bool)> = rows
            .rows
            .iter()
            .map(|row| (row.count, row.detail.as_str(), row.available))
            .collect();
        assert_eq!(
            details,
            [
                (1, "589,824 measured", true),
                (2, "403,456 predicted", true),
                (
                    3,
                    "212,992 predicted; below 262,144 or half of 589,824",
                    true
                ),
                (
                    4,
                    "unavailable, 4 resident copies need 234.0 GiB of the 220.8 GiB budget",
                    false
                ),
            ]
        );
        assert_eq!((rows.recommended, rows.measured), (2, 1));
        assert_eq!(rows.fallback_tokens, 262_144);
        assert_eq!(
            rows.probe_duration,
            "about 8 minutes, limit 15 minutes or 45 on a slow retry"
        );

        // The heuristic RAM limit is the hard upper bound.
        let capped = report_rows(
            &report,
            (MemoryMode::Resident, 1, 589_824),
            262_144,
            1,
            mac(),
        );
        assert_eq!(capped.rows.len(), 1);
        assert_eq!(capped.recommended, 1);
        // A count the report says nothing about is offered as unmeasured.
        let sparse = report_rows(
            &mac_report(2, Vec::new()),
            (MemoryMode::Resident, 2, 573_440),
            262_144,
            3,
            mac(),
        );
        let details: Vec<&str> = sparse.rows.iter().map(|row| row.detail.as_str()).collect();
        assert_eq!(
            details,
            ["not measured", "573,440 measured", "not measured"]
        );
    }

    fn mac() -> String {
        quip_runtime::capacity::plan::probe_duration("omlx")
    }

    fn offload(
        instances: u32,
        context_tokens: Option<u64>,
        measured: bool,
    ) -> quip_runtime::capacity::ProbeAlternative {
        quip_runtime::capacity::ProbeAlternative {
            ple_ssd_offload: Some(true),
            measured,
            resident_bytes: Some(39_663_000_000),
            ..alternative(instances, context_tokens, None)
        }
    }

    /// The Model memory row reads the report where it measured a mode and
    /// the benchmark otherwise, labelled as such; a validated mode names the
    /// count a switch to it applies without a probe.
    #[test]
    fn memory_rows_annotate_from_the_report_or_the_benchmark() {
        let without = memory_rows(None, [None, None], 262_144, mac());
        let details: Vec<(MemoryMode, &str, &[u32])> = without
            .options
            .iter()
            .map(|option| {
                (
                    option.mode,
                    option.detail.as_str(),
                    option.measured_counts.as_slice(),
                )
            })
            .collect();
        assert_eq!(
            details,
            [
                (MemoryMode::Resident, "58.4 GiB (benchmark)", &[][..]),
                (
                    MemoryMode::SsdPle,
                    "36.9 GiB, ~10% slower (benchmark)",
                    &[][..]
                ),
            ]
        );
        assert_eq!(without.fixed, None);
        assert_eq!(without.fallback_tokens, 262_144);

        let mut report = mac_report(
            1,
            vec![
                offload(1, Some(1_048_576), true),
                offload(2, Some(372_736), false),
            ],
        );
        report.memory_model = Some(quip_runtime::capacity::MemoryModel {
            resident_bytes: 62_706_000_000,
            bytes_per_token: 46_080,
            guard_bytes_per_token: None,
        });
        let measured = memory_rows(
            Some(&report),
            [Some((1, 589_824)), Some((1, 1_048_576))],
            262_144,
            mac(),
        );
        let details: Vec<(&str, &[u32])> = measured
            .options
            .iter()
            .map(|option| (option.detail.as_str(), option.measured_counts.as_slice()))
            .collect();
        assert_eq!(
            details,
            [
                ("58.4 GiB, 589,824 tokens measured", &[1][..]),
                ("36.9 GiB, 1,048,576 measured, ~10% slower", &[1][..]),
            ]
        );

        // The instance editor shows the same configuration: each count in
        // each mode the report covers.
        let rows = report_rows(
            &report,
            (MemoryMode::Resident, 1, 589_824),
            262_144,
            2,
            mac(),
        );
        let offloaded: Vec<(u32, &str)> = rows
            .rows
            .iter()
            .filter(|row| row.memory == MemoryMode::SsdPle)
            .map(|row| (row.count, row.detail.as_str()))
            .collect();
        assert_eq!(
            offloaded,
            [(1, "1,048,576 measured"), (2, "372,736 predicted")]
        );
        assert_eq!(rows.memory, MemoryMode::Resident);
    }

    /// A probe that validated both memory modes, run `r1` on this host:
    /// its report, its resident receipt and the candidates it kept, the
    /// offload one created `offload_age_ms` ago.
    fn probed_both_modes(paths: &RuntimePaths, offload_age_ms: u64) -> (Settings, Settings) {
        // Both measurements below were made with one worker. Auto can
        // choose different counts for each mode on the host running the test.
        let mut resident = omlx_settings(Some(1));
        let ExecutionSettings::ManagedOmlx(managed) = &mut resident.execution else {
            unreachable!()
        };
        managed.model = "qwen4-abliterated".into();
        let offloaded = with_memory_mode(&resident, MemoryMode::SsdPle);
        let target = |settings: &Settings| {
            CapacityTarget::for_installation(settings, paths)
                .unwrap()
                .profile
        };
        let mut report = mac_report(1, vec![offload(1, Some(917_504), true)]);
        report.profile = target(&resident);
        report.memory_model = Some(quip_runtime::capacity::MemoryModel {
            resident_bytes: 62_706_000_000,
            bytes_per_token: 46_080,
            guard_bytes_per_token: None,
        });
        quip_runtime::capacity::write_report(&paths.state, &report).unwrap();
        let now = quip_runtime::now_ms();
        let receipt = |settings: &Settings, tokens: u64| {
            quip_runtime::capacity::CapacityReceipt::new(target(settings), tokens, now, "fixture")
        };
        quip_runtime::capacity::write_receipt(&paths.state, &receipt(&resident, 589_824)).unwrap();
        for (settings, tokens, age) in [
            (&resident, 589_824, 0),
            (&offloaded, 917_504, offload_age_ms),
        ] {
            let offload = settings != &resident;
            quip_runtime::capacity::write_candidate(
                &paths.state,
                &CapacityCandidate::new(
                    alternative_candidate_id("r1", offload),
                    receipt(settings, tokens),
                    now - age,
                ),
            )
            .unwrap();
        }
        (resident, offloaded)
    }

    /// The Model memory row calls a mode's ceiling measured, and a switch to
    /// it skips the question, only while the run's candidate for it still
    /// applies: an expired one leaves the measured footprint and asks to
    /// probe, as an unmeasured mode does.
    #[test]
    fn a_mode_reads_as_measured_only_while_its_candidate_applies() {
        let (_root, paths) = crate::fake_daemon::paths();
        let (resident, offloaded) = probed_both_modes(&paths, 0);
        let rows = |choices: MemoryChoices| -> Vec<(String, Vec<u32>)> {
            choices
                .options
                .into_iter()
                .map(|option| (option.detail, option.measured_counts))
                .collect()
        };
        assert_eq!(
            rows(memory_choices(&resident, &paths).unwrap()),
            [
                ("58.4 GiB, 589,824 tokens measured".to_owned(), vec![1]),
                (
                    "36.9 GiB, 917,504 measured, ~10% slower".to_owned(),
                    vec![1]
                ),
            ]
        );
        assert!(measured_alternative(&paths, &offloaded).is_some());

        let (_root, paths) = crate::fake_daemon::paths();
        let (resident, offloaded) =
            probed_both_modes(&paths, quip_runtime::capacity::CANDIDATE_LIFETIME_MS + 1);
        let choices = memory_choices(&resident, &paths).unwrap();
        assert_eq!(
            choices.probe_duration,
            "about 8 minutes, limit 15 minutes or 45 on a slow retry"
        );
        assert_eq!(
            rows(choices),
            [
                ("58.4 GiB, 589,824 tokens measured".to_owned(), vec![1]),
                ("36.9 GiB measured, ~10% slower".to_owned(), Vec::new()),
            ]
        );
        assert_eq!(measured_alternative(&paths, &offloaded), None);
        // A save that switches anyway says the new mode runs at the
        // fallback, which follows this host's memory; one that keeps the
        // mode, or reaches a measurement, says nothing.
        let fallback = CapacityTarget::for_installation(&offloaded, &paths)
            .unwrap()
            .fallback;
        assert_eq!(
            unmeasured_mode_note(&resident, &offloaded, &paths),
            Some(format!(
                "Quip estimates SSD-backed embeddings at {} tokens.",
                grouped(fallback)
            ))
        );
        assert_eq!(unmeasured_mode_note(&resident, &resident, &paths), None);
        assert_eq!(unmeasured_mode_note(&offloaded, &resident, &paths), None);
    }

    /// After a switch applied the run's offload candidate, its report still
    /// describes both modes, the instance rows say the offload count is the
    /// measured one, and the switch back applies the run's resident
    /// candidate without a probe.
    #[test]
    fn the_report_still_applies_after_a_switch_to_its_validated_alternative() {
        let (_root, paths) = crate::fake_daemon::paths();
        let (resident, offloaded) = probed_both_modes(&paths, 0);
        let offload_receipt = quip_runtime::capacity::read_candidate(
            &paths.state,
            &alternative_candidate_id("r1", true),
        )
        .unwrap()
        .unwrap()
        .receipt;
        quip_runtime::capacity::write_receipt(&paths.state, &offload_receipt).unwrap();

        let choices = memory_choices(&offloaded, &paths).unwrap();
        let rows: Vec<(&str, &[u32])> = choices
            .options
            .iter()
            .map(|option| (option.detail.as_str(), option.measured_counts.as_slice()))
            .collect();
        assert_eq!(
            rows,
            [
                ("58.4 GiB, 589,824 tokens measured", &[1][..]),
                ("36.9 GiB, 917,504 measured, ~10% slower", &[1][..]),
            ]
        );
        let report = instance_report(&offloaded, &paths, Some(2)).unwrap();
        assert_eq!((report.memory, report.measured), (MemoryMode::SsdPle, 1));
        let details: Vec<(MemoryMode, u32, &str)> = report
            .rows
            .iter()
            .filter(|row| row.count == 1)
            .map(|row| (row.memory, row.count, row.detail.as_str()))
            .collect();
        assert_eq!(
            details,
            [
                (MemoryMode::Resident, 1, "589,824 measured"),
                (MemoryMode::SsdPle, 1, "917,504 measured"),
            ]
        );
        assert_eq!(measured_alternative(&paths, &offloaded), None);
        assert_eq!(
            measured_alternative(&paths, &resident),
            Some((
                alternative_candidate_id("r1", false),
                MemoryMode::Resident,
                589_824
            ))
        );
    }

    /// The terminal's `/probe instances` decides as `quip probe
    /// --instances-only` does: a pinned count starts nothing and says how to
    /// let the probe choose.
    #[test]
    fn the_terminal_decides_instances_only_as_quip_probe_does() {
        let (_root, session, _) = saved_session(omlx_settings(Some(1)));
        let check = SettingsSource
            .instances_only(&session.paths)
            .unwrap()
            .unwrap();
        assert!(!check.probe, "{check:?}");
        assert!(
            check.message.ends_with(
                "your saved setting pins 1. Run `quip probe --unpin` to let the probe choose."
            ),
            "{check:?}"
        );
        let (_root, paths) = crate::fake_daemon::paths();
        assert!(SettingsSource.instances_only(&paths).unwrap().is_err());
    }

    #[test]
    fn linux_instances_explains_sharing_without_starting_a_probe() {
        let (_root, session, _) = saved_session(Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        });
        let check = SettingsSource
            .instances_only(&session.paths)
            .unwrap()
            .unwrap();
        assert!(!check.probe);
        assert!(
            check
                .message
                .contains("On qualified GPUs with full offload, chats can share this model copy.")
        );
        assert!(check.message.contains("GPU Allocation"));
    }

    #[test]
    fn models_without_ple_have_no_memory_choice_and_keep_the_qwen_preference() {
        let (_root, paths) = crate::fake_daemon::paths();
        let mut settings = omlx_settings(None);
        let ExecutionSettings::ManagedOmlx(managed) = &mut settings.execution else {
            unreachable!()
        };
        managed.qwen4_ple_ssd_offload = true;
        let (_root, session, _) = saved_session(settings.clone());
        for entry in MODEL_CATALOG {
            if entry.family == quip_models::catalog::QWEN4_FAMILY {
                continue;
            }
            let mut candidate = draft(&settings);
            candidate.model_alias = Some(entry.id.into());
            let mut saved = session.candidate(&candidate).unwrap();
            assert!(memory_choices(&saved, &paths).is_none());
            let ExecutionSettings::ManagedOmlx(mac) = &saved.execution else {
                unreachable!()
            };
            assert!(mac.qwen4_ple_ssd_offload);
            saved.execution =
                ExecutionSettings::ManagedLlamaCpp(quip_runtime::settings::ManagedLlamaSettings {
                    model: entry.id.into(),
                    ..Default::default()
                });
            assert!(memory_choices(&saved, &paths).is_none());
        }
    }

    /// Managed llama.cpp's row is read-only: it always maps the embeddings
    /// from the GGUF file. The draft's mode maps to the oMLX setting.
    #[test]
    fn the_memory_mode_maps_to_the_offload_setting_and_is_fixed_on_linux() {
        let (root, paths) = crate::fake_daemon::paths();
        let managed = quip_runtime::settings::ManagedLlamaSettings::default();
        let linux = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(managed),
            ..Settings::default()
        };
        let fixed = memory_choices(&linux, &paths).unwrap();
        assert!(fixed.options.is_empty());
        assert!(
            fixed
                .fixed
                .as_deref()
                .unwrap()
                .starts_with("SSD-backed embeddings (always on with llama.cpp)"),
            "{fixed:?}"
        );
        drop(root);

        let (_root, session, _) = saved_session(omlx_settings(Some(1)));
        let mut draft = Draft {
            model_alias: Some("qwen4-abliterated".into()),
            managed_omlx: Some(ManagedOmlxDraft {
                instances: NonZeroU32::MIN,
                automatic: false,
                os_reserve_percent: 25,
                idle_timeout_seconds: 900,
                memory: MemoryMode::SsdPle,
            }),
            ..Draft::default()
        };
        let ExecutionSettings::ManagedOmlx(managed) = session.candidate(&draft).unwrap().execution
        else {
            panic!("managed oMLX");
        };
        assert!(managed.qwen4_ple_ssd_offload);
        draft.managed_omlx.as_mut().unwrap().memory = MemoryMode::Resident;
        let ExecutionSettings::ManagedOmlx(managed) = session.candidate(&draft).unwrap().execution
        else {
            panic!("managed oMLX");
        };
        assert!(!managed.qwen4_ple_ssd_offload);
    }

    /// After the switch to SSD-backed embeddings, the offload profile the
    /// last probe validated applies through the daemon's receipt-only
    /// generation switch: one Apply of its candidate, no probe.
    #[tokio::test]
    async fn a_validated_offload_alternative_applies_after_the_switch() {
        let (_root, paths) = crate::fake_daemon::paths();
        let mut settings = omlx_settings(Some(1));
        let ExecutionSettings::ManagedOmlx(managed) = &mut settings.execution else {
            unreachable!()
        };
        managed.model = "qwen4-abliterated".into();
        managed.qwen4_ple_ssd_offload = true;
        let target = CapacityTarget::for_installation(&settings, &paths).unwrap();
        let mut report = mac_report(1, vec![offload(1, Some(917_504), true)]);
        report.profile = quip_runtime::capacity::CapacityProfile {
            ple_ssd_offload: false,
            ..target.profile.clone()
        };
        quip_runtime::capacity::write_report(&paths.state, &report).unwrap();
        // Nothing validated yet: nothing to apply.
        assert_eq!(measured_alternative(&paths, &settings), None);
        let id = alternative_candidate_id("r1", true);
        quip_runtime::capacity::write_candidate(
            &paths.state,
            &quip_runtime::capacity::CapacityCandidate::new(
                id.clone(),
                quip_runtime::capacity::CapacityReceipt::new(
                    target.profile.clone(),
                    917_504,
                    quip_runtime::now_ms(),
                    "quip-probe v1 omlx offload k=1: validated 917504",
                ),
                quip_runtime::now_ms(),
            ),
        )
        .unwrap();
        assert_eq!(
            measured_alternative(&paths, &settings),
            Some((id.clone(), MemoryMode::SsdPle, 917_504))
        );
        let identity = crate::fake_daemon::identity(&paths, true);
        let daemon = probe_daemon(&paths, identity);
        let note = apply_measured_alternative(&paths, &settings).await.unwrap();
        assert_eq!(
            note,
            "Applying the measured SSD-backed embeddings ceiling of 917,504 tokens without a new \
             probe; `quip probe --status` shows it."
        );
        let asked = daemon.await.unwrap();
        let applied: Vec<&str> = asked
            .iter()
            .filter_map(|action| match action {
                ClientAction::Capacity(command) => match &**command {
                    CapacityCommand::Apply(request) => Some(request.run_id.as_str()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(applied, [id.as_str()]);
        assert!(started_scopes(&asked).is_empty());
    }

    /// "Apply and probe" asks the daemon for a context-only probe that lets
    /// running turns finish, and names the run.
    #[tokio::test]
    async fn the_context_probe_after_a_save_is_context_only_at_a_turn_boundary() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        std::fs::create_dir(&paths.state).unwrap();
        let listener = tokio::net::UnixListener::bind(paths.state.join("daemon.sock")).unwrap();
        let daemon = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: quip_types::ClientRequest = serde_json::from_str(&line).unwrap();
            let ClientAction::Capacity(command) = &request.action else {
                panic!("expected a capacity request");
            };
            let command = (**command).clone();
            let response = quip_types::ServerResponse {
                version: request.version,
                request_id: request.request_id,
                result: Ok(ServerResult::Capacity(Box::new(probe_status()))),
            };
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            stream.write_all(&bytes).await.unwrap();
            command
        });
        let mut client = Client::connect(&paths).await.unwrap();
        assert_eq!(start_context_probe(&mut client, None).await.unwrap(), "r9");
        assert_eq!(
            daemon.await.unwrap(),
            CapacityCommand::Start(CapacityProbeRequest {
                scope: CapacityScope::ContextOnly,
                start: CapacityStart::TurnBoundary,
                dry_run: false,
                wait_seconds: None,
                include_offload: false,
                trigger: CapacityTrigger::Explicit,
                allow_partial_offload: false,
                full_context: false,
            })
        );
    }

    /// A session over `settings` saved in fresh directories, and the
    /// snapshot it saved.
    fn saved_session(settings: Settings) -> (tempfile::TempDir, EditSession, SettingsSnapshot) {
        let (root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        let snapshot = store.initialize(settings).unwrap();
        let session = EditSession::new(
            paths,
            store,
            Some(snapshot.stamp.clone()),
            snapshot.settings.clone(),
            Some(2),
        );
        (root, session, snapshot)
    }

    /// Managed oMLX settings with `instances` saved, or automatic.
    fn omlx_settings(instances: Option<u32>) -> Settings {
        let mut managed = ManagedOmlxSettings::new("/fixture/python".into());
        managed.instances = instances.and_then(NonZeroU32::new);
        Settings {
            execution: ExecutionSettings::ManagedOmlx(managed),
            ..Settings::default()
        }
    }

    #[tokio::test]
    async fn dflash_edits_restart_only_for_changed_preferences_and_keep_the_default_model() {
        let standard = "muse-glimmer-1-5-standard";
        let other = "muse-glimmer-1-5-qad-abliterated";
        let (_root, session, saved) = saved_session(omlx_settings(None));
        let mut edit = draft(&saved.settings);
        assert_eq!(edit.dflash.len(), 2);
        assert!(edit.dflash[standard] && edit.dflash[other]);
        assert_eq!(session.candidate(&edit).unwrap(), saved.settings);

        edit.dflash.insert(other.into(), false);
        let disabled = session.candidate(&edit).unwrap();
        let mut expected = saved.settings.clone();
        let ExecutionSettings::ManagedOmlx(mac) = &mut expected.execution else {
            unreachable!()
        };
        mac.dflash.insert(other.into(), false);
        assert_eq!(disabled, expected);
        let pending =
            quip_runtime::settings::apply::restart_pending(&saved.settings, &disabled).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].starts_with("execution.dflash"));

        session.persist(Some(disabled)).await.unwrap();
        let saved = session.store.load().unwrap();
        let mut edit = draft(&saved.settings);
        assert!(edit.dflash[standard] && !edit.dflash[other]);
        // An editor that doesn't know about a particular target cannot reset it.
        edit.dflash.remove(other);
        assert_eq!(session.candidate(&edit).unwrap(), saved.settings);
        edit.dflash.insert(other.into(), true);
        let enabled = session.candidate(&edit).unwrap();
        let ExecutionSettings::ManagedOmlx(mac) = &enabled.execution else {
            unreachable!()
        };
        assert!(mac.dflash.is_empty());
        assert_eq!(edit.model_alias.as_deref(), Some(mac.model.as_str()));
        edit.dflash.insert("qwen4-standard".into(), true);
        assert!(session.candidate(&edit).is_err());
        session.persist(Some(enabled)).await.unwrap();
        let restored = session.store.load().unwrap();
        assert_eq!(restored.settings.execution, omlx_settings(None).execution);

        let (_root, session, saved) = saved_session(Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        });
        let mut edit = draft(&saved.settings);
        assert!(edit.dflash.is_empty());
        edit.dflash.insert(other.into(), false);
        assert!(session.candidate(&edit).is_err());
    }

    #[test]
    fn a_saved_rows_plan_allows_for_both_measurements() {
        let mut settings = omlx_settings(None);
        assert_eq!(probe_duration(&settings), mac());
        settings.capacity.plan = Some(quip_runtime::capacity::elastic::CapacityPlanSettings::rows(
            2, 32_768,
        ));
        assert_eq!(
            probe_duration(&settings),
            "up to 45 minutes each for capacity and concurrency"
        );
    }

    pub(super) fn probe_status() -> quip_types::CapacityStatus {
        quip_types::CapacityStatus {
            backend: quip_types::EngineBackend::Omlx,
            probe_model: None,
            current: None,
            run: Some(quip_types::CapacityRun {
                run_id: "r9".into(),
                phase: quip_types::CapacityPhase::Pending,
                started_at: 1,
                updated_at: 1,
                detail: None,
                deferred: None,
                progress: None,
                before: None,
                after: None,
                proposal: None,
                applies_at_next_start: false,
                automatic: false,
            }),
            work: None,
            other_health: Default::default(),
            health: None,
            auto_probe: Default::default(),
        }
    }

    /// Serve the daemon `identity` and record the probe it was asked for.
    fn probe_daemon(
        paths: &RuntimePaths,
        identity: quip_types::DaemonIdentity,
    ) -> tokio::task::JoinHandle<Vec<ClientAction>> {
        crate::fake_daemon::serve(paths, move |action| match action {
            ClientAction::Lifecycle(quip_types::LifecycleCommand::Inspect) => {
                Ok(crate::fake_daemon::lifecycle(identity.clone()))
            }
            ClientAction::Capacity(command) => {
                let mut status = probe_status();
                if let CapacityCommand::ProbeAutomaticMac { model, .. } = &**command {
                    status.probe_model = Some(model.clone());
                }
                Ok(ServerResult::Capacity(Box::new(status)))
            }
            other => panic!("unexpected request {other:?}"),
        })
    }

    /// The probe scope each request in `asked` started.
    fn started_scopes(asked: &[ClientAction]) -> Vec<CapacityScope> {
        asked
            .iter()
            .filter_map(|action| match action {
                ClientAction::Capacity(command) => match &**command {
                    CapacityCommand::Start(request) => Some(request.scope),
                    CapacityCommand::ProbePlan { .. }
                    | CapacityCommand::ProbeAutomaticMac { .. } => Some(CapacityScope::Full),
                    CapacityCommand::ProbeSavedGpus { .. } => Some(CapacityScope::ContextOnly),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    /// Apply and probe measures the daemon that runs the saved settings: the
    /// context at a saved count, and everything for an automatic count, so
    /// the probe can choose the recommended one.
    #[tokio::test]
    async fn the_probe_after_a_save_chooses_an_automatic_count() {
        for (instances, message) in [
            (
                Some(1),
                "Settings applied. Measuring the context for the new instance count (probe run \
                 r9); `quip probe --status` shows its progress.",
            ),
            (
                None,
                "Settings applied. Measuring this Mac’s capacity to choose the instance count \
                 (probe run r9). Use `quip probe --status` to follow progress.",
            ),
        ] {
            let (_root, session, snapshot) = saved_session(omlx_settings(instances));
            let identity = crate::fake_daemon::identity(&session.paths, true);
            session
                .store
                .record_applied(
                    &session.paths.state,
                    Some(&snapshot),
                    &snapshot.settings,
                    &identity,
                    1,
                )
                .unwrap();
            let stamp = session.activated_stamp(&identity);
            assert_eq!(stamp.as_ref(), Some(&snapshot.stamp));
            let daemon = probe_daemon(&session.paths, identity);
            let applied = session
                .probe_saved(
                    Applied {
                        message: "Settings applied.".into(),
                        profile: None,
                        retry: None,
                    },
                    stamp,
                    session.probe_target(None),
                )
                .await;
            assert_eq!(applied.message, message);
            let asked = daemon.await.unwrap();
            if instances.is_some() {
                assert_eq!(started_scopes(&asked), [CapacityScope::ContextOnly]);
            } else {
                assert_bound_probe(&asked, automatic_probe(&snapshot));
            }
        }
    }

    fn automatic_probe(snapshot: &SettingsSnapshot) -> CapacityCommand {
        CapacityCommand::ProbeAutomaticMac {
            revision: snapshot.stamp.revision,
            digest: snapshot.stamp.digest.clone(),
            model: snapshot
                .settings
                .execution
                .managed_model()
                .unwrap()
                .to_owned(),
        }
    }

    fn assert_bound_probe(asked: &[ClientAction], expected: CapacityCommand) {
        use quip_types::LifecycleCommand::Inspect;
        // The settings inspection and the binding check use the same socket.
        assert!(
            matches!(
                asked,
                [ClientAction::Lifecycle(Inspect), ClientAction::Lifecycle(Inspect),
                 ClientAction::Capacity(actual)] if **actual == expected
            ),
            "{asked:?}"
        );
    }

    fn saved_rows() -> Settings {
        let mut settings = omlx_settings(None);
        settings.capacity.plan = Some(quip_runtime::capacity::elastic::CapacityPlanSettings::rows(
            4, 65_536,
        ));
        settings
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test]
    async fn checking_an_unchanged_plan_from_settings_uses_the_displayed_revision() {
        let (_root, session, snapshot) = saved_session(saved_rows());
        let model = snapshot
            .settings
            .execution
            .managed_model()
            .unwrap()
            .to_owned();
        let identity = crate::fake_daemon::identity(&session.paths, true);
        session
            .store
            .record_applied(
                &session.paths.state,
                Some(&snapshot),
                &snapshot.settings,
                &identity,
                1,
            )
            .unwrap();
        let mut status = probe_status();
        status.probe_model = Some(model.clone());
        let daemon =
            crate::fake_daemon::serve_connections(&session.paths, 2, move |action| match action {
                ClientAction::Lifecycle(quip_types::LifecycleCommand::Inspect) => {
                    Ok(crate::fake_daemon::lifecycle(identity.clone()))
                }
                ClientAction::GetDisplayProfile => Ok(ServerResult::DisplayProfile(None)),
                ClientAction::Capacity(_) => Ok(ServerResult::Capacity(Box::new(status.clone()))),
                other => panic!("unexpected request {other:?}"),
            });
        let session = Arc::new(session);
        let applied = session
            .clone()
            .save_and_probe(None, SaveControl::new().0)
            .await
            .unwrap();
        assert!(
            applied.message.contains("probe run r9"),
            "{}",
            applied.message
        );
        assert_eq!(session.store.load().unwrap().stamp, snapshot.stamp);
        let asked = daemon.await.unwrap();
        assert!(matches!(
            &asked[..2],
            [ClientAction::Lifecycle(_), ClientAction::GetDisplayProfile]
        ));
        assert_bound_probe(
            &asked[2..],
            CapacityCommand::ProbePlan {
                revision: snapshot.stamp.revision,
                digest: snapshot.stamp.digest,
                model,
                sequences: 4,
                window_tokens: 65_536,
            },
        );
    }

    #[tokio::test]
    async fn a_saved_plan_probe_binds_the_model_rows_window_and_exact_revision() {
        for (fixed, case) in [
            (true, "accepted"),
            (true, "old daemon"),
            (true, "no model"),
            (true, "wrong model"),
            (true, "no run"),
            (false, "old daemon"),
            (false, "plan added"),
        ] {
            let settings = if fixed {
                saved_rows()
            } else {
                omlx_settings(None)
            };
            let (_root, session, snapshot) = saved_session(settings);
            let model = snapshot
                .settings
                .execution
                .managed_model()
                .unwrap()
                .to_owned();
            let identity = crate::fake_daemon::identity(&session.paths, true);
            session
                .store
                .record_applied(
                    &session.paths.state,
                    Some(&snapshot),
                    &snapshot.settings,
                    &identity,
                    1,
                )
                .unwrap();
            let expected = if fixed {
                CapacityCommand::ProbePlan {
                    revision: snapshot.stamp.revision,
                    digest: snapshot.stamp.digest.clone(),
                    model: model.clone(),
                    sequences: 4,
                    window_tokens: 65_536,
                }
            } else {
                automatic_probe(&snapshot)
            };
            let mut status = probe_status();
            status.probe_model = Some(model);
            match case {
                "no model" => status.probe_model = None,
                "wrong model" => status.probe_model = Some("other".into()),
                "no run" => status.run = None,
                _ => {}
            }
            let store = session.store.clone();
            let stamp = snapshot.stamp.clone();
            let mut inspections = 0;
            let daemon = crate::fake_daemon::serve(&session.paths, move |action| match action {
                ClientAction::Lifecycle(quip_types::LifecycleCommand::Inspect) => {
                    inspections += 1;
                    if case == "plan added" && inspections == 2 {
                        store.update(&stamp, saved_rows()).unwrap();
                    }
                    Ok(crate::fake_daemon::lifecycle(identity.clone()))
                }
                ClientAction::Capacity(_) if case == "plan added" => {
                    assert_ne!(store.load().unwrap().stamp, stamp);
                    Err(quip_types::ProtocolError::new(
                        quip_types::ErrorCode::Conflict,
                        "saved settings changed",
                    ))
                }
                ClientAction::Capacity(_) if case == "old daemon" => {
                    Err(quip_types::ProtocolError::new(
                        quip_types::ErrorCode::InvalidRequest,
                        "unknown request",
                    ))
                }
                ClientAction::Capacity(_) => Ok(ServerResult::Capacity(Box::new(status.clone()))),
                other => panic!("unexpected request {other:?}"),
            });
            let mut edit = draft(&snapshot.settings);
            if case == "plan added" {
                // The user confirmed removal and asked to measure Automatic.
                edit.fixed_rows = fixed_rows(&saved_rows());
                edit.fixed_rows.as_mut().unwrap().remove = true;
            }
            let target = session.probe_target((case != "accepted").then_some(&edit));
            let applied = session
                .probe_saved(settings_applied(None, None), Some(snapshot.stamp), target)
                .await;
            assert_bound_probe(&daemon.await.unwrap(), expected);
            let message = applied.message;
            assert!(!message.contains("choose the instance count"), "{message}");
            assert!(!message.contains("`quip probe`"), "{message}");
            match case {
                "accepted" => {
                    assert!(message.contains("4 concurrent requests at 65,536 tokens each"));
                    assert!(message.contains("probe run r9"));
                }
                "old daemon" => assert!(message.contains("Update Quip"), "{message}"),
                "plan added" => assert!(message.contains("saved settings changed"), "{message}"),
                _ => assert!(message.contains("could not confirm"), "{message}"),
            }
        }
    }

    #[tokio::test]
    async fn a_saved_plan_probe_cannot_follow_a_concurrent_plan_edit() {
        for case in ["removed", "added", "count", "window", "model"] {
            let before = if case == "added" {
                omlx_settings(None)
            } else {
                saved_rows()
            };
            let (_root, session, snapshot) = saved_session(before);
            let mut edit = draft(&snapshot.settings);
            edit.auto_update = !edit.auto_update;
            let mut changed = saved_rows();
            match case {
                "removed" => changed.capacity.plan = None,
                "count" => changed.capacity.plan.as_mut().unwrap().copies[0].sequences = Some(2),
                "window" => changed.capacity.plan.as_mut().unwrap().window_tokens = Some(32_768),
                "model" => {
                    let ExecutionSettings::ManagedOmlx(mac) = &mut changed.execution else {
                        unreachable!()
                    };
                    mac.model = "qwen4-standard".into();
                }
                _ => {}
            }
            session.store.update(&snapshot.stamp, changed).unwrap();
            let identity = crate::fake_daemon::identity(&session.paths, true);
            let daemon = probe_daemon(&session.paths, identity);
            let applied = Arc::new(session)
                .save_and_probe(Some(edit), SaveControl::new().0)
                .await
                .unwrap();
            assert!(applied.message.contains(PLAN_CHANGED), "{case}");
            assert!(
                daemon
                    .await
                    .unwrap()
                    .iter()
                    .all(|action| !matches!(action, ClientAction::Capacity(_)))
            );
        }
    }

    #[tokio::test]
    async fn a_probe_of_saved_gpus_checks_the_confirmed_model_and_binds_the_revision() {
        let settings = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        };
        if !gpus::supported(&settings) {
            return;
        }
        let model = settings.execution.managed_model().unwrap().to_owned();
        let choice = gpus::draft(&settings).unwrap();
        for changed in [true, false] {
            let (_root, session, snapshot) = saved_session(settings.clone());
            let identity = crate::fake_daemon::identity(&session.paths, true);
            session
                .store
                .record_applied(
                    &session.paths.state,
                    Some(&snapshot),
                    &snapshot.settings,
                    &identity,
                    1,
                )
                .unwrap();
            let daemon = probe_daemon(&session.paths, identity);
            let confirmed = if changed {
                "different".to_owned()
            } else {
                model.clone()
            };
            let applied = session
                .probe_saved(
                    settings_applied(None, None),
                    Some(snapshot.stamp.clone()),
                    Some(ProbeTarget::Gpus(confirmed, choice.clone())),
                )
                .await;
            let requests = daemon.await.unwrap();
            let probes: Vec<_> = requests
                .into_iter()
                .filter_map(|request| match request {
                    ClientAction::Capacity(command) => Some(*command),
                    _ => None,
                })
                .collect();
            if changed {
                assert!(applied.message.contains("changed during the save"));
                assert!(probes.is_empty());
            } else {
                assert!(
                    applied.message.contains("probe run r9"),
                    "{}",
                    applied.message
                );
                assert_eq!(
                    probes,
                    [CapacityCommand::ProbeSavedGpus {
                        revision: snapshot.stamp.revision,
                        digest: snapshot.stamp.digest,
                    }]
                );
            }
        }
    }

    #[tokio::test]
    async fn a_second_save_does_not_redirect_the_probe_to_another_editors_settings() {
        let (_root, session, before) = saved_session(omlx_settings(Some(1)));
        let mut fields = draft(&before.settings);
        fields.auto_update = !fields.auto_update;
        let (applied, stamp) = session
            .save_draft(Some(fields), SaveControl::new().0)
            .await
            .unwrap();
        let ours = session.store.load().unwrap();
        assert_eq!(stamp.as_ref(), Some(&ours.stamp));
        assert_ne!(ours.stamp, before.stamp);

        // The daemon is already on the other editor's automatic instance count.
        let theirs = session
            .store
            .update(&ours.stamp, omlx_settings(None))
            .unwrap();
        let identity = crate::fake_daemon::identity(&session.paths, true);
        session
            .store
            .record_applied(
                &session.paths.state,
                Some(&theirs),
                &theirs.settings,
                &identity,
                1,
            )
            .unwrap();
        let daemon = probe_daemon(&session.paths, identity);
        let applied = session.probe_saved(applied, stamp, None).await;
        assert!(
            applied
                .message
                .contains("Probe skipped because the settings changed after saving.")
        );
        assert!(started_scopes(&daemon.await.unwrap()).is_empty());
    }

    #[tokio::test]
    async fn a_hand_edit_during_daemon_inspection_invalidates_the_probe() {
        let (_root, session, before) = saved_session(omlx_settings(Some(1)));
        let identity = crate::fake_daemon::identity(&session.paths, true);
        let paths = session.paths.clone();
        let store = session.store.clone();
        let daemon = crate::fake_daemon::serve(&session.paths, move |action| {
            assert!(matches!(
                action,
                ClientAction::Lifecycle(quip_types::LifecycleCommand::Inspect)
            ));
            let saved = store.load().unwrap();
            store
                .record_applied(&paths.state, Some(&saved), &saved.settings, &identity, 1)
                .unwrap();
            std::fs::write(
                paths.config.join("settings.toml"),
                format!("# edited\n{}", saved.toml),
            )
            .unwrap();
            let edited = store.load().unwrap();
            assert_eq!(saved.stamp.revision, edited.stamp.revision);
            assert_ne!(saved.stamp.digest, edited.stamp.digest);
            Ok(crate::fake_daemon::lifecycle(identity.clone()))
        });
        let mut fields = draft(&before.settings);
        fields.auto_update = !fields.auto_update;
        let applied = Arc::new(session)
            .save_and_probe(Some(fields), SaveControl::new().0)
            .await
            .unwrap();
        assert!(
            applied
                .message
                .contains("Probe skipped because the settings changed after saving.")
        );
        assert!(started_scopes(&daemon.await.unwrap()).is_empty());
    }

    #[tokio::test]
    async fn a_replacement_daemon_cannot_supply_the_activation_stamp() {
        let (_root, session, snapshot) = saved_session(omlx_settings(None));
        let activated = crate::fake_daemon::identity(&session.paths, true);
        let replacement = crate::fake_daemon::identity(&session.paths, true);
        session
            .store
            .record_applied(
                &session.paths.state,
                Some(&snapshot),
                &snapshot.settings,
                &replacement,
                1,
            )
            .unwrap();
        let stamp = session.activated_stamp(&activated);
        assert!(stamp.is_none());
        let daemon = probe_daemon(&session.paths, replacement);
        let applied = session
            .probe_saved(settings_applied(None, None), stamp, None)
            .await;
        assert!(
            applied
                .message
                .contains("Probe skipped because Quip could not verify the saved settings.")
        );
        assert!(started_scopes(&daemon.await.unwrap()).is_empty());
    }

    /// A daemon that still runs the settings saved before, as a foreground
    /// one does until it restarts, is not probed: it would measure the old
    /// instance count.
    #[tokio::test]
    async fn a_daemon_running_earlier_settings_is_not_probed() {
        let (_root, session, before) = saved_session(omlx_settings(Some(1)));
        let identity = crate::fake_daemon::identity(&session.paths, false);
        session
            .store
            .record_applied(
                &session.paths.state,
                Some(&before),
                &before.settings,
                &identity,
                1,
            )
            .unwrap();
        let snapshot = session.persist(Some(omlx_settings(None))).await.unwrap();
        let daemon = probe_daemon(&session.paths, identity);
        let applied = session
            .probe_saved(
                Applied {
                    message: "Settings saved. Restart the foreground daemon to apply them.".into(),
                    profile: None,
                    retry: None,
                },
                Some(snapshot.stamp),
                session.probe_target(None),
            )
            .await;
        assert_eq!(
            applied.message,
            "Settings saved. Restart the foreground daemon to apply them. Reopen /settings to \
             check the saved plan once the daemon runs these settings."
        );
        let asked = daemon.await.unwrap();
        assert!(
            matches!(
                asked.as_slice(),
                [ClientAction::Lifecycle(
                    quip_types::LifecycleCommand::Inspect
                )]
            ),
            "{asked:?}"
        );
    }

    /// Without a daemon that runs the saved settings, nothing is probed and
    /// the message says how to measure later.
    #[tokio::test]
    async fn no_probe_starts_without_a_daemon_running_the_saved_settings() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let snapshot = store.initialize(Settings::default()).unwrap();
        let session = EditSession::new(
            paths,
            store,
            Some(snapshot.stamp.clone()),
            snapshot.settings,
            Some(2),
        );
        let applied = session
            .probe_saved(
                Applied {
                    message: "Settings saved. Restart the foreground daemon to apply them.".into(),
                    profile: None,
                    retry: None,
                },
                Some(snapshot.stamp),
                None,
            )
            .await;
        assert_eq!(
            applied.message,
            "Settings saved. Restart the foreground daemon to apply them. Run `quip probe \
             --context-only` once the daemon runs these settings."
        );
    }
}
