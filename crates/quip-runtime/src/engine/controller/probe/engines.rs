//! What a daemon probe measures with: the Mac and Linux searches over probe
//! engines of the production plan, sampled from this host.
//!
//! A run's probe engines live in `probe-<run>` under the production
//! engine's lease directory and hold its lease, so production cannot start
//! beside them. Stopping a probe engine also removes that directory and
//! releases the lease, which a measurement does before it returns, so
//! production can launch again whatever the measurement ended with.

use super::process_identity;
use crate::{
    RuntimePaths,
    capacity::{
        CapacityTarget, InstancePolicy, ProbeEngine,
        host::{DetectedGpus, GpuInventory, NvidiaSmi, linux::Fincore},
        plan::{
            DeviceFree, InstanceCost, OverheadEstimate, PIPELINE_MODE, ProjectorPlacement,
            QWEN4_MAC_INSTANCE_ESTIMATE, QuantizationInputs, VramModel, plan_quantization,
        },
        probe::{
            EngineSpec, LinuxMeasurement, LinuxProbeInputs, LinuxSampler, LoadPrediction,
            MacMeasurement, MacProbeInputs, MacSampler, MeasureContext, Measured, Measurement,
            OracleError, ProbeEngines, ProbeImage, RecallSession, RecallSpec, SampledGpu,
            StartedEngine, SystemClock, Watched,
        },
        read_report,
    },
    engine::{
        EnginePlan, ProbeGenerations, ProbeStartError,
        llama::{self, LlamaOracle, ProbeRouter},
        omlx::{OmlxEngine, OmlxOracle},
    },
};
use quip_models::vision::ImageTokenProfile;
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
    async fn measure(&mut self, context: &mut MeasureContext<'_>) -> Measured {
        match self {
            Self::Mac(measurement) => measurement.measure(context).await,
            Self::Linux(measurement) => measurement.measure(context).await,
            Self::Installed => Measured::Failed("installing a candidate measures nothing".into()),
            #[cfg(test)]
            Self::Scripted(measurement) => measurement.measure(context).await,
        }
    }
}

impl DaemonMeasurement {
    /// The measurement of `target` for `request` with probe engines of
    /// `plan`. Managed llama.cpp's probe routers load on every used GPU of
    /// `gpus`, the inventory read with `target`: every used GPU, in CUDA
    /// order, which the GPU reader and the probe's sampler read. Errors
    /// name what this host lacks.
    pub(in crate::engine) async fn new(
        plan: Arc<EnginePlan>,
        paths: &RuntimePaths,
        run_id: &str,
        target: &CapacityTarget,
        request: &CapacityProbeRequest,
        gpus: Option<Arc<DetectedGpus>>,
    ) -> Result<Self, String> {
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
                let spec = config.probe_recall_spec(
                    seed,
                    Some(ProbeImage::largest(ImageTokenProfile::Qwen4Omlx)),
                );
                let instances = match request.scope {
                    CapacityScope::Full => target.instances,
                    CapacityScope::ContextOnly => {
                        InstancePolicy::Pinned(target.resolve(&paths.state).instances)
                    }
                };
                let estimate =
                    read_report(&paths.state, &target.profile.backend, &target.profile.model)
                        .ok()
                        .flatten()
                        .filter(|report| report.profile.host == target.profile.host)
                        .and_then(|report| report.memory_model)
                        .map_or(QWEN4_MAC_INSTANCE_ESTIMATE, |model| InstanceCost {
                            resident_bytes: model.resident_bytes,
                            bytes_per_token: model.bytes_per_token,
                            measured: true,
                        });
                let inputs = MacProbeInputs {
                    memory_bytes: omlx.host_memory_bytes(),
                    model_limit: omlx.model_limit(),
                    instances,
                    estimate,
                    include_offload: request.include_offload,
                };
                let engines = OmlxProbeEngines {
                    plan: plan.clone(),
                    paths: paths.clone(),
                    run_id: run_id.to_owned(),
                    spec,
                    probe: None,
                    engine: None,
                };
                mac_measurement(engines, inputs)
            }
            EnginePlan::Llama(llama) => {
                let spec = config.probe_recall_spec(
                    seed,
                    Some(ProbeImage::largest(ImageTokenProfile::Qwen4LlamaCpp)),
                );
                let (entry, tier) = llama.installed();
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
                let qualified_gpu = launched.iter().all(|gpu| gpu.qualified);
                // The split the probe's routers launch with, which its
                // search measures a track of per GPU.
                let split = llama::probe_split(entry, tier.files, &launched)?;
                // A split names each GPU by its label; one GPU is `the GPU`.
                let sampled = launched
                    .iter()
                    .map(|gpu| SampledGpu {
                        uuid: gpu.uuid.clone(),
                        label: (launched.len() > 1).then(|| gpu.label.clone()),
                    })
                    .collect();
                let model_limit = target.model_limit.unwrap_or(target.configured);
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
                let quantizations = free_bytes.map_or_else(Vec::new, |free_bytes| {
                    plan_quantization(
                        ladder,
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
                            // The model's own limit, never a pin, which a
                            // split's counts would follow.
                            model_limit: u64::from(entry.mac_profile.context_tokens),
                            projector: ProjectorPlacement::Pinned,
                            overhead,
                            pipeline: PIPELINE_MODE,
                        },
                    )
                    .candidates
                });
                let files = llama.weight_files();
                let prediction = tokio::task::spawn_blocking(move || {
                    files.map(|files| LoadPrediction::measure(&Fincore::system(), &files))
                })
                .await
                .ok()
                .flatten()
                .ok_or("the verified weights are missing")?;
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
                    probe: None,
                    router: None,
                };
                Ok(Self::Linux(Box::new(LinuxMeasurement::new(
                    engines,
                    LinuxSampler::system(sampled, Arc::new(SystemClock::new())),
                    Arc::new(SystemClock::new()),
                    inputs,
                ))))
            }
        }
    }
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

