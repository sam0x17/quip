use super::*;
use crate::capacity::{
    ProbeStepKind,
    host::{
        linux::{MemInfo, Pressure, PressureLine, Residency, VmStat},
        mac::ProcessFootprint,
    },
    probe::{
        Clock, ManualClock, Sampler,
        sample::{
            GpuSample,
            tests::{
                ENGINE, FOREIGN, GIB, GpuFrame, MIB, MacFrame, ROUTER, SELECTED, WORKER,
                linux_sampler, mac_sampler, seconds,
            },
        },
    },
};
use std::sync::Arc;

const KIB_PER_GIB: u64 = 1024 * 1024;

fn mac_sample(at: f64, free_percent: u8, swap_used: u64) -> MacSample {
    MacSample {
        at: seconds(at),
        free_percent: Some(free_percent),
        swap_used_bytes: Some(swap_used),
        engine: Some(ENGINE),
        footprint: Some(ProcessFootprint {
            current_bytes: 600 * MIB,
            lifetime_max_bytes: Some(700 * MIB),
        }),
        neighbor: Neighbor::Absent,
    }
}

/// A quiet Mac with the model unloaded, sampled over the gate's window.
fn quiet_mac() -> Vec<MacSample> {
    [0.0, 2.5, 5.0, 7.5, 10.0]
        .into_iter()
        .map(|at| mac_sample(at, 81, 2 * GIB))
        .collect()
}

fn pressure(some: f64, full: f64) -> Pressure {
    let line = |avg10| PressureLine {
        avg10,
        avg60: 0.0,
        avg300: 0.0,
        total_us: 0,
    };
    Pressure {
        some: line(some),
        full: Some(line(full)),
    }
}

fn linux_sample(at: f64) -> LinuxSample {
    LinuxSample {
        at: seconds(at),
        gpu: Some(GpuSample {
            free_mib: Some(24_066),
            utilization_percent: Some(0),
            owned: Vec::new(),
            foreign: Vec::new(),
        }),
        memory: Some(MemInfo {
            total_kib: Some(64_295_880),
            available_kib: Some(41 * KIB_PER_GIB),
            swap_total_kib: Some(41_943_036),
            swap_free_kib: Some(30_408_700),
        }),
        pressure: Some(pressure(0.0, 0.0)),
        vmstat: Some(VmStat {
            pswpin: 0,
            pswpout: 0,
        }),
        worker: None,
    }
}

/// A quiet RTX 4090 host after the production router stopped: three
/// samples over 10 seconds.
fn quiet_linux() -> Vec<LinuxSample> {
    [0.0, 5.0, 10.0].into_iter().map(linux_sample).collect()
}

fn warm() -> LoadPrediction {
    LoadPrediction::from_residency([(30_615_031_392, Residency::Resident(30_615_031_392))])
}

fn foreign(pid: u32, used_mib: Option<u64>) -> GpuProcess {
    GpuProcess {
        pid,
        name: Some("python3".into()),
        used_mib,
    }
}

#[test]
fn a_mac_start_gate_passes_and_each_condition_fails_in_isolation() {
    assert_eq!(mac_start_gate(&quiet_mac()), Ok(()));

    let gate = |change: &dyn Fn(&mut MacSample)| {
        let mut samples = quiet_mac();
        change(&mut samples[2]);
        mac_start_gate(&samples).map_err(|refusal| refusal.failures)
    };
    // The free level with the model unloaded: 50% passes, 49% fails.
    assert_eq!(gate(&|sample| sample.free_percent = Some(50)), Ok(()));
    assert_eq!(
        gate(&|sample| sample.free_percent = Some(49)),
        Err(vec![GateFailure::FreeMemory { percent: 49 }])
    );
    // qwen-pi idle with its model loaded passes; a request or a load fails.
    let idle = Neighbor::Running {
        loaded_models: 1,
        loading_models: 0,
        requests: 0,
    };
    assert_eq!(gate(&|sample| sample.neighbor = idle), Ok(()));
    let busy = Neighbor::Running {
        loaded_models: 1,
        loading_models: 0,
        requests: 1,
    };
    assert_eq!(
        gate(&|sample| sample.neighbor = busy),
        Err(vec![GateFailure::NeighborBusy(busy)])
    );
    let loading = Neighbor::Running {
        loaded_models: 0,
        loading_models: 1,
        requests: 0,
    };
    assert_eq!(
        gate(&|sample| sample.neighbor = loading),
        Err(vec![GateFailure::NeighborBusy(loading)])
    );
    assert_eq!(
        gate(&|sample| sample.neighbor = Neighbor::Unreadable),
        Err(vec![GateFailure::Unreadable(Reading::Neighbor)])
    );

    // Swap is stable when it grew at most 64 MiB over the window.
    let swap = |growth: u64| {
        let mut samples = quiet_mac();
        samples.last_mut().unwrap().swap_used_bytes = Some(2 * GIB + growth);
        mac_start_gate(&samples).map_err(|refusal| refusal.failures)
    };
    assert_eq!(swap(64 * MIB), Ok(()));
    assert_eq!(
        swap(64 * MIB + 1),
        Err(vec![GateFailure::SwapGrowing {
            bytes: 64 * MIB + 1
        }])
    );
    assert_eq!(
        gate(&|sample| sample.swap_used_bytes = None),
        Err(vec![GateFailure::Unreadable(Reading::Swap)])
    );
    assert_eq!(
        gate(&|sample| sample.free_percent = None),
        Err(vec![GateFailure::Unreadable(Reading::FreeLevel)])
    );

    // Too few samples, or too short a window.
    let samples = quiet_mac();
    assert_eq!(
        mac_start_gate(&samples[..2]).unwrap_err().failures,
        [GateFailure::TooShort {
            samples: 2,
            span: seconds(2.5),
        }]
    );
    assert!(!gate_window_complete(&samples[..4]));
    assert!(gate_window_complete(&samples));
}

