//! Choose ordinary throughput and an explicitly requested full window
//! independently. Neither path may exceed a matching validation or a pin.

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Basis {
    Measured,
    Derived,
    Predicted,
    External,
}

/// A cold end-to-end recall check for a single managed sequence. The
/// counts include the system prompt, framing and tools at both boundaries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FullContextCheck {
    pub validation_digest: String,
    pub counted_input: u64,
    pub backend_input: u64,
    pub output_limit: u64,
    pub recalled_all_markers: bool,
    pub cold_start: bool,
}

impl FullContextCheck {
    pub fn passed(&self, expected_digest: &str) -> bool {
        self.validation_digest == expected_digest
            && self.cold_start
            && self.recalled_all_markers
            && self.counted_input >= quip_types::FULL_CONTEXT_MIN_INPUT
            && self.counted_input == self.backend_input
            && self.output_limit >= u64::from(quip_types::FULL_CONTEXT_OUTPUT)
            && self
                .backend_input
                .checked_add(self.output_limit)
                .is_some_and(|total| total <= FULL_CONTEXT_TOKENS)
    }
}

/// Statistics for one candidate on the current installation. A validation
/// includes the simultaneous recall and memory checks, not just a load.
#[derive(Clone, Debug)]
pub struct Measurements {
    pub basis: Basis,
    pub validated_plan: Option<String>,
    pub validated_window: u64,
    /// A load or a short recall probe alone cannot authorize 1M.
    pub full_context: Option<FullContextCheck>,
    pub static_rows: bool,
    pub single_decode: f64,
    pub baseline_decode: f64,
    pub baseline_window: u64,
    pub prefill: f64,
    /// Lowest aggregate tokens/s by number of simultaneous streams.
    pub aggregate: std::collections::BTreeMap<u8, f64>,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    plan: CapacityPlan,
    evaluation: Evaluation,
    profile: String,
    validation: bool,
    static_rows: bool,
    concurrent: bool,
    score: f64,
    automatic_gpu: Option<(u32, f64)>,
}

fn positive(rate: f64) -> bool {
    rate.is_finite() && rate > 0.
}

impl Candidate {
    pub fn new(
        profile: &CapacityProfile,
        plan: CapacityPlan,
        memory: &MemoryBudget,
        data: &Measurements,
    ) -> Result<Self, String> {
        let backend = match memory {
            MemoryBudget::Mac(_) => "omlx",
            MemoryBudget::Gpu(_) | MemoryBudget::Split(_) => "llama.cpp",
        };
        if profile.backend != backend
            || profile.validate().is_err()
            || profile.backend_revision.trim().is_empty()
            || profile.weights.trim().is_empty()
        {
            return Err("the managed profile does not match this backend".into());
        }
        let evaluation = evaluate(&plan, memory)?;
        let n = evaluation.agent_sequences;
        let aggregate = |count: u8| {
            if count <= 1 {
                Some(data.single_decode)
            } else {
                data.aggregate.get(&count).copied()
            }
            .filter(|rate| positive(*rate))
        };
        let two = aggregate(n.min(2));
        let four = aggregate(n.min(4));
        let validation_digest = plan.validation_digest(profile, memory);
        let same_profile = data.validated_plan.as_deref() == Some(validation_digest.as_str());
        // A split needs an actual check on these devices. Derived
        // single-card or other-layout costs are useful for forecasts.
        let verified = data.basis == Basis::Measured
            || (data.basis == Basis::Derived && !matches!(memory, MemoryBudget::Split(_)));
        let validation = same_profile
            && verified
            && data.validated_window >= evaluation.largest_routable
            && data.validated_window <= FULL_CONTEXT_TOKENS
            && (evaluation.largest_routable != FULL_CONTEXT_TOKENS
                || data
                    .full_context
                    .as_ref()
                    .is_some_and(|check| check.passed(&validation_digest)));
        let rates = [data.single_decode, data.baseline_decode, data.prefill]
            .into_iter()
            .all(positive)
            && data.baseline_window > 0
            && two.is_some()
            && four.is_some();
        let concurrent = evaluation.window_each >= AGENT_WINDOW
            && evaluation.largest_single >= ROOT_WINDOW
            && aggregate(n)
                .zip(aggregate(n / 2))
                .is_some_and(|(full, half)| full >= half);
        let score = if rates {
            let w = evaluation.largest_single as f64 / data.baseline_window as f64;
            let single = data.single_decode / data.baseline_decode;
            let speed = if single < 0.9 { single } else { 1.0 };
            let mac = matches!(memory, MemoryBudget::Mac(_));
            let fixed = plan.copies[0].layout == Layout::Fixed;
            let two_fit = if mac {
                evaluation.window_each >= AGENT_WINDOW + 512
            } else {
                fixed || evaluation.largest_single >= AGENT_WINDOW + MINIMUM_CONTEXT + 1024
            };
            let four_fit = fixed
                || if mac {
                    evaluation.window_each >= MINIMUM_CONTEXT + 512
                } else {
                    evaluation.largest_single >= 4 * (MINIMUM_CONTEXT + 512)
                };
            let a2 = if two_fit {
                two.unwrap() / data.baseline_decode
            } else {
                1.0
            };
            let a4 = if four_fit {
                four.unwrap() / data.baseline_decode
            } else {
                a2
            };
            let throughput = 1. + 0.5 * (a2 - 1.) + 0.2 * (a4 - a2);
            let cache = if mac || n >= 2 && two_fit {
                1.
            } else {
                let generation = 512. / data.single_decode;
                generation / (generation + 0.5 * AGENT_WINDOW as f64 / data.prefill)
            };
            let headroom = evaluation.free_mib.map_or(1., |free| {
                0.9 + 0.1 * (free.saturating_sub(1088) as f64 / 192.).min(1.)
            });
            w * speed * throughput * cache * headroom
        } else {
            0.
        };
        Ok(Self {
            automatic_gpu: None,
            plan,
            evaluation,
            profile: profile.digest(),
            validation,
            static_rows: data.static_rows,
            concurrent,
            score: if score.is_finite() { score } else { 0. },
        })
    }

