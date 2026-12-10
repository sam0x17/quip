use quip_types::{
    ClientAction, ClientRequest, EngineActivity, EngineBackend, EngineCommand, EngineStatus,
    ErrorCode, ProtocolError, ServerResponse, ServerResult,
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
        gpu_wait: None,
    };
    let external = EngineStatus {
        backend: EngineBackend::External,
        inhibited: false,
        process_id: None,
        activity: None,
        affected_runs: Vec::new(),
        gpu_wait: None,
    };
    let refuses_external_control = ProtocolError {
        code: ErrorCode::InvalidRequest,
        message: "the inference backend is externally managed".into(),
    };

    for (arguments, expected, result) in [
        (&["status"][..], EngineCommand::Status, Ok(external)),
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
