//! What a daemon probe measures with: the Mac and Linux searches over probe
//! engines of the production plan, sampled from this host.
//!
//! A run's probe engines live in `probe-<run>` under the production
//! engine's lease directory and hold its lease, so production cannot start
//! beside them. A confirmed stop releases the directory and lease. When
//! a stop fails, both follow the owned process back to the controller.

#[cfg(test)]
mod omlx_tests;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) mod overlap;

use super::{PendingProbe, ProbeProcess, process_identity};
use crate::{
    RuntimePaths,
    capacity::{
        CapacityTarget, InstancePolicy, ProbeEngine, QuantizationCandidate,
        host::{DetectedGpus, GpuInventory, NvidiaSmi, linux::Fincore},
        plan::{
            DeviceFree, InstanceCost, OverheadEstimate, PIPELINE_MODE, ProjectorPlacement,
            QuantizationInputs, VramModel, quantization::plan_for_tier,
        },
        probe::{
            EngineSpec, LinuxMeasurement, LinuxProbeInputs, LinuxSampler, LoadPrediction,
            MacMeasurement, MacProbeInputs, MacSampler, MeasureContext, Measured, Measurement,
            OracleError, ProbeEngines, ProbeImage, ProbeSplit, RecallSession, RecallSpec,
            SampledGpu, StartedEngine, SystemClock, Watched,
        },
        read_report,
    },
    engine::{
        EnginePlan, ProbeStartError,
        llama::{self, LaunchedGpu, LlamaOracle},
        llama_weights::GgufTier,
        omlx::OmlxOracle,
    },
};
use quip_models::{catalog::CatalogEntry, vision::ImageTokenProfile};
use quip_types::{CapacityProbeRequest, CapacityScope};
use std::{num::NonZeroU32, path::Path, sync::Arc};

/// A measurement the daemon runs.
pub(in crate::engine) enum DaemonMeasurement {
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "an oMLX probe needs macOS")
    )]
    Mac(Box<MacMeasurement<OmlxProbeEngines, MacSampler>>),
    Linux(Box<LinuxMeasurement<LlamaProbeEngines, LinuxSampler>>),
    #[cfg(test)]
    Scripted(super::script::ScriptedMeasurement),
    /// A run that applies a candidate receipt, which measures nothing.
    Installed,
}

impl Measurement for DaemonMeasurement {
    fn shutdown_pending(&self) -> bool {
        match self {
            Self::Mac(mac) => mac.shutdown_pending(),
            Self::Linux(linux) => linux.shutdown_pending(),
            _ => false,
        }
    }

    fn calibration_instances(&self, configured: u32) -> u32 {
        match self {
            Self::Mac(mac) => mac.calibration_instances(configured),
            _ => configured,
        }
    }

    fn row_observations(
        &self,
        report: &crate::capacity::CapacityProbeReport,
        base: &crate::capacity::CapacityReceipt,
    ) -> Option<crate::capacity::MacRowObservations> {
        match self {
            Self::Mac(mac) => mac.row_observations(report, base),
            _ => None,
        }
    }

    fn save_rows(
        &self,
        state: &Path,
        receipt: &crate::capacity::CapacityReceipt,
    ) -> std::io::Result<()> {
        if let Self::Mac(mac) = self {
            mac.save_rows(state, receipt)?;
        }
        Ok(())
    }

    async fn measure(&mut self, context: &mut MeasureContext<'_>) -> Measured {
        match self {
            Self::Mac(measurement) => measurement.measure(context).await,
            Self::Linux(measurement) => {
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                if let Some(pair) = measurement.engines_mut().overlap.clone() {
                    return pair.measure(measurement, context).await;
                }
                measurement.measure(context).await
            }
            Self::Installed => Measured::Failed("installing a candidate measures nothing".into()),
            #[cfg(test)]
            Self::Scripted(measurement) => measurement.measure(context).await,
        }
    }
}

