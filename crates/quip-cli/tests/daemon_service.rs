use quip_runtime::settings::{
    AuthReference, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

struct Fixture {
    _directory: tempfile::TempDir,
    state: PathBuf,
    config: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("quip-daemon-cli-")
            .tempdir_in("/tmp")
            .unwrap();
        let state = directory.path().join("state");
        let config = directory.path().join("config");
        fs::create_dir(&config).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            _directory: directory,
            state,
            config,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_remove("HOME")
            .stdin(Stdio::null())
            .arg("--state-dir")
            .arg(&self.state)
            .arg("--config-dir")
            .arg(&self.config)
            .args(args);
        command
    }

    fn settings(&self, settings: &Settings) {
        self.raw_settings(&settings.to_toml().unwrap());
    }

    fn raw_settings(&self, text: &str) {
        let path = self.config.join("settings.toml");
        fs::write(&path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn external_settings(auth: Option<AuthReference>) -> Settings {
    Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint: "http://127.0.0.1:1/v1/chat/completions".into(),
            model: "saved-wire-model".into(),
            context_tokens: 8192,
            output_tokens: 1024,
            auth,
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    }
}

use quip_test_support::process::ChildGuard;

fn run_bounded(mut command: Command) -> Output {
    let mut child =
        ChildGuard::spawn(command.stdout(Stdio::piped()).stderr(Stdio::piped())).unwrap();
    child.wait_within(Duration::from_secs(10));
    child.wait_with_output().unwrap()
}

#[test]
fn a_chat_cannot_wait_for_its_own_daemon_to_update() {
    use std::os::unix::{fs::symlink, net::UnixListener};

    let fixture = Fixture::new();
    let paths = quip_runtime::RuntimePaths::new(&fixture.state, &fixture.config).unwrap();
    drop(quip_runtime::StateGuard::acquire(&paths).unwrap());
    let alias = fixture.state.with_file_name("alias");
    symlink(&fixture.state, &alias).unwrap();
    let session = quip_types::SessionId::new().to_string();
    let shell = |args: &[&str]| {
        let mut command = fixture.command(args);
        command
            .env("QUIP_SESSION_ID", &session)
            .env("QUIP_HOME", &alias)
            .env("QUIP_CONFIG_HOME", &fixture.config);
        command
    };
    let blocked = |output: Output| {
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("separate terminal"), "{stderr}");
        assert!(!stderr.contains(&session));
    };
    blocked(run_bounded(shell(&["update", "--wait"])));
    let lock = fixture.state.join("update-watch.lock");
    assert!(!lock.exists());

    // A plain command also follows an existing installer. Leave its
    // socket unanswered so joining it would trip the test deadline.
    let owner = fs::File::create(lock).unwrap();
    owner.try_lock().unwrap();
    let listener = UnixListener::bind(fixture.state.join("update.sock")).unwrap();
    blocked(run_bounded(shell(&["update"])));
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn update_wait_protection_is_local_to_the_calling_chat() {
    let fixture = Fixture::new();
    let other = Fixture::new();
    let session = quip_types::SessionId::new().to_string();
    let check = |args: &[&str], state: &Path, config: &Path, id: Option<&str>| {
        let mut command = fixture.command(args);
        command
            .env_remove("QUIP_SESSION_ID")
            .env("QUIP_HOME", state)
            .env("QUIP_CONFIG_HOME", config);
        if let Some(id) = id {
            command.env("QUIP_SESSION_ID", id);
        }
        // The fixture omits HOME. Reaching the normal updater's
        // preflight stops the test before discovery or service calls.
        let output = run_bounded(command);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("HOME is unset"), "{args:?}: {stderr}");
    };
    let wait = &["update", "--wait"];
    check(wait, &fixture.state, &fixture.config, None);
    check(wait, &fixture.state, &fixture.config, Some("invalid"));
    check(wait, &other.state, &fixture.config, Some(&session));
    check(wait, &fixture.state, &other.config, Some(&session));
    check(&["update"], &fixture.state, &fixture.config, Some(&session));
    for args in [
        ["update", "--install-path", "/unused/quip"],
        ["update", "--automatic", "--wait"],
    ] {
        check(&args, &fixture.state, &fixture.config, Some(&session));
    }
}

#[test]
fn saved_authentication_is_loaded_without_endpoint_flags_and_is_redacted() {
    let fixture = Fixture::new();
    fixture.settings(&external_settings(Some(AuthReference::Environment {
        name: "STRAPON_CLI_MISSING_SAVED_AUTH".into(),
    })));
    let mut command = fixture.command(&["daemon", "run"]);
    command.env_remove("STRAPON_CLI_MISSING_SAVED_AUTH");
    let output = run_bounded(command);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(!fixture.state.exists());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("authentication") || error.contains("credential"),
        "{error}"
    );
}

