use super::*;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    num::NonZeroU16,
    os::unix::fs::symlink,
};

const FIXTURE_KEY: &str = "omlx-fixture-private-key";

fn spare_port() -> NonZeroU16 {
    let listen = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    NonZeroU16::new(listen.local_addr().unwrap().port()).unwrap()
}

fn prepared(base: &Path, port: NonZeroU16) -> PreparedOmlx {
    let mut fixture = PreparedOmlx {
        base: base.to_owned(),
        limits: config::LaunchLimits {
            scheduler: 1,
            budget: 96 << 30,
            windows: vec![65_536; 2],
        },
        model_directory: base.join("models"),
        aliases: vec!["local-qwen4".to_owned(), "local-qwen4-2".to_owned()],
        models: vec!["qwen4-abliterated".to_owned(); 2],
        directories: vec![
            "qwen4-abliterated-instance-1".to_owned(),
            "qwen4-abliterated-instance-2".to_owned(),
        ],
        port,
        api_key: FIXTURE_KEY.to_owned(),
    };
    if base.join("fixed-rows").exists() {
        fixture.limits.scheduler = 2;
        fixture.limits.windows.truncate(1);
        fixture.aliases.truncate(1);
        fixture.models.truncate(1);
        fixture.directories.truncate(1);
    }
    fixture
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
        match OmlxEngine::start(&prepared, command, Duration::from_secs(5), &[]).await {
            Err(OmlxError::AddressInUse) => continue,
            Err(OmlxError::StartupExit) if fs::remove_file(base.join(PORT_TAKEN)).is_ok() => {
                continue;
            }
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
    let runner = std::env::current_exe().unwrap();
    let python = directory.join("python");
    crate::test_support::write_executable(
        &python,
        &format!(
            "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do\n\
             if [ \"$1\" = --port ]; then export QUIP_OMLX_TEST_PORT=\"$2\"; fi\n\
             shift\ndone\nexport QUIP_OMLX_TEST_DIR='{}'\n\
             exec '{}' --ignored --exact engine::omlx::tests::mock_server\n",
            directory.to_str().unwrap().replace('\'', "'\\''"),
            runner.to_str().unwrap().replace('\'', "'\\''")
        ),
    );
    python
}

/// The route of the request on `stream`, whether it carries `api_key` and
/// its body, or `None` if the connection fails or closes before its request
/// line or its body ends.
fn read_request(stream: &std::net::TcpStream, api_key: &str) -> Option<(String, bool, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let route = line.split_ascii_whitespace().nth(1)?.to_owned();
    let mut authenticated = false;
    let mut length = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 || line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.trim().split_once(':') {
            authenticated |= key.eq_ignore_ascii_case("authorization")
                && value.trim() == format!("Bearer {api_key}");
            if key.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().ok()?;
            }
        }
    }
    let mut body = vec![0; length];
    std::io::Read::read_exact(&mut reader, &mut body).ok()?;
    Some((route, authenticated, body))
}

