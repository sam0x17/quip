use super::*;
use crate::{
    capacity::plan::split::{PIPELINE_MODE, PipelineMode},
    capacity::probe::{Calibration, Markers, ProbeImage, ProbeSession, RecallSession, RecallSpec},
    engine::llama::{
        GpuList, engine_lease,
        fake_router::{
            FakeGpu, FakeProc, FakeRouter, KEY, LoadScript, ROUTER_PID, RecallScript, WORKER_MIB,
            memory, q3_layout, split_loads_in, split_memory, split_shares,
        },
        gpu::{ComputeApp, DeviceState},
        placement::Expectation,
        tests::{FIXTURE_GPUS, device, fixture, listing, private_temp, two_gpus, unreadable_gpu},
    },
};
use quip_models::vision::ImageTokenProfile;
use quip_types::ToolDefinition;
use std::{fs, os::unix::fs::DirBuilderExt, path::Path};

mod diagnostic;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod launcher;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(crate) use launcher::{DedicatedFixture, PendingPair};

const EXPECTED: WeightPlacement = WeightPlacement {
    gpu_bytes: 17_157_345_792,
    host_bytes: 29_715_747_712 - 17_644_137_984,
    projector_bytes: 899_263_424,
};
const FULL_RSS_KIB: u64 = 576_716;
const SPILLED_RSS_KIB: u64 = 16_462_643;

/// The probe's generations under the engine lease on `state`. A parallel
/// test may fork while an engine this test dropped still had the lease
/// open, and such a child holds it until it execs, so the lease is retried
/// for up to a second.
fn probe_generations(state: &Path, run: &str) -> ProbeGenerations {
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let lease = loop {
        match engine_lease(state) {
            Ok(lease) => break lease,
            Err(LlamaError::PreviousEngineAlive) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("could not take the engine lease: {error}"),
        }
    };
    ProbeGenerations::create(state, lease, run).unwrap()
}

/// A new private generation directory in `probe`.
fn generation(probe: &ProbeGenerations) -> PathBuf {
    let path = probe.next_generation();
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path
}

#[test]
fn the_probe_router_runs_the_production_preset_with_the_memory_margin_under_the_lease() {
    assert_eq!(
        ROUTER_ARGUMENTS,
        [
            "--models-memory-margin",
            &PROBE_MEMORY_MARGIN_MIB.to_string()
        ]
    );
    let root = private_temp();
    let mut config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    let state = config.working_directory.parent().unwrap().to_owned();
    let gpu = device(unreadable_gpu());
    let production = config.prepare_blocking(Some(&gpu)).unwrap();
    let production_preset =
        fs::read_to_string(config.working_directory.join("models.ini")).unwrap();
    let production_arguments: Vec<_> = production
        .command
        .as_std()
        .get_args()
        .map(|argument| argument.to_owned())
        .collect();
    let production_digest = production.preset_digest.clone();
    drop(production);

    let probe = probe_generations(&state, "run-1");
    config.working_directory = generation(&probe);
    let Prepared {
        command,
        lease_directory,
        preset_digest,
        ..
    } = config
        .prepare_as(Some(&gpu), Launch::Probe(ProbePreset::new(&probe).unwrap()))
        .unwrap();
    // The production preset, placement keys included, and production's
    // router arguments with the memory margin added.
    assert_eq!(
        fs::read_to_string(config.working_directory.join("models.ini")).unwrap(),
        production_preset
    );
    assert!(production_preset.contains("device = CUDA0\nn-gpu-layers = all\nfit = off\n"));
    assert!(production_preset.contains("ctx-size = 4096\n"));
    assert!(!production_preset.contains("fit-target"));
    let arguments: Vec<_> = command
        .as_std()
        .get_args()
        .map(|argument| argument.to_owned())
        .collect();
    assert_eq!(
        arguments,
        [
            production_arguments.clone(),
            vec!["--models-memory-margin".into(), "1024".into()]
        ]
        .concat()
    );
    assert!(
        !production_arguments
            .iter()
            .any(|argument| argument == "--models-memory-margin")
    );
    assert!(command.as_std().get_envs().any(|variable| variable
        == (
            std::ffi::OsStr::new("CUDA_VISIBLE_DEVICES"),
            Some(std::ffi::OsStr::new(gpu.gpus[0].uuid.as_str()))
        )));
    assert_eq!(preset_digest, production_digest);
    assert_eq!(lease_directory, state.canonicalize().unwrap());
    // The probe holds the engine lease; no lease file appears in its
    // directory, and production cannot start.
    assert!(!probe.directory().join("engine.lock").exists());
    assert!(matches!(
        engine_lease(&state),
        Err(LlamaError::PreviousEngineAlive)
    ));
    drop(command);

    // A probe generation outside the probe's directory is refused.
    config.working_directory = directory_in(&state, "generation-stray");
    assert!(matches!(
        config.prepare_as(Some(&gpu), Launch::Probe(ProbePreset::new(&probe).unwrap())),
        Err(LlamaError::Invalid(_))
    ));
    let probe_directory = probe.directory().to_owned();
    probe.finish().unwrap();
    assert!(!probe_directory.exists());
}

fn directory_in(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path
}

/// The probe's worker allocates what production's does, since the router
/// keeps `--models-memory-margin` from its worker, so the two share the key
/// of the VRAM records and a probe's measurement applies to production.
#[test]
fn the_probe_router_s_vram_key_is_production_s() {
    let digest = |probe: bool| {
        let root = private_temp();
        let mut config = fixture(root.path());
        fs::write(&config.executable, []).unwrap();
        let gpu = device(unreadable_gpu());
        if !probe {
            return config.prepare_blocking(Some(&gpu)).unwrap().preset_digest;
        }
        let state = config.working_directory.parent().unwrap().to_owned();
        let generations = probe_generations(&state, "digest");
        config.working_directory = generation(&generations);
        config
            .prepare_as(
                Some(&gpu),
                Launch::Probe(ProbePreset::new(&generations).unwrap()),
            )
            .unwrap()
            .preset_digest
    };
    assert_eq!(digest(true), digest(false));
    assert_eq!(digest(true).len(), 64);
}

#[test]
fn cpu_projector_trial_stages_the_same_worker_for_probe_and_dispatch() {
    let root = private_temp();
    let mut config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    config.allow_partial_offload = true;
    config.context_tokens = 1_048_576;
    config.output_tokens = 32_768;
    config.kv_cache = crate::capacity::elastic::KvCache::Q8;
    config.model_id = "qwen4-abliterated".into();
    let gpu = device(unreadable_gpu());
    let state = config.working_directory.parent().unwrap().to_owned();
    let staged = config.prepare_blocking(Some(&gpu)).unwrap().preset_digest;
    let text = fs::read_to_string(config.working_directory.join("models.ini")).unwrap();
    assert!(text.contains("ctx-size = 1048576\npredict = 32768\n"));
    assert!(text.ends_with(
        "flash-attn = on\nmmproj-offload = off\nbatch-size = 1920\nubatch-size = 640\n"
    ));
    let probe = probe_generations(&state, "cpu-projector");
    config.working_directory = generation(&probe);
    let measured = config
        .prepare_as(Some(&gpu), Launch::Probe(ProbePreset::new(&probe).unwrap()))
        .unwrap();
    assert_eq!(staged, measured.preset_digest);
    assert_eq!(
        text,
        fs::read_to_string(config.working_directory.join("models.ini")).unwrap()
    );
    drop(measured);
    probe.finish().unwrap();
}

