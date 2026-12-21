//! How many model instances to load.

use super::{
    GIB, GRANULARITY, LinuxLayout, MINIMUM_CONTEXT, mib_floor, mib_round, round_down,
    vram::VramModel,
};
use crate::{
    capacity::{
        CapacityProbeReport, CapacityTarget, InstancePolicy, ProbeAlternative, grouped,
        probe::search::PROBE_VERSION,
    },
    engine::omlx::maximum_instances_for_memory,
};

/// Each instance must keep this many tokens with every instance busy.
pub const INSTANCE_CONTEXT_FLOOR: u64 = 262_144;
/// The Mac's OS reserve, before the 5% margin.
pub const MAC_OS_RESERVE_BYTES: u64 = 16 * GIB;

/// The memory cost of one loaded instance: `R`, its resident bytes, and
/// `s`, its real bytes per context token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstanceCost {
    pub resident_bytes: u64,
    pub bytes_per_token: u64,
    /// Measured by a probe, rather than a planning estimate.
    pub measured: bool,
}

/// Qwen4's 8-bit MLX profile before a probe measures it: 58.4 GiB resident
/// and about 45 KiB per token, estimated from the 103 GiB baseline. A
/// planning estimate.
pub const QWEN4_MAC_INSTANCE_ESTIMATE: InstanceCost = InstanceCost {
    resident_bytes: (584 * GIB).div_ceil(10),
    bytes_per_token: 45 * 1024,
    measured: false,
};

impl InstanceCost {
    /// Cascade's oQ8e weights round up to 32 GiB. Leave 2 GiB for
    /// recurrent state and buffers and budget twice the 6 KiB per
    /// token required by the six attention blocks until measured.
    pub(crate) fn mac_estimate(model: &str) -> Self {
        if model == quip_models::catalog::CASCADE_ID {
            Self {
                resident_bytes: (u64::from(
                    quip_models::catalog::MAC_CASCADE_PROFILE.estimated_resident_memory_gib,
                ) + 2)
                    * GIB,
                bytes_per_token: 12 * 1024,
                measured: false,
            }
        } else {
            QWEN4_MAC_INSTANCE_ESTIMATE
        }
    }

    /// The plan and the daemon start from the same compatible per-instance
    /// cost. A context-only probe can pin a count after resolving the target.
    /// This guides planning only. The probe still checks the chosen size.
    pub(crate) fn for_mac(
        target: &CapacityTarget,
        instances: InstancePolicy,
        memory: u64,
        report: Option<&CapacityProbeReport>,
    ) -> Self {
        let estimate = Self::mac_estimate(&target.profile.model);
        let Some(report) = report else {
            return estimate;
        };
        let profile = &report.profile;
        let decision = &report.decision;
        let count = profile.instances;
        if profile.backend != "omlx"
            || report.probe_version != PROBE_VERSION
            || !report.facts_match_profile()
            || !target.instances.accepts(count)
            || !instances.accepts(count)
            || decision.instances != count
            || decision.parallel != 1
            || decision.ple_ssd_offload != profile.ple_ssd_offload
            || *profile
                != (crate::capacity::CapacityProfile {
                    instances: count,
                    ..target.profile.clone()
                })
        {
            return estimate;
        }
        let Some(cost) = &report.memory_model else {
            return estimate;
        };
        if cost.resident_bytes == 0
            || cost.resident_bytes > memory
            || cost.bytes_per_token == 0
            || cost.bytes_per_token > memory
        {
            return estimate;
        }
        Self {
            resident_bytes: cost.resident_bytes,
            bytes_per_token: cost.bytes_per_token,
            // A report can also contain the estimate used after a bad fit.
            // Only the ordinary count row records whether the slope was fitted.
            measured: report.alternatives.iter().any(|row| {
                row.instances == Some(count) && row.ple_ssd_offload.is_none() && row.measured
            }),
        }
    }
}

/// The memory budget of the oMLX process: total memory less the 16 GiB OS
/// reserve and a 5% margin.
pub fn mac_budget(memory_bytes: u64) -> u64 {
    memory_bytes
        .saturating_sub(MAC_OS_RESERVE_BYTES)
        .saturating_sub(memory_bytes / 20)
}

