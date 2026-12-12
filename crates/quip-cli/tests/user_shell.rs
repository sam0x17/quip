//! A running `!` command's output as clients poll it, from a real daemon
//! whose shells start through this binary's own exec helper.

use quip_runtime::{Client, EnvironmentStore, RuntimePaths};
use quip_types::*;
use std::{
    ffi::OsString,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command as Process, Stdio},
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

const TAIL_BYTES: usize = 16 * 1024;
const LINES: usize = 900;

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
        // A short explicit root also fits macOS's Unix socket path limit.
        let root = tempfile::Builder::new()
            .prefix("quip-cli-shell-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(root.path().join("work")).unwrap();
        Self { root }
    }

    fn work(&self) -> PathBuf {
        std::fs::canonicalize(self.root.path().join("work")).unwrap()
    }

    fn paths(&self) -> RuntimePaths {
        RuntimePaths::new(
            self.root.path().join("state"),
            self.root.path().join("config"),
        )
        .unwrap()
    }

    fn daemon(&self) -> Daemon {
        // No turn runs, so the endpoint is never called.
        let mut daemon = Daemon(
            Process::new(env!("CARGO_BIN_EXE_quip"))
                .env_remove("HOME")
                .arg("--state-dir")
                .arg(self.root.path().join("state"))
                .arg("--config-dir")
                .arg(self.root.path().join("config"))
                .args([
                    "daemon",
                    "run",
                    "--endpoint",
                    "http://127.0.0.1:1/v1/chat/completions",
                ])
                .current_dir(self.work())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = self.root.path().join("state/daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before binding"
            );
            assert!(Instant::now() < deadline, "daemon socket did not appear");
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon
    }
}

async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    timeout(Duration::from_secs(10), client.request(action))
        .await
        .expect("the daemon answers within ten seconds")
        .unwrap()
}

/// The decoded output of the command `a_running_shell_...` runs, up to the
/// pause before its last line.
fn before_end() -> String {
    let mut text = String::from("A\u{20ac}B\u{fffd}C\n");
    for index in 0..LINES {
        text.push_str(&format!(
            "{index} caf\u{e9} \u{20ac} \u{1f600} \u{65e5}\u{672c}\u{8a9e} r\u{e9}sum\u{e9}\n"
        ));
    }
    text
}

#[tokio::test]
async fn a_running_shell_decodes_split_and_invalid_bytes_with_exact_offsets() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let paths = fixture.paths();
    let mut client = Client::connect(&paths).await.unwrap();
    let environment = EnvironmentStore::open(&paths.state)
        .unwrap()
        .save([
            (OsString::from("SHELL"), OsString::from("/bin/sh")),
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        ])
        .unwrap();
    let ServerResult::Command(created) = ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: fixture.work().to_str().unwrap().into(),
            name: "shell output".into(),
            environment: Some(environment),
            tools: None,
        }))),
    )
    .await
    else {
        panic!("expected the created chat");
    };
    let CommandResult::Session(session) = created.result else {
        panic!("expected a session");
    };

    // The euro sign's last byte comes a second after its first two, \377 is
    // never UTF-8, and the lines pass the tail's limit before a last pause.
    let command = format!(
        "printf 'A\\342\\202'; sleep 1; printf '\\254B\\377C\\n'; i=0; \
         while [ $i -lt {LINES} ]; do printf '%s\\n' \"$i caf\u{e9} \u{20ac} \u{1f600} \
         \u{65e5}\u{672c}\u{8a9e} r\u{e9}sum\u{e9}\"; i=$((i+1)); done; sleep 1; printf 'end\\n'"
    );
    let paused = before_end().len();
    // The record says running until the daemon settles the finished shell,
    // so a late poll can already hold the last line.
    let expected = before_end() + "end\n";
    assert!(paused > 2 * TAIL_BYTES);
    let shell = UserShellRequest {
        id: CommandId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        command,
        exclude_from_context: true,
    };
    let (scope, id) = (shell.scope(), shell.id);
    ask(
        &mut client,
        ClientAction::UserShell(Box::new(UserShellAction::Start(shell))),
    )
    .await;

    let (mut held, mut dropped, mut whole) = (false, false, false);
    let finished = timeout(Duration::from_secs(30), async {
        loop {
            let ServerResult::UserShell(Some(record)) = ask(
                &mut client,
                ClientAction::UserShell(Box::new(UserShellAction::Inspect { scope, id })),
            )
            .await
            else {
                panic!("expected the shell's record");
            };
            if record.status != UserShellStatus::Running {
                break record;
            }
            let start = record.output_offset as usize;
            let end = start + record.output.len();
            assert!(record.output.len() <= TAIL_BYTES);
            assert_eq!(
                expected.get(start..end),
                Some(record.output.as_str()),
                "the output at offset {start} continues the decoded stream"
            );
            assert_eq!(record.truncated, start > 0);
            // The first read ends inside the euro sign, which stays out.
            held |= record.output == "A";
            dropped |= start > 0;
            whole |= end == paused;
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the shell finishes within thirty seconds");
    assert_eq!(
        finished.status,
        UserShellStatus::Completed { exit_code: 0 },
        "{finished:?}"
    );
    assert!(held, "a snapshot came while the euro sign was split");
    assert!(dropped, "a snapshot came after the output passed the tail");
    assert!(whole, "a snapshot came in the pause before the end");
    // A finished command's output is its final display, with no offset.
    assert_eq!(finished.output_offset, 0);
    assert!(finished.output.contains("end"), "{}", finished.output);
}
