//! `--session` and `--fork` end to end: a private daemon talks to an in-test
//! fake chat-completions endpoint on loopback, and print-mode turns show
//! which chat each value opened, what a fork copied and where the copy
//! runs. A value that names no chat, and a fork the journal refuses, stop
//! the process before any turn.

use quip_types::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const DEADLINE: Duration = Duration::from_secs(30);

/// A prompt the fake model answers only once the test releases it.
const HELD: &str = "Hold on.";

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
        // A short root keeps the socket path within macOS's limit.
        let root = tempfile::Builder::new()
            .prefix("quip-sflags-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["work", "other", "home"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    /// The CLI, working in the directory `cwd` names.
    fn command(&self, cwd: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_clear()
            .arg("--state-dir")
            .arg(self.root.path().join("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.path(cwd))
            .env("HOME", self.path("home"))
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::null());
        command
    }

    fn daemon(&self, endpoint: &str) -> Daemon {
        let mut daemon = Daemon(
            self.command("work")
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

    /// Runs one print-mode turn in `cwd` with `arguments` before the prompt,
    /// as JSONL records, and returns the chat it ran in.
    fn print(&self, cwd: &str, arguments: &[&str]) -> SessionId {
        let output = self
            .command(cwd)
            .arg("--json")
            .args(arguments)
            .arg("Say done.")
            .output()
            .unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|record| record["type"] == "session_start")
            .map(|start| serde_json::from_value(start["session_id"].clone()).unwrap())
            .expect("a session_start record")
    }

    /// Runs a command that prints JSON.
    fn json<T: serde::de::DeserializeOwned>(&self, arguments: &[&str]) -> T {
        let output = self.command("work").args(arguments).output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn show(&self, id: SessionId) -> Session {
        match self.json(&["session", "show", &id.to_string()]) {
            ServerResult::Session(session) => session,
            other => panic!("expected a chat, got {other:?}"),
        }
    }

    fn saved_tools(&self, id: SessionId) -> ToolFlags {
        self.json::<ChatToolsState>(&["session", "tools", &id.to_string()])
            .record
            .flags
    }

    /// Writes the chat as a Quip JSONL export to `name` in the work
    /// directory.
    fn export(&self, id: SessionId, name: &str) -> PathBuf {
        let path = self.path("work").join(name);
        let output = self
            .command("work")
            .args(["session", "export", &id.to_string()])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        path
    }
}

fn accept(listener: &TcpListener) -> Option<TcpStream> {
    let deadline = Instant::now() + DEADLINE;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(DEADLINE)).unwrap();
                return Some(stream);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    return None;
                }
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

/// The fake model: the requests it was sent, and the switch that lets it
/// answer a held prompt.
struct Model {
    requests: mpsc::Receiver<Value>,
    release: mpsc::Sender<()>,
}

impl Model {
    fn next(&self) -> Value {
        self.requests.recv_timeout(DEADLINE).unwrap()
    }

    /// Whether no request came, also not after a short wait.
    fn idle(&self) -> bool {
        self.requests
            .recv_timeout(Duration::from_millis(200))
            .is_err()
    }
}

/// Answers every model request with `done`, after the test releases it when
/// the request ends with [`HELD`].
fn start(fixture: &Fixture) -> (Daemon, Model) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    listener.set_nonblocking(true).unwrap();
    let (sent, requests) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    thread::spawn(move || {
        while let Some(mut stream) = accept(&listener) {
            let request = read_request(&stream);
            let held = texts(&request).last().is_some_and(|text| text == HELD);
            if sent.send(request).is_err() {
                return;
            }
            if held && released.recv_timeout(DEADLINE).is_err() {
                return;
            }
            let chunk = json!({"choices": [{"index": 0, "delta": {"content": "done"}, "finish_reason": "stop"}]});
            let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (fixture.daemon(&endpoint), Model { requests, release })
}

/// The text of each user and assistant message a model request carries, in
/// order.
fn texts(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["role"] == "user" || message["role"] == "assistant")
        .map(|message| match &message["content"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect(),
            _ => String::new(),
        })
        .filter(|text| !text.is_empty())
        .collect()
}

/// The names of the tools a model request offered.
fn offered(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

/// The longest start two IDs share.
fn shared_start(a: SessionId, b: SessionId) -> String {
    a.to_string()
        .chars()
        .zip(b.to_string().chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a)
        .collect()
}

/// The start of an ID that no other chat of a test shares: the time and
/// the first random digits of a version 7 ID.
fn start_of(id: SessionId) -> String {
    id.to_string()[..18].to_owned()
}

fn cwd_of(session: &Session) -> &Path {
    Path::new(&session.cwd)
}

/// A start of an ID names the chat in this directory before a more recent
/// one elsewhere, in any case, and a turn then runs in it.
#[test]
fn the_start_of_an_id_opens_the_chat_here_first() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let here = fixture.print("work", &["--print"]);
    model.next();
    let elsewhere = fixture.print("other", &["--print"]);
    model.next();
    let shared = shared_start(here, elsewhere);
    assert!(shared.len() >= 4, "{here} and {elsewhere}");
    let shared = &shared[..shared.len().min(8)];

    assert_eq!(fixture.print("work", &["--session", shared]), here);
    assert_eq!(texts(&model.next()), ["Say done.", "done", "Say done."]);
    assert_eq!(
        fixture.print("other", &["--session", &shared.to_uppercase()]),
        elsewhere
    );
    model.next();
    // The whole ID opens the chat from anywhere.
    assert_eq!(
        fixture.print("work", &["--session", &elsewhere.to_string()]),
        elsewhere
    );
    model.next();
}

/// A value that names no chat stops with the reference CLI's words, before
/// a prompt is needed or a model asked.
#[test]
fn a_value_that_names_no_chat_stops_before_any_turn() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    for (flag, value) in [
        ("--session", "nomatch"),
        ("--fork", "0000ffff"),
        ("--session", "0000ffff-0000-7000-8000-000000000000"),
    ] {
        let output = fixture
            .command("work")
            .args(["--print", flag, value])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("No session found matching '{value}'\n")
        );
    }
    assert!(model.idle());
}

/// A whole ID in another form, here without hyphens and in capitals, opens
/// the chat it names. The journal never names an ephemeral chat, and one
/// that is not answering cannot be attached from another process, so its ID
/// names no chat.
#[test]
fn a_whole_id_in_another_form_opens_its_chat_but_never_an_idle_ephemeral_one() {
    use base64::Engine as _;
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let persistent = fixture.print("work", &["--print"]);
    model.next();
    let simple = persistent.0.simple().to_string().to_uppercase();
    assert_eq!(fixture.print("other", &["--session", &simple]), persistent);
    assert_eq!(texts(&model.next()).len(), 3);

    // A connection that keeps an idle ephemeral chat open.
    let mut owner = UnixStream::connect(fixture.root.path().join("state/daemon.sock")).unwrap();
    let id = SessionId::new();
    let request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::OpenEphemeral {
            request: Box::new(CommandRequest::new(quip_types::Command::CreateSession {
                id,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: fixture.path("work").to_str().unwrap().into(),
                name: String::new(),
                environment: None,
                tools: None,
            })),
            environment: InlineEnvironment(
                base64::engine::general_purpose::STANDARD
                    .encode(b"SHELL=/bin/sh\0PATH=/usr/bin:/bin\0"),
            ),
        },
    };
    let mut line = serde_json::to_vec(&request).unwrap();
    line.push(b'\n');
    owner.write_all(&line).unwrap();
    let mut reply = String::new();
    BufReader::new(&owner).read_line(&mut reply).unwrap();
    let reply: ServerResponse = serde_json::from_str(&reply).unwrap();
    assert!(reply.result.is_ok(), "{reply:?}");
    for (flag, value) in [("--session", id.to_string()), ("--fork", id.to_string())] {
        let output = fixture
            .command("work")
            .args(["--print", flag, &value, "Say done."])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("No session found matching '{value}'\n")
        );
    }
    assert!(model.idle());
    drop(owner);
}

