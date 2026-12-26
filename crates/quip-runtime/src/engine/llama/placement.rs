//! Placement verification after every model load with full GPU offload.
//!
//! The preset asks llama.cpp for every layer on the GPU with its fit logic
//! off, so a model that does not fit fails to load instead of moving tensors
//! to the CPU. Each load is still checked, from three signals that carry no
//! payload data:
//!
//! 1. The per-device memory report the worker sends the router when it is
//!    ready, forwarded in the router's `status_change` event on `/models/sse`.
//!    Full offload holds at least 99% of the weight bytes the pinned backend
//!    allocates on the GPU on `CUDA0` and at most the host-side file bytes
//!    plus 5% on `Host`. The projector is not in this report.
//! 2. The worker's file-backed RSS right after load. Full offload keeps
//!    0.2-0.8 GiB of the mmapped model file resident; a load with tensors on
//!    the CPU kept 15.7 GiB. The limit is 25% of the GPU bytes.
//! 3. The worker's VRAM, once an earlier full load of the same preset and
//!    context recorded it. A load within the larger of 0.5% and 128 MiB of
//!    that record is full; one below the band is spilled. Full loads of one
//!    preset and context measured 22,908-22,966 MiB, and a spilled load held
//!    23,090 MiB against the 23,265 MiB a full one needed, so the band sits
//!    between the two. A worker above the band holds more than any spill
//!    leaves, so the signal abstains. It also
//!    abstains when the memory report and the file-backed RSS both say full:
//!    they observe the weights directly, so a worker below the record then
//!    means the record is stale, and the full load replaces it.
//!
//! The thresholds hold only for the llama.cpp revision they were measured on,
//! `b13085` (`aa16847d7`); a test fails when the backend pin changes. The
//! capacity profile's preset digest includes the rules through
//! [`rules_identity`], so changing one makes Linux capacity receipts stale.
//!
//! A load is full when every available signal says so and at least two are
//! available, or when only the RSS signal is available and says so. Any spill
//! signal makes it spilled; everything else is unknown.
//!
//! A launch split across several GPUs reads one `CUDA<k>` row per GPU. Its
//! report is full when the GPUs together hold at least 99% of the weight
//! bytes and each holds at least 99% of its own share: the blocks the split
//! gives it, and the output layer on the last GPU. With pipeline
//! parallelism expected, the `Host` row's compute bytes can also show
//! whether llama.cpp kept it, since they hold the graph inputs once per
//! pipeline copy, four with it and one without: when the bytes above one
//! copy's fixed part are below [`PIPELINE_DETECT_RATIO`] copies of
//! [`PIPELINE_COPY_BYTES_PER_TOKEN`], the load reads as
//! [`Verdict::FellBack`]. Quip splits with pipeline parallelism off
//! ([`PIPELINE_MODE`](crate::capacity::plan::split::PIPELINE_MODE)), so a
//! launch expects none and never runs that check. The worker VRAM signal
//! holds each GPU to the last full load's record for that GPU, and a spill
//! names the GPU. These rules have their own identity,
//! [`rules_identity_multi`], so a one-GPU receipt keeps its digest.

#[cfg(test)]
mod tests;

use super::{CONTROL_TIMEOUT, Router};
use crate::capacity::{grouped, host::linux::ProcessMemory, plan::split::HOST_INPUT_FIXED_BYTES};
use quip_models::catalog::LinuxFileBytes;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{sleep, timeout},
};

/// Wait this long after the router reports a model loaded for its memory
/// report to arrive on the event stream.
const REPORT_GRACE: Duration = Duration::from_secs(2);
const MAX_EVENT_BYTES: usize = 1024 * 1024;
const RECONNECT_MIN: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
const MIB: u64 = 1024 * 1024;
/// The version of how the verdict combines its signals. Bump it with any
/// change to [`classify`] or to the signal sources that the thresholds below
/// do not show, so receipts measured under the old rules become stale.
const RULES_VERSION: u32 = 1;
/// The router's `CUDA0` model bytes must reach this share of the GPU bytes.
const MINIMUM_GPU_PERCENT: u128 = 99;
/// The router's `Host` model bytes must stay within this share of the
/// host-side file bytes.
const MAXIMUM_HOST_PERCENT: u128 = 105;
/// The worker's file-backed RSS must stay below the GPU bytes divided by this.
const FILE_RESIDENT_DIVISOR: u64 = 4;
/// The worker VRAM band: the larger of the expected size divided by this
/// (0.5%) and the minimum below.
const VRAM_TOLERANCE_DIVISOR: u64 = 200;
const VRAM_TOLERANCE_MINIMUM_MIB: u64 = 128;
/// The version of the rules for a launch split across several GPUs.
const MULTI_RULES_VERSION: u32 = 1;
/// When a split's `Host` compute bytes, less one copy's fixed part
/// ([`HOST_INPUT_FIXED_BYTES`]), are below this many pipeline copies of the
/// graph inputs, [`PIPELINE_COPY_BYTES_PER_TOKEN`] per context token each,
/// llama.cpp dropped pipeline parallelism: the line lies midway between the
/// one copy it keeps without it and the four with it. Counted this way,
/// the loads of the two-GPU qualification of 2026-12-12 that kept one copy
/// read 1.00 copies and those that kept four 4.11 to 4.36, from 831,488
/// down to 262,144 tokens, above four by the further copies' fixed bytes.
/// Taking the fixed part off keeps a load that fell back below the line at
/// any context; counted with it, a small context's fixed bytes lifted one
/// copy above it.
pub(super) const PIPELINE_DETECT_RATIO: f64 = 2.5;
/// The `Host` compute bytes per context token of one copy of a split's
/// graph inputs, which the pipeline check counts copies in; with `None` no
/// load reads as [`Verdict::FellBack`].
///
/// The design took one copy to be the F16 KQ mask, 1,024 bytes per context
/// token, but one copy is 271 bytes: the one-GPU loads of the RTX 4090
/// qualification and the two-GPU loads without pipeline parallelism of
/// 2026-12-12 report 21,105,984 bytes plus 271 per context token, and the
/// two-GPU loads with it 46,675,200 bytes plus 1,084, four copies. The
/// copies do show in the row, so the check counts them in this size.
pub(super) const PIPELINE_COPY_BYTES_PER_TOKEN: Option<u64> =
    Some(crate::capacity::plan::split::HOST_COPY_BYTES_PER_TOKEN);

