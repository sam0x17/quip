//! Decode validation on one running Linux worker.

use super::{LinuxProbeInputs, SplitGpu, record_answer};
use crate::{
    capacity::{
        CapacityProfile, PlacementSignal, PlacementVerdict, ProbeDeviceMemory, ProbeStep,
        ProbeStepKind, ProbeStepOutcome, grouped,
        host::{LLAMA_GPU, gpu::valid_uuid, inventory::set_token},
        plan::{
            MINIMUM_CONTEXT, PipelineMode, ProjectorPlacement, QWEN4_B13085_OVERHEAD, SplitDevice,
            VramModel,
        },
        probe::{
            Answer, RECALL_OUTPUT_TOKENS, SIZING_WINDOW_TOKENS,
            measure::WARMUP_FILLER_TOKENS,
            search::{DECODE_RATIO_PERCENT, VALIDATION_MARGIN_TOKENS, decode_holds},
        },
        short_digest,
    },
    engine::{
        linux_provision,
        llama::{GpuLayout, capacity_preset_digest},
    },
};
use quip_models::catalog::{TierFileRole, catalog_entry, linux_setup_tier};

// Both 260,072-input requests on 2026-12-12 kept over 80% of short
// decode. Keep the 75% test through the 262,144 window. Above it, charge
// 9 ns per extra input token per generated token. The five paired runs
// measured 7.44–8.24 ns from the change in the reciprocal of decode rate.
const ANCHOR: u64 = 262_144;
const SECONDS_PER_INPUT: f64 = 9e-9;
pub(super) const METHOD: &str = ", split decode v1 (75% through 262144, then +9 ns/input token)";

/// These pins stand independently of the current catalog and launch
/// defaults. A new build with a matching new receipt still needs review.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Build<'a> {
    source: &'a str,
    binary: &'a str,
    cuda: &'a str,
    preset: &'a str,
    repository: &'a str,
    revision: &'a str,
    weights: Option<&'a str>,
    projector: Option<&'a str>,
}

const QUALIFIED: Build<'static> = Build {
    source: "aa16847d7c49c1094d076dc8e1cdd2413b485a98",
    binary: "808b57a7a151aac6c5845f082474dd3d9a753c9d0e70e98a4666885e2b72d325",
    cuda: "cedee42f2eb6240574b595255c5b22b1ee3bb9a66f121f6ddc551b296a58b61d",
    preset: "sha256:1ec4731149145d9c5b5421433f0b8c72d85b98006be10276efdc67cd398b4fd1",
    repository: "bartowski/OpenUncensored_Qwen4-35B-A3B-Uncensored-GGUF",
    revision: "e5f9144f581c49e996fcd679039991ca77d894e1",
    weights: Some("f9f6ec43cb0ba206313d391cb37621b3a19d1c5b212db925f61c44bb95385d13"),
    projector: Some("7535e90d61ebe72f0e81594ca37bb68f18ff0ddd45cfe7cb295bb7126f2f1186"),
};

impl Build<'_> {
    fn backend_revision(&self, devices: &str) -> String {
        format!(
            "{} bin:{} cuda:{} preset:{} {devices}",
            self.source,
            short_digest(self.binary),
            short_digest(self.cuda),
            short_digest(self.preset)
        )
    }

    fn weights_revision(&self) -> String {
        format!("{}@{}:Q3_K_M", self.repository, self.revision)
    }

    fn matches(&self, profile: &CapacityProfile, devices: &str) -> bool {
        *self == QUALIFIED
            && profile.backend_revision == self.backend_revision(devices)
            && profile.weights == self.weights_revision()
    }
}

