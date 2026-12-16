//! The Linux search.

use crate::capacity::{
    PredictedLoad, VramPoint, grouped,
    host::eligibility::and_list,
    plan::{
        GPU_CREEP_BYTES, GPU_RESERVE_BYTES, GRANULARITY, MIB, MINIMUM_CONTEXT, VramModel,
        available_vram, largest_context, round_down,
        split::LayerLayout,
        vram::{DeviceLoad, free_for_limit},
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxSearchInputs {
    pub model: VramModel,
    /// The model limit `L`.
    pub model_limit: u64,
    /// Each GPU the search measures on, in CUDA order: one, or each GPU of
    /// a split by layers.
    pub devices: Vec<DeviceTrack>,
    /// The weights' layer layout a split divides; `None` on one GPU.
    pub layout: Option<LayerLayout>,
}

impl LinuxSearchInputs {
    /// A search on one GPU with `free_bytes` free and no Quip worker.
    pub fn one(model: VramModel, free_bytes: u64, model_limit: u64) -> Self {
        Self {
            model,
            model_limit,
            devices: vec![DeviceTrack {
                label: None,
                free_bytes,
                share: None,
            }],
            layout: None,
        }
    }
}

/// One GPU of a search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceTrack {
    /// Such as `GPU 1 (GPU-f3a81c52…)` on a split; `None` on one GPU.
    pub label: Option<String>,
    /// `memory.free` with no Quip worker: the lowest over the start gate.
    pub free_bytes: u64,
    /// What the GPU holds of the fixed split; `None` on one GPU, which
    /// holds the whole model.
    pub share: Option<DeviceLoad>,
}

/// One GPU's reading after a load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceReading {
    /// The worker's memory on the GPU.
    pub vram_bytes: u64,
    /// The GPU's free memory.
    pub free_bytes: u64,
}

impl DeviceReading {
    pub(crate) fn allocation(limit_mib: u64) -> u64 {
        limit_mib
            .saturating_mul(MIB)
            .saturating_sub(GPU_CREEP_BYTES)
    }
}

/// How a search load ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinuxLoad {
    /// The worker failed to load, loaded with part of the model off the
    /// GPUs, or loaded a split only after llama.cpp turned pipeline
    /// parallelism off, before its VRAM could be measured.
    Failed,
    /// The worker loaded fully on the GPUs and answered a production-shaped
    /// request: each GPU's reading after it, in CUDA order.
    Measured(Vec<DeviceReading>),
}

