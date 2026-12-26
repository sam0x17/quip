//! The probe's resource contract: when a probe may start, when a step must
//! stop, and how.
//!
//! Every rule judges samples alone, so the same samples always get the same
//! verdict:
//!
//! - [`mac_start_gate`] and [`linux_start_gate`] judge samples taken over at
//!   least [`GATE_WINDOW`] before a probe stops the production engine, and
//!   list every unmet condition.
//! - [`mac_abort`] and [`linux_abort`] judge each new sample during a step
//!   against the step's recent samples. [`MacWatch`] and [`LinuxWatch`] keep
//!   those samples and the step's summary for the report.
//! - [`Abort::action`] and the watches' `must_stop_engine` decide what
//!   stopping means: cancel the request, and stop the probe engine when,
//!   [`ESCALATION_WINDOW`] after the cancel, a memory limit still holds or
//!   the probe's memory rose past what it reached by then; or stop it at
//!   once for another compute job. Whether a backend abandons a cancelled
//!   prefill is unverified, so the engine's memory decides, not the cancel.
//!
//! The Mac budget `B` the footprint must stay under is
//! [`mac_probe_budget`]. The constants are probe v1's.

use super::cost::LoadPrediction;
use super::sample::{
    GpuProcess, LinuxSample, MacSample, Neighbor, Peak, PeakSource, Recent, StepPeak, Summary,
    Timed, gpu_name,
};
use crate::capacity::{
    ProbeGpuUsage, ProbeLinuxUsage, ProbeStep, ProbeStepOutcome, grouped,
    host::linux::ResidencyUnknown,
    plan::{GPU_RESERVE_BYTES, instances::mac_budget_with_reserve},
};
use std::{fmt, time::Duration};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// A start gate judges samples spanning at least this long.
pub const GATE_WINDOW: Duration = Duration::from_secs(10);
/// ... and at least this many of them.
pub const GATE_SAMPLES: usize = 3;
/// A Mac probe starts only with at least this share of memory free with the
/// model unloaded.
pub const MAC_START_FREE_PERCENT: u8 = 50;
/// Swap is stable when it grew at most this much over the gate's window.
pub const MAC_STABLE_SWAP_BYTES: u64 = 64 * MIB;
/// A Mac step stops when the free level falls under this share.
pub const MAC_ABORT_FREE_PERCENT: u8 = 12;
/// A Mac step stops when swap grew more than this since it began.
pub const MAC_SWAP_GROWTH_BYTES: u64 = GIB;
/// A Linux probe starts only below this GPU utilization.
pub const LINUX_START_UTILIZATION_PERCENT: u8 = 10;
/// ... and with at least this much `MemAvailable`, in KiB.
pub const LINUX_START_AVAILABLE_KIB: u64 = 16 * 1024 * 1024;
/// ... and with memory pressure `some avg10` under this.
pub const LINUX_START_SOME_PRESSURE: f64 = 5.0;
/// A Linux step stops when `MemAvailable` falls under this, in KiB.
pub const LINUX_ABORT_AVAILABLE_KIB: u64 = 8 * 1024 * 1024;
/// ... or memory pressure `full avg10` rises over this.
pub const LINUX_ABORT_FULL_PRESSURE: f64 = 5.0;
/// ... or swap-in stays above this many pages a second ...
pub const SWAP_IN_PAGES_PER_SECOND: u64 = 2_048;
/// ... for this long.
pub const SWAP_IN_WINDOW: Duration = Duration::from_secs(10);
/// An automatic probe starts only with this share of the weights in the
/// page cache, so it never causes a cold load.
pub const AUTOMATIC_RESIDENT_PERCENT: u8 = 90;
/// A step stops when a value the contract needs stays unreadable for this
/// many samples in a row. One failed read, such as an `nvidia-smi` timeout,
/// is tolerated.
pub const UNREADABLE_SAMPLES: usize = 2;
/// After a cancel, the probe engine is stopped when a memory limit still
/// holds this long after it, or later, or when its memory rises past what
/// it reached in this time. The time lets a prefill stop at the end of its
/// chunk.
pub const ESCALATION_WINDOW: Duration = Duration::from_secs(2);
/// ... by more than this, so allocator noise never stops it.
pub const ESCALATION_GROWTH_BYTES: u64 = 64 * MIB;

/// Who asked for a probe. Explicit and setup probes say what a cold load
/// costs and proceed; automatic probes never cause one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeTrigger {
    /// `quip probe`, `/probe` or a re-probe action.
    Explicit,
    /// The probe at the end of `quip setup`.
    Setup,
    /// `auto_probe = "idle"`.
    Automatic,
}

/// A value the contract needs that a sample could not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// `kern.memorystatus_level`.
    FreeLevel,
    /// `vm.swapusage`.
    Swap,
    /// The probe engine's footprint.
    Footprint,
    /// The neighbouring oMLX backend's status.
    Neighbor,
    /// The GPU's compute processes.
    GpuProcesses,
    /// The GPU's free memory.
    GpuMemory,
    /// The probe's VRAM use on GPUs with a configured limit.
    GpuUsage,
    /// The GPU's utilization.
    GpuUtilization,
    /// `MemAvailable`.
    SystemMemory,
    /// `/proc/vmstat` swap counters.
    SwapCounters,
}

impl fmt::Display for Reading {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::FreeLevel => "the free memory level",
            Self::Swap => "swap use",
            Self::Footprint => "the probe engine's memory footprint",
            Self::Neighbor => "the legacy Qwen backend's status",
            Self::GpuProcesses => "the GPU's compute processes",
            Self::GpuMemory => "the GPU's free memory",
            Self::GpuUsage => "Quip’s GPU memory use",
            Self::GpuUtilization => "the GPU's utilization",
            Self::SystemMemory => "available system memory",
            Self::SwapCounters => "the swap counters",
        })
    }
}

