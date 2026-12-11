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

/// Written by a mock server whose port was taken before it could listen.
const PORT_TAKEN: &str = "port-taken";

pub(crate) async fn start_mock(base: &Path) -> Result<OmlxEngine, OmlxError> {
    // Other parallel tests can claim the ephemeral port after we release it:
    // before the engine checks it, or, as the mock server reports, after the
    // check and before the server listens, when it exits like a crash. An
    // outgoing connection's local port is one such claim.
    for _ in 0..5 {
        let prepared = prepared(base, spare_port());
        let command = fixture_command(&prepared);
        match OmlxEngine::start(&prepared, command, Duration::from_secs(5)).await {
            Err(OmlxError::AddressInUse) => continue,
            Err(OmlxError::StartupExit) if fs::remove_file(base.join(PORT_TAKEN)).is_ok() => {
                continue;
            }
            result => return result,
        }
    }
    Err(OmlxError::AddressInUse)
}

/// The route of the request on `stream` and whether it carries the fixture's
/// key, or `None` if the connection fails or closes before its request line.
fn read_request(stream: &std::net::TcpStream) -> Option<(String, bool)> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let route = line.split_ascii_whitespace().nth(1)?.to_owned();
    let mut authenticated = false;
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 || line == "\r\n" {
            return Some((route, authenticated));
        }
        authenticated |= line.trim().split_once(':').is_some_and(|(key, value)| {
            key.eq_ignore_ascii_case("authorization")
                && value.trim() == format!("Bearer {FIXTURE_KEY}")
        });
    }
}

#[test]
#[ignore = "invoked as the managed child by lifecycle tests"]
fn mock_server() {
    let Ok(port) = std::env::var("QUIP_OMLX_TEST_PORT") else {
        return;
    };
    let listen = match TcpListener::bind((Ipv4Addr::LOCALHOST, port.parse::<u16>().unwrap())) {
        Ok(listen) => listen,
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            fs::write(PORT_TAKEN, &port).unwrap();
            return;
        }
        Err(error) => panic!("mock server could not listen: {error}"),
    };
    // A connection that fails or closes before its request line, such as a
    // status check that timed out or another test's probe of a port it once
    // held, is skipped: exiting would read as a crashed engine.
    for stream in listen.incoming() {
        let Ok(mut stream) = stream else {
            continue;
        };
        let Some((route, authenticated)) = read_request(&stream) else {
            continue;
        };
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
                        "status": "ok", "version": version, "models_discovered": 2,
                        "models_loaded": loaded, "models_loading": loading,
                    "active_requests": active, "waiting_requests": waiting,
                    "model_memory_used": u64::from(loaded) * 4096,
                    })
                    .to_string(),
                )
            }
            "/v1/models" if authenticated => (
                200,
                r#"{"data":[{"id":"local-qwen4"},{"id":"local-qwen4-2"}]}"#.into(),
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
