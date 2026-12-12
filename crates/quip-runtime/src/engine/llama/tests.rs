use super::*;
use std::{
    ffi::OsStr,
    fs::Permissions,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
};

pub(super) fn directory(path: &Path) -> PathBuf {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    path.to_path_buf()
}

pub(super) fn fixture(root: &Path) -> LlamaConfig {
    let libraries = directory(&root.join("runtime"));
    let state = directory(&root.join("state"));
    let model = directory(&root.join("models # with spaces"));
    let weights = model.join("model.Q3_K_M.gguf");
    let projector = model.join("projector.gguf");
    // Minimal metadata containers. The native router can discover them without
    // being able to execute a model request.
    let header = b"GGUF\x03\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    fs::write(&weights, header).unwrap();
    fs::write(&projector, header).unwrap();
    LlamaConfig {
        executable: libraries.join("llama-server"),
        library_directory: libraries,
        weights,
        projector,
        model_id: "local-qwen4".into(),
        context_tokens: 4096,
        output_tokens: 256,
        idle_timeout_seconds: 60,
        placement: WeightPlacement {
            gpu_bytes: 17_157_345_792,
            host_bytes: 12_071_609_728,
            projector_bytes: 899_263_424,
        },
        overhead: Some(crate::capacity::plan::QWEN4_B13085_OVERHEAD),
        backend: "fixture-backend".into(),
        working_directory: directory(&state.join("generation-1")),
        gpu_reading: None,
        allow_partial_offload: false,
        health: None,
    }
}

pub(super) fn device(read: GpuRead) -> GpuDevice {
    GpuDevice {
        uuid: "GPU-00000001-2345-6789-abcd-ef0123456789".into(),
        driver: "580.95.05".into(),
        qualified: true,
        read,
    }
}

pub(super) fn unreadable_gpu() -> GpuRead {
    Arc::new(|_| Err("no GPU in this test".into()))
}

pub(super) fn private_temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

#[test]
fn staged_preset_is_private_and_does_not_map_download_paths_into_ini() {
    let root = private_temp();
    let config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    assert_eq!(config.idle_timeout_seconds, 60);
    let Prepared {
        command,
        api_key: key,
        lease_directory,
        preset_digest,
        probe_claim,
    } = config
        .prepare_blocking(Some(&device(unreadable_gpu())))
        .unwrap();
    assert!(probe_claim.is_none());
    assert_eq!(key.len(), 64);
    let root = &config.working_directory;
    assert_eq!(
        lease_directory,
        root.parent().unwrap().canonicalize().unwrap()
    );
    assert_eq!(preset_digest.len(), 64);
    assert!(command.as_std().get_envs().any(|variable| variable
        == (
            OsStr::new("CUDA_VISIBLE_DEVICES"),
            Some(OsStr::new("GPU-00000001-2345-6789-abcd-ef0123456789"))
        )));
    let preset = fs::read_to_string(root.join("models.ini")).unwrap();
    assert!(preset.contains("[local-qwen4]\nmodel = weights/model.Q3_K_M.gguf\n"));
    // Quip's idle controller unloads the model. llama.cpp sleep would keep
    // the child process and its CUDA context resident.
    assert!(preset.contains("sleep-idle-seconds = -1\n"));
    // Every layer on the GPU with fit off, so an oversized load fails instead
    // of moving tensors to the CPU.
    assert!(preset.contains("device = CUDA0\nn-gpu-layers = all\nfit = off\n"));
    assert!(!preset.contains("fit-target"));
    assert!(!preset.contains("ngl"));
    assert!(preset.contains("lazy-mode = auto\n"));
    assert!(preset.contains("spec-type = none\n"));
    assert_eq!(
        root.join("weights/model.Q3_K_M.gguf")
            .canonicalize()
            .unwrap(),
        config.weights.canonicalize().unwrap()
    );
    for file in ["models.ini", "api-key"] {
        assert_eq!(root.join(file).metadata().unwrap().mode() & 0o777, 0o600);
    }
    assert!(!root.join("llama.log").exists());
    assert!(!format!("{command:?}").contains(&key));
    // Only Quip's explicit load starts a worker.
    assert!(format!("{command:?}").contains("\"--no-models-autoload\""));
    let state = root.parent().unwrap();
    assert!(matches!(
        engine_lease(state),
        Err(LlamaError::PreviousEngineAlive)
    ));
    drop(command);
    // A parallel test may fork while the staged descriptor is open. Such a
    // child can retain the lease until it execs and closes inherited FDs.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        match engine_lease(state) {
            Ok(_) => break,
            Err(LlamaError::PreviousEngineAlive) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("could not reacquire the staged engine lease: {error}"),
        }
    }
}

