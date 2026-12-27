//! What a probe's loads cost and how long a probe may take.
//!
//! Before a Linux load, `fincore` says how much of the weights is in the page
//! cache ([`LoadPrediction`]). After it, the worker's `/proc/<pid>/io`
//! `read_bytes` says how much actually came from storage, so the report
//! records each load as cold or warm with the prediction beside it, and the
//! swap traffic the load caused ([`LoadMeter`], [`LoadCost`]). The cold-load
//! cost the plan states and the time budget plan with 90 seconds for a cold
//! or unknown load and 5 seconds for a warm one until a load of that kind
//! is measured ([`LoadCosts`]). [`TimeBudget`] holds a run's soft and hard
//! limits on a [`Clock`].

use super::{Clock, sample::LinuxSample};
use crate::capacity::{
    PredictedLoad, ProbeLoad, ProbeStep,
    host::linux::{Fincore, Residency, ResidencyUnknown},
};
use std::{path::Path, sync::Arc, time::Duration};

/// The planned time of a load whose weights are not in the page cache, or
/// whose residency is unknown, until one is measured.
pub const COLD_LOAD_ESTIMATE: Duration = Duration::from_secs(90);
/// The planned time of a load from the page cache, until one is measured.
pub const WARM_LOAD_ESTIMATE: Duration = Duration::from_secs(5);
/// A load is predicted warm when at least this share of its files is in the
/// page cache.
pub const WARM_RESIDENT_PERCENT: u8 = 90;
/// A load was cold when its worker read at least this share of the files'
/// bytes from storage: the complement of the residency a warm prediction
/// needs.
pub const COLD_READ_PERCENT: u8 = 100 - WARM_RESIDENT_PERCENT;
/// A regular Mac probe schedules one deep validation within eight minutes.
pub const MAC_SOFT_BUDGET: Duration = Duration::from_secs(8 * 60);
pub const MAC_HARD_BUDGET: Duration = Duration::from_secs(15 * 60);
pub(in crate::capacity) const MAC_EXTENDED_HARD_BUDGET: Duration = Duration::from_secs(45 * 60);
/// Soft and hard time budgets of one quantization tier on Linux.
pub const LINUX_SOFT_BUDGET: Duration = Duration::from_secs(8 * 60);
pub const LINUX_HARD_BUDGET: Duration = Duration::from_secs(20 * 60);
/// The explicit trial processes a million tokens even on a single GPU.
const LINUX_FULL_CONTEXT_BUDGET: Duration = Duration::from_secs(40 * 60);
/// A split probe can spend several minutes prefilling a single validation.
/// Both managed probes on two RTX 4090s on 2026-12-13 took under five
/// minutes. Leave room for additional loads and another deep validation.
pub const LINUX_SPLIT_SOFT_BUDGET: Duration = Duration::from_secs(15 * 60);
pub const LINUX_SPLIT_HARD_BUDGET: Duration = Duration::from_secs(40 * 60);

/// How much of a load's files is in the page cache before the load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadPrediction {
    /// The files' total size.
    pub file_bytes: u64,
    /// Their bytes in the page cache, when known for every file.
    pub resident_bytes: Option<u64>,
    /// Why the residency of some file is unknown.
    pub unknown: Option<ResidencyUnknown>,
}

impl LoadPrediction {
    /// From each file's size and residency. One unknown residency makes the
    /// whole prediction unknown, and so do no files or only empty ones,
    /// since then nothing says how much of the weights is in the page cache.
    pub fn from_residency(files: impl IntoIterator<Item = (u64, Residency)>) -> Self {
        let mut prediction = Self {
            file_bytes: 0,
            resident_bytes: Some(0),
            unknown: None,
        };
        for (size, residency) in files {
            prediction.file_bytes = prediction.file_bytes.saturating_add(size);
            match residency {
                Residency::Resident(bytes) => {
                    prediction.resident_bytes = prediction
                        .resident_bytes
                        .map(|resident| resident.saturating_add(bytes.min(size)));
                }
                Residency::Unknown(reason) => {
                    prediction.resident_bytes = None;
                    prediction.unknown.get_or_insert(reason);
                }
            }
        }
        if prediction.file_bytes == 0 {
            prediction.resident_bytes = None;
        }
        prediction
    }

