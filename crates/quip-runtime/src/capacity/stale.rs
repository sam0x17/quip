//! Name what changed since a receipt was measured.
//!
//! The receipt's profile holds only a digest of the host's facts. The
//! report written with the same measurement holds the facts themselves, so
//! with it a fingerprint mismatch names the fact, such as `driver 595.91.07 →
//! 600.12.01`. Without a report, as for receipts from fingerprint v1, the
//! change is named `host`.

use super::{
    CapacityProbeReport, CapacityReceipt, CapacityTarget, HostFact, ProfileChanges, ProfileField,
    host::inventory::{split_gpu_token, token_gpu_count},
    host_facts, join_labels,
};
use std::fmt;

/// What a change refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StaleField {
    Profile(ProfileField),
    /// A host fact by its name in [`HostFact::name`].
    HostFact(String),
    /// The GPUs the NVIDIA driver lists, compared as a set, when either
    /// side lists more than one: one change instead of a change per
    /// `gpu.{i}` fact, whose 1-based labels would sit beside the 0-based
    /// indexes other texts use.
    GpusListed,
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
            StaleField::GpusListed => "GPUs listed".into(),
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
            ProfileField::Plan => {
                let label = |revision: &str| {
                    super::plan_token(revision)
                        .and_then(|word| word.strip_prefix("plan:"))
                        .unwrap_or("default")
                        .to_owned()
                };
                changes.push(profile(
                    label(&before.backend_revision),
                    label(&after.backend_revision),
                ));
            }
            ProfileField::Gpus => {
                let measured = report
                    .filter(|report| {
                        report.profile.host == before.host && report.facts_match_profile()
                    })
                    .map(|report| report.host_facts.as_slice());
                let (_, measured_token) = split_gpu_token(&before.backend_revision);
                let (_, current_token) = split_gpu_token(&after.backend_revision);
                let current_used = target.gpus.known().and_then(|set| {
                    let used = match current_token {
                        Some(_) => set.used.clone(),
                        None => set.legacy.clone().into_iter().collect(),
                    };
                    (!used.is_empty()).then_some(used)
                });
                changes.push(profile(
                    gpus_used(measured_token, None, measured),
                    if target.gpus == super::host::GpuFacts::Unknown {
                        "unknown".into()
                    } else {
                        gpus_used(current_token, current_used.as_deref(), Some(current_facts))
                    },
                ));
            }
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

/// The GPUs a profile with the set word `token` uses, for people: their
/// UUID labels from `used` when known, or for a profile without the word
/// the legacy GPU among the host `facts`, and otherwise their count, such
/// as `2 GPUs`. Indexes can change between a measurement and now, so the
/// labels name only UUIDs.
fn gpus_used(token: Option<&str>, used: Option<&[String]>, facts: Option<&[HostFact]>) -> String {
    let labels: Vec<String> = match used {
        Some(used) => used
            .iter()
            .map(|uuid| HostFact::short_gpu_uuid(uuid))
            .collect(),
        None if token.is_none() => facts
            .and_then(legacy_fact)
            .map(|uuid| vec![HostFact::short_gpu_uuid(&uuid)])
            .unwrap_or_default(),
        None => Vec::new(),
    };
    if !labels.is_empty() {
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        return join_labels(&labels);
    }
    match token_gpu_count(token) {
        Some(1) => "1 GPU".into(),
        Some(count) => format!("{count} GPUs"),
        None => "an unknown set of GPUs".into(),
    }
}

/// The GPUs host facts list, as `(uuid, model)` in their fact order.
pub(super) fn listed_gpus(facts: &[HostFact]) -> Vec<(Option<String>, String)> {
    let value = |name: String| {
        facts
            .iter()
            .find(|fact| fact.name == name)
            .map(|fact| fact.value.clone())
    };
    (0..)
        .map_while(|index| {
            let model = value(format!("gpu.{index}.model"))?;
            Some((value(format!("gpu.{index}.uuid")), model))
        })
        .collect()
}

/// The host fingerprint identifies an untagged measurement only if it
/// lists one card. Even an unqualified GPU may have been allowed.
pub(super) fn legacy_fact(facts: &[HostFact]) -> Option<String> {
    match listed_gpus(facts).as_slice() {
        [(uuid, _)] => uuid.clone(),
        _ => None,
    }
}