/// The llama.cpp source revision (`b13085`) these placement rules were
/// measured on. The MTP exclusion, the tolerances and the file-backed RSS
/// signal all depend on how that backend allocates and maps weights, so a new
/// backend pin must recheck them on hardware before this constant follows it.
#[cfg(test)]
const RULES_BACKEND_REVISION: &str = "aa16847d7c49c1094d076dc8e1cdd2413b485a98";

/// The rules a full-offload verdict rests on: the signals, their thresholds
/// and how they combine. The capacity profile's preset digest includes them,
/// so a receipt whose loads were judged full under other rules is stale.
pub(super) fn rules_identity() -> String {
    format!(
        "placement-rules-v{RULES_VERSION} memory_report:cuda0>={MINIMUM_GPU_PERCENT}%,\
         host<={MAXIMUM_HOST_PERCENT}% rss_file:<gpu/{FILE_RESIDENT_DIVISOR} \
         worker_vram:max(expected/{VRAM_TOLERANCE_DIVISOR},{VRAM_TOLERANCE_MINIMUM_MIB}MiB) \
         full:all-agree-and-two-or-rss-only"
    )
}

/// [`rules_identity`] for a launch split across several GPUs, which the
/// capacity profile's preset digest of such a launch includes instead.
pub(super) fn rules_identity_multi() -> String {
    multi_rules_identity(
        crate::capacity::plan::split::PIPELINE_MODE,
        PIPELINE_COPY_BYTES_PER_TOKEN,
    )
}

/// [`rules_identity_multi`] for a split with pipeline parallelism `mode`,
/// whose check counts copies of `copy_bytes_per_token` when it is on. Off,
/// llama.cpp has no parallelism to drop and nothing is checked, so the
/// check's constants do not enter the digest.
fn multi_rules_identity(
    mode: crate::capacity::plan::split::PipelineMode,
    copy_bytes_per_token: Option<u64>,
) -> String {
    use crate::capacity::plan::split::PipelineMode;
    let pipeline = match (mode, copy_bytes_per_token) {
        (PipelineMode::Off, _) => "off".to_owned(),
        (PipelineMode::On, None) => "unchecked".to_owned(),
        (PipelineMode::On, Some(copy)) => {
            format!("host_compute-{HOST_INPUT_FIXED_BYTES}B>={PIPELINE_DETECT_RATIO}x{copy}B/token")
        }
    };
    format!(
        "quip-placement-multi-v{MULTI_RULES_VERSION} memory_report:sum>={MINIMUM_GPU_PERCENT}%,\
         each>={MINIMUM_GPU_PERCENT}%-of-share,host<={MAXIMUM_HOST_PERCENT}% \
         rss_file:<gpu/{FILE_RESIDENT_DIVISOR} \
         worker_vram:max(expected/{VRAM_TOLERANCE_DIVISOR},{VRAM_TOLERANCE_MINIMUM_MIB}MiB) \
         pipeline:{pipeline} full:all-agree-and-two-or-rss-only"
    )
}

/// Where full offload puts the weights file's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WeightPlacement {
    /// Tensor bytes of the weights file that full offload allocates on the
    /// GPU.
    pub gpu_bytes: u64,
    /// File bytes that stay in host memory, an upper bound on host tensors.
    pub host_bytes: u64,
    /// Tensor bytes of the projector, which full offload also puts on the
    /// GPU. The router's memory report leaves them out.
    pub projector_bytes: u64,
}

impl WeightPlacement {
    /// Full offload of a pinned weights file by llama.cpp `b13085` with
    /// `spec-type = none`. That backend allocates no multi-token prediction
    /// tensors without speculative decoding: on the RTX 4090 it reported 17,157,376,512 `CUDA0` bytes for
    /// the Q3_K_M weights, 30,720 bytes of buffer padding above their
    /// 17,157,345,792 tensor bytes outside the MTP block.
    pub fn full_offload(bytes: LinuxFileBytes, projector: LinuxFileBytes) -> Self {
        Self {
            gpu_bytes: bytes.gpu_resident_without_mtp(),
            host_bytes: bytes.host_resident(),
            projector_bytes: projector.gpu_resident,
        }
    }

    /// The weights and projector on the GPU, in whole MiB.
    pub fn gpu_mib(self) -> u64 {
        (self.gpu_bytes + self.projector_bytes).div_ceil(MIB)
    }

    // GPU buffers only pad tensors up, and both Q3_K_M variants have the same
    // tensor table, so the measured load sits 30,720 bytes above `gpu_bytes`.
    // The 1% tolerance (163 MiB for Q3_K_M) is about half the smallest
    // layer-sized spill: the expert tensors of one layer take 330-528 MiB.
    // With fit off llama.cpp moves no tensor to the CPU at all, so this
    // signal is a backstop.
    fn minimum_gpu(self) -> u64 {
        (u128::from(self.gpu_bytes) * MINIMUM_GPU_PERCENT / 100) as u64
    }

    fn maximum_host(self) -> u64 {
        (u128::from(self.host_bytes) * MAXIMUM_HOST_PERCENT / 100) as u64
    }

