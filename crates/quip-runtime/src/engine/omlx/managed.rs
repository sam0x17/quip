mod cache;
mod dflash;
pub(crate) use cache::clean_cache;
#[cfg(target_os = "macos")]
pub use cache::exclude_existing_caches;
pub use cache::{clean_offline_cache, has_cache};
mod rows;
mod switching;
use rows::{Row, StoreGate};

use super::{
    OmlxAdmission, OmlxConfig, OmlxEngine, OmlxError, OmlxUnloader, Release, check_python,
    config::{
        DraftConfig, DraftState, OmlxModel, ReviewedCode, Staging, check_capacity,
        maximum_instances_for_memory, maximum_instances_for_reserve,
    },
    verified_model::ready_model_path_for,
};
use crate::engine::{llama::FixedPool, weight_removal::Serving};
use crate::{
    ExecutionConfig, Result as RuntimeResult, RuntimeError, RuntimePaths,
    capacity::{
        AppliedCapacity, AppliedModel, CapacityTarget, ContextCapacity, ReceiptLookup,
        elastic::rows_check::{CheckedRows, Rows},
        host::{HostFacts, ReadHostFacts},
    },
    engine::{
        generations::{self, ProbeGenerations},
        residency::{Admission, NoUnload, Residency, Unload, UnloadFuture},
    },
    execution::BackendModels,
    settings::{ManagedOmlxSettings, Settings, SettingsError, SettingsResult, SettingsStore},
};
use fs2::FileExt;
use quip_agent::executor::InferenceGate;
use quip_models::{
    EndpointConfig, ModelError, OpenAiProvider, ProviderProfile, StreamLimits,
    catalog::{CatalogEntry, MODEL_CATALOG, QWEN4_FAMILY, catalog_entry},
};
use quip_types::{CommandId, GenerationHardware, SessionId};
use rustix::fs::{Mode, OFlags};
use std::{
    fs::{self, DirBuilder, File},
    future::Future,
    io,
    net::{Ipv4Addr, TcpListener},
    num::{NonZeroU16, NonZeroU32},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Semaphore;

/// Previous generation directories kept beside the current one, whose
/// `omlx.log` files help after a crash.
const PREVIOUS_GENERATIONS_KEPT: usize = 3;

/// Validated before registration and activated under the daemon's state lock.
#[derive(Clone)]
pub struct ManagedOmlxPlan {
    settings: Settings,
    live_settings: Option<SettingsStore>,
    // Only a private, unpublished generation can carry a proposed edit.
    // Automatic must explicitly override an existing fixed pin.
    proposed_rows: Option<Option<Rows>>,
    managed: ManagedOmlxSettings,
    catalog: &'static CatalogEntry,
    /// The model's reviewed repository code, which every staging checks.
    reviewed: ReviewedCode,
    config_dir: PathBuf,
    exec_helper: PathBuf,
    weights: PathBuf,
    host_memory_bytes: u64,
    /// Reads the host facts at each launch: `sudo sysctl
    /// iogpu.wired_limit_mb=…` changes the GPU wired limit while the daemon
    /// runs.
    host: ReadHostFacts,
    /// Reads the code the catalog reviewed for each other installed model.
    review: Review,
}

/// Reads the code the catalog reviewed for a model whose weights are in a
/// directory: the catalog's pins in production, a fixture's stand-ins in
/// tests.
type Review = fn(&'static CatalogEntry, &Path) -> Result<ReviewedCode, OmlxError>;

fn catalog_review(
    entry: &'static CatalogEntry,
    _weights: &Path,
) -> Result<ReviewedCode, OmlxError> {
    ReviewedCode::of(entry)
}

/// Another installed catalog model: its verified weights and the code the
/// catalog reviewed for it.
struct InstalledModel {
    entry: &'static CatalogEntry,
    weights: PathBuf,
    reviewed: ReviewedCode,
}

/// The catalog models other than `configured` installed for this Mac, each
/// whose files match their verification receipt in the directory
/// `settings` gives it and whose reviewed code still hashes to its pins,
/// and a line for each one left out although it was verified there: one
/// whose reviewed code changed since, with its repair. A model never
/// installed is left out without one.
fn installed_others(
    settings: &Settings,
    config_dir: &Path,
    configured: &str,
    review: Review,
) -> (Vec<InstalledModel>, Vec<String>) {
    let mut installed = Vec::new();
    let mut skipped = Vec::new();
    let release = match &settings.execution {
        crate::ExecutionSettings::ManagedOmlx(mac) => Release::configured(&mac.python),
        _ => Release::Current,
    };
    for entry in MODEL_CATALOG.iter().filter(|entry| entry.id != configured) {
        let Ok(weights) = settings.model_storage.destination(config_dir, entry.id) else {
            continue;
        };
        let Ok(reviewed) = review(entry, &weights) else {
            continue;
        };
        match ready_model_path_for(config_dir, entry.id, &weights, &reviewed)
            .and_then(|path| release.check_model(entry).map(|()| path))
        {
            Ok(weights) => installed.push(InstalledModel {
                entry,
                weights,
                reviewed,
            }),
            Err(
                error @ (OmlxError::ReviewedCodeChanged { .. } | OmlxError::UpgradeRequired { .. }),
            ) => {
                skipped.push(format!("the engine does not serve {}: {error}", entry.id));
            }
            Err(_) => {}
        }
    }
    (installed, skipped)
}

/// The plan picker and daemon must agree even if a second installed
/// model was skipped because its reviewed files changed on disk.
pub(crate) fn plan_has_peers(
    settings: &Settings,
    config_dir: &Path,
    configured: &str,
) -> Result<bool, String> {
    plan_inventory(settings, config_dir, configured, catalog_review)
}

fn plan_inventory(
    settings: &Settings,
    config_dir: &Path,
    configured: &str,
    review: Review,
) -> Result<bool, String> {
    let (installed, skipped) = installed_others(settings, config_dir, configured, review);
    if let Some(reason) = skipped.into_iter().next() {
        return Err(reason);
    }
    Ok(!installed.is_empty())
}

/// The catalog models other than `configured` installed for this Mac, as
/// the next managed oMLX launch serves them beside it.
pub(crate) fn installed_models(
    settings: &Settings,
    config_dir: &Path,
    configured: &str,
) -> Vec<&'static str> {
    installed_others(settings, config_dir, configured, catalog_review)
        .0
        .into_iter()
        .map(|model| model.entry.id)
        .collect()
}

/// Another installed model a launch serves, with the capacity its own
/// receipt, or the fallback without one, gives it.
struct OtherModel {
    installed: InstalledModel,
    capacity: ContextCapacity,
    window: u64,
    /// What the launch applies to it, for `capacity/applied.json`.
    applied: Option<AppliedModel>,
}

impl OtherModel {
    fn id(&self) -> &'static str {
        self.installed.entry.id
    }

    /// The model as a generation stages it: one instance at its ceiling.
    fn staged(&self) -> OmlxModel {
        OmlxModel {
            model_id: self.id().into(),
            weights: self.installed.weights.clone(),
            context_tokens: u32::try_from(self.window).unwrap_or(u32::MAX),
        }
    }
}

impl ManagedOmlxSettings {
    /// Each active copy must fit at this size. The matching receipt may
    /// prove a larger window, while a smaller one only sets Auto. Checked
    /// rows already have their exact window as the configured limit.
    pub(crate) fn staged_window(
        &self,
        model: &CatalogEntry,
        memory: u64,
        capacity: &ContextCapacity,
    ) -> u64 {
        let limit = u64::from(model.mac_profile.context_tokens);
        let estimate = crate::capacity::plan::mac_fit(
            model.id,
            memory,
            self.os_reserve_percent,
            capacity.instances,
            self.qwen4_ple_ssd_offload && model.family == QWEN4_FAMILY,
            limit,
        );
        // A pin alone cannot authorize an unmeasured 1M launch.
        let proven = capacity
            .measured
            .map_or(0, |measurement| measurement.tokens);
        estimate
            .unwrap_or_default()
            .max(proven)
            .max(crate::capacity::plan::MINIMUM_CONTEXT)
            .min(capacity.configured)
            .min(capacity.model_limit.unwrap_or(limit))
            .min(limit)
    }
}

impl ManagedOmlxPlan {
    /// A hot default change does not restart the engine. If the original
    /// primary model is removed, the next generation must use the new one.
    pub(crate) fn replacing(
        &self,
        removed: &str,
        default: Option<&str>,
    ) -> Result<Option<Self>, OmlxError> {
        if self.catalog.id != removed {
            return Ok(None);
        }
        let Some(next) = default.filter(|id| *id != removed) else {
            return Err(OmlxError::Invalid("Choose another default first."));
        };
        let (installed, _) =
            installed_others(&self.settings, &self.config_dir, removed, self.review);
        let replacement = installed
            .into_iter()
            .find(|model| model.entry.id == next)
            .ok_or(OmlxError::Invalid(
                "The new default model is not ready. Verify it before removing this one.",
            ))?;
        let mut plan = self.clone();
        plan.catalog = replacement.entry;
        plan.managed.model = next.into();
        plan.settings.execution =
            crate::settings::ExecutionSettings::ManagedOmlx(plan.managed.clone());
        plan.weights = replacement.weights;
        plan.reviewed = replacement.reviewed;
        Ok(Some(plan))
    }

    /// Every launch discovers other models using the daemon's startup settings.
    pub(crate) fn model_storage(&self) -> &crate::settings::ModelStorage {
        &self.settings.model_storage
    }

    /// The `[capacity]` settings the plan was built with.
    pub(crate) fn capacity_settings(&self) -> &crate::settings::CapacitySettings {
        &self.settings.capacity
    }

    /// The plan with `capacity` as the `[capacity]` settings, for the
    /// probe controller's daemon tests, which run on Apple silicon only.
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn with_capacity(mut self, capacity: crate::settings::CapacitySettings) -> Self {
        self.settings.capacity = capacity;
        self
    }

    pub(crate) fn new(
        settings: &Settings,
        managed: &ManagedOmlxSettings,
        config_dir: &Path,
        exec_helper: PathBuf,
    ) -> SettingsResult<Self> {
        let memory = host_memory()?;
        // A saved count can predate the current reserve or this Mac. The
        // target caps it at launch and probe time, leaving the pin intact.
        // Refuse only when even one copy cannot run. Staging still checks
        // every actual count against the process budget.
        check_capacity(NonZeroU32::MIN, memory, managed.os_reserve_percent)?;
        check_python(&managed.python)?;
        if !exec_helper.is_absolute() || !exec_helper.is_file() {
            return Err(SettingsError::Invalid(
                "execution helper must be an existing absolute file",
            ));
        }
        let catalog = quip_models::catalog::catalog_entry(&managed.model)
            .ok_or(SettingsError::Invalid("unknown managed oMLX model"))?;
        Release::configured(&managed.python).check_model(catalog)?;
        let config_dir = config_dir.canonicalize()?;
        let weights = settings
            .model_storage
            .destination(&config_dir, catalog.id)?;
        // A changed reviewed file gets the state that names its repair, not
        // the stale receipt's, in `quip doctor` and at a daemon start.
        let reviewed = ReviewedCode::of(catalog)?;
        ready_model_path_for(&config_dir, catalog.id, &weights, &reviewed)?;
        Ok(Self {
            settings: settings.clone(),
            live_settings: SettingsStore::open(&config_dir).ok(),
            proposed_rows: None,
            managed: managed.clone(),
            catalog,
            reviewed,
            config_dir,
            exec_helper,
            weights,
            host_memory_bytes: memory,
            host: Arc::new(HostFacts::detect),
            review: catalog_review,
        })
    }

    /// The model used by this plan's probe, independent of chat defaults.
    pub(crate) fn probe_model(&self) -> &str {
        &self.managed.model
    }

    /// The capacity profile of these settings on this Mac as it is now,
    /// whose memory bounds an automatic instance count.
    pub(crate) fn capacity_target(&self) -> Option<CapacityTarget> {
        CapacityTarget::omlx_with_maximum(
            &self.managed,
            maximum_instances_for_reserve(self.host_memory_bytes, self.managed.os_reserve_percent)
                .max(1),
            &(self.host)(),
        )
    }

    /// Whether the settings read Qwen4's per-layer embeddings from the SSD.
    pub(crate) fn ple_ssd_offload(&self) -> bool {
        self.catalog.family == QWEN4_FAMILY && self.managed.qwen4_ple_ssd_offload
    }

    /// The profile a capacity probe measures and the host facts behind its
    /// fingerprint, from one reading of the host.
    pub(crate) fn probe_target(&self) -> Option<(CapacityTarget, HostFacts)> {
        let facts = (self.host)();
        let target = CapacityTarget::omlx_with_maximum(
            &self.managed,
            maximum_instances_for_reserve(self.host_memory_bytes, self.managed.os_reserve_percent)
                .max(1),
            &facts,
        )?;
        Some((target, facts))
    }

    /// This Mac's unified memory, as the plan read it.
    pub(crate) fn host_memory_bytes(&self) -> u64 {
        self.host_memory_bytes
    }

    pub(crate) fn os_reserve_percent(&self) -> u8 {
        self.managed.os_reserve_percent
    }

    /// The model's own context limit.
    pub(crate) fn model_limit(&self) -> u64 {
        u64::from(self.catalog.mac_profile.context_tokens)
    }

    /// Clone for a single unpublished launch. Normal launches continue
    /// to use the current file, including after a failed change.
    pub(crate) fn proposed(&self, rows: Option<Rows>) -> Self {
        Self {
            proposed_rows: Some(rows),
            ..self.clone()
        }
    }

    pub(crate) fn change_inventory(&self, settings: &Settings) -> Option<HostFacts> {
        if settings.model_storage != self.settings.model_storage
            || !matches!(&settings.execution, crate::ExecutionSettings::ManagedOmlx(mac) if mac == &self.managed)
        {
            return None;
        }
        let peers =
            plan_inventory(settings, &self.config_dir, self.probe_model(), self.review).ok()?;
        (!peers).then(|| (self.host)())
    }