#[test]
fn a_linux_start_gate_passes_and_each_condition_fails_in_isolation() {
    let gate = |change: &dyn Fn(&mut LinuxSample)| {
        let mut samples = quiet_linux();
        change(&mut samples[1]);
        linux_start_gate(&samples, ProbeTrigger::Explicit, &warm())
            .map_err(|refusal| refusal.failures)
    };
    assert_eq!(gate(&|_| {}), Ok(()));

    // No foreign compute process in any of the three samples.
    assert_eq!(
        gate(&|sample| {
            sample.gpu.as_mut().unwrap().foreign = vec![foreign(FOREIGN, Some(9_216))];
        }),
        Err(vec![GateFailure::ForeignCompute(foreign(
            FOREIGN,
            Some(9_216)
        ))])
    );
    // The probe's own processes do not count.
    assert_eq!(
        gate(&|sample| {
            sample.gpu.as_mut().unwrap().owned = vec![GpuProcess {
                pid: WORKER,
                name: None,
                used_mib: Some(454),
            }];
        }),
        Ok(())
    );
    // Utilization under 10%.
    let utilization = |percent| {
        gate(&move |sample: &mut LinuxSample| {
            sample.gpu.as_mut().unwrap().utilization_percent = Some(percent);
        })
    };
    assert_eq!(utilization(9), Ok(()));
    assert_eq!(
        utilization(10),
        Err(vec![GateFailure::Utilization { percent: 10 }])
    );
    // MemAvailable at least 16 GiB.
    let available = |kib| {
        gate(&move |sample: &mut LinuxSample| {
            sample.memory.as_mut().unwrap().available_kib = Some(kib);
        })
    };
    assert_eq!(available(16 * KIB_PER_GIB), Ok(()));
    assert_eq!(
        available(16 * KIB_PER_GIB - 1),
        Err(vec![GateFailure::HostMemory {
            available_kib: 16 * KIB_PER_GIB - 1
        }])
    );
    // Memory pressure `some avg10` under 5.
    let some =
        |avg10| gate(&move |sample: &mut LinuxSample| sample.pressure = Some(pressure(avg10, 0.0)));
    assert_eq!(some(4.99), Ok(()));
    assert_eq!(
        some(5.0),
        Err(vec![GateFailure::MemoryPressure { some_avg10: 5.0 }])
    );
    // A kernel without pressure stall information skips the condition.
    assert_eq!(gate(&|sample| sample.pressure = None), Ok(()));
    // Unreadable values fail the gate.
    assert_eq!(
        gate(&|sample| sample.gpu = None),
        Err(vec![GateFailure::Unreadable(Reading::GpuProcesses)])
    );
    assert_eq!(
        gate(&|sample| sample.gpu.as_mut().unwrap().utilization_percent = None),
        Err(vec![GateFailure::Unreadable(Reading::GpuUtilization)])
    );
    assert_eq!(
        gate(&|sample| sample.memory = None),
        Err(vec![GateFailure::Unreadable(Reading::SystemMemory)])
    );

    // Three samples over 10 seconds.
    let samples = quiet_linux();
    let short = [samples[0].clone(), samples[1].clone(), linux_sample(9.9)];
    assert_eq!(
        linux_start_gate(&short, ProbeTrigger::Explicit, &warm())
            .unwrap_err()
            .failures,
        [GateFailure::TooShort {
            samples: 3,
            span: seconds(9.9),
        }]
    );
    assert!(
        linux_start_gate(
            &[samples[0].clone(), samples[2].clone()],
            ProbeTrigger::Explicit,
            &warm()
        )
        .is_err()
    );
}

