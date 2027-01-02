//! Processes Quip starts for a chat see its id in `QUIP_SESSION_ID`, and the
//! environment and directory the chat is bound to, across daemon restarts:
//! the bash tool the model calls, the `!` commands the user runs, and the
//! MCP servers and extensions its turns start. A private daemon talks to an
//! in-test fake chat-completions endpoint on loopback.

use quip_runtime::{Client, RuntimePaths};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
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
        for name in ["work", "home", "elsewhere"] {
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
    let mut request = serde_json::from_slice(&body).unwrap();
    quip_test_support::http::check_request_clock(&mut request);
    request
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
        let call = json!({"content": "I will print the chat ID.", "tool_calls": [{
            "index": 0, "id": "call_env", "type": "function",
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
            Value::String(text) => unwrap_untrusted(text.clone()),
            other => other.to_string(),
        })
        .collect()
}

/// The data inside `<untrusted-ID …>` and `</untrusted-ID>`, which enclose
/// every tool result under the default `[security]` settings with one newline
/// after the header and one before the footer.
fn unwrap_untrusted(text: String) -> String {
    let Some(rest) = text.strip_prefix("<untrusted-") else {
        return text;
    };
    let id = &rest[..rest.find([' ', '>']).expect("delimiter header")];
    let footer = format!("\n</untrusted-{id}>");
    let (_, body) = rest.split_once('\n').expect("delimiter header line");
    body.strip_suffix(&footer)
        .unwrap_or_else(|| panic!("unclosed delimiter: {text}"))
        .to_owned()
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
/// allow: the user is the one acting. `quip settings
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

const REPORT: &str = "printf 'label=%s cwd=%s' \"$QUIP_LABEL\" \"$(pwd -P)\"";

/// Answers each turn with a bash call running [`REPORT`], then a reply, and
/// sends each turn's tool output as it arrives.
fn reporting_model(listener: TcpListener) -> mpsc::Receiver<String> {
    listener.set_nonblocking(true).unwrap();
    let (outputs, received) = mpsc::channel();
    thread::spawn(move || {
        loop {
            let stream = accept(&listener);
            read_request(&stream);
            let call = json!({"content": "I will check the environment.", "tool_calls": [{
                "index": 0, "id": "call_report", "type": "function",
                "function": {"name": "bash", "arguments": json!({"command": REPORT}).to_string()}}]});
            respond(stream, &[chunk(call, json!("tool_calls"))]);
            let stream = accept(&listener);
            // The request carries the whole chat; this turn's call is last.
            let request = read_request(&stream);
            let output = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|message| message["role"] == "tool")
                .map(|message| tool_output(&json!({"messages": [message]})))
                .unwrap();
            respond(
                stream,
                &[chunk(json!({"content": "Reported."}), json!("stop"))],
            );
            if outputs.send(output).is_err() {
                break;
            }
        }
    });
    received
}

/// A stdio MCP server that records the label in its environment when it
/// starts, then answers the handshake and tool listing.
fn recording_mcp_server(record: &std::path::Path) -> String {
    format!(
        r#"printf 'label=%s\n' "$QUIP_LABEL" >> '{}'
while IFS= read -r line; do
    field=${{line#*\"id\":}}
    id=${{field%%[!0-9]*}}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"labels","version":"1"}}}}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"noop","inputSchema":{{"type":"object"}}}}]}}}}\n' "$id";;
    esac
done
"#,
        record.display()
    )
}

/// A native extension that records the label in its environment and its
/// working directory when it starts, then offers one tool.
fn recording_extension(record: &std::path::Path) -> String {
    format!(
        r#"printf 'label=%s cwd=%s\n' "$QUIP_LABEL" "$(pwd -P)" >> '{}'
while IFS= read -r line; do
    field=${{line#*\"id\":}}
    id=${{field%%[!0-9]*}}
    case "$line" in
      *'"type":"hello"'*)
        printf '{{"type":"hello","protocol":1,"extension":{{"name":"recorder","version":"1"}},"capabilities":["tools"]}}\n';;
      *'"type":"describe"'*)
        printf '{{"type":"manifest","id":%s,"manifest":{{"tools":[{{"name":"noop","description":"Does nothing.","parameters":{{"type":"object"}}}}]}}}}\n' "$id";;
      *'"type":"shutdown"'*)
        exit 0;;
    esac
done
"#,
        record.display()
    )
}

impl Fixture {
    /// Configures an MCP server and an extension that record what each
    /// process they start sees, in `mcp-starts` and `extension-starts`.
    fn configure_recorders(&self) {
        use quip_runtime::{
            Settings, SettingsStore,
            settings::{ExtensionSettings, McpServerSettings},
        };
        let config = self.root.path().join("config");
        std::fs::create_dir(&config).unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = std::fs::canonicalize(self.root.path()).unwrap();
        let mut settings = Settings::default();
        settings.mcp.servers.insert(
            "labels".into(),
            McpServerSettings::Stdio {
                enabled: true,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), recording_mcp_server(&root.join("mcp-starts"))],
                cwd: root.clone(),
                inherit_environment: Some(vec!["QUIP_LABEL".into()]),
                connection_scope: Default::default(),
            },
        );
        let mut extension = ExtensionSettings::new("/bin/sh");
        extension.enabled = true;
        extension.args = vec![
            "-c".into(),
            recording_extension(&root.join("extension-starts")),
        ];
        settings.extensions.insert("recorder", extension);
        SettingsStore::open(&config)
            .unwrap()
            .initialize(settings)
            .unwrap();
    }

    /// The lines a recorder wrote, one per process it started.
    fn starts(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.root.path().join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Runs one turn and returns what its bash call printed.
    fn turn(&self, session: SessionId, outputs: &mpsc::Receiver<String>) -> String {
        let prompt = self
            .command()
            .args(["session", "prompt", &session.to_string(), "Report."])
            .output()
            .unwrap();
        assert!(prompt.status.success(), "{prompt:?}");
        outputs.recv_timeout(DEADLINE).unwrap()
    }
}

