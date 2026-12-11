use quip_runtime::{
    AuthReference, ExecutionSettings, ExternalQwenSettings, RuntimePaths, Settings, SettingsStore,
};
use serde_json::Value;
use std::{
    io,
    net::TcpListener,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    process::{Child, Command, Output, Stdio},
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

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    fn start(paths: &RuntimePaths, directory: &Path) -> Self {
        let mut daemon = Self(
            command(paths)
                .args(["daemon", "run"])
                .current_dir(directory)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(6);
        while UnixStream::connect(paths.socket()).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before binding"
            );
            assert!(Instant::now() < deadline, "daemon socket did not appear");
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }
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
    let _daemon = Daemon::start(&paths, root.path());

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

fn context_detail(report: &Value) -> (&str, &str) {
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "context")
        .unwrap();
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
        context_detail(&configured),
        (
            "ok",
            "Requested 200,000 tokens; the next daemon start uses an effective ceiling of 200,000 tokens (configured backend limit; not measured on this host). Chats can choose a lower ceiling in /model."
        )
    );
    assert!(!paths.state.exists(), "doctor must not create state");

    let target = CapacityTarget::for_settings(&settings).unwrap();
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
        context_detail(&measured),
        (
            "ok",
            "Requested 200,000 tokens; the next daemon start uses an effective ceiling of 65,536 tokens (measured on 2026-12-09). Chats can choose a lower ceiling in /model."
        )
    );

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
    let (status, detail) = context_detail(&stale);
    assert_eq!(status, "notice");
    assert!(
        detail.contains("effective ceiling of 200,000 tokens"),
        "{detail}"
    );
    assert!(detail.contains("another host or profile"), "{detail}");

    // A receipt below the usable minimum is ignored and reported.
    let small = CapacityReceipt::new(
        CapacityTarget::for_settings(&settings).unwrap().profile,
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
    let (status, detail) = context_detail(&below);
    assert_eq!(status, "notice");
    assert!(
        detail.contains("effective ceiling of 200,000 tokens"),
        "{detail}"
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
    let _daemon = Daemon::start(&paths, root.path());
    let report = || -> Value {
        let output = doctor(&paths);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let current = report();
    assert_eq!(
        context_detail(&current),
        (
            "ok",
            "Requested 200,000 tokens; the running daemon uses an effective ceiling of 200,000 tokens (configured backend limit; not measured on this host). Chats can choose a lower ceiling in /model."
        )
    );

    // A measurement saved while the daemon runs applies at its next start.
    let target = CapacityTarget::for_settings(&settings).unwrap();
    write_receipt(
        &paths.state,
        &CapacityReceipt::new(target.profile, 65_536, 1_796_774_400_000, "test"),
    )
    .unwrap();
    let measured = report();
    assert_eq!(
        context_detail(&measured),
        (
            "notice",
            "Requested 200,000 tokens; the next daemon start uses an effective ceiling of 65,536 tokens (measured on 2026-12-09). The running daemon uses 200,000 tokens; it reads settings and capacity receipts when it starts. Chats can choose a lower ceiling in /model."
        )
    );
    assert_eq!(
        endpoint.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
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
    let mut daemon = Daemon(
        quip(&[], &["daemon", "run"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(paths.socket()).is_err() {
        assert!(daemon.0.try_wait().unwrap().is_none(), "daemon exited");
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
