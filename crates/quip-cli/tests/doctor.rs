use quip_runtime::{
    AuthReference, ExecutionSettings, ExternalQwenSettings, RuntimePaths, Settings, SettingsStore,
};
use serde_json::Value;
use std::{
    io,
    net::TcpListener,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

fn command(paths: &RuntimePaths) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
    command
        .arg("--state-dir")
        .arg(&paths.state)
        .arg("--config-dir")
        .arg(&paths.config)
        .env_remove("SHELL");
    command
}

fn doctor(paths: &RuntimePaths) -> Output {
    command(paths).args(["doctor", "--json"]).output().unwrap()
}

fn diagnostic<'a>(report: &'a Value, name: &str) -> &'a str {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == name)
        .unwrap()["status"]
        .as_str()
        .unwrap()
}

fn detail<'a>(report: &'a Value, name: &str) -> &'a str {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == name)
        .unwrap()["detail"]
        .as_str()
        .unwrap()
}

#[test]
fn doctor_reports_fresh_state_without_initializing_it() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let output = doctor(&paths);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    for check in ["daemon", "service", "desired_settings", "applied_settings"] {
        assert_eq!(diagnostic(&report, check), "notice");
    }
    assert_eq!(root.path().read_dir().unwrap().count(), 0);
}

#[test]
fn presentation_reports_the_terminal_files_without_failing_or_rewriting_them() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let run = || {
        let output = command(&paths)
            .env("HOME", root.path())
            .env_remove(quip_types::compat::AGENT_DIR_VAR)
            .args(["doctor", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let fresh = run();
    assert_eq!(diagnostic(&fresh, "presentation"), "ok");
    let text = detail(&fresh, "presentation");
    assert!(text.contains("Keybindings: defaults (0 issues)"));
    assert!(text.contains("Themes: 2 built-in."));
    assert!(text.contains("The theme setting \"system\" loads."));
    assert!(!paths.config.exists());

    let dir = paths.config.join("themes");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&paths.config, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut mint: Value = serde_json::from_str(quip_tui::theme_files::BUILTIN_THEMES[0].1).unwrap();
    mint["name"] = "mint".into();
    std::fs::write(dir.join("mint.json"), mint.to_string()).unwrap();
    std::fs::write(dir.join("broken.json"), "{").unwrap();
    let file = paths.config.join("keybindings.toml");
    let bindings = "\"app.missing\" = \"ctrl+q\"\n";
    std::fs::write(&file, bindings).unwrap();
    let issues = run();
    assert_eq!(diagnostic(&issues, "presentation"), "notice");
    let text = detail(&issues, "presentation");
    assert!(text.contains("keybindings.toml (1 issue)"), "{text}");
    assert!(text.contains("unknown keybinding action"));
    assert!(
        text.contains("Themes: 2 built-in, 1 auto (user)."),
        "{text}"
    );
    assert!(text.contains("broken.json"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), bindings);

    std::fs::remove_file(dir.join("broken.json")).unwrap();
    std::fs::write(&file, "\"app.exit\" = [").unwrap();
    let rejected = run();
    assert_eq!(diagnostic(&rejected, "presentation"), "notice");
    assert!(detail(&rejected, "presentation").contains("line 1 column"));
    assert!(!paths.state.exists());
}

#[test]
fn doctor_counts_the_saved_project_trust_decisions_and_reports_an_unusable_store() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let report = |code| {
        let output = doctor(&paths);
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let fresh = report(0);
    assert_eq!(diagnostic(&fresh, "project_trust"), "ok");
    assert_eq!(
        detail(&fresh, "project_trust"),
        "No project trust decisions are saved."
    );

    let app = root.path().join("projects/app");
    std::fs::create_dir_all(app.join(".quip")).unwrap();
    std::fs::write(
        app.join(".quip/mcp.json"),
        r#"{"mcpServers":{"notes":{"command":"/bin/sh","args":["server.sh"]}}}"#,
    )
    .unwrap();
    let allowed = command(&paths)
        .args(["trust", "allow", "--parent", "--yes"])
        .arg(&app)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(allowed.status.success(), "{allowed:?}");
    let saved = report(0);
    assert_eq!(diagnostic(&saved, "project_trust"), "ok");
    assert_eq!(
        detail(&saved, "project_trust"),
        "Saved project trust decisions: 2 for folders (1 chosen, 1 following a parent folder) and 0 for single chats."
    );

    let store = std::fs::canonicalize(&paths.state)
        .unwrap()
        .join("trust/projects.json");
    std::fs::write(&store, "not a store").unwrap();
    let invalid = report(1);
    assert_eq!(diagnostic(&invalid, "project_trust"), "failed");
    let shown = detail(&invalid, "project_trust");
    assert!(
        shown.starts_with(&format!(
            "trust store is invalid; move it aside: {}: ",
            store.display()
        )),
        "{shown}"
    );
    assert!(!shown.contains("not a store"), "{shown}");
}

#[test]
fn doctor_reports_invalid_settings_without_copying_them_into_the_report() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    SettingsStore::open(&paths.config)
        .unwrap()
        .initialize(Settings::default())
        .unwrap();
    let settings = paths.config.join("settings.toml");
    let malformed = "system_prompt = 'quip-doctor-private-malformed";
    std::fs::write(&settings, malformed).unwrap();

    let output = doctor(&paths);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("quip-doctor-private"));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(diagnostic(&report, "desired_settings"), "failed");
    assert_eq!(std::fs::read_to_string(settings).unwrap(), malformed);
    assert!(!paths.state.exists());
}