/// The router's priority reaches every process of its group, including a
/// child it started before the change. Children start at the test runner's
/// own priority; under `nice -n 19` the change cannot be seen, and the test
/// says so instead of failing.
#[test]
fn the_probe_router_s_process_group_runs_at_nice_19() {
    use std::{io::BufRead, os::unix::process::CommandExt, process::Stdio};
    let runner = rustix::process::getpriority_process(None).unwrap();
    let mut router = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 30 & echo $!; wait"])
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(router.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let worker = Pid::from_raw(line.trim().parse().unwrap()).unwrap();
    let group = Pid::from_raw(router.id() as i32).unwrap();
    assert_eq!(
        rustix::process::getpriority_process(Some(worker)).unwrap(),
        runner
    );
    if runner >= PROBE_NICE {
        eprintln!(
            "the tests run at nice {runner}, so lowering the group to {PROBE_NICE} changes nothing \
             this test can see"
        );
    }

    lower_priority(router.id()).unwrap();

    // macOS answers 0 for a process group's priority; Linux answers the
    // group's highest priority, which is now 19 too.
    #[cfg(target_os = "linux")]
    assert_eq!(
        rustix::process::getpriority_pgrp(Some(group)).unwrap(),
        PROBE_NICE
    );
    assert_eq!(rustix::process::getpgid(Some(worker)).unwrap(), group);
    assert_eq!(
        rustix::process::getpriority_process(Some(group)).unwrap(),
        PROBE_NICE
    );
    assert_eq!(
        rustix::process::getpriority_process(Some(worker)).unwrap(),
        PROBE_NICE
    );
    kill_process_group(group, Signal::KILL).unwrap();
    router.wait().unwrap();
}

async fn wait_for_exit(pid: Pid) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !exited(pid).unwrap() {
        assert!(Instant::now() < deadline, "the child did not exit");
        sleep(Duration::from_millis(10)).await;
    }
}

/// A child that has exited stays unreaped while the stop checks it, so its
/// process ID, and its group's, stay reserved.
#[tokio::test]
async fn an_exited_router_stays_unreaped_until_the_stop_reaps_it() {
    use std::process::Stdio;
    let mut child = tokio::process::Command::new("/bin/sh")
        .args(["-c", "exit 3"])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let pid = Pid::from_raw(child.id().unwrap() as i32).unwrap();
    wait_for_exit(pid).await;
    assert!(exited(pid).unwrap(), "checking does not reap");
    assert!(child.id().is_some());
    assert_eq!(child.wait().await.unwrap().code(), Some(3));
    assert!(child.id().is_none());
}

#[test]
fn process_state_reads_the_state_and_group_after_the_command_name() {
    assert_eq!(
        process_state("4242 (llama (server) x) S 1 4200 4200 0 -1 4194560 0 0"),
        Some((true, 4200))
    );
    assert_eq!(
        process_state("17 (sleep) Z 4242 4200 4200 0 -1 0 0 0 0 0 0 0 0 0 20 0 1"),
        Some((false, 4200))
    );
    assert_eq!(process_state("17 (sleep"), None);
    assert_eq!(process_state("17 (sleep) R 1 x"), None);
}

#[test]
fn a_reaped_group_member_is_confirmed_after_a_failed_status_read() {
    use rustix::io::Errno;
    let group = Pid::from_raw(4200).unwrap();
    assert_eq!(observed_group(Ok(0)).unwrap(), None);
    assert!(observed_group(Ok(-1)).is_err());
    assert_eq!(observed_group(Ok(4200)).unwrap(), Some(group));
    let present = || observed_group(Ok(4200));
    let gone = || observed_group(Err(Errno::SRCH.into()));
    let denied = || observed_group(Err(Errno::PERM.into()));
    for line in ["17 (worker) X 1 -1", "17 (worker) Z 1 -1", ""] {
        let stat = || Ok(line.as_bytes().to_vec());
        assert!(!member_running(group, stat(), gone).unwrap());
        assert!(!member_running(group, stat(), || observed_group(Ok(4201))).unwrap());
        assert!(member_running(group, stat(), present).is_err());
        assert!(member_running(group, stat(), denied).is_err());
    }
    let missing = || Err(io::Error::from(Errno::SRCH));
    assert!(!member_running(group, missing(), gone).unwrap());
    assert!(member_running(group, missing(), present).is_err());
    // Field 20 includes the leader. Its zombie state alone says
    // nothing about other threads still holding resources.
    let stat = |state, threads| {
        Ok(
            format!("17 (worker) {state} 1 4200 4200 0 -1 0 0 0 0 0 0 0 0 0 20 0 {threads}")
                .into_bytes(),
        )
    };
    assert!(member_running(group, stat('S', "1"), || unreachable!()).unwrap());
    for state in ['Z', 'X'] {
        assert!(member_running(group, stat(state, "2"), || unreachable!()).unwrap());
        assert!(!member_running(group, stat(state, "1"), || unreachable!()).unwrap());
        for invalid in ["", "0", "?"] {
            assert!(member_running(group, stat(state, invalid), present).is_err());
            assert!(!member_running(group, stat(state, invalid), gone).unwrap());
        }
    }
}

#[tokio::test]
async fn failed_probe_readiness_keeps_the_engine_claim_until_checked_stop() {
    let root = private_temp();
    let mut config = fixture(root.path());
    crate::test_support::write_executable(&config.executable, "#!/bin/sh\nexit 3\n");
    let probe = probe_generations(config.working_directory.parent().unwrap(), "startup");
    config.working_directory = generation(&probe);
    let mut router = ProbeRouter::spawn_on(config, ProbePreset::new(&probe).unwrap(), None)
        .await
        .unwrap();
    // Wait without reaping so the exit cannot race listener inspection.
    wait_for_exit(router.process_id().unwrap()).await;
    assert!(matches!(
        router.wait_ready().await,
        Err(LlamaError::StartupExit)
    ));
    assert!(router.child.id().is_some());
    let identity = router.recovery_identity(probe.directory());
    assert_eq!(identity.is_some(), cfg!(target_os = "linux"));
    if let Some(identity) = identity {
        assert_eq!(identity.pid, router.pid());
        assert_eq!(identity.generation, probe.directory());
        assert!(identity.executable.is_absolute());
    }
    assert!(ProbePreset::new(&probe).is_err());
    router.stop().await.unwrap();
    assert!(router.child.id().is_none());
    drop(ProbePreset::new(&probe).unwrap());
    probe.finish().unwrap();
}

