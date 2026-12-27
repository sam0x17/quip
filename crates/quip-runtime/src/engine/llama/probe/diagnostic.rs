//! Bounded simultaneous text recall on a dedicated, already loaded worker.
//! Never start, replace or qualify an engine here.

use super::{
    GpuRefusal, GpuState, LlamaOracle, MINIMUM_AVAILABLE_RAM_KIB, Oracle, OracleError, ProbeNeed,
    Trial, admit, placement::Worker, read_gpu,
};
use crate::{
    capacity::{
        elastic::KvCache,
        plan::MIB,
        probe::{
            ProbeCancel, RecallSpec,
            overlap::{Diagnostic, OUTPUT, Proof, Target},
        },
    },
    engine::pool::{Layout, Ledger, Plan, Request},
};
use quip_models::{ErrorKind, ModelError};
use quip_types::SessionId;
use std::{
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};

const PAIR_LIMIT: Duration = Duration::from_secs(300);

fn unavailable() -> OracleError {
    OracleError::Backend("The dedicated probe worker or its slots changed during recall.".into())
}

fn refused() -> ModelError {
    ModelError::new(
        ErrorKind::Backend,
        "Could not verify the reserved probe slot.",
    )
}

impl LlamaOracle {
    /// Compare exactly two bursts in a single load. Insufficient joint
    /// decoding in either burst returns no measurement. No retry or partial
    /// result can pair non-consecutive observations.
    ///
    /// Dedicate the router to this call, under the probe's resource watch.
    /// The owner must stop it on return or cancellation. A dropped HTTP
    /// stream alone does not prove that the backend has freed its slot.
    pub async fn measure_overlap(
        self,
        target: Target<'_>,
        spec: &RecallSpec,
        cancel: &ProbeCancel,
    ) -> Result<Option<Diagnostic>, OracleError> {
        let limit = self.timing.limit.min(PAIR_LIMIT);
        let pair = async {
            let worker = self.loaded_worker.ok_or_else(unavailable)?;
            let (_, need) = self.gpu.as_ref().ok_or_else(unavailable)?;
            if self.partial_offload
                || target.shape.kv_cache != KvCache::F16
                || need.gpu_mib.len() != self.placement.expectation().gpus()
            {
                return Err(unavailable());
            }
            // The load already allocated the weights and split input buffers.
            // Keep the resident host floor and the reserve on every GPU.
            let budget = ProbeNeed {
                gpu_mib: vec![target.shape.reserve() / MIB; need.gpu_mib.len()],
                ram_kib: MINIMUM_AVAILABLE_RAM_KIB,
            };
            let oracle = Arc::new(self);
            let run = || oracle.burst(target, worker, spec, &budget, cancel);
            let Some(first) = run().await? else {
                return Ok(None);
            };
            let Some(second) = run().await? else {
                return Ok(None);
            };
            Ok(Some(Diagnostic::from_trials(first, second)))
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(OracleError::Cancelled),
            result = timeout(limit, pair) => result.map_err(|_| {
                OracleError::Backend("The simultaneous recall diagnostic timed out.".into())
            })?,
        }
    }

    pub(super) async fn check_overlap_worker(
        &self,
        worker: Worker,
        budget: Option<&ProbeNeed>,
    ) -> Result<Option<GpuState>, OracleError> {
        self.check_gpu_choice()?;
        let state = self.check_worker().await?;
        if let Some(budget) = budget {
            // An uncapped worker still needs free space. Its readings are
            // for admission only and cannot contribute to a peak comparison.
            let uncapped;
            let observed = match &state {
                Some(state) => state,
                None => {
                    let (read, _) = self.gpu.as_ref().ok_or_else(unavailable)?;
                    uncapped = read_gpu(read, self.router_pid)
                        .await
                        .map_err(OracleError::Gpu)?;
                    if uncapped.limited() {
                        return Err(OracleError::Gpu(GpuRefusal::Unreadable));
                    }
                    &uncapped
                }
            };
            admit(observed, budget).map_err(OracleError::Gpu)?;
        }
        if self.placement.worker(self.router_pid).await != Some(worker) {
            return Err(unavailable());
        }
        self.check_gpu_choice()?;
        self.verify()?;
        Ok(state)
    }

    async fn check_idle(&self, worker: Worker, budget: &ProbeNeed) -> Result<(), OracleError> {
        self.verify()?;
        let pending = self
            .router
            .control
            .requests(&self.router.model_id)
            .await
            .map_err(|_| unavailable())?;
        if pending != (0, 0) {
            return Err(unavailable());
        }
        self.check_overlap_worker(worker, Some(budget)).await?;
        Ok(())
    }

