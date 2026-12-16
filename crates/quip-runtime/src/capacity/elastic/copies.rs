//! One ledger per Linux worker. A split shares its pool across the
//! participating GPUs. Different workers cannot borrow from each other.

use super::*;
use crate::capacity::host::choice::MAX_CHOSEN_GPUS;
use std::collections::BTreeSet;

impl GpuMemory {
    /// Apply the device's byte cap to a fresh reading for this layout.
    /// The driver already deducted other programs and the memory Quip
    /// holds. Deduct Quip's share only from its cap. The physical reserve
    /// is checked by the evaluator even when the cap is the tighter bound.
    pub fn with_limit(mut self, shape: LinuxLayout, limit: u64, held: u64) -> Self {
        self.available = self
            .available
            .min(limit.saturating_sub(held).saturating_add(shape.reserve()));
        self
    }
}

impl Evaluation {
    /// In copy order for Linux, a single shared domain on Mac. A request
    /// for Linux worker i uses copy zero in that worker's own ledger.
    pub fn domains(&self) -> impl Iterator<Item = &pool::Plan> {
        std::iter::once(&self.admission).chain(&self.other_domains)
    }

    /// Simultaneous root windows at the requested context size.
    /// Charge the shared margin once and never join fixed slots.
    pub(super) fn root_slots(&self, plan: &CapacityPlan, window: u64) -> usize {
        let window = window.max(ROOT_WINDOW);
        self.domains()
            .zip(&plan.copies)
            .map(|(domain, copy)| {
                if copy.role == Role::Agents {
                    return 0;
                }
                let pool::Plan::Llama {
                    devices,
                    sequences,
                    layout,
                    ..
                } = domain
                else {
                    return 0;
                };
                let tokens = devices.iter().copied().min().unwrap_or_default();
                match layout {
                    pool::Layout::Fixed if tokens / *sequences as u64 >= window => *sequences,
                    pool::Layout::Fixed => 0,
                    pool::Layout::Unified { margin } => {
                        (*sequences).min((tokens.saturating_sub(*margin) / window) as usize)
                    }
                }
            })
            .sum()
    }
}

pub(super) fn evaluate_copies(
    plan: &CapacityPlan,
    groups: &[Vec<GpuMemory>],
) -> Result<Evaluation, String> {
    if groups.len() < 2 || groups.len() != plan.copies.len() {
        return Err("each independent Linux copy needs a measured GPU group".into());
    }
    let mut used = BTreeSet::new();
    let mut domains = Vec::with_capacity(plan.copies.len());
    let mut tokens = 0;
    let mut largest_single = 0;
    let mut largest_routable = 0;
    let mut window_each = u64::MAX;
    let mut agents = 0_u8;
    let mut child_window = u64::MAX;
    let mut free_mib = u64::MAX;
    for (copy, devices) in plan.copies.iter().zip(groups) {
        for device in devices {
            if used.len() == MAX_CHOSEN_GPUS
                || !used.insert(device.device_uuid.to_ascii_lowercase())
            {
                return Err(
                    "Linux copies need disjoint physical GPUs within the device limit".into(),
                );
            }
        }
        let result = gpu(copy, devices)?;
        // Total pool size is a report metric only. The limiting card
        // contributes once per copy, regardless of the split width.
        tokens += result.pool_tokens;
        largest_routable = largest_routable.max(result.largest_routable);
        if copy.role != Role::Agents {
            largest_single = largest_single.max(result.largest_single);
        }
        if copy.role != Role::Main {
            child_window = child_window.min(result.child_window);
            agents = agents
                .checked_add(copy.sequences)
                .ok_or("too many sequences")?;
        }
        window_each = window_each.min(result.window_each);
        free_mib = free_mib.min(result.free_mib.expect("nonempty Linux group"));
        domains.push(result.admission);
    }
    Ok(Evaluation {
        pool_tokens: tokens,
        largest_single,
        largest_routable,
        window_each,
        agent_sequences: agents,
        child_window,
        free_mib: Some(free_mib),
        admission: domains.remove(0),
        other_domains: domains,
    })
}