/// A matching pair in launch order. The capacity preset covers the
/// placement rules, pipeline override, projector size and layer counts.
fn qualified(inputs: &LinuxProbeInputs, profile: &CapacityProfile) -> bool {
    let Some(split) = &inputs.split else {
        return false;
    };
    let [first, second] = split.devices.as_slice() else {
        return false;
    };
    if !inputs.qualified_gpu
        || RECALL_OUTPUT_TOKENS != 256
        || DECODE_RATIO_PERCENT != 75
        || LLAMA_GPU.qualified_models != ["NVIDIA GeForce RTX 4090"]
        || first.uuid.eq_ignore_ascii_case(&second.uuid)
        || split.counts != [20, 22]
        || split.pipeline != PipelineMode::Off
        || profile.backend != "llama.cpp"
        || profile.model != "qwen4-abliterated"
        || profile.instances != 1
        || profile.ple_ssd_offload
        || inputs.quantization != "Q3_K_M"
    {
        return false;
    }
    let Some(entry) = catalog_entry(&profile.model) else {
        return false;
    };
    let candidate = entry.linux_candidate;
    let artifact = candidate.model_artifact;
    let tier = linux_setup_tier(entry);
    let Some(files) = tier.linux_files() else {
        return false;
    };
    if profile.backend != candidate.backend
        || inputs.quantization != tier.id
        || inputs.model_limit != u64::from(entry.mac_profile.context_tokens)
        || Some(inputs.model)
            != VramModel::for_tier(tier, ProjectorPlacement::Pinned, QWEN4_B13085_OVERHEAD)
        || files.weights_bytes.layer_layout != Some(&split.layout)
        || first.blocks != (0..20)
        || second.blocks != (20..40)
    {
        return false;
    }

    let device = |gpu: &SplitGpu, first: bool| {
        let memory_total_mib = gpu.memory_total_mib?;
        let expected = gpu
            .blocks
            .clone()
            .map(|block| split.layout.slot_bytes(block))
            .sum::<u64>();
        (valid_uuid(&gpu.uuid)
            && memory_total_mib >= LLAMA_GPU.min_memory_mib
            && gpu.load.projector == first
            && gpu.load.output != first
            && gpu.load.split == Some(PipelineMode::Off)
            && gpu.load.block_bytes == expected
            && gpu.load.attention_blocks == 5)
            .then(|| SplitDevice {
                uuid: gpu.uuid.clone(),
                memory_total_mib,
            })
    };
    let (Some(a), Some(b)) = (device(first, true), device(second, false)) else {
        return false;
    };
    let Ok(layout) = GpuLayout::for_tier(entry, files, &[a, b]) else {
        return false;
    };
    let devices = set_token(&[first.uuid.clone(), second.uuid.clone()]);
    let file = |role| tier.file(role).and_then(|file| file.sha256);
    Build {
        source: candidate.backend_source_revision,
        binary: &linux_provision::binary_identity(),
        cuda: &linux_provision::runtime_identity(),
        preset: &capacity_preset_digest(entry.id, files, &layout, Default::default()),
        repository: artifact.repository,
        revision: artifact.revision,
        weights: file(TierFileRole::Weights),
        projector: file(TierFileRole::Projector),
    }
    .matches(profile, &devices)
}