    async fn burst(
        self: &Arc<Self>,
        target: Target<'_>,
        worker: Worker,
        spec: &RecallSpec,
        budget: &ProbeNeed,
        cancel: &ProbeCancel,
    ) -> Result<Option<Proof>, OracleError> {
        self.check_idle(worker, budget).await?;
        let guard = self.clone();
        let stop = cancel.clone();
        let provider = self.provider().clone().with_llama_dispatch_guard(
            move || {
                if stop.is_cancelled() {
                    return Err(ModelError::new(ErrorKind::Cancelled, "Probe cancelled."));
                }
                guard
                    .check_gpu_choice()
                    .and_then(|_| guard.verify())
                    .map_err(|_| refused())
            },
            std::future::pending,
        );
        let (trial, requests) = Trial::prepare(
            target,
            (worker.pid, worker.start),
            &provider,
            spec,
            || async {
                self.check_overlap_worker(worker, Some(budget))
                    .await
                    .map(drop)
            },
        )
        .await?;
        let (mut trial, _) = self.poll_with_budget(trial, Some(budget)).await?;
        if trial.active_slots() != 0 {
            return Err(unavailable());
        }
        let sequences = requests.len();
        let devices = budget.gpu_mib.len();
        let plan = match target.shape.shared_pool() {
            Some(pool) => {
                Plan::shared_llama(devices, sequences, pool.into()).map_err(|_| unavailable())?
            }
            None => Plan::Llama {
                devices: vec![target.backend_window * sequences as u64; devices],
                sequences,
                layout: Layout::Fixed,
                host_cache: false,
            },
        };
        let ledger = Ledger::new(plan).map_err(|_| unavailable())?;
        let root = SessionId::new();
        let mut grants = Vec::with_capacity(sequences);
        let mut streams = Vec::with_capacity(sequences);
        for request in requests {
            let tokens = request.reservation_tokens();
            let mut grant = ledger
                .acquire(Request {
                    root,
                    session: SessionId::new(),
                    copy: 0,
                    tokens,
                    exclusive: false,
                })
                .await
                .map_err(|_| unavailable())?;
            if grant.slot() != request.slot() as usize {
                return Err(unavailable());
            }
            let oracle = self.clone();
            let limits = budget.clone();
            let first = grant.slot() == 0;
            let prepared = grant
                .prepare_fixed(tokens - OUTPUT, OUTPUT)?
                .with_worker_check(async move {
                    // A deferred request can arrive while sizing or after
                    // the idle slot observation. Check again after encoding
                    // slot zero. Its neighbours start during decoding.
                    if first {
                        oracle.check_idle(worker, &limits).await
                    } else {
                        oracle
                            .check_overlap_worker(worker, Some(&limits))
                            .await
                            .map(drop)
                    }
                    .map_err(|_| refused())
                });
            let ready = Mutex::new(Some(prepared));
            streams.push(Box::pin(request.send_bound(move || {
                ready
                    .lock()
                    .map_err(|_| refused())?
                    .take()
                    .ok_or_else(refused)
            })));
            grants.push(grant);
        }

        // Keep all sends local to this future. Dropping it cancels even
        // the neighbours waiting for their final worker check. Never drop
        // an in-progress slot observation just because a reply arrived.
        let mut replies = Vec::with_capacity(sequences);
        let mut neighbours = false;
        let mut ticker = interval_at(Instant::now() + self.timing.poll, self.timing.poll);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let drained = streams.is_empty();
            let mut poll = std::pin::pin!(async {
                ticker.tick().await;
                self.poll_with_budget(trial, Some(budget)).await
            });
            let (next, decoding) = loop {
                tokio::select! {
                    biased;
                    (index, reply) = next_reply(&mut streams, neighbours), if !streams.is_empty() => {
                        drop(streams.swap_remove(index));
                        replies.push(reply?);
                        if !neighbours {
                            // Slot zero has already finished. Do not send
                            // the rest of a burst that cannot overlap.
                            return Ok(None);
                        }
                    },
                    result = &mut poll => break result?,
                }
            };
            trial = next;
            let active = trial.active_slots();
            if grants
                .iter()
                .any(|grant| active & (1 << grant.slot()) != 0 && !grant.streaming())
            {
                return Err(unavailable());
            }
            neighbours |= decoding;
            if drained && active == 0 {
                self.check_idle(worker, budget).await?;
                for grant in grants {
                    grant.finish(0);
                }
                return trial.finish(replies);
            }
        }
    }
}

/// Poll only slot zero until its first decode observation, then all
/// remaining streams. A burst has at most sixteen outstanding replies.
async fn next_reply<F: Future>(
    streams: &mut [Pin<Box<F>>],
    neighbours: bool,
) -> (usize, F::Output) {
    let count = if neighbours { streams.len() } else { 1 };
    poll_fn(|cx| {
        for (index, stream) in streams.iter_mut().take(count).enumerate() {
            if let Poll::Ready(reply) = stream.as_mut().poll(cx) {
                return Poll::Ready((index, reply));
            }
        }
        Poll::Pending
    })
    .await
}