/// A start condition that does not hold.
#[derive(Clone, Debug, PartialEq)]
pub enum GateFailure {
    /// The samples are too few or span too little time.
    TooShort { samples: usize, span: Duration },
    /// A sample could not read this value.
    Unreadable(Reading),
    /// The lowest free level seen, under 50%.
    FreeMemory { percent: u8 },
    /// The neighbouring backend was busy or loading.
    NeighborBusy(Neighbor),
    /// Swap grew this much over the window.
    SwapGrowing { bytes: u64 },
    /// The first other compute process seen on a GPU of the probe.
    ForeignCompute(GpuProcess),
    /// The highest GPU utilization seen, 10% or more, and the label of the
    /// GPU that reached it when the probe measures on several.
    Utilization { percent: u8, gpu: Option<String> },
    /// The lowest `MemAvailable` seen, under 16 GiB.
    HostMemory { available_kib: u64 },
    /// The highest memory pressure `some avg10` seen, 5 or more.
    MemoryPressure { some_avg10: f64 },
    /// An automatic probe would load weights that are not 90% in the page
    /// cache, or whose residency is unknown.
    ColdWeights {
        resident_percent: Option<u8>,
        unknown: Option<ResidencyUnknown>,
    },
}

impl fmt::Display for GateFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { samples, span } => write!(
                formatter,
                "the host was watched for {:.1} seconds in {samples} samples; the probe needs \
                 {GATE_SAMPLES} samples over {} seconds",
                span.as_secs_f64(),
                GATE_WINDOW.as_secs()
            ),
            Self::Unreadable(reading) => write!(formatter, "Quip could not read {reading}"),
            Self::FreeMemory { percent } => write!(
                formatter,
                "{percent}% of memory is free; the probe needs {MAC_START_FREE_PERCENT}%"
            ),
            Self::NeighborBusy(neighbor) => write!(formatter, "{neighbor}"),
            Self::SwapGrowing { bytes } => write!(
                formatter,
                "swap grew by {} MiB while Quip watched; the probe needs it stable",
                grouped(bytes.div_ceil(MIB))
            ),
            Self::ForeignCompute(process) => {
                write!(formatter, "{process} is using {}", process.gpu_name())?;
                if let Some(used) = process.used_mib {
                    write!(formatter, " ({} MiB)", grouped(used))?;
                }
                Ok(())
            }
            Self::Utilization { percent, gpu } => write!(
                formatter,
                "{} is {percent}% busy; the probe needs it under \
                 {LINUX_START_UTILIZATION_PERCENT}%",
                gpu_name(gpu.as_deref())
            ),
            Self::HostMemory { available_kib } => write!(
                formatter,
                "{} MiB of system memory is available; the probe needs 16 GiB",
                grouped(available_kib / 1024)
            ),
            Self::MemoryPressure { some_avg10 } => write!(
                formatter,
                "memory pressure is {some_avg10:.2}% (some, 10-second average); the probe needs \
                 it under {LINUX_START_SOME_PRESSURE:.0}%"
            ),
            Self::ColdWeights {
                resident_percent: Some(percent),
                ..
            } => write!(
                formatter,
                "{percent}% of the weights is in the page cache; an automatic probe needs \
                 {AUTOMATIC_RESIDENT_PERCENT}% so it never reads them from disk"
            ),
            Self::ColdWeights { unknown, .. } => write!(
                formatter,
                "Quip cannot tell how much of the weights is in the page cache{}; an automatic \
                 probe needs {AUTOMATIC_RESIDENT_PERCENT}% so it never reads them from disk",
                match unknown {
                    Some(ResidencyUnknown::NoTool) => " (fincore is not installed)",
                    Some(ResidencyUnknown::Failed) => " (fincore failed)",
                    Some(ResidencyUnknown::Unparsable) => " (fincore's output was unreadable)",
                    None => " (no weight file was measured)",
                }
            ),
        }
    }
}

/// Why a probe may not start: every unmet condition.
#[derive(Clone, Debug, PartialEq)]
pub struct GateRefusal {
    pub failures: Vec<GateFailure>,
}

impl fmt::Display for GateRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, failure) in self.failures.iter().enumerate() {
            if index > 0 {
                formatter.write_str("; ")?;
            }
            write!(formatter, "{failure}")?;
        }
        Ok(())
    }
}

impl std::error::Error for GateRefusal {}

/// Whether `samples` are enough for a start gate: at least
/// [`GATE_SAMPLES`] spanning at least [`GATE_WINDOW`].
pub fn gate_window_complete<T: Timed>(samples: &[T]) -> bool {
    samples.len() >= GATE_SAMPLES && span(samples) >= GATE_WINDOW
}

fn span<T: Timed>(samples: &[T]) -> Duration {
    match (samples.first(), samples.last()) {
        (Some(first), Some(last)) => last.at().saturating_sub(first.at()),
        _ => Duration::ZERO,
    }
}

/// Collects a gate's failures, each kind once with its worst value.
#[derive(Default)]
struct Failures(Vec<GateFailure>);

impl Failures {
    fn add(&mut self, failure: GateFailure) {
        if matches!(failure, GateFailure::Unreadable(_)) {
            if !self.0.contains(&failure) {
                self.0.push(failure);
            }
            return;
        }
        let same = self
            .0
            .iter_mut()
            .find(|known| std::mem::discriminant(*known) == std::mem::discriminant(&failure));
        match (same, failure) {
            (None, failure) => self.0.push(failure),
            (
                Some(GateFailure::FreeMemory { percent }),
                GateFailure::FreeMemory { percent: new },
            ) => {
                *percent = (*percent).min(new);
            }
            (
                Some(GateFailure::Utilization { percent, gpu }),
                GateFailure::Utilization {
                    percent: new,
                    gpu: new_gpu,
                },
            ) => {
                if new > *percent {
                    *percent = new;
                    *gpu = new_gpu;
                }
            }
            (
                Some(GateFailure::HostMemory { available_kib }),
                GateFailure::HostMemory { available_kib: new },
            ) => *available_kib = (*available_kib).min(new),
            (
                Some(GateFailure::MemoryPressure { some_avg10 }),
                GateFailure::MemoryPressure { some_avg10: new },
            ) => *some_avg10 = some_avg10.max(new),
            // The first process or busy state seen stays.
            (Some(_), _) => {}
        }
    }