/// oMLX probe engines of the production plan, one at a time.
pub(in crate::engine) struct OmlxProbeEngines {
    plan: Arc<EnginePlan>,
    paths: RuntimePaths,
    run_id: String,
    spec: RecallSpec,
    probe: Option<ProbeGenerations>,
    engine: Option<OmlxEngine>,
}

impl ProbeEngines for OmlxProbeEngines {
    type Session = RecallSession<OmlxOracle>;

    async fn start(
        &mut self,
        spec: EngineSpec,
    ) -> Result<StartedEngine<Self::Session>, OracleError> {
        let EnginePlan::Omlx(plan) = &*self.plan else {
            return Err(OracleError::Backend("not an oMLX engine".into()));
        };
        if self.probe.is_none() {
            self.probe = Some(
                plan.begin_probe(&self.paths, &self.run_id)
                    .await
                    .map_err(backend)?,
            );
        }
        let probe = self.probe.as_ref().expect("probe directory");
        let engine = plan
            .start_probe_with_offload(
                probe,
                NonZeroU32::new(spec.instances).unwrap_or(NonZeroU32::MIN),
                u32::try_from(spec.context_tokens).unwrap_or(u32::MAX),
                spec.ple_ssd_offload,
            )
            .await
            .map_err(backend)?;
        let oracle = OmlxOracle::new(&engine).map_err(backend)?;
        let pid = engine.pid();
        let identity = engine_identity(pid, probe.directory());
        self.engine = Some(engine);
        Ok(StartedEngine {
            session: RecallSession::new(oracle, self.spec.clone()),
            identity,
            processes: Watched {
                engine: Some(pid),
                worker: None,
            },
        })
    }

    async fn stop(&mut self) {
        if let Some(mut engine) = self.engine.take()
            && let Err(error) = engine.stop(true).await
        {
            eprintln!("quip: could not stop the oMLX probe engine: {error}");
        }
        if let Some(probe) = self.probe.take()
            && let Err(error) = probe.finish()
        {
            eprintln!("quip: could not remove the oMLX probe directory: {error}");
        }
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
    probe: Option<ProbeGenerations>,
    router: Option<ProbeRouter>,
}

impl ProbeEngines for LlamaProbeEngines {
    type Session = RecallSession<LlamaOracle>;

    async fn start(
        &mut self,
        spec: EngineSpec,
    ) -> Result<StartedEngine<Self::Session>, OracleError> {
        let EnginePlan::Llama(plan) = &*self.plan else {
            return Err(OracleError::Backend("not a llama.cpp engine".into()));
        };
        if self.probe.is_none() {
            self.probe = Some(
                plan.begin_probe(&self.paths, &self.run_id)
                    .await
                    .map_err(backend)?,
            );
        }
        let probe = self.probe.as_ref().expect("probe directory");
        let router = plan
            .start_probe(
                probe,
                u32::try_from(spec.context_tokens).unwrap_or(u32::MAX),
                spec.partial_offload,
                self.gpus.clone(),
            )
            .await
            .map_err(|error| match error {
                ProbeStartError::Refused(refusal) => OracleError::Gpu(refusal),
                error => backend(error),
            })?;
        let oracle = router.oracle().map_err(backend)?;
        let pid = router.pid();
        let identity = engine_identity(pid, probe.directory());
        self.router = Some(router);
        Ok(StartedEngine {
            session: RecallSession::new(oracle, self.spec.clone()),
            identity,
            processes: Watched {
                engine: Some(pid),
                worker: None,
            },
        })
    }

    async fn stop(&mut self) {
        if let Some(mut router) = self.router.take()
            && let Err(error) = router.stop().await
        {
            eprintln!("quip: could not stop the llama.cpp probe router: {error}");
        }
        if let Some(probe) = self.probe.take()
            && let Err(error) = probe.finish()
        {
            eprintln!("quip: could not remove the llama.cpp probe directory: {error}");
        }
    }
}