/// A probe router that crashed leaves its worker running in its process
/// group. Stopping it kills the worker before the router is reaped, and
/// dropping a crashed router does the same.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stopping_or_dropping_a_crashed_probe_router_kills_the_worker_it_left() {
    use crate::engine::llama::tests::{directory, linux::launch_fixture_probe_router};

    /// Whether the worker still has any live threads.
    fn running(pid: u32) -> bool {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| process_state(&stat))
            .is_some_and(|(running, _)| running)
    }

    for (case, stop) in [("stopped", true), ("dropped", false)] {
        let root = private_temp();
        let mut config = fixture(root.path());
        let state = config.working_directory.parent().unwrap().to_owned();
        let probe = probe_generations(&state, case);
        config.working_directory = generation(&probe);
        let work = config.working_directory.clone();
        let runtime = directory(&root.path().join("router runtime"));
        let mut router =
            launch_fixture_probe_router(config, ProbePreset::new(&probe).unwrap(), runtime)
                .await
                .unwrap();
        // The fixture router starts a worker in its process group.
        router.control.load(&router.model_id).await.unwrap();
        let worker: u32 = fs::read_to_string(work.join("model-pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(running(worker));
        assert_eq!(
            rustix::process::getpgid(Pid::from_raw(worker as i32)).unwrap(),
            router.process_id().unwrap()
        );

        // The router crashes; its worker keeps running.
        kill_process(router.process_id().unwrap(), Signal::KILL).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !exited(router.process_id().unwrap()).unwrap() {
            assert!(Instant::now() < deadline, "the router did not exit");
            sleep(Duration::from_millis(10)).await;
        }
        assert!(running(worker), "{case}: the worker outlived the router");
        assert!(group_running(router.pid()).unwrap());

        if stop {
            router.stop().await.unwrap();
            assert!(!running(worker), "{case}: the stop killed the worker");
        } else {
            drop(router);
            let deadline = Instant::now() + Duration::from_secs(10);
            while running(worker) {
                assert!(Instant::now() < deadline, "{case}: the worker survived");
                sleep(Duration::from_millis(10)).await;
            }
        }
        // The probe's engine claim is back.
        drop(ProbePreset::new(&probe).unwrap());
        probe.finish().unwrap();
    }
}

/// Before it spawns a router, which creates a CUDA context at once, the
/// probe checks the GPU: any compute process counts as another's, including
/// a worker still exiting. A refusal stages nothing and gives the probe's
/// engine claim back.
#[tokio::test]
async fn a_probe_router_does_not_start_on_a_gpu_in_use() {
    let app = |pid, used_mib| ComputeApp {
        pid,
        name: Some("python3".into()),
        used_mib,
    };
    let idle = || DeviceState {
        uuid: FIXTURE_GPUS[0].into(),
        index: Some(0),
        free_mib: 24_066,
        total_mib: Some(24_564),
        ..DeviceState::default()
    };
    let host = |device| GpuState {
        available_ram_kib: 64 * 1024 * 1024,
        devices: vec![device],
    };
    let need = 17_221 + 512 + 1_024;
    let cases: Vec<(Option<GpuState>, GpuRefusal)> = vec![
        (
            Some(host(DeviceState {
                foreign: vec![app(48_213, Some(2_600)), app(48_214, None)],
                ..idle()
            })),
            GpuRefusal::ForeignCompute {
                pid: 48_213,
                used_mib: Some(2_600),
                processes: 2,
                gpu: None,
            },
        ),
        // Read with Quip's own process ID before the spawn, a worker of an
        // earlier router reads as Quip's own; it is still not the new
        // router's.
        (
            Some(host(DeviceState {
                owned: vec![app(51_000, Some(22_944))],
                free_mib: 1_122,
                ..idle()
            })),
            GpuRefusal::ForeignCompute {
                pid: 51_000,
                used_mib: Some(22_944),
                processes: 1,
                gpu: None,
            },
        ),
        (
            Some(host(DeviceState {
                free_mib: need - 1,
                ..idle()
            })),
            GpuRefusal::InsufficientVram {
                free_mib: need - 1,
                need_mib: need,
                gpu: None,
            },
        ),
        (
            Some(GpuState {
                available_ram_kib: 8 * 1024 * 1024,
                ..host(idle())
            }),
            GpuRefusal::HostMemory {
                available_mib: 8 * 1024,
                need_kib: MINIMUM_AVAILABLE_RAM_KIB,
            },
        ),
        (None, GpuRefusal::Unreadable),
    ];
    for (reading, refusal) in cases {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.placement = EXPECTED;
        let state = config.working_directory.parent().unwrap().to_owned();
        let probe = probe_generations(&state, "refused");
        config.working_directory = generation(&probe);
        let work = config.working_directory.clone();
        let read: GpuRead = Arc::new(move |_| reading.clone().ok_or_else(|| "no GPU".into()));
        let error = ProbeRouter::launch(
            config,
            ProbePreset::new(&probe).unwrap(),
            Some(device(read)),
        )
        .await
        .err()
        .unwrap();
        assert!(
            matches!(&error, LlamaError::GpuRefused(found) if *found == refusal),
            "{error:?}"
        );
        assert!(
            error
                .to_string()
                .starts_with("the capacity probe did not start llama.cpp: ")
        );
        assert_eq!(
            fs::read_dir(&work).unwrap().count(),
            0,
            "nothing was staged"
        );
        drop(ProbePreset::new(&probe).unwrap());
        probe.finish().unwrap();
    }
}

/// A probe's routers launch on the GPUs the probe read at its start, up to
/// 40 minutes before. CUDA hides every GPU after a `CUDA_VISIBLE_DEVICES`
/// entry it does not know, so each router asks the driver again first: a
/// GPU it no longer lists fails the start naming the GPU, and a listing it
/// cannot read refuses it as an unreadable GPU does, before the GPU is read
/// or anything is staged.
#[tokio::test]
async fn a_probe_router_does_not_start_on_a_gpu_the_driver_no_longer_lists() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let foreign = GpuState {
        available_ram_kib: 64 * 1024 * 1024,
        devices: vec![
            DeviceState {
                uuid: FIXTURE_GPUS[0].into(),
                index: Some(0),
                free_mib: 24_066,
                total_mib: Some(24_564),
                foreign: vec![ComputeApp {
                    pid: 48_213,
                    name: Some("python3".into()),
                    used_mib: Some(2_600),
                }],
                ..DeviceState::default()
            },
            DeviceState {
                uuid: FIXTURE_GPUS[1].into(),
                index: Some(1),
                free_mib: 24_066,
                total_mib: Some(24_564),
                ..DeviceState::default()
            },
        ],
    };
    let second = FIXTURE_GPUS[1].to_uppercase();
    let unreadable: GpuList = Arc::new(|| Err("nvidia-smi failed".into()));
    let cases: Vec<(GpuList, Result<(), &str>)> = vec![
        (
            listing(&[FIXTURE_GPUS[0]]),
            Err("GPU 1 (GPU-00000002…) is no longer listed by the NVIDIA driver"),
        ),
        (
            listing(&[FIXTURE_GPUS[1]]),
            Err("GPU 0 (GPU-00000001…) is no longer listed by the NVIDIA driver"),
        ),
        (
            unreadable,
            Err(
                "the capacity probe did not start llama.cpp: Quip could not read the GPU's \
                 memory and compute processes",
            ),
        ),
        // Both listed, whatever the case: the start goes on to the GPU,
        // which another job uses.
        (listing(&[&second, FIXTURE_GPUS[0]]), Ok(())),
    ];
    for (list, outcome) in cases {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.placement = EXPECTED;
        let state = config.working_directory.parent().unwrap().to_owned();
        let probe = probe_generations(&state, "unlisted");
        config.working_directory = generation(&probe);
        let work = config.working_directory.clone();
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let reading = foreign.clone();
        let mut set = two_gpus(Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(reading.clone())
        }));
        set.list = list;
        let error = ProbeRouter::launch(config, ProbePreset::new(&probe).unwrap(), Some(set))
            .await
            .err()
            .unwrap();
        match outcome {
            Err(text) => {
                assert_eq!(error.to_string(), text);
                assert_eq!(reads.load(Ordering::SeqCst), 0, "{text}");
            }
            Ok(()) => {
                assert!(
                    matches!(
                        error,
                        LlamaError::GpuRefused(GpuRefusal::ForeignCompute { pid: 48_213, .. })
                    ),
                    "{error:?}"
                );
                assert_eq!(reads.load(Ordering::SeqCst), 1);
            }
        }
        assert_eq!(
            fs::read_dir(&work).unwrap().count(),
            0,
            "nothing was staged"
        );
        drop(ProbePreset::new(&probe).unwrap());
        probe.finish().unwrap();
    }
}

/// A split's router checks every GPU of its set before it starts: another
/// job on either, either GPU short of its own share of the model before
/// any context, or less system memory than 16 GiB and the split's pinned
/// graph inputs at the preset's context refuses it, naming the GPU at
/// fault. Each GPU's share is the lower bound a production load without an
/// estimate uses.
#[tokio::test]
async fn a_split_probe_router_checks_every_gpu_and_names_the_one_at_fault() {
    let idle = |index: u32| DeviceState {
        uuid: FIXTURE_GPUS[index as usize].into(),
        index: Some(index),
        free_mib: 24_066,
        total_mib: Some(24_564),
        ..DeviceState::default()
    };
    let host = |second: DeviceState| GpuState {
        available_ram_kib: 64 * 1024 * 1024,
        devices: vec![idle(0), second],
    };
    let root = private_temp();
    let mut config = fixture(root.path());
    config.placement = EXPECTED;
    config.context_tokens = 933_888;
    let split = config
        .layout(Some(&two_gpus(unreadable_gpu())))
        .unwrap()
        .split_load(
            crate::engine::llama::Compute::FullOffload,
            config.context_tokens,
        )
        .unwrap();
    let need = ProbeNeed::new(EXPECTED, Some(&split));
    // The first GPU holds the projector, the second the output layer; the
    // two shares are the one-GPU need of 18,757 MiB with a second overhead
    // and reserve. The host floor is the production split load's.
    assert!(need.pool.is_none());
    assert_eq!(need.gpu_mib, [10_516, 9_777]);
    assert_eq!(need.ram_kib, 17_044_980);
    assert_eq!(need.reserve_mib(), 1_024);
    assert_eq!(10_516 + 9_777, 17_221 + 2 * (512 + 1_024));
    let cases: Vec<(GpuState, GpuRefusal, &str)> = vec![
        (
            host(DeviceState {
                foreign: vec![ComputeApp {
                    pid: 791_733,
                    name: Some("python3".into()),
                    used_mib: Some(386),
                }],
                ..idle(1)
            }),
            GpuRefusal::ForeignCompute {
                pid: 791_733,
                used_mib: Some(386),
                processes: 1,
                gpu: Some("GPU 1 (GPU-00000002…)".into()),
            },
            "process 791733 is using GPU 1 (GPU-00000002…) (386 MiB)",
        ),
        (
            host(DeviceState {
                free_mib: 9_776,
                ..idle(1)
            }),
            GpuRefusal::InsufficientVram {
                free_mib: 9_776,
                need_mib: 9_777,
                gpu: Some("GPU 1 (GPU-00000002…)".into()),
            },
            "GPU 1 (GPU-00000002…) has 9,776 MiB free; its share of the model needs at least \
             9,777 MiB before its context",
        ),
        (
            GpuState {
                available_ram_kib: 17_044_979,
                ..host(idle(1))
            },
            GpuRefusal::HostMemory {
                available_mib: 16_645,
                need_kib: 17_044_980,
            },
            "16,645 MiB of system memory is available; llama.cpp needs 16.3 GiB",
        ),
    ];
    for (reading, refusal, text) in cases {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.placement = EXPECTED;
        config.context_tokens = 933_888;
        let state = config.working_directory.parent().unwrap().to_owned();
        let probe = probe_generations(&state, "split");
        config.working_directory = generation(&probe);
        let work = config.working_directory.clone();
        let read: GpuRead = Arc::new(move |_| Ok(reading.clone()));
        let error = ProbeRouter::launch(
            config,
            ProbePreset::new(&probe).unwrap(),
            Some(two_gpus(read)),
        )
        .await
        .err()
        .unwrap();
        assert!(
            matches!(&error, LlamaError::GpuRefused(found) if *found == refusal),
            "{error:?}"
        );
        assert_eq!(refusal.to_string(), text);
        assert_eq!(
            fs::read_dir(&work).unwrap().count(),
            0,
            "nothing was staged"
        );
        drop(ProbePreset::new(&probe).unwrap());
        probe.finish().unwrap();
    }
}

