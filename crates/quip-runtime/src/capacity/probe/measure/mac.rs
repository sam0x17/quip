//! The Mac measurement (design section 5.4).

mod estimate;

use super::{
    End, EngineSpec, MeasureContext, Measured, Measurement, ProbeEngines, ProbeEstimate,
    ProbeResult, ProbeSampler, ProbeSession, StepProgress, Stepped, Stepper, millis, prefill_rate,
    rate,
};
use crate::capacity::{
    CalibrationPoint, InstancePolicy, MemoryModel, ProbeAlternative, ProbeConditions,
    ProbeMeasurements, ProbeStep, ProbeStepKind, ProbeStepOutcome,
    elastic::rows_check::RowLoad,
    grouped,
    plan::{
        GIB, InstanceCost, InstancePlan, MacInstanceInputs, instance_context,
        instances::{mac_budget_with_reserve, plan_mac_with_reserve},
    },
    probe::{
        Abort, Answer, Clock, GuardRejection, MacContract, MacSample, MacWatch, OracleError,
        TimeBudget,
        contract::{GATE_WINDOW, MAC_ABORT_FREE_PERCENT, mac_probe_with_reserve},
        mac_start_gate,
        search::{
            MAC_CALIBRATION_TOKENS, MAC_DECODE_FLOOR, MAC_EXTRA_CALIBRATION_TOKENS, MacResult,
            MacSearch, MacSearchInputs, MacValidation, VALIDATION_MARGIN_TOKENS,
            plausible_bytes_per_token,
        },
    },
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// How long a step waits after another workload stopped it before the
/// start gate is checked again.
pub const MAC_RETRY_WAIT: Duration = Duration::from_secs(30);
/// Prefill rate assumed until the first calibration measures one.
const PLANNED_PREFILL_TOKENS_PER_SECOND: f64 = 1_500.0;
/// The Mac's output tokens.
const MAC_OUTPUT_TOKENS: u32 = 32_768;

/// Budget for slower attention at depth using the wall time of the
/// largest successful calibration. Reused points have no request clock.
/// Neither estimate substitutes for testing recall and memory at depth.
fn timed_context(steps: &[ProbeStep], remaining: Duration) -> u64 {
    const SLOWDOWN: f64 = 1.30;
    const OVERHEAD: Duration = Duration::from_secs(40); // request and restoration
    let rate = steps
        .iter()
        .filter(|s| s.kind == ProbeStepKind::Calibrate && s.outcome == ProbeStepOutcome::Passed)
        .filter_map(|s| Some((s.prompt_tokens?, s.duration_ms?)))
        .filter(|&(tokens, ms)| tokens > 0 && ms > 0)
        .max_by_key(|&(tokens, _)| tokens)
        .map_or(PLANNED_PREFILL_TOKENS_PER_SECOND, |(tokens, ms)| {
            tokens as f64 * 1_000.0 / ms as f64 / SLOWDOWN
        });
    (remaining.saturating_sub(OVERHEAD).as_secs_f64() * rate) as u64
}

/// What a Mac measurement starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacProbeInputs {
    pub memory_bytes: u64,
    pub os_reserve_percent: u8,
    /// The window each automatic instance must leave room for, if pinned.
    pub context_pin: Option<u64>,
    /// The model limit `L`.
    pub model_limit: u64,
    pub instances: InstancePolicy,
    /// `R` and `s` before the probe measures them.
    pub estimate: InstanceCost,
    /// Also validate PLE SSD offload as an alternative, when the profile
    /// does not pin it already.
    pub include_offload: bool,
}

impl MacProbeInputs {
    fn planned(self, cost: InstanceCost) -> InstancePlan {
        plan_mac_with_reserve(
            &MacInstanceInputs {
                memory_bytes: self.memory_bytes,
                cost,
                model_limit: self.model_limit,
                pinned: match self.instances {
                    InstancePolicy::Pinned(count) => Some(count),
                    InstancePolicy::Automatic { .. } => None,
                },
            },
            self.os_reserve_percent,
            self.context_pin,
        )
    }

    fn choose(self, plan: &InstancePlan) -> u32 {
        match self.instances {
            InstancePolicy::Pinned(_) => plan.instances.max(1),
            InstancePolicy::Automatic { max } => plan.recommended.clamp(1, max.max(1)),
        }
    }

    fn initial_count(self) -> u32 {
        self.choose(&self.planned(self.estimate))
    }
}

/// How a contract abort counts on a Mac.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbortKind {
    /// Another workload took the memory: wait, then retry once.
    Foreign,
    /// The probe's own request went past the contract.
    Contract,
    Broken,
}

fn classify_abort(abort: &Abort, peak: Option<u64>, budget_bytes: u64) -> AbortKind {
    match abort {
        Abort::NeighborLoading(_) => AbortKind::Foreign,
        Abort::FreeMemory { .. } if peak.is_none_or(|peak| peak <= budget_bytes) => {
            AbortKind::Foreign
        }
        Abort::FreeMemory { .. } | Abort::Footprint { .. } | Abort::SwapGrowth { .. } => {
            AbortKind::Contract
        }
        _ => AbortKind::Broken,
    }
}

fn abort_reason(abort: &Abort) -> &'static str {
    match abort {
        Abort::NeighborLoading(_) => "Another model started loading",
        Abort::FreeMemory { .. } => "Too little free memory",
        Abort::SwapGrowth { .. } => "Swap limit reached",
        Abort::Footprint { .. } => "Memory limit reached",
        _ => "Check interrupted",
    }
}

