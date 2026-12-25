//! How managed oMLX holds Qwen4's per-layer embeddings (PLE), and what
//! each memory mode costs on this Mac: as a capacity report measured it, or
//! from the paired benchmark in docs/development.md before a probe has.
//!
//! The settings choose one mode for every instance. Each mode is a
//! resident footprint `R` and the shared per-token cost `s`, so every mode
//! and instance count resolves the way the instance plan resolves counts;
//! a later plan can mix modes per instance from the same costs.

use super::{
    GIB, INSTANCE_CONTEXT_FLOOR, InstanceCost, QWEN4_MAC_INSTANCE_ESTIMATE, instance_context,
    instances::mac_budget_with_reserve,
};
use crate::capacity::{CapacityProbeReport, ProbeAlternative, grouped};
use quip_types::MemoryMode;

/// Qwen4's 8-bit MLX profile with SSD-backed per-layer embeddings before a
/// probe measures it: the paired benchmark's 36.94 GiB loaded footprint,
/// and the resident profile's per-token estimate, which offload does not
/// change.
pub const QWEN4_SSD_PLE_ESTIMATE: InstanceCost = InstanceCost {
    resident_bytes: (3_694 * GIB).div_ceil(100),
    bytes_per_token: QWEN4_MAC_INSTANCE_ESTIMATE.bytes_per_token,
    measured: false,
};

/// About how much slower SSD-backed embeddings generate and read prompts:
/// the paired benchmark measured 5 to 12 percent.
pub const SSD_PLE_SLOWDOWN_PERCENT: u32 = 10;

/// What one memory mode costs for one instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryModeCost {
    pub mode: MemoryMode,
    /// What one instance keeps resident.
    pub resident_bytes: u64,
    /// A probe measured `resident_bytes`, rather than the benchmark.
    pub measured: bool,
    /// The count and context a probe validated in this mode.
    pub validated: Option<(u32, u64)>,
    /// Why a measured mode gives no more context, from the report.
    pub unavailable: Option<String>,
}

impl MemoryModeCost {
    /// The annotation settings show, such as `58.4 GiB, 589,824 tokens
    /// measured`, `36.9 GiB, 1,048,576 measured, ~10% slower` or `36.9
    /// GiB, ~10% slower (benchmark)`.
    pub fn describe(&self) -> String {
        let mut text = format!("{} GiB", tenths(self.resident_bytes));
        match (&self.validated, &self.unavailable) {
            (Some((_, tokens)), _) if self.mode == MemoryMode::SsdPle => {
                text.push_str(&format!(", {} measured", grouped(*tokens)));
            }
            (Some((_, tokens)), _) => {
                text.push_str(&format!(", {} tokens measured", grouped(*tokens)));
            }
            (None, Some(reason)) => text.push_str(&format!(" measured; {reason}")),
            (None, None) if self.measured => text.push_str(" measured"),
            (None, None) => {}
        }
        if self.mode == MemoryMode::SsdPle {
            text.push_str(&format!(", ~{SSD_PLE_SLOWDOWN_PERCENT}% slower"));
        }
        if !self.measured {
            text.push_str(" (benchmark)");
        }
        text
    }

    fn cost(&self, bytes_per_token: u64) -> InstanceCost {
        InstanceCost {
            resident_bytes: self.resident_bytes,
            bytes_per_token,
            measured: self.measured,
        }
    }
}

