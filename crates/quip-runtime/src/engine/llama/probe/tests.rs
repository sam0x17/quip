use super::*;
use crate::{
    capacity::probe::{Calibration, Markers, ProbeImage, RecallSpec},
    engine::llama::{
        engine_lease,
        fake_router::{FakeProc, FakeRouter, KEY, LoadScript, ROUTER_PID, RecallScript, memory},
        tests::{device, fixture, private_temp, unreadable_gpu},
    },
};
use quip_models::vision::ImageTokenProfile;
use quip_types::ToolDefinition;
use std::{fs, os::unix::fs::DirBuilderExt, path::Path};

const EXPECTED: WeightPlacement = WeightPlacement {
    gpu_bytes: 17_157_345_792,
    host_bytes: 29_715_747_712 - 17_644_137_984,
    projector_bytes: 899_263_424,
};
const FULL_RSS_KIB: u64 = 576_716;
const SPILLED_RSS_KIB: u64 = 16_462_643;

fn probe_generations(state: &Path, run: &str) -> ProbeGenerations {
    ProbeGenerations::create(state, engine_lease(state).unwrap(), run).unwrap()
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
    let production = config.prepare(Some(&gpu)).unwrap();
    let production_preset =
        fs::read_to_string(config.working_directory.join("models.ini")).unwrap();
    let production_arguments: Vec<_> = production
        .command
        .as_std()
        .get_args()
        .map(|argument| argument.to_owned())
        .collect();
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
            Some(std::ffi::OsStr::new(gpu.uuid.as_str()))
        )));
    assert_eq!(preset_digest.len(), 64);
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

/// The probe's preset digest differs from production's, so the two never
/// share VRAM records.
#[test]
fn the_probe_preset_digest_is_not_production_s() {
    let digest = |probe: bool| {
        let root = private_temp();
        let mut config = fixture(root.path());
        fs::write(&config.executable, []).unwrap();
        let gpu = device(unreadable_gpu());
        if !probe {
            return config.prepare(Some(&gpu)).unwrap().preset_digest;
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
    assert_ne!(digest(true), digest(false));
    assert_eq!(digest(true), digest(true));
}

/// The router's priority reaches every process of its group, including a
/// child it started before the change.
#[test]
fn the_probe_router_s_process_group_runs_at_nice_19() {
    use std::{io::BufRead, os::unix::process::CommandExt, process::Stdio};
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
    assert!(rustix::process::getpriority_process(Some(worker)).unwrap() < PROBE_NICE);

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
    let deadline = Instant::now() + Duration::from_secs(10);
    while !exited(pid).unwrap() {
        assert!(Instant::now() < deadline, "the child did not exit");
        sleep(Duration::from_millis(10)).await;
    }
    assert!(exited(pid).unwrap(), "checking does not reap");
    assert!(child.id().is_some());
    assert_eq!(child.wait().await.unwrap().code(), Some(3));
    assert!(child.id().is_none());
}

#[test]
fn process_state_reads_the_state_and_group_after_the_command_name() {
    assert_eq!(
        process_state("4242 (llama (server) x) S 1 4200 4200 0 -1 4194560 0 0"),
        Some(('S', 4200))
    );
    assert_eq!(
        process_state("17 (sleep) Z 4242 4200 4200 0"),
        Some(('Z', 4200))
    );
    assert_eq!(process_state("17 (sleep"), None);
    assert_eq!(process_state("17 (sleep) R 1 x"), None);
}

/// A probe router that crashed leaves its worker running in its process
/// group. Stopping it kills the worker before the router is reaped, and
/// dropping a crashed router does the same.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stopping_or_dropping_a_crashed_probe_router_kills_the_worker_it_left() {
    use crate::engine::llama::tests::{directory, linux::launch_fixture_probe_router};

    /// Whether `pid` runs: it has a `/proc` entry and is not a zombie.
    fn running(pid: u32) -> bool {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| process_state(&stat))
            .is_some_and(|(state, _)| !matches!(state, 'Z' | 'X'))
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

struct Harness {
    fake: FakeRouter,
    _proc: tempfile::TempDir,
    oracle: LlamaOracle,
}

impl Harness {
    async fn new(rss_file_kib: u64) -> Self {
        let fake = FakeRouter::start().await;
        let proc = private_temp();
        fake.with(|state| {
            state.proc = Some(FakeProc {
                root: proc.path().to_owned(),
                rss_file_kib,
            });
            state.memory = Some(memory(17_157_376_512, 12_060_602_368));
            state.margin = Some((
                measured(585_971_200, 24_830_017_536, 71_058_720),
                measured(417_836_672, 1_237_057_536, 71_056_704),
            ));
        });
        let reports = MemoryReports::new();
        let placement = PlacementCheck::new(EXPECTED, reports.clone())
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
        .unwrap();
        Self {
            fake,
            _proc: proc,
            oracle,
        }
    }

    async fn prompt(&self, tokens: u64) -> RecallPrompt {
        let spec = RecallSpec {
            system: "You are Quip, a coding agent.".into(),
            tools: vec![ToolDefinition {
                name: "read".into(),
                description: "Read a file.".into(),
                parameters: serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            seed: 7,
            image: Some(ProbeImage::largest(ImageTokenProfile::Qwen4LlamaCpp)),
        };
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
async fn a_probe_load_reads_the_memory_report_and_figures_and_recall_is_checked() {
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    let warmup = harness.prompt(4_096).await;
    let load = harness.oracle.load(&warmup).await.unwrap();

    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(load.placement.verdict, PlacementVerdict::Full);
    assert_eq!(
        load.placement.signals,
        [PlacementSignal::MemoryReport, PlacementSignal::RssFile]
    );
    assert_eq!(load.placement.rss_file_bytes, Some(FULL_RSS_KIB * 1024));
    assert_eq!(load.worker_pid, harness.fake.model_pid());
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
    // token.
    let chats = harness.fake.with(|state| state.chats.clone());
    assert_eq!(chats, [(Some(true), Some(256)); 3]);
    // The router reports no effective figure once the model is gone.
    harness.oracle.unload().await;
    assert_eq!(harness.oracle.memory().await.effective, None);
}

#[tokio::test]
async fn a_failed_probe_load_reports_the_worker_s_exit_code() {
    let mut harness = Harness::new(FULL_RSS_KIB).await;
    let warmup = harness.prompt(4_096).await;
    harness.fake.with(|state| state.load = LoadScript::Fail(1));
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
    let warmup = harness.prompt(4_096).await;
    let OracleError::Placement { facts, message } = harness.oracle.load(&warmup).await.unwrap_err()
    else {
        panic!("a spilled load fails its placement");
    };
    assert_eq!(facts.verdict, PlacementVerdict::Spilled);
    assert_eq!(facts.signals, [PlacementSignal::RssFile]);
    assert_eq!(facts.rss_file_bytes, Some(SPILLED_RSS_KIB * 1024));
    assert!(message.contains("part of it on the CPU"), "{message}");
    assert_eq!(harness.fake.unload_requests(), 1);
    harness.fake.wait_for("unloaded").await;
    assert!(harness.fake.with(|state| state.chats.is_empty()));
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
