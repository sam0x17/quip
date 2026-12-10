//! Explicit model loads before dispatch.
//!
//! Loads used to be a side effect of the first request, so a request could
//! reach a worker whose placement nobody had checked. Dispatch now asks the
//! router to load an unloaded model, waits until it is loaded or has failed,
//! and checks placement before any token count or generation request is sent.
//! The router runs without autoload, so it refuses a request for a model
//! whose worker stopped after this check instead of starting a new one.

#[cfg(test)]
mod tests;

use super::{
    GpuRead, LlamaError, ModelState, Router,
    gpu::GpuState,
    placement::{Mark, PlacementCheck, Verdict, Worker, WorkerVram, classify},
    vram::{ExpectedVram, FullLoad},
};
use crate::capacity::grouped;
use std::time::Duration;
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
}

pub(super) const LOAD_TIMING: LoadTiming = LoadTiming {
    stall: Duration::from_secs(300),
    limit: Duration::from_secs(3600),
    poll: Duration::from_millis(250),
    unload_timeout: Duration::from_secs(30),
    unresponsive_polls: 12,
};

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
}

/// What full GPU offload checks around each load.
pub(super) struct Offload {
    pub placement: PlacementCheck,
    /// Reads the host and GPU without creating a CUDA context.
    pub gpu: GpuRead,
    /// The last full load of this preset and context.
    pub expected: ExpectedVram,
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
    /// The worker last classified as fully offloaded. Holding the lock also
    /// serializes dispatch checks.
    verified: Mutex<Option<Worker>>,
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
            verified: Mutex::new(None),
        }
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

    /// Make sure the model is loaded with verified placement. A model that is
    /// already loaded and verified sends nothing but a status read.
    pub async fn ensure_loaded(&self) -> Result<(), LoadError> {
        let mut verified = self.verified.lock().await;
        let started = Instant::now();
        let (mut progress, mut progressed) = (self.progress(), started);
        let mut requests = 0;
        let mut requested = false;
        let mut mark = None;
        let mut unreachable = 0;
        loop {
            let state = match self.router.state().await {
                Ok(state) => {
                    unreachable = 0;
                    Some(state)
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
            match state {
                Some(ModelState::Loaded | ModelState::Sleeping) => {
                    return self.check_placement(&mut verified, mark).await;
                }
                Some(ModelState::Failed { exit_code }) if requested => {
                    return Err(LoadError::Failed {
                        model: self.model(),
                        exit_code,
                        detail: format!("{}{}", self.gpu_facts().await, self.hint()),
                    });
                }
                Some(ModelState::Unloaded) if requested => {
                    return Err(LoadError::Interrupted {
                        model: self.model(),
                    });
                }
                // An unloaded model, or one whose earlier load failed, gets a
                // new worker.
                Some(ModelState::Unloaded | ModelState::Failed { .. }) => {
                    if requests == MAX_LOAD_REQUESTS {
                        return Err(LoadError::Refused {
                            model: self.model(),
                            status: 400,
                        });
                    }
                    requests += 1;
                    *verified = None;
                    if let Some(placement) = self.placement() {
                        mark = Some(placement.mark().await);
                    }
                    match self.request_load().await? {
                        LoadRequest::Started => requested = true,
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

    async fn check_placement(
        &self,
        verified: &mut Option<Worker>,
        mark: Option<Mark>,
    ) -> Result<(), LoadError> {
        let Some(offload) = &self.offload else {
            return Ok(());
        };
        let placement = &offload.placement;
        let worker = placement.worker(self.router_pid).await;
        if worker.is_some() && *verified == worker {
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
            *verified = worker;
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
        *verified = None;
        let unloaded = self.unload().await.is_ok();
        Err(LoadError::Placement {
            verdict,
            message: self.placement_message(verdict, unloaded),
        })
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

    async fn gpu_facts(&self) -> String {
        match self.gpu_state().await {
            Some(gpu) => format!("; the GPU had {} MiB free", grouped(gpu.free_mib)),
            None => String::new(),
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
