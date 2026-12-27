//! The Linux measurement (design section 5.5).

mod decode;
#[cfg(test)]
mod diagnostic;
#[cfg(test)]
mod forecast_tests;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod overlap;

use super::{
    DeferReason, End, EngineSpec, MeasureContext, Measured, Measurement, ProbeEngines,
    ProbeEstimate, ProbeResult, ProbeSampler, ProbeSession, SplitFacts, StepProgress, Stepped,
    Stepper, Watched, millis, prefill_rate, rate,
};
use crate::capacity::{
    OverheadPoint, PARTIAL_OFFLOAD_ALTERNATIVE, PlacementFacts, PlacementVerdict, PredictedLoad,
    ProbeAlternative, ProbeConditions, ProbeDevice, ProbeDeviceMemory, ProbeMeasurements,
    ProbeStep, ProbeStepKind, ProbeStepOutcome, QuantizationCandidate, VramFit, grouped,
    host::{LinuxRoot, eligibility::and_list, linux::CgroupLimit},
    plan::{
        GPU_CREEP_BYTES, GPU_RESERVE_BYTES, GRANULARITY, MIB, MINIMUM_CONTEXT, VramModel,
        plan_linux_instances,
        split::{LayerLayout, PipelineMode},
        vram::{DeviceLoad, free_for_limit},
    },
    probe::{
        Abort, Answer, Clock, GpuRefusal, LinuxContract, LinuxSample, LinuxWatch, LoadCosts,
        LoadMeter, LoadPrediction, OracleError, TimeBudget,
        contract::GATE_WINDOW,
        linux_start_gate,
        sample::GpuSample,
        search::{
            DeviceReading, DeviceTrack, LinuxLoad, LinuxPlan, LinuxSearch, LinuxSearchInputs,
            LoadPurpose, MAX_LINUX_LOADS, MAX_LINUX_VALIDATIONS, VALIDATION_MARGIN_TOKENS,
        },
    },
};
use std::{
    collections::BTreeMap,
    ops::Range,
    sync::{Arc, Mutex},
    time::Duration,
};

/// The largest output Linux plans: `min(32,768, C / 8)`.
const LINUX_MAX_OUTPUT_TOKENS: u64 = 32_768;
/// The partial-offload step loads at a multiple of this above the
/// ceiling.
const PARTIAL_OFFLOAD_STEP_TOKENS: u64 = 65_536;
const REPLY_SECONDS: u64 = 10;

/// The ordinary search can step down once. A fitted alternative or
/// explicit 1M trial only retries recall on its own worker.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trial {
    Ceiling,
    Lower,
    Fitted,
}

#[derive(Clone, Copy)]
enum Stage {
    Load(Duration),
    ShortRetry(u64),
    Validate,
    RecallRetry,
}

impl Trial {
    fn estimate(
        self,
        prompt: u64,
        stage: Stage,
        speed: u64,
        warm: u64,
        partial_limit: Option<u64>,
        budget: Duration,
    ) -> ProbeEstimate {
        let active = match stage {
            Stage::Load(_) => prompt, // Validation follows the load and warmup.
            Stage::ShortRetry(short) => short,
            Stage::Validate | Stage::RecallRetry => prompt,
        };
        let mut estimate = ProbeEstimate::new(active, speed, budget);
        match stage {
            Stage::Load(time) => estimate = estimate.loading(time.as_secs()),
            Stage::ShortRetry(_) => estimate.remaining.add(prompt, REPLY_SECONDS),
            Stage::Validate | Stage::RecallRetry => {}
        }
        estimate.remaining.add(0, REPLY_SECONDS);
        if !matches!(stage, Stage::RecallRetry) {
            estimate.retries.add(prompt, REPLY_SECONDS);
        }
        if self == Self::Fitted {
            return estimate;
        }

        let context = prompt + VALIDATION_MARGIN_TOKENS;
        let mut retry_context = context;
        if self == Self::Ceiling && context >= MINIMUM_CONTEXT + GRANULARITY {
            retry_context -= GRANULARITY;
            // One warm reload and up to two tries on the lower worker.
            estimate.retries.add(
                2 * (retry_context - VALIDATION_MARGIN_TOKENS),
                warm + 2 * REPLY_SECONDS,
            );
        }
        if let Some(limit) = partial_limit {
            let fitted = |ceiling| {
                partial_offload_context(ceiling, limit)
                    .map(|context| context - VALIDATION_MARGIN_TOKENS)
            };
            let normal = fitted(context);
            if let Some(tokens) = normal {
                estimate.remaining.add(tokens, warm + REPLY_SECONDS);
            }
            // The alternative runs once, above whichever ceiling passed.
            // Charge only the difference from the ordinary path.
            if let Some(tokens) = fitted(retry_context) {
                let extra = (2 * tokens).saturating_sub(normal.unwrap_or_default());
                let overhead = if normal.is_some() {
                    REPLY_SECONDS
                } else {
                    warm + 2 * REPLY_SECONDS
                };
                estimate.retries.add(extra, overhead);
            }
        }
        estimate
    }
}

/// The context `--allow-partial-offload` measures above the full-offload
/// `ceiling`: a third more, rounded up to a multiple of 65,536 and at most
/// the model limit, so 184,320 measures 262,144. `None` once the ceiling is
/// the model limit.
pub fn partial_offload_context(ceiling: u64, model_limit: u64) -> Option<u64> {
    let context = (ceiling.saturating_mul(4) / 3)
        .next_multiple_of(PARTIAL_OFFLOAD_STEP_TOKENS)
        .min(model_limit);
    (context > ceiling).then_some(context)
}

/// What a Linux measurement starts from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxProbeInputs {
    /// The VRAM model of the installed tier.
    pub model: VramModel,
    /// The model limit `L`.
    pub model_limit: u64,
    /// The installed tier, such as `Q3_K_M`.
    pub quantization: String,
    /// The planner's table of every tier.
    pub quantizations: Vec<QuantizationCandidate>,
    /// How much of the weights is in the page cache.
    pub prediction: LoadPrediction,
    /// The swap the last cold load caused, from the previous report.
    pub last_swap_out_bytes: Option<u64>,
    /// Every GPU is a qualified model. A measurement on a GPU that
    /// `allow_unqualified_gpu` accepted says so in its receipt's method.
    pub qualified_gpu: bool,
    /// `--allow-partial-offload`: after the full-offload ceiling, also
    /// measure the next context with llama.cpp's fit, which may put part of
    /// the model on the CPU, as an alternative the receipt does not apply.
    pub partial_offload: bool,
    /// The split by layers the probe's routers launch with across several
    /// GPUs; `None` on one GPU.
    pub split: Option<ProbeSplit>,
}

/// One model copy split by layers across several GPUs, as the probe's
/// routers launch it: the plan its preset carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeSplit {
    /// The weights' layer layout.
    pub layout: LayerLayout,
    /// The `tensor-split` counts, in CUDA order.
    pub counts: Vec<u32>,
    pub pipeline: PipelineMode,
    /// Each GPU, in CUDA order.
    pub devices: Vec<SplitGpu>,
}

/// One GPU of a [`ProbeSplit`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitGpu {
    pub uuid: String,
    /// Such as `GPU 1 (GPU-f3a81c52…)`.
    pub label: String,
    pub memory_total_mib: Option<u64>,
    /// The allocated blocks it holds, such as `20..40`.
    pub blocks: Range<u32>,
    /// What it holds with full offload, which sizes its share.
    pub load: DeviceLoad,
}

