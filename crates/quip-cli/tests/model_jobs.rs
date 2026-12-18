//! `quip model install`, `jobs`, `pause`, `resume` and `cancel` through a
//! journal-only daemon in a throwaway home, and offline. No job downloads anything: the one
//! that starts waits for a model lock this test holds until the daemon is
//! gone, which it takes before the daemon starts, so that even a panic
//! kills the daemon before the lock is let go. An install without a daemon,
//! which would download in the terminal, runs here only with `--detach`,
//! which stops instead. `quip status` with jobs also runs against a
//! scripted daemon whose engine does not answer in time.

#[path = "support/pty.rs"]
mod pty;

use quip_runtime::settings::SettingsStore;
use quip_types::{
    ClientAction, ClientRequest, ErrorCode, ModelJob, ModelJobId, ModelJobList, ModelJobPhase,
    ModelJobProgress, ModelReply, ProtocolError, ServerResponse, ServerResult,
};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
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

struct Guard(Child);

impl Drop for Guard {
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
        self.with_config(&self.path("config"), arguments)
    }

    fn with_config(&self, config: &std::path::Path, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_clear()
            .envs(BASE)
            .arg("--state-dir")
            .arg(self.path("state"))
            .arg("--config-dir")
            .arg(config)
            .args(arguments)
            .current_dir(self.path("work"))
            .stdin(Stdio::null());
        command
    }

    fn quip(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().unwrap()
    }

    fn daemon(&self) -> Guard {
        let mut daemon = Guard(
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

    /// `quip model available --json`: where its jobs come from, and
    /// qwen4-standard's record.
    fn available(&self) -> (Value, Value) {
        let output = self.quip(&["model", "available", "--json"]);
        assert!(output.status.success(), "{output:?}");
        let available: Value = serde_json::from_slice(&output.stdout).unwrap();
        let standard = available["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["id"] == "qwen4-standard")
            .unwrap()
            .clone();
        (available["service"].clone(), standard)
    }

    /// Check the interactive path while the isolated daemon holds a
    /// paused job. The client can leave without touching that job.
    fn dashboard(&self) {
        let (controller, terminal) = pty::terminal();
        rustix::termios::tcsetwinsize(
            &terminal,
            rustix::termios::Winsize {
                ws_row: 40,
                ws_col: 124,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        let mut child = Guard(
            self.command(&["status"])
                .env("TERM", "xterm-256color")
                .stdin(Stdio::from(terminal.try_clone().unwrap()))
                .stdout(Stdio::from(terminal.try_clone().unwrap()))
                .stderr(Stdio::from(terminal.try_clone().unwrap()))
                .spawn()
                .unwrap(),
        );
        let until = Instant::now() + Duration::from_secs(12);
        let mut output = Vec::new();
        let mut quitting = false;
        loop {
            output.extend(pty::drain(&controller));
            let shown = String::from_utf8_lossy(&output);
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(quitting && status.success(), "{status}: {shown:?}");
                return;
            }
            assert!(Instant::now() < until, "dashboard timed out: {shown:?}");
            if !quitting
                && ["MODELS", "qwen4-standard", "paused", "resume"]
                    .iter()
                    .all(|part| shown.contains(part))
            {
                rustix::io::write(&controller, b"q").unwrap();
                quitting = true;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }

    /// `quip status`'s `data`.
    fn status(&self) -> Value {
        let output = self.quip(&["status"]);
        assert!(output.status.success(), "{output:?}");
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        status["data"].clone()
    }
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn model_changes_require_the_services_configuration_but_accept_an_alias() {
    use quip_runtime::models::storage::platform_weights;
    let fixture = Fixture::new();
    let config = fixture.path("config");
    let other = fixture.path("work");
    let alias = fixture.root.path().join("config alias");
    std::os::unix::fs::symlink(&config, &alias).unwrap();
    let id = "qwen4-standard";
    for root in [&config, &other] {
        platform_weights::sparse_verified_fixture(root, id, &root.join("models").join(id));
    }
    let store = SettingsStore::open(&config).unwrap();
    let installing = "qwen4-abliterated";
    let _lock = store.lock_model_download(installing).unwrap();
    let _daemon = fixture.daemon();
    let blocked = |args: &[&str]| {
        let output = fixture.with_config(&other, args).output().unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(
            text(&output.stderr).contains("state and config directories"),
            "{output:?}"
        );
    };
    blocked(&["model", "remove", id]);
    for root in [&config, &other] {
        assert!(
            platform_weights::verified_model_path(root, id, &root.join("models").join(id)).is_ok()
        );
    }
    let install = ["model", "install", installing, "--detach"];
    blocked(&install);
    let destination = other.join("new destination");
    blocked(&[
        "model",
        "install",
        installing,
        "--detach",
        "--destination",
        destination.to_str().unwrap(),
    ]);
    assert!(!destination.exists());
    assert!(!other.join("settings.toml").exists());
    assert_eq!(fixture.jobs()["jobs"], serde_json::json!([]));
    if SUPPORTED {
        let started = fixture.with_config(&alias, &install).output().unwrap();
        assert!(started.status.success(), "{started:?}");
        blocked(&["model", "pause", installing]);
        blocked(&["model", "cancel", installing]);
        assert!(
            fixture
                .quip(&["model", "pause", installing])
                .status
                .success()
        );
        blocked(&["model", "resume", installing]);
        assert_eq!(fixture.jobs()["jobs"][0]["phase"], "paused");
    }
}

#[test]
fn model_jobs_start_wait_for_the_lock_and_cancel_through_the_daemon() {
    let fixture = Fixture::new();
    // `quip model download` in another terminal holds the model's lock, so
    // the job waits instead of downloading. Bound before the daemon, so the
    // daemon goes first however the test ends.
    let store = SettingsStore::open(fixture.path("config")).unwrap();
    let held = store.lock_model_download("qwen4-standard").unwrap();
    let mut daemon = fixture.daemon();
    let listed = fixture.jobs();
    assert_eq!(listed["service"], "running");
    assert_eq!(listed["jobs"], serde_json::json!([]));
    let shown = fixture.quip(&["model", "jobs"]);
    assert_eq!(text(&shown.stdout), "No model jobs.\n");
    // Without a job, `quip status` has no Models block.
    assert_eq!(fixture.status().get("models"), None);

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
    let busy = fixture.quip(&["model", "remove", "qwen4-standard"]);
    assert_eq!(busy.status.code(), Some(3), "{busy:?}");
    assert!(
        text(&busy.stderr).contains("unfinished install"),
        "{busy:?}"
    );
    let id = waiting["id"].as_str().unwrap().to_owned();
    let models = fixture.status()["models"].clone();
    assert_eq!(models["jobs"][0]["id"], id.as_str(), "{models}");
    assert_eq!(models["jobs"][0]["phase"], "queued");
    // `quip model available` shows the running service's job by its model.
    let (service, standard) = fixture.available();
    assert_eq!(service, "running");
    assert_eq!(standard["state"], "not_downloaded");
    assert_eq!(standard["job"]["id"], id.as_str(), "{standard}");
    assert_eq!(standard["job"]["phase"], "queued");
    let shown = fixture.quip(&["model", "available"]);
    let row = text(&shown.stdout)
        .lines()
        .find(|line| line.starts_with("qwen4-standard "))
        .unwrap()
        .to_owned();
    assert!(row.contains("  queued, not downloaded  "), "{shown:?}");
    assert!(
        text(&shown.stdout)
            .contains("\n`quip model jobs` shows each install job with its next step.\n"),
        "{shown:?}"
    );
    // A second install gets the same job.
    let again = fixture.quip(&["model", "install", "qwen4-standard", "--detach"]);
    assert!(text(&again.stdout).contains(&id), "{again:?}");

    // A paused job stays paused when the daemon restarts, and resuming it
    // puts it back behind the same lock.
    let paused = fixture.quip(&["model", "pause", "qwen4-standard"]);
    assert!(paused.status.success(), "{paused:?}");
    assert_eq!(
        text(&paused.stdout),
        "Paused.\nquip model resume qwen4-standard continues it; quip model cancel \
         qwen4-standard ends it.\n"
    );
    let again = fixture.quip(&["model", "pause", &id]);
    assert!(
        text(&again.stdout).starts_with(&format!("Model job {id} is paused already: ")),
        "{again:?}"
    );
    assert_eq!(
        fixture.status()["models"]["jobs"][0]["phase"],
        "paused",
        "a paused job is in the status"
    );
    fixture.dashboard();
    drop(daemon);
    assert_eq!(fixture.jobs()["jobs"][0]["phase"], "paused");
    // Without the service, `available` reads its records: the same shape.
    let (service, standard) = fixture.available();
    assert_eq!(service, "not_running");
    assert_eq!(standard["job"]["phase"], "paused", "{standard}");
    let shown = fixture.quip(&["model", "available"]);
    assert!(
        text(&shown.stdout).contains(
            "\nThe Quip service is not running: these install jobs are from its records, and \
             continue when it starts, a paused one once it is resumed.\n"
        ),
        "{shown:?}"
    );
    daemon = fixture.daemon();
    thread::sleep(Duration::from_millis(200));
    let listed = fixture.jobs();
    assert_eq!(listed["service"], "running");
    assert_eq!(listed["jobs"][0]["phase"], "paused", "{listed}");
    let resumed = fixture.quip(&["model", "resume", "qwen4-standard"]);
    assert!(resumed.status.success(), "{resumed:?}");
    assert!(
        text(&resumed.stdout).starts_with(&format!("Model job {id} continues: ")),
        "{resumed:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let job = fixture.jobs()["jobs"][0].clone();
        if job["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("Another Quip process"))
        {
            break;
        }
        assert!(Instant::now() < deadline, "the job never waited: {job}");
        thread::sleep(Duration::from_millis(50));
    }
    let resumed = fixture.quip(&["model", "resume", &id]);
    assert!(
        text(&resumed.stdout).starts_with(&format!("Model job {id} is not paused; it is queued")),
        "{resumed:?}"
    );

    // A download in this terminal, or another directory, needs the lock:
    // a state that exits 3, not a bare error. The waiting job does not
    // hold it, so the state names another process.
    let download = fixture.quip(&["model", "download", "qwen4-standard"]);
    assert_eq!(download.status.code(), Some(3), "{download:?}");
    assert!(
        text(&download.stderr).contains("quip: Another Quip process is downloading "),
        "{download:?}"
    );
    let elsewhere = fixture.path("work").join("models");
    let moved = fixture.quip(&[
        "model",
        "install",
        "qwen4-standard",
        "--destination",
        elsewhere.to_str().unwrap(),
    ]);
    assert_eq!(moved.status.code(), Some(3), "{moved:?}");
    assert!(
        !elsewhere.exists(),
        "nothing is saved or made without the lock"
    );

    let cancelled = fixture.quip(&["model", "cancel", "qwen4-standard"]);
    assert!(cancelled.status.success(), "{cancelled:?}");
    assert_eq!(text(&cancelled.stdout), "Cancelled.\n");
    let listed = fixture.jobs();
    assert_eq!(listed["jobs"][0]["id"], id.as_str());
    assert_eq!(listed["jobs"][0]["phase"], "cancelled");
    assert_eq!(
        fixture.status().get("models"),
        None,
        "a finished job leaves the status"
    );
    assert_eq!(fixture.available().1["job"], Value::Null, "and the listing");

    // The daemon goes before the lock, so nothing downloads.
    drop(daemon);
    drop(held);

    let recorded = fixture.jobs();
    assert_eq!(recorded["service"], "not_running");
    assert_eq!(recorded["jobs"][0]["id"], id.as_str());
    let offline = fixture.quip(&["model", "cancel", &id]);
    assert_eq!(offline.status.code(), Some(8), "{offline:?}");
    // In the background needs the service: without one, a state, and no
    // download in this terminal.
    let detached = fixture.quip(&["model", "install", "qwen4-standard", "--detach"]);
    assert_eq!(detached.status.code(), Some(8), "{detached:?}");
    let said = text(&detached.stderr);
    assert!(
        said.starts_with("quip: No Quip service is running, so nothing can install "),
        "{said}"
    );
    assert!(
        said.contains("quip model download qwen4-standard"),
        "{said}"
    );
}

#[test]
fn a_slow_engine_status_leaves_the_models_block_and_live_capacity_in_the_status() {
    check_partial_status("engine", false, &["status", "models", "capacity", "engine"]);
}

#[test]
fn status_keeps_live_capacity_and_engine_when_jobs_time_out() {
    check_partial_status(
        "models",
        false,
        &["status", "models", "status", "capacity", "engine"],
    );
}

#[test]
fn status_keeps_model_jobs_and_engine_when_capacity_times_out() {
    check_partial_status(
        "capacity",
        false,
        &["status", "models", "capacity", "status", "engine"],
    );
}

#[test]
fn status_never_combines_fields_from_a_replacement_daemon() {
    check_partial_status("models", true, &["status", "models", "status"]);
}

fn check_partial_status(slow: &'static str, replaced: bool, expected: &[&str]) {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.path("state").join("daemon.sock")).unwrap();
    let downloading = ModelJob {
        id: ModelJobId::new(),
        model: "qwen4-standard".into(),
        name: "Qwen4 35B A3B Standard (8-bit)".into(),
        phase: ModelJobPhase::Downloading,
        message: "Downloading Qwen4 35B A3B Standard (8-bit) from Hugging Face.".into(),
        next_step: None,
        failure: None,
        progress: ModelJobProgress {
            total_bytes: 62_060_000_000,
            present_bytes: 14_300_000_000,
            total_files: 12,
            bytes_per_second: 85_200_000,
            eta_seconds: Some(590),
            ..ModelJobProgress::default()
        },
        destination: None,
        created_at: 1,
        updated_at: 2,
    };
    let jobs = ModelJobList {
        revision: 7,
        jobs: vec![downloading.clone()],
    };
    // Ignore just one request. A timeout drops its stream, so check
    // that later reads use a fresh connection to the same service.
    let daemon = thread::spawn(move || {
        let mut asked = Vec::new();
        listener.set_nonblocking(true).unwrap();
        for attempt in 0..=usize::from(slow != "engine") {
            let start = Instant::now();
            let (mut writer, _) = loop {
                match listener.accept() {
                    Ok(pair) => break pair,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && start.elapsed() < Duration::from_secs(10) =>
                    {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(e) => panic!("status connection: {e}"),
                }
            };
            writer.set_nonblocking(false).unwrap();
            writer
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(writer.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                let name = match &request.action {
                    ClientAction::Status => "status",
                    ClientAction::Models(_) => "models",
                    ClientAction::Capacity(_) => "capacity",
                    ClientAction::Engine(_) => "engine",
                    _ => "other",
                };
                asked.push(name);
                if name == slow {
                    assert_eq!(attempt, 0);
                    continue;
                }
                let pid = if attempt > 0 && replaced { 100 } else { 99 };
                let result = match &request.action {
                ClientAction::Status => Ok(serde_json::from_value(serde_json::json!({
                    "type": "status",
                    "data": {"journal_version": 7, "last_event": 12, "daemon_pid": pid}
                }))
                .unwrap()),
                ClientAction::Models(_) => Ok(ServerResult::Models(Box::new(ModelReply::Jobs(
                    jobs.clone(),
                )))),
                ClientAction::Capacity(_) => Ok(serde_json::from_value(serde_json::json!({
                    "type": "capacity",
                    "data": {
                        "backend": "external",
                        "current": {
                            "context_tokens": 65536, "instances": 2,
                            "automatic": false, "reason": "live limit"
                        }
                    }
                }))
                .unwrap()),
                ClientAction::Engine(_) => Ok(serde_json::from_value(serde_json::json!({
                    "type": "engine",
                    "data": {"backend":"external","inhibited":false,"affected_runs":[],"gpu_wait":"live engine"}
                })).unwrap()),
                _ => Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "this fixture answers nothing else",
                )),
            };
                let response = ServerResponse {
                    version: request.version,
                    request_id: request.request_id,
                    result,
                };
                writeln!(writer, "{}", serde_json::to_string(&response).unwrap()).unwrap();
            }
        }
        asked
    });

    let data = fixture.status();
    assert_eq!(data["daemon_pid"], 99);
    if slow == "models" {
        assert!(data.get("models").is_none());
    } else {
        assert_eq!(data["models"]["revision"], 7);
        assert_eq!(
            data["models"]["jobs"],
            serde_json::to_value([&downloading]).unwrap()
        );
    }
    if slow == "engine" || replaced {
        assert_eq!(data.get("gpu_wait"), None);
    } else {
        assert_eq!(data["gpu_wait"], "live engine");
    }
    if slow != "capacity" && !replaced {
        assert_eq!(
            data["capacity"],
            "Capacity: 65,536 tokens (live limit) · 2 instances · no probe running"
        );
    }
    assert_eq!(daemon.join().unwrap(), expected);
}

#[test]
fn remove_requires_the_service_and_only_deletes_verified_owned_files() {
    use quip_runtime::models::storage::{platform_manifest, platform_weights};
    let id = "qwen4-standard";
    for keep in [true, false] {
        let fixture = Fixture::new();
        let config = fixture.path("config");
        let weights = config.join("models").join(id);
        platform_weights::sparse_verified_fixture(&config, id, &weights);
        let offline = fixture.quip(&["model", "remove", id]);
        assert_eq!(offline.status.code(), Some(8), "{offline:?}");
        assert!(platform_weights::verified_model_path(&config, id, &weights).is_ok());
        let _daemon = fixture.daemon();
        let unknown = fixture.quip(&["model", "remove", "unknown-model"]);
        assert_eq!(unknown.status.code(), Some(7), "{unknown:?}");
        let manifest = platform_manifest(quip_models::catalog::catalog_entry(id).unwrap()).unwrap();
        if keep {
            let output = fixture.quip(&["model", "remove", id, "--keep-files"]);
            assert!(output.status.success(), "{output:?}");
            assert!(text(&output.stdout).contains("Files were kept"));
        } else {
            let output = fixture.quip(&["model", "remove", id, "--json"]);
            assert!(output.status.success(), "{output:?}");
            let response: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(response["type"], "removed");
            assert_eq!(response["data"]["model"], id);
            assert_eq!(response["data"]["removed_bytes"], manifest.total_bytes());
        }
        assert!(platform_weights::verified_model_path(&config, id, &weights).is_err());
        for file in manifest.artifacts() {
            assert_eq!(weights.join(file.path()).exists(), keep);
        }
        let missing = fixture.quip(&["model", "remove", id]);
        assert_eq!(missing.status.code(), Some(7), "{missing:?}");
    }
}