#[test]
#[ignore = "invoked as the managed child by lifecycle tests"]
fn mock_server() {
    let Ok(port) = std::env::var("QUIP_OMLX_TEST_PORT") else {
        return;
    };
    // A test makes the next launches fail by counting them down here.
    if let Ok(dir) = std::env::var("QUIP_OMLX_TEST_DIR") {
        let failures = Path::new(&dir).join("fail-launches");
        if let Some(count) = fs::read_to_string(&failures)
            .ok()
            .and_then(|count| count.trim().parse::<u32>().ok())
            .filter(|count| *count > 0)
        {
            fs::write(&failures, (count - 1).to_string()).unwrap();
            std::process::exit(1);
        }
    }
    let listen = match TcpListener::bind((Ipv4Addr::LOCALHOST, port.parse::<u16>().unwrap())) {
        Ok(listen) => listen,
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            fs::write(PORT_TAKEN, &port).unwrap();
            return;
        }
        Err(error) => panic!("mock server could not listen: {error}"),
    };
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
    // Each alias and the instance directory that serves it.
    let instances: Vec<(String, String)> = staged("model_settings.json").map_or_else(
        || {
            let fixture = prepared(Path::new("."), NonZeroU16::MIN);
            fixture
                .aliases
                .into_iter()
                .zip(fixture.directories)
                .collect()
        },
        |models| {
            models["models"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(directory, model)| {
                    let alias = model["model_alias"].as_str().unwrap().to_owned();
                    (alias, directory.clone())
                })
                .collect()
        },
    );
    let aliases: Vec<serde_json::Value> = instances
        .iter()
        .map(|(alias, _)| alias.as_str().into())
        .collect();
    // The model an instance directory serves, as `<id>-instance-<n>` names it.
    let model_of = |directory: &str| {
        directory
            .rsplit_once("-instance-")
            .map_or(directory, |(model, _)| model)
            .to_owned()
    };
    // Which instances a request loaded and none unloaded since. A test
    // reads what happened from `events` in the Python directory: each load
    // and unload, and `overlap` when a request loaded a model while
    // another was loaded.
    let mut loaded: Vec<String> = Vec::new();
    let event = |line: &str| {
        if let Ok(dir) = std::env::var("QUIP_OMLX_TEST_DIR") {
            let mut events = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(Path::new(&dir).join("events"))
                .unwrap();
            writeln!(events, "{line}").unwrap();
        }
    };
    // A connection that fails or closes before its request line, such as a
    // status check that timed out or another test's probe of a port it once
    // held, is skipped: exiting would read as a crashed engine.
    for stream in listen.incoming() {
        let Ok(mut stream) = stream else {
            continue;
        };
        let Some((route, authenticated, body)) = read_request(&stream, &api_key) else {
            continue;
        };
        // A chat request loads its alias's instance, as oMLX loads a model
        // at its first request.
        if authenticated && route == "/v1/chat/completions" {
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let alias = request["model"].as_str().unwrap_or_default();
            if let Some((_, directory)) = instances.iter().find(|(served, _)| served == alias)
                && !loaded.contains(directory)
            {
                if loaded
                    .iter()
                    .any(|other| model_of(other) != model_of(directory))
                {
                    event("overlap");
                }
                event(&format!("load {directory}"));
                loaded.push(directory.clone());
            }
        }
        // Inference goes to the test's model server named in the Python
        // directory's `upstream` file.
        if authenticated && matches!(route.as_str(), "/v1/chat/completions" | "/v1/tokenize") {
            let upstream = std::env::var("QUIP_OMLX_TEST_DIR")
                .ok()
                .and_then(|dir| fs::read_to_string(Path::new(&dir).join("upstream")).ok());
            std::thread::spawn(move || proxy(stream, &route, &body, upstream.as_deref()));
            continue;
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
                if active > 0 && Path::new("fixed-rows").exists() {
                    fs::write("observed-active", []).unwrap();
                }
                let waiting = u8::from(mode == "waiting");
                let loading = u8::from(mode == "loading");
                let loaded = if mode == "resident" { 1 } else { loaded.len() };
                (
                    200,
                    serde_json::json!({
                        "status": "ok", "version": version, "models_discovered": aliases.len(),
                        "models_loaded": loaded, "models_loading": loading,
                    "active_requests": active, "waiting_requests": waiting,
                    "model_memory_used": loaded as u64 * 4096,
                    })
                    .to_string(),
                )
            }
            unload if authenticated && unload.starts_with("/admin/api/models/") => {
                let directory = unload
                    .strip_prefix("/admin/api/models/")
                    .and_then(|rest| rest.strip_suffix("/unload"))
                    .unwrap_or_default();
                // `unload-mode` scripts the next unloads of a loaded model:
                // `loading N` answers 409 and `aborting N` 202 N times, as
                // oMLX does while it loads the model or ends its requests,
                // and `refused CODE` answers CODE, such as 401 for a key its
                // admin routes reject.
                let script = fs::read_to_string("unload-mode").unwrap_or_default();
                let mut words = script.split_whitespace();
                let (answer, count) = (words.next(), words.next().and_then(|n| n.parse().ok()));
                let held = loaded.iter().any(|served| served == directory);
                if let (Some("refused"), Some(code)) = (answer, count) {
                    (code as u16, r#"{"detail":"not authorized"}"#.into())
                } else if let (true, Some(code @ ("loading" | "aborting")), Some(count)) =
                    (held, answer, count.filter(|count: &u32| *count > 0))
                {
                    fs::write("unload-mode", format!("{code} {}", count - 1)).unwrap();
                    event(&format!("pending unload {directory}"));
                    if code == "loading" {
                        (409, r#"{"detail":"model is loading"}"#.into())
                    } else {
                        (202, r#"{"status":"aborting"}"#.into())
                    }
                } else if held {
                    loaded.retain(|served| served != directory);
                    event(&format!("unload {directory}"));
                    (200, r#"{"status":"ok"}"#.into())
                } else if instances.iter().any(|(_, served)| served == directory) {
                    (400, r#"{"detail":"model is not loaded"}"#.into())
                } else {
                    (404, r#"{"detail":"model not found"}"#.into())
                }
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

/// Forward one inference request to the test's model server at
/// `upstream`, a `host:port`, and copy its answer back.
fn proxy(mut client: TcpStream, route: &str, body: &[u8], upstream: Option<&str>) {
    let Some(upstream) = upstream else {
        let _ = write!(
            client,
            "HTTP/1.1 503 Fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    };
    let Ok(mut server) = TcpStream::connect(upstream.trim()) else {
        return;
    };
    let _ = write!(
        server,
        "POST {route} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        upstream.trim(),
        body.len()
    );
    let _ = server.write_all(body);
    let _ = std::io::copy(&mut server, &mut client);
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

/// An unload names each loaded instance of the model by its directory,
/// with the generation's key; a model oMLX has not loaded is already
/// unloaded, and a stopping engine is never asked.
#[tokio::test]
async fn an_unload_frees_each_instance_of_the_model_and_skips_what_is_not_loaded() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = start_mock(root.path()).await.unwrap();
    let admission = engine.admission();
    assert_eq!(admission.models(), ["qwen4-abliterated"; 2]);
    let unloader = admission.unloader().unwrap();
    unloader.unload("qwen4-abliterated").await.unwrap();

    let endpoint = format!("http://{}/v1/chat/completions", admission.0.address);
    let client = reqwest::Client::new();
    for alias in ["local-qwen4", "local-qwen4-2"] {
        let _ = client
            .post(&endpoint)
            .bearer_auth(FIXTURE_KEY)
            .body(serde_json::json!({"model": alias, "messages": []}).to_string())
            .send()
            .await
            .unwrap();
    }
    assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 2);
    // A model the generation does not serve has nothing to unload.
    unloader.unload("qwen4-standard").await.unwrap();
    assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 2);
    unloader.unload("qwen4-abliterated").await.unwrap();
    assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 0);

    engine.stop(false).await.unwrap();
    unloader.unload("qwen4-abliterated").await.unwrap();
}

/// While oMLX is still loading a model (409) or ending its requests (202),
/// an unload is pending and the model stays loaded, so the residency asks
/// again; a status that is neither, such as a rejected key, fails it. A
/// server that no longer listens holds no model.
#[tokio::test]
async fn an_unload_is_pending_while_omlx_loads_or_aborts_and_fails_when_refused() {
    use crate::engine::residency::UnloadError;
    let root = tempfile::tempdir().unwrap();
    let mut engine = start_mock(root.path()).await.unwrap();
    let admission = engine.admission();
    let unloader = admission.unloader().unwrap();
    let endpoint = format!("http://{}/v1/chat/completions", admission.0.address);
    let _ = reqwest::Client::new()
        .post(&endpoint)
        .bearer_auth(FIXTURE_KEY)
        .body(serde_json::json!({"model": "local-qwen4", "messages": []}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 1);

    let mode = root.path().join("unload-mode");
    fs::write(&mode, "loading 1").unwrap();
    assert_eq!(
        unloader.unload("qwen4-abliterated").await,
        Err(UnloadError::Pending(
            "oMLX is still loading the model".into()
        ))
    );
    fs::write(&mode, "aborting 1").unwrap();
    assert_eq!(
        unloader.unload("qwen4-abliterated").await,
        Err(UnloadError::Pending(
            "oMLX is still ending the model's requests".into()
        ))
    );
    assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 1);
    for code in [401, 403, 500] {
        fs::write(&mode, format!("refused {code}")).unwrap();
        assert_eq!(
            unloader.unload("qwen4-abliterated").await,
            Err(UnloadError::Failed(format!(
                "oMLX refused to unload the model (HTTP {code})"
            )))
        );
    }
    assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 1);
    fs::remove_file(&mode).unwrap();
    unloader.unload("qwen4-abliterated").await.unwrap();
    assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 0);
    engine.stop(false).await.unwrap();

    // Bind without listening so another test cannot reuse this port
    // between selection and the request. The connection must be refused.
    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved
        .bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into())
        .unwrap();
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, reserved.local_addr().unwrap().port());
    let control = Control::new(address, FIXTURE_KEY).unwrap();
    assert_eq!(
        control
            .unload("qwen4-abliterated-instance-1")
            .await
            .unwrap(),
        UnloadAnswer::Freed
    );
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
            Duration::from_secs(5),
            &[]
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

/// The flag that lets oMLX run a curated model's reviewed code is safe only
/// inside this launch: isolated Python, no inherited environment, a private
/// home and the Hub offline, so no module can fetch code from elsewhere.
#[test]
fn the_launch_runs_isolated_python_offline_in_a_private_home() {
    let root = tempfile::tempdir().unwrap();
    let prepared = prepared(root.path(), NonZeroU16::new(8000).unwrap());
    let python = root.path().join("venv-python");
    symlink("/bin/sh", &python).unwrap();
    let command = prepared.command(&python).unwrap();
    let std = command.as_std();
    let args: Vec<_> = std.get_args().collect();
    assert_eq!(args[0], "-I");
    assert!(args.iter().any(|argument| argument == &"--no-hf-cache"));
    let envs: Vec<_> = std
        .get_envs()
        .map(|(key, value)| (key.to_owned(), value.map(ToOwned::to_owned)))
        .collect();
    let names: Vec<_> = envs.iter().map(|(key, _)| key.to_str().unwrap()).collect();
    assert_eq!(
        names,
        ["HF_HUB_OFFLINE", "HOME", "PATH", "TOKENIZERS_PARALLELISM"]
    );
    let value = |name: &str| {
        envs.iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| value.clone())
            .unwrap()
    };
    assert_eq!(value("HOME"), root.path().as_os_str());
    assert_eq!(value("HF_HUB_OFFLINE"), "1");
    // Nothing else from the daemon's environment reaches the server.
    assert!(format!("{std:?}").contains("env -i "));
}
