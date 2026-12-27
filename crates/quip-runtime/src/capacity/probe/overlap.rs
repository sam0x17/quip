//! A single simultaneous recall trial on one dedicated Linux worker.
//! Sample the worker around each /slots read. Only its counters establish
//! overlap. Streaming timestamps and queue residence cannot qualify a run.

use super::{
    Calibration, Markers, OracleError, RecallMode, RecallPrompt, RecallSpec, SIZING_WINDOW_TOKENS,
    collect,
};
use crate::capacity::{
    elastic::{CopySpec, KvCache, Layout},
    host::LinuxRoot,
    plan::{LinuxLayout, MINIMUM_CONTEXT},
    records::{check_run_id, valid_receipt_digest},
};
use quip_models::{LlamaSlot, ModelError, OpenAiProvider, ProviderProtocol};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) mod devices;
pub use devices::GpuGrowth;
mod slots;
#[cfg(test)]
pub(in crate::capacity) mod tests;

pub(crate) const OUTPUT: u64 = 768;
const MIN_JOINT: u64 = 256;

fn invalid() -> OracleError {
    OracleError::Backend("inconsistent simultaneous recall measurement".into())
}

/// A shared worker reports its physical pool. A fixed one reports each slot's window.
#[derive(Clone, Copy)]
pub struct Target<'a> {
    pub shape: LinuxLayout,
    pub backend_window: u64,
    pub run_id: &'a str,
    pub allocation_digest: &'a str,
    pub primary_digest: &'a str,
}

impl Target<'_> {
    /// The router reports the whole allocation. Each slot reports its
    /// own window for fixed layouts and the full pool for a shared cache.
    pub(crate) fn physical_tokens(self) -> Option<u64> {
        match (self.shape.layout, self.shape.shared_pool()) {
            (Layout::Fixed, None) => self
                .backend_window
                .checked_mul(u64::from(self.shape.sequences())),
            (Layout::Shared, Some(pool)) if u64::from(pool) == self.backend_window => {
                Some(self.backend_window)
            }
            _ => None,
        }
    }
}

/// Two consecutive text recall trials on one dedicated worker. No new
/// validation or mixed-workload memory estimate can be derived from this
/// diagnostic. Missing measurements stay unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub joint_decode_tokens: [Vec<u64>; 2],
    joint_decode_elapsed: [Option<Duration>; 2],
    pub busy_rss_anon_peak_bytes: [Option<u64>; 2],
    pub busy_gpu_growth: Option<Vec<GpuGrowth>>,
}

/// Client estimates over the same two slot observations for every stream.
/// These exclude prefill, queueing and any decoding outside that interval.
#[derive(Debug, PartialEq)]
pub struct DecodeRates {
    pub elapsed: Duration,
    pub aggregate_tokens_per_second: f64,
    /// In slot order, starting at zero.
    pub slot_tokens_per_second: Vec<f64>,
}

impl Diagnostic {
    pub(crate) fn from_trials(first: Proof, second: Proof) -> Self {
        Self {
            busy_gpu_growth: second.busy_gpu_growth_since(&first),
            busy_rss_anon_peak_bytes: [
                first.busy_rss_anon_peak_bytes(),
                second.busy_rss_anon_peak_bytes(),
            ],
            joint_decode_elapsed: [first.joint_decode_elapsed, second.joint_decode_elapsed],
            joint_decode_tokens: [first.evidence.joint, second.evidence.joint],
        }
    }

    /// The journal and CLI receive only counters and client estimates.
    /// An absent time interval must never look like zero throughput.
    pub(super) fn summary(&self) -> String {
        let burst = |index: usize| {
            let tokens = self.joint_decode_tokens[index]
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(" + ");
            let speed = self.joint_decode_rates(index).map_or_else(
                || "timing unavailable".to_owned(),
                |rates| {
                    format!(
                        "estimated {:.1} tok/s combined",
                        rates.aggregate_tokens_per_second
                    )
                },
            );
            format!(
                "round {} ({tokens} simultaneous decode tokens, {speed})",
                index + 1
            )
        };
        format!(
            "{} · 2 × 32K · {} · {} · Capacity unchanged.",
            quip_types::OVERLAP_DIAGNOSTIC_PREFIX,
            burst(0),
            burst(1)
        )
    }

