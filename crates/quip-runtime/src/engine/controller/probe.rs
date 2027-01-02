//! A capacity probe as the engine's transition (design sections 2.3 and
//! 8.1 to 8.4).
//!
//! The [`ProbeController`] owns the run's phases, `probe-run.json` and the
//! receipt. This module is its daemon side: the drain barrier of each start
//! policy, stopping production without forcing it, relaunching production
//! with whatever receipt is in place, recording the receipt's effect, and
//! recovering a run the previous daemon did not finish.
//!
//! From the drain until production is back the probe holds the routes'
//! transition lock, so a running turn's next model request waits in
//! `route_model`, shown as `WaitingForModel`, instead of failing or being
//! revoked. Production is stopped only once local inference is idle.

mod change;
mod engines;
#[cfg(test)]
mod llama_tests;
#[cfg(test)]
mod orphan_tests;
#[cfg(test)]
pub(super) mod script;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use script::ProbeScript;

use super::{EngineController, EnginePlan, EngineRoutes, IDLE_POLL, Managed, Relaunch};
use crate::{
    RuntimeError, RuntimePaths,
    capacity::{
        CapacityEvent, CapacityEventKind, CapacityLimits, ContextCapacity, ProbeEngine, ProbePhase,
        ProbeRun, append_capacity_event,
        auto_probe::{
            AutoProbeInputs, AutoProbeRecord, AutoProbeSkip, auto_probe_due, write_auto_probe,
        },
        elastic::rows_check::Rows,
        host::{DetectedGpus, GpuFacts, HostFacts},
        probe::{
            DEFAULT_PROBE_WAIT, ProbeCancel, ProbeController, ProbeHost, ProbeMode, ProbeOutcome,
            ProbeProgress, ProbeRequest, ProbeTrigger, ProductionError,
            controller::append,
            decision::{MAX_DETAIL_BYTES, record_text},
            recover as recover_run,
            recovery::{stored_plan, wait_for_writer},
        },
        read_applied, read_candidate, read_probe_run,
    },
    engine::{
        ProbeGenerations, linux_managed::LaunchedGpus, llama::ProbeRouter, omlx::OmlxEngine,
        state_error,
    },
    execution::{GenerationCapacity, protocol},
};
use quip_types::*;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{OwnedMutexGuard, watch};

/// How long a lifecycle stop or `quip engine stop` waits for a cancelled
/// probe to end.
pub(crate) const PROBE_CANCEL_BOUND: Duration = Duration::from_secs(30);
/// The longest wait for running work a request may ask for. New turns
/// wait as long.
const MAX_PROBE_WAIT: Duration = Duration::from_secs(60 * 60);
/// How long an orphan probe engine gets to exit after SIGTERM.
const ORPHAN_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// The probe owns this process from spawn through confirmed exit. A
/// failed stop hands it back to the daemon, outside the normal monitor.
pub(super) struct PendingProbe {
    // Drop the directory owner while an unconfirmed process still holds
    // its claim. Recovery needs this directory after a daemon shutdown.
    probe: ProbeGenerations,
    process: ProbeProcess,
    identity: Option<ProbeEngine>,
    run_id: String,
}

enum ProbeProcess {
    Llama(Box<ProbeRouter>),
    Omlx(Box<OmlxEngine>),
}

impl PendingProbe {
    async fn stop(&mut self) -> bool {
        let error = match &mut self.process {
            ProbeProcess::Llama(router) => router.stop().await.err().map(|e| e.to_string()),
            ProbeProcess::Omlx(engine) => engine.stop(true).await.err().map(|e| e.to_string()),
        };
        if let Some(error) = error {
            eprintln!("quip: could not stop the probe engine: {error}");
            return false;
        }
        true
    }

    /// Release both leases only after confirming exit.
    fn finish(self) {
        drop(self.process);
        if let Err(error) = self.probe.finish() {
            eprintln!("quip: could not remove the probe directory: {error}");
        }
    }

    fn still_stopping(&self) -> ProtocolError {
        protocol(
            ErrorCode::Busy,
            match &self.process {
                ProbeProcess::Llama(_) => {
                    "Quip cannot confirm that the llama.cpp probe stopped. Check the GPU driver and retry `quip engine stop`."
                }
                ProbeProcess::Omlx(_) => {
                    "Quip cannot confirm that the oMLX probe stopped. Retry `quip engine stop` before starting another engine."
                }
            },
        )
    }
}

impl Managed {
    fn retain_probe(&mut self, pending: Box<PendingProbe>) {
        self.pending_probe = Some(pending);
        self.relaunch_pending = None;
        if let Err(error) = self.record_intent(true) {
            eprintln!("quip: could not record inhibition after a failed probe stop: {error}");
        }
    }

    pub(super) fn ensure_probe_stopped(&self) -> Result<(), ProtocolError> {
        if let Some(pending) = &self.pending_probe {
            return Err(pending.still_stopping());
        }
        Ok(())
    }

    /// Only an explicit lifecycle command retries the bounded stop. Keep
    /// the owner even on a recording error so the next retry can finish it.
    pub(super) async fn retry_probe_stop(
        &mut self,
        paths: &RuntimePaths,
        last_probe: &mut Option<CapacityRun>,
    ) -> crate::Result<()> {
        let Some(pending) = self.pending_probe.as_mut() else {
            return Ok(());
        };
        if !pending.stop().await {
            return Err(pending.still_stopping().into());
        }
        let run = record_probe_exit(&paths.state, pending)?;
        if let Some(last) = last_probe
            && last.run_id == run.run_id
        {
            last.detail = run.detail;
            last.updated_at = run.updated_at_ms;
        }
        self.pending_probe
            .take()
            .expect("confirmed probe exit")
            .finish();
        Ok(())
    }
}

/// The retained engine confirmed exit itself. Never send another signal
/// using a recorded PID, or roll back a receipt this run never published.
fn record_probe_exit(state: &Path, pending: &PendingProbe) -> crate::Result<ProbeRun> {
    let mut run = read_probe_run(state)
        .map_err(state_error)?
        .filter(|run| run.run_id == pending.run_id)
        .ok_or_else(|| state_error("the stopped probe's recovery record is missing or changed"))?;
    // A failed directory sync after rename may have left the final record.
    if run.phase == ProbePhase::Failed && run.engine.is_none() {
        return Ok(run);
    }
    if run.phase != ProbePhase::Measuring
        || (run.engine.is_some() && run.engine != pending.identity)
    {
        return Err(state_error("the stopped probe's recovery record changed"));
    }
    run.phase = ProbePhase::Failed;
    run.engine = None;
    run.detail = Some(
        "The probe failed during shutdown. It has now stopped. No new limits were saved.".into(),
    );
    run.updated_at_ms = run.updated_at_ms.max(crate::now_ms());
    crate::capacity::write_probe_run(state, &run).map_err(state_error)?;
    Ok(run)
}

/// Why a probe is stopped before it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeStop {
    /// `quip probe --cancel`: production comes back with its limits.
    Cancel,
    /// A lifecycle stop or restart: production stays stopped unless the
    /// daemon stays after all.
    Daemon,
    /// `quip engine stop`: a production engine the probe stopped stays
    /// stopped and is inhibited when the probe ends, and the held stop
    /// runs after it.
    Inhibit,
}

#[derive(Default)]
struct Flags {
    skip_relaunch: AtomicBool,
    inhibit: AtomicBool,
}

/// What the server keeps of a probe while it runs as the engine's
/// transition: its progress, its cancel and the engine as it was.
pub(crate) struct ProbeHandle {
    run_id: String,
    started_at: TimestampMs,
    cancel: ProbeCancel,
    progress: watch::Receiver<ProbeProgress>,
    flags: Arc<Flags>,
    /// The engine status when the probe started.
    engine: EngineStatus,
    probe_model: String,
    before: Option<CapacitySummary>,
    auto_probe: AutoProbe,
    /// The daemon started the run by itself.
    automatic: bool,
}

impl ProbeHandle {
    #[cfg(test)]
    pub(crate) fn for_test(
        request: &ProbeRequest,
        progress: watch::Receiver<ProbeProgress>,
    ) -> Self {
        Self {
            run_id: request.run_id.clone(),
            started_at: crate::now_ms(),
            cancel: request.cancel.clone(),
            progress,
            flags: Arc::default(),
            engine: serde_json::from_value(serde_json::json!({
                "backend": "omlx", "inhibited": false, "affected_runs": []
            }))
            .unwrap(),
            probe_model: request.target.profile.model.clone(),
            before: None,
            auto_probe: AutoProbe::Off,
            automatic: false,
        }
    }