    /// Only a currently saved pin can authorize more than one ordinary row.
    /// A pending change to another execution profile cannot raise the
    /// concurrency of the engine still running with its startup settings.
    pub(crate) fn rows_pin(&self) -> Option<Rows> {
        let saved = self.live_settings.as_ref()?.load_cached().ok()?;
        self.rows_for(&saved.settings)
    }

    /// Never wait for an activation that may itself be awaiting an engine
    /// transition. Hold only while checking and publishing the measurement.
    pub(crate) fn lock_plan_settings(&self) -> SettingsResult<crate::settings::SettingsActivation> {
        self.live_settings
            .as_ref()
            .ok_or(SettingsError::Missing)?
            .lock_activation()
    }

    /// Read the file directly for a probe tied to an exact save. An
    /// unreadable file cannot establish the absence of a fixed plan.
    pub(crate) fn matches_saved_plan(
        &self,
        stamp: &crate::SettingsStamp,
        rows: Option<Rows>,
    ) -> bool {
        let Some(saved) = self
            .live_settings
            .as_ref()
            .and_then(|store| store.load().ok())
        else {
            return false;
        };
        if saved.stamp != *stamp {
            return false;
        }
        match rows {
            Some(rows) => self.rows_for(&saved.settings) == Some(rows),
            None => {
                saved.settings.capacity.plan.is_none()
                    && self.managed.instances.is_none()
                    && matches!(&saved.settings.execution, crate::settings::ExecutionSettings::ManagedOmlx(mac) if mac == &self.managed)
            }
        }
    }

    fn rows_for(&self, settings: &Settings) -> Option<Rows> {
        if !matches!(&settings.execution, crate::settings::ExecutionSettings::ManagedOmlx(mac) if mac == &self.managed)
        {
            return None;
        }
        settings
            .capacity
            .plan
            .as_ref()?
            .validate_rows(&settings.execution)
            .ok()
    }

    /// Resolve the launch capacity and its applied record from one receipt
    /// and the same model inventory used to stage this generation.
    fn resolve_launch(
        &self,
        state: &Path,
        has_other_models: bool,
    ) -> (
        ContextCapacity,
        Option<AppliedCapacity>,
        Option<CheckedRows>,
    ) {
        let Some(target) = self.capacity_target() else {
            return (
                ContextCapacity::configured(u64::from(self.catalog.mac_profile.context_tokens)),
                None,
                None,
            );
        };
        let mut lookup = target.lookup(state);
        let rows = self
            .proposed_rows
            .unwrap_or_else(|| self.rows_pin())
            .and_then(|rows| rows.resolve(state, &lookup, has_other_models).ok());
        let capacity = if let Some(checked) = &rows {
            lookup = ReceiptLookup::Matched(checked.receipt.clone());
            ContextCapacity::resolve(checked.rows.window, target.model_limit, lookup.clone())
        } else {
            target.resolve_lookup(lookup.clone())
        };
        let applied = AppliedCapacity::new(
            &target.profile,
            &lookup,
            &capacity,
            capacity.instances,
            crate::now_ms(),
        );
        (capacity, Some(applied), rows)
    }

    /// Every other installed model the next launch serves, each with the
    /// capacity its own receipt under `state`, or the fallback without one,
    /// gives it now. A model left out although it was verified is named in
    /// the daemon's log.
    fn others(&self, state: &Path) -> Vec<OtherModel> {
        let (installed, skipped) = installed_others(
            &self.settings,
            &self.config_dir,
            self.catalog.id,
            self.review,
        );
        for line in skipped {
            eprintln!("quip: {line}");
        }
        if installed.is_empty() {
            return Vec::new();
        }
        let facts = (self.host)();
        installed
            .into_iter()
            .map(|installed| {
                let target = CapacityTarget::omlx_other(&self.managed, installed.entry.id, &facts);
                let (capacity, applied) = match target {
                    Some(target) => {
                        let lookup = target.lookup(state);
                        let capacity = target.resolve_lookup(lookup.clone());
                        let applied = AppliedModel::new(&target.profile, &lookup, &capacity, 1);
                        (capacity, Some(applied))
                    }
                    None => (
                        ContextCapacity::configured(u64::from(
                            installed.entry.mac_profile.context_tokens,
                        )),
                        None,
                    ),
                };
                let window =
                    self.managed
                        .staged_window(installed.entry, self.host_memory_bytes, &capacity);
                OtherModel {
                    installed,
                    capacity,
                    window,
                    applied,
                }
            })
            .collect()
    }

    /// Stage and start a generation with the capacity resolved now. Its
    /// configuration's `capacity` is that resolution. The generation serves
    /// every installed model: the configured one as its default, with the
    /// resolved instance count, and each other one with one instance at
    /// its own ceiling; with `only`, of the other models only those it
    /// names, as a generation served them before one with more models did
    /// not start. The engine keeps one of them loaded at a time.
    pub(crate) async fn start(
        &self,
        paths: &RuntimePaths,
        only: Option<&[String]>,
    ) -> RuntimeResult<(ExecutionConfig, OmlxEngine)> {
        self.start_profile(paths, only, false, true).await
    }

    pub(crate) fn full_window_available(&self, state: &Path) -> bool {
        self.ready_weights().is_ok()
            && self
                .capacity_target()
                .and_then(|target| target.full_window(state))
                .is_some()
    }

    pub(crate) async fn start_profile(
        &self,
        paths: &RuntimePaths,
        only: Option<&[String]>,
        full: bool,
        allow_dflash: bool,
    ) -> RuntimeResult<(ExecutionConfig, OmlxEngine)> {
        if paths.config != self.config_dir {
            return Err(RuntimeError::State(
                "managed oMLX preflight belongs to another config directory".into(),
            ));
        }
        let serving = Serving::acquire(&self.weights).map_err(engine_error)?;
        let weights = self.ready_weights()?;
        let root = paths.state.join("managed-omlx");
        owned_directory(&root).map_err(engine_error)?;
        // Production may have stopped for a probe that just ended.
        let process_lease = settled_engine_lease(&root).await.map_err(engine_error)?;
        let release = Release::configured(&self.managed.python);
        let cache = root.join(cache::name(self.catalog, release));
        owned_directory(&cache).map_err(engine_error)?;
        crate::capacity::host::mac::exclude_cache_from_backup(&cache);
        // Reuse the launch reading, including for aliases sharing this Mac.
        let (validated, hardware) = self
            .probe_target()
            .map(|(target, facts)| {
                let hardware = facts
                    .mac()
                    .filter(|mac| !mac.translated && facts.os == "macos" && facts.arch == "aarch64")
                    .and_then(|mac| mac.chip.as_deref())
                    .and_then(GenerationHardware::apple);
                (target.full_window(&paths.state), hardware)
            })
            .unwrap_or_default();
        let mut others = if full {
            Vec::new()
        } else {
            self.others(&paths.state)
        };
        if let Some(only) = only {
            others.retain(|other| only.iter().any(|id| id == other.id()));
        }
        let (capacity, launched, rows) = if full {
            (
                validated.clone().ok_or_else(|| {
                    engine_error("Run quip probe --full-context on this Mac before requesting 1M.")
                })?,
                None,
                None,
            )
        } else {
            self.resolve_launch(&paths.state, !others.is_empty())
        };
        let mut stores = std::collections::BTreeMap::from([(self.catalog.id, serving)]);
        for other in &others {
            let installed = &other.installed;
            let lease = Serving::acquire(&installed.weights).map_err(engine_error)?;
            // A remover may have won between discovery and taking the lease.
            ready_model_path_for(
                &self.config_dir,
                other.id(),
                &installed.weights,
                &installed.reviewed,
            )
            .map_err(engine_error)?;
            stores.insert(other.id(), lease);
        }
        let instances = NonZeroU32::new(capacity.instances).unwrap_or(NonZeroU32::MIN);
        let window = self
            .managed
            .staged_window(self.catalog, self.host_memory_bytes, &capacity);
        let context_tokens = u32::try_from(window).unwrap_or(u32::MAX);

        // Recent generation logs and configuration stay under state. Cache
        // data is kept by model revision and the single engine lease excludes
        // overlap.
        // A rollback must restore a known working generation. Dedicated
        // windows and checked row plans were measured without a drafter.
        let companion =
            if !full && allow_dflash && rows.is_none() && matches!(release, Release::Current) {
                std::iter::once(self.catalog)
                    .chain(others.iter().map(|other| other.installed.entry))
                    .filter(|entry| self.managed.dflash_enabled(entry.id))
                    .find_map(quip_models::catalog::mac_dflash)
                    .and_then(|pin| dflash::Companion::new(&root, pin))
            } else {
                None
            };
        let draft = companion.as_ref().and_then(dflash::Companion::ready);
        let mut attempts = 0;
        let mut use_companion = companion.is_some();
        let (mut engine, generation, draft_state) = loop {
            attempts += 1;
            let port = match self.managed.port {
                Some(port) => port,
                None => available_port().map_err(engine_error)?,
            };
            let config = OmlxConfig {
                model_id: self.managed.model.clone(),
                weights: weights.clone(),
                port,
                instances,
                context_tokens,
                idle_timeout_seconds: self.managed.idle_timeout_seconds,
                others: others.iter().map(OtherModel::staged).collect(),
            };
            let reviewed: Vec<ReviewedCode> = others
                .iter()
                .map(|other| other.installed.reviewed.clone())
                .collect();
            let generation = root.join(format!("generation-{}", CommandId::new()));
            let staged = config.stage_generation(
                &generation,
                (self.host_memory_bytes, self.os_reserve_percent()),
                Staging::Production {
                    cache: Some(&cache),
                    dflash: use_companion.then_some(DraftConfig {
                        weights: draft.as_deref(),
                        preferences: &self.managed.dflash,
                    }),
                },
                full || self.managed.qwen4_ple_ssd_offload,
                (&self.reviewed, &reviewed),
                rows.as_ref().map(|checked| checked.rows),
            );
            let prepared = match staged {
                Ok(prepared) => prepared,
                // Another model whose reviewed code changed since the scan
                // is left out, as the scan leaves it out.
                Err(error @ OmlxError::ReviewedCodeChanged { model })
                    if model != self.catalog.id =>
                {
                    eprintln!("quip: the engine does not serve {model}: {error}");
                    others.retain(|other| other.id() != model);
                    stores.remove(model);
                    continue;
                }
                Err(error) => return Err(engine_error(error)),
            };
            match prepared
                .launch_with_lease(
                    &self.managed.python,
                    Some(process_lease.try_clone()?),
                    &stores.values().collect::<Vec<_>>(),
                )
                .await
            {
                Ok(engine) => break (engine, generation, prepared.draft),
                Err(error) if prepared.draft.try_ordinary_launch(&error) => {
                    // launch_with_lease has reaped the failed child. Stage
                    // one ordinary generation under the same process lease.
                    use_companion = false;
                    eprintln!(
                        "quip: Muse startup failed with DFlash-2 ({error}). Retrying without it."
                    );
                }
                Err(OmlxError::AddressInUse) if self.managed.port.is_none() && attempts < 5 => {
                    // Nothing ran in it, so it holds no log worth keeping.
                    let _ = fs::remove_dir_all(&generation);
                }
                Err(error) => return Err(engine_error(error)),
            }
        };
        engine.stores = stores;
        // The healthy child holds the lease, so no other generation can
        // belong to a running server, and no probe can be running.
        generations::prune_previous(&root, &generation, PREVIOUS_GENERATIONS_KEPT, "oMLX");
        generations::remove_leftover_probes(&root, "oMLX");
        // The child retains the inherited lease independently of this function.
        drop(process_lease);
        let admission = engine.admission();
        let first = admission.try_acquire(0).map_err(engine_error)?;
        let mut execution =
            self.execution_serving(first.endpoint_config().map_err(engine_error)?, &others)?;
        execution.capacity = capacity;
        execution
            .staged_windows
            .insert(self.catalog.id.into(), window);
        execution.full_window = validated.is_some();
        execution.launched = launched.map(|applied| {
            applied.serving(
                others
                    .iter()
                    .filter_map(|other| other.applied.clone())
                    .collect(),
            )
        });
        // One slot per staged alias, and one model loaded at a time.
        let idle = NonZeroU32::new(self.managed.idle_timeout_seconds)
            .map(|seconds| Duration::from_secs(u64::from(seconds.get())));
        let mut inference = ManagedInference::bind_omlx(
            admission.clone(),
            execution.provider.clone(),
            idle,
            rows.as_ref()
                .map(|checked| (checked.rows, checked.hold, engine.pid())),
            None,
            hardware,
        )?;
        if draft_state == DraftState::Download {
            inference.dflash = companion.map(Arc::new);
        }
        execution.managed_inference = Some(inference);
        Ok((execution, engine))
    }

    /// Take the oMLX engine lease for capacity probe `run` and create the
    /// probe's directory under it. The production engine must have stopped,
    /// since it holds the lease while it runs.
    pub async fn begin_probe(
        &self,
        paths: &RuntimePaths,
        run: &str,
    ) -> RuntimeResult<ProbeGenerations> {
        if paths.config != self.config_dir {
            return Err(RuntimeError::State(
                "managed oMLX preflight belongs to another config directory".into(),
            ));
        }
        let root = paths.state.join("managed-omlx");
        owned_directory(&root).map_err(engine_error)?;
        // Production has just stopped for the probe.
        let lease = settled_engine_lease(&root).await.map_err(engine_error)?;
        ProbeGenerations::create(&root, lease, run).map_err(engine_error)
    }

