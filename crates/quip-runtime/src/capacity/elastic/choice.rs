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
    /// The allocation digest from the measured run. For variable Mac
    /// rows this requires recall at the long window, a mixed batch and
    /// complete memory readings through the burst and sequential checks.
    /// A Q8 cache requires recall at depth on the exact allocation,
    /// with overlapping requests when the layout admits multiple streams.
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
    automatic_gpu: Option<(Vec<u32>, f64)>,
    gpu_groups: Vec<Vec<String>>,
    worker_indexes: Vec<Option<u32>>,
    gpu_choice: Option<crate::capacity::host::GpuChoice>,
    // Index zero is the measured throughput at one ordinary chat.
    root_rates: Vec<f64>,
}

fn positive(rate: f64) -> bool {
    rate.is_finite() && rate > 0.
}

impl Measurements {
    fn decode_at(&self, count: u8) -> Option<f64> {
        if count <= 1 {
            Some(self.single_decode)
        } else {
            self.aggregate.get(&count).copied()
        }
        .filter(|rate| positive(*rate))
    }

    /// Slow results still describe the measured allocation. Eligibility
    /// for additional root windows is a separate throughput decision.
    pub(in crate::capacity) fn complete_gpu_sample(&self, slots: u32) -> bool {
        self.basis == Basis::Measured
            && !self.static_rows
            && positive(self.prefill)
            && positive(self.baseline_decode)
            && self.baseline_window != 0
            && u8::try_from(slots)
                .is_ok_and(|n| n > 0 && (1..=n).all(|count| self.decode_at(count).is_some()))
    }
}

