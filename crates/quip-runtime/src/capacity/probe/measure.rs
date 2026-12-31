//! How a probe measures: the probe engines it starts, the session that
//! loads and asks each one, and the step runner that holds every step to
//! the resource contract, the time budget and the user's cancel.
//!
//! The [Mac](MacMeasurement) and [Linux](LinuxMeasurement) measurements
//! drive the [searches](super::search) through these traits, so tests run
//! them against simulated engines and samplers, and the daemon against
//! [`crate::engine::omlx::OmlxOracle`] and
//! [`crate::engine::llama::LlamaOracle`] through a [`RecallSession`].

mod estimate;
pub use estimate::ProbeEstimate;
mod linux;
#[cfg(test)]
pub(crate) use linux::check_full_window_memory;
pub(crate) use linux::{admit_full_window_load, full_window_host_bytes};
mod mac;

pub use linux::{
    LinuxMeasurement, LinuxProbeInputs, ProbeSplit, SplitGpu, partial_offload_context,
};
pub use mac::{MacMeasurement, MacProbeInputs};

use super::{
    Abort, AbortAction, Answer, Calibration, GateFailure, GateRefusal, LinuxSampler, LinuxWatch,
    MacSampler, MacWatch, Markers, Oracle, OracleError, ProbeTrigger, RecallMode, RecallPrompt,
    RecallSpec, Sampler, TimeBudget,
    contract::{ESCALATION_WINDOW, GATE_SAMPLES},
    sample::Timed,
};
use crate::{
    capacity::{
        CapacityProfile, MemoryModel, PlacementFacts, ProbeAlternative, ProbeConditions,
        ProbeDevice, ProbeDeviceMemory, ProbeEngine, ProbeMeasurements, ProbeStep,
        QuantizationCandidate, VramFit, plan::split::PipelineMode,
    },
    engine::{llama::LlamaLoad, omlx::OmlxLoad},
};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::sync::watch;

/// Filler tokens in the short production-shaped request after a load.
pub const WARMUP_FILLER_TOKENS: u64 = 1_024;

/// What a probe engine's load reported.
#[derive(Clone, Debug, PartialEq)]
pub struct Loaded {
    pub load_time: Duration,
    /// The short request of production shape after the load.
    pub warmup: Answer,
    /// oMLX's guard ceiling after the load.
    pub guard_ceiling_bytes: Option<u64>,
    /// The llama.cpp worker and its verified placement.
    pub worker_pid: Option<u32>,
    /// Context allocated by the running llama.cpp worker, from memory.effective.
    pub effective_context_tokens: Option<u64>,
    pub placement: Option<PlacementFacts>,
    /// The router's memory report row of each GPU, in CUDA order, without
    /// `nvidia-smi`'s figures; empty when there was no report.
    pub device_memory: Vec<ProbeDeviceMemory>,
    /// The report's host compute bytes.
    pub host_compute: Option<u64>,
}

impl From<OmlxLoad> for Loaded {
    fn from(load: OmlxLoad) -> Self {
        Self {
            load_time: load.load_time,
            warmup: load.warmup,
            guard_ceiling_bytes: load.guard_ceiling_bytes,
            worker_pid: None,
            effective_context_tokens: None,
            placement: None,
            device_memory: Vec::new(),
            host_compute: None,
        }
    }
}

impl From<LlamaLoad> for Loaded {
    fn from(load: LlamaLoad) -> Self {
        Self {
            load_time: load.load_time,
            warmup: load.warmup,
            guard_ceiling_bytes: None,
            worker_pid: load.worker_pid,
            effective_context_tokens: load.memory.effective.map(|worker| worker.context_tokens),
            placement: Some(load.placement),
            device_memory: load.device_memory,
            host_compute: load.host_compute,
        }
    }
}

/// A started probe engine as a measurement drives it.
pub trait ProbeSession: Send {
    /// The PID and start time checked at placement, if available.
    fn loaded_worker(&self) -> Option<(u32, u64)> {
        None
    }

    /// Observe counters during the next request when the engine supports them.
    fn observe_prompt(&mut self, _observer: Option<super::PromptObserver>) {}

    /// Load the model and answer a short request of production shape.
    fn load(&mut self) -> impl Future<Output = Result<Loaded, OracleError>> + Send;