    /// Stage and start one probe engine in `probe` with `instances` resident
    /// copies of the model at `context_tokens`, the copies production runs
    /// with that count, so a probe step measures their memory. The oracle
    /// sends to the first. oMLX's idle timeout is off, its SSD cache is on in
    /// a directory of the probe generation, it listens on an ephemeral port
    /// even when the settings pin one, and its key is its own. Nothing routes
    /// chats to it. The engine inherits the probe's engine lease and holds
    /// the probe's engine claim until it has stopped, so a second probe
    /// engine is refused while it runs. A count this Mac's memory does not
    /// allow is refused before anything is staged.
    pub async fn start_probe(
        &self,
        probe: &ProbeGenerations,
        instances: NonZeroU32,
        context_tokens: u32,
    ) -> RuntimeResult<OmlxEngine> {
        self.start_probe_with_offload(probe, instances, context_tokens, self.ple_ssd_offload())
            .await
    }

    /// [`Self::start_probe`] with PLE SSD offload on or off, as a probe
    /// measures the offload alternative the settings do not pin.
    pub async fn start_probe_with_offload(
        &self,
        probe: &ProbeGenerations,
        instances: NonZeroU32,
        context_tokens: u32,
        ple_ssd_offload: bool,
    ) -> RuntimeResult<OmlxEngine> {
        self.spawn_probe_generation(probe, instances, context_tokens, ple_ssd_offload, None)?
            .complete_start(super::STARTUP_TIMEOUT)
            .await
            .map_err(engine_error)
    }

    /// Transfer the child and both claims before the first readiness wait.
    pub(in crate::engine) fn spawn_probe_generation(
        &self,
        probe: &ProbeGenerations,
        instances: NonZeroU32,
        context_tokens: u32,
        ple_ssd_offload: bool,
        rows: Option<Rows>,
    ) -> RuntimeResult<OmlxEngine> {
        check_capacity(instances, self.host_memory_bytes, self.os_reserve_percent())
            .map_err(engine_error)?;
        // One engine at a time: the lease keeps production out, not an
        // earlier probe engine that has not stopped.
        let claim = probe.claim_engine().map_err(engine_error)?;
        let serving = Serving::acquire(&self.weights).map_err(engine_error)?;
        let weights = self.ready_weights()?;
        let mut attempts = 0;
        loop {
            attempts += 1;
            let config = OmlxConfig {
                model_id: self.managed.model.clone(),
                weights: weights.clone(),
                port: available_port().map_err(engine_error)?,
                instances,
                context_tokens,
                idle_timeout_seconds: 0,
                others: Vec::new(),
            };
            let generation = probe.next_generation();
            let prepared = config
                .stage_generation(
                    &generation,
                    (self.host_memory_bytes, self.os_reserve_percent()),
                    Staging::Probe,
                    ple_ssd_offload,
                    (&self.reviewed, &[]),
                    rows,
                )
                .map_err(engine_error)?;
            match prepared.spawn_with_lease(&self.managed.python, Some(probe.lease()?), &[&serving])
            {
                Ok(mut engine) => {
                    engine.stores.insert(self.catalog.id, serving);
                    engine.probe = Some(claim);
                    return Ok(engine);
                }
                Err(OmlxError::AddressInUse) if attempts < 5 => {
                    let _ = fs::remove_dir_all(&generation);
                }
                Err(error) => return Err(engine_error(error)),
            }
        }
    }

    /// The verified weights directory, once its reviewed code still hashes
    /// to its pins; a changed reviewed file gets the state that names its
    /// repair. Staging hashes the files again as it reads them.
    fn ready_weights(&self) -> RuntimeResult<PathBuf> {
        ready_model_path_for(
            &self.config_dir,
            self.catalog.id,
            &self.weights,
            &self.reviewed,
        )
        .map_err(engine_error)
    }

    /// The execution profile without a generation. Its compaction policy is
    /// the model's limit, the backend's maximum; each route carries the
    /// ceiling of the generation it reaches.
    pub(crate) fn execution(&self, endpoint: EndpointConfig) -> RuntimeResult<ExecutionConfig> {
        self.execution_serving(endpoint, &[])
    }

    /// The execution profile of a stopped engine at `endpoint`, as its next
    /// launch would serve it: every installed model, each with the capacity
    /// resolved from the receipts under `state` now.
    pub(crate) fn next_execution(
        &self,
        endpoint: EndpointConfig,
        state: &Path,
    ) -> RuntimeResult<ExecutionConfig> {
        self.preview_capacity(endpoint, state)
            .map(|(execution, _, _)| execution)
    }

    /// Keep the same inventory and measurement for both the preview and
    /// its validation. Nothing has launched, so leave execution.launched empty.
    pub(crate) fn preview_capacity(
        &self,
        endpoint: EndpointConfig,
        state: &Path,
    ) -> RuntimeResult<(ExecutionConfig, Option<AppliedCapacity>, Option<Rows>)> {
        let others = self.others(state);
        let mut execution = self.execution_serving(endpoint, &others)?;
        let (capacity, applied, checked) = self.resolve_launch(state, !others.is_empty());
        let window = self
            .managed
            .staged_window(self.catalog, self.host_memory_bytes, &capacity);
        execution
            .staged_windows
            .insert(self.catalog.id.into(), window);
        execution.capacity = capacity;
        Ok((execution, applied, checked.map(|checked| checked.rows)))
    }

    /// [`Self::execution`] for a generation that also serves `others`,
    /// listed after the configured model with their own capacity.
    fn execution_serving(
        &self,
        endpoint: EndpointConfig,
        others: &[OtherModel],
    ) -> RuntimeResult<ExecutionConfig> {
        let backend = BackendModels::omlx(self.catalog)
            .serving(others.iter().map(|other| (other.id().to_owned(), None)));
        let mut execution =
            ExecutionConfig::for_backend(endpoint, backend, self.exec_helper.clone())?;
        execution.max_active_runs = self.managed.max_active_runs;
        execution.staged_windows = others
            .iter()
            .map(|other| (other.id().to_owned(), other.window))
            .collect();
        execution.other_capacity = others
            .iter()
            .map(|other| (other.id().to_owned(), other.capacity.clone()))
            .collect();
        self.settings
            .apply_execution_preferences(&mut execution, self.managed.replay_thinking);
        Ok(execution)
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
impl ManagedOmlxPlan {
    /// The plan for `managed` on a Mac with `host_memory_bytes` of unified
    /// memory, whose weights are sparse files recorded as verified.
    pub(crate) fn fixture(
        managed: ManagedOmlxSettings,
        config_dir: &Path,
        host_memory_bytes: u64,
    ) -> Self {
        let settings = Settings {
            execution: crate::settings::ExecutionSettings::ManagedOmlx(managed.clone()),
            ..Settings::default()
        };
        let catalog = quip_models::catalog::catalog_entry(&managed.model).unwrap();
        let config_dir = config_dir.canonicalize().unwrap();
        let weights = settings
            .model_storage
            .destination(&config_dir, catalog.id)
            .unwrap();
        super::verified_model::sparse_verified_fixture(&config_dir, catalog.id, &weights);
        let reviewed = ReviewedCode::sparse_fixture(catalog).unwrap();
        Self {
            settings,
            live_settings: SettingsStore::open(&config_dir).ok(),
            proposed_rows: None,
            managed,
            catalog,
            reviewed,
            config_dir,
            exec_helper: "/fixture/quip-exec".into(),
            weights,
            host_memory_bytes,
            host: Arc::new(HostFacts::detect),
            review: |entry, weights| {
                if entry
                    .mac_remote_code
                    .iter()
                    .all(|path| weights.join(path).is_file())
                {
                    ReviewedCode::sparse_fixture(entry)
                } else {
                    Err(OmlxError::Invalid("the stand-in model is not installed"))
                }
            },
        }
    }

    /// Install `model` beside the configured one, as sparse files recorded
    /// as verified in its directory, trusting its stand-in code.
    pub(crate) fn with_installed(self, model: &str) -> Self {
        self.install(model);
        self
    }

    /// [`Self::with_installed`] for a plan an engine already runs.
    pub(crate) fn install(&self, model: &str) {
        let weights = self
            .settings
            .model_storage
            .destination(&self.config_dir, model)
            .unwrap();
        super::verified_model::sparse_verified_fixture(&self.config_dir, model, &weights);
    }

    /// Read the host facts with `host` instead of detecting them.
    pub(crate) fn with_host(mut self, host: ReadHostFacts) -> Self {
        self.host = host;
        self
    }

    /// Run tools with `exec_helper`, which a daemon checks exists.
    pub(crate) fn with_exec_helper(mut self, exec_helper: PathBuf) -> Self {
        self.exec_helper = exec_helper;
        self
    }
}

/// Maximum number of resident slots supported by the Mac profile's RAM budget.
pub fn maximum_instances() -> Result<u32, OmlxError> {
    Ok(maximum_instances_for_memory(host_memory()?))
}

/// This Mac's hard instance limit after the user's OS reserve.
pub fn maximum_instances_with_reserve(reserve: u8) -> Result<u32, OmlxError> {
    Ok(maximum_instances_for_reserve(host_memory()?, reserve))
}

/// This Mac's unified memory, from the host facts.
fn host_memory() -> Result<u64, OmlxError> {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return Err(OmlxError::UnsupportedPlatform);
    }
    crate::capacity::host::HostFacts::detect()
        .mac()
        .and_then(|mac| mac.memory_bytes)
        .filter(|bytes| *bytes > 0)
        .ok_or(OmlxError::Invalid(
            "could not determine Apple Silicon unified memory",
        ))
}

fn available_port() -> Result<NonZeroU16, OmlxError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    NonZeroU16::new(listener.local_addr()?.port()).ok_or(OmlxError::Invalid(
        "could not allocate an oMLX loopback port",
    ))
}

fn owned_directory(path: &Path) -> Result<(), OmlxError> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => File::open(path.parent().expect("private state parent"))?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(OmlxError::Invalid("oMLX state directory is not owner-only"));
    }
    Ok(())
}

/// [`engine_lease`], waiting for a holder that has stopped to let it go.
pub(in crate::engine) async fn settled_engine_lease(parent: &Path) -> Result<File, OmlxError> {
    generations::settled_lease(
        || engine_lease(parent),
        |error| matches!(error, OmlxError::PreviousEngineAlive),
    )
    .await
}

pub(in crate::engine) fn engine_lease(parent: &Path) -> Result<File, OmlxError> {
    let lock = File::from(
        rustix::fs::open(
            parent.join("engine.lock"),
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?,
    );
    let metadata = lock.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
        || metadata.len() != 0
    {
        return Err(OmlxError::Invalid(
            "oMLX process lease is not an owned empty file",
        ));
    }
    lock.try_lock_exclusive().map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            OmlxError::PreviousEngineAlive
        } else {
            error.into()
        }
    })?;
    File::open(parent)?.sync_all()?;
    Ok(lock)
}

pub(crate) fn engine_error(error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::State(format!("managed oMLX: {error}"))
}

struct SlotGate {
    hardware: Option<GenerationHardware>,
    admission: OmlxAdmission,
    slot: usize,
}

impl InferenceGate for SlotGate {
    fn hardware(&self) -> Option<GenerationHardware> {
        self.hardware
    }

    fn acquire(&self) -> std::result::Result<Box<dyn Send>, String> {
        self.admission
            .try_acquire(self.slot)
            .map(|lease| Box::new(lease) as Box<dyn Send>)
            .map_err(|_| {
                "managed oMLX admission is closed; inspect the daemon before resuming".into()
            })
    }
}

impl Unload for OmlxUnloader {
    fn unload<'a>(&'a self, model: &'a str) -> UnloadFuture<'a> {
        Box::pin(OmlxUnloader::unload(self, model))
    }
}

/// A route's gate: the slot's own, once the generation's residency admits
/// the route's model, which may first wait for another model to drain and
/// unload. The admission lasts as long as the slot's lease. A loaded model
/// that would not unload refuses the dispatch with the residency's state.
struct ResidencyGate {
    window: Option<u64>,
    exclusive: bool,
    gate: Arc<dyn InferenceGate>,
    residency: Arc<Residency>,
    model: String,
    session: SessionId,
    admission: Arc<Mutex<Option<Dispatch>>>,
    request: Mutex<(SessionId, bool, Option<crate::engine::pool::Position>)>,
    stores: Option<Arc<StoreGate>>,
}

struct Dispatch {
    admission: Admission,
    settling: Option<Arc<()>>,
    engine: Option<Box<dyn Send>>,
    row: Option<Row>,
}

struct AdmissionLease {
    dispatch: Arc<Mutex<Option<Dispatch>>>,
    _engine: Option<Box<dyn Send>>,
}

impl Drop for AdmissionLease {
    fn drop(&mut self) {
        let dispatch = self
            .dispatch
            .lock()
            .expect("residency admission mutex")
            .take();
        if let Some(mut dispatch) = dispatch
            && let Some(row) = dispatch.row.take()
        {
            row.release(dispatch);
        }
    }
}

impl InferenceGate for ResidencyGate {
    fn hardware(&self) -> Option<GenerationHardware> {
        self.gate.hardware()
    }

    fn acquire(&self) -> std::result::Result<Box<dyn Send>, String> {
        // A fixed rows launch has exactly one alias. Wait for a row
        // without holding an engine or residency lease. Single-sequence
        // routes retain their idle lease while queued as before.
        let engine = self
            .stores
            .is_none()
            .then(|| self.gate.acquire())
            .transpose()?;
        Ok(Box::new(AdmissionLease {
            dispatch: self.admission.clone(),
            _engine: engine,
        }))
    }

    fn pool(&self) -> Option<&dyn quip_agent::executor::PoolAdmission> {
        self.stores
            .as_ref()
            .map(|_| self as &dyn quip_agent::executor::PoolAdmission)
    }