impl DaemonMeasurement {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub(super) async fn overlap(
        _: Arc<EnginePlan>,
        _: &RuntimePaths,
        _: &str,
        _: &CapacityTarget,
        _: Option<Arc<DetectedGpus>>,
    ) -> Result<Self, String> {
        Err("The overlap diagnostic requires Linux x86-64 with managed llama.cpp.".into())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn overlap_check(&self) -> Option<Arc<overlap::Overlap>> {
        match self {
            Self::Linux(linux) => linux.engines().overlap.clone(),
            _ => None,
        }
    }

    /// A failed stop leaves both claims with the controller until a later
    /// engine command can confirm exit.
    pub(super) fn take_pending(&mut self) -> Option<Box<PendingProbe>> {
        match self {
            Self::Mac(mac) => mac.engines_mut().active.take(),
            Self::Linux(linux) => linux.engines_mut().active.take(),
            _ => None,
        }
    }

    /// The measurement of `target` for `request` with probe engines of
    /// `plan`. Managed llama.cpp's probe routers load on every used GPU of
    /// `gpus`, the inventory read with `target`: every used GPU, in CUDA
    /// order, which the GPU reader and the probe's sampler read. Errors
    /// name what this host lacks.
    pub(super) async fn new(
        plan: Arc<EnginePlan>,
        paths: &RuntimePaths,
        run_id: &str,
        target: &CapacityTarget,
        request: &CapacityProbeRequest,
        gpus: Option<Arc<DetectedGpus>>,
        saved: Option<&super::SavedPlan>,
    ) -> Result<Self, String> {
        if request.full_context
            && (!request.dry_run
                || request.include_offload
                || request.allow_partial_offload
                || request.trigger != quip_types::CapacityTrigger::Explicit)
        {
            return Err("A full-context trial requires a separate explicit dry run.".into());
        }
        let config = plan
            .unbound_execution()
            .map_err(|error| error.to_string())?;
        let seed = seed(run_id);
        match &*plan {
            EnginePlan::Omlx(_) if request.allow_partial_offload => Err(
                "partial offload applies to managed llama.cpp only; oMLX keeps the whole model \
                 in unified memory"
                    .into(),
            ),
            EnginePlan::Omlx(omlx) => {
                if request.full_context && omlx.model_limit() < quip_types::FULL_CONTEXT_TOKENS {
                    return Err("This model cannot serve a 1,048,576-token window.".into());
                }
                let entry = quip_models::catalog::catalog_entry(omlx.probe_model())
                    .ok_or("the oMLX probe model is missing from the catalog")?;
                if request.include_offload && entry.family != quip_models::catalog::QWEN4_FAMILY {
                    return Err("This model has no per-layer embeddings to offload.".into());
                }
                let spec = config.probe_recall_spec(
                    seed,
                    entry
                        .mac_profile
                        .capabilities
                        .supports_images
                        .then(|| ProbeImage::largest(ImageTokenProfile::Qwen4Omlx)),
                );
                let rows = if request.trigger == quip_types::CapacityTrigger::Explicit
                    && request.scope == CapacityScope::Full
                    && !request.full_context
                    && !request.dry_run
                    && !request.include_offload
                {
                    saved.map_or_else(|| omlx.rows_pin(), |plan| plan.rows)
                } else {
                    None
                };
                let instances = match request.scope {
                    CapacityScope::Full if rows.is_some() => InstancePolicy::Pinned(1),
                    CapacityScope::Full => target.instances,
                    CapacityScope::ContextOnly => {
                        InstancePolicy::Pinned(target.resolve(&paths.state).instances)
                    }
                };
                let report =
                    read_report(&paths.state, &target.profile.backend, &target.profile.model)
                        .ok()
                        .flatten();
                let estimate = InstanceCost::for_mac(
                    target,
                    instances,
                    omlx.host_memory_bytes(),
                    report.as_ref(),
                );
                let inputs = MacProbeInputs {
                    memory_bytes: omlx.host_memory_bytes(),
                    os_reserve_percent: omlx.os_reserve_percent(),
                    context_pin: (!target.automatic).then_some(target.configured),
                    model_limit: omlx.model_limit(),
                    instances,
                    estimate,
                    include_offload: request.include_offload,
                };
                let engines = OmlxProbeEngines {
                    rows,
                    plan: plan.clone(),
                    paths: paths.clone(),
                    run_id: run_id.to_owned(),
                    spec,
                    active: None,
                };
                mac_measurement(engines, inputs)
            }
            EnginePlan::Llama(llama) => {
                let (entry, tier) = llama.installed();
                let spec = config.probe_recall_spec(
                    seed,
                    entry
                        .mac_profile
                        .capabilities
                        .supports_images
                        .then(|| ProbeImage::largest(ImageTokenProfile::Qwen4LlamaCpp)),
                );
                let candidate = entry.linux_candidate;
                let overhead = OverheadEstimate::find(
                    candidate.gguf_architecture,
                    candidate.backend_source_revision,
                )
                .ok_or("Quip has no GPU memory estimate for this model and backend")?;
                let ladder = quip_models::catalog::linux_ladder(entry);
                let model = ladder
                    .iter()
                    .find(|quant| quant.id == tier.id)
                    .and_then(|quant| {
                        VramModel::for_tier(quant, ProjectorPlacement::Pinned, overhead)
                    })
                    .ok_or("the installed quantization has no GPU memory model")?;
                let launched =
                    llama::probe_gpus(gpus.as_deref()).map_err(|error| error.to_string())?;
                let model_limit = target.model_limit.unwrap_or(target.configured);
                if request.full_context && model_limit < quip_types::FULL_CONTEXT_TOKENS {
                    return Err("This model cannot serve a 1,048,576-token window.".into());
                }
                let uuids: Vec<String> = launched.iter().map(|gpu| gpu.uuid.clone()).collect();
                // Every GPU's free memory, or nothing when one is unknown.
                let free_bytes: Option<Vec<u64>> = tokio::task::spawn_blocking(move || {
                    let rows = NvidiaSmi::system().free_memory().ok()?;
                    uuids
                        .iter()
                        .map(|uuid| {
                            rows.iter()
                                .find(|row| &row.uuid == uuid)
                                .and_then(|row| row.free_mib)
                                .map(|mib| mib.saturating_mul(1 << 20))
                        })
                        .collect()
                })
                .await
                .ok()
                .flatten();
                let ProbeGpus {
                    split,
                    sampled,
                    qualified_gpu,
                    quantizations,
                } = gpu_inputs(entry, tier, overhead, &launched, free_bytes)?;
                let files = llama.weight_files();
                let prediction = tokio::task::spawn_blocking(move || {
                    files.map(|files| LoadPrediction::measure(&Fincore::system(), &files))
                })
                .await
                .ok()
                .flatten()
                .ok_or("the verified weights are missing")?;
                if request.full_context {
                    verify_full_window_bytes(tier, prediction.file_bytes)?;
                }
                let last_swap_out_bytes =
                    read_report(&paths.state, &target.profile.backend, &target.profile.model)
                        .ok()
                        .flatten()
                        .and_then(|report| {
                            report
                                .steps
                                .iter()
                                .rev()
                                .find_map(|step| step.load.as_ref()?.swap_out_pages)
                        })
                        .map(|pages| pages.saturating_mul(4096));
                let inputs = LinuxProbeInputs {
                    model,
                    model_limit,
                    quantization: tier.id.to_owned(),
                    quantizations,
                    prediction,
                    last_swap_out_bytes,
                    qualified_gpu,
                    partial_offload: request.allow_partial_offload,
                    split,
                };
                let engines = LlamaProbeEngines {
                    plan: plan.clone(),
                    paths: paths.clone(),
                    run_id: run_id.to_owned(),
                    spec,
                    gpus,
                    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                    overlap: None,
                    active: None,
                };
                Ok(Self::Linux(Box::new(
                    LinuxMeasurement::new(
                        engines,
                        LinuxSampler::system(sampled, Arc::new(SystemClock::new())),
                        Arc::new(SystemClock::new()),
                        inputs,
                    )
                    .with_limits(launched.iter().map(|gpu| gpu.limit_mib).collect()),
                )))
            }
        }
    }
}

/// What a Linux probe takes from the GPUs it runs on.
#[derive(Debug)]
struct ProbeGpus {
    /// The split the probe's routers launch with, which its search measures
    /// a track of per GPU; `None` on one GPU.
    split: Option<ProbeSplit>,
    /// The GPUs its sampler reads, in CUDA order. A split names each GPU by
    /// its label; one GPU is `the GPU`.
    sampled: Vec<SampledGpu>,
    /// Every GPU is a qualified model.
    qualified_gpu: bool,
    /// The planner's table of every tier, from each GPU's free memory.
    quantizations: Vec<QuantizationCandidate>,
}

/// LoadPrediction gives a missing metadata reading zero bytes. An unknown
/// page residency is fine, but all pinned files must be in the host floor.
fn verify_full_window_bytes(tier: GgufTier, file_bytes: u64) -> Result<(), String> {
    let weights = tier.files.weights_bytes.size;
    let projector = tier.files.projector_bytes.size;
    if weights == 0
        || tier.files.projector.is_some() != (projector > 0)
        || weights.checked_add(projector) != Some(file_bytes)
    {
        return Err("The 1M window needs the verified model file sizes.".into());
    }
    Ok(())
}

/// [`ProbeGpus`] for the installed `tier` of `entry` on `launched`, the
/// probe's GPUs in CUDA order, with `free_bytes` each one's free memory,
/// or `None` when one is unknown, which leaves the tier table empty.
fn gpu_inputs(
    entry: &CatalogEntry,
    tier: GgufTier,
    overhead: OverheadEstimate,
    launched: &[LaunchedGpu],
    free_bytes: Option<Vec<u64>>,
) -> Result<ProbeGpus, String> {
    let split = llama::probe_split(entry, tier.files, launched)?;
    let sampled = launched
        .iter()
        .map(|gpu| SampledGpu {
            uuid: gpu.uuid.clone(),
            label: (launched.len() > 1).then(|| gpu.label.clone()),
        })
        .collect();
    let quantizations = free_bytes.map_or_else(Vec::new, |free_bytes| {
        plan_for_tier(
            quip_models::catalog::linux_ladder(entry),
            &QuantizationInputs {
                devices: launched
                    .iter()
                    .zip(free_bytes)
                    .map(|(gpu, free_bytes)| DeviceFree {
                        uuid: gpu.uuid.clone(),
                        label: gpu.label.clone(),
                        memory_total_mib: gpu.memory_total_mib,
                        free_bytes,
                    })
                    .collect(),
                // The model's own limit, never a pin, which a split's counts
                // would follow.
                model_limit: u64::from(entry.mac_profile.context_tokens),
                projector: ProjectorPlacement::Pinned,
                overhead,
                pipeline: PIPELINE_MODE,
            },
            &launched.iter().map(|gpu| gpu.limit_mib).collect::<Vec<_>>(),
            tier.id,
        )
        .candidates
    });
    Ok(ProbeGpus {
        split,
        sampled,
        qualified_gpu: launched.iter().all(|gpu| gpu.qualified),
        quantizations,
    })
}

#[cfg(target_os = "macos")]
fn mac_measurement(
    engines: OmlxProbeEngines,
    inputs: MacProbeInputs,
) -> Result<DaemonMeasurement, String> {
    Ok(DaemonMeasurement::Mac(Box::new(MacMeasurement::new(
        engines,
        MacSampler::system(Arc::new(SystemClock::new())),
        Arc::new(SystemClock::new()),
        inputs,
    ))))
}

#[cfg(not(target_os = "macos"))]
fn mac_measurement(_: OmlxProbeEngines, _: MacProbeInputs) -> Result<DaemonMeasurement, String> {
    Err("an oMLX probe needs macOS".into())
}

/// The filler's seed from the run ID (FNV-1a).
fn seed(run_id: &str) -> u64 {
    run_id.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// What crash recovery needs to stop probe engine `pid` in `probe`.
pub(super) fn engine_identity(pid: u32, probe: &Path) -> Option<ProbeEngine> {
    let (start_time, executable) = process_identity(pid)?;
    Some(ProbeEngine {
        pid,
        start_time,
        executable,
        generation: probe.to_owned(),
    })
}

fn backend(error: impl std::fmt::Display) -> OracleError {
    OracleError::Backend(error.to_string())
}

async fn wait_ready(active: &mut Option<Box<PendingProbe>>) -> Result<(), OracleError> {
    match &mut active.as_mut().expect("spawned probe engine").process {
        ProbeProcess::Llama(router) => router.wait_ready().await.map_err(backend),
        ProbeProcess::Omlx(engine) => engine.wait_ready().await.map_err(backend),
    }
}

async fn checked_stop(active: &mut Option<Box<PendingProbe>>) -> bool {
    if let Some(owner) = active {
        if !owner.stop().await {
            return false;
        }
        active.take().expect("confirmed probe exit").finish();
    }
    true
}

/// oMLX probe engines of the production plan, one at a time.
pub(in crate::engine) struct OmlxProbeEngines {
    rows: Option<crate::capacity::elastic::rows_check::Rows>,
    plan: Arc<EnginePlan>,
    paths: RuntimePaths,
    run_id: String,
    spec: RecallSpec,
    active: Option<Box<PendingProbe>>,
}

impl ProbeEngines for OmlxProbeEngines {
    type Session = RecallSession<OmlxOracle>;

    fn has_pending_engine(&self) -> bool {
        self.active.is_some()
    }

    fn pending_identity(&self) -> Option<ProbeEngine> {
        self.active.as_ref()?.identity.clone()
    }

    async fn wait_ready(&mut self) -> Result<(), OracleError> {
        wait_ready(&mut self.active).await?;
        // A launcher can replace itself with Python. Only the same
        // retained process can supply a new executable for recovery.
        let active = self.active.as_mut().expect("started oMLX engine");
        let identity = active.identity.as_mut().expect("identified oMLX engine");
        let (_, executable) = process_identity(identity.pid)
            .filter(|(start, _)| *start == identity.start_time)
            .ok_or_else(|| backend("Could not verify the ready oMLX probe engine."))?;
        identity.executable = executable;
        Ok(())
    }

    fn planned_rows(&self) -> Option<(u8, u64)> {
        let rows = self.rows?;
        Some((rows.count, rows.window))
    }

    fn row_client(&self) -> Option<(OmlxOracle, RecallSpec)> {
        let EnginePlan::Omlx(plan) = &*self.plan else {
            return None;
        };
        let ProbeProcess::Omlx(engine) = &self.active.as_ref()?.process else {
            return None;
        };
        let oracle = engine.row_oracle(plan.probe_model(), self.rows?)?;
        Some((oracle, self.spec.clone()))
    }

    async fn start(
        &mut self,
        spec: EngineSpec,
    ) -> Result<StartedEngine<Self::Session>, OracleError> {
        let EnginePlan::Omlx(plan) = &*self.plan else {
            return Err(OracleError::Backend("not an oMLX engine".into()));
        };
        if self.has_pending_engine() {
            return Err(backend("the previous oMLX probe engine is still stopping"));
        }
        let rows = match spec.mac_rows {
            Some(count) => Some(
                self.rows
                    .filter(|rows| rows.count == count && rows.window == spec.context_tokens)
                    .ok_or_else(|| backend("unrecognized Mac rows check"))?,
            ),
            None => None,
        };
        // Keep the lease local through staging. If spawn fails it must be
        // available to the previous generation before this measurement drops.
        let probe = plan
            .begin_probe(&self.paths, &self.run_id)
            .await
            .map_err(backend)?;
        let engine = plan
            .spawn_probe_generation(
                &probe,
                NonZeroU32::new(spec.instances).unwrap_or(NonZeroU32::MIN),
                u32::try_from(spec.context_tokens).unwrap_or(u32::MAX),
                spec.ple_ssd_offload,
                rows,
            )
            .map_err(backend)?;
        let pid = engine.pid();
        let identity = engine_identity(pid, probe.directory());
        let oracle = OmlxOracle::new(&engine);
        self.active = Some(Box::new(PendingProbe {
            identity: identity.clone(),
            probe,
            process: ProbeProcess::Omlx(Box::new(engine)),
            run_id: self.run_id.clone(),
        }));
        let identity =
            identity.ok_or_else(|| backend("Could not identify the oMLX probe engine."))?;
        let mut oracle = oracle.map_err(backend)?;
        if rows.is_some() {
            oracle =
                oracle.with_row_guard(crate::capacity::plan::instances::mac_budget_with_reserve(
                    plan.host_memory_bytes(),
                    plan.os_reserve_percent(),
                ));
        }
        Ok(StartedEngine {
            session: RecallSession::new(oracle, self.spec.clone()),
            identity: Some(identity),
            processes: Watched {
                engine: Some(pid),
                worker: None,
            },
        })
    }

    async fn stop(&mut self) {
        self.checked_stop().await;
    }

    async fn checked_stop(&mut self) -> bool {
        checked_stop(&mut self.active).await
    }
}

/// llama.cpp probe routers of the production plan, one at a time.
pub(in crate::engine) struct LlamaProbeEngines {
    plan: Arc<EnginePlan>,
    paths: RuntimePaths,
    run_id: String,
    spec: RecallSpec,
    /// The inventory the probe read at its start, on every used GPU of
    /// which, in CUDA order, every router loads, and which the GPU reader
    /// and the probe's sampler read.
    gpus: Option<Arc<DetectedGpus>>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    overlap: Option<Arc<overlap::Overlap>>,
    active: Option<Box<PendingProbe>>,
}

impl ProbeEngines for LlamaProbeEngines {
    type Session = RecallSession<LlamaOracle>;

    fn has_pending_engine(&self) -> bool {
        self.active.is_some()
    }

    fn pending_identity(&self) -> Option<ProbeEngine> {
        self.active.as_ref()?.identity.clone()
    }

    async fn wait_ready(&mut self) -> Result<(), OracleError> {
        wait_ready(&mut self.active).await
    }

    fn gpu_choice_current(&self) -> bool {
        let EnginePlan::Llama(plan) = &*self.plan else {
            return false;
        };
        self.gpus
            .as_ref()
            .is_some_and(|snapshot| snapshot.choice == plan.saved_choice())
    }

    async fn start(
        &mut self,
        spec: EngineSpec,
    ) -> Result<StartedEngine<Self::Session>, OracleError> {
        if self.has_pending_engine() {
            return Err(OracleError::Backend(
                "the previous llama.cpp probe router is still stopping".into(),
            ));
        }
        let EnginePlan::Llama(plan) = &*self.plan else {
            return Err(OracleError::Backend("not a llama.cpp engine".into()));
        };
        if !self.gpu_choice_current() {
            return Err(OracleError::Backend(
                crate::capacity::probe::GPU_CHOICE_CHANGED.into(),
            ));
        }
        // A failure before spawn drops the local generation and releases
        // its lease before the controller attempts to restart production.
        let probe = plan
            .begin_probe(&self.paths, &self.run_id)
            .await
            .map_err(backend)?;
        let ordinary = || {
            plan.spawn_probe(
                &probe,
                u32::try_from(spec.context_tokens).unwrap_or(u32::MAX),
                spec.partial_offload,
                spec.kv_cache,
                self.gpus.clone(),
            )
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let router = match &self.overlap {
            Some(pair) => pair.start(plan, &probe, &self.paths, spec).await,
            None => ordinary().await,
        };
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let router = ordinary().await;
        let router = router.map_err(|error| match error {
            ProbeStartError::Refused(refusal) => OracleError::Gpu(refusal),
            error => backend(error),
        })?;
        let pid = router.pid();
        let oracle = router.oracle();
        let active = self.active.insert(Box::new(PendingProbe {
            identity: router.recovery_identity(probe.directory()),
            probe,
            process: ProbeProcess::Llama(Box::new(router)),
            run_id: self.run_id.clone(),
        }));
        let identity = active
            .identity
            .clone()
            .ok_or_else(|| backend("Could not identify the probe router."))?;
        let oracle = oracle.map_err(backend)?;
        Ok(StartedEngine {
            session: RecallSession::new(oracle, self.spec.clone()),
            identity: Some(identity),
            processes: Watched {
                engine: Some(pid),
                worker: None,
            },
        })
    }

    async fn stop(&mut self) {
        self.checked_stop().await;
    }

    async fn checked_stop(&mut self) -> bool {
        checked_stop(&mut self.active).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_full_window_needs_all_pinned_file_sizes() {
        let entry =
            quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap();
        let mut tier = GgufTier::setup(entry);
        let weights = tier.files.weights_bytes.size;
        let projector = tier.files.projector_bytes.size;
        let sum = weights + projector;
        assert!(verify_full_window_bytes(tier, sum).is_ok());
        for partial in [0, weights, projector, sum - 1, sum + 1] {
            assert!(verify_full_window_bytes(tier, partial).is_err());
        }
        tier.files.weights_bytes.size = u64::MAX;
        assert!(verify_full_window_bytes(tier, u64::MAX).is_err());

        let cascade =
            quip_models::catalog::catalog_entry(quip_models::catalog::CASCADE_ID).unwrap();
        let tier = GgufTier::setup(cascade);
        let weights = tier.files.weights_bytes.size;
        assert!(verify_full_window_bytes(tier, weights).is_ok());
        assert!(verify_full_window_bytes(tier, weights + projector).is_err());
        assert!(verify_full_window_bytes(tier, weights - 1).is_err());
    }

    fn rtx_4090(index: u32, uuid: &str, qualified: bool) -> LaunchedGpu {
        LaunchedGpu {
            limit_mib: None,
            uuid: uuid.into(),
            label: format!("GPU {index} ({}…)", &uuid[..12]),
            memory_total_mib: Some(24_564),
            qualified,
        }
    }

    fn inputs(launched: &[LaunchedGpu], free_bytes: Option<Vec<u64>>) -> ProbeGpus {
        let entry =
            quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap();
        let candidate = entry.linux_candidate;
        let overhead = OverheadEstimate::find(
            candidate.gguf_architecture,
            candidate.backend_source_revision,
        )
        .unwrap();
        gpu_inputs(
            entry,
            GgufTier::setup(entry),
            overhead,
            launched,
            free_bytes,
        )
        .unwrap()
    }

    #[test]
    fn the_probe_tier_table_and_actual_split_use_the_same_second_card_limit() {
        let mut cards = [
            rtx_4090(0, "GPU-e97ced9a-61b4", true),
            rtx_4090(1, "GPU-f3a81c52-07d9", true),
        ];
        let free = Some(vec![24_066 << 20, 24_210 << 20]);
        let ordinary = inputs(&cards, free.clone());
        cards[1].limit_mib = Some(18_423);
        let capped = inputs(&cards, free);
        let ceiling = |gpus: &ProbeGpus| {
            gpus.quantizations
                .iter()
                .find(|q| q.tier == "Q3_K_M")
                .unwrap()
                .predicted_context_tokens
                .unwrap()
        };
        assert!(ceiling(&capped) < ceiling(&ordinary));
        let split = capped.split.unwrap();
        assert_ne!(split.counts, ordinary.split.unwrap().counts);
        assert_eq!(split.devices[1].memory_total_mib, Some(24_564));
    }

    /// A probe on two GPUs measures the split its routers launch, 20 and 22
    /// layer slots on two RTX 4090s, samples both GPUs by label in CUDA
    /// order, plans its tiers from both GPUs' free memory, and calls the
    /// GPU qualified only when both are. One GPU has no split and no label.
    #[test]
    fn a_probe_on_two_gpus_measures_their_split_and_samples_both() {
        const FIRST: &str = "GPU-e97ced9a-61b4";
        const SECOND: &str = "GPU-f3a81c52-07d9";
        let two = [rtx_4090(0, FIRST, true), rtx_4090(1, SECOND, true)];
        let free = Some(vec![24_066 << 20, 24_210 << 20]);
        let gpus = inputs(&two, free.clone());
        let split = gpus.split.expect("a split across two GPUs");
        assert_eq!(split.counts, [20, 22]);
        assert_eq!(
            split
                .devices
                .iter()
                .map(|gpu| (gpu.uuid.as_str(), gpu.label.as_str(), gpu.blocks.clone()))
                .collect::<Vec<_>>(),
            [
                (FIRST, "GPU 0 (GPU-e97ced9a…)", 0..20),
                (SECOND, "GPU 1 (GPU-f3a81c52…)", 20..40),
            ]
        );
        assert_eq!(
            gpus.sampled,
            [
                SampledGpu {
                    uuid: FIRST.into(),
                    label: Some("GPU 0 (GPU-e97ced9a…)".into()),
                },
                SampledGpu {
                    uuid: SECOND.into(),
                    label: Some("GPU 1 (GPU-f3a81c52…)".into()),
                },
            ]
        );
        assert!(gpus.qualified_gpu);
        assert!(!gpus.quantizations.is_empty());
        // Without every GPU's free memory there is no tier table.
        assert!(inputs(&two, None).quantizations.is_empty());
        // One unqualified GPU makes the measurement's GPU unqualified.
        let mixed = [rtx_4090(0, FIRST, true), rtx_4090(1, SECOND, false)];
        assert!(!inputs(&mixed, free).qualified_gpu);

        let one = inputs(&two[..1], Some(vec![24_066 << 20]));
        assert_eq!(one.split, None);
        assert_eq!(
            one.sampled,
            [SampledGpu {
                uuid: FIRST.into(),
                label: None,
            }]
        );
        assert!(one.qualified_gpu);
        assert!(!one.quantizations.is_empty());
    }
}