    /// Ask `fincore` about each of `files`. A file whose size cannot be read
    /// makes the residency unknown.
    pub fn measure<P: AsRef<Path>>(fincore: &Fincore, files: &[P]) -> Self {
        Self::from_residency(files.iter().map(|file| {
            let file = file.as_ref();
            match std::fs::metadata(file) {
                Ok(metadata) => (metadata.len(), fincore.residency(file)),
                Err(_) => (0, Residency::Unknown(ResidencyUnknown::Failed)),
            }
        }))
    }

    /// The share of the files in the page cache, rounded down, or `None`
    /// when unknown. Files of no bytes have no known share: an unresolved
    /// list of weight files must never pass as a warm load.
    pub fn resident_percent(&self) -> Option<u8> {
        let resident = self.resident_bytes?;
        if self.file_bytes == 0 {
            return None;
        }
        u8::try_from(u128::from(resident) * 100 / u128::from(self.file_bytes)).ok()
    }

    pub fn kind(&self) -> PredictedLoad {
        match self.resident_percent() {
            None => PredictedLoad::Unknown,
            Some(percent) if percent >= WARM_RESIDENT_PERCENT => PredictedLoad::Warm,
            Some(_) => PredictedLoad::Cold,
        }
    }

    /// What the load may read from storage at most: the bytes outside the
    /// page cache, or every byte when residency is unknown.
    pub fn missing_bytes(&self) -> u64 {
        self.file_bytes
            .saturating_sub(self.resident_bytes.unwrap_or_default())
    }

    /// The line the plan and progress show before a load that may be cold:
    /// what it may read, how long the time budget plans for it, and the
    /// swap the last cold load caused, if a report recorded it. `None` for
    /// a warm load.
    pub fn notice(&self, estimate: Duration, last_swap_out_bytes: Option<u64>) -> Option<String> {
        let reason = match self.kind() {
            PredictedLoad::Warm => return None,
            PredictedLoad::Cold => String::new(),
            PredictedLoad::Unknown => format!(
                "Quip cannot tell how much of the weights is in the page cache ({}), so ",
                match self.unknown {
                    Some(ResidencyUnknown::NoTool) => "fincore is not installed",
                    Some(ResidencyUnknown::Failed) => "fincore failed",
                    Some(ResidencyUnknown::Unparsable) => "fincore's output was unreadable",
                    None => "no weight file was measured",
                }
            ),
        };
        let size = match self.file_bytes {
            0 => "the weights".to_string(),
            _ => format!("up to {:.1} GB", self.missing_bytes() as f64 / 1e9),
        };
        let mut line = format!(
            "{}{}he first load may read {size} from disk (about {} s) and push other processes' \
             memory to swap.",
            reason,
            if reason.is_empty() { "T" } else { "t" },
            estimate.as_secs()
        );
        if let Some(bytes) = last_swap_out_bytes.filter(|bytes| *bytes > 0) {
            line.push_str(&format!(
                " The last cold load pushed {:.1} GiB to swap.",
                bytes as f64 / (1_u64 << 30) as f64
            ));
        }
        Some(line)
    }
}

/// Whether a load came from storage or the page cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadKind {
    Warm,
    Cold,
}

impl LoadKind {
    /// A load whose worker read at least [`COLD_READ_PERCENT`] of
    /// `file_bytes` from storage was cold.
    pub fn from_reads(read_bytes: u64, file_bytes: u64) -> Self {
        if u128::from(read_bytes) * 100 >= u128::from(file_bytes) * u128::from(COLD_READ_PERCENT)
            && read_bytes > 0
        {
            Self::Cold
        } else {
            Self::Warm
        }
    }
}