/// `C_k`: the context each of `instances` instances keeps with all of them
/// running a request at the ceiling, capped at `limit` and rounded down to
/// 4,096 tokens. `None` for no instance, or when the resident copies alone
/// exhaust the budget.
pub fn instance_context(
    instances: u32,
    budget_bytes: u64,
    cost: InstanceCost,
    limit: u64,
) -> Option<u64> {
    if instances == 0 {
        return None;
    }
    let instances = u64::from(instances);
    let room = budget_bytes.checked_sub(instances.checked_mul(cost.resident_bytes)?)?;
    let per_token = instances.checked_mul(cost.bytes_per_token.max(1))?;
    Some(round_down((room / per_token).min(limit))).filter(|tokens| *tokens >= GRANULARITY)
}

/// The instance count and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstancePlan {
    /// The count the rules recommend.
    pub recommended: u32,
    /// The count the profile runs: a pin, or the recommendation.
    pub instances: u32,
    /// Concurrent requests within one instance.
    pub parallel: u32,
    /// The hard upper bound for this host.
    pub maximum: u32,
    pub budget_bytes: Option<u64>,
    /// Each count up to one past the maximum, with its predicted context or
    /// why it is unavailable.
    pub alternatives: Vec<ProbeAlternative>,
    pub reasons: Vec<String>,
}

/// The Mac inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacInstanceInputs {
    pub memory_bytes: u64,
    pub cost: InstanceCost,
    pub model_limit: u64,
    /// The saved instance pin, which the plan reports and never changes.
    pub pinned: Option<u32>,
}

/// The recommended count is the largest `k` up to the 64 GiB-per-instance
/// bound whose `C_k` keeps 262,144 tokens and half of `C_1`.
pub fn plan_mac_instances(inputs: &MacInstanceInputs) -> InstancePlan {
    let maximum = maximum_instances_for_memory(inputs.memory_bytes);
    let budget = mac_budget(inputs.memory_bytes);
    let context = |k: u32| instance_context(k, budget, inputs.cost, inputs.model_limit);
    let single = context(1).unwrap_or(0);
    let passes = |tokens: u64| tokens >= INSTANCE_CONTEXT_FLOOR && tokens >= single / 2;
    let recommended = (1..=maximum)
        .rev()
        .find(|&k| context(k).is_some_and(passes))
        .unwrap_or(maximum.min(1));
    let memory_gib = inputs.memory_bytes / GIB;

    let alternatives = (1..=(maximum + 1).clamp(2, 16))
        .map(|k| {
            let tokens = context(k);
            let reason = if k > maximum {
                Some(format!(
                    "this Mac's {memory_gib} GiB allow at most {maximum} (a 16 GiB OS reserve \
                     and 64 GiB per instance)"
                ))
            } else if tokens.is_none() {
                Some(format!(
                    "{k} resident copies need {} GiB of the {} GiB budget",
                    tenths_gib(u64::from(k) * inputs.cost.resident_bytes),
                    tenths_gib(budget)
                ))
            } else if k != recommended && !tokens.is_some_and(passes) {
                Some(format!(
                    "{} tokens each with every instance busy, below {} or half of {}",
                    grouped(tokens.unwrap_or(0)),
                    grouped(INSTANCE_CONTEXT_FLOOR),
                    grouped(single)
                ))
            } else {
                None
            };
            ProbeAlternative {
                instances: Some(k),
                ple_ssd_offload: None,
                quantization: None,
                available: k <= maximum && tokens.is_some(),
                measured: inputs.cost.measured,
                context_tokens: tokens.filter(|_| k <= maximum),
                reason,
                resident_bytes: None,
            }
        })
        .collect();

    let mut reasons = Vec::new();
    if maximum == 0 {
        reasons.push(format!(
            "Managed oMLX needs at least 96 GiB of unified memory; this Mac has {memory_gib} GiB."
        ));
    } else if maximum == 1 {
        reasons.push(format!(
            "This Mac's {memory_gib} GiB allow one instance: a 16 GiB OS reserve and 64 GiB per \
             instance."
        ));
    } else {
        reasons.push(format!(
            "{recommended} of at most {maximum} instances keep {} tokens each with every \
             instance busy.",
            grouped(context(recommended).unwrap_or(0))
        ));
    }
    if let Some(pin) = inputs.pinned
        && pin != recommended
    {
        reasons.push(format!(
            "Instances are pinned to {pin}, so the probe measures {pin}; the plan recommends \
             {recommended}."
        ));
    }
    if !inputs.cost.measured {
        reasons.push(format!(
            "R ({} GiB) and s ({} KiB per token) are planning estimates until a probe measures \
             them.",
            tenths_gib(inputs.cost.resident_bytes),
            grouped(inputs.cost.bytes_per_token / 1024)
        ));
    }
    InstancePlan {
        recommended,
        instances: inputs.pinned.unwrap_or(recommended),
        parallel: 1,
        maximum,
        budget_bytes: Some(budget),
        alternatives,
        reasons,
    }
}