#[test]
fn an_automatic_probe_needs_ninety_percent_residency_and_counts_unknown_as_cold() {
    let samples = quiet_linux();
    let file = 30_615_031_392_u64;
    let resident = |bytes| LoadPrediction::from_residency([(file, Residency::Resident(bytes))]);
    let gate = |trigger, residency: &LoadPrediction| {
        linux_start_gate(&samples, trigger, residency).map_err(|refusal| refusal.failures)
    };
    let ninety = resident(file * 9 / 10 + 1);
    assert_eq!(ninety.resident_percent(), Some(90));
    assert_eq!(gate(ProbeTrigger::Automatic, &ninety), Ok(()));
    let cold = resident(file * 89 / 100 + 1);
    assert_eq!(
        gate(ProbeTrigger::Automatic, &cold),
        Err(vec![GateFailure::ColdWeights {
            resident_percent: Some(89),
            unknown: None,
        }])
    );
    // Without fincore, residency is unknown and counts as cold.
    let unknown =
        LoadPrediction::from_residency([(file, Residency::Unknown(ResidencyUnknown::NoTool))]);
    let refused = linux_start_gate(&samples, ProbeTrigger::Automatic, &unknown).unwrap_err();
    assert_eq!(
        refused.failures,
        [GateFailure::ColdWeights {
            resident_percent: None,
            unknown: Some(ResidencyUnknown::NoTool),
        }]
    );
    assert_eq!(
        refused.to_string(),
        "Quip cannot tell how much of the weights is in the page cache (fincore is not \
         installed); an automatic probe needs 90% so it never reads them from disk"
    );
    // No weight files, as from a tier whose files did not resolve, never
    // pass as cached.
    let none = LoadPrediction::from_residency([]);
    let refused = linux_start_gate(&samples, ProbeTrigger::Automatic, &none).unwrap_err();
    assert_eq!(
        refused.failures,
        [GateFailure::ColdWeights {
            resident_percent: None,
            unknown: None,
        }]
    );
    assert_eq!(
        refused.to_string(),
        "Quip cannot tell how much of the weights is in the page cache (no weight file was \
         measured); an automatic probe needs 90% so it never reads them from disk"
    );
    // Explicit and setup probes state the cost of a cold load and proceed.
    for trigger in [ProbeTrigger::Explicit, ProbeTrigger::Setup] {
        assert_eq!(gate(trigger, &cold), Ok(()));
        assert_eq!(gate(trigger, &unknown), Ok(()));
        assert_eq!(gate(trigger, &none), Ok(()));
    }
}

#[test]
fn a_refused_gate_lists_every_condition_once_with_its_worst_value() {
    let mut samples = quiet_linux();
    samples[0].gpu.as_mut().unwrap().foreign = vec![foreign(FOREIGN, Some(9_216))];
    samples[1].gpu.as_mut().unwrap().foreign = vec![foreign(FOREIGN + 1, None)];
    samples[1].gpu.as_mut().unwrap().utilization_percent = Some(37);
    samples[2].gpu.as_mut().unwrap().utilization_percent = Some(64);
    samples[1].memory.as_mut().unwrap().available_kib = Some(12 * KIB_PER_GIB);
    samples[2].memory.as_mut().unwrap().available_kib = Some(13 * KIB_PER_GIB);
    samples[2].pressure = Some(pressure(7.2, 0.0));
    let refused = linux_start_gate(&samples, ProbeTrigger::Explicit, &warm()).unwrap_err();
    assert_eq!(
        refused.failures,
        [
            GateFailure::ForeignCompute(foreign(FOREIGN, Some(9_216))),
            GateFailure::Utilization { percent: 64 },
            GateFailure::HostMemory {
                available_kib: 12 * KIB_PER_GIB
            },
            GateFailure::MemoryPressure { some_avg10: 7.2 },
        ]
    );
    assert_eq!(
        refused.to_string(),
        "process 61002 (python3) is using the GPU (9,216 MiB); the GPU is 64% busy; the probe \
         needs it under 10%; 12,288 MiB of system memory is available; the probe needs 16 GiB; \
         memory pressure is 7.20% (some, 10-second average); the probe needs it under 5%"
    );

    let mut samples = quiet_mac();
    samples[1].free_percent = Some(44);
    samples[3].free_percent = Some(41);
    samples[3].neighbor = Neighbor::Unreadable;
    samples[4].swap_used_bytes = None;
    let refused = mac_start_gate(&samples).unwrap_err();
    assert_eq!(
        refused.failures,
        [
            GateFailure::FreeMemory { percent: 41 },
            GateFailure::Unreadable(Reading::Neighbor),
            GateFailure::Unreadable(Reading::Swap),
        ]
    );
    assert_eq!(
        refused.to_string(),
        "41% of memory is free; the probe needs 50%; Quip could not read the qwen-pi backend's \
         status; Quip could not read swap use"
    );
}