/// What one load cost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadCost {
    pub duration: Duration,
    /// From the worker's storage reads; `None` when they were unreadable.
    pub kind: Option<LoadKind>,
    pub read_bytes: Option<u64>,
    /// The prediction made before the load.
    pub prediction: LoadPrediction,
    pub swap_in_pages: Option<u64>,
    pub swap_out_pages: Option<u64>,
}

impl LoadCost {
    /// Write the load's duration and record into its report step.
    pub fn record(&self, step: &mut ProbeStep) {
        step.duration_ms = Some(u64::try_from(self.duration.as_millis()).unwrap_or(u64::MAX));
        step.load = Some(self.load());
    }

    /// The report's record of the load: its kind from the worker's reads
    /// beside the prediction, and its swap traffic.
    pub fn load(&self) -> ProbeLoad {
        ProbeLoad {
            cold: self.kind.map(|kind| kind == LoadKind::Cold),
            read_bytes: self.read_bytes,
            swap_in_pages: self.swap_in_pages,
            swap_out_pages: self.swap_out_pages,
            predicted: Some(self.prediction.kind()),
            resident_bytes: self.prediction.resident_bytes,
            file_bytes: Some(self.prediction.file_bytes),
        }
    }
}

/// Measures one load from a sample before it to a sample after it.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadMeter {
    prediction: LoadPrediction,
    before: LinuxSample,
}

impl LoadMeter {
    /// Start at `before`, a sample taken just before the load request.
    pub fn start(prediction: LoadPrediction, before: LinuxSample) -> Self {
        Self { prediction, before }
    }

    pub fn prediction(&self) -> &LoadPrediction {
        &self.prediction
    }

    /// Finish at `after`, a sample taken once the load completed, with the
    /// sampler watching the new worker. The worker started with the load,
    /// so its `read_bytes` is what the load read from storage.
    pub fn finish(self, after: &LinuxSample) -> LoadCost {
        let read_bytes = after.worker.and_then(|worker| worker.read_bytes);
        let delta = |counter: fn(&crate::capacity::host::linux::VmStat) -> u64| {
            Some(counter(&after.vmstat?).saturating_sub(counter(&self.before.vmstat?)))
        };
        LoadCost {
            duration: after.at.saturating_sub(self.before.at),
            kind: read_bytes.map(|read| LoadKind::from_reads(read, self.prediction.file_bytes)),
            read_bytes,
            swap_in_pages: delta(|vmstat| vmstat.pswpin),
            swap_out_pages: delta(|vmstat| vmstat.pswpout),
            prediction: self.prediction,
        }
    }
}

/// The planned time of a load: 90 seconds cold or unknown and 5 seconds
/// warm, each replaced by the last measured load of its kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadCosts {
    cold: Duration,
    warm: Duration,
}

impl Default for LoadCosts {
    fn default() -> Self {
        Self {
            cold: COLD_LOAD_ESTIMATE,
            warm: WARM_LOAD_ESTIMATE,
        }
    }
}

impl LoadCosts {
    /// The planned time of a load with this prediction. An unknown
    /// residency is planned as cold.
    pub fn estimate(&self, predicted: PredictedLoad) -> Duration {
        match predicted {
            PredictedLoad::Warm => self.warm,
            PredictedLoad::Cold | PredictedLoad::Unknown => self.cold,
        }
    }

    /// Refine the estimate of the measured load's kind with its duration. A
    /// load whose reads were unreadable counts as its prediction said.
    pub fn record(&mut self, cost: &LoadCost) {
        let kind = cost.kind.unwrap_or(match cost.prediction.kind() {
            PredictedLoad::Warm => LoadKind::Warm,
            PredictedLoad::Cold | PredictedLoad::Unknown => LoadKind::Cold,
        });
        match kind {
            LoadKind::Warm => self.warm = cost.duration,
            LoadKind::Cold => self.cold = cost.duration,
        }
    }