    /// Rates for burst 0 or 1, when all reads in the selected joint
    /// interval were timed. Slow polls can affect these estimates.
    /// They never contribute to plan selection or a saved measurement.
    pub fn joint_decode_rates(&self, burst: usize) -> Option<DecodeRates> {
        let elapsed = self.joint_decode_elapsed.get(burst).copied().flatten()?;
        let tokens = &self.joint_decode_tokens[burst];
        let seconds = elapsed.as_secs_f64();
        Some(DecodeRates {
            elapsed,
            aggregate_tokens_per_second: tokens.iter().map(|&n| n as f64).sum::<f64>() / seconds,
            slot_tokens_per_second: tokens.iter().map(|&n| n as f64 / seconds).collect(),
        })
    }
}

fn targets(layout: Layout, cache: KvCache, slots: u8, window: u64) -> Option<Vec<u64>> {
    if !(2..=16).contains(&slots)
        || !(MINIMUM_CONTEXT..=quip_types::FULL_CONTEXT_TOKENS).contains(&window)
    {
        return None;
    }
    let n = u64::from(slots);
    let usable = match layout {
        Layout::Fixed => window * n,
        Layout::Shared => LinuxLayout::shared(slots, cache, window.try_into().ok()?)
            .ok()?
            .usable_pool()?,
    };
    if usable / n < MINIMUM_CONTEXT {
        return None;
    }
    let mut depths = vec![usable / n; usize::from(slots)];
    if layout == Layout::Shared && slots == 2 {
        depths[0] = usable * 55 / 100;
        depths[1] = usable * 40 / 100;
    }
    Some(depths.into_iter().map(|depth| depth - OUTPUT).collect())
}

/// Store the exact worker shape and one pair of counters per slot. The
/// prompt sizing tolerance applies only to input counts, never to the
/// worker window. No prompts, replies, task IDs or marker values survive.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::capacity) struct Evidence {
    layout: Layout,
    kv_cache: KvCache,
    backend_window: u64,
    input: Vec<u64>,
    joint: Vec<u64>,
}

impl Evidence {
    pub(in crate::capacity) fn valid(&self, slots: u8, window: u64) -> bool {
        let Some(depths) = targets(self.layout, self.kv_cache, slots, window) else {
            return false;
        };
        self.backend_window == window
            && self.input.len() == depths.len()
            && self.joint.len() == depths.len()
            && self
                .input
                .iter()
                .zip(depths)
                .all(|(&actual, target)| (target - SIZING_WINDOW_TOKENS..=target).contains(&actual))
            && self
                .joint
                .iter()
                .all(|count| (MIN_JOINT..OUTPUT).contains(count))
    }

    pub(in crate::capacity) fn matches(&self, copy: &CopySpec, window: u64) -> bool {
        self.layout == copy.layout
            && self.kv_cache == copy.kv_cache
            && self.valid(copy.sequences, window)
    }
}

/// Only a completed, checked trial can supply this one-use proof. Reading a
/// saved measurement never creates a new proof.
pub struct Proof {
    run_id: String,
    allocation_digest: String,
    primary_digest: String,
    evidence: Evidence,
    joint_decode_elapsed: Option<Duration>,
    gpus: Option<devices::Observed>,
    busy_rss_anon_peak_bytes: Option<u64>,
}

impl Proof {
    /// The highest worker `RssAnon` between consecutive
    /// [local polls](crate::engine::llama::LlamaOracle::poll_overlap)
    /// with every task busy.
    /// Missing readings stay unknown. This diagnostic includes all anonymous
    /// allocations and cannot establish the cost of a host prompt cache.
    /// It is separate from the validation saved for a plan.
    pub fn busy_rss_anon_peak_bytes(&self) -> Option<u64> {
        self.busy_rss_anon_peak_bytes
    }

    /// Compare consecutive local trials of the same plan and worker in a
    /// single probe where the worker has a GPU budget. Only the two
    /// required cap checks per poll supply GPU readings. An uncapped
    /// worker returns no measurement. The caller must dedicate the
    /// worker to the trials, including any direct provider requests.
    /// Only readings bracketed by two fully occupied polls count. A text
    /// recall comparison cannot replace the separate mixed workload or
    /// establish a safe pool size.
    pub fn busy_gpu_growth_since(&self, previous: &Self) -> Option<Vec<GpuGrowth>> {
        if self.run_id != previous.run_id
            || self.primary_digest != previous.primary_digest
            || self.allocation_digest != previous.allocation_digest
            || self.evidence.layout != previous.evidence.layout
            || self.evidence.kv_cache != previous.evidence.kv_cache
            || self.evidence.backend_window != previous.evidence.backend_window
            || self.evidence.input.len() != previous.evidence.input.len()
        {
            return None;
        }
        self.gpus.as_ref()?.since(previous.gpus.as_ref()?)
    }

