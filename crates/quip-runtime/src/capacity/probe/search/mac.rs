//! The Mac search.

use crate::capacity::{
    CalibrationPoint, grouped,
    plan::{GRANULARITY, InstanceCost, instance_context, round_down},
    probe::GuardRejection,
};

/// The calibration prompts, in increasing size so that each step's lifetime
/// peak is its own.
pub const MAC_CALIBRATION_TOKENS: [u64; 2] = [32_768, 131_072];
/// The third calibration point when the first two give an implausible
/// slope. It is optional: past the soft time budget the probe skips it.
pub const MAC_EXTRA_CALIBRATION_TOKENS: u64 = 65_536;
/// A slope above this multiple of the planning estimate is implausible.
pub const IMPLAUSIBLE_SLOPE_FACTOR: u64 = 4;
/// The ordinary search stops after this many validations.
pub const MAX_MAC_VALIDATIONS: u32 = 3;
/// One prediction, up to two adaptive retries, then bisection. The
/// current largest model window has only 256 steps of 4,096 tokens.
pub const MAX_MAC_REFINED_VALIDATIONS: u32 = 12;
/// After a guard refusal the next candidate is this share of the ceiling
/// the guard's numbers allow.
pub const GUARD_BACKOFF_PERCENT: u64 = 97;
/// A pass steps up only when its peak stayed within this share of `B`.
pub const STEP_UP_PEAK_PERCENT: u64 = 85;
/// The Mac's decode floor at depth, in tokens per second.
pub const MAC_DECODE_FLOOR: f64 = 5.0;

/// 0.875 of `context`, rounded down to 4,096 tokens: the next candidate
/// after a contract abort, a recall failure or slow decode.
pub fn step_down(context: u64) -> u64 {
    round_down(context / 8 * 7 + context % 8 * 7 / 8)
}

/// 6.25% above `context`, rounded down to 4,096 tokens.
pub fn step_up(context: u64) -> u64 {
    round_down(context.saturating_add(context / 16))
}

/// The per-token cost `s` of `points`: the slope between two calibration
/// sizes, or the least-squares slope over three or more. `None` when it is
/// implausible: not positive, above [`IMPLAUSIBLE_SLOPE_FACTOR`] times the
/// planning `estimate`, or from fewer than two prompt sizes.
pub fn plausible_bytes_per_token(points: &[CalibrationPoint], estimate: u64) -> Option<u64> {
    let slope = least_squares_slope(points)?;
    let ceiling = u128::from(estimate.max(1)) * u128::from(IMPLAUSIBLE_SLOPE_FACTOR);
    (slope > 0 && slope.unsigned_abs() <= ceiling).then_some(slope as u64)
}

/// The least-squares slope of peak bytes over prompt tokens, rounded
/// toward zero, or `None` without two distinct prompt sizes.
fn least_squares_slope(points: &[CalibrationPoint]) -> Option<i128> {
    let n = i128::try_from(points.len()).ok()?;
    let (mut x, mut y, mut xx, mut xy) = (0_i128, 0_i128, 0_i128, 0_i128);
    for point in points {
        let (px, py) = (
            i128::from(point.prompt_tokens),
            i128::from(point.peak_bytes),
        );
        x += px;
        y += py;
        xx += px * px;
        xy += px * py;
    }
    let denominator = n * xx - x * x;
    (denominator != 0).then(|| (n * xy - x * y) / denominator)
}

/// The context the guard's own numbers admit, less 3%: with the guard's
/// per-token estimate `s_g = (estimated - current) / P`, the context
/// `0.97 × (limit - current) / s_g`, rounded down to 4,096 tokens. The
/// guard's current memory comes from its message, or its estimate less its
/// KV figure, or else the probe's own `resident_bytes`. `None` when the
/// refusal lacks its estimate or limit.
pub fn guard_ceiling(
    rejection: &GuardRejection,
    prompt_tokens: u64,
    resident_bytes: u64,
) -> Option<u64> {
    let estimated = rejection.estimated_bytes?;
    let limit = rejection.limit_bytes?;
    let current = rejection
        .current_bytes
        .or_else(|| estimated.checked_sub(rejection.kv_bytes?))
        .unwrap_or(resident_bytes);
    let kv = estimated.checked_sub(current).filter(|kv| *kv > 0)?;
    let room = limit.checked_sub(current)?;
    let tokens = u128::from(room) * u128::from(prompt_tokens) * u128::from(GUARD_BACKOFF_PERCENT)
        / (u128::from(kv) * 100);
    Some(round_down(u64::try_from(tokens).unwrap_or(u64::MAX)))
}