/// Failed probes leave no capacity report. Carry the reason for each
/// rejected validation into the run status without copying model output
/// or arbitrary backend errors into the journal.
pub(super) fn validation_failure(mut message: String, steps: &[ProbeStep]) -> String {
    use ProbeStepOutcome as Outcome;

    for step in steps {
        if step.outcome == Outcome::Passed {
            continue;
        }
        let Some(tokens) = step.context_tokens else {
            continue;
        };
        let reason = match step.outcome {
            Outcome::DecodeSlow => step.detail.as_deref().unwrap_or("decode slowed at depth"),
            // Recall, decode and memory guard details come from Quip.
            // Never copy the worker's error text into a failure reason.
            Outcome::RecallFailed => step.detail.as_deref().unwrap_or("recall failed"),
            Outcome::Spilled => "full GPU placement could not be verified",
            Outcome::LoadFailed => "the worker could not load the model",
            Outcome::ReserveShort => step
                .detail
                .as_deref()
                .unwrap_or("free memory fell below the reserve"),
            Outcome::Error => "the worker could not finish the validation request",
            _ => "validation stopped",
        };
        let phase = if step.kind == ProbeStepKind::Load {
            " during load"
        } else {
            ""
        };
        message.push_str(&format!(". At {} tokens{phase}, {reason}", grouped(tokens)));
    }
    message
}

/// Host floor shared by the trial and each real worker load. Assume the
/// entire model, cache and compute buffers might need host memory.
pub(crate) fn full_window_host_bytes(
    files: u64,
    overhead: u64,
    split: bool,
    cpu_projector: bool,
) -> Result<u64, &'static str> {
    use crate::capacity::plan::split::PipelineMode;
    use crate::capacity::probe::contract::LINUX_ABORT_AVAILABLE_KIB;
    if files == 0 {
        return Err("The 1M window needs verified model file sizes.");
    }
    // A partial fit cannot force pipeline parallelism off. Budget the
    // pinned graph inputs for all four copies on a split, just as the
    // loader does, even when the ordinary preset turns it off.
    let pipeline = if split {
        PipelineMode::On
    } else {
        PipelineMode::Off
    };
    let required = files
        .checked_add(overhead)
        .and_then(|total| total.checked_add(pipeline.host_bytes(quip_types::FULL_CONTEXT_TOKENS)))
        .and_then(|total| total.checked_add(LINUX_ABORT_AVAILABLE_KIB * 1024))
        .ok_or("The 1M host memory estimate is too large.")?;
    // Keep the CPU projector screen's host and cgroup floor, including
    // staging room. Never reduce a larger model estimate to this floor.
    Ok(if cpu_projector {
        required.max(71_680 * MIB)
    } else {
        required
    })
}

pub(crate) fn check_full_window_memory(
    required: u64,
    available_kib: Option<u64>,
) -> Result<(), String> {
    let available = available_kib
        .and_then(|value| value.checked_mul(1024))
        .ok_or("The 1M window needs a valid MemAvailable reading.")?;
    if available < required {
        return Err(format!(
            "The 1M window needs at least {} MiB of available host memory including the 8 GiB reserve. Only {} MiB are available",
            required.div_ceil(MIB),
            available / MIB
        ));
    }
    Ok(())
}

/// The trial router inherits the probe's cgroup. Each production worker
/// inherits the running router's group, which may have changed since launch.
pub(crate) async fn admit_full_window_load(
    required: u64,
    available_kib: Option<u64>,
    root: &LinuxRoot,
    pid: u32,
) -> Result<(), String> {
    check_full_window_memory(required, available_kib)?;
    let root = root.clone();
    let room = match tokio::task::spawn_blocking(move || root.cgroup_headroom(pid)).await {
        Ok(Ok(room)) => room,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::Unsupported => {
            return Err("Quip cannot verify cgroup v1 memory limits for the 1M window. Use a smaller window or run with the cgroup v2 memory controller.".into());
        }
        _ => {
            return Err(
                "The 1M window needs readable Linux cgroup memory limits and usage.".into(),
            );
        }
    };
    if let CgroupLimit::Bytes(available) = room
        && available < required
    {
        return Err(format!(
            "The 1M window needs at least {} MiB including the 8 GiB reserve. The Linux cgroup has only {} MiB available.",
            required.div_ceil(MIB),
            available / MIB
        ));
    }
    Ok(())
}

/// Preserve the lowest sampled headroom separately from idle and post-load
/// memory. A worker can use more during warmup or prefill.
fn record_headroom(step: &mut ProbeStep, watch: &LinuxWatch) {
    let summary = watch.summary();
    step.min_gpu_free_bytes = watch
        .min_device_free_mib()
        .map(|mib| mib.saturating_mul(MIB));
    step.min_host_available_bytes = summary.available_kib.map(|s| s.min.saturating_mul(1024));
}

/// Measures a GPU's ceiling with probe llama.cpp routers, one load each.
pub struct LinuxMeasurement<E: ProbeEngines, S> {
    engines: E,
    sampler: Arc<Mutex<S>>,
    clock: Arc<dyn Clock>,
    inputs: LinuxProbeInputs,
    /// Allocation ceilings in the same CUDA order as the sampler.
    limits_mib: Vec<Option<u64>>,
    pub(super) linux: LinuxRoot,
    state: LinuxState<E::Session>,
    // Outlives the run. The controller owns recovery once a stop fails.
    shutdown_pending: bool,
}

/// What one run has measured so far. Every run starts from a new one, so a
/// measurement used again keeps nothing of an earlier run.
struct LinuxState<Session> {
    session: Option<Session>,
    processes: Watched,
    /// The context of the load that runs.
    loaded_at: Option<u64>,
    /// Timing and token counts from the running load's short request.
    shallow: Option<Answer>,
    /// Applies only to the current load. A fitted worker always starts
    /// with the usual comparison, even after a calibrated ceiling.
    decode: decode::Rule,
    /// Each GPU's free memory with no Quip worker, in CUDA order: the
    /// lowest over the start gate.
    free_idle: Vec<u64>,
    steps: Vec<ProbeStep>,
    costs: LoadCosts,
    loads: u32,
    progress: u32,
    progress_steps: u32,
    notice: Option<String>,
}

impl<Session> LinuxState<Session> {
    fn new(progress_steps: u32) -> Self {
        Self {
            session: None,
            processes: Watched::default(),
            loaded_at: None,
            shallow: None,
            decode: decode::Rule::Ratio,
            free_idle: Vec::new(),
            steps: Vec::new(),
            costs: LoadCosts::default(),
            loads: 0,
            progress: 0,
            progress_steps,
            notice: None,
        }
    }
}

