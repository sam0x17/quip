//! The chat tool flags end to end: a private daemon talks to an in-test fake
//! chat-completions endpoint on loopback, and each print-mode turn's model
//! request shows the tools the chat may use. A chat keeps the selection its
//! flags gave it, a later process replaces it or keeps it with a warning on
//! stderr, and `--no-mcp` starts no MCP server. The warnings of `--models`
//! also stay on stderr, off the JSONL records.

use quip_types::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const DEADLINE: Duration = Duration::from_secs(30);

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
            .prefix("quip-flags-")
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

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_clear()
            .arg("--state-dir")
            .arg(self.root.path().join("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.path("work"))
            .env("HOME", self.path("home"))
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::null());
        command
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

    /// Runs one print-mode turn with `arguments` before the prompt, as JSONL
    /// records, and returns the process output and the chat it ran in.
    fn print(&self, arguments: &[&str]) -> (Output, SessionId) {
        let output = self
            .command()
            .arg("--json")
            .args(arguments)
            .arg("Say done.")
            .output()
            .unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        let records: Vec<Value> = String::from_utf8(output.stdout.clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let start = records
            .iter()
            .find(|record| record["type"] == "session_start")
            .expect("a session_start record");
        let session = serde_json::from_value(start["session_id"].clone()).unwrap();
        (output, session)
    }

    /// The chat's saved tool selection, as `quip session tools` prints it.
    fn saved(&self, session: SessionId) -> ToolFlags {
        let output = self
            .command()
            .args(["session", "tools", &session.to_string()])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let state: ChatToolsState = serde_json::from_slice(&output.stdout).unwrap();
        state.record.flags
    }

    /// Configures an MCP server that records each start in `mcp-starts`.
    fn configure_mcp(&self) {
        use quip_runtime::{Settings, SettingsStore, settings::McpServerSettings};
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
                cwd: root,
                inherit_environment: None,
                connection_scope: Default::default(),
            },
        );
        SettingsStore::open(&config)
            .unwrap()
            .initialize(settings)
            .unwrap();
    }

    fn mcp_starts(&self) -> usize {
        std::fs::read_to_string(self.root.path().join("mcp-starts"))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

/// A stdio MCP server that records its start, then answers the handshake
/// and the tool listing with one tool.
fn recording_mcp_server(record: &std::path::Path) -> String {
    format!(
        r#"printf 'started\n' >> '{}'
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

/// Answers every model request with `done` and sends the names of the
/// tools each request offered, sorted.
fn fake_model(listener: TcpListener) -> mpsc::Receiver<Vec<String>> {
    listener.set_nonblocking(true).unwrap();
    let (offers, received) = mpsc::channel();
    thread::spawn(move || {
        loop {
            let mut stream = accept(&listener);
            let request = read_request(&stream);
            let chunk = json!({"choices": [{"index": 0, "delta": {"content": "done"}, "finish_reason": "stop"}]});
            let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            if offers.send(offered(&request)).is_err() {
                break;
            }
        }
    });
    received
}

fn offered(request: &Value) -> Vec<String> {
    let mut names: Vec<String> = request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    names
}

fn start(fixture: &Fixture) -> (Daemon, mpsc::Receiver<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let offers = fake_model(listener);
    (fixture.daemon(&endpoint), offers)
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

#[test]
fn a_new_chat_offers_only_the_tools_its_flags_select() {
    let fixture = Fixture::new();
    let (_daemon, offers) = start(&fixture);
    let next = || offers.recv_timeout(DEADLINE).unwrap();

    let (output, everything) = fixture.print(&["--print"]);
    assert!(stderr(&output).is_empty(), "{output:?}");
    let all = next();
    // A print-only chat has no terminal to review a model download.
    assert!(!all.iter().any(|name| name == "media_setup"));
    for tool in BUILTIN_TOOL_NAMES {
        assert!(all.iter().any(|name| name == tool), "{tool}: {all:?}");
    }
    assert_eq!(fixture.saved(everything), ToolFlags::default());

    let (output, read_only) = fixture.print(&["--print", "--tools", "read"]);
    assert!(stderr(&output).is_empty(), "{output:?}");
    let tools = next();
    assert!(tools.contains(&"read".to_owned()), "{tools:?}");
    assert!(
        tools
            .iter()
            .all(|tool| tool == "read" || tool == LOAD_SKILL_TOOL),
        "only read, and load_skill when skills are found: {tools:?}"
    );
    assert_eq!(
        fixture.saved(read_only),
        ToolFlags {
            tools: Some(vec!["read".into()]),
            ..ToolFlags::default()
        }
    );

    fixture.print(&["-nt"]);
    assert_eq!(next(), Vec::<String>::new());

    fixture.print(&["-xt", "bash,ls"]);
    let tools = next();
    assert!(tools.contains(&"read".to_owned()), "{tools:?}");
    // Excluding bash also hides its job reader. Every unrelated tool stays.
    assert!(all.iter().any(|name| name == "background_jobs"));
    let expected: Vec<_> = all
        .into_iter()
        .filter(|name| !matches!(name.as_str(), "bash" | "ls" | "background_jobs"))
        .collect();
    assert_eq!(tools, expected);
}

/// A `--models` pattern that matches none of the daemon's models warns on
/// stderr, and stdout keeps only the JSONL records.
#[test]
fn model_scope_warnings_stay_off_the_json_records() {
    let fixture = Fixture::new();
    let (_daemon, offers) = start(&fixture);
    let (output, _) = fixture.print(&["--models", "nomatch*"]);
    offers.recv_timeout(DEADLINE).unwrap();
    assert_eq!(
        stderr(&output),
        "Warning: No models match pattern \"nomatch*\"\n"
    );
}

/// A chat saved with `-nt` keeps its selection without tool flags, with a
/// warning; other tool flags replace it, with a warning naming both.
#[test]
fn a_saved_selection_is_kept_or_replaced_with_a_warning() {
    let fixture = Fixture::new();
    let (_daemon, offers) = start(&fixture);
    let next = || offers.recv_timeout(DEADLINE).unwrap();
    let (_, chat) = fixture.print(&["-nt"]);
    assert_eq!(next(), Vec::<String>::new());
    let id = chat.to_string();

    let (output, again) = fixture.print(&["--session", &id]);
    assert_eq!(again, chat);
    assert_eq!(
        stderr(&output),
        format!(
            "Warning: This chat keeps its saved tool selection: --no-tools. \
             Run quip session tools {id} --reset to clear it.\n"
        )
    );
    assert_eq!(next(), Vec::<String>::new());

    let (output, _) = fixture.print(&["--session", &id, "-xt", "bash"]);
    assert_eq!(
        stderr(&output),
        "Warning: Saved tool selection for this chat replaced: --no-tools \u{2192} --exclude-tools bash\n"
    );
    let tools = next();
    assert!(tools.contains(&"read".to_owned()) && !tools.contains(&"bash".to_owned()));
    assert_eq!(
        fixture.saved(chat),
        ToolFlags {
            exclude: vec!["bash".into()],
            ..ToolFlags::default()
        }
    );

    // `continue` reaches the same chat, which keeps its new selection.
    let (output, continued) = fixture.print(&["--continue"]);
    assert_eq!(continued, chat);
    assert!(stderr(&output).contains("keeps its saved tool selection: --exclude-tools bash."));
    assert!(!next().contains(&"bash".to_owned()));
}

#[test]
fn no_mcp_starts_no_mcp_server_and_offers_none_of_its_tools() {
    let fixture = Fixture::new();
    fixture.configure_mcp();
    let (_daemon, offers) = start(&fixture);
    let next = || offers.recv_timeout(DEADLINE).unwrap();

    fixture.print(&["--no-mcp"]);
    let tools = next();
    assert!(
        !tools.iter().any(|tool| tool.starts_with("mcp__")),
        "{tools:?}"
    );
    assert!(tools.contains(&"read".to_owned()), "{tools:?}");
    assert_eq!(fixture.mcp_starts(), 0);

    // Without the flag, the same daemon starts the server for a new chat.
    fixture.print(&[]);
    let tools = next();
    assert!(
        tools.contains(&"mcp__labels__noop".to_owned()),
        "the configured server's tool: {tools:?}"
    );
    assert_eq!(fixture.mcp_starts(), 1);
}

/// A saved selection this build cannot decode, as a later build or a hand
/// edit can leave, holds the turns of its chat and of each chat below it.
/// Opened without tool flags, a chat below it names the chat to clear in a
/// warning, and the turn is blocked with the executor's reason. Tool flags
/// cannot apply to it and exit 1 with the same text before a turn starts.
/// Flags that select every tool clear the chat's own, after which both
/// chats run again.
#[test]
fn an_unreadable_saved_selection_names_the_chat_to_clear() {
    check_unreadable_selection(
        r#"{"revision":1,"flags":{"no_tools":"all","future_field":true}}"#.into(),
        "serialization error: unknown field `future_field`, expected one of `tools`, \
         `no_tools`, `exclude`, `no_mcp` at line 1 column 54",
    );
}

#[test]
fn an_oversized_saved_selection_warns_on_launch_and_blocks_the_turn() {
    let record = r#"{"revision":1,"flags":{"no_tools":"all"}}"#.to_owned()
        + &" ".repeat(quip_store::MAX_RECORD_BYTES);
    check_unreadable_selection(
        record,
        "corrupt journal: stored record exceeds its size limit",
    );
}

fn check_unreadable_selection(record: String, problem: &str) {
    let fixture = Fixture::new();
    let (_daemon, offers) = start(&fixture);
    let next = || offers.recv_timeout(DEADLINE).unwrap();
    let (_, root) = fixture.print(&["-nt"]);
    assert_eq!(next(), Vec::<String>::new());
    let new_child = || {
        let output = fixture
            .command()
            .args(["session", "new", "--parent", &root.to_string()])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let ServerResult::Command(outcome) = serde_json::from_slice(&output.stdout).unwrap() else {
            panic!("expected a receipt: {output:?}");
        };
        let CommandResult::Session(child) = outcome.result else {
            panic!("expected a chat: {output:?}");
        };
        child
    };
    // The blocked turn stays with its chat, so the other child runs later.
    let (blocked, child) = (new_child(), new_child());
    rusqlite::Connection::open(fixture.root.path().join("state/journal.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE chat_tool_flags SET record = ?2 WHERE session_id = ?1",
            [root.to_string(), record],
        )
        .unwrap();
    let named = format!(
        "the tool selection of chat {root}, above this one, cannot be read: {problem}. \
         Clear it with quip session tools {root} --reset."
    );

    let output = fixture
        .command()
        .args(["--print", "--session", &blocked.id.to_string(), "Say done."])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let text = stderr(&output);
    let (warning, rest) = text.split_once('\n').unwrap();
    assert_eq!(warning, format!("Warning: T{}", &named[1..]));
    assert!(
        rest.contains("cannot read this chat's tool selection"),
        "the executor blocks the turn: {text}"
    );

    for flags in [&["-t", "read"][..], &["-xt", ""]] {
        let output = fixture
            .command()
            .args(["--print", "--session", &child.id.to_string()])
            .args(flags)
            .arg("Say done.")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{flags:?}: {output:?}");
        assert_eq!(
            stderr(&output),
            format!("quip: Internal: {named}\n"),
            "{flags:?}"
        );
    }

    let (output, cleared) = fixture.print(&["--session", &root.to_string(), "-xt", ""]);
    assert_eq!(cleared, root);
    assert_eq!(
        stderr(&output),
        "Warning: Saved tool selection for this chat replaced: \
         a selection this build cannot read \u{2192} no tool flags\n"
    );
    assert!(next().contains(&"read".to_owned()));
    assert_eq!(fixture.saved(root), ToolFlags::default());
    let (output, _) = fixture.print(&["--session", &child.id.to_string()]);
    assert!(stderr(&output).is_empty(), "{output:?}");
    assert!(next().contains(&"read".to_owned()));
}