    fn finish<T: Timed>(mut self, samples: &[T]) -> Result<(), GateRefusal> {
        if !gate_window_complete(samples) {
            self.0.insert(
                0,
                GateFailure::TooShort {
                    samples: samples.len(),
                    span: span(samples),
                },
            );
        }
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(GateRefusal { failures: self.0 })
        }
    }
}

/// Whether a Mac probe may start, from samples taken with the model
/// unloaded over at least [`GATE_WINDOW`]: every sample has at least 50% of
/// memory free and the neighbouring backend idle or absent, and swap grew
/// at most [`MAC_STABLE_SWAP_BYTES`] from the first sample to the last.
pub fn mac_start_gate(samples: &[MacSample]) -> Result<(), GateRefusal> {
    let mut failures = Failures::default();
    for sample in samples {
        match sample.free_percent {
            None => failures.add(GateFailure::Unreadable(Reading::FreeLevel)),
            Some(percent) if percent < MAC_START_FREE_PERCENT => {
                failures.add(GateFailure::FreeMemory { percent });
            }
            Some(_) => {}
        }
        match sample.neighbor {
            Neighbor::Unreadable => failures.add(GateFailure::Unreadable(Reading::Neighbor)),
            neighbor if !neighbor.is_idle() => failures.add(GateFailure::NeighborBusy(neighbor)),
            _ => {}
        }
        if sample.swap_used_bytes.is_none() {
            failures.add(GateFailure::Unreadable(Reading::Swap));
        }
    }
    if let (Some(Some(first)), Some(Some(last))) = (
        samples.first().map(|sample| sample.swap_used_bytes),
        samples.last().map(|sample| sample.swap_used_bytes),
    ) && last.saturating_sub(first) > MAC_STABLE_SWAP_BYTES
    {
        failures.add(GateFailure::SwapGrowing {
            bytes: last - first,
        });
    }
    failures.finish(samples)
}