/// Inspect the worker's original report because the saved rows fill in
/// CUDA indices and aggregate memory readings. RSS alone can otherwise
/// establish full placement when a router sends no report.
fn confirmed(load: &ProbeStep, rows: &[ProbeDeviceMemory]) -> bool {
    load.kind == ProbeStepKind::Load
        && load.outcome == ProbeStepOutcome::Passed
        && !load.pipeline_fell_back
        && load.placement.as_ref().is_some_and(|facts| {
            facts.verdict == PlacementVerdict::Full
                && facts.signals.contains(&PlacementSignal::MemoryReport)
                && facts.signals.contains(&PlacementSignal::RssFile)
                && facts.rss_file_bytes.is_some()
        })
        && rows.len() == 2
        && rows
            .iter()
            .enumerate()
            .all(|(i, row)| row.cuda_index == i as u32 && row.model.is_some_and(|bytes| bytes > 0))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rule {
    Ratio,
    Split,
}

impl Rule {
    /// Called only for an ordinary load after placement and reserve checks.
    pub(super) fn ordinary(
        inputs: &LinuxProbeInputs,
        profile: &CapacityProfile,
        load: &ProbeStep,
        rows: &[ProbeDeviceMemory],
    ) -> Self {
        if confirmed(load, rows) && qualified(inputs, profile) {
            Self::Split
        } else {
            Self::Ratio
        }
    }

    /// Check only the load selected for validation. A short answer that
    /// missed the markers may be replaced once, but only if its counts
    /// and timing would otherwise have qualified.
    pub(super) fn rejected_warmup(
        self,
        short: Option<&Answer>,
        context: u64,
    ) -> Option<(ProbeStep, bool)> {
        if self == Self::Ratio {
            return None;
        }
        let (outcome, reason) = match short {
            Some(answer) => sample_failure(answer, true)?,
            None => (ProbeStepOutcome::DecodeSlow, "missing short reply"),
        };
        let mut step = ProbeStep::new(ProbeStepKind::Validate, outcome);
        step.context_tokens = Some(context);
        let mut detail = format!("short request failed before deep validation: {reason}");
        let mut retry = false;
        if let Some(answer) = short {
            // Elapsed time is already charged to the load.
            record_answer(&mut step, answer);
            retry = marker_miss(answer, true);
            if retry {
                append_sample(&mut detail, answer);
            }
        }
        step.detail = Some(detail);
        Some((step, retry))
    }

    pub(super) fn recall_detail(self, answer: &Answer, reason: &str) -> String {
        let mut detail = reason.to_owned();
        if self == Self::Split && marker_miss(answer, false) {
            append_sample(&mut detail, answer);
        }
        detail
    }

    /// Keep the exact sample numerators and durations on passes and
    /// rejections. No model output or worker errors enter the run detail.
    pub(super) fn check(
        self,
        step: &mut ProbeStep,
        short: Option<&Answer>,
        long: &Answer,
        context: u64,
    ) -> bool {
        let samples = short.and_then(|short| {
            Some((
                short,
                short.decode_tokens_per_second()?,
                long.decode_tokens_per_second()?,
            ))
        });
        let Some((short, shallow, deep)) = samples else {
            if self == Self::Ratio {
                return true;
            }
            step.outcome = ProbeStepOutcome::DecodeSlow;
            step.detail = Some("split decode needs short and deep timing samples".into());
            return false;
        };
        let (holds, comparison) = match self {
            Self::Ratio => {
                let holds = decode_holds(shallow, deep);
                let relation = if holds { "at least" } else { "under" };
                (holds, format!("{relation} 75% of"))
            }
            Self::Split => match split_verdict(shallow, deep, long.counted_tokens) {
                Some((holds, floor)) => {
                    if let Some(reason) = invalid_sample(short, long, context) {
                        (false, format!("invalid split decode ({reason}),"))
                    } else {
                        let relation = if holds { "met" } else { "missed" };
                        (
                            holds,
                            format!(
                                "{relation} split floor {floor:.4} (margin {:+.6}),",
                                deep - floor
                            ),
                        )
                    }
                }
                None => (false, "invalid split decode rates,".into()),
            },
        };
        if !holds {
            step.outcome = ProbeStepOutcome::DecodeSlow;
        }
        if let (Some((n, elapsed)), Some((m, baseline))) =
            (long.decode_sample(), short.decode_sample())
        {
            step.detail = Some(format!(
                "decode at depth {deep:.2} tokens/s ({n} in {} ns at {} input tokens), {comparison} {shallow:.2} near the start ({m} in {} ns at {} input tokens)",
                elapsed.as_nanos(),
                grouped(long.counted_tokens),
                baseline.as_nanos(),
                grouped(short.counted_tokens)
            ));
        }
        holds
    }
}

pub(super) fn check_retry(step: &mut ProbeStep, answer: &Answer) -> bool {
    let failure = sample_failure(answer, true);
    let mut detail = if let Some((outcome, reason)) = failure {
        step.outcome = outcome;
        format!("short retry failed: {reason}")
    } else {
        "short retry passed".to_owned()
    };
    if failure.is_none() || marker_miss(answer, true) {
        append_sample(&mut detail, answer);
    }
    step.detail = Some(detail);
    failure.is_none()
}

fn append_sample(detail: &mut String, answer: &Answer) {
    if let Some((tokens, elapsed)) = answer.decode_sample() {
        detail.push_str(&format!(
            " ({tokens} in {} ns at {} input tokens)",
            elapsed.as_nanos(),
            grouped(answer.counted_tokens),
        ));
    }
}

fn marker_miss(answer: &Answer, short: bool) -> bool {
    answer.complete
        && answer.prompt_confirmed()
        && !answer.recalled
        && sample_shape_error(answer, short).is_none()
}

fn sample_failure(answer: &Answer, short: bool) -> Option<(ProbeStepOutcome, &'static str)> {
    if let Some(reason) = sample_shape_error(answer, short) {
        return Some((ProbeStepOutcome::DecodeSlow, reason));
    }
    answer
        .recall_failure()
        .map(|reason| (ProbeStepOutcome::RecallFailed, reason))
}

fn sample_shape_error(answer: &Answer, short: bool) -> Option<&'static str> {
    // The short prompt includes variable tool and image overhead. Keep it
    // within the range of the measured controls.
    let minimum = WARMUP_FILLER_TOKENS.saturating_sub(SIZING_WINDOW_TOKENS);
    if short && !(minimum..=MINIMUM_CONTEXT).contains(&answer.counted_tokens) {
        return Some("unexpected short input size");
    }
    if answer.output_tokens != Some(u64::from(RECALL_OUTPUT_TOKENS)) {
        return Some("expected 256 generated tokens");
    }
    if answer.first_token.is_none_or(|time| time.is_zero()) || answer.decode_sample().is_none() {
        return Some("missing or invalid timing");
    }
    None
}