    /// Send a recall prompt of `prompt_tokens` tokens with fresh markers.
    /// Zero repeats the calibrated short request shape on the loaded worker.
    fn ask(
        &mut self,
        prompt_tokens: u64,
        mode: RecallMode,
    ) -> impl Future<Output = Result<Answer, OracleError>> + Send;
}

/// A [`ProbeSession`] over an [`Oracle`]: it calibrates the backend's
/// token count once and sizes every prompt with it.
pub struct RecallSession<O> {
    oracle: O,
    spec: RecallSpec,
    calibration: Option<Calibration>,
    observer: Option<super::PromptObserver>,
}

impl<O: Oracle + Send> RecallSession<O> {
    pub fn new(oracle: O, spec: RecallSpec) -> Self {
        Self {
            oracle,
            spec,
            calibration: None,
            observer: None,
        }
    }

    pub fn oracle(&self) -> &O {
        &self.oracle
    }

    async fn prompt(
        &mut self,
        target_tokens: u64,
        mode: RecallMode,
    ) -> Result<RecallPrompt, OracleError> {
        // Image token costs are estimates. The trial counts text,
        // framing and tools exactly. The ordinary benchmark and warmup
        // keep their worst-case image.
        let text_only;
        let spec = if mode == RecallMode::FullContext {
            text_only = RecallSpec {
                image: None,
                ..self.spec.clone()
            };
            &text_only
        } else {
            &self.spec
        };
        let check = || std::future::ready(self.oracle.check_gpu_choice());
        let calibration = match (mode, self.calibration) {
            (RecallMode::Benchmark, Some(calibration)) => calibration,
            _ => {
                let measured =
                    Calibration::measure_checked(self.oracle.provider(), spec, mode, check).await?;
                if mode == RecallMode::Benchmark {
                    self.calibration = Some(measured);
                }
                measured
            }
        };
        let target = if target_tokens == 0 {
            calibration.overhead_tokens() + WARMUP_FILLER_TOKENS
        } else {
            target_tokens
        };
        let markers = Markers::random()
            .map_err(|error| OracleError::Backend(format!("could not draw markers: {error}")))?;
        let mut prompt = RecallPrompt::build_checked(
            self.oracle.provider(),
            spec,
            &calibration,
            markers,
            target,
            check,
        )
        .await?;
        prompt.observer = self.observer.take();
        Ok(prompt)
    }
}

impl<O> ProbeSession for RecallSession<O>
where
    O: Oracle + Send + Sync,
    O::Load: Into<Loaded>,
{
    fn loaded_worker(&self) -> Option<(u32, u64)> {
        self.oracle.loaded_worker()
    }

    fn observe_prompt(&mut self, observer: Option<super::PromptObserver>) {
        self.observer = observer;
    }

    async fn load(&mut self) -> Result<Loaded, OracleError> {
        // Sizing the warmup counts tokens, which llama.cpp's router does
        // only for a loaded model.
        self.oracle.ready_to_count().await?;
        let warmup = self.prompt(0, RecallMode::Benchmark).await?;
        Ok(self.oracle.load(&warmup).await?.into())
    }

    async fn ask(&mut self, prompt_tokens: u64, mode: RecallMode) -> Result<Answer, OracleError> {
        let prompt = self.prompt(prompt_tokens, mode).await?;
        self.oracle.ask(&prompt).await
    }
}

/// The probe engine a measurement asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineSpec {
    /// The separately requested Mac row check. Absent for ordinary and 1M probes.
    pub mac_rows: Option<u8>,
    pub kv_cache: crate::capacity::elastic::KvCache,
    /// The context the engine stages: the model limit on a Mac, and the
    /// context of the load on Linux.
    pub context_tokens: u64,
    pub instances: u32,
    pub ple_ssd_offload: bool,
    /// Linux: let llama.cpp put what does not fit on the CPU, to measure
    /// past the full-offload ceiling.
    pub partial_offload: bool,
}

/// The processes a sampler watches: the probe engine, or on Linux the
/// probe router's process group, and the llama.cpp worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Watched {
    pub engine: Option<u32>,
    pub worker: Option<u32>,
}

/// A spawned probe engine. Wait for readiness before loading.
pub struct StartedEngine<S> {
    pub session: S,
    /// What crash recovery needs to stop it.
    pub identity: Option<ProbeEngine>,
    pub processes: Watched,
}