#[test]
fn a_foreign_pid_appearing_mid_step_aborts_within_one_sample() {
    let clock = Arc::new(ManualClock::default());
    let loaded = GpuFrame {
        free_mib: Some(1_104),
        utilization_percent: Some(98),
        ..GpuFrame::idle()
    }
    .with_app(SELECTED, WORKER, Some(22_944));
    let (mut sampler, gpus, proc) = linux_sampler(&clock, loaded.clone());
    proc.process(ROUTER, ROUTER, 900, "llama-server");
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    proc.process(FOREIGN, FOREIGN, 5, "python3");
    sampler.own_group(Some(ROUTER));
    sampler.watch_worker(Some(WORKER));
    proc.worker(WORKER, 576_716, 390_484, 0);
    let appears = seconds(12.4);
    gpus.script
        .at(appears, loaded.with_app(SELECTED, FOREIGN, Some(9_216)));

    let mut watch = LinuxWatch::new(LinuxContract::V1, sampler.sample());
    let (at, abort) = loop {
        clock.advance(sampler.interval());
        if let Some(abort) = watch.observe(sampler.sample()) {
            break (clock.now(), abort);
        }
        assert!(clock.now() < seconds(60.0), "no abort");
    };
    assert!(
        at >= appears && at - appears <= sampler.interval(),
        "aborted at {at:?}"
    );
    assert_eq!(
        abort,
        Abort::ForeignCompute(GpuProcess {
            pid: FOREIGN,
            name: Some("python3".into()),
            used_mib: Some(9_216),
        })
    );
    assert_eq!(abort.action(), AbortAction::StopEngine);
    assert_eq!(abort.outcome(), ProbeStepOutcome::ForeignWorkload);
    assert_eq!(
        abort.to_string(),
        "process 61002 (python3) started using the GPU (9,216 MiB)"
    );
}

#[test]
fn swap_out_of_three_to_five_gib_during_a_cold_load_with_memory_available_does_not_abort() {
    for gib in [3, 5] {
        let clock = Arc::new(ManualClock::default());
        let (mut sampler, _gpus, proc) = linux_sampler(&clock, GpuFrame::idle());
        // MemAvailable stays above 37 GiB, as in the qualification.
        proc.meminfo(37 * KIB_PER_GIB + 512 * 1024);
        proc.pressure(2.1, 0.3);
        let mut watch = LinuxWatch::new(LinuxContract::V1, sampler.sample());
        // A 71-second cold load pushes `gib` GiB of 4 KiB pages out and
        // brings a few back.
        let pages = gib * GIB / 4096;
        for second in 1..=71_u64 {
            clock.advance(sampler.interval());
            proc.vmstat(second * 40, pages * second / 71);
            assert_eq!(
                watch.observe(sampler.sample()),
                None,
                "{gib} GiB at {second} s"
            );
        }
        let summary = watch.summary();
        assert_eq!(summary.swap_out_pages, Some(pages));
        assert_eq!(summary.swap_in_pages, Some(71 * 40));
        assert_eq!(
            summary.available_kib.map(|available| available.min),
            Some(37 * KIB_PER_GIB + 512 * 1024)
        );
        assert_eq!(summary.some_avg10_max, Some(2.1));
        assert_eq!(summary.full_avg10_max, Some(0.3));
    }
}

fn swapping_in(rates: &[u64]) -> Vec<LinuxSample> {
    let mut pswpin = 0;
    let mut samples = vec![linux_sample(0.0)];
    for (second, rate) in rates.iter().enumerate() {
        pswpin += rate;
        let mut sample = linux_sample(second as f64 + 1.0);
        sample.vmstat = Some(VmStat { pswpin, pswpout: 0 });
        samples.push(sample);
    }
    samples
}

#[test]
fn swap_in_above_2048_pages_a_second_for_ten_seconds_aborts() {
    let contract = LinuxContract::V1;
    // Nine seconds is not yet sustained; the tenth aborts.
    let samples = swapping_in(&[2_100; 10]);
    assert_eq!(linux_abort(&contract, &samples[..10]), None);
    assert_eq!(
        linux_abort(&contract, &samples),
        Some(Abort::SwapIn {
            pages_per_second: 2_100
        })
    );
    // Exactly 2,048 pages a second is not above the limit.
    assert_eq!(linux_abort(&contract, &swapping_in(&[2_048; 30])), None);
    // A quiet second restarts the window.
    let mut rates = vec![9_000; 4];
    rates.push(100);
    rates.extend([2_500; 10]);
    let samples = swapping_in(&rates);
    assert_eq!(linux_abort(&contract, &samples[..samples.len() - 1]), None);
    assert_eq!(
        linux_abort(&contract, &samples),
        Some(Abort::SwapIn {
            pages_per_second: 2_500
        })
    );
    // A sample without swap counters ends the window.
    let mut samples = swapping_in(&[3_000; 12]);
    samples[6].vmstat = None;
    assert_eq!(linux_abort(&contract, &samples), None);

    // The watch keeps enough samples to see the whole window.
    let samples = swapping_in(&[2_100; 20]);
    let mut watch = LinuxWatch::new(contract, samples[0].clone());
    let aborted: Vec<_> = samples[1..]
        .iter()
        .map(|sample| watch.observe(sample.clone()).is_some())
        .collect();
    assert_eq!(aborted.iter().position(|aborted| *aborted), Some(9));
    let abort = Abort::SwapIn {
        pages_per_second: 2_100,
    };
    assert_eq!(abort.outcome(), ProbeStepOutcome::SwapThrash);
    assert_eq!(abort.action(), AbortAction::CancelRequest);
    assert_eq!(
        abort.to_string(),
        "the host swapped in at least 2,100 pages a second for 10 seconds"
    );
}

