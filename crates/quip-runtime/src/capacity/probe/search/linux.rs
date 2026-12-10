//! The Linux search.

use crate::capacity::{
    PredictedLoad, VramPoint, grouped,
    plan::{
        GPU_CREEP_BYTES, GPU_RESERVE_BYTES, GRANULARITY, MIB, MINIMUM_CONTEXT, VramModel,
        available_vram, largest_context, round_down,
    },
    probe::{LoadCosts, LoadPrediction},
};
use std::time::Duration;

/// At most this many loads search for the ceiling, one possibly cold and
/// the rest warm. A validation's reload is not one of them.
pub const MAX_LINUX_LOADS: u32 = 4;
/// At most this many validations, the second 4,096 tokens below the
/// first.
pub const MAX_LINUX_VALIDATIONS: u32 = 2;
/// A load whose worker VRAM missed the planning prediction by more than
/// this share refits the slope from two measured points.
pub const REFIT_ERROR_PERCENT: u64 = 3;
/// After a load fails before its VRAM could be measured, the coefficients
/// are assumed this much optimistic.
pub const ASSUMED_OPTIMISM_PERCENT: u64 = 3;
/// The second measured point of a refit.
pub const SECOND_POINT_TOKENS: u64 = 65_536;
/// Deep decode must keep at least this share of shallow decode on the same
/// load.
pub const DECODE_RATIO_PERCENT: u64 = 75;

/// The free GPU memory a load must leave: the reserve and the creep
/// allowance.
const REQUIRED_FREE_BYTES: u64 = GPU_RESERVE_BYTES + GPU_CREEP_BYTES;

/// Whether decode at depth kept [`DECODE_RATIO_PERCENT`] of decode near
/// the start of the context, both in tokens per second on the same load.
pub fn decode_holds(shallow: f64, deep: f64) -> bool {
    shallow.is_finite()
        && deep.is_finite()
        && shallow > 0.0
        && deep * 100.0 >= shallow * DECODE_RATIO_PERCENT as f64
}

/// What a Linux search starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxSearchInputs {
    pub model: VramModel,
    /// `memory.free` with no Quip worker: the lowest over the start gate.
    pub free_bytes: u64,
    /// The model limit `L`.
    pub model_limit: u64,
}

/// How a search load ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxLoad {
    /// The worker failed to load, or loaded with part of the model off the
    /// GPU, before its VRAM could be measured.
    Failed,
    /// The worker loaded fully on the GPU and answered a production-shaped
    /// request. `vram_bytes` is the worker's GPU memory, and `free_bytes`
    /// the GPU's free memory, after it.
    Measured { vram_bytes: u64, free_bytes: u64 },
}

/// Why the search loads at a context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadPurpose {
    /// The predicted ceiling, first from the planning model and then from
    /// the corrected one.
    Ceiling,
    /// A load at [`SECOND_POINT_TOKENS`] for a two-point refit.
    SecondPoint,
    /// The one step up after a pass with room for more context.
    StepUp,
    /// A reload at the context to validate.
    Validation,
    /// The step above the ceiling with llama.cpp's fit, which may put part
    /// of the model on the CPU (`--allow-partial-offload`).
    PartialOffload,
}

impl LoadPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ceiling => "ceiling",
            Self::SecondPoint => "second point",
            Self::StepUp => "step up",
            Self::Validation => "validation",
            Self::PartialOffload => "partial offload",
        }
    }
}

/// What the plan and the progress show before the first load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxPlan {
    /// The first load's context, or `None` when the prediction is under
    /// the minimum.
    pub start_tokens: Option<u64>,
    /// `A`: the VRAM the worker may use.
    pub available_bytes: u64,
    /// The prediction of the first load.
    pub predicted_vram_bytes: Option<u64>,
    /// Whether the first load comes from the page cache.
    pub first_load: PredictedLoad,
    /// What a cold or unknown first load may cost.
    pub notice: Option<String>,
    /// The planned time of the first load and a warm validation reload.
    pub planned_loads: Duration,
}

