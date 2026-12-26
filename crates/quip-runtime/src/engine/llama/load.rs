//! Explicit model loads before dispatch.
//!
//! Loads used to be a side effect of the first request, so a request could
//! reach a worker whose placement nobody had checked. Dispatch now asks the
//! router to load an unloaded model, waits until it is loaded or has failed,
//! and checks placement before any token count or generation request is sent.
//! The router runs without autoload, so it refuses a request for a model
//! whose worker stopped after this check instead of starting a new one.
//!
//! With full GPU offload, dispatch is admitted against the GPU first. Quip
//! never competes with another compute process, and loads only when the GPU
//! has the free memory the load needs: the worker VRAM of the last full load
//! of this preset and context plus a reserve. Without one, the capacity
//! planner's estimate of the worker's VRAM at this context, plus the reserve
//! and the creep allowance; a build without an estimate needs only the
//! weights, the projector and a fixed overhead. Until then the dispatch
//! waits, polling the GPU, with a message in the engine status, unless the
//! estimate exceeds the GPU's total memory. Once waiting, an unreadable GPU
//! reading or a dip in available system memory is waited out too, the former
//! for a minute at most.
//!
//! A model split across several GPUs is admitted on each: every GPU must
//! have no other compute process and the free memory its own share needs,
//! from that GPU's record of the last full load or its part of the
//! estimate, and the host must also have the split's pinned graph inputs
//! available beside the 16 GiB floor. A GPU of the split that the driver no longer
//! lists refuses the dispatch until the engine restarts without it.
//!
//! A load that spills, or that fails, is unloaded and waits the same way when
//! the same load fit before or another compute process was on the GPU around
//! it; otherwise the load does not fit this GPU and the run is blocked. A load
//! whose placement cannot be verified also blocks the run, since no GPU
//! change helps. A waiting dispatch loads again only after free GPU memory
//! rose above the lowest level seen around the failure or the compute
//! processes changed, and at most once per retry interval, because each
//! attempt may read the weights from disk. The last failure outlives the
//! dispatch, so a cancelled and resent turn or the next queued run follows
//! the same limit; a full load clears it. A model that was already loaded
//! when another compute job appeared stays loaded while the dispatch waits,
//! but the wait counts as idle time, so the idle release frees its VRAM after
//! the usual period.
//!
//! Each load that is not entirely on the GPU is reported to the engine's
//! capacity health, which marks the receipt suspect after three such loads
//! in a day with no other compute process to explain them. With
//! `[capacity] allow_partial_offload`, the preset lets llama.cpp fit the
//! model, a degraded load is kept with a persistent notice instead of
//! unloaded, and a GPU short of the load's full-offload memory is no reason
//! to wait; another compute job still is. A kept load is reported once:
//! later dispatches know it by its worker, or, when its worker cannot be
//! found, by the router reporting no load since.

#[cfg(test)]
mod tests;

use super::{
    GpuRead, LlamaError, ModelState, Router, WeightPlacement,
    gpu::{
        Admission, GpuState, LoadNeed, MINIMUM_AVAILABLE_RAM_KIB, NeedSource, Refusal, admission,
        gone_while_waiting,
    },
    idle::{Activity, GpuWait},
    placement::{Evidence, Mark, PlacementCheck, Verdict, Worker, WorkerVram},
    vram::{ExpectedVram, FullLoad},
};
use crate::capacity::{
    PlacementVerdict, grouped,
    health::HealthMonitor,
    host::{LinuxRoot, eligibility::and_list},
    plan::{
        split::LayerLayout,
        vram::{DeviceLoad, GPU_CREEP_BYTES, GPU_RESERVE_BYTES, VramModel, required_free_bytes},
    },
};
use std::{
    collections::BTreeSet,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct LoadTiming {
    /// A load that reports no progress for this long is stuck. Cold loads
    /// read about 18.5 GB and took 71-80 s on the RTX 4090 host, and slower
    /// storage can take much longer, so only a stall ends a load early.
    pub stall: Duration,
    /// The longest a progressing load may take, the provider's read timeout
    /// that bounded loads started by a request.
    pub limit: Duration,
    pub poll: Duration,
    /// The router waits 10 seconds for a requested unload before killing the
    /// worker.
    pub unload_timeout: Duration,
    /// Consecutive failed status reads that end the wait.
    pub unresponsive_polls: u32,
    /// How often a dispatch waiting for the GPU reads it again.
    pub gpu_poll: Duration,
    /// The shortest time between two load attempts of a waiting dispatch.
    pub retry_interval: Duration,
}

pub(super) const LOAD_TIMING: LoadTiming = LoadTiming {
    stall: Duration::from_secs(300),
    limit: Duration::from_secs(3600),
    poll: Duration::from_millis(250),
    unload_timeout: Duration::from_secs(30),
    unresponsive_polls: 12,
    gpu_poll: Duration::from_secs(5),
    retry_interval: Duration::from_secs(300),
};

/// GPU memory kept free beside the worker: llama.cpp's fit target, which
/// left 1,100-1,122 MiB free after full loads on the RTX 4090.
pub(super) const RESERVE_MIB: u64 = 1_024;
/// The CUDA context and compute buffers, added to the weights and projector
/// when no full load of the preset and context is recorded and the build has
/// no planning estimate. The KV cache is not counted, so this only catches
/// clear shortfalls; the load decides the rest.
pub(super) const FALLBACK_OVERHEAD_MIB: u64 = 512;
const MIB: u64 = 1 << 20;

/// The time source of the GPU wait.
pub(super) trait WaitClock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

pub(super) struct TokioClock;

impl WaitClock for TokioClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(sleep(duration))
    }
}

/// Why a dispatch is waiting for the GPU, while one is.
#[derive(Clone, Default)]
struct WaitStatus(Arc<StdMutex<Option<String>>>);

impl WaitStatus {
    fn replace(&self, message: Option<String>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = message;
    }

    fn get(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Clears the status when the dispatch check returns or is dropped, as on
/// cancellation.
struct Waiting<'a>(&'a WaitStatus);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.replace(None);
    }
}

/// A load attempt that ended without a full load, and waits for the GPU.
struct Failure {
    /// When the load was requested, on the wait clock.
    at: Instant,
    /// The lowest free memory of each GPU, in CUDA order, seen when the
    /// load was admitted and after it failed.
    free_mib: Vec<u64>,
    /// The foreign compute processes after it failed, by GPU.
    compute: BTreeSet<(usize, u32)>,
    message: String,
}

impl Failure {
    /// The retry interval has passed and some GPU has more free memory, or
    /// the compute processes changed.
    fn may_retry(&self, now: Instant, gpu: &GpuState, interval: Duration) -> bool {
        now >= self.at + interval
            && (gpu
                .devices
                .iter()
                .zip(&self.free_mib)
                .any(|(device, lowest)| device.free_mib > *lowest)
                || gpu.foreign() != self.compute)
    }
}

/// What the loader keeps between dispatches and GPU polls.
#[derive(Default)]
struct LoadState {
    /// The worker last classified as fully offloaded, or kept partly on
    /// the CPU.
    worker: Option<Worker>,
    /// A kept degraded load whose worker could not be found, by the event
    /// stream's position after it, so later dispatches neither check nor
    /// report it again while the router reports no other load.
    kept: Option<Mark>,
    /// The last load attempt that failed, until a load is full.
    failure: Option<Failure>,
    /// An unload after a timed-out load may still be in flight. A late
    /// "loaded" reply does not mean the worker is safe to use.
    pending_unload: Option<String>,
}

