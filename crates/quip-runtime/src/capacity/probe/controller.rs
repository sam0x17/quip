//! The probe controller: one run's phases from the drain barrier to the
//! applied receipt (design sections 2.3, 5.7, 5.8 and 8.3).
//!
//! The controller owns `probe-run.json` and the receipt, and drives a
//! [`Measurement`] between stopping production and relaunching it. What
//! production is, how the scheduler drains and how an engine stops and
//! launches are the [`ProbeHost`]'s, which the daemon implements around its
//! engine controller.

use super::{
    ProbeTrigger,
    decision::{MAX_DETAIL_BYTES, MAX_RUN_DETAIL_BYTES, decide, record_text},
    measure::{
        DeferReason, MeasureContext, MeasureRecorder, Measured, Measurement, ProbeCancel,
        StepProgress,
    },
};
use crate::capacity::recheck::ReserveMiss;
use crate::capacity::{
    CAPACITY_RECORD_SCHEMA_VERSION, CapacityCandidate, CapacityReceipt, CapacityTarget, HostFact,
    ProbeEngine, ProbeMeasurements, ProbePhase, ProbeRun, ReceiptGuard, alternative_candidate_id,
    current_receipt, read_probe_run, rollback_probe_receipt,
    validations::{record_validation, report_facts},
    write_candidate, write_probe_run, write_report,
};
use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::watch;

/// How long a run waits for turns and shells to finish by default.
pub const DEFAULT_PROBE_WAIT: Duration = Duration::from_secs(10 * 60);

/// Why production could not stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProductionError {
    /// Work started that a stop would interrupt.
    Busy(String),
    Failed(String),
}

/// The daemon side of a run.
pub trait ProbeHost: Send {
    /// Close dispatch to new turns and goal continuations, and resolve once
    /// no turn or shell uses the engine. Dispatch stays closed until
    /// [`reopen`](Self::reopen), also when the run stops waiting first.
    fn drained(&mut self) -> impl Future<Output = ()> + Send;

    /// Stop the production engine without forcing it.
    /// [`ProductionError::Busy`] leaves production as it was. After
    /// [`ProductionError::Failed`] production may be stopped, so the run
    /// launches it again.
    fn stop_production(&mut self) -> impl Future<Output = Result<(), ProductionError>> + Send;

    /// Launch production with the receipt now in the state directory. An
    /// inhibited engine stays stopped, and one still running after a failed
    /// stop keeps running.
    fn launch_production(&mut self) -> impl Future<Output = Result<(), String>> + Send;

    /// Recheck a user-selected plan before publishing either its row
    /// measurements or its base receipt.
    fn check_plan(&self) -> Result<(), String> {
        Ok(())
    }

    /// Only a host with a pending settings change bound to this exact
    /// measurement can commit it while publishing the new generation.
    fn accepts_plan_change(&self, _receipt: &CapacityReceipt) -> bool {
        false
    }

    /// Apply a specific receipt. A host that resolves the launch against
    /// fresh hardware facts can check it used this exact measurement.
    fn launch_measured(
        &mut self,
        _receipt: &CapacityReceipt,
    ) -> impl Future<Output = Result<(), String>> + Send {
        self.launch_production()
    }

    /// Bring back production when the run ends without applying a receipt.
    /// A host that changed devices for the probe can restore the previous set.
    fn restore_production(&mut self) -> impl Future<Output = Result<(), String>> + Send {
        self.launch_production()
    }

    /// Reopen the dispatch [`drained`](Self::drained) closed. A run calls
    /// it once, last, however it ended and whether or not production
    /// launched, so held work goes on or meets the engine's own state.
    fn reopen(&mut self) -> impl Future<Output = ()> + Send;
}

/// Whether a run applies what it measures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeMode {
    Apply,
    /// Write the receipt as a candidate only.
    DryRun,
    /// Report only. No candidate or active receipt may be written.
    FullContext,
    /// Explicit two-slot diagnostic. Its only output is run status.
    Overlap,
    /// Measure nothing and apply this receipt, a dry run's candidate that
    /// still matches the profile (`quip probe --apply`), with the same
    /// drain, stop, relaunch and rollback as a measured one.
    Install(Box<CapacityReceipt>),
    /// Switch settings using existing evidence. Leave both the active
    /// measurement and the candidate file alone, even during recovery.
    ApplyPlan(Box<CapacityReceipt>),
}

/// One requested run.
#[derive(Clone, Debug)]
pub struct ProbeRequest {
    pub run_id: String,
    pub trigger: ProbeTrigger,
    pub mode: ProbeMode,
    /// How long to wait for turns and shells before deferring.
    pub wait: Duration,
    /// The profile the settings resolve to, with its pins.
    pub target: CapacityTarget,
    /// The facts the profile's host fingerprint digests.
    pub host_facts: Vec<HostFact>,
    /// This run's cancel. The daemon makes one for each request and keeps
    /// a clone for whatever may cancel the run, such as `quip probe
    /// --cancel` or a lifecycle stop.
    pub cancel: ProbeCancel,
}

/// A run's progress, as status shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbeProgress {
    pub run_id: String,
    pub phase: Option<ProbePhase>,
    pub step: StepProgress,
    /// Monotonic clock at publication, shared by all followers of a step.
    pub step_started: Option<Instant>,
    /// Counters and local arrival time, reset on each new attempt.
    pub prefill: Option<(quip_models::PromptProgress, Instant)>,
}

impl ProbeProgress {
    pub(super) fn observe_prompt(
        &mut self,
        update: super::PromptUpdate,
        timer: &mut quip_models::PromptTimer,
    ) {
        match update {
            super::PromptUpdate::Reading(counts) => {
                self.step.eta = timer.observe(counts).map(Duration::from_secs);
                self.prefill = Some((counts, Instant::now()));
            }
            super::PromptUpdate::Reply => {
                self.prefill = None;
                *timer = Default::default();
                self.step.eta = None;
                self.step.estimate = None;
                self.step.detail = "Checking reply".into();
            }
        }
    }