    /// The server checks this on the same handle that receives cancellation.
    pub fn matches_run(&self, model: &str, run_id: &str) -> bool {
        self.probe_model == model && self.observed_run(run_id)
    }

    pub fn observed_run(&self, run_id: &str) -> bool {
        self.run_id == run_id
    }

    /// Cancel the probe for `stop`. The run ends through `Restoring` and
    /// reopens dispatch.
    pub fn stop(&self, stop: ProbeStop) {
        match stop {
            ProbeStop::Cancel => {}
            ProbeStop::Daemon => self.flags.skip_relaunch.store(true, Ordering::Release),
            ProbeStop::Inhibit => self.flags.inhibit.store(true, Ordering::Release),
        }
        self.cancel.cancel();
    }

    /// The run as it is now.
    pub fn run(&self) -> CapacityRun {
        let progress = self.progress.borrow().clone();
        let now = std::time::Instant::now();
        let eta_seconds = progress.remaining_seconds(now);
        let probe_eta = progress.probe_eta(now);
        let prefill = progress.prompt_status(now);
        let step = progress.step;
        CapacityRun {
            run_id: self.run_id.clone(),
            phase: progress.phase.map_or(CapacityPhase::Requested, wire_phase),
            started_at: self.started_at,
            updated_at: crate::now_ms(),
            detail: None,
            deferred: None,
            progress: (step.steps > 0 || !step.detail.is_empty()).then_some(CapacityProgress {
                step: step.step,
                steps: step.steps,
                detail: step.detail,
                eta_seconds,
                probe_eta,
                prefill,
                notice: step.notice,
            }),
            before: self.before.clone(),
            after: None,
            proposal: None,
            applies_at_next_start: false,
            automatic: self.automatic,
        }
    }

    /// `quip engine status` during the probe: the engine as it was, without
    /// a process once the probe has stopped it, and the probe.
    pub fn engine_status(&self, routes: Option<&EngineRoutes>) -> EngineStatus {
        let mut status = self.engine.clone();
        // The probe holds a snapshot from before the drain. Never present
        // those assignments or reservations as live, even while waiting.
        status.assignments.clear();
        status.pool = None;
        // The cached wait describes a worker before the probe started.
        status.gpu_wait = None;
        let stopped = self
            .progress
            .borrow()
            .phase
            .is_some_and(|phase| phase.production_stopped() || phase == ProbePhase::Restoring);
        if stopped {
            status.process_id = None;
            status.activity = None;
            status.gpus.clear();
            for budget in &mut status.gpu_budgets {
                budget.launched_percent = None;
            }
        }
        // Keep new arrivals visible during the probe. Once production
        // stops, only the live queue can describe their placement.
        if let Some(routes) = routes {
            if stopped {
                status.assignments = routes.windows.queued().1;
            } else {
                let fresh = routes.request_snapshot();
                status.assignments = fresh.assignments;
                if let Some(activity) = &mut status.activity {
                    (activity.active_requests, activity.queued_requests) = fresh.counts;
                }
            }
        }
        status.affected_runs = Vec::new();
        status.probe = Some(Box::new(self.run()));
        status
    }

    /// The capacity status while the probe runs.
    pub fn capacity_status(&self) -> CapacityStatus {
        CapacityStatus {
            backend: self.engine.backend,
            probe_model: Some(self.probe_model.clone()),
            current: self.before.clone(),
            run: Some(self.run()),
            work: None,
            other_health: Default::default(),
            health: None,
            auto_probe: self.auto_probe,
        }
    }

    /// Why an engine command other than status waits.
    pub fn busy(&self) -> ProtocolError {
        protocol(
            ErrorCode::Busy,
            format!(
                "a capacity probe (run {}) is running; wait for it to finish or cancel it",
                self.run_id
            ),
        )
    }
}

/// Why a new turn or summary is refused while a probe whose progress is
/// `progress` holds dispatch. It starts with [`PROBE_HOLD_PREFIX`] and asks
/// for the same command again, as clients do until the probe ends.
pub(crate) fn hold_message(progress: Option<&ProbeProgress>) -> String {
    let doing = match progress.and_then(|progress| progress.phase) {
        None | Some(ProbePhase::Requested | ProbePhase::Pending) => {
            "is waiting for running work to finish".to_owned()
        }
        Some(ProbePhase::Stopping) => "is stopping the engine".to_owned(),
        Some(ProbePhase::Measuring | ProbePhase::Deciding) => {
            let mut text = "is measuring the engine".to_owned();
            if let Some(progress) = progress
                && let Some(remaining) = progress.remaining_seconds(std::time::Instant::now())
            {
                let scope = if progress.prefill.is_some() {
                    "to read this prompt"
                } else {
                    "in this step"
                };
                let time = match remaining.div_ceil(60) {
                    0 | 1 => "a minute".to_owned(),
                    minutes => format!("{minutes} minutes"),
                };
                text.push_str(&format!(" (about {time} left {scope})"));
            }
            text
        }
        Some(ProbePhase::Applying | ProbePhase::Restoring) => {
            "is starting the engine again".to_owned()
        }
        Some(_) => "is ending".to_owned(),
    };
    format!("{PROBE_HOLD_PREFIX}{doing}; retry the same command ID")
}

/// How a probe transition ended. The run is boxed because it carries two
/// capacity summaries.
pub(crate) struct ProbeEnd {
    pub run: Box<CapacityRun>,
}

/// A probe transition, which owns the engine controller until it ends.
pub(crate) type ProbeTransition =
    std::pin::Pin<Box<dyn Future<Output = (EngineController, ProbeEnd)> + Send>>;

/// The summary chats see of `capacity`, whose every instance holds the
/// model as `memory` says.
pub(crate) fn summary(capacity: &ContextCapacity, memory: MemoryMode) -> CapacitySummary {
    CapacitySummary {
        context_tokens: capacity.limit,
        instances: capacity.instances,
        automatic: capacity.automatic,
        measured_at: capacity.measured.map(|measured| measured.at_ms),
        reason: capacity.reason(),
        memory: vec![memory; capacity.instances.max(1) as usize],
        gpus: capacity.gpu_labels.clone(),
    }
}

pub(crate) fn wire_phase(phase: ProbePhase) -> CapacityPhase {
    match phase {
        ProbePhase::Requested => CapacityPhase::Requested,
        ProbePhase::Pending => CapacityPhase::Pending,
        ProbePhase::Stopping => CapacityPhase::Stopping,
        ProbePhase::Measuring => CapacityPhase::Measuring,
        ProbePhase::Deciding => CapacityPhase::Deciding,
        ProbePhase::Applying => CapacityPhase::Applying,
        ProbePhase::Restoring => CapacityPhase::Restoring,
        ProbePhase::Applied => CapacityPhase::Applied,
        ProbePhase::Proposed => CapacityPhase::Proposed,
        ProbePhase::Cancelled => CapacityPhase::Cancelled,
        ProbePhase::Deferred => CapacityPhase::Deferred,
        ProbePhase::Failed => CapacityPhase::Failed,
        ProbePhase::Interrupted => CapacityPhase::Interrupted,
    }
}

/// A run the controller reports while no probe runs. A record left in a
/// running phase, because its end could not be written or recovery could
/// not mark it, has ended without saying how, and is reported as
/// interrupted so that no client follows it.
fn ended_run(mut run: CapacityRun) -> CapacityRun {
    if !run.phase.is_finished() {
        run.phase = CapacityPhase::Interrupted;
        run.progress = None;
        run.detail = Some("the probe ended without recording how; none is running".into());
    }
    run
}

/// A recorded run, as a client sees it. It carries no limits from before
/// it, unlike a run this daemon ended, which tells clients such as the TUI
/// banner that an earlier daemon ran it.
fn recorded_run(run: &ProbeRun) -> CapacityRun {
    CapacityRun {
        run_id: run.run_id.clone(),
        phase: wire_phase(run.phase),
        started_at: run.started_at_ms,
        updated_at: run.updated_at_ms,
        detail: run.detail.clone(),
        deferred: None,
        progress: None,
        before: None,
        after: None,
        proposal: None,
        applies_at_next_start: false,
        automatic: false,
    }
}