    fn maximum_file_resident(self) -> u64 {
        self.gpu_bytes / FILE_RESIDENT_DIVISOR
    }
}

/// The bytes of one row of the router's memory report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ReportedBytes {
    pub model: u64,
    /// `None` when the row carries no such field.
    pub context: Option<u64>,
    pub compute: Option<u64>,
}

/// Qwen4 on b13085, per attention block. F32 rotations cover K, V
/// and the indexer K. Only the 256-wide indexer needs padding to a
/// 512-wide final CUDA row. Eight q8_0 blocks of 34 bytes occupy 384
/// bytes after the allocator's 128-byte alignment.
pub(super) const Q8_BLOCK_TOKEN: u64 = 2_560 / 64 * 34;
pub(super) const Q8_BLOCK_FIXED: u64 =
    4 * (256 * 256 + 64 * 64 + 256 * 256) + (8 * 34_u64).next_multiple_of(128);

/// The router's memory report holds the GPU rows in CUDA order and the host row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct MemoryReport {
    /// Includes any rows skipped by the ordinary one-GPU parser.
    reported_rows: usize,
    pub devices: Vec<ReportedBytes>,
    pub host: ReportedBytes,
}

impl MemoryReport {
    /// Check every CUDA row separately, including the single-card case.
    /// A matching aggregate can hide a different split or host offload.
    pub(super) fn matches_pool(&self, expected: impl AsRef<[u64]>) -> bool {
        let expected = expected.as_ref();
        (1..=crate::capacity::host::choice::MAX_CHOSEN_GPUS).contains(&expected.len())
            && self.reported_rows == expected.len() + 1
            && self.host.context == Some(0)
            && self.devices.len() == expected.len()
            && self
                .devices
                .iter()
                .zip(expected)
                .all(|(row, &bytes)| row.context == Some(bytes))
    }

    /// The weight bytes on every GPU together.
    pub fn gpu_model(&self) -> u64 {
        self.devices
            .iter()
            .fold(0, |total, device| total.saturating_add(device.model))
    }

    pub fn host_model(&self) -> u64 {
        self.host.model
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Full,
    /// Every layer is on the GPUs of a split, but llama.cpp dropped the
    /// pipeline parallelism the preset expects, because its compute buffers
    /// did not fit with it: the `Host` row holds about one copy of the
    /// graph inputs instead of four.
    FellBack,
    Spilled(Evidence),
    Unknown(Evidence),
}

impl Verdict {
    /// Every layer is on the GPUs, with or without pipeline parallelism.
    pub fn is_full(&self) -> bool {
        matches!(self, Self::Full | Self::FellBack)
    }
}

/// The worker's VRAM after a load and the last full load's, in MiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkerVram {
    pub used_mib: u64,
    pub expected_mib: u64,
}

impl WorkerVram {
    /// The larger of 0.5% of the expected size and 128 MiB. On the RTX 4090
    /// at 184,320 tokens, full loads held 22,908 to 22,966 MiB, a 58 MiB
    /// spread that includes the creep after new request shapes, and the
    /// measured spill sat 175 MiB below a full load.
    fn tolerance_mib(self) -> u64 {
        (self.expected_mib / VRAM_TOLERANCE_DIVISOR).max(VRAM_TOLERANCE_MINIMUM_MIB)
    }

    fn minimum_mib(self) -> u64 {
        self.expected_mib.saturating_sub(self.tolerance_mib())
    }

    fn maximum_mib(self) -> u64 {
        self.expected_mib.saturating_add(self.tolerance_mib())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Evidence {
    GpuShort {
        reported: u64,
        minimum: u64,
        /// The weights are split across several GPUs, whose rows the
        /// report sums.
        split: bool,
    },
    /// One GPU of a split holds less than its share of the weights.
    DeviceShort {
        /// Such as `GPU 1 (GPU-f3a81c52…)`.
        label: String,
        reported: u64,
        share: u64,
    },
    HostOver {
        reported: u64,
        maximum: u64,
    },
    FileResident {
        resident: u64,
        maximum: u64,
    },
    /// In MiB, as the driver reports it.
    VramShort {
        used: u64,
        expected: u64,
        minimum: u64,
    },
    /// The worker holds less of one GPU of a split than the last full load
    /// did there, in MiB.
    DeviceVramShort {
        /// Such as `GPU 1 (GPU-f3a81c52…)`.
        label: String,
        used: u64,
        expected: u64,
        minimum: u64,
    },
    NoSignals,
    WorkerUnreadable,
}

impl fmt::Display for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mib = |bytes: u64| grouped(bytes / MIB);
        match *self {
            Self::DeviceShort {
                ref label,
                reported,
                share,
            } => write!(
                f,
                "{label} holds {} of its {} MiB share",
                mib(reported),
                grouped(share.div_ceil(MIB))
            ),
            Self::GpuShort {
                reported,
                minimum,
                split,
            } => write!(
                f,
                "the router reports {} MiB of weights on the {}; full offload puts at least {} MiB \
                 there",
                mib(reported),
                if split { "GPUs" } else { "GPU" },
                mib(minimum)
            ),
            Self::HostOver { reported, maximum } => write!(
                f,
                "the router reports {} MiB of weights in host memory; full offload keeps at most {} MiB there",
                mib(reported),
                mib(maximum)
            ),
            Self::FileResident { resident, maximum } => write!(
                f,
                "the worker holds {} MiB of the model file in memory; full offload stays under {} MiB",
                mib(resident),
                mib(maximum)
            ),
            Self::VramShort {
                used,
                expected,
                minimum,
            } => write!(
                f,
                "the worker holds {} MiB of GPU memory; the last full load of this context held {} \
                 MiB, and a full load holds at least {} MiB",
                grouped(used),
                grouped(expected),
                grouped(minimum)
            ),
            Self::DeviceVramShort {
                ref label,
                used,
                expected,
                minimum,
            } => write!(
                f,
                "the worker holds {} MiB of {label}; the last full load of this context held {} \
                 MiB there, and a full load holds at least {} MiB",
                grouped(used),
                grouped(expected),
                grouped(minimum)
            ),
            Self::NoSignals => f.write_str(
                "the router sent no memory report and the worker's memory could not be read",
            ),
            Self::WorkerUnreadable => f.write_str("the worker's memory could not be read"),
        }
    }
}