#[test]
fn gpu_refusals_name_the_process_and_the_memory() {
    let foreign = |processes| GpuRefusal::ForeignCompute {
        pid: 48_213,
        used_mib: Some(2_600),
        processes,
        gpu: None,
    };
    assert_eq!(
        foreign(1).to_string(),
        "process 48213 is using the GPU (2,600 MiB)"
    );
    assert_eq!(
        foreign(2).to_string(),
        "process 48213 is using the GPU (2,600 MiB), and 1 more compute process"
    );
    assert_eq!(
        GpuRefusal::ForeignCompute {
            pid: 7,
            used_mib: None,
            processes: 3,
            gpu: None,
        }
        .to_string(),
        "process 7 is using the GPU, and 2 more compute processes"
    );
    assert_eq!(
        OracleError::Gpu(GpuRefusal::InsufficientVram {
            free_mib: 12_000,
            need_mib: 18_757,
            gpu: None,
        })
        .to_string(),
        "the probe did not load the model: the GPU has 12,000 MiB free; the model needs at \
         least 18,757 MiB before its context"
    );
}

/// What each GPU of a split of `counts` layer slots holds at `context`
/// tokens in pipeline mode `mode`.
fn split_load(counts: &[u32], context: u64, mode: PipelineMode) -> SplitLoad {
    SplitLoad {
        fixed_slots: None,
        layout: *q3_layout(),
        devices: split_loads_in(counts, mode),
        host_bytes: mode.host_bytes(context),
    }
}

struct Harness {
    fake: FakeRouter,
    _proc: tempfile::TempDir,
    oracle: LlamaOracle,
}

impl Harness {
    async fn new(rss_file_kib: u64) -> Self {
        Self::expecting(
            rss_file_kib,
            memory(17_157_376_512, 12_060_602_368),
            Expectation::one(EXPECTED),
            ProbeNeed::new(EXPECTED, None),
        )
        .await
    }

    /// A probe of the weights split 20 and 22 layer slots across two GPUs
    /// at `context` tokens with pipeline parallelism on, whose loads report
    /// `copies` copies of the graph inputs on the host: four, or one where
    /// llama.cpp turned parallelism off for the load.
    async fn split_on(context: u64, copies: u64) -> Self {
        Self::split_in(context, PipelineMode::On, copies, |_| {}).await
    }

    /// A probe of the same split in Quip's pipeline mode, with `gpus`
    /// changing the two GPUs, both idle RTX 4090s, before the first reading.
    async fn split_with(context: u64, gpus: impl FnOnce(&mut [FakeGpu; 2])) -> Self {
        Self::split_in(context, PIPELINE_MODE, PIPELINE_MODE.copies(), gpus).await
    }

    /// A split probe in pipeline mode `mode` whose loads report `copies`
    /// copies of the graph inputs.
    async fn split_in(
        context: u64,
        mode: PipelineMode,
        copies: u64,
        gpus: impl FnOnce(&mut [FakeGpu; 2]),
    ) -> Self {
        let counts = [20, 22];
        let expected = Expectation {
            weights: EXPECTED,
            split: Some(placement::SplitExpectation {
                gpus: split_shares(&counts)
                    .into_iter()
                    .enumerate()
                    .map(|(index, bytes)| placement::GpuShare {
                        label: format!("GPU {index} (GPU-0000000{index}…)"),
                        model_bytes: Some(bytes),
                    })
                    .collect(),
                pipeline_context: (mode == PipelineMode::On).then_some(context),
                copy_bytes_per_token: placement::PIPELINE_COPY_BYTES_PER_TOKEN,
            }),
        };
        let need = ProbeNeed::new(EXPECTED, Some(&split_load(&counts, context, mode)));
        let harness = Self::expecting(
            FULL_RSS_KIB,
            split_memory(&counts, context, copies),
            expected,
            need,
        )
        .await;
        let mut both = [FakeGpu::at(0), FakeGpu::at(1)];
        gpus(&mut both);
        let [first, second] = both;
        harness.fake.with(|state| {
            state.gpu = first;
            state.more_gpus = vec![second];
        });
        harness
    }

    async fn expecting(
        rss_file_kib: u64,
        memory: serde_json::Value,
        expected: Expectation,
        need: ProbeNeed,
    ) -> Self {
        let fake = FakeRouter::start().await;
        let proc = private_temp();
        fake.with(|state| {
            state.proc = Some(FakeProc {
                root: proc.path().to_owned(),
                rss_file_kib,
            });
            state.memory = Some(memory);
            state.margin = Some((
                measured(585_971_200, 24_830_017_536, 71_058_720),
                measured(417_836_672, 1_237_057_536, 71_056_704),
            ));
        });
        let reports = MemoryReports::for_gpus(expected.gpus());
        let placement = PlacementCheck::expecting(expected, reports.clone())
            .with_proc_root(proc.path().to_owned(), Duration::from_millis(500));
        let address = fake.address;
        let endpoint = EndpointConfig::new(&format!("http://{address}/v1/chat/completions"))
            .unwrap()
            .with_tokenizer_endpoint(&format!(
                "http://{address}/v1/chat/completions/input_tokens"
            ))
            .unwrap()
            .with_api_key(KEY);
        let oracle = LlamaOracle::new(
            fake.router(true),
            fake.router(true),
            ROUTER_PID,
            placement,
            reports,
            endpoint,
            ProbeTiming {
                poll: Duration::from_millis(20),
                stall: Duration::from_secs(5),
                limit: Duration::from_secs(10),
                unload: Duration::from_secs(2),
                unresponsive_polls: 5,
            },
        )
        .unwrap()
        .with_gpu(fake.gpu_read(), need);
        Self {
            fake,
            _proc: proc,
            oracle,
        }
    }

    /// A recall prompt of `tokens`. The router counts only for a loaded
    /// model, so the model must be loaded first.
    async fn prompt(&self, tokens: u64) -> RecallPrompt {
        let spec = spec();
        let provider = self.oracle.provider();
        let calibration = Calibration::measure(provider, &spec).await.unwrap();
        RecallPrompt::build(
            provider,
            &spec,
            &calibration,
            Markers::random().unwrap(),
            tokens,
        )
        .await
        .unwrap()
    }
}