/// What a probe measures, from one reading of the host.
struct ProbeTarget {
    /// The capacity profile, whose receipt the probe writes.
    target: crate::capacity::CapacityTarget,
    /// The host facts behind the profile's fingerprint.
    facts: HostFacts,
    /// For managed llama.cpp, the GPU inventory sorted for the saved
    /// choice, on every used GPU of which, in CUDA order, every probe
    /// router loads, and which the GPU reader and the probe's sampler
    /// read. `None` when it could not be read, and for oMLX.
    gpus: Option<Arc<DetectedGpus>>,
}

impl EnginePlan {
    /// The capacity profile a probe measures, the host facts behind its
    /// fingerprint and, for managed llama.cpp, the GPUs it loads on, from
    /// one reading of the host.
    async fn probe_target(&self) -> Option<ProbeTarget> {
        match self {
            Self::Omlx(plan) => {
                let (target, facts) = plan.probe_target()?;
                Some(ProbeTarget {
                    target,
                    facts,
                    gpus: None,
                })
            }
            Self::Llama(plan) => {
                let (target, gpus) = plan.probe_target().await?;
                Some(ProbeTarget {
                    target,
                    facts: gpus.host,
                    gpus: gpus.reading,
                })
            }
        }
    }
}

impl EngineController {
    /// The capacity production uses, or will at its next start, and the
    /// latest probe run, which has ended: while a probe runs, the server
    /// answers from its [`ProbeHandle`] instead.
    pub(crate) fn capacity_status(&self, paths: &RuntimePaths) -> CapacityStatus {
        let Some(managed) = &self.managed else {
            return CapacityStatus {
                backend: if self.external {
                    EngineBackend::External
                } else {
                    EngineBackend::None
                },
                probe_model: None,
                current: None,
                run: None,
                work: None,
                other_health: Default::default(),
                health: None,
                auto_probe: Default::default(),
            };
        };
        let recorded = read_probe_run(&paths.state).ok().flatten();
        let run = match (&self.last_probe, recorded) {
            (Some(last), Some(recorded)) if recorded.run_id != last.run_id => {
                Some(recorded_run(&recorded))
            }
            (Some(last), _) => Some(last.clone()),
            (None, recorded) => recorded.as_ref().map(recorded_run),
        }
        .map(|mut run| {
            run.automatic = self
                .automatic
                .as_ref()
                .is_some_and(|automatic| automatic.run_id == run.run_id);
            run
        });
        // An idle alias can be withdrawn without restarting the generation.
        // The plan then measures a different model from the original primary.
        let model = match managed.plan.as_ref() {
            EnginePlan::Omlx(plan) => plan.probe_model(),
            EnginePlan::Llama(plan) => plan.installed().0.id,
        };
        let routes = &managed.routes;
        let capacity = routes.capacity();
        let mut health = routes
            .model_health(&capacity, model)
            .and_then(|monitor| monitor.status());
        let notice = routes
            .current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .filter(|generation| {
                generation.profile != super::Profile::Draining
                    && Arc::ptr_eq(&capacity, &generation.capacity)
            })
            .and_then(|generation| generation.inference.pool_status(model))
            .and_then(quip_types::PoolStatus::notice);
        if let Some(notice) = notice {
            health.get_or_insert_with(Default::default).pool_notice = Some(notice);
        }
        let mut other_health = std::collections::BTreeMap::new();
        for row in routes.removals.listed(&capacity).iter() {
            if row.id != model
                && let Some(health) = routes
                    .model_health(&capacity, &row.id)
                    .and_then(|monitor| monitor.status())
            {
                other_health.insert(row.id.clone(), health);
            }
        }
        CapacityStatus {
            backend: managed.plan.backend(),
            probe_model: Some(model.to_owned()),
            current: Some(summary(capacity.of(model).0, managed.plan.memory_mode())),
            run: run.map(ended_run),
            work: None,
            health,
            other_health,
            auto_probe: managed.plan.capacity_settings().auto_probe,
        }
    }

    /// `[capacity] auto_probe` of the managed engine; without one nothing
    /// is probed or suggested.
    pub(crate) fn auto_probe_mode(&self) -> AutoProbe {
        self.managed.as_ref().map_or(AutoProbe::Off, |managed| {
            managed.plan.capacity_settings().auto_probe
        })
    }

    /// Whether the daemon, idle for the automatic probe's window, starts
    /// one now (design section 6.5). It reads the host, the GPUs a launch
    /// uses and the receipt, so the server asks at most once per window.
    /// While the GPUs of a host that lists several cannot be read, no
    /// receipt can be told apart from another GPU's, so none starts.
    pub(crate) async fn auto_probe_due(&self, paths: &RuntimePaths) -> Result<(), AutoProbeSkip> {
        let Some(managed) = &self.managed else {
            return Err(AutoProbeSkip::NotIdleMode);
        };
        let mode = managed.plan.capacity_settings().auto_probe;
        if mode != AutoProbe::Idle {
            return Err(AutoProbeSkip::NotIdleMode);
        }
        if managed.inhibited || managed.pending_probe.is_some() {
            return Err(AutoProbeSkip::Inhibited);
        }
        let Some(ProbeTarget { target, .. }) = managed.plan.probe_target().await else {
            return Err(AutoProbeSkip::Unsupported);
        };
        if target.gpus == GpuFacts::Unknown {
            return Err(AutoProbeSkip::Unsupported);
        }
        let lookup = target.lookup(&paths.state);
        let last_run = read_probe_run(&paths.state).ok().flatten();
        auto_probe_due(&AutoProbeInputs {
            mode,
            inhibited: managed.inhibited,
            lookup: &lookup,
            last_run: last_run.as_ref(),
            last_automatic: self
                .automatic
                .as_ref()
                .filter(|automatic| {
                    automatic.backend == target.profile.backend
                        && automatic.model == target.profile.model
                })
                .map(|automatic| automatic.started_at_ms),
            now: crate::now_ms(),
        })
    }

    /// Start an automatic probe: the whole profile, only once nothing runs,
    /// so it never delays a turn.
    pub(crate) async fn begin_auto_probe(
        self,
        paths: &RuntimePaths,
    ) -> Result<(ProbeHandle, ProbeTransition), Box<(Self, ProtocolError)>> {
        let request = CapacityProbeRequest {
            start: CapacityStart::Idle,
            trigger: CapacityTrigger::Automatic,
            ..CapacityProbeRequest::default()
        };
        self.begin_run(paths, RunKind::Measure(request), None).await
    }

    /// Keep the run a probe transition ended with.
    pub(crate) fn ended_probe(&mut self, end: &ProbeEnd) {
        self.last_probe = Some(end.run.as_ref().clone());
    }

    /// Start production once more after a probe left it stopped for a
    /// daemon stop that did not happen. The attempt is not repeated: a
    /// launch that fails leaves production stopped until `quip engine
    /// start`, and the last run says so, as it does when a probe's own
    /// relaunch fails.
    pub(crate) async fn relaunch_after_probe(
        &mut self,
        paths: &RuntimePaths,
    ) -> Result<EngineStatus, ProtocolError> {
        let result = self.command(paths, EngineCommand::Start).await;
        if let Err(error) = &result
            && let Some(run) = self.last_probe.as_mut()
        {
            let error = record_text(&error.message, MAX_DETAIL_BYTES);
            run.detail = Some(append(
                run.detail.as_deref().unwrap_or_default(),
                &format!(
                    "; production did not relaunch: {error}. Run `quip engine start` to retry"
                ),
            ));
        }
        result
    }

    /// Start `request` as the engine's transition. The returned future owns
    /// the controller until the run has ended and production is back, or
    /// deliberately left stopped. A request the engine cannot run is
    /// refused with the controller handed back.
    pub(crate) async fn begin_probe(
        self,
        paths: &RuntimePaths,
        request: CapacityProbeRequest,
    ) -> Result<(ProbeHandle, ProbeTransition), Box<(Self, ProtocolError)>> {
        self.begin_run(paths, RunKind::Measure(request), None).await
    }

    /// Apply the candidate receipt of the dry run `request` names as the
    /// engine's transition: a run that drains, stops production, writes the
    /// receipt and relaunches with it, measuring nothing. A candidate that
    /// is missing, expired or for another host or profile is refused.
    pub(crate) async fn begin_apply(
        self,
        paths: &RuntimePaths,
        request: CapacityApplyRequest,
    ) -> Result<(ProbeHandle, ProbeTransition), Box<(Self, ProtocolError)>> {
        self.begin_run(paths, RunKind::Install(request), None).await
    }