impl LinuxPlan {
    pub fn new(
        search: &LinuxSearch,
        prediction: &LoadPrediction,
        costs: &LoadCosts,
        last_swap_out_bytes: Option<u64>,
    ) -> Self {
        let first_load = prediction.kind();
        let start_tokens = search.next_load().map(|(context, _)| context);
        Self {
            start_tokens,
            available_bytes: search.available_bytes(),
            predicted_vram_bytes: start_tokens.map(|context| search.predict(context)),
            first_load,
            notice: prediction.notice(costs.estimate(first_load), last_swap_out_bytes),
            planned_loads: costs.plan(first_load, 2),
        }
    }

    /// The plan's line, as the progress shows it before the first load.
    pub fn line(&self) -> String {
        let mut line = match (self.start_tokens, self.predicted_vram_bytes) {
            (Some(start), Some(vram)) => format!(
                "Load at {} tokens: {} MiB predicted of {} MiB available.",
                grouped(start),
                grouped(vram.div_ceil(MIB)),
                grouped(self.available_bytes / MIB)
            ),
            _ => format!(
                "{} MiB of GPU memory hold less than {} tokens of context.",
                grouped(self.available_bytes / MIB),
                grouped(MINIMUM_CONTEXT)
            ),
        };
        if let Some(notice) = &self.notice {
            line.push(' ');
            line.push_str(notice);
        }
        line
    }
}

/// The Linux search's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxResult {
    pub context_tokens: u64,
    /// The worker's VRAM and the GPU's free memory measured at the context.
    pub vram_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    /// A validation passed at the context.
    pub validated: bool,
    pub limited_by: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Passed {
    context: u64,
    vram_bytes: u64,
    free_bytes: u64,
}

/// Chooses the Linux loads. See the [module](super).
#[derive(Clone, Debug)]
pub struct LinuxSearch {
    inputs: LinuxSearchInputs,
    available: u64,
    /// Measured worker VRAM, by context.
    points: Vec<VramPoint>,
    /// A load failed before its VRAM was measured.
    unmeasured_failure: bool,
    /// A measurement missed the planning prediction by more than
    /// [`REFIT_ERROR_PERCENT`].
    missed: bool,
    /// The smallest context whose load failed.
    failed_at: Option<u64>,
    best: Option<Passed>,
    loads: u32,
    stepped_up: bool,
    next: Option<(u64, LoadPurpose)>,
    validations: u32,
    validating: Option<u64>,
    validated: Option<u64>,
    validation_failed_at: Option<u64>,
}

impl LinuxSearch {
    /// Start at the planning model's ceiling for `A = free - reserve -
    /// creep`, capped at the model limit.
    pub fn new(inputs: LinuxSearchInputs) -> Self {
        Self::resume(inputs, &[])
    }

    /// Start from VRAM measured by an earlier run of the same profile: the
    /// first load goes to the corrected ceiling.
    pub fn resume(inputs: LinuxSearchInputs, points: &[VramPoint]) -> Self {
        let mut search = Self {
            inputs,
            available: available_vram(inputs.free_bytes),
            points: Vec::new(),
            unmeasured_failure: false,
            missed: false,
            failed_at: None,
            best: None,
            loads: 0,
            stepped_up: false,
            next: None,
            validations: 0,
            validating: None,
            validated: None,
            validation_failed_at: None,
        };
        for point in points {
            search.add_point(*point);
        }
        search.next = search
            .ceiling()
            .filter(|context| *context >= MINIMUM_CONTEXT)
            .map(|context| (context, LoadPurpose::Ceiling));
        search
    }

    pub fn available_bytes(&self) -> u64 {
        self.available
    }

    pub fn loads(&self) -> u32 {
        self.loads
    }

    pub fn points(&self) -> &[VramPoint] {
        &self.points
    }

    /// The next search load, or `None` once the search is done.
    pub fn next_load(&self) -> Option<(u64, LoadPurpose)> {
        self.next
    }

