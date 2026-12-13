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
    GpuRead, LlamaError, ModelState, Router,
    gpu::{Admission, GpuState, LoadNeed, NeedSource, admission},
    idle::{Activity, GpuWait},
    placement::{Mark, PlacementCheck, Verdict, Worker, WorkerVram, classify},
    vram::{ExpectedVram, FullLoad},
};
use crate::capacity::{
    PlacementVerdict, grouped,
    health::HealthMonitor,
    plan::vram::{VramModel, required_free_bytes},
};
use std::{
    collections::BTreeSet,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex, PoisonError},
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
    /// The lowest free GPU memory seen when the load was admitted and after
    /// it failed.
    free_mib: u64,
    /// The foreign compute processes after it failed.
    compute: BTreeSet<u32>,
    message: String,
}

impl Failure {
    fn may_retry(&self, now: Instant, gpu: &GpuState, interval: Duration) -> bool {
        now >= self.at + interval && (gpu.free_mib > self.free_mib || compute(gpu) != self.compute)
    }
}

/// What the loader keeps between dispatches. Holding its lock also
/// serializes dispatch checks.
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
}

/// One dispatch's progress through its GPU wait.
#[derive(Default)]
struct Dispatch {
    /// The dispatch has waited at least once.
    waited: bool,
    /// Consecutive GPU readings that failed while it waited.
    unreadable: u32,
}

/// Failed GPU readings in a row that a waiting dispatch tolerates: a minute
/// at the 5-second poll.
const UNREADABLE_READINGS: u32 = 12;

/// How the GPU answered one admission check.
enum Admit {
    /// Go ahead; with GPU offload, the reading that admitted the dispatch.
    Go(Option<GpuState>),
    Wait(String),
}