/// `--session FILE` imports a Quip export into a new chat, and the same
/// file opens that chat again.
#[test]
fn a_session_file_is_imported_once_then_opened_again() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let original = fixture.print("work", &["--print", "--name", "plans"]);
    model.next();
    fixture.export(original, "plans.jsonl");

    let imported = fixture.print("work", &["--session", "plans.jsonl"]);
    assert_ne!(imported, original);
    assert_eq!(texts(&model.next()), ["Say done.", "done", "Say done."]);
    assert_eq!(fixture.show(imported).name, "plans");
    assert_eq!(
        fixture.print("work", &["--session", "./plans.jsonl"]),
        imported
    );
    assert_eq!(texts(&model.next()).len(), 5);
}

/// Once the chat a file was imported into is deleted, `--session FILE`
/// stops before any turn and says how to restore it, since importing the
/// file again finds that chat; `--fork FILE` still copies it.
#[test]
fn a_session_file_whose_chat_was_deleted_says_how_to_restore_it() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let original = fixture.print("work", &["--print"]);
    model.next();
    fixture.export(original, "root.jsonl");
    let imported = fixture.print("work", &["--session", "root.jsonl"]);
    model.next();
    let archived = fixture
        .command("work")
        .args(["session", "archive", &imported.to_string()])
        .output()
        .unwrap();
    assert!(archived.status.success(), "{archived:?}");

    let output = fixture
        .command("work")
        .args(["--print", "--session", "root.jsonl", "Say done."])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!(
            "Error: The chat this file was imported into was deleted. Restore it with quip session unarchive {imported}.\n"
        )
    );
    assert!(model.idle());

    let copy = fixture.print("work", &["--fork", "root.jsonl"]);
    assert_eq!(
        texts(&model.next()),
        ["Say done.", "done", "Say done.", "done", "Say done."]
    );
    assert!(![original, imported].contains(&copy), "{copy}");
    assert!(fixture.show(imported).archived);
}