#[test]
fn memory_pressure_full_over_five_aborts() {
    let contract = LinuxContract::V1;
    let with_full = |full| {
        let mut sample = linux_sample(1.0);
        sample.pressure = Some(pressure(30.0, full));
        linux_abort(&contract, &[linux_sample(0.0), sample])
    };
    // `some` alone never aborts a step.
    assert_eq!(with_full(5.0), None);
    assert_eq!(
        with_full(5.01),
        Some(Abort::MemoryPressure { full_avg10: 5.01 })
    );
    let abort = with_full(12.5).unwrap();
    assert_eq!(abort.outcome(), ProbeStepOutcome::SwapThrash);
    assert_eq!(
        abort.to_string(),
        "memory pressure reached 12.50% (full, 10-second average), over 5%"
    );
    // A kernel without a `full` line skips the rule.
    let mut sample = linux_sample(1.0);
    sample.pressure.as_mut().unwrap().full = None;
    assert_eq!(linux_abort(&contract, &[sample]), None);
}

#[test]
fn gpu_free_memory_under_the_reserve_and_available_memory_under_8_gib_abort() {
    let contract = LinuxContract::V1;
    assert_eq!(contract.reserve_mib, 1_024);
    let free = |mib| {
        let mut sample = linux_sample(1.0);
        sample.gpu.as_mut().unwrap().free_mib = Some(mib);
        linux_abort(&contract, &[sample])
    };
    assert_eq!(free(1_024), None);
    // 188,416 tokens left 1,014 MiB free in the qualification.
    let abort = free(1_014).unwrap();
    assert_eq!(
        abort,
        Abort::GpuReserve {
            free_mib: 1_014,
            reserve_mib: 1_024
        }
    );
    assert_eq!(abort.outcome(), ProbeStepOutcome::ReserveShort);
    assert_eq!(
        abort.to_string(),
        "the GPU has 1,014 MiB free, under the 1,024 MiB reserve"
    );
    let available = |kib| {
        let mut sample = linux_sample(1.0);
        sample.memory.as_mut().unwrap().available_kib = Some(kib);
        linux_abort(&contract, &[sample])
    };
    assert_eq!(available(8 * KIB_PER_GIB), None);
    assert_eq!(
        available(8 * KIB_PER_GIB - 1),
        Some(Abort::HostMemory {
            available_kib: 8 * KIB_PER_GIB - 1
        })
    );
    // A foreign process outranks every other reason.
    let mut sample = linux_sample(1.0);
    sample.gpu.as_mut().unwrap().free_mib = Some(12);
    sample.gpu.as_mut().unwrap().foreign = vec![foreign(FOREIGN, None)];
    assert_eq!(
        linux_abort(&contract, &[sample]),
        Some(Abort::ForeignCompute(foreign(FOREIGN, None)))
    );
}

