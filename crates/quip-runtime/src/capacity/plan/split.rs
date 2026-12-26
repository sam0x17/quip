//! One model copy split by layers across several GPUs: which of llama.cpp's
//! layer slots each GPU holds, and the context the GPUs' memory sizes hold
//! with that split.
//!
//! With every layer on the GPUs, llama.cpp has one slot per block and one
//! for the output layer, and gives each GPU a contiguous run of slots in
//! the order of its `tensor-split` counts. The projector goes on the first
//! GPU, the output layer on the last, and each attention block's KV cache
//! with its block. The rest of the context overhead is replicated on every
//! GPU, and with pipeline parallelism every GPU also keeps copies of the
//! inputs passed between GPUs.
//!
//! The split is static: it depends on each GPU's total memory, the tier's
//! pinned [`LayerLayout`] and projector bytes, the planning coefficients,
//! the pipeline mode and the model's own context limit, which caps the
//! context the counts are planned at; never on free memory or a context
//! pin. Every caller passes the catalog's limit, so a GPU set always gets
//! the same counts and a preset that carries them digests the same. Like
//! the coefficients, the result is a planning estimate that a probe
//! measures.

use super::{
    MIB, SplitEstimate,
    vram::{DeviceLoad, GPU_CREEP_BYTES, GPU_RESERVE_BYTES, OverheadEstimate, VramModel},
};
pub use quip_models::catalog::LayerLayout;
use serde::{Deserialize, Serialize};
use std::ops::Range;

#[cfg(test)]
mod tests;

/// Memory each GPU of a split keeps for the driver and a display, besides
/// the reserve and the creep allowance. The RTX 4090 that drove a display
/// in the one-GPU qualification had 498 of its 24,564 MiB in use with
/// nothing loaded; in the two-GPU qualification of 2026-12-12 the card that
/// drives the display had 493 in use and the other 482, which this still
/// covers. A display that uses more lowers the live ceiling, which plans on
/// free memory, not the split.
pub const SPLIT_DRIVER_ALLOWANCE_BYTES: u64 = 512 * MIB;

/// Copies of each input passed between GPUs that llama.cpp's scheduler
/// keeps with pipeline parallelism on (`GGML_SCHED_MAX_COPIES`); one
/// without it.
pub const PIPELINE_COPIES: u64 = 4;
/// What each further copy of a split's inputs takes on a GPU per context
/// token. The design took one copy to be the F16 KQ mask at the 512-token
/// micro-batch, `2 × n_ubatch` = 1,024 bytes per token, but the two-GPU
/// qualification measured the compute rows with and without pipeline
/// parallelism at 262,144 and 524,288 tokens 801 bytes per token apart on
/// both GPUs: three more copies of 267 bytes.
pub const PIPELINE_COPY_DEVICE_BYTES_PER_TOKEN: u64 = 267;
/// The fixed part of what pipeline parallelism adds to the first GPU of a
/// split, measured with the slope above.
pub const PIPELINE_FIRST_FIXED_BYTES: u64 = 71_100_544;
/// The same for every later GPU, 64 MiB more than the first: they also
/// keep copies of the hyper-connection residual a micro-batch passes on.
pub const PIPELINE_OTHER_FIXED_BYTES: u64 = 138_197_504;
/// What one copy of a split's graph inputs takes in pinned host memory per
/// context token: the `Host` row's compute bytes grew by 271 bytes per
/// token with one copy and by 1,084, four times as much, with four.
pub const HOST_COPY_BYTES_PER_TOKEN: u64 = 271;
/// The fixed pinned host bytes of a split's graph inputs with one copy.
pub const HOST_INPUT_FIXED_BYTES: u64 = 21_105_984;
/// The fixed pinned host bytes each further copy adds: the `Host` row held
/// 46,675,200 fixed bytes with four copies.
pub const HOST_COPY_FIXED_BYTES: u64 = 8_523_072;

/// Whether llama.cpp runs a split with pipeline parallelism, which overlaps
/// micro-batches across the GPUs during prefill at the cost of keeping
/// copies of the inputs passed between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineMode {
    /// llama.cpp's default for a full-offload layer split.
    On,
    /// Turned off by a tensor override that matches no tensor.
    Off,
}

