//! Exercise a dedicated fake router under the Linux probe contract. This
//! path cannot publish a validation or alter an ordinary probe's launch.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod controller;

use super::*;
use crate::{
    capacity::{
        host::linux::{MemInfo, VmStat},
        probe::{
            ManualClock, ProbeCancel, ProbeTrigger, RecallSession, Sampler, StartedEngine,
            overlap::{Diagnostic, Target},
            sample::GpuProcess,
        },
    },
    engine::{ProbeGenerations, llama::LlamaOracle},
};
use tokio::time::timeout;

const LIMITS: [Option<u64>; 2] = [Some(22_944), Some(22_960)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Pass,
    LowBaseline,
    LowAfterWarmup,
    WrongPool,
    CancelSecondBurst,
    FinalLimit(usize),
    FinalReserve,
    IgnoreStop,
}

struct Readings {
    clock: Arc<ManualClock>,
    case: Case,
    limits: [Option<u64>; 2],
    loaded: Option<tokio::sync::oneshot::Sender<()>>,
    watched: Watched,
    finished: bool,
}

impl ProbeSampler for Readings {
    fn watch(&mut self, processes: Watched) {
        assert_eq!(processes.worker, None);
        self.watched = processes;
    }

    fn watch_loaded(&mut self, processes: Watched, worker: Option<(u32, u64)>) {
        assert_eq!(processes.engine, self.watched.engine);
        assert!(processes.engine.is_some());
        let pid = processes.worker.unwrap();
        // The fake router writes this start time in the worker's stat file.
        assert_eq!(worker, Some((pid, u64::from(pid) * 100 + 77)));
        self.watched = processes;
        if let Some(loaded) = self.loaded.take() {
            loaded.send(()).unwrap();
        }
    }
}

impl Sampler for Readings {
    type Sample = LinuxSample;

    fn interval(&self) -> Duration {
        Duration::from_millis(5)
    }

    fn sample(&mut self) -> LinuxSample {
        self.clock.advance(if self.watched.engine.is_some() {
            self.interval()
        } else {
            GATE_WINDOW / 2
        });
        let mut cards = vec![
            GpuSample {
                free_mib: Some(24_066),
                utilization_percent: Some(0),
                ..Default::default()
            };
            LIMITS.len()
        ];
        if let Some(pid) = self.watched.worker {
            for (card, limit) in cards.iter_mut().zip(self.limits) {
                card.free_mib = Some(1_088);
                card.owned.push(GpuProcess {
                    pid,
                    name: None,
                    gpu: None,
                    used_mib: limit,
                });
            }
            match self.case {
                Case::LowAfterWarmup => cards[0].free_mib = Some(1_087),
                Case::FinalReserve if self.finished => cards[1].free_mib = Some(1_087),
                Case::FinalLimit(index) if self.finished => {
                    cards[index].owned[0].used_mib = Some(self.limits[index].unwrap() + 1);
                }
                _ => {}
            }
        } else if self.case == Case::LowBaseline {
            cards[1].free_mib = Some(1_087);
        }
        LinuxSample {
            at: self.clock.now(),
            gpus: Some(cards),
            memory: Some(MemInfo {
                available_kib: Some(32 * 1024 * 1024),
                ..Default::default()
            }),
            pressure: None,
            vmstat: Some(VmStat {
                pswpin: 0,
                pswpout: 0,
            }),
            worker: None,
        }
    }
}

async fn measure_pair<F: Future<Output = ()>>(
    mut started: StartedEngine<RecallSession<LlamaOracle>>,
    target: Target<'_>,
    stepper: &Stepper<Readings>,
    watch: &mut LinuxWatch,
    cancel: &ProbeCancel,
    replay: impl FnOnce() -> F,
) -> Option<Diagnostic> {
    let Stepped::Done(Ok(loaded)) = stepper.step(watch, started.session.load()).await else {
        return None;
    };
    let (pid, start) = started.session.loaded_worker()?;
    if pid == 0
        || start == 0
        || loaded.worker_pid != Some(pid)
        || !loaded.warmup.passed()
        || loaded.placement?.verdict != PlacementVerdict::Full
    {
        return None;
    }
    let context = target.physical_tokens()?;
    if loaded.effective_context_tokens != Some(context) {
        return None;
    }
    started.processes.worker = Some(pid);
    stepper.watch_loaded(started.processes, Some((pid, start)));
    if watch.observe(stepper.sample().await).is_some() {
        return None;
    }
    let pair = async {
        let session = started.session;
        let work = session
            .oracle
            .measure_overlap(target, &session.spec, cancel);
        let (result, ()) = tokio::join!(work, replay());
        stepper.sampler.lock().unwrap().finished = true;
        result
    };
    let Stepped::Done(Ok(result)) = stepper.step(watch, pair).await else {
        return None;
    };
    result
}