/// Starts and stops a run's probe engines, one at a time.
pub trait ProbeEngines: Send {
    type Session: ProbeSession;

    /// Invalidate measurements when their captured device assignment changes.
    fn gpu_choice_current(&self) -> bool {
        true
    }

    fn start(
        &mut self,
        spec: EngineSpec,
    ) -> impl Future<Output = Result<StartedEngine<Self::Session>, OracleError>> + Send;

    /// Record the engine identity before waiting for its listener.
    fn wait_ready(&mut self) -> impl Future<Output = Result<(), OracleError>> + Send {
        std::future::ready(Ok(()))
    }

    /// The owner's explicit row check, after single-request validation.
    /// Ordinary, automatic, dry and full-window probes leave this unset.
    fn planned_rows(&self) -> Option<(u8, u64)> {
        None
    }

    /// The engine staged at the selected row count and window.
    fn row_client(&self) -> Option<(crate::engine::omlx::OmlxOracle, RecallSpec)> {
        None
    }

    /// Stop the running probe engine, if any, with a bounded escalation.
    fn stop(&mut self) -> impl Future<Output = ()> + Send;

    /// Startup can fail between spawning a process and returning a session.
    fn has_pending_engine(&self) -> bool {
        false
    }

    /// The process to recover if startup did not return a session.
    fn pending_identity(&self) -> Option<ProbeEngine> {
        None
    }

    /// Return false if the engine may still be running. Keep the owner
    /// and its leases until a later stop can confirm shutdown.
    fn checked_stop(&mut self) -> impl Future<Output = bool> + Send {
        async move {
            self.stop().await;
            true
        }
    }
}

/// A [`Sampler`] a measurement can point at its probe engine.
pub trait ProbeSampler: Sampler {
    fn watch(&mut self, processes: Watched);

    /// Continue watching the engine after load. The identity, when
    /// available, was recorded before the worker answered the warmup.
    fn watch_loaded(&mut self, processes: Watched, _worker: Option<(u32, u64)>) {
        self.watch(processes);
    }
}

impl ProbeSampler for MacSampler {
    fn watch(&mut self, processes: Watched) {
        self.watch_engine(processes.engine);
    }
}

impl ProbeSampler for LinuxSampler {
    fn watch(&mut self, processes: Watched) {
        self.own_group(processes.engine);
        self.watch_worker(processes.worker);
    }

    fn watch_loaded(&mut self, processes: Watched, worker: Option<(u32, u64)>) {
        // Keep the router identity from startup. Re-reading either start
        // time here could adopt a process that reused the PID during load.
        self.watch_verified_worker(worker.filter(|&(pid, _)| Some(pid) == processes.worker));
    }
}

/// A probe's cancel, from the user or a stopping daemon. Clones share it.
#[derive(Clone, Debug)]
pub struct ProbeCancel(Arc<watch::Sender<bool>>);

impl Default for ProbeCancel {
    fn default() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }
}

impl ProbeCancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    /// Keep cancellation ordered against a synchronous final commit.
    pub(crate) fn while_active<T>(&self, commit: impl FnOnce() -> T) -> Option<T> {
        let cancelled = self.0.borrow();
        (!*cancelled).then(commit)
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once the probe is cancelled.
    pub async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        // The sender lives in `self`, so the wait ends only by a cancel.
        let _ = receiver.wait_for(|cancelled| *cancelled).await;
    }
}

/// Why a run ended without measuring, with nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferReason {
    /// Turns or shells kept the engine busy past the wait.
    Busy,
    /// Another compute job uses the GPU.
    GpuBusy,
    /// The host's memory is under pressure.
    MemoryPressure,
    /// An automatic probe would have loaded the weights from disk.
    ColdWeights,
}

impl DeferReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::GpuBusy => "gpu_busy",
            Self::MemoryPressure => "memory_pressure",
            Self::ColdWeights => "cold_weights",
        }
    }
}