/// The pipeline mode Quip splits with. The two-GPU qualification of
/// 2026-12-12 kept it off: it made a 120K-token prefill on two RTX 4090s
/// only 1.018 times as fast (1.074 at 500K tokens), below the 1.15 the
/// mode needs to be worth its copies. Off, the full-offload preset carries
/// the tensor override, every GPU's share has no pipeline copies, the host
/// keeps one copy of the graph inputs, and llama.cpp has no parallelism to
/// drop.
pub const PIPELINE_MODE: PipelineMode = PipelineMode::Off;

impl PipelineMode {
    /// `on` or `off`, as reports print it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }

    /// The copies llama.cpp keeps of a split's inputs.
    pub fn copies(self) -> u64 {
        match self {
            Self::On => PIPELINE_COPIES,
            Self::Off => 1,
        }
    }

    /// `E(C)`: what pipeline parallelism adds to a GPU of a split at
    /// `context` tokens, the first GPU when `first`: the further copies of
    /// the split's inputs, as the two-GPU qualification measured them.
    pub fn device_bytes(self, first: bool, context: u64) -> u64 {
        let fixed = if first {
            PIPELINE_FIRST_FIXED_BYTES
        } else {
            PIPELINE_OTHER_FIXED_BYTES
        };
        match self {
            Self::On => ((PIPELINE_COPIES - 1) * PIPELINE_COPY_DEVICE_BYTES_PER_TOKEN)
                .saturating_mul(context)
                .saturating_add(fixed),
            Self::Off => 0,
        }
    }

    /// `H(C)`: the pinned host memory of a split's graph inputs at
    /// `context` tokens, which llama.cpp keeps in one copy, or in one per
    /// pipeline copy. On one GPU this is part of the measured host use.
    pub fn host_bytes(self, context: u64) -> u64 {
        let copies = self.copies();
        (copies * HOST_COPY_BYTES_PER_TOKEN)
            .saturating_mul(context)
            .saturating_add(HOST_INPUT_FIXED_BYTES + (copies - 1) * HOST_COPY_FIXED_BYTES)
    }
}

/// A GPU of a split, in CUDA order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitDevice {
    pub uuid: String,
    pub memory_total_mib: u64,
}

impl SplitDevice {
    /// Keep physical headroom independent of a Quip allocation limit.
    /// The cost model subtracts driver and reserve bytes from the total.
    /// Neither belongs to Quip's allocation. Keep creep inside the cap.
    pub(crate) fn with_limit(self, limit_mib: Option<u64>) -> Self {
        self.with_limit_for(limit_mib, SplitEstimate::single())
    }

    pub(crate) fn with_limit_for(
        mut self,
        limit_mib: Option<u64>,
        estimate: SplitEstimate,
    ) -> Self {
        if let Some(limit) = limit_mib {
            // The planner removes this exact reserve again. Charging the
            // mixed-workload increment to the user cap would deduct it twice.
            let outside = (SPLIT_DRIVER_ALLOWANCE_BYTES + estimate.shape.reserve()) / MIB;
            self.memory_total_mib = self.memory_total_mib.min(limit.saturating_add(outside));
        }
        self
    }

    /// `U`: the memory a split may plan on the GPU, its total less the
    /// driver allowance, the reserve and the creep allowance.
    pub fn usable_bytes(&self) -> u64 {
        self.memory_total_mib
            .saturating_mul(MIB)
            .saturating_sub(SPLIT_DRIVER_ALLOWANCE_BYTES + GPU_RESERVE_BYTES + GPU_CREEP_BYTES)
    }
}

/// What one GPU holds of a planned split.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceShare {
    pub uuid: String,
    /// llama.cpp's layer slots on the GPU, a contiguous run.
    pub slots: Range<u32>,
    /// The allocated blocks among those slots, such as `20..40` for layers
    /// 20 to 39; a prediction block and the output slot are not blocks the
    /// GPU allocates.
    pub blocks: Range<u32>,
    pub load: DeviceLoad,
    /// [`SplitDevice::usable_bytes`] less any extra layout allowances.
    pub usable_bytes: u64,
    /// The GPU's predicted share at the static ceiling, when there is one.
    pub predicted_bytes: Option<u64>,
}