/// What a Mac search starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacSearchInputs {
    /// The memory budget `B` of the probe engine.
    pub budget_bytes: u64,
    /// The model limit `L`.
    pub model_limit: u64,
    /// The instances loaded, every one of which may run a request at the
    /// ceiling at once.
    pub instances: u32,
    /// `R`: the probe engine's footprint with every instance loaded.
    pub resident_bytes: u64,
    /// `s`: the measured bytes per context token.
    pub bytes_per_token: u64,
    /// The largest calibration prompt that passed.
    pub calibrated: u64,
}

/// How one validation ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MacValidation {
    /// Recall, decode and the resource contract held. `peak_bytes` is the
    /// probe engine's peak footprint, when it was read.
    Passed { peak_bytes: Option<u64> },
    /// The backend's memory guard refused the prompt of `prompt_tokens`.
    GuardRejected {
        rejection: GuardRejection,
        prompt_tokens: u64,
    },
    /// The resource contract stopped the step, or the backend ran out of
    /// memory during it.
    ContractAbort,
    /// The markers did not come back, twice.
    RecallFailed,
    /// Decode at depth ran under the floor.
    DecodeSlow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Earlier,
    Guard,
    Contract,
    Recall,
    Decode,
}

/// The Mac search's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacResult {
    pub context_tokens: u64,
    /// A validation passed at the context. Otherwise it is the largest
    /// calibration that passed.
    pub validated: bool,
    pub limited_by: String,
}

/// Chooses the Mac's validation candidates. See the [module](super).
#[derive(Clone, Debug)]
pub struct MacSearch {
    inputs: MacSearchInputs,
    predicted: u64,
    candidate: Option<u64>,
    recheck: Option<u64>,
    timed: Option<u64>,
    /// The current candidate is the one step up.
    stepping_up: bool,
    stepped_up: bool,
    validations: u32,
    passed: Option<u64>,
    /// The smallest candidate that failed, and how.
    failed: Option<(u64, Failure)>,
    guard_limited: bool,
    refining: bool,
}

impl MacSearch {
    /// Predict `C* = min((B - R) / s, L)` for one instance, and for `k`
    /// instances the context each keeps with all of them busy, rounded
    /// down to 4,096 tokens. A prediction at or below the calibrated size
    /// leaves nothing to validate.
    pub fn new(inputs: MacSearchInputs) -> Self {
        let instances = inputs.instances.max(1);
        let cost = InstanceCost {
            resident_bytes: inputs.resident_bytes / u64::from(instances),
            bytes_per_token: inputs.bytes_per_token,
            measured: true,
        };
        let predicted =
            instance_context(instances, inputs.budget_bytes, cost, inputs.model_limit).unwrap_or(0);
        Self {
            inputs,
            predicted,
            candidate: (predicted > inputs.calibrated).then_some(predicted),
            recheck: None,
            timed: None,
            stepping_up: false,
            stepped_up: false,
            validations: 0,
            passed: None,
            failed: None,
            guard_limited: false,
            refining: false,
        }
    }

    /// Opt into a bounded search for the largest passing aligned window.
    /// The caller enforces the measurement deadline on every request.
    pub fn refine(&mut self) {
        if self.validations == 0 && !self.refining {
            self.refine_current();
            self.seed(None, None);
        }
    }

    /// Switch an in-flight validation to refinement without changing
    /// the candidate, even on the optional step above an earlier pass.
    pub(crate) fn refine_current(&mut self) {
        self.refining = true;
        self.recheck = None;
        self.timed = None;
    }