/// What a measurement found, for the decision.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeResult {
    pub context_tokens: u64,
    /// Mac: 32,768. Linux: `min(32,768, C / 8)`.
    pub output_tokens: u32,
    pub instances: u32,
    /// The count the instance plan recommends, which differs from
    /// `instances` only under a pin.
    pub recommended_instances: u32,
    pub ple_ssd_offload: bool,
    pub quantization: Option<String>,
    /// A validation passed at the context, rather than a calibration
    /// standing in after validations failed.
    pub validated: bool,
    pub limited_by: String,
    /// Why the instance count and slots are what they are.
    pub reasons: Vec<String>,
    pub alternatives: Vec<ProbeAlternative>,
    pub quantizations: Vec<QuantizationCandidate>,
    pub steps: Vec<ProbeStep>,
    pub conditions: ProbeConditions,
    pub memory_model: Option<MemoryModel>,
    pub vram_model: Option<VramFit>,
    /// The receipt method's backend and mode, such as `omlx resident`.
    pub method_label: String,
    /// The receipt method's account of the validation, such as
    /// `validated 589824 (recall 4/4, peak 101.2 GiB of B 104.9 GiB)`.
    pub method_summary: String,
    /// The GPUs of a split by layers, which the report lists; `None` on one
    /// GPU and on a Mac.
    pub split: Option<SplitFacts>,
}

/// What a report keeps of a probe split by layers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitFacts {
    pub devices: Vec<ProbeDevice>,
    pub tensor_split: Vec<u32>,
    pub pipeline: PipelineMode,
}

impl ProbeResult {
    /// A trial measures one request. It supplies no memory fit,
    /// alternative proposals, or recommendation for ordinary use.
    fn full_context(
        offload: bool,
        quantization: Option<String>,
        steps: Vec<ProbeStep>,
        conditions: ProbeConditions,
    ) -> Self {
        Self {
            context_tokens: quip_types::FULL_CONTEXT_TOKENS,
            output_tokens: quip_types::FULL_CONTEXT_OUTPUT,
            instances: 1,
            recommended_instances: 1,
            ple_ssd_offload: offload,
            quantization,
            validated: true,
            limited_by: "explicit 1M trial".into(),
            reasons: Vec::new(),
            alternatives: Vec::new(),
            quantizations: Vec::new(),
            steps,
            conditions,
            memory_model: None,
            vram_model: None,
            split: None,
            method_label: "full context".into(),
            method_summary: "one sequence, four markers with the full reply budget".into(),
        }
    }
}

/// A successful backend trial needs both usage counts. Never infer either
/// count from the requested target or the supplied limit.
fn full_context_usage(answer: &Answer) -> Result<crate::capacity::FullContextUsage, End> {
    use quip_types::{FULL_CONTEXT_MAX_INPUT, FULL_CONTEXT_MIN_INPUT, FULL_CONTEXT_OUTPUT};
    if !(FULL_CONTEXT_MIN_INPUT..=FULL_CONTEXT_MAX_INPUT).contains(&answer.counted_tokens) {
        return Err(End::Failed(format!(
            "The backend counted {} prompt tokens. The 1M trial needs 1,014,927 to 1,015,808 with room for a 32,768-token reply.",
            answer.counted_tokens
        )));
    }
    let Some(backend_input) = answer.prompt_tokens.filter(|n| *n == answer.counted_tokens) else {
        return Err(End::Failed(
            "The backend did not confirm the exact prompt token count.".into(),
        ));
    };
    let Some(generated) = answer
        .output_tokens
        .filter(|n| (1..=u64::from(FULL_CONTEXT_OUTPUT)).contains(n))
    else {
        return Err(End::Failed(
            "The backend did not confirm a valid output token count.".into(),
        ));
    };
    Ok(crate::capacity::FullContextUsage {
        backend_input,
        output_limit: FULL_CONTEXT_OUTPUT,
        generated,
    })
}

/// How a measurement ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Measured {
    Result(Box<ProbeResult>),
    /// Two checked recall bursts. This can never supply a capacity receipt.
    Overlap(Box<super::overlap::Diagnostic>),
    Deferred {
        reason: DeferReason,
        detail: String,
    },
    Cancelled,
    Failed(String),
}

/// One progress update.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepProgress {
    pub step: u32,
    pub steps: u32,
    pub detail: String,
    /// Initial step estimate, replaced during prefill by the estimated
    /// time left on the prompt at the latest counter update.
    pub eta: Option<Duration>,
    /// Remaining probe work, independent of the active step's timer.
    pub estimate: Option<ProbeEstimate>,
    /// A line the client shows once, such as what a cold load costs.
    pub notice: Option<String>,
}

