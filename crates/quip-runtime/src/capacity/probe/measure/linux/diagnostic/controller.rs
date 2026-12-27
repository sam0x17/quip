//! Run the production measurement against the admitted, scripted worker.
//! Only engine startup, readiness, samples and shutdown are simulated.

use super::*;
use crate::{
    capacity::{
        CAPACITY_RECORD_SCHEMA_VERSION, CapacityProfile, ProbeEngine, ProbePhase, ProbeRun,
        elastic::KvCache,
        plan::{ProjectorPlacement, QWEN4_B13085_OVERHEAD},
        probe::{MeasureRecorder, measure::tests::split_speed_target},
        read_probe_run, write_probe_run,
    },
    engine::llama::{DedicatedFixture, LaunchedGpu, PendingPair, probe_split},
};
use quip_models::catalog::{MODEL_CATALOG, linux_ladder, linux_model_files};
use std::{
    io,
    path::{Path, PathBuf},
};
use tokio::sync::oneshot;

const RUN: &str = "dedicated-replay";

fn target(primary: &str) -> Target<'_> {
    Target {
        run_id: RUN,
        primary_digest: primary,
        backend_window: MINIMUM_CONTEXT,
        ..LlamaOracle::diagnostic_target(None)
    }
}

fn inputs(worker: &DedicatedFixture) -> LinuxProbeInputs {
    let entry = &MODEL_CATALOG[0];
    let cards = worker
        .facts
        .used
        .iter()
        .enumerate()
        .map(|(index, uuid)| LaunchedGpu {
            uuid: uuid.clone(),
            label: format!("GPU {index}"),
            memory_total_mib: worker.facts.memory_total_mib[index],
            limit_mib: worker.limits[index],
            qualified: true,
        })
        .collect::<Vec<_>>();
    let tier = linux_ladder(entry)
        .iter()
        .find(|tier| tier.id == "Q3_K_M")
        .unwrap();
    LinuxProbeInputs {
        model: VramModel::for_tier(tier, ProjectorPlacement::Pinned, QWEN4_B13085_OVERHEAD)
            .unwrap(),
        model_limit: MINIMUM_CONTEXT,
        quantization: tier.id.into(),
        quantizations: vec![],
        prediction: LoadPrediction::from_residency([]),
        last_swap_out_bytes: None,
        qualified_gpu: true,
        partial_offload: false,
        split: probe_split(entry, linux_model_files(entry), &cards).unwrap(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    Automatic,
    WrongWindow,
    Shared,
    NoIdentity,
    Record,
    Readiness,
    ChangedBeforeLoad,
    Sample(Case),
    Interrupt,
    Stop,
    Clear,
    Timeout,
    CancelOnStop,
    ChangedAfterStop,
}

struct Engines {
    probe: ProbeGenerations,
    worker: DedicatedFixture,
    pending: Option<Arc<PendingPair>>,
    launched: Option<oneshot::Sender<Arc<PendingPair>>>,
    state: PathBuf,
    fault: Fault,
    current: bool,
    clock: Arc<ManualClock>,
    cancel: ProbeCancel,
    slots: Vec<Option<u64>>,
}

impl ProbeEngines for Engines {
    type Session = RecallSession<LlamaOracle>;

    fn gpu_choice_current(&self) -> bool {
        self.current
    }

    fn has_pending_engine(&self) -> bool {
        self.pending.is_some()
    }

    fn pending_identity(&self) -> Option<ProbeEngine> {
        Some(self.pending.as_ref()?.identity.clone())
    }

    async fn start(
        &mut self,
        spec: EngineSpec,
    ) -> Result<StartedEngine<Self::Session>, OracleError> {
        assert_eq!(
            spec,
            EngineSpec {
                context_tokens: 32_768,
                instances: 1,
                kv_cache: KvCache::F16,
                partial_offload: false,
                ple_ssd_offload: false,
                mac_rows: None,
            }
        );
        let primary = self.worker.primary.clone();
        let (owner, mut started) = self
            .worker
            .start(&self.probe, target(&primary), Arc::new(|| true))
            .await
            .unwrap();
        let owner = Arc::new(owner);
        self.pending = Some(owner.clone());
        assert!(self.launched.take().unwrap().send(owner).is_ok());
        if self.fault == Fault::NoIdentity {
            started.identity = None;
        }
        Ok(started)
    }

    async fn wait_ready(&mut self) -> Result<(), OracleError> {
        let run = read_probe_run(&self.state).unwrap().unwrap();
        assert_eq!(run.engine, self.pending_identity());
        assert!(self.probe.claim_engine().is_err());
        assert_eq!(self.pending.as_ref().unwrap().router.loads(), 0);
        if self.fault == Fault::Readiness {
            return Err(OracleError::Disconnected);
        }
        self.current = self.fault != Fault::ChangedBeforeLoad;
        Ok(())
    }

    async fn stop(&mut self) {
        panic!("shutdown must be checked")
    }

    async fn checked_stop(&mut self) -> bool {
        let owner = self.pending.as_ref().unwrap();
        let run = read_probe_run(&self.state).unwrap().unwrap();
        assert_eq!(run.engine.as_ref(), Some(&owner.identity));
        assert!(self.probe.claim_engine().is_err());
        if owner.router.loads() != 0 {
            self.slots = owner.router.slots();
        }
        if !owner.router.stop(self.fault == Fault::Stop).await {
            return false;
        }
        self.pending = None;
        match self.fault {
            Fault::Timeout => self.clock.advance(Duration::from_secs(3600)),
            Fault::CancelOnStop => self.cancel.cancel(),
            Fault::ChangedAfterStop => self.current = false,
            _ => {}
        }
        true
    }
}

/// Real serialization and read-back in a private state directory. Nothing
/// in the launch fixture can publish a candidate or a validation.
struct Journal<'a> {
    state: &'a Path,
    fault: Fault,
}

impl<'a> Journal<'a> {
    fn new(state: &'a Path, profile: &CapacityProfile, fault: Fault) -> Self {
        write_probe_run(
            state,
            &ProbeRun {
                schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
                run_id: RUN.into(),
                phase: ProbePhase::Measuring,
                backend: profile.backend.clone(),
                model: profile.model.clone(),
                started_at_ms: 1,
                updated_at_ms: 1,
                engine: None,
                previous_receipt: None,
                candidate: None,
                detail: None,
                measurements: None,
            },
        )
        .unwrap();
        Self { state, fault }
    }
}

impl MeasureRecorder for Journal<'_> {
    fn engine(&mut self, engine: Option<ProbeEngine>) -> io::Result<()> {
        if matches!(
            (self.fault, engine.is_some()),
            (Fault::Record, true) | (Fault::Clear, false)
        ) {
            self.fault = Fault::None;
            return Err(io::Error::other("simulated journal failure"));
        }
        let mut run = read_probe_run(self.state)?.unwrap();
        assert_eq!(run.run_id, RUN);
        assert_eq!(run.phase, ProbePhase::Measuring);
        assert_ne!(run.engine.is_some(), engine.is_some());
        run.engine = engine;
        run.updated_at_ms += 1;
        write_probe_run(self.state, &run)?;
        assert_eq!(read_probe_run(self.state)?.as_ref(), Some(&run));
        Ok(())
    }

    fn measurements(&mut self, _: ProbeMeasurements) -> io::Result<()> {
        panic!("diagnostics cannot save measurements")
    }

    fn progress(&mut self, progress: StepProgress) {
        assert_eq!(progress.steps, 3);
    }
}

