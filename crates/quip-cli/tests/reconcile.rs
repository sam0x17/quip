//! Reconciling a chat's tool call whose outcome is unknown, and stopping
//! its background jobs, from the CLI.

use quip_store::{JobLimits, NewJob, Store};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    os::unix::{
        fs::PermissionsExt,
        net::UnixStream,
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command as Process, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Fixture {
    root: tempfile::TempDir,
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-cli-reconcile-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(root.path().join("work")).unwrap();
        Self { root }
    }

    fn work(&self) -> PathBuf {
        std::fs::canonicalize(self.root.path().join("work")).unwrap()
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state")
    }

    fn command(&self) -> Process {
        let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
        command
            .arg("--state-dir")
            .arg(self.state())
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.work())
            .env_remove("SHELL");
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command().args(arguments).output().unwrap()
    }

    fn json(&self, arguments: &[&str]) -> Value {
        let output = self.run(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn daemon(&self) -> Daemon {
        let daemon = Daemon(
            self.command()
                .args([
                    "daemon",
                    "run",
                    "--endpoint",
                    "http://127.0.0.1:1/v1/chat/completions",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = self.state().join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < deadline, "the daemon did not start");
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }
}

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 1_000)
        .unwrap()
        .result
}

/// A chat whose turn stopped while a mutating tool call was running, so its
/// outcome is unknown.
fn chat_with_an_unknown_effect(state: &Path, cwd: &Path) -> (Session, Run, ToolInvocationId) {
    let mut store = Store::open(state.join("journal.sqlite3")).unwrap();
    let CommandResult::Session(session) = execute(
        &mut store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: cwd.to_string_lossy().into_owned(),
            name: "reconcile".into(),
            environment: None,
            tools: None,
        },
    ) else {
        panic!("expected a session");
    };
    let revision = store
        .get_branch(session.active_branch)
        .unwrap()
        .context_revision;
    let CommandResult::Run(run) = execute(
        &mut store,
        Command::BeginTurn {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: revision,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "Build the project."),
            supersede: None,
        },
    ) else {
        panic!("expected a run");
    };
    let tool = ToolInvocationId::new();
    execute(
        &mut store,
        Command::PrepareTool {
            lease: run.lease(),
            id: tool,
            call_id: "build".into(),
            name: "bash".into(),
            arguments: json!({"command": "cargo build"}),
            effect: EffectKind::Mutating,
        },
    );
    execute(
        &mut store,
        Command::StartTool {
            lease: run.lease(),
            id: tool,
        },
    );
    execute(
        &mut store,
        Command::SetRunState {
            lease: run.lease(),
            state: RunState::Interrupted,
            reason: Some("the daemon stopped during the call".into()),
        },
    );
    assert_eq!(
        store.get_tool(tool).unwrap().state,
        ToolState::OutcomeUnknown
    );
    (session, run, tool)
}

#[test]
fn persistent_reconcile_lists_and_settles_unknown_effects() {
    let fixture = Fixture::new();
    // The daemon prepares the state directory; the chat is written while it
    // is stopped.
    drop(fixture.daemon());
    let (session, run, tool) = chat_with_an_unknown_effect(&fixture.state(), &fixture.work());
    let _daemon = fixture.daemon();
    let session_id = session.id.to_string();

    let listed = fixture.json(&["run", "uncertain-effects", "--session", &session_id]);
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["id"], json!(tool));
    assert_eq!(listed[0]["name"], "bash");
    assert_eq!(listed[0]["state"], "outcome_unknown");

    let receipt = fixture.json(&[
        "run",
        "reconcile-effect",
        &run.id.to_string(),
        &tool.to_string(),
        "failed",
    ]);
    let reconciled = &receipt["result"]["data"];
    assert_eq!(reconciled["id"], json!(tool), "{receipt}");
    assert_eq!(reconciled["state"], "settled", "{receipt}");
    assert_eq!(reconciled["outcome"]["is_error"], true, "{receipt}");
    let settled = fixture.json(&["run", "uncertain-effects", "--session", &session_id]);
    assert_eq!(settled, json!([]));

    // A second reconciliation is refused: the outcome is recorded.
    let again = fixture.run(&[
        "run",
        "reconcile-effect",
        &run.id.to_string(),
        &tool.to_string(),
        "succeeded",
    ]);
    assert!(!again.status.success());

    // Reconciling resumes nothing.
    let shown = fixture.json(&["run", "show", &run.id.to_string()]);
    assert_eq!(shown["data"]["state"], "interrupted", "{shown}");
}

