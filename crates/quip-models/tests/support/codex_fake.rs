//! The fake Codex daemon for the codex-pipe tests (CP §19.1):
//! `quip-fake-codex-appserver` in its own temporary layout, and helpers to
//! read what it saw.
//!
//! The fake binds its socket under a temporary stand-in for `/tmp`, so no
//! test touches the real `/tmp/codex-daemon-<uid>`, a real `CODEX_HOME` or
//! a real daemon.
#![allow(dead_code)]

use quip_codex_pipe::socket::{self, TrustedSocket};
use quip_models::{
    CompletionRequest, ModelError, ModelEvent, RequestMessage,
    wire::codex_pipe::{
        CodexPipe, CodexPipeProvider, CodexPipeSettings, CodexPipeStream, LEASE_DIR, LeaseRecord,
        PipeOptions, PureCatalog,
    },
};
use quip_types::ToolDefinition;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

pub const MODEL: &str = "gpt-test";
pub const PROVIDER: &str = "gw";
pub const VERSION: &str = "0.1.0-test";

/// A running fake daemon in its own temporary layout: `home` is its
/// `CODEX_HOME` and `state` Quip's `$QUIP_STATE/codex-pipe`, in one
/// directory; `root` is the stand-in for `/tmp`.
pub struct Fake {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    directory: tempfile::TempDir,
    root: tempfile::TempDir,
}

impl Fake {
    pub fn start(scenario: &str) -> Self {
        Self::start_with(scenario, None)
    }

    /// A fake daemon that reports Codex `version`.
    pub fn start_versioned(scenario: &str, version: &str) -> Self {
        Self::start_with(scenario, Some(version))
    }