/// One dispatch's progress through its GPU wait.
#[derive(Default)]
struct Dispatch {
    /// A recoverable cold worker can give way to a smaller allocation.
    cold_short: Option<u8>,
    /// The dispatch has waited at least once.
    waited: bool,
    /// Consecutive GPU readings that failed while it waited.
    unreadable: u32,
}

/// Failed GPU readings in a row that a waiting dispatch tolerates: a minute
/// at the 5-second poll.
const UNREADABLE_READINGS: u32 = 12;

/// Do not yield on low reserve. Allow two polls for a sibling's temporary
/// allocation, then release the unsent grant. Waiting longer
/// cannot fix a worker whose own retained allocation is too large.
const LOW_RESERVE_READINGS: u8 = 3;

enum Target<'a> {
    Load,
    Resident(&'a Activity, Option<Worker>),
}

/// How the GPU answered one admission check.
enum Admit {
    /// Go ahead; with GPU offload, the reading that admitted the dispatch.
    Go(Option<GpuState>),
    /// A resident worker is waiting solely on another compute job.
    ForeignCompute(String),
    Wait(String),
}

/// How one pass of the load loop ended.
enum Pass {
    Ready,
    /// The GPU cannot take the dispatch now; wait with this message.
    Wait(String),
    Failed(Failure),
}

/// A load request accepted twice without the model leaving `unloaded` is
/// treated as refused.
const MAX_LOAD_REQUESTS: u32 = 2;

pub(super) const RECOVERY: &str = "Check the GPU and retry with /run-resume. If the worker is stuck, `quip engine restart --force` interrupts all local inference.";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(super) enum LoadError {
    #[error("GPU memory changed. Retrying with a smaller allocation.")]
    SmallerPool,
    #[error("the managed llama.cpp listener is unavailable")]
    ListenerUnavailable,
    #[error(
        "model name={model} failed to load: its llama.cpp worker exited with code {exit_code}{detail}"
    )]
    Failed {
        model: String,
        exit_code: i32,
        /// GPU facts after the failure and what the user can change. Never
        /// router or worker output.
        detail: String,
    },
    #[error("llama.cpp stopped responding while loading {model}")]
    Unresponsive { model: String },
    #[error("llama.cpp reported no progress loading {model} for {seconds} seconds")]
    Stalled { model: String, seconds: u64 },
    #[error("llama.cpp did not finish loading {model} within {seconds} seconds")]
    Timeout { model: String, seconds: u64 },
    // Keep this separate from a confirmed timeout. Retiring a shared
    // pool redirects the request to a replacement that cannot start
    // while the old router still reports a loading worker.
    #[error("{0}. Quip could not confirm that the worker stopped. {RECOVERY}")]
    UnconfirmedUnload(String),
    #[error("llama.cpp stopped loading {model} before it was ready")]
    Interrupted { model: String },
    #[error("llama.cpp refused to load {model} (HTTP {status})")]
    Refused { model: String, status: u16 },
    #[error("llama.cpp reported an unreadable status for {model}")]
    InvalidStatus { model: String },
    #[error("{message}")]
    Placement { verdict: Verdict, message: String },
    /// A resident worker cannot be admitted or left in service.
    #[error("{0}")]
    ResidentLimit(String),
    /// The fixed worker is still fully offloaded but lacks its reserve.
    #[error("{message}")]
    PoolReserve { worker: Worker, message: String },
    /// A host condition Quip does not wait out.
    #[error("{0}")]
    Host(String),
}

/// What full GPU offload checks around each load.
/// The persistent notice of a split load llama.cpp kept without pipeline
/// parallelism (design section 2.6).
pub(super) const PIPELINE_OFF_NOTICE: &str = "llama.cpp turned pipeline parallelism off for this \
     load because its compute buffers did not fit with it on, so prompts prefill more slowly. A \
     capacity probe finds a context that fits with it on.";

pub(super) struct Offload {
    pub placement: PlacementCheck,
    /// Reads the host and every GPU of the launch without creating a CUDA
    /// context.
    pub gpu: GpuRead,
    /// The last full load of this preset and context on each GPU.
    pub expected: ExpectedVram,
    /// The planning estimate of the worker's VRAM for this model and
    /// backend build, which sizes a load until a full load is recorded.
    pub estimate: Option<VramModel>,
    /// What each GPU holds of a model split across several; `None` on one
    /// GPU.
    pub split: Option<SplitLoad>,
}

/// What each GPU of a split launch holds, which sizes each GPU's need.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SplitLoad {
    /// Number of physical slots on a staged multi-sequence worker.
    pub fixed_slots: Option<u8>,
    /// The weights' layer layout the split divides.
    pub layout: LayerLayout,
    /// Each GPU's part of the model with full offload, in CUDA order.
    pub devices: Vec<DeviceLoad>,
    /// `H(C)`: the pinned host memory of the split's graph inputs at the
    /// launch's context, which a load needs available beside the 16 GiB
    /// floor.
    pub host_bytes: u64,
}

/// Per-device forecast and exact context counters derived together from
/// one staged model section. The ordinary single-slot path has no pool.
#[derive(Clone, Debug)]
pub(super) struct PoolBudget {
    pub slots: u8,
    pub shared_pool: Option<u32>,
    pub context_bytes: Vec<u64>,
    pub free_mib: Vec<u64>,
    pub reserve_mib: u64,
    /// The single-slot worker that would replace this pool on a cold
    /// shortage. Its tensor split and host buffers can both differ.
    pub ordinary: Option<OrdinaryBudget>,
}

#[derive(Clone, Debug)]
pub(super) struct OrdinaryBudget {
    need: LoadNeed,
    host_bytes: u64,
}

impl OrdinaryBudget {
    pub(super) fn new(model: &VramModel, context_tokens: u32, split: Option<&SplitLoad>) -> Self {
        Self {
            need: LoadNeed {
                context_tokens,
                mib: forecast_mib(model, u64::from(context_tokens), split),
                source: NeedSource::Estimated,
            },
            host_bytes: split.map_or(0, |load| load.host_bytes),
        }
    }
}

impl PoolBudget {
    pub(super) fn checkpoint_bytes(&self) -> u64 {
        if self.slots > 1 {
            (u64::from(self.slots) * 8 * 631 * (1 << 20)).div_ceil(10)
        } else {
            0
        }
    }

    /// The forecast admits a cold load. Only the current reading can
    /// establish that every card still has its reserve after loading.
    /// A short reading alone does not disqualify this worker.
    fn check_reserve(
        &self,
        gpu: Option<&GpuState>,
        worker: Option<Worker>,
    ) -> Result<(), LoadError> {
        let Some(gpu) = gpu.filter(|gpu| gpu.devices.len() == self.free_mib.len()) else {
            return Err(LoadError::Host(
                "Could not verify free memory on every GPU of the worker.".into(),
            ));
        };
        if let Some(device) = gpu
            .devices
            .iter()
            .find(|device| device.free_mib < self.reserve_mib)
        {
            let message = format!(
                "The worker needs {} MiB free on each GPU after loading. Only {} MiB remain on {}.",
                grouped(self.reserve_mib),
                grouped(device.free_mib),
                device.label()
            );
            return Err(match worker {
                Some(worker) => LoadError::PoolReserve { worker, message },
                None => LoadError::Host(message),
            });
        }
        Ok(())
    }

    /// Keep the mixed-workload reserve even when a previous cold load
    /// fitted with less free memory. A larger observed load raises the floor.
    pub(super) fn need(&self, context_tokens: u32, previous: Option<&[FullLoad]>) -> LoadNeed {
        let mut mib = self.free_mib.clone();
        if let Some(previous) = previous {
            for (required, last) in mib.iter_mut().zip(previous) {
                *required = (*required).max(last.worker_mib.saturating_add(self.reserve_mib));
            }
        }
        LoadNeed {
            context_tokens,
            mib,
            source: NeedSource::Estimated,
        }
    }
}