    /// The context the planning model predicts.
    pub fn planned_ceiling(&self) -> Option<u64> {
        self.inputs
            .model
            .ceiling(self.available, self.inputs.model_limit)
    }

    /// The worker VRAM at `context` by the measurements so far: a line
    /// through two or more measured points where the overhead is linear,
    /// else the planning model moved by the error of the largest measured
    /// point, else the planning model, 3% higher after a load failed
    /// unmeasured.
    pub fn predict(&self, context: u64) -> u64 {
        let model = &self.inputs.model;
        if context >= self.linear_start()
            && let Some((intercept, slope)) = self.fit()
        {
            return (intercept + slope * context as f64).max(0.0).ceil() as u64;
        }
        if let Some(point) = self.points.iter().max_by_key(|point| point.context_tokens) {
            let error = i128::from(point.bytes) - i128::from(model.predict(point.context_tokens));
            return u64::try_from((i128::from(model.predict(context)) + error).max(0))
                .unwrap_or(u64::MAX);
        }
        let planned = model.predict(context);
        if self.unmeasured_failure {
            planned.saturating_add(planned / 100 * ASSUMED_OPTIMISM_PERCENT)
        } else {
            planned
        }
    }

    /// The per-token cost by the measurements, in bytes: the fitted slope,
    /// or the planning model's.
    pub fn bytes_per_token(&self) -> u64 {
        self.slope().round() as u64
    }

    fn slope(&self) -> f64 {
        self.fit()
            .map(|(_, slope)| slope)
            .unwrap_or(self.inputs.model.overhead.bytes_per_token as f64)
    }

    /// The largest context the corrected model fits in `A`, below any
    /// failed load.
    fn ceiling(&self) -> Option<u64> {
        let limit = match self.failed_at {
            Some(failed) => self
                .inputs
                .model_limit
                .min(failed.saturating_sub(GRANULARITY)),
            None => self.inputs.model_limit,
        };
        largest_context(limit, |context| self.predict(context) <= self.available)
    }

    /// Where the overhead becomes linear: the last overhead point.
    fn linear_start(&self) -> u64 {
        self.inputs
            .model
            .overhead
            .points
            .last()
            .map_or(0, |(context, _)| *context)
    }

    /// The least-squares line `(intercept, slope)` through the measured
    /// points in the linear range, when there are two contexts and it
    /// rises.
    fn fit(&self) -> Option<(f64, f64)> {
        let start = self.linear_start();
        let points: Vec<(f64, f64)> = self
            .points
            .iter()
            .filter(|point| point.context_tokens >= start)
            .map(|point| (point.context_tokens as f64, point.bytes as f64))
            .collect();
        let n = points.len() as f64;
        let (x, y) = points
            .iter()
            .fold((0.0, 0.0), |(x, y), (px, py)| (x + px, y + py));
        let (mean_x, mean_y) = (x / n, y / n);
        let (mut sxx, mut sxy) = (0.0, 0.0);
        for (px, py) in &points {
            sxx += (px - mean_x) * (px - mean_x);
            sxy += (px - mean_x) * (py - mean_y);
        }
        if points.len() < 2 || sxx <= 0.0 {
            return None;
        }
        let slope = sxy / sxx;
        (slope > 0.0).then_some((mean_y - slope * mean_x, slope))
    }

    fn linear_points(&self) -> usize {
        let start = self.linear_start();
        let mut contexts: Vec<u64> = self
            .points
            .iter()
            .map(|point| point.context_tokens)
            .filter(|context| *context >= start)
            .collect();
        contexts.sort_unstable();
        contexts.dedup();
        contexts.len()
    }

    fn add_point(&mut self, point: VramPoint) {
        let planned = self.inputs.model.predict(point.context_tokens);
        if point.bytes.abs_diff(planned) * 100 > planned * REFIT_ERROR_PERCENT {
            self.missed = true;
        }
        self.points
            .retain(|known| known.context_tokens != point.context_tokens);
        self.points.push(point);
    }