/// The collapsed `GPUs listed` change, when either side lists more than
/// one GPU and the sets differ: UUID labels, with each GPU's model when
/// the sides list different models.
fn gpus_listed(measured: &[HostFact], current: &[HostFact]) -> Option<StaleChange> {
    let before = listed_gpus(measured);
    let after = listed_gpus(current);
    let set = |gpus: &[(Option<String>, String)]| {
        let mut uuids: Vec<Option<String>> = gpus.iter().map(|(uuid, _)| uuid.clone()).collect();
        uuids.sort();
        uuids
    };
    let models = |gpus: &[(Option<String>, String)]| {
        let mut models: Vec<String> = gpus.iter().map(|(_, model)| model.clone()).collect();
        models.sort();
        models.dedup();
        models
    };
    if set(&before) == set(&after) && models(&before) == models(&after) {
        return None;
    }
    let with_models = models(&before) != models(&after);
    let show = |gpus: &[(Option<String>, String)]| {
        if gpus.is_empty() {
            return "none".to_owned();
        }
        let labels: Vec<String> = gpus
            .iter()
            .map(|(uuid, model)| match uuid {
                Some(uuid) if with_models => {
                    format!("{} ({model})", HostFact::short_gpu_uuid(uuid))
                }
                Some(uuid) => HostFact::short_gpu_uuid(uuid),
                None => model.clone(),
            })
            .collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        join_labels(&labels)
    };
    Some(StaleChange {
        field: StaleField::GpusListed,
        before: show(&before),
        after: show(&after),
    })
}