    pub(crate) async fn begin_overlap(
        self,
        paths: &RuntimePaths,
        start: CapacityStart,
        wait_seconds: Option<u64>,
    ) -> Result<(ProbeHandle, ProbeTransition), Box<(Self, ProtocolError)>> {
        self.begin_run(paths, RunKind::Overlap(start, wait_seconds), None)
            .await
    }

    pub(crate) async fn begin_model_probe(
        self,
        paths: &RuntimePaths,
        model: String,
        request: CapacityProbeRequest,
    ) -> Result<(ProbeHandle, ProbeTransition), Box<(Self, ProtocolError)>> {
        self.begin_run(
            paths,
            RunKind::Measure(request),
            Some(ProbeCheck::Model(model)),
        )
        .await
    }

    pub(crate) async fn begin_plan_probe(
        self,
        paths: &RuntimePaths,
        stamp: crate::SettingsStamp,
        model: String,
        request: Option<(u8, u64)>,
    ) -> Result<(ProbeHandle, ProbeTransition), Box<(Self, ProtocolError)>> {
        let rows = match request
            .map(|(count, window)| Rows::new(count, window))
            .transpose()
        {
            Ok(rows) => rows,
            Err(reason) => {
                return Err(Box::new((
                    self,
                    protocol(ErrorCode::InvalidRequest, reason),
                )));
            }
        };
        self.begin_run(
            paths,
            RunKind::Measure(CapacityProbeRequest::default()),
            Some(ProbeCheck::Plan(SavedPlan {
                stamp,
                model,
                rows,
                receipt: None,
                change: None,
            })),
        )
        .await
    }

    pub(crate) async fn begin_saved_gpu_probe(
        self,
        paths: &RuntimePaths,
        saved: crate::SettingsStamp,
    ) -> Result<(ProbeHandle, ProbeTransition), Box<(Self, ProtocolError)>> {
        let request = CapacityProbeRequest {
            scope: CapacityScope::ContextOnly,
            ..Default::default()
        };
        self.begin_run(
            paths,
            RunKind::Measure(request),
            Some(ProbeCheck::Gpus(saved)),
        )
        .await
    }

    async fn begin_run(
        mut self,
        paths: &RuntimePaths,
        kind: RunKind,
        check: Option<ProbeCheck>,
    ) -> Result<(ProbeHandle, ProbeTransition), Box<(Self, ProtocolError)>> {
        let trigger = match &kind {
            RunKind::Measure(request) => request.trigger,
            RunKind::Overlap(..) | RunKind::Install(_) | RunKind::Change(..) => {
                CapacityTrigger::Explicit
            }
        };
        let Some(managed) = self.managed.as_mut() else {
            return Err(Box::new((
                self,
                protocol(
                    ErrorCode::InvalidRequest,
                    "no daemon-owned inference engine is configured",
                ),
            )));
        };
        if let Err(error) = managed.release_retired() {
            return Err(Box::new((self, error)));
        }
        if managed.inhibited && trigger != CapacityTrigger::Explicit {
            return Err(Box::new((
                self,
                protocol(
                    ErrorCode::Conflict,
                    "the engine was stopped by `quip engine stop`, so only an explicit probe \
                     runs; run `quip engine start` first",
                ),
            )));
        }
        let Some(ProbeTarget {
            target,
            facts,
            gpus,
        }) = managed.plan.probe_target().await
        else {
            return Err(Box::new((
                self,
                protocol(
                    ErrorCode::InvalidRequest,
                    "this engine has no capacity profile on this host",
                ),
            )));
        };
        // Check after taking the inventory. An editor can save a new choice
        // while the request is queued or the driver is still answering.
        if let Some(ProbeCheck::Model(model)) = &check
            && (model != &target.profile.model
                || !crate::SettingsStore::open(&paths.config)
                    .and_then(|store| store.load())
                    .is_ok_and(|snapshot| {
                        snapshot.settings.execution.managed_model() == Some(model.as_str())
                    }))
        {
            return Err(Box::new((
                self,
                protocol(
                    ErrorCode::Conflict,
                    "The saved default or the probe target could not be confirmed. Reopen /model to review the selection.",
                ),
            )));
        }
        if let Some(ProbeCheck::Gpus(saved)) = &check
            && !matches_saved_gpus(paths, saved, &target.profile.model, gpus.as_deref())
        {
            return Err(Box::new((
                self,
                protocol(
                    ErrorCode::Conflict,
                    "the saved settings or the active model changed, or the GPU selection could not be verified. Reopen /settings to review the selection",
                ),
            )));
        }
        if target.gpus == GpuFacts::Unknown {
            // The receipt would be keyed by the legacy GPU, which may not
            // be the GPU the probe measures.
            return Err(Box::new((
                self,
                protocol(
                    ErrorCode::Conflict,
                    "nvidia-smi could not list this host's GPUs, so the probe cannot tell which \
                     GPU it would measure; try again",
                ),
            )));
        }
        let engine = match managed.status(Vec::new()).await {
            Ok(status) => status,
            Err(_) => EngineStatus {
                backend: managed.plan.backend(),
                inhibited: managed.inhibited,
                process_id: None,
                activity: None,
                affected_runs: Vec::new(),
                gpus: Vec::new(),
                next_gpus: None,
                gpu_switch_error: None,
                gpu_budgets: Vec::new(),
                assignments: Vec::new(),
                pool: None,
                gpu_wait: None,
                probe: None,
            },
        };
        let before = Some(summary(
            managed.routes.capacity().of(&target.profile.model).0,
            managed.plan.memory_mode(),
        ));
        let routes = managed.routes.clone();
        let run_id = CommandId::new().to_string();
        let plan = managed.plan.clone();
        // The inventory and engine status reads can yield while a second
        // editor saves a different plan. Keep the exact rows from this
        // request through measurement, even if the file changes later.
        let saved_plan = match check {
            Some(ProbeCheck::Plan(saved)) => {
                if target.profile.model != saved.model || !saved.matches(&plan) {
                    return Err(Box::new((
                        self,
                        protocol(ErrorCode::Conflict, PLAN_CHANGED),
                    )));
                }
                Some(saved)
            }
            _ => None,
        };
        let launch_gpus = gpus.as_deref().map(LaunchedGpus::selected);
        let previous_gpus = routes.gpus.ordinary();
        let previous_models = managed.process.as_ref().map(|_| routes.served_ids());
        let (measurement, mode, start, wait_seconds) = match kind {
            RunKind::Measure(request) => {
                #[cfg(test)]
                let measurement = match self.probe_script.clone() {
                    Some(script) => Ok(engines::DaemonMeasurement::Scripted(
                        script::ScriptedMeasurement::new(
                            plan,
                            paths,
                            script,
                            request.include_offload,
                        ),
                    )),
                    None => {
                        engines::DaemonMeasurement::new(
                            plan,
                            paths,
                            &run_id,
                            &target,
                            &request,
                            gpus,
                            saved_plan.as_ref(),
                        )
                        .await
                    }
                };
                #[cfg(not(test))]
                let measurement = engines::DaemonMeasurement::new(
                    plan,
                    paths,
                    &run_id,
                    &target,
                    &request,
                    gpus,
                    saved_plan.as_ref(),
                )
                .await;
                let mode = if request.full_context {
                    ProbeMode::FullContext
                } else if request.dry_run {
                    ProbeMode::DryRun
                } else {
                    ProbeMode::Apply
                };
                (measurement, mode, request.start, request.wait_seconds)
            }
            RunKind::Overlap(start, wait_seconds) => (
                engines::DaemonMeasurement::overlap(plan, paths, &run_id, &target, gpus).await,
                ProbeMode::Overlap,
                start,
                wait_seconds,
            ),
            RunKind::Change(start, wait_seconds) => {
                let receipt = saved_plan
                    .as_ref()
                    .and_then(|plan| plan.receipt.clone())
                    .expect("reviewed plan has a measurement");
                (
                    Ok(engines::DaemonMeasurement::Installed),
                    ProbeMode::ApplyPlan(receipt),
                    start,
                    wait_seconds,
                )
            }
            RunKind::Install(request) => match installable(paths, &request.run_id, &target) {
                Ok(receipt) => (
                    Ok(engines::DaemonMeasurement::Installed),
                    ProbeMode::Install(Box::new(receipt)),
                    request.start,
                    request.wait_seconds,
                ),
                Err(error) => return Err(Box::new((self, error))),
            },
        };
        let mut measurement = match measurement {
            Ok(measurement) => measurement,
            Err(error) => {
                return Err(Box::new((self, protocol(ErrorCode::InvalidRequest, error))));
            }
        };
        let wait = wait_seconds
            .map_or(DEFAULT_PROBE_WAIT, Duration::from_secs)
            .min(MAX_PROBE_WAIT);
        let cancel = saved_plan
            .as_ref()
            .and_then(|plan| plan.change.as_ref())
            .map(|change| change.cancel.clone())
            .unwrap_or_default();
        let flags = Arc::new(Flags::default());
        let auto_probe = managed.plan.capacity_settings().auto_probe;
        let automatic = trigger == CapacityTrigger::Automatic;
        if automatic {
            // The record holds the next automatic probe for a day however
            // this one ends, across daemon restarts.
            let record = AutoProbeRecord::new(
                &run_id,
                &target.profile.backend,
                &target.profile.model,
                crate::now_ms(),
            );
            if let Err(error) = write_auto_probe(&paths.state, &record) {
                eprintln!("quip: could not record the automatic capacity probe: {error}");
            }
            self.automatic = Some(record);
        }
        let probe_request = ProbeRequest {
            run_id: run_id.clone(),
            trigger: match trigger {
                CapacityTrigger::Explicit => ProbeTrigger::Explicit,
                CapacityTrigger::Setup => ProbeTrigger::Setup,
                CapacityTrigger::Automatic => ProbeTrigger::Automatic,
            },
            mode,
            wait,
            target,
            host_facts: facts.fingerprint_facts(),
            cancel: cancel.clone(),
        };
        let host = DaemonHost {
            controller: self,
            paths: paths.clone(),
            launch_gpus,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            overlap: measurement.overlap_check(),
            saved_plan,
            previous_gpus,
            previous_models,
            policy: start,
            wait,
            cancel: cancel.clone(),
            flags: flags.clone(),
            guard: None,
            left_stopped: false,
        };
        let mut controller = ProbeController::new(&paths.state, host);
        routes.follow_probe(Some(controller.progress()));
        let handle = ProbeHandle {
            run_id: run_id.clone(),
            started_at: crate::now_ms(),
            cancel,
            progress: controller.progress(),
            flags,
            engine,
            probe_model: probe_request.target.profile.model.clone(),
            before: before.clone(),
            auto_probe,
            automatic,
        };
        let transition = Box::pin(async move {
            let outcome = controller.run(probe_request, &mut measurement).await;
            let mut host = controller.into_host();
            if let Some(pending) = measurement.take_pending() {
                host.managed().retain_probe(pending);
            }
            host.finish(&run_id, outcome, before)
        });
        Ok((handle, transition))
    }
}

