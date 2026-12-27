//! Exercise a dedicated fake router under the Linux probe contract. This
//! path cannot publish a validation or alter an ordinary probe's launch.

use super::*;
use crate::{
    capacity::{
        host::linux::{MemInfo, VmStat},
        probe::{
            ManualClock, ProbeCancel, ProbeTrigger, Sampler, overlap::Diagnostic,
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
    CancelSecondBurst,
    FinalLimit(usize),
    FinalReserve,
    IgnoreStop,
}

struct Readings {
    clock: Arc<ManualClock>,
    case: Case,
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
            for (card, limit) in cards.iter_mut().zip(LIMITS) {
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
                    cards[index].owned[0].used_mib = Some(LIMITS[index].unwrap() + 1);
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

async fn exercise(case: Case) -> Option<Diagnostic> {
    let target = LlamaOracle::diagnostic_target();
    let root = tempfile::tempdir().unwrap();
    let lease = std::fs::File::create(root.path().join("engine.lock")).unwrap();
    let probe = ProbeGenerations::create(root.path(), lease, target.run_id).unwrap();
    let clock = Arc::new(ManualClock::default());
    let sampler = Arc::new(Mutex::new(Readings {
        clock: clock.clone(),
        watched: Watched::default(),
        finished: false,
        case,
    }));
    let cancel = ProbeCancel::new();
    let stepper = Stepper::new(
        sampler.clone(),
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
        let (started, router) = LlamaOracle::start_fake_diagnostic(LIMITS).await;
        owner = Some((router, claim));
        stepper.watch(started.processes);
        started
    };
    let started = stepper.step(&mut watch, launch).await;
    let measured = async {
        let Stepped::Done(mut started) = started else {
            return None;
        };
        let Stepped::Done(Ok(loaded)) = stepper.step(&mut watch, started.session.load()).await
        else {
            return None;
        };
        let (pid, start) = started.session.loaded_worker()?;
        if pid == 0
            || start == 0
            || loaded.worker_pid != Some(pid)
            || !loaded.warmup.passed()
            || loaded.placement?.verdict != PlacementVerdict::Full
            || loaded.effective_context_tokens
                != Some(target.backend_window * u64::from(target.shape.sequences()))
        {
            return None;
        }
        started.processes.worker = Some(pid);
        stepper.watch_loaded(started.processes, Some((pid, start)));
        if watch.observe(stepper.sample().await).is_some() {
            return None;
        }
        let router = &owner.as_ref()?.0;
        let interrupt = (case == Case::CancelSecondBurst).then_some(&cancel);
        let pair = async {
            let session = started.session;
            let work = session
                .oracle
                .measure_overlap(target, &session.spec, &cancel);
            let (result, ()) = tokio::join!(work, router.replay(interrupt));
            sampler.lock().unwrap().finished = true;
            result
        };
        let Stepped::Done(Ok(result)) = stepper.step(&mut watch, pair).await else {
            return None;
        };
        result
    }
    .await;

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
    let expected = match case {
        Case::LowBaseline => panic!("unsafe baseline launched a router"),
        Case::LowAfterWarmup => 1,
        Case::CancelSecondBurst => 4,
        _ => 5,
    };
    assert_eq!(
        router.slots(),
        [None, Some(0), Some(1), Some(0), Some(1)][..expected]
    );
    assert_eq!(confirmed, case != Case::IgnoreStop);
    if confirmed && !cancel.is_cancelled() && !stepper.budget.exhausted() {
        measured
    } else {
        None
    }
}

#[tokio::test]
async fn overlap_diagnostic_keeps_one_claim_from_launch_through_both_bursts_and_stop() {
    let result = timeout(Duration::from_secs(20), exercise(Case::Pass))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.joint_decode_tokens, [vec![297, 297], vec![297, 297]]);
    assert_eq!(result.busy_gpu_growth.unwrap()[1].growth_mib(), 15);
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
        let result = timeout(Duration::from_secs(20), exercise(case))
            .await
            .unwrap();
        assert!(result.is_none(), "{case:?}");
    }
}

#[tokio::test]
async fn overlap_diagnostic_cancellation_or_unconfirmed_stop_discards_the_pair() {
    for case in [Case::CancelSecondBurst, Case::IgnoreStop] {
        let result = timeout(Duration::from_secs(20), exercise(case))
            .await
            .unwrap();
        assert!(result.is_none(), "{case:?}");
    }
}