    fn start_with(scenario: &str, version: Option<&str>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        for name in ["home", "state"] {
            std::fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        // Short: socket paths must fit `sun_path`, and the daemon's name for
        // its socket is 64 characters long.
        let root = tempfile::Builder::new()
            .prefix("q")
            .rand_bytes(4)
            .tempdir_in("/tmp")
            .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_quip-fake-codex-appserver"))
            .arg("--home")
            .arg(directory.path().join("home"))
            .arg("--root")
            .arg(root.path())
            .arg("--record")
            .arg(directory.path().join("record.json"))
            .arg("--scenario")
            .arg(scenario)
            .args(
                version
                    .map(|version| ["--fake-version", version])
                    .into_iter()
                    .flatten(),
            )
            .env_remove("CODEX_HOME")
            .env_remove("FAKE_CODEX_VERSION")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready", "the fake daemon didn't start");
        Self {
            child,
            stdin,
            stdout,
            directory,
            root,
        }
    }

    pub fn home(&self) -> PathBuf {
        self.directory.path().join("home")
    }

    pub fn state(&self) -> PathBuf {
        self.directory.path().join("state")
    }

    /// The stand-in for `/tmp` the fake's socket lives under.
    pub fn root_path(&self) -> &std::path::Path {
        self.root.path()
    }

    /// The fake's socket, verified as the pipe verifies the real one, under
    /// the stand-in root.
    pub fn socket(&self) -> TrustedSocket {
        let uid = rustix::process::geteuid().as_raw();
        socket::verify_in(&self.home(), self.root.path(), uid).unwrap()
    }

    pub fn pipe(&self) -> Arc<CodexPipe> {
        Arc::new(CodexPipe::with_socket(
            self.home(),
            self.state(),
            self.socket(),
            VERSION,
        ))
    }

    /// A pipe with other lifetimes and limits.
    pub fn pipe_with(&self, options: PipeOptions) -> Arc<CodexPipe> {
        Arc::new(
            CodexPipe::with_socket(self.home(), self.state(), self.socket(), VERSION)
                .with_options(options),
        )
    }

    /// A `codex` executable for calibration: a script that reports Codex
    /// `version` and runs the fake in `app-server` mode with `scenario`,
    /// logging each run's arguments ([`Fake::codex_runs`]) and keeping
    /// its record ([`Fake::codex_record`]). Each version and scenario gets
    /// its own script, so its own digest.
    pub fn codex(&self, version: &str, scenario: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let directory = self
            .directory
            .path()
            .join(format!("codex-{version}-{scenario}"));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("codex");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{log}'\nexec '{fake}' --fake-version '{version}' \
             --scenario '{scenario}' --record '{record}' \"$@\"\n",
            log = self.directory.path().join("codex-runs.log").display(),
            fake = env!("CARGO_BIN_EXE_quip-fake-codex-appserver"),
            record = self.directory.path().join("codex-record.json").display(),
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The arguments of each run of a [`Fake::codex`] script, in order.
    pub fn codex_runs(&self) -> Vec<String> {
        std::fs::read_to_string(self.directory.path().join("codex-runs.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The record of the last `app-server` run of a [`Fake::codex`]
    /// script.
    pub fn codex_record(&self) -> Value {
        let bytes = std::fs::read(self.directory.path().join("codex-record.json")).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    pub fn provider(&self, settings: CodexPipeSettings) -> CodexPipeProvider {
        CodexPipeProvider::new(self.pipe(), settings)
    }

    /// Closes every connection, as a daemon restart would.
    pub fn drop_connections(&mut self) {
        writeln!(self.stdin, "drop").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "dropped");
    }

    /// Sends a control command and waits for the fake's `done`.
    fn control(&mut self, command: &str) {
        writeln!(self.stdin, "{command}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "done", "{command}");
    }

    /// Changes the login `account/read` reports (`none` signs out) and
    /// broadcasts `account/updated`, as Codex does after a login change.
    pub fn set_account(&mut self, kind: &str, plan: Option<&str>) {
        self.control(&format!("account {kind} {}", plan.unwrap_or_default()));
    }

    /// Broadcasts `account/rateLimits/updated` with these usage windows.
    pub fn rate_limits(&mut self, primary: i64, secondary: i64) {
        self.control(&format!("rate_limits {primary} {secondary}"));
    }

    /// The leases in Quip's state directory, by file name.
    pub fn leases(&self) -> Vec<(String, LeaseRecord)> {
        let directory = self.state().join(LEASE_DIR);
        let mut leases: Vec<(String, LeaseRecord)> = std::fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .map(|entry| {
                let bytes = std::fs::read(entry.path()).unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    serde_json::from_slice(&bytes).unwrap(),
                )
            })
            .collect();
        leases.sort_by(|a, b| a.0.cmp(&b.0));
        leases
    }

    /// The thread ids the leases name.
    pub fn leased_threads(&self) -> Vec<String> {
        self.leases()
            .into_iter()
            .map(|(_, record)| record.thread_id)
            .collect()
    }

    /// Waits until `ready` holds, polling.
    pub async fn until(&self, what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Settings for [`MODEL`] on `provider_id`, with a pure catalog for it
    /// written under the state directory, as every pipe step needs.
    pub fn settings(&self, provider_id: &str) -> CodexPipeSettings {
        let source = json!({"models": [{"slug": MODEL, "context_window": 272000,
                                        "use_responses_lite": true}]});
        let catalog = PureCatalog::build(source.to_string().as_bytes(), &[MODEL])
            .unwrap()
            .write(&self.state().join("catalog"))
            .unwrap();
        CodexPipeSettings::new(MODEL, provider_id, catalog)
    }

    /// What the fake saw so far.
    pub fn record(&mut self) -> Value {
        writeln!(self.stdin, "dump").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "dumped");
        let bytes = std::fs::read(self.directory.path().join("record.json")).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The record once `ready` holds for it; the release of a thread runs
    /// after the step returns.
    pub async fn record_when(&mut self, ready: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let record = self.record();
            if ready(&record) {
                return record;
            }
            assert!(
                Instant::now() < deadline,
                "the fake never reached the expected state: {}",
                summary(&record)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The record once every thread is released and unloaded.
    pub async fn released(&mut self, threads: usize) -> Value {
        self.record_when(|record| {
            len(record, "unsubscribes") >= threads && len(record, "loaded_threads") == 0
        })
        .await
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The record without the large parts, for failure messages.
pub fn summary(record: &Value) -> Value {
    let mut summary = record.clone();
    for key in ["frames", "requests"] {
        summary[key] = json!(len(record, key));
    }
    summary
}

pub fn len(record: &Value, key: &str) -> usize {
    record[key].as_array().map_or(0, Vec::len)
}

pub fn no_violations(record: &Value) {
    assert_eq!(record["violations"], json!([]), "{}", summary(record));
    assert_eq!(record["codex_tool_executions"], 0, "{}", summary(record));
}

pub fn frames<'a>(record: &'a Value, method: &str) -> Vec<&'a Value> {
    record["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|frame| frame["method"] == method)
        .collect()
}

pub fn tool(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: format!("The {name} tool."),
        parameters: json!({
            "type": "object",
            "properties": {"n": {"type": "integer"}},
            "required": ["n"],
        }),
    }
}

pub fn request(messages: Vec<RequestMessage>, tools: &[&str]) -> CompletionRequest {
    CompletionRequest {
        messages,
        tools: tools.iter().map(|name| tool(name)).collect(),
        ..CompletionRequest::default()
    }
}

pub fn hello() -> CompletionRequest {
    request(
        vec![
            RequestMessage::system("You are Quip."),
            RequestMessage::user("hi"),
        ],
        &["read"],
    )
}

pub async fn drain(stream: &mut CodexPipeStream) -> (Vec<ModelEvent>, Option<ModelError>) {
    let mut events = Vec::new();
    loop {
        match stream.next_event().await {
            Ok(Some(event)) => events.push(event),
            Ok(None) => return (events, None),
            Err(error) => return (events, Some(error)),
        }
    }
}

pub fn texts(events: &[ModelEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

pub fn input_text(item: &Value) -> Option<&str> {
    item["content"][0]["text"].as_str()
}

/// Compares `actual` with the golden `name`, or rewrites the golden under
/// `QUIP_UPDATE_GOLDENS=1`. Key order counts.
pub fn golden(name: &str, actual: &Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/external/codex_pipe")
        .join(format!("{name}.json"));
    let rendered = format!("{}\n", serde_json::to_string_pretty(actual).unwrap());
    if std::env::var("QUIP_UPDATE_GOLDENS").as_deref() == Ok("1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, rendered).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing golden {}; run with QUIP_UPDATE_GOLDENS=1",
            path.display()
        )
    });
    assert_eq!(rendered, expected, "golden {name} differs");
}
