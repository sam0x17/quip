//! Pure evaluation of managed capacity. A forecast can inform the user,
//! but it never authorizes a larger engine. Automatic and a full-window
//! request have separate selection rules and share the same safety checks.

use super::{
    CapacityProfile, digest,
    plan::{self, GRANULARITY, LinuxLayout, MINIMUM_CONTEXT},
};
use crate::engine::pool::{self, MacCopy};
use quip_types::FULL_CONTEXT_TOKENS;
use serde::{Deserialize, Serialize};

mod choice;
mod copies;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod pair_check;
pub(crate) mod rows_check;
mod settings;
pub use choice::{
    Basis, Candidate, DemandSelection, FullContextCheck, Measurements, RootDemand, Selection,
    select, select_for_demand,
};

const MIB: u64 = 1 << 20;
const AGENT_WINDOW: u64 = 65_536;
pub(crate) const ROOT_WINDOW: u64 = 131_072;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Memory {
    #[default]
    Resident,
    SsdPle,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    #[default]
    Shared,
    Fixed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum KvCache {
    #[default]
    #[serde(rename = "f16")]
    F16,
    #[serde(rename = "q8_0")]
    Q8,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Any,
    Main,
    Agents,
}

/// A concrete copy. Sequence counts are resolved before evaluation.
/// Lowering a live Mac row limit leaves its staged maximum unchanged.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopySpec {
    pub memory: Memory,
    pub sequences: u8,
    pub staged_sequences: u8,
    pub layout: Layout,
    pub kv_cache: KvCache,
    /// Absent means every eligible device. Otherwise stable device IDs.
    pub devices: Option<Vec<String>>,
    pub role: Role,
    pub on_demand: bool,
    pub pool_tokens: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityPlan {
    pub copies: Vec<CopySpec>,
    pub sub_agents: Option<u8>,
}

/// Effective pins used for selection and saving. The legacy SSD preference
/// applies to every copy without choosing how many copies the engine runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CapacityPins {
    Plan(CapacityPlanSettings),
    AutomaticSsd,
}

impl From<CapacityPlanSettings> for CapacityPins {
    fn from(plan: CapacityPlanSettings) -> Self {
        Self::Plan(plan)
    }
}

impl Default for CapacityPins {
    fn default() -> Self {
        Self::Plan(CapacityPlanSettings::default())
    }
}

impl CapacityPins {
    fn matches(&self, plan: &CapacityPlan) -> bool {
        match self {
            Self::Plan(pins) => pins.matches(plan),
            Self::AutomaticSsd => {
                !plan.copies.is_empty()
                    && plan.copies.iter().all(|copy| copy.memory == Memory::SsdPle)
            }
        }
    }

    fn ssd_pinned(&self, index: usize) -> bool {
        match self {
            Self::Plan(pins) => {
                pins.copies.get(index).and_then(|pin| pin.memory) == Some(Memory::SsdPle)
            }
            Self::AutomaticSsd => true,
        }
    }
}

/// User pins. An absent field remains automatic. A pool pin only lowers
/// the measured capacity, never increases it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CapacityPlanSettings {
    pub copies: Vec<CopySettings>,
    /// A fixed window for every chat on the selected Mac copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
    pub sub_agents: Option<u8>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CopySettings {
    pub memory: Option<Memory>,
    pub sequences: Option<u8>,
    pub layout: Option<Layout>,
    pub kv_cache: Option<KvCache>,
    pub role: Option<Role>,
    pub on_demand: Option<bool>,
    pub pool_tokens: Option<u64>,
    pub devices: Option<Vec<String>>,
}

impl CapacityPlanSettings {
    fn matches(&self, plan: &CapacityPlan) -> bool {
        // A fixed window needs an exact rows check, outside Automatic.
        if self.window_tokens.is_some()
            || (self.sub_agents.is_some() && self.sub_agents != plan.sub_agents)
        {
            return false;
        }
        self.copies.is_empty()
            || (self.copies.len() == plan.copies.len()
                && self.copies.iter().zip(&plan.copies).all(|(pin, copy)| {
                    pin.memory.is_none_or(|value| value == copy.memory)
                        && pin.sequences.is_none_or(|value| value == copy.sequences)
                        && pin.role.is_none_or(|value| value == copy.role)
                        && pin.on_demand.is_none_or(|value| value == copy.on_demand)
                        && pin.layout.is_none_or(|value| value == copy.layout)
                        && pin.kv_cache.is_none_or(|value| value == copy.kv_cache)
                        && (pin.pool_tokens.is_none() || pin.pool_tokens == copy.pool_tokens)
                        && (pin.devices.is_none() || pin.devices == copy.devices)
                }))
    }
}