#[test]
fn a_mac_step_aborts_when_free_memory_falls_under_12_percent_or_the_footprint_passes_b() {
    let budget = 88 * GIB;
    let contract = MacContract {
        budget_bytes: budget,
    };
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, mac) = mac_sampler(
        &clock,
        MacFrame::new(81, 2 * GIB).with_footprint(62 * GIB, 63 * GIB),
    );
    let mut watch = MacWatch::new(contract, sampler.sample());
    let mut step = |frame: MacFrame| {
        clock.advance(sampler.interval());
        mac.0.change(|current| *current = frame.clone());
        watch.observe(sampler.sample())
    };
    assert_eq!(
        step(MacFrame::new(12, 2 * GIB).with_footprint(80 * GIB, 80 * GIB)),
        None
    );
    assert_eq!(
        step(MacFrame::new(11, 2 * GIB).with_footprint(81 * GIB, 81 * GIB)),
        Some(Abort::FreeMemory { percent: 11 })
    );

    // The lifetime maximum catches a spike over B between two samples.
    let (mut sampler, mac) = mac_sampler(
        &clock,
        MacFrame::new(60, 2 * GIB).with_footprint(62 * GIB, 63 * GIB),
    );
    let mut watch = MacWatch::new(contract, sampler.sample());
    clock.advance(sampler.interval());
    mac.0
        .change(|frame| *frame = frame.clone().with_footprint(80 * GIB, budget));
    assert_eq!(watch.observe(sampler.sample()), None);
    clock.advance(sampler.interval());
    mac.0
        .change(|frame| *frame = frame.clone().with_footprint(80 * GIB, budget + 1));
    let abort = watch.observe(sampler.sample()).unwrap();
    assert_eq!(
        abort,
        Abort::Footprint {
            bytes: budget + 1,
            budget_bytes: budget,
            source: PeakSource::LifetimeMaximum,
        }
    );
    assert_eq!(abort.outcome(), ProbeStepOutcome::ReserveShort);
    assert_eq!(abort.action(), AbortAction::CancelRequest);
    assert_eq!(
        abort.to_string(),
        "the probe engine used 90,113 MiB, over its 90,112 MiB budget"
    );

    // Without a lifetime maximum, a sampled footprint over B aborts.
    let (mut sampler, mac) = mac_sampler(
        &clock,
        MacFrame::new(60, 2 * GIB).with_footprint(62 * GIB, 0),
    );
    let mut watch = MacWatch::new(contract, sampler.sample());
    clock.advance(sampler.interval());
    mac.0
        .change(|frame| *frame = frame.clone().with_footprint(89 * GIB, 0));
    assert_eq!(
        watch.observe(sampler.sample()),
        Some(Abort::Footprint {
            bytes: 89 * GIB,
            budget_bytes: budget,
            source: PeakSource::Sampled,
        })
    );
}

#[test]
fn a_mac_step_aborts_on_swap_growth_over_1_gib_or_a_neighbor_loading_a_model() {
    let contract = MacContract {
        budget_bytes: 88 * GIB,
    };
    let baseline = mac_sample(0.0, 70, 2 * GIB);
    let judge = |latest: MacSample| mac_abort(&contract, &baseline, None, &[latest]);
    assert_eq!(judge(mac_sample(1.0, 70, 3 * GIB)), None);
    assert_eq!(
        judge(mac_sample(1.0, 70, 3 * GIB + 1)),
        Some(Abort::SwapGrowth { bytes: GIB + 1 })
    );
    assert_eq!(
        Abort::SwapGrowth { bytes: GIB + 1 }.outcome(),
        ProbeStepOutcome::SwapThrash
    );

    let neighbor = |loaded_models, loading_models, requests| {
        let mut sample = mac_sample(1.0, 70, 2 * GIB);
        sample.neighbor = Neighbor::Running {
            loaded_models,
            loading_models,
            requests,
        };
        judge(sample)
    };
    // A request to qwen-pi's loaded model is not a load; the free level
    // judges its memory.
    let mut baseline = mac_sample(0.0, 70, 2 * GIB);
    baseline.neighbor = Neighbor::Running {
        loaded_models: 1,
        loading_models: 0,
        requests: 0,
    };
    let latest = |neighbor| {
        let mut sample = mac_sample(1.0, 70, 2 * GIB);
        sample.neighbor = neighbor;
        mac_abort(&contract, &baseline, None, &[sample])
    };
    let busy = Neighbor::Running {
        loaded_models: 1,
        loading_models: 0,
        requests: 3,
    };
    assert_eq!(latest(busy), None);
    let second = Neighbor::Running {
        loaded_models: 2,
        loading_models: 0,
        requests: 0,
    };
    assert_eq!(latest(second), Some(Abort::NeighborLoading(second)));
    // From an absent neighbour, a load or a loaded model aborts.
    assert_eq!(
        neighbor(0, 1, 0),
        Some(Abort::NeighborLoading(Neighbor::Running {
            loaded_models: 0,
            loading_models: 1,
            requests: 0,
        }))
    );
    assert!(matches!(neighbor(1, 0, 0), Some(Abort::NeighborLoading(_))));
    assert_eq!(
        Abort::NeighborLoading(second).outcome(),
        ProbeStepOutcome::ForeignWorkload
    );
}

