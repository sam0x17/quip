use super::*;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    num::NonZeroU16,
    os::unix::fs::symlink,
};

const FIXTURE_KEY: &str = "omlx-fixture-private-key";

fn spare_port() -> NonZeroU16 {
    let listen = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    NonZeroU16::new(listen.local_addr().unwrap().port()).unwrap()
}

fn prepared(base: &Path, port: NonZeroU16) -> PreparedOmlx {
    PreparedOmlx {
        base: base.to_owned(),
        model_directory: base.join("models"),
        aliases: vec!["local-qwen4".to_owned(), "local-qwen4-2".to_owned()],
        port,
        api_key: FIXTURE_KEY.to_owned(),
    }
}

fn fixture_command(prepared: &PreparedOmlx) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "engine::omlx::tests::mock_server"])
        .env_clear()
        .env("QUIP_OMLX_TEST_PORT", prepared.port.to_string())
        .current_dir(&prepared.base)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

pub(crate) async fn start_mock(base: &Path) -> Result<OmlxEngine, OmlxError> {
    // Other parallel tests can claim the ephemeral port after we release it.
    for _ in 0..5 {
        let prepared = prepared(base, spare_port());
        let command = fixture_command(&prepared);
        match OmlxEngine::start(&prepared, command, Duration::from_secs(5)).await {
            Err(OmlxError::AddressInUse) => continue,
            result => return result,
        }
    }
    Err(OmlxError::AddressInUse)
}

/// An executable standing in for oMLX's Python in `directory`. It runs
/// [`mock_server`] on the `--port` it is given, in the generation directory
/// the managed launch starts it in, so the mock serves that generation's
/// key and aliases.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn mock_python(directory: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let runner = std::env::current_exe().unwrap();
    let python = directory.join("python");
    fs::write(
        &python,
        format!(
            "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do\n\
             if [ \"$1\" = --port ]; then export QUIP_OMLX_TEST_PORT=\"$2\"; fi\n\
             shift\ndone\nexec '{}' --ignored --exact engine::omlx::tests::mock_server\n",
            runner.to_str().unwrap().replace('\'', "'\\''")
        ),
    )
    .unwrap();
    fs::set_permissions(&python, fs::Permissions::from_mode(0o700)).unwrap();
    python
}