impl<E, S> LinuxMeasurement<E, S>
where
    E: ProbeEngines,
    S: ProbeSampler<Sample = LinuxSample> + 'static,
{
    pub fn new(engines: E, sampler: S, clock: Arc<dyn Clock>, inputs: LinuxProbeInputs) -> Self {
        Self {
            engines,
            sampler: Arc::new(Mutex::new(sampler)),
            clock,
            limits_mib: vec![None; inputs.split.as_ref().map_or(1, |split| split.devices.len())],
            inputs,
            linux: LinuxRoot::system(),
            state: LinuxState::new(Self::STEPS),
            shutdown_pending: false,
        }
    }

    pub(crate) fn with_limits(mut self, limits_mib: Vec<Option<u64>>) -> Self {
        self.limits_mib = limits_mib;
        self
    }

    pub fn engines(&self) -> &E {
        &self.engines
    }

    pub(crate) fn engines_mut(&mut self) -> &mut E {
        &mut self.engines
    }

    /// The GPUs the probe measures on.
    fn gpus(&self) -> usize {
        self.inputs
            .split
            .as_ref()
            .map_or(1, |split| split.devices.len())
    }

    /// The GPU, or for a split the GPUs, as a step's text names where the
    /// model loaded.
    fn gpu_noun(&self) -> &'static str {
        if self.inputs.split.is_some() {
            "GPUs"
        } else {
            "GPU"
        }
    }

    /// The label of a split's GPU `index`; `None` on one GPU.
    fn label(&self, index: usize) -> Option<&str> {
        let split = self.inputs.split.as_ref()?;
        Some(split.devices.get(index)?.label.as_str())
    }

    /// Each GPU's free memory and the worker's memory on it in `sample`,
    /// in bytes and CUDA order: the worker's compute process when the
    /// driver reports its memory, else the free memory it took since the
    /// start gate. A GPU the sample lacks reads as unknown.
    fn readings(&self, sample: &LinuxSample) -> Vec<(Option<u64>, Option<u64>)> {
        let gpus = sample.gpu_samples();
        self.state
            .free_idle
            .iter()
            .enumerate()
            .map(|(index, idle)| {
                let gpu = gpus.get(index);
                let free = gpu
                    .and_then(|gpu| gpu.free_mib)
                    .map(|mib| mib.saturating_mul(MIB));
                let vram = free.map(|free| {
                    gpu.and_then(GpuSample::owned_mib)
                        .filter(|mib| *mib > 0)
                        .map_or(idle.saturating_sub(free), |mib| mib.saturating_mul(MIB))
                });
                (free, vram)
            })
            .collect()
    }

    /// The gate, at most four loads, and two validations.
    const STEPS: u32 = 1 + MAX_LINUX_LOADS + MAX_LINUX_VALIDATIONS;

    /// The steps, with a load and a validation more for partial offload.
    fn steps(&self) -> u32 {
        Self::STEPS + if self.inputs.partial_offload { 2 } else { 0 }
    }

    fn estimate(
        &self,
        stepper: &Stepper<S>,
        trial: Trial,
        prompt: u64,
        stage: Stage,
    ) -> ProbeEstimate {
        // Fitting can move work onto the CPU. Use this worker's own
        // warmup, or wait for live counters if there is no usable rate.
        let speed = if trial == Trial::Fitted {
            rate(self.state.shallow.as_ref().and_then(prefill_rate)).unwrap_or_default()
        } else if !self.inputs.qualified_gpu {
            0
        } else if self.inputs.split.is_some() {
            4_200
        } else {
            7_000
        };
        trial.estimate(
            prompt,
            stage,
            u64::from(speed),
            self.state.costs.estimate(PredictedLoad::Warm).as_secs(),
            self.inputs
                .partial_offload
                .then_some(self.inputs.model_limit),
            stepper.budget.remaining(),
        )
    }

    fn progress(
        &mut self,
        cx: &mut MeasureContext<'_>,
        detail: String,
        eta: Option<Duration>,
        estimate: Option<ProbeEstimate>,
    ) {
        self.state.progress = (self.state.progress + 1).min(self.state.progress_steps);
        self.update_progress(cx, detail, eta, estimate);
    }

    fn update_progress(
        &mut self,
        cx: &mut MeasureContext<'_>,
        detail: String,
        eta: Option<Duration>,
        estimate: Option<ProbeEstimate>,
    ) {
        cx.recorder.progress(StepProgress {
            step: self.state.progress,
            steps: self.state.progress_steps,
            detail,
            eta,
            estimate,
            notice: self.state.notice.take(),
        });
    }

    async fn stop_engine(&mut self, cx: &mut MeasureContext<'_>) -> Result<(), End> {
        let unconfirmed = || End::Failed("Quip could not confirm that the probe stopped.".into());
        if self.shutdown_pending {
            return Err(unconfirmed());
        }
        self.state.loaded_at = None;
        self.state.shallow = None;
        self.state.decode = decode::Rule::Ratio;
        // Simultaneous recall consumes its session. The journaled router
        // still belongs to this run until checked_stop confirms its exit.
        let router = std::mem::take(&mut self.state.processes).engine;
        let started = self.state.session.take().is_some() || router.is_some();
        if started || self.engines.has_pending_engine() {
            // Startup can fail before handing back a session. Remember
            // any recording error, but always try to stop the router.
            let recorded = if !started && let Some(identity) = self.engines.pending_identity() {
                cx.recorder.engine(Some(identity))
            } else {
                Ok(())
            };
            let notice = self.state.notice.take();
            self.update_progress(cx, "Stopping the probe engine".into(), None, None);
            self.state.notice = notice;
            // A cancellation during stop also needs explicit recovery. Never
            // retry implicitly or discard the last known process identity.
            self.shutdown_pending = true;
            if !self.engines.checked_stop().await {
                return Err(unconfirmed());
            }
            self.shutdown_pending = false;
            // A later launch must never inherit this router's identity
            // on disk, even if the next measurement is optional.
            let cleared = cx.recorder.engine(None);
            recorded.and(cleared).map_err(End::record)?;
        }
        Ok(())
    }

    /// What the load at `context` costs: the first as `fincore` predicts,
    /// the rest from the page cache it filled.
    fn prediction(&self) -> LoadPrediction {
        if self.state.loads == 0 {
            self.inputs.prediction.clone()
        } else {
            LoadPrediction {
                file_bytes: self.inputs.prediction.file_bytes,
                resident_bytes: Some(self.inputs.prediction.file_bytes),
                unknown: None,
            }
        }
    }

    async fn abort_load(
        &mut self,
        cx: &mut MeasureContext<'_>,
        mut step: ProbeStep,
        watch: LinuxWatch,
        abort: Abort,
    ) -> Result<LinuxLoad, End> {
        step.linux_usage = Some(watch.into_usage());
        step.outcome = abort.outcome();
        step.detail = Some(abort.to_string());
        self.state.steps.push(step);
        self.stop_engine(cx).await?;
        match abort {
            Abort::GpuReserve { .. } | Abort::GpuLimit { .. } => Ok(LinuxLoad::Failed),
            abort => Err(deferral(&abort, self.gpus())),
        }
    }

    /// Start a router at `context`, load the model and measure the
    /// worker's VRAM and the GPU's free memory after the short request.
    /// A load passes only when its placement was verified entirely on the
    /// GPU (design section 5.5a), except the partial-offload step's, whose
    /// router lets llama.cpp fit the model; `expected_vram` is what the
    /// search predicted for it.
    async fn load(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        context: u64,
        purpose: LoadPurpose,
        expected_vram: u64,
        trial: Trial,
    ) -> Result<LinuxLoad, End> {
        self.stop_engine(cx).await?;
        if cx.cancel.is_cancelled() || stepper.budget.exhausted() {
            return Err(End::interrupted(&cx.cancel));
        }
        let prediction = self.prediction();
        let eta = self.state.costs.estimate(prediction.kind());
        // A refit point doesn't predict the next ceiling. A fitted
        // worker's throughput is unknown until it answers the warmup.
        let estimate = (!matches!(
            purpose,
            LoadPurpose::SecondPoint | LoadPurpose::PartialOffload
        ))
        .then(|| {
            self.estimate(
                stepper,
                trial,
                context - VALIDATION_MARGIN_TOKENS,
                Stage::Load(eta),
            )
        });
        self.progress(
            cx,
            format!(
                "Loading at {} tokens ({})",
                grouped(context),
                purpose.as_str()
            ),
            Some(eta),
            estimate,
        );
        let partial = purpose == LoadPurpose::PartialOffload;
        let spec = EngineSpec {
            mac_rows: None,
            context_tokens: context,
            instances: 1,
            ple_ssd_offload: false,
            partial_offload: partial,
            kv_cache: cx.kv_cache,
        };
        // The Linux launcher can wait for leases and GPU admission. After
        // spawning it hands ownership back without another suspension.
        let started = tokio::select! {
            biased;
            _ = cx.cancel.cancelled() => return Err(End::Cancelled),
            result = self.engines.start(spec) => result,
        };
        let started = started.map_err(|error| refused_start(error, self.gpus()))?;
        let recorded = cx.recorder.engine(started.identity.clone());
        stepper.watch(started.processes);
        self.state.processes = started.processes;
        self.state.session = Some(started.session);
        recorded.map_err(End::record)?;
        let ready = tokio::select! {
            biased;
            _ = cx.cancel.cancelled() => return Err(End::Cancelled),
            result = self.engines.wait_ready() => result,
        };
        ready.map_err(|error| refused_start(error, self.gpus()))?;
        if cx.cancel.is_cancelled() || stepper.budget.exhausted() {
            return Err(End::interrupted(&cx.cancel));
        }

        let baseline = stepper.sample().await;
        let meter = LoadMeter::start(prediction, baseline.clone());
        // The ordinary search judges the free memory left after a load.
        // A 1M trial must keep the reserve through loading and warmup too.
        let contract = if cx.full_context {
            LinuxContract::V1
        } else {
            LinuxContract { reserve_mib: 0 }
        };
        let mut watch = LinuxWatch::new(contract, baseline).with_limits(&self.limits_mib);
        let Some(session) = self.state.session.as_mut() else {
            return Ok(LinuxLoad::Failed);
        };
        session.observe_prompt(cx.recorder.prompt_observer());
        let stepped = stepper.step(&mut watch, session.load()).await;
        self.state.loads += 1;
        let mut step = ProbeStep::new(ProbeStepKind::Load, ProbeStepOutcome::Passed);
        step.context_tokens = Some(context);
        match stepped {
            Stepped::Done(Ok(loaded)) => {
                self.state.processes.worker = loaded.worker_pid;
                stepper.watch_loaded(self.state.processes, session.loaded_worker());
                let after = stepper.sample().await;
                // Worker discovery can be the first reading to see pressure
                // or a competing job. Check it before pricing this load.
                if let Some(abort) = watch.observe(after.clone()) {
                    return self.abort_load(cx, step, watch, abort).await;
                }
                if cx.cancel.is_cancelled() || stepper.budget.exhausted() {
                    return Err(End::interrupted(&cx.cancel));
                }
                let cost = meter.finish(&after);
                cost.record(&mut step);
                self.state.costs.record(&cost);
                let readings = self.readings(&after);
                let free: Option<u64> = readings.iter().map(|(free, _)| *free).sum();
                let vram: Option<u64> = readings.iter().map(|(_, vram)| *vram).sum();
                let split = self.inputs.split.is_some();
                if split {
                    step.device_memory = readings
                        .iter()
                        .enumerate()
                        .map(|(index, (free, vram))| {
                            let row = loaded.device_memory.get(index);
                            ProbeDeviceMemory {
                                cuda_index: index as u32,
                                model: row.and_then(|row| row.model),
                                context: row.and_then(|row| row.context),
                                compute: row.and_then(|row| row.compute),
                                worker_mib: vram.map(|bytes| bytes / MIB),
                                free_mib: free.map(|bytes| bytes / MIB),
                            }
                        })
                        .collect();
                    step.host_compute = loaded.host_compute;
                }
                // A session that verified no placement is unknown.
                let mut placement = loaded.placement.unwrap_or(PlacementFacts {
                    verdict: PlacementVerdict::Unknown,
                    signals: Vec::new(),
                    worker_vram_bytes: None,
                    expected_vram_bytes: None,
                    rss_file_bytes: None,
                    gpu_free_bytes: None,
                });
                if let Some(vram) = vram {
                    placement.worker_vram_bytes.get_or_insert(vram);
                }
                placement.expected_vram_bytes.get_or_insert(expected_vram);
                // A split's free memory is each GPU's, in its device rows.
                if !split {
                    placement.gpu_free_bytes = free.or(placement.gpu_free_bytes);
                }
                let verdict = placement.verdict;
                step.placement = Some(placement);
                if cx.full_context {
                    record_headroom(&mut step, &watch);
                    step.effective_context_tokens = loaded.effective_context_tokens;
                    if loaded.effective_context_tokens != Some(context) {
                        let actual = match loaded.effective_context_tokens {
                            Some(n) => format!("{} tokens", grouped(n)),
                            None => "no context size".into(),
                        };
                        return Err(End::Failed(format!(
                            "The llama.cpp worker reported {actual}. The 1M trial needs {} tokens including room for a 32,768-token reply.",
                            grouped(context)
                        )));
                    }
                }
                step.linux_usage = Some(watch.into_usage());
                if partial
                    && cx.full_context
                    && readings
                        .iter()
                        .any(|(free, _)| free.is_none_or(|free| free < GPU_RESERVE_BYTES))
                {
                    step.outcome = ProbeStepOutcome::Error;
                    step.detail =
                        Some("The 1M trial could not confirm 1,024 MiB of free GPU memory.".into());
                    self.state.steps.push(step);
                    self.stop_engine(cx).await?;
                    return Ok(LinuxLoad::Failed);
                }
                if partial {
                    // Placement is what this step measures, not a failure.
                    step.prefill_tokens_per_second = rate(prefill_rate(&loaded.warmup));
                    step.first_token_ms = loaded.warmup.first_token.map(millis);
                    step.decode_tokens_per_second = rate(loaded.warmup.decode_tokens_per_second());
                    self.state.steps.push(step);
                    self.state.loaded_at = Some(context);
                    self.state.shallow = Some(loaded.warmup);
                    return Ok(LinuxLoad::Measured(
                        readings
                            .iter()
                            .map(|(free, vram)| DeviceReading {
                                vram_bytes: vram.unwrap_or_default(),
                                free_bytes: free.unwrap_or_default(),
                            })
                            .collect(),
                    ));
                }
                if verdict != PlacementVerdict::Full {
                    // In the probe, anything other than a load verified
                    // entirely on the GPU fails the load.
                    step.outcome = ProbeStepOutcome::Spilled;
                    step.detail = Some(if verdict == PlacementVerdict::Spilled {
                        "llama.cpp loaded part of the model on the CPU".into()
                    } else {
                        format!(
                            "Quip could not confirm that the model loaded entirely on the {}",
                            self.gpu_noun()
                        )
                    });
                    self.state.steps.push(step);
                    self.stop_engine(cx).await?;
                    return Ok(LinuxLoad::Failed);
                }
                let measured: Option<Vec<DeviceReading>> = readings
                    .iter()
                    .map(|(free, vram)| {
                        Some(DeviceReading {
                            vram_bytes: (*vram)?,
                            free_bytes: (*free)?,
                        })
                    })
                    .collect();
                let Some(measured) = measured else {
                    self.state.steps.push(step);
                    let unread = readings
                        .iter()
                        .position(|(free, _)| free.is_none())
                        .unwrap_or_default();
                    return Err(End::Failed(match self.label(unread) {
                        Some(label) => {
                            format!("the free memory of {label} could not be read after the load")
                        }
                        None => "the GPU's free memory could not be read after the load".into(),
                    }));
                };
                step.first_token_ms = loaded.warmup.first_token.map(millis);
                step.decode_tokens_per_second = rate(loaded.warmup.decode_tokens_per_second());
                if measured
                    .iter()
                    .any(|reading| reading.free_bytes < GPU_RESERVE_BYTES + GPU_CREEP_BYTES)
                {
                    step.outcome = ProbeStepOutcome::ReserveShort;
                }
                for (index, (reading, limit)) in measured.iter().zip(&self.limits_mib).enumerate() {
                    if let Some(limit) = *limit
                        && reading.vram_bytes > DeviceReading::allocation(limit)
                    {
                        step.outcome = ProbeStepOutcome::ReserveShort;
                        step.detail = Some(format!(
                            "{} needs {} MiB within the {} MiB limit, including {} MiB for growth.",
                            self.label(index).unwrap_or("The GPU"),
                            grouped(
                                reading
                                    .vram_bytes
                                    .saturating_add(GPU_CREEP_BYTES)
                                    .div_ceil(MIB)
                            ),
                            grouped(limit),
                            grouped(GPU_CREEP_BYTES / MIB)
                        ));
                        break;
                    }
                }
                // The fitted path returned earlier. Inspect the original
                // memory report including its row count and CUDA indices.
                self.state.decode =
                    decode::Rule::ordinary(&self.inputs, cx.profile, &step, &loaded.device_memory);
                if self.state.decode == decode::Rule::Split {
                    record_answer(&mut step, &loaded.warmup);
                }
                self.state.steps.push(step);
                self.state.loaded_at = Some(context);
                self.state.shallow = Some(loaded.warmup);
                Ok(LinuxLoad::Measured(measured))
            }
            Stepped::Done(Err(error)) => {
                step.linux_usage = Some(watch.into_usage());
                step.detail = Some(error.to_string());
                // A split that fit only without pipeline parallelism did not
                // fit: the search fails the load and never refits from it.
                step.pipeline_fell_back = error == OracleError::PipelineFellBack;
                let end = match &error {
                    OracleError::Gpu(GpuRefusal::ForeignCompute { .. }) => {
                        Some(foreign(&error, self.gpus()))
                    }
                    OracleError::Gpu(GpuRefusal::HostMemory { .. }) => Some(End::Deferred(
                        DeferReason::MemoryPressure,
                        error.to_string(),
                    )),
                    OracleError::Placement { facts, .. } => {
                        step.outcome = ProbeStepOutcome::Spilled;
                        let mut facts = facts.clone();
                        facts.expected_vram_bytes.get_or_insert(expected_vram);
                        step.placement = Some(facts);
                        None
                    }
                    OracleError::LoadFailed { .. }
                    | OracleError::OutOfMemory(_)
                    | OracleError::PipelineFellBack
                    | OracleError::LoadTimeout { .. }
                    | OracleError::Evicted
                    | OracleError::WorkerExited { .. } => {
                        step.outcome = ProbeStepOutcome::LoadFailed;
                        None
                    }
                    _ => Some(End::Failed(format!(
                        "the load at {} tokens failed: {error}",
                        grouped(context)
                    ))),
                };
                if end.is_some() {
                    step.outcome = ProbeStepOutcome::Error;
                }
                self.state.steps.push(step);
                self.stop_engine(cx).await?;
                end.map_or(Ok(LinuxLoad::Failed), Err)
            }
            Stepped::Aborted { abort, .. } => self.abort_load(cx, step, watch, abort).await,
            Stepped::Cancelled => Err(End::Cancelled),
            Stepped::OutOfTime => Err(End::OutOfTime),
        }
    }

    /// Validate the running load at `context`: a prompt of `C - 1,024`
    /// tokens that recalls the markers, meets this load's decode floor
    /// and keeps the reserve throughout.
    /// The separate 1M trial measures a short natural reply. Its rate
    /// is recorded but cannot be compared to a fixed-length benchmark.
    async fn validate(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        context: u64,
        trial: Trial,
    ) -> Result<bool, End> {
        let prompt = if cx.full_context {
            quip_types::FULL_CONTEXT_MAX_INPUT
        } else {
            context - VALIDATION_MARGIN_TOKENS
        };
        // CPU placement can make the GPU-only prefill estimate several
        // times too fast. Use the fitted worker's own warmup for this
        // trial. An unmeasured worker has no useful time estimate.
        let prefill = if cx.full_context {
            self.state
                .steps
                .last()
                .filter(|step| step.kind == ProbeStepKind::Load)
                .and_then(|step| step.prefill_tokens_per_second)
                .filter(|speed| *speed > 0)
        } else if self.state.decode == decode::Rule::Split {
            Some(4_200)
        } else {
            Some(7_000)
        };
        // A CPU-heavy warmup can be much slower than the sustained
        // prefill. Omit estimates beyond the trial's hard deadline.
        let eta = prefill
            .map(|speed| {
                Duration::from_secs_f64(prompt as f64 / f64::from(speed) + REPLY_SECONDS as f64)
            })
            .filter(|eta| !cx.full_context || *eta <= stepper.budget.remaining());
        let validating = format!("Validating {} tokens", grouped(context));
        if let Some((step, retry)) = self
            .state
            .decode
            .rejected_warmup(self.state.shallow.as_ref(), context)
        {
            let short = step.prompt_tokens.unwrap_or_default();
            self.state.steps.push(step);
            if !retry {
                return Ok(false);
            }
            self.progress(
                cx,
                "Retrying short recall with fresh markers".into(),
                eta,
                Some(self.estimate(stepper, trial, prompt, Stage::ShortRetry(short))),
            );
            let Some((mut step, answer)) = self
                .validation_request(stepper, cx, context, ProbeStepKind::Calibrate, 0)
                .await?
            else {
                return Ok(false);
            };
            let passed = decode::check_retry(&mut step, &answer);
            self.state.steps.push(step);
            if !passed {
                return Ok(false);
            }
            self.state.shallow = Some(answer);
            self.update_progress(
                cx,
                validating,
                eta,
                Some(self.estimate(stepper, trial, prompt, Stage::Validate)),
            );
        } else {
            self.progress(
                cx,
                validating,
                eta,
                Some(self.estimate(stepper, trial, prompt, Stage::Validate)),
            );
        }

        for attempt in 0..2 {
            let Some((mut step, answer)) = self
                .validation_request(stepper, cx, context, ProbeStepKind::Validate, prompt)
                .await?
            else {
                return Ok(false);
            };
            if let Some(reason) = answer.recall_failure() {
                step.outcome = ProbeStepOutcome::RecallFailed;
                step.detail = Some(self.state.decode.recall_detail(&answer, reason));
                self.state.steps.push(step);
                if attempt == 0 {
                    self.update_progress(
                        cx,
                        format!("Retrying recall at {} tokens", grouped(context)),
                        eta,
                        Some(self.estimate(stepper, trial, prompt, Stage::RecallRetry)),
                    );
                }
                continue;
            }
            let holds = cx.full_context
                || self.state.decode.check(
                    &mut step,
                    self.state.shallow.as_ref(),
                    &answer,
                    context,
                );
            self.state.steps.push(step);
            return Ok(holds);
        }
        Ok(false)
    }

    /// Both halves of a retry use the original session, guard and deadline.
    async fn validation_request(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        context: u64,
        kind: ProbeStepKind,
        prompt: u64,
    ) -> Result<Option<(ProbeStep, Answer)>, End> {
        let mut watch = LinuxWatch::new(LinuxContract::V1, stepper.sample().await)
            .with_limits(&self.limits_mib);
        let started = self.clock.now();
        let Some(session) = self.state.session.as_mut() else {
            return Ok(None);
        };
        let mode = if cx.full_context {
            super::RecallMode::FullContext
        } else {
            super::RecallMode::Benchmark
        };
        session.observe_prompt(cx.recorder.prompt_observer());
        let stepped = stepper.step(&mut watch, session.ask(prompt, mode)).await;
        let mut step = ProbeStep::new(kind, ProbeStepOutcome::Passed);
        step.context_tokens = Some(context);
        step.prompt_tokens = (prompt != 0).then_some(prompt);
        step.duration_ms = Some(millis(self.clock.now().saturating_sub(started)));
        if cx.full_context && matches!(&stepped, Stepped::Done(Ok(_))) {
            record_headroom(&mut step, &watch);
        }
        step.linux_usage = Some(watch.into_usage());
        match stepped {
            Stepped::Done(Ok(answer)) => {
                record_answer(&mut step, &answer);
                if cx.full_context {
                    step.full_context = Some(super::full_context_usage(&answer)?);
                }
                Ok(Some((step, answer)))
            }
            Stepped::Done(Err(error)) => {
                step.detail = Some(error.to_string());
                step.outcome = ProbeStepOutcome::Error;
                self.state.steps.push(step);
                match error {
                    OracleError::Gpu(GpuRefusal::ForeignCompute { .. }) => {
                        Err(foreign(&error, self.gpus()))
                    }
                    OracleError::OutOfMemory(_)
                    | OracleError::WorkerExited { .. }
                    | OracleError::Evicted
                    | OracleError::Disconnected => {
                        self.stop_engine(cx).await?;
                        Ok(None)
                    }
                    error => Err(End::Failed(format!(
                        "the validation at {} tokens failed: {error}",
                        grouped(context)
                    ))),
                }
            }
            Stepped::Aborted { abort, stop_engine } => {
                step.outcome = abort.outcome();
                step.detail = Some(abort.to_string());
                self.state.steps.push(step);
                if stop_engine {
                    self.stop_engine(cx).await?;
                }
                match abort {
                    Abort::GpuReserve { .. } | Abort::GpuLimit { .. } => Ok(None),
                    abort => Err(deferral(&abort, self.gpus())),
                }
            }
            Stepped::Cancelled => Err(End::Cancelled),
            Stepped::OutOfTime => Err(End::OutOfTime),
        }
    }

    /// With `--allow-partial-offload`, load the context above the
    /// full-offload `ceiling` that `partial_offload_context` names with
    /// llama.cpp's fit and validate it as the ceiling was. The result is an
    /// alternative the receipt does not apply; whatever stops the step
    /// other than a cancel is said in it instead of ending the run, whose
    /// ceiling is already measured. `deep` is the ceiling's decode at
    /// depth.
    async fn partial_offload(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        ceiling: u64,
        deep: Option<f64>,
    ) -> Result<Option<ProbeAlternative>, End> {
        let Some(context) = partial_offload_context(ceiling, self.inputs.model_limit) else {
            return Ok(None);
        };
        let tokens = grouped(context);
        let measured = async {
            let load = self
                .load(
                    stepper,
                    cx,
                    context,
                    LoadPurpose::PartialOffload,
                    0,
                    Trial::Fitted,
                )
                .await?;
            if !matches!(load, LinuxLoad::Measured(_)) {
                return Ok(format!("{tokens} did not load"));
            }
            if !self.validate(stepper, cx, context, Trial::Fitted).await? {
                let why = self
                    .state
                    .steps
                    .last()
                    .and_then(|step| step.detail.clone())
                    .map(|detail| format!(" ({detail})"))
                    .unwrap_or_default();
                return Ok(format!("{tokens} failed its validation{why}"));
            }
            let spilled = self
                .state
                .steps
                .iter()
                .rev()
                .find(|step| {
                    step.kind == ProbeStepKind::Load && step.context_tokens == Some(context)
                })
                .and_then(|step| step.placement.as_ref())
                .is_none_or(|placement| placement.verdict != PlacementVerdict::Full);
            let decode = self
                .state
                .steps
                .last()
                .and_then(|step| step.decode_tokens_per_second);
            let mut text = format!("{tokens} passed, recall exact");
            if let Some(decode) = decode {
                text.push_str(&format!(", decode {decode} tokens/s at depth"));
                if let Some(deep) = deep.filter(|deep| *deep > 0.0) {
                    let change = (f64::from(decode) / deep - 1.0) * 100.0;
                    text.push_str(&format!(
                        " ({}{:.0}%)",
                        if change < 0.0 { "−" } else { "+" },
                        change.abs()
                    ));
                }
            }
            if !spilled {
                text.push_str("; the load still fit entirely on the ");
                text.push_str(self.gpu_noun());
            }
            Ok(text)
        }
        .await;
        self.stop_engine(cx).await?;
        let text = match measured {
            Ok(text) => text,
            Err(end @ (End::Cancelled | End::Record(_))) => return Err(end),
            Err(End::OutOfTime) => "not measured: the probe's time budget ran out".into(),
            Err(End::Deferred(_, detail) | End::Failed(detail)) => {
                format!("not measured: {detail}")
            }
        };
        Ok(Some(ProbeAlternative {
            instances: None,
            ple_ssd_offload: None,
            quantization: Some(self.inputs.quantization.clone()),
            available: false,
            measured: true,
            context_tokens: Some(context),
            reason: Some(format!("{PARTIAL_OFFLOAD_ALTERNATIVE}: {text}")),
            resident_bytes: None,
        }))
    }

    fn record_points(
        &self,
        cx: &mut MeasureContext<'_>,
        search: &LinuxSearch,
        measured_at_ms: u64,
    ) -> Result<(), End> {
        cx.recorder
            .measurements(ProbeMeasurements {
                profile_digest: cx.profile.digest(),
                measured_at_ms,
                calibrations: Vec::new(),
                vram: search.points(),
            })
            .map_err(End::record)
    }

    async fn start_gate(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
    ) -> Result<Vec<LinuxSample>, End> {
        if self.limits_mib.len() != self.gpus() {
            return Err(End::Failed(
                "The GPU memory limits do not match the probe devices.".into(),
            ));
        }
        let checking = if self.inputs.split.is_some() {
            "Checking that the GPUs are idle"
        } else {
            "Checking that the GPU is idle"
        };
        self.progress(cx, checking.into(), None, None);
        let gate = stepper
            .collect(GATE_WINDOW)
            .await
            .ok_or_else(|| End::interrupted(&cx.cancel))?;
        linux_start_gate(&gate, cx.trigger, &self.inputs.prediction)
            .map_err(|refusal| End::gate(&refusal))?;
        Ok(gate)
    }

    async fn run(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
    ) -> Result<ProbeResult, End> {
        let split = self.inputs.split.is_some();
        let gpus = self.gpus();
        let gate = self.start_gate(stepper, cx).await?;
        let mut free_idle = Vec::with_capacity(gpus);
        for index in 0..gpus {
            let Some(free_mib) = gate
                .iter()
                .filter_map(|sample| sample.gpu_samples().get(index)?.free_mib)
                .min()
            else {
                return Err(End::Failed(match self.label(index) {
                    Some(label) => format!("the free memory of {label} could not be read"),
                    None => "the GPU's free memory could not be read".into(),
                }));
            };
            free_idle.push(free_mib.saturating_mul(MIB));
        }
        self.state.free_idle = free_idle;

        if cx.full_context {
            // The explicit trial is independent of the normal VRAM search.
            // A smaller load cannot qualify this request.
            let context = quip_types::FULL_CONTEXT_TOKENS;
            if self.inputs.model_limit < context {
                return Err(End::Failed(
                    "This model cannot serve a 1,048,576-token window.".into(),
                ));
            }
            if cx.kv_cache == crate::capacity::elastic::KvCache::Q8 && !self.inputs.qualified_gpu {
                return Err(End::Failed(
                    "The q8_0 full-context trial needs a qualified GPU.".into(),
                ));
            }
            let required = full_window_host_bytes(
                self.inputs.prediction.file_bytes,
                self.inputs.model.overhead.bytes(context),
                gpus > 1,
                crate::engine::llama::cpu_projector_trial(&cx.profile.model, cx.kv_cache),
            )
            .map_err(|reason| End::Failed(reason.into()))?;
            admit_full_window_load(
                required,
                stepper.sample().await.available_kib(),
                &self.linux,
                std::process::id(),
            )
            .await
            .map_err(End::Failed)?;
            let load = self
                .load(
                    stepper,
                    cx,
                    context,
                    LoadPurpose::PartialOffload,
                    0,
                    Trial::Fitted,
                )
                .await?;
            if !matches!(load, LinuxLoad::Measured(_))
                || !self.validate(stepper, cx, context, Trial::Fitted).await?
            {
                let detail = self
                    .state
                    .steps
                    .last()
                    .and_then(|s| s.detail.as_deref())
                    .unwrap_or("load or recall failed");
                return Err(End::Failed(format!("The 1M trial failed. {detail}")));
            }
            // A completed answer can win the select before the next
            // budget tick. Never qualify an answer past the hard limit.
            if stepper.budget.exhausted() {
                return Err(End::OutOfTime);
            }
            // The fit determines actual placement. Keep measured memory
            // per GPU, without claiming the ordinary preset's layer split.
            return Ok(ProbeResult::full_context(
                false,
                Some(self.inputs.quantization.clone()),
                std::mem::take(&mut self.state.steps),
                ProbeConditions {
                    gpu_free_bytes: (gpus == 1).then_some(self.state.free_idle[0]),
                    ..Default::default()
                },
            ));
        }
        let inputs = LinuxSearchInputs {
            model: self.inputs.model,
            model_limit: self.inputs.model_limit,
            devices: self
                .state
                .free_idle
                .iter()
                .enumerate()
                .map(|(index, free)| DeviceTrack {
                    label: self.label(index).map(str::to_owned),
                    free_bytes: *free,
                    share: self
                        .inputs
                        .split
                        .as_ref()
                        .map(|split| split.devices[index].load),
                })
                .collect(),
            layout: self.inputs.split.as_ref().map(|split| split.layout),
        };
        let reused = cx
            .reusable
            .as_ref()
            .map(|measurements| (measurements.vram.clone(), measurements.measured_at_ms));
        let (points, measured_at_ms) = match &reused {
            Some((points, at)) if !points.is_empty() => (points.as_slice(), *at),
            _ => (&[][..], crate::now_ms()),
        };
        let mut search = LinuxSearch::resume_with_limits(inputs, points, &self.limits_mib);
        let plan = LinuxPlan::new(
            &search,
            &self.inputs.prediction,
            &self.state.costs,
            self.inputs.last_swap_out_bytes,
        );
        self.state.notice = Some(plan.line());
        if search.next_load().is_none() {
            return Err(End::Failed(search.failure()));
        }

        let mut out_of_time = false;
        let searched = async {
            while let Some((context, purpose)) = search.next_load() {
                let expected = search.predict(context);
                let load = self
                    .load(stepper, cx, context, purpose, expected, Trial::Ceiling)
                    .await?;
                if !self.engines.gpu_choice_current() {
                    return Err(End::Failed(
                        crate::capacity::probe::GPU_CHOICE_CHANGED.into(),
                    ));
                }
                search.record_load(load);
                self.record_points(cx, &search, measured_at_ms)?;
                let keep = search.next_load().is_none()
                    && search.validation() == Some(context)
                    && self.state.loaded_at == Some(context);
                if !keep {
                    self.stop_engine(cx).await?;
                }
            }
            let ceiling = search.validation();
            while let Some(context) = search.validation() {
                let trial = if Some(context) == ceiling {
                    Trial::Ceiling
                } else {
                    Trial::Lower
                };
                if self.state.loaded_at != Some(context) {
                    let expected = search.predict(context);
                    let load = self
                        .load(
                            stepper,
                            cx,
                            context,
                            LoadPurpose::Validation,
                            expected,
                            trial,
                        )
                        .await?;
                    if !search.record_validation_load(context, load) {
                        self.stop_engine(cx).await?;
                        continue;
                    }
                }
                let passed = self.validate(stepper, cx, context, trial).await?;
                search.record_validation(context, passed);
                if !passed {
                    self.stop_engine(cx).await?;
                }
            }
            Ok(())
        }
        .await;
        match searched {
            Ok(()) => {}
            Err(End::OutOfTime) => out_of_time = true,
            Err(end) => return Err(end),
        }
        let Some(mut result) = search.result() else {
            return Err(if out_of_time {
                End::OutOfTime
            } else {
                End::Failed(validation_failure(search.failure(), &self.state.steps))
            });
        };
        if out_of_time {
            result.limited_by = format!("the probe's hard time budget ({})", result.limited_by);
        }

        let context = result.context_tokens;
        let model = self.inputs.model;
        let free_idle: u64 = self.state.free_idle.iter().sum();
        let planning_free = self
            .state
            .free_idle
            .iter()
            .zip(&self.limits_mib)
            .map(|(&free, &limit)| free_for_limit(free, limit))
            .sum();
        let plan = plan_linux_instances(Some(&model), Some(planning_free), Some(context), gpus);
        // The whole worker's VRAM at each context measured on every GPU.
        let mut totals: BTreeMap<u64, (usize, u64)> = BTreeMap::new();
        for point in search.points() {
            let total = totals.entry(point.context_tokens).or_default();
            *total = (total.0 + 1, total.1.saturating_add(point.bytes));
        }
        let overhead_points: Vec<OverheadPoint> = totals
            .into_iter()
            .filter(|(_, (count, _))| *count == gpus)
            .map(|(context_tokens, (_, bytes))| OverheadPoint {
                context_tokens,
                bytes: bytes.saturating_sub(model.resident_bytes()),
            })
            .collect();
        let passed = self.state.steps.iter().rev().find(|step| {
            step.kind == ProbeStepKind::Validate
                && step.outcome == ProbeStepOutcome::Passed
                && step.context_tokens == Some(context)
        });
        // One GPU's figures are plain, as its receipts have always said
        // them; a split's are grouped and listed in CUDA order.
        let figures = |values: &[u64]| {
            let mib: Vec<String> = values
                .iter()
                .map(|bytes| {
                    if split {
                        grouped(bytes / MIB)
                    } else {
                        (bytes / MIB).to_string()
                    }
                })
                .collect();
            and_list(&mib)
        };
        let mut method_summary = format!("validated {context} (recall 4/4");
        if let Some(vram) = &result.vram_bytes {
            method_summary.push_str(&format!(", worker {} MiB", figures(vram)));
        }
        if let Some(free) = &result.free_bytes {
            method_summary.push_str(&format!(", {} MiB free", figures(free)));
        }
        if let (Some(deep), Some(shallow)) = (
            passed.and_then(|step| step.decode_tokens_per_second),
            self.state
                .steps
                .iter()
                .rev()
                .find(|step| {
                    matches!(step.kind, ProbeStepKind::Load | ProbeStepKind::Calibrate)
                        && step.context_tokens == Some(context)
                })
                .and_then(|step| step.decode_tokens_per_second),
        ) {
            method_summary.push_str(&format!(", decode {deep} of {shallow} tokens/s"));
        }
        if passed.is_some() && self.state.decode == decode::Rule::Split {
            method_summary.push_str(decode::METHOD);
        }
        method_summary.push(')');
        let mut alternatives = plan.alternatives;
        if self.inputs.partial_offload {
            let deep = passed
                .and_then(|step| step.decode_tokens_per_second)
                .map(f64::from);
            alternatives.extend(self.partial_offload(stepper, cx, context, deep).await?);
        }
        Ok(ProbeResult {
            context_tokens: context,
            output_tokens: u32::try_from((context / 8).min(LINUX_MAX_OUTPUT_TOKENS))
                .unwrap_or(u32::MAX),
            instances: plan.instances,
            recommended_instances: plan.recommended,
            ple_ssd_offload: false,
            quantization: Some(self.inputs.quantization.clone()),
            validated: true,
            limited_by: result.limited_by,
            reasons: plan.reasons,
            alternatives,
            quantizations: self.inputs.quantizations.clone(),
            steps: std::mem::take(&mut self.state.steps),
            // A split's free memory is each GPU's, in its devices.
            conditions: ProbeConditions {
                gpu_free_bytes: (!split).then_some(free_idle),
                ..ProbeConditions::default()
            },
            memory_model: None,
            vram_model: Some(VramFit {
                weights_gpu_bytes: model.weights_bytes,
                projector_bytes: model.projector_bytes,
                overhead_points,
                bytes_per_token: search.bytes_per_token(),
            }),
            method_label: match (split, self.inputs.qualified_gpu) {
                (false, true) => format!("llama {}", self.inputs.quantization),
                (false, false) => {
                    format!("llama {} on an unqualified GPU", self.inputs.quantization)
                }
                (true, true) => format!("llama {} on {gpus} GPUs", self.inputs.quantization),
                (true, false) => format!(
                    "llama {} on {gpus} GPUs with an unqualified GPU",
                    self.inputs.quantization
                ),
            },
            method_summary,
            split: self.split_facts(),
        })
    }

    /// What the report keeps of a split: each GPU with its free memory at
    /// the start gate, the counts and the pipeline mode.
    fn split_facts(&self) -> Option<SplitFacts> {
        let split = self.inputs.split.as_ref()?;
        Some(SplitFacts {
            devices: split
                .devices
                .iter()
                .enumerate()
                .map(|(index, gpu)| ProbeDevice {
                    cuda_index: index as u32,
                    uuid: gpu.uuid.clone(),
                    label: gpu.label.clone(),
                    memory_total_mib: gpu.memory_total_mib,
                    free_idle_mib: self.state.free_idle.get(index).copied().unwrap_or_default()
                        / MIB,
                    layers: [gpu.blocks.start, gpu.blocks.end.saturating_sub(1)],
                    projector: gpu.load.projector,
                    output: gpu.load.output,
                })
                .collect(),
            tensor_split: split.counts.clone(),
            pipeline: split.pipeline,
        })
    }
}