    /// Resume an explicit search with matching prior observations. An old
    /// pass only chooses a first request. No result counts it as validated.
    pub fn seed(&mut self, passed: Option<u64>, failed: Option<u64>) {
        if !self.refining || self.validations != 0 {
            return;
        }
        let limit = self.refinement_limit();
        let suitable = |&n: &u64| n > self.inputs.calibrated && n <= limit && n == round_down(n);
        let passed = passed.filter(suitable);
        self.failed = failed
            .filter(suitable)
            .filter(|&n| passed.is_none_or(|p| p < n))
            .map(|n| (n, Failure::Earlier));
        self.candidate = self.untried().map(|(low, high)| {
            passed.unwrap_or_else(|| {
                // A recent miss alone gives a useful starting point close
                // to its lower edge, with the same margin as a refusal.
                let start = self.failed.map_or(self.predicted, |(miss, _)| {
                    let backed_off = u128::from(miss) * u128::from(GUARD_BACKOFF_PERCENT) / 100;
                    self.predicted.min(round_down(backed_off as u64))
                });
                start.clamp(low, high)
            })
        });
    }

    /// A single prompt cannot establish that all loaded copies can grow
    /// past the memory prediction together.
    fn refinement_limit(&self) -> u64 {
        if self.inputs.instances > 1 {
            self.predicted
        } else {
            round_down(self.inputs.model_limit)
        }
    }

    /// The first and last aligned candidates still strictly between the
    /// highest pass (or calibration) and the smallest failure.
    fn untried(&self) -> Option<(u64, u64)> {
        if self.inputs.resident_bytes >= self.inputs.budget_bytes {
            return None;
        }
        let low =
            round_down(self.passed.unwrap_or(self.inputs.calibrated)).checked_add(GRANULARITY)?;
        // Even a refusal on a step above the prediction cannot raise
        // the per-copy limit for a concurrent plan.
        let limit = self.refinement_limit();
        let high = self
            .failed
            .map_or(limit, |(n, _)| limit.min(n - GRANULARITY));
        (low <= high).then_some((low, high))
    }

    /// Start at the earlier pass if the fresh prediction still permits it.
    /// Never speculate upward on this run. A miss follows the usual retries.
    pub(crate) fn recheck(&mut self, context: u64) {
        if !self.refining
            && self.validations == 0
            && context > self.inputs.calibrated
            && context == round_down(context)
        {
            self.candidate = self.candidate.map(|candidate| candidate.min(context));
            self.recheck = Some(context);
        }
    }

    /// Schedule a real validation above the calibration and at least
    /// as large as the current usable window, subject to the prediction.
    /// A smaller timed trial cannot be evidence for the predicted ceiling.
    pub(crate) fn schedule(&mut self, tokens: u64, floor: u64) {
        if self.refining || self.validations != 0 || self.recheck.is_some() {
            return;
        }
        let minimum = floor.max(self.inputs.calibrated.saturating_add(1));
        let target = round_down(tokens).max(round_down(minimum.saturating_add(GRANULARITY - 1)));
        if self.candidate.is_some_and(|context| target < context) {
            self.candidate = Some(target);
            self.timed = Some(target);
        }
    }

    /// The context the memory model predicts.
    pub fn predicted(&self) -> u64 {
        self.predicted
    }

    /// The next context to validate, or `None` once the search is done.
    pub fn candidate(&self) -> Option<u64> {
        self.candidate
    }

    /// Whether the current candidate is the optional step up.
    pub fn stepping_up(&self) -> bool {
        self.stepping_up
    }

    pub fn validations(&self) -> u32 {
        self.validations
    }

    /// Record how the current candidate's validation ended. After a pass,
    /// `step_up_allowed` says whether the time budget allows a validation
    /// at the given larger context in an ordinary search. The explicit
    /// search continues until its caller stops or the interval is closed.
    pub fn record(&mut self, outcome: MacValidation, step_up_allowed: impl FnOnce(u64) -> bool) {
        self.record_with_footprint(outcome, None, step_up_allowed);
    }