    fn fail_at(&mut self, context: u64) {
        self.failed_at = Some(self.failed_at.map_or(context, |failed| failed.min(context)));
    }

    /// Record how the [next load](Self::next_load) ended, and plan the
    /// one after it. Returns whether the load passed: fully on the GPU with
    /// at least the reserve and the creep allowance free.
    pub fn record_load(&mut self, load: LinuxLoad) -> bool {
        let Some((context, purpose)) = self.next.take() else {
            return false;
        };
        self.loads += 1;
        let passed = self.observe(context, load);
        if purpose == LoadPurpose::StepUp {
            self.stepped_up = true;
        }
        self.next = self.plan_next(context, purpose, passed);
        passed
    }

    /// Add a load's measurement, updating the best pass or the failures.
    fn observe(&mut self, context: u64, load: LinuxLoad) -> bool {
        match load {
            LinuxLoad::Failed => {
                if self.points.is_empty() {
                    self.unmeasured_failure = true;
                }
                self.fail_at(context);
                false
            }
            LinuxLoad::Measured {
                vram_bytes,
                free_bytes,
            } => {
                self.add_point(VramPoint {
                    context_tokens: context,
                    bytes: vram_bytes,
                });
                if free_bytes < REQUIRED_FREE_BYTES {
                    self.fail_at(context);
                    return false;
                }
                if self.best.is_none_or(|best| context >= best.context) {
                    self.best = Some(Passed {
                        context,
                        vram_bytes,
                        free_bytes,
                    });
                }
                true
            }
        }
    }

    fn plan_next(
        &self,
        context: u64,
        purpose: LoadPurpose,
        passed: bool,
    ) -> Option<(u64, LoadPurpose)> {
        if self.loads >= MAX_LINUX_LOADS || purpose == LoadPurpose::StepUp {
            return None;
        }
        if passed && purpose == LoadPurpose::Ceiling {
            return self.step_up(context).map(|up| (up, LoadPurpose::StepUp));
        }
        let below_failure = |candidate: u64| self.failed_at.is_none_or(|failed| candidate < failed);
        if !passed
            && self.missed
            && self.linear_points() < 2
            && SECOND_POINT_TOKENS < context
            && below_failure(SECOND_POINT_TOKENS)
            && !self
                .points
                .iter()
                .any(|point| point.context_tokens == SECOND_POINT_TOKENS)
        {
            return Some((SECOND_POINT_TOKENS, LoadPurpose::SecondPoint));
        }
        let best = self.best.map_or(0, |best| best.context);
        self.ceiling()
            .filter(|ceiling| *ceiling > best && *ceiling >= MINIMUM_CONTEXT)
            .filter(|ceiling| below_failure(*ceiling))
            .map(|ceiling| (ceiling, LoadPurpose::Ceiling))
    }

    /// One step up from a pass at `context` when its free memory past the
    /// reserve holds at least one more 4,096-token step: by as many steps
    /// as it holds, at the corrected per-token cost.
    fn step_up(&self, context: u64) -> Option<u64> {
        if self.stepped_up || context >= self.inputs.model_limit {
            return None;
        }
        let best = self.best.filter(|best| best.context == context)?;
        let headroom = best.free_bytes.checked_sub(REQUIRED_FREE_BYTES)?;
        let per_step = self.slope() * GRANULARITY as f64;
        if per_step <= 0.0 {
            return None;
        }
        let steps = (headroom as f64 / per_step).floor() as u64;
        let mut up = context
            .saturating_add(steps.saturating_mul(GRANULARITY))
            .min(round_down(self.inputs.model_limit));
        if let Some(failed) = self.failed_at {
            up = up.min(failed.saturating_sub(GRANULARITY));
        }
        (up > context).then_some(up)
    }