/// Resident and SSD-backed embeddings for managed oMLX. A mode `report`
/// measured takes its footprint and validated ceiling from it, the
/// decision's mode at `measured_tokens`, the ceiling of the receipt that
/// applies; any other mode takes the benchmark's footprint.
pub fn memory_mode_costs(
    report: Option<&CapacityProbeReport>,
    measured_tokens: Option<u64>,
) -> [MemoryModeCost; 2] {
    [MemoryMode::Resident, MemoryMode::SsdPle].map(|mode| {
        let offload = mode == MemoryMode::SsdPle;
        let benchmark = MemoryModeCost {
            mode,
            resident_bytes: if offload {
                QWEN4_SSD_PLE_ESTIMATE.resident_bytes
            } else {
                QWEN4_MAC_INSTANCE_ESTIMATE.resident_bytes
            },
            measured: false,
            validated: None,
            unavailable: None,
        };
        let Some(report) = report else {
            return benchmark;
        };
        if report.decision.ple_ssd_offload == offload {
            let Some(model) = &report.memory_model else {
                return benchmark;
            };
            return MemoryModeCost {
                resident_bytes: model.resident_bytes,
                measured: true,
                validated: Some((
                    report.decision.instances,
                    measured_tokens.unwrap_or(report.decision.context_tokens),
                )),
                ..benchmark
            };
        }
        let measured = report
            .alternatives
            .iter()
            .filter(|alternative| alternative.ple_ssd_offload == Some(offload))
            .find(|alternative| alternative.measured && alternative.resident_bytes.is_some());
        match measured {
            Some(alternative) => MemoryModeCost {
                resident_bytes: alternative.resident_bytes.unwrap_or_default(),
                measured: true,
                validated: validated(alternative, report.decision.instances),
                unavailable: (!alternative.available)
                    .then(|| alternative.reason.clone())
                    .flatten(),
                ..benchmark
            },
            None => benchmark,
        }
    })
}

fn validated(alternative: &ProbeAlternative, run_instances: u32) -> Option<(u32, u64)> {
    alternative.is_validated().then(|| {
        (
            alternative.instances.unwrap_or(run_instances),
            alternative.context_tokens.unwrap_or_default(),
        )
    })
}

/// Why `quip doctor` suggests SSD-backed embeddings for a resident report:
/// memory limits the resident ceiling below `model_limit` and offload
/// raises it, or another instance fits only with offload. The numbers are
/// the report's where it measured offload and the benchmark's otherwise,
/// labelled as such. A validated offload ceiling counts as measured only
/// while `offload_candidate` says the run's candidate for it still applies,
/// so a switch uses it; otherwise the ceiling is predicted from the
/// measured footprint. `None` when offload is on or would not help.
pub fn ssd_ple_suggestion(
    report: &CapacityProbeReport,
    measured_tokens: u64,
    memory_bytes: Option<u64>,
    model_limit: u64,
    offload_candidate: bool,
) -> Option<String> {
    if report.decision.ple_ssd_offload || !report.profile.supports_ple_offload() {
        return None;
    }
    let [_, mut offload] = memory_mode_costs(Some(report), Some(measured_tokens));
    if !offload_candidate {
        offload.validated = None;
    }
    if offload.unavailable.is_some() {
        return None;
    }
    let bytes_per_token = report
        .memory_model
        .as_ref()
        .map_or(QWEN4_SSD_PLE_ESTIMATE.bytes_per_token, |model| {
            model.bytes_per_token
        });
    let instances = report.decision.instances;
    let reserve = report
        .conditions
        .os_reserve_percent
        .unwrap_or(crate::settings::ManagedOmlxSettings::DEFAULT_OS_RESERVE_PERCENT);
    let budget = memory_bytes.map(|bytes| mac_budget_with_reserve(bytes, reserve));
    let predicted = |count: u32| {
        budget.and_then(|budget| {
            instance_context(count, budget, offload.cost(bytes_per_token), model_limit)
        })
    };
    let source = if offload.validated.is_some() {
        "measured"
    } else if offload.measured {
        "predicted from the measured footprint"
    } else {
        "benchmark estimate"
    };
    let how = "choose Model memory in /settings or run `quip settings set \
               execution.qwen4_ple_ssd_offload true`";
    let slower = format!("about {SSD_PLE_SLOWDOWN_PERCENT}% slower");

    // A larger context at the same count.
    let larger = match offload.validated {
        Some((count, tokens)) if count == instances => Some(tokens),
        _ => predicted(instances),
    };
    if measured_tokens < model_limit
        && let Some(tokens) = larger.filter(|tokens| *tokens > measured_tokens)
    {
        return Some(format!(
            "Memory limits the resident ceiling of {} tokens; SSD-backed embeddings keep {} GiB \
             per instance resident instead of {} GiB and allow {} tokens ({source}), {slower}: \
             {how}.",
            grouped(measured_tokens),
            tenths(offload.resident_bytes),
            tenths(
                report
                    .memory_model
                    .as_ref()
                    .map_or(QWEN4_MAC_INSTANCE_ESTIMATE.resident_bytes, |model| {
                        model.resident_bytes
                    })
            ),
            grouped(tokens)
        ));
    }
    // Another instance that fits only with offload.
    let next = instances.checked_add(1)?;
    if memory_bytes.is_some_and(|bytes| {
        next > crate::engine::omlx::maximum_instances_for_reserve(bytes, reserve)
    }) {
        return None;
    }
    let resident_fits = report
        .alternatives
        .iter()
        .filter(|alternative| alternative.ple_ssd_offload.is_none())
        .find(|alternative| alternative.instances == Some(next))
        .is_some_and(|alternative| alternative.available && alternative.reason.is_none());
    let offload_next = report
        .alternatives
        .iter()
        .filter(|alternative| alternative.ple_ssd_offload == Some(true))
        .find(|alternative| alternative.instances == Some(next))
        .map_or_else(
            || predicted(next),
            |alternative| alternative.context_tokens.filter(|_| alternative.available),
        );
    if !resident_fits
        && let Some(tokens) = offload_next.filter(|tokens| *tokens >= INSTANCE_CONTEXT_FLOOR)
    {
        let source = if offload.measured {
            "predicted from the measured footprint"
        } else {
            "benchmark estimate"
        };
        return Some(format!(
            "{next} instances fit only with SSD-backed embeddings, at {} tokens each ({source}), \
             {slower}: {how}.",
            grouped(tokens)
        ));
    }
    None
}