#[test]
fn a_value_unreadable_in_two_samples_in_a_row_aborts_and_one_miss_does_not() {
    let contract = MacContract {
        budget_bytes: 88 * GIB,
    };
    let baseline = mac_sample(0.0, 70, 2 * GIB);
    let mac_missing = |reading: Reading, change: fn(&mut MacSample)| {
        let mut missing = mac_sample(1.0, 70, 2 * GIB);
        change(&mut missing);
        let mut again = missing.clone();
        again.at = seconds(1.25);
        let readable = mac_sample(1.5, 70, 2 * GIB);
        assert_eq!(
            mac_abort(
                &contract,
                &baseline,
                None,
                &[baseline.clone(), missing.clone()]
            ),
            None
        );
        assert_eq!(
            mac_abort(
                &contract,
                &baseline,
                None,
                &[missing.clone(), readable, missing.clone()]
            ),
            None
        );
        assert_eq!(
            mac_abort(
                &contract,
                &baseline,
                None,
                &[baseline.clone(), missing, again]
            ),
            Some(Abort::Unreadable(reading))
        );
    };
    mac_missing(Reading::FreeLevel, |sample| sample.free_percent = None);
    mac_missing(Reading::Swap, |sample| sample.swap_used_bytes = None);
    mac_missing(Reading::Footprint, |sample| sample.footprint = None);
    mac_missing(Reading::Neighbor, |sample| {
        sample.neighbor = Neighbor::Unreadable
    });
    // Without an engine, a footprint is not missing.
    let mut idle = mac_sample(1.0, 70, 2 * GIB);
    (idle.engine, idle.footprint) = (None, None);
    assert_eq!(
        mac_abort(&contract, &baseline, None, &[idle.clone(), idle]),
        None
    );

    let linux_missing = |reading: Reading, change: fn(&mut LinuxSample)| {
        let mut missing = linux_sample(1.0);
        change(&mut missing);
        let mut again = missing.clone();
        again.at = seconds(2.0);
        let contract = LinuxContract::V1;
        assert_eq!(
            linux_abort(&contract, &[linux_sample(0.0), missing.clone()]),
            None
        );
        let abort = linux_abort(&contract, &[linux_sample(0.0), missing, again]);
        assert_eq!(abort, Some(Abort::Unreadable(reading)));
        assert_eq!(abort.unwrap().outcome(), ProbeStepOutcome::Error);
    };
    linux_missing(Reading::GpuProcesses, |sample| sample.gpu = None);
    linux_missing(Reading::GpuMemory, |sample| {
        sample.gpu.as_mut().unwrap().free_mib = None
    });
    linux_missing(Reading::SystemMemory, |sample| sample.memory = None);
    linux_missing(Reading::SwapCounters, |sample| sample.vmstat = None);

    // The two nvidia-smi queries fail on alternate samples: the compute
    // processes on even seconds and the usage on odd ones. Free GPU memory
    // is unknown in both, so the step stops at the second sample.
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, gpus, _proc) = linux_sampler(&clock, GpuFrame::idle());
    let mut watch = LinuxWatch::new(LinuxContract::V1, sampler.sample());
    let mut aborts = Vec::new();
    for second in 1..=4_u64 {
        clock.advance(sampler.interval());
        gpus.script.change(|frame| {
            frame.apps_fail = second % 2 == 0;
            frame.usage_fail = second % 2 == 1;
        });
        aborts.push(watch.observe(sampler.sample()));
    }
    assert_eq!(aborts[0], None);
    assert_eq!(aborts[1], Some(Abort::Unreadable(Reading::GpuMemory)));
    assert_eq!(
        Abort::Unreadable(Reading::GpuProcesses).to_string(),
        "Quip could not read the GPU's compute processes in 2 samples in a row"
    );
}

#[test]
fn after_a_cancel_the_engine_is_stopped_only_while_its_memory_keeps_rising() {
    let contract = MacContract {
        budget_bytes: 88 * GIB,
    };
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, mac) = mac_sampler(
        &clock,
        MacFrame::new(13, 2 * GIB).with_footprint(80 * GIB, 80 * GIB),
    );
    let mut watch = MacWatch::new(contract, sampler.sample());
    clock.advance(sampler.interval());
    mac.0.change(|frame| frame.free_level = Some("11".into()));
    assert_eq!(
        watch.observe(sampler.sample()).map(|abort| abort.action()),
        Some(AbortAction::CancelRequest)
    );
    let cancelled = clock.now();
    // The prefill goes on after the cancel for 2 seconds.
    for step in 1..=8_u64 {
        clock.advance(sampler.interval());
        mac.0.change(|frame| {
            *frame = frame
                .clone()
                .with_footprint((80 + step) * GIB, (80 + step) * GIB)
        });
        watch.observe(sampler.sample());
        assert_eq!(watch.keeps_rising(cancelled), step == 8, "step {step}");
    }
    // Once the footprint holds still for 2 seconds, it no longer rises.
    for _ in 0..8 {
        clock.advance(sampler.interval());
        watch.observe(sampler.sample());
    }
    assert!(!watch.keeps_rising(cancelled));

    // On Linux, the worker's resident memory decides.
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, _gpus, proc) = linux_sampler(&clock, GpuFrame::idle());
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    proc.worker(WORKER, 1_000_000, 400_000, 0);
    sampler.own_group(Some(ROUTER));
    sampler.watch_worker(Some(WORKER));
    let mut watch = LinuxWatch::new(LinuxContract::V1, sampler.sample());
    let cancelled = clock.now();
    for second in 1..=2_u64 {
        clock.advance(sampler.interval());
        proc.worker(WORKER, 1_000_000 + second * 500_000, 400_000, second * GIB);
        watch.observe(sampler.sample());
    }
    assert!(watch.keeps_rising(cancelled));
    assert!(!watch.keeps_rising(clock.now()));
}

