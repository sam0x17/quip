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
    let mut desired = original.settings;
    desired.lightpanda = false;
    let saved = store.update(&original.stamp, desired).unwrap();
    let output = doctor(&paths);
    assert!(output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("quip-doctor-private"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("quip-doctor-private"));
    let changed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(diagnostic(&changed, "applied_settings"), "notice");
    assert_eq!(store.load().unwrap().stamp, saved.stamp);
    assert_eq!(
        endpoint.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}