/// A chat whose turn stopped after its `bash` call had detached into a job
/// running `process`.
fn chat_with_a_job(state: &Path, cwd: &Path, process: ProcessIdentity) -> (Session, JobId) {
    let mut store = Store::open(state.join("journal.sqlite3")).unwrap();
    let CommandResult::Session(session) = execute(
        &mut store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: cwd.to_string_lossy().into_owned(),
            name: "jobs".into(),
            environment: None,
            tools: None,
        },
    ) else {
        panic!("expected a session");
    };
    let revision = store
        .get_branch(session.active_branch)
        .unwrap()
        .context_revision;
    let CommandResult::Run(run) = execute(
        &mut store,
        Command::BeginTurn {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: revision,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "Build the project."),
            supersede: None,
        },
    ) else {
        panic!("expected a run");
    };
    let tool = ToolInvocationId::new();
    for command in [
        Command::PrepareTool {
            lease: run.lease(),
            id: tool,
            call_id: "build".into(),
            name: "bash".into(),
            arguments: json!({"command": "sleep 30"}),
            effect: EffectKind::Mutating,
        },
        Command::StartTool {
            lease: run.lease(),
            id: tool,
        },
        Command::BindToolProcess {
            lease: run.lease(),
            id: tool,
            process: process.clone(),
        },
    ] {
        execute(&mut store, command);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let job = JobId::new();
    assert!(
        store
            .record_job(
                &NewJob {
                    id: job,
                    session_id: session.id,
                    run_id: run.id,
                    tool_id: tool,
                    command: "sleep 30".into(),
                    process,
                    started_at: now,
                    timeout_at: now + 600_000,
                },
                JobLimits::default(),
                now,
            )
            .unwrap()
    );
    execute(
        &mut store,
        Command::SetRunState {
            lease: run.lease(),
            state: RunState::Interrupted,
            reason: Some("the daemon stopped".into()),
        },
    );
    // The call that detached keeps its known, provisional result.
    assert_eq!(store.get_tool(tool).unwrap().state, ToolState::Settled);
    (session, job)
}

#[test]
fn run_jobs_lists_and_kills_a_job_the_daemon_reattached() {
    let fixture = Fixture::new();
    drop(fixture.daemon());
    let mut sleeper = Process::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let process = quip_tools::process::identity(sleeper.id())
        .unwrap()
        .unwrap();
    let (session, job) = chat_with_a_job(&fixture.state(), &fixture.work(), process);
    let _daemon = fixture.daemon();

    let session_id = session.id.to_string();
    for listing in [
        &["run", "jobs"][..],
        &["run", "jobs", "--session", &session_id],
    ] {
        let listed = fixture.json(listing);
        let listed = listed["data"].as_array().unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0]["id"], json!(job));
        assert_eq!(listed[0]["state"], "running");
        assert_eq!(listed[0]["command"], "sleep 30");
    }
    let other = SessionId::new().to_string();
    let none = fixture.json(&["run", "jobs", "--session", &other]);
    assert_eq!(none["data"], json!([]));
    let unknown = fixture.run(&["run", "jobs", "--kill", "00000000"]);
    assert!(!unknown.status.success());

    // The end of its ID that the terminal shows names it.
    let id = job.to_string();
    let shown = id[id.len() - 8..].to_uppercase();
    let killed = fixture.json(&["run", "jobs", "--kill", &shown]);
    assert_eq!(killed["data"][0]["id"], json!(job), "{killed}");
    assert_eq!(killed["data"][0]["state"], "killed", "{killed}");
    assert_eq!(sleeper.wait().unwrap().signal(), Some(9));
    assert_eq!(fixture.json(&["run", "jobs"])["data"], json!([]));
}