/// Answer the doctor's requests on the daemon socket as a daemon whose
/// model dispatch waits for the GPU.
fn waiting_daemon(paths: &RuntimePaths, wait: &str) -> thread::JoinHandle<()> {
    fake_daemon(paths, wait, None)
}

/// Answer the doctor's requests on the daemon socket as a daemon whose
/// model dispatch waits for the GPU with `wait`, and which holds chats to
/// `cap` tokens after capacity errors.
fn fake_daemon(paths: &RuntimePaths, wait: &str, cap: Option<u64>) -> thread::JoinHandle<()> {
    use quip_types::{CapacityHealth, CapacityStatus, EngineBackend};
    capacity_daemon(
        paths,
        wait,
        CapacityStatus {
            backend: EngineBackend::External,
            probe_model: None,
            current: None,
            run: None,
            work: None,
            other_health: Default::default(),
            health: cap.map(|cap| CapacityHealth {
                cap_tokens: Some(cap),
                ..CapacityHealth::default()
            }),
            auto_probe: Default::default(),
        },
    )
}

fn capacity_daemon(
    paths: &RuntimePaths,
    wait: &str,
    capacity: quip_types::CapacityStatus,
) -> thread::JoinHandle<()> {
    use quip_types::{
        ClientAction, ClientRequest, CommandId, DaemonIdentity, EngineBackend, EngineStatus,
        LifecycleStatus, ServerResponse, ServerResult,
    };
    use std::io::{BufRead, BufReader, Write};
    std::fs::create_dir(&paths.state).unwrap();
    std::fs::set_permissions(&paths.state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(paths.socket()).unwrap();
    let identity = DaemonIdentity {
        instance_id: CommandId::new(),
        pid: 4242,
        state_dir: paths.state.clone(),
        config_dir: paths.config.clone(),
        executable: "/usr/bin/quip".into(),
        service_id: None,
    };
    let wait = wait.to_owned();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let mut line = String::new();
        while {
            line.clear();
            reader.read_line(&mut line).unwrap() > 0
        } {
            let request: ClientRequest = serde_json::from_str(&line).unwrap();
            let result = match request.action {
                ClientAction::Lifecycle(_) => ServerResult::Lifecycle(LifecycleStatus {
                    identity: identity.clone(),
                    generation: 1,
                    admission_open: true,
                    operation: None,
                    settings: None,
                    goals_paused_at_startup: 0,
                    update_busy: false,
                }),
                ClientAction::GetDisplayProfile => ServerResult::DisplayProfile(None),
                ClientAction::Engine(_) => ServerResult::Engine(EngineStatus {
                    backend: EngineBackend::LlamaCpp,
                    inhibited: false,
                    process_id: Some(4243),
                    activity: None,
                    affected_runs: Vec::new(),
                    gpus: Vec::new(),
                    next_gpus: None,
                    gpu_switch_error: None,
                    gpu_budgets: Vec::new(),
                    assignments: Vec::new(),
                    pool: None,
                    gpu_wait: Some(wait.clone()),
                    probe: None,
                }),
                ClientAction::Capacity(_) => ServerResult::Capacity(Box::new(capacity.clone())),
                other => panic!("unexpected doctor request {other:?}"),
            };
            let response = ServerResponse {
                version: request.version,
                request_id: request.request_id,
                result: Ok(result),
            };
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            writer.write_all(&bytes).unwrap();
        }
    })
}