fn matches_saved_gpus(
    paths: &RuntimePaths,
    saved: &crate::SettingsStamp,
    model: &str,
    reading: Option<&DetectedGpus>,
) -> bool {
    let Some(reading) = reading else {
        return false;
    };
    let Ok(snapshot) = crate::SettingsStore::open(&paths.config).and_then(|store| store.load())
    else {
        return false;
    };
    snapshot.stamp == *saved
        && snapshot.settings.effective_gpus() == reading.choice
        && matches!(snapshot.settings.execution, crate::ExecutionSettings::ManagedLlamaCpp(managed) if managed.model == model)
}

/// A choice the user confirmed before the daemon acquired the controller.
enum ProbeCheck {
    Model(String),
    Gpus(crate::SettingsStamp),
    Plan(SavedPlan),
}

const PLAN_CHANGED: &str =
    "Quip could not confirm the saved Mac capacity plan. Reopen /settings and review it.";

pub(super) struct SavedPlan {
    stamp: crate::SettingsStamp,
    model: String,
    rows: Option<Rows>,
    // A change reuses a receipt. A new probe fills this after measuring.
    receipt: Option<Box<crate::capacity::CapacityReceipt>>,
    change: Option<Box<change::Change>>,
}

/// Both writers stay excluded through the synchronous route or preview
/// update. Drop these guards before any process waits or restoration.
pub(super) struct PublicationGuard {
    _receipt: crate::capacity::ReceiptGuard,
    settings: crate::settings::SettingsActivation,
    _operation: Option<crate::service::CapacityChangeLock>,
    decision: Option<change::Decision>,
}

impl PublicationGuard {
    pub(super) fn commit(&self) -> crate::Result<()> {
        if let Some(decision) = &self.decision {
            decision.commit(&self.settings)?;
        }
        Ok(())
    }
}

impl SavedPlan {
    pub(super) fn proposed_launch(&self, plan: &EnginePlan) -> Option<EnginePlan> {
        self.change.as_ref()?;
        let EnginePlan::Omlx(mac) = plan else {
            return None;
        };
        Some(EnginePlan::Omlx(mac.proposed(self.rows)))
    }

    pub(super) fn check_generation(
        &self,
        state: &Path,
        plan: &EnginePlan,
        config: &crate::ExecutionConfig,
    ) -> crate::Result<PublicationGuard> {
        let rows = config
            .managed_inference
            .as_ref()
            .and_then(|inference| inference.checked_rows(&self.model));
        self.check_capacity(state, plan, config.launched.as_ref(), rows, config, false)
    }

    /// Check the exact measurement while the writer lock still protects
    /// the launch or preview. A matching row count alone could be a fallback.
    fn check_capacity(
        &self,
        state: &Path,
        plan: &EnginePlan,
        applied: Option<&crate::capacity::AppliedCapacity>,
        rows: Option<Rows>,
        config: &crate::ExecutionConfig,
        preview: bool,
    ) -> crate::Result<PublicationGuard> {
        use crate::capacity::{ReceiptGuard, current_receipt, elastic::rows_check::applied_to};

        let EnginePlan::Omlx(mac) = plan else {
            return Err(RuntimeError::State(PLAN_CHANGED.into()));
        };
        let operation = self
            .change
            .as_ref()
            .map(|change| change.operation())
            .transpose()?;
        let settings = mac.lock_plan_settings().map_err(|error| match error {
            crate::settings::SettingsError::Io(ref io)
                if io.kind() == std::io::ErrorKind::WouldBlock =>
            {
                RuntimeError::State(
                    "Settings are being saved. Reopen /settings and retry the capacity check."
                        .into(),
                )
            }
            _ => RuntimeError::State(PLAN_CHANGED.into()),
        })?;
        let guard = ReceiptGuard::acquire(state).map_err(super::state_error)?;
        if self.change.is_none() && !self.matches(plan) {
            return Err(RuntimeError::State(PLAN_CHANGED.into()));
        }
        let matches = self
            .receipt
            .as_deref()
            .zip(applied)
            .is_some_and(|(base, actual)| {
                current_receipt(state, &base.profile).as_ref() == Some(base)
                    && actual.model == self.model
                    && rows == self.rows
                    && if rows.is_some() {
                        applied_to(state, base, actual)
                    } else {
                        actual.receipt_digest.as_deref() == Some(base.digest().as_str())
                    }
            });
        if !matches {
            return Err(RuntimeError::State(
                "Quip could not confirm the measured Mac capacity. Check installed models and reopen /settings.".into()
            ));
        }
        let decision = if let Some(change) = &self.change {
            let actual = applied.expect("checked measurement");
            if !config.other_capacity.is_empty()
                || config.capacity.limit != actual.context_tokens
                || config.capacity.instances != 1
                || config.capacity.automatic != actual.automatic
                || preview != config.managed_inference.is_none()
            {
                return Err(RuntimeError::State(PLAN_CHANGED.into()));
            }
            Some(change.prepare(mac, self, &settings, actual, preview)?)
        } else {
            None
        };
        Ok(PublicationGuard {
            _receipt: guard,
            settings,
            _operation: operation,
            decision,
        })
    }

    fn matches(&self, plan: &EnginePlan) -> bool {
        let EnginePlan::Omlx(mac) = plan else {
            return false;
        };
        match self.change.as_ref() {
            Some(change) => change.recheck(mac, self).is_ok(),
            None => {
                mac.probe_model() == self.model && mac.matches_saved_plan(&self.stamp, self.rows)
            }
        }
    }
}

