//! `quip deliver`: external mail from the CLI. Help is safe, arguments are
//! checked before the daemon is contacted, every outcome prints one JSON
//! line and exits with its documented status, and a resend returns the
//! original receipt, also after the daemon restarts.

use quip_store::Store;
use quip_types::*;
use serde_json::{Value, json};
use std::{
    io::Write,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command as Process, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const MODEL: &str = "fixture-qwen";
const MESSAGE: &str = "0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f";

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
            .prefix("quip-cli-deliver-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(root.path().join("work")).unwrap();
        std::fs::create_dir(root.path().join("home")).unwrap();
        Self { root }
    }

    fn work(&self) -> PathBuf {
        std::fs::canonicalize(self.root.path().join("work")).unwrap()
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state")
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config")
    }

    /// `quip` with this fixture's home and no state or config overrides.
    fn bare(&self) -> Process {
        let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
        command
            .current_dir(self.work())
            .env("HOME", self.root.path().join("home"))
            .env_remove("QUIP_HOME")
            .env_remove("QUIP_CONFIG_HOME")
            .env_remove("STRAPON_HOME")
            .env_remove("STRAPON_CONFIG_HOME")
            .env_remove("SHELL");
        command
    }

    fn command(&self) -> Process {
        let mut command = self.bare();
        command
            .arg("--state-dir")
            .arg(self.state())
            .arg("--config-dir")
            .arg(self.config());
        command
    }

    fn json(&self, arguments: &[&str]) -> Value {
        let output = self.command().args(arguments).output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn journal_daemon(&self) -> Daemon {
        self.daemon(&[])
    }

    /// A daemon with an engine whose endpoint refuses every connection: a
    /// turn starts and then fails.
    fn engine_daemon(&self) -> Daemon {
        self.daemon(&[
            "--endpoint",
            "http://127.0.0.1:1/v1/chat/completions",
            "--model",
            MODEL,
        ])
    }

    fn daemon(&self, options: &[&str]) -> Daemon {
        let daemon = Daemon(
            self.command()
                .args(["daemon", "run"])
                .args(options)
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

    /// A chat, created through a daemon that is stopped again.
    fn chat(&self, name: &str) -> SessionId {
        let daemon = self.journal_daemon();
        let created = self.json(&["session", "new", "--name", name]);
        drop(daemon);
        serde_json::from_value(created["data"]["result"]["data"]["id"].clone()).unwrap()
    }

    fn store(&self) -> Store {
        Store::open(self.state().join("journal.sqlite3")).unwrap()
    }
}

/// `quip deliver` with `arguments`, its body on stdin.
fn deliver(mut command: Process, arguments: &[&str], body: &[u8]) -> Output {
    let mut child = command
        .arg("deliver")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A refusal may come before the body is read; the write can then fail.
    let _ = child.stdin.take().unwrap().write_all(body);
    child.wait_with_output().unwrap()
}

/// The one JSON line on stdout, and the exit status.
fn answer(output: &Output) -> (Value, i32) {
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{output:?}");
    (
        serde_json::from_str(&stdout).unwrap(),
        output.status.code().unwrap(),
    )
}

fn error_code(output: &Output) -> (String, i32) {
    let (value, status) = answer(output);
    assert_eq!(value["ok"], false, "{value}");
    assert!(value["error"]["message"].is_string(), "{value}");
    (value["error"]["code"].as_str().unwrap().to_owned(), status)
}

fn arguments<'a>(session: &'a str, from: &'a str, message: &'a str) -> Vec<&'a str> {
    vec![
        "--session",
        session,
        "--from",
        from,
        "--message-id",
        message,
    ]
}

fn entries(path: &Path) -> Vec<String> {
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// `--help` exits 0, explains the contract and touches nothing: no daemon,
/// no state or config directory, nothing in the home directory.
#[test]
fn help_is_safe_and_names_the_contract() {
    let fixture = Fixture::new();
    for command in [fixture.bare(), fixture.command()] {
        let output = deliver(command, &["--help"], b"");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        for expected in [
            "Usage: quip deliver",
            "--session <UUID>",
            "--from <LABEL>",
            "--message-id <UUID>",
            "--expects-reply",
            "[--scheduled-wake]",
            "trusted local adapters",
            "read from stdin",
            "QUIP_HOME",
            "\"duplicate\": true",
            "Exit status:",
            "8  daemon_unreachable",
        ] {
            assert!(help.contains(expected), "{expected:?} in:\n{help}");
        }
        assert!(!help.contains("--attach"), "{help}");
        assert!(!help.contains("--tui-mode"), "{help}");
        assert!(help.contains("\"retryable\""), "{help}");
    }
    let mut short = fixture.bare();
    let output = short.args(["deliver", "-h"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!fixture.state().exists());
    assert!(!fixture.config().exists());
    assert_eq!(
        entries(&fixture.root.path().join("home")),
        Vec::<String>::new()
    );
}

/// A host probes for the command by its help, which names `quip deliver`
/// and `--message-id` whatever the executable is called.
#[test]
fn the_help_probe_does_not_depend_on_the_executable_name() {
    let fixture = Fixture::new();
    let bin = fixture.root.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let renamed = bin.join("quip-nightly");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_quip"), &renamed).unwrap();
    let output = Process::new(&renamed)
        .current_dir(fixture.work())
        .env("HOME", fixture.root.path().join("home"))
        .env_remove("QUIP_HOME")
        .env_remove("QUIP_CONFIG_HOME")
        .args(["deliver", "--help"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(
        help.contains("Usage: quip deliver --session <UUID>"),
        "{help}"
    );
    assert!(help.contains("--message-id <UUID>"), "{help}");
    assert!(!help.contains("quip-nightly"), "{help}");
}

/// Bad arguments and bodies exit 2 with a stable code before any daemon is
/// contacted: none runs here, which would exit 8.
#[test]
fn bad_arguments_and_bodies_exit_2_without_contacting_the_daemon() {
    let fixture = Fixture::new();
    let session = SessionId::new().to_string();
    let nil = "00000000-0000-0000-0000-000000000000";
    let long = "a".repeat(129);
    let cases: [(Vec<&str>, &[u8], &str); 13] = [
        (
            vec!["--from", "gent:alice", "--message-id", MESSAGE],
            b"Hi",
            "invalid_arguments",
        ),
        (
            arguments("chat", "gent:alice", MESSAGE),
            b"Hi",
            "invalid_arguments",
        ),
        (
            arguments(&session, "gent:alice", "1"),
            b"Hi",
            "invalid_arguments",
        ),
        (
            arguments(&session, "gent:alice", nil),
            b"Hi",
            "invalid_arguments",
        ),
        (
            arguments(&session, "gent:alice", "0193f1c27a4b7c3d9e8f0a1b2c3d4e5f"),
            b"Hi",
            "invalid_arguments",
        ),
        (arguments(&session, "", MESSAGE), b"Hi", "invalid_arguments"),
        (
            arguments(&session, " gent", MESSAGE),
            b"Hi",
            "invalid_arguments",
        ),
        (
            arguments(&session, "gent\"alice", MESSAGE),
            b"Hi",
            "invalid_arguments",
        ),
        (
            arguments(&session, &long, MESSAGE),
            b"Hi",
            "invalid_arguments",
        ),
        (
            arguments(&session, "gent:alice", MESSAGE),
            b"",
            "invalid_body",
        ),
        (
            arguments(&session, "gent:alice", MESSAGE),
            b" \n\t",
            "invalid_body",
        ),
        (
            arguments(&session, "gent:alice", MESSAGE),
            b"a\0b",
            "invalid_body",
        ),
        (
            arguments(&session, "gent:alice", MESSAGE),
            b"\xff\xfe",
            "invalid_body",
        ),
    ];
    for (arguments, body, code) in cases {
        let output = deliver(fixture.command(), &arguments, body);
        assert_eq!(
            error_code(&output),
            (code.to_owned(), 2),
            "{arguments:?}: {output:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).starts_with("quip: "),
            "{output:?}"
        );
    }
    let oversize = vec![b'a'; 64 * 1024 + 1];
    let output = deliver(
        fixture.command(),
        &arguments(&session, "gent:alice", MESSAGE),
        &oversize,
    );
    assert_eq!(
        error_code(&output),
        ("invalid_body".to_owned(), 2),
        "{output:?}"
    );
    // The largest body passes the checks and reaches for the daemon.
    let largest = vec![b'a'; 64 * 1024];
    let output = deliver(
        fixture.command(),
        &arguments(&session, "gent:alice", MESSAGE),
        &largest,
    );
    assert_eq!(error_code(&output), ("daemon_unreachable".to_owned(), 8));
    assert!(!fixture.state().join("journal.sqlite3").exists());
}

/// With no daemon, delivery exits 8 after the short wait for a socket.
#[test]
fn no_daemon_exits_8_after_a_bounded_wait() {
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.state()).unwrap();
    let session = SessionId::new().to_string();
    let started = Instant::now();
    let output = deliver(
        fixture.command(),
        &arguments(&session, "gent:alice", MESSAGE),
        b"Hello.",
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(error_code(&output), ("daemon_unreachable".to_owned(), 8));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("quip daemon is unavailable"),
        "{output:?}"
    );
}

/// A socket a killed daemon left behind was a daemon: delivery waits for
/// its successor past the short wait for a socket that never was, through
/// the moment the socket is gone, and delivers once the new one answers.
#[test]
fn a_restarting_daemon_is_waited_for_past_the_socket_wait() {
    let fixture = Fixture::new();
    let chat = fixture.chat("Restarting");
    let socket = fixture.state().join("daemon.sock");
    assert!(socket.exists(), "a killed daemon leaves its socket");
    let mut command = fixture.command();
    let mut child = command
        .arg("deliver")
        .args(arguments(&chat.to_string(), "gent:alice", MESSAGE))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"Deployed.").unwrap();
    let started = Instant::now();
    thread::sleep(Duration::from_millis(3500));
    std::fs::remove_file(&socket).unwrap();
    thread::sleep(Duration::from_millis(600));
    let _daemon = fixture.journal_daemon();
    let output = child.wait_with_output().unwrap();
    let (receipt, status) = answer(&output);
    assert_eq!(status, 0, "{output:?}");
    assert_eq!(receipt["disposition"], "held", "{receipt}");
    assert!(started.elapsed() < Duration::from_secs(15));
}

/// A daemon that accepts the connection and never answers ends the wait:
/// delivery exits 8 with a code a host may retry, after the answer wait.
#[test]
fn a_daemon_that_never_answers_exits_8() {
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.state()).unwrap();
    let listener =
        std::os::unix::net::UnixListener::bind(fixture.state().join("daemon.sock")).unwrap();
    thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => held.push(stream),
                Err(_) => return,
            }
        }
    });
    let session = SessionId::new().to_string();
    let started = Instant::now();
    let output = deliver(
        fixture.command(),
        &arguments(&session, "gent:alice", MESSAGE),
        b"Hello.",
    );
    let waited = started.elapsed();
    let (value, status) = answer(&output);
    assert_eq!(status, 8, "{output:?}");
    assert_eq!(value["error"]["code"], "daemon_unreachable", "{value}");
    assert_eq!(value["error"]["retryable"], true, "{value}");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("did not answer within 20 seconds"),
        "{value}"
    );
    assert!(waited >= Duration::from_secs(19), "{waited:?}");
    assert!(waited < Duration::from_secs(30), "{waited:?}");
}