impl LinuxLoad {
    /// A load measured on one GPU.
    pub fn measured(vram_bytes: u64, free_bytes: u64) -> Self {
        Self::Measured(vec![DeviceReading {
            vram_bytes,
            free_bytes,
        }])
    }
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
    /// `A`: the VRAM the worker may use on each GPU, in CUDA order.
    pub available_bytes: Vec<u64>,
    /// The prediction of the first load on each GPU.
    pub predicted_vram_bytes: Option<Vec<u64>>,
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
            predicted_vram_bytes: start_tokens.map(|context| search.predict_devices(context)),
            first_load,
            notice: prediction.notice(costs.estimate(first_load), last_swap_out_bytes),
            planned_loads: costs.plan(first_load, 2),
        }
    }

    /// The plan's line, as the progress shows it before the first load. A
    /// split lists each GPU's figure in CUDA order.
    pub fn line(&self) -> String {
        let mib = |values: &[u64], round: fn(u64) -> u64| {
            and_list(
                &values
                    .iter()
                    .map(|bytes| grouped(round(*bytes)))
                    .collect::<Vec<_>>(),
            )
        };
        let available = mib(&self.available_bytes, |bytes| bytes / MIB);
        let mut line = match (self.start_tokens, &self.predicted_vram_bytes) {
            (Some(start), Some(vram)) => format!(
                "Load at {} tokens: {} MiB predicted of {available} MiB available.",
                grouped(start),
                mib(vram, |bytes| bytes.div_ceil(MIB)),
            ),
            _ => format!(
                "{available} MiB of GPU memory hold less than {} tokens of context.",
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
    /// The worker's VRAM on each GPU measured at the context, in CUDA
    /// order.
    pub vram_bytes: Option<Vec<u64>>,
    /// Each GPU's free memory after the load at the context.
    pub free_bytes: Option<Vec<u64>>,
    /// A validation passed at the context.
    pub validated: bool,
    pub limited_by: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Passed {
    context: u64,
    readings: Vec<DeviceReading>,
}

/// One GPU's measurements and the memory its share may use.
#[derive(Clone, Debug)]
struct Track {
    label: Option<String>,
    share: Option<DeviceLoad>,
    /// `A`: the VRAM the worker may use on the GPU.
    available: u64,
    /// The per-card limit less creep, independent of other users' memory.
    allocation: Option<u64>,
    /// Measured worker VRAM on the GPU, by context.
    points: Vec<VramPoint>,
}

/// Chooses the Linux loads. See the [module](super).
///
/// On a split each GPU is a track with its own share of the fixed split,
/// its own available memory and its own measured points, which correct its
/// own prediction. The ceiling is the largest context every track holds,
/// so the GPU that binds limits it; a load passes only with the reserve and
/// the creep allowance free on every GPU.
#[derive(Clone, Debug)]
pub struct LinuxSearch {
    inputs: LinuxSearchInputs,
    tracks: Vec<Track>,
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
    /// creep` on each GPU, capped at the model limit.
    pub fn new(inputs: LinuxSearchInputs) -> Self {
        Self::resume(inputs, &[])
    }

    /// Start from VRAM measured by an earlier run of the same profile: the
    /// first load goes to the corrected ceiling. A split's points name
    /// their GPU by its CUDA index; a point of another shape is left out.
    pub fn resume(inputs: LinuxSearchInputs, points: &[VramPoint]) -> Self {
        let limits = vec![None; inputs.devices.len()];
        Self::resume_with_limits(inputs, points, &limits)
    }

    pub(crate) fn resume_with_limits(
        inputs: LinuxSearchInputs,
        points: &[VramPoint],
        limits_mib: &[Option<u64>],
    ) -> Self {
        assert_eq!(limits_mib.len(), inputs.devices.len());
        let tracks = inputs
            .devices
            .iter()
            .zip(limits_mib)
            .map(|(device, &limit)| Track {
                label: device.label.clone(),
                share: device.share,
                available: available_vram(free_for_limit(device.free_bytes, limit)),
                allocation: limit.map(DeviceReading::allocation),
                points: Vec::new(),
            })
            .collect();
        let mut search = Self {
            inputs,
            tracks,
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
        let split = search.split();
        for point in points {
            let index = match point.cuda_index {
                None if !split => 0,
                Some(index) if split => index as usize,
                _ => continue,
            };
            if index < search.tracks.len() {
                search.add_point(index, point.context_tokens, point.bytes);
            }
        }
        search.next = search
            .ceiling()
            .filter(|context| *context >= MINIMUM_CONTEXT)
            .map(|context| (context, LoadPurpose::Ceiling));
        search
    }

    /// Whether the search measures a split across several GPUs.
    fn split(&self) -> bool {
        self.tracks.len() > 1
    }

    /// `A` on each GPU, in CUDA order.
    pub fn available_bytes(&self) -> Vec<u64> {
        self.tracks.iter().map(|track| track.available).collect()
    }

    pub fn loads(&self) -> u32 {
        self.loads
    }

    /// Every measured point; a split's name their GPU's CUDA index.
    pub fn points(&self) -> Vec<VramPoint> {
        let split = self.split();
        self.tracks
            .iter()
            .enumerate()
            .flat_map(|(index, track)| {
                track.points.iter().map(move |point| VramPoint {
                    cuda_index: split.then_some(index as u32),
                    ..*point
                })
            })
            .collect()
    }

    /// The next search load, or `None` once the search is done.
    pub fn next_load(&self) -> Option<(u64, LoadPurpose)> {
        self.next
    }

    /// The context the planning model predicts.
    pub fn planned_ceiling(&self) -> Option<u64> {
        largest_context(self.inputs.model_limit, |context| {
            self.tracks
                .iter()
                .all(|track| self.planned(track, context) <= track.available)
        })
    }

    /// The planning model's VRAM of `track` at `context`: the whole model's
    /// on one GPU, or the GPU's share of a split.
    fn planned(&self, track: &Track, context: u64) -> u64 {
        match (track.share, &self.inputs.layout) {
            (Some(share), Some(layout)) => {
                self.inputs.model.predict_device(layout, &share, context)
            }
            _ => self.inputs.model.predict(context),
        }
    }

    /// The worker VRAM at `context` by the measurements so far, summed over
    /// the GPUs.
    pub fn predict(&self, context: u64) -> u64 {
        self.predict_devices(context).iter().sum()
    }

    /// The worker VRAM on each GPU at `context` by its measurements so far:
    /// a line through two or more measured points where the overhead is
    /// linear, else the planning model moved by the error of the largest
    /// measured point, else the planning model, 3% higher after a load
    /// failed unmeasured.
    pub fn predict_devices(&self, context: u64) -> Vec<u64> {
        self.tracks
            .iter()
            .map(|track| self.predict_track(track, context))
            .collect()
    }

    fn predict_track(&self, track: &Track, context: u64) -> u64 {
        if context >= self.linear_start()
            && let Some((intercept, slope)) = self.fit(track)
        {
            return (intercept + slope * context as f64).max(0.0).ceil() as u64;
        }
        if let Some(point) = track.points.iter().max_by_key(|point| point.context_tokens) {
            let error =
                i128::from(point.bytes) - i128::from(self.planned(track, point.context_tokens));
            return u64::try_from((i128::from(self.planned(track, context)) + error).max(0))
                .unwrap_or(u64::MAX);
        }
        let planned = self.planned(track, context);
        if self.unmeasured_failure {
            planned.saturating_add(planned / 100 * ASSUMED_OPTIMISM_PERCENT)
        } else {
            planned
        }
    }

    /// The per-token cost by the measurements, in bytes, summed over the
    /// GPUs: each fitted slope, or the planning model's.
    pub fn bytes_per_token(&self) -> u64 {
        self.tracks
            .iter()
            .map(|track| self.slope(track))
            .sum::<f64>()
            .round() as u64
    }

    /// The per-token cost of `track`: its fitted slope, or the planning
    /// model's, which on a split is the cost of its own KV cache and the
    /// pipeline's copies, measured between two linear contexts.
    fn slope(&self, track: &Track) -> f64 {
        if let Some((_, slope)) = self.fit(track) {
            return slope;
        }
        if track.share.is_none() {
            return self.inputs.model.overhead.bytes_per_token as f64;
        }
        let low = self.linear_start().max(MINIMUM_CONTEXT);
        let high = low + GRANULARITY;
        (self.planned(track, high) as f64 - self.planned(track, low) as f64) / GRANULARITY as f64
    }

    /// The largest context the corrected model fits in `A` on every GPU,
    /// below any failed load.
    fn ceiling(&self) -> Option<u64> {
        let limit = match self.failed_at {
            Some(failed) => self
                .inputs
                .model_limit
                .min(failed.saturating_sub(GRANULARITY)),
            None => self.inputs.model_limit,
        };
        largest_context(limit, |context| self.fits(context))
    }

    /// The router admits a capped load using the static estimate even when
    /// a measured refit predicts a smaller footprint. Respect both bounds
    /// on every card, including an uncapped neighbour in the same split.
    fn fits(&self, context: u64) -> bool {
        self.tracks
            .iter()
            .all(|track| self.predict_track(track, context) <= track.available)
            && (!self.limited()
                || self
                    .tracks
                    .iter()
                    .all(|track| self.planned(track, context) <= track.available))
    }

    fn limited(&self) -> bool {
        self.tracks.iter().any(|track| track.allocation.is_some())
    }

    fn readings_fit(&self, readings: &[DeviceReading]) -> bool {
        self.tracks.iter().zip(readings).all(|(track, reading)| {
            reading.free_bytes >= REQUIRED_FREE_BYTES
                && track
                    .allocation
                    .is_none_or(|limit| reading.vram_bytes <= limit)
        })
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

    /// The least-squares line `(intercept, slope)` through `track`'s
    /// measured points in the linear range, when there are two contexts
    /// and it rises.
    fn fit(&self, track: &Track) -> Option<(f64, f64)> {
        let start = self.linear_start();
        let points: Vec<(f64, f64)> = track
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

    /// The linear contexts measured on every GPU.
    fn linear_points(&self) -> usize {
        let start = self.linear_start();
        self.tracks
            .iter()
            .map(|track| {
                let mut contexts: Vec<u64> = track
                    .points
                    .iter()
                    .map(|point| point.context_tokens)
                    .filter(|context| *context >= start)
                    .collect();
                contexts.sort_unstable();
                contexts.dedup();
                contexts.len()
            })
            .min()
            .unwrap_or_default()
    }

    fn add_point(&mut self, index: usize, context: u64, bytes: u64) {
        let planned = self.planned(&self.tracks[index], context);
        if bytes.abs_diff(planned) * 100 > planned * REFIT_ERROR_PERCENT {
            self.missed = true;
        }
        let track = &mut self.tracks[index];
        track.points.retain(|known| known.context_tokens != context);
        track.points.push(VramPoint {
            context_tokens: context,
            bytes,
            cuda_index: None,
        });
    }

    /// Add one reading for each GPU at `context`; readings of another
    /// count of GPUs add nothing and say so.
    fn add_readings(&mut self, context: u64, readings: &[DeviceReading]) -> bool {
        if readings.len() != self.tracks.len() {
            return false;
        }
        for (index, reading) in readings.iter().enumerate() {
            self.add_point(index, context, reading.vram_bytes);
        }
        true
    }

    fn fail_at(&mut self, context: u64) {
        self.failed_at = Some(self.failed_at.map_or(context, |failed| failed.min(context)));
    }

    /// Record how the [next load](Self::next_load) ended, and plan the
    /// one after it. Returns whether the load passed: fully on the GPUs
    /// with at least the reserve and the creep allowance free on each.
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
    /// A failed load, such as a split whose pipeline fell back, adds no
    /// point to any GPU.
    fn observe(&mut self, context: u64, load: LinuxLoad) -> bool {
        let readings = match load {
            LinuxLoad::Measured(readings) if self.add_readings(context, &readings) => readings,
            _ => {
                if self.tracks.iter().all(|track| track.points.is_empty()) {
                    self.unmeasured_failure = true;
                }
                self.fail_at(context);
                return false;
            }
        };
        if !self.readings_fit(&readings) {
            self.fail_at(context);
            return false;
        }
        if self
            .best
            .as_ref()
            .is_none_or(|best| context >= best.context)
        {
            self.best = Some(Passed { context, readings });
        }
        true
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
            && (!self.limited() || self.fits(SECOND_POINT_TOKENS))
            && !self.tracks.iter().any(|track| {
                track
                    .points
                    .iter()
                    .any(|point| point.context_tokens == SECOND_POINT_TOKENS)
            })
        {
            return Some((SECOND_POINT_TOKENS, LoadPurpose::SecondPoint));
        }
        let best = self.best.as_ref().map_or(0, |best| best.context);
        self.ceiling()
            .filter(|ceiling| *ceiling > best && *ceiling >= MINIMUM_CONTEXT)
            .filter(|ceiling| below_failure(*ceiling))
            .map(|ceiling| (ceiling, LoadPurpose::Ceiling))
    }

    /// How many 4,096-token steps each GPU's free memory past the reserve
    /// holds after the pass at `best`, at its corrected per-token cost;
    /// `None` for a GPU under the reserve or without a cost.
    fn headroom_steps(&self, best: &Passed) -> Vec<Option<u64>> {
        self.tracks
            .iter()
            .zip(&best.readings)
            .map(|(track, reading)| {
                let mut headroom = reading.free_bytes.checked_sub(REQUIRED_FREE_BYTES)?;
                if let Some(limit) = track.allocation {
                    headroom = headroom.min(limit.checked_sub(reading.vram_bytes)?);
                }
                let per_step = self.slope(track) * GRANULARITY as f64;
                (per_step > 0.0).then(|| (headroom as f64 / per_step).floor() as u64)
            })
            .collect()
    }

    /// The GPU of a pass whose free memory holds the fewest steps: the one
    /// that binds.
    fn binding(&self, best: &Passed) -> Option<usize> {
        self.headroom_steps(best)
            .iter()
            .enumerate()
            .min_by_key(|(_, steps)| steps.unwrap_or_default())
            .map(|(index, _)| index)
    }

    /// One step up from a pass at `context` when the free memory past the
    /// reserve on every GPU holds at least one more 4,096-token step: by as
    /// many steps as the GPU that binds holds, at its corrected per-token
    /// cost.
    fn step_up(&self, context: u64) -> Option<u64> {
        if self.stepped_up || context >= self.inputs.model_limit {
            return None;
        }
        let best = self.best.as_ref().filter(|best| best.context == context)?;
        let steps = self
            .headroom_steps(best)
            .into_iter()
            .collect::<Option<Vec<u64>>>()?
            .into_iter()
            .min()?;
        let mut up = context
            .saturating_add(steps.saturating_mul(GRANULARITY))
            .min(round_down(self.inputs.model_limit));
        if let Some(failed) = self.failed_at {
            up = up.min(failed.saturating_sub(GRANULARITY));
        }
        if self.limited() {
            up = up.min(self.ceiling()?);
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
            .then_some(self.best.as_ref()?.context)
            .filter(|context| *context >= MINIMUM_CONTEXT)
    }

    /// Whether the free memory after a load at `context` leaves the
    /// reserve on every GPU. A reload for a validation records its
    /// measurement too.
    pub fn record_validation_load(&mut self, context: u64, load: LinuxLoad) -> bool {
        let passed = match load {
            LinuxLoad::Measured(readings) => {
                self.add_readings(context, &readings) && self.readings_fit(&readings)
            }
            LinuxLoad::Failed => false,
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
            .tracks
            .iter()
            .map(|track| {
                track
                    .points
                    .iter()
                    .find(|point| point.context_tokens == context)
                    .map(|point| point.bytes)
            })
            .collect::<Option<Vec<u64>>>();
        let best = self.best.as_ref().filter(|best| best.context == context);
        let reading = |field: fn(&DeviceReading) -> u64| {
            best.map(|best| best.readings.iter().map(field).collect::<Vec<_>>())
        };
        Some(LinuxResult {
            context_tokens: context,
            vram_bytes: measured.or_else(|| reading(|reading| reading.vram_bytes)),
            free_bytes: reading(|reading| reading.free_bytes),
            validated: true,
            limited_by: self.reason(context),
        })
    }

    /// Why nothing validated, for a failed run.
    pub fn failure(&self) -> String {
        let fits = if self.split() {
            "these GPUs fit"
        } else {
            "this GPU fits"
        };
        match (&self.best, self.validation_failed_at) {
            (_, Some(failed)) => format!(
                "validation failed at {} tokens and 4,096 tokens below it",
                grouped(failed + GRANULARITY)
            ),
            (Some(_), None) => "no validation ran".into(),
            (None, None) => match self.ceiling() {
                Some(ceiling) if ceiling < MINIMUM_CONTEXT => format!(
                    "needs at least {} tokens of context; {fits} {}",
                    grouped(MINIMUM_CONTEXT),
                    grouped(ceiling)
                ),
                None => format!(
                    "needs at least {} tokens of context; {fits} none",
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
        let Some((best, index)) = self
            .best
            .as_ref()
            .filter(|best| best.context == context)
            .and_then(|best| Some((best, self.binding(best)?)))
        else {
            return format!(
                "GPU memory: a load at {} tokens failed",
                grouped(self.failed_at.unwrap_or(context + GRANULARITY))
            );
        };
        let track = &self.tracks[index];
        let per_step = (self.slope(track) * GRANULARITY as f64).ceil() as u64;
        if let Some(limit) = track.allocation
            && (self.planned(track, context + GRANULARITY) > limit
                || best.readings[index].vram_bytes.saturating_add(per_step) > limit)
        {
            let label = track.label.as_deref().unwrap_or("the GPU");
            return format!(
                "GPU memory limit on {label} is {} MiB including the creep allowance",
                grouped((limit + GPU_CREEP_BYTES) / MIB)
            );
        }
        let free = grouped(best.readings[index].free_bytes / MIB);
        let need = grouped(per_step.div_ceil(MIB));
        let reserve = grouped(REQUIRED_FREE_BYTES / MIB);
        match &track.label {
            Some(label) => format!(
                "GPU memory: {label} has {free} MiB free at {} tokens, and 4,096 more tokens \
                 need about {need} MiB on it beyond the {reserve} MiB reserve",
                grouped(context)
            ),
            None => format!(
                "GPU memory: {free} MiB free at {} tokens, and 4,096 more tokens need about \
                 {need} MiB beyond the {reserve} MiB reserve",
                grouped(context)
            ),
        }
    }
}
