//! Capacity planning without an engine: which quantization tier to install,
//! how many instances to load, and the ceiling to expect.
//!
//! Every function here is pure. Inputs are host facts, the catalog's tier
//! ladder with its static file facts, and planning estimates; outputs are
//! predictions a probe later measures. The VRAM model's coefficients are
//! labeled planning estimates: they choose what to download and where a
//! probe starts, and never set a limit by themselves.
//!
//! - [`vram`]: worker VRAM at full offload, `V(ctx) = W + P + O(ctx)`, and
//!   each GPU's share of a split.
//! - [`split`]: the static layer split of one copy across several GPUs.
//! - [`quantization`]: the tier ladder walk and the exact requirement setup
//!   prints before any download.
//! - [`instances`]: the Mac instance count and the Linux one-instance bound.
//! - [`fallback`]: the conservative ceiling without a matching receipt.
//! - [`ProbePlan`]: everything `quip probe --plan` reports.

pub mod fallback;
pub mod instances;
mod linux;
pub mod memory;
pub mod quantization;
mod report;
pub mod split;
pub mod vram;

#[cfg(test)]
mod tests;

pub use fallback::{FallbackHost, conservative_fallback};
pub(crate) use fallback::{automatic_window, mac_default, mac_fit};
pub use instances::{
    INSTANCE_CONTEXT_FLOOR, InstanceCost, InstancePlan, MacInstanceInputs,
    QWEN4_MAC_INSTANCE_ESTIMATE, instance_context, mac_budget, plan_linux_instances,
    plan_linux_instances_for, plan_mac_instances,
};
pub(crate) use linux::fit_shared;
pub use linux::{LinuxLayout, Q8Estimate, SplitEstimate};
pub use memory::{
    MemoryModeCost, QWEN4_SSD_PLE_ESTIMATE, SSD_PLE_SLOWDOWN_PERCENT, memory_mode_costs,
    ssd_ple_suggestion,
};
pub use quantization::{
    DeviceFree, DevicePrediction, NoTier, QuantizationInputs, QuantizationPlan, TierChoice,
    TierSplit, plan_quantization,
};
pub use report::{
    PROBE_PLAN_SCHEMA, PlanContext, PlanGpus, ProbePlan, probe_duration, probe_duration_on,
};
pub use split::{
    DeviceShare, GpuHolding, LayerLayout, PIPELINE_MODE, PipelineMode,
    SPLIT_DRIVER_ALLOWANCE_BYTES, SplitDevice, SplitPlan, plan_split, plan_split_for,
};
pub use vram::{
    DeviceLoad, GPU_CREEP_BYTES, GPU_RESERVE_BYTES, OverheadEstimate, ProjectorPlacement,
    QWEN4_B13085_OVERHEAD, VramModel, available_vram,
};

pub(crate) const MIB: u64 = 1 << 20;
pub(crate) const GIB: u64 = 1 << 30;

/// Contexts are planned and measured in steps of this many tokens.
pub const GRANULARITY: u64 = 4_096;
/// The smallest usable context: Quip's prompt and tool schemas (about 10K
/// tokens), a 4,096-token output, and the compaction reserve and tail
/// still leave working room.
pub const MINIMUM_CONTEXT: u64 = 32_768;
/// A tier above the smallest one is chosen only if it keeps this many
/// tokens after the margin.
pub const QUALITY_FLOOR: u64 = 131_072;

/// `tokens` rounded down to the granularity.
pub fn round_down(tokens: u64) -> u64 {
    tokens / GRANULARITY * GRANULARITY
}

/// The largest multiple of the granularity, at most `limit`, for which
/// `fits` holds, given that `fits` holds for every smaller context once it
/// holds for a larger one.
pub(crate) fn largest_context(limit: u64, mut fits: impl FnMut(u64) -> bool) -> Option<u64> {
    let (mut low, mut high) = (0, limit / GRANULARITY);
    // Invariant: `low` steps fit (or `low` is 0) and steps above `high` do
    // not.
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        if fits(middle * GRANULARITY) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    (low > 0).then_some(low * GRANULARITY)
}

pub(crate) fn mib_round(bytes: u64) -> u64 {
    (bytes + MIB / 2) / MIB
}

pub(crate) fn mib_ceil(bytes: u64) -> u64 {
    bytes.div_ceil(MIB)
}

pub(crate) fn mib_floor(bytes: u64) -> u64 {
    bytes / MIB
}