    pub(crate) fn prompt_status(&self, now: Instant) -> Option<quip_types::CapacityPrefill> {
        let (counts, at) = self.prefill?;
        Some(quip_types::CapacityPrefill {
            processed: counts.processed,
            total: counts.total,
            last_update_seconds: now.saturating_duration_since(at).as_secs(),
        })
    }

    pub(crate) fn probe_eta(&self, now: Instant) -> Option<quip_types::CapacityProbeEta> {
        let estimate = self.step.estimate?;
        let age = now.saturating_duration_since(self.step_started?);
        let reading = match self.prefill {
            Some((counts, at)) => Some((
                counts,
                self.remaining_seconds(at)?,
                self.remaining_seconds(now)?,
            )),
            None => None,
        };
        let mut total = estimate.at(age, reading)?;
        // Some step timers include additional start-up allowance.
        if let Some(left) = self.remaining_seconds(now) {
            total.seconds = total.seconds.max(left);
            total.with_retries_seconds = total.with_retries_seconds.max(total.seconds);
        }
        (total.seconds <= estimate.budget.saturating_sub(age).as_secs()).then_some(total)
    }

    /// Prefer the observed uncached rate over an initial step estimate.
    /// An unchanged counter cannot establish a new rate, and a finished
    /// prompt says nothing about how long the reply will take.
    pub(crate) fn remaining_seconds(&self, now: Instant) -> Option<u64> {
        if let Some((counts, at)) = self.prefill {
            let age = now.saturating_duration_since(at).as_secs();
            if counts.processed >= counts.total || age >= 15 {
                return None;
            }
            return self
                .step
                .eta?
                .as_secs()
                .checked_sub(age)
                .filter(|seconds| *seconds > 0);
        }
        let elapsed = self
            .step_started
            .map_or(Duration::ZERO, |start| now.saturating_duration_since(start));
        self.step
            .eta?
            .as_secs()
            .checked_sub(elapsed.as_secs())
            .filter(|seconds| *seconds > 0)
    }
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub run_id: String,
    pub phase: ProbePhase,
    pub detail: Option<String>,
    pub deferred: Option<DeferReason>,
    /// The receipt that is now live, or the candidate of a dry run.
    pub receipt: Option<CapacityReceipt>,
    pub report: Option<PathBuf>,
    pub candidate: Option<PathBuf>,
    /// A pin the client may offer to remove.
    pub proposal: Option<String>,
}

/// Why a run could not start.
#[derive(Debug, thiserror::Error)]
pub enum ProbeStartError {
    #[error("a probe is already running (run {0})")]
    AlreadyRunning(String),
    #[error("could not record the probe run: {0}")]
    Record(#[from] io::Error),
}

/// Runs probes one at a time for one state directory.
pub struct ProbeController<H> {
    state_dir: PathBuf,
    host: H,
    progress: watch::Sender<ProbeProgress>,
    #[cfg(test)]
    pub(super) overlap_save_failures: u8,
}

/// Writes `probe-run.json` and progress for a measurement.
struct Recorder<'a> {
    state_dir: &'a Path,
    run: &'a mut ProbeRun,
    target: &'a CapacityTarget,
    recheck: std::cell::Cell<Option<ReserveMiss>>,
    progress: &'a watch::Sender<ProbeProgress>,
}

impl Recorder<'_> {
    fn write(&mut self) -> io::Result<()> {
        self.run.updated_at_ms = self.run.updated_at_ms.max(crate::now_ms());
        write_probe_run(self.state_dir, self.run)
    }
}

impl MeasureRecorder for Recorder<'_> {
    fn engine(&mut self, engine: Option<ProbeEngine>) -> io::Result<()> {
        self.run.engine = engine;
        self.write()
    }

    fn measurements(&mut self, measurements: ProbeMeasurements) -> io::Result<()> {
        self.run.measurements = Some(measurements);
        self.write()
    }

    fn mac_context_floor(&self, instances: u32) -> u64 {
        let fallback = if self.target.automatic {
            self.target.fallback
        } else {
            self.target.configured
        };
        let measured = self
            .run
            .previous_receipt
            .as_ref()
            .filter(|r| {
                r.profile.instances == instances
                    && self.target.instances.accepts(instances)
                    && r.profile
                        == crate::capacity::CapacityProfile {
                            instances,
                            ..self.target.profile.clone()
                        }
            })
            .map_or(0, |r| r.context_tokens);
        fallback.max(measured)
    }

    fn mac_search_bounds(&self, instances: u32, budget: u64) -> Option<(Option<u64>, u64)> {
        let profile = &self.target.profile;
        let report = crate::capacity::read_report(self.state_dir, &profile.backend, &profile.model)
            .ok()??;
        let (passed, miss) = mac_search_hint(
            self.state_dir,
            self.target,
            instances,
            Some(budget),
            &report,
            self.run.previous_receipt.as_ref(),
        )?;
        let bounds = (passed, miss.failed);
        self.recheck.set(Some(miss));
        Some(bounds)
    }

    fn mac_recheck(&self, instances: u32) -> Option<u64> {
        let receipt = self.run.previous_receipt.as_ref()?;
        let profile = &self.target.profile;
        let report = crate::capacity::read_report(self.state_dir, &profile.backend, &profile.model)
            .ok()??;
        let miss = mac_recheck(
            self.state_dir,
            self.target,
            instances,
            receipt,
            &report,
            crate::now_ms(),
        );
        let context = miss.as_ref().map(|m| m.passed);
        self.recheck.set(miss);
        context
    }

    fn progress(&mut self, step: StepProgress) {
        self.progress.send_modify(|progress| {
            progress.step_started = Some(Instant::now());
            progress.step = step;
            progress.prefill = None;
        });
    }

    fn prompt_observer(&self) -> Option<super::PromptObserver> {
        let sender = self.progress.clone();
        // A new observer belongs to one attempt. Keep its timing samples
        // out of the public snapshot cloned by each status follower.
        let timer = std::sync::Mutex::new(quip_models::PromptTimer::default());
        Some(std::sync::Arc::new(move |update| {
            let mut timer = timer.lock().unwrap_or_else(|e| e.into_inner());
            sender.send_modify(|current| current.observe_prompt(update, &mut timer));
        }))
    }
}