/// What one GPU holds of the model, as the plan, setup and the doctor name
/// it: `layers 0–19 and the vision projector` on the first GPU of a split,
/// `every layer, the vision projector and the output layer` on one GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuHolding {
    /// The allocated blocks, such as `0..20`; `None` when the GPU holds
    /// every layer.
    pub blocks: Option<Range<u32>>,
    pub projector: bool,
    pub output: bool,
}

impl GpuHolding {
    /// The whole model on one GPU.
    pub fn whole() -> Self {
        Self {
            blocks: None,
            projector: true,
            output: true,
        }
    }

    /// The share `share` of a split.
    pub fn of(share: &DeviceShare) -> Self {
        Self::split(share.blocks.clone(), &share.load)
    }

    /// The blocks `blocks` of a split with what `load` puts beside them.
    pub fn split(blocks: Range<u32>, load: &DeviceLoad) -> Self {
        Self {
            blocks: Some(blocks),
            projector: load.projector,
            output: load.output,
        }
    }

    /// The first and last block of a split's share, as reports and the
    /// plan's JSON give them; `None` for the whole model or an empty run.
    pub fn layers(&self) -> Option<[u32; 2]> {
        self.blocks
            .as_ref()
            .filter(|blocks| !blocks.is_empty())
            .map(|blocks| [blocks.start, blocks.end - 1])
    }

    /// Such as `layers 0–19 and the vision projector`, `layers 20–39 and
    /// the output layer` or `every layer, the vision projector and the
    /// output layer`.
    pub fn text(&self) -> String {
        let mut parts = Vec::new();
        match (&self.blocks, self.layers()) {
            (None, _) => parts.push("every layer".to_owned()),
            (Some(_), Some([first, last])) if first == last => parts.push(format!("layer {first}")),
            (Some(_), Some([first, last])) => parts.push(format!("layers {first}–{last}")),
            (Some(_), None) => {}
        }
        if self.projector {
            parts.push("the vision projector".to_owned());
        }
        if self.output {
            parts.push("the output layer".to_owned());
        }
        match parts.as_slice() {
            [] => "no layer".to_owned(),
            [only] => only.clone(),
            [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        }
    }
}

/// A layer split and the context it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitPlan {
    /// The `tensor-split` counts in CUDA order, which sum to the layout's
    /// slots; empty for one GPU, which needs no split.
    pub counts: Vec<u32>,
    /// The largest context, a multiple of 4,096 from 32,768 up to the
    /// model limit, at which some split fits every GPU's usable memory;
    /// `None` when none does.
    pub static_ceiling: Option<u64>,
    /// Each GPU's share, in CUDA order.
    pub devices: Vec<DeviceShare>,
}

/// Plan the split of one model copy across `devices`, in CUDA order.
///
/// A split is feasible at context `C` when every GPU holds at least one
/// allocated block and its predicted share
/// ([`VramModel::predict_device`]) fits its usable memory. The static
/// ceiling is the largest such `C`, found by a binary search, which is
/// exact because each share grows with the context from the overhead's
/// first measured point up, below the 32,768-token minimum. Among the
/// splits feasible there, the plan takes the one whose smallest headroom
/// over the GPUs is largest, and on a tie the lexicographically smallest
/// counts. A dynamic program over (GPU, first slot) finds it in
/// `O(n · S²)` per context, for `n` GPUs and `S` slots, which also decides
/// feasibility exactly.
///
/// `model_limit` is the model's own context limit, the catalog's
/// `mac_profile.context_tokens`, never a context pin. The counts leave the
/// most headroom at the static ceiling, which the limit caps, so a lower
/// limit can move them: three RTX 4090s split 15, 13 and 14 slots at
/// 1,048,576 tokens and 13, 15 and 14 at 524,288.
///
/// When no context of at least 32,768 tokens fits, the counts are
/// proportional to the usable memory, rounded by largest remainder, with
/// at least one allocated block on each GPU while the layout has enough,
/// and there is no static ceiling: the GPUs cannot hold the model.
pub fn plan_split(
    devices: &[SplitDevice],
    layout: &LayerLayout,
    projector_bytes: u64,
    overhead: &OverheadEstimate,
    pipeline: PipelineMode,
    model_limit: u64,
) -> SplitPlan {
    plan_split_for(
        devices,
        layout,
        projector_bytes,
        overhead,
        pipeline,
        model_limit,
        SplitEstimate::single(),
    )
}