/// The ordinary Linux probe tests one request on one model copy. `model`
/// and `free_bytes` name the second copy's shortfall when they are known;
/// `context_tokens` is the one instance's predicted ceiling, and `gpus` the
/// GPUs its one copy is split across by layers.
pub fn plan_linux_instances(
    model: Option<&VramModel>,
    free_bytes: Option<u64>,
    context_tokens: Option<u64>,
    gpus: usize,
) -> InstancePlan {
    plan_linux_instances_for(
        model,
        free_bytes,
        context_tokens,
        gpus,
        LinuxLayout::default(),
    )
}

/// Describe concurrency within one copy. The context is the maximum
/// single request window, never the sum of fixed slots.
pub fn plan_linux_instances_for(
    model: Option<&VramModel>,
    free_bytes: Option<u64>,
    context_tokens: Option<u64>,
    gpus: usize,
    worker: LinuxLayout,
) -> InstancePlan {
    let second = match (
        model.filter(|_| worker == LinuxLayout::default()),
        free_bytes,
    ) {
        (Some(model), Some(free)) => format!(
            "A second resident copy needs {} MiB of GPU memory for its weights{} \
             alone; {} MiB would remain after one copy at {} tokens.",
            grouped(mib_round(model.resident_bytes())),
            if model.projector_bytes == 0 {
                ""
            } else {
                " and projector"
            },
            grouped(mib_floor(
                free.saturating_sub(model.predict(MINIMUM_CONTEXT))
            )),
            grouped(MINIMUM_CONTEXT)
        ),
        _ => "A second resident copy would need the GPU memory of a whole second model.".into(),
    };
    let shape = if gpus > 1 {
        format!("One model copy is split by layers across {gpus} GPUs.")
    } else {
        "One model copy uses one GPU.".to_owned()
    };
    let parallel = u32::from(worker.sequences());
    let slots = if model.is_some_and(|model| model.overhead == super::vram::CASCADE_OVERHEAD) {
        "Cascade 3 uses one inference slot (--parallel 1).".to_owned()
    } else if parallel == 1 {
        "The ordinary probe measures one request at a time (--parallel 1). On qualified GPUs with full offload, \
         chats can share a model copy when the model and their context windows fit in VRAM."
            .to_owned()
    } else {
        match worker.layout {
            crate::capacity::elastic::Layout::Shared => format!(
                "{parallel} inference slots share one KV pool with a {}-token margin.",
                grouped(worker.margin())
            ),
            crate::capacity::elastic::Layout::Fixed => {
                format!("{parallel} inference slots each have a fixed context window.")
            }
        }
    };
    let reasons = vec![shape, second.clone(), slots];
    let alternatives = vec![
        ProbeAlternative {
            instances: Some(1),
            ple_ssd_offload: None,
            quantization: None,
            available: context_tokens.is_some(),
            measured: false,
            context_tokens,
            reason: None,
            resident_bytes: None,
        },
        ProbeAlternative {
            instances: Some(2),
            ple_ssd_offload: None,
            quantization: None,
            available: false,
            measured: false,
            context_tokens: None,
            reason: Some(second),
            resident_bytes: None,
        },
    ];
    InstancePlan {
        recommended: 1,
        instances: 1,
        parallel,
        maximum: 1,
        budget_bytes: None,
        alternatives,
        reasons,
    }
}

/// GiB with one decimal, rounded down.
fn tenths_gib(bytes: u64) -> String {
    let tenths = u128::from(bytes) * 10 / u128::from(GIB);
    format!("{}.{}", tenths / 10, tenths % 10)
}