/// `--fork` copies a chat from another directory into this one: the copy
/// keeps the name, the tool selection and the history, and runs here bound
/// to this process's environment, while the source stays as it was.
/// `--name` names the copy.
#[test]
fn a_fork_copies_a_chat_into_the_current_directory() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let source = fixture.print("other", &["-nt", "--name", "plans"]);
    assert_eq!(offered(&model.next()), Vec::<String>::new());

    let copy = fixture.print("work", &["--fork", &start_of(source)]);
    assert_ne!(copy, source);
    let request = model.next();
    assert_eq!(texts(&request), ["Say done.", "done", "Say done."]);
    assert_eq!(offered(&request), Vec::<String>::new());
    let forked = fixture.show(copy);
    assert_eq!(cwd_of(&forked), fixture.path("work"));
    assert_eq!(forked.name, "plans");
    assert!(forked.environment.is_some());
    assert_eq!(
        fixture.saved_tools(copy),
        ToolFlags {
            no_tools: Some(NoTools::All),
            ..ToolFlags::default()
        }
    );
    let kept = fixture.show(source);
    assert_eq!(cwd_of(&kept), fixture.path("other"));
    assert_eq!(kept.name, "plans");

    let named = fixture.print("work", &["--fork", &start_of(source), "--name", "copy"]);
    model.next();
    assert!(named != source && named != copy);
    assert_eq!(fixture.show(named).name, "copy");
    assert_eq!(fixture.show(source).name, "plans");
}