/// Predict a full load including the physical reserve on each device.
/// Capped probes and regular loads must use the same memory model.
pub(super) fn forecast_mib(
    estimate: &VramModel,
    context: u64,
    split: Option<&SplitLoad>,
) -> Vec<u64> {
    match split {
        None => vec![required_free_bytes(estimate, context).div_ceil(MIB)],
        Some(split) => split
            .devices
            .iter()
            .map(|load| {
                (estimate.predict_device(&split.layout, load, context)
                    + GPU_RESERVE_BYTES
                    + GPU_CREEP_BYTES)
                    .div_ceil(MIB)
            })
            .collect(),
    }
}

/// The free memory a load needs at least on each GPU, in MiB and CUDA
/// order, when nothing better is known: what `weights` puts on the GPU, or
/// for a split each GPU's blocks with the projector on the first and the
/// output layer on the last, plus a fixed overhead and the reserve. The
/// context is left out, so this only catches clear shortfalls.
pub(super) fn lower_bound_mib(weights: WeightPlacement, split: Option<&SplitLoad>) -> Vec<u64> {
    let Some(split) = split else {
        return vec![weights.gpu_mib() + FALLBACK_OVERHEAD_MIB + RESERVE_MIB];
    };
    split
        .devices
        .iter()
        .map(|load| {
            let bytes = load.block_bytes
                + if load.projector {
                    weights.projector_bytes
                } else {
                    0
                }
                + if load.output {
                    split.layout.output_bytes
                } else {
                    0
                };
            bytes.div_ceil(MIB) + FALLBACK_OVERHEAD_MIB + RESERVE_MIB
        })
        .collect()
}

pub(super) struct Loader {
    pub(super) load_allowed: std::sync::OnceLock<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub(super) router: Router,
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(super) approval: std::sync::OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(super) independent_gpu: std::sync::OnceLock<String>,
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(super) survey_reads: std::sync::OnceLock<Arc<tokio::sync::RwLock<()>>>,
    /// The router's process ID; its only child is the model's worker.
    router_pid: u32,
    pub(super) context_tokens: u32,
    /// Only GPU offload is checked; the CPU profile holds everything in host
    /// memory by design.
    offload: Option<Offload>,
    pool: Option<PoolBudget>,
    timing: LoadTiming,
    clock: Arc<dyn WaitClock>,
    waiting: WaitStatus,
    /// Only one admission can load, poll the GPU or publish a wait.
    /// An already admitted sibling can still verify its worker while
    /// this dispatch sleeps between polls.
    dispatch: Mutex<()>,
    // A checked slot can wait for the GPU while another request is
    // trying to load. Never tie its wakeup to the loading mutex.
    fixed_check: Mutex<()>,
    fixed_wait: WaitStatus,
    state: Mutex<LoadState>,
    /// Limits are immutable within a launch. A missing later reading
    /// cannot turn a capped load into an uncapped one.
    limited: AtomicBool,
    /// Where loads that are not entirely on the GPU are reported.
    health: Option<Arc<HealthMonitor>>,
    /// `allow_partial_offload`: keep a degraded load instead of unloading
    /// it.
    keep_partial: bool,
    host_floor: Option<(u64, LinuxRoot)>,
}

impl Loader {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn share_writes(&self, writers: &super::vram::Writers) {
        if let Some(gpu) = &self.offload {
            gpu.expected.share_writes(writers);
        }
    }