/// The recall spec of these tests: a short system prompt, one tool and the
/// probe image.
fn spec() -> RecallSpec {
    RecallSpec {
        system: "You are Quip, a coding agent.".into(),
        tools: vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters: serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }],
        seed: 7,
        image: Some(ProbeImage::largest(ImageTokenProfile::Qwen4LlamaCpp)),
    }
}

/// A `min` or `effective` figure at 184,320 tokens with the measured
/// weights and context and the given compute and free bytes.
fn measured(compute: u64, free: u64, host_compute: u64) -> serde_json::Value {
    serde_json::json!({
        "n_ctx": 184_320,
        "devices": [
            {"kind": "device", "name": "CUDA0", "model": 17_157_376_512_u64,
             "context": 4_784_750_592_u64, "compute": compute,
             "total": 25_252_724_736_u64, "free": free},
            {"kind": "host", "name": "Host", "model": 12_060_602_368_u64, "context": 0,
             "compute": host_compute},
        ],
    })
}

#[tokio::test]
async fn a_probe_rechecks_memory_held_by_the_router_before_starting_a_load() {
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    let (read, need) = harness.oracle.gpu.as_mut().unwrap();
    let forecast = need.gpu_mib[0] - super::super::load::RESERVE_MIB;
    let original = read.clone();
    *read = Arc::new(move |pid| {
        let mut state = original(pid)?;
        state.devices[0].limit_mib = Some(forecast);
        state.devices[0].owned.push(ComputeApp {
            pid: 10,
            name: None,
            used_mib: Some(1),
        });
        Ok(state)
    });
    assert!(harness.oracle.ready_to_count().await.is_err());
    assert_eq!(harness.fake.load_requests(), 0);
    assert!(harness.fake.with(|state| state.chats.is_empty()));
}

#[tokio::test]
async fn the_probe_must_measure_the_worker_on_the_second_card_before_counting() {
    for used in [Some(WORKER_MIB + 1), None, Some(0)] {
        let mut harness = Harness::split_with(262_144, |gpus| {
            gpus[1].limit_mib = Some(WORKER_MIB);
            gpus[1].worker_mib = used;
        })
        .await;
        assert!(harness.oracle.ready_to_count().await.is_err());
        assert_eq!(harness.fake.load_requests(), 1);
        assert_eq!(harness.fake.unload_requests(), 1);
        assert_eq!(harness.fake.status(), "unloaded");
        assert!(harness.fake.with(|state| state.chats.is_empty()));
    }
}

#[tokio::test]
async fn a_saved_exclusion_after_gpu_sampling_prevents_the_load() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    let selected = Arc::new(AtomicBool::new(true));
    let gate = selected.clone();
    harness.oracle.gpu_choice = Some(Arc::new(move || gate.load(Ordering::Acquire)));
    let (read, _) = harness.oracle.gpu.as_mut().unwrap();
    let original = read.clone();
    *read = Arc::new(move |pid| {
        let state = original(pid)?;
        selected.store(false, Ordering::Release);
        Ok(state)
    });
    assert!(
        matches!(harness.oracle.ready_to_count().await,Err(OracleError::Backend(error)) if error==GPU_CHOICE_CHANGED)
    );
    assert_eq!(harness.fake.load_requests(), 0);
    assert!(harness.fake.with(|state| state.chats.is_empty()));
}

#[tokio::test]
async fn reducing_an_unrestricted_probe_budget_fences_warmup_and_recall() {
    use std::sync::atomic::{AtomicU8, Ordering};
    for warmed in [false, true] {
        let mut harness = Harness::new(FULL_RSS_KIB).await;
        let percent = Arc::new(AtomicU8::new(100));
        let gate = percent.clone();
        harness.oracle.gpu_choice = Some(Arc::new(move || gate.load(Ordering::Acquire) == 100));
        harness.oracle.ready_to_count().await.unwrap();
        let prompt = harness.prompt(4_096).await;
        if warmed {
            harness.oracle.load(&prompt).await.unwrap();
        }
        percent.store(75, Ordering::Release);
        assert!(harness.oracle.check_gpu_choice().is_err());
        if warmed {
            assert!(harness.oracle.ask(&prompt).await.is_err());
        } else {
            assert!(harness.oracle.load(&prompt).await.is_err());
        }
        assert_eq!(harness.fake.unload_requests(), 1);
        assert_eq!(
            harness.fake.with(|state| state.chats.len()),
            usize::from(warmed)
        );
    }
}

#[tokio::test]
async fn capped_probe_checks_before_warmup_and_recall_and_releases_a_rejected_worker() {
    for after_warmup in [false, true] {
        let mut harness = Harness::new(FULL_RSS_KIB).await;
        harness.fake.with(|state| {
            state.gpu.limit_mib = Some(WORKER_MIB);
            state.gpu.idle_free_mib = WORKER_MIB + super::super::load::RESERVE_MIB;
        });
        harness.oracle.ready_to_count().await.unwrap();
        let prompt = harness.prompt(4_096).await;
        if after_warmup {
            harness.oracle.load(&prompt).await.unwrap();
            harness
                .fake
                .with(|state| state.gpu.worker_mib = Some(WORKER_MIB + 1));
            assert!(harness.oracle.ask(&prompt).await.is_err());
        } else {
            harness.fake.with(|state| state.gpu.non_compute_mib = 1);
            assert!(harness.oracle.load(&prompt).await.is_err());
        }
        assert_eq!(harness.fake.unload_requests(), 1);
        assert_eq!(harness.fake.status(), "unloaded");
        assert_eq!(
            harness.fake.with(|state| state.chats.len()),
            usize::from(after_warmup)
        );
    }
}

#[tokio::test]
async fn the_probe_waits_for_memory_measurement_without_retrying_the_load() {
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    harness.fake.with(|state| {
        state.measurement_delay =
            crate::engine::llama::CONTROL_TIMEOUT + Duration::from_millis(250);
    });
    harness.oracle.ready_to_count().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.status(), "loaded");
}

#[tokio::test]
async fn replacement_during_warmup_invalidates_the_original_placement() {
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    let (hold, mut calls) = tokio::sync::mpsc::unbounded_channel();
    harness.fake.with(|state| state.hold_chats = Some(hold));
    let pid = harness.fake.model_pid().unwrap();
    let stat = harness._proc.path().join(pid.to_string()).join("stat");
    let replace = async {
        let reply = calls.recv().await.unwrap();
        let original = fs::read_to_string(&stat).unwrap();
        fs::write(&stat, original.replace(&format!("{pid}77"), "123")).unwrap();
        reply.respond.send(None).unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(harness.oracle.load(&warmup), replace)
    })
    .await
    .unwrap();
    assert!(
        matches!(result, Err(OracleError::Backend(reason)) if reason.contains("changed during warmup"))
    );
    assert!(harness.oracle.loaded_worker().is_none());
    assert_eq!(harness.fake.unload_requests(), 1);
}