/// The router may not reach the Hub or inherit the daemon's environment: it
/// runs offline, with the environment cleared and a private home in its
/// generation directory, as the remote-code boundary requires.
#[test]
fn the_router_runs_offline_in_a_private_home_without_the_daemon_environment() {
    let root = private_temp();
    let config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    assert!(ROUTER_ARGUMENTS.contains(&"--offline"));
    let prepared = config
        .prepare_blocking(Some(&device(unreadable_gpu())))
        .unwrap();
    let command = prepared.command.as_std();
    assert!(command.get_args().any(|argument| argument == "--offline"));
    let home = command
        .get_envs()
        .find(|(name, _)| *name == "HOME")
        .and_then(|(_, value)| value)
        .unwrap();
    let generation = config.working_directory.canonicalize().unwrap();
    assert_eq!(home, generation.as_os_str());
    assert_eq!(command.get_current_dir(), Some(generation.as_path()));
    // Nothing else from the daemon's environment reaches the router.
    assert!(format!("{command:?}").contains(" && env -i "));
    for (name, _) in command.get_envs() {
        assert!(
            [
                "HOME",
                "PATH",
                "LLAMA_CACHE",
                "LD_LIBRARY_PATH",
                "LLAMA_ARG_API_KEY_FILE",
                "CUDA_VISIBLE_DEVICES"
            ]
            .contains(&name.to_str().unwrap()),
            "{name:?}"
        );
    }
}

/// The preset digest of the fixture, changed by `change`, staged in a fresh
/// state directory.
fn preset_digest(change: impl FnOnce(&mut LlamaConfig, &mut GpuDevice)) -> String {
    let root = private_temp();
    let mut config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    let mut gpu = device(unreadable_gpu());
    change(&mut config, &mut gpu);
    config.prepare_blocking(Some(&gpu)).unwrap().preset_digest
}

#[test]
fn the_vram_records_key_ignores_only_the_context_and_output_sizes() {
    let base = preset_digest(|_, _| {});
    assert_eq!(base, preset_digest(|_, _| {}));
    // The context size is the record's second key; the output limit does
    // not change what the worker allocates.
    assert_eq!(
        base,
        preset_digest(|config, _| {
            config.context_tokens = 8192;
            config.output_tokens = 512;
        })
    );
    for changed in [
        preset_digest(|config, _| config.backend = "other-backend".into()),
        preset_digest(|_, gpu| gpu.uuid = "GPU-other".into()),
        preset_digest(|_, gpu| gpu.driver = "590.1".into()),
        preset_digest(|config, _| config.model_id = "other-model".into()),
        // Another quantization tier under the same file names.
        preset_digest(|config, _| config.placement.gpu_bytes -= 1),
        preset_digest(|config, _| config.placement.host_bytes += 1),
        preset_digest(|config, _| config.placement.projector_bytes -= 1),
        // A weights or projector file replaced under the same name.
        preset_digest(|config, _| {
            fs::write(&config.weights, b"GGUF\x03 a different file").unwrap();
        }),
        preset_digest(|config, _| {
            fs::write(&config.projector, b"GGUF\x03 a smaller projector").unwrap();
        }),
        preset_digest(|config, _| {
            let renamed = config.projector.with_file_name("projector-q8.gguf");
            fs::rename(&config.projector, &renamed).unwrap();
            config.projector = renamed;
        }),
    ] {
        assert_ne!(base, changed);
    }
}

#[test]
fn the_vram_records_key_covers_the_runtime_keys_router_arguments_and_placement() {
    let base = PresetKey {
        backend: "fixture-backend",
        device: Some(("GPU-00000001-2345-6789-abcd-ef0123456789", "580.95.05")),
        model: "version = 1\n[local-qwen4]\nmodel = weights/model.gguf\nmmproj = projector.gguf\n",
        runtime: "sleep-idle-seconds = -1\ndevice = CUDA0\nn-gpu-layers = all\nfit = off\n",
        router_arguments: &ROUTER_ARGUMENTS,
        placement: WeightPlacement {
            gpu_bytes: 17_157_345_792,
            host_bytes: 12_071_609_728,
            projector_bytes: 899_263_424,
        },
        files: [("model.gguf", 29_715_747_712), ("mmproj.gguf", 899_283_680)],
    };
    let digest = base.digest();
    assert_eq!(digest.len(), 64);
    let fewer_arguments = &ROUTER_ARGUMENTS[..ROUTER_ARGUMENTS.len() - 2];
    let runtime =
        "sleep-idle-seconds = -1\ndevice = CUDA0\nn-gpu-layers = all\nfit-target = 1024\n";
    let changed = [
        PresetKey { runtime, ..base },
        PresetKey {
            router_arguments: fewer_arguments,
            ..base
        },
        PresetKey {
            device: None,
            ..base
        },
        PresetKey {
            placement: WeightPlacement {
                projector_bytes: 1,
                ..base.placement
            },
            ..base
        },
        PresetKey {
            files: [("model.gguf", 29_715_747_712), ("mmproj.gguf", 1)],
            ..base
        },
        PresetKey {
            files: [("model.gguf", 29_715_747_712), ("other.gguf", 899_283_680)],
            ..base
        },
    ];
    for key in changed {
        assert_ne!(key.digest(), digest);
    }
}

