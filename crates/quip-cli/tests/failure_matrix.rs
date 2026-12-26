//! Deterministic crashes of real CLI and daemon processes in isolated homes.
use quip_test_support::process_daemon::{ProcessDaemon, private_command};
use quip_test_support::{bounded::DEFAULT, dirs::RuntimeDirs, process::ChildGuard};
use std::path::Path;
use std::{
    io::{Read, Write},
    process::{Command, Output, Stdio},
    thread,
};

#[path = "failure_matrix/agents.rs"]
mod agents;
#[path = "failure_matrix/binding.rs"]
mod binding;
#[path = "failure_matrix/compaction.rs"]
mod compaction;
#[path = "failure_matrix/environment.rs"]
mod environment;
#[path = "failure_matrix/journal.rs"]
mod journal;
#[path = "failure_matrix/mail.rs"]
mod mail;
#[path = "failure_matrix/recovery.rs"]
mod recovery;
#[path = "failure_matrix/secrets.rs"]
mod secrets;
#[path = "failure_matrix/settings.rs"]
mod settings;
#[path = "failure_matrix/storage.rs"]
mod storage;
#[path = "failure_matrix/terminal.rs"]
mod terminal;
#[path = "failure_matrix/tools.rs"]
mod tools;

const QUIP: &str = env!("CARGO_BIN_EXE_quip");

async fn history(
    rpc: &mut quip_runtime::Client,
    branch_id: quip_types::BranchId,
) -> Vec<quip_types::ConversationNode> {
    use quip_test_support::bounded::bounded;
    use quip_types::{ClientAction, ServerResult};
    let ServerResult::Nodes(mut raw) = bounded(rpc.request(ClientAction::ReadBranch {
        branch_id,
        before: None,
        limit: 64,
        compact: false,
    }))
    .await
    .unwrap() else {
        panic!("expected branch history")
    };
    raw.reverse();
    raw
}

fn cli(dirs: &RuntimeDirs) -> Command {
    let mut command = private_command(Path::new(QUIP), dirs);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

const ENDPOINT: &[&str] = &["--endpoint", "http://127.0.0.1:9/v1/chat/completions"];

fn daemon<'a>(
    dirs: &'a RuntimeDirs,
    plan: Option<&quip_test_support::fault::FaultPlan>,
) -> ProcessDaemon<'a> {
    ProcessDaemon::spawn(Path::new(QUIP), dirs, &[], ENDPOINT, plan)
}

fn run(command: &mut Command, input: &[u8]) -> Output {
    let mut child = ChildGuard::spawn(command.stdin(Stdio::piped())).unwrap();
    let drain = |mut pipe: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).unwrap();
            bytes
        })
    };
    let stdout = drain(Box::new(child.stdout().unwrap()));
    let stderr = drain(Box::new(child.stderr().unwrap()));
    if let Err(error) = child.stdin().unwrap().write_all(input) {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let status = child.wait_within(DEFAULT);
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

fn success(command: &mut Command, input: &[u8]) -> Vec<u8> {
    let output = run(command, input);
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

fn new_chat(dirs: &RuntimeDirs) -> quip_types::Session {
    let result: quip_types::ServerResult = serde_json::from_slice(&success(
        cli(dirs).args(["session", "new", "--name", "recovery fixture"]),
        &[],
    ))
    .unwrap();
    let quip_types::ServerResult::Command(receipt) = result else {
        panic!("expected receipt")
    };
    let quip_types::CommandResult::Session(session) = receipt.result else {
        panic!("expected session")
    };
    session
}
