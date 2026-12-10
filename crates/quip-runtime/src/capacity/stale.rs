//! Name what changed since a receipt was measured.
//!
//! The receipt's profile holds only a digest of the host's facts. The
//! report written with the same measurement holds the facts themselves, so
//! with it a fingerprint mismatch names the fact, such as `driver 595.91.07 →
//! 600.12.01`. Without a report, as for receipts from fingerprint v1, the
//! change is named `host`.

use super::{
    CapacityProbeReport, CapacityReceipt, CapacityTarget, HostFact, ProfileChanges, ProfileField,
    host_facts,
};
use std::fmt;

/// What a change refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StaleField {
    Profile(ProfileField),
    /// A host fact by its name in [`HostFact::name`].
    HostFact(String),
}

/// One difference between a receipt's profile and the current target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleChange {
    pub field: StaleField,
    pub before: String,
    pub after: String,
}

impl StaleChange {
    /// The changed field for people, such as `driver` or `weights tier`.
    pub fn label(&self) -> String {
        match &self.field {
            StaleField::Profile(field) => field.label().into(),
            StaleField::HostFact(name) => HostFact::label(name),
        }
    }
}

/// `driver 595.91.07 → 600.12.01`.
impl fmt::Display for StaleChange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} {} → {}",
            self.label(),
            self.before,
            self.after
        )
    }
}

/// The changes that make `receipt` stale for `target`, in profile order.
/// `report` is the report written with the receipt, when one exists; it
/// lets a host change name the facts that differ from this host's.
pub fn staleness(
    receipt: &CapacityReceipt,
    report: Option<&CapacityProbeReport>,
    target: &CapacityTarget,
) -> Vec<StaleChange> {
    staleness_with_facts(receipt, report, target, &host_facts())
}

/// [`staleness`] against `current_facts` instead of this host's facts now.
pub fn staleness_with_facts(
    receipt: &CapacityReceipt,
    report: Option<&CapacityProbeReport>,
    target: &CapacityTarget,
    current_facts: &[HostFact],
) -> Vec<StaleChange> {
    let before = &receipt.profile;
    let after = &target.profile;
    let changed = ProfileChanges::between(before, after, target.instances);
    let mut changes = Vec::new();
    for field in changed.fields() {
        let profile = |before: String, after: String| StaleChange {
            field: StaleField::Profile(field),
            before,
            after,
        };
        match field {
            ProfileField::Host => {
                let facts = report
                    .filter(|report| {
                        report.profile.host == before.host && report.facts_match_profile()
                    })
                    .map(|report| fact_changes(&report.host_facts, current_facts))
                    .unwrap_or_default();
                if facts.is_empty() {
                    changes.push(profile(short(&before.host), short(&after.host)));
                } else {
                    changes.extend(facts);
                }
            }
            ProfileField::Backend => {
                changes.push(profile(before.backend.clone(), after.backend.clone()));
            }
            ProfileField::BackendRevision => changes.push(profile(
                before.backend_revision.clone(),
                after.backend_revision.clone(),
            )),
            ProfileField::Model => changes.push(profile(before.model.clone(), after.model.clone())),
            ProfileField::Weights => {
                changes.push(profile(before.weights.clone(), after.weights.clone()));
            }
            ProfileField::WeightsTier => {
                let tier = |weights: &str| {
                    weights
                        .rsplit_once(':')
                        .map_or(weights, |(_, tier)| tier)
                        .to_owned()
                };
                changes.push(profile(tier(&before.weights), tier(&after.weights)));
            }
            ProfileField::Instances => changes.push(profile(
                before.instances.to_string(),
                target.instances.describe(),
            )),
            ProfileField::PleSsdOffload => {
                let mode = |offload: bool| if offload { "on" } else { "off" }.to_owned();
                changes.push(profile(
                    mode(before.ple_ssd_offload),
                    mode(after.ple_ssd_offload),
                ));
            }
        }
    }
    changes
}