#[test]
fn the_capacity_preset_digest_ignores_only_the_context_and_output_sizes() {
    let placement = WeightPlacement {
        gpu_bytes: 17_157_345_792,
        host_bytes: 12_071_609_728,
        projector_bytes: 899_263_424,
    };
    let preset = |context, output| {
        PresetText::new(
            "local-qwen4",
            "model.Q3_K_M.gguf",
            context,
            output,
            Compute::FullOffload,
        )
        .text()
    };
    let base = capacity_digest(&preset(32_768, 1_024), placement);
    // A change here invalidates every Linux receipt. The digest covers the
    // placement rules as well as the preset.
    assert_eq!(
        base,
        "sha256:a9dbbc29ec49dc63e37bdd9098df234e5ee1edc4aaf48a73bf3e64786621bddc"
    );
    assert_eq!(base, capacity_digest(&preset(131_072, 4_096), placement));
    let text = |weights, compute| PresetText::new("local-qwen4", weights, 32_768, 1_024, compute);
    let cpu = text("model.Q3_K_M.gguf", Compute::Cpu).text();
    let tier = text("model.Q4_K_M.gguf", Compute::FullOffload).text();
    let partial = text("model.Q3_K_M.gguf", Compute::PartialOffload).text();
    // Partial offload lets llama.cpp fit the model, as production did
    // before it failed loudly.
    assert!(
        partial.contains("device = CUDA0\nfit-target = 1024\n"),
        "{partial}"
    );
    assert!(!partial.contains("fit = off"), "{partial}");
    for changed in [
        capacity_digest(&cpu, placement),
        capacity_digest(&tier, placement),
        capacity_digest(&partial, placement),
        capacity_digest(
            &preset(32_768, 1_024).replace("fit = off", "fit = on"),
            placement,
        ),
        capacity_digest(
            &preset(32_768, 1_024),
            WeightPlacement {
                projector_bytes: 1,
                ..placement
            },
        ),
    ] {
        assert_ne!(base, changed);
    }

    // The catalog's preset digest is stable and leaves out the placeholders.
    let entry =
        quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap();
    let files = quip_models::catalog::linux_model_files(entry);
    let digest = capacity_preset_digest(entry.id, files);
    assert!(
        digest.starts_with("sha256:") && digest.len() == 71,
        "{digest}"
    );
    assert_eq!(digest, capacity_preset_digest(entry.id, files));
    // Every probe measures with the full-offload keys, so the receipt's
    // digest is theirs whatever `allow_partial_offload` says.
    let full = PresetText::new(entry.id, files.weights, 32_768, 1_024, Compute::FullOffload);
    assert_eq!(
        digest,
        capacity_digest(
            &full.text(),
            WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes),
        )
    );
}

#[test]
fn the_cpu_fixture_profile_keeps_every_layer_off_the_gpu() {
    let root = private_temp();
    let config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    let Prepared { command, .. } = config.prepare_blocking(None).unwrap();
    let preset = fs::read_to_string(config.working_directory.join("models.ini")).unwrap();
    assert!(preset.contains("device = none\nngl = 0\n"));
    assert!(preset.contains("sleep-idle-seconds = -1\n"));
    for key in ["n-gpu-layers", "fit = ", "fit-target", "CUDA0"] {
        assert!(!preset.contains(key), "{key}");
    }
    drop(command);
}