/// Whether a Linux probe may start, from samples taken over at least
/// [`GATE_WINDOW`] after the production router stopped: no other compute
/// process on any GPU of the probe, each under 10% utilization, `MemAvailable` at
/// least 16 GiB and memory pressure `some avg10` under 5 in every sample. A
/// kernel without pressure stall information skips the pressure condition.
/// An automatic probe also needs the weights at least 90% in the page
/// cache; unknown residency, which includes no weight files, counts as
/// cold.
pub fn linux_start_gate(
    samples: &[LinuxSample],
    trigger: ProbeTrigger,
    residency: &LoadPrediction,
) -> Result<(), GateRefusal> {
    let mut failures = Failures::default();
    for sample in samples {
        match &sample.gpus {
            None => failures.add(GateFailure::Unreadable(Reading::GpuProcesses)),
            Some(gpus) => {
                if let Some(process) = sample.foreign() {
                    failures.add(GateFailure::ForeignCompute(process.clone()));
                }
                for gpu in gpus {
                    match gpu.utilization_percent {
                        None => failures.add(GateFailure::Unreadable(Reading::GpuUtilization)),
                        Some(percent) if percent >= LINUX_START_UTILIZATION_PERCENT => {
                            failures.add(GateFailure::Utilization {
                                percent,
                                gpu: gpu.label.clone(),
                            });
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        match sample.available_kib() {
            None => failures.add(GateFailure::Unreadable(Reading::SystemMemory)),
            Some(available_kib) if available_kib < LINUX_START_AVAILABLE_KIB => {
                failures.add(GateFailure::HostMemory { available_kib });
            }
            Some(_) => {}
        }
        if let Some(pressure) = sample.pressure
            && pressure.some.avg10 >= LINUX_START_SOME_PRESSURE
        {
            failures.add(GateFailure::MemoryPressure {
                some_avg10: pressure.some.avg10,
            });
        }
    }
    if trigger == ProbeTrigger::Automatic
        && residency
            .resident_percent()
            .is_none_or(|percent| percent < AUTOMATIC_RESIDENT_PERCENT)
    {
        failures.add(GateFailure::ColdWeights {
            resident_percent: residency.resident_percent(),
            unknown: residency.unknown,
        });
    }
    failures.finish(samples)
}

/// Why a step stopped.
#[derive(Clone, Debug, PartialEq)]
pub enum Abort {
    /// Another compute process appeared on a GPU of the probe.
    ForeignCompute(GpuProcess),
    /// The neighbouring backend began loading a model or loaded another.
    NeighborLoading(Neighbor),
    /// A GPU's `memory.free` fell under the reserve; `gpu` is its label
    /// when the probe measures on several.
    GpuReserve {
        free_mib: u64,
        reserve_mib: u64,
        gpu: Option<String>,
    },
    /// The probe's own processes exceeded this GPU's configured budget.
    GpuLimit {
        used_mib: u64,
        limit_mib: u64,
        gpu: Option<String>,
    },
    /// `MemAvailable` fell under 8 GiB.
    HostMemory { available_kib: u64 },
    /// Memory pressure `full avg10` rose over 5.
    MemoryPressure { full_avg10: f64 },
    /// Swap-in stayed above the limit for the whole window.
    SwapIn { pages_per_second: u64 },
    /// The Mac's free level fell under 12%.
    FreeMemory { percent: u8 },
    /// The probe engine's footprint rose over the budget `B`.
    Footprint {
        bytes: u64,
        budget_bytes: u64,
        source: PeakSource,
    },
    /// Swap grew more than 1 GiB during the step.
    SwapGrowth { bytes: u64 },
    /// A value the contract needs stayed unreadable.
    Unreadable(Reading),
}

/// What stopping a step does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortAction {
    /// Cancel the request, then stop the probe engine if, from
    /// [`ESCALATION_WINDOW`] after the cancel, a memory limit still holds or
    /// its memory rises past what it reached in that time.
    CancelRequest,
    /// Stop the probe engine now: Quip never computes beside another job.
    StopEngine,
}

impl Abort {
    pub fn action(&self) -> AbortAction {
        match self {
            Self::ForeignCompute(_) => AbortAction::StopEngine,
            _ => AbortAction::CancelRequest,
        }
    }

    /// How the report records the step.
    pub fn outcome(&self) -> ProbeStepOutcome {
        match self {
            Self::ForeignCompute(_) | Self::NeighborLoading(_) => ProbeStepOutcome::ForeignWorkload,
            Self::GpuReserve { .. }
            | Self::GpuLimit { .. }
            | Self::HostMemory { .. }
            | Self::FreeMemory { .. }
            | Self::Footprint { .. } => ProbeStepOutcome::ReserveShort,
            Self::MemoryPressure { .. } | Self::SwapIn { .. } | Self::SwapGrowth { .. } => {
                ProbeStepOutcome::SwapThrash
            }
            Self::Unreadable(_) => ProbeStepOutcome::Error,
        }
    }
}

impl fmt::Display for Abort {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForeignCompute(process) => {
                write!(formatter, "{process} started using {}", process.gpu_name())?;
                if let Some(used) = process.used_mib {
                    write!(formatter, " ({} MiB)", grouped(used))?;
                }
                Ok(())
            }
            Self::NeighborLoading(neighbor) => write!(formatter, "{neighbor}"),
            Self::GpuReserve {
                free_mib,
                reserve_mib,
                gpu,
            } => write!(
                formatter,
                "{} has {} MiB free, under the {} MiB reserve",
                gpu_name(gpu.as_deref()),
                grouped(*free_mib),
                grouped(*reserve_mib)
            ),
            Self::GpuLimit {
                used_mib,
                limit_mib,
                gpu,
            } => write!(
                formatter,
                "Quip used at least {} MiB on {}, over the {} MiB limit",
                grouped(*used_mib),
                gpu_name(gpu.as_deref()),
                grouped(*limit_mib)
            ),
            Self::HostMemory { available_kib } => write!(
                formatter,
                "{} MiB of system memory is available, under 8 GiB",
                grouped(available_kib / 1024)
            ),
            Self::MemoryPressure { full_avg10 } => write!(
                formatter,
                "memory pressure reached {full_avg10:.2}% (full, 10-second average), over \
                 {LINUX_ABORT_FULL_PRESSURE:.0}%"
            ),
            Self::SwapIn { pages_per_second } => write!(
                formatter,
                "the host swapped in at least {} pages a second for {} seconds",
                grouped(*pages_per_second),
                SWAP_IN_WINDOW.as_secs()
            ),
            Self::FreeMemory { percent } => write!(
                formatter,
                "{percent}% of memory is free, under {MAC_ABORT_FREE_PERCENT}%"
            ),
            Self::Footprint {
                bytes,
                budget_bytes,
                ..
            } => write!(
                formatter,
                "the probe engine used {} MiB, over its {} MiB budget",
                grouped(bytes.div_ceil(MIB)),
                grouped(budget_bytes / MIB)
            ),
            Self::SwapGrowth { bytes } => write!(
                formatter,
                "swap grew by {} MiB during the step, over 1 GiB",
                grouped(bytes.div_ceil(MIB))
            ),
            Self::Unreadable(reading) => write!(
                formatter,
                "Quip could not read {reading} in {UNREADABLE_SAMPLES} samples in a row"
            ),
        }
    }
}

/// The probe's memory budget `B` on a Mac and the memory other processes
/// used when it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacBudget {
    pub bytes: u64,
    /// `others_at_start`: memory in use at the start less the probe
    /// engine's own footprint with no model loaded.
    pub others_bytes: u64,
}

/// The smaller of the default oMLX budget and the memory left after
/// other applications and 12% free space.
pub fn mac_probe_budget(
    total_bytes: u64,
    free_percent_at_start: u8,
    engine_unloaded_bytes: u64,
) -> MacBudget {
    mac_probe_with_reserve(
        total_bytes,
        free_percent_at_start,
        engine_unloaded_bytes,
        crate::settings::ManagedOmlxSettings::DEFAULT_OS_RESERVE_PERCENT,
    )
}

pub(super) fn mac_probe_with_reserve(
    total_bytes: u64,
    free_percent_at_start: u8,
    engine_unloaded_bytes: u64,
    reserve: u8,
) -> MacBudget {
    let used = share_of_memory(total_bytes, 100 - free_percent_at_start.min(100));
    let others_bytes = used.saturating_sub(engine_unloaded_bytes);
    MacBudget {
        bytes: budget_from_others(total_bytes, others_bytes, reserve),
        others_bytes,
    }
}

fn share_of_memory(total: u64, share: u8) -> u64 {
    u64::try_from(u128::from(total) * u128::from(share) / 100).unwrap_or(u64::MAX)
}

/// Use the same reserve when checking a previous validation against its
/// recorded starting conditions.
pub(in crate::capacity) fn budget_from_others(total: u64, others: u64, reserve: u8) -> u64 {
    let keep_free = share_of_memory(total, 100 - MAC_ABORT_FREE_PERCENT).saturating_sub(others);
    mac_budget_with_reserve(total, reserve).min(keep_free)
}

/// The Mac contract during a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacContract {
    /// `B` from [`mac_probe_budget`].
    pub budget_bytes: u64,
}