async fn exercise(case: Case, shared_slots: Option<u8>) -> Option<Diagnostic> {
    let target = LlamaOracle::diagnostic_target(shared_slots);
    let slots = target.shape.sequences();
    let root = tempfile::tempdir().unwrap();
    let lease = std::fs::File::create(root.path().join("engine.lock")).unwrap();
    let probe = ProbeGenerations::create(root.path(), lease, target.run_id).unwrap();
    let clock = Arc::new(ManualClock::default());
    let sampler = Arc::new(Mutex::new(Readings {
        clock: clock.clone(),
        limits: LIMITS,
        loaded: None,
        watched: Watched::default(),
        finished: false,
        case,
    }));
    let cancel = ProbeCancel::new();
    let stepper = Stepper::new(
        sampler,
        cancel.clone(),
        TimeBudget::linux_on(clock, LIMITS.len()),
    );
    let gate = stepper.collect(GATE_WINDOW).await?;
    let prediction = LoadPrediction::from_residency([]);
    linux_start_gate(&gate, ProbeTrigger::Explicit, &prediction).ok()?;
    let contract = LinuxContract {
        reserve_mib: target.shape.reserve() / MIB,
    };
    let mut watch = LinuxWatch::new(contract, gate.last()?.clone()).with_limits(&LIMITS);

    // The claim and control handle outlive the load session, including
    // when the stepper cancels and drops the in-flight recall future.
    let mut owner = None;
    let launch = async {
        let claim = probe.claim_engine().unwrap();
        let (started, router) =
            LlamaOracle::start_fake_diagnostic(target, case == Case::WrongPool, LIMITS).await;
        owner = Some((router, claim));
        stepper.watch(started.processes);
        started
    };
    let started = stepper.step(&mut watch, launch).await;
    let measured = if let Stepped::Done(started) = started {
        let router = &owner.as_ref()?.0;
        let interrupt = (case == Case::CancelSecondBurst).then_some(&cancel);
        measure_pair(started, target, &stepper, &mut watch, &cancel, || {
            router.replay(interrupt)
        })
        .await
    } else {
        None
    };

    let Some((router, claim)) = owner else {
        assert_eq!(case, Case::LowBaseline);
        return None;
    };
    assert!(probe.claim_engine().is_err());
    let confirmed = router.stop(case == Case::IgnoreStop).await;
    if !confirmed {
        // Acknowledging unload is insufficient. Only explicit fixture
        // recovery can release the claim, and it cannot save this result.
        assert!(probe.claim_engine().is_err());
        assert!(router.stop(false).await);
    }
    drop(claim);
    assert!(probe.claim_engine().is_ok());
    stepper.watch(Watched::default());
    // The replay checks every slot ID within each burst. Neighbours
    // can reach the router in any order.
    let count = usize::from(slots);
    let expected = match case {
        Case::LowBaseline => panic!("unsafe baseline launched a router"),
        Case::LowAfterWarmup => 1,
        Case::WrongPool => 0,
        Case::CancelSecondBurst => 1 + count + 1,
        _ => 1 + 2 * count,
    };
    let requests = router.slots();
    assert_eq!(requests.len(), expected);
    if expected != 0 {
        assert_eq!(requests[0], None);
    }
    assert_eq!(confirmed, case != Case::IgnoreStop);
    if case == Case::IgnoreStop {
        assert!(
            measured.is_some(),
            "both trials must finish before the failed stop"
        );
    }
    if case == Case::CancelSecondBurst {
        assert!(cancel.is_cancelled());
    }
    if confirmed && !cancel.is_cancelled() && !stepper.budget.exhausted() {
        measured
    } else {
        None
    }
}

#[tokio::test]
async fn overlap_diagnostic_keeps_one_claim_from_launch_through_both_bursts_and_stop() {
    for shared_slots in [None, Some(2), Some(4), Some(8)] {
        let result = timeout(Duration::from_secs(20), exercise(Case::Pass, shared_slots))
            .await
            .unwrap()
            .unwrap();
        let count = usize::from(shared_slots.unwrap_or(2));
        assert_eq!(
            result.joint_decode_tokens,
            [vec![297; count], vec![297; count]]
        );
        assert_eq!(result.busy_rss_anon_peak_bytes, [Some(390_484 * 1024); 2]);
        let cards = result.busy_gpu_growth.unwrap();
        assert_eq!(cards[0].growth_mib(), 0);
        assert_eq!(cards[1].growth_mib(), 15);
    }
}

#[tokio::test]
async fn overlap_diagnostic_rejects_a_multiplied_shared_pool_before_recall() {
    let result = timeout(Duration::from_secs(20), exercise(Case::WrongPool, Some(2)))
        .await
        .unwrap();
    assert!(result.is_none());
}

#[tokio::test]
async fn overlap_diagnostic_rejects_pressure_or_overruns_through_the_final_sample() {
    for case in [
        Case::LowBaseline,
        Case::LowAfterWarmup,
        Case::FinalReserve,
        Case::FinalLimit(0),
        Case::FinalLimit(1),
    ] {
        let result = timeout(Duration::from_secs(20), exercise(case, None))
            .await
            .unwrap();
        assert!(result.is_none(), "{case:?}");
    }
}

#[tokio::test]
async fn overlap_diagnostic_cancellation_or_unconfirmed_stop_discards_the_pair() {
    for (case, shared_slots) in [
        (Case::CancelSecondBurst, None),
        (Case::IgnoreStop, None),
        (Case::CancelSecondBurst, Some(4)),
        (Case::IgnoreStop, Some(2)),
    ] {
        let result = timeout(Duration::from_secs(20), exercise(case, shared_slots))
            .await
            .unwrap();
        assert!(result.is_none(), "{case:?}, {shared_slots:?}");
    }
}