#[test]
fn doctor_reports_why_a_model_dispatch_waits_for_the_gpu() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    // The daemon reports the directories the CLI resolves.
    let directory = root.path().canonicalize().unwrap();
    let paths = RuntimePaths::new(directory.join("state"), directory.join("config")).unwrap();
    let wait = "Another compute job is using the GPU. Process 48213 (python3) uses 600 MiB.";
    let daemon = waiting_daemon(&paths, wait);
    let output = doctor(&paths);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(diagnostic(&report, "daemon"), "ok", "{report}");
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "gpu_wait")
        .unwrap();
    assert_eq!(check["status"], "notice");
    assert_eq!(
        check["detail"],
        format!("A model dispatch waits for the GPU: {wait}")
    );
    daemon.join().unwrap();
}

/// The cap repeated capacity errors set lives in the daemon's memory, so
/// doctor reports the one the running daemon holds, not one the health
/// record's errors would call for.
#[test]
fn doctor_reports_the_cap_the_running_daemon_holds() {
    use quip_runtime::capacity::{AppliedCapacity, CapacityTarget, write_applied};
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let directory = root.path().canonicalize().unwrap();
    let paths = RuntimePaths::new(directory.join("state"), directory.join("config")).unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint: "http://127.0.0.1:9/v1/chat/completions".into(),
            context_tokens: 200_000,
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    };
    SettingsStore::open(&paths.config)
        .unwrap()
        .initialize(settings.clone())
        .unwrap();
    let daemon = fake_daemon(&paths, "Waiting.", Some(135_000));
    let target = CapacityTarget::for_settings(&settings, &paths.state).unwrap();
    let lookup = target.lookup(&paths.state);
    let capacity = target.resolve_lookup(lookup.clone());
    write_applied(
        &paths.state,
        &AppliedCapacity::new(&target.profile, &lookup, &capacity, 1, 1_796_774_400_000),
    )
    .unwrap();
    let output = doctor(&paths);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let check = capacity_check(&report);
    assert_eq!(check["data"]["health"]["cap_tokens"], 135_000, "{check}");
    assert!(
        check["data"]["health"]["recorded_cap_tokens"].is_null(),
        "{check}"
    );
    assert_eq!(check["status"], "notice");
    assert!(
        check["detail"].as_str().unwrap().contains(
            "The running daemon holds chats to 135,000 tokens after capacity errors until the \
             engine launches again."
        ),
        "{check}"
    );
    daemon.join().unwrap();
}