/// What a full load puts where, which a load is checked against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Expectation {
    pub weights: WeightPlacement,
    /// For a launch split across several GPUs, what each one holds.
    pub split: Option<SplitExpectation>,
}

/// What each GPU of a split holds after a full load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SplitExpectation {
    /// Each GPU of the launch, CUDA0 first.
    pub gpus: Vec<GpuShare>,
    /// The load's context, when llama.cpp should run it with pipeline
    /// parallelism: a full-offload split under
    /// [`PipelineMode::On`](crate::capacity::plan::split::PipelineMode::On).
    pub pipeline_context: Option<u64>,
    /// One pipeline copy's `Host` compute bytes per context token, which
    /// the check counts copies in: [`PIPELINE_COPY_BYTES_PER_TOKEN`] for a
    /// launch. Without it no load reads as [`Verdict::FellBack`].
    pub copy_bytes_per_token: Option<u64>,
}

/// One GPU of a split.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GpuShare {
    /// Such as `GPU 1 (GPU-f3a81c52…)`.
    pub label: String,
    /// The weight bytes a full load puts on it: its blocks, and the output
    /// layer on the last GPU. `None` under partial offload, where
    /// llama.cpp's fit decides each GPU's share.
    pub model_bytes: Option<u64>,
}

impl Expectation {
    /// A launch on one GPU.
    pub fn one(weights: WeightPlacement) -> Self {
        Self {
            weights,
            split: None,
        }
    }

    /// The GPU, or for a split the GPUs, as a message names where the
    /// weights belong.
    pub fn gpu_noun(&self) -> &'static str {
        if self.split.is_some() { "GPUs" } else { "GPU" }
    }

    /// The GPUs of the launch, whose rows its memory report carries.
    pub fn gpus(&self) -> usize {
        self.split
            .as_ref()
            .map_or(1, |split| split.gpus.len().max(1))
    }

    /// Whether `report` says full: every GPU holds its share, the GPUs
    /// together hold the weights, and the host holds no more than the
    /// host-side file bytes.
    fn report(&self, report: &MemoryReport) -> Result<(), Evidence> {
        for (share, device) in self
            .split
            .iter()
            .flat_map(|split| &split.gpus)
            .zip(&report.devices)
        {
            let Some(bytes) = share.model_bytes else {
                continue;
            };
            if device.model < (u128::from(bytes) * MINIMUM_GPU_PERCENT / 100) as u64 {
                return Err(Evidence::DeviceShort {
                    label: share.label.clone(),
                    reported: device.model,
                    share: bytes,
                });
            }
        }
        let weights = self.weights;
        if report.gpu_model() < weights.minimum_gpu() {
            Err(Evidence::GpuShort {
                reported: report.gpu_model(),
                minimum: weights.minimum_gpu(),
                split: self.split.is_some(),
            })
        } else if report.host_model() > weights.maximum_host() {
            Err(Evidence::HostOver {
                reported: report.host_model(),
                maximum: weights.maximum_host(),
            })
        } else {
            Ok(())
        }
    }
}

/// Classify one load on one GPU from the router's memory report, the
/// worker's file-backed RSS in bytes and the worker's VRAM against the last
/// full load.
#[cfg(test)]
pub(super) fn classify(
    expected: WeightPlacement,
    report: Option<MemoryReport>,
    rss_file: Option<u64>,
    vram: Option<WorkerVram>,
) -> Verdict {
    check(
        &Expectation::one(expected),
        report.as_ref(),
        rss_file,
        vram.as_slice(),
    )
}

/// Classify one load against `expected` from the router's memory report,
/// the worker's file-backed RSS in bytes and the worker's VRAM on each GPU
/// against the last full load's there, in CUDA order and empty without one.
/// A full load of a split that pipeline parallelism was expected for, and
/// whose report shows llama.cpp dropped it, is [`Verdict::FellBack`].
pub(super) fn check(
    expected: &Expectation,
    report: Option<&MemoryReport>,
    rss_file: Option<u64>,
    vram: &[WorkerVram],
) -> Verdict {
    let weights = expected.weights;
    let reported = report.map(|report| expected.report(report));
    let resident = rss_file.map(|resident| {
        if resident < weights.maximum_file_resident() {
            Ok(())
        } else {
            Err(Evidence::FileResident {
                resident,
                maximum: weights.maximum_file_resident(),
            })
        }
    });
    // Two direct signals that agree on a full load outrank the record.
    let direct_full = matches!((&reported, &resident), (Some(Ok(())), Some(Ok(()))));
    // Each GPU is held to its own record's band: one below it is a spill,
    // and one above it makes the signal abstain.
    let short = vram
        .iter()
        .enumerate()
        .find(|(_, vram)| vram.used_mib < vram.minimum_mib());
    let held = match short {
        _ if direct_full || vram.is_empty() => None,
        Some((index, vram)) => {
            let (used, minimum) = (vram.used_mib, vram.minimum_mib());
            let split = expected.split.as_ref();
            Some(Err(match split.and_then(|split| split.gpus.get(index)) {
                Some(gpu) => Evidence::DeviceVramShort {
                    label: gpu.label.clone(),
                    used,
                    expected: vram.expected_mib,
                    minimum,
                },
                None => Evidence::VramShort {
                    used,
                    expected: vram.expected_mib,
                    minimum,
                },
            }))
        }
        None => vram
            .iter()
            .all(|vram| vram.used_mib <= vram.maximum_mib())
            .then_some(Ok(())),
    };
    let signals = [reported, resident.clone(), held];
    if let Some(evidence) = signals
        .iter()
        .flatten()
        .find_map(|signal| signal.clone().err())
    {
        return Verdict::Spilled(evidence);
    }
    let verdict = match signals.iter().flatten().count() {
        2.. => Verdict::Full,
        // An older router without the memory report, and no earlier full load.
        1 if resident.is_some() => Verdict::Full,
        _ if signals[0].is_some() && resident.is_none() => {
            Verdict::Unknown(Evidence::WorkerUnreadable)
        }
        _ => Verdict::Unknown(Evidence::NoSignals),
    };
    let pipeline = expected
        .split
        .as_ref()
        .and_then(|split| split.pipeline_context.zip(split.copy_bytes_per_token));
    match (verdict, pipeline.zip(report)) {
        (Verdict::Full, Some(((context, copy), report)))
            if pipeline_fell_back(report, context, copy) == Some(true) =>
        {
            Verdict::FellBack
        }
        (verdict, _) => verdict,
    }
}