/// What a measurement reports to the run while it measures.
pub trait MeasureRecorder: Send {
    /// The running probe engine, or none, written to `probe-run.json`
    /// before the measurement goes on.
    fn engine(&mut self, engine: Option<ProbeEngine>) -> std::io::Result<()>;
    /// A time estimate may not by itself shrink a matching measurement,
    /// explicit pin or hardware default. The current memory limit still applies.
    fn mac_context_floor(&self, _instances: u32) -> u64 {
        0
    }
    /// A recent ordinary validation worth repeating at the chosen count.
    /// This only selects a request. The new answer must pass every check.
    fn mac_recheck(&self, _instances: u32) -> Option<u64> {
        None
    }
    /// Use a compatible recent reserve miss to choose the next trial.
    /// The lower estimate, if any, must pass again on this load.
    fn mac_search_bounds(&self, _instances: u32, _budget: u64) -> Option<(Option<u64>, u64)> {
        None
    }
    /// Loads and calibrations a later run may reuse.
    fn measurements(&mut self, measurements: ProbeMeasurements) -> std::io::Result<()>;
    fn progress(&mut self, progress: StepProgress);
    /// In-memory observation only. Counters do not rewrite the recovery record.
    fn prompt_observer(&self) -> Option<super::PromptObserver> {
        None
    }
}

/// What a measurement knows about its run.
pub struct MeasureContext<'a> {
    pub kv_cache: crate::capacity::elastic::KvCache,
    pub run_id: &'a str,
    pub trigger: ProbeTrigger,
    pub profile: &'a CapacityProfile,
    /// A single full-window trial that may only write a separate report.
    pub full_context: bool,
    pub cancel: ProbeCancel,
    /// Measurements of an earlier run of this profile that may be reused.
    pub reusable: Option<ProbeMeasurements>,
    pub recorder: &'a mut dyn MeasureRecorder,
}

/// A backend's measurement.
pub trait Measurement: Send {
    /// The recorded probe process still needs shutdown and recovery.
    fn shutdown_pending(&self) -> bool {
        false
    }

    /// The count loaded for calibration can differ from the configured
    /// count on a Mac with automatic sizing or a context-only request.
    fn calibration_instances(&self, configured: u32) -> u32 {
        configured
    }

    /// Diagnostics for the last explicit fixed-row check, if one ran.
    /// A report may outlive cancellation and never grants capacity.
    fn row_observations(
        &self,
        _report: &crate::capacity::CapacityProbeReport,
        _base: &crate::capacity::CapacityReceipt,
    ) -> Option<crate::capacity::MacRowObservations> {
        None
    }

    /// Bind an optional rows check to the exact receipt about to be applied.
    /// The controller holds the receipt lock here. Do not acquire it again.
    fn save_rows(
        &self,
        _state: &std::path::Path,
        _receipt: &crate::capacity::CapacityReceipt,
    ) -> std::io::Result<()> {
        Ok(())
    }

    fn measure(
        &mut self,
        context: &mut MeasureContext<'_>,
    ) -> impl Future<Output = Measured> + Send;
}

/// A step's contract watch.
pub(crate) trait StepWatch: Send {
    type Sample;
    fn current_abort(&mut self) -> Option<Abort>;
    fn observe(&mut self, sample: Self::Sample) -> Option<Abort>;
    fn cancelled(&mut self, at: Duration);
    fn must_stop_engine(&self) -> bool;
}

impl StepWatch for MacWatch {
    type Sample = super::MacSample;
    fn current_abort(&mut self) -> Option<Abort> {
        MacWatch::current_abort(self)
    }
    fn observe(&mut self, sample: Self::Sample) -> Option<Abort> {
        MacWatch::observe(self, sample)
    }
    fn cancelled(&mut self, at: Duration) {
        MacWatch::cancelled(self, at);
    }
    fn must_stop_engine(&self) -> bool {
        MacWatch::must_stop_engine(self)
    }
}

impl StepWatch for LinuxWatch {
    type Sample = super::LinuxSample;
    fn current_abort(&mut self) -> Option<Abort> {
        LinuxWatch::current_abort(self)
    }
    fn observe(&mut self, sample: Self::Sample) -> Option<Abort> {
        LinuxWatch::observe(self, sample)
    }
    fn cancelled(&mut self, at: Duration) {
        LinuxWatch::cancelled(self, at);
    }
    fn must_stop_engine(&self) -> bool {
        LinuxWatch::must_stop_engine(self)
    }
}