    fn check_dispatch(
        &self,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            // A model switch must never wait behind a row assigned to
            // the next model. Fixed launches have just one alias.
            let admit = || {
                self.residency
                    .admit_window(&self.model, self.session, self.exclusive)
            };
            let early = if self.stores.as_ref().is_some_and(|s| s.variable()) {
                Some(admit().await?)
            } else {
                None
            };
            let (row, engine) = if let Some(gate) = &self.stores {
                let (root, alone, position) =
                    self.request.lock().expect("row request mutex").clone();
                let row = gate
                    .reserve(
                        root,
                        self.session,
                        alone,
                        position,
                        &self.model,
                        self.window,
                    )
                    .await?;
                (Some(row), Some(self.gate.acquire()?))
            } else {
                (None, None)
            };
            let admission = match early {
                Some(admission) => admission,
                None => admit().await?,
            };
            self.gate.check_dispatch().await?;
            let dispatch = Dispatch {
                settling: None,
                admission,
                engine,
                row,
            };
            let replaced = self
                .admission
                .lock()
                .expect("residency admission mutex")
                .replace(dispatch);
            drop(replaced);
            Ok(())
        })
    }

    fn capacity_error(&self, prompt_tokens: u64, error: &ModelError) {
        self.gate.capacity_error(prompt_tokens, error);
    }
}

struct Slot {
    fixed: Option<FixedPool>,
    model_id: String,
    provider: OpenAiProvider,
    permit: Arc<Semaphore>,
    stores: Option<Arc<StoreGate>>,
    gate: Arc<dyn InferenceGate>,
    assigned: Arc<AtomicUsize>,
}

/// A read-only view of ordinary requests routed to one model. Do not expose
/// session identities or count other models sharing the same engine.
#[derive(Debug, serde::Serialize)]
pub(crate) struct ChildLoad {
    /// On a checked Mac layout each request occupies one whole row,
    /// even when the chat chooses a smaller window.
    #[serde(skip)]
    pub fixed_row_window: Option<u64>,
    /// Independent workers can serve a smaller window than the default
    /// child grant. A larger request waits for a different layout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_copy_window_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_tokens: Option<u64>,
    /// A missing ledger permits a conservative scheduling estimate only.
    #[serde(skip)]
    pub limit_confirmed: bool,
    pub chats_at_once: u32,
    pub running: u64,
    pub waiting: u64,
}

impl ChildLoad {
    /// Preserve the pressure-adjusted request limit without subtracting
    /// current occupancy. The available agent count belongs to /agents.
    pub(crate) fn request_plan(&self) -> Option<quip_types::RequestPlan> {
        use quip_types::RequestPlan;
        let requests = self.chats_at_once;
        if !self.limit_confirmed || requests == 0 {
            return None;
        }
        match (
            self.pool_tokens,
            self.fixed_row_window,
            self.current_copy_window_tokens,
        ) {
            (Some(tokens), None, None) if tokens > 0 => {
                Some(RequestPlan::Shared { requests, tokens })
            }
            (None, Some(tokens), None) if tokens > 0 => {
                Some(RequestPlan::Fixed { requests, tokens })
            }
            (None, None, Some(tokens)) if tokens > 0 => {
                Some(RequestPlan::Copies { requests, tokens })
            }
            (None, None, None) => Some(RequestPlan::Limit { requests }),
            _ => None,
        }
    }
}

/// One generation's routes: a slot for each alias it serves, and the
/// residency that keeps one of its models loaded at a time.
#[derive(Clone)]
pub(crate) struct ManagedInference {
    pub(in crate::engine) dflash: Option<Arc<dflash::Companion>>,
    #[cfg(test)]
    pub(in crate::engine) workers: Option<Arc<crate::engine::llama::Group>>,
    slots: Arc<[Slot]>,
    residency: Arc<Residency>,
}

pub(crate) struct ManagedRoute {
    pub provider: OpenAiProvider,
    pub permit: Arc<Semaphore>,
    pub gate: Arc<dyn InferenceGate>,
    pub assignment: SlotAssignment,
}

pub(crate) struct SlotAssignment(Arc<AtomicUsize>);

#[cfg(test)]
impl ManagedRoute {
    pub(in crate::engine) fn worker(
        provider: OpenAiProvider,
        gate: Arc<dyn InferenceGate>,
    ) -> Self {
        // The group's ledger owns the reservation before this route is returned.
        Self {
            provider,
            gate,
            permit: Arc::new(Semaphore::new(0)),
            assignment: SlotAssignment(Arc::new(AtomicUsize::new(1))),
        }
    }
}

impl Drop for SlotAssignment {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl ManagedInference {
    #[cfg(test)]
    pub(in crate::engine) fn independent(group: Arc<crate::engine::llama::Group>) -> Self {
        Self {
            // There must never be a fallback listener on a group generation.
            slots: Arc::from([]),
            workers: Some(group),
            dflash: None,
            residency: Residency::new(Arc::new(NoUnload), None),
        }
    }

    /// The routes of an oMLX generation whose first alias `first` reaches.
    /// Each slot serves the catalog model its alias was staged for, with
    /// that model's output limit. With `idle`, the engine unloads a model
    /// idle that long by itself.
    #[cfg(test)]
    pub(crate) fn new(
        admission: OmlxAdmission,
        first: OpenAiProvider,
        idle: Option<Duration>,
        rows: Option<(Rows, Duration, u32)>,
    ) -> RuntimeResult<Self> {
        Self::with_layout(admission, first, idle, rows, None)
    }

    #[cfg(test)]
    fn with_layout(
        admission: OmlxAdmission,
        first: OpenAiProvider,
        idle: Option<Duration>,
        rows: Option<(Rows, Duration, u32)>,
        variable: Option<switching::VariablePlan>,
    ) -> RuntimeResult<Self> {
        Self::bind_omlx(admission, first, idle, rows, variable, None)
    }

    fn bind_omlx(
        admission: OmlxAdmission,
        first: OpenAiProvider,
        idle: Option<Duration>,
        rows: Option<(Rows, Duration, u32)>,
        variable: Option<switching::VariablePlan>,
        hardware: Option<GenerationHardware>,
    ) -> RuntimeResult<Self> {
        if admission.aliases().first() != Some(&first.profile().model) {
            return Err(engine_error(
                "the provider does not serve the staged Mac alias",
            ));
        }
        let (residency, stores) = StoreGate::bind(&admission, idle, rows, variable)?;
        let mut slots = Vec::with_capacity(admission.aliases().len());
        for (slot, (alias, model)) in admission
            .aliases()
            .iter()
            .zip(admission.models())
            .enumerate()
        {
            let provider = if slot == 0 {
                first.clone()
            } else {
                let lease = admission.try_acquire(slot).map_err(engine_error)?;
                let endpoint = lease.endpoint_config().map_err(engine_error)?;
                let mut profile = ProviderProfile::managed_omlx(alias);
                profile.max_output_tokens = catalog_entry(model)
                    .map_or(first.profile().max_output_tokens, |entry| {
                        entry.mac_profile.max_output_tokens
                    });
                OpenAiProvider::new(endpoint, profile, StreamLimits::default())
                    .map_err(engine_error)?
            };
            let provider = if provider.profile().qwen_reasoning {
                provider.with_omlx_thinking_budget()
            } else {
                provider
            };
            slots.push(Slot {
                fixed: None,
                model_id: model.clone(),
                provider,
                permit: Arc::new(Semaphore::new(
                    stores.as_ref().map_or(1, |gate| gate.limit(slot)),
                )),
                stores: stores.clone(),
                gate: Arc::new(SlotGate {
                    hardware,
                    admission: admission.clone(),
                    slot,
                }),
                assigned: Arc::new(AtomicUsize::new(0)),
            });
        }
        Ok(Self {
            #[cfg(test)]
            workers: None,
            dflash: None,
            slots: slots.into(),
            residency,
        })
    }

    /// The route of an engine that serves one model through `provider`,
    /// which Quip never unloads to load another. With `idle`, the engine
    /// unloads the model by itself once it has been idle that long.
    pub(crate) fn single(
        provider: OpenAiProvider,
        gate: Arc<dyn InferenceGate>,
        idle: Option<Duration>,
    ) -> Self {
        Self {
            #[cfg(test)]
            workers: None,
            dflash: None,
            slots: Arc::from([Slot {
                fixed: None,
                model_id: provider.profile().model.clone(),
                provider,
                permit: Arc::new(Semaphore::new(1)),
                stores: None,
                gate,
                assigned: Arc::new(AtomicUsize::new(0)),
            }]),
            residency: Residency::new(Arc::new(NoUnload), idle),
        }
    }

    /// An assigned route already owns a worker while its request is
    /// being prepared, including before it takes the backend permit.
    pub(in crate::engine) fn copies_full(&self, model: &str) -> bool {
        let mut count = 0;
        for slot in self.slots.iter().filter(|s| s.model_id == model) {
            // Fixed slots and variable rows have their own admission queue.
            if slot.fixed.is_some()
                || slot.stores.is_some()
                || slot.assigned.load(Ordering::Acquire) == 0
            {
                return false;
            }
            count += 1;
        }
        count > 1
    }

    /// A tokenizer query must never request a route, load a model, or
    /// substitute the provider of a different model instance.
    pub(crate) fn tokenizer(&self, model: &str, alias: &str) -> Option<OpenAiProvider> {
        if !self
            .residency
            .can_inspect(model, crate::prompt_inspection::COUNT_LIMIT)
        {
            return None;
        }
        self.slots
            .iter()
            .find(|slot| slot.model_id == model && slot.provider.profile().model == alias)
            .map(|slot| slot.provider.clone())
    }

    /// The model the engine has loaded, as far as Quip knows.
    pub(crate) fn resident(&self) -> Option<String> {
        self.residency.resident()
    }

    pub(crate) fn model_load(&self, model: &str) -> quip_types::ModelLoad {
        use quip_types::ModelLoad;
        let residency = self.residency.model_load(model);
        if residency == ModelLoad::Unloading {
            return residency;
        }
        // One worker may already be cold while another still serves the
        // model. Report the last copy's deadline, never the first one's.
        self.slots
            .iter()
            .filter(|slot| slot.model_id == model)
            .filter_map(|slot| slot.gate.model_load())
            .max_by_key(|state| match *state {
                ModelLoad::Active => (6, 0),
                ModelLoad::Loaded => (5, 0),
                ModelLoad::Loading => (4, 0),
                ModelLoad::Idle { remaining_ms } => (3, remaining_ms),
                ModelLoad::IdleExpired | ModelLoad::Checking => (2, 0),
                ModelLoad::Unloading => (1, 0),
                ModelLoad::Unloaded => (0, 0),
            })
            .unwrap_or(residency)
    }

    /// How long the engine keeps an idle model loaded, as the residency
    /// follows it.
    #[cfg(test)]
    pub(crate) fn idle(&self) -> Option<Duration> {
        self.residency.idle()
    }

    /// The routes of an engine with one slot for each of `slots`' models,
    /// whose provider and gate each slot uses. A multi-model launch
    /// supplies the router's unloader through `with_residency`.
    pub(crate) fn serving(slots: Vec<(&str, OpenAiProvider, Arc<dyn InferenceGate>)>) -> Self {
        Self {
            #[cfg(test)]
            workers: None,
            dflash: None,
            slots: slots
                .into_iter()
                .map(|(model, provider, gate)| Slot {
                    fixed: None,
                    model_id: model.to_owned(),
                    provider,
                    permit: Arc::new(Semaphore::new(1)),
                    stores: None,
                    gate,
                    assigned: Arc::new(AtomicUsize::new(0)),
                })
                .collect(),
            residency: Residency::new(Arc::new(NoUnload), None),
        }
    }

    /// These routes with a shared residency controller.
    pub(crate) fn with_residency(self, residency: Arc<Residency>) -> Self {
        Self { residency, ..self }
    }

    /// Bind only a staged multi-sequence worker to its own alias and
    /// gate. A mismatched inventory cannot fall back to an unbound route.
    pub(in crate::engine) fn with_fixed_pool(mut self, pool: FixedPool) -> RuntimeResult<Self> {
        let invalid =
            || RuntimeError::State("the staged llama.cpp worker does not match the route".into());
        let slots = Arc::get_mut(&mut self.slots).ok_or_else(invalid)?;
        let mut candidates = slots
            .iter_mut()
            .filter(|s| pool.matches(&s.model_id, &s.gate));
        let slot = candidates.next().ok_or_else(invalid)?;
        if candidates.next().is_some()
            || slot.stores.is_some()
            || slot.fixed.is_some()
            || slot.provider.profile().model != slot.model_id
            || slot.provider.profile().protocol != quip_models::ProviderProtocol::LlamaCpp
        {
            return Err(invalid());
        }
        slot.fixed = Some(pool);
        Ok(self)
    }

    fn fixed_pool(&self, model: &str) -> Option<&FixedPool> {
        self.slots
            .iter()
            .find(|slot| slot.model_id == model)?
            .fixed
            .as_ref()
    }

    pub(in crate::engine) fn observe_fixed(
        &self,
        wake: &Arc<tokio::sync::Notify>,
        retiring: &quip_tools::native::Cancellation,
    ) {
        for pool in self.slots.iter().filter_map(|slot| slot.fixed.as_ref()) {
            pool.observe(wake, retiring);
        }
    }

    pub(in crate::engine) fn close_fixed(&self) {
        #[cfg(test)]
        if let Some(group) = &self.workers {
            group.close();
        }
        for pool in self.slots.iter().filter_map(|slot| slot.fixed.as_ref()) {
            pool.close();
        }
    }

    pub(in crate::engine) fn retiring_fixed(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.fixed.as_ref().is_some_and(FixedPool::retiring))
    }

    /// All Mac aliases in this generation share the writer and ledger.
    pub(crate) fn observe_pool(
        &self,
        observer: impl Fn(crate::capacity::health::PoolEventKind) + Send + Sync + 'static,
    ) {
        if let Some(stores) = self.slots.first().and_then(|slot| slot.stores.as_ref()) {
            stores.observe(Box::new(observer));
        }
    }