/// Whether a Mac step must stop, judging the newest of `recent` against the
/// step's `baseline` sample and its `peak` so far: the free level under
/// 12%, the footprint peak over `B`, swap grown more than 1 GiB since the
/// baseline, the neighbouring backend loading a model or holding more than
/// at the baseline, or a value unreadable in [`UNREADABLE_SAMPLES`] samples
/// in a row.
pub fn mac_abort(
    contract: &MacContract,
    baseline: &MacSample,
    peak: Option<Peak>,
    recent: &[MacSample],
) -> Option<Abort> {
    let latest = recent.last()?;
    if let Neighbor::Running { loading_models, .. } = latest.neighbor
        && (loading_models > 0
            || latest.neighbor.loaded_models() > baseline.neighbor.loaded_models())
    {
        return Some(Abort::NeighborLoading(latest.neighbor));
    }
    if let Some(percent) = latest.free_percent
        && percent < MAC_ABORT_FREE_PERCENT
    {
        return Some(Abort::FreeMemory { percent });
    }
    if let Some(peak) = peak
        && peak.bytes > contract.budget_bytes
    {
        return Some(Abort::Footprint {
            bytes: peak.bytes,
            budget_bytes: contract.budget_bytes,
            source: peak.source,
        });
    }
    if let (Some(start), Some(now)) = (baseline.swap_used_bytes, latest.swap_used_bytes)
        && now.saturating_sub(start) > MAC_SWAP_GROWTH_BYTES
    {
        return Some(Abort::SwapGrowth { bytes: now - start });
    }
    unreadable(
        recent.iter(),
        [
            (Reading::FreeLevel, |sample| sample.free_percent.is_none()),
            (Reading::Swap, |sample| sample.swap_used_bytes.is_none()),
            (Reading::Footprint, |sample| {
                sample.engine.is_some() && sample.footprint.is_none()
            }),
            (Reading::Neighbor, |sample| {
                sample.neighbor == Neighbor::Unreadable
            }),
        ],
    )
}

/// A value the contract needs, and whether a sample lacks it.
type Needed<T> = (Reading, fn(&T) -> bool);

/// The first of `needed` that each of the last [`UNREADABLE_SAMPLES`] of
/// `recent`, oldest first, lacks.
fn unreadable<'a, T: 'a, const N: usize>(
    recent: impl DoubleEndedIterator<Item = &'a T>,
    needed: [Needed<T>; N],
) -> Option<Abort> {
    let tail: Vec<&T> = recent.rev().take(UNREADABLE_SAMPLES).collect();
    if tail.len() < UNREADABLE_SAMPLES {
        return None;
    }
    needed
        .into_iter()
        .find(|(_, missing)| tail.iter().all(|sample| missing(sample)))
        .map(|(reading, _)| Abort::Unreadable(reading))
}

/// What a watch follows after its step's request was cancelled: for each
/// quantity of the probe's memory, the most it reached within
/// [`ESCALATION_WINDOW`] of the cancel, and whether it later rose past that
/// by more than [`ESCALATION_GROWTH_BYTES`].
///
/// The most within the window, not the trend, is the bar: a prefill that
/// frees buffers after each chunk grows in a sawtooth, and one dip must not
/// hide it. A quantity first read after the window starts its bar there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AfterCancel<const N: usize> {
    since: Duration,
    reached: [Option<u64>; N],
    rose: bool,
}

impl<const N: usize> AfterCancel<N> {
    fn new(since: Duration) -> Self {
        Self {
            since,
            reached: [None; N],
            rose: false,
        }
    }

    /// Account for the quantities of a sample taken at `at`, each in bytes
    /// and larger when the probe holds more memory.
    fn observe(&mut self, at: Duration, quantities: [Option<u64>; N]) {
        if at < self.since {
            return;
        }
        let late = self.window_over(at);
        for (reached, value) in self.reached.iter_mut().zip(quantities) {
            let Some(value) = value else { continue };
            match *reached {
                Some(most) if late => {
                    self.rose |= value > most.saturating_add(ESCALATION_GROWTH_BYTES);
                }
                _ => *reached = (*reached).max(Some(value)),
            }
        }
    }

    fn window_over(&self, at: Duration) -> bool {
        at >= self.since.saturating_add(ESCALATION_WINDOW)
    }
}

/// The Linux contract during a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxContract {
    /// The `memory.free` the GPU must keep, in MiB.
    pub reserve_mib: u64,
}

impl LinuxContract {
    /// Probe v1: the 1,024 MiB reserve llama.cpp's fit target and the
    /// qualification used.
    pub const V1: Self = Self {
        reserve_mib: GPU_RESERVE_BYTES / MIB,
    };
}

/// Whether a Linux step must stop, judging the newest of `recent`: another
/// compute process on a GPU of the probe, a GPU's `memory.free` under the reserve,
/// `MemAvailable` under 8 GiB, memory pressure `full avg10` over 5, swap-in
/// above 2,048 pages a second in every interval of the last 10 seconds, or
/// a value unreadable in [`UNREADABLE_SAMPLES`] samples in a row. Swap-out
/// never stops a step: a cold load pushes other processes' pages to swap
/// while plenty of memory stays available, and the load's cost reports it.
pub fn linux_abort(contract: &LinuxContract, recent: &[LinuxSample]) -> Option<Abort> {
    let latest = recent.last()?;
    if let Some(process) = latest.foreign() {
        return Some(Abort::ForeignCompute(process.clone()));
    }
    if let Some((free_mib, gpu)) = latest.gpu_samples().iter().find_map(|gpu| {
        gpu.free_mib
            .filter(|free| *free < contract.reserve_mib)
            .map(|free| (free, gpu.label.clone()))
    }) {
        return Some(Abort::GpuReserve {
            free_mib,
            reserve_mib: contract.reserve_mib,
            gpu,
        });
    }
    if let Some(available_kib) = latest.available_kib()
        && available_kib < LINUX_ABORT_AVAILABLE_KIB
    {
        return Some(Abort::HostMemory { available_kib });
    }
    if let Some(full) = latest.pressure.and_then(|pressure| pressure.full)
        && full.avg10 > LINUX_ABORT_FULL_PRESSURE
    {
        return Some(Abort::MemoryPressure {
            full_avg10: full.avg10,
        });
    }
    if let Some(pages_per_second) = sustained_swap_in(recent) {
        return Some(Abort::SwapIn { pages_per_second });
    }
    unreadable(
        recent.iter(),
        [
            (Reading::GpuProcesses, |sample| sample.gpus.is_none()),
            // A sample without the GPUs lacks their free memory too, so
            // queries that fail on alternate samples still leave it unknown.
            // One GPU without it is enough.
            (Reading::GpuMemory, |sample| sample.free_mib().is_none()),
            (Reading::SystemMemory, |sample| {
                sample.available_kib().is_none()
            }),
            (Reading::SwapCounters, |sample| sample.vmstat.is_none()),
        ],
    )
}