/// How a step ended.
#[derive(Debug)]
pub(crate) enum Stepped<T> {
    Done(T),
    /// The resource contract stopped the step. `stop_engine` says the probe
    /// engine must stop now: another job appeared, or its memory did not
    /// settle after the request was cancelled.
    Aborted {
        abort: Abort,
        stop_engine: bool,
    },
    Cancelled,
    /// The hard time budget ran out during the step.
    OutOfTime,
}

/// Runs steps while sampling the host, as one run's sampler and budget.
pub(crate) struct Stepper<S: Sampler> {
    sampler: Arc<Mutex<S>>,
    cancel: ProbeCancel,
    pub budget: TimeBudget,
}

impl<S> Stepper<S>
where
    S: ProbeSampler + 'static,
    S::Sample: 'static,
{
    pub fn new(sampler: Arc<Mutex<S>>, cancel: ProbeCancel, budget: TimeBudget) -> Self {
        Self {
            sampler,
            cancel,
            budget,
        }
    }

    fn interval(&self) -> Duration {
        self.sampler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .interval()
    }

    pub fn watch(&self, processes: Watched) {
        self.sampler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .watch(processes);
    }

    fn watch_loaded(&self, processes: Watched, worker: Option<(u32, u64)>) {
        self.sampler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .watch_loaded(processes, worker);
    }

    /// Read the host on a blocking thread.
    pub async fn sample(&self) -> S::Sample {
        let sampler = Arc::clone(&self.sampler);
        match tokio::task::spawn_blocking(move || {
            sampler
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .sample()
        })
        .await
        {
            Ok(sample) => sample,
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }

    async fn tick(&self) -> bool {
        let cancel = self.cancel.clone();
        tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            () = tokio::time::sleep(self.interval()) => true,
        }
    }

    /// Samples for at least `window` and [`GATE_SAMPLES`] samples, or
    /// `None` when the run is cancelled or out of time first.
    pub async fn collect(&self, window: Duration) -> Option<Vec<S::Sample>> {
        if self.budget.exhausted() || self.cancel.is_cancelled() {
            return None;
        }
        let mut samples = vec![self.sample().await];
        loop {
            let span = samples
                .last()
                .map(Timed::at)
                .unwrap_or_default()
                .saturating_sub(samples[0].at());
            if self.cancel.is_cancelled() || self.budget.exhausted() {
                return None;
            }
            if samples.len() >= GATE_SAMPLES && span >= window {
                return Some(samples);
            }
            if !self.tick().await || self.budget.exhausted() {
                return None;
            }
            samples.push(self.sample().await);
            // Keep the samples bounded: only the window's are judged.
            if samples.len() > 4 * GATE_SAMPLES.max(64) {
                samples.remove(0);
            }
        }
    }

    /// Run `work` as one step watched by `watch`, which already holds the
    /// step's baseline. A contract abort that cancels the request drops
    /// `work`, then keeps sampling until the escalation rule settles
    /// whether the engine must stop.
    pub async fn step<W, F>(&self, watch: &mut W, work: F) -> Stepped<F::Output>
    where
        W: StepWatch<Sample = S::Sample>,
        F: Future,
    {
        if self.cancel.is_cancelled() {
            return Stepped::Cancelled;
        }
        // No request is in flight yet. Reject an unsafe baseline before polling work.
        if let Some(abort) = watch.current_abort() {
            let stop_engine = abort.action() == AbortAction::StopEngine;
            return Stepped::Aborted { abort, stop_engine };
        }
        if self.budget.exhausted() {
            return Stepped::OutOfTime;
        }
        let mut work: Option<Pin<Box<F>>> = Some(Box::pin(work));
        let cancel = self.cancel.clone();
        let abort = loop {
            let Some(running) = work.as_mut() else {
                unreachable!("the work runs until the step ends");
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Stepped::Cancelled,
                () = tokio::time::sleep(self.budget.remaining()) => return Stepped::OutOfTime,
                output = running => {
                    let sample = self.sample().await;
                    return match watch.observe(sample) {
                        Some(abort) => {
                            let stop_engine = abort.action() == AbortAction::StopEngine;
                            Stepped::Aborted { abort, stop_engine }
                        }
                        // Either the answer or its final sample can cross the limit.
                        None if cancel.is_cancelled() => Stepped::Cancelled,
                        None if self.budget.exhausted() => Stepped::OutOfTime,
                        None => Stepped::Done(output),
                    };
                }
                () = tokio::time::sleep(self.interval()) => {
                    let sample = self.sample().await;
                    let at = sample.at();
                    if let Some(abort) = watch.observe(sample) {
                        break (abort, at);
                    }
                    if self.budget.exhausted() {
                        return Stepped::OutOfTime;
                    }
                }
            }
        };
        let (abort, at) = abort;
        // Cancel the request.
        drop(work.take());
        if abort.action() == AbortAction::StopEngine {
            return Stepped::Aborted {
                abort,
                stop_engine: true,
            };
        }
        watch.cancelled(at);
        loop {
            if !self.tick().await {
                return Stepped::Cancelled;
            }
            let sample = self.sample().await;
            let settled = sample.at().saturating_sub(at) >= 2 * ESCALATION_WINDOW;
            watch.observe(sample);
            if watch.must_stop_engine() {
                return Stepped::Aborted {
                    abort,
                    stop_engine: true,
                };
            }
            if settled {
                return Stepped::Aborted {
                    abort,
                    stop_engine: false,
                };
            }
        }
    }
}