fn record_answer(step: &mut ProbeStep, answer: &Answer) {
    step.prompt_tokens = Some(answer.counted_tokens);
    step.first_token_ms = answer.first_token.map(millis);
    step.prefill_tokens_per_second = rate(prefill_rate(answer));
    step.decode_tokens_per_second = rate(answer.decode_tokens_per_second());
}

/// Another compute job on a GPU of the probe's `gpus`: the probe yields.
fn foreign(cause: &dyn std::fmt::Display, gpus: usize) -> End {
    let idle = if gpus > 1 {
        "the GPUs are idle"
    } else {
        "the GPU is idle"
    };
    End::Deferred(
        DeferReason::GpuBusy,
        format!(
            "Stopped the capacity probe: {cause}. Quip does not compete with other GPU jobs. The \
             previous limits stay in place. Retry this check when {idle}."
        ),
    )
}

/// Why a probe router on `gpus` GPUs did not start. A start the GPUs or
/// the system memory refused is the start gate's to defer on, as the same
/// refusal before a load is: another compute process and a GPU without its
/// share's lower bound free are another job's (`gpu busy`), and too little
/// available system memory, which on a split includes the pinned graph
/// inputs at the load's context, is memory pressure. No router of the
/// probe runs while the next one starts, so none of it is the probe's own.
/// A reading that cannot be read, and anything else, fails the run.
fn refused_start(error: OracleError, gpus: usize) -> End {
    let refused = |reason, refusal: &GpuRefusal| {
        End::Deferred(reason, format!("the probe router did not start: {refusal}"))
    };
    match &error {
        OracleError::Gpu(refusal @ GpuRefusal::ForeignCompute { .. }) => foreign(refusal, gpus),
        OracleError::Gpu(refusal @ GpuRefusal::InsufficientVram { .. }) => {
            refused(DeferReason::GpuBusy, refusal)
        }
        OracleError::Gpu(refusal @ GpuRefusal::HostMemory { .. }) => {
            refused(DeferReason::MemoryPressure, refusal)
        }
        OracleError::Gpu(refusal @ GpuRefusal::Unreadable) => {
            End::Failed(format!("the probe router did not start: {refusal}"))
        }
        error => End::Failed(format!("the probe router did not start: {error}")),
    }
}