/// Each `--fork FILE` gives a new chat in the current directory with the
/// file's history: it copies the file's import, which `--session FILE`
/// opens, as the reference CLI forks and opens the file itself.
#[test]
fn each_fork_of_a_file_starts_from_the_files_history() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let original = fixture.print("other", &["--print"]);
    model.next();
    let file = fixture.export(original, "export.jsonl");
    let file = file.to_str().unwrap();

    let first = fixture.print("work", &["--fork", file]);
    assert_eq!(texts(&model.next()), ["Say done.", "done", "Say done."]);
    let second = fixture.print("work", &["--fork", file]);
    assert_eq!(texts(&model.next()), ["Say done.", "done", "Say done."]);
    let import = fixture.print("work", &["--session", file]);
    assert_eq!(texts(&model.next()), ["Say done.", "done", "Say done."]);
    let chats = [original, first, second, import];
    for (index, chat) in chats.iter().enumerate() {
        assert!(!chats[..index].contains(chat), "{chats:?}");
    }
    for chat in [first, second] {
        assert_eq!(cwd_of(&fixture.show(chat)), fixture.path("work"));
    }
    // A fork after the import was continued copies what it holds now.
    fixture.print("work", &["--fork", file]);
    assert_eq!(texts(&model.next()).len(), 5);
}

/// `--fork FILE` imports the file into the current directory, not the one
/// the file records, so `-c` there still continues the most recent chat it
/// had, and `-c` here continues the fork, which is newer than the import.
#[test]
fn a_fork_of_a_file_leaves_the_files_directory_as_it_was() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let old = fixture.print("other", &["--print", "--name", "a-old"]);
    model.next();
    let file = fixture.export(old, "a.jsonl");
    let latest = fixture.print("other", &["--print", "--name", "b-latest"]);
    model.next();

    let fork = fixture.print("work", &["--fork", "a.jsonl"]);
    model.next();
    assert_eq!(cwd_of(&fixture.show(fork)), fixture.path("work"));
    assert_eq!(fixture.print("other", &["-c"]), latest);
    model.next();
    assert_eq!(fixture.print("work", &["-c"]), fork);
    model.next();
    // The import the fork copied runs here too, and `--session` opens it.
    let import = fixture.print("work", &["--session", file.to_str().unwrap()]);
    model.next();
    assert!(![old, latest, fork].contains(&import), "{import}");
    assert_eq!(cwd_of(&fixture.show(import)), fixture.path("work"));
}

/// A chat with nothing to copy gives a new empty chat here with its name.
#[test]
fn an_empty_chat_forks_into_a_new_empty_chat() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let other = fixture.path("other");
    let created: ServerResult = fixture.json(&[
        "session",
        "new",
        "--name",
        "empty",
        "--cwd",
        other.to_str().unwrap(),
    ]);
    let ServerResult::Command(outcome) = created else {
        panic!("expected a receipt, got {created:?}");
    };
    let CommandResult::Session(empty) = outcome.result else {
        panic!("expected a chat, got {:?}", outcome.result);
    };

    let destination = SessionId::new();
    let copy = fixture.print(
        "work",
        &[
            "--fork",
            &start_of(empty.id),
            "--session-id",
            &destination.to_string(),
        ],
    );
    assert_eq!(copy, destination);
    assert_ne!(copy, empty.id);
    assert_eq!(texts(&model.next()), ["Say done."]);
    let shown = fixture.show(copy);
    assert_eq!(shown.name, "empty");
    assert_eq!(cwd_of(&shown), fixture.path("work"));
}

/// The journal's refusal of a fork prints as an error and exits 1 before
/// any turn: here, a source still answering.
#[test]
fn a_fork_of_a_chat_still_answering_is_refused_in_the_journals_words() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let source = fixture.print("work", &["--print"]);
    model.next();
    let answering = fixture
        .command("work")
        .args(["--print", "--session", &source.to_string(), HELD])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    model.next();

    let output = fixture
        .command("work")
        .args(["--print", "--fork", &start_of(source), "Say done."])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Error: wait for the current response to finish before changing the session tree\n"
    );
    assert!(model.idle());

    model.release.send(()).unwrap();
    let answered = answering.wait_with_output().unwrap();
    assert!(answered.status.success(), "{answered:?}");
}