/// What may follow a request. The search is cloned for timing only.
#[derive(Clone, Copy)]
enum MacStage<'a> {
    Calibration,
    Search(&'a MacSearch, Option<u64>),
    Fallback(&'a [u64]),
    Single,
}

/// How one recall step ended.
enum Asked {
    Passed { answer: Answer, peak: Option<u64> },
    Failed(MacValidation),
}

/// Measures a Mac's ceiling with probe oMLX engines.
pub struct MacMeasurement<E: ProbeEngines, S> {
    engines: E,
    sampler: Arc<Mutex<S>>,
    clock: Arc<dyn Clock>,
    inputs: MacProbeInputs,
    state: MacState<E::Session>,
    // Only explicit recovery may retry a stop whose outcome is unknown.
    shutdown_pending: bool,
}

/// What one run has measured so far. Every run starts from a new one, so a
/// measurement used again keeps nothing of an earlier run.
struct MacState<Session> {
    checking: Option<crate::capacity::elastic::rows_check::Rows>,
    rows: Option<crate::capacity::elastic::rows_check::MeasuredRows>,
    row_load: Option<RowLoad>,
    session: Option<Session>,
    loaded: bool,
    instances: u32,
    offload: bool,
    budget_bytes: u64,
    resident_bytes: Option<u64>,
    steps: Vec<ProbeStep>,
    conditions: ProbeConditions,
    prefill: f64,
    forecast_floor: Option<u64>,
    refining: bool,
    resuming: bool,
    guard_bytes_per_token: Option<u64>,
    progress: u32,
    // Count validation attempts, including retries at the same size.
    attempts: u32,
    previous: Option<(u64, &'static str)>,
    notice: Option<String>,
}

impl<Session> MacState<Session> {
    fn new() -> Self {
        Self {
            checking: None,
            rows: None,
            row_load: None,
            session: None,
            loaded: false,
            instances: 1,
            offload: false,
            budget_bytes: 0,
            resident_bytes: None,
            steps: Vec::new(),
            conditions: ProbeConditions::default(),
            prefill: PLANNED_PREFILL_TOKENS_PER_SECOND,
            forecast_floor: None,
            refining: false,
            resuming: false,
            guard_bytes_per_token: None,
            progress: 0,
            attempts: 0,
            previous: None,
            notice: None,
        }
    }

    fn record_request(&mut self, step: ProbeStep, reason: &'static str) {
        if let Some(context) = step.context_tokens {
            self.previous = Some((context, reason));
        }
        self.steps.push(step);
    }

    fn begin_request(&mut self, kind: ProbeStepKind) {
        self.notice = (kind == ProbeStepKind::Validate).then(|| {
            self.attempts += 1;
            let label = if self.offload {
                "SSD attempt"
            } else {
                "Attempt"
            };
            let mut text = format!("{label} {}", self.attempts);
            if let Some((size, reason)) = self.previous {
                text.push_str(&format!(" · {reason} at {} tokens", grouped(size)));
            }
            text
        });
    }
}

impl<E, S> MacMeasurement<E, S>
where
    E: ProbeEngines,
    S: ProbeSampler<Sample = MacSample> + 'static,
{
    pub fn new(engines: E, sampler: S, clock: Arc<dyn Clock>, inputs: MacProbeInputs) -> Self {
        Self {
            engines,
            sampler: Arc::new(Mutex::new(sampler)),
            clock,
            inputs,
            state: MacState::new(),
            shutdown_pending: false,
        }
    }

    fn comparing_ssd(&self, cx: &MeasureContext<'_>) -> bool {
        self.inputs.include_offload
            && cx.profile.supports_ple_offload()
            && !cx.profile.ple_ssd_offload
    }

    fn extended(&self, cx: &MeasureContext<'_>) -> bool {
        cx.full_context || self.comparing_ssd(cx) || self.engines.planned_rows().is_some()
    }

    pub fn engines(&self) -> &E {
        &self.engines
    }

    pub(crate) fn engines_mut(&mut self) -> &mut E {
        &mut self.engines
    }

    /// The planned steps: the gate, the load, two calibrations and up to
    /// three validations.
    const STEPS: u32 = 7;

    fn search_steps(&self) -> u32 {
        if self.state.refining {
            4 + crate::capacity::probe::search::MAX_MAC_REFINED_VALIDATIONS
        } else {
            Self::STEPS
        }
    }

    fn progress(
        &mut self,
        cx: &mut MeasureContext<'_>,
        detail: String,
        eta: Option<Duration>,
        estimate: Option<ProbeEstimate>,
    ) {
        let steps = if cx.full_context {
            3
        } else {
            self.search_steps()
        };
        self.state.progress = (self.state.progress + 1).min(steps);
        self.update_progress(cx, detail, eta, estimate);
    }

    fn update_progress(
        &self,
        cx: &mut MeasureContext<'_>,
        detail: String,
        eta: Option<Duration>,
        estimate: Option<ProbeEstimate>,
    ) {
        let steps = if cx.full_context {
            3
        } else if let Some((_, window)) = self.engines.planned_rows() {
            self.search_steps() + crate::capacity::elastic::rows_check::steps(window)
        } else {
            self.search_steps()
        };
        cx.recorder.progress(StepProgress {
            step: self.state.progress,
            steps,
            detail,
            eta,
            estimate,
            notice: self.state.notice.clone(),
        });
    }

    /// The planned time of a validation at `context`.
    fn validation_time(&self, context: u64) -> Duration {
        Duration::from_secs_f64(context as f64 / self.state.prefill.max(1.0) + 30.0)
    }

    fn comparison_time(&self, context: u64) -> Duration {
        Duration::from_secs(60) + self.validation_time(context)
    }

    async fn stop_engine(&mut self, cx: &mut MeasureContext<'_>) -> Result<(), End> {
        let unconfirmed = || End::Failed("Quip could not confirm that the probe stopped.".into());
        if self.shutdown_pending {
            return Err(unconfirmed());
        }
        self.state.loaded = false;
        let started = self.state.session.take().is_some();
        if started || self.engines.has_pending_engine() {
            // A child can outlive a failed startup. Journal its identity
            // before stopping it, even if no session reached the search.
            let recorded = if !started && let Some(identity) = self.engines.pending_identity() {
                cx.recorder.engine(Some(identity))
            } else {
                Ok(())
            };
            // A stop can wait for the process to exit. Clear the previous
            // prompt and its estimate before the first wait, even on cancel.
            let notice = self.state.notice.take();
            self.update_progress(cx, "Stopping the probe engine".into(), None, None);
            self.state.notice = notice;
            // A dropped stop future must also leave the identity intact.
            self.shutdown_pending = true;
            if !self.engines.checked_stop().await {
                return Err(unconfirmed());
            }
            self.shutdown_pending = false;
            let cleared = cx.recorder.engine(None);
            recorded.and(cleared).map_err(End::record)?;
        }
        Ok(())
    }

    async fn launch(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        instances: u32,
        offload: bool,
    ) -> Result<(), End> {
        self.stop_engine(cx).await?;
        // A memory abort takes priority over the deadline. Cleanup can
        // also spend the remaining time. Check before starting a retry.
        if cx.cancel.is_cancelled() || stepper.budget.exhausted() {
            return Err(End::interrupted(&cx.cancel));
        }
        self.update_progress(cx, "Starting the probe engine".into(), None, None);
        let failed = |error| End::Failed(format!("the probe engine did not start: {error}"));
        let started = self
            .engines
            .start(EngineSpec {
                mac_rows: self.state.checking.map(|r| r.count),
                context_tokens: self
                    .state
                    .checking
                    .map_or(self.inputs.model_limit, |r| r.window),
                instances,
                ple_ssd_offload: offload,
                partial_offload: false,
                kv_cache: crate::capacity::elastic::KvCache::F16,
            })
            .await
            .map_err(failed)?;
        let recorded = cx.recorder.engine(started.identity.clone());
        stepper.watch(started.processes);
        self.state.session = Some(started.session);
        self.state.instances = instances;
        self.state.offload = offload;
        recorded.map_err(End::record)?;
        // Keep the session and recovery identity across the readiness wait.
        tokio::select! {
            biased;
            _ = cx.cancel.cancelled() => return Err(End::Cancelled),
            result = self.engines.wait_ready() => result.map_err(failed)?,
        }
        if let Some(ready) = self.engines.pending_identity()
            && Some(&ready) != started.identity.as_ref()
        {
            cx.recorder.engine(Some(ready)).map_err(End::record)?;
        }
        if cx.cancel.is_cancelled() || stepper.budget.exhausted() {
            return Err(End::interrupted(&cx.cancel));
        }
        Ok(())
    }

    /// Stop the engine, watch the host for 30 seconds and check the start
    /// gate over the last 10, after another workload stopped a step.
    async fn wait_for_quiet(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        abort: &Abort,
    ) -> Result<(), End> {
        // A validation's notice explains the previous attempt. While paused,
        // show what interrupted this one and time only the sampling window.
        let notice = self.state.notice.take();
        self.stop_engine(cx).await?;
        self.update_progress(
            cx,
            format!(
                "Waiting for memory pressure to settle · {}",
                abort_reason(abort)
            ),
            Some(MAC_RETRY_WAIT),
            None,
        );
        self.state.notice = notice;
        let samples = stepper
            .collect(MAC_RETRY_WAIT)
            .await
            .ok_or_else(|| End::interrupted(&cx.cancel))?;
        let end = samples.last().map(|sample| sample.at).unwrap_or_default();
        let recent: Vec<MacSample> = samples
            .into_iter()
            .filter(|sample| end.saturating_sub(sample.at) <= GATE_WINDOW)
            .collect();
        mac_start_gate(&recent).map_err(|refusal| {
            End::Deferred(
                super::DeferReason::MemoryPressure,
                format!("{refusal}. Close memory-heavy apps and run `quip probe`."),
            )
        })
    }

    fn memory_pressure(abort: &Abort) -> End {
        End::Deferred(
            super::DeferReason::MemoryPressure,
            format!(
                "{abort}, twice. Close memory-heavy apps and run `quip probe`. The previous \
                 limits stay in place."
            ),
        )
    }

    /// Launch the engine if it is not running and load the model,
    /// recording `R`.
    async fn ensure_loaded(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        estimate: Option<ProbeEstimate>,
    ) -> Result<(), End> {
        let mut retried = false;
        while !self.state.loaded {
            if self.state.session.is_none() {
                self.launch(stepper, cx, self.state.instances, self.state.offload)
                    .await?;
            }
            if self.state.resident_bytes.is_none() && !retried {
                self.progress(cx, "Loading the model".into(), None, estimate);
            } else {
                let detail = if self.state.offload {
                    "Reloading the model with SSD backing"
                } else {
                    "Reloading the model"
                };
                self.update_progress(cx, detail.into(), None, estimate);
            }
            let mut watch = MacWatch::new(
                MacContract {
                    budget_bytes: self.state.budget_bytes,
                },
                stepper.sample().await,
            );
            let started = self.clock.now();
            let Some(session) = self.state.session.as_mut() else {
                continue;
            };
            session.observe_prompt(cx.recorder.prompt_observer());
            let stepped = stepper.step(&mut watch, session.load()).await;
            let mut step = ProbeStep::new(ProbeStepKind::Load, ProbeStepOutcome::Passed);
            step.duration_ms = Some(millis(self.clock.now().saturating_sub(started)));
            match stepped {
                Stepped::Done(Ok(loaded)) => {
                    let resident = watch.summary().footprint.map(|footprint| footprint.end);
                    let Some(resident) = resident else {
                        return Err(End::Failed(
                            "the probe engine's memory footprint could not be read".into(),
                        ));
                    };
                    if self.state.checking.is_some() {
                        // This is a different process. Its guard can move with
                        // other workloads, but cannot exceed the staged ceiling.
                        // The sampler separately enforces the probe budget.
                        let ceiling = mac_budget_with_reserve(
                            self.inputs.memory_bytes,
                            self.inputs.os_reserve_percent,
                        );
                        let Some(guard_bytes) = loaded
                            .guard_ceiling_bytes
                            .filter(|limit| (1..=ceiling).contains(limit))
                        else {
                            return Err(End::Failed(
                                "The Mac rows probe could not verify the memory guard. The previous limits stay in place.".into()
                            ));
                        };
                        let limit = guard_bytes.min(self.state.budget_bytes);
                        let Some(peak) = watch
                            .peak()
                            .filter(|peak| resident > 0 && resident.max(peak.bytes) <= limit)
                        else {
                            return Err(End::Failed(
                                "The Mac rows load exceeded its memory guard or probe budget. The previous limits stay in place.".into()
                            ));
                        };
                        self.state.row_load = Some(RowLoad {
                            resident_bytes: resident,
                            guard: crate::engine::omlx::RowGuard::new(ceiling, guard_bytes),
                            staged_bytes: ceiling,
                            budget_bytes: self.state.budget_bytes,
                            peak,
                        });
                    } else {
                        // Keep the ordinary validation as the last step of
                        // its report, with that engine's own load readings.
                        step.resident_bytes = Some(resident);
                        self.state.steps.push(step);
                        self.state.resident_bytes = Some(resident);
                        if let Some(ceiling) = loaded.guard_ceiling_bytes {
                            self.state.conditions.omlx_final_ceiling_bytes = Some(ceiling);
                        }
                    }
                    self.state.loaded = true;
                }
                Stepped::Done(Err(error)) => {
                    step.outcome = ProbeStepOutcome::LoadFailed;
                    step.detail = Some(error.to_string());
                    self.state.steps.push(step);
                    return Err(End::Failed(format!(
                        "the probe engine did not load the model: {error}"
                    )));
                }
                Stepped::Aborted { abort, .. } => {
                    step.outcome = abort.outcome();
                    step.detail = Some(abort.to_string());
                    if self.state.checking.is_none() {
                        self.state.steps.push(step);
                    }
                    let kind = classify_abort(&abort, None, self.state.budget_bytes);
                    if kind == AbortKind::Foreign && !retried {
                        retried = true;
                        self.wait_for_quiet(stepper, cx, &abort).await?;
                        continue;
                    }
                    self.stop_engine(cx).await?;
                    match kind {
                        AbortKind::Foreign => return Err(Self::memory_pressure(&abort)),
                        AbortKind::Contract => {
                            return Err(End::Failed(format!(
                                "loading the model broke the resource contract: {abort}"
                            )));
                        }
                        AbortKind::Broken => return Err(End::Failed(abort.to_string())),
                    }
                }
                Stepped::Cancelled => return Err(End::Cancelled),
                Stepped::OutOfTime => return Err(End::OutOfTime),
            }
        }
        Ok(())
    }

    /// Send a recall prompt of `prompt` tokens as one step of `kind`. A
    /// recall miss is retried once with new markers, another workload's
    /// abort once after a quiet wait, and an eviction once after a reload.
    async fn ask(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        kind: ProbeStepKind,
        context: u64,
        prompt: u64,
        stage: MacStage<'_>,
    ) -> Result<Asked, End> {
        let (mut recall_retried, mut foreign_retried, mut evict_retried) = (false, false, false);
        loop {
            self.state.begin_request(kind);
            if stepper.budget.mac_refinement_extended()
                && let Some(notice) = &mut self.state.notice
            {
                notice.push_str(" · Resuming search with a 45-minute total limit");
            }
            if !self.state.loaded {
                let loading = self.forecast(stage, prompt, &stepper.budget, recall_retried);
                self.ensure_loaded(stepper, cx, Some(self.loading(loading)))
                    .await?;
            }
            // Loading can interrupt any request. Publish the actual work after
            // the reload, including retries and optional SSD measurements.
            let retry = recall_retried || foreign_retried || evict_retried;
            let action = match (kind, retry) {
                (ProbeStepKind::Calibrate, false) => "Calibrating at",
                (ProbeStepKind::Calibrate, true) => "Retrying calibration at",
                (_, false) if cx.full_context => "Checking",
                (_, false) => "Validating",
                (_, true) => "Retrying validation at",
            };
            let backing = if self.state.offload {
                " with SSD backing"
            } else {
                ""
            };
            let detail = format!("{action} {} tokens{backing}", grouped(context));
            let eta = Some(self.validation_time(context));
            let estimate = Some(self.forecast(stage, prompt, &stepper.budget, recall_retried));
            if retry {
                self.update_progress(cx, detail, eta, estimate);
            } else {
                self.progress(cx, detail, eta, estimate);
            }
            let mut watch = MacWatch::new(
                MacContract {
                    budget_bytes: self.state.budget_bytes,
                },
                stepper.sample().await,
            );
            let started = self.clock.now();
            let Some(session) = self.state.session.as_mut() else {
                continue;
            };
            let mode = if cx.full_context {
                super::RecallMode::FullContext
            } else {
                super::RecallMode::Benchmark
            };
            session.observe_prompt(cx.recorder.prompt_observer());
            let stepped = stepper.step(&mut watch, session.ask(prompt, mode)).await;
            let mut step = ProbeStep::new(kind, ProbeStepOutcome::Passed);
            step.context_tokens = (kind == ProbeStepKind::Validate).then_some(context);
            step.prompt_tokens = Some(prompt);
            step.duration_ms = Some(millis(self.clock.now().saturating_sub(started)));
            watch.summary().record(&mut step);
            let peak = watch.peak().map(|peak| peak.bytes);
            match stepped {
                Stepped::Done(Ok(answer)) => {
                    step.prompt_tokens = Some(answer.counted_tokens);
                    step.first_token_ms = answer.first_token.map(millis);
                    step.prefill_tokens_per_second = rate(prefill_rate(&answer));
                    step.decode_tokens_per_second = rate(answer.decode_tokens_per_second());
                    if cx.full_context {
                        step.full_context = Some(super::full_context_usage(&answer)?);
                    }
                    if !answer.passed() {
                        step.outcome = ProbeStepOutcome::RecallFailed;
                        self.state.record_request(step, "Recall check failed");
                        if !recall_retried {
                            recall_retried = true;
                            continue;
                        }
                        return Ok(Asked::Failed(MacValidation::RecallFailed));
                    }
                    // The full-window answer stops after four markers.
                    // Its rate is useful telemetry, but only the ordinary
                    // benchmark generates a fixed-length decode sample.
                    if !cx.full_context
                        && kind == ProbeStepKind::Validate
                        && answer
                            .decode_tokens_per_second()
                            .is_some_and(|rate| rate < MAC_DECODE_FLOOR)
                    {
                        step.outcome = ProbeStepOutcome::DecodeSlow;
                        self.state.record_request(step, "Slow reply");
                        return Ok(Asked::Failed(MacValidation::DecodeSlow));
                    }
                    self.state.record_request(step, "Check passed");
                    return Ok(Asked::Passed { answer, peak });
                }
                Stepped::Done(Err(OracleError::Guard(rejection))) => {
                    step.estimated_bytes = rejection.estimated_bytes;
                    step.limit_bytes = rejection.limit_bytes;
                    // A guard can stop an admitted prompt between samples.
                    // Keep the cause even when it sends no numeric limit.
                    step.outcome = ProbeStepOutcome::GuardRejected;
                    if rejection.aborted {
                        step.detail = Some("the memory guard stopped the prefill".into());
                        self.state
                            .record_request(step, "Memory guard stopped the prompt");
                        return Ok(Asked::Failed(MacValidation::ContractAbort));
                    }
                    self.state
                        .record_request(step, "Estimated memory exceeded the limit");
                    self.note_guard(&rejection, prompt);
                    return Ok(Asked::Failed(MacValidation::GuardRejected {
                        rejection,
                        prompt_tokens: prompt,
                    }));
                }
                Stepped::Done(Err(error)) => {
                    step.detail = Some(error.to_string());
                    match error {
                        OracleError::Evicted if !evict_retried => {
                            evict_retried = true;
                            step.outcome = ProbeStepOutcome::Error;
                            self.state.record_request(step, "Model unloaded");
                            self.state.loaded = false;
                        }
                        OracleError::Evicted
                        | OracleError::OutOfMemory(_)
                        | OracleError::Disconnected
                        | OracleError::WorkerExited { .. } => {
                            step.outcome = ProbeStepOutcome::ReserveShort;
                            self.state.record_request(
                                step,
                                match error {
                                    OracleError::OutOfMemory(_) => "Out of memory",
                                    OracleError::Evicted => "Model unloaded",
                                    _ => "Engine disconnected",
                                },
                            );
                            // The engine may be gone or holding the
                            // failed request's memory.
                            self.stop_engine(cx).await?;
                            return Ok(Asked::Failed(MacValidation::ContractAbort));
                        }
                        error => {
                            step.outcome = ProbeStepOutcome::Error;
                            self.state.steps.push(step);
                            return Err(End::Failed(format!(
                                "a {}-token request failed: {error}",
                                grouped(prompt)
                            )));
                        }
                    }
                }
                Stepped::Aborted { abort, stop_engine } => {
                    step.outcome = abort.outcome();
                    step.detail = Some(abort.to_string());
                    self.state.record_request(step, abort_reason(&abort));
                    let kind = classify_abort(&abort, peak, self.state.budget_bytes);
                    if kind == AbortKind::Foreign && !foreign_retried {
                        foreign_retried = true;
                        self.wait_for_quiet(stepper, cx, &abort).await?;
                        continue;
                    }
                    if stop_engine {
                        self.stop_engine(cx).await?;
                    }
                    match kind {
                        AbortKind::Foreign => return Err(Self::memory_pressure(&abort)),
                        AbortKind::Contract => {
                            return Ok(Asked::Failed(MacValidation::ContractAbort));
                        }
                        AbortKind::Broken => return Err(End::Failed(abort.to_string())),
                    }
                }
                Stepped::Cancelled => return Err(End::Cancelled),
                Stepped::OutOfTime => return Err(End::OutOfTime),
            }
        }
    }

    /// The guard's own bytes per token, for the report's memory model.
    fn note_guard(&mut self, rejection: &GuardRejection, prompt: u64) {
        if self.state.guard_bytes_per_token.is_some() || prompt == 0 {
            return;
        }
        let current = rejection
            .current_bytes
            .or(self.state.resident_bytes)
            .unwrap_or_default();
        self.state.guard_bytes_per_token = rejection
            .estimated_bytes
            .and_then(|estimated| estimated.checked_sub(current))
            .map(|kv| kv / prompt);
    }

    /// Calibrate at 32,768 and 131,072 tokens, adding 65,536 when the
    /// slope is implausible and the soft budget allows.
    async fn calibrate(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
    ) -> Result<Vec<CalibrationPoint>, End> {
        let limit = self
            .inputs
            .model_limit
            .saturating_sub(VALIDATION_MARGIN_TOKENS);
        let mut points = Vec::new();
        for tokens in MAC_CALIBRATION_TOKENS {
            if tokens > limit {
                break;
            }
            match self
                .ask(
                    stepper,
                    cx,
                    ProbeStepKind::Calibrate,
                    tokens,
                    tokens,
                    MacStage::Calibration,
                )
                .await?
            {
                Asked::Passed { answer, peak } => {
                    if points.is_empty()
                        && let Some(rate) = prefill_rate(&answer)
                    {
                        self.state.prefill = rate;
                    }
                    if let Some(peak_bytes) = peak {
                        points.push(CalibrationPoint {
                            prompt_tokens: tokens,
                            peak_bytes,
                        });
                    }
                }
                Asked::Failed(_) => break,
            }
        }
        if points.len() == MAC_CALIBRATION_TOKENS.len()
            && plausible_bytes_per_token(
                &points,
                InstanceCost::mac_estimate(&cx.profile.model).bytes_per_token,
            )
            .is_none()
            && stepper
                .budget
                .allows(self.validation_time(MAC_EXTRA_CALIBRATION_TOKENS))
            && let Asked::Passed {
                peak: Some(peak_bytes),
                ..
            } = self
                .ask(
                    stepper,
                    cx,
                    ProbeStepKind::Calibrate,
                    MAC_EXTRA_CALIBRATION_TOKENS,
                    MAC_EXTRA_CALIBRATION_TOKENS,
                    MacStage::Calibration,
                )
                .await?
        {
            points.push(CalibrationPoint {
                prompt_tokens: MAC_EXTRA_CALIBRATION_TOKENS,
                peak_bytes,
            });
            points.sort_by_key(|point| point.prompt_tokens);
        }
        Ok(points)
    }

    /// Ask the earlier calibration sizes again, largest first,
    /// and return the first that passes in this run.
    async fn calibrate_again(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        points: &[CalibrationPoint],
    ) -> Result<u64, End> {
        let mut sizes: Vec<u64> = points.iter().map(|point| point.prompt_tokens).collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        sizes.dedup();
        for (index, &tokens) in sizes.iter().enumerate() {
            if let Asked::Passed { .. } = self
                .ask(
                    stepper,
                    cx,
                    ProbeStepKind::Calibrate,
                    tokens,
                    tokens,
                    MacStage::Fallback(&sizes[index + 1..]),
                )
                .await?
            {
                return Ok(tokens);
            }
        }
        Err(End::Failed(
            "no validation passed, and no calibration size passed again at this load, so \
             the probe has nothing to stand on"
                .into(),
        ))
    }

    async fn run(
        &mut self,
        stepper: &mut Stepper<S>,
        cx: &mut MeasureContext<'_>,
    ) -> Result<ProbeResult, End> {
        let inputs = self.inputs;
        self.progress(
            cx,
            "Checking that memory is free".into(),
            Some(GATE_WINDOW),
            None,
        );
        let gate = stepper
            .collect(GATE_WINDOW)
            .await
            .ok_or_else(|| End::interrupted(&cx.cancel))?;
        mac_start_gate(&gate).map_err(|refusal| End::gate(&refusal))?;
        let free_start = gate.iter().filter_map(|sample| sample.free_percent).min();
        self.state.conditions.free_percent_start = free_start;
        self.state.conditions.swap_bytes = gate.last().and_then(|sample| sample.swap_used_bytes);

        // The profile's PLE SSD offload, off unless pinned.
        let (offload, first) = if cx.full_context {
            if inputs.model_limit < quip_types::FULL_CONTEXT_TOKENS {
                return Err(End::Failed(
                    "This model cannot serve a 1,048,576-token window.".into(),
                ));
            }
            (cx.profile.supports_ple_offload(), 1)
        } else {
            (cx.profile.ple_ssd_offload, inputs.initial_count())
        };
        if !self.extended(cx) {
            self.state.forecast_floor = Some(cx.recorder.mac_context_floor(first));
        }
        self.launch(stepper, cx, first, offload).await?;
        let unloaded = stepper
            .sample()
            .await
            .footprint
            .map_or(0, |footprint| footprint.current_bytes);
        let budget = mac_probe_with_reserve(
            inputs.memory_bytes,
            free_start.unwrap_or(0),
            unloaded,
            inputs.os_reserve_percent,
        );
        self.state.conditions.os_reserve_percent = Some(inputs.os_reserve_percent);
        self.state.budget_bytes = budget.bytes;
        self.state.conditions.others_bytes = Some(budget.others_bytes);
        let initial = if cx.full_context {
            Some((MacStage::Single, quip_types::FULL_CONTEXT_MAX_INPUT))
        } else if cx
            .reusable
            .as_ref()
            .is_some_and(|m| m.calibrations.len() >= 2)
        {
            // The recheck size depends on the measured resident footprint.
            None
        } else {
            Some((MacStage::Calibration, MAC_CALIBRATION_TOKENS[0]))
        };
        let estimate = initial.map(|(stage, prompt)| {
            self.loading(self.forecast(stage, prompt, &stepper.budget, false))
        });
        self.ensure_loaded(stepper, cx, estimate).await?;

        if cx.full_context {
            let context = quip_types::FULL_CONTEXT_TOKENS;
            let trial = self
                .ask(
                    stepper,
                    cx,
                    ProbeStepKind::Validate,
                    context,
                    quip_types::FULL_CONTEXT_MAX_INPUT,
                    MacStage::Single,
                )
                .await?;
            if let Asked::Failed(why) = trial {
                let reason = match why {
                    MacValidation::GuardRejected { .. } => "the memory guard refused the prompt",
                    MacValidation::ContractAbort => "the memory reserve was too low",
                    _ => "the reply did not recall all four markers",
                };
                let backing = if offload { "SSD-backed " } else { "" };
                return Err(End::Failed(format!(
                    "The {backing}1M trial failed because {reason}."
                )));
            }
            return Ok(ProbeResult::full_context(
                offload,
                None,
                std::mem::take(&mut self.state.steps),
                std::mem::take(&mut self.state.conditions),
            ));
        }

        let reused = cx
            .reusable
            .as_ref()
            .filter(|measurements| measurements.calibrations.len() >= 2)
            .map(|measurements| measurements.calibrations.clone());
        let reused_calibrations = reused.is_some();
        let points = match reused {
            Some(points) => {
                self.state.progress += MAC_CALIBRATION_TOKENS.len() as u32;
                points
            }
            None => {
                let points = self.calibrate(stepper, cx).await?;
                cx.recorder
                    .measurements(ProbeMeasurements {
                        profile_digest: ProbeMeasurements::digest_for(
                            &crate::capacity::CapacityProfile {
                                instances: first,
                                ..cx.profile.clone()
                            },
                        ),
                        measured_at_ms: crate::now_ms(),
                        calibrations: points.clone(),
                        vram: Vec::new(),
                    })
                    .map_err(End::record)?;
                points
            }
        };
        let Some(calibrated) = points.iter().map(|point| point.prompt_tokens).max() else {
            return Err(End::Failed(format!(
                "no calibration passed, so the probe has nothing to stand on; the smallest is {} \
                 tokens",
                grouped(MAC_CALIBRATION_TOKENS[0])
            )));
        };
        let measured_slope = plausible_bytes_per_token(
            &points,
            InstanceCost::mac_estimate(&cx.profile.model).bytes_per_token,
        );
        let bytes_per_token = measured_slope.unwrap_or(inputs.estimate.bytes_per_token);

        // With R and s measured, an automatic count may change.
        let resident_one =
            self.state.resident_bytes.unwrap_or_default() / u64::from(self.state.instances);
        let measured = |resident_bytes: u64| InstanceCost {
            resident_bytes,
            bytes_per_token,
            measured: measured_slope.is_some(),
        };
        let plan = inputs.planned(measured(resident_one));
        let instances = inputs.choose(&plan);
        if instances != self.state.instances {
            self.launch(stepper, cx, instances, offload).await?;
            self.ensure_loaded(stepper, cx, None).await?;
        }
        let resident_bytes = self.state.resident_bytes.unwrap_or_default();

        let mut search = MacSearch::new(MacSearchInputs {
            budget_bytes: self.state.budget_bytes,
            model_limit: inputs.model_limit,
            instances,
            resident_bytes,
            bytes_per_token,
            calibrated,
        });
        // Keep automatic, fixed-row and dedicated checks on their existing
        // budgets. A manual sizing run can narrow a real memory miss rather
        // than settling for a calibration many hundreds of thousands below it.
        let manual = cx.trigger == crate::capacity::probe::ProbeTrigger::Explicit
            && self.engines.planned_rows().is_none();
        if manual
            && let Some((pass, miss)) = cx
                .recorder
                .mac_search_bounds(instances, self.state.budget_bytes)
        {
            search.refine();
            search.seed(pass, Some(miss));
            self.state.refining = true;
            // Do not spend every run proving the same lower bound. Only
            // reserve more time for a genuine recheck with a new midpoint.
            if let Some(lower) = pass
                && search.candidate() == Some(lower)
                && !self.extended(cx)
            {
                let mut forecast = search.clone();
                forecast.record(MacValidation::Passed { peak_bytes: None }, |_| false);
                if let Some(next) = forecast.candidate() {
                    self.state.resuming = true;
                    stepper.budget.reserve_mac_refinement(
                        self.validation_time(lower) + self.validation_time(next),
                    );
                }
            }
        } else if !manual
            && !self.comparing_ssd(cx)
            && let Some(context) = cx.recorder.mac_recheck(instances)
        {
            // The ordinary recheck deliberately stays below a previous
            // miss. An explicit search with no applicable bounds (e.g.
            // more free memory) must use today's prediction instead.
            search.recheck(context);
        }
        if !self.extended(cx) && !self.state.refining {
            search.schedule(
                timed_context(&self.state.steps, stepper.budget.soft_remaining()),
                cx.recorder.mac_context_floor(instances),
            );
        }
        let mut out_of_time = false;
        while let Some(context) = search.candidate() {
            // An unexpectedly slow first pass can also leave the next
            // trial short. Never extend for a third attempt.
            if self.state.resuming && search.validations() == 1 && search.validated().is_some() {
                stepper
                    .budget
                    .reserve_mac_refinement(self.validation_time(context));
            }
            // Leave time for shutdown once we have a usable result. The
            // stepper also enforces the hard deadline during every attempt.
            if self.state.refining
                && search.validated().is_some()
                && self.validation_time(context) > stepper.budget.remaining()
            {
                out_of_time = true;
                break;
            }
            let validation = match self
                .ask(
                    stepper,
                    cx,
                    ProbeStepKind::Validate,
                    context,
                    context - VALIDATION_MARGIN_TOKENS,
                    MacStage::Search(
                        &search,
                        (reused_calibrations || instances != first).then_some(calibrated),
                    ),
                )
                .await
            {
                Ok(Asked::Passed { answer, peak }) => {
                    // Reusing calibrations skips the prefill measurement.
                    // Price the next trial at the speed just observed at
                    // depth before deciding if the ordinary deadline fits.
                    if self.state.refining
                        && let Some(rate) = prefill_rate(&answer)
                    {
                        self.state.prefill = rate;
                    }
                    MacValidation::Passed { peak_bytes: peak }
                }
                Ok(Asked::Failed(validation)) => validation,
                Err(End::OutOfTime) => {
                    out_of_time = true;
                    break;
                }
                Err(end) => return Err(end),
            };
            // Use this attempt's load, including any reload after a miss.
            let attempt = self.state.steps.last();
            let peak = attempt.and_then(|step| step.peak_bytes);
            if manual
                && !self.state.refining
                && (attempt.is_some_and(|step| step.outcome == ProbeStepOutcome::GuardRejected)
                    || matches!(validation, MacValidation::ContractAbort)
                        && peak.is_some_and(|bytes| bytes > self.state.budget_bytes))
            {
                // Keep the size we actually tried, plus earlier passes,
                // misses and attempts against the same deadline.
                search.refine_current();
                self.state.refining = true;
            }
            search.record_with_footprint(validation, self.state.resident_bytes.zip(peak), |up| {
                stepper.budget.allows(self.validation_time(up))
            });
        }
        // A memory abort can coincide with the deadline. Handle the
        // abort first, but keep only a validated result on expiry.
        let mut result = if out_of_time || stepper.budget.exhausted() {
            let mut result = search.validated().ok_or(End::OutOfTime)?;
            result.limited_by = format!("the probe's hard time budget ({})", result.limited_by);
            result
        } else {
            search.result()
        };
        // A calibration can stand in for validation only on the same
        // run and under the same load. A new count needs its own pass.
        if !result.validated && (reused_calibrations || instances != first) {
            let calibrated = self.calibrate_again(stepper, cx, &points).await?;
            result = search.fallback(calibrated);
        }

        let mut alternatives = inputs
            .planned(measured(resident_bytes / u64::from(instances)))
            .alternatives;
        // A fitted memory slope is not a measured context. Only report a
        // window as measured at the count and depth that actually passed.
        for row in &mut alternatives {
            row.measured = row.instances == Some(instances) && result.validated && row.available;
            if row.measured {
                row.context_tokens = Some(result.context_tokens);
            }
        }
        if offload {
            // Pinned offload: the resident profile is the alternative, which
            // would load more than the pin set out to save.
            alternatives.push(ProbeAlternative {
                instances: None,
                ple_ssd_offload: Some(false),
                quantization: None,
                available: true,
                measured: false,
                context_tokens: None,
                reason: Some("not measured: PLE SSD offload is pinned".into()),
                resident_bytes: None,
            });
        } else if cx.profile.supports_ple_offload() {
            let offloaded = self
                .offload_alternative(
                    stepper,
                    cx,
                    instances,
                    bytes_per_token,
                    calibrated,
                    result.context_tokens,
                )
                .await?;
            alternatives.extend(offloaded);
        }
        // The optional offload measurement can also spend the budget.
        if !result.validated && stepper.budget.exhausted() {
            return Err(End::OutOfTime);
        }
        if cx.trigger == crate::capacity::probe::ProbeTrigger::Explicit
            && !inputs.include_offload
            && !offload
            && instances == 1
            && let Some((count, window)) = self.engines.planned_rows()
        {
            let rows = crate::capacity::elastic::rows_check::Rows::new(count, window)
                .map_err(|msg| End::Failed(msg.into()))?;
            if !result.validated || !rows.fits(&cx.profile.model, result.context_tokens) {
                return Err(End::Failed("These rows need more room than the measured Mac context provides. Choose fewer rows or a smaller window.".into()));
            }
            // Only the opted-in second engine gets its own time budget.
            // The first engine and all regular probes keep their deadlines.
            let stepper = Stepper::new(
                Arc::clone(&self.sampler),
                cx.cancel.clone(),
                TimeBudget::mac_extended(Arc::clone(&self.clock)),
            );
            self.state.progress = Self::STEPS;
            self.state.notice = None;
            self.state.checking = Some(rows);
            self.launch(&stepper, cx, 1, false).await?;
            self.ensure_loaded(&stepper, cx, None).await?;
            let client = self
                .engines
                .row_client()
                .ok_or_else(|| End::Failed("The Mac rows probe did not start.".into()))?;
            self.state.rows = Some(
                rows.check(
                    client,
                    &stepper,
                    cx,
                    self.state.row_load.as_ref().ok_or_else(|| {
                        End::Failed("The Mac rows probe did not measure the model load.".into())
                    })?,
                    Self::STEPS,
                    result.context_tokens,
                )
                .await?,
            );
            self.state.progress += crate::capacity::elastic::rows_check::steps(window);
        }
        let plan = inputs.planned(measured(resident_bytes / u64::from(instances)));
        Ok(self.result(
            result,
            instances,
            plan.recommended,
            plan.reasons,
            alternatives,
            resident_bytes / u64::from(instances),
            bytes_per_token,
            offload,
        ))
    }

    /// PLE SSD offload as an alternative to the resident profile: validated
    /// once at the run's instance count when the run asked for it and the
    /// soft budget allows a load and a validation the size of the
    /// `validated` one, else listed unmeasured. A measured offload
    /// footprint also predicts every other count, as the resident plan
    /// does, so the report holds each memory mode and count with why it
    /// fits or not.
    async fn offload_alternative(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        instances: u32,
        bytes_per_token: u64,
        calibrated: u64,
        validated: u64,
    ) -> Result<Vec<ProbeAlternative>, End> {
        let mut alternative = ProbeAlternative {
            instances: None,
            ple_ssd_offload: Some(true),
            quantization: None,
            available: true,
            measured: false,
            context_tokens: None,
            reason: None,
            resident_bytes: None,
        };
        if !self.inputs.include_offload {
            return Ok(vec![alternative]);
        }
        if !stepper.budget.allows(self.comparison_time(validated)) {
            alternative.reason = Some("not measured: the soft time budget ran out".into());
            return Ok(vec![alternative]);
        }
        // The SSD comparison is an independent measurement.
        self.state.attempts = 0;
        self.state.previous = None;
        self.state.notice = None;
        let mut resident_one = None;
        let measured = async {
            self.launch(stepper, cx, instances, true).await?;
            let estimate = self.forecast(
                MacStage::Single,
                validated.saturating_sub(VALIDATION_MARGIN_TOKENS),
                &stepper.budget,
                false,
            );
            self.ensure_loaded(stepper, cx, Some(self.loading(estimate)))
                .await?;
            let resident = self.state.resident_bytes.unwrap_or_default() / u64::from(instances);
            resident_one = Some(resident);
            let context = instance_context(
                instances,
                self.state.budget_bytes,
                InstanceCost {
                    resident_bytes: resident,
                    bytes_per_token,
                    measured: true,
                },
                self.inputs.model_limit,
            )
            .filter(|context| *context > calibrated);
            let Some(context) = context else {
                return Ok(Err(format!(
                    "with offload {} GiB stay resident, which leaves no more context",
                    resident / GIB
                )));
            };
            match self
                .ask(
                    stepper,
                    cx,
                    ProbeStepKind::Validate,
                    context,
                    context - VALIDATION_MARGIN_TOKENS,
                    MacStage::Single,
                )
                .await?
            {
                Asked::Passed { .. } => Ok(Ok(context)),
                Asked::Failed(_) => Ok(Err(format!(
                    "the validation at {} tokens failed",
                    grouped(context)
                ))),
            }
        }
        .await;
        self.stop_engine(cx).await?;
        match measured {
            Ok(Ok(context)) => {
                alternative.measured = true;
                alternative.context_tokens = Some(context);
            }
            Ok(Err(reason)) => {
                alternative.measured = true;
                alternative.available = false;
                alternative.reason = Some(reason);
            }
            Err(end @ (End::Cancelled | End::Record(_))) => return Err(end),
            Err(End::OutOfTime) => {
                alternative.reason = Some("not measured: the time budget ran out".into());
            }
            Err(End::Deferred(_, detail) | End::Failed(detail)) => {
                alternative.reason = Some(format!("not measured: {detail}"));
            }
        }
        let Some(resident) = resident_one.filter(|_| alternative.measured) else {
            return Ok(vec![alternative]);
        };
        alternative.instances = Some(instances);
        alternative.resident_bytes = Some(resident);
        // Every other count, predicted from the measured offload footprint.
        let plan = plan_mac_with_reserve(
            &MacInstanceInputs {
                memory_bytes: self.inputs.memory_bytes,
                cost: InstanceCost {
                    resident_bytes: resident,
                    bytes_per_token,
                    measured: true,
                },
                model_limit: self.inputs.model_limit,
                pinned: None,
            },
            self.inputs.os_reserve_percent,
            self.inputs.context_pin,
        );
        Ok(plan
            .alternatives
            .into_iter()
            .map(|predicted| {
                if predicted.instances == Some(instances) {
                    alternative.clone()
                } else {
                    ProbeAlternative {
                        ple_ssd_offload: Some(true),
                        // Predicted from a measured footprint, not validated.
                        measured: false,
                        resident_bytes: Some(resident),
                        ..predicted
                    }
                }
            })
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn result(
        &mut self,
        result: MacResult,
        instances: u32,
        recommended_instances: u32,
        reasons: Vec<String>,
        alternatives: Vec<ProbeAlternative>,
        resident_bytes: u64,
        bytes_per_token: u64,
        offload: bool,
    ) -> ProbeResult {
        let passed = self.state.steps.iter().rev().find(|step| {
            step.kind == ProbeStepKind::Validate
                && step.outcome == ProbeStepOutcome::Passed
                && step.context_tokens == Some(result.context_tokens)
        });
        let tenths = |bytes: u64| format!("{:.1}", bytes as f64 / GIB as f64);
        let method_summary = if result.validated {
            let mut summary = format!("validated {} (recall 4/4", result.context_tokens);
            if let Some(peak) = passed.and_then(|step| step.peak_bytes) {
                summary.push_str(&format!(
                    ", peak {} GiB of B {} GiB",
                    tenths(peak),
                    tenths(self.state.budget_bytes)
                ));
            }
            if let Some(free) = passed.and_then(|step| step.min_free_percent) {
                summary.push_str(&format!(", min free {free}%"));
            }
            summary.push(')');
            summary
        } else {
            format!(
                "calibrated {} after failed validations (free stayed above {}%)",
                result.context_tokens, MAC_ABORT_FREE_PERCENT
            )
        };
        ProbeResult {
            context_tokens: result.context_tokens,
            output_tokens: MAC_OUTPUT_TOKENS,
            instances,
            recommended_instances,
            ple_ssd_offload: offload,
            quantization: None,
            validated: result.validated,
            limited_by: result.limited_by,
            reasons,
            alternatives,
            quantizations: Vec::new(),
            steps: std::mem::take(&mut self.state.steps),
            conditions: std::mem::take(&mut self.state.conditions),
            memory_model: Some(MemoryModel {
                resident_bytes,
                bytes_per_token,
                guard_bytes_per_token: self.state.guard_bytes_per_token,
            }),
            vram_model: None,
            method_label: if offload {
                "omlx offload"
            } else {
                "omlx resident"
            }
            .into(),
            method_summary,
            split: None,
        }
    }
}

impl<E, S> Measurement for MacMeasurement<E, S>
where
    E: ProbeEngines,
    S: ProbeSampler<Sample = MacSample> + 'static,
{
    fn shutdown_pending(&self) -> bool {
        self.shutdown_pending
    }

    fn calibration_instances(&self, _configured: u32) -> u32 {
        self.inputs.initial_count()
    }

    fn row_observations(
        &self,
        report: &crate::capacity::CapacityProbeReport,
        base: &crate::capacity::CapacityReceipt,
    ) -> Option<crate::capacity::MacRowObservations> {
        let load = self.state.row_load.as_ref()?;
        self.state.rows.as_ref()?.observations(
            report,
            base,
            load.resident_bytes,
            load.guard.minimum(),
            load.staged_bytes,
        )
    }

    fn save_rows(
        &self,
        state: &std::path::Path,
        receipt: &crate::capacity::CapacityReceipt,
    ) -> std::io::Result<()> {
        if let Some(rows) = &self.state.rows {
            rows.check.save(state, receipt)?;
        }
        Ok(())
    }

    async fn measure(&mut self, cx: &mut MeasureContext<'_>) -> Measured {
        // An engine left by a run that was dropped mid-way stops first.
        if let Err(end) = self.stop_engine(cx).await {
            return end.measured();
        }
        self.state = MacState::new();
        let mut stepper = Stepper::new(
            Arc::clone(&self.sampler),
            cx.cancel.clone(),
            if self.extended(cx) {
                TimeBudget::mac_extended(Arc::clone(&self.clock))
            } else {
                TimeBudget::mac(Arc::clone(&self.clock))
            },
        );
        let result = self.run(&mut stepper, cx).await;
        if let Err(end) = self.stop_engine(cx).await {
            return end.measured();
        }
        stepper.watch(super::Watched::default());
        match result {
            Ok(result) => Measured::Result(Box::new(result)),
            Err(end) => end.measured(),
        }
    }
}