impl<H: ProbeHost> ProbeController<H> {
    pub fn new(state_dir: impl Into<PathBuf>, host: H) -> Self {
        Self {
            state_dir: state_dir.into(),
            host,
            progress: watch::channel(ProbeProgress::default()).0,
            #[cfg(test)]
            overlap_save_failures: 0,
        }
    }

    pub fn into_host(self) -> H {
        self.host
    }

    pub fn host(&self) -> &H {
        &self.host
    }

    pub fn host_mut(&mut self) -> &mut H {
        &mut self.host
    }

    pub fn progress(&self) -> watch::Receiver<ProbeProgress> {
        self.progress.subscribe()
    }

    /// Move `run` to `phase` and record it.
    fn advance(&self, run: &mut ProbeRun, phase: ProbePhase) -> io::Result<()> {
        debug_assert!(
            run.phase.allows(phase),
            "{:?} -> {phase:?} is not a probe transition",
            run.phase
        );
        run.phase = phase;
        run.updated_at_ms = run.updated_at_ms.max(crate::now_ms());
        self.progress.send_modify(|progress| {
            progress.phase = Some(phase);
            if phase != ProbePhase::Measuring {
                progress.prefill = None;
                progress.step = StepProgress::default();
                progress.step_started = None;
            }
        });
        write_probe_run(&self.state_dir, run)
    }

    /// Run one probe with `measurement`, cancelled by the request's
    /// `cancel`. The run is refused while another run's record is
    /// unfinished. Once recorded as pending it always ends with an outcome:
    /// production can relaunch once probe shutdown is confirmed, with the
    /// previous receipt unless the new one applied. Dispatch then reopens.
    pub async fn run<M: Measurement>(
        &mut self,
        request: ProbeRequest,
        measurement: &mut M,
    ) -> Result<ProbeOutcome, ProbeStartError> {
        let profile = &request.target.profile;
        let existing = read_probe_run(&self.state_dir).ok().flatten();
        if let Some(existing) = existing.as_ref().filter(|run| run.is_active()) {
            return Err(ProbeStartError::AlreadyRunning(existing.run_id.clone()));
        }
        let now = crate::now_ms();
        let reusable = existing
            .and_then(|run| run.measurements)
            .filter(|measurements| {
                let mut calibration = profile.clone();
                if request.mode != ProbeMode::FullContext {
                    calibration.instances = measurement.calibration_instances(profile.instances);
                }
                measurements.reusable_for(&calibration, now)
            });
        let mut run = ProbeRun {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: request.run_id.clone(),
            phase: ProbePhase::Pending,
            backend: profile.backend.clone(),
            model: profile.model.clone(),
            started_at_ms: now,
            updated_at_ms: now,
            engine: None,
            previous_receipt: current_receipt(&self.state_dir, profile),
            candidate: None,
            detail: None,
            measurements: reusable.clone(),
        };
        write_probe_run(&self.state_dir, &run)?;
        // The facts of the receipt the run may replace, read before the
        // run's report replaces the report they are in.
        let replaced_facts = run
            .previous_receipt
            .as_ref()
            .and_then(|previous| report_facts(&self.state_dir, previous));
        self.progress.send_replace(ProbeProgress {
            run_id: run.run_id.clone(),
            phase: Some(ProbePhase::Pending),
            ..ProbeProgress::default()
        });
        let outcome = self
            .drive(
                &mut run,
                &request,
                reusable,
                replaced_facts.as_deref(),
                measurement,
            )
            .await;
        // The drain barrier closed dispatch, whatever happened since.
        self.host.reopen().await;
        Ok(outcome)
    }

    /// A recorded run from the drain barrier to its end.
    async fn drive<M: Measurement>(
        &mut self,
        run: &mut ProbeRun,
        request: &ProbeRequest,
        reusable: Option<ProbeMeasurements>,
        replaced_facts: Option<&[HostFact]>,
        measurement: &mut M,
    ) -> ProbeOutcome {
        let profile = &request.target.profile;
        let cancel = &request.cancel;
        let mut outcome = Ended::new(&run.run_id);
        let overlap = request.mode == ProbeMode::Overlap;
        // Pending: the drain barrier.
        let drained = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            drained = tokio::time::timeout(request.wait, self.host.drained()) => Some(drained.is_ok()),
        };
        match drained {
            None => {
                return self
                    .finish(
                        run,
                        ProbePhase::Cancelled,
                        outcome.detail("cancelled while waiting for work to finish"),
                    )
                    .await;
            }
            Some(false) => {
                outcome.deferred = Some(DeferReason::Busy);
                let detail = format!(
                    "turns or shells were still running after {} seconds; nothing changed",
                    request.wait.as_secs()
                );
                return self
                    .finish(run, ProbePhase::Deferred, outcome.detail(detail))
                    .await;
            }
            Some(true) => {}
        }

        if overlap && request.trigger != ProbeTrigger::Explicit {
            return self
                .finish(
                    run,
                    ProbePhase::Failed,
                    outcome.detail("The overlap diagnostic requires an explicit request."),
                )
                .await;
        }