async fn rehearse(fault: Fault) {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("journal");
    let profile = split_speed_target().profile;
    let mut journal = Journal::new(&state, &profile, fault);
    let worker = LlamaOracle::dedicated_fixture(root.path(), target("fixture")).await;
    let primary = worker.primary.clone();
    let mut requested = target(&primary);
    match fault {
        Fault::WrongWindow => requested.backend_window += 1,
        Fault::Shared => requested.shape = LlamaOracle::diagnostic_target(Some(2)).shape,
        _ => {}
    }
    let inputs = inputs(&worker);
    let limits = worker.limits;
    let clock = Arc::new(ManualClock::default());
    let cancel = ProbeCancel::new();
    let (launched, owner) = oneshot::channel();
    let (loaded, warm) = oneshot::channel();
    let engines = Engines {
        probe: worker.generations(RUN),
        worker,
        pending: None,
        launched: Some(launched),
        state: state.clone(),
        fault,
        current: true,
        clock: clock.clone(),
        cancel: cancel.clone(),
        slots: vec![],
    };
    let readings = Readings {
        clock: clock.clone(),
        case: match fault {
            Fault::Sample(case) => case,
            _ => Case::Pass,
        },
        limits,
        loaded: Some(loaded),
        watched: Watched::default(),
        finished: false,
    };
    let mut measurement =
        LinuxMeasurement::new(engines, readings, clock, inputs).with_limits(limits.to_vec());
    let mut cx = MeasureContext {
        kv_cache: KvCache::F16,
        run_id: RUN,
        trigger: if fault == Fault::Automatic {
            ProbeTrigger::Automatic
        } else {
            ProbeTrigger::Explicit
        },
        profile: &profile,
        full_context: false,
        cancel: cancel.clone(),
        reusable: None,
        recorder: &mut journal,
    };

    // Start the HTTP replay only after the sampler identified the worker.
    // The replay holds no separate task past cancellation or shutdown.
    let result = {
        let sampler = measurement.sampler.clone();
        let replay = async {
            let owner = owner.await.unwrap();
            warm.await.unwrap();
            let interrupt = (fault == Fault::Interrupt).then_some(&cancel);
            owner.router.replay(interrupt).await;
            sampler.lock().unwrap().finished = true;
        };
        let run = measurement.measure_overlap(&mut cx, requested);
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => result,
            () = replay => run.await,
        }
    };

    match (fault, result) {
        (Fault::None, Measured::Overlap(pair)) => {
            assert_eq!(pair.joint_decode_tokens, [vec![297; 2], vec![297; 2]]);
            assert_eq!(pair.busy_gpu_growth.unwrap()[1].growth_mib(), 15);
        }
        (Fault::Interrupt | Fault::CancelOnStop, Measured::Cancelled) => {}
        (Fault::Timeout, Measured::Failed(detail)) => {
            assert_eq!(detail, crate::capacity::probe::measure::OUT_OF_TIME);
        }
        (Fault::ChangedBeforeLoad | Fault::ChangedAfterStop, Measured::Failed(detail)) => {
            assert_eq!(detail, crate::capacity::probe::GPU_CHOICE_CHANGED);
        }
        (Fault::Sample(Case::FinalLimit(_)), Measured::Failed(detail)) => {
            assert!(detail.contains("MiB limit"), "{detail}");
        }
        (Fault::Sample(_), Measured::Failed(detail)) => {
            assert!(detail.contains("1,088 MiB reserve"), "{detail}");
        }
        (Fault::Record | Fault::Clear, Measured::Failed(detail)) => {
            assert!(detail.contains("simulated journal failure"), "{detail}");
        }
        (
            Fault::Automatic
            | Fault::WrongWindow
            | Fault::Shared
            | Fault::NoIdentity
            | Fault::Readiness
            | Fault::Stop,
            Measured::Failed(_),
        ) => {}
        (case, other) => panic!("unexpected outcome for {case:?}: {other:?}"),
    }

    let rejected = matches!(
        fault,
        Fault::Automatic | Fault::WrongWindow | Fault::Shared | Fault::Sample(Case::LowBaseline)
    );
    let engines = measurement.engines();
    assert_eq!(engines.launched.is_some(), rejected, "{fault:?}");
    let expected: &[Option<u64>] = match fault {
        _ if rejected => &[],
        Fault::Record | Fault::NoIdentity | Fault::Readiness | Fault::ChangedBeforeLoad => &[],
        Fault::Sample(Case::LowAfterWarmup) => &[None],
        Fault::Interrupt => &[None, Some(0), Some(1), Some(0)],
        _ => &[None, Some(0), Some(1), Some(0), Some(1)],
    };
    assert_eq!(engines.slots, expected, "{fault:?}");
    assert_eq!(measurement.shutdown_pending(), fault == Fault::Stop);
    let run = read_probe_run(&state).unwrap().unwrap();
    assert!(run.measurements.is_none() && run.candidate.is_none());
    if fault == Fault::Stop {
        assert_eq!(run.engine, engines.pending_identity());
        assert!(engines.probe.claim_engine().is_err());
        assert!(matches!(
            measurement.measure_overlap(&mut cx, requested).await,
            Measured::Failed(_)
        ));
        assert_eq!(read_probe_run(&state).unwrap().unwrap(), run);
        // Only explicit recovery can stop the outstanding router.
        let engines = measurement.engines_mut();
        engines.fault = Fault::None;
        assert!(engines.checked_stop().await);
    }
    if matches!(fault, Fault::Stop | Fault::Clear) {
        assert!(run.engine.is_some());
        cx.recorder.engine(None).unwrap();
    }
    let run = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(run.updated_at_ms, if rejected { 1 } else { 3 });
    assert!(run.engine.is_none());
    assert!(measurement.engines.probe.claim_engine().is_ok());
    measurement.engines.probe.finish().unwrap();
}

#[tokio::test]
async fn dedicated_controller_runs_both_bursts_under_one_journaled_claim() {
    timeout(Duration::from_secs(20), rehearse(Fault::None))
        .await
        .unwrap();
}

#[tokio::test]
async fn dedicated_controller_discards_stale_or_incomplete_pairs_and_retains_recovery() {
    for fault in [
        Fault::Automatic,
        Fault::WrongWindow,
        Fault::Shared,
        Fault::NoIdentity,
        Fault::Record,
        Fault::Readiness,
        Fault::ChangedBeforeLoad,
        Fault::Sample(Case::LowBaseline),
        Fault::Sample(Case::LowAfterWarmup),
        Fault::Sample(Case::FinalLimit(0)),
        Fault::Sample(Case::FinalLimit(1)),
        Fault::Sample(Case::FinalReserve),
        Fault::Interrupt,
        Fault::Stop,
        Fault::Clear,
        Fault::Timeout,
        Fault::CancelOnStop,
        Fault::ChangedAfterStop,
    ] {
        timeout(Duration::from_secs(20), rehearse(fault))
            .await
            .unwrap_or_else(|_| panic!("timed out in {fault:?}"));
    }
}