    /// Include the resident and peak bytes of this attempt when measured.
    /// Forecasts have neither and price the ordinary seven-eighths retry.
    pub(crate) fn record_with_footprint(
        &mut self,
        outcome: MacValidation,
        footprint: Option<(u64, u64)>,
        step_up_allowed: impl FnOnce(u64) -> bool,
    ) {
        let Some(context) = self.candidate else {
            return;
        };
        self.validations += 1;
        let stepping_up = std::mem::take(&mut self.stepping_up);
        let next = match outcome {
            MacValidation::Passed { peak_bytes } => {
                self.passed = Some(self.passed.map_or(context, |passed| passed.max(context)));
                if self.refining || stepping_up {
                    None
                } else {
                    self.step_up(context, peak_bytes, step_up_allowed)
                }
            }
            MacValidation::GuardRejected {
                rejection,
                prompt_tokens,
            } => {
                self.fail(context, Failure::Guard);
                (!stepping_up).then(|| {
                    self.guard_limited = true;
                    guard_ceiling(&rejection, prompt_tokens, self.inputs.resident_bytes)
                        .filter(|derived| *derived < context)
                        .unwrap_or_else(|| step_down(context))
                })
            }
            MacValidation::ContractAbort => {
                self.fail(context, Failure::Contract);
                (!stepping_up).then(|| step_down(self.fit_after_abort(context, footprint)))
            }
            MacValidation::RecallFailed => {
                self.step_down_after(context, Failure::Recall, stepping_up)
            }
            MacValidation::DecodeSlow => {
                self.step_down_after(context, Failure::Decode, stepping_up)
            }
        };
        if self.refining {
            self.candidate = self.untried().and_then(|(low, high)| {
                if self.validations >= MAX_MAC_REFINED_VALIDATIONS {
                    return None;
                }
                // Back off again if the first retry still misses. This
                // keeps a second near miss from cutting the window in
                // half on a slow machine. Then bisect the remaining gap.
                if self.passed.is_none()
                    && self.validations <= 2
                    && let Some(retry) = next.filter(|n| (low..=high).contains(n))
                {
                    return Some(retry);
                }
                Some(low + round_down((high - low) / 2))
            });
            return;
        }
        self.candidate = next.filter(|next| {
            *next > self.inputs.calibrated
                && *next >= GRANULARITY
                && self.validations < MAX_MAC_VALIDATIONS
                && self.passed.is_none_or(|passed| *next > passed)
        });
        if self.candidate.is_none() {
            self.stepping_up = false;
        }
    }

    /// An interrupted prefill can underestimate the cost at depth. Scale
    /// the requested prompt by the fraction of its growth that would fit,
    /// then let the usual backoff leave room for the rest. The load includes
    /// all copies but the observed growth comes from a single request.
    fn fit_after_abort(&self, context: u64, footprint: Option<(u64, u64)>) -> u64 {
        let Some((resident, peak)) = footprint else {
            return context;
        };
        let budget = self.inputs.budget_bytes;
        if peak <= budget {
            return context;
        }
        if resident >= budget {
            return 0;
        }
        let prompt = context.saturating_sub(super::VALIDATION_MARGIN_TOKENS);
        let room = u128::from(budget - resident);
        let growth = u128::from(peak - resident) * u128::from(self.inputs.instances.max(1));
        // The budget was exceeded, so room / growth is strictly below one.
        (u128::from(prompt) * room / growth) as u64
    }

    fn step_down_after(
        &mut self,
        context: u64,
        failure: Failure,
        stepping_up: bool,
    ) -> Option<u64> {
        self.fail(context, failure);
        (!stepping_up).then(|| step_down(context))
    }

    fn fail(&mut self, context: u64, failure: Failure) {
        if self.failed.is_none_or(|(smallest, _)| context < smallest) {
            self.failed = Some((context, failure));
        }
    }

