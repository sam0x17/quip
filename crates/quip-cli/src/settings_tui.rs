//! Settings persistence and service activation for the terminal settings editor.

use quip_models::catalog::MODEL_CATALOG;
use quip_runtime::{
    AppliedSettings, Client, CredentialMode, ExecutionSettings, RuntimeError, RuntimePaths,
    Settings, SettingsError, SettingsSnapshot, SettingsStamp, SettingsStore,
    capacity::{
        CapacityCandidate, CapacityProbeReport, CapacityReceipt, CapacityTarget, ReceiptLookup,
        alternative_candidate_id, grouped, plan::memory_mode_costs, read_candidate, read_report,
        utc_date,
    },
    engine::omlx::maximum_instances,
    lifecycle_status,
    service::{ServiceError, ServiceManager, ServiceSpec, SystemCommandRunner},
};
use quip_tui::settings::{
    Applied, Draft, InstanceReport, InstanceRow, InstancesCheck, ManagedOmlxDraft, MemoryChoices,
    MemoryOption, ModelSummary, SaveControl, SaveFuture, Session, Snapshot, Source,
};
use quip_types::{
    CapacityApplyRequest, CapacityCommand, CapacityProbeRequest, CapacityScope, CapacityStart,
    CapacityTrigger, ClientAction, DisplayProfile, LifecycleStatus, MemoryMode, ServerResult,
};
use std::{io, path::PathBuf, sync::Arc, time::Duration};

pub(crate) struct SettingsSource;