#[tokio::test]
async fn only_the_loaded_worker_can_report_memory_during_simultaneous_recall() {
    use crate::capacity::{
        elastic::{KvCache, Layout},
        plan::LinuxLayout,
        probe::overlap::Target,
    };
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    harness.fake.with(|state| {
        state.gpu.limit_mib = Some(WORKER_MIB + 15);
        state.gpu.idle_free_mib = WORKER_MIB + 15 + super::super::load::RESERVE_MIB;
    });
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    harness.oracle.load(&warmup).await.unwrap();
    let worker = harness.oracle.loaded_worker().unwrap();
    let key = crate::capacity::digest(&["concurrent"]);
    let target = || Target {
        run_id: "trial",
        primary_digest: &key,
        allocation_digest: &key,
        shape: LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap(),
        backend_window: 40_960,
    };
    let oracle = &harness.oracle;
    let spec = spec();
    let prepare = || {
        Trial::prepare(target(), worker, oracle.provider(), &spec, || async {
            Ok(())
        })
    };
    let mut proofs = Vec::new();
    for task in [7, 9] {
        let (trial, mut requests) = prepare().await.unwrap();
        let (hold, mut calls) = tokio::sync::mpsc::unbounded_channel();
        harness.fake.with(|state| state.hold_chats = Some(hold));
        let second = requests.pop().unwrap();
        let first = requests.pop().unwrap();
        let (start, ready) = tokio::sync::oneshot::channel();
        let poll = async {
            let a = calls.recv().await.unwrap();
            assert_eq!(a.request["id_slot"], 0);
            let rows = |count, busy| {
                harness.fake.with(|state| {
                    state.slots = serde_json::json!([
                        {"id":0,"n_ctx":40960,"is_processing":true,"id_task":task,
                         "next_token":[{"n_decoded":count}]},
                        {"id":1,"n_ctx":40960,"is_processing":busy,"id_task":task + 1,
                         "next_token":[{"n_decoded":count}]}
                    ]);
                });
            };
            rows(1, false);
            let (trial, decoding) = oracle.poll_overlap(trial).await.unwrap();
            assert!(decoding);
            start.send(()).unwrap();
            let b = calls.recv().await.unwrap();
            assert_eq!(b.request["id_slot"], 1);
            rows(3, true);
            let (trial, _) = oracle.poll_overlap(trial).await.unwrap();
            rows(300, true);
            let (trial, _) = oracle.poll_overlap(trial).await.unwrap();
            a.respond.send(None).unwrap();
            b.respond.send(None).unwrap();
            trial
        };
        let (a, b, trial) = timeout(Duration::from_secs(10), async {
            tokio::join!(
                first.send(|_| Ok(())),
                async {
                    ready.await.unwrap();
                    second.send(|_| Ok(())).await
                },
                poll
            )
        })
        .await
        .unwrap();
        let proof = trial.finish(vec![a.unwrap(), b.unwrap()]).unwrap().unwrap();
        assert_eq!(proof.busy_rss_anon_peak_bytes(), Some(390_484 * 1024));

        proofs.push(proof);
        harness.fake.with(|state| {
            state.hold_chats = None;
            state.gpu.worker_mib = Some(WORKER_MIB + 15);
        });
    }
    let change = proofs[1].busy_gpu_growth_since(&proofs[0]).unwrap();
    assert_eq!(change[0].growth_mib(), 15);
    assert_eq!(change[0].previous_peak_mib, WORKER_MIB);
    assert_eq!(change[0].current_peak_mib, WORKER_MIB + 15);

    let (next, _) = prepare().await.unwrap();
    let stat = harness._proc.path().join(worker.0.to_string()).join("stat");
    let original = fs::read_to_string(&stat).unwrap();
    fs::write(&stat, original.replace(&worker.1.to_string(), "123")).unwrap();
    assert!(oracle.poll_overlap(next).await.is_err());
    harness.fake.with(|state| assert_eq!(state.slot_reads, 6));
    oracle.unload().await;
}

#[tokio::test]
async fn only_the_sole_verified_worker_can_supply_gpu_growth_readings() {
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    harness.oracle.load(&warmup).await.unwrap();
    let oracle = &harness.oracle;
    let worker = oracle.loaded_worker.unwrap();
    let state = read_gpu(&oracle.gpu.as_ref().unwrap().0, ROUTER_PID)
        .await
        .unwrap();
    let before = harness.fake.with(|state| state.gpu_reads);
    let reading = oracle
        .overlap_readings(worker, Some(state.clone()), Some(state.clone()))
        .unwrap();
    assert_eq!(reading[0].worker_mib, WORKER_MIB);
    assert_eq!(harness.fake.with(|state| state.gpu_reads), before);
    for issue in 0..10 {
        let mut changed = state.clone();
        let gpu = &mut changed.devices[0];
        let owner = gpu.owned[0].clone();
        match issue {
            0 => gpu.owned.push(owner),
            1 => gpu.owned.clear(),
            2 => gpu.owned[0].pid += 1,
            3 => gpu.foreign.push(owner),
            4 => gpu.unlisted = true,
            5 => gpu.owned[0].used_mib = None,
            6 => gpu.total_mib = None,
            7 => gpu.limit_mib = Some(WORKER_MIB),
            8 => gpu.uuid = FakeGpu::at(1).uuid,
            _ => gpu.free_mib = u64::MAX,
        }
        for (a, b) in [(&changed, &state), (&state, &changed)] {
            let sample = oracle.overlap_readings(worker, Some(a.clone()), Some(b.clone()));
            assert!(sample.is_none());
        }
    }
    harness.fake.with(|state| state.gpu.unreadable = true);
    assert!(oracle.overlap_readings(worker, None, None).is_none());
    assert_eq!(harness.fake.with(|state| state.gpu_reads), before);
    oracle.unload().await;
}

#[tokio::test]
async fn simultaneous_recall_sizes_cold_prompts_and_binds_their_slots() {
    use crate::capacity::{
        elastic::{KvCache, Layout},
        plan::LinuxLayout,
        probe::overlap::Target,
    };
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    harness.oracle.load(&warmup).await.unwrap();
    let key = crate::capacity::digest(&["trial"]);
    let target = || Target {
        run_id: "trial",
        primary_digest: &key,
        allocation_digest: &key,
        shape: LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap(),
        backend_window: 40_960,
    };
    let worker = (140, 101);
    let provider = harness.oracle.provider();
    let reserved = provider
        .clone()
        .with_llama_slot_dispatch(|| panic!("the trial must leave the slot alone"));
    assert!(
        Trial::prepare(target(), worker, &reserved, &spec(), || async { Ok(()) })
            .await
            .is_err()
    );
    for script in [
        RecallScript::Echo,
        RecallScript::Reorder,
        RecallScript::Truncate,
        RecallScript::MissingCacheUsage,
        RecallScript::WarmCache,
    ] {
        harness.fake.with(|state| state.recall = script);
        let (trial, mut requests) =
            Trial::prepare(target(), worker, provider, &spec(), || async { Ok(()) })
                .await
                .unwrap();
        assert_eq!(requests.len(), 2);
        let b = requests.pop().unwrap();
        let a = requests.pop().unwrap();
        assert_eq!((a.slot(), b.slot()), (0, 1));
        assert!((40_896..=40_960).contains(&a.reservation_tokens()));
        let (a, b) = tokio::join!(a.send(|_| Ok(())), b.send(|_| Ok(())));
        if script == RecallScript::Echo {
            // Even two successful HTTP streams cannot prove joint decode.
            assert!(
                trial
                    .finish(vec![b.unwrap(), a.unwrap()])
                    .unwrap()
                    .is_none()
            );
        } else {
            assert!(a.is_err() && b.is_err());
        }
    }
    harness.fake.with(|state| {
        assert_eq!(state.chats[1..], [(Some(true), Some(768)); 10]);
        let (pairs, remainder) = state.chat_slots[1..].as_chunks::<2>();
        assert!(remainder.is_empty());
        assert_eq!(pairs.len(), 5);
        for pair in pairs {
            assert!(pair.contains(&Some(0)) && pair.contains(&Some(1)));
        }
    });
    harness.oracle.unload().await;
}

#[tokio::test]
async fn a_probe_load_reads_the_memory_report_and_figures_and_recall_is_checked() {
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    let load = harness.oracle.load(&warmup).await.unwrap();

    // The load that made the router count is the load that was checked.
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(load.placement.verdict, PlacementVerdict::Full);
    assert_eq!(
        load.placement.signals,
        [PlacementSignal::MemoryReport, PlacementSignal::RssFile]
    );
    assert_eq!(load.placement.rss_file_bytes, Some(FULL_RSS_KIB * 1024));
    assert_eq!(load.worker_pid, harness.fake.model_pid());
    let pid = load.worker_pid.unwrap();
    assert_eq!(
        harness.oracle.loaded_worker(),
        Some((pid, u64::from(pid) * 100 + 77))
    );
    assert_eq!(load.reported_gpu_model_bytes, Some(17_157_376_512));
    assert_eq!(load.reported_host_model_bytes, Some(12_060_602_368));
    assert_eq!(
        load.memory,
        RouterMemory {
            measured: true,
            min: Some(DeviceMemory {
                context_tokens: 184_320,
                gpu_bytes: 17_157_376_512 + 4_784_750_592 + 585_971_200,
                host_bytes: 12_060_602_368 + 71_058_720,
            }),
            effective: Some(DeviceMemory {
                context_tokens: 184_320,
                gpu_bytes: 17_157_376_512 + 4_784_750_592 + 417_836_672,
                host_bytes: 12_060_602_368 + 71_056_704,
            }),
        }
    );
    assert!(load.warmup.passed(), "{:?}", load.warmup);
    assert!(warmup.has_image());

    let deep = harness.prompt(40_000).await;
    let answer = harness.oracle.ask(&deep).await.unwrap();
    assert!(answer.passed(), "{answer:?}");
    assert_eq!(answer.prompt_tokens, Some(deep.counted_tokens()));
    assert_eq!(answer.output_tokens, Some(256));
    assert!(answer.first_token.is_some());

    harness
        .fake
        .with(|state| state.recall = RecallScript::Reorder);
    let reordered = harness.oracle.ask(&deep).await.unwrap();
    assert!(!reordered.recalled && !reordered.passed());
    assert!(reordered.complete && reordered.prompt_confirmed());

    // Every request generated its full output past the end-of-sequence
    // token, beside the spec's tool, which the router accepts only because
    // the requests choose no tool.
    let chats = harness.fake.with(|state| state.chats.clone());
    assert_eq!(chats, [(Some(true), Some(256)); 3]);
    // The router reports no effective figure once the model is gone.
    harness.oracle.unload().await;
    assert_eq!(harness.oracle.memory().await.effective, None);
}