    pub(in crate::capacity) fn checked(
        self,
        run: &str,
        allocation: &str,
        primary: &str,
    ) -> Option<Evidence> {
        (self.run_id == run
            && self.allocation_digest == allocation
            && self.primary_digest == primary)
            .then_some(self.evidence)
    }
}

pub struct Trial<'a> {
    target: Target<'a>,
    monitor: slots::Monitor,
    gpus: Option<devices::Track>,
    pending_rss_anon: Option<u64>,
    busy_rss_anon_peak_bytes: Option<u64>,
    id: Arc<()>,
}

/// One pinned stream. The caller owns the ledger reservation until drain.
pub struct Request {
    id: Arc<()>,
    slot: u32,
    provider: OpenAiProvider,
    prompt: RecallPrompt,
}

pub struct Reply {
    id: Arc<()>,
    slot: u32,
    input: u64,
}

impl Request {
    pub fn slot(&self) -> u32 {
        self.slot
    }
    pub fn reservation_tokens(&self) -> u64 {
        self.prompt.counted_tokens() + OUTPUT
    }

    /// Attach the ledger's final dispatch check to the exact counted
    /// request. The provider retains its worker and device guards.
    pub async fn send(
        self,
        dispatch: impl Fn(u32) -> Result<(), ModelError> + Sync + Send + 'static,
    ) -> Result<Reply, OracleError> {
        let slot = self.slot;
        let dispatch = Arc::new(dispatch);
        self.send_bound(move || {
            let dispatch = dispatch.clone();
            Ok(LlamaSlot::new(slot, OUTPUT as u32, move || dispatch(slot)))
        })
        .await
    }

    /// Consume the exact ledger preparation, retaining its worker guard.
    pub(crate) async fn send_bound(
        self,
        take: impl Fn() -> Result<LlamaSlot, ModelError> + Sync + Send + 'static,
    ) -> Result<Reply, OracleError> {
        let provider = self.provider.with_llama_slot_dispatch(take);
        let answer = collect(&provider, &self.prompt).await?;
        if !answer.passed() || answer.output_tokens != Some(OUTPUT) {
            return Err(invalid());
        }
        Ok(Reply {
            id: self.id,
            slot: self.slot,
            input: answer.counted_tokens,
        })
    }
}

impl<'a> Trial<'a> {
    pub(crate) fn active_slots(&self) -> u16 {
        self.monitor.active_slots()
    }

    fn start(target: Target<'a>, worker: (u32, u64)) -> Result<(Self, Vec<u64>), OracleError> {
        let n = target.shape.sequences();
        let window = target.backend_window;
        if check_run_id(target.run_id).is_err()
            || !valid_receipt_digest(Some(target.primary_digest))
            || !valid_receipt_digest(Some(target.allocation_digest))
            || target.physical_tokens().is_none()
        {
            return Err(invalid());
        }
        let depths =
            targets(target.shape.layout, target.shape.kv_cache, n, window).ok_or_else(invalid)?;
        let monitor = slots::Monitor::new(n, window, worker).ok_or_else(invalid)?;
        Ok((
            Self {
                target,
                monitor,
                gpus: Some(devices::Track::default()),
                pending_rss_anon: None,
                busy_rss_anon_peak_bytes: None,
                id: Arc::new(()),
            },
            depths,
        ))
    }

    /// Size before dispatch. Every retry gets fresh marker sets and a new
    /// trial identity, including a retry after insufficient overlap.
    pub async fn prepare<F>(
        target: Target<'a>,
        worker: (u32, u64),
        provider: &OpenAiProvider,
        spec: &RecallSpec,
        check: impl Fn() -> F,
    ) -> Result<(Self, Vec<Request>), OracleError>
    where
        F: Future<Output = Result<(), OracleError>>,
    {
        // Each trial installs its own dispatch callback on a dedicated
        // route. Never replace a live reservation or its worker checks.
        if provider.profile().protocol != ProviderProtocol::LlamaCpp
            || provider.has_llama_slot_dispatch()
        {
            return Err(invalid());
        }
        let (trial, depths) = Self::start(target, worker)?;
        let mut text = RecallSpec {
            image: None,
            ..spec.clone()
        };
        let calibration =
            Calibration::measure_checked(provider, &text, RecallMode::Overlap, &check).await?;
        let mut codes = HashSet::new();
        let mut requests = Vec::with_capacity(depths.len());
        for (slot, depth) in depths.into_iter().enumerate() {
            let markers = Markers::random().map_err(|_| invalid())?;
            if !markers
                .codes()
                .iter()
                .all(|code| codes.insert(code.clone()))
            {
                return Err(invalid());
            }
            text.seed = spec.seed.wrapping_add(slot as u64);
            let prompt =
                RecallPrompt::build_checked(provider, &text, &calibration, markers, depth, &check)
                    .await?;
            requests.push(Request {
                id: trial.id.clone(),
                slot: slot as u32,
                provider: provider.clone(),
                prompt,
            });
        }
        Ok((trial, requests))
    }