fn compute(gpu: &GpuState) -> BTreeSet<u32> {
    gpu.foreign.iter().map(|app| app.pid).collect()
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

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(super) enum LoadError {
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
    #[error("llama.cpp stopped loading {model} before it was ready")]
    Interrupted { model: String },
    #[error("llama.cpp refused to load {model} (HTTP {status})")]
    Refused { model: String, status: u16 },
    #[error("llama.cpp reported an unreadable status for {model}")]
    InvalidStatus { model: String },
    #[error("{message}")]
    Placement { verdict: Verdict, message: String },
    /// A host condition Quip does not wait out.
    #[error("{0}")]
    Host(String),
}

/// What full GPU offload checks around each load.
pub(super) struct Offload {
    pub placement: PlacementCheck,
    /// Reads the host and GPU without creating a CUDA context.
    pub gpu: GpuRead,
    /// The last full load of this preset and context.
    pub expected: ExpectedVram,
    /// The planning estimate of the worker's VRAM for this model and
    /// backend build, which sizes a load until a full load is recorded.
    pub estimate: Option<VramModel>,
}

pub(super) struct Loader {
    router: Router,
    /// The router's process ID; its only child is the model's worker.
    router_pid: u32,
    context_tokens: u32,
    /// Only GPU offload is checked; the CPU profile holds everything in host
    /// memory by design.
    offload: Option<Offload>,
    timing: LoadTiming,
    clock: Arc<dyn WaitClock>,
    waiting: WaitStatus,
    state: Mutex<LoadState>,
    /// Where loads that are not entirely on the GPU are reported.
    health: Option<Arc<HealthMonitor>>,
    /// `allow_partial_offload`: keep a degraded load instead of unloading
    /// it.
    keep_partial: bool,
    host_floor: Option<u64>,
}

impl Loader {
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
            timing,
            clock: Arc::new(TokioClock),
            waiting: WaitStatus::default(),
            state: Mutex::default(),
            health: None,
            keep_partial: false,
            host_floor: None,
        }
    }

    pub fn with_host_floor(mut self, floor: Option<u64>) -> Self {
        self.host_floor = floor;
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
        self.waiting.get()
    }

    fn model(&self) -> String {
        self.router.model_id.clone()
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
        tokio::task::spawn_blocking(move || read(router))
            .await
            .ok()?
            .ok()
    }

    /// Make sure the model is loaded with verified placement, waiting while
    /// the GPU cannot take it. A model that is already loaded and verified
    /// sends nothing but a status read and, with GPU offload, one GPU reading.
    /// While the dispatch waits, `activity` lets the idle release unload the
    /// model between readings.
    pub async fn ensure_loaded(&self, activity: &Activity) -> Result<(), LoadError> {
        let mut state = self.state.lock().await;
        let _waiting = Waiting(&self.waiting);
        let mut dispatch = Dispatch::default();
        let mut wait: Option<GpuWait<'_>> = None;
        loop {
            let reading = match &wait {
                Some(wait) => Some(wait.reading().await),
                None => None,
            };
            let message = match self.pass(&mut state, &mut dispatch).await {
                Ok(Pass::Wait(message)) => message,
                Ok(Pass::Failed(failed)) => {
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
                    return done.map(|_| ());
                }
            };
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
    ) -> Result<Pass, LoadError> {
        let started = Instant::now();
        let (mut progress, mut progressed) = (self.progress(), started);
        let mut requests = 0;
        let mut requested = None;
        let mut admitted = None;
        let mut mark = None;
        let mut unreachable = 0;
        loop {
            let model = match self.router.state().await {
                Ok(model) => {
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
                    match self.check_placement(state, mark).await {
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
                    return Ok(match self.admit(None, None, dispatch).await? {
                        Admit::Wait(message) => Pass::Wait(message),
                        Admit::Go(Some(gpu)) if full_window && gpu.free_mib < RESERVE_MIB => {
                            return Err(LoadError::Host(format!(
                                "The 1M window needs {RESERVE_MIB} MiB free on the GPU after loading. Only {} MiB remain.",
                                gpu.free_mib
                            )));
                        }
                        Admit::Go(_) => {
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
                        .admit(self.need(), state.failure.as_ref(), dispatch)
                        .await?
                    {
                        Admit::Wait(message) => return Ok(Pass::Wait(message)),
                        Admit::Go(gpu) => admitted = gpu,
                    }
                    if let Some(floor) = self.host_floor {
                        crate::capacity::probe::measure::check_full_window_memory(
                            floor,
                            admitted.as_ref().map(|gpu| gpu.available_ram_kib),
                        )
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
            // The router kills a worker that is still loading.
            let _ = self.unload().await;
            return Err(error);
        }
    }

    /// The free GPU memory a load needs, or nothing without GPU offload or
    /// when partial offload may put what does not fit on the CPU.
    fn need(&self) -> Option<LoadNeed> {
        if self.keep_partial {
            return None;
        }
        let offload = self.offload.as_ref()?;
        let (mib, source) = match (offload.expected.last(), offload.estimate) {
            // A load that fit with less than the reserve free does not wait
            // for more.
            (Some(last), _) => (
                last.worker_mib + RESERVE_MIB.min(last.free_after_mib),
                NeedSource::Measured,
            ),
            (None, Some(estimate)) => (
                required_free_bytes(&estimate, u64::from(self.context_tokens)).div_ceil(MIB),
                NeedSource::Estimated,
            ),
            (None, None) => (
                offload.placement.expected().gpu_mib() + FALLBACK_OVERHEAD_MIB + RESERVE_MIB,
                NeedSource::LowerBound,
            ),
        };
        Some(LoadNeed {
            context_tokens: self.context_tokens,
            mib,
            source,
        })
    }

    /// Check the dispatch against the GPU. Without GPU offload everything is
    /// admitted. Before the dispatch first waits, an unreadable GPU or low
    /// system memory blocks it; once it waits, both are waited out, an
    /// unreadable GPU for at most `UNREADABLE_READINGS` readings in a row.
    async fn admit(
        &self,
        need: Option<LoadNeed>,
        failure: Option<&Failure>,
        dispatch: &mut Dispatch,
    ) -> Result<Admit, LoadError> {
        if self.offload.is_none() {
            return Ok(Admit::Go(None));
        }
        let Some(gpu) = self.gpu_state().await else {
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
        dispatch.unreadable = 0;
        match admission(&gpu, need) {
            Admission::Refuse(message) if dispatch.waited => Ok(Admit::Wait(format!(
                "{message}; {} GiB is available. Waiting for system memory.",
                gib(gpu.available_ram_kib)
            ))),
            Admission::Refuse(message) | Admission::Block(message) => Err(LoadError::Host(message)),
            Admission::Wait(message) => Ok(Admit::Wait(message)),
            Admission::Admit => Ok(
                match failure.filter(|failure| {
                    !failure.may_retry(self.clock.now(), &gpu, self.timing.retry_interval)
                }) {
                    Some(failure) => Admit::Wait(failure.message.clone()),
                    None => Admit::Go(Some(gpu)),
                },
            ),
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
        let beside = readings.iter().any(|gpu| !gpu.foreign.is_empty());
        if offload.expected.last().is_none() && !beside {
            return None;
        }
        Some(Failure {
            at,
            free_mib: readings.iter().map(|gpu| gpu.free_mib).min()?,
            compute: compute(after.as_ref().or(admitted)?),
            message: format!(
                "{error}. Waiting for more free GPU memory or a change in the GPU's compute \
                 processes; {}",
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
    ) -> Result<(), LoadError> {
        let Some(offload) = &self.offload else {
            return Ok(());
        };
        let placement = &offload.placement;
        let worker = placement.worker(self.router_pid).await;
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
        let resident = match worker {
            Some(worker) => placement.rss_file(worker).await,
            None => None,
        };
        let gpu = self.gpu_state().await;
        let used = gpu
            .as_ref()
            .zip(worker)
            .and_then(|(gpu, worker)| gpu.worker_mib(worker.pid));
        let vram = offload
            .expected
            .last()
            .zip(used)
            .map(|(last, used_mib)| WorkerVram {
                used_mib,
                expected_mib: last.worker_mib,
            });
        let verdict = classify(placement.expected(), report, resident, vram);
        if verdict == Verdict::Full {
            if let Some(health) = &self.health {
                health.full_load();
            }
            state.worker = worker;
            state.kept = None;
            // Another compute job could have changed what the GPU had free.
            if let (Some(gpu), Some(worker_mib)) = (&gpu, used)
                && gpu.foreign.is_empty()
            {
                offload
                    .expected
                    .record(FullLoad {
                        worker_mib,
                        free_after_mib: gpu.free_mib,
                    })
                    .await;
            }
            return Ok(());
        }
        let foreign = gpu.as_ref().is_some_and(|gpu| !gpu.foreign.is_empty());
        let reported = match verdict {
            Verdict::Spilled(_) => PlacementVerdict::Spilled,
            _ => PlacementVerdict::Unknown,
        };
        if self.keep_partial {
            let notice = self.kept_message(verdict);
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
        let unloaded = self.unload().await.is_ok();
        Err(LoadError::Placement {
            verdict,
            message: self.placement_message(verdict, unloaded),
        })
    }

    /// The persistent notice of a degraded load `allow_partial_offload`
    /// keeps.
    fn kept_message(&self, verdict: Verdict) -> String {
        let model = &self.router.model_id;
        let what = match verdict {
            Verdict::Spilled(evidence) => {
                format!("llama.cpp loaded {model} with part of it on the CPU ({evidence})")
            }
            Verdict::Unknown(evidence) => format!(
                "Quip could not confirm that llama.cpp loaded {model} entirely on the GPU \
                 ({evidence})"
            ),
            Verdict::Full => unreachable!("a full load needs no notice"),
        };
        format!(
            "{what}. allow_partial_offload keeps the load, so replies at the {}-token context \
             may be slower; the next load after an idle unload tries the GPU again.",
            grouped(u64::from(self.context_tokens))
        )
    }

    fn placement_message(&self, verdict: Verdict, unloaded: bool) -> String {
        let model = &self.router.model_id;
        let action = if unloaded {
            "Quip unloaded it"
        } else {
            "Quip asked llama.cpp to unload it but could not confirm the unload"
        };
        match verdict {
            Verdict::Spilled(evidence) => format!(
                "llama.cpp loaded {model} with part of it on the CPU instead of the GPU ({evidence}), so {action}{}",
                self.hint()
            ),
            Verdict::Unknown(evidence) => format!(
                "Quip could not confirm that llama.cpp loaded {model} entirely on the GPU ({evidence}), so {action}"
            ),
            Verdict::Full => unreachable!("a full load needs no message"),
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
    async fn unload(&self) -> Result<(), LlamaError> {
        self.router.verify()?;
        self.router.control.unload(&self.router.model_id).await?;
        let deadline = Instant::now() + self.timing.unload_timeout;
        loop {
            match self.router.state().await {
                Ok(ModelState::Unloaded | ModelState::Failed { .. }) => return Ok(()),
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

fn gpu_facts(gpu: Option<&GpuState>) -> String {
    match gpu {
        Some(gpu) => format!("; the GPU had {} MiB free", grouped(gpu.free_mib)),
        None => String::new(),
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