/// Facts that differ by name, in the measured order and then new facts.
/// When either side lists more than one GPU, the `gpu.{i}` facts read as
/// one `GPUs listed` change where the first of them would be.
fn fact_changes(measured: &[HostFact], current: &[HostFact]) -> Vec<StaleChange> {
    let collapse = listed_gpus(measured).len() > 1 || listed_gpus(current).len() > 1;
    let mut collapsed = collapse.then(|| gpus_listed(measured, current));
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
            if collapse && name.starts_with("gpu.") {
                return collapsed.take().flatten();
            }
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
            host::{GpuFacts, GpuSetFacts},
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
            rows: None,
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
            devices: Vec::new(),
            tensor_split: Vec::new(),
            pipeline: None,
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
            gpus: Default::default(),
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
            gpus: Default::default(),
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
                // A second GPU collapses the per-GPU facts into one change.
                "GPUs listed GPU-0b3c56a1 → GPU-0b3c56a1 and NVIDIA GeForce RTX 4090",
                "driver 595.91.07 → absent",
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
                    ..target.clone()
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

    fn gpu_facts(gpus: &[(&str, &str)]) -> Vec<HostFact> {
        let mut facts = vec![
            HostFact::new("os", "linux"),
            HostFact::new("arch", "x86_64"),
        ];
        for (index, (model, uuid)) in gpus.iter().enumerate() {
            facts.push(HostFact::new(format!("gpu.{index}.model"), *model));
            facts.push(HostFact::new(format!("gpu.{index}.uuid"), *uuid));
        }
        facts.push(HostFact::new("driver", "595.91.07"));
        facts
    }

    const RTX_4090: &str = "NVIDIA GeForce RTX 4090";
    const E97: &str = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";
    const F3A: &str = "GPU-f3a81c52-1d2e-4f7a-9c11-2e5d6f708192";
    const REVISION: &str = "aa16847d7 bin:1 cuda:2 preset:3";

    fn target_on(facts: &[HostFact], revision: &str, gpus: GpuFacts) -> CapacityTarget {
        CapacityTarget {
            profile: linux_profile(facts, revision, "Q3_K_M"),
            configured: 1_048_576,
            model_limit: Some(1_048_576),
            automatic: true,
            fallback: 32_768,
            instances: InstancePolicy::Automatic { max: 1 },
            allow_partial_offload: false,
            gpus,
        }
    }

    fn lines(
        receipt: &CapacityReceipt,
        report: Option<&CapacityProbeReport>,
        target: &CapacityTarget,
        facts: &[HostFact],
    ) -> Vec<String> {
        staleness_with_facts(receipt, report, target, facts)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    /// A change of only the GPU set reads as `GPUs used`, never as a raw
    /// revision, and the preset it changes with is not named twice. The
    /// labels name UUIDs only; a set the receipt names by digest alone is
    /// its count.
    #[test]
    fn a_change_of_gpu_set_reads_as_gpus_used_with_uuid_labels() {
        let both = gpu_facts(&[(RTX_4090, E97), (RTX_4090, F3A)]);
        let legacy = CapacityReceipt::new(
            linux_profile(&both, REVISION, "Q3_K_M"),
            184_320,
            1,
            "probe",
        );
        // An old report lists both cards without naming the one it used.
        let report = report_for(&legacy, both.clone());
        let second = GpuFacts::Known(GpuSetFacts {
            limits: None,
            listed: 2,
            legacy: Some(E97.into()),
            used: vec![F3A.into()],
            memory_total_mib: vec![Some(24_564)],
        });
        let token = second.token().unwrap();
        // The other GPU has another preset in a later build; only the set
        // is named.
        let target = target_on(
            &both,
            &format!("aa16847d7 bin:1 cuda:2 preset:9 {token}"),
            second,
        );
        let changed = ProfileChanges::between(&legacy.profile, &target.profile, target.instances);
        assert!(changed.contains(ProfileField::Gpus));
        assert!(!changed.contains(ProfileField::BackendRevision));
        assert_eq!(
            lines(&legacy, Some(&report), &target, &both),
            ["GPUs used 1 GPU → GPU-f3a81c52…"]
        );
        // Without the report, the receipt's legacy GPU is unknown.
        assert_eq!(
            lines(&legacy, None, &target, &both),
            ["GPUs used 1 GPU → GPU-f3a81c52…"]
        );

        // Back to the legacy GPU: the receipt measured on the other one
        // names its set by count.
        let measured = CapacityReceipt::new(target.profile.clone(), 184_320, 1, "probe");
        let back = target_on(
            &both,
            REVISION,
            GpuFacts::Known(GpuSetFacts {
                limits: None,
                listed: 2,
                legacy: Some(E97.into()),
                used: vec![E97.into()],
                memory_total_mib: vec![Some(24_564)],
            }),
        );
        assert_eq!(
            lines(&measured, None, &back, &both),
            ["GPUs used 1 GPU → GPU-e97ced9a…"]
        );
        // With the same set, a preset change is a revision change.
        let same = target_on(
            &both,
            &target
                .profile
                .backend_revision
                .replace("preset:9", "preset:8"),
            target.gpus.clone(),
        );
        let changed = ProfileChanges::between(&measured.profile, &same.profile, same.instances);
        assert!(changed.contains(ProfileField::BackendRevision));
        assert!(!changed.contains(ProfileField::Gpus));
        // Before the cache is read the host facts cannot identify the card.
        assert_eq!(
            lines(
                &measured,
                None,
                &target_on(&both, REVISION, GpuFacts::Unknown),
                &both
            ),
            ["GPUs used 1 GPU → unknown"]
        );
    }

    /// When either side lists more than one GPU, the per-GPU facts read as
    /// one `GPUs listed` change compared as sets, with models only when
    /// they differ. With at most one GPU on each side, the lines are
    /// today's.
    #[test]
    fn a_second_gpu_reads_as_one_gpus_listed_change() {
        let one = gpu_facts(&[(RTX_4090, E97)]);
        let receipt =
            CapacityReceipt::new(linux_profile(&one, REVISION, "Q3_K_M"), 184_320, 1, "probe");
        let report = report_for(&receipt, one.clone());
        let both = gpu_facts(&[(RTX_4090, E97), (RTX_4090, F3A)]);
        let target = target_on(&both, REVISION, GpuFacts::default());
        assert_eq!(
            lines(&receipt, Some(&report), &target, &both),
            ["GPUs listed GPU-e97ced9a… → GPU-e97ced9a… and GPU-f3a81c52…"]
        );
        // A different model is named with each GPU.
        let mixed = gpu_facts(&[(RTX_4090, E97), ("NVIDIA GeForce GTX 1080", F3A)]);
        let target = target_on(&mixed, REVISION, GpuFacts::default());
        assert_eq!(
            lines(&receipt, Some(&report), &target, &mixed),
            [
                "GPUs listed GPU-e97ced9a… (NVIDIA GeForce RTX 4090) → GPU-e97ced9a… (NVIDIA \
              GeForce RTX 4090) and GPU-f3a81c52… (NVIDIA GeForce GTX 1080)"
            ]
        );
        // The same GPUs in another order are no change: only the memory
        // fact added beside them is.
        let receipt = CapacityReceipt::new(
            linux_profile(&both, REVISION, "Q3_K_M"),
            184_320,
            1,
            "probe",
        );
        let report = report_for(&receipt, both.clone());
        let mut reordered = gpu_facts(&[(RTX_4090, F3A), (RTX_4090, E97)]);
        assert_ne!(reordered, both);
        reordered.push(HostFact::new("memory_gib", "63"));
        let target = target_on(&reordered, REVISION, GpuFacts::default());
        assert_eq!(
            lines(&receipt, Some(&report), &target, &reordered),
            ["memory absent → 63 GiB"]
        );
        // One GPU on each side keeps today's per-fact line.
        let other = gpu_facts(&[(RTX_4090, F3A)]);
        let receipt =
            CapacityReceipt::new(linux_profile(&one, REVISION, "Q3_K_M"), 184_320, 1, "probe");
        let report = report_for(&receipt, one);
        let target = target_on(&other, REVISION, GpuFacts::default());
        assert_eq!(
            lines(&receipt, Some(&report), &target, &other),
            ["GPU UUID GPU-e97ced9a… → GPU-f3a81c52…"]
        );
    }
}