/// A live change of the default does not change the probe target. Its
/// ceiling belongs to the previous default even if the new one has no cap.
#[test]
fn doctor_reports_the_saved_models_own_cap_after_a_live_switch() {
    use quip_runtime::{
        ManagedOmlxSettings,
        capacity::{AppliedCapacity, AppliedModel, CapacityTarget, ReceiptLookup, write_applied},
    };
    use quip_types::{CapacityHealth, CapacityStatus, EngineBackend};

    for cap in [Some(135_000), None] {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let dir = root.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(dir.join("state"), dir.join("config")).unwrap();
        let mut managed = ManagedOmlxSettings::new(dir.join("missing-python"));
        managed.model = "qwen4-standard".into();
        let settings = Settings {
            execution: ExecutionSettings::ManagedOmlx(managed),
            ..Settings::default()
        };
        SettingsStore::open(&paths.config)
            .unwrap()
            .initialize(settings.clone())
            .unwrap();
        let target = CapacityTarget::for_settings(&settings, &paths.state).unwrap();
        let primary = "qwen4-abliterated";
        let health = |tokens| CapacityHealth {
            cap_tokens: Some(tokens),
            ..CapacityHealth::default()
        };
        let mut status = CapacityStatus {
            backend: EngineBackend::Omlx,
            probe_model: Some(primary.into()),
            current: None,
            run: None,
            work: None,
            health: Some(health(90_000)),
            other_health: Default::default(),
            auto_probe: Default::default(),
        };
        if let Some(tokens) = cap {
            status
                .other_health
                .insert(target.profile.model.clone(), health(tokens));
        }
        let daemon = capacity_daemon(&paths, "", status);
        let lookup = ReceiptLookup::Missing;
        let capacity = target.resolve_lookup(lookup.clone());
        let mut applied =
            AppliedCapacity::new(&target.profile, &lookup, &capacity, 2, 1_796_774_400_000);
        applied.model = primary.into();
        applied.context_tokens = 589_824;
        let second = AppliedModel::new(&target.profile, &lookup, &capacity, 1);
        write_applied(&paths.state, &applied.serving(vec![second])).unwrap();

        // Missing model files can fail the backend check. The capacity
        // check requires only the saved settings and the fake daemon.
        let output = doctor(&paths);
        daemon.join().unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let check = capacity_check(&report);
        let text = check["detail"].as_str().unwrap();
        assert!(!text.contains("90,000 tokens"), "{text}");
        assert_eq!(text.contains("135,000 tokens"), cap.is_some(), "{text}");
        let data = &check["data"]["health"];
        assert_eq!(data["cap_tokens"], serde_json::json!(cap), "{check}");
        assert_eq!(data["context_tokens"], capacity.limit);
        assert_eq!(data["instances"], 1);
    }
}

use quip_test_support::process::ChildGuard;

fn start_daemon(paths: &RuntimePaths, directory: &Path) -> ChildGuard {
    let mut daemon = ChildGuard::spawn(
        command(paths)
            .args(["daemon", "run"])
            .current_dir(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null()),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while UnixStream::connect(paths.socket()).is_err() {
        assert!(
            daemon.try_wait().unwrap().is_none(),
            "daemon exited before binding"
        );
        assert!(Instant::now() < deadline, "daemon socket did not appear");
        thread::sleep(Duration::from_millis(20));
    }
    daemon
}

#[test]
fn doctor_compares_live_startup_settings_and_keeps_endpoint_secrets_private() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let endpoint = TcpListener::bind("127.0.0.1:0").unwrap();
    endpoint.set_nonblocking(true).unwrap();
    let credential = root.path().join("credential");
    std::fs::write(&credential, "quip-doctor-private-auth").unwrap();
    std::fs::set_permissions(&credential, std::fs::Permissions::from_mode(0o600)).unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint: format!(
                "http://{}/v1/chat/completions?secret=quip-doctor-private-url",
                endpoint.local_addr().unwrap()
            ),
            auth: Some(AuthReference::File { path: credential }),
            ..ExternalQwenSettings::default()
        }),
        system_prompt: "quip-doctor-private-prompt".into(),
        ..Settings::default()
    };
    let store = SettingsStore::open(&paths.config).unwrap();
    let original = store.initialize(settings).unwrap();
    let _daemon = start_daemon(&paths, root.path());

    let current = doctor(&paths);
    assert!(current.status.success(), "{current:?}");
    let current: Value = serde_json::from_slice(&current.stdout).unwrap();
    for check in ["daemon", "desired_settings", "applied_settings", "backend"] {
        assert_eq!(diagnostic(&current, check), "ok");
    }
    // Settings read after startup apply without a restart, agent
    // permissions among them.
    let mut desired = original.settings;
    desired.lightpanda = false;
    desired.agents.permissions = quip_types::AgentPermissions::RESEARCH;
    desired.system_prompt = "quip-doctor-private-prompt-changed".into();
    let hot = store.update(&original.stamp, desired.clone()).unwrap();
    let output = doctor(&paths);
    assert!(output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("quip-doctor-private"));
    let applied: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(diagnostic(&applied, "applied_settings"), "ok");
    assert!(
        detail(&applied, "applied_settings").contains("without a restart"),
        "{applied}"
    );

    // Settings read only at startup wait for a restart.
    desired.lightpanda_idle_timeout_seconds = 5;
    let saved = store.update(&hot.stamp, desired).unwrap();
    let output = doctor(&paths);
    assert!(output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("quip-doctor-private"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("quip-doctor-private"));
    let changed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(diagnostic(&changed, "applied_settings"), "notice");
    assert!(
        detail(&changed, "applied_settings").contains("lightpanda_idle_timeout_seconds"),
        "{changed}"
    );
    assert_eq!(store.load().unwrap().stamp, saved.stamp);
    assert_eq!(
        endpoint.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

fn capacity_check(report: &Value) -> &Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "capacity")
        .unwrap()
}

