//! `quip model install`, `jobs` and `cancel` through a journal-only daemon
//! in a throwaway home, and offline. No job downloads anything: the one
//! that starts waits for a model lock this test holds until the daemon is
//! gone, and an install without a daemon, which would download in the
//! terminal, never runs here.

use quip_runtime::settings::SettingsStore;
use serde_json::Value;
use std::{
    fs,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const SUPPORTED: bool = cfg!(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
));

/// macOS adds `__CF_USER_TEXT_ENCODING` to a process's environment when it
/// is missing, so it is set here on every platform.
const BASE: [(&str, &str); 4] = [
    ("HOME", "/nonexistent-home"),
    ("PATH", "/usr/bin:/bin"),
    ("SHELL", "/bin/sh"),
    ("__CF_USER_TEXT_ENCODING", "0x1F5:0x0:0x0"),
];

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-model-jobs-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["state", "config", "work"] {
            fs::create_dir(root.path().join(name)).unwrap();
            fs::set_permissions(root.path().join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_clear()
            .envs(BASE)
            .arg("--state-dir")
            .arg(self.path("state"))
            .arg("--config-dir")
            .arg(self.path("config"))
            .args(arguments)
            .current_dir(self.path("work"))
            .stdin(Stdio::null());
        command
    }

    fn quip(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().unwrap()
    }

    fn daemon(&self) -> Daemon {
        let mut daemon = Daemon(
            self.command(&["daemon", "run"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = self.path("state").join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before binding"
            );
            assert!(Instant::now() < deadline, "daemon socket did not appear");
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn jobs(&self) -> Value {
        let output = self.quip(&["model", "jobs", "--json"]);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn model_jobs_start_wait_for_the_lock_and_cancel_through_the_daemon() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon();
    let listed = fixture.jobs();
    assert_eq!(listed["service"], "running");
    assert_eq!(listed["jobs"], serde_json::json!([]));
    let shown = fixture.quip(&["model", "jobs"]);
    assert_eq!(text(&shown.stdout), "No model jobs.\n");

    let unknown = fixture.quip(&["model", "install", "qwen9-huge"]);
    assert_eq!(unknown.status.code(), Some(7), "{unknown:?}");
    assert_eq!(
        text(&unknown.stderr),
        "quip: qwen9-huge is not a curated model; quip model available lists them\n"
    );
    let missing = fixture.quip(&["model", "cancel", "01938a3e-9a4b-7cc0-8000-0000000000aa"]);
    assert_eq!(missing.status.code(), Some(7), "{missing:?}");

    if !SUPPORTED {
        // The service installs models only where Quip manages an engine.
        let refused = fixture.quip(&["model", "install", "qwen4-standard", "--detach"]);
        assert_eq!(refused.status.code(), Some(3), "{refused:?}");
        return;
    }

    // `quip model download` in another terminal holds the model's lock, so
    // the job waits instead of downloading.
    let store = SettingsStore::open(fixture.path("config")).unwrap();
    let held = store.lock_model_download("qwen4-standard").unwrap();
    let started = fixture.quip(&["model", "install", "qwen4-standard", "--detach"]);
    assert!(started.status.success(), "{started:?}");
    let said = text(&started.stdout);
    assert!(said.starts_with("Model job "), "{said}");
    assert!(said.contains("quip model cancel "), "{said}");

    let deadline = Instant::now() + Duration::from_secs(10);
    let waiting = loop {
        let listed = fixture.jobs();
        let job = listed["jobs"][0].clone();
        if job["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("Another Quip process"))
        {
            break job;
        }
        assert!(Instant::now() < deadline, "the job never waited: {listed}");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(waiting["phase"], "queued");
    assert_eq!(waiting["model"], "qwen4-standard");
    let id = waiting["id"].as_str().unwrap().to_owned();
    // A second install gets the same job.
    let again = fixture.quip(&["model", "install", "qwen4-standard", "--detach"]);
    assert!(text(&again.stdout).contains(&id), "{again:?}");

    let cancelled = fixture.quip(&["model", "cancel", "qwen4-standard"]);
    assert!(cancelled.status.success(), "{cancelled:?}");
    assert_eq!(text(&cancelled.stdout), "Cancelled.\n");
    let listed = fixture.jobs();
    assert_eq!(listed["jobs"][0]["id"], id.as_str());
    assert_eq!(listed["jobs"][0]["phase"], "cancelled");

    // The daemon goes before the lock, so nothing downloads.
    drop(daemon);
    drop(held);

    let recorded = fixture.jobs();
    assert_eq!(recorded["service"], "not_running");
    assert_eq!(recorded["jobs"][0]["id"], id.as_str());
    let offline = fixture.quip(&["model", "cancel", &id]);
    assert_eq!(offline.status.code(), Some(8), "{offline:?}");
}