/// A user service that is stopped, as `quip stop` leaves it, starts no
/// daemon: delivery waits its few seconds and says to run `quip start`.
#[test]
fn a_stopped_service_is_named_in_the_refusal() {
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.state()).unwrap();
    let service = fixture.config().join("service");
    std::fs::create_dir_all(&service).unwrap();
    std::fs::write(
        service.join("owner.json"),
        json!({
            "application": "quip",
            "version": 1,
            "generation": 1,
            "current": {
                "executable": "/nonexistent/quip",
                "contents": "<plist/>",
                "digest": "d",
                "installed": true,
                "enabled": false,
                "inhibited": true,
            },
            "previous": null,
            "pending": null,
            "shutdown_ticket": null,
        })
        .to_string(),
    )
    .unwrap();
    let session = SessionId::new().to_string();
    let started = Instant::now();
    let output = deliver(
        fixture.command(),
        &arguments(&session, "gent:alice", MESSAGE),
        b"Hello.",
    );
    let waited = started.elapsed();
    assert_eq!(error_code(&output), ("daemon_unreachable".to_owned(), 8));
    let (value, _) = answer(&output);
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("quip start"),
        "{value}"
    );
    assert!(waited >= Duration::from_secs(4), "{waited:?}");
    assert!(waited < Duration::from_secs(15), "{waited:?}");
}