#[test]
#[ignore = "invoked as the managed child by lifecycle tests"]
fn mock_server() {
    let Ok(port) = std::env::var("QUIP_OMLX_TEST_PORT") else {
        return;
    };
    let listen = TcpListener::bind((Ipv4Addr::LOCALHOST, port.parse::<u16>().unwrap())).unwrap();
    // A staged generation names its key and aliases. Without one, the
    // fixture's prepared launch uses the fixture key and two aliases.
    let staged = |name: &str| {
        fs::read(name)
            .ok()
            .map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap())
    };
    let api_key = staged("settings.json").map_or_else(
        || FIXTURE_KEY.to_owned(),
        |settings| settings["auth"]["api_key"].as_str().unwrap().to_owned(),
    );
    let aliases: Vec<serde_json::Value> = staged("model_settings.json").map_or_else(
        || ["local-qwen4", "local-qwen4-2"].map(Into::into).into(),
        |models| {
            models["models"]
                .as_object()
                .unwrap()
                .values()
                .map(|model| model["model_alias"].clone())
                .collect()
        },
    );
    for stream in listen.incoming() {
        let mut stream = stream.unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let route = line.split_ascii_whitespace().nth(1).unwrap().to_owned();
        let mut authenticated = false;
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
            authenticated |= line.trim().split_once(':').is_some_and(|(key, value)| {
                key.eq_ignore_ascii_case("authorization")
                    && value.trim() == format!("Bearer {api_key}")
            });
        }
        let mode = fs::read_to_string("fixture-mode").unwrap_or_default();
        let pid = if mode == "foreign" {
            std::process::id() + 1
        } else {
            std::process::id()
        };
        let (code, body) = match route.as_str() {
            "/health" => {
                assert!(!authenticated);
                (200, format!(r#"{{"status":"healthy","pid":{pid}}}"#))
            }
            "/api/status" if authenticated && mode == "malformed" => {
                (200, r#"{"status":"ok","active_requests":0}"#.into())
            }
            "/api/status" if authenticated && mode == "too large" => (200, " ".repeat(80 * 1024)),
            "/api/status" if authenticated => {
                let version = if mode == "other version" {
                    "0.9"
                } else {
                    OMLX_VERSION
                };
                let active = u8::from(mode == "active");
                let waiting = u8::from(mode == "waiting");
                let loading = u8::from(mode == "loading");
                let loaded = u8::from(mode == "resident");
                (
                    200,
                    serde_json::json!({
                        "status": "ok", "version": version, "models_discovered": aliases.len(),
                        "models_loaded": loaded, "models_loading": loading,
                    "active_requests": active, "waiting_requests": waiting,
                    "model_memory_used": u64::from(loaded) * 4096,
                    })
                    .to_string(),
                )
            }
            "/v1/models" if authenticated => (
                200,
                serde_json::json!({
                    "data": aliases.iter().map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>(),
                })
                .to_string(),
            ),
            _ => (401, String::new()),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {code} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}

#[tokio::test]
async fn stops_only_when_inference_has_drained_and_closes_admission_afterward() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = start_mock(root.path()).await.unwrap();
    assert!(engine.status().await.unwrap().unwrap().is_idle());
    let admission = engine.admission();
    let lease = admission.try_acquire(1).unwrap();
    assert_eq!(lease.alias(), "local-qwen4-2");
    assert!(!format!("{:?}", lease.endpoint_config().unwrap()).contains(FIXTURE_KEY));
    assert!(matches!(engine.stop(false).await, Err(OmlxError::Busy)));
    drop(lease);

    for mode in ["active", "waiting", "loading"] {
        fs::write(root.path().join("fixture-mode"), mode).unwrap();
        assert!(matches!(engine.stop(false).await, Err(OmlxError::Busy)));
    }
    fs::write(root.path().join("fixture-mode"), "resident").unwrap();
    let status = engine.status().await.unwrap().unwrap();
    assert_eq!(status.loaded_models, 1);
    assert_eq!(status.accounted_model_bytes, 4096);
    engine.stop(false).await.unwrap();
    assert!(engine.status().await.unwrap().is_none());
    assert!(matches!(
        admission.try_acquire(0),
        Err(OmlxError::AdmissionClosed)
    ));
}

#[tokio::test]
async fn ordinary_stop_rejects_bad_or_foreign_status_force_stops_the_actual_child() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = start_mock(root.path()).await.unwrap();
    for mode in ["malformed", "too large"] {
        fs::write(root.path().join("fixture-mode"), mode).unwrap();
        assert!(matches!(
            engine.stop(false).await,
            Err(OmlxError::InvalidStatus)
        ));
        assert!(engine.check_live().unwrap());
    }
    fs::write(root.path().join("fixture-mode"), "foreign").unwrap();
    assert!(matches!(
        engine.stop(false).await,
        Err(OmlxError::ForeignListener)
    ));
    assert!(engine.check_live().unwrap());
    engine.stop(true).await.unwrap();
    assert!(engine.status().await.unwrap().is_none());
}

#[tokio::test]
async fn startup_refuses_unowned_ports_wrong_pids_and_unpinned_versions() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = NonZeroU16::new(listener.local_addr().unwrap().port()).unwrap();
    let occupied = prepared(root.path(), port);
    assert!(matches!(
        OmlxEngine::start(
            &occupied,
            fixture_command(&occupied),
            Duration::from_secs(5)
        )
        .await,
        Err(OmlxError::AddressInUse)
    ));
    drop(listener);

    fs::write(root.path().join("fixture-mode"), "foreign").unwrap();
    let foreign = start_mock(root.path()).await;
    assert!(
        matches!(&foreign, Err(OmlxError::ForeignListener)),
        "unexpected result: {:?}",
        foreign.err()
    );
    fs::write(root.path().join("fixture-mode"), "other version").unwrap();
    let other_version = start_mock(root.path()).await;
    assert!(
        matches!(&other_version, Err(OmlxError::VersionMismatch)),
        "unexpected result: {:?}",
        other_version.err()
    );
}

#[test]
fn launch_preserves_the_venv_executable_path_and_rejects_symlinked_logs() {
    let root = tempfile::tempdir().unwrap();
    let prepared = prepared(root.path(), NonZeroU16::new(8000).unwrap());
    let python = root.path().join("venv-python");
    symlink("/bin/sh", &python).unwrap();
    let command = prepared.command(&python).unwrap();
    assert_eq!(command.as_std().get_program(), python.as_os_str());
    assert_eq!(command.as_std().get_current_dir(), Some(root.path()));
    let args = command.as_std().get_args().collect::<Vec<_>>();
    assert_eq!(&args[..4], &["-I", "-B", "-u", "-c"]);
    assert!(!args.iter().any(|argument| argument == &FIXTURE_KEY));
    assert_eq!(
        root.path().join("omlx.log").metadata().unwrap().mode() & 0o777,
        0o600
    );
    drop(command);
    fs::remove_file(root.path().join("omlx.log")).unwrap();
    symlink(&python, root.path().join("omlx.log")).unwrap();
    assert!(prepared.command(&python).is_err());
}