    fn checked_pool(&self, model: &str) -> Option<&StoreGate> {
        self.slots
            .iter()
            .find(|slot| slot.model_id == model)?
            .stores
            .as_deref()
    }

    pub(crate) fn shared_window(&self, model: &str) -> Option<u64> {
        self.fixed_pool(model)?.shared_window()
    }

    pub(crate) fn pool_status(&self, model: &str) -> Option<quip_types::PoolStatus> {
        if let Some(pool) = self.fixed_pool(model) {
            return pool.status();
        }
        self.checked_pool(model)?.pool_status()
    }

    /// The original measurement remains the basis for the chat window
    /// when live admission temporarily restricts simultaneous requests.
    pub(crate) fn checked_rows(&self, model: &str) -> Option<Rows> {
        self.checked_pool(model)?.fixed_rows()
    }

    /// Only a checked pool can grant more than one sequence per instance.
    /// Other installed models never add slots.
    pub(crate) fn checked_sequences(&self, model: &str) -> Option<u32> {
        #[cfg(test)]
        if let Some(group) = &self.workers {
            return (group.model == model).then(|| group.checked_workers().max(1));
        }
        if let Some(pool) = self.fixed_pool(model) {
            return Some(pool.sequences());
        }
        Some(self.checked_pool(model)?.live_sequences(model).unwrap_or(1))
    }