/// As [`plan_split`], with explicit costs for the worker layout. The
/// ceiling is aggregate storage. Fixed slots must each fit the model
/// limit, while a unified pool must fit that limit as a whole.
pub fn plan_split_for(
    devices: &[SplitDevice],
    layout: &LayerLayout,
    projector_bytes: u64,
    overhead: &OverheadEstimate,
    pipeline: PipelineMode,
    model_limit: u64,
    estimate: SplitEstimate,
) -> SplitPlan {
    if devices.is_empty() {
        return SplitPlan {
            counts: Vec::new(),
            static_ceiling: None,
            devices: Vec::new(),
        };
    }
    let mut planner = Planner::new(devices, layout, projector_bytes, overhead, pipeline);
    planner.estimate = estimate;
    let static_ceiling = estimate
        .shape
        .largest_pool(model_limit, None, |context| planner.fits(context));
    let counts = static_ceiling
        .and_then(|context| planner.counts(context))
        .unwrap_or_else(|| planner.proportional());
    let shares = planner.shares(&counts, static_ceiling);
    SplitPlan {
        counts: if devices.len() > 1 {
            counts
        } else {
            Vec::new()
        },
        static_ceiling,
        devices: shares,
    }
}

/// The inputs of one plan, with prefix sums over the layout's slots.
struct Planner<'a> {
    devices: &'a [SplitDevice],
    layout: &'a LayerLayout,
    model: VramModel,
    estimate: SplitEstimate,
    split: Option<PipelineMode>,
    /// `block_bytes[k]`: bytes of the allocated blocks in slots `0..k`.
    block_bytes: Vec<u64>,
    /// `attention[k]`: the blocks among slots `0..k` that hold KV cache.
    attention: Vec<u32>,
}

impl<'a> Planner<'a> {
    fn new(
        devices: &'a [SplitDevice],
        layout: &'a LayerLayout,
        projector_bytes: u64,
        overhead: &OverheadEstimate,
        pipeline: PipelineMode,
    ) -> Self {
        let slots = layout.slots();
        let mut block_bytes = vec![0];
        let mut attention = vec![0];
        for slot in 0..slots {
            let block = if slot + 1 < slots {
                layout.slot_bytes(slot)
            } else {
                0
            };
            block_bytes.push(block_bytes[slot as usize] + block);
            attention.push(attention[slot as usize] + u32::from(layout.holds_kv(slot)));
        }
        Self {
            devices,
            layout,
            estimate: SplitEstimate::single(),
            model: VramModel {
                weights_bytes: layout.allocated_bytes(),
                projector_bytes,
                overhead: *overhead,
            },
            split: (devices.len() > 1).then_some(pipeline),
            block_bytes,
            attention,
        }
    }

    fn slots(&self) -> usize {
        self.layout.slots() as usize
    }

    /// Whether a run starting at `start` holds an allocated block.
    fn holds_block(&self, start: usize) -> bool {
        start < self.layout.allocated_blocks as usize
    }

    fn load(&self, device: usize, slots: Range<usize>) -> DeviceLoad {
        DeviceLoad {
            block_bytes: self.block_bytes[slots.end] - self.block_bytes[slots.start],
            attention_blocks: self.attention[slots.end] - self.attention[slots.start],
            projector: device == 0 && self.model.projector_bytes > 0,
            output: slots.end == self.slots(),
            split: self.split,
        }
    }

    fn usable(&self, device: &SplitDevice) -> u64 {
        device
            .usable_bytes()
            .saturating_sub(self.estimate.shape.reserve() - GPU_RESERVE_BYTES)
            .saturating_sub(self.estimate.extra_creep)
    }

    /// The headroom of `device` holding `slots` at `context` tokens.
    fn slack(&self, device: usize, slots: Range<usize>, context: u64) -> i128 {
        let load = self.load(device, slots);
        i128::from(self.usable(&self.devices[device]))
            - i128::from(
                self.model
                    .predict_device_for(self.layout, &load, context, self.estimate),
            )
    }