        if let ProbeMode::ApplyPlan(receipt) = &request.mode
            && !self.host.accepts_plan_change(receipt)
        {
            return self.record_end(
                run,
                ProbePhase::Failed,
                outcome.detail("no matching capacity plan change was prepared"),
            );
        }

        // Stopping production. Until it is asked to stop, ending the run
        // leaves production as it is.
        if let Err(error) = self.advance(run, ProbePhase::Stopping) {
            return self.record_end(run, ProbePhase::Failed, outcome.record(error));
        }
        match self.host.stop_production().await {
            Ok(()) => {}
            Err(ProductionError::Busy(detail)) => {
                outcome.deferred = Some(DeferReason::Busy);
                return self.record_end(run, ProbePhase::Deferred, outcome.detail(detail));
            }
            // The stop may have got part of the way, so production is
            // launched again.
            Err(ProductionError::Failed(detail)) => {
                let detail = format!("production did not stop: {detail}");
                return self
                    .finish(run, ProbePhase::Failed, outcome.detail(detail))
                    .await;
            }
        }
        if cancel.is_cancelled() {
            return self
                .finish(run, ProbePhase::Cancelled, outcome.detail("cancelled"))
                .await;
        }
        if let ProbeMode::ApplyPlan(receipt) = &request.mode {
            // No receipt replacement to undo. A restart reads the settings
            // file on whichever side of its atomic rename survived.
            if let Err(error) = self.advance(run, ProbePhase::Applying) {
                return self
                    .finish(run, ProbePhase::Failed, outcome.record(error))
                    .await;
            }
            return match self.host.launch_production().await {
                Ok(()) => {
                    outcome.receipt = Some((**receipt).clone());
                    self.record_end(
                        run,
                        ProbePhase::Applied,
                        outcome.detail("applied the verified Mac capacity plan"),
                    )
                }
                Err(error) => {
                    let phase = if cancel.is_cancelled() {
                        ProbePhase::Cancelled
                    } else {
                        ProbePhase::Failed
                    };
                    self.finish(run, phase, outcome.detail(error)).await
                }
            };
        }
        if let ProbeMode::Install(receipt) = &request.mode {
            let receipt = (**receipt).clone();
            run.candidate = Some(receipt.clone());
            return self
                .apply(run, request, receipt, replaced_facts, measurement, outcome)
                .await;
        }

        // Measuring.
        if let Err(error) = self.advance(run, ProbePhase::Measuring) {
            return self
                .finish(run, ProbePhase::Failed, outcome.record(error))
                .await;
        }
        let started = Instant::now();
        let (measured, recheck) = {
            let mut recorder = Recorder {
                state_dir: &self.state_dir,
                run: &mut *run,
                target: &request.target,
                recheck: Default::default(),
                progress: &self.progress,
            };
            let mut context = MeasureContext {
                run_id: &request.run_id,
                trigger: request.trigger,
                profile,
                full_context: request.mode == ProbeMode::FullContext,
                kv_cache: if request.mode == ProbeMode::FullContext {
                    request.target.full_context_cache()
                } else {
                    crate::capacity::elastic::KvCache::F16
                },
                cancel: cancel.clone(),
                reusable: if overlap { None } else { reusable },
                recorder: &mut recorder,
            };
            let measured = measurement.measure(&mut context).await;
            (measured, recorder.recheck.into_inner())
        };
        if measurement.shutdown_pending() {
            // Keep Measuring and the engine identity durable. Production
            // must not restart or accept results until recovery confirms exit.
            let detail = if run.backend == "omlx" {
                "Quip could not confirm that the oMLX probe stopped. No new limits were saved. Retry quip engine stop."
            } else {
                "Quip could not confirm that the probe stopped. No new limits were saved. Check the GPU driver and retry quip engine stop."
            };
            run.detail = Some(detail.into());
            run.updated_at_ms = run.updated_at_ms.max(crate::now_ms());
            if let Err(error) = write_probe_run(&self.state_dir, run) {
                eprintln!("quip: could not record the pending probe shutdown: {error}");
            }
            return outcome.into_outcome(ProbePhase::Failed, run.detail.clone());
        }
        run.engine = None;
        let result = match measured {
            Measured::Result(result) if !overlap => result,
            Measured::Overlap(diagnostic) if overlap => {
                if cancel.is_cancelled() {
                    return self
                        .finish(run, ProbePhase::Cancelled, outcome.detail("cancelled"))
                        .await;
                }
                // Return before deciding, including writing reports, candidates
                // and plan history. Restoration still owns the production lease.
                outcome.overlap = true;
                return self
                    .finish(
                        run,
                        ProbePhase::Proposed,
                        outcome.detail(diagnostic.summary()),
                    )
                    .await;
            }
            Measured::Result(_) | Measured::Overlap(_) => {
                return self
                    .finish(
                        run,
                        ProbePhase::Failed,
                        outcome.detail("The measurement did not match the requested probe."),
                    )
                    .await;
            }
            Measured::Cancelled => {
                return self
                    .finish(run, ProbePhase::Cancelled, outcome.detail("cancelled"))
                    .await;
            }
            Measured::Deferred { reason, detail } => {
                outcome.deferred = Some(reason);
                return self
                    .finish(run, ProbePhase::Deferred, outcome.detail(detail))
                    .await;
            }
            Measured::Failed(detail) => {
                return self
                    .finish(run, ProbePhase::Failed, outcome.detail(detail))
                    .await;
            }
        };
        if cancel.is_cancelled() {
            return self
                .finish(run, ProbePhase::Cancelled, outcome.detail("cancelled"))
                .await;
        }