#[test]
fn busy_or_ambiguous_router_status_never_authorizes_shutdown() {
    let active = b"llamacpp:requests_processing 1\nllamacpp:requests_deferred 0\n";
    let queued = b"llamacpp:requests_processing 0\nllamacpp:requests_deferred 1\n";
    let idle = b"llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n";
    let requests =
        |bytes: &[u8]| parse_metrics(bytes).map(|metrics| (metrics.processing, metrics.deferred));
    assert_eq!(requests(active).unwrap(), (1, 0));
    assert_eq!(requests(queued).unwrap(), (0, 1));
    assert_eq!(requests(idle).unwrap(), (0, 0));
    assert!(requests(b"llamacpp:requests_processing 0\n").is_err());
    assert!(requests(&[&idle[..], &idle[..]].concat()).is_err());
    assert!(model_state(br#"{"data":[]}"#, "local-qwen4").is_err());
    assert!(
        model_state(
            br#"{"data":[{"id":"foreign","status":{"value":"unloaded"}}]}"#,
            "local-qwen4"
        )
        .is_err()
    );
}

#[test]
fn metrics_read_the_token_counters_in_the_pinned_server_format() {
    // The pinned server prints every metric as a double after its HELP and
    // TYPE lines, so totals from a million up use exponent notation.
    let metrics = b"# HELP llamacpp:prompt_tokens_total Number of prompt tokens processed.\n\
        # TYPE llamacpp:prompt_tokens_total counter\n\
        llamacpp:prompt_tokens_total 1.23457e+06\n\
        # HELP llamacpp:tokens_predicted_total Number of generation tokens processed.\n\
        # TYPE llamacpp:tokens_predicted_total counter\n\
        llamacpp:tokens_predicted_total 4096\n\
        llamacpp:prompt_seconds_total 164.598\n\
        llamacpp:tokens_predicted_seconds_total 37.2364\n\
        llamacpp:n_decode_total 4130\n\
        llamacpp:requests_processing 0\n\
        llamacpp:requests_deferred 0\n";
    assert_eq!(
        parse_metrics(metrics).unwrap(),
        Metrics {
            processing: 0,
            deferred: 0,
            work: Some(WorkCounters {
                prompt_tokens: 1_234_570.0,
                predicted_tokens: 4_096.0,
                prompt_seconds: Some(164.598),
                predicted_seconds: Some(37.2364),
                decodes: Some(4_130.0),
            }),
        }
    );
    // A server without the time totals still reports its token totals.
    let tokens_only = b"llamacpp:prompt_tokens_total 12\nllamacpp:tokens_predicted_total 3\n\
        llamacpp:n_decode_total oops\nllamacpp:requests_processing 0\n\
        llamacpp:requests_deferred 0\n";
    let work = parse_metrics(tokens_only).unwrap().work.unwrap();
    assert_eq!(
        (work.prompt_tokens, work.prompt_seconds, work.decodes),
        (12.0, None, None)
    );
    // Missing, repeated or malformed counters leave the request counts
    // usable and the token counters unknown.
    let requests = "llamacpp:requests_processing 1\nllamacpp:requests_deferred 2\n";
    for counters in [
        "",
        "llamacpp:prompt_tokens_total 12\n",
        "llamacpp:prompt_tokens_total 12\nllamacpp:tokens_predicted_total nan\n",
        "llamacpp:prompt_tokens_total -1\nllamacpp:tokens_predicted_total 3\n",
        "llamacpp:prompt_tokens_total 1\nllamacpp:prompt_tokens_total 2\n\
         llamacpp:tokens_predicted_total 3\n",
    ] {
        let metrics = parse_metrics(format!("{counters}{requests}").as_bytes()).unwrap();
        assert_eq!((metrics.processing, metrics.deferred), (1, 2), "{counters}");
        assert_eq!(metrics.work, None, "{counters}");
    }
}

#[test]
fn model_state_reads_a_failed_load_and_its_exit_code() {
    let status = |status: serde_json::Value| {
        let models = serde_json::json!({
            "data": [{"id": "local-qwen4", "aliases": [], "status": status}],
            "object": "list",
        });
        model_state(models.to_string().as_bytes(), "local-qwen4")
    };
    for (value, state) in [
        ("loaded", ModelState::Loaded),
        ("loading", ModelState::Loading),
        ("unloaded", ModelState::Unloaded),
        ("sleeping", ModelState::Sleeping),
    ] {
        let parsed = status(serde_json::json!({"value": value, "args": ["--ctx-size", "4096"]}));
        assert_eq!(parsed.unwrap(), state);
    }
    // Recorded from the pinned router after a worker exited during its load.
    assert_eq!(
        status(serde_json::json!({
            "value": "unloaded",
            "args": [],
            "exit_code": 1,
            "failed": true,
        }))
        .unwrap(),
        ModelState::Failed { exit_code: 1 }
    );
    // A failed model holds no weights and reports no activity.
    assert_eq!(
        model_activity(ModelState::Failed { exit_code: 1 }, (0, 0)),
        model_activity(ModelState::Unloaded, (0, 0))
    );
    for malformed in [
        serde_json::json!({"value": "unloaded", "failed": true}),
        serde_json::json!({"value": "unloaded", "failed": true, "exit_code": 0}),
        serde_json::json!({"value": "loaded", "failed": true, "exit_code": 1}),
        serde_json::json!({"value": "unloaded", "failed": "yes", "exit_code": 1}),
        serde_json::json!({"value": "unloaded", "failed": true, "exit_code": "1"}),
        serde_json::json!({"value": "unloaded", "failed": true, "exit_code": 4_294_967_296_u64}),
        serde_json::json!({"value": "downloading"}),
        serde_json::json!({"failed": false}),
    ] {
        assert!(
            matches!(status(malformed.clone()), Err(LlamaError::InvalidStatus)),
            "{malformed}"
        );
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod linux {
    use super::*;
    use crate::engine::llama::fake_router::memory;
    use quip_types::EngineActivity;
    use std::{
        io::{BufRead, BufReader},
        net::TcpStream,
    };

    #[test]
    fn router_fixture_child() {
        let Ok(port) = std::env::var("QUIP_TEST_LLAMA_FIXTURE_PORT") else {
            return;
        };
        // The model the router serves, `local-qwen4` unless the launch names
        // the catalog model as a managed plan does.
        let model_id =
            std::env::var("QUIP_TEST_LLAMA_FIXTURE_MODEL").unwrap_or_else(|_| "local-qwen4".into());
        let listener = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
        let key = fs::read_to_string("api-key").unwrap();
        let expected = format!("Bearer {}", key.trim_end());
        let mut initializing = true;
        // Stands in for the router's per-model llama-server child.
        let mut model: Option<std::process::Child> = None;
        // Open `/models/sse` streams.
        let mut streams: Vec<TcpStream> = Vec::new();
        let publish = |streams: &mut Vec<TcpStream>, data: serde_json::Value| {
            let event = serde_json::json!({
                "model": model_id,
                "event": "status_change",
                "data": data,
            });
            streams.retain_mut(|stream| write!(stream, "data: {event}\n\n").is_ok());
        };
        for incoming in listener.incoming() {
            let mut incoming = incoming.unwrap();
            let mut request = BufReader::new(&incoming);
            let mut line = String::new();
            request.read_line(&mut line).unwrap();
            let method = line.split_whitespace().next().unwrap_or("").to_owned();
            let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
            let mut authorized = false;
            let mut length = 0;
            loop {
                line.clear();
                if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("authorization") {
                        authorized = value.trim() == expected;
                    } else if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut payload = vec![0; length];
            std::io::Read::read_exact(&mut request, &mut payload).unwrap();
            if authorized && method == "GET" && path == "/models/sse" {
                write!(
                    incoming,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                streams.push(incoming);
                continue;
            }
            let state = fs::read_to_string("model-state").unwrap_or_else(|_| "unloaded".into());
            let (status, body) = if !authorized {
                ("401 Unauthorized", "{}".to_owned())
            } else if path == "/v1/models" && initializing {
                initializing = false;
                ("503 Service Unavailable", "{}".to_owned())
            } else if method == "POST" && path == "/models/load" {
                // Quip loads the model explicitly before dispatch.
                let body: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                if body != serde_json::json!({"model": model_id}) || state != "unloaded" {
                    ("400 Bad Request", "{}".into())
                } else {
                    publish(
                        &mut streams,
                        serde_json::json!({"status": "loading", "progress": {
                            "stages": ["text_model"], "current": "text_model", "value": 0.0,
                        }}),
                    );
                    let child = std::process::Command::new("/bin/sleep")
                        .arg("600")
                        .spawn()
                        .unwrap();
                    fs::write("model-pid", child.id().to_string()).unwrap();
                    fs::write("model-state", "loaded").unwrap();
                    model = Some(child);
                    // The worker's memory report, as the test wrote it.
                    let mut loaded = serde_json::json!({"status": "loaded"});
                    if let Ok(memory) = fs::read("memory") {
                        loaded["memory"] = serde_json::from_slice(&memory).unwrap();
                    }
                    publish(&mut streams, loaded);
                    ("200 OK", r#"{"success":true}"#.into())
                }
            } else if method == "POST" && path == "/v1/chat/completions" {
                // Without autoload the router refuses an unloaded model.
                if state == "unloaded" {
                    (
                        "400 Bad Request",
                        r#"{"error":{"code":400,"message":"model is not loaded"}}"#.into(),
                    )
                } else {
                    ("200 OK", "{}".into())
                }
            } else if method == "POST" && path == "/models/unload" {
                let body: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                if body != serde_json::json!({"model": model_id}) {
                    ("400 Bad Request", "{}".into())
                } else if state == "loaded" || state == "sleeping" {
                    if let Some(mut child) = model.take() {
                        child.kill().unwrap();
                        child.wait().unwrap();
                    }
                    let mut unloads = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open("unloads")
                        .unwrap();
                    writeln!(unloads, "unload").unwrap();
                    fs::write("model-state", "unloaded").unwrap();
                    ("200 OK", r#"{"success":true}"#.into())
                } else {
                    ("400 Bad Request", "{}".into())
                }
            } else if path == "/v1/models" {
                (
                    "200 OK",
                    serde_json::json!({"data": [{"id": model_id, "status": {"value": state}}]})
                        .to_string(),
                )
            } else if path == format!("/metrics?model={model_id}&autoload=false") {
                ("200 OK", fs::read_to_string("metrics").unwrap())
            } else {
                ("404 Not Found", "{}".into())
            };
            write!(
                incoming,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    }

    async fn launch_router(config: LlamaConfig) -> LlamaEngine {
        launch_router_on(config, None).await
    }

    async fn launch_router_on(config: LlamaConfig, device: Option<GpuDevice>) -> LlamaEngine {
        write_fixture_router(&config);
        LlamaEngine::launch(config, device).await.unwrap()
    }

    /// Replace `config`'s executable with a script that runs
    /// [`router_fixture_child`] for `config`'s model on the port the engine
    /// passes.
    fn write_fixture_router(config: &LlamaConfig) {
        let quote = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
        let runner = std::env::current_exe().unwrap();
        let wrapper = format!(
            "#!/bin/sh\nexport QUIP_TEST_LLAMA_FIXTURE_MODEL={}\n\
             printf '%s\\n' \"$@\" > router-args\n\
             while [ \"$#\" -gt 0 ]; do\n\
             if [ \"$1\" = --port ]; then export QUIP_TEST_LLAMA_FIXTURE_PORT=\"$2\"; fi\n\
             shift\ndone\nexec {} --exact engine::llama::tests::linux::router_fixture_child\n",
            quote(&config.model_id),
            quote(runner.to_str().unwrap()),
        );
        crate::test_support::write_executable(&config.executable, &wrapper);
    }

    /// An RTX 4090 with no compute process and 24,066 MiB free, as the
    /// qualification host idled, on a host with 64 GiB of available memory.
    fn idle_gpu() -> GpuRead {
        Arc::new(|_| {
            Ok(gpu::GpuState {
                available_ram_kib: 64 * 1024 * 1024,
                free_mib: 24_066,
                total_mib: Some(24_564),
                owned: Vec::new(),
                foreign: Vec::new(),
            })
        })
    }

    /// Start a probe router for `config` on the fixture router, with an idle
    /// GPU device the fixture ignores, as a managed plan's probe would start
    /// `llama-server`. The router script goes into `runtime`.
    pub(crate) async fn launch_fixture_probe_router(
        mut config: LlamaConfig,
        preset: ProbePreset,
        runtime: PathBuf,
    ) -> Result<ProbeRouter, LlamaError> {
        config.executable = runtime.join("llama-server");
        config.library_directory = runtime;
        write_fixture_router(&config);
        ProbeRouter::launch(config, preset, Some(device(idle_gpu()))).await
    }

    /// Start `config` on the fixture router without a GPU, as a managed
    /// plan's launch would start `llama-server`. The router script goes into
    /// `runtime`, a private directory, so the provisioned environment the
    /// plan verifies stays unchanged.
    pub(crate) async fn launch_fixture_router(
        mut config: LlamaConfig,
        runtime: PathBuf,
    ) -> Result<LlamaEngine, LlamaError> {
        config.executable = runtime.join("llama-server");
        config.library_directory = runtime;
        write_fixture_router(&config);
        LlamaEngine::launch(config, None).await
    }

    /// Start `config` on a router that exits at once, as a launch whose
    /// `llama-server` cannot start does. The script goes into `runtime`.
    pub(crate) async fn launch_failing_router(
        mut config: LlamaConfig,
        runtime: PathBuf,
    ) -> Result<LlamaEngine, LlamaError> {
        config.executable = runtime.join("llama-server");
        config.library_directory = runtime;
        crate::test_support::write_executable(&config.executable, "#!/bin/sh\nexit 1\n");
        LlamaEngine::launch(config, None).await
    }

    #[tokio::test]
    async fn ownership_and_busy_stop_are_enforced_by_the_router() {
        let root = private_temp();
        let config = fixture(root.path());
        let generation = config.working_directory.clone();
        let mut engine = launch_router(config).await;
        let address = engine.control.address;
        assert!(owns_listener(engine.pid(), address).unwrap());
        assert!(!owns_listener(std::process::id(), address).unwrap());
        assert!(matches!(
            engine_lease(generation.parent().unwrap()),
            Err(LlamaError::PreviousEngineAlive)
        ));
        assert_eq!(
            engine.status().await.unwrap(),
            Some(EngineActivity {
                loaded_models: 0,
                loading_models: 0,
                sleeping_models: 0,
                active_requests: 0,
                queued_requests: 0,
            })
        );
        let gate = engine.gate();
        let lease = gate.acquire().unwrap();
        assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
        assert!(matches!(engine.stop(true).await, Err(LlamaError::Busy)));

        assert!(gate.check_dispatch().await.is_ok());
        drop(lease);
        fs::write(generation.join("model-state"), "loading").unwrap();
        assert_eq!(
            engine.status().await.unwrap(),
            Some(EngineActivity {
                loaded_models: 0,
                loading_models: 1,
                sleeping_models: 0,
                active_requests: 0,
                queued_requests: 0,
            })
        );
        assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
        fs::write(generation.join("model-state"), "loaded").unwrap();
        fs::write(
            generation.join("metrics"),
            "llamacpp:requests_processing 1\nllamacpp:requests_deferred 2\n",
        )
        .unwrap();
        assert_eq!(
            engine.status().await.unwrap(),
            Some(EngineActivity {
                loaded_models: 1,
                loading_models: 0,
                sleeping_models: 0,
                active_requests: 1,
                queued_requests: 2,
            })
        );
        assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
        fs::write(generation.join("model-state"), "sleeping").unwrap();
        fs::remove_file(generation.join("metrics")).unwrap();
        // A sleeping child is resident without weights, unlike an unloaded model.
        assert_eq!(
            engine.status().await.unwrap(),
            Some(EngineActivity {
                loaded_models: 0,
                loading_models: 0,
                sleeping_models: 1,
                active_requests: 0,
                queued_requests: 0,
            })
        );
        let permit = engine.prepare_stop().await.unwrap();
        assert!(gate.acquire().is_err());
        engine.stop_prepared(permit).await.unwrap();
        assert!(gate.acquire().is_err());
        assert_eq!(engine.status().await.unwrap(), None);
        // The real router stops its worker when it stops. The fixture's
        // worker from the explicit load inherited the lease, so end it here.
        kill_process(model_pid(&generation), Signal::KILL).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while engine_lease(generation.parent().unwrap()).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the lease stayed held"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Run a dispatch check until it waits for the GPU, then cancel it.
    async fn waiting_dispatch(engine: &LlamaEngine, gate: &dyn InferenceGate) -> String {
        let mut dispatch = gate.check_dispatch();
        let message = timeout(Duration::from_secs(15), async {
            loop {
                tokio::select! {
                    result = &mut dispatch => panic!("the dispatch must wait, not end with {result:?}"),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                if let Some(message) = engine.gpu_wait() {
                    return message;
                }
            }
        })
        .await
        .expect("the dispatch never waited");
        drop(dispatch);
        assert_eq!(engine.gpu_wait(), None);
        message
    }

    async fn wait_for_state(engine: &mut LlamaEngine, expected: EngineActivity) {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let status = engine.status().await.unwrap();
            if status == Some(expected) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "router stayed at {status:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn request(engine: &LlamaEngine) {
        let response = engine
            .control
            .client
            .post(format!(
                "http://{}/v1/chat/completions",
                engine.control.address
            ))
            .bearer_auth(&engine.control.api_key)
            .body(r#"{"model":"local-qwen4"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    fn model_pid(generation: &Path) -> Pid {
        let pid = fs::read_to_string(generation.join("model-pid")).unwrap();
        Pid::from_raw(pid.parse().unwrap()).unwrap()
    }

    fn unloads(generation: &Path) -> usize {
        fs::read_to_string(generation.join("unloads")).map_or(0, |unloads| unloads.lines().count())
    }

    #[tokio::test]
    async fn idle_release_ends_the_model_child_and_the_next_request_reloads_it() {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.idle_timeout_seconds = 1;
        let generation = config.working_directory.clone();
        let mut engine = launch_router(config).await;
        let idle = "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n";
        fs::write(generation.join("metrics"), idle).unwrap();
        let loaded = EngineActivity {
            loaded_models: 1,
            loading_models: 0,
            sleeping_models: 0,
            active_requests: 0,
            queued_requests: 0,
        };
        let unloaded = EngineActivity {
            loaded_models: 0,
            ..loaded
        };
        let gate = engine.gate();

        let lease = gate.acquire().unwrap();
        gate.check_dispatch().await.unwrap();
        request(&engine).await;
        let first = model_pid(&generation);
        assert_eq!(engine.status().await.unwrap(), Some(loaded));
        // A held lease covers admitted, queued, loading and running work.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(engine.status().await.unwrap(), Some(loaded));
        assert!(rustix::process::test_kill_process(first).is_ok());
        drop(lease);

        wait_for_state(&mut engine, unloaded).await;
        assert_eq!(unloads(&generation), 1);
        assert!(rustix::process::test_kill_process(first).is_err());

        let lease = gate.acquire().unwrap();
        gate.check_dispatch().await.unwrap();
        request(&engine).await;
        let second = model_pid(&generation);
        assert_ne!(first, second);
        assert_eq!(engine.status().await.unwrap(), Some(loaded));
        // Router-reported work outside Quip's leases also keeps the model.
        fs::write(
            generation.join("metrics"),
            "llamacpp:requests_processing 1\nllamacpp:requests_deferred 0\n",
        )
        .unwrap();
        drop(lease);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(unloads(&generation), 1);
        assert!(rustix::process::test_kill_process(second).is_ok());
        fs::write(generation.join("metrics"), idle).unwrap();
        wait_for_state(&mut engine, unloaded).await;
        assert_eq!(unloads(&generation), 2);
        assert!(rustix::process::test_kill_process(second).is_err());

        engine.stop(false).await.unwrap();
        assert_eq!(engine.status().await.unwrap(), None);
    }

    #[tokio::test]
    async fn forced_engine_stop_reaps_the_owned_router_while_inference_is_admitted() {
        let root = private_temp();
        let config = fixture(root.path());
        let generation = config.working_directory.clone();
        let mut engine = launch_router(config).await;
        let gate = engine.gate();
        let lease = gate.acquire().unwrap();
        fs::write(generation.join("model-state"), "loading").unwrap();
        assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));

        engine.stop_owned().await.unwrap();

        assert_eq!(engine.status().await.unwrap(), None);
        assert!(gate.acquire().is_err());
        assert!(engine_lease(generation.parent().unwrap()).is_ok());
        drop(lease);
    }

    #[tokio::test]
    async fn a_gpu_launch_checks_each_load_and_unloads_a_spilled_one() {
        let root = private_temp();
        let config = fixture(root.path());
        let generation = config.working_directory.clone();
        // Production wiring: a GPU device turns on GPU admission, the
        // placement check, the event stream reader and the GPU reading. The
        // driver reports no per-process VRAM here, so nothing is recorded.
        let foreign = Arc::new(AtomicBool::new(false));
        let python = foreign.clone();
        let gpu = device(Arc::new(move |_| {
            Ok(gpu::GpuState {
                available_ram_kib: 64 * 1024 * 1024,
                free_mib: 24_066,
                total_mib: Some(24_564),
                owned: Vec::new(),
                foreign: if python.load(Ordering::Acquire) {
                    vec![gpu::ComputeApp {
                        pid: 48_213,
                        name: Some("python3".into()),
                        used_mib: Some(600),
                    }]
                } else {
                    Vec::new()
                },
            })
        }));
        let mut engine = launch_router_on(config, Some(gpu)).await;
        let gate = engine.gate();
        // The worker's memory report puts the expert tensors of one layer
        // (330 MiB) on the host instead of CUDA0.
        let layer = 346_030_080;
        let spilled = memory(17_157_376_512 - layer, 12_060_602_368 + layer);
        fs::write(generation.join("memory"), spilled.to_string()).unwrap();
        fs::write(
            generation.join("metrics"),
            "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n",
        )
        .unwrap();

        // Another compute job holds the dispatch before any load.
        let lease = gate.acquire().unwrap();
        foreign.store(true, Ordering::Release);
        assert_eq!(
            waiting_dispatch(&engine, gate.as_ref()).await,
            "Another compute job is using the GPU. Process 48213 (python3) uses 600 MiB."
        );
        // The router never saw a load.
        assert!(!generation.join("model-state").exists());
        foreign.store(false, Ordering::Release);

        // A spilled load is unloaded. With no record of a full load and no
        // other compute process, the context does not fit, so the dispatch
        // fails instead of waiting for a GPU change.
        assert_eq!(
            gate.check_dispatch().await.unwrap_err(),
            "llama.cpp loaded local-qwen4 with part of it on the CPU instead of the GPU (the \
             router reports 16,032 MiB of weights on the GPU; full offload puts at least 16,198 \
             MiB there), so Quip unloaded it. The weights and the 4,096-token context must fit \
             in free GPU memory; free GPU memory or lower context_tokens"
        );
        let first = model_pid(&generation);
        assert_eq!(unloads(&generation), 1);
        assert!(rustix::process::test_kill_process(first).is_err());
        assert_eq!(
            fs::read_to_string(generation.join("model-state")).unwrap(),
            "unloaded"
        );
        drop(lease);

        // A full report verifies the next load, and the verified worker is
        // kept.
        fs::write(
            generation.join("memory"),
            memory(17_157_376_512, 12_060_602_368).to_string(),
        )
        .unwrap();
        let lease = gate.acquire().unwrap();
        gate.check_dispatch().await.unwrap();
        let second = model_pid(&generation);
        assert_ne!(first, second);
        gate.check_dispatch().await.unwrap();
        assert_eq!(model_pid(&generation), second);
        assert_eq!(unloads(&generation), 1);
        assert!(rustix::process::test_kill_process(second).is_ok());
        drop(lease);

        engine.stop(false).await.unwrap();
        kill_process(second, Signal::KILL).unwrap();
    }

    #[tokio::test]
    async fn a_gpu_launch_sizes_an_unrecorded_load_by_the_planning_estimate() {
        let root = private_temp();
        let config = fixture(root.path());
        let generation = config.working_directory.clone();
        // At 4,096 tokens the fixture's weights and projector, the estimated
        // context memory, the reserve and the creep allowance need 19,413
        // MiB; the weights, projector and fixed overhead alone need 18,757.
        let gpu = device(Arc::new(|_| {
            Ok(gpu::GpuState {
                available_ram_kib: 64 * 1024 * 1024,
                free_mib: 19_000,
                total_mib: Some(24_564),
                owned: Vec::new(),
                foreign: Vec::new(),
            })
        }));
        let mut engine = launch_router_on(config, Some(gpu)).await;
        let gate = engine.gate();
        let lease = gate.acquire().unwrap();
        assert_eq!(
            waiting_dispatch(&engine, gate.as_ref()).await,
            "GPU has 19,000 MiB free; the 4,096-token context needs an estimated 19,413 MiB. No \
             compute process uses the GPU. Unless a display or other non-compute use releases \
             memory, the context does not fit this GPU; lower context_tokens."
        );
        // The router never saw a load.
        assert!(!generation.join("model-state").exists());
        drop(lease);
        engine.stop(false).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an extracted pinned native llama-server and its system libraries"]
    async fn pinned_router_refuses_unloaded_requests_and_reports_a_failed_load_with_its_exit_code()
    {
        let artifact = PathBuf::from(std::env::var_os("QUIP_TEST_LLAMA_APP").unwrap());
        let root = private_temp();
        let config = fixture(root.path());
        fs::copy(artifact.join("llama-server"), &config.executable).unwrap();
        for file in fs::read_dir(artifact).unwrap() {
            let file = file.unwrap();
            if file.file_name().to_string_lossy().starts_with("lib") {
                symlink(file.path(), config.library_directory.join(file.file_name())).unwrap();
            }
        }
        let generation = config.working_directory.clone();
        let mut engine = LlamaEngine::launch(config, None).await.unwrap();
        let address = engine.control.address;
        let response = engine
            .control
            .client
            .get(format!("http://{address}/v1/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(matches!(
            engine.control.model_state("local-qwen4").await.unwrap(),
            ModelState::Unloaded
        ));
        // Without autoload a request does not start a worker.
        let refused = async || {
            let response = engine
                .control
                .client
                .post(format!("http://{address}/v1/chat/completions"))
                .bearer_auth(&engine.control.api_key)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(r#"{"model":"local-qwen4","messages":[{"role":"user","content":"hi"}]}"#)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body: serde_json::Value =
                serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            assert_eq!(body["error"]["message"], "model is not loaded");
        };
        refused().await;
        assert!(matches!(
            engine.control.model_state("local-qwen4").await.unwrap(),
            ModelState::Unloaded
        ));
        // The event stream carries the worker's loading progress.
        let reports = placement::MemoryReports::new();
        let pid = engine.pid();
        let _stream = placement::watch_memory_reports(
            Router {
                control: engine.control.clone(),
                model_id: "local-qwen4".into(),
                owned: Arc::new(move || owns_listener(pid, address).unwrap_or(false)),
            },
            reports.clone(),
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        let gate = engine.gate();
        let lease = gate.acquire().unwrap();
        // The fixture weights are only a GGUF header, so the explicit load
        // fails and dispatch is refused with the worker's exit code.
        let error = gate.check_dispatch().await.unwrap_err();
        assert!(
            error.starts_with(
                "model name=local-qwen4 failed to load: its llama.cpp worker exited with code "
            ),
            "{error}"
        );
        assert!(matches!(
            engine.control.model_state("local-qwen4").await.unwrap(),
            ModelState::Failed { .. }
        ));
        // The worker reported its first 0% sample before it failed.
        assert!(reports.advances() >= 1);
        refused().await;
        drop(lease);
        engine.stop(false).await.unwrap();
        assert!(engine_lease(generation.parent().unwrap()).is_ok());
    }
}