    /// Rank automatic single-card alternatives using the current driver
    /// indexes. The UUID still identifies the measured card. A layer
    /// split is one candidate and keeps its validated device order.
    pub fn from_inventory(
        profile: &CapacityProfile,
        plan: CapacityPlan,
        memory: &MemoryBudget,
        data: &Measurements,
        inventory: &crate::capacity::host::DetectedGpus,
    ) -> Result<Self, String> {
        let mut candidate = Self::new(profile, plan, memory, data)?;
        if let MemoryBudget::Gpu(gpu) = memory
            && inventory.choice.is_all()
            && candidate.plan.copies[0].devices.is_none()
        {
            candidate.automatic_gpu = inventory
                .selection
                .used
                .iter()
                .find(|card| !card.unqualified && card.device.uuid == gpu.device_uuid)
                .and_then(|card| card.details.as_ref()?.index)
                .map(|index| (index, data.single_decode));
        }
        Ok(candidate)
    }

    pub fn plan(&self) -> &CapacityPlan {
        &self.plan
    }

    pub fn evaluation(&self) -> &Evaluation {
        &self.evaluation
    }

    pub fn score(&self) -> f64 {
        self.score
    }

    pub fn reason(&self) -> String {
        let limits = &self.evaluation;
        if !self.validation {
            return "needs a capacity check on this host and model".into();
        }
        if self.static_rows {
            return "fixed Mac rows require an explicit selection".into();
        }
        if self.score == 0. {
            return "needs measured decode and prefill rates".into();
        }
        if self.concurrent {
            return format!(
                "{} simultaneous requests at {} tokens each, up to {} alone",
                limits.agent_sequences, limits.window_each, limits.largest_single
            );
        }
        format!(
            "{} tokens for one request, selected by measured performance",
            limits.largest_single
        )
    }

    fn preferred_to(&self, other: &Self) -> bool {
        let priority = |candidate: &Self| {
            if candidate.concurrent {
                (
                    candidate.evaluation.agent_sequences,
                    candidate.evaluation.window_each,
                )
            } else {
                (0, 0)
            }
        };
        let left = priority(self);
        let right = priority(other);
        if left != right {
            return left > right;
        }
        if (self.score - other.score).abs() > 0.01 * self.score.max(other.score) {
            return self.score > other.score;
        }
        if let Some(((index, speed), (other_index, other_speed))) =
            self.automatic_gpu.zip(other.automatic_gpu)
            && self.plan == other.plan
            && self.score == other.score
        {
            // The capacity score caps speed near the baseline, so a
            // tie can still hide a faster card.
            return speed > other_speed || (speed == other_speed && index > other_index);
        }
        (
            self.evaluation.agent_sequences,
            other.plan.copies.len(),
            self.score,
        ) > (
            other.evaluation.agent_sequences,
            self.plan.copies.len(),
            other.score,
        )
    }
}

#[derive(Default)]
pub struct Selection<'a> {
    pub recommended: Option<&'a Candidate>,
    pub would_suggest: Option<&'a Candidate>,
    /// Only for a pinned full-context request. The ordinary recommendation
    /// remains in effect once the exclusive request finishes.
    pub full_context: Option<&'a Candidate>,
}

/// Prefer measured concurrency, then window size and measured performance.
/// A full-window request may use a separately validated offload plan even
/// when the user normally prefers automatic resident memory.
pub fn select<'a>(
    profile: &CapacityProfile,
    candidates: &'a [Candidate],
    pins: &CapacityPins,
    health_cap: Option<u64>,
) -> Selection<'a> {
    let mut selection = Selection::default();
    let identity = profile.digest();
    for candidate in candidates {
        if candidate.profile != identity
            || health_cap.is_some_and(|cap| cap < candidate.evaluation.largest_routable)
        {
            continue;
        }
        let matches = pins.matches(&candidate.plan);
        let separate_window = profile.backend == "omlx"
            && matches!(pins, CapacityPins::Plan(plan) if plan.window_tokens.is_some());
        if (matches || separate_window)
            && candidate.validation
            && !candidate.static_rows
            && candidate.evaluation.largest_single == FULL_CONTEXT_TOKENS
            && selection
                .full_context
                .is_none_or(|other| candidate.preferred_to(other))
        {
            selection.full_context = Some(candidate);
        }
        if !matches
            || candidate.score == 0.
            || candidate.static_rows
            || candidate
                .plan
                .copies
                .iter()
                .enumerate()
                .any(|(index, copy)| {
                    copy.on_demand
                        || (profile.backend == "omlx"
                            && copy.memory == Memory::SsdPle
                            && !pins.ssd_pinned(index))
                })
        {
            continue;
        }
        let best = if candidate.validation {
            &mut selection.recommended
        } else {
            &mut selection.would_suggest
        };
        if best.is_none_or(|other| candidate.preferred_to(other)) {
            *best = Some(candidate);
        }
    }
    if let Some(current) = selection.recommended {
        selection.would_suggest = selection
            .would_suggest
            .filter(|other| other.score >= current.score * 1.05);
        if current.evaluation.largest_single == FULL_CONTEXT_TOKENS {
            // Avoid a needless engine transition.
            selection.full_context = Some(current);
        }
    }
    selection
}