/// How a measurement stops early.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum End {
    Cancelled,
    OutOfTime,
    Deferred(DeferReason, String),
    /// A journal failure must abort even an optional measurement.
    Record(String),
    Failed(String),
}

/// What a run without a validated result says when its hard time budget
/// runs out.
pub const OUT_OF_TIME: &str =
    "the probe's hard time budget ran out before a validation passed; the previous limits stay";

impl End {
    pub(crate) fn record(error: std::io::Error) -> Self {
        Self::Record(format!("could not record the probe run: {error}"))
    }

    /// Why a wait stopped early.
    pub(crate) fn interrupted(cancel: &ProbeCancel) -> Self {
        if cancel.is_cancelled() {
            Self::Cancelled
        } else {
            Self::OutOfTime
        }
    }

    pub(crate) fn measured(self) -> Measured {
        match self {
            Self::Cancelled => Measured::Cancelled,
            Self::OutOfTime => Measured::Failed(OUT_OF_TIME.into()),
            Self::Deferred(reason, detail) => Measured::Deferred { reason, detail },
            Self::Record(detail) | Self::Failed(detail) => Measured::Failed(detail),
        }
    }

    /// A start gate's refusal: cold weights, another GPU job, or memory
    /// pressure defer the run; a host the gate cannot read fails it.
    pub(crate) fn gate(refusal: &GateRefusal) -> Self {
        let any = |test: fn(&GateFailure) -> bool| refusal.failures.iter().any(test);
        let detail = refusal.to_string();
        if any(|failure| matches!(failure, GateFailure::ColdWeights { .. })) {
            Self::Deferred(DeferReason::ColdWeights, detail)
        } else if any(|failure| {
            matches!(
                failure,
                GateFailure::ForeignCompute(_) | GateFailure::Utilization { .. }
            )
        }) {
            Self::Deferred(DeferReason::GpuBusy, detail)
        } else if any(|failure| {
            matches!(
                failure,
                GateFailure::Unreadable(_) | GateFailure::TooShort { .. }
            )
        }) {
            Self::Failed(detail)
        } else {
            Self::Deferred(DeferReason::MemoryPressure, detail)
        }
    }
}

/// Milliseconds of a duration, for reports.
pub(crate) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Tokens per second as a report records them.
pub(crate) fn rate(rate: Option<f64>) -> Option<u32> {
    rate.filter(|rate| rate.is_finite() && *rate >= 0.0)
        .map(|rate| rate.round().min(f64::from(u32::MAX)) as u32)
}

/// Prefill tokens per second of `answer`, timed to its first token.
pub(crate) fn prefill_rate(answer: &Answer) -> Option<f64> {
    let first = answer.first_token.filter(|time| !time.is_zero())?;
    Some(answer.counted_tokens as f64 / first.as_secs_f64())
}

#[cfg(test)]
pub(crate) mod tests;