        // Deciding.
        if let Err(error) = self.advance(run, ProbePhase::Deciding) {
            return self
                .finish(run, ProbePhase::Failed, outcome.record(error))
                .await;
        }
        let trial = request.mode == ProbeMode::FullContext;
        let mut target = request.target.clone();
        if trial {
            target.profile = target.full_context_profile();
        }
        let mut decision = decide(
            &target,
            &request.host_facts,
            &result,
            &request.run_id,
            crate::now_ms(),
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        let written = if trial {
            if !decision.report.full_context_passed() {
                return self
                    .finish(
                        run,
                        ProbePhase::Failed,
                        outcome.detail("No complete 1M validation was recorded."),
                    )
                    .await;
            }
            // The report itself enables the 1M profile. Honor cancellation
            // before publishing it, leaving any earlier result in place.
            tokio::task::yield_now().await;
            if cancel.is_cancelled() {
                return self
                    .finish(run, ProbePhase::Cancelled, outcome.detail("cancelled"))
                    .await;
            }
            crate::capacity::records::write_full_context_report(&self.state_dir, &decision.report)
        } else {
            if let Some(rows) = measurement.row_observations(&decision.report, &decision.receipt) {
                decision.report.attach_rows(rows);
            }
            outcome.proposal = decision.proposal.clone();
            write_report(&self.state_dir, &decision.report)
        };
        match written {
            Ok(path) => outcome.report = Some(path),
            Err(error) => {
                return self
                    .finish(
                        run,
                        ProbePhase::Failed,
                        outcome.detail(format!("could not write the probe report: {error}")),
                    )
                    .await;
            }
        }
        if trial {
            return self
                .finish(
                    run,
                    ProbePhase::Proposed,
                    outcome.detail("The 1M recall trial passed. The applied context is unchanged."),
                )
                .await;
        }
        // A cancel that arrived while deciding is seen before applying.
        tokio::task::yield_now().await;
        if cancel.is_cancelled() {
            return self
                .finish(run, ProbePhase::Cancelled, outcome.detail("cancelled"))
                .await;
        }
        // A validated alternative, such as PLE SSD offload, stays a
        // candidate a settings change applies without measuring again, and
        // so does the run's own profile: there is one receipt per backend
        // and model, so applying the alternative replaces it, and switching
        // back applies this one. One that cannot be written is only
        // measured again.
        if !decision.alternatives.is_empty() {
            for receipt in decision.alternatives.iter().chain([&decision.receipt]) {
                let id = alternative_candidate_id(&request.run_id, receipt.profile.ple_ssd_offload);
                let _ = write_candidate(
                    &self.state_dir,
                    &CapacityCandidate::new(id, receipt.clone(), crate::now_ms()),
                );
            }
        }
        let receipt = decision.receipt;
        run.candidate = Some(receipt.clone());
        if request.mode == ProbeMode::DryRun {
            let candidate =
                CapacityCandidate::new(&request.run_id, receipt.clone(), crate::now_ms());
            match write_candidate(&self.state_dir, &candidate) {
                Ok(path) => outcome.candidate = Some(path),
                Err(error) => {
                    return self
                        .finish(
                            run,
                            ProbePhase::Failed,
                            outcome
                                .detail(format!("could not write the candidate receipt: {error}")),
                        )
                        .await;
                }
            }
            outcome.receipt = Some(receipt);
            let detail = format!("measured {}; not applied (dry run)", receipt_summary(run));
            return self
                .finish(run, ProbePhase::Proposed, outcome.detail(detail))
                .await;
        }

        if let Err(reason) = self.host.check_plan() {
            return self
                .finish(run, ProbePhase::Failed, outcome.detail(reason))
                .await;
        }
        let applied = self
            .apply(run, request, receipt, replaced_facts, measurement, outcome)
            .await;
        if applied.phase == ProbePhase::Applied
            && let (Some(mut miss), Some(current)) = (recheck, applied.receipt.as_ref())
            && let Some(earlier) = verified_pass(
                &target,
                current.profile.instances,
                current,
                &decision.report,
                crate::now_ms(),
            )
            && earlier.iter().all(|s| {
                s.kind != crate::capacity::ProbeStepKind::Validate
                    || s.outcome == crate::capacity::ProbeStepOutcome::Passed
            })
        {
            // A fresh pass can raise the lower bound. Never refresh the
            // age of an earlier failure or carry it past a conflicting pass.
            miss.passed = current.context_tokens;
            if miss.matches(current, target.model_limit.unwrap_or(0), crate::now_ms()) {
                miss.remember(&self.state_dir, current);
            }
        }
        applied
    }