/// The lowest swap-in rate of the run of intervals, ending at the newest
/// sample, in which every interval swapped in more than
/// [`SWAP_IN_PAGES_PER_SECOND`], when that run lasts at least
/// [`SWAP_IN_WINDOW`]. A sample without swap counters ends the run.
fn sustained_swap_in(recent: &[LinuxSample]) -> Option<u64> {
    let latest = recent.last()?;
    let mut lowest = u64::MAX;
    for pair in recent.windows(2).rev() {
        let (before, after) = (&pair[0], &pair[1]);
        let (Some(start), Some(end)) = (before.vmstat, after.vmstat) else {
            return None;
        };
        let elapsed = after.at.saturating_sub(before.at);
        if elapsed.is_zero() {
            return None;
        }
        let pages = end.pswpin.saturating_sub(start.pswpin);
        let rate = u64::try_from(u128::from(pages) * 1_000_000 / elapsed.as_micros().max(1))
            .unwrap_or(u64::MAX);
        if rate <= SWAP_IN_PAGES_PER_SECOND {
            return None;
        }
        lowest = lowest.min(rate);
        if latest.at.saturating_sub(before.at) >= SWAP_IN_WINDOW {
            return Some(lowest);
        }
    }
    None
}

/// Judges one Mac step's samples as they arrive and keeps its summary.
pub struct MacWatch {
    contract: MacContract,
    baseline: MacSample,
    recent: Recent<MacSample>,
    peak: StepPeak,
    free_percent: Option<Summary>,
    footprint: Option<Summary>,
    swap_used: Option<Summary>,
    /// The engine's footprint since the request was cancelled.
    cancelled: Option<AfterCancel<1>>,
}

/// One Mac step, as the report keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacSummary {
    pub free_percent: Option<Summary>,
    pub footprint: Option<Summary>,
    pub swap_used: Option<Summary>,
    pub peak: Option<Peak>,
}

impl MacSummary {
    /// Write the step's peak footprint and lowest free level into `step`.
    pub fn record(&self, step: &mut ProbeStep) {
        step.peak_bytes = self.peak.map(|peak| peak.bytes);
        step.min_free_percent = self
            .free_percent
            .and_then(|free| u8::try_from(free.min).ok());
    }
}

impl MacWatch {
    /// Start a step at `baseline`, a sample taken before its request.
    pub fn new(contract: MacContract, baseline: MacSample) -> Self {
        let mut watch = Self {
            contract,
            baseline: baseline.clone(),
            recent: Recent::new(),
            peak: StepPeak::new(),
            free_percent: None,
            footprint: None,
            swap_used: None,
            cancelled: None,
        };
        watch.record(baseline);
        watch
    }

    /// Account for `sample` and say whether the step must stop.
    pub fn observe(&mut self, sample: MacSample) -> Option<Abort> {
        self.record(sample);
        self.current_abort()
    }

    /// Judge the latest sample, including the baseline, without recording it twice.
    pub(super) fn current_abort(&mut self) -> Option<Abort> {
        mac_abort(
            &self.contract,
            &self.baseline,
            self.peak.peak(),
            self.recent.as_slice(),
        )
    }

    fn record(&mut self, sample: MacSample) {
        self.peak.observe(&sample);
        Summary::track(&mut self.free_percent, sample.free_percent.map(u64::from));
        Summary::track(
            &mut self.footprint,
            sample.footprint.map(|footprint| footprint.current_bytes),
        );
        Summary::track(&mut self.swap_used, sample.swap_used_bytes);
        if let Some(cancelled) = &mut self.cancelled {
            cancelled.observe(sample.at, Self::quantities(&sample));
        }
        self.recent.push(sample);
    }

    /// The memory a cancel watches: the engine's current footprint.
    fn quantities(sample: &MacSample) -> [Option<u64>; 1] {
        [sample.footprint.map(|footprint| footprint.current_bytes)]
    }

    pub fn peak(&self) -> Option<Peak> {
        self.peak.peak()
    }

    pub fn summary(&self) -> MacSummary {
        MacSummary {
            free_percent: self.free_percent,
            footprint: self.footprint,
            swap_used: self.swap_used,
            peak: self.peak.peak(),
        }
    }

    /// Note that the step's request was cancelled at `at`, the time of the
    /// sample whose abort cancelled it. Samples from `at` on count,
    /// including those the watch already has.
    pub fn cancelled(&mut self, at: Duration) {
        let mut cancelled = AfterCancel::new(at);
        for sample in self.recent.iter() {
            cancelled.observe(sample.at, Self::quantities(sample));
        }
        self.cancelled = Some(cancelled);
    }

    /// After [`cancelled`](Self::cancelled), whether the probe engine must
    /// be stopped now. From [`ESCALATION_WINDOW`] after the cancel on, it
    /// must when the latest sample has under 12% of memory free or a
    /// footprint over `B`, when either value stayed unreadable for
    /// [`UNREADABLE_SAMPLES`] samples, or once the footprint rose more than
    /// [`ESCALATION_GROWTH_BYTES`] past the most it reached within the
    /// window. The current footprint decides, not the step's peak, which
    /// never falls.
    pub fn must_stop_engine(&self) -> bool {
        let (Some(cancelled), Some(latest)) = (self.cancelled, self.recent.latest()) else {
            return false;
        };
        if !cancelled.window_over(latest.at) {
            return false;
        }
        cancelled.rose
            || latest
                .free_percent
                .is_some_and(|percent| percent < MAC_ABORT_FREE_PERCENT)
            || latest
                .footprint
                .is_some_and(|footprint| footprint.current_bytes > self.contract.budget_bytes)
            || unreadable(
                self.recent.iter(),
                [
                    (Reading::FreeLevel, |sample: &MacSample| {
                        sample.free_percent.is_none()
                    }),
                    (Reading::Footprint, |sample: &MacSample| {
                        sample.engine.is_some() && sample.footprint.is_none()
                    }),
                ],
            )
            .is_some()
    }
}