/// Every probe load is checked against the GPU first, as production's are:
/// another compute job, low system memory, too little free GPU memory for
/// the model before its context or an unreadable GPU refuses it without a
/// load request. The router's own processes may hold memory.
#[tokio::test]
async fn a_probe_load_is_refused_on_a_gpu_another_job_uses() {
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    harness.oracle.unload().await;
    let foreign = ComputeApp {
        pid: 48_213,
        name: Some("python3".into()),
        used_mib: Some(2_600),
    };
    let need = 17_221 + 512 + 1_024;
    let refusals = [
        (
            Box::new(move |gpu: &mut FakeGpu| gpu.foreign = vec![foreign.clone()])
                as Box<dyn Fn(&mut FakeGpu)>,
            GpuRefusal::ForeignCompute {
                pid: 48_213,
                used_mib: Some(2_600),
                processes: 1,
                gpu: None,
            },
        ),
        (
            Box::new(|gpu: &mut FakeGpu| gpu.non_compute_mib = 24_066 - (need - 1)),
            GpuRefusal::InsufficientVram {
                free_mib: need - 1,
                need_mib: need,
                gpu: None,
            },
        ),
        (
            Box::new(|gpu: &mut FakeGpu| gpu.available_ram_kib = 4 * 1024 * 1024),
            GpuRefusal::HostMemory {
                available_mib: 4 * 1024,
                need_kib: MINIMUM_AVAILABLE_RAM_KIB,
            },
        ),
        (
            Box::new(|gpu: &mut FakeGpu| gpu.unreadable = true),
            GpuRefusal::Unreadable,
        ),
    ];
    for (change, refusal) in refusals {
        harness.fake.with(|state| {
            state.gpu = FakeGpu::default();
            change(&mut state.gpu);
        });
        assert_eq!(
            harness.oracle.ready_to_count().await.unwrap_err(),
            OracleError::Gpu(refusal.clone())
        );
        assert_eq!(
            harness.oracle.load(&warmup).await.unwrap_err(),
            OracleError::Gpu(refusal)
        );
        assert_eq!(harness.fake.load_requests(), 1);
    }
    // Memory a display holds is fine while the model still fits.
    harness.fake.with(|state| {
        state.gpu = FakeGpu::default();
        state.gpu.non_compute_mib = 24_066 - need;
    });
    harness.oracle.ready_to_count().await.unwrap();
    harness.oracle.load(&warmup).await.unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
}

#[tokio::test]
async fn a_failed_probe_load_reports_the_worker_s_exit_code() {
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    harness.oracle.unload().await;
    harness.fake.with(|state| state.load = LoadScript::Fail(1));
    assert_eq!(
        harness.oracle.ready_to_count().await.unwrap_err(),
        OracleError::LoadFailed { exit_code: 1 }
    );
    assert_eq!(
        harness.oracle.load(&warmup).await.unwrap_err(),
        OracleError::LoadFailed { exit_code: 1 }
    );
    assert!(harness.fake.with(|state| state.chats.is_empty()));
    // Asking without a loaded model is refused by the router, which reports
    // the failed load.
    assert_eq!(
        harness.oracle.ask(&warmup).await.unwrap_err(),
        OracleError::WorkerExited { exit_code: 1 }
    );
}

#[tokio::test]
async fn a_spilled_probe_load_is_unloaded_and_fails_with_its_placement() {
    let mut harness = Harness::new(SPILLED_RSS_KIB).await;
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    let OracleError::Placement { facts, message } = harness.oracle.load(&warmup).await.unwrap_err()
    else {
        panic!("a spilled load fails its placement");
    };
    assert_eq!(facts.verdict, PlacementVerdict::Spilled);
    assert_eq!(facts.signals, [PlacementSignal::RssFile]);
    assert_eq!(facts.rss_file_bytes, Some(SPILLED_RSS_KIB * 1024));
    assert!(message.contains("part of it on the CPU"), "{message}");
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 1);
    harness.fake.wait_for("unloaded").await;
    assert!(harness.fake.with(|state| state.chats.is_empty()));
}

/// A probe load no signal confirms, or one the worker's mapped weights
/// show partly on the CPU, is unloaded and fails with a message that names
/// the GPU, or on a split the GPUs. The probe step's detail is this text.
#[tokio::test]
async fn a_probe_load_off_the_gpus_names_the_gpu_or_the_gpus() {
    /// The message of a load with no memory report and no readable worker,
    /// or with `spilled` a worker that holds most of the weights file.
    async fn placement_message(mut harness: Harness, spilled: bool) -> String {
        harness.fake.with(|state| {
            state.memory = None;
            match &mut state.proc {
                Some(proc) if spilled => proc.rss_file_kib = SPILLED_RSS_KIB,
                proc => *proc = None,
            }
        });
        harness.oracle.ready_to_count().await.unwrap();
        let warmup = harness.prompt(4_096).await;
        let OracleError::Placement { message, .. } =
            harness.oracle.load(&warmup).await.unwrap_err()
        else {
            panic!("the load fails its placement");
        };
        assert_eq!(harness.fake.load_requests(), 1);
        assert_eq!(harness.fake.unload_requests(), 1);
        message
    }
    assert_eq!(
        placement_message(Harness::new(FULL_RSS_KIB).await, false).await,
        "Quip could not confirm that llama.cpp loaded local-qwen4 entirely on the GPU (the router \
         sent no memory report and the worker's memory could not be read)"
    );
    assert_eq!(
        placement_message(Harness::split_with(262_144, |_| {}).await, false).await,
        "Quip could not confirm that llama.cpp loaded local-qwen4 entirely on the GPUs (the \
         router sent no memory report and the worker's memory could not be read)"
    );
    assert_eq!(
        placement_message(Harness::new(FULL_RSS_KIB).await, true).await,
        "llama.cpp loaded local-qwen4 with part of it on the CPU instead of the GPU (the worker \
         holds 16,076 MiB of the model file in memory; full offload stays under 4,090 MiB)"
    );
    assert_eq!(
        placement_message(Harness::split_with(262_144, |_| {}).await, true).await,
        "llama.cpp loaded local-qwen4 with part of it on the CPU instead of the GPUs (the worker \
         holds 16,076 MiB of the model file in memory; full offload stays under 4,090 MiB)"
    );
}