    /// Apply `receipt` with production stopped: the previous receipt is in
    /// the run record before the new one replaces it, and a failed launch
    /// puts it back. Once production launches with it, it is recorded as
    /// the latest earlier measurement, and so is the receipt it replaced,
    /// measured on a host with `replaced_facts`, so a later change of GPUs
    /// can restore either.
    async fn apply(
        &mut self,
        run: &mut ProbeRun,
        request: &ProbeRequest,
        receipt: CapacityReceipt,
        replaced_facts: Option<&[HostFact]>,
        measurement: &mut impl Measurement,
        mut outcome: Ended,
    ) -> ProbeOutcome {
        let cancel = &request.cancel;
        // The drain and measurement may have taken minutes. Do not
        // publish over a newer receipt or journal a rollback against it.
        let mut attempted = false;
        let publish = (|| {
            let guard = ReceiptGuard::acquire(&self.state_dir)?;
            if current_receipt(&self.state_dir, &receipt.profile) != run.previous_receipt {
                return Err(io::Error::other(
                    "the saved measurement changed during the probe",
                ));
            }
            // The Mac rows check chooses its slot from the active receipt.
            // Hold the same lock through both writes so the slot needed for
            // rollback cannot change underneath it. Installing a candidate
            // has no new measurements to publish.
            if request.mode == ProbeMode::Apply {
                measurement.save_rows(&self.state_dir, &receipt)?;
            }
            self.advance(run, ProbePhase::Applying)?;
            attempted = true;
            guard.write_receipt(&receipt)
        })();
        if let Err(error) = publish {
            let why = format!("could not write the receipt: {error}");
            if attempted {
                // An error syncing the directory can follow a successful
                // rename. Check ownership before restoring production.
                return self
                    .rollback(run, &receipt, ProbePhase::Failed, outcome, why)
                    .await;
            }
            return self
                .finish(run, ProbePhase::Failed, outcome.detail(why))
                .await;
        }
        tokio::task::yield_now().await;
        if cancel.is_cancelled() {
            return self
                .rollback(
                    run,
                    &receipt,
                    ProbePhase::Cancelled,
                    outcome,
                    "cancelled".into(),
                )
                .await;
        }
        match self.host.launch_measured(&receipt).await {
            Ok(()) => {
                self.record_validations(request, &receipt, run, replaced_facts);
                outcome.receipt = Some(receipt);
                let detail = match &request.mode {
                    ProbeMode::Install(_) => {
                        format!("applied the candidate {}", receipt_summary(run))
                    }
                    _ => format!("applied {}", receipt_summary(run)),
                };
                self.record_end(run, ProbePhase::Applied, outcome.detail(detail))
            }
            Err(error) => {
                let error = record_text(&error, MAX_DETAIL_BYTES);
                let why = format!("could not apply {}. {error}", receipt_summary(run));
                self.rollback(run, &receipt, ProbePhase::Failed, outcome, why)
                    .await
            }
        }
    }

    /// Record the applied `receipt` and the run's previous receipt, measured
    /// on a host with `replaced_facts`, as earlier measurements. A record
    /// that fails is only logged: the receipt applies either way.
    fn record_validations(
        &self,
        request: &ProbeRequest,
        receipt: &CapacityReceipt,
        run: &ProbeRun,
        replaced_facts: Option<&[HostFact]>,
    ) {
        if let (Some(previous), Some(facts)) = (run.previous_receipt.as_ref(), replaced_facts)
            && let Err(error) = record_validation(
                &self.state_dir,
                &request.host_facts,
                previous,
                facts,
                None,
                false,
            )
        {
            eprintln!("quip: could not record the replaced capacity measurement: {error}");
        }
        let used = request.target.gpus.known().map(|set| set.used.as_slice());
        if let Err(error) = record_validation(
            &self.state_dir,
            &request.host_facts,
            receipt,
            &request.host_facts,
            used,
            true,
        ) {
            eprintln!("quip: could not record the capacity measurement: {error}");
        }
    }

    /// A transient writer must not turn a rejected candidate into the
    /// next production launch. Leave Applying recoverable on a hard error.
    async fn rollback(
        &mut self,
        run: &mut ProbeRun,
        receipt: &CapacityReceipt,
        phase: ProbePhase,
        mut outcome: Ended,
        why: String,
    ) -> ProbeOutcome {
        let restored = super::recovery::wait_for_writer(|| {
            rollback_probe_receipt(&self.state_dir, receipt, run.previous_receipt.as_ref())
        })
        .await;
        let detail = match restored {
            Ok(true) => format!("{why}; the previous limits are restored"),
            Ok(false) => format!(
                "{why}. The saved measurement changed during the probe and was left untouched."
            ),
            Err(error) => {
                let error = record_text(&error.to_string(), MAX_DETAIL_BYTES);
                let detail = append(
                    &why,
                    &format!(
                        "; could not restore the previous limits: {error}. Production remains stopped. Restart the daemon to retry."
                    ),
                );
                return outcome.into_outcome(ProbePhase::Failed, Some(detail));
            }
        };
        self.finish(run, phase, outcome.detail(detail)).await
    }

    /// End a run in `phase`. When production may have stopped, the run
    /// passes through `Restoring`, which relaunches it with the receipt in
    /// place.
    async fn finish(
        &mut self,
        run: &mut ProbeRun,
        phase: ProbePhase,
        mut outcome: Ended,
    ) -> ProbeOutcome {
        if run.phase.production_stopped() {
            // A record that cannot be written still ends the run: daemon
            // start recovers whatever phase the file last holds.
            let _ = self.advance(run, ProbePhase::Restoring);
            // Every exit from measurement awaits this cleanup. Keep the
            // router launch state out of each of those futures.
            if let Err(error) = Box::pin(self.host.restore_production()).await {
                let error = record_text(&error, MAX_DETAIL_BYTES);
                let detail = outcome.text.take().unwrap_or_default();
                outcome.text = Some(append(
                    &detail,
                    &format!(
                        "; production did not relaunch: {error}. Run `quip engine start` to retry"
                    ),
                ));
                if phase == ProbePhase::Proposed {
                    return self.record_end(run, ProbePhase::Failed, outcome);
                }
            }
        }
        if outcome.overlap && phase == ProbePhase::Proposed {
            return self.record_overlap(run, outcome);
        }
        self.record_end(run, phase, outcome)
    }

    /// The detail is the only copy of both rounds. Keep progress at
    /// Restoring until the complete record has been saved.
    fn record_overlap(&mut self, run: &mut ProbeRun, mut outcome: Ended) -> ProbeOutcome {
        debug_assert_eq!(run.phase, ProbePhase::Restoring);
        let complete = ProbeRun {
            phase: ProbePhase::Proposed,
            updated_at_ms: run.updated_at_ms.max(crate::now_ms()),
            detail: outcome.text.take(),
            ..run.clone()
        };
        let save = |controller: &mut Self| {
            #[cfg(test)]
            if controller.overlap_save_failures > 0 {
                controller.overlap_save_failures -= 1;
                return Err(io::Error::other("simulated result write failure"));
            }
            write_probe_run(&controller.state_dir, &complete)
        };
        if let Err(error) = save(self).or_else(|_| save(self)) {
            let detail = format!("Could not save the overlap diagnostic result. {error}");
            return self.record_end(run, ProbePhase::Failed, outcome.detail(detail));
        }
        self.progress
            .send_modify(|progress| progress.phase = Some(complete.phase));
        outcome.into_outcome(complete.phase, complete.detail)
    }