/// Judges one Linux step's samples as they arrive and keeps its summary.
pub struct LinuxWatch {
    contract: LinuxContract,
    limits_mib: Vec<Option<u64>>,
    recent: Recent<LinuxSample>,
    gpu_free_mib: Option<Summary>,
    min_device_free_mib: Option<u64>,
    usage: ProbeLinuxUsage,
    available_kib: Option<Summary>,
    some_avg10_max: Option<f64>,
    full_avg10_max: Option<f64>,
    first_vmstat: Option<crate::capacity::host::linux::VmStat>,
    last_vmstat: Option<crate::capacity::host::linux::VmStat>,
    worker_rss_file: Option<Summary>,
    worker_read_bytes: Option<u64>,
    /// The probe's GPU memory, the GPU memory in use and the worker's
    /// resident memory since the request was cancelled.
    cancelled: Option<AfterCancel<3>>,
}

/// One Linux step, as the report keeps it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinuxSummary {
    /// The free memory of every GPU of the probe together.
    pub gpu_free_mib: Option<Summary>,
    pub available_kib: Option<Summary>,
    pub some_avg10_max: Option<f64>,
    pub full_avg10_max: Option<f64>,
    /// Pages swapped in and out from the first sample with swap counters to
    /// the last.
    pub swap_in_pages: Option<u64>,
    pub swap_out_pages: Option<u64>,
    pub worker_rss_file: Option<Summary>,
    /// The worker's storage reads at the last sample.
    pub worker_read_bytes: Option<u64>,
}

impl LinuxWatch {
    /// Start a step at `baseline`, a sample taken before its load or
    /// request.
    pub fn new(contract: LinuxContract, baseline: LinuxSample) -> Self {
        let mut watch = Self {
            contract,
            limits_mib: Vec::new(),
            recent: Recent::new(),
            gpu_free_mib: None,
            min_device_free_mib: None,
            usage: ProbeLinuxUsage::default(),
            available_kib: None,
            some_avg10_max: None,
            full_avg10_max: None,
            first_vmstat: None,
            last_vmstat: None,
            worker_rss_file: None,
            worker_read_bytes: None,
            cancelled: None,
        };
        watch.record(baseline);
        watch
    }

    /// Use the launch's limits in CUDA order, including for the baseline.
    pub(super) fn with_limits(mut self, limits_mib: &[Option<u64>]) -> Self {
        if limits_mib.iter().any(Option::is_some) {
            self.limits_mib = limits_mib.to_vec();
        }
        self
    }

    /// Account for `sample` and say whether the step must stop.
    pub fn observe(&mut self, sample: LinuxSample) -> Option<Abort> {
        self.record(sample);
        self.current_abort()
    }

    /// Judge the latest sample, including the baseline, without recording it twice.
    pub(super) fn current_abort(&mut self) -> Option<Abort> {
        linux_abort(&self.contract, self.recent.as_slice()).or_else(|| self.budget_abort())
    }

    /// Free memory protects the system. Only memory attributed to the
    /// probe's process group counts against the user's per-card budget.
    /// Growth is already in that budget, so do not charge it twice.
    fn budget_abort(&self) -> Option<Abort> {
        if self.limits_mib.is_empty() {
            return None;
        }
        let cards = self.recent.latest()?.gpu_samples();
        // Only a full list can be matched to the configured CUDA order.
        if cards.len() == self.limits_mib.len() {
            for (card, limit) in cards.iter().zip(&self.limits_mib) {
                let Some(limit_mib) = *limit else { continue };
                // Even when a process has no reading, the known subtotal
                // can already prove that this card exceeded its limit.
                let used_mib = card
                    .owned
                    .iter()
                    .filter_map(|p| p.used_mib)
                    .fold(0_u64, u64::saturating_add);
                if used_mib > limit_mib {
                    return Some(Abort::GpuLimit {
                        used_mib,
                        limit_mib,
                        gpu: card.label.clone(),
                    });
                }
            }
        }
        let missing = self
            .recent
            .iter()
            .rev()
            .take(UNREADABLE_SAMPLES)
            .filter(|sample| {
                let cards = sample.gpu_samples();
                cards.len() != self.limits_mib.len()
                    || cards
                        .iter()
                        .zip(&self.limits_mib)
                        .any(|(card, limit)| limit.is_some() && card.owned_mib().is_none())
            })
            .count();
        (missing == UNREADABLE_SAMPLES).then_some(Abort::Unreadable(Reading::GpuUsage))
    }

    /// Lowest observed free memory on any single GPU across the step.
    /// Other devices cannot provide the reserve for that GPU.
    pub(crate) fn min_device_free_mib(&self) -> Option<u64> {
        self.min_device_free_mib
    }

    fn record(&mut self, sample: LinuxSample) {
        self.record_usage(&sample);
        self.min_device_free_mib = sample
            .gpu_samples()
            .iter()
            .filter_map(|gpu| gpu.free_mib)
            .chain(self.min_device_free_mib)
            .min();
        Summary::track(&mut self.gpu_free_mib, sample.free_mib());
        Summary::track(&mut self.available_kib, sample.available_kib());
        if let Some(pressure) = sample.pressure {
            let max = |known: Option<f64>, value: f64| Some(known.map_or(value, |k| k.max(value)));
            self.some_avg10_max = max(self.some_avg10_max, pressure.some.avg10);
            if let Some(full) = pressure.full {
                self.full_avg10_max = max(self.full_avg10_max, full.avg10);
            }
        }
        if let Some(worker) = sample.worker {
            Summary::track(&mut self.worker_rss_file, worker.rss_file_bytes);
            self.worker_read_bytes = worker.read_bytes.or(self.worker_read_bytes);
        }
        if let Some(mut cancelled) = self.cancelled {
            cancelled.observe(sample.at, self.quantities(&sample));
            self.cancelled = Some(cancelled);
        }
        self.recent.push(sample);
    }