fn invalid_sample(short: &Answer, long: &Answer, context: u64) -> Option<&'static str> {
    if let Some((_, reason)) = sample_failure(short, true).or_else(|| sample_failure(long, false)) {
        return Some(reason);
    }
    if short.counted_tokens >= long.counted_tokens {
        return Some("unexpected short input size");
    }
    let target = context.saturating_sub(VALIDATION_MARGIN_TOKENS);
    if !(target.saturating_sub(SIZING_WINDOW_TOKENS)..=target).contains(&long.counted_tokens) {
        return Some("deep input outside the sizing window");
    }
    None
}

fn split_verdict(shallow: f64, deep: f64, counted: u64) -> Option<(bool, f64)> {
    if ![shallow, deep]
        .iter()
        .all(|rate| rate.is_finite() && *rate > 0.0)
    {
        return None;
    }
    let base = shallow * (DECODE_RATIO_PERCENT as f64 / 100.0);
    if counted <= ANCHOR {
        return Some((decode_holds(shallow, deep), base));
    }
    let floor = (base.recip() + (counted - ANCHOR) as f64 * SECONDS_PER_INPUT).recip();
    (floor.is_finite() && floor > 0.0).then_some((deep >= floor, floor))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::{PlacementFacts, probe::decision::MAX_DETAIL_BYTES};
    use std::time::Duration;

    #[test]
    fn split_decode_needs_new_review_even_when_new_defaults_and_receipt_agree() {
        let matches = |build: Build<'_>| {
            let devices = "gpus:2-01234567";
            let profile = CapacityProfile {
                host: "host".into(),
                backend: "llama.cpp".into(),
                backend_revision: build.backend_revision(devices),
                model: "qwen4-abliterated".into(),
                weights: build.weights_revision(),
                instances: 1,
                ple_ssd_offload: false,
            };
            build.matches(&profile, devices)
        };
        assert!(matches(QUALIFIED));
        for changed in [
            Build {
                source: "other",
                ..QUALIFIED
            },
            Build {
                binary: "808b57a7other",
                ..QUALIFIED
            },
            Build {
                cuda: "cedee42fother",
                ..QUALIFIED
            },
            Build {
                preset: "sha256:1ec47311other",
                ..QUALIFIED
            },
            Build {
                repository: "other",
                ..QUALIFIED
            },
            Build {
                revision: "other",
                ..QUALIFIED
            },
            Build {
                weights: None,
                ..QUALIFIED
            },
            Build {
                projector: Some("other"),
                ..QUALIFIED
            },
        ] {
            assert!(!matches(changed));
        }
    }

    #[test]
    fn split_decode_needs_both_votes_and_both_original_model_rows() {
        use PlacementSignal::{MemoryReport, RssFile};
        let mut load = ProbeStep::new(ProbeStepKind::Load, ProbeStepOutcome::Passed);
        load.placement = Some(PlacementFacts {
            verdict: PlacementVerdict::Full,
            signals: vec![MemoryReport, RssFile],
            worker_vram_bytes: None,
            expected_vram_bytes: None,
            rss_file_bytes: Some(256),
            gpu_free_bytes: None,
        });
        let row = |cuda_index| ProbeDeviceMemory {
            cuda_index,
            model: Some(8_000_000_000),
            context: None,
            compute: None,
            worker_mib: None,
            free_mib: None,
        };
        let rows = [row(0), row(1)];
        assert!(confirmed(&load, &rows));
        for signals in [
            vec![],
            vec![MemoryReport],
            vec![RssFile],
            vec![RssFile, RssFile],
        ] {
            let mut missing = load.clone();
            missing.placement.as_mut().unwrap().signals = signals;
            assert!(!confirmed(&missing, &rows));
        }
        assert!(!confirmed(&load, &[row(1), row(0)]));
        assert!(!confirmed(&load, &[row(0), row(0)]));
        assert!(!confirmed(&load, &[row(0), row(1), row(2)]));
        assert!(!confirmed(&load, &rows[..1]));
        for index in 0..2 {
            for model in [None, Some(0)] {
                let mut bad = rows;
                bad[index].model = model;
                assert!(!confirmed(&load, &bad));
            }
        }
        load.placement.as_mut().unwrap().verdict = PlacementVerdict::Spilled;
        assert!(!confirmed(&load, &rows));
        load.placement.as_mut().unwrap().verdict = PlacementVerdict::Full;
        load.outcome = ProbeStepOutcome::ReserveShort;
        assert!(!confirmed(&load, &rows));
    }

    #[test]
    fn split_decode_keeps_the_anchor_and_compares_unrounded_rates() {
        let holds = |n, r| split_verdict(100.0, r, n).unwrap().0;
        for n in [260_072, ANCHOR] {
            assert!(holds(n, 75.0));
            assert!(!holds(n, 75.0_f64.next_down()));
        }
        for n in [ANCHOR + 1, 522_177, 928_768] {
            let floor = split_verdict(100.0, 72.0, n).unwrap().1;
            assert!(floor < 75.0);
            assert!(holds(n, floor));
            assert!(!holds(n, floor.next_down()));
        }
        let (_, floor) = split_verdict(136.0, 64.0, 924_672).unwrap();
        assert!((floor - 63.42491938).abs() < 1e-8);
        assert!(split_verdict(136.0, 64.0, 924_672).unwrap().0);
        assert!(!split_verdict(136.49, 63.51, 924_672).unwrap().0);
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for n in [ANCHOR, 928_768] {
                assert_eq!(split_verdict(100.0, bad, n), None);
                assert_eq!(split_verdict(bad, 100.0, n), None);
            }
        }
    }

    #[test]
    fn split_decode_validates_both_samples_and_the_measured_depth() {
        let sample = |counted_tokens, ns| Answer {
            recalled: true,
            complete: true,
            prompt_tokens: Some(counted_tokens),
            counted_tokens,
            output_tokens: Some(256),
            first_token: Some(Duration::from_secs(1)),
            elapsed: Duration::from_secs(1) + Duration::from_nanos(ns),
        };
        let short = sample(11_264, 1_875_000_000);
        // 63.426 tokens/s passes at the target but misses the slightly
        // higher floor at the low edge of the prompt sizing window.
        let long = sample(924_672, 4_020_433_261);
        let check = |rule: Rule, short: Option<&Answer>, long: &Answer| {
            let mut step = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Passed);
            let passed = rule.check(&mut step, short, long, 925_696);
            assert_eq!(passed, step.outcome == ProbeStepOutcome::Passed);
            if rule == Rule::Split {
                assert!(step.detail.unwrap().len() <= MAX_DETAIL_BYTES);
            }
            passed
        };
        assert!(check(Rule::Split, Some(&short), &long));
        assert!(!check(Rule::Ratio, Some(&short), &long));
        assert!(!check(Rule::Split, None, &long));
        assert!(check(Rule::Ratio, None, &long));
        assert!(!check(
            Rule::Split,
            Some(&short),
            &sample(924_608, 4_020_433_261)
        ));
        assert!(check(
            Rule::Split,
            Some(&short),
            &sample(924_608, 3_000_000_000)
        ));
        for n in [0, 924_607, 924_673] {
            assert!(!check(Rule::Split, Some(&short), &sample(n, 3_000_000_000)));
        }
        for n in [0, 959, 32_769] {
            assert!(!check(Rule::Split, Some(&sample(n, 1_875_000_000)), &long));
        }
        let damage = |change: fn(&mut Answer)| {
            let mut bad = short.clone();
            change(&mut bad);
            assert!(Rule::Split.rejected_warmup(Some(&bad), 925_696).is_some());
            assert!(Rule::Ratio.rejected_warmup(Some(&bad), 925_696).is_none());
            assert!(!check(Rule::Split, Some(&bad), &long));
            let mut bad = long.clone();
            change(&mut bad);
            assert!(!check(Rule::Split, Some(&short), &bad));
        };
        damage(|s| s.output_tokens = None);
        damage(|s| s.output_tokens = Some(255));
        damage(|s| s.complete = false);
        damage(|s| s.recalled = false);
        damage(|s| s.prompt_tokens = None);
        damage(|s| s.prompt_tokens = Some(12));
        damage(|s| s.first_token = None);
        damage(|s| s.first_token = Some(Duration::ZERO));
        damage(|s| s.first_token = Some(s.elapsed));
        let missing = Answer {
            first_token: None,
            ..long
        };
        assert!(check(Rule::Ratio, Some(&short), &missing));
    }
}