    /// Record that the run ended in `phase`. A detail the record refuses is
    /// left out rather than leaving the run unfinished, which would refuse
    /// every later run until the daemon restarts.
    fn record_end(&self, run: &mut ProbeRun, phase: ProbePhase, outcome: Ended) -> ProbeOutcome {
        let mut text = outcome
            .text
            .as_deref()
            .map(|text| record_text(text, MAX_RUN_DETAIL_BYTES));
        run.detail = text.clone();
        if self.advance(run, phase).is_err() {
            run.detail = None;
            if let Err(error) = write_probe_run(&self.state_dir, run) {
                let detail = text.take().unwrap_or_default();
                let error = record_text(&error.to_string(), MAX_DETAIL_BYTES);
                text = Some(append(
                    &detail,
                    &format!("; the end of the run could not be recorded: {error}"),
                ));
            }
        }
        outcome.into_outcome(phase, text)
    }
}

/// The parts of an outcome a run gathers before it ends.
struct Ended {
    run_id: String,
    overlap: bool,
    text: Option<String>,
    deferred: Option<DeferReason>,
    receipt: Option<CapacityReceipt>,
    report: Option<PathBuf>,
    candidate: Option<PathBuf>,
    proposal: Option<String>,
}

impl Ended {
    fn new(run_id: &str) -> Self {
        Self {
            run_id: run_id.into(),
            overlap: false,
            text: None,
            deferred: None,
            receipt: None,
            report: None,
            candidate: None,
            proposal: None,
        }
    }

    /// The outcome with `text`, cleaned and cut to what a run's record
    /// holds.
    fn detail(&mut self, text: impl Into<String>) -> Self {
        Self {
            run_id: std::mem::take(&mut self.run_id),
            overlap: self.overlap,
            text: Some(record_text(&text.into(), MAX_RUN_DETAIL_BYTES)),
            deferred: self.deferred.take(),
            receipt: self.receipt.take(),
            report: self.report.take(),
            candidate: self.candidate.take(),
            proposal: self.proposal.take(),
        }
    }

    fn record(&mut self, error: io::Error) -> Self {
        self.detail(format!("could not record the probe run: {error}"))
    }

    fn into_outcome(self, phase: ProbePhase, detail: Option<String>) -> ProbeOutcome {
        ProbeOutcome {
            run_id: self.run_id,
            phase,
            detail,
            deferred: self.deferred,
            receipt: self.receipt,
            report: self.report,
            candidate: self.candidate,
            proposal: self.proposal,
        }
    }
}

/// `detail` followed by `suffix`, with `detail` cut so that the suffix,
/// which says what to do next, stays in the record.
pub(crate) fn append(detail: &str, suffix: &str) -> String {
    let mut text = record_text(detail, MAX_RUN_DETAIL_BYTES.saturating_sub(suffix.len()));
    text.push_str(suffix);
    record_text(&text, MAX_RUN_DETAIL_BYTES)
}

fn receipt_summary(run: &ProbeRun) -> String {
    match &run.candidate {
        Some(receipt) => format!(
            "{} tokens with {} instance{}",
            crate::capacity::grouped(receipt.context_tokens),
            receipt.profile.instances,
            if receipt.profile.instances == 1 {
                ""
            } else {
                "s"
            }
        ),
        None => "nothing".into(),
    }
}

/// The plan has no live memory sample yet. It can show the longer
/// deadline as a possibility, but the run must check its actual budget.
pub(in crate::capacity) fn mac_search_hint(
    state: &Path,
    target: &CapacityTarget,
    instances: u32,
    budget: Option<u64>,
    report: &crate::capacity::CapacityProbeReport,
    previous: Option<&CapacityReceipt>,
) -> Option<(Option<u64>, ReserveMiss)> {
    let now = crate::now_ms();
    // A partial search may have recorded only passes. A carried miss
    // stays tied to the applied receipt and its original deadline.
    let carried = previous.and_then(|receipt| {
        let miss = ReserveMiss::load(state, receipt)?;
        // The most recent recheck may have had more memory than the
        // failed attempt. Older records lack that original budget.
        let original = miss.budget_bytes?;
        if original == 0 || budget.is_some_and(|b| b > original) {
            return None;
        }
        verified_pass(target, instances, receipt, report, now)?;
        miss.matches(receipt, target.model_limit?, now)
            .then_some(miss)
    });
    let (passed, failed) =
        mac_search_bounds(target, instances, budget, report, now, carried.as_ref())?;
    let miss = carried
        .filter(|m| m.failed == failed)
        .unwrap_or_else(|| ReserveMiss::observed(report, failed));
    Some((passed, miss))
}