impl Evaluation {
    // On one Mac copy each live row is padded to the longest request.
    // Price the same stream count used for the measured decode rate.
    fn mac_score_fits(&self, streams: usize, longest: u64) -> bool {
        if let pool::Plan::Mac { bytes, copies } = &self.admission
            && let [copy] = copies.as_slice()
        {
            let rows = streams.min(copy.sequences);
            let settled = pool::MacCopy::settled_tokens(longest, copy.window);
            return longest <= copy.window
                && copy.charge(rows, settled, rows > 1)
                    <= u128::from(bytes.saturating_sub(copy.weights));
        }
        // Without a specific placement across aliases, keep the
        // conservative window that fits every row simultaneously.
        self.window_each >= longest
    }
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
            MemoryBudget::Gpu(_) | MemoryBudget::Split(_) | MemoryBudget::Copies(_) => "llama.cpp",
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
        let aggregate = |count| data.decode_at(count);
        let two = aggregate(n.min(2));
        let four = aggregate(n.min(4));
        let validation_digest = plan.allocation_digest(profile, memory, Some(&evaluation));
        let same_profile = data.validated_plan.as_deref() == Some(validation_digest.as_str());
        // A staged Mac row cap also changes the number of finished
        // caches oMLX can retain. A single-request measurement cannot
        // establish the writer delay or the overlap at that cap.
        let verified = match &evaluation.admission {
            pool::Plan::Mac { copies, .. } if plan.stages_rows() => {
                data.basis == Basis::Measured
                    && plan.copies.iter().zip(copies).all(|(spec, copy)| {
                        let staged = spec.staged_sequences;
                        // All aliases share the largest backend row cap.
                        rows_check::bounded_store(copy)
                            && (staged == 1
                                || (aggregate(staged).is_some() && aggregate(staged / 2).is_some()))
                    })
            }
            _ => {
                data.basis == Basis::Measured
                    || (data.basis == Basis::Derived
                        && matches!(memory, MemoryBudget::Mac(_) | MemoryBudget::Gpu(_)))
            }
        };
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
                evaluation.mac_score_fits(2, AGENT_WINDOW + 512)
            } else {
                fixed || evaluation.largest_single >= AGENT_WINDOW + MINIMUM_CONTEXT + 1024
            };
            let four_fit = fixed
                || if mac {
                    evaluation.mac_score_fits(4, MINIMUM_CONTEXT + 512)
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
        // Only a simultaneous measurement of this whole layout can
        // authorize extra root windows. Agent-only copies never count.
        let roots = evaluation.root_slots(&plan, ROOT_WINDOW);
        // Simultaneous load includes dedicated child workers as well.
        let rows = plan
            .copies
            .iter()
            .map(|copy| usize::from(copy.sequences))
            .sum::<usize>();
        let measured = u8::try_from(rows).ok().is_some_and(|n| {
            // A larger layout can be launched for fewer requests. Check
            // all the counts it could serve, including odd occupancies.
            (1..=n).all(|count| {
                aggregate(count)
                    .zip(aggregate(count / 2))
                    .is_some_and(|(full, half)| full >= half)
            })
        });
        // Derived rates from a different cache layout cannot establish
        // that Q8 preserved the overlapping prompts on this allocation.
        // A slow measurement is still evidence. The separate throughput
        // check above decides whether to admit additional root windows.
        let cache_checked = plan.copies.iter().all(|copy| copy.kv_cache != KvCache::Q8)
            || (data.basis == Basis::Measured
                && u8::try_from(rows)
                    .is_ok_and(|n| (1..=n).all(|count| aggregate(count).is_some())));
        Ok(Self {
            root_rates: if data.basis == Basis::Measured && measured {
                (1..=roots)
                    .map(|count| aggregate(count as u8).expect("checked rate"))
                    .collect()
            } else {
                Vec::new()
            },
            gpu_groups: Vec::new(),
            worker_indexes: Vec::new(),
            gpu_choice: None,
            automatic_gpu: None,
            plan,
            evaluation,
            profile: profile.digest(),
            validation: validation && cache_checked,
            static_rows: data.static_rows,
            concurrent,
            score: if score.is_finite() { score } else { 0. },
        })
    }

    /// Bind validated GPU groups to eligible physical devices. Order
    /// matters within a split. Driver indexes only break automatic ties.
    pub fn from_inventory(
        profile: &CapacityProfile,
        plan: CapacityPlan,
        memory: &MemoryBudget,
        data: &Measurements,
        inventory: &crate::capacity::host::DetectedGpus,
    ) -> Result<Self, String> {
        let mut bounded = memory.clone();
        let groups: Vec<&mut [GpuMemory]> = match &mut bounded {
            MemoryBudget::Mac(_) => return Self::new(profile, plan, memory, data),
            MemoryBudget::Gpu(gpu) => vec![std::slice::from_mut(gpu)],
            MemoryBudget::Split(gpus) => vec![gpus],
            MemoryBudget::Copies(groups) => groups.iter_mut().map(Vec::as_mut_slice).collect(),
        };
        if plan.copies.len() != groups.len() {
            return Err("each worker must have one measured GPU group".into());
        }
        let mut indexes = Vec::new();
        let mut gpu_groups = Vec::new();
        for (group, copy) in groups.into_iter().zip(&plan.copies) {
            let shape = LinuxLayout::new(copy.sequences, copy.layout, copy.kv_cache)?;
            let mut ids = Vec::new();
            for gpu in group {
                let id = &gpu.device_uuid;
                let mut matches = inventory
                    .selection
                    .used
                    .iter()
                    .filter(|card| card.device.uuid.eq_ignore_ascii_case(id));
                let card = matches.next().filter(|card| {
                    !card.unqualified
                        && inventory.choice.includes(id)
                        && card
                            .device
                            .memory_total_mib
                            .is_some_and(|mib| gpu.available <= mib.saturating_mul(MIB))
                });
                let Some(card) = card.filter(|_| matches.next().is_none()) else {
                    return Err("each measured GPU must match one qualified selected card".into());
                };
                indexes.push(card.details.as_ref().and_then(|info| info.index));
                ids.push(id.clone());
                if let Some(limit) = inventory.choice.limit_mib(id, card.device.memory_total_mib) {
                    let held = gpu
                        .held
                        .ok_or_else(|| format!("GPU {id} has no current Quip memory reading"))?;
                    let bytes = limit.checked_mul(MIB).ok_or("GPU budget overflow")?;
                    if held > bytes {
                        return Err(format!("GPU {id} is already over its memory budget"));
                    }
                    *gpu = gpu.clone().with_limit(shape, bytes, held);
                }
            }
            gpu_groups.push(ids);
        }
        let mut candidate = Self::new(profile, plan, &bounded, data)?;
        if gpu_groups.iter().all(|group| group.len() == 1) {
            candidate.worker_indexes = indexes.clone();
        }
        candidate.gpu_groups = gpu_groups;
        candidate.gpu_choice = Some(inventory.choice.clone());
        if candidate
            .plan
            .copies
            .iter()
            .all(|copy| copy.devices.is_none())
            && let Some(mut indexes) = indexes.into_iter().collect::<Option<Vec<_>>>()
        {
            indexes.sort_unstable();
            candidate.automatic_gpu = Some((indexes, data.single_decode));
        }
        Ok(candidate)
    }

    /// Physical devices for each domain, in the order checked by
    /// `from_inventory`. Empty without a verified inventory match.
    pub fn gpu_groups(&self) -> &[Vec<String>] {
        &self.gpu_groups
    }

    /// Keep measured plan order for mixed or pinned workers. Only
    /// equivalent automatic copies can break a tie by driver index.
    pub(crate) fn worker_preference(&self, index: usize) -> u32 {
        let first = &self.plan.copies[0];
        if first.devices.is_none()
            && self.plan.copies.iter().all(|copy| copy == first)
            && self.worker_indexes.len() == self.plan.copies.len()
            && self.worker_indexes.iter().all(Option::is_some)
        {
            self.worker_indexes[index].unwrap_or_default()
        } else {
            0
        }
    }

    pub fn plan(&self) -> &CapacityPlan {
        &self.plan
    }

    pub(in crate::capacity) fn validated(&self) -> bool {
        self.validation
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

    fn ordinary(&self, profile: &CapacityProfile, pins: &CapacityPins) -> bool {
        self.score > 0.
            && !self.static_rows
            && self.plan.copies.iter().enumerate().all(|(index, copy)| {
                !copy.on_demand
                    && (profile.backend != "omlx"
                        || copy.memory != Memory::SsdPle
                        || pins.ssd_pinned(index))
            })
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
        if let Some(((index, speed), (other_index, other_speed))) = self
            .automatic_gpu
            .as_ref()
            .zip(other.automatic_gpu.as_ref())
            && self.plan == other.plan
            && index.len() == other_index.len()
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
            || !candidate.evaluation.other_domains.is_empty()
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
        if !matches || !candidate.ordinary(profile, pins) {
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

/// Potential service at a safe launch boundary. The caller retains
/// ownership of queued requests and of all current reservations.
#[derive(Debug)]
pub struct DemandSelection<'a> {
    pub candidate: Option<&'a Candidate>,
    pub runnable: usize,
    pub queued: usize,
}

/// Count ordinary chats with the same minimum context requirement.
/// A saved window or explicit request survives even a short prompt.
#[derive(Debug, Copy, Clone)]
pub struct RootDemand {
    count: usize,
    window: u64,
}

impl RootDemand {
    pub fn new(count: usize) -> Self {
        Self {
            count,
            window: ROOT_WINDOW,
        }
    }

    pub fn at_least(mut self, tokens: u64) -> Self {
        self.window = self.window.max(tokens);
        self
    }
}

/// Select for a group of Linux root requests. Build candidates
/// with `from_inventory` against the same fresh inventory and capped free
/// memory. Remove failed layouts until verified again. Never infer that two
/// separately successful trials certify an untested combination.
pub fn select_for_demand<'a>(
    profile: &CapacityProfile,
    candidates: &'a [Candidate],
    pins: &CapacityPins,
    health_cap: Option<u64>,
    demand: RootDemand,
    current: &crate::capacity::host::GpuChoice,
) -> DemandSelection<'a> {
    let requested = demand.count;
    let mut result = DemandSelection {
        candidate: None,
        runnable: 0,
        queued: requested,
    };
    if requested == 0 || profile.backend != "llama.cpp" {
        return result;
    }
    let identity = profile.digest();
    // Compare measured throughput at the actual occupancy. A larger
    // window alone must not outweigh faster independent workers.
    let mut best = None;
    for candidate in candidates {
        if candidate.profile != identity
            || candidate.gpu_groups.is_empty()
            || candidate.gpu_choice.as_ref() != Some(current)
            || candidate.root_rates.is_empty()
            || candidate
                .plan
                .copies
                .iter()
                .any(|copy| copy.layout != Layout::Fixed)
            || !candidate.validation
            || !pins.matches(&candidate.plan)
            || !candidate.ordinary(profile, pins)
            || health_cap.is_some_and(|cap| cap < candidate.evaluation.largest_routable)
        {
            continue;
        }
        let slots = candidate
            .evaluation
            .root_slots(&candidate.plan, demand.window);
        let runnable = requested.min(slots);
        if runnable == 0 {
            continue;
        }
        let rank = (
            runnable,
            candidate.root_rates[runnable - 1],
            std::cmp::Reverse(candidate.gpu_groups.iter().map(Vec::len).sum::<usize>()),
            std::cmp::Reverse(slots),
        );
        if best.is_none_or(|prior| {
            rank > prior
                || (rank == prior
                    && result
                        .candidate
                        .is_some_and(|other| candidate.preferred_to(other)))
        }) {
            best = Some(rank);
            result.candidate = Some(candidate);
            result.runnable = runnable;
            result.queued = requested - result.runnable;
        }
    }
    result
}