fn capacity_detail(report: &Value) -> (&str, &str) {
    let check = capacity_check(report);
    (
        check["status"].as_str().unwrap(),
        check["detail"].as_str().unwrap(),
    )
}

#[test]
fn doctor_reports_requested_and_effective_context_ceilings() {
    use quip_runtime::capacity::{CapacityProfile, CapacityReceipt, CapacityTarget, write_receipt};
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint: "http://127.0.0.1:9/v1/chat/completions?secret=quip-doctor-private-url"
                .into(),
            context_tokens: 200_000,
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    };
    SettingsStore::open(&paths.config)
        .unwrap()
        .initialize(settings.clone())
        .unwrap();
    let report = |paths: &RuntimePaths| -> Value {
        let output = doctor(paths);
        assert!(output.status.success(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("quip-doctor-private"));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let configured = report(&paths);
    assert_eq!(
        capacity_detail(&configured),
        (
            "ok",
            "Context ceiling 200,000 tokens (configured backend limit; not measured on this host); requested 200,000 tokens (the endpoint's context). 1 instance. Chats can choose a lower ceiling in /model."
        )
    );
    let data = &capacity_check(&configured)["data"];
    assert_eq!(data["receipt"]["state"], "missing");
    assert_eq!(data["pins"]["context_tokens"], 200_000);
    assert_eq!(data["fallback"]["applies"], false);
    assert!(data["last_run"].is_null() && data["health"].is_null());
    assert!(!paths.state.exists(), "doctor must not create state");

    let target = CapacityTarget::for_settings(&settings, &paths.state).unwrap();
    let receipt = CapacityReceipt::new(target.profile.clone(), 65_536, 1_796_774_400_000, "test");
    write_receipt(&paths.state, &receipt).unwrap();
    let receipt_text = std::fs::read_to_string(
        paths
            .state
            .join("capacity")
            .join("external-local-qwen4.json"),
    )
    .unwrap();
    assert!(!receipt_text.contains("quip-doctor-private"));
    let measured = report(&paths);
    assert_eq!(
        capacity_detail(&measured),
        (
            "ok",
            "Context ceiling 65,536 tokens (measured 2026-12-09); requested 200,000 tokens (the endpoint's context). 1 instance. Chats can choose a lower ceiling in /model."
        )
    );
    let data = &capacity_check(&measured)["data"];
    assert_eq!(data["receipt"]["state"], "matched");
    assert_eq!(data["receipt"]["measured_at"], 1_796_774_400_000_u64);
    assert_eq!(data["receipt"]["method"], "test");

    let other_host = CapacityReceipt::new(
        CapacityProfile {
            host: "sha256:another-host".into(),
            ..target.profile
        },
        65_536,
        1_796_774_400_000,
        "test",
    );
    write_receipt(&paths.state, &other_host).unwrap();
    let stale = report(&paths);
    let (status, detail) = capacity_detail(&stale);
    assert_eq!(status, "notice");
    assert!(
        detail.starts_with("Context ceiling 200,000 tokens"),
        "{detail}"
    );
    assert!(
        detail.contains(
            "The saved measurement of 65,536 tokens from 2026-12-09 is for another profile: host \
             sha256:another-…"
        ),
        "{detail}"
    );
    let data = &capacity_check(&stale)["data"];
    assert_eq!(data["receipt"]["state"], "stale");
    assert_eq!(data["stale_fields"][0]["field"], "host");

    // A receipt below the usable minimum is ignored and reported.
    let small = CapacityReceipt::new(
        CapacityTarget::for_settings(&settings, &paths.state)
            .unwrap()
            .profile,
        4_096,
        1_796_774_400_000,
        "interrupted",
    );
    std::fs::write(
        paths
            .state
            .join("capacity")
            .join("external-local-qwen4.json"),
        serde_json::to_vec(&small).unwrap(),
    )
    .unwrap();
    let below = report(&paths);
    let (status, detail) = capacity_detail(&below);
    assert_eq!(status, "notice");
    assert!(
        detail.starts_with("Context ceiling 200,000 tokens"),
        "{detail}"
    );
    assert_eq!(
        capacity_check(&below)["data"]["receipt"]["state"],
        "below_minimum"
    );
    assert!(
        detail.contains("below the 16,384-token minimum"),
        "{detail}"
    );
}

#[test]
fn doctor_says_when_the_running_daemon_uses_an_older_context_ceiling() {
    use quip_runtime::capacity::{CapacityReceipt, CapacityTarget, write_receipt};
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let endpoint = TcpListener::bind("127.0.0.1:0").unwrap();
    endpoint.set_nonblocking(true).unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint: format!(
                "http://{}/v1/chat/completions",
                endpoint.local_addr().unwrap()
            ),
            context_tokens: 200_000,
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    };
    SettingsStore::open(&paths.config)
        .unwrap()
        .initialize(settings.clone())
        .unwrap();
    let _daemon = start_daemon(&paths, root.path());
    let report = || -> Value {
        let output = doctor(&paths);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let current = report();
    assert_eq!(
        capacity_detail(&current),
        (
            "ok",
            "Context ceiling 200,000 tokens (configured backend limit; not measured on this host); requested 200,000 tokens (the endpoint's context). 1 instance. Chats can choose a lower ceiling in /model."
        )
    );

    // A measurement saved while the daemon runs applies at its next start.
    let target = CapacityTarget::for_settings(&settings, &paths.state).unwrap();
    write_receipt(
        &paths.state,
        &CapacityReceipt::new(target.profile, 65_536, 1_796_774_400_000, "test"),
    )
    .unwrap();
    let measured = report();
    assert_eq!(
        capacity_detail(&measured),
        (
            "notice",
            "Context ceiling 65,536 tokens (measured 2026-12-09); requested 200,000 tokens (the endpoint's context). 1 instance. The running daemon uses 200,000 tokens; it reads settings and capacity receipts when it starts. Chats can choose a lower ceiling in /model."
        )
    );
    assert_eq!(
        endpoint.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

/// `quip --version` and the doctor name the build's commit the same way:
/// the release, then the Git commit shortened to 12 characters, a
/// packager's `QUIP_BUILD_COMMIT`, or `unknown` for a build outside a Git
/// checkout (`build_identity`'s tests cover that case). A test build with
/// fault points adds ` (fault-injection)` to `--version` only, which the
/// fault plan tests check.
#[test]
fn version_and_doctor_name_the_same_build_commit() {
    let build = quip_runtime::build_identity();
    let expected = format!("{} ({})", env!("CARGO_PKG_VERSION"), build.short_commit());
    let output = Command::new(env!("CARGO_BIN_EXE_quip"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let suffix = if quip_types::fault::ENABLED {
        " (fault-injection)"
    } else {
        ""
    };
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("quip {expected}{suffix}\n")
    );

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let output = doctor(&paths);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(report["commit"], build.short_commit());
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "version")
        .unwrap();
    assert_eq!(check["status"], "ok");
    assert_eq!(check["detail"], format!("quip {expected}"));
    let text = command(&paths).arg("doctor").output().unwrap();
    assert!(
        String::from_utf8_lossy(&text.stdout).contains(&format!("[ok] version  quip {expected}\n")),
        "{text:?}"
    );
}

/// With a managed backend saved, the doctor's `engine` check warns when
/// `quip engine stop` left the engine stopped, and says how to start it.
#[test]
fn doctor_warns_when_quip_engine_stop_left_the_engine_stopped() {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    SettingsStore::open(&paths.config)
        .unwrap()
        .initialize(Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        })
        .unwrap();
    let engine = |paths: &RuntimePaths| -> (String, String) {
        // The backend check fails without model files; the report is still
        // complete.
        let report: Value = serde_json::from_slice(&doctor(paths).stdout).unwrap();
        let check = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "engine")
            .unwrap()
            .clone();
        (
            check["status"].as_str().unwrap().into(),
            check["detail"].as_str().unwrap().into(),
        )
    };
    assert_eq!(engine(&paths).0, "ok");
    std::fs::create_dir(&paths.state).unwrap();
    std::fs::set_permissions(&paths.state, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(paths.state.join("inference-engine"))
        .unwrap()
        .write_all(b"inhibited-v1\n")
        .unwrap();
    let (status, detail) = engine(&paths);
    assert_eq!(status, "warn");
    assert!(detail.contains("(intent inhibited-v1)"), "{detail}");
    assert!(
        detail.ends_with("Run `quip engine start` to use it."),
        "{detail}"
    );
    let text = command(&paths).arg("doctor").output().unwrap();
    assert!(
        String::from_utf8_lossy(&text.stdout).contains("\n[warn] engine  The inference engine"),
        "{text:?}"
    );
}

/// The checks named `name`, as (status, detail) pairs.
fn checks<'a>(report: &'a Value, name: &str) -> Vec<(&'a str, &'a str)> {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|check| check["name"] == name)
        .map(|check| {
            (
                check["status"].as_str().unwrap(),
                check["detail"].as_str().unwrap(),
            )
        })
        .collect()
}