#[test]
fn the_mac_budget_keeps_the_os_reserve_and_12_percent_beside_other_use() {
    let total = 128 * GIB;
    let engine = 600 * MIB;
    let os_term = total - 16 * GIB - total / 20;
    // A busy desktop: 19% in use at the start, so the 12% reserve binds.
    let busy = mac_probe_budget(total, 81, engine);
    let used = total * 19 / 100;
    assert_eq!(busy.others_bytes, used - engine);
    assert_eq!(busy.bytes, total * 88 / 100 - (used - engine));
    assert_eq!(busy.bytes, 95_462_023_496);
    assert!(busy.bytes < os_term);
    // A quiet desktop: the OS reserve and the 5% margin bind.
    let quiet = mac_probe_budget(total, 96, engine);
    assert_eq!(quiet.bytes, os_term);
    // Other use above 88% leaves no budget, and an engine larger than the
    // memory in use leaves no others.
    assert_eq!(mac_probe_budget(total, 5, 0).bytes, 0);
    assert_eq!(mac_probe_budget(total, 99, 4 * GIB).others_bytes, 0);
    assert_eq!(
        mac_probe_budget(total, 200, 0),
        mac_probe_budget(total, 100, 0)
    );
}

#[test]
fn step_summaries_keep_minima_maxima_and_swap_for_the_report() {
    let contract = MacContract {
        budget_bytes: 88 * GIB,
    };
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, mac) = mac_sampler(
        &clock,
        MacFrame::new(70, 2 * GIB).with_footprint(62 * GIB, 63 * GIB),
    );
    let mut watch = MacWatch::new(contract, sampler.sample());
    for (free, current, lifetime) in [(40, 80, 84), (14, 85, 86), (30, 70, 86)] {
        clock.advance(sampler.interval());
        mac.0.change(|frame| {
            *frame = MacFrame::new(free, 2 * GIB + 100 * MIB)
                .with_footprint(current * GIB, lifetime * GIB)
        });
        assert_eq!(watch.observe(sampler.sample()), None);
    }
    let summary = watch.summary();
    assert_eq!(
        summary.peak,
        Some(Peak {
            bytes: 86 * GIB,
            source: PeakSource::LifetimeMaximum,
        })
    );
    assert_eq!(watch.peak(), summary.peak);
    assert_eq!(
        summary
            .free_percent
            .map(|free| (free.start, free.min, free.end)),
        Some((70, 14, 30))
    );
    assert_eq!(
        summary.footprint.map(|footprint| footprint.max),
        Some(85 * GIB)
    );
    assert_eq!(
        summary.swap_used.map(|swap| swap.end - swap.start),
        Some(100 * MIB)
    );
    let mut step = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Passed);
    summary.record(&mut step);
    assert_eq!(
        (step.peak_bytes, step.min_free_percent),
        (Some(86 * GIB), Some(14))
    );

    let clock = Arc::new(ManualClock::default());
    let (mut sampler, gpus, proc) = linux_sampler(&clock, GpuFrame::idle());
    proc.process(ROUTER, ROUTER, 900, "llama-server");
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    sampler.own_group(Some(ROUTER));
    let mut watch = LinuxWatch::new(LinuxContract::V1, sampler.sample());
    gpus.script.change(|frame| {
        *frame = GpuFrame {
            free_mib: Some(1_104),
            ..GpuFrame::idle()
        }
        .with_app(SELECTED, WORKER, Some(22_944))
    });
    proc.worker(WORKER, 576_716, 390_484, 18_534_510_592);
    sampler.watch_worker(Some(WORKER));
    proc.vmstat(120, 1_310_720);
    clock.advance(sampler.interval());
    assert_eq!(watch.observe(sampler.sample()), None);
    let summary = watch.summary();
    assert_eq!(
        summary.gpu_free_mib.map(|free| (free.start, free.min)),
        Some((24_066, 1_104))
    );
    assert_eq!(
        (summary.swap_in_pages, summary.swap_out_pages),
        (Some(120), Some(1_310_720))
    );
    assert_eq!(summary.worker_read_bytes, Some(18_534_510_592));
    assert_eq!(
        summary.worker_rss_file.map(|rss| rss.max),
        Some(576_716 * 1024)
    );
}