/// A daemon that keeps only the journal holds the mail until an engine
/// runs. An identical resend returns the original receipt, before and after
/// a restart, other content under the same message ID conflicts, and the
/// journal holds one message.
#[test]
fn held_mail_is_delivered_once_and_resends_return_the_receipt() {
    let fixture = Fixture::new();
    let chat = fixture.chat("Gent host");
    let session = chat.to_string();
    let daemon = fixture.journal_daemon();
    let send = |body: &[u8], extra: &[&str]| {
        let mut arguments = arguments(&session, "gent:alice", MESSAGE);
        arguments.extend(extra);
        deliver(fixture.command(), &arguments, body)
    };

    let output = send(
        b"Can you review PR 12?",
        &["--expects-reply", "--scheduled-wake"],
    );
    let (receipt, status) = answer(&output);
    assert_eq!(status, 0, "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let mail_id = receipt["mail_id"].as_str().unwrap().to_owned();
    let accepted_at = receipt["accepted_at"].as_u64().unwrap();
    assert_eq!(
        receipt,
        json!({
            "ok": true,
            "duplicate": false,
            "session_id": session,
            "message_id": MESSAGE,
            "mail_id": mail_id,
            "disposition": "held",
            "reason": {"kind": "engine_stopped"},
            "run_id": null,
            "deferred_until": null,
            "accepted_at": accepted_at,
            "state": {"kind": "held", "reason": {"kind": "engine_stopped"}},
            "text": receipt["text"],
        })
    );
    let text = receipt["text"].as_str().unwrap();
    assert!(text.starts_with("Delivered and held because "), "{receipt}");
    assert!(!text.contains("Gent host"), "receipts never name the chat");
    let original = receipt.clone();
    let duplicate = |receipt: &Value| {
        let mut expected = original.clone();
        expected["duplicate"] = json!(true);
        assert_eq!(receipt, &expected);
    };

    let (again, status) = answer(&send(b"Can you review PR 12?", &["--expects-reply"]));
    assert_eq!(status, 0);
    duplicate(&again);
    for (body, extra) in [
        (&b"Can you review PR 13?"[..], &["--expects-reply"][..]),
        (b"Can you review PR 12?", &[]),
    ] {
        assert_eq!(
            error_code(&send(body, extra)),
            ("conflict".to_owned(), 3),
            "{extra:?}"
        );
    }
    let other_label = deliver(
        fixture.command(),
        &[
            &arguments(&session, "gent:bob", MESSAGE)[..],
            &["--expects-reply"],
        ]
        .concat(),
        b"Can you review PR 12?",
    );
    assert_eq!(error_code(&other_label), ("conflict".to_owned(), 3));

    // The inbox shows it as external mail, held for the engine.
    let inbox = fixture.json(&["agents", &session, "inbox"]);
    let items = inbox.as_array().unwrap();
    assert_eq!(items.len(), 1, "{inbox}");
    assert_eq!(items[0]["item"]["mail"]["body"], "Can you review PR 12?");
    assert_eq!(items[0]["context"]["origin"], "external");
    assert_eq!(items[0]["context"]["scheduled_wake"], true);
    assert_eq!(
        items[0]["context"]["external"],
        json!({"label": "gent:alice", "message_id": MESSAGE, "expects_reply": true})
    );
    assert_eq!(
        items[0]["state"],
        json!({"kind": "held", "reason": {"kind": "engine_stopped"}})
    );

    // Killed and restarted, the daemon still knows the message.
    drop(daemon);
    let daemon = fixture.journal_daemon();
    let (after, status) = answer(&send(b"Can you review PR 12?", &["--expects-reply"]));
    assert_eq!(status, 0);
    duplicate(&after);
    drop(daemon);
    let store = fixture.store();
    let inbox = store.read_agent_inbox(chat, 0, 10).unwrap();
    assert_eq!(inbox.len(), 1, "{inbox:?}");
    assert!(inbox[0].context.as_ref().unwrap().scheduled_wake);
    assert_eq!(inbox[0].context.as_ref().unwrap().external_run, None);
}

/// Refusals change nothing and exit with their codes: an unknown chat 7,
/// an archived chat 3.
#[test]
fn unknown_and_archived_chats_are_refused() {
    let fixture = Fixture::new();
    let chat = fixture.chat("Archived later");
    let session = chat.to_string();
    let _daemon = fixture.journal_daemon();
    let unknown = SessionId::new().to_string();
    let output = deliver(
        fixture.command(),
        &arguments(&unknown, "gent:alice", MESSAGE),
        b"Hello.",
    );
    assert_eq!(error_code(&output), ("session_not_found".to_owned(), 7));

    fixture.json(&["session", "archive", &session, "--json"]);
    let output = deliver(
        fixture.command(),
        &arguments(&session, "gent:alice", MESSAGE),
        b"Hello.",
    );
    assert_eq!(
        error_code(&output),
        ("archived".to_owned(), 3),
        "{output:?}"
    );
}

/// QUIP_HOME and QUIP_CONFIG_HOME choose the daemon, as --state-dir and
/// --config-dir do.
#[test]
fn quip_home_chooses_the_daemon() {
    let fixture = Fixture::new();
    let chat = fixture.chat("Targeted");
    let _daemon = fixture.journal_daemon();
    let mut command = fixture.bare();
    command
        .env("QUIP_HOME", fixture.state())
        .env("QUIP_CONFIG_HOME", fixture.config());
    let output = deliver(
        command,
        &arguments(&chat.to_string(), "gent:alice", MESSAGE),
        b"Deployed.",
    );
    let (receipt, status) = answer(&output);
    assert_eq!(status, 0, "{output:?}");
    assert_eq!(receipt["disposition"], "held", "{receipt}");
    assert_eq!(
        entries(&fixture.root.path().join("home")),
        Vec::<String>::new()
    );
}

/// With an engine, mail to an idle chat starts its turn, and the receipt
/// names the run; a resend names the same run and starts no other.
#[test]
fn idle_chats_start_a_turn_and_name_the_run() {
    let fixture = Fixture::new();
    let chat = fixture.chat("Idle");
    let session = chat.to_string();
    let _daemon = fixture.engine_daemon();
    let send = || {
        deliver(
            fixture.command(),
            &arguments(&session, "gent:alice", MESSAGE),
            b"Deployed.",
        )
    };
    let output = send();
    let (receipt, status) = answer(&output);
    assert_eq!(status, 0, "{output:?}");
    assert_eq!(receipt["disposition"], "started_turn", "{receipt}");
    assert_eq!(receipt["reason"], Value::Null, "{receipt}");
    let run = receipt["run_id"]
        .as_str()
        .expect("the started run")
        .to_owned();
    let (again, status) = answer(&send());
    assert_eq!(status, 0);
    assert_eq!(again["duplicate"], true, "{again}");
    assert_eq!(again["run_id"], run.as_str(), "{again}");
    let runs = fixture.json(&["run", "list", "--session", &session]);
    assert_eq!(runs["data"].as_array().map(Vec::len), Some(1), "{runs}");
}

/// A model endpoint that holds every request until `answer` is set, then
/// answers each with a short final reply. It sends each request body down
/// the channel.
struct Model {
    endpoint: String,
    answer: std::sync::Arc<std::sync::atomic::AtomicBool>,
    bodies: std::sync::mpsc::Receiver<Value>,
}

impl Model {
    fn start() -> Self {
        use std::io::{BufRead, BufReader, Read};
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let answer = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, bodies) = std::sync::mpsc::channel();
        let answering = answer.clone();
        thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let Ok(body) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                if sender.send(body).is_err() {
                    return;
                }
                let mut stream = reader.into_inner();
                if !answering.load(Ordering::SeqCst) {
                    held.push(stream);
                    continue;
                }
                let events = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({"choices":[{"index":0,"delta":{"content":"Noted."},"finish_reason":"stop"}]})
                );
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
                    events.len()
                );
            }
        });
        Self {
            endpoint,
            answer,
            bodies,
        }
    }

    fn next(&self) -> Value {
        self.bodies
            .recv_timeout(Duration::from_secs(20))
            .expect("a model request")
    }
}