    /// Returns whether slot zero is decoding, the signal to start its neighbours.
    pub fn observe(&mut self, worker: (u32, u64), slots_json: &[u8]) -> Result<bool, OracleError> {
        self.pending_rss_anon = None;
        self.gpus = None;
        self.observe_slots(worker, slots_json, None)
    }

    fn observe_slots(
        &mut self,
        worker: (u32, u64),
        slots_json: &[u8],
        read_at: Option<Instant>,
    ) -> Result<bool, OracleError> {
        self.monitor
            .observe(worker, slots_json, read_at)
            .map_err(|error| OracleError::Backend(error.into()))?;
        Ok(self.monitor.first_decoding())
    }

    /// Called after the probe has verified the router around a slots read.
    pub(crate) async fn observe_local(
        &mut self,
        worker: (u32, u64),
        slots_json: &[u8],
        read_at: Instant,
        root: LinuxRoot,
        sample: Option<(devices::Poll, Vec<devices::Reading>)>,
    ) -> Result<bool, OracleError> {
        let previous = self.pending_rss_anon.take();
        let first = self.observe_slots(worker, slots_json, Some(read_at))?;
        // A worker can finish a task between reading /slots and reading
        // its memory. Count a sample only after another poll confirms the
        // same tasks are still active. Never count an unconfirmed tail.
        let busy = self.monitor.all_busy();
        // A missing counter is diagnostic only. Losing the worker, even
        // on the first idle poll, invalidates the entire trial.
        self.pending_rss_anon = tokio::task::spawn_blocking(move || {
            root.read_live_process(worker.0, worker.1, || {
                if !busy {
                    return None;
                }
                root.process_memory(worker.0).ok()?.rss_anon_bytes
            })
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(|| OracleError::Backend(self.monitor.worker_changed().into()))?;
        self.gpus = self.gpus.take().and_then(|mut track| {
            let (poll, readings) = sample?;
            track.observe(worker, busy, poll, readings)?;
            Some(track)
        });
        if busy {
            self.busy_rss_anon_peak_bytes = self.busy_rss_anon_peak_bytes.max(previous);
        }
        Ok(first)
    }

    /// Insufficient overlap alone is retryable. Bad recall, a changed
    /// worker, or an incomplete set of replies fails the run outright.
    pub fn finish(self, mut replies: Vec<Reply>) -> Result<Option<Proof>, OracleError> {
        let slots = self.target.shape.sequences();
        replies.sort_unstable_by_key(|reply| reply.slot);
        if replies.len() != usize::from(slots)
            || replies.iter().enumerate().any(|(index, reply)| {
                reply.slot as usize != index || !Arc::ptr_eq(&self.id, &reply.id)
            })
            || self.monitor.failed()
        {
            return Err(invalid());
        }
        let Some(joint) = self.monitor.joint() else {
            return Ok(None);
        };
        let evidence = Evidence {
            layout: self.target.shape.layout,
            kv_cache: self.target.shape.kv_cache,
            backend_window: self.target.backend_window,
            input: replies.into_iter().map(|r| r.input).collect(),
            joint,
        };
        if !evidence.valid(slots, self.target.backend_window) {
            return Err(invalid());
        }
        Ok(Some(Proof {
            run_id: self.target.run_id.into(),
            allocation_digest: self.target.allocation_digest.into(),
            primary_digest: self.target.primary_digest.into(),
            evidence,
            joint_decode_elapsed: self.monitor.elapsed(),
            gpus: self.gpus.and_then(devices::Track::finish),
            busy_rss_anon_peak_bytes: self.busy_rss_anon_peak_bytes,
        }))
    }
}