/// Whether llama.cpp dropped pipeline parallelism for a split load at
/// `context` tokens, from the `Host` row's compute bytes, which hold one
/// copy of the graph inputs, `copy_bytes_per_token` per context token, per
/// pipeline copy, above one copy's fixed bytes. `None` when the row carries
/// no compute bytes.
pub(super) fn pipeline_fell_back(
    report: &MemoryReport,
    context: u64,
    copy_bytes_per_token: u64,
) -> Option<bool> {
    let above_fixed = report.host.compute?.saturating_sub(HOST_INPUT_FIXED_BYTES);
    Some(
        (above_fixed as f64)
            < PIPELINE_DETECT_RATIO * (copy_bytes_per_token as f64) * context as f64,
    )
}

/// Whether the memory report and the file-backed RSS each say full, for the
/// signals that are available.
pub(super) fn votes(
    expected: &Expectation,
    report: Option<&MemoryReport>,
    rss_file: Option<u64>,
) -> (Option<bool>, Option<bool>) {
    (
        report.map(|report| expected.report(report).is_ok()),
        rss_file.map(|resident| resident < expected.weights.maximum_file_resident()),
    )
}

/// A worker process, identified by PID and start time so that a reused PID
/// is never taken for an already verified worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Worker {
    pub pid: u32,
    pub(super) start: u64,
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(in crate::engine) struct WorkerExit(std::os::fd::OwnedFd);

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
impl WorkerExit {
    pub(in crate::engine) async fn wait(&self) {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        // No blocking waits or detached tasks. An error or hangup
        // fences the experiment just like a readable exit descriptor.
        let mut fds = [PollFd::new(&self.0, PollFlags::IN)];
        while matches!(poll(&mut fds, Some(&Timespec::default())), Ok(0)) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Worker {
    // A new start time proves that the old worker has gone. Missing or
    // unreadable metadata on its own cannot confirm exit.
    pub(super) fn replaced(self, proc_root: &Path) -> bool {
        find_start(proc_root, self.pid).is_some_and(|start| start != self.start)
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn exit_signal(self) -> io::Result<WorkerExit> {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        let pid = i32::try_from(self.pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("Invalid calibration worker."))?;
        let fd = pidfd_open(pid, PidfdFlags::empty())?;
        // Opening first closes the PID reuse race. Readiness includes
        // workers that have exited but are still waiting to be reaped.
        if find_start(Path::new("/proc"), self.pid) != Some(self.start) {
            return Err(io::Error::other("The calibration worker changed."));
        }
        Ok(WorkerExit(fd))
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn observed_child(pid: u32) -> Self {
        Self {
            pid,
            start: find_start(Path::new("/proc"), pid).unwrap(),
        }
    }
}

/// The router's only child process, from `/proc/<pid>/stat`. The production
/// router starts no measure or download children, so any other count leaves
/// the worker unknown.
fn find_worker(
    proc_root: &Path,
    router: u32,
    scan: Option<super::slots::Discovery>,
) -> Option<Worker> {
    let mut ambiguous = false;
    let mut found = None;
    for entry in fs::read_dir(proc_root).ok()? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // A process can exit while the directory is read.
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((parent, start)) = parent_and_start(&stat) else {
            continue;
        };
        if parent == router {
            let child = Worker { pid, start };
            // Refuse an ambiguous placement but account for every child
            // we actually observed, even if the caller stopped waiting.
            if let Some(scan) = &scan {
                scan.remember(child);
            }
            ambiguous |= found.replace(child).is_some();
        }
    }
    if ambiguous { None } else { found }
}

fn parent_and_start(stat: &str) -> Option<(u32, u64)> {
    // The command name may contain spaces and parentheses; fields follow the
    // last closing parenthesis, starting with field 3 (state).
    let fields: Vec<_> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    Some((fields.get(1)?.parse().ok()?, fields.get(19)?.parse().ok()?))
}

fn rss_file_bytes(proc_root: &Path, pid: u32) -> Option<u64> {
    let status = fs::read_to_string(proc_root.join(pid.to_string()).join("status")).ok()?;
    ProcessMemory::parse(&status).rss_file_bytes
}

/// The memory report and worker readings for loads through one router.
pub(super) struct PlacementCheck {
    cache: super::KvCache,
    expected: Expectation,
    reports: Arc<MemoryReports>,
    proc_root: PathBuf,
    grace: Duration,
}

impl PlacementCheck {
    /// Check loads on one GPU.
    #[cfg(test)]
    pub fn new(expected: WeightPlacement, reports: Arc<MemoryReports>) -> Self {
        Self::expecting(Expectation::one(expected), reports)
    }

    /// Check loads against `expected`. `reports` must read the rows of as
    /// many GPUs, from [`MemoryReports::for_gpus`].
    pub fn expecting(expected: Expectation, reports: Arc<MemoryReports>) -> Self {
        debug_assert_eq!(reports.gpus, expected.gpus(), "a report row per GPU");
        Self {
            expected,
            reports,
            proc_root: PathBuf::from("/proc"),
            cache: super::KvCache::F16,
            grace: REPORT_GRACE,
        }
    }

    pub fn with_cache(mut self, cache: super::KvCache) -> Self {
        self.cache = cache;
        self
    }

    /// Check the one-card cache placement on every fresh worker before
    /// requesting warmup, recording a successful trial or serving a chat.
    /// The pinned Qwen4 worker's context includes the recurrent state.
    pub fn cache_matches(&self, report: Option<&MemoryReport>) -> bool {
        if self.cache == super::KvCache::F16 {
            return true;
        }
        let Some(report) = report else {
            return false;
        };
        const RECURRENT: u64 = 66_158_592;
        let expected =
            RECURRENT + 10 * (Q8_BLOCK_TOKEN * quip_types::FULL_CONTEXT_TOKENS + Q8_BLOCK_FIXED);
        self.expected.gpus() == 1
            && report.reported_rows == 2 // CUDA0 and Host only
            && report.devices.len() == 1
            && report.devices[0].context == Some(expected)
            && report.host.context == Some(0)
    }

    #[cfg(test)]
    pub fn with_proc_root(mut self, root: PathBuf, grace: Duration) -> Self {
        self.proc_root = root;
        self.grace = grace;
        self
    }

    pub fn expected(&self) -> WeightPlacement {
        self.expected.weights
    }

    pub fn expectation(&self) -> &Expectation {
        &self.expected
    }

    /// [`check`] against this check's expectation.
    pub fn classify(
        &self,
        report: Option<&MemoryReport>,
        rss_file: Option<u64>,
        vram: &[WorkerVram],
    ) -> Verdict {
        check(&self.expected, report, rss_file, vram)
    }

    pub async fn worker(&self, router: u32) -> Option<Worker> {
        self.discover(router, None).await
    }

    pub(super) fn process_files(&self) -> crate::capacity::host::LinuxRoot {
        crate::capacity::host::LinuxRoot::with_proc(self.proc_root.clone())
    }

    pub(super) async fn discover(
        &self,
        router: u32,
        scan: Option<super::slots::Discovery>,
    ) -> Option<Worker> {
        let root = self.proc_root.clone();
        tokio::task::spawn_blocking(move || find_worker(&root, router, scan))
            .await
            .ok()
            .flatten()
    }

    pub async fn rss_file(&self, worker: Worker) -> Option<u64> {
        let root = self.proc_root.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = rss_file_bytes(&root, worker.pid)?;
            // The PID must still name the same process.
            (find_start(&root, worker.pid)? == worker.start).then_some(bytes)
        })
        .await
        .ok()
        .flatten()
    }

    /// Note the event stream's position before a load request.
    pub async fn mark(&self) -> Mark {
        self.reports.wait_connected(self.grace).await;
        self.reports.mark()
    }

    /// The event stream's position now, without waiting for a connection.
    pub fn current_mark(&self) -> Mark {
        self.reports.mark()
    }

    /// The memory report of the first load the router finished after `mark`.
    pub async fn report_after(&self, mark: Mark) -> Option<MemoryReport> {
        self.reports.report_after(mark, self.grace).await
    }

    /// The memory report of the load the router finished last, for a model
    /// that was already loading or loaded when dispatch began.
    pub async fn current_report(&self) -> Option<MemoryReport> {
        self.reports.current(self.grace).await
    }

    /// How many times the router has reported loading progress. The count
    /// changes only when a stage or its value changes.
    pub fn load_progress(&self) -> u64 {
        self.reports.advances()
    }
}

fn find_start(proc_root: &Path, pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    parent_and_start(&stat).map(|(_, start)| start)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct StreamState {
    /// Incremented for each connection, so a report is never matched across
    /// a reconnect that may have missed events.
    connection: u64,
    connected: bool,
    /// `loaded` events seen for the model on this connection.
    loads: u64,
    /// Whether the model's latest `status_change` was `loaded`.
    loaded: bool,
    /// The memory report of that `loaded` event, if it carried a valid one.
    report: Option<MemoryReport>,
    /// The latest loading progress of the model. Kept across reconnects, so
    /// that a replayed event is not taken for progress.
    progress: Option<Progress>,
    /// Changes of `progress` on every connection, never reset.
    advances: u64,
}

/// One loading progress report: the stage's position in the router's stage
/// list and its completed fraction in millionths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Progress {
    stage: u32,
    value: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mark {
    connection: u64,
    loads: u64,
}

/// The latest memory report for one model, fed by [`watch_memory_reports`].
pub(super) struct MemoryReports {
    state: watch::Sender<StreamState>,
    /// The GPUs of the launch, whose `CUDA<k>` rows a report carries.
    gpus: usize,
}

impl MemoryReports {
    /// The reports of a launch on one GPU.
    #[cfg(test)]
    pub fn new() -> Arc<Self> {
        Self::for_gpus(1)
    }

    /// The reports of a launch on `gpus` GPUs.
    pub fn for_gpus(gpus: usize) -> Arc<Self> {
        Arc::new(Self {
            state: watch::channel(StreamState::default()).0,
            gpus: gpus.max(1),
        })
    }

    fn mark(&self) -> Mark {
        let state = self.state.borrow();
        Mark {
            connection: state.connection,
            loads: state.loads,
        }
    }

    async fn wait_connected(&self, grace: Duration) {
        let mut state = self.state.subscribe();
        let _ = timeout(grace, state.wait_for(|state| state.connected)).await;
    }

    async fn report_after(&self, mark: Mark, grace: Duration) -> Option<MemoryReport> {
        let mut state = self.state.subscribe();
        let _ = timeout(
            grace,
            state.wait_for(|state| state.connection != mark.connection || state.loads > mark.loads),
        )
        .await;
        let state = self.state.borrow();
        (state.connection == mark.connection && state.loads > mark.loads && state.loaded)
            .then(|| state.report.clone())
            .flatten()
    }

    async fn current(&self, grace: Duration) -> Option<MemoryReport> {
        let mut state = self.state.subscribe();
        let _ = timeout(
            grace,
            state.wait_for(|state| state.loaded || !state.connected),
        )
        .await;
        let state = self.state.borrow();
        state.loaded.then(|| state.report.clone()).flatten()
    }

    pub fn advances(&self) -> u64 {
        self.state.borrow().advances
    }

    fn connected(&self) {
        self.state.send_modify(|state| {
            *state = StreamState {
                connection: state.connection + 1,
                connected: true,
                progress: state.progress,
                advances: state.advances,
                ..StreamState::default()
            };
        });
    }

    fn disconnected(&self) {
        self.state.send_modify(|state| {
            *state = StreamState {
                connection: state.connection,
                progress: state.progress,
                advances: state.advances,
                ..StreamState::default()
            };
        });
    }

    fn status(&self, status: Option<Status>) {
        self.state.send_modify(|state| match status {
            Some(Status::Loaded(report)) => {
                state.loads += 1;
                state.loaded = true;
                state.report = report;
                state.progress = None;
            }
            // Loading ends the previous load's report. Only a changed stage
            // or value counts as progress.
            Some(Status::Loading(progress)) => {
                state.loaded = false;
                state.report = None;
                if progress.is_some() && progress != state.progress {
                    state.progress = progress;
                    state.advances += 1;
                }
            }
            // Unloaded, sleeping, unknown or unreadable statuses end the
            // previous load's report and progress.
            Some(Status::Other) | None => {
                state.loaded = false;
                state.report = None;
                state.progress = None;
            }
        });
    }

    #[cfg(test)]
    fn snapshot(&self) -> StreamState {
        self.state.borrow().clone()
    }
}

enum Status {
    Loaded(Option<MemoryReport>),
    /// A loading status, with its progress when the event carries a valid one.
    Loading(Option<Progress>),
    Other,
}

/// What one `/models/sse` event means for `model_id` on a launch with
/// `gpus` GPUs: `None` for events about other models or of other kinds,
/// `Some(None)` for an unreadable status change of this model.
fn status_event(payload: &[u8], model_id: &str, gpus: usize) -> Option<Option<Status>> {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(default)]
        event: String,
        #[serde(default)]
        model: String,
    }
    #[derive(Deserialize)]
    struct StatusChange {
        data: Data,
    }
    // Other fields, such as `info`, are skipped unread.
    #[derive(Deserialize)]
    struct Data {
        status: String,
        #[serde(default)]
        memory: Option<serde_json::Value>,
        #[serde(default)]
        progress: Option<serde_json::Value>,
    }