/// Environment snapshot checks through the daemon and, once it is gone,
/// offline. The CLI runs with a cleared environment, so the snapshots its
/// chats capture hold only the variables given here.
#[test]
fn doctor_names_chats_whose_snapshot_is_gone_old_unnamed_ones_and_missing_mcp_credentials() {
    use quip_runtime::settings::McpServerSettings;
    use quip_types::{CommandResult, EnvironmentId, ServerResult, Session, SessionId};
    const BASE: [(&str, &str); 4] = [
        ("HOME", "/nonexistent-home"),
        ("PATH", "/usr/bin:/bin"),
        ("SHELL", "/bin/sh"),
        ("__CF_USER_TEXT_ENCODING", "0x1F5:0x0:0x0"),
    ];
    let root = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = root.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let paths = RuntimePaths::new(state, root.path().join("config")).unwrap();
    let mut settings = Settings::default();
    for (name, variable) in [
        ("catalog", "QUIP_DOCTOR_CATALOG_TOKEN"),
        ("search", "QUIP_DOCTOR_SEARCH_TOKEN"),
    ] {
        settings.mcp.servers.insert(
            name.into(),
            McpServerSettings::StreamableHttp {
                enabled: true,
                url: "https://catalog.example/mcp".into(),
                auth: Some(AuthReference::Environment {
                    name: variable.into(),
                }),
                connection_scope: Default::default(),
            },
        );
    }
    SettingsStore::open(&paths.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
    let quip = |extra: &[(&str, &str)], arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_clear()
            .envs(BASE)
            .envs(extra.iter().copied())
            .arg("--state-dir")
            .arg(&paths.state)
            .arg("--config-dir")
            .arg(&paths.config)
            .args(arguments)
            .current_dir(root.path())
            .stdin(Stdio::null());
        command
    };
    let mut daemon = ChildGuard::spawn(
        quip(&[], &["daemon", "run"])
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(paths.socket()).is_err() {
        assert!(daemon.try_wait().unwrap().is_none(), "daemon exited");
        assert!(Instant::now() < deadline, "daemon socket did not appear");
        thread::sleep(Duration::from_millis(20));
    }
    let marker = format!("quip-doctor-marker-{}", SessionId::new().0.simple());
    let hidden_name = format!("QUIP_DOCTOR_{}", marker.replace('-', "_").to_uppercase());
    let new_chat = |extra: &[(&str, &str)]| -> Session {
        let output = quip(extra, &["session", "new"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        match serde_json::from_slice(&output.stdout).unwrap() {
            ServerResult::Command(outcome) => match outcome.result {
                CommandResult::Session(session) => session,
                other => panic!("expected a chat, got {other:?}"),
            },
            other => panic!("expected a receipt, got {other:?}"),
        }
    };
    // The search token is set, to a value no report may show, and so is a
    // variable whose name no report may show. The catalog token is not.
    let partial = new_chat(&[
        ("QUIP_DOCTOR_SEARCH_TOKEN", &marker),
        (&hidden_name, &marker),
    ]);
    let gone = new_chat(&[]);
    let environments = paths.state.join("environments");
    let file = |chat: &Session| environments.join(format!("{}.json", chat.environment.unwrap()));
    std::fs::remove_file(file(&gone)).unwrap();
    // A snapshot others can read, as a restore with the wrong mode leaves
    // it, and one that is not a snapshot at all: neither chat can run.
    let shared = new_chat(&[]);
    std::fs::set_permissions(file(&shared), std::fs::Permissions::from_mode(0o644)).unwrap();
    let corrupt = new_chat(&[]);
    std::fs::write(file(&corrupt), b"not json").unwrap();
    // A snapshot no chat names, left two hours ago.
    let stray = environments.join(format!("{}.json", EnvironmentId::new()));
    std::fs::write(&stray, b"{}").unwrap();
    std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&stray)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600))
        .unwrap();

    let refresh = |chat: &Session, reason: &str| {
        (
            "notice",
            format!(
                "Chat {chat} names environment snapshot {snapshot}, {reason}, so the chat cannot \
                 run until it is bound again. Run quip session refresh-env {chat} from a terminal \
                 with the environment it needs, or /env refresh in that chat.",
                chat = chat.id,
                snapshot = chat.environment.unwrap(),
            ),
        )
    };
    let expected_snapshots = [
        refresh(&gone, "whose file is missing"),
        refresh(
            &shared,
            "whose file is not a private regular file of this user or cannot be read",
        ),
        refresh(&corrupt, "whose file is not a snapshot this build can read"),
        (
            "ok",
            "3 environment snapshot files; 1 that no chat names was last modified over an hour \
             ago. quip env purge deletes it."
                .into(),
        ),
    ];
    let expected_credentials = [(
        "notice",
        format!(
            "MCP server catalog: QUIP_DOCTOR_CATALOG_TOKEN is not set in the environment \
             snapshot of chat {}. Run /env refresh in that chat from a terminal that sets it.",
            partial.id
        ),
    )];
    let check = |output: Output| {
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(!text.contains(&marker), "{text}");
        assert!(!text.contains(&hidden_name), "{text}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let owned = |checks: Vec<(&str, &str)>| {
            checks
                .into_iter()
                .map(|(status, detail)| (status.to_owned(), detail.to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            owned(checks(&report, "environment_snapshots")),
            expected_snapshots
                .iter()
                .map(|(status, detail)| (status.to_string(), detail.clone()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            owned(checks(&report, "mcp_credentials")),
            expected_credentials
                .iter()
                .map(|(status, detail)| (status.to_string(), detail.clone()))
                .collect::<Vec<_>>()
        );
    };
    check(quip(&[], &["doctor", "--json"]).output().unwrap());
    // The text report shows the same lines.
    let output = quip(&[], &["doctor"]).output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains(&format!(
            "[notice] environment_snapshots  Chat {} names environment snapshot",
            gone.id
        )),
        "{text}"
    );
    assert!(!text.contains(&marker) && !text.contains(&hidden_name));

    drop(daemon);
    check(quip(&[], &["doctor", "--json"]).output().unwrap());
}