    pub(crate) fn has_orphaned_rows(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.stores.as_ref().is_some_and(|gate| gate.has_orphans()))
    }

    #[cfg(test)]
    pub(in crate::engine) fn row_writer(&self) -> Arc<Semaphore> {
        self.slots[0]
            .stores
            .as_ref()
            .expect("fixed rows")
            .writer
            .clone()
    }

    pub(crate) fn child_load(&self, model: &str) -> Option<ChildLoad> {
        Some(self.child_load_priced(model, None)?.0)
    }

    pub(in crate::engine) fn child_load_priced(
        &self,
        model: &str,
        child: Option<(SessionId, u64)>,
    ) -> Option<(ChildLoad, Option<u16>)> {
        use crate::engine::pool::{Request, SlotSnapshot};

        let mut matching = self.slots.iter().filter(|slot| slot.model_id == model);
        let first = matching.next()?;
        let other_assigned = || {
            self.slots
                .iter()
                .any(|slot| slot.model_id != model && slot.assigned.load(Ordering::Acquire) != 0)
        };
        if let Some(gate) = first.stores.as_ref().filter(|gate| gate.variable()) {
            // A variable plan binds one slot per unique model. The ledger
            // prices its actual copy, including the secondary aliases.
            let assigned = first.assigned.load(Ordering::Acquire) as u64;
            let child = child.filter(|_| !other_assigned() && self.residency.can_start(model));
            return gate.variable_child_load(model, assigned, child);
        }
        let count = 1 + matching.count();
        let fixed_row_window = self.checked_rows(model).map(|rows| rows.window);
        // Checked fixed layouts have one copy. A smaller Mac grant still
        // occupies the full row. A query never enters the scheduling queue.
        let mut snapshot = SlotSnapshot {
            child: child.and_then(|(session, tokens)| {
                let tokens = match fixed_row_window {
                    Some(window) if tokens <= window => window,
                    Some(_) => return None,
                    None => tokens,
                };
                Some(Request {
                    root: session,
                    session,
                    tokens,
                    copy: 0,
                    exclusive: false,
                })
            }),
            ..Default::default()
        };
        let (running, waiting) = self.count_activity(false, Some(&mut snapshot), Some(model));
        // A closed ledger or a worker that exited before route revocation
        // no longer publishes a pool. Its checked layout is historical.
        if fixed_row_window.is_some() && snapshot.pool.is_none() {
            return None;
        }
        // Charge, pressure limit and shared budget must refer to the
        // same binding, even if the router unloads between observations.
        let limit = match snapshot.pool {
            Some(_) if fixed_row_window.is_some() && snapshot.orphaned => None,
            Some(pool) => Some(pool.limit as u32),
            None if self.fixed_pool(model).is_some() => None,
            None => Some(self.checked_sequences(model).unwrap_or(count as u32)),
        };
        let chats_at_once = limit.unwrap_or(1);
        let parallel = if child.is_none() || waiting > 0 || other_assigned() {
            None
        } else if snapshot.pool.is_some() {
            snapshot.parallel_now.map(|n| n.min(chats_at_once as u16))
        } else if self.fixed_pool(model).is_none() && self.checked_pool(model).is_none() {
            // Independent workers have one permit each. A missing ledger
            // on a pooled route never becomes an independent free slot.
            u16::try_from(u64::from(chats_at_once).saturating_sub(running)).ok()
        } else {
            None
        };
        Some((
            ChildLoad {
                fixed_row_window,
                current_copy_window_tokens: None,
                pool_tokens: snapshot.pool.and_then(|pool| pool.shared_tokens),
                limit_confirmed: limit.is_some(),
                chats_at_once,
                running,
                waiting,
            },
            parallel,
        ))
    }

    pub(in crate::engine) fn snapshot(
        &self,
        slots: &mut crate::engine::pool::SlotSnapshot,
    ) -> (u64, u64) {
        self.count_activity(false, Some(slots), None)
    }

    pub(crate) fn activity(&self) -> (u64, u64) {
        self.count_activity(false, None, None)
    }

    // A drain may release its waiters on an orphan. A graceful stop must
    // protect the whole interval, including the handoff to the writer.
    pub(crate) fn stop_would_interrupt(&self) -> bool {
        self.count_activity(true, None, None) != (0, 0)
    }

    fn count_activity(
        &self,
        include_orphans: bool,
        mut slots: Option<&mut crate::engine::pool::SlotSnapshot>,
        model: Option<&str>,
    ) -> (u64, u64) {
        #[cfg(test)]
        if let Some(group) = &self.workers {
            // The controller already counts requests waiting for a route.
            let (active, _) = group.activity(slots);
            return (active, 0);
        }
        if let Some(gate) = self.slots.first().and_then(|slot| slot.stores.as_ref())
            && gate.variable()
        {
            // Per-model queries use variable_child_load above.
            debug_assert!(model.is_none());
            let assigned = self
                .slots
                .iter()
                .map(|slot| slot.assigned.load(Ordering::Relaxed) as u64)
                .sum::<u64>();
            let (active, serving) = gate.activity(include_orphans, slots);
            return (active, assigned.saturating_sub(serving));
        }
        self.slots
            .iter()
            .filter(|slot| model.is_none_or(|id| id == slot.model_id))
            .fold((0, 0), |(active, queued), slot| {
                let assigned = slot.assigned.load(Ordering::Relaxed) as u64;
                let (active_here, serving) = match (&slot.stores, &slot.fixed) {
                    (Some(gate), _) => gate.activity(include_orphans, slots.as_deref_mut()),
                    (_, Some(pool)) => pool.activity(slots.as_deref_mut()),
                    (None, None) => {
                        let active = 1 - slot.permit.available_permits() as u64;
                        (active, active)
                    }
                };
                (
                    active + active_here,
                    queued + assigned.saturating_sub(serving),
                )
            })
    }

    #[cfg(test)]
    pub(crate) fn route_model(&self, session: SessionId, model_id: &str) -> Option<ManagedRoute> {
        self.route_window(session, model_id, false)
    }

    #[cfg(test)]
    pub(crate) fn route_window(
        &self,
        session: SessionId,
        model_id: &str,
        exclusive: bool,
    ) -> Option<ManagedRoute> {
        self.route_context(session, model_id, exclusive, None)
    }

    pub(crate) fn route_context(
        &self,
        session: SessionId,
        model_id: &str,
        exclusive: bool,
        requested: Option<u64>,
    ) -> Option<ManagedRoute> {
        if self.slots.is_empty() {
            return None;
        }
        // Stable preference preserves the common single-chat prefix cache. When
        // it is occupied, distribute otherwise concurrent runs across slots.
        let start = (session.0.as_u128() % self.slots.len() as u128) as usize;
        let slot = self.slots[start..]
            .iter()
            .chain(self.slots[..start].iter())
            .filter(|slot| slot.model_id == model_id)
            .min_by_key(|slot| slot.assigned.load(Ordering::Relaxed))?;
        if exclusive && (slot.stores.is_some() || slot.fixed.is_some()) {
            // A dedicated 1M worker must have its own generation.
            return None;
        }
        slot.assigned.fetch_add(1, Ordering::Relaxed);
        let mut provider = slot
            .provider
            .clone()
            .with_prompt_progress()
            .with_managed_reasoning();
        if let Some(pool) = &slot.fixed {
            let (provider, gate) = pool.route(
                provider,
                self.residency.clone(),
                session,
                slot.model_id.clone(),
                requested,
            );
            return Some(ManagedRoute {
                provider,
                permit: slot.permit.clone(),
                gate,
                assignment: SlotAssignment(slot.assigned.clone()),
            });
        }
        let gate = Arc::new(ResidencyGate {
            window: requested,
            exclusive,
            gate: slot.gate.clone(),
            residency: self.residency.clone(),
            model: model_id.to_owned(),
            session,
            admission: Arc::default(),
            request: Mutex::new((session, false, None)),
            stores: slot.stores.clone(),
        });
        if slot.stores.is_some() {
            let dispatch = gate.clone();
            provider = provider.with_omlx_store_dispatch(move |store| dispatch.send_row(store));
        }
        Some(ManagedRoute {
            provider,
            permit: slot.permit.clone(),
            gate,
            assignment: SlotAssignment(slot.assigned.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::omlx::{AdmissionState, config::LaunchLimits};
    use std::{net::SocketAddrV4, sync::atomic::AtomicBool};

    #[test]
    #[ignore = "daemon subprocess for the engine lease test"]
    fn crash_with_engine() {
        if std::env::var_os("QUIP_TEST_CRASH_DAEMON").is_some() {
            crate::engine::generations::survivor::crash(engine_lease(Path::new(".")).unwrap());
        }
    }

    #[tokio::test]
    async fn an_engine_surviving_daemon_death_holds_the_lease_and_is_never_signaled() {
        crate::engine::generations::survivor::check(
            "engine::omlx::managed::tests::crash_with_engine",
            engine_lease,
            |error| matches!(error, OmlxError::PreviousEngineAlive),
        )
        .await;
    }

    #[test]
    fn routing_keeps_the_same_idle_alias_and_distributes_concurrent_roots() {
        let admission = OmlxAdmission(Arc::new(AdmissionState {
            release: Release::Current,
            open: AtomicBool::new(true),
            transition: Arc::new(tokio::sync::RwLock::new(())),
            pid: 1,
            limits: LaunchLimits {
                scheduler: 1,
                budget: 96 << 30,
                windows: vec![65_536; 2],
            },
            address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8901),
            api_key: "synthetic-managed-key".into(),
            aliases: vec!["local-qwen4".into(), "local-qwen4-2".into()],
            models: vec!["qwen4-abliterated".into(); 2],
            directories: vec![
                "qwen4-abliterated-instance-1".into(),
                "qwen4-abliterated-instance-2".into(),
            ],
        }));
        let first = admission.try_acquire(0).unwrap();
        let provider = OpenAiProvider::new(
            first.endpoint_config().unwrap(),
            ProviderProfile::qwen_omlx(first.alias()),
            StreamLimits::default(),
        )
        .unwrap();
        drop(first);
        let routes = ManagedInference::new(admission, provider, None, None).unwrap();
        assert_eq!(routes.checked_sequences("qwen4-abliterated"), None);
        let session = "00000000-0000-0000-0000-000000000008".parse().unwrap();
        let one = routes.route_model(session, "qwen4-abliterated").unwrap();
        let two = routes.route_model(session, "qwen4-abliterated").unwrap();
        assert_eq!(one.provider.profile().model, "local-qwen4");
        assert_eq!(two.provider.profile().model, "local-qwen4-2");
        assert!(one.provider.profile().omlx_thinking_budget);
        assert!(two.provider.profile().omlx_thinking_budget);
        assert!(two.provider.supports_token_counting());
        assert!(one.provider.supports_prompt_progress());
        assert!(two.provider.supports_prompt_progress());
        assert_eq!(one.permit.available_permits(), 1);
        assert_eq!(two.permit.available_permits(), 1);
        drop((one, two));
        assert_eq!(
            routes
                .route_model(session, "qwen4-abliterated")
                .unwrap()
                .provider
                .profile()
                .model,
            "local-qwen4"
        );
    }

    #[test]
    fn five_chats_share_four_mac_instances_and_reuse_the_first_free_one() {
        let (mut admission, provider) = row_fixture();
        let state = Arc::get_mut(&mut admission.0).unwrap();
        state.limits.scheduler = 1;
        for index in 2..=4 {
            state.aliases.push(format!("local-qwen4-{index}"));
            state.limits.windows.push(65_536);
            state.models.push("qwen4-abliterated".to_string());
            state
                .directories
                .push(format!("qwen4-abliterated-instance-{index}"));
        }
        let routes = ManagedInference::new(admission, provider, None, None).unwrap();
        let assign = || {
            routes
                .route_model(SessionId::new(), "qwen4-abliterated")
                .unwrap()
        };
        let mut live: Vec<_> = (0..5).map(|_| assign()).collect();
        let loads = || {
            let mut counts: Vec<_> = routes
                .slots
                .iter()
                .map(|s| s.assigned.load(Ordering::Relaxed))
                .collect();
            counts.sort_unstable();
            counts
        };
        assert_eq!(loads(), [1, 1, 1, 2]);
        assert!(routes.copies_full("qwen4-abliterated"));
        let release = live
            .iter()
            .position(|route| route.assignment.0.load(Ordering::Relaxed) == 1)
            .unwrap();
        let alias = live.swap_remove(release).provider.profile().model.clone();
        assert!(!routes.copies_full("qwen4-abliterated"));
        let replacement = assign();
        assert_eq!(replacement.provider.profile().model, alias);
        assert_eq!(loads(), [1, 1, 1, 2]);
        drop((live, replacement));
        assert_eq!(loads(), [0; 4]);
    }

    #[test]
    fn mixed_omlx_generation_routes_each_alias_with_its_own_capabilities() {
        use quip_models::catalog::DEFAULT_MODEL_ID;
        let (mut admission, provider) = row_fixture();
        let state = Arc::get_mut(&mut admission.0).unwrap();
        state.limits.scheduler = 1;
        let peers = || {
            MODEL_CATALOG
                .iter()
                .filter(|entry| entry.family != QWEN4_FAMILY)
        };
        for entry in peers() {
            state.limits.windows.push(65_536);
            state.aliases.push(format!("local-{}", entry.id));
            state.models.push(entry.id.into());
            state.directories.push(format!("{}-instance-1", entry.id));
        }
        let routes = ManagedInference::new(admission, provider, None, None).unwrap();
        for entry in peers() {
            let route = routes.route_model(SessionId::new(), entry.id).unwrap();
            let profile = route.provider.profile();
            assert_eq!(profile.model, entry.mac_profile.model_alias);
            assert!(profile.supports_tools && profile.supports_reasoning());
            assert_eq!(
                profile.supports_images,
                entry.mac_profile.capabilities.supports_images
            );
            assert!(!profile.omlx_thinking_budget);
            assert!(!route.provider.manages_qwen_reasoning());
        }
        let qwen = routes
            .route_model(SessionId::new(), DEFAULT_MODEL_ID)
            .unwrap();
        assert!(qwen.provider.profile().supports_images);
        assert!(qwen.provider.profile().omlx_thinking_budget);
        assert!(qwen.provider.manages_qwen_reasoning());
    }

    pub(super) fn row_fixture() -> (OmlxAdmission, OpenAiProvider) {
        row_fixture_at(8901)
    }

    pub(super) fn row_fixture_at(port: u16) -> (OmlxAdmission, OpenAiProvider) {
        let admission = OmlxAdmission(Arc::new(AdmissionState {
            release: Release::Current,
            open: AtomicBool::new(true),
            transition: Arc::new(tokio::sync::RwLock::new(())),
            pid: 1,
            limits: LaunchLimits {
                scheduler: 2,
                budget: 96 << 30,
                windows: vec![65_536],
            },
            address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
            api_key: "synthetic-managed-key".into(),
            aliases: vec!["local-qwen4".into()],
            models: vec!["qwen4-abliterated".into()],
            directories: vec!["qwen4-abliterated-instance-1".into()],
        }));
        let first = admission.try_acquire(0).unwrap();
        let provider = OpenAiProvider::new(
            first.endpoint_config().unwrap(),
            ProviderProfile::qwen_omlx(first.alias()),
            StreamLimits::default(),
        )
        .unwrap();
        drop(first);
        (admission, provider)
    }

    impl ManagedInference {
        pub(crate) fn checked_row_fixture(rows: Rows) -> Self {
            let (mut admission, provider) = row_fixture();
            let state = Arc::get_mut(&mut admission.0).unwrap();
            state.limits.scheduler = rows.count.into();
            state.limits.windows[0] = rows.window as u32;
            Self::new(admission, provider, None, Some((rows, Duration::ZERO, 1))).unwrap()
        }
    }

    #[tokio::test]
    async fn closing_mac_admission_hides_the_pool_before_routes_are_revoked() {
        let (admission, provider) = row_fixture();
        let rows = Rows::new(2, 65_536).unwrap();
        let routes = ManagedInference::new(
            admission.clone(),
            provider,
            None,
            Some((rows, Duration::ZERO, 1)),
        )
        .unwrap();
        let route = routes
            .route_model(SessionId::new(), "qwen4-abliterated")
            .unwrap();
        let _engine = route.gate.acquire().unwrap();
        let _slot = route.permit.clone().try_acquire_owned().unwrap();
        route.gate.check_dispatch().await.unwrap();

        let mut live = Default::default();
        assert_eq!(routes.snapshot(&mut live), (1, 0));
        assert_eq!(live.pool.unwrap().occupied, 1);
        assert_eq!(routes.checked_sequences("qwen4-abliterated"), Some(2));
        admission.0.open.store(false, Ordering::Release);
        let mut stopped = Default::default();
        assert_eq!(routes.snapshot(&mut stopped), (1, 0));
        assert!(stopped.pool.is_none());
        assert!(routes.child_load("qwen4-abliterated").is_none());
        assert!(routes.pool_status("qwen4-abliterated").is_none());
        assert_eq!(routes.checked_sequences("qwen4-abliterated"), Some(1));
    }

    #[tokio::test]
    async fn a_burst_keeps_storage_and_residency_while_single_requests_release_at_once() {
        for rows in [
            None,
            Some((Rows::new(4, 65_536).unwrap(), Duration::from_millis(100), 1)),
        ] {
            let (mut admission, provider) = row_fixture();
            Arc::get_mut(&mut admission.0).unwrap().limits.scheduler =
                rows.map_or(1, |(rows, _, _)| rows.count.into());
            let routes =
                ManagedInference::new(admission.clone(), provider.clone(), None, rows).unwrap();
            let route = || {
                routes
                    .route_model(SessionId::new(), "qwen4-abliterated")
                    .unwrap()
            };
            let n = rows.map_or(1, |(rows, _, _)| rows.count);
            let mut live = Vec::new();
            for _ in 0..n {
                let next = route();
                let engine = next.gate.acquire().unwrap();
                let slot = next.permit.clone().try_acquire_owned().unwrap();
                next.gate.check_dispatch().await.unwrap();
                if let Some(pool) = next.gate.pool() {
                    pool.begin(32_768, 8_192).unwrap();
                    pool.dispatched().unwrap();
                    pool.end(None);
                }
                live.push((next, slot, engine));
            }
            let waiting = route();
            assert!(waiting.permit.clone().try_acquire_owned().is_err());
            assert_eq!(routes.activity(), (n.into(), 1));
            drop(live);
            let slot = waiting.permit.clone().try_acquire_owned().unwrap();
            let lease = waiting.gate.acquire().unwrap();
            let mut dispatch = waiting.gate.check_dispatch();
            if rows.is_some() {
                assert_eq!(routes.activity(), (n.into(), 1));
                assert!(
                    tokio::time::timeout(Duration::from_millis(5), &mut dispatch)
                        .await
                        .is_err()
                );
            }
            tokio::time::timeout(Duration::from_secs(2), dispatch)
                .await
                .unwrap()
                .unwrap();
            if let Some(pool) = waiting.gate.pool() {
                pool.begin(32_768, 8_192).unwrap();
                pool.dispatched().unwrap();
                pool.end(None);
            }
            drop((slot, lease, waiting));
            if rows.is_some() {
                assert!(admission.0.transition.try_write().is_err());
                tokio::time::timeout(Duration::from_secs(2), async {
                    while routes.activity() != (0, 0) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
            }
            assert_eq!(routes.activity(), (0, 0));
            assert!(admission.0.transition.try_write().is_ok());
        }
    }

    #[tokio::test]
    async fn only_overlapping_memory_refusals_on_checked_rows_are_retried_alone() {
        use quip_models::ErrorKind;
        use quip_types::TransientCause;
        let (admission, provider) = row_fixture();
        let config = (Rows::new(2, 65_536).unwrap(), Duration::from_millis(1), 1);
        let routes =
            ManagedInference::new(admission.clone(), provider, None, Some(config)).unwrap();
        let session = SessionId::new();
        let model = "qwen4-abliterated";
        assert!(routes.route_window(session, model, true).is_none());
        let a = routes.route_model(session, model).unwrap();
        let b = routes.route_model(SessionId::new(), model).unwrap();
        let lease_a = a.gate.acquire().unwrap();
        let lease_b = b.gate.acquire().unwrap();
        assert!(
            admission.0.transition.try_write().is_ok(),
            "no lease while waiting"
        );
        a.gate.check_dispatch().await.unwrap();
        b.gate.check_dispatch().await.unwrap();
        let first = a.gate.pool().unwrap();
        let second = b.gate.pool().unwrap();
        assert_eq!(
            first.begin(61_440, 8_192).unwrap_err().kind,
            ErrorKind::ContextOverflow
        );
        let mut memory = ModelError {
            status: Some(507),
            ..ModelError::transient(
                ErrorKind::MemoryAdmission,
                "The model was asked to unload under memory pressure.",
                TransientCause::Memory,
            )
        };
        first.begin_count();
        first.end_count(Some(&mut memory));
        assert_eq!(memory.kind, ErrorKind::MemoryAdmission);
        second.begin_count();
        first.begin(61_440, 4_096).unwrap();
        first.dispatched().unwrap();
        first.end(Some(&mut memory));
        assert_eq!(
            memory.kind,
            ErrorKind::MemoryAdmission,
            "a count alone cannot cause overlap"
        );
        let mut refused_count = memory.clone();
        second.end_count(Some(&mut refused_count));
        assert_eq!(refused_count.kind, ErrorKind::PoolPressure);
        first.settle(1_024, 8_192).unwrap().await.unwrap();
        first.begin(1_024, 8_192).unwrap();
        first.dispatched().unwrap();
        second.begin(32_768, 8_192).unwrap();
        second.dispatched().unwrap();
        second.end(None);
        first.end(Some(&mut memory));
        assert_eq!(memory.kind, ErrorKind::PoolPressure);
        assert_eq!(memory.transient, Some(TransientCause::Memory));

        let waiting = routes.route_model(session, model).unwrap();
        let retry = waiting.gate.pool().unwrap();
        retry.prepare(session, true);
        let lease = waiting.gate.acquire().unwrap();
        let mut dispatch = waiting.gate.check_dispatch();
        drop((lease_a, a));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut dispatch)
                .await
                .is_err(),
            "exclusive work waits behind the other active row"
        );
        drop((lease_b, b));
        tokio::time::timeout(Duration::from_secs(5), dispatch)
            .await
            .unwrap()
            .unwrap();
        retry.begin_count();
        drop((lease, waiting));
        // Cancelling a count never dispatched a stream for the final row.
        assert!(admission.0.transition.try_write().is_ok());
        assert_eq!(routes.activity(), (0, 0));
    }

    #[tokio::test]
    async fn a_sibling_that_drained_while_waiting_for_a_store_does_not_explain_a_refusal() {
        use quip_models::ErrorKind;

        let (admission, provider) = row_fixture();
        let rows = (Rows::new(2, 65_536).unwrap(), Duration::from_millis(1), 1);
        let routes = ManagedInference::new(admission, provider, None, Some(rows)).unwrap();
        let route = || {
            routes
                .route_model(SessionId::new(), "qwen4-abliterated")
                .unwrap()
        };
        let a = route();
        let b = route();
        let lease_a = a.gate.acquire().unwrap();
        let lease_b = b.gate.acquire().unwrap();
        a.gate.check_dispatch().await.unwrap();
        b.gate.check_dispatch().await.unwrap();
        let first = a.gate.pool().unwrap();
        let sibling = b.gate.pool().unwrap();
        first.begin(1_024, 4_096).unwrap();
        first.dispatched().unwrap();
        first.end(None);
        sibling.begin(1_024, 4_096).unwrap();
        sibling.dispatched().unwrap();
        // The second chunk waits for its predecessor's cache write.
        let mut waiting = first.settle(1_024, 4_096).unwrap();
        let writer = routes.row_writer();
        let guard = writer.acquire().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(5), &mut waiting)
                .await
                .is_err()
        );
        drop(guard);
        sibling.end(None);
        drop((lease_b, b));
        waiting.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while routes.activity() != (1, 0) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        first.begin(1_024, 4_096).unwrap();
        first.dispatched().unwrap();
        let mut error = ModelError::new(ErrorKind::MemoryAdmission, "model does not fit");
        first.end(Some(&mut error));
        assert_eq!(error.kind, ErrorKind::MemoryAdmission);
        drop((lease_a, a));
    }

    #[tokio::test]
    async fn dropping_a_queued_exclusive_row_clears_its_barrier() {
        let (admission, provider) = row_fixture();
        let config = (Rows::new(2, 65_536).unwrap(), Duration::from_millis(1), 1);
        let routes =
            ManagedInference::new(admission.clone(), provider, None, Some(config)).unwrap();
        let route = || {
            routes
                .route_model(SessionId::new(), "qwen4-abliterated")
                .unwrap()
        };
        let first = route();
        let lease = first.gate.acquire().unwrap();
        first.gate.check_dispatch().await.unwrap();
        let waiting = route();
        let waiter = waiting.gate.acquire().unwrap();
        waiting.gate.pool().unwrap().prepare(SessionId::new(), true);
        assert!(
            tokio::time::timeout(Duration::from_millis(5), waiting.gate.check_dispatch())
                .await
                .is_err()
        );
        drop((waiting, waiter));
        let next = route();
        let other = next.gate.acquire().unwrap();
        tokio::time::timeout(Duration::from_secs(2), next.gate.check_dispatch())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(routes.activity(), (2, 0));
        drop((first, next, lease, other));
        assert_eq!(routes.activity(), (0, 0));
        assert!(admission.0.transition.try_write().is_ok());
    }

    #[tokio::test]
    async fn the_mac_row_oracle_requires_the_live_claim_and_exact_launch() {
        let root = tempfile::tempdir().unwrap();
        let lease = engine_lease(root.path()).unwrap();
        let probe = ProbeGenerations::create(root.path(), lease, "row-oracle").unwrap();
        fs::write(probe.directory().join("fixed-rows"), []).unwrap();
        let mut engine = crate::engine::omlx::tests::start_mock(probe.directory())
            .await
            .unwrap();
        let rows = Rows::new(2, 65_536).unwrap();
        let model = "qwen4-abliterated";
        assert!(engine.row_oracle(model, rows).is_none());
        engine.probe = Some(probe.claim_engine().unwrap());
        assert!(engine.row_oracle(model, rows).is_some());
        // These models share their first alias.
        let other = "qwen4-standard";
        assert_eq!(
            catalog_entry(other).unwrap().mac_profile.model_alias,
            engine.admission().aliases()[0]
        );
        assert!(engine.row_oracle(other, rows).is_none());
        for wrong in [Rows::new(4, 65_536).unwrap(), Rows::new(2, 32_768).unwrap()] {
            assert!(engine.row_oracle(model, wrong).is_none());
        }
        assert!(probe.claim_engine().is_err());
        engine.stop(false).await.unwrap();
        assert!(engine.row_oracle(model, rows).is_none());
        assert!(probe.claim_engine().is_ok());
        probe.finish().unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_mac_stream_keeps_the_engine_and_row_until_the_backend_is_idle() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("fixed-rows"), []).unwrap();
        let mut engine = crate::engine::omlx::tests::start_mock(root.path())
            .await
            .unwrap();
        let admission = engine.admission();
        let first = admission.try_acquire(0).unwrap();
        let provider = OpenAiProvider::new(
            first.endpoint_config().unwrap(),
            ProviderProfile::qwen_omlx(first.alias()),
            StreamLimits::default(),
        )
        .unwrap();
        drop(first);
        let config = (
            Rows::new(2, 65_536).unwrap(),
            Duration::from_millis(1),
            engine.pid(),
        );
        let routes =
            ManagedInference::new(admission.clone(), provider, None, Some(config)).unwrap();
        let route = routes
            .route_model(SessionId::new(), "qwen4-abliterated")
            .unwrap();
        let lease = route.gate.acquire().unwrap();
        route.gate.check_dispatch().await.unwrap();
        route.gate.pool().unwrap().begin(1_024, 4_096).unwrap();
        route.gate.pool().unwrap().dispatched().unwrap();
        let mode = root.path().join("fixture-mode");
        fs::write(&mode, "active").unwrap();
        drop((route, lease));
        tokio::time::timeout(Duration::from_secs(8), async {
            while !root.path().join("observed-active").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(routes.activity(), (1, 0));
        assert!(admission.0.transition.try_write().is_err());
        fs::write(&mode, "idle").unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while routes.activity() != (0, 0) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(admission.0.transition.try_write().is_ok());
        engine.stop(false).await.unwrap();
    }

    #[test]
    fn mac_instance_budget_matches_the_preserved_profile() {
        assert_eq!(maximum_instances_for_memory(95 << 30), 0);
        assert_eq!(maximum_instances_for_memory(96 << 30), 1);
        assert_eq!(maximum_instances_for_memory(128 << 30), 1);
        assert_eq!(maximum_instances_for_memory(256 << 30), 3);
    }

    /// A probe engine starts in the probe's directory under the production
    /// lease, on its own port and key with no idle unload and its own SSD
    /// cache, and the probe's directory goes when the probe ends.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test]
    async fn a_probe_engine_runs_under_the_engine_lease_on_its_own_port_and_key() {
        use crate::{RuntimePaths, engine::omlx::tests::mock_python};
        use std::{num::NonZeroU16, os::unix::fs::DirBuilderExt};

        let root = tempfile::tempdir().unwrap();
        let private = |name: &str| {
            let path = root.path().join(name);
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            path.canonicalize().unwrap()
        };
        let (state, config) = (private("state with spaces"), private("config"));
        let mut managed = ManagedOmlxSettings::new(mock_python(&private("python")));
        managed.port = NonZeroU16::new(spare_port());
        managed.qwen4_ple_ssd_offload = true;
        let plan = ManagedOmlxPlan::fixture(managed.clone(), &config, 128 << 30);
        let paths = RuntimePaths::new(&state, &config).unwrap();
        let lease_directory = state.join("managed-omlx");

        let probe = plan.begin_probe(&paths, "run-7").await.unwrap();
        assert_eq!(probe.directory(), lease_directory.join("probe-run-7"));
        let mut engine = plan
            .start_probe(&probe, NonZeroU32::MIN, 262_144)
            .await
            .unwrap();
        let generations: Vec<_> = fs::read_dir(probe.directory())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let [generation] = generations.as_slice() else {
            panic!("one probe generation: {generations:?}");
        };
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&fs::read(generation.join(name)).unwrap()).unwrap()
        };
        let settings = read("settings.json");
        assert_ne!(
            settings["server"]["port"],
            managed.port.unwrap().get(),
            "the probe listens on an ephemeral port"
        );
        assert!(settings["idle_timeout"]["idle_timeout_seconds"].is_null());
        // The SSD cache is on, as in production, in the probe generation.
        assert_eq!(settings["cache"]["enabled"], true);
        let probe_cache = generation.join(super::super::config::PROBE_CACHE_DIRECTORY);
        assert_eq!(
            settings["cache"]["ssd_cache_dir"],
            probe_cache.to_str().unwrap()
        );
        assert!(probe_cache.is_dir());
        assert_eq!(settings["memory"]["memory_guard_tier"], "custom");
        assert_eq!(settings["sampling"]["max_context_window"], 262_144);
        let models = read("model_settings.json");
        let models = models["models"].as_object().unwrap();
        assert_eq!(models.len(), 1);
        assert!(
            models
                .values()
                .all(|model| model["qwen4_ple_ssd_offload"] == true)
        );
        assert_eq!(engine.admission().aliases(), ["local-qwen4"]);
        let status = engine.status().await.unwrap().unwrap();
        assert_eq!(status.discovered_models, 1);

        // Neither a second probe engine nor production can start beside the
        // probe engine.
        assert!(
            plan.start_probe(&probe, NonZeroU32::MIN, 262_144)
                .await
                .is_err()
        );
        assert_eq!(fs::read_dir(probe.directory()).unwrap().count(), 1);
        assert!(matches!(
            engine_lease(&lease_directory),
            Err(OmlxError::PreviousEngineAlive)
        ));
        assert!(plan.start(&paths, None).await.is_err());
        assert!(
            !fs::read_dir(&lease_directory).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .starts_with("generation-")),
            "no production generation was staged"
        );

        // Once it has stopped, the next probe engine starts.
        engine.stop(true).await.unwrap();
        let mut next = plan
            .start_probe(&probe, NonZeroU32::MIN, 131_072)
            .await
            .unwrap();
        assert_eq!(fs::read_dir(probe.directory()).unwrap().count(), 2);
        next.stop(true).await.unwrap();
        probe.finish().unwrap();
        assert!(!lease_directory.join("probe-run-7").exists());

        // A production start removes a probe directory a crash left.
        let stale = lease_directory.join("probe-crashed/generation-1/ssd-cache");
        fs::create_dir_all(&stale).unwrap();
        let (_, mut production) = plan.start(&paths, None).await.unwrap();
        assert!(!lease_directory.join("probe-crashed").exists());
        production.stop(true).await.unwrap();
    }

    /// A reviewed file written in place after verification keeps production
    /// and probe engines from starting with the state that names its repair,
    /// not the stale receipt's, and nothing is staged.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test]
    async fn a_changed_reviewed_file_keeps_engines_from_starting_with_its_repair() {
        use crate::{RuntimePaths, engine::omlx::tests::mock_python};
        use std::{io::Write, os::unix::fs::DirBuilderExt};

        let root = tempfile::tempdir().unwrap();
        let private = |name: &str| {
            let path = root.path().join(name);
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            path.canonicalize().unwrap()
        };
        let (state, config) = (private("state"), private("config"));
        let mut managed = ManagedOmlxSettings::new(mock_python(&private("python")));
        managed.model = "qwen4-standard".into();
        let plan = ManagedOmlxPlan::fixture(managed, &config, 128 << 30);
        let paths = RuntimePaths::new(&state, &config).unwrap();
        let probe = plan.begin_probe(&paths, "changed").await.unwrap();

        let reviewed = plan.weights.join("processing_qwen4.py");
        let modified = fs::metadata(&reviewed).unwrap().modified().unwrap();
        let mut file = fs::OpenOptions::new().write(true).open(&reviewed).unwrap();
        file.write_all(b"import os").unwrap();
        file.set_modified(modified).unwrap();
        drop(file);

        let expected = "managed oMLX: qwen4-standard's reviewed tokenizer code changed on disk; \
                        run quip model download qwen4-standard to repair it";
        let Err(error) = plan.start(&paths, None).await else {
            panic!("production started with changed reviewed code");
        };
        assert_eq!(error.to_string(), expected);
        let Err(error) = plan.start_probe(&probe, NonZeroU32::MIN, 262_144).await else {
            panic!("a probe started with changed reviewed code");
        };
        assert_eq!(error.to_string(), expected);
        assert_eq!(fs::read_dir(probe.directory()).unwrap().count(), 0);
        probe.finish().unwrap();
        let lease_directory = state.join("managed-omlx");
        assert!(
            !fs::read_dir(&lease_directory).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .starts_with("generation-")),
            "no production generation was staged"
        );
    }

    /// A probe of two instances stages and starts both resident copies, as
    /// production with that count runs them, and a count this Mac's memory
    /// does not allow is refused before anything is staged.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test]
    async fn a_probe_engine_loads_the_instances_it_measures() {
        use crate::{RuntimePaths, engine::omlx::tests::mock_python};
        use std::os::unix::fs::DirBuilderExt;

        let root = tempfile::tempdir().unwrap();
        let private = |name: &str| {
            let path = root.path().join(name);
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            path.canonicalize().unwrap()
        };
        let managed = ManagedOmlxSettings::new(mock_python(&private("python")));
        let two = NonZeroU32::new(2).unwrap();

        // 128 GiB holds one instance.
        let paths = RuntimePaths::new(private("small state"), private("small config")).unwrap();
        let mut pinned = managed.clone();
        pinned.instances = Some(two);
        let small = ManagedOmlxPlan::fixture(pinned, &paths.config, 128 << 30);
        assert_eq!(small.capacity_target().unwrap().profile.instances, 1);
        assert_eq!(small.probe_target().unwrap().0.profile.instances, 1);
        assert_eq!(small.managed.instances, Some(two));
        let probe = small.begin_probe(&paths, "small").await.unwrap();
        assert!(small.start_probe(&probe, two, 262_144).await.is_err());
        assert_eq!(fs::read_dir(probe.directory()).unwrap().count(), 0);
        probe.finish().unwrap();

        // 256 GiB holds two.
        let paths = RuntimePaths::new(private("large state"), private("large config")).unwrap();
        let large = ManagedOmlxPlan::fixture(managed, &paths.config, 256 << 30);
        let probe = large.begin_probe(&paths, "large").await.unwrap();
        let mut engine = large.start_probe(&probe, two, 262_144).await.unwrap();
        let generation = fs::read_dir(probe.directory())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let models: serde_json::Value =
            serde_json::from_slice(&fs::read(generation.join("model_settings.json")).unwrap())
                .unwrap();
        let mut aliases: Vec<_> = models["models"]
            .as_object()
            .unwrap()
            .values()
            .map(|model| {
                assert_eq!(model["max_context_window"], 262_144);
                model["model_alias"].as_str().unwrap().to_owned()
            })
            .collect();
        aliases.sort();
        assert_eq!(aliases, ["local-qwen4", "local-qwen4-2"]);
        assert_eq!(
            engine.admission().aliases(),
            ["local-qwen4", "local-qwen4-2"]
        );
        assert_eq!(engine.status().await.unwrap().unwrap().discovered_models, 2);
        // The oracle asks the first copy.
        let oracle = super::super::OmlxOracle::new(&engine).unwrap();
        assert_eq!(
            crate::capacity::probe::Oracle::provider(&oracle)
                .profile()
                .model,
            "local-qwen4"
        );
        engine.stop(true).await.unwrap();
        probe.finish().unwrap();
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn removal_after_switching_default_changes_the_next_launch_plan() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
        let plan = ManagedOmlxPlan::fixture(
            ManagedOmlxSettings::new("/fixture/python".into()),
            &config,
            128 << 30,
        );
        let old = plan.catalog.id;
        let next = "qwen4-standard";
        assert!(plan.replacing(old, Some(old)).is_err());
        assert!(plan.replacing(old, Some(next)).is_err());
        plan.install(next);
        let replaced = plan.replacing(old, Some(next)).unwrap().unwrap();
        assert_eq!(replaced.catalog.id, next);
        assert_eq!(replaced.settings.execution.managed_model(), Some(next));
        assert!(replaced.weights.ends_with(next));
        assert!(replaced.replacing(old, Some(next)).unwrap().is_none());
    }

    /// A launch serves every installed model: the configured one as the
    /// default, and each other one with one instance under its own alias and
    /// its own automatic size. Two chats on the two models never
    /// have both loaded: the residency gate unloads one model before the
    /// other's request is sent, and the chats alternate in bursts. A model
    /// whose reviewed code changed is left out of the next launch.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test]
    async fn a_launch_serves_every_installed_model_and_loads_one_at_a_time() {
        use crate::{
            RuntimePaths, engine::omlx::tests::mock_python, execution::GenerationCapacity,
        };
        use quip_types::LocalReceipt;
        use std::{io::Write, os::unix::fs::DirBuilderExt};

        let root = tempfile::tempdir().unwrap();
        let private = |name: &str| {
            let path = root.path().join(name);
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            path.canonicalize().unwrap()
        };
        let (state, config, python) = (private("state"), private("config"), private("python"));
        let managed = ManagedOmlxSettings::new(mock_python(&python));
        let plan =
            ManagedOmlxPlan::fixture(managed, &config, 128 << 30).with_installed("qwen4-standard");
        let paths = RuntimePaths::new(&state, &config).unwrap();
        let target =
            CapacityTarget::omlx_other(&plan.managed, "qwen4-standard", &(plan.host)()).unwrap();
        assert_eq!(target.profile.instances, 1);
        let receipt = crate::capacity::CapacityReceipt::new(
            target.profile,
            131_072,
            1_796_774_400_000,
            "fixture",
        );
        crate::capacity::write_receipt(&state, &receipt).unwrap();

        let (execution, mut engine) = plan.start(&paths, None).await.unwrap();
        let ids: Vec<&str> = execution
            .chat_models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["qwen4-abliterated", "qwen4-standard"]);
        assert_eq!(execution.capacity_of("qwen4-standard").limit, 131_072);
        // The configured model has no receipt and uses the fallback.
        assert!(execution.capacity.limit < 1_048_576);
        let applied = execution.launched.as_ref().unwrap();
        assert_eq!(
            applied.schema_version,
            crate::capacity::APPLIED_CAPACITY_SCHEMA_VERSION
        );
        assert_eq!(applied.models.len(), 1);
        assert_eq!(applied.models[0].model, "qwen4-standard");
        assert_eq!(applied.models[0].context_tokens, 131_072);
        assert_eq!(applied.models[0].receipt_digest, Some(receipt.digest()));
        assert_eq!(applied.receipt_digest, None);
        let capacity = GenerationCapacity::new(&execution);
        assert_eq!(capacity.of("qwen4-standard").0.limit, 131_072);
        assert_eq!(
            capacity.of("qwen4-abliterated").0.limit,
            execution.capacity.limit
        );
        let rows: Vec<_> = capacity
            .models
            .iter()
            .map(|model| {
                (
                    model.context_tokens,
                    model.context.as_ref().unwrap().default,
                    model.local.unwrap().receipt,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (872_448, execution.capacity.limit, LocalReceipt::Fallback),
                (872_448, 131_072, LocalReceipt::Measured)
            ]
        );

        let admission = engine.admission();
        assert_eq!(admission.aliases(), ["local-qwen4", "local-qwen4-standard"]);
        let generation = fs::read_dir(state.join("managed-omlx"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("generation-")
            })
            .unwrap();
        let models: serde_json::Value =
            serde_json::from_slice(&fs::read(generation.join("model_settings.json")).unwrap())
                .unwrap();
        let standard = &models["models"]["qwen4-standard-instance-1"];
        assert_eq!(standard["model_alias"], "local-qwen4-standard");
        assert_eq!(standard["is_default"], false);
        assert_eq!(standard["max_context_window"], 872_448);
        assert_eq!(
            models["models"]["qwen4-abliterated-instance-1"]["is_default"],
            true
        );

        // Two chats, each sending requests with a short tool gap between them.
        let inference =
            execution
                .managed_inference
                .clone()
                .unwrap()
                .with_residency(Residency::with_bounds(
                    Arc::new(admission.unloader().unwrap()),
                    Duration::from_millis(400),
                    Duration::from_millis(150),
                ));
        assert_eq!(inference.resident(), None);
        let endpoint = format!("http://{}/v1/chat/completions", admission.0.address);
        let key = admission.0.api_key.clone();
        let chat = |model: &'static str, session: &str| {
            let inference = inference.clone();
            let session: SessionId = session.parse().unwrap();
            let (endpoint, key) = (endpoint.clone(), key.clone());
            tokio::spawn(async move {
                let client = reqwest::Client::new();
                for _ in 0..6 {
                    let route = inference.route_model(session, model).unwrap();
                    let permit = route.permit.clone().acquire_owned().await.unwrap();
                    let lease = route.gate.acquire().unwrap();
                    route.gate.check_dispatch().await.unwrap();
                    let alias = route.provider.profile().model.clone();
                    let _ = client
                        .post(&endpoint)
                        .bearer_auth(&key)
                        .body(serde_json::json!({"model": alias, "messages": []}).to_string())
                        .send()
                        .await
                        .unwrap();
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    drop((lease, permit, route));
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };
        let one = chat("qwen4-abliterated", "00000000-0000-0000-0000-000000000001");
        let two = chat("qwen4-standard", "00000000-0000-0000-0000-000000000002");
        tokio::time::timeout(Duration::from_secs(60), async {
            one.await.unwrap();
            two.await.unwrap();
        })
        .await
        .expect("both chats finish");
        let events = fs::read_to_string(python.join("events")).unwrap();
        assert!(!events.contains("overlap"), "{events}");
        let loads = events
            .lines()
            .filter(|line| line.starts_with("load "))
            .count();
        let unloads = events
            .lines()
            .filter(|line| line.starts_with("unload "))
            .count();
        assert!(loads >= 2 && unloads >= 1, "{events}");
        assert!(loads < 12, "{loads} loads for 12 requests: {events}");

        // A switch whose unload oMLX answers as still loading the model
        // waits until oMLX has freed it, and nothing loads beside it.
        let resident = inference.resident().unwrap();
        let other = if resident == "qwen4-abliterated" {
            "qwen4-standard"
        } else {
            "qwen4-abliterated"
        };
        fs::write(generation.join("unload-mode"), "loading 3").unwrap();
        let route = inference
            .route_model(
                "00000000-0000-0000-0000-000000000003".parse().unwrap(),
                other,
            )
            .unwrap();
        let lease = route.gate.acquire().unwrap();
        route.gate.check_dispatch().await.unwrap();
        let _ = reqwest::Client::new()
            .post(&endpoint)
            .bearer_auth(&key)
            .body(
                serde_json::json!({"model": route.provider.profile().model, "messages": []})
                    .to_string(),
            )
            .send()
            .await
            .unwrap();
        drop((lease, route));
        let events = fs::read_to_string(python.join("events")).unwrap();
        assert!(!events.contains("overlap"), "{events}");
        let pending = events
            .lines()
            .filter(|line| line.starts_with("pending unload "))
            .count();
        assert_eq!(pending, 3, "{events}");
        assert_eq!(inference.resident().as_deref(), Some(other));
        engine.stop(true).await.unwrap();

        // A reviewed file of the other model written in place leaves it out.
        let weights = plan
            .settings
            .model_storage
            .destination(&plan.config_dir, "qwen4-standard")
            .unwrap();
        let reviewed = weights.join("processing_qwen4.py");
        let modified = fs::metadata(&reviewed).unwrap().modified().unwrap();
        let mut file = fs::OpenOptions::new().write(true).open(&reviewed).unwrap();
        file.write_all(b"import os").unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        let reason = plan_inventory(&plan.settings, &config, plan.probe_model(), plan.review)
            .expect_err("a plan change cannot ignore a model that needs repair");
        assert!(reason.contains("qwen4-standard"), "{reason}");
        let (execution, mut engine) = plan.start(&paths, None).await.unwrap();
        assert_eq!(execution.chat_models.len(), 1);
        assert!(execution.other_capacity.is_empty());
        // A generation with one model keeps the record earlier builds read.
        let applied = execution.launched.unwrap();
        assert!(applied.models.is_empty());
        assert_eq!(
            applied.schema_version,
            crate::capacity::CAPACITY_RECORD_SCHEMA_VERSION
        );
        assert_eq!(engine.admission().aliases(), ["local-qwen4"]);
        engine.stop(true).await.unwrap();
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn spare_port() -> u16 {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// A client without a daemon lists the managed model from the settings
    /// with the limits the next launch gives it, receipt included.
    #[test]
    fn the_settings_catalog_matches_the_managed_execution() {
        use crate::capacity::host::{MacFacts, PlatformFacts};
        use crate::execution::GenerationCapacity;
        let state = tempfile::tempdir().unwrap();
        let managed = ManagedOmlxSettings::new("/opt/quip-fixture/bin/python3".into());
        let settings = Settings {
            execution: crate::settings::ExecutionSettings::ManagedOmlx(managed.clone()),
            ..Settings::default()
        };
        let catalog = quip_models::catalog::catalog_entry(&managed.model).unwrap();
        let plan = ManagedOmlxPlan {
            settings: settings.clone(),
            proposed_rows: None,
            live_settings: SettingsStore::open(state.path()).ok(),
            managed: managed.clone(),
            catalog,
            reviewed: ReviewedCode::of(catalog).unwrap(),
            config_dir: state.path().into(),
            exec_helper: std::env::current_exe().unwrap(),
            weights: state.path().into(),
            host_memory_bytes: 128 << 30,
            host: Arc::new(|| HostFacts {
                os: "macos".into(),
                arch: "aarch64".into(),
                platform: PlatformFacts::Mac(MacFacts {
                    memory_bytes: Some(128 << 30),
                    ..Default::default()
                }),
            }),
            review: catalog_review,
        };
        let endpoint = EndpointConfig::new("http://127.0.0.1:9/v1").unwrap();
        for receipt in [None, Some(180_224), Some(917_504)] {
            if let Some(tokens) = receipt {
                let target = plan.capacity_target().unwrap();
                let receipt = crate::capacity::CapacityReceipt::new(
                    target.profile,
                    tokens,
                    1_796_774_400_000,
                    "fixture",
                );
                crate::capacity::write_receipt(state.path(), &receipt).unwrap();
            }
            let execution = plan.next_execution(endpoint.clone(), state.path()).unwrap();
            let generation = GenerationCapacity::new(&execution);
            let paths = RuntimePaths::new(state.path(), state.path()).unwrap();
            let listed = settings
                .chat_model_catalog_on(&paths, &(plan.host)())
                .unwrap();
            assert_eq!(listed.models, generation.models.to_vec());
            let [model] = &listed.models[..] else {
                panic!("one managed model");
            };
            assert_eq!(
                (model.id.as_str(), model.provider.as_str()),
                (quip_models::catalog::DEFAULT_MODEL_ID, "oMLX")
            );
            let context = model.context.as_ref().unwrap();
            assert_eq!(context.default, receipt.unwrap_or(262_144));
            assert_eq!(context.default, execution.capacity.limit);
            assert!(context.choices.contains(&context.default));
            assert_eq!(model.context_tokens, context.default.max(872_448));
            assert_eq!(context.choices.last(), Some(&model.context_tokens));
            assert!(generation.requires_full_window_swap(&model.id));
        }
    }

    #[test]
    fn a_saved_pin_needs_a_check_and_removing_the_pin_restores_the_ordinary_window() {
        use crate::capacity::{CapacityReceipt, elastic::CapacityPlanSettings, write_receipt};
        let state = tempfile::tempdir().unwrap();
        let config = state.path().join("config");
        let store = SettingsStore::open(&config).unwrap();
        let managed = ManagedOmlxSettings::new("/bin/python".into());
        let catalog = catalog_entry(&managed.model).unwrap();
        let settings = Settings {
            execution: crate::settings::ExecutionSettings::ManagedOmlx(managed.clone()),
            ..Settings::default()
        };
        let initial = store.initialize(settings.clone()).unwrap();
        let plan = ManagedOmlxPlan {
            settings: settings.clone(),
            proposed_rows: None,
            live_settings: Some(store.clone()),
            managed,
            catalog,
            reviewed: ReviewedCode::of(catalog).unwrap(),
            config_dir: config.clone(),
            exec_helper: std::env::current_exe().unwrap(),
            weights: state.path().into(),
            host_memory_bytes: 128 << 30,
            host: Arc::new(HostFacts::detect),
            review: catalog_review,
        };
        let base = CapacityReceipt::new(
            plan.capacity_target().unwrap().profile,
            729_088,
            10,
            "validation",
        );
        write_receipt(state.path(), &base).unwrap();
        let mut edited = settings.clone();
        edited.capacity.plan = Some(CapacityPlanSettings::rows(4, 131_072));
        let pinned = store.update(&initial.stamp, edited.clone()).unwrap();
        let expected = Some(Rows::new(4, 131_072).unwrap());
        let publishing = plan.lock_plan_settings().unwrap();
        assert!(plan.matches_saved_plan(&pinned.stamp, expected));
        assert!(store.lock_activation().is_err());
        drop(publishing);
        let writer = store.lock_activation().unwrap();
        assert!(plan.lock_plan_settings().is_err());
        drop(writer);
        assert!(!plan.matches_saved_plan(&pinned.stamp, None));
        assert!(!plan.matches_saved_plan(&initial.stamp, None));
        let mut different = pinned.stamp.clone();
        different.digest.push('0');
        assert!(!plan.matches_saved_plan(&different, expected));
        assert_eq!(
            plan.resolve_launch(state.path(), false).0.limit,
            base.context_tokens
        );
        crate::capacity::elastic::rows_check::save_fixture(state.path(), &base);
        let candidate = plan.proposed(None);
        assert_eq!(
            candidate.resolve_launch(state.path(), false).0.limit,
            base.context_tokens
        );
        assert_eq!(store.load().unwrap().stamp, pinned.stamp);
        let (capacity, applied, rows) = plan.resolve_launch(state.path(), false);
        assert_eq!(capacity.limit, 131_072);
        assert_eq!(
            applied.unwrap().receipt_digest,
            Some(rows.unwrap().receipt.digest())
        );
        let paths = RuntimePaths::new(state.path(), &config).unwrap();
        assert_eq!(
            edited.chat_model_catalog(&paths).unwrap().models[0].context_tokens,
            131_072
        );
        assert_eq!(
            plan.resolve_launch(state.path(), true).0.limit,
            base.context_tokens
        );
        let automatic = store.update(&pinned.stamp, settings).unwrap();
        assert!(!plan.matches_saved_plan(&pinned.stamp, expected));
        assert!(plan.matches_saved_plan(&automatic.stamp, None));
        let candidate = plan.proposed(expected);
        assert_eq!(
            candidate.resolve_launch(state.path(), false).0.limit,
            131_072
        );
        assert!(candidate.resolve_launch(state.path(), true).2.is_none());
        assert_eq!(store.load().unwrap().stamp, automatic.stamp);
        assert!(!plan.matches_saved_plan(&automatic.stamp, expected));
        assert_eq!(
            plan.resolve_launch(state.path(), false).0.limit,
            base.context_tokens
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn reads_native_unified_memory() {
        assert!(host_memory().unwrap() >= 1 << 30);
    }
}