    let envelope: Envelope = serde_json::from_slice(payload).ok()?;
    if envelope.event != "status_change" || envelope.model != model_id {
        return None;
    }
    let Ok(change) = serde_json::from_slice::<StatusChange>(payload) else {
        return Some(None);
    };
    Some(Some(match change.data.status.as_str() {
        "loaded" => Status::Loaded(
            change
                .data
                .memory
                .and_then(|memory| memory_report(memory, gpus)),
        ),
        "loading" => Status::Loading(change.data.progress.and_then(load_progress)),
        _ => Status::Other,
    }))
}

/// The router forwards the worker's `{"stages", "current", "value"}` object,
/// sent at most every 200 ms while the text model and projector load.
fn load_progress(progress: serde_json::Value) -> Option<Progress> {
    #[derive(Deserialize)]
    struct LoadProgress {
        #[serde(default)]
        stages: Vec<String>,
        current: String,
        value: f64,
    }

    let progress: LoadProgress = serde_json::from_value(progress).ok()?;
    if !(0.0..=1.0).contains(&progress.value) {
        return None;
    }
    let stage = progress
        .stages
        .iter()
        .position(|stage| *stage == progress.current)
        .map_or(u32::MAX, |stage| u32::try_from(stage).unwrap_or(u32::MAX));
    Some(Progress {
        stage,
        value: (progress.value * 1_000_000.0) as u32,
    })
}