impl CapacityPlan {
    /// The profile already includes host, backend, model and weights.
    /// Roles, a lowered token cap and live row limits do not change a load.
    pub fn load_digest(&self, profile: &CapacityProfile) -> String {
        let loads: Vec<_> = self
            .copies
            .iter()
            .map(|copy| {
                (
                    copy.memory,
                    copy.staged_sequences,
                    copy.layout,
                    copy.kv_cache,
                    &copy.devices,
                )
            })
            .collect();
        digest(&[
            "managed-load-v1",
            &profile.digest(),
            &serde_json::to_string(&loads).expect("load fields serialize"),
        ])
    }

    /// Validation must identify the exact settings that were exercised.
    pub fn digest(&self, profile: &CapacityProfile) -> String {
        digest(&[
            "managed-plan-v1",
            &self.load_digest(profile),
            &serde_json::to_string(self).expect("plan fields serialize"),
        ])
    }

    /// Bind a check to the allocation actually used. A Mac with several
    /// staged rows must also retain the checked budget and store timings.
    pub fn validation_digest(&self, profile: &CapacityProfile, memory: &MemoryBudget) -> String {
        let evaluation = evaluate(self, memory).ok();
        self.allocation_digest(profile, memory, evaluation.as_ref())
    }

    fn stages_rows(&self) -> bool {
        self.copies.iter().any(|copy| copy.staged_sequences > 1)
    }