    fn record_usage(&mut self, sample: &LinuxSample) {
        // Include the post-load counters even if that sample lost its GPU
        // readings. One observation alone establishes no swap interval.
        if let Some(vmstat) = sample.vmstat {
            if self.first_vmstat.is_some() {
                self.last_vmstat = Some(vmstat);
            } else {
                self.first_vmstat = Some(vmstat);
            }
        }
        let usage = &mut self.usage;
        usage.samples = usage.samples.saturating_add(1);
        usage.worker_rss_anon_peak_bytes = usage
            .worker_rss_anon_peak_bytes
            .max(sample.worker.and_then(|worker| worker.rss_anon_bytes));
        let cards = sample.gpu_samples();
        if cards.is_empty() {
            return;
        }
        if usage.devices.is_empty() {
            usage
                .devices
                .resize_with(cards.len(), ProbeGpuUsage::default);
        }
        // The sampler supplies a fixed, UUID-matched list in CUDA order.
        // A partial list cannot be assigned to those positions reliably.
        if cards.len() != usage.devices.len() {
            return;
        }
        for (device, card) in usage.devices.iter_mut().zip(cards) {
            device.min_free_mib = device.min_free_mib.into_iter().chain(card.free_mib).min();
            let owned = card.owned_mib();
            if usage.samples == 1 {
                device.initial_owned_mib = owned;
            }
            device.peak_owned_mib = device.peak_owned_mib.max(owned);
            device.peak_temperature_c = device.peak_temperature_c.max(card.temperature_c);
        }
    }

    pub(super) fn into_usage(mut self) -> ProbeLinuxUsage {
        let summary = self.summary();
        self.usage.swap_in_pages = summary.swap_in_pages;
        self.usage.swap_out_pages = summary.swap_out_pages;
        self.usage
    }

    /// The memory a cancel watches: GPU memory the probe's processes hold,
    /// GPU memory in use, counted down from the step's first free reading so
    /// a GPU that attributes no memory to processes still shows growth, and
    /// the worker's resident memory, which rises while a load reads its
    /// weights. The GPU quantities add up every GPU of the probe.
    fn quantities(&self, sample: &LinuxSample) -> [Option<u64>; 3] {
        let first_free = self.gpu_free_mib.map(|free| free.start);
        [
            sample.owned_mib().map(|mib| mib.saturating_mul(MIB)),
            sample
                .free_mib()
                .zip(first_free)
                .map(|(free, first)| first.saturating_sub(free).saturating_mul(MIB)),
            sample.worker.and_then(|worker| worker.resident_bytes()),
        ]
    }

    pub fn summary(&self) -> LinuxSummary {
        let delta = |counter: fn(&crate::capacity::host::linux::VmStat) -> u64| {
            counter(&self.last_vmstat?).checked_sub(counter(&self.first_vmstat?))
        };
        LinuxSummary {
            gpu_free_mib: self.gpu_free_mib,
            available_kib: self.available_kib,
            some_avg10_max: self.some_avg10_max,
            full_avg10_max: self.full_avg10_max,
            swap_in_pages: delta(|vmstat| vmstat.pswpin),
            swap_out_pages: delta(|vmstat| vmstat.pswpout),
            worker_rss_file: self.worker_rss_file,
            worker_read_bytes: self.worker_read_bytes,
        }
    }

    /// Note that the step's request or load was cancelled at `at`, the time
    /// of the sample whose abort cancelled it. Samples from `at` on count,
    /// including those the watch already has.
    pub fn cancelled(&mut self, at: Duration) {
        let mut cancelled = AfterCancel::new(at);
        for sample in self.recent.iter() {
            cancelled.observe(sample.at, self.quantities(sample));
        }
        self.cancelled = Some(cancelled);
    }

    /// After [`cancelled`](Self::cancelled), whether the probe router's
    /// process group must be stopped now. From [`ESCALATION_WINDOW`] after
    /// the cancel on, it must when the latest sample has a GPU's
    /// `memory.free` under the reserve or `MemAvailable` under 8 GiB, when
    /// Quip still exceeds a GPU limit, when either reading stayed
    /// unreadable for [`UNREADABLE_SAMPLES`] samples, or once the probe's
    /// GPU memory, the GPU memory in use or the worker's resident memory
    /// rose more than [`ESCALATION_GROWTH_BYTES`] past the most it reached
    /// within the window. The limits need no worker, so they hold before
    /// the sampler knows one. Memory pressure and swap-in are averages and
    /// rates that stay high for a while after the cause stops, so they
    /// never stop the engine on their own.
    pub fn must_stop_engine(&self) -> bool {
        let (Some(cancelled), Some(latest)) = (self.cancelled, self.recent.latest()) else {
            return false;
        };
        if !cancelled.window_over(latest.at) {
            return false;
        }
        cancelled.rose
            || self.budget_abort().is_some()
            || latest
                .gpu_samples()
                .iter()
                .filter_map(|gpu| gpu.free_mib)
                .any(|free| free < self.contract.reserve_mib)
            || latest
                .available_kib()
                .is_some_and(|available| available < LINUX_ABORT_AVAILABLE_KIB)
            || unreadable(
                self.recent.iter(),
                [
                    (Reading::GpuMemory, |sample: &LinuxSample| {
                        sample.free_mib().is_none()
                    }),
                    (Reading::SystemMemory, |sample: &LinuxSample| {
                        sample.available_kib().is_none()
                    }),
                ],
            )
            .is_some()
    }
}

#[cfg(test)]
mod tests;