/// The report of a launch on `gpus` GPUs. One GPU reads the `CUDA0` row
/// alone, which a report without it put nothing on. Several read one row
/// per GPU, `CUDA0` to `CUDA<gpus − 1>`, and a report with a missing, a
/// repeated or a further `CUDA<k>` row is unreadable. A repeated `Host`
/// row, or a repeated row of a GPU read, makes it unreadable too.
fn memory_report(memory: serde_json::Value, gpus: usize) -> Option<MemoryReport> {
    #[derive(Deserialize)]
    struct Memory {
        devices: Vec<Device>,
    }
    #[derive(Deserialize)]
    struct Device {
        kind: String,
        name: String,
        model: u64,
        // Read leniently: a one-GPU load never needed them.
        #[serde(default)]
        context: serde_json::Value,
        #[serde(default)]
        compute: serde_json::Value,
    }

    let memory: Memory = serde_json::from_value(memory).ok()?;
    let reported_rows = memory.devices.len();
    let gpus = gpus.max(1);
    let mut rows: Vec<Option<ReportedBytes>> = vec![None; gpus];
    let mut host = None;
    for device in memory.devices {
        let bytes = ReportedBytes {
            model: device.model,
            context: device.context.as_u64(),
            compute: device.compute.as_u64(),
        };
        let slot = match (device.kind.as_str(), device.name.as_str()) {
            ("host", "Host") => &mut host,
            ("device", name) => match cuda_index(name) {
                Some(index) if index < gpus => &mut rows[index],
                // A one-GPU launch reads CUDA0 alone, as it always did.
                Some(_) if gpus > 1 => return None,
                _ => continue,
            },
            _ => continue,
        };
        if slot.replace(bytes).is_some() {
            return None;
        }
    }
    if gpus > 1 && rows.iter().any(Option::is_none) {
        return None;
    }
    Some(MemoryReport {
        reported_rows,
        devices: rows.into_iter().map(Option::unwrap_or_default).collect(),
        host: host.unwrap_or_default(),
    })
}