/// Whether the request carries `text` in any message, and in how many.
fn carrying(body: &Value, text: &str) -> usize {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message.to_string().contains(text))
        .count()
}

/// Mail to a chat whose turn is running survives a killed daemon: a resend
/// after the restart answers the original receipt, the mail waits while the
/// interrupted turn does, and resuming that turn reads it exactly once.
#[test]
fn busy_mail_survives_a_killed_daemon_and_is_read_once() {
    let fixture = Fixture::new();
    let chat = fixture.chat("Busy");
    let session = chat.to_string();
    let model = Model::start();
    let options = ["--endpoint", model.endpoint.as_str(), "--model", MODEL];
    let daemon = fixture.daemon(&options);
    let mut prompt = fixture
        .command()
        .args(["--session", &session, "-p", "Summarize the project."])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let first = model.next();
    assert_eq!(carrying(&first, "Deployed to staging."), 0);

    let send = || {
        deliver(
            fixture.command(),
            &arguments(&session, "gent:alice", MESSAGE),
            b"Deployed to staging.",
        )
    };
    let output = send();
    let (receipt, status) = answer(&output);
    assert_eq!(status, 0, "{output:?}");
    assert_eq!(receipt["disposition"], "queued", "{receipt}");
    let run = receipt["run_id"]
        .as_str()
        .expect("the running turn")
        .to_owned();

    // Killed, not stopped: the turn is cut off mid-request.
    drop(daemon);
    let _ = prompt.kill();
    let _ = prompt.wait();
    model
        .answer
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let _daemon = fixture.daemon(&options);
    let (resent, status) = answer(&send());
    assert_eq!(status, 0);
    let mut expected = receipt.clone();
    expected["duplicate"] = json!(true);
    assert_eq!(resent["run_id"], run, "a retry keeps the original turn");
    // The receipt is the original; its state is where the mail stands now.
    assert_eq!(receipt["state"]["kind"], "pending", "{receipt}");
    assert_eq!(resent["state"]["kind"], "held", "{resent}");
    expected["state"] = resent["state"].clone();
    assert_eq!(resent, expected);
    let unread = fixture.json(&["agents", &session, "inbox", "--unread"]);
    assert_eq!(unread.as_array().map(Vec::len), Some(1), "{unread}");
    assert_eq!(unread[0]["context"]["origin"], "external", "{unread}");
    assert_eq!(unread[0]["state"]["kind"], "held", "{unread}");

    fixture.json(&["run", "resume", &run]);
    let resumed = model.next();
    assert_eq!(carrying(&resumed, "Deployed to staging."), 1, "{resumed}");
    assert_eq!(
        carrying(&resumed, "from external sender \\\"gent:alice\\\""),
        1,
        "{resumed}"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let shown = fixture.json(&["run", "show", &run]);
        if shown["data"]["state"] == "completed" {
            break;
        }
        assert!(Instant::now() < deadline, "{shown}");
        thread::sleep(Duration::from_millis(50));
    }
    let unread = fixture.json(&["agents", &session, "inbox", "--unread"]);
    assert_eq!(unread, json!([]));
    assert!(
        model
            .bodies
            .recv_timeout(Duration::from_millis(500))
            .is_err(),
        "the mail starts no other turn"
    );
    let (again, status) = answer(&send());
    assert_eq!(status, 0);
    assert_eq!(again["duplicate"], true, "{again}");
    assert_eq!(again["mail_id"], receipt["mail_id"], "{again}");
}