    pub fn new(
        router: Router,
        router_pid: u32,
        context_tokens: u32,
        offload: Option<Offload>,
        timing: LoadTiming,
    ) -> Self {
        Self {
            router,
            router_pid,
            context_tokens,
            offload,
            pool: None,
            load_allowed: Default::default(),
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            approval: std::sync::OnceLock::new(),
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            independent_gpu: std::sync::OnceLock::new(),
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            survey_reads: std::sync::OnceLock::new(),
            timing,
            clock: Arc::new(TokioClock),
            waiting: WaitStatus::default(),
            dispatch: Mutex::default(),
            fixed_check: Mutex::default(),
            fixed_wait: WaitStatus::default(),
            state: Mutex::default(),
            limited: AtomicBool::new(false),
            health: None,
            keep_partial: false,
            host_floor: None,
        }
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn check_approval(&self) -> Result<(), String> {
        if self.approval.get().is_some_and(|current| !current()) {
            return Err("the approval for this fixed worker changed".into());
        }
        Ok(())
    }

    pub(super) fn with_pool(mut self, pool: Option<PoolBudget>) -> Self {
        self.pool = pool;
        self
    }

    pub fn with_host_floor(mut self, floor: Option<u64>) -> Self {
        self.host_floor = floor.map(|required| (required, LinuxRoot::system()));
        self
    }

    /// Report degraded loads to `health`, and with `keep_partial` keep
    /// them.
    pub fn with_health(mut self, health: Option<Arc<HealthMonitor>>, keep_partial: bool) -> Self {
        self.health = health;
        self.keep_partial = keep_partial;
        self
    }

    #[cfg(test)]
    pub fn with_clock(mut self, clock: Arc<dyn WaitClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Why a dispatch is waiting for the GPU, while one is.
    pub fn wait_status(&self) -> Option<String> {
        self.fixed_wait.get().or_else(|| self.waiting.get())
    }

    /// A long slot wait or prompt encoding can outlive a GPU reading.
    /// Recheck without loading or unloading the worker under its siblings.
    pub(super) async fn fixed_dispatch(
        &self,
        gate: &super::LlamaGate,
        worker: Worker,
    ) -> Result<Instant, LlamaError> {
        let activity = &gate.activity;
        let pool = self.pool.as_ref().ok_or(LlamaError::InvalidStatus)?;
        let _guard = self.fixed_check.lock().await;
        let _waiting = Waiting(&self.fixed_wait);
        let mut dispatch = Dispatch::default();
        let mut short = 0;
        let mut foreign = false;
        loop {
            if activity.retiring() {
                return Err(LlamaError::Busy);
            }
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            self.check_approval().map_err(LlamaError::Admission)?;
            let sampled = self.clock.now();
            let result = self
                .admit(
                    None,
                    Target::Resident(activity, Some(worker)),
                    None,
                    &mut dispatch,
                )
                .await;
            let was_foreign = foreign;
            foreign = matches!(result, Ok(Admit::ForeignCompute(_)));
            let message = match result {
                Err(error @ LoadError::ResidentLimit(_)) => {
                    activity.retire();
                    return Err(LlamaError::Admission(error.to_string()));
                }
                _ if activity.retiring() => return Err(LlamaError::Busy),
                Ok(Admit::Wait(reason) | Admit::ForeignCompute(reason)) => {
                    short = 0;
                    reason
                }
                Ok(Admit::Go(Some(gpu))) if gpu.devices.len() == pool.free_mib.len() => {
                    match pool.check_reserve(Some(&gpu), Some(worker)) {
                        Ok(()) => return Ok(sampled),
                        Err(reason) => {
                            short += 1;
                            if short >= LOW_RESERVE_READINGS {
                                Box::pin(gate.slots.confirm_pressure(gate, worker)).await;
                                if gate.slots.recoverable() && !gate.slots.closed() {
                                    short = 0;
                                    continue;
                                }
                                return Err(LlamaError::Admission(reason.to_string()));
                            }
                            reason.to_string()
                        }
                    }
                }
                Ok(Admit::Go(_)) => return Err(LlamaError::InvalidStatus),
                Err(error) => return Err(LlamaError::Admission(error.to_string())),
            };
            dispatch.waited = true;
            self.fixed_wait.replace(Some(message));
            // Only the sleep between consecutive foreign-compute readings
            // can yield. Clear eligibility before each fresh reading.
            let _wait = foreign.then(|| activity.wait_for_slot_gpu(was_foreign));
            self.clock.sleep(self.timing.gpu_poll).await;
        }
    }

    /// Re-sample after an idle observation. A foreign process, a failed
    /// reading or a host limit is not proof of a permanently short pair.
    pub(super) async fn short_reserve(&self, activity: &Activity, worker: Worker) -> bool {
        let Some(pool) = &self.pool else { return false };
        match self
            .admit(
                None,
                Target::Resident(activity, Some(worker)),
                None,
                &mut Dispatch::default(),
            )
            .await
        {
            Ok(Admit::Go(gpu)) => matches!(
                pool.check_reserve(gpu.as_ref(), Some(worker)),
                Err(LoadError::PoolReserve { .. })
            ),
            Err(LoadError::ResidentLimit(_)) => {
                activity.retire();
                false
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub(super) async fn bound_devices(&self) -> Result<Vec<String>, String> {
        let gpu = self.gpu_state().await.ok_or("Missing GPU inventory.")?;
        if gpu.devices.is_empty()
            || gpu
                .devices
                .iter()
                .any(|row| row.unlisted || row.uuid.is_empty())
        {
            return Err("A worker device disappeared.".into());
        }
        Ok(gpu.devices.into_iter().map(|row| row.uuid).collect())
    }

    fn model(&self) -> String {
        self.router.model_id.clone()
    }

    /// Capacity of one chat when all other slots are free. Keep the same
    /// metadata and alignment allowance as the reservation ledger.
    pub(super) fn shared_window(&self) -> Option<u64> {
        let pool = self.pool.as_ref()?;
        let total = pool.shared_pool?;
        let layout =
            crate::capacity::plan::LinuxLayout::shared(pool.slots, Default::default(), total)
                .ok()?;
        layout.usable_pool()
    }

    pub(super) fn shared_pool(&self) -> Option<u64> {
        self.pool.as_ref()?.shared_pool.map(u64::from)
    }

    pub(super) fn fixed_count(&self) -> Option<u8> {
        let offload = self.offload.as_ref()?;
        match &offload.split {
            Some(split) => split.fixed_slots,
            None => self
                .pool
                .as_ref()
                .filter(|pool| pool.context_bytes.len() == 1 && pool.free_mib.len() == 1)
                .map(|pool| pool.slots),
        }
    }

    /// Use the exact worker whose full load was checked. A new server
    /// process, including one with the same PID, has different slots.
    pub(super) async fn fixed_worker(
        &self,
        scan: super::slots::Discovery,
    ) -> Result<super::slots::Identity, LlamaError> {
        let offload = self
            .offload
            .as_ref()
            .filter(|_| !self.keep_partial)
            .ok_or(LlamaError::InvalidStatus)?;
        let count = self.fixed_count().ok_or(LlamaError::InvalidStatus)?;
        let devices = match &offload.split {
            None if count == 1 || self.shared_pool().is_some() => 1,
            Some(split) if (2..=16).contains(&count) && split.devices.len() >= 2 => {
                split.devices.len()
            }
            _ => return Err(LlamaError::InvalidStatus),
        };
        let state = self.state.lock().await;
        let worker = state.worker.ok_or(LlamaError::InvalidStatus)?;
        if state.failure.is_some()
            || offload
                .placement
                .discover(self.router_pid, Some(scan))
                .await
                != Some(worker)
        {
            return Err(LlamaError::InvalidStatus);
        }
        Ok(super::slots::Identity {
            worker,
            count: usize::from(count),
            window: self
                .shared_window()
                .unwrap_or(u64::from(self.context_tokens)),
            shared_pool: self.shared_pool(),
            devices,
        })
    }

    fn placement(&self) -> Option<&PlacementCheck> {
        self.offload.as_ref().map(|offload| &offload.placement)
    }

    /// Loading progress reported on the router's event stream, or nothing
    /// without GPU offload.
    fn progress(&self) -> u64 {
        self.placement().map_or(0, PlacementCheck::load_progress)
    }

    /// One reading of the host and GPU, or `None` without GPU offload or
    /// when the reading fails.
    async fn gpu_state(&self) -> Option<GpuState> {
        let read = self.offload.as_ref()?.gpu.clone();
        let router = self.router_pid;
        // Register before queueing. Dropping the awaiter cannot stop a
        // blocking driver call, so only the job may release its guard.
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        let guard = match self.survey_reads.get() {
            Some(reads) => Some(reads.clone().read_owned().await),
            None => None,
        };
        let gpu = tokio::task::spawn_blocking(move || {
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            let _guard = guard;
            read(router)
        })
        .await
        .ok()?
        .ok()?;
        if gpu.limited() {
            self.limited.store(true, Ordering::Release);
        }
        Some(gpu)
    }

    /// A PID in an earlier placement report is not enough. Check the
    /// worker start time again after reading the process list.
    async fn capped_worker<'a>(
        &self,
        activity: &Activity,
        gpu: Option<&'a GpuState>,
        worker: Option<Worker>,
    ) -> Result<Option<(&'a GpuState, u32)>, LoadError> {
        if !self.limited.load(Ordering::Acquire) {
            return Ok(None);
        }
        let unverifiable = || {
            LoadError::ResidentLimit(
                "Could not verify the resident worker against the GPU memory limits.".into(),
            )
        };
        let gpu = gpu.filter(|gpu| gpu.limited()).ok_or_else(unverifiable)?;
        let worker = worker.ok_or_else(unverifiable)?;
        let offload = self.offload.as_ref().ok_or_else(unverifiable)?;
        let count = offload
            .split
            .as_ref()
            .map_or(1, |split| split.devices.len());
        if gpu.devices.len() != count
            || offload
                .placement
                .discover(self.router_pid, activity.discovery())
                .await
                != Some(worker)
        {
            return Err(unverifiable());
        }
        Ok(Some((gpu, worker.pid)))
    }

    /// Make sure the model is loaded with verified placement, waiting while
    /// the GPU cannot take it. A model that is already loaded and verified
    /// sends nothing but a status read and, with GPU offload, one GPU reading.
    /// While the dispatch waits, `activity` lets the idle release unload the
    /// model between readings.
    pub async fn ensure_loaded(
        &self,
        activity: &Activity,
        recover_pair: bool,
    ) -> Result<(), LoadError> {
        let _dispatch = self.dispatch.lock().await;
        let _waiting = Waiting(&self.waiting);
        let mut dispatch = Dispatch {
            cold_short: recover_pair.then_some(0),
            ..Dispatch::default()
        };
        let mut wait: Option<GpuWait<'_>> = None;
        let mut low = None;
        loop {
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            self.check_approval().map_err(LoadError::Host)?;
            let reading = match &wait {
                Some(wait) => Some(wait.reading().await),
                None => None,
            };
            let mut state = self.state.lock().await;
            if activity.retiring() {
                return Err(LoadError::Host(
                    "Waiting for a worker outside its GPU memory limits to unload.".into(),
                ));
            }
            let message = match self.pass(&mut state, &mut dispatch, activity).await {
                Err(error @ LoadError::ResidentLimit(_)) => {
                    state.worker = None;
                    state.kept = None;
                    activity.retire();
                    return Err(error);
                }
                _ if activity.retiring() => {
                    return Err(LoadError::Host(
                        "The worker is unloading after a GPU memory check failed.".into(),
                    ));
                }
                Err(error @ LoadError::PoolReserve { worker, .. }) if recover_pair => {
                    // Idle release can replace a worker between polls.
                    let count = match low {
                        Some((previous, count)) if previous == worker => count + 1,
                        _ => 1,
                    };
                    if count >= LOW_RESERVE_READINGS {
                        return Err(error);
                    }
                    low = Some((worker, count));
                    error.to_string()
                }
                Ok(Pass::Wait(message)) => {
                    low = None;
                    message
                }
                Ok(Pass::Failed(failed)) => {
                    low = None;
                    let message = failed.message.clone();
                    state.failure = Some(failed);
                    message
                }
                done => {
                    if matches!(done, Ok(Pass::Ready)) {
                        state.failure = None;
                    }
                    // The lease holds the model again before idle release
                    // can start another unload.
                    drop(wait.take());
                    drop(reading);
                    // Loading can outlive the decision that authorized it.
                    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
                    self.check_approval().map_err(LoadError::Host)?;
                    return done.map(|_| ());
                }
            };
            drop(state);
            dispatch.waited = true;
            if wait.is_none() {
                wait = Some(activity.wait_for_gpu());
            }
            drop(reading);
            self.waiting.replace(Some(message));
            self.clock.sleep(self.timing.gpu_poll).await;
        }
    }

    /// Admit, load and verify once.
    async fn pass(
        &self,
        state: &mut LoadState,
        dispatch: &mut Dispatch,
        activity: &Activity,
    ) -> Result<Pass, LoadError> {
        let fixed_pool = match self.fixed_count() {
            Some(_) => Some(self.pool.as_ref().ok_or_else(|| {
                LoadError::Host("The worker has no staged memory budget.".into())
            })?),
            None => None,
        };
        let started = Instant::now();
        let (mut progress, mut progressed) = (self.progress(), started);
        let mut requests = 0;
        let mut requested = None;
        let mut admitted = None;
        let mut mark = None;
        let mut unreachable = 0;
        loop {
            let status = self.router.state().await;
            if let Some(reason) = &state.pending_unload {
                if !matches!(status, Ok(ModelState::Unloaded | ModelState::Failed { .. })) {
                    return Err(LoadError::UnconfirmedUnload(reason.clone()));
                }
                state.pending_unload = None;
            }
            let model = match status {
                Ok(model) => {
                    activity.observe(model);
                    unreachable = 0;
                    Some(model)
                }
                Err(LlamaError::ListenerUnverified) => return Err(LoadError::ListenerUnavailable),
                Err(LlamaError::Starting | LlamaError::Unreachable) => {
                    unreachable += 1;
                    if unreachable >= self.timing.unresponsive_polls {
                        return Err(LoadError::Unresponsive {
                            model: self.model(),
                        });
                    }
                    None
                }
                Err(_) => {
                    return Err(LoadError::InvalidStatus {
                        model: self.model(),
                    });
                }
            };
            match model {
                Some(ModelState::Loaded | ModelState::Sleeping) => {
                    match self.check_placement(state, mark, activity).await {
                        Ok(()) => {}
                        // A spill may be waited out; an unverifiable load
                        // stays unverifiable however the GPU changes.
                        Err(LoadError::Placement {
                            verdict: verdict @ Verdict::Spilled(_),
                            message,
                        }) => {
                            let at = requested.unwrap_or_else(|| self.clock.now());
                            let after = self.gpu_state().await;
                            return match self.failure(at, admitted.as_ref(), after, &message) {
                                Some(failure) => Ok(Pass::Failed(failure)),
                                None => Err(LoadError::Placement { verdict, message }),
                            };
                        }
                        Err(error) => return Err(error),
                    }
                    // Even a loaded model never competes with another
                    // compute job.
                    let full_window =
                        u64::from(self.context_tokens) == quip_types::FULL_CONTEXT_TOKENS;
                    let target = Target::Resident(activity, state.worker);
                    return Ok(match self.admit(None, target, None, dispatch).await? {
                        Admit::Wait(message) | Admit::ForeignCompute(message) => {
                            Pass::Wait(message)
                        }
                        Admit::Go(gpu) => {
                            if let Some(pool) = fixed_pool {
                                pool.check_reserve(gpu.as_ref(), state.worker)?;
                            }
                            if full_window
                                && let Some(state) = gpu
                                && let Some(device) = state
                                    .devices
                                    .iter()
                                    .find(|device| device.free_mib < RESERVE_MIB)
                            {
                                return Err(LoadError::Host(format!(
                                    "The 1M window needs {RESERVE_MIB} MiB free on the GPU after loading. Only {} MiB remain on {}.",
                                    device.free_mib, device.uuid
                                )));
                            }
                            // Recheck even a previously verified worker. The
                            // profile was qualified by a separate process.
                            if full_window && !self.router.full_slot().await.unwrap_or(false) {
                                return Err(LoadError::Host(
                                    "The loaded llama.cpp worker did not confirm one 1,048,576-token slot. Run quip probe --full-context before retrying.".into(),
                                ));
                            }
                            Pass::Ready
                        }
                    });
                }
                Some(ModelState::Failed { exit_code }) if requested.is_some() => {
                    let after = self.gpu_state().await;
                    let error = LoadError::Failed {
                        model: self.model(),
                        exit_code,
                        detail: format!("{}{}", gpu_facts(after.as_ref()), self.hint()),
                    };
                    let at = requested.unwrap_or_else(|| self.clock.now());
                    return match self.failure(at, admitted.as_ref(), after, &error.to_string()) {
                        Some(failure) => Ok(Pass::Failed(failure)),
                        None => Err(error),
                    };
                }
                Some(ModelState::Unloaded) if requested.is_some() => {
                    return Err(LoadError::Interrupted {
                        model: self.model(),
                    });
                }
                // An unloaded model, or one whose earlier load failed, gets a
                // new worker once the GPU can take it.
                Some(ModelState::Unloaded | ModelState::Failed { .. }) => {
                    if requests == MAX_LOAD_REQUESTS {
                        return Err(LoadError::Refused {
                            model: self.model(),
                            status: 400,
                        });
                    }
                    match self
                        .admit(self.need(), Target::Load, state.failure.as_ref(), dispatch)
                        .await?
                    {
                        Admit::Wait(message) | Admit::ForeignCompute(message) => {
                            return Ok(Pass::Wait(message));
                        }
                        Admit::Go(gpu) => admitted = gpu,
                    }
                    if let Some((floor, linux)) = &self.host_floor {
                        crate::capacity::probe::measure::admit_full_window_load(
                            *floor,
                            admitted.as_ref().map(|gpu| gpu.available_ram_kib),
                            linux,
                            self.router_pid,
                        )
                        .await
                        .map_err(LoadError::Host)?;
                    }
                    requests += 1;
                    state.worker = None;
                    state.kept = None;
                    if let Some(placement) = self.placement() {
                        mark = Some(placement.mark().await);
                    }
                    let at = self.clock.now();
                    match self.request_load().await? {
                        LoadRequest::Started => requested = Some(at),
                        // Another client started a load first. The poll
                        // below follows it.
                        LoadRequest::AlreadyRunning => mark = None,
                        // Only answered requests count toward the limit.
                        LoadRequest::Retry => requests -= 1,
                    }
                }
                Some(ModelState::Loading) | None => {}
            }
            let (now, current) = (Instant::now(), self.progress());
            if current != progress {
                (progress, progressed) = (current, now);
            }
            let error = if now >= progressed + self.timing.stall {
                LoadError::Stalled {
                    model: self.model(),
                    seconds: self.timing.stall.as_secs(),
                }
            } else if now >= started + self.timing.limit {
                LoadError::Timeout {
                    model: self.model(),
                    seconds: self.timing.limit.as_secs(),
                }
            } else {
                sleep(self.timing.poll).await;
                continue;
            };
            // Record this before awaiting the router. Cancellation during
            // shutdown must not give the next caller a fresh stall timer.
            state.pending_unload = Some(error.to_string());
            if self.unload(activity).await.is_err() {
                return Err(LoadError::UnconfirmedUnload(error.to_string()));
            }
            state.pending_unload = None;
            return Err(error);
        }
    }

    /// The free memory a load needs on each GPU, or nothing without GPU
    /// offload or when partial offload may put what does not fit on the
    /// CPU.
    fn need(&self) -> Option<LoadNeed> {
        if self.keep_partial {
            return None;
        }
        let offload = self.offload.as_ref()?;
        if let Some(pool) = &self.pool {
            return Some(pool.need(self.context_tokens, offload.expected.last().as_deref()));
        }
        let context = u64::from(self.context_tokens);
        let weights = offload.placement.expected();
        let (mib, source) = match (offload.expected.last(), offload.estimate, &offload.split) {
            // A load that fit with less than the reserve free does not wait
            // for more, on any GPU.
            (Some(last), _, _) => (
                last.iter()
                    .map(|last| last.worker_mib + RESERVE_MIB.min(last.free_after_mib))
                    .collect(),
                NeedSource::Measured,
            ),
            (_, Some(estimate), split) => (
                forecast_mib(&estimate, context, split.as_ref()),
                NeedSource::Estimated,
            ),
            (_, None, split) => (
                lower_bound_mib(weights, split.as_ref()),
                NeedSource::LowerBound,
            ),
        };
        Some(LoadNeed {
            context_tokens: self.context_tokens,
            mib,
            source,
        })
    }

    /// The system memory a dispatch needs available: 16 GiB, and for a
    /// load split across several GPUs also the split's pinned graph inputs,
    /// which a loaded model already holds.
    fn minimum_ram_kib(&self, loading: bool) -> u64 {
        let inputs = match &self.offload {
            Some(Offload {
                split: Some(split), ..
            }) if loading => split.host_bytes.div_ceil(1024),
            Some(_) if loading => self
                .pool
                .as_ref()
                .map_or(0, |pool| pool.checkpoint_bytes().div_ceil(1024)),
            _ => 0,
        };
        MINIMUM_AVAILABLE_RAM_KIB + inputs
    }

    fn ordinary_fits_instead(&self, gpu: &GpuState, need: Option<&LoadNeed>) -> bool {
        let Some((pool, need)) = self.pool.as_ref().zip(need) else {
            return false;
        };
        if pool.slots < 2
            || need.mib.len() != gpu.devices.len()
            || gpu.busy()
            || gpu.devices.iter().any(|card| card.unlisted)
        {
            return false;
        }
        if gpu.available_ram_kib >= self.minimum_ram_kib(true)
            && gpu.devices.iter().zip(&need.mib).all(|(gpu, need)| {
                gpu.free_mib >= *need
                    && gpu
                        .limit_mib
                        .is_none_or(|limit| *need <= limit.saturating_add(pool.reserve_mib))
            })
        {
            return false;
        }
        let Some(ordinary) = &pool.ordinary else {
            return false;
        };
        if ordinary.need.context_tokens != self.context_tokens
            || ordinary.need.mib.len() != gpu.devices.len()
        {
            return false;
        }
        matches!(
            admission(
                gpu,
                Some(&ordinary.need),
                MINIMUM_AVAILABLE_RAM_KIB + ordinary.host_bytes.div_ceil(1024)
            ),
            Admission::Admit
        ) && matches!(
            gpu.load_limit_wait(&ordinary.need.mib, RESERVE_MIB),
            Ok(None)
        )
    }

    /// Check the dispatch against the GPU. `target` says whether it loads
    /// the model first. Without GPU offload everything is admitted. Before
    /// the dispatch first waits, an unreadable GPU, low system memory or a
    /// GPU of a split the driver no longer lists blocks it; once it waits,
    /// all are waited out, an unreadable GPU for at most
    /// `UNREADABLE_READINGS` readings in a row.
    async fn admit(
        &self,
        need: Option<LoadNeed>,
        target: Target<'_>,
        failure: Option<&Failure>,
        dispatch: &mut Dispatch,
    ) -> Result<Admit, LoadError> {
        if self.offload.is_none() {
            return Ok(Admit::Go(None));
        }
        let loading = matches!(target, Target::Load);
        let Some(gpu) = self.gpu_state().await else {
            if let Some(count) = &mut dispatch.cold_short {
                *count = 0;
            }
            if !loading && self.limited.load(Ordering::Acquire) {
                return Err(LoadError::ResidentLimit(
                    "Could not verify the worker's GPU memory use.".into(),
                ));
            }
            dispatch.unreadable += 1;
            if dispatch.waited && dispatch.unreadable < UNREADABLE_READINGS {
                return Ok(Admit::Wait(format!(
                    "Quip could not read the GPU's memory and compute processes. It tries \
                     again in {} seconds, and blocks the run after {} more failed readings in \
                     a row.",
                    self.timing.gpu_poll.as_secs(),
                    UNREADABLE_READINGS - dispatch.unreadable
                )));
            }
            return Err(LoadError::Host(
                "could not verify NVIDIA GPU admission".into(),
            ));
        };
        // Admission and the final send must still concern the same
        // physical card, even if the driver changed device indices.
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        if let Some(expected) = self.independent_gpu.get()
            && !matches!(gpu.devices.as_slice(), [card] if !card.unlisted && card.uuid == *expected)
        {
            return Err(LoadError::ResidentLimit("The worker's GPU changed.".into()));
        }
        dispatch.unreadable = 0;
        let mut need = need;
        let mut limit_wait = None;
        if let Some(count) = &mut dispatch.cold_short {
            // Only reduce a cold allocation after consecutive readings on
            // which the ordinary worker could run on these same devices.
            if loading && self.ordinary_fits_instead(&gpu, need.as_ref()) {
                *count += 1;
                if *count >= LOW_RESERVE_READINGS {
                    return Err(LoadError::SmallerPool);
                }
                return Ok(Admit::Wait(
                    "Waiting for enough memory for parallel chats.".into(),
                ));
            }
            *count = 0;
        }
        if let Target::Resident(activity, worker) = target {
            // A sibling can borrow the fixed pool's reserve briefly.
            // Its existing final check retries that condition only.
            let reserve = if self.pool.is_some() { 0 } else { RESERVE_MIB };
            if let Some((gpu, pid)) = self.capped_worker(activity, Some(&gpu), worker).await? {
                gpu.check_resident_limits(pid, reserve)
                    .map_err(LoadError::ResidentLimit)?;
            }
        } else if gpu.limited() {
            let reserve = self
                .pool
                .as_ref()
                .map_or(RESERVE_MIB, |pool| pool.reserve_mib);
            let unverified = || {
                LoadError::Host(
                    "This load has no verified VRAM estimate for the selected GPU limits.".into(),
                )
            };
            let request = need.as_mut().ok_or_else(unverified)?;
            match request.source {
                NeedSource::Estimated => {}
                NeedSource::LowerBound => return Err(unverified()),
                NeedSource::Measured => {
                    // A past load may have left less than the normal
                    // reserve. Do not count that shortfall as usable.
                    let last = self
                        .offload
                        .as_ref()
                        .and_then(|o| o.expected.last())
                        .ok_or_else(unverified)?;
                    request.mib = last
                        .iter()
                        .map(|row| row.worker_mib.saturating_add(reserve))
                        .collect();
                }
            }
            limit_wait = gpu
                .load_limit_wait(&request.mib, reserve)
                .map_err(LoadError::Host)?;
        }
        match admission(&gpu, need.as_ref(), self.minimum_ram_kib(loading)) {
            Admission::Refuse(Refusal::HostMemory(message)) if dispatch.waited => {
                Ok(Admit::Wait(format!(
                    "{message}; {} GiB is available. Waiting for system memory.",
                    gib(gpu.available_ram_kib)
                )))
            }
            Admission::Refuse(Refusal::GpuGone { label }) if dispatch.waited => {
                Ok(Admit::Wait(gone_while_waiting(&label)))
            }
            Admission::Refuse(refusal) => Err(LoadError::Host(refusal.into_message())),
            Admission::Block(message) => Err(LoadError::Host(message)),
            Admission::Wait(message) if !loading && need.is_none() => {
                Ok(Admit::ForeignCompute(message))
            }
            Admission::Wait(message) => Ok(Admit::Wait(message)),
            Admission::Admit => {
                if let Some(message) = limit_wait {
                    return Ok(Admit::Wait(message));
                }
                Ok(
                    match failure.filter(|failure| {
                        !failure.may_retry(self.clock.now(), &gpu, self.timing.retry_interval)
                    }) {
                        Some(failure) => Admit::Wait(failure.message.clone()),
                        None => Admit::Go(Some(gpu)),
                    },
                )
            }
        }
    }

    /// A load that failed or spilled waits when the same load fit before, or
    /// when another compute process was on the GPU around it and may have
    /// taken its memory. Otherwise the load does not fit this GPU and waiting
    /// would hide that, so it returns nothing. `admitted` is the reading that
    /// admitted the load and `after` one taken after it failed.
    fn failure(
        &self,
        at: Instant,
        admitted: Option<&GpuState>,
        after: Option<GpuState>,
        error: &str,
    ) -> Option<Failure> {
        let offload = self.offload.as_ref()?;
        let readings: Vec<&GpuState> = admitted.into_iter().chain(after.as_ref()).collect();
        let beside = readings.iter().any(|gpu| gpu.busy());
        if offload.expected.last().is_none() && !beside {
            return None;
        }
        let gpus = readings.first()?.devices.len();
        let free_mib = (0..gpus)
            .map(|index| {
                readings
                    .iter()
                    .filter_map(|gpu| gpu.devices.get(index))
                    .map(|device| device.free_mib)
                    .min()
                    .unwrap_or_default()
            })
            .collect();
        Some(Failure {
            at,
            free_mib,
            compute: after.as_ref().or(admitted)?.foreign(),
            message: format!(
                "{error}. Waiting for more free GPU memory or a change in the {} compute \
                 processes; {}",
                if gpus > 1 { "GPUs'" } else { "GPU's" },
                self.retry_note()
            ),
        })
    }

    fn retry_note(&self) -> String {
        format!(
            "Quip loads it again at most once every {} minutes.",
            self.timing.retry_interval.as_secs().div_ceil(60)
        )
    }

    async fn request_load(&self) -> Result<LoadRequest, LoadError> {
        self.router
            .verify()
            .map_err(|_| LoadError::ListenerUnavailable)?;
        // GPU, host and placement checks all awaited since admission.
        // Authorize each individual load attempt, including a retry.
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        self.check_approval().map_err(LoadError::Host)?;
        if self.load_allowed.get().is_some_and(|allowed| !allowed()) {
            return Err(LoadError::Host(
                "The saved GPU limits changed before loading.".into(),
            ));
        }
        match self.router.control.load(&self.router.model_id).await {
            Ok(request) => Ok(request),
            Err(LlamaError::Starting | LlamaError::Unreachable) => Ok(LoadRequest::Retry),
            Err(LlamaError::LoadRefused(status)) => Err(LoadError::Refused {
                model: self.model(),
                status,
            }),
            Err(_) => Err(LoadError::InvalidStatus {
                model: self.model(),
            }),
        }
    }

    /// Classify the loaded model's placement, unless `state` already
    /// verified or kept this load. `mark` is the event stream's position
    /// before a load this dispatch requested.
    async fn check_placement(
        &self,
        state: &mut LoadState,
        mark: Option<Mark>,
        activity: &Activity,
    ) -> Result<(), LoadError> {
        let Some(offload) = &self.offload else {
            return Ok(());
        };
        let placement = &offload.placement;
        let worker = placement
            .discover(self.router_pid, activity.discovery())
            .await;
        if worker.is_some() && state.worker == worker {
            return Ok(());
        }
        // A kept load whose worker is unknown is the same load while the
        // router has reported no other.
        if worker.is_none()
            && mark.is_none()
            && state
                .kept
                .is_some_and(|kept| kept == placement.current_mark())
        {
            return Ok(());
        }
        // A load this check requested must match its own memory report. A
        // model found loading or loaded uses the router's latest report.
        let report = match mark {
            Some(mark) => placement.report_after(mark).await,
            None => placement.current_report().await,
        };
        let error = if self.pool.as_ref().is_some_and(|pool| {
            report
                .as_ref()
                .is_none_or(|r| !r.matches_pool(&pool.context_bytes))
        }) {
            Some("The worker did not confirm the expected context allocation on each GPU.")
        } else if !placement.cache_matches(report.as_ref()) {
            Some("The worker did not confirm the expected q8_0 context allocation.")
        } else {
            None
        };
        if let Some(message) = error {
            state.worker = None;
            state.kept = None;
            let _ = self.unload(activity).await;
            return Err(LoadError::Host(message.into()));
        }
        let resident = match worker {
            Some(worker) => placement.rss_file(worker).await,
            None => None,
        };
        let gpu = self.gpu_state().await;
        // The worker's VRAM on each GPU of the launch, when the driver
        // reports it on every one.
        let used = gpu
            .as_ref()
            .zip(worker)
            .and_then(|(gpu, worker)| gpu.worker_mib(worker.pid));
        let vram: Vec<WorkerVram> = offload
            .expected
            .last()
            .zip(used.as_ref())
            .filter(|(last, used)| last.len() == used.len())
            .map(|(last, used)| {
                last.iter()
                    .zip(used)
                    .map(|(last, &used_mib)| WorkerVram {
                        used_mib,
                        expected_mib: last.worker_mib,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let verdict = placement.classify(report.as_ref(), resident, &vram);
        // Fixed workers retry low physical reserve after checking for
        // activity. A real cap overrun always retires this worker.
        let reserve = if self.pool.is_some() { 0 } else { RESERVE_MIB };
        let budget = self
            .capped_worker(activity, gpu.as_ref(), worker)
            .await?
            .map_or(Ok(()), |(gpu, pid)| gpu.check_resident_limits(pid, reserve));
        if budget.is_err() {
            // Fence the worker even if this dispatch is cancelled while
            // persisting the measurement. Its lease keeps it alive until
            // the write is done.
            activity.retire();
        }
        // Preserve the measured cost of a full load even if it exceeded
        // the forecast. A missing or ambiguous worker is not a measurement.
        if verdict == Verdict::Full
            && let (Some(gpu), Some(used)) = (&gpu, used)
            && !gpu.busy()
            && (!gpu.limited() || used.iter().all(|&mib| mib > 0))
        {
            offload
                .expected
                .record(
                    used.iter()
                        .zip(&gpu.devices)
                        .map(|(&worker_mib, device)| FullLoad {
                            worker_mib,
                            free_after_mib: device.free_mib,
                        })
                        .collect(),
                )
                .await;
        }
        budget.map_err(LoadError::ResidentLimit)?;
        if verdict.is_full() {
            // The model is entirely on the GPUs, so a load whose pipeline
            // parallelism llama.cpp turned off is kept, with a notice.
            let fell_back = verdict == Verdict::FellBack;
            if let Some(health) = &self.health {
                health.full_load(fell_back.then(|| PIPELINE_OFF_NOTICE.to_owned()));
            }
            state.worker = worker;
            state.kept = None;
            return Ok(());
        }
        let foreign = gpu.as_ref().is_some_and(GpuState::busy);
        let reported = match verdict {
            Verdict::Spilled(_) => PlacementVerdict::Spilled,
            _ => PlacementVerdict::Unknown,
        };
        if self.keep_partial {
            let notice = self.kept_message(&verdict);
            if let Some(health) = &self.health {
                health.degraded_load(
                    reported,
                    u64::from(self.context_tokens),
                    foreign,
                    Some(notice),
                );
            }
            state.worker = worker;
            state.kept = worker.is_none().then(|| placement.current_mark());
            return Ok(());
        }
        if let Some(health) = &self.health {
            health.degraded_load(reported, u64::from(self.context_tokens), foreign, None);
        }
        state.worker = None;
        state.kept = None;
        let unloaded = self.unload(activity).await.is_ok();
        let message = self.placement_message(&verdict, unloaded);
        Err(LoadError::Placement { verdict, message })
    }

    /// The persistent notice of a degraded load `allow_partial_offload`
    /// keeps.
    fn kept_message(&self, verdict: &Verdict) -> String {
        let model = &self.router.model_id;
        let gpu = self.gpu_noun();
        let what = match verdict {
            Verdict::Spilled(
                evidence @ (Evidence::DeviceShort { .. } | Evidence::DeviceVramShort { .. }),
            ) => {
                format!("llama.cpp put part of {model} on the CPU: {evidence}")
            }
            Verdict::Spilled(evidence) => {
                format!("llama.cpp loaded {model} with part of it on the CPU ({evidence})")
            }
            Verdict::Unknown(evidence) => format!(
                "Quip could not confirm that llama.cpp loaded {model} entirely on the {gpu} \
                 ({evidence})"
            ),
            Verdict::Full | Verdict::FellBack => unreachable!("a full load needs no notice"),
        };
        format!(
            "{what}. allow_partial_offload keeps the load, so replies at the {}-token context \
             may be slower; the next load after an idle unload tries the {gpu} again.",
            grouped(u64::from(self.context_tokens))
        )
    }

    /// The GPU, or for a load split across several GPUs the GPUs, as the
    /// placement messages name them.
    fn gpu_noun(&self) -> &'static str {
        self.offload
            .as_ref()
            .map_or("GPU", |offload| offload.placement.expectation().gpu_noun())
    }

    fn placement_message(&self, verdict: &Verdict, unloaded: bool) -> String {
        let model = &self.router.model_id;
        let gpu = self.gpu_noun();
        let action = if unloaded {
            "Quip unloaded it"
        } else {
            "Quip asked llama.cpp to unload it but could not confirm the unload"
        };
        match verdict {
            Verdict::Spilled(
                evidence @ (Evidence::DeviceShort { .. } | Evidence::DeviceVramShort { .. }),
            ) => format!(
                "llama.cpp put part of {model} on the CPU: {evidence}, so {action}{}",
                self.hint()
            ),
            Verdict::Spilled(evidence) => format!(
                "llama.cpp loaded {model} with part of it on the CPU instead of the {gpu} ({evidence}), so {action}{}",
                self.hint()
            ),
            Verdict::Unknown(evidence) => format!(
                "Quip could not confirm that llama.cpp loaded {model} entirely on the {gpu} ({evidence}), so {action}"
            ),
            Verdict::Full | Verdict::FellBack => unreachable!("a full load needs no message"),
        }
    }

    fn hint(&self) -> String {
        if self.offload.is_none() {
            return String::new();
        }
        format!(
            ". The weights and the {}-token context must fit in free GPU memory; free GPU memory or lower context_tokens",
            grouped(u64::from(self.context_tokens))
        )
    }

    /// Ask the router to unload the model and wait until it reports the
    /// worker gone.
    async fn unload(&self, activity: &Activity) -> Result<(), LlamaError> {
        self.router.verify()?;
        self.router.control.unload(&self.router.model_id).await?;
        let deadline = Instant::now() + self.timing.unload_timeout;
        loop {
            match self.router.state().await {
                Ok(ModelState::Unloaded | ModelState::Failed { .. }) => {
                    activity.observe(ModelState::Unloaded);
                    return Ok(());
                }
                Ok(_) | Err(LlamaError::Starting | LlamaError::Unreachable) => {}
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(LlamaError::ShutdownTimeout);
            }
            sleep(self.timing.poll).await;
        }
    }
}

/// KiB as GiB with one decimal, rounded down so a shortfall never reads as
/// enough.
fn gib(kib: u64) -> String {
    let tenths = kib * 10 / (1024 * 1024);
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// What each GPU had free after a failed load: `; the GPU had 24,072 MiB
/// free` on one GPU, and each GPU by name on several.
fn gpu_facts(gpu: Option<&GpuState>) -> String {
    match gpu.map(|gpu| gpu.devices.as_slice()) {
        Some([device]) => format!("; the GPU had {} MiB free", grouped(device.free_mib)),
        Some(devices) if !devices.is_empty() => {
            let each: Vec<String> = devices
                .iter()
                .map(|device| {
                    if device.unlisted {
                        format!("{} was no longer listed", device.label())
                    } else {
                        format!(
                            "{} had {} MiB free",
                            device.label(),
                            grouped(device.free_mib)
                        )
                    }
                })
                .collect();
            format!("; {}", and_list(&each))
        }
        _ => String::new(),
    }
}

/// The router's answer to `POST /models/load`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoadRequest {
    /// The router started a worker; the model is now loading.
    Started,
    /// The model was already loading or loaded.
    AlreadyRunning,
    /// The router was briefly unreachable; read the state again.
    Retry,
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
impl Loader {
    // The report describes one allocation on CUDA0 in this worker's
    // restricted view. It is not an estimate of peak process memory.
    pub(super) async fn probe_memory(
        &self,
        worker: Worker,
        slots: &super::slots::Bindings,
    ) -> Option<crate::capacity::ProbeDeviceMemory> {
        let placement = self.placement()?;
        let scan = slots.discovery()?;
        if placement.discover(self.router_pid, Some(scan)).await != Some(worker) {
            return None;
        }
        let report = placement.current_report().await?;
        if !report.matches_pool(&self.pool.as_ref()?.context_bytes) {
            return None;
        }
        let row = report.devices.first()?;
        let state = self.gpu_state().await?;
        let [gpu] = state.devices.as_slice() else {
            return None;
        };
        if gpu.unlisted || !gpu.foreign.is_empty() || self.independent_gpu.get() != Some(&gpu.uuid)
        {
            return None;
        }
        Some(crate::capacity::ProbeDeviceMemory {
            cuda_index: 0,
            model: Some(row.model),
            context: row.context,
            compute: row.compute,
            worker_mib: gpu.worker_mib(worker.pid),
            free_mib: Some(gpu.free_mib),
        })
    }
}