    fn step_up(
        &mut self,
        context: u64,
        peak_bytes: Option<u64>,
        allowed: impl FnOnce(u64) -> bool,
    ) -> Option<u64> {
        if self.recheck.is_some()
            || self.timed.is_some()
            || self.stepped_up
            || context >= self.inputs.model_limit
            || self.validations >= MAX_MAC_VALIDATIONS
        {
            return None;
        }
        let peak = peak_bytes?;
        if u128::from(peak) * 100
            > u128::from(self.inputs.budget_bytes) * u128::from(STEP_UP_PEAK_PERCENT)
        {
            return None;
        }
        let up = step_up(context).min(round_down(self.inputs.model_limit));
        if up <= context || !allowed(up) {
            return None;
        }
        self.stepped_up = true;
        self.stepping_up = true;
        Some(up)
    }

    /// The result once the search is done: the largest validated context,
    /// or else the largest calibration that passed.
    pub fn result(&self) -> MacResult {
        self.validated()
            .unwrap_or_else(|| self.fallback(self.inputs.calibrated))
    }

    /// The result with nothing validated, standing on the calibration of
    /// `calibrated` tokens, such as a smaller one than the search started
    /// from when a run asked an earlier run's calibrations again.
    pub fn fallback(&self, calibrated: u64) -> MacResult {
        let mut limited_by = if self.refining && self.validations == 0 {
            format!(
                "no validation completed above the {}-token calibration",
                grouped(calibrated)
            )
        } else if self.validations == 0 {
            let mut limited_by = format!(
                "the memory budget: the prediction of {} tokens is not above the {}-token \
                 calibration",
                grouped(self.predicted),
                grouped(self.inputs.calibrated)
            );
            if calibrated != self.inputs.calibrated {
                limited_by.push_str(&format!(
                    ", and the {}-token calibration stands",
                    grouped(calibrated)
                ));
            }
            limited_by
        } else {
            format!(
                "validation failures: {} validations failed, so the {}-token calibration stands",
                self.validations,
                grouped(calibrated)
            )
        };
        if let Some(range) = self.remaining_range() {
            limited_by.push_str(", ");
            limited_by.push_str(&range);
        }
        MacResult {
            context_tokens: calibrated,
            validated: false,
            limited_by,
        }
    }

    /// The validated result only, as when the time budget ran out.
    pub fn validated(&self) -> Option<MacResult> {
        self.passed.map(|context| MacResult {
            context_tokens: context,
            validated: true,
            limited_by: self.reason(context),
        })
    }

    fn remaining_range(&self) -> Option<String> {
        if !self.refining {
            return None;
        }
        let (low, high) = self.untried()?;
        Some(if low == high {
            format!("{} tokens untested", grouped(low))
        } else {
            format!("{} to {} tokens untested", grouped(low), grouped(high))
        })
    }

    fn reason(&self, context: u64) -> String {
        if let Some(range) = self.remaining_range() {
            return range;
        }
        if self.refining && context == self.refinement_limit() {
            return if self.inputs.instances > 1 && context < round_down(self.inputs.model_limit) {
                "the memory prediction with all copies busy".into()
            } else {
                "the model limit at 4,096-token granularity".into()
            };
        }
        if context >= self.inputs.model_limit {
            return "the model limit".into();
        }
        if !self.refining && self.guard_limited {
            return "guard admission at probe-time memory".into();
        }
        match self.failed {
            Some((failed, failure)) if failed > context => {
                let what = match failure {
                    Failure::Earlier => "an earlier validation failed at",
                    Failure::Guard => "the memory guard refused",
                    Failure::Contract => "the resource contract stopped",
                    Failure::Recall => "recall failed at",
                    Failure::Decode => "decode was too slow at",
                };
                format!("{what} {} tokens", grouped(failed))
            }
            _ if self.recheck == Some(context) => {
                "the last verified context after a larger request hit the memory reserve".into()
            }
            _ if self.timed == Some(context) => format!(
                "the ordinary probe time target (memory prediction of {} tokens untested)",
                grouped(self.predicted)
            ),
            _ => "the memory budget B".into(),
        }
    }
}