    /// The planned time of `loads` more loads, the first as `first`
    /// predicts and the rest warm, since the first leaves the weights in the
    /// page cache.
    pub fn plan(&self, first: PredictedLoad, loads: u32) -> Duration {
        match loads {
            0 => Duration::ZERO,
            loads => self.estimate(first) + self.warm * (loads - 1),
        }
    }
}

/// A probe's time limits: past the soft budget it skips optional steps,
/// and at the hard budget it stops and applies the best validated result.
#[derive(Clone)]
pub struct TimeBudget {
    clock: Arc<dyn Clock>,
    started: Duration,
    soft: Duration,
    hard: Duration,
}

impl TimeBudget {
    /// A budget starting now on `clock`.
    pub fn new(clock: Arc<dyn Clock>, soft: Duration, hard: Duration) -> Self {
        Self {
            started: clock.now(),
            clock,
            soft,
            hard: hard.max(soft),
        }
    }

    /// Ordinary Mac probes have eight minutes soft and fifteen hard.
    pub fn mac(clock: Arc<dyn Clock>) -> Self {
        Self::new(clock, MAC_SOFT_BUDGET, MAC_HARD_BUDGET)
    }

    /// Explicit SSD comparisons, row checks and the dedicated 1M trial
    /// can require multiple deep prompts. Retain their longer clock.
    pub(super) fn mac_extended(clock: Arc<dyn Clock>) -> Self {
        Self::new(
            clock,
            Duration::from_secs(20 * 60),
            MAC_EXTENDED_HARD_BUDGET,
        )
    }

    /// A resumed explicit search needs to revalidate its last pass and
    /// still try a new size. Keep the original start and soft deadline.
    pub(super) fn reserve_mac_refinement(&mut self, needed: Duration) {
        if self.hard == MAC_HARD_BUDGET && !self.exhausted() && needed > self.remaining() {
            self.hard = MAC_EXTENDED_HARD_BUDGET;
        }
    }

    pub(super) fn mac_refinement_extended(&self) -> bool {
        self.soft == MAC_SOFT_BUDGET && self.hard == MAC_EXTENDED_HARD_BUDGET
    }

    /// 8 minutes soft and 20 hard, for one quantization tier.
    pub fn linux(clock: Arc<dyn Clock>) -> Self {
        Self::linux_on(clock, 1)
    }

    /// [`TimeBudget::linux`] on `gpus` GPUs: 15 minutes soft and 40 hard
    /// for a split across several.
    pub fn linux_on(clock: Arc<dyn Clock>, gpus: usize) -> Self {
        if gpus > 1 {
            Self::new(clock, LINUX_SPLIT_SOFT_BUDGET, LINUX_SPLIT_HARD_BUDGET)
        } else {
            Self::new(clock, LINUX_SOFT_BUDGET, LINUX_HARD_BUDGET)
        }
    }

    /// One explicit fitted 1M trial on any GPU count. Even one card
    /// must process the entire prompt, potentially with CPU offload.
    /// The gate, load, warmup and both recall attempts share this clock.
    pub(super) fn linux_full_context(clock: Arc<dyn Clock>) -> Self {
        Self::new(clock, LINUX_FULL_CONTEXT_BUDGET, LINUX_FULL_CONTEXT_BUDGET)
    }

    pub fn elapsed(&self) -> Duration {
        self.clock.now().saturating_sub(self.started)
    }

    /// Whether an optional step planned to take `cost` still ends within
    /// the soft budget.
    pub fn allows(&self, cost: Duration) -> bool {
        self.elapsed().saturating_add(cost) <= self.soft
    }

    /// Time still available to plan optional measurements.
    pub(super) fn soft_remaining(&self) -> Duration {
        self.soft.saturating_sub(self.elapsed())
    }

    /// The time left before the hard budget.
    pub fn remaining(&self) -> Duration {
        self.hard.saturating_sub(self.elapsed())
    }

    /// The hard budget has run out.
    pub fn exhausted(&self) -> bool {
        self.elapsed() >= self.hard
    }
}

#[cfg(test)]
mod tests;