/// What a run does once production has stopped.
enum RunKind {
    Measure(CapacityProbeRequest),
    Overlap(CapacityStart, Option<u64>),
    /// Apply a dry run's candidate.
    Install(CapacityApplyRequest),
    Change(CapacityStart, Option<u64>),
}

/// The receipt of `run_id`'s candidate, while it still applies to
/// `target`, or why it cannot be applied.
fn installable(
    paths: &RuntimePaths,
    run_id: &str,
    target: &crate::capacity::CapacityTarget,
) -> Result<crate::capacity::CapacityReceipt, ProtocolError> {
    let candidate = read_candidate(&paths.state, run_id)
        .map_err(|error| {
            protocol(
                ErrorCode::InvalidRequest,
                format!("the candidate of run {run_id} cannot be read: {error}"),
            )
        })?
        .ok_or_else(|| {
            protocol(
                ErrorCode::NotFound,
                format!("no candidate receipt for run {run_id}; `quip probe --dry-run` writes one"),
            )
        })?;
    if !candidate.is_applicable(target, crate::now_ms()) {
        return Err(protocol(
            ErrorCode::Conflict,
            format!(
                "the candidate of run {run_id} has expired or was measured for another host or \
                 profile; run `quip probe` to measure again"
            ),
        ));
    }
    Ok(candidate.receipt)
}

/// The daemon side of one run: it owns the engine controller for the run.
struct DaemonHost {
    controller: EngineController,
    paths: RuntimePaths,
    /// Apply on the measured GPUs. The watcher handles a later settings edit
    /// as a separate switch once this generation is published.
    launch_gpus: Option<LaunchedGpus>,
    saved_plan: Option<SavedPlan>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    overlap: Option<Arc<engines::overlap::Overlap>>,
    /// Revoking the routes when production stops clears this snapshot.
    previous_gpus: Option<LaunchedGpus>,
    previous_models: Option<Vec<String>>,
    policy: CapacityStart,
    wait: Duration,
    cancel: ProbeCancel,
    flags: Arc<Flags>,
    /// The routes' transition, from the drain until the run reopens
    /// dispatch.
    guard: Option<OwnedMutexGuard<()>>,
    /// Production was left stopped at the end, as `quip engine stop` or a
    /// stopping daemon asked.
    left_stopped: bool,
}

impl DaemonHost {
    fn managed(&mut self) -> &mut Managed {
        self.controller
            .managed
            .as_mut()
            .expect("a probe runs on a managed engine")
    }

    fn routes(&mut self) -> Arc<EngineRoutes> {
        self.managed().routes.clone()
    }

    /// The run as the client sees it, with its effect recorded in the
    /// capacity history when it applied a receipt.
    fn finish(
        mut self,
        run_id: &str,
        outcome: Result<ProbeOutcome, crate::capacity::probe::ProbeStartError>,
        before: Option<CapacitySummary>,
    ) -> (EngineController, ProbeEnd) {
        let now = crate::now_ms();
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                // The run the client was given ends here, under its ID.
                let run = CapacityRun {
                    run_id: run_id.into(),
                    phase: CapacityPhase::Failed,
                    started_at: now,
                    updated_at: now,
                    detail: Some(error.to_string()),
                    deferred: None,
                    progress: None,
                    before,
                    after: None,
                    proposal: None,
                    applies_at_next_start: false,
                    automatic: false,
                };
                return (self.controller, ProbeEnd { run: Box::new(run) });
            }
        };
        let applied = outcome.phase == ProbePhase::Applied;
        let next_start = applied && self.left_stopped;
        let managed = self.managed();
        let after_capacity = managed.routes.capacity().capacity.clone();
        let after = applied.then(|| summary(&after_capacity, managed.plan.memory_mode()));
        let mut detail = outcome.detail.clone();
        if next_start {
            let note = if managed.inhibited {
                "Applied at next engine start (engine stopped by quip engine stop)."
            } else {
                "Applied at next engine start."
            };
            detail = Some(match detail {
                Some(detail) => format!("{detail}. {note}"),
                None => note.into(),
            });
        }
        if applied && let Some(receipt) = &outcome.receipt {
            let event = CapacityEvent {
                kind: CapacityEventKind::CapacityApplied,
                run_id: outcome.run_id.clone(),
                at_ms: now,
                backend: receipt.profile.backend.clone(),
                model: receipt.profile.model.clone(),
                before: before.as_ref().map(|before| CapacityLimits {
                    context_tokens: before.context_tokens,
                    instances: before.instances,
                    automatic: before.automatic,
                    reason: crate::capacity::probe::decision::record_text(&before.reason, 512),
                }),
                after: CapacityLimits::of(&after_capacity),
                applies_at_next_start: next_start,
            };
            if let Err(error) = append_capacity_event(&self.paths.state, event) {
                eprintln!("quip: could not record the applied capacity in its history: {error}");
            }
        }
        let run = CapacityRun {
            run_id: outcome.run_id,
            phase: wire_phase(outcome.phase),
            started_at: now,
            updated_at: now,
            detail,
            deferred: outcome.deferred.map(|reason| reason.as_str().to_owned()),
            progress: None,
            before,
            after,
            proposal: outcome.proposal,
            applies_at_next_start: next_start,
            automatic: false,
        };
        let mut run = run;
        if let Ok(Some(recorded)) = read_probe_run(&self.paths.state)
            && recorded.run_id == run.run_id
        {
            run.started_at = recorded.started_at_ms;
            run.updated_at = recorded.updated_at_ms;
        }
        (self.controller, ProbeEnd { run: Box::new(run) })
    }
}

impl Managed {
    async fn show_probe_capacity(
        &self,
        paths: &RuntimePaths,
        expected: Option<&LaunchedGpus>,
        saved: Option<&SavedPlan>,
    ) -> Result<(), String> {
        if let Some(saved) = saved {
            let EnginePlan::Omlx(plan) = self.plan.as_ref() else {
                return Err(PLAN_CHANGED.into());
            };
            let endpoint =
                quip_models::EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions")
                    .map_err(|error| error.to_string())?;
            let plan = if saved.change.is_some() {
                plan.proposed(saved.rows)
            } else {
                plan.clone()
            };
            let state = paths.state.clone();
            let (config, applied, rows) =
                tokio::task::spawn_blocking(move || plan.preview_capacity(endpoint, &state))
                    .await
                    .map_err(|error| error.to_string())?
                    .map_err(|error| error.to_string())?;
            let guard = saved
                .check_capacity(
                    &paths.state,
                    &self.plan,
                    applied.as_ref(),
                    rows,
                    &config,
                    true,
                )
                .map_err(|error| error.to_string())?;
            let capacity = Arc::new(GenerationCapacity::new(&config));
            guard.commit().map_err(|error| error.to_string())?;
            self.routes.show_capacity(capacity);
            self.routes.inventory().clear();
            return Ok(());
        }
        let (EnginePlan::Llama(plan), Some(snapshot)) = (
            self.plan.as_ref(),
            expected.filter(|snapshot| snapshot.probe_receipt.is_some()),
        ) else {
            self.show_next_capacity(paths).await;
            return Ok(());
        };
        let endpoint = quip_models::EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions")
            .map_err(|error| error.to_string())?;
        let config = plan
            .probe_preview(&paths.state, snapshot, endpoint)
            .await
            .map_err(|e| e.to_string())?;
        self.routes
            .show_capacity(Arc::new(GenerationCapacity::new(&config)));
        Ok(())
    }
}

impl EngineRoutes {
    // The probe owns the transition lock. A chat waiting for a new
    // worker cannot make progress until the probe yields the controller.
    pub(super) fn probe_conflict(&self) -> Option<&'static str> {
        if self.retiring_fixed() {
            return Some("Quip is replacing the local worker. Retry the probe after it restarts.");
        }
        if self.gpus.pending() && !self.is_idle() {
            return Some("A chat is waiting for a GPU change. Retry the probe after it finishes.");
        }
        // Even after a switch or rollback, a turn can still be preparing
        // to reclaim its place. Stopping production would revoke its ticket.
        if self.gpus.has_tickets() {
            return Some(
                "A chat is resuming after a GPU change. Retry the probe after it finishes.",
            );
        }
        // A pending window may be yielding to an installation or a GPU
        // change. It still needs its receiver, even when no swap is due.
        if self.temporary_window() || self.windows.pending().is_some() {
            return Some(
                "A chat needs a different context profile. Retry the probe after it finishes.",
            );
        }
        if self.inventory().waiters > 0 {
            return Some("A chat is waiting for a new model. Retry the probe after it loads.");
        }
        None
    }

    fn check_probe_stop(&self) -> Result<(), ProductionError> {
        match self.probe_conflict() {
            Some(reason) => Err(ProductionError::Busy(reason.into())),
            None => Ok(()),
        }
    }
}