/// A Claude Code session file is imported as `quip session import` imports
/// one, without asking: a fork runs it here with its history.
#[test]
fn a_claude_code_session_file_forks_with_its_history() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let other = fixture.path("other");
    let session = "5b0e8c1e-0000-4000-8000-000000000000";
    let messages = [
        json!({"role": "user", "content": "Rename the module."}),
        json!({"role": "assistant", "id": "msg_1", "model": "claude-test",
               "content": [{"type": "text", "text": "Renamed."}]}),
    ];
    let mut text = String::new();
    for (index, message) in messages.iter().enumerate() {
        let line = json!({
            "type": message["role"],
            "uuid": format!("00000000-0000-4000-8000-{:012}", index + 1),
            "parentUuid": (index > 0).then(|| format!("00000000-0000-4000-8000-{index:012}")),
            "sessionId": session,
            "cwd": other,
            "timestamp": format!("2026-12-01T10:0{index}:00.000Z"),
            "message": message,
        });
        text.push_str(&line.to_string());
        text.push('\n');
    }
    let file = other.join(format!("{session}.jsonl"));
    std::fs::write(&file, text).unwrap();

    let copy = fixture.print("work", &["--fork", file.to_str().unwrap()]);
    let request = model.next();
    let texts = texts(&request);
    assert!(
        texts.iter().any(|text| text.contains("Rename the module.")),
        "{texts:?}"
    );
    assert_eq!(texts.last().map(String::as_str), Some("Say done."));
    assert_eq!(cwd_of(&fixture.show(copy)), fixture.path("work"));
}

#[test]
fn an_exact_label_is_stable_only_in_its_directory_and_survives_a_restart() {
    let fixture = Fixture::new();
    let (daemon, model) = start(&fixture);
    let id = fixture.print(
        "work",
        &["--session-id", "dev_1.a-b", "-nt", "--name", "topic"],
    );
    assert_eq!(offered(&model.next()), Vec::<String>::new());
    assert_eq!(fixture.show(id).name, "topic");
    assert_eq!(id.0.get_version_num(), 8);
    drop(daemon);
    let (_daemon, model) = start(&fixture);
    assert_eq!(fixture.print("work", &["--session-id", "dev_1.a-b"]), id);
    let request = model.next();
    assert_eq!(texts(&request), ["Say done.", "done", "Say done."]);
    assert!(offered(&request).is_empty());
    assert_ne!(fixture.print("other", &["--session-id", "dev_1.a-b"]), id);
    assert_eq!(texts(&model.next()), ["Say done."]);
    assert_ne!(fixture.print("work", &["--session-id", "dev_1.A-b"]), id);
    assert_eq!(texts(&model.next()), ["Say done."]);
}

#[test]
fn an_exact_id_does_not_steal_a_chat_or_replace_a_fork_or_archived_target() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let id = SessionId::new();
    let value = id.to_string();
    assert_eq!(fixture.print("work", &["--session-id", &value]), id);
    model.next();
    let copy = SessionId::new();
    assert_eq!(
        fixture.print(
            "work",
            &["--session-id", &copy.to_string(), "--fork", &value]
        ),
        copy
    );
    assert_eq!(texts(&model.next()), ["Say done.", "done", "Say done."]);
    let refuse = |cwd: &str, extra: &[&str], expected: &str| {
        let output = fixture
            .command(cwd)
            .args(["--print", "--session-id", &value])
            .args(extra)
            .arg("Say done.")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{output:?}"
        );
        assert!(model.idle());
    };
    refuse("other", &[], "another directory");
    refuse("work", &["--fork", &copy.to_string()], "already in use");
    refuse("work", &["--ephemeral"], "already in use");
    let archived = fixture
        .command("work")
        .args(["session", "archive", &value])
        .output()
        .unwrap();
    assert!(archived.status.success());
    refuse("work", &[], "deleted");
    assert!(fixture.show(id).archived);
}

#[test]
fn a_private_id_is_available_again_after_the_chat_closes() {
    let fixture = Fixture::new();
    let (_daemon, model) = start(&fixture);
    let id = SessionId::new();
    let value = id.to_string();
    assert_eq!(
        fixture.print("work", &["--session-id", &value, "--ephemeral"]),
        id
    );
    model.next();
    assert!(
        !fixture
            .command("work")
            .args(["session", "show", &value])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fixture.print("work", &["--session-id", &value]), id);
    assert_eq!(texts(&model.next()), ["Say done."]);
}