    /// The context to validate next: the largest that passed a load, then
    /// once 4,096 tokens below a failed validation. `None` when done.
    pub fn validation(&self) -> Option<u64> {
        if self.next.is_some() || self.validated.is_some() {
            return None;
        }
        if let Some(context) = self.validating {
            return Some(context);
        }
        (self.validations == 0)
            .then_some(self.best?.context)
            .filter(|context| *context >= MINIMUM_CONTEXT)
    }

    /// Whether the GPU's free memory after a load at `context` leaves the
    /// reserve. A reload for a validation records its measurement too.
    pub fn record_validation_load(&mut self, context: u64, load: LinuxLoad) -> bool {
        let passed = match load {
            LinuxLoad::Failed => false,
            LinuxLoad::Measured {
                vram_bytes,
                free_bytes,
            } => {
                self.add_point(VramPoint {
                    context_tokens: context,
                    bytes: vram_bytes,
                });
                free_bytes >= REQUIRED_FREE_BYTES
            }
        };
        if !passed {
            self.record_validation(context, false);
        }
        passed
    }

    /// Record a validation at `context`: recall, decode and the reserve
    /// held, or not.
    pub fn record_validation(&mut self, context: u64, passed: bool) {
        self.validations += 1;
        self.validating = None;
        if passed {
            self.validated = Some(context);
            return;
        }
        self.validation_failed_at = Some(context);
        let lower = context.saturating_sub(GRANULARITY);
        if self.validations < MAX_LINUX_VALIDATIONS && lower >= MINIMUM_CONTEXT {
            self.validating = Some(lower);
        }
    }

    /// The validated ceiling, or `None` when no validation passed.
    pub fn result(&self) -> Option<LinuxResult> {
        let context = self.validated?;
        let measured = self
            .points
            .iter()
            .find(|point| point.context_tokens == context)
            .map(|point| point.bytes);
        let free = self.best.filter(|best| best.context == context);
        Some(LinuxResult {
            context_tokens: context,
            vram_bytes: measured.or(free.map(|best| best.vram_bytes)),
            free_bytes: free.map(|best| best.free_bytes),
            validated: true,
            limited_by: self.reason(context),
        })
    }

    /// Why nothing validated, for a failed run.
    pub fn failure(&self) -> String {
        match (self.best, self.validation_failed_at) {
            (_, Some(failed)) => format!(
                "validation failed at {} tokens and 4,096 tokens below it",
                grouped(failed + GRANULARITY)
            ),
            (Some(_), None) => "no validation ran".into(),
            (None, None) => match self.ceiling() {
                Some(ceiling) if ceiling < MINIMUM_CONTEXT => format!(
                    "needs at least {} tokens of context; this GPU fits {}",
                    grouped(MINIMUM_CONTEXT),
                    grouped(ceiling)
                ),
                None => format!(
                    "needs at least {} tokens of context; this GPU fits none",
                    grouped(MINIMUM_CONTEXT)
                ),
                Some(_) => format!(
                    "no load at {} tokens or more passed in {} loads",
                    grouped(MINIMUM_CONTEXT),
                    self.loads
                ),
            },
        }
    }

    fn reason(&self, context: u64) -> String {
        if context >= self.inputs.model_limit {
            return "the model limit".into();
        }
        if let Some(failed) = self.validation_failed_at.filter(|failed| *failed > context) {
            return format!("validation failed at {} tokens", grouped(failed));
        }
        let per_step = (self.slope() * GRANULARITY as f64).ceil() as u64;
        match self.best.filter(|best| best.context == context) {
            Some(best) => format!(
                "GPU memory: {} MiB free at {} tokens, and 4,096 more tokens need about {} MiB \
                 beyond the {} MiB reserve",
                grouped(best.free_bytes / MIB),
                grouped(context),
                grouped(per_step.div_ceil(MIB)),
                grouped(REQUIRED_FREE_BYTES / MIB)
            ),
            None => format!(
                "GPU memory: a load at {} tokens failed",
                grouped(self.failed_at.unwrap_or(context + GRANULARITY))
            ),
        }
    }
}
