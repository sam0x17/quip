use quip_types::{
    ClientAction, ClientRequest, EngineActivity, EngineBackend, EngineCommand, EngineStatus,
    ErrorCode, ModelCommand, ModelJobList, ModelReply, ProtocolError, ServerResponse, ServerResult,
};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::Command,
};

#[tokio::test]
async fn engine_commands_forward_force_and_report_daemon_results() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let state = directory.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let listener = UnixListener::bind(state.join("daemon.sock")).unwrap();
    let managed = EngineStatus {
        backend: EngineBackend::Omlx,
        inhibited: false,
        process_id: Some(123),
        activity: Some(EngineActivity {
            loaded_models: 1,
            loading_models: 0,
            sleeping_models: 0,
            active_requests: 0,
            queued_requests: 0,
        }),
        affected_runs: Vec::new(),
        gpus: Vec::new(),
        next_gpus: None,
        gpu_switch_error: None,
        gpu_budgets: Vec::new(),
        assignments: Vec::new(),
        pool: None,
        gpu_wait: None,
        probe: None,
    };
    let external = EngineStatus {
        backend: EngineBackend::External,
        inhibited: false,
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
    };
    let refuses_external_control = ProtocolError::new(
        ErrorCode::InvalidRequest,
        "the inference backend is externally managed",
    );

    // `quip engine status` prints the wait; the comparison below reads it
    // back from the output.
    let waiting = EngineStatus {
        backend: EngineBackend::LlamaCpp,
        gpu_wait: Some(
            "Another compute job is using the GPU. Process 48213 (python3) uses 600 MiB.".into(),
        ),
        ..managed.clone()
    };
    for (arguments, expected, result) in [
        (&["status"][..], EngineCommand::Status, Ok(external)),
        (&["status"][..], EngineCommand::Status, Ok(waiting)),
        (&["start"], EngineCommand::Start, Ok(managed.clone())),
        (
            &["stop"],
            EngineCommand::Stop { force: false },
            Ok(EngineStatus {
                inhibited: true,
                process_id: None,
                activity: None,
                ..managed.clone()
            }),
        ),
        (
            &["stop", "--force"],
            EngineCommand::Stop { force: true },
            Err(refuses_external_control),
        ),
        (
            &["restart", "--force"],
            EngineCommand::Restart { force: true },
            Ok(managed),
        ),
    ] {
        let response = result.clone();
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_remove("HOME")
            .arg("--state-dir")
            .arg(&state)
            .arg("--config-dir")
            .arg(directory.path().join("config"))
            .arg("engine")
            .args(arguments)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(8), async {
            let (_, output) = tokio::join!(
                async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let request: ClientRequest = serde_json::from_str(&line).unwrap();
                    assert!(matches!(request.action, ClientAction::Engine(command) if command == expected));
                    let response = ServerResponse {
                        version: request.version,
                        request_id: request.request_id,
                        result: response.map(ServerResult::Engine),
                    };
                    let mut bytes = serde_json::to_vec(&response).unwrap();
                    bytes.push(b'\n');
                    stream.write_all(&bytes).await.unwrap();
                },
                command.output(),
            );
            output.unwrap()
        })
        .await
        .unwrap();
        match result {
            Ok(status) => {
                assert!(output.status.success(), "{output:?}");
                let actual: EngineStatus = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(actual, status);
            }
            Err(error) => {
                assert_eq!(output.status.code(), Some(1), "{output:?}");
                assert!(output.stdout.is_empty());
                let stderr = String::from_utf8(output.stderr).unwrap();
                assert!(stderr.contains(&error.message), "{stderr}");
            }
        }
    }
    assert!(!directory.path().join("config").exists());
}