fn tenths(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / GIB as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::{
        CAPACITY_RECORD_SCHEMA_VERSION, CapacityProfile, MemoryModel, ProbeConditions,
        ProbeDecision,
    };

    fn report(alternatives: Vec<ProbeAlternative>) -> CapacityProbeReport {
        CapacityProbeReport {
            rows: None,
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: "run".into(),
            probe_version: 1,
            build: "quip test".into(),
            measured_at_ms: 1,
            duration_ms: 1,
            profile: CapacityProfile {
                host: "sha256:host".into(),
                backend: "omlx".into(),
                backend_revision: "omlx".into(),
                model: "qwen4-abliterated".into(),
                weights: "weights".into(),
                instances: 1,
                ple_ssd_offload: false,
            },
            host_facts: Vec::new(),
            conditions: ProbeConditions::default(),
            steps: Vec::new(),
            memory_model: Some(MemoryModel {
                resident_bytes: (584 * GIB).div_ceil(10),
                bytes_per_token: 45 * 1024,
                guard_bytes_per_token: None,
            }),
            vram_model: None,
            decision: ProbeDecision {
                context_tokens: 589_824,
                output_tokens: 32_768,
                instances: 1,
                parallel: 1,
                quantization: None,
                ple_ssd_offload: false,
                limited_by: "memory".into(),
                reasons: Vec::new(),
            },
            alternatives,
            quantizations: Vec::new(),
            devices: Vec::new(),
            tensor_split: Vec::new(),
            pipeline: None,
        }
    }

    fn offload(instances: u32, tokens: Option<u64>, measured: bool) -> ProbeAlternative {
        ProbeAlternative {
            instances: Some(instances),
            ple_ssd_offload: Some(true),
            quantization: None,
            available: tokens.is_some(),
            measured,
            context_tokens: tokens,
            reason: None,
            resident_bytes: Some((3_694 * GIB).div_ceil(100)),
        }
    }

    #[test]
    fn annotations_come_from_the_report_or_the_labelled_benchmark() {
        let [resident, ssd] = memory_mode_costs(None, None);
        assert_eq!(resident.describe(), "58.4 GiB (benchmark)");
        assert_eq!(ssd.describe(), "36.9 GiB, ~10% slower (benchmark)");

        let measured = report(vec![
            offload(1, Some(1_048_576), true),
            offload(2, Some(372_736), false),
        ]);
        let [resident, ssd] = memory_mode_costs(Some(&measured), Some(589_824));
        assert_eq!(resident.describe(), "58.4 GiB, 589,824 tokens measured");
        assert_eq!(resident.validated, Some((1, 589_824)));
        assert_eq!(ssd.describe(), "36.9 GiB, 1,048,576 measured, ~10% slower");
        assert_eq!(ssd.validated, Some((1, 1_048_576)));

        // A report that did not measure offload annotates it from the
        // benchmark.
        let resident_only = report(Vec::new());
        let [_, ssd] = memory_mode_costs(Some(&resident_only), Some(589_824));
        assert!(!ssd.measured && ssd.validated.is_none());
        assert_eq!(ssd.describe(), "36.9 GiB, ~10% slower (benchmark)");
    }

    #[test]
    fn doctor_never_suggests_an_unavailable_or_over_budget_ssd_copy() {
        let suggestion = |report: &CapacityProbeReport| {
            ssd_ple_suggestion(report, 1_048_576, Some(160 * GIB), 1_048_576, false)
        };
        let mut measured = report(Vec::new());
        measured.decision.context_tokens = 1_048_576;
        // The footprint estimate fits two SSD copies in 120 GiB, but the
        // engine requires 64 GiB per copy even with embeddings offloaded.
        assert_eq!(suggestion(&measured), None);
        measured.conditions.os_reserve_percent = Some(20);
        assert!(suggestion(&measured).is_some());
        measured.alternatives.push(offload(2, None, false));
        assert_eq!(suggestion(&measured), None);
    }

    #[test]
    fn doctor_suggests_offload_when_memory_limits_the_resident_ceiling() {
        let measured = report(vec![offload(1, Some(1_048_576), true)]);
        let suggestion =
            ssd_ple_suggestion(&measured, 589_824, Some(128 * GIB), 1_048_576, true).unwrap();
        assert_eq!(
            suggestion,
            "Memory limits the resident ceiling of 589,824 tokens; SSD-backed embeddings keep \
             36.9 GiB per instance resident instead of 58.4 GiB and allow 1,048,576 tokens \
             (measured), about 10% slower: choose Model memory in /settings or run `quip \
             settings set execution.qwen4_ple_ssd_offload true`."
        );
        // Once its candidate no longer applies, a switch runs at the
        // fallback until a probe, so the ceiling is only a prediction.
        let expired =
            ssd_ple_suggestion(&measured, 589_824, Some(128 * GIB), 1_048_576, false).unwrap();
        assert!(
            expired.contains("(predicted from the measured footprint)"),
            "{expired}"
        );
        assert!(!expired.contains("(measured)"), "{expired}");
        // Without an offload measurement the benchmark predicts it.
        let unmeasured = report(Vec::new());
        let suggestion =
            ssd_ple_suggestion(&unmeasured, 589_824, Some(128 * GIB), 1_048_576, false).unwrap();
        assert!(suggestion.contains("(benchmark estimate)"), "{suggestion}");
        // At the model limit, a second instance that fits only with offload.
        let mut second = report(vec![ProbeAlternative {
            instances: Some(2),
            ple_ssd_offload: None,
            quantization: None,
            available: false,
            measured: true,
            context_tokens: None,
            reason: Some("2 resident copies need 116.8 GiB of the 179.2 GiB budget".into()),
            resident_bytes: None,
        }]);
        second.decision.context_tokens = 1_048_576;
        let suggestion =
            ssd_ple_suggestion(&second, 1_048_576, Some(256 * GIB), 1_048_576, false).unwrap();
        assert!(
            suggestion.starts_with("2 instances fit only with SSD-backed embeddings, at "),
            "{suggestion}"
        );
        // Offload already on, or a ceiling at the model limit with no room
        // for another instance, suggests nothing.
        let mut on = report(Vec::new());
        on.decision.ple_ssd_offload = true;
        assert_eq!(
            ssd_ple_suggestion(&on, 589_824, Some(128 * GIB), 1_048_576, false),
            None
        );
        assert_eq!(
            ssd_ple_suggestion(
                &report(Vec::new()),
                1_048_576,
                Some(96 * GIB),
                1_048_576,
                false
            ),
            None
        );
    }
}
