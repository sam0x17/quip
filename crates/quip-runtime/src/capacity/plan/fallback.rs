//! The conservative ceiling of an automatic profile without a matching
//! receipt.

use super::{
    InstanceCost, MINIMUM_CONTEXT, QWEN4_SSD_PLE_ESTIMATE, instance_context,
    instances::mac_budget_with_reserve,
};

/// The kind of host a fallback is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackHost {
    /// Managed oMLX on a Mac with this much unified memory, when known.
    Mac { memory_bytes: Option<u64> },
    /// Managed llama.cpp on a Linux host with a GPU that meets the
    /// requirements.
    Linux,
    /// A user-managed endpoint.
    External,
}

/// Fallback when no hardware inventory is available. A Linux launch
/// with GPU facts uses the installed tier and the selected cards.
pub fn conservative_fallback(host: FallbackHost, configured: u64) -> u64 {
    match host {
        FallbackHost::Mac { memory_bytes } => mac_default(
            quip_models::catalog::DEFAULT_MODEL_ID,
            memory_bytes,
            crate::settings::ManagedOmlxSettings::DEFAULT_OS_RESERVE_PERCENT,
            1,
            false,
            configured,
        ),
        FallbackHost::Linux => MINIMUM_CONTEXT,
        FallbackHost::External => configured,
    }
}

/// Stay at or below 256K until the user requests or measures more.
/// Round down to a standard size instead of running at the estimated edge.
pub(crate) fn automatic_window(estimate: Option<u64>, limit: u64) -> u64 {
    let available = estimate.unwrap_or_default().min(limit);
    [262_144, 131_072, 65_536]
        .into_iter()
        .find(|size| *size <= available)
        .unwrap_or(MINIMUM_CONTEXT.min(limit))
}

pub(crate) fn mac_default(
    model: &str,
    memory: Option<u64>,
    reserve: u8,
    instances: u32,
    ssd: bool,
    limit: u64,
) -> u64 {
    let Some(memory) = memory else {
        return 131_072.min(limit);
    };
    automatic_window(
        mac_fit(model, memory, reserve, instances, ssd, limit),
        limit,
    )
}

/// Estimate the physical limit separately from automatic sizing so that
/// a manual ceiling can use the space above the automatic default.
pub(crate) fn mac_fit(
    model: &str,
    memory: u64,
    reserve: u8,
    instances: u32,
    ssd: bool,
    limit: u64,
) -> Option<u64> {
    let cost = if ssd {
        QWEN4_SSD_PLE_ESTIMATE
    } else {
        InstanceCost::mac_estimate(model)
    };
    instance_context(
        instances,
        mac_budget_with_reserve(memory, reserve),
        cost,
        limit,
    )
}