#[tokio::test]
async fn status_shows_why_a_model_dispatch_waits_for_the_gpu() {
    let message = "GPU has 22,018 MiB free; the 184,320-token context needs 23,968 MiB. \
                   No compute process accounts for the memory in use: it is non-compute GPU \
                   memory use (display or graphics).";
    let waiting = EngineStatus {
        backend: EngineBackend::LlamaCpp,
        inhibited: false,
        process_id: Some(4242),
        activity: None,
        affected_runs: Vec::new(),
        gpus: vec!["GPU 0".into(), "GPU 1".into()],
        next_gpus: Some(quip_types::NextGpus {
            gpus: vec!["GPU 0".into()],
            waiting_for: "nothing to use the engine".into(),
            blocked: None,
        }),
        gpu_switch_error: None,
        gpu_budgets: vec![quip_types::GpuBudget {
            device_id: "card".into(),
            label: "GPU 0".into(),
            cached_total_mib: Some(24576),
            percent: 75,
            budget_mib: Some(18432),
            launched_percent: Some(100),
        }],
        assignments: Vec::new(),
        pool: Some(Box::new(quip_types::EnginePool {
            slots: 5,
            limit: 5,
            occupied: 2,
            queued: 1,
            waiting_for: Some(quip_types::PoolWait::SharedContext),
            storing: 0,
            draining: 1,
            shared_tokens: Some(655_360),
            reserved_tokens: Some(524_288),
        })),
        gpu_wait: Some(message.into()),
        probe: None,
    };
    let external = ProtocolError {
        code: ErrorCode::InvalidRequest,
        message: "no daemon-owned inference engine is configured".into(),
        detail: None,
    };
    for (engine, expected) in [
        (Ok(waiting.clone()), Some(message)),
        (
            Ok(EngineStatus {
                gpu_wait: None,
                ..waiting
            }),
            None,
        ),
        (Err(external), None),
    ] {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let state = directory.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let listener = UnixListener::bind(state.join("daemon.sock")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_remove("HOME")
            .arg("--state-dir")
            .arg(&state)
            .arg("--config-dir")
            .arg(directory.path().join("config"))
            .arg("status")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(8), async {
            let (_, output) = tokio::join!(
                async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let status: ServerResult = serde_json::from_value(serde_json::json!({
                        "type": "status",
                        "data": {"journal_version": 7, "last_event": 12, "daemon_pid": 99}
                    }))
                    .unwrap();
                    // Model jobs and capacity go before the engine, which can be slow.
                    for (expected, result) in [
                        (ClientAction::Status, Ok(status)),
                        (
                            ClientAction::Models(Box::new(ModelCommand::Jobs {
                                since_revision: None,
                            })),
                            Ok(ServerResult::Models(Box::new(ModelReply::Jobs(
                                ModelJobList::default(),
                            )))),
                        ),
                        (
                            ClientAction::Capacity(Box::new(quip_types::CapacityCommand::Status)),
                            Err(ProtocolError::new(ErrorCode::InvalidRequest, "no capacity")),
                        ),
                        (
                            ClientAction::Engine(EngineCommand::Status),
                            engine.clone().map(ServerResult::Engine),
                        ),
                    ] {
                        let mut line = String::new();
                        stream.read_line(&mut line).await.unwrap();
                        let request: ClientRequest = serde_json::from_str(&line).unwrap();
                        assert_eq!(
                            serde_json::to_value(&request.action).unwrap(),
                            serde_json::to_value(&expected).unwrap()
                        );
                        let response = ServerResponse {
                            version: request.version,
                            request_id: request.request_id,
                            result,
                        };
                        let mut bytes = serde_json::to_vec(&response).unwrap();
                        bytes.push(b'\n');
                        stream.write_all(&bytes).await.unwrap();
                    }
                },
                command.output(),
            );
            output.unwrap()
        })
        .await
        .unwrap();
        assert!(output.status.success(), "{output:?}");
        let printed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(printed["type"], "status");
        assert_eq!(printed["data"]["daemon_pid"], 99);
        if engine.is_ok() {
            let pool = &printed["data"]["pool"];
            assert_eq!(pool["reserved_tokens"], 524_288);
            assert_eq!(pool["occupied"], 2);
            assert_eq!(pool["queued"], 1);
            assert_eq!(pool["waiting_for"], "shared_context");
            let cap = &printed["data"]["gpu_budgets"][0];
            assert_eq!(cap["percent"], 75);
            assert_eq!(cap["budget_mib"], 18432);
            assert_eq!(cap["launched_percent"], 100);
            assert_eq!(
                printed["data"]["gpus"],
                serde_json::json!(["GPU 0", "GPU 1"])
            );
            assert_eq!(
                printed["data"]["next_gpus"]["gpus"],
                serde_json::json!(["GPU 0"])
            );
        } else {
            assert!(printed["data"].get("pool").is_none());
            assert!(printed["data"].get("gpus").is_none());
            assert!(printed["data"].get("gpu_budgets").is_none());
            assert!(printed["data"].get("next_gpus").is_none());
        }
        assert_eq!(
            printed["data"]
                .get("gpu_wait")
                .and_then(|wait| wait.as_str()),
            expected
        );
    }
}