/// Facts that differ by name, in the measured order and then new facts.
fn fact_changes(measured: &[HostFact], current: &[HostFact]) -> Vec<StaleChange> {
    let value = |facts: &[HostFact], name: &str| {
        facts
            .iter()
            .find(|fact| fact.name == name)
            .map(|fact| fact.value.clone())
    };
    let mut names: Vec<&str> = measured.iter().map(|fact| fact.name.as_str()).collect();
    for fact in current {
        if !names.contains(&fact.name.as_str()) {
            names.push(&fact.name);
        }
    }
    names
        .into_iter()
        .filter_map(|name| {
            let before = value(measured, name);
            let after = value(current, name);
            (before != after).then(|| {
                let show = |value: Option<String>| {
                    value.map_or_else(
                        || "absent".to_owned(),
                        |value| HostFact::display_value(name, &value),
                    )
                };
                StaleChange {
                    field: StaleField::HostFact(name.to_owned()),
                    before: show(before),
                    after: show(after),
                }
            })
        })
        .collect()
}

/// `sha256:0123abcd…` for a fingerprint without its facts.
pub(super) fn short(digest: &str) -> String {
    match digest.get(..15) {
        Some(prefix) if digest.len() > 15 => format!("{prefix}…"),
        _ => digest.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            CAPACITY_RECORD_SCHEMA_VERSION, CapacityProfile, InstancePolicy, ProbeDecision,
            fingerprint,
        },
        *,
    };

    fn facts(driver: &str) -> Vec<HostFact> {
        vec![
            HostFact::new("os", "linux"),
            HostFact::new("arch", "x86_64"),
            HostFact::new("memory_gib", "63"),
            HostFact::new("gpu.0.model", "NVIDIA GeForce RTX 4090"),
            HostFact::new("gpu.0.uuid", "GPU-0b3c56a1"),
            HostFact::new("driver", driver),
        ]
    }

    fn linux_profile(facts: &[HostFact], revision: &str, tier: &str) -> CapacityProfile {
        CapacityProfile {
            host: fingerprint(facts),
            backend: "llama.cpp".into(),
            backend_revision: revision.into(),
            model: "qwen4-standard".into(),
            weights: format!("fixture/qwen4-gguf@0123:{tier}"),
            instances: 1,
            ple_ssd_offload: false,
        }
    }

    fn report_for(receipt: &CapacityReceipt, facts: Vec<HostFact>) -> CapacityProbeReport {
        CapacityProbeReport {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: "01run".into(),
            probe_version: 1,
            build: "quip 0.1.0 (0123456789ab)".into(),
            measured_at_ms: receipt.measured_at_ms,
            duration_ms: 1,
            profile: receipt.profile.clone(),
            host_facts: facts,
            conditions: Default::default(),
            steps: Vec::new(),
            memory_model: None,
            vram_model: None,
            decision: ProbeDecision {
                context_tokens: receipt.context_tokens,
                output_tokens: 23_040,
                instances: 1,
                parallel: 1,
                quantization: Some("Q3_K_M".into()),
                ple_ssd_offload: false,
                limited_by: "free VRAM reserve".into(),
                reasons: Vec::new(),
            },
            alternatives: Vec::new(),
            quantizations: Vec::new(),
        }
    }

    #[test]
    fn the_diff_names_the_driver_instances_backend_revision_and_weights_tier() {
        let measured_facts = facts("595.91.07");
        let receipt = CapacityReceipt::new(
            linux_profile(&measured_facts, "aa16847d7 bin:1 cuda:2 preset:3", "Q3_K_M"),
            184_320,
            1_796_774_400_000,
            "quip-probe v1",
        );
        let report = report_for(&receipt, measured_facts);
        let current_facts = facts("600.12.01");
        let target = CapacityTarget {
            profile: linux_profile(&current_facts, "aa16847d7 bin:1 cuda:2 preset:4", "Q4_K_M"),
            configured: 32_768,
            model_limit: Some(1_048_576),
            automatic: true,
            fallback: 32_768,
            instances: InstancePolicy::Pinned(2),
            allow_partial_offload: false,
        };
        let changes = staleness_with_facts(&receipt, Some(&report), &target, &current_facts);
        let labels: Vec<String> = changes.iter().map(StaleChange::label).collect();
        assert_eq!(
            labels,
            ["driver", "backend revision", "weights tier", "instances"]
        );
        let lines: Vec<String> = changes.iter().map(ToString::to_string).collect();
        assert_eq!(
            lines,
            [
                "driver 595.91.07 → 600.12.01",
                "backend revision aa16847d7 bin:1 cuda:2 preset:3 → aa16847d7 bin:1 cuda:2 \
                 preset:4",
                "weights tier Q3_K_M → Q4_K_M",
                "instances 1 → 2",
            ]
        );

        // Without the report, or with a report from another measurement,
        // only the fingerprint is known.
        for report in [None, Some(report_for(&receipt, facts("1.0")))] {
            let changes = staleness_with_facts(&receipt, report.as_ref(), &target, &current_facts);
            assert_eq!(changes[0].field, StaleField::Profile(ProfileField::Host));
            assert!(changes[0].before.starts_with("sha256:"), "{:?}", changes[0]);
            assert!(changes[0].to_string().starts_with("host sha256:"));
        }
    }

    #[test]
    fn host_facts_that_appear_or_disappear_and_other_profile_fields_are_named() {
        let measured_facts = facts("595.91.07");
        let receipt = CapacityReceipt::new(
            linux_profile(&measured_facts, "rev", "Q3_K_M"),
            184_320,
            1,
            "probe",
        );
        let report = report_for(&receipt, measured_facts.clone());
        let mut current_facts = measured_facts;
        current_facts.retain(|fact| fact.name != "driver");
        current_facts.push(HostFact::new("gpu.1.model", "NVIDIA GeForce RTX 4090"));
        current_facts[2].value = "125".into();
        let target = CapacityTarget {
            profile: CapacityProfile {
                host: fingerprint(&current_facts),
                weights: "other/repo@4567:Q3_K_M".into(),
                ple_ssd_offload: true,
                ..receipt.profile.clone()
            },
            configured: 32_768,
            model_limit: None,
            automatic: true,
            fallback: 32_768,
            instances: InstancePolicy::Automatic { max: 4 },
            allow_partial_offload: false,
        };
        let lines: Vec<String> =
            staleness_with_facts(&receipt, Some(&report), &target, &current_facts)
                .iter()
                .map(ToString::to_string)
                .collect();
        assert_eq!(
            lines,
            [
                "memory 63 GiB → 125 GiB",
                "driver 595.91.07 → absent",
                "GPU 2 absent → NVIDIA GeForce RTX 4090",
                "weights fixture/qwen4-gguf@0123:Q3_K_M → other/repo@4567:Q3_K_M",
                "PLE SSD offload off → on",
            ]
        );
        // An automatic count accepts the measured one, so it is not named.
        assert!(
            staleness_with_facts(
                &receipt,
                None,
                &CapacityTarget {
                    profile: receipt.profile.clone(),
                    ..target
                },
                &current_facts
            )
            .is_empty()
        );

        // A replaced GPU is named by the first digits of each UUID.
        let mut replaced = facts("595.91.07");
        replaced[4].value = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591".into();
        let mut swapped = replaced.clone();
        swapped[4].value = "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192".into();
        let receipt = CapacityReceipt::new(
            linux_profile(&replaced, "rev", "Q3_K_M"),
            184_320,
            1,
            "probe",
        );
        let report = report_for(&receipt, replaced);
        let target = CapacityTarget {
            profile: linux_profile(&swapped, "rev", "Q3_K_M"),
            ..target
        };
        let lines: Vec<String> = staleness_with_facts(&receipt, Some(&report), &target, &swapped)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(lines, ["GPU UUID GPU-e97ced9a… → GPU-0b3c56a1…"]);
    }
}
