//! Two consecutive simultaneous recall bursts on a single dedicated load.
//! No search, retries, calibration points or receipt.

use super::*;
use crate::{
    capacity::{
        elastic::{KvCache, Layout},
        probe::{
            GPU_CHOICE_CHANGED, ProbeTrigger, RecallSession,
            overlap::{Diagnostic, Target},
        },
        records::{check_run_id, valid_receipt_digest},
    },
    engine::llama::LlamaOracle,
};

impl<E, S> LinuxMeasurement<E, S>
where
    E: ProbeEngines<Session = RecallSession<LlamaOracle>>,
    S: ProbeSampler<Sample = LinuxSample> + 'static,
{
    pub(crate) async fn measure_overlap(
        &mut self,
        cx: &mut MeasureContext<'_>,
        target: Target<'_>,
    ) -> Measured {
        if let Err(end) = self.stop_engine(cx).await {
            return end.measured();
        }
        self.state = LinuxState::new(3);
        let budget = TimeBudget::linux_on(Arc::clone(&self.clock), self.gpus());
        let stepper = Stepper::new(Arc::clone(&self.sampler), cx.cancel.clone(), budget);
        stepper.watch(Watched::default());
        let result = self.run_overlap(&stepper, cx, target).await;
        // Even a cancelled or dropped request can leave a slot occupied.
        // Never use a result until the whole process group has stopped.
        if let Err(end) = self.stop_engine(cx).await {
            return end.measured();
        }
        stepper.watch(Watched::default());
        match result {
            Err(end) => end.measured(),
            Ok(_) if cx.cancel.is_cancelled() || stepper.budget.exhausted() => {
                End::interrupted(&cx.cancel).measured()
            }
            Ok(_) if !self.engines.gpu_choice_current() => {
                Measured::Failed(GPU_CHOICE_CHANGED.into())
            }
            Ok(pair) => Measured::Overlap(Box::new(pair)),
        }
    }

    async fn run_overlap(
        &mut self,
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        target: Target<'_>,
    ) -> Result<Diagnostic, End> {
        let gpus = self.gpus();
        if cx.trigger != ProbeTrigger::Explicit
            || cx.full_context
            || cx.kv_cache != KvCache::F16
            || cx.profile.instances != 1
            || cx.run_id != target.run_id
            || check_run_id(cx.run_id).is_err()
            || !valid_receipt_digest(Some(target.primary_digest))
            || !valid_receipt_digest(Some(target.allocation_digest))
            || self.inputs.partial_offload
            || !self.inputs.qualified_gpu
            || gpus != 2
            || self.inputs.model_limit < MINIMUM_CONTEXT
            || target.backend_window != MINIMUM_CONTEXT
            || target.shape.layout != Layout::Fixed
            || target.shape.shared_pool().is_some()
            || target.shape.sequences() != 2
            || target.shape.kv_cache != KvCache::F16
        {
            return Err(End::Failed(
                "The overlap probe needs two fixed 32,768-token F16 slots on two qualified GPUs."
                    .into(),
            ));
        }

        let mut gate = self.start_gate(stepper, cx).await?;
        let baseline = gate
            .pop()
            .filter(|sample| sample.gpu_samples().len() == gpus && sample.free_mib().is_some())
            .ok_or_else(|| End::Failed("Could not read free memory on every GPU.".into()))?;
        let contract = LinuxContract {
            reserve_mib: target.shape.reserve() / MIB,
        };
        let mut watch = LinuxWatch::new(contract, baseline).with_limits(&self.limits_mib);
        self.progress(cx, "Loading two fixed recall slots".into(), None, None);
        let start = async {
            if !self.engines.gpu_choice_current() {
                return Err(End::Failed(GPU_CHOICE_CHANGED.into()));
            }
            let spec = EngineSpec {
                mac_rows: None,
                context_tokens: target.backend_window,
                instances: 1,
                ple_ssd_offload: false,
                partial_offload: false,
                kv_cache: KvCache::F16,
            };
            let started = self
                .engines
                .start(spec)
                .await
                .map_err(|error| refused_start(error, gpus))?;
            // No suspension between spawn and recording the recovery ID.
            // On a recording error stop_engine retries the pending identity.
            let identity = started
                .identity
                .filter(|id| {
                    id.pid != 0
                        && id.start_time != 0
                        && started.processes.engine == Some(id.pid)
                        && started.processes.worker.is_none()
                        && self.engines.has_pending_engine()
                        && self.engines.pending_identity().as_ref() == Some(id)
                })
                .ok_or_else(|| End::Failed("Could not identify the probe router.".into()))?;
            cx.recorder.engine(Some(identity)).map_err(End::record)?;
            self.state.processes = started.processes;
            stepper.watch(started.processes);
            self.engines
                .wait_ready()
                .await
                .map_err(|error| refused_start(error, gpus))?;
            Ok(started.session)
        };
        let mut session = checked(stepper.step(&mut watch, start).await, gpus)??;
        if !self.engines.gpu_choice_current() {
            return Err(End::Failed(GPU_CHOICE_CHANGED.into()));
        }
        session.observe_prompt(cx.recorder.prompt_observer());
        let loaded = checked(stepper.step(&mut watch, session.load()).await, gpus)?
            .map_err(|error| failure(error, gpus))?;
        let worker = session.loaded_worker();
        if !loaded.warmup.passed()
            || worker
                .is_none_or(|(pid, time)| pid == 0 || time == 0 || loaded.worker_pid != Some(pid))
            || loaded.effective_context_tokens != target.physical_tokens()
            || loaded.device_memory.len() != gpus
            || loaded
                .placement
                .is_none_or(|p| p.verdict != PlacementVerdict::Full)
        {
            return Err(End::Failed(
                "Could not confirm the overlap worker's warmup and full GPU placement.".into(),
            ));
        }
        self.state.processes.worker = loaded.worker_pid;
        stepper.watch_loaded(self.state.processes, worker);
        if let Some(abort) = watch.observe(stepper.sample().await) {
            return Err(deferral(&abort, gpus));
        }

        self.progress(
            cx,
            "Measuring two simultaneous recall bursts".into(),
            None,
            None,
        );
        let pair = session
            .oracle
            .measure_overlap(target, &session.spec, &cx.cancel);
        checked(stepper.step(&mut watch, pair).await, gpus)?
            .map_err(|error| failure(error, gpus))?
            .ok_or_else(|| End::Failed("The two bursts had too little joint decoding.".into()))
    }
}

fn checked<T>(step: Stepped<T>, gpus: usize) -> Result<T, End> {
    match step {
        Stepped::Done(value) => Ok(value),
        Stepped::Aborted { abort, .. } => Err(deferral(&abort, gpus)),
        Stepped::Cancelled => Err(End::Cancelled),
        Stepped::OutOfTime => Err(End::OutOfTime),
    }
}

fn failure(error: OracleError, gpus: usize) -> End {
    match error {
        OracleError::Cancelled => End::Cancelled,
        OracleError::Gpu(GpuRefusal::ForeignCompute { .. }) => foreign(&error, gpus),
        OracleError::Gpu(GpuRefusal::HostMemory { .. }) => {
            End::Deferred(DeferReason::MemoryPressure, error.to_string())
        }
        error => End::Failed(format!("Simultaneous recall failed. {error}")),
    }
}