/// A contract abort that is not the probe's own doing, on `gpus` GPUs.
fn deferral(abort: &Abort, gpus: usize) -> End {
    match abort {
        Abort::ForeignCompute(_) => foreign(abort, gpus),
        Abort::HostMemory { .. } | Abort::MemoryPressure { .. } | Abort::SwapIn { .. } => {
            End::Deferred(DeferReason::MemoryPressure, abort.to_string())
        }
        abort => End::Failed(abort.to_string()),
    }
}

impl<E, S> Measurement for LinuxMeasurement<E, S>
where
    E: ProbeEngines,
    S: ProbeSampler<Sample = LinuxSample> + 'static,
{
    fn shutdown_pending(&self) -> bool {
        self.shutdown_pending
    }

    async fn measure(&mut self, cx: &mut MeasureContext<'_>) -> Measured {
        // An engine left by a run that was dropped mid-way stops first.
        if let Err(end) = self.stop_engine(cx).await {
            return end.measured();
        }
        self.state = LinuxState::new(if cx.full_context { 3 } else { self.steps() });
        let clock = Arc::clone(&self.clock);
        let budget = if cx.full_context {
            TimeBudget::linux_full_context(clock)
        } else {
            TimeBudget::linux_on(clock, self.gpus())
        };
        let stepper = Stepper::new(Arc::clone(&self.sampler), cx.cancel.clone(), budget);
        let result = self.run(&stepper, cx).await;
        if let Err(end) = self.stop_engine(cx).await {
            return end.measured();
        }
        stepper.watch(Watched::default());
        match result {
            Ok(_) if !self.engines.gpu_choice_current() => {
                Measured::Failed(crate::capacity::probe::GPU_CHOICE_CHANGED.into())
            }
            Ok(result) => Measured::Result(Box::new(result)),
            Err(end) => end.measured(),
        }
    }
}