    /// `best[g][start]`: over the splits of slots `start..` among GPUs `g..`
    /// that give each an allocated block, the largest smallest headroom.
    fn table(&self, context: u64) -> Vec<Vec<Option<i128>>> {
        let (n, slots) = (self.devices.len(), self.slots());
        let mut best = vec![vec![None; slots + 1]; n];
        for start in (0..slots).filter(|start| self.holds_block(*start)) {
            best[n - 1][start] = Some(self.slack(n - 1, start..slots, context));
        }
        for device in (0..n - 1).rev() {
            let last_end = slots.saturating_sub(n - 1 - device);
            for start in (0..slots).filter(|start| self.holds_block(*start)) {
                best[device][start] = (start + 1..=last_end)
                    .filter_map(|end| {
                        let rest = best[device + 1][end]?;
                        Some(self.slack(device, start..end, context).min(rest))
                    })
                    .max();
            }
        }
        best
    }

    fn fits(&self, context: u64) -> bool {
        self.table(context)[0][0].is_some_and(|slack| slack >= 0)
    }

    /// The counts of the split with the largest smallest headroom at
    /// `context`, lexicographically smallest among equals.
    fn counts(&self, context: u64) -> Option<Vec<u32>> {
        let (n, slots) = (self.devices.len(), self.slots());
        let best = self.table(context);
        let target = best[0][0]?;
        let mut counts = Vec::with_capacity(n);
        let mut start = 0;
        for device in 0..n - 1 {
            let last_end = slots.saturating_sub(n - 1 - device);
            let end = (start + 1..=last_end).find(|&end| {
                best[device + 1][end]
                    .is_some_and(|rest| self.slack(device, start..end, context).min(rest) >= target)
            })?;
            counts.push((end - start) as u32);
            start = end;
        }
        counts.push((slots - start) as u32);
        Some(counts)
    }

    /// Counts proportional to each GPU's usable memory, by largest
    /// remainder, then moved so each GPU starts before the last allocated
    /// block it needs.
    fn proportional(&self) -> Vec<u32> {
        let (n, slots) = (self.devices.len(), self.slots());
        let mut weights: Vec<u128> = self
            .devices
            .iter()
            .map(|device| u128::from(self.usable(device)))
            .collect();
        if weights.iter().all(|weight| *weight == 0) {
            weights.fill(1);
        }
        let total: u128 = weights.iter().sum();
        let quotas: Vec<u128> = weights
            .iter()
            .map(|weight| weight * slots as u128)
            .collect();
        let mut counts: Vec<usize> = quotas
            .iter()
            .map(|quota| (quota / total) as usize)
            .collect();
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&device| std::cmp::Reverse(quotas[device] % total));
        let assigned: usize = counts.iter().sum();
        for &device in order.iter().cycle().take(slots - assigned) {
            counts[device] += 1;
        }

        // Starts: device `g` starts after `g` slots and early enough that
        // it and every later GPU can still take an allocated block.
        let allocated = self.layout.allocated_blocks as usize;
        let mut starts: Vec<usize> = counts
            .iter()
            .scan(0, |start, count| {
                let this = *start;
                *start += count;
                Some(this)
            })
            .collect();
        for device in 1..n {
            let earliest = starts[device - 1] + 1;
            let latest = allocated.checked_sub(n - device).unwrap_or(earliest);
            starts[device] = starts[device].max(earliest).min(latest.max(earliest));
        }
        starts.push(slots);
        starts
            .windows(2)
            .map(|pair| pair[1].saturating_sub(pair[0]) as u32)
            .collect()
    }

    fn shares(&self, counts: &[u32], ceiling: Option<u64>) -> Vec<DeviceShare> {
        let allocated = self.layout.allocated_blocks;
        let mut start = 0;
        self.devices
            .iter()
            .zip(counts)
            .enumerate()
            .map(|(index, (device, &count))| {
                let slots = start..start + count;
                start += count;
                let load = self.load(index, slots.start as usize..slots.end as usize);
                DeviceShare {
                    uuid: device.uuid.clone(),
                    blocks: slots.start.min(allocated)..slots.end.min(allocated),
                    slots,
                    load,
                    usable_bytes: self.usable(device),
                    predicted_bytes: ceiling.map(|context| {
                        self.model
                            .predict_device_for(self.layout, &load, context, self.estimate)
                    }),
                }
            })
            .collect()
    }
}