impl Source for SettingsSource {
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
                    instances: managed.instance_count(),
                    automatic: managed.instances.is_none(),
                    idle_timeout_seconds: managed.idle_timeout_seconds,
                    memory: if managed.qwen4_ple_ssd_offload {
                        MemoryMode::SsdPle
                    } else {
                        MemoryMode::Resident
                    },
                }),
                maximum_instances().ok(),
            ),
            ExecutionSettings::ManagedLlamaCpp(managed) => (
                Some(managed.model.clone()),
                Some(ManagedOmlxDraft {
                    instances: std::num::NonZeroU32::MIN,
                    automatic: true,
                    idle_timeout_seconds: managed.idle_timeout_seconds,
                    memory: MemoryMode::SsdPle,
                }),
                Some(1),
            ),
            ExecutionSettings::JournalOnly => (None, None, None),
        };
        let instance_report = instance_report(&original, paths, max_instances);
        let memory = memory_choices(&original, paths);
        let hardware_probe = hardware_probe(&original, paths);
        // Automatic shows the count it runs: the matching measurement's, until
        // a probe measures the recommended one.
        let managed_omlx = managed_omlx.map(|mut managed| {
            if managed.automatic
                && let Some(count) = instance_report
                    .as_ref()
                    .and_then(|report| std::num::NonZeroU32::new(report.measured))
            {
                managed.instances = count;
            }
            managed
        });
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
        };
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
            instance_report,
            memory,
            hardware_probe,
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

    fn save_and_probe(self: Arc<Self>, draft: Option<Draft>, control: SaveControl) -> SaveFuture {
        Box::pin(async move {
            let applied = Arc::clone(&self).save_with_progress(draft, control).await?;
            Ok(self.probe_saved(applied).await)
        })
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
            if let Some(candidate) = &settings
                && *candidate != self.original
                && *candidate
                    == (Settings {
                        auto_update: candidate.auto_update,
                        agents: candidate.agents,
                        appearance: candidate.appearance,
                        lightpanda: candidate.lightpanda,
                        ..self.original.clone()
                    })
            {
                let message = match (
                    candidate.auto_update != self.original.auto_update,
                    candidate.agents != self.original.agents,
                    candidate.appearance != self.original.appearance,
                    candidate.lightpanda != self.original.lightpanda,
                ) {
                    (false, false, true, false) => "Appearance saved.",
                    (false, false, false, true) => "Lightpanda setting saved.",
                    (false, true, false, false) => "Agent settings saved.",
                    _ => "Settings saved.",
                };
                control.begin_apply()?;
                self.persist(settings).await?;
                return Ok(Applied {
                    message: message.into(),
                    profile: None,
                });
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
        let activated = match manager
            .activate_settings(&current.stamp, desired, &status.identity)
            .await
        {
            Ok(activated) => activated,
            Err(ServiceError::Busy(_)) => {
                // A turn waiting for the GPU does not finish on its own.
                let wait = match connect(&self.paths).await {
                    Ok((mut client, _)) => crate::engine_gpu_wait(&mut client).await,
                    Err(_) => None,
                };
                return Err(deferred(wait.as_deref()));
            }
            Err(error @ ServiceError::SettingsRestored(_)) => {
                return Err(format!("{error}. Reopen /settings before retrying."));
            }
            Err(error) => return Err(error.to_string()),
        };
        // The transaction checked the exact saved revision before committing.
        // A reconnect is only needed to refresh the terminal's display profile.
        let profile = if let Ok((mut client, live)) = connect(&self.paths).await
            && activated.daemon.as_ref() == Some(&live.identity)
        {
            display_profile(&mut client).await
        } else {
            None
        };
        let mut applied = settings_applied(profile);
        // A switch to a memory mode the last probe validated applies its
        // ceiling without measuring again; a switch to one it did not runs
        // at the fallback, which the message says.
        if let Ok(saved) = self.store.load() {
            let note = match apply_measured_alternative(&self.paths, &saved.settings).await {
                Some(note) => Some(note),
                None => unmeasured_mode_note(&self.original, &saved.settings, &self.paths),
            };
            if let Some(note) = note {
                applied.message = format!("{} {note}", applied.message);
            }
        }
        Ok(applied)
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
                if preferences.automatic {
                    managed.instances = None;
                } else if managed.instances != Some(preferences.instances) {
                    let limit = self
                        .max_instances
                        .ok_or("Could not determine the RAM limit for separate model instances.")?;
                    if preferences.instances.get() > limit {
                        return Err(format!(
                            "This Mac supports at most {limit} separate model instances."
                        ));
                    }
                    managed.instances = Some(preferences.instances);
                }
                managed.model.clone_from(model);
                managed.idle_timeout_seconds = preferences.idle_timeout_seconds;
                match preferences.memory {
                    MemoryMode::Resident => managed.qwen4_ple_ssd_offload = false,
                    MemoryMode::SsdPle => managed.qwen4_ple_ssd_offload = true,
                    MemoryMode::Unknown => {}
                }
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

    fn is_applied(&self, status: &LifecycleStatus, stamp: &SettingsStamp) -> Result<bool, String> {
        let applied = self
            .store
            .load_applied(&self.paths.state)
            .map_err(|error| error.to_string())?;
        Ok(applied.is_some_and(|record: AppliedSettings| {
            record.captured.as_ref() == Some(stamp)
                && !record.has_overrides
                && record.daemon == status.identity
                && status.admission_open
        }))
    }
}

impl EditSession {
    /// After a save, measure the daemon that runs the saved settings: the
    /// context at a saved count, as `quip probe --context-only` does, or a
    /// full probe, which chooses an automatic count. A daemon that does not
    /// run them yet, such as a foreground one, is not probed.
    async fn probe_saved(&self, applied: Applied) -> Applied {
        let saved = self.store.load();
        let scope = saved
            .as_ref()
            .map_or(CapacityScope::ContextOnly, |snapshot| {
                probe_scope(&snapshot.settings)
            });
        let (command, measuring) = match scope {
            CapacityScope::Full => (
                "quip probe",
                "Measuring this Mac's capacity, which chooses the instance count",
            ),
            _ => (
                "quip probe --context-only",
                "Measuring the context for the new instance count",
            ),
        };
        let message = match (connect(&self.paths).await, saved) {
            (Ok((mut client, status)), Ok(snapshot))
                if self.is_applied(&status, &snapshot.stamp).unwrap_or(false) =>
            {
                match start_probe(&mut client, scope).await {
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
        Applied {
            message,
            profile: applied.profile,
        }
    }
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

/// Start a probe of `scope` that lets running turns finish first, and
/// return its run ID.
async fn start_probe(client: &mut Client, scope: CapacityScope) -> Result<String, String> {
    let request = CapacityCommand::Start(CapacityProbeRequest {
        scope,
        start: CapacityStart::TurnBoundary,
        dry_run: false,
        wait_seconds: None,
        include_offload: false,
        trigger: CapacityTrigger::Explicit,
        allow_partial_offload: false,
    });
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

/// How long the probe after a settings change stops the model on the
/// backend `settings` run: a context-only probe and a full one take about
/// as long.
fn probe_duration(settings: &Settings) -> String {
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
    let target = CapacityTarget::for_installation(settings, &paths.config)?;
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
    let target = CapacityTarget::for_installation(settings, &paths.config)?;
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

/// The Model memory row: managed oMLX chooses between resident and
/// SSD-backed embeddings, annotated from the matching report or the
/// benchmark; managed llama.cpp always maps them from the GGUF file.
fn memory_choices(settings: &Settings, paths: &RuntimePaths) -> Option<MemoryChoices> {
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
            let target = CapacityTarget::for_installation(settings, &paths.config);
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
fn hardware_probe(settings: &Settings, paths: &RuntimePaths) -> Option<String> {
    if !matches!(
        settings.execution,
        ExecutionSettings::ManagedOmlx(_) | ExecutionSettings::ManagedLlamaCpp(_)
    ) {
        return None;
    }
    let target = CapacityTarget::for_installation(settings, &paths.config)?;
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
    let target = CapacityTarget::for_installation(settings, &paths.config)?;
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
    if before.qwen4_ple_ssd_offload == after.qwen4_ple_ssd_offload {
        return None;
    }
    let target = CapacityTarget::for_installation(saved, &paths.config)?;
    if !target.automatic || matches!(target.lookup(&paths.state), ReceiptLookup::Matched(_)) {
        return None;
    }
    Some(format!(
        "{} has no measurement that applies, so Quip uses {} tokens until a probe measures it.",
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

fn staging_error(error: SettingsError) -> String {
    match error {
        SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
            "Settings application deferred. Wait for the running setup or model download, then retry."
                .into()
        }
        _ => error.to_string(),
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

fn settings_applied(profile: Option<DisplayProfile>) -> Applied {
    Applied {
        message: "Shared settings applied.".into(),
        profile,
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
    use quip_runtime::{AuthReference, ExternalQwenSettings, ManagedOmlxSettings};
    use std::num::NonZeroU32;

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
                automatic: false,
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
            "about 8 minutes, usually under 20, at most 45"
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
        let mut resident = omlx_settings(None);
        let ExecutionSettings::ManagedOmlx(managed) = &mut resident.execution else {
            unreachable!()
        };
        managed.model = "qwen4-abliterated".into();
        let offloaded = with_memory_mode(&resident, MemoryMode::SsdPle);
        let target = |settings: &Settings| {
            CapacityTarget::for_installation(settings, &paths.config)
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
            "about 8 minutes, usually under 20, at most 45"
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
        let fallback = CapacityTarget::for_installation(&offloaded, &paths.config)
            .unwrap()
            .fallback;
        assert_eq!(
            unmeasured_mode_note(&resident, &offloaded, &paths),
            Some(format!(
                "SSD-backed embeddings has no measurement that applies, so Quip uses {} tokens \
                 until a probe measures it.",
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
        let target = CapacityTarget::for_installation(&settings, &paths.config).unwrap();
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
                result: Ok(ServerResult::Capacity(Box::new(
                    quip_types::CapacityStatus {
                        backend: quip_types::EngineBackend::Omlx,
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
                        health: None,
                        auto_probe: Default::default(),
                    },
                ))),
            };
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            stream.write_all(&bytes).await.unwrap();
            command
        });
        let mut client = Client::connect(&paths).await.unwrap();
        assert_eq!(
            start_probe(&mut client, CapacityScope::ContextOnly)
                .await
                .unwrap(),
            "r9"
        );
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
            })
        );
    }

    /// A session over `settings` saved in fresh directories, and the
    /// snapshot it saved.
    fn saved_session(settings: Settings) -> (tempfile::TempDir, EditSession, SettingsSnapshot) {
        let (root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        let snapshot = store.initialize(settings).unwrap();
        let session = EditSession {
            paths,
            store,
            stamp: Some(snapshot.stamp.clone()),
            original: snapshot.settings.clone(),
            max_instances: Some(2),
        };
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

    /// Serve the daemon `identity` and record the probe it was asked for.
    fn probe_daemon(
        paths: &RuntimePaths,
        identity: quip_types::DaemonIdentity,
    ) -> tokio::task::JoinHandle<Vec<ClientAction>> {
        crate::fake_daemon::serve(paths, move |action| match action {
            ClientAction::Lifecycle(quip_types::LifecycleCommand::Inspect) => {
                Ok(crate::fake_daemon::lifecycle(identity.clone()))
            }
            ClientAction::Capacity(_) => Ok(ServerResult::Capacity(Box::new(
                quip_types::CapacityStatus {
                    backend: quip_types::EngineBackend::Omlx,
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
                    health: None,
                    auto_probe: Default::default(),
                },
            ))),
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
        for (instances, scope, message) in [
            (
                Some(1),
                CapacityScope::ContextOnly,
                "Settings applied. Measuring the context for the new instance count (probe run \
                 r9); `quip probe --status` shows its progress.",
            ),
            (
                None,
                CapacityScope::Full,
                "Settings applied. Measuring this Mac's capacity, which chooses the instance \
                 count (probe run r9); `quip probe --status` shows its progress.",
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
            let daemon = probe_daemon(&session.paths, identity);
            let applied = session
                .probe_saved(Applied {
                    message: "Settings applied.".into(),
                    profile: None,
                })
                .await;
            assert_eq!(applied.message, message);
            assert_eq!(started_scopes(&daemon.await.unwrap()), [scope]);
        }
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
        session
            .store
            .update(&before.stamp, omlx_settings(None))
            .unwrap();
        let daemon = probe_daemon(&session.paths, identity);
        let applied = session
            .probe_saved(Applied {
                message: "Settings saved. Restart the foreground daemon to apply them.".into(),
                profile: None,
            })
            .await;
        assert_eq!(
            applied.message,
            "Settings saved. Restart the foreground daemon to apply them. Run `quip probe` once \
             the daemon runs these settings."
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
        let session = EditSession {
            paths,
            store,
            stamp: Some(snapshot.stamp),
            original: snapshot.settings,
            max_instances: Some(2),
        };
        let applied = session
            .probe_saved(Applied {
                message: "Settings saved. Restart the foreground daemon to apply them.".into(),
                profile: None,
            })
            .await;
        assert_eq!(
            applied.message,
            "Settings saved. Restart the foreground daemon to apply them. Run `quip probe \
             --context-only` once the daemon runs these settings."
        );
    }
}