/// `k` of a `CUDA<k>` device name, written without leading zeros.
fn cuda_index(name: &str) -> Option<usize> {
    let digits = name.strip_prefix("CUDA")?;
    let index: usize = digits.parse().ok()?;
    (index.to_string() == digits).then_some(index)
}

/// Splits a server-sent event stream into `data` payloads, holding at most
/// [`MAX_EVENT_BYTES`] of a line and of an event.
#[derive(Default)]
struct EventParser {
    line: Vec<u8>,
    /// The current line exceeded the limit; its bytes are discarded.
    line_overflow: bool,
    data: Vec<u8>,
    /// The current event exceeded the limit and is being discarded.
    oversized: bool,
}

enum Frame {
    Data(Vec<u8>),
    /// An event too large to read; its meaning is unknown.
    Dropped,
}

impl EventParser {
    fn feed(&mut self, mut bytes: &[u8], frames: &mut Vec<Frame>) {
        while !bytes.is_empty() {
            let (chunk, rest, complete) = match bytes.iter().position(|&byte| byte == b'\n') {
                Some(end) => (&bytes[..end], &bytes[end + 1..], true),
                None => (bytes, &[][..], false),
            };
            bytes = rest;
            if !self.line_overflow {
                if self.line.len() + chunk.len() > MAX_EVENT_BYTES {
                    self.line_overflow = true;
                    self.line = Vec::new();
                } else {
                    self.line.extend_from_slice(chunk);
                }
            }
            if complete {
                self.end_line(frames);
            }
        }
    }

    fn end_line(&mut self, frames: &mut Vec<Frame>) {
        let overflow = std::mem::take(&mut self.line_overflow);
        let line = std::mem::take(&mut self.line);
        let line = line.strip_suffix(b"\r").unwrap_or(&line);
        if overflow {
            self.discard();
        } else if line.is_empty() {
            if std::mem::take(&mut self.oversized) {
                frames.push(Frame::Dropped);
            } else if !self.data.is_empty() {
                frames.push(Frame::Data(std::mem::take(&mut self.data)));
            }
        } else if self.oversized {
            // Discard the rest of the event.
        } else if let Some(value) = line.strip_prefix(b"data:") {
            let value = value.strip_prefix(b" ").unwrap_or(value);
            if self.data.len() + value.len() + 1 > MAX_EVENT_BYTES {
                self.discard();
            } else {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(value);
            }
        }
        // Comments and the `event`, `id` and `retry` fields carry nothing used.
    }

    fn discard(&mut self) {
        self.oversized = true;
        self.data = Vec::new();
    }
}

/// Reads the router's `/models/sse` stream until dropped.
pub(super) struct SseTask(JoinHandle<()>);

impl Drop for SseTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keep one authenticated `/models/sse` connection to the router and record
/// the memory report of each load of `router.model_id`. The stream is
/// reconnected whenever it ends. The key is sent only after the listener is
/// confirmed to belong to the owned router.
pub(super) fn watch_memory_reports(router: Router, reports: Arc<MemoryReports>) -> SseTask {
    SseTask(tokio::spawn(async move {
        let Ok(client) = Client::builder()
            .connect_timeout(CONTROL_TIMEOUT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            return;
        };
        let url = format!("http://{}/models/sse", router.control.address);
        let mut backoff = RECONNECT_MIN;
        loop {
            if router.verify().is_ok() {
                let read = read_stream(&client, &url, &router, &reports).await;
                reports.disconnected();
                if read.is_ok() {
                    backoff = RECONNECT_MIN;
                }
            }
            sleep(backoff).await;
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }
    }))
}

/// Returns `Ok` when a stream was opened, however it ended.
async fn read_stream(
    client: &Client,
    url: &str,
    router: &Router,
    reports: &MemoryReports,
) -> io::Result<()> {
    let mut response = client
        .get(url)
        .bearer_auth(&router.control.api_key)
        .send()
        .await
        .map_err(io::Error::other)?;
    if response.status() != StatusCode::OK {
        return Err(io::Error::other("the router refused the event stream"));
    }
    reports.connected();
    let mut parser = EventParser::default();
    let mut frames = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        parser.feed(&chunk, &mut frames);
        for frame in frames.drain(..) {
            match frame {
                Frame::Data(payload) => {
                    if let Some(status) = status_event(&payload, &router.model_id, reports.gpus) {
                        reports.status(status);
                    }
                }
                Frame::Dropped => reports.status(None),
            }
        }
    }
    Ok(())
}