/// Each load of a split probe is checked on both GPUs first: another job
/// on either, or either GPU short of its share, refuses it without a load
/// request, naming the GPU.
#[tokio::test]
async fn a_split_probe_load_is_refused_on_either_gpu() {
    let mut harness = Harness::split_with(262_144, |gpus| {
        gpus[1].foreign = vec![ComputeApp {
            pid: 794_421,
            name: Some("python3".into()),
            used_mib: Some(642),
        }];
    })
    .await;
    assert_eq!(
        harness.oracle.ready_to_count().await.unwrap_err(),
        OracleError::Gpu(GpuRefusal::ForeignCompute {
            pid: 794_421,
            used_mib: Some(642),
            processes: 1,
            gpu: Some("GPU 1 (GPU-00000001…)".into()),
        })
    );
    let need = ProbeNeed::new(
        EXPECTED,
        Some(&split_load(&[20, 22], 262_144, PIPELINE_MODE)),
    );
    let short = need.gpu_mib[1] - 1;
    harness.fake.with(|state| {
        state.more_gpus[0].foreign.clear();
        state.more_gpus[0].non_compute_mib = 24_066 - short;
    });
    let error = harness.oracle.ready_to_count().await.unwrap_err();
    assert_eq!(
        error,
        OracleError::Gpu(GpuRefusal::InsufficientVram {
            free_mib: short,
            need_mib: need.gpu_mib[1],
            gpu: Some("GPU 1 (GPU-00000001…)".into()),
        })
    );
    assert!(error.to_string().contains("GPU 1 (GPU-00000001…) has "));
    assert_eq!(harness.fake.load_requests(), 0);

    // Both GPUs with room: the load goes ahead.
    harness
        .fake
        .with(|state| state.more_gpus[0].non_compute_mib = 0);
    harness.oracle.ready_to_count().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

/// With pipeline parallelism on, a split load that fit only after
/// llama.cpp turned it off did not fit: it is unloaded and fails, so the
/// search steps down and never measures it. The same load with parallelism
/// is full.
#[tokio::test]
async fn a_split_probe_load_without_pipeline_parallelism_fails() {
    let mut kept = Harness::split_on(262_144, 4).await;
    kept.oracle.ready_to_count().await.unwrap();
    let warmup = kept.prompt(4_096).await;
    let load = kept.oracle.load(&warmup).await.unwrap();
    assert_eq!(load.placement.verdict, PlacementVerdict::Full);
    assert_eq!(
        load.reported_gpu_model_bytes,
        Some(split_shares(&[20, 22]).iter().sum())
    );
    assert_eq!(kept.fake.unload_requests(), 0);

    let mut dropped = Harness::split_on(831_488, 1).await;
    dropped.oracle.ready_to_count().await.unwrap();
    let warmup = dropped.prompt(4_096).await;
    let error = dropped.oracle.load(&warmup).await.unwrap_err();
    assert_eq!(error, OracleError::PipelineFellBack);
    assert_eq!(
        error.to_string(),
        "llama.cpp turned pipeline parallelism off for the load because its compute buffers did \
         not fit with it on"
    );
    assert_eq!(dropped.fake.unload_requests(), 1);
    dropped.fake.wait_for("unloaded").await;
}

/// A router measuring partial offload keeps a spilled load and reports its
/// placement, so the probe can validate the context it holds.
#[tokio::test]
async fn a_partial_offload_probe_keeps_a_spilled_load_with_its_placement() {
    let mut harness = Harness::new(SPILLED_RSS_KIB).await;
    harness.oracle = harness.oracle.with_partial_offload(true);
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    let load = harness.oracle.load(&warmup).await.unwrap();
    assert_eq!(load.placement.verdict, PlacementVerdict::Spilled);
    assert_eq!(load.placement.signals, [PlacementSignal::RssFile]);
    assert_eq!(harness.fake.unload_requests(), 0);
}

/// The router counts tokens only for a loaded model and starts no worker
/// for a count, so a probe session loads before it sizes its warmup. Sizing
/// first failed every probe on the RTX 4090 with HTTP 400 before any load.
#[tokio::test]
async fn a_probe_session_loads_the_model_before_it_sizes_the_warmup() {
    let Harness {
        fake,
        _proc,
        oracle,
    } = Harness::new(FULL_RSS_KIB).await;
    // The router refuses to count for the unloaded model.
    assert!(
        Calibration::measure(oracle.provider(), &spec())
            .await
            .is_err()
    );
    assert_eq!(fake.load_requests(), 0);

    let mut session = RecallSession::new(oracle, spec());
    let loaded = session.load().await.unwrap();
    assert!(loaded.warmup.passed(), "{:?}", loaded.warmup);
    assert_eq!(loaded.effective_context_tokens, Some(184_320));
    assert_eq!(
        loaded.placement.map(|placement| placement.verdict),
        Some(PlacementVerdict::Full)
    );
    assert_eq!(fake.load_requests(), 1);
    let answer = session
        .ask(40_000, crate::capacity::probe::RecallMode::Benchmark)
        .await
        .unwrap();
    assert!(answer.passed(), "{answer:?}");
    assert_eq!(fake.load_requests(), 1);
}

#[tokio::test]
async fn full_context_sends_the_real_budget_and_requires_a_natural_stop() {
    use crate::capacity::probe::RecallMode;
    use quip_types::{FULL_CONTEXT_MAX_INPUT, FULL_CONTEXT_MIN_INPUT, FULL_CONTEXT_TOKENS};

    let Harness {
        fake,
        _proc,
        oracle,
    } = Harness::new(FULL_RSS_KIB).await;
    // Leave the estimate at 184,320. The session must use the running
    // worker's allocation even when the two figures disagree.
    fake.with(|state| {
        let (_, effective) = state.margin.as_mut().unwrap();
        effective["n_ctx"] = FULL_CONTEXT_TOKENS.into();
    });
    let mut session = RecallSession::new(oracle, spec());
    let loaded = session.load().await.unwrap();
    assert_eq!(loaded.effective_context_tokens, Some(FULL_CONTEXT_TOKENS));
    let answer = session
        .ask(FULL_CONTEXT_MAX_INPUT, RecallMode::FullContext)
        .await
        .unwrap();
    assert!(answer.passed(), "{answer:?}");
    assert!((FULL_CONTEXT_MIN_INPUT..=FULL_CONTEXT_MAX_INPUT).contains(&answer.counted_tokens));
    assert_eq!(answer.output_tokens, Some(26));
    assert_eq!(
        fake.with(|s| s.chats.clone()),
        [(Some(true), Some(256)), (None, Some(32_768))]
    );

    fake.with(|s| s.recall = RecallScript::Truncate);
    let truncated = session.ask(40_000, RecallMode::FullContext).await;
    assert!(!truncated.is_ok_and(|a| a.passed()));
}

#[test]
fn router_memory_reads_only_the_named_model_s_figures() {
    let models = |memory: serde_json::Value| {
        serde_json::json!({"data": [
            {"id": "other", "memory": {"status": "measured", "min": measured(1, 1, 1)}},
            {"id": "local-qwen4", "status": {"value": "unloaded"}, "memory": memory},
        ]})
        .to_string()
    };
    let figures = router_memory(
        models(
            serde_json::json!({"status": "measuring", "min": null, "max": null, "effective": null}),
        )
        .as_bytes(),
        "local-qwen4",
    );
    assert_eq!(figures, RouterMemory::default());
    let figures = router_memory(
        models(serde_json::json!({"status": "measured", "min": measured(2, 3, 4), "max": null, "effective": null}))
            .as_bytes(),
        "local-qwen4",
    );
    assert!(figures.measured);
    assert_eq!(
        figures.min.unwrap().gpu_bytes,
        17_157_376_512 + 4_784_750_592 + 2
    );
    assert_eq!(figures.effective, None);
    use serde_json::json;
    let sample = measured(2, 3, 4);
    let memory = json!({"effective": sample});
    let model = json!({"id":"local-qwen4","memory":memory});
    for malformed in [
        json!({"data":[model,{"id":"local-qwen4"}]}),
        json!([[model]]),
        json!({"data":[["local-qwen4", memory]]}),
        json!({"data":[{"id":"local-qwen4","memory":[null, null, sample]}]}),
        json!({"effective":[184_320, sample["devices"]]}),
        json!({"effective":{"n_ctx":184_320,"devices":[["device","CUDA0",1,2,3]]}}),
    ] {
        let bytes = if malformed.get("effective").is_some() {
            models(malformed)
        } else {
            malformed.to_string()
        };
        assert_eq!(
            router_memory(bytes.as_bytes(), "local-qwen4"),
            RouterMemory::default()
        );
    }
    // A router without the margin flag reports no figures.
    assert_eq!(
        router_memory(
            br#"{"data": [{"id": "local-qwen4", "status": {"value": "loaded"}}]}"#,
            "local-qwen4"
        ),
        RouterMemory::default()
    );
    assert_eq!(
        router_memory(b"not json", "local-qwen4"),
        RouterMemory::default()
    );
}