#[test]
fn invalid_saved_toml_fails_before_startup_without_echoing_values() {
    let fixture = Fixture::new();
    fixture.raw_settings("schema_version = \"private-marker-never-echo\"\n");
    let output = run_bounded(fixture.command(&["daemon", "run"]));
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(!fixture.state.exists());
    assert!(
        !String::from_utf8(output.stderr)
            .unwrap()
            .contains("private-marker-never-echo")
    );
}

#[test]
fn foreground_credentials_require_private_files_before_creating_state() {
    let fixture = Fixture::new();
    let credential = fixture.config.join("model-key");
    fs::write(&credential, "private-test-api-key").unwrap();
    fs::set_permissions(&credential, fs::Permissions::from_mode(0o644)).unwrap();
    fixture.settings(&external_settings(Some(AuthReference::File {
        path: credential,
    })));
    let output = run_bounded(fixture.command(&["daemon", "run"]));
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(!fixture.state.exists());
    assert!(
        !String::from_utf8(output.stderr)
            .unwrap()
            .contains("private-test-api-key")
    );
}

#[test]
fn install_rejects_environment_authentication_before_any_manager_operation() {
    let fixture = Fixture::new();
    fixture.settings(&external_settings(Some(AuthReference::Environment {
        name: "STRAPON_CLI_SERVICE_AUTH".into(),
    })));
    let mut command = fixture.command(&["daemon", "install"]);
    command.env("STRAPON_CLI_SERVICE_AUTH", "private-env-test-api-key");
    let output = run_bounded(command);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(!fixture.state.exists());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("service") && (error.contains("environment") || error.contains("file")),
        "{error}"
    );
    assert!(!error.contains("private-env-test-api-key"));
}

#[test]
fn unmanaged_entry_rejects_identity_before_reading_credentials() {
    let fixture = Fixture::new();
    fixture.raw_settings("schema_version = \"private-marker-never-echo\"\n");
    let output = run_bounded(fixture.command(&[
        "daemon",
        "serve-managed",
        "--service-id",
        "unowned.test.service",
    ]));
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        !String::from_utf8(output.stderr)
            .unwrap()
            .contains("private-marker-never-echo")
    );
}

#[tokio::test]
async fn ready_foreground_records_saved_snapshot_and_explicit_overrides() {
    let fixture = Fixture::new();
    let credential = fixture.config.join("model-key");
    fs::write(&credential, "private-test-api-key").unwrap();
    fs::set_permissions(&credential, fs::Permissions::from_mode(0o600)).unwrap();
    fixture.settings(&external_settings(Some(AuthReference::File {
        path: credential,
    })));
    let store = SettingsStore::open(&fixture.config).unwrap();
    let desired = store.load().unwrap();
    for overridden in [false, true] {
        let mut command = fixture.command(&["daemon", "run"]);
        if overridden {
            command.args(["--model", "explicit-wire-model"]);
        }
        let mut child =
            ChildGuard::spawn(command.stdout(Stdio::piped()).stderr(Stdio::piped())).unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        let applied = loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "foreground daemon exited before readiness"
            );
            if let Some(applied) = store.load_applied(&fixture.state).unwrap()
                && applied.daemon.pid == pid
            {
                break applied;
            }
            assert!(
                Instant::now() < deadline,
                "applied settings were not recorded at readiness"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(applied.captured.as_ref(), Some(&desired.stamp));
        assert_eq!(applied.has_overrides, overridden);
        assert!(applied.daemon.service_id.is_none());
        let paths = quip_runtime::RuntimePaths::new(&fixture.state, &fixture.config).unwrap();
        let mut client = quip_runtime::Client::connect(&paths).await.unwrap();
        assert!(
            matches!(client.request(quip_types::ClientAction::Status).await.unwrap(), quip_types::ServerResult::Status { daemon_pid, .. } if daemon_pid == pid)
        );
        drop(client);
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(pid as i32).unwrap(),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        child.wait_within(Duration::from_secs(10));
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
        assert_eq!(
            store.load().unwrap().stamp,
            desired.stamp,
            "overrides must not edit desired settings"
        );
    }
}