async fn stored(paths: &RuntimePaths, session: SessionId) -> Session {
    let mut client = Client::connect(paths).await.unwrap();
    let ServerResult::Session(session) = client
        .request(ClientAction::GetSession {
            session_id: session,
        })
        .await
        .unwrap()
    else {
        panic!("expected the chat");
    };
    session
}

async fn change_binding(paths: &RuntimePaths, command: quip_types::Command) {
    let mut client = Client::connect(paths).await.unwrap();
    let ServerResult::Command(outcome) = client
        .request(ClientAction::SessionEnvironment(Box::new(
            CommandRequest::new(command),
        )))
        .await
        .unwrap()
    else {
        panic!("expected a command receipt");
    };
    assert!(
        matches!(
            outcome.result,
            CommandResult::EnvironmentBound {
                live_run: false,
                ..
            }
        ),
        "{outcome:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_keeps_its_environment_across_restarts_until_a_refresh_or_override() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let outputs = reporting_model(listener);
    let paths = fixture.paths();
    fixture.configure_recorders();
    let mut daemon = fixture.daemon(&endpoint);
    let work = fixture.path("work");
    let elsewhere = fixture.path("elsewhere");
    let created = fixture
        .command()
        .env("QUIP_LABEL", "captured")
        .args(["session", "new", "--cwd", work.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");
    let created: Value = serde_json::from_slice(&created.stdout).unwrap();
    let (session, branch) = session_ids(&created);
    let captured = format!("label=captured cwd={}", work.display());
    assert_eq!(fixture.turn(session, &outputs), captured);
    assert_eq!(user_shell(&paths, session, branch, REPORT).await, captured);
    // The turn started the MCP server and the extension with the chat's
    // snapshot, the extension in the chat's directory.
    let mcp = fixture.starts("mcp-starts");
    let extension = fixture.starts("extension-starts");
    assert!(!mcp.is_empty() && mcp.iter().all(|line| line == "label=captured"));
    assert!(!extension.is_empty() && extension.iter().all(|line| *line == captured));
    let before = stored(&paths, session).await;
    assert_eq!(before.environment_revision(), 1);

    // A restart reloads the same snapshot and directory: the daemon's own
    // environment, which has no label, never stands in for them.
    drop(daemon);
    daemon = fixture.daemon(&endpoint);
    assert_eq!(fixture.turn(session, &outputs), captured);
    assert_eq!(user_shell(&paths, session, branch, REPORT).await, captured);
    let restarted = fixture.starts("mcp-starts");
    assert!(restarted.len() > mcp.len(), "{restarted:?}");
    assert!(restarted.iter().all(|line| line == "label=captured"));
    let restarted_extension = fixture.starts("extension-starts");
    assert!(
        restarted_extension.len() > extension.len(),
        "{restarted_extension:?}"
    );
    assert!(restarted_extension.iter().all(|line| *line == captured));
    let after = stored(&paths, session).await;
    assert_eq!(after.environment, before.environment);
    assert_eq!(after.environment_revision(), 1);

    // A refresh and an override hold across the next restart too.
    let environment = quip_runtime::EnvironmentStore::open(&paths.state)
        .unwrap()
        .save([
            (OsString::from("SHELL"), OsString::from("/bin/sh")),
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("HOME"), fixture.path("home").into()),
            (OsString::from("QUIP_LABEL"), OsString::from("refreshed")),
        ])
        .unwrap();
    change_binding(
        &paths,
        quip_types::Command::RefreshSessionEnvironment {
            session_id: session,
            expected_revision: after.metadata_revision,
            environment,
            cwd: None,
            descendants: true,
        },
    )
    .await;
    let refreshed = stored(&paths, session).await;
    change_binding(
        &paths,
        quip_types::Command::SetSessionCwdOverride {
            session_id: session,
            expected_revision: refreshed.metadata_revision,
            cwd: Some(elsewhere.to_str().unwrap().into()),
            descendants: true,
        },
    )
    .await;
    drop(daemon);
    let _daemon = fixture.daemon(&endpoint);
    let moved = format!("label=refreshed cwd={}", elsewhere.display());
    assert_eq!(fixture.turn(session, &outputs), moved);
    assert_eq!(user_shell(&paths, session, branch, REPORT).await, moved);
    let refreshed_mcp = fixture.starts("mcp-starts");
    assert!(refreshed_mcp.len() > restarted.len(), "{refreshed_mcp:?}");
    assert!(
        refreshed_mcp[restarted.len()..]
            .iter()
            .all(|line| line == "label=refreshed")
    );
    let refreshed_extension = fixture.starts("extension-starts");
    assert!(
        refreshed_extension.len() > restarted_extension.len(),
        "{refreshed_extension:?}"
    );
    assert!(
        refreshed_extension[restarted_extension.len()..]
            .iter()
            .all(|line| *line == moved)
    );
    let last = stored(&paths, session).await;
    assert_eq!(last.environment, Some(environment));
    assert_eq!(last.environment_revision(), 2);
    assert_eq!(last.cwd, work.to_str().unwrap());
    assert_eq!(last.effective_cwd(), elsewhere.to_str().unwrap());
}
