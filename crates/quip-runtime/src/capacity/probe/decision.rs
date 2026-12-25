//! From a measurement to the receipt, the report and any proposal
//! (design sections 4.4, 4.5, 6.1 and 6.2).

use super::{measure::ProbeResult, search::PROBE_VERSION};
use crate::capacity::{
    CAPACITY_RECORD_SCHEMA_VERSION, CapacityProbeReport, CapacityProfile, CapacityReceipt,
    CapacityTarget, HostFact, InstancePolicy, ProbeAlternative, ProbeDecision, ProbeStep, grouped,
};
use quip_types::TimestampMs;

/// The most bytes a receipt's method holds.
pub const MAX_METHOD_BYTES: usize = 1_024;
/// The most bytes of a step's detail, a reason or a limit in a report, and
/// of an error a run's detail quotes.
pub const MAX_DETAIL_BYTES: usize = 512;
/// The most bytes of a run's detail in `probe-run.json` and its outcome.
pub const MAX_RUN_DETAIL_BYTES: usize = 2_048;
/// The most steps a report keeps: the last ones.
const MAX_REPORT_STEPS: usize = 64;

/// What a run decided.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub receipt: CapacityReceipt,
    /// Receipts for the alternatives validated at their own profile, such
    /// as PLE SSD offload measured beside the resident profile: candidates
    /// a settings change can apply without measuring again.
    pub alternatives: Vec<CapacityReceipt>,
    pub report: CapacityProbeReport,
    /// A change to a pinned setting the probe recommends and never makes.
    pub proposal: Option<String>,
}

/// `quip-probe v1 <backend and mode> k=<instances>: <summary>; quip
/// <build>; run <id>`, adding that concurrent peaks are modeled for
/// several instances. Control characters become spaces, and the text is
/// cut at a character boundary to at most 1,024 bytes.
pub fn receipt_method(label: &str, instances: u32, summary: &str, run_id: &str) -> String {
    let mut method = format!("quip-probe v{PROBE_VERSION} {label} k={instances}: {summary}");
    if instances > 1 {
        method.push_str(", concurrent peaks modeled");
    }
    // The build identity reads `quip <version> (<commit>)`.
    method.push_str(&format!("; {}; run {run_id}", crate::build_identity()));
    record_text(&method, MAX_METHOD_BYTES)
}

/// `text` as a record keeps it: control characters become spaces, and it
/// is cut at a character boundary to at most `max` bytes. A record refuses
/// either, so free text is passed through this before it is written.
pub fn record_text(text: &str, max: usize) -> String {
    let mut clean: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if clean.len() > max {
        let mut end = max;
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        clean.truncate(end);
    }
    clean
}

/// A report line of free text, cleaned and cut.
fn line(text: &str) -> String {
    record_text(text, MAX_DETAIL_BYTES)
}

/// The receipt for the measured profile with the chosen instance count, the
/// report, and what a pin keeps from applying.
pub fn decide(
    target: &CapacityTarget,
    host_facts: &[HostFact],
    result: &ProbeResult,
    run_id: &str,
    measured_at_ms: TimestampMs,
    duration_ms: u64,
) -> Decision {
    debug_assert_eq!(
        result.ple_ssd_offload, target.profile.ple_ssd_offload,
        "a probe measures the profile's own PLE SSD offload"
    );
    let mut profile = target.profile.clone();
    profile.instances = result.instances;
    let receipt = CapacityReceipt::new(
        profile.clone(),
        result.context_tokens,
        measured_at_ms,
        receipt_method(
            &result.method_label,
            result.instances,
            &result.method_summary,
            run_id,
        ),
    );
    let skipped = result.steps.len().saturating_sub(MAX_REPORT_STEPS);
    let mut report = CapacityProbeReport {
        rows: None,
        schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
        run_id: run_id.into(),
        probe_version: PROBE_VERSION,
        build: crate::build_identity().to_string(),
        measured_at_ms,
        duration_ms,
        profile,
        host_facts: host_facts.to_vec(),
        conditions: result.conditions.clone(),
        steps: result.steps[skipped..]
            .iter()
            .map(|step| ProbeStep {
                detail: step.detail.as_deref().map(line),
                ..step.clone()
            })
            .collect(),
        memory_model: result.memory_model.clone(),
        vram_model: result.vram_model.clone(),
        decision: ProbeDecision {
            context_tokens: result.context_tokens,
            output_tokens: result.output_tokens,
            instances: result.instances,
            parallel: 1,
            quantization: result.quantization.clone(),
            ple_ssd_offload: result.ple_ssd_offload,
            limited_by: line(&result.limited_by),
            reasons: result.reasons.iter().map(|reason| line(reason)).collect(),
        },
        alternatives: result
            .alternatives
            .iter()
            .map(|alternative| ProbeAlternative {
                reason: alternative.reason.as_deref().map(line),
                ..alternative.clone()
            })
            .collect(),
        quantizations: result.quantizations.clone(),
        devices: result
            .split
            .as_ref()
            .map_or_else(Vec::new, |split| split.devices.clone()),
        tensor_split: result
            .split
            .as_ref()
            .map_or_else(Vec::new, |split| split.tensor_split.clone()),
        pipeline: result.split.as_ref().map(|split| split.pipeline),
    };
    report.finish_usage();
    let alternatives = result
        .alternatives
        .iter()
        .filter(|alternative| alternative.is_validated())
        .filter_map(|alternative| {
            let ple_ssd_offload = alternative
                .ple_ssd_offload
                .filter(|offload| *offload != result.ple_ssd_offload)?;
            let instances = alternative.instances?;
            let profile = CapacityProfile {
                instances,
                ple_ssd_offload,
                ..report.profile.clone()
            };
            let label = if ple_ssd_offload {
                "omlx offload"
            } else {
                "omlx resident"
            };
            let context_tokens = alternative.context_tokens?;
            Some(CapacityReceipt::new(
                profile,
                context_tokens,
                measured_at_ms,
                receipt_method(
                    label,
                    instances,
                    &format!(
                        "validated {context_tokens} as an alternative to the {} profile",
                        if result.ple_ssd_offload {
                            "offload"
                        } else {
                            "resident"
                        }
                    ),
                    run_id,
                ),
            ))
        })
        .collect();
    Decision {
        receipt,
        alternatives,
        report,
        proposal: proposal(target, result),
    }
}

/// What the pins keep from applying, for the client to offer.
fn proposal(target: &CapacityTarget, result: &ProbeResult) -> Option<String> {
    let mut lines = Vec::new();
    if !target.automatic && target.configured != result.context_tokens {
        lines.push(format!(
            "context_tokens is pinned to {}; the probe validated {}. Remove the pin to use the \
             measured ceiling.",
            grouped(target.configured),
            grouped(result.context_tokens)
        ));
    }
    if let InstancePolicy::Pinned(count) = target.instances
        && count != result.recommended_instances
    {
        lines.push(format!(
            "instances is pinned to {count}; the probe recommends {}. Remove the pin to let the \
             probe choose.",
            result.recommended_instances
        ));
    }
    (!lines.is_empty()).then(|| lines.join(" "))
}