impl ProbeHost for DaemonHost {
    async fn drained(&mut self) {
        let routes = self.routes();
        match self.policy {
            CapacityStart::RequestBoundary => {}
            CapacityStart::TurnBoundary => {
                routes.close_dispatch();
                routes.idle().await;
            }
            CapacityStart::Idle => loop {
                routes.idle().await;
                routes.close_dispatch();
                if routes.drain_ready() {
                    break;
                }
                routes.open_dispatch();
            },
        }
        // From here a route request waits for the end of the run.
        self.guard = Some(routes.transition.clone().lock_owned().await);
        routes.set_probing(true);
    }

    async fn stop_production(&mut self) -> Result<(), ProductionError> {
        self.check_plan().map_err(ProductionError::Busy)?;
        let saved_plan = &self.saved_plan;
        let (wait, cancel, policy) = (self.wait, self.cancel.clone(), self.policy);
        let managed = self.controller.managed.as_mut().expect("a managed probe");
        let routes = managed.routes.clone();
        routes.check_probe_stop()?;
        // A waiter can cancel while the probe acquires the transition
        // lock. Its departure does not give us a turn boundary.
        if policy != CapacityStart::RequestBoundary && !routes.is_idle() {
            return Err(ProductionError::Busy(
                "A turn is still active. Retry the probe after it finishes.".into(),
            ));
        }
        if managed.process.is_none() {
            routes.revoke();
            return Ok(());
        }
        // Requests already sent finish; new ones wait on the transition.
        let deadline = tokio::time::Instant::now() + wait;
        while routes.local_activity() != (0, 0) {
            if cancel.is_cancelled() {
                // The run sees its cancel and ends with production as it is.
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ProductionError::Busy(format!(
                    "model requests were still running after {} seconds; nothing changed",
                    wait.as_secs()
                )));
            }
            tokio::select! {
                () = cancel.cancelled() => {}
                () = tokio::time::sleep(IDLE_POLL) => {}
            }
        }
        // An unsent assignment may return a priority ticket as it
        // releases the final lease. Revoking it would lose the chat.
        routes.check_probe_stop()?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(check) = &self.overlap {
            check.before_stop(&managed.plan, &self.paths).await?;
            routes.check_probe_stop()?;
            if cancel.is_cancelled() {
                return Ok(());
            }
        }
        let process = managed.process.as_mut().expect("running production engine");
        let permit = match process.prepare_stop().await {
            Ok(permit) => permit,
            Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy => {
                return Err(ProductionError::Busy(format!(
                    "the engine was busy ({}); nothing changed",
                    error.message
                )));
            }
            Err(error) => return Err(ProductionError::Failed(error.to_string())),
        };
        // Status and listener checks also yield to other tasks.
        routes.check_probe_stop()?;
        if saved_plan
            .as_ref()
            .is_some_and(|saved| !saved.matches(&managed.plan))
        {
            return Err(ProductionError::Busy(PLAN_CHANGED.into()));
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(check) = &self.overlap {
            check.check_settings(&self.paths)?;
            if cancel.is_cancelled() {
                return Ok(());
            }
        }
        routes.revoke();
        if let Err(error) = process.stop_prepared(permit).await {
            // Keep an unreaped router under observation. Restoration must
            // not launch another generation over it or a surviving worker.
            if process.force_stop().await.is_ok() {
                managed.retire_process();
            }
            return Err(ProductionError::Failed(error.to_string()));
        }
        managed
            .finish_retirement()
            .await
            .map_err(|error| ProductionError::Failed(error.to_string()))
    }

    fn check_plan(&self) -> Result<(), String> {
        if let Some(saved) = &self.saved_plan {
            let managed = self.controller.managed.as_ref().expect("a managed probe");
            if !saved.matches(&managed.plan) {
                return Err(PLAN_CHANGED.into());
            }
        }
        Ok(())
    }

    fn accepts_plan_change(&self, receipt: &crate::capacity::CapacityReceipt) -> bool {
        self.saved_plan
            .as_ref()
            .is_some_and(|plan| plan.change.is_some() && plan.receipt.as_deref() == Some(receipt))
    }

    async fn launch_measured(
        &mut self,
        receipt: &crate::capacity::CapacityReceipt,
    ) -> Result<(), String> {
        // A save can race receipt publication. Use the normal rollback
        // path before launching a generation with a different plan.
        self.check_plan()?;
        if let Some(saved) = &mut self.saved_plan {
            saved.receipt = Some(Box::new(receipt.clone()));
        }
        if let Some(snapshot) = self.launch_gpus.as_mut() {
            snapshot.probe_receipt = Some(receipt.digest());
        } else if matches!(self.managed().plan.as_ref(), EnginePlan::Llama(_)) {
            return Err("the probe could not verify the GPUs for this measurement".into());
        }
        let result = self.launch_production().await;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if result.is_err() {
            self.previous_gpus = self
                .previous_gpus
                .take()
                .map(LaunchedGpus::after_failed_launch);
        }
        result
    }

    async fn launch_production(&mut self) -> Result<(), String> {
        let paths = self.paths.clone();
        let flags = self.flags.clone();
        let expected = self.launch_gpus.clone();
        let models = self.previous_models.clone();
        let managed = self.controller.managed.as_mut().expect("a managed probe");
        let saved = self.saved_plan.as_ref();
        if saved.is_some_and(|plan| plan.change.is_some()) && self.cancel.is_cancelled() {
            return Err("capacity change cancelled before publication".into());
        }
        if managed.process.is_some() {
            // A failed stop can leave the exit monitor holding a process
            // whose routes were withdrawn or never published. Keep the
            // handle and never start a second process over it.
            if managed.routes.has_published_generation() {
                return Ok(());
            }
            return Err(
                "Quip could not confirm the previous engine exited. Check `quip engine status` \
                 and wait for it to exit before retrying"
                    .into(),
            );
        }
        if flags.inhibit.load(Ordering::Acquire) || managed.inhibited {
            // `quip engine stop` asked for this, and production must stay
            // stopped across a daemon restart even if that stop never runs.
            if !managed.inhibited
                && let Err(error) = managed.record_intent(true)
            {
                eprintln!("quip: could not record that the engine was stopped: {error}");
            }
            managed
                .show_probe_capacity(&paths, expected.as_ref(), saved)
                .await?;
            self.left_stopped = true;
            return Ok(());
        }
        if flags.skip_relaunch.load(Ordering::Acquire) {
            managed
                .show_probe_capacity(&paths, expected.as_ref(), saved)
                .await?;
            managed.relaunch_pending = Some(Relaunch::Probe {
                devices: expected.map(Box::new),
                models,
            });
            self.left_stopped = true;
            return Ok(());
        }
        #[cfg(test)]
        if let Some(script) = self.controller.probe_script.clone() {
            script.before_launch().await;
        }
        managed
            .relaunch_checked(&paths, models.as_deref(), expected.as_ref(), saved, false)
            .await
            .map_err(|error| error.to_string())
    }

    async fn restore_production(&mut self) -> Result<(), String> {
        // The approval for a new generation must never block restoration.
        self.saved_plan = None;
        // A failed apply has already rolled back the receipt. Cancellation
        // and dry runs also bring back the last ordinary generation.
        if let Some(previous) = self.previous_gpus.take() {
            self.launch_gpus = Some(previous);
        } else if let Some(snapshot) = self.launch_gpus.as_mut() {
            // No generation was running. Preview the restored receipt
            // against the latest saved choice while still inhibited.
            snapshot.probe_receipt = None;
        }
        self.launch_production().await
    }

    async fn reopen(&mut self) {
        let routes = self.routes();
        routes.set_probing(false);
        self.guard = None;
        routes.open_dispatch();
        routes.follow_probe(None);
    }
}