/// The active receipt can be a calibration or absent altogether. A prior
/// failure can still save a long doomed prefill. This is scheduling input
/// only. An interrupted search cannot publish any old pass as a new one.
pub(super) fn mac_search_bounds(
    target: &CapacityTarget,
    instances: u32,
    budget: Option<u64>,
    report: &crate::capacity::CapacityProbeReport,
    now: quip_types::TimestampMs,
    carried: Option<&ReserveMiss>,
) -> Option<(Option<u64>, u64)> {
    use crate::capacity::{
        CapacityProfile, ProbeStepKind, ProbeStepOutcome, RESUME_LIFETIME_MS, plan::GRANULARITY,
    };
    let profile = CapacityProfile {
        instances,
        ..target.profile.clone()
    };
    if profile.backend != "omlx" || report.profile != profile
        || !target.instances.accepts(instances) || !report.facts_match_profile()
        || report.probe_version != super::search::PROBE_VERSION
        || now.checked_sub(report.measured_at_ms)? >= RESUME_LIFETIME_MS
        || report.decision.instances != instances || report.decision.parallel != 1
        || report.decision.ple_ssd_offload != profile.ple_ssd_offload
        || report.steps.iter().any(|s| s.full_context.is_some())
        // Earlier reports do not label each validation with its backing.
        || report.alternatives.iter().any(|a| a.ple_ssd_offload.is_some() && (a.measured || a.resident_bytes.is_some()))
    {
        return None;
    }
    let old_budget = crate::capacity::recheck::recorded_budget(report)?;
    if old_budget == 0 || budget.is_some_and(|b| b == 0 || b > old_budget) {
        return None;
    }
    let aligned = |n: u64| {
        n.is_multiple_of(GRANULARITY)
            && n > 0
            && n <= target.model_limit.unwrap_or(target.configured)
    };
    let validations = || {
        report
            .steps
            .iter()
            .filter(|s| s.kind == ProbeStepKind::Validate)
    };
    let passed = validations()
        .filter(|s| s.outcome == ProbeStepOutcome::Passed)
        .filter_map(|s| {
            let context = s.context_tokens?;
            let prompt = context.checked_sub(super::search::VALIDATION_MARGIN_TOKENS)?;
            let range = prompt.saturating_sub(super::SIZING_WINDOW_TOKENS)..=prompt;
            range.contains(&s.prompt_tokens?).then_some(context)
        })
        .filter(|&n| aligned(n) && n == report.decision.context_tokens)
        .max();
    let failed = validations()
        .filter(|s| {
            // An explicit backend guard stop is evidence even when the
            // guard omitted its limit. A disconnect alone is ambiguous.
            s.outcome == ProbeStepOutcome::GuardRejected
                || s.outcome == ProbeStepOutcome::ReserveShort
                    && crate::capacity::recheck::breached_limit(report, s)
        })
        .filter_map(|s| s.context_tokens)
        .chain(carried.map(|m| m.failed))
        .filter(|&n| aligned(n) && n > report.decision.context_tokens)
        .min()?;
    (failed > report.decision.context_tokens.saturating_add(GRANULARITY))
        .then_some((passed, failed))
}

/// Look for a larger request that hit the reserve before the measured
/// ceiling passed. The receipt alone may be stale or a calibration fallback,
/// and the ordinary report can be replaced by a later dry run.
pub(super) fn mac_recheck(
    state: &Path,
    target: &CapacityTarget,
    instances: u32,
    receipt: &CapacityReceipt,
    report: &crate::capacity::CapacityProbeReport,
    now: quip_types::TimestampMs,
) -> Option<ReserveMiss> {
    use crate::capacity::ProbeStepKind;
    let earlier = verified_pass(target, instances, receipt, report, now)?;
    let mut validations = earlier
        .iter()
        .filter(|s| s.kind == ProbeStepKind::Validate)
        .peekable();
    let miss = if validations.peek().is_some() {
        let failed = validations
            .filter(|s| crate::capacity::recheck::breached_limit(report, s))
            .filter_map(|s| s.context_tokens)
            .filter(|n| *n > receipt.context_tokens)
            .min()?;
        ReserveMiss::observed(report, failed)
    } else {
        ReserveMiss::load(state, receipt)?
    };
    (!miss.explicit_only && miss.matches(receipt, target.model_limit?, now)).then_some(miss)
}

fn verified_pass<'a>(
    target: &CapacityTarget,
    instances: u32,
    receipt: &CapacityReceipt,
    report: &'a crate::capacity::CapacityProbeReport,
    now: quip_types::TimestampMs,
) -> Option<&'a [crate::capacity::ProbeStep]> {
    use super::{
        SIZING_WINDOW_TOKENS,
        search::{PROBE_VERSION, VALIDATION_MARGIN_TOKENS},
    };
    use crate::capacity::{CapacityProfile, ProbeStepKind, ProbeStepOutcome, RESUME_LIFETIME_MS};

    let context = receipt.context_tokens;
    let profile = CapacityProfile {
        instances,
        ..target.profile.clone()
    };
    let decision = &report.decision;
    if profile.backend != "omlx"
        || !target.instances.accepts(instances)
        || (!target.automatic && target.configured > context)
        || receipt.profile != profile
        || report.profile != profile
        || !report.facts_match_profile()
        || report.probe_version != PROBE_VERSION
        || report.measured_at_ms != receipt.measured_at_ms
        || now.checked_sub(report.measured_at_ms)? >= RESUME_LIFETIME_MS
        || !receipt
            .method
            .ends_with(&format!("; {}; run {}", report.build, report.run_id))
        || decision.context_tokens != context
        || decision.instances != instances
        || decision.parallel != 1
        || decision.ple_ssd_offload != profile.ple_ssd_offload
        || report
            .alternatives
            .iter()
            .any(|alternative| alternative.measured && alternative.ple_ssd_offload.is_some())
    {
        return None;
    }

    let (last, earlier) = report.steps.split_last()?;
    let prompt = context.checked_sub(VALIDATION_MARGIN_TOKENS)?;
    let range = prompt.saturating_sub(SIZING_WINDOW_TOKENS)..=prompt;
    if last.kind != ProbeStepKind::Validate
        || last.outcome != ProbeStepOutcome::Passed
        || last.context_tokens != Some(context)
        || !range.contains(&last.prompt_tokens?)
        || report.steps.iter().any(|step| step.full_context.is_some())
    {
        return None;
    }
    Some(earlier)
}
