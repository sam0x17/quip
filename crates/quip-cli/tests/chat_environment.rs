//! Processes Quip starts for a chat see its id in `QUIP_SESSION_ID`: the
//! bash tool the model calls and the `!` commands the user runs. A private
//! daemon talks to an in-test fake chat-completions endpoint on loopback.

use quip_runtime::{Client, RuntimePaths};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const DEADLINE: Duration = Duration::from_secs(30);
const PRINT_ID: &str = "printf 'id=%s' \"$QUIP_SESSION_ID\"";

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
            .prefix("quip-cli-env-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["work", "home"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    fn paths(&self) -> RuntimePaths {
        RuntimePaths::new(
            self.root.path().join("state"),
            self.root.path().join("config"),
        )
        .unwrap()
    }

    /// The client runs inside another chat's shell, so it carries that
    /// chat's id; the chat it creates must get its own.
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .arg("--state-dir")
            .arg(self.root.path().join("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.path("work"))
            .env("HOME", self.path("home"))
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .env("QUIP_SESSION_ID", "captured-from-an-outer-chat")
            .stdin(Stdio::null());
        command
    }

    fn json(&self, arguments: &[&str]) -> Value {
        let output = self.command().args(arguments).output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn daemon(&self, endpoint: &str) -> Daemon {
        let mut daemon = Daemon(
            self.command()
                .args(["daemon", "run", "--endpoint", endpoint])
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
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }
}

fn accept(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + DEADLINE;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(DEADLINE)).unwrap();
                return stream;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "the daemon sent no request");
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    }
}

fn read_request(stream: &TcpStream) -> Value {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0, "headers ended");
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn respond(mut stream: TcpStream, events: &[Value]) {
    let mut body = String::new();
    for event in events {
        body.push_str(&format!("data: {event}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).unwrap();
}

fn chunk(delta: Value, finish: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

/// Answers the turn's two model requests: a bash call, then a reply.
/// Returns both request bodies.
fn fake_model(listener: TcpListener) -> thread::JoinHandle<Vec<Value>> {
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let stream = accept(&listener);
        let first = read_request(&stream);
        let call = json!({"tool_calls": [{"index": 0, "id": "call_env", "type": "function",
            "function": {"name": "bash", "arguments": json!({"command": PRINT_ID}).to_string()}}]});
        respond(stream, &[chunk(call, json!("tool_calls"))]);
        let stream = accept(&listener);
        let second = read_request(&stream);
        respond(
            stream,
            &[chunk(json!({"content": "Printed it."}), json!("stop"))],
        );
        vec![first, second]
    })
}

async fn user_shell(
    paths: &RuntimePaths,
    session: SessionId,
    branch: BranchId,
    command: &str,
) -> String {
    let mut client = Client::connect(paths).await.unwrap();
    let request = UserShellRequest {
        id: CommandId::new(),
        session_id: session,
        branch_id: branch,
        command: command.into(),
        exclude_from_context: true,
    };
    let scope = request.scope();
    let id = request.id;
    let deadline = Instant::now() + DEADLINE;
    // The chat may still be settling its turn; a busy chat refuses `!`.
    loop {
        let started = client
            .request(ClientAction::UserShell(Box::new(UserShellAction::Start(
                request.clone(),
            ))))
            .await;
        match started {
            Ok(_) => break,
            Err(quip_runtime::RuntimeError::Remote(ProtocolError {
                code: ErrorCode::Busy,
                ..
            })) => {
                assert!(Instant::now() < deadline, "the chat stayed busy");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => panic!("user shell command refused: {error:?}"),
        }
    }
    loop {
        let ServerResult::UserShell(Some(record)) = client
            .request(ClientAction::UserShell(Box::new(
                UserShellAction::Inspect { scope, id },
            )))
            .await
            .unwrap()
        else {
            panic!("the user shell command has no record");
        };
        match record.status {
            UserShellStatus::Running => {
                assert!(Instant::now() < deadline, "the command did not finish");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            UserShellStatus::Completed { exit_code: 0 } => return record.output,
            other => panic!("the command ended with {other:?}: {}", record.output),
        }
    }
}

fn tool_output(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| match &message["content"] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .collect()
}

/// The chat and branch ids from `quip session new`'s receipt.
fn session_ids(created: &Value) -> (SessionId, BranchId) {
    let session = &created["data"]["result"]["data"];
    (
        serde_json::from_value(session["id"].clone()).unwrap(),
        serde_json::from_value(session["active_branch"].clone()).unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bash_tool_and_user_shell_commands_see_the_chat_id() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let model = fake_model(listener);
    let _daemon = fixture.daemon(&endpoint);
    let work = fixture.path("work");
    let created = fixture.json(&["session", "new", "--cwd", work.to_str().unwrap()]);
    let (session, branch) = session_ids(&created);
    let expected = format!("id={session}");

    let prompt = fixture
        .command()
        .args([
            "session",
            "prompt",
            &session.to_string(),
            "Print the chat id.",
        ])
        .output()
        .unwrap();
    assert!(prompt.status.success(), "{prompt:?}");
    let requests = tokio::task::spawn_blocking(move || model.join().unwrap())
        .await
        .unwrap();
    let output = tool_output(&requests[1]);
    assert!(output.contains(&expected), "bash tool output: {output}");
    assert!(!output.contains("captured-from-an-outer-chat"));

    let shell = user_shell(&fixture.paths(), session, branch, PRINT_ID).await;
    assert_eq!(shell, expected);
}

/// T37: the user's own `!` commands run whatever the agent permissions
/// allow, as Pi runs them: the user is the one acting. `quip settings
/// permissions` turns the agent's shell off while the daemon runs.
#[tokio::test(flavor = "multi_thread")]
async fn user_shell_commands_run_while_the_agent_has_no_shell() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let _daemon = fixture.daemon(&endpoint);
    let work = fixture.path("work");
    let created = fixture.json(&["session", "new", "--cwd", work.to_str().unwrap()]);
    let (session, branch) = session_ids(&created);
    let permissions = |arguments: &[&str]| {
        let output = fixture
            .command()
            .args(["settings", "permissions"])
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(
        permissions(&["no-shell"])
            .starts_with("Agent permissions: no-shell. They apply at the next tool call."),
    );
    let status = user_shell(
        &fixture.paths(),
        session,
        branch,
        "git init -q && git status --short --branch",
    )
    .await;
    assert!(status.starts_with("## No commits yet on "), "{status}");

    assert!(permissions(&["read-only"]).starts_with("Agent permissions: read-only."));
    assert_eq!(permissions(&[]), "Agent permissions: read-only\n");
    let shell = user_shell(&fixture.paths(), session, branch, "printf ran").await;
    assert_eq!(shell, "ran");
}