/// Recover a probe run the previous daemon did not finish, before
/// production launches (design section 8.4): stop its orphan probe engine
/// by identity, remove the engine's directory, put the previous receipt
/// back unless production already launched with the new one, and mark the
/// run. Returns the run as it now stands.
pub(super) async fn recover(paths: &RuntimePaths) -> crate::Result<Option<CapacityRun>> {
    let mut run = match read_probe_run(&paths.state) {
        Ok(Some(run)) => run,
        Ok(None) => return Ok(None),
        Err(error) => {
            eprintln!("quip: could not read the capacity probe run: {error}");
            return Ok(None);
        }
    };
    let applied = read_applied(&paths.state).ok().flatten();
    let Some(plan) = stored_plan(&paths.state, &run, applied.as_ref()) else {
        return Ok(Some(recorded_run(&run)));
    };
    if let Some(engine) = &plan.stop_engine {
        stop_orphan(engine, &paths.state)
            .await
            .map_err(state_error)?;
    }
    if let Err(error) = wait_for_writer(|| recover_run(&paths.state, &mut run, &plan)).await {
        if plan.restore_receipt.is_some() {
            return Err(super::state_error(format!(
                "could not restore capacity before launch: {error}"
            )));
        }
        eprintln!("quip: could not recover the interrupted capacity probe: {error}");
    }
    Ok(Some(recorded_run(&run)))
}

/// The start time and executable of process `pid`, which tell it from a
/// process that reused its ID.
pub(crate) fn process_identity(pid: u32) -> Option<(u64, std::path::PathBuf)> {
    #[cfg(target_os = "linux")]
    {
        let stat = crate::capacity::host::linux::LinuxRoot::system()
            .process_stat(pid)
            .ok()?;
        if stat.is_zombie() {
            return None;
        }
        let executable = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        Some((stat.start_time, executable))
    }
    #[cfg(target_os = "macos")]
    {
        use crate::capacity::host::mac::{MacReader, SystemMac};
        let counters = SystemMac.rusage(pid).ok()?;
        let executable = libproc::proc_pid::pidpath(i32::try_from(pid).ok()?).ok()?;
        Some((counters.proc_start_abstime, executable.into()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// The recorded probe engine still runs as the process that was recorded.
fn still_runs(engine: &ProbeEngine) -> bool {
    process_identity(engine.pid).is_some_and(|(start, executable)| {
        start == engine.start_time && executable == engine.executable
    })
}

/// The old daemon can no longer keep the leader unreaped. On Linux a
/// worker can still own the group after its leader has gone. Only a new
/// start time proves that the numeric ID has since been reassigned.
fn orphan_active(engine: &ProbeEngine) -> std::io::Result<bool> {
    if let Some((start, executable)) = process_identity(engine.pid) {
        if start != engine.start_time {
            return Ok(false);
        }
        if executable == engine.executable {
            return Ok(true);
        }
    }
    #[cfg(target_os = "linux")]
    {
        crate::engine::llama::group_running(engine.pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(false)
    }
}

/// Pin the signal recipients before rechecking the leader. A group signal
/// by number could otherwise race a reap and hit a newly created group.
#[cfg(target_os = "linux")]
fn signal_orphan(
    engine: &ProbeEngine,
    pid: rustix::process::Pid,
    signal: rustix::process::Signal,
) -> std::io::Result<()> {
    use crate::engine::llama::process_group;
    use rustix::{
        io::Errno,
        process::{Pid, PidfdFlags, pidfd_open, pidfd_send_signal},
    };
    let mut targets = match pidfd_open(pid, PidfdFlags::empty()) {
        Ok(leader) => vec![leader],
        Err(Errno::SRCH) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if process_group(pid)? == Some(pid) {
        for entry in std::fs::read_dir("/proc")? {
            let Some(member) = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
                .and_then(Pid::from_raw)
            else {
                continue;
            };
            if member == pid || process_group(member)? != Some(pid) {
                continue;
            }
            let fd = match pidfd_open(member, PidfdFlags::empty()) {
                Ok(fd) => fd,
                Err(Errno::SRCH) => continue,
                Err(error) => return Err(error.into()),
            };
            if process_group(member)? == Some(pid) {
                targets.push(fd);
            }
        }
    }
    if still_runs(engine) {
        for target in targets {
            match pidfd_send_signal(target, signal) {
                Ok(()) | Err(Errno::SRCH) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn signal_orphan(
    engine: &ProbeEngine,
    pid: rustix::process::Pid,
    signal: rustix::process::Signal,
) -> std::io::Result<()> {
    use rustix::process::{getpgid, kill_process, kill_process_group};
    let leads_group = getpgid(Some(pid)).is_ok_and(|group| group == pid);
    if still_runs(engine) {
        let _ = if leads_group {
            kill_process_group(pid, signal)
        } else {
            kill_process(pid, signal)
        };
    }
    Ok(())
}

/// Only signal an identified process. Once the leader has exited, wait
/// for its workers without ever signalling the unverified group again.
async fn stop_orphan(engine: &ProbeEngine, state: &Path) -> std::io::Result<()> {
    use rustix::process::{Pid, Signal};
    if still_runs(engine)
        && let Some(pid) = i32::try_from(engine.pid).ok().and_then(Pid::from_raw)
    {
        signal_orphan(engine, pid, Signal::TERM)?;
        let deadline = tokio::time::Instant::now() + ORPHAN_STOP_TIMEOUT;
        while still_runs(engine) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(IDLE_POLL).await;
        }
        if still_runs(engine) {
            signal_orphan(engine, pid, Signal::KILL)?;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while orphan_active(engine)? && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(IDLE_POLL).await;
        }
    }
    if orphan_active(engine)? {
        return Err(std::io::Error::other(
            "Quip could not confirm that the interrupted probe stopped. Check the GPU driver and retry starting the daemon.",
        ));
    }
    // A launcher can exec the real server before readiness is recorded.
    // A different executable must never receive a signal. Its inherited
    // lease protects the generation even if we cannot read its PID.
    let root = state.join("managed-omlx");
    let _lease = if engine.generation.starts_with(&root) && root.try_exists()? {
        // The process can disappear from the process table just before
        // its last descriptor closes. Use the same bounded wait as startup.
        Some(
            crate::engine::omlx::settled_engine_lease(&root)
                .await
                .map_err(std::io::Error::other)?,
        )
    } else {
        None
    };
    remove_generation(&engine.generation);
    Ok(())
}

/// Remove a probe engine's directory, which lies under an engine lease
/// directory's `probe-*` directory.
fn remove_generation(path: &Path) {
    let inside_probe = path.ancestors().any(|ancestor| {
        ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("probe-"))
    });
    if !inside_probe {
        return;
    }
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => eprintln!(
            "quip: could not remove the probe directory {}: {error}",
            path.display()
        ),
        _ => {}
    }
}

#[test]
fn a_probe_never_reports_reservations_from_before_the_drain() {
    let (updates, progress) = watch::channel(ProbeProgress::default());
    let handle = ProbeHandle {
        run_id: "check".into(),
        started_at: crate::now_ms(),
        cancel: ProbeCancel::new(),
        progress,
        flags: Arc::default(),
        engine: serde_json::from_value(serde_json::json!({
            "backend": "omlx", "inhibited": false, "process_id": 42, "affected_runs": [],
            "gpu_wait": "previous worker",
            "assignments": [{"run": RunId::new(), "admitted": true, "slot": 0}],
            "pool": {"slots": 2, "limit": 2, "occupied": 1, "queued": 0, "storing": 0, "draining": 0}
        }))
        .unwrap(),
        probe_model: "local".into(),
        before: None,
        auto_probe: AutoProbe::Off,
        automatic: false,
    };
    assert!(handle.engine.pool.is_some());
    assert!(handle.engine.gpu_wait.is_some());
    assert_eq!(handle.engine.assignments.len(), 1);
    for phase in [
        ProbePhase::Pending,
        ProbePhase::Measuring,
        ProbePhase::Restoring,
    ] {
        updates.send_modify(|progress| progress.phase = Some(phase));
        let status = handle.engine_status(None);
        assert_eq!(status.probe.unwrap().phase, wire_phase(phase));
        assert_eq!(
            status.process_id,
            (phase == ProbePhase::Pending).then_some(42)
        );
        assert!(status.pool.is_none());
        assert!(status.assignments.is_empty());
        assert!(status.gpu_wait.is_none());
    }
}