    fn allocation_digest(
        &self,
        profile: &CapacityProfile,
        memory: &MemoryBudget,
        evaluation: Option<&Evaluation>,
    ) -> String {
        // Card identity alone does not bind the split or the size of the
        // pool actually staged. Ignore free-space fluctuation only while
        // each worker still fits exactly the same allocation.
        let groups: Vec<&[GpuMemory]> = match memory {
            MemoryBudget::Mac(mac) if self.stages_rows() => {
                // Bind all costs and the actual limits after the margin.
                // Fixed-row receipts use the separate load digest.
                let allocation = evaluation.map(|value| {
                    let pool::Plan::Mac { bytes, .. } = &value.admission else {
                        unreachable!()
                    };
                    (
                        *bytes,
                        value.largest_routable,
                        value.window_each,
                        value.child_window,
                    )
                });
                return digest(&[
                    "mac-rows-validation-v1",
                    &self.digest(profile),
                    &serde_json::to_string(&(mac.budget, &mac.copies, allocation))
                        .expect("Mac allocations serialize"),
                ]);
            }
            MemoryBudget::Mac(_) => return self.digest(profile),
            MemoryBudget::Gpu(device) => vec![std::slice::from_ref(device)],
            MemoryBudget::Split(devices) => vec![devices],
            MemoryBudget::Copies(groups) => groups.iter().map(Vec::as_slice).collect(),
        };
        let layout: Vec<_> = groups
            .into_iter()
            .map(|group| {
                group
                    .iter()
                    .map(|device| {
                        (
                            &device.device_uuid,
                            device.intercept,
                            device.per_sequence,
                            device.kv_per_token,
                            device.compute_per_token,
                            device.compute_per_sequence_token,
                            device.kv_cache,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let pools = evaluation.map(|value| {
            value
                .domains()
                .map(|domain| {
                    let pool::Plan::Llama { devices, .. } = domain else {
                        unreachable!()
                    };
                    devices.iter().min().copied()
                })
                .collect::<Vec<_>>()
        });
        digest(&[
            "linux-allocation-validation-v2",
            &self.digest(profile),
            &serde_json::to_string(&(layout, pools)).expect("Linux allocations serialize"),
        ])
    }

    fn check(&self) -> Result<(), String> {
        if self.copies.is_empty()
            || self.copies[0].on_demand
            || self.copies.iter().all(|copy| copy.role == Role::Agents)
            || self.copies.iter().all(|copy| copy.role == Role::Main)
        {
            return Err(
                "the plan needs a permanent copy and routes for both chats and agents".into(),
            );
        }
        if self
            .sub_agents
            .is_some_and(|n| !matches!(n, 1 | 2 | 4 | 8 | 16))
        {
            return Err("choose a child context divisor of 1, 2, 4, 8 or 16".into());
        }
        for copy in &self.copies {
            if !(1..=16).contains(&copy.staged_sequences)
                || !(1..=copy.staged_sequences).contains(&copy.sequences)
            {
                return Err("a copy needs 1 to 16 sequences within its staged maximum".into());
            }
            if let Some(pin) = copy.pool_tokens
                && (pin < MINIMUM_CONTEXT || !pin.is_multiple_of(GRANULARITY))
            {
                return Err(format!(
                    "a pool pin needs at least {MINIMUM_CONTEXT} tokens in steps of {GRANULARITY}"
                ));
            }
        }
        Ok(())
    }
}

/// Probe inputs in bytes. The worker intercept includes weights, the CUDA
/// context and fixed compute buffers. KV and compute slopes are separate
/// because a fixed layout prices compute at the per-slot window.
#[derive(Clone, Debug)]
pub struct GpuMemory {
    /// The measured device, including when selected automatically.
    pub device_uuid: String,
    /// Physical free bytes before the reserve, after all current allocations.
    pub available: u64,
    /// Bytes held by Quip in the same sample. A capped device cannot
    /// authorize another worker unless its current charge is known.
    pub held: Option<u64>,
    pub intercept: u64,
    pub per_sequence: u64,
    /// Full-pool KV bytes per token on this card, including any
    /// conversion workspace that also scales with the entire pool.
    pub kv_per_token: u64,
    pub compute_per_token: u64,
    pub compute_per_sequence_token: u64,
    pub creep: u64,
    pub kv_cache: KvCache,
}

#[derive(Clone, Debug)]
pub struct MacMemory {
    pub budget: u64,
    /// The measured model and memory mode for each copy in plan order.
    /// Both counts describe the measured backend. Evaluation only
    /// lowers the grant limit, leaving the staged row cap intact.
    pub copies: Vec<(Memory, MacCopy)>,
}

#[derive(Clone, Debug)]
pub enum MemoryBudget {
    Mac(MacMemory),
    Gpu(GpuMemory),
    /// Per-device measurements of one layer split, in CUDA order.
    Split(Vec<GpuMemory>),
    /// Disjoint Linux workers in plan order. Each worker can use one
    /// card or an ordered set of cards sharing a layer split.
    Copies(Vec<Vec<GpuMemory>>),
}

#[derive(Clone, Debug)]
pub struct Evaluation {
    /// Memory available to the backend before per-request margins.
    pub pool_tokens: u64,
    /// Largest window a root chat can use. This is the ranking metric.
    pub largest_single: u64,
    /// Validation and health bounds cover agent-only copies as well.
    pub largest_routable: u64,
    pub window_each: u64,
    pub agent_sequences: u8,
    pub child_window: u64,
    pub free_mib: Option<u64>,
    /// First memory domain. Mac aliases and a single Linux copy each
    /// need only this ledger. Use `domains` with independent copies.
    pub admission: pool::Plan,
    other_domains: Vec<pool::Plan>,
}

impl GpuMemory {
    fn free(&self, shape: LinuxLayout, tokens: u64) -> u64 {
        let n = u64::from(shape.sequences());
        self.available
            .saturating_sub(self.intercept)
            .saturating_sub(self.creep)
            .saturating_sub(n.saturating_mul(self.per_sequence))
            .saturating_sub(tokens.saturating_mul(self.kv_per_token))
            .saturating_sub(
                shape.compute_window(tokens).saturating_mul(
                    self.compute_per_token
                        .saturating_add(n.saturating_mul(self.compute_per_sequence_token)),
                ),
            )
    }
}

fn gpu(copy: &CopySpec, devices: &[GpuMemory]) -> Result<Evaluation, String> {
    if copy.memory != Memory::SsdPle
        || copy.sequences != copy.staged_sequences
        || devices.is_empty()
        || copy
            .devices
            .as_ref()
            .is_some_and(|pin| !pin.iter().eq(devices.iter().map(|gpu| &gpu.device_uuid)))
    {
        return Err("the selected layout needs measurements in the same GPU order".into());
    }
    let shape = LinuxLayout::new(copy.sequences, copy.layout, copy.kv_cache)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut pools = Vec::with_capacity(devices.len());
    for gpu in devices {
        let id = &gpu.device_uuid;
        if id.trim().is_empty()
            || id.trim() != id.as_str()
            || !seen.insert(id.to_ascii_lowercase())
            || copy.kv_cache != gpu.kv_cache
            || gpu.kv_per_token == 0
        {
            return Err("each selected GPU needs its own matching KV measurements".into());
        }
        let pool = shape
            .largest_pool(FULL_CONTEXT_TOKENS, copy.pool_tokens, |tokens| {
                gpu.free(shape, tokens) >= shape.reserve()
            })
            .ok_or_else(|| {
                format!(
                    "GPU {id} cannot keep {MINIMUM_CONTEXT} tokens per sequence and {} MiB free",
                    shape.reserve() / MIB
                )
            })?;
        pools.push(pool);
    }
    let tokens = *pools.iter().min().expect("at least one GPU");
    let n = u64::from(copy.sequences);
    let margin = shape.margin();
    let (layout, single) = match copy.layout {
        Layout::Fixed => (pool::Layout::Fixed, tokens / n),
        Layout::Shared => (pool::Layout::Unified { margin }, tokens - margin),
    };
    let each = (tokens - margin) / n;
    Ok(Evaluation {
        pool_tokens: tokens,
        largest_single: single,
        largest_routable: single,
        window_each: each,
        agent_sequences: copy.sequences,
        child_window: (each / 1024) * 1024,
        free_mib: devices
            .iter()
            .map(|gpu| gpu.free(shape, tokens) / MIB)
            .min(),
        other_domains: Vec::new(),
        admission: pool::Plan::Llama {
            devices: pools,
            sequences: n as usize,
            layout,
            host_cache: false,
        },
    })
}

/// An explicit split promises room for this many equal child windows.
/// Every eligible alias must accept the default. If their costs differ,
/// price the most expensive placement within the live grant limits.
fn mac_child_window(
    plan: &CapacityPlan,
    models: &[MacCopy],
    usable: u64,
    count: usize,
) -> Result<u64, String> {
    let mut slots = Vec::new();
    for (copy, model) in plan.copies.iter().zip(models) {
        if copy.role != Role::Main {
            slots.extend(std::iter::repeat_n(model, model.sequences));
        }
    }
    if count > slots.len() {
        return Err("the child split exceeds the available Mac agent rows".into());
    }
    for window in [524_288, 262_144, ROOT_WINDOW, AGENT_WINDOW, MINIMUM_CONTEXT] {
        if slots.iter().any(|model| model.window < window) {
            continue;
        }
        let charge = |model: &&MacCopy| model.charge(1, window, count > 1);
        slots.sort_unstable_by_key(|model| std::cmp::Reverse(charge(model)));
        if slots.iter().take(count).map(charge).sum::<u128>() <= u128::from(usable) {
            return Ok(window);
        }
    }
    Err("the selected child split cannot fit the minimum Mac window".into())
}

fn mac(plan: &CapacityPlan, memory: &MacMemory) -> Result<Evaluation, String> {
    if plan.copies.len() != memory.copies.len() {
        return Err("each alias needs a measured memory cost".into());
    }
    let mut free = memory.budget;
    let mut models = Vec::new();
    let mut slope = 0;
    for (copy, (mode, model)) in plan.copies.iter().zip(&memory.copies) {
        if copy.memory != *mode
            || copy.kv_cache != KvCache::F16
            || copy.layout != Layout::Shared
            || copy.devices.is_some()
            || model.sequences != model.staged_sequences
            || model.staged_sequences != usize::from(copy.staged_sequences)
            || model.bytes_per_token == 0
            || model.attention_bytes_per_token > model.bytes_per_token
        {
            return Err("the memory mode and staged rows need matching Mac measurements".into());
        }
        free = free.checked_sub(model.weights).ok_or_else(|| {
            format!(
                "the copy needs {} MiB of weights, but only {} MiB remain",
                model.weights / MIB,
                free / MIB
            )
        })?;
        slope = slope.max(model.bytes_per_token);
        let mut model = model.clone();
        model.sequences = copy.sequences.into();
        models.push(model);
    }
    // Convert the domain margin to bytes once. Sizing assumes all copies
    // resident. Admission charges just the aliases actually in use.
    let tokens = plan::round_down(free / slope);
    let multi = models.len() > 1 || models[0].sequences > 1;
    // Throttling admission does not reconfigure the scheduler or its
    // cache writer. Keep the original reserve and fixed costs while
    // pricing concurrent growth at the number of live grants.
    let margin = if models.len() > 1 || plan.stages_rows() {
        1024 + tokens.div_ceil(50)
    } else {
        0
    };
    let usable = tokens.saturating_sub(margin).saturating_mul(slope);
    let fixed = models.iter().fold(0u64, |total, model| {
        total.saturating_add(
            model
                .bytes_per_row
                .saturating_mul(model.staged_sequences as u64),
        )
    });
    let mut single = 0;
    let mut agents = 0u8;
    for (copy, model) in plan.copies.iter().zip(&mut models) {
        let available = usable.saturating_sub(fixed) / model.bytes_per_token;
        model.window = model
            .window
            .min(available)
            .min(FULL_CONTEXT_TOKENS)
            .min(copy.pool_tokens.unwrap_or(u64::MAX));
        if model.window < MINIMUM_CONTEXT {
            return Err(format!(
                "the copy has room for {} tokens, below {MINIMUM_CONTEXT}",
                model.window
            ));
        }
        if copy.role != Role::Agents {
            single = single.max(model.window);
        }
        if copy.role != Role::Main {
            agents = agents
                .checked_add(copy.sequences)
                .ok_or("too many sequences")?;
        }
    }
    // Use the same growth and padding price as live admission.
    let fits = |window| {
        models.iter().all(|model| model.window >= window)
            && models.iter().fold(0u128, |sum, model| {
                sum.saturating_add(model.charge(model.sequences, window, multi))
            }) <= u128::from(usable)
    };
    let each = plan::largest_context(FULL_CONTEXT_TOKENS, fits).unwrap_or(0);
    let child = match plan.sub_agents {
        Some(count) => mac_child_window(plan, &models, usable, usize::from(count))?,
        None if each == 0 => 0,
        None => 1u64 << each.ilog2(),
    };
    Ok(Evaluation {
        pool_tokens: tokens,
        largest_single: single,
        largest_routable: models
            .iter()
            .map(|model| model.window)
            .max()
            .unwrap_or_default(),
        window_each: each,
        agent_sequences: agents,
        child_window: child,
        free_mib: None,
        other_domains: Vec::new(),
        admission: pool::Plan::Mac {
            bytes: memory.budget - free + usable,
            copies: models,
        },
    })
}

/// Reject a plan that can load but cannot serve its simultaneous rows.
pub fn evaluate(plan: &CapacityPlan, memory: &MemoryBudget) -> Result<Evaluation, String> {
    plan.check()?;
    let mut result = match memory {
        MemoryBudget::Mac(memory) => mac(plan, memory)?,
        MemoryBudget::Copies(groups) => copies::evaluate_copies(plan, groups)?,
        MemoryBudget::Gpu(memory) if plan.copies.len() == 1 => {
            gpu(&plan.copies[0], std::slice::from_ref(memory))?
        }
        MemoryBudget::Split(devices) if devices.len() >= 2 && plan.copies.len() == 1 => {
            gpu(&plan.copies[0], devices)?
        }
        MemoryBudget::Gpu(_) | MemoryBudget::Split(_) => {
            return Err("a Linux plan needs one copy and a split needs at least two GPUs".into());
        }
    };
    if result.window_each < MINIMUM_CONTEXT {
        return Err(format!(
            "only {} tokens fit per sequence, below {MINIMUM_CONTEXT}",
            result.window_each
        ));
    }
    // Mac splits already price eligible agent slots, including copies
    // with just one slot. A main-only copy cannot set the child window.
    if let Some(divisor) = plan.sub_agents
        && !matches!(memory, MemoryBudget::Mac(_))
    {
        let requested =
            (result.largest_single / u64::from(divisor) / 1024 * 1024).max(MINIMUM_CONTEXT);
        result.child_window = if matches!(memory, MemoryBudget::Copies(_)) {
            requested.min(result.child_window)
        } else {
            requested
        };
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
