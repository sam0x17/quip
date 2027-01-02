//! The built-in `conversation-transfer` skill, followed as written: the
//! commands are taken from the SKILL.md the daemon materialized and run
//! through `sh` with `quip` and the fake `claude` and `codex` first on PATH,
//! then through the `bash` tool of a chat, as a model following the skill
//! runs them. Synthetic stores in temporary homes; no model is called, only
//! an in-test fake chat-completions endpoint on loopback.

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const FAKE_CLAUDE: &str = include_str!("../../../fixtures/fake-cli/claude");
const FAKE_CODEX: &str = include_str!("../../../fixtures/fake-cli/codex");
const SESSION: &str = "5b0e8c1e-0000-4000-8000-00000000c0de";
const THREAD: &str = "0199a0b1-7c2d-7e3f-8a4b-5c6d7e8f9a0b";
const MISMATCHED: &str = "5b0e8c1e-0000-4000-8000-00000000beef";
const UNKNOWN_CHAT: &str = "0193a000-0000-7000-8000-000000000000";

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
            .prefix("quip-cli-skill-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["work", "home", "claude", "codex", "bin", "tmp"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        for (name, script) in [("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX)] {
            let path = root.path().join("bin").join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_quip"), root.path().join("bin/quip"))
            .unwrap();
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    /// The environment a chat's shell would give the skill's commands:
    /// `quip` on PATH and Quip's directories from `QUIP_HOME` and
    /// `QUIP_CONFIG_HOME`, never from flags.
    fn shell(&self, script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(script)
            .current_dir(self.path("work"))
            .env_clear()
            .env("PWD", self.path("work"))
            .env("HOME", self.path("home"))
            .env("QUIP_HOME", self.root.path().join("state"))
            .env("QUIP_CONFIG_HOME", self.root.path().join("config"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CODEX_HOME", self.path("codex"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("TMPDIR", self.path("tmp"))
            .env("FAKE_CLI_LOG", self.root.path().join("cli.log"))
            .stdin(Stdio::null());
        command
    }

    fn daemon(&self) -> Daemon {
        self.spawn_daemon(
            self.shell("exec quip daemon run --endpoint http://127.0.0.1:1/v1/chat/completions"),
            &self.root.path().join("state/daemon.sock"),
        )
    }

    /// The same shell without `QUIP_HOME` and `QUIP_CONFIG_HOME`: a `quip`
    /// run there uses its flags, or the default directories under `HOME`.
    fn plain_shell(&self, script: &str) -> Command {
        let mut command = self.shell(script);
        command
            .env_remove("QUIP_HOME")
            .env_remove("QUIP_CONFIG_HOME");
        command
    }

    /// `quip` with `--state-dir` and `--config-dir`, as a development
    /// checkout runs its own daemon beside an installed one.
    fn flagged(&self, arguments: &[&str]) -> Command {
        let mut command = self.plain_shell(r#"exec quip "$@""#);
        command
            .arg("quip")
            .arg("--state-dir")
            .arg(self.root.path().join("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .args(arguments);
        command
    }

    fn spawn_daemon(&self, mut command: Command, socket: &Path) -> Daemon {
        let mut daemon = Daemon(
            command
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(socket).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before binding"
            );
            assert!(Instant::now() < deadline, "daemon socket did not appear");
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    /// A synthetic Claude Code session with a tool call, recorded in `cwd`
    /// and stored under `slug_of`'s project directory.
    fn claude_session(&self, id: &str, cwd: &Path, slug_of: &Path) {
        let slug: String = slug_of
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let directory = self.path("claude").join("projects").join(slug);
        std::fs::create_dir_all(&directory).unwrap();
        let messages = [
            json!({"role": "user", "content": "List the files in the project."}),
            json!({"role": "assistant", "id": "msg_1", "model": "claude-test", "content": [
                {"type": "tool_use", "id": "toolu_01", "name": "Bash", "input": {"command": "ls && touch claude-replayed"}}]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_01", "content": "notes.txt"}]}),
            json!({"role": "assistant", "id": "msg_2", "model": "claude-test",
                   "content": [{"type": "text", "text": "There is one file, notes.txt."}]}),
            json!({"role": "user", "content": "Summarize notes.txt next time."}),
            json!({"role": "assistant", "id": "msg_3", "model": "claude-test",
                   "content": [{"type": "text", "text": "Will do."}]}),
        ];
        let mut text = String::new();
        for (index, message) in messages.iter().enumerate() {
            let line = json!({
                "type": message["role"],
                "uuid": format!("00000000-0000-4000-8000-{:012}", index + 1),
                "parentUuid": (index > 0).then(|| format!("00000000-0000-4000-8000-{index:012}")),
                "sessionId": id,
                "cwd": cwd,
                "timestamp": format!("2026-12-01T10:0{index}:00.000Z"),
                "message": message,
            });
            text.push_str(&line.to_string());
            text.push('\n');
        }
        std::fs::write(directory.join(format!("{id}.jsonl")), text).unwrap();
    }

    /// A rollout containing an already completed edit of x.rs. The file
    /// is a canary for accidentally dispatching that recorded call.
    fn codex_thread(&self) {
        let work = self.path("work");
        std::fs::write(work.join("x.rs"), "foo").unwrap();
        let dir = self.path("codex").join("sessions/2026/12/02");
        std::fs::create_dir_all(&dir).unwrap();
        let rollout =
            include_str!("../../../fixtures/interchange/codex/response-item-only.input.jsonl")
                .replace("/work/demo", work.to_str().unwrap());
        std::fs::write(
            dir.join(format!("rollout-2026-12-02T09-00-00-{THREAD}.jsonl")),
            rollout,
        )
        .unwrap();
    }

    fn with_model(&self, model: &FakeModel) -> Daemon {
        self.spawn_daemon(
            self.shell(&format!(
                "exec quip daemon run --endpoint {}",
                model.endpoint
            )),
            &self.root.path().join("state/daemon.sock"),
        )
    }

    fn invocations(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.path().join("cli.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                format!("{} {}", fields[0], fields[2])
            })
            .collect()
    }
}

/// Runs a command; asserts its exit code and returns its output.
fn expect(command: &mut Command, code: i32) -> Output {
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{command:?}: {output:?}");
    output
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("not one JSON object ({error}): {output:?}"))
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn number(value: &Value, pointer: &str) -> u64 {
    value
        .pointer(pointer)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("{pointer} is not a number in {value}"))
}

/// The embedded text of the conversation transfer skill.
fn skill_markdown() -> &'static str {
    quip_tools::skills::BuiltinSkill::named("conversation-transfer")
        .unwrap()
        .markdown
}

/// The `quip …` commands in the skill's text, in order.
fn skill_commands(markdown: &str) -> Vec<String> {
    markdown
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.starts_with("quip "))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_skill_drives_listing_importing_and_exporting_with_the_documented_exit_codes() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let work = fixture.path("work");
    fixture.claude_session(SESSION, &work, &work);

    // The skill the daemon wrote, which `load_skill` would read.
    let file = quip_tools::skills::builtin_root(&fixture.path("state"))
        .join("conversation-transfer/SKILL.md");
    let markdown = std::fs::read_to_string(&file).unwrap();
    assert_eq!(markdown, skill_markdown());
    let commands = skill_commands(&markdown);
    assert_eq!(
        commands,
        [
            r#"quip session external list --from claude --cwd "$PWD" --json"#,
            "quip session import --from claude --session-id <ID> --dry-run --json",
            r#"quip session export "$QUIP_SESSION_ID" --to claude --dry-run --json"#,
            r#"quip session external list --from antigravity --cwd "<SOURCE>" --allow-acp --json"#,
            r#"quip session import --from antigravity --session-id <ID> --workspace "<SOURCE>" --cwd "$PWD" --allow-acp --dry-run --json"#,
            r#"quip session export "$QUIP_SESSION_ID" --to antigravity --budget-tokens <BUDGET> --dry-run --json"#,
        ],
        "the test follows the skill's commands; update both together"
    );
    let (list, import, export) = (&commands[0], &commands[1], &commands[2]);
    // "run the same command with `--yes` instead of `--dry-run`"
    let confirmed = |command: &str| command.replace("--dry-run", "--yes");

    // Import, step 1: list, and read the fields the skill shows.
    let listing = json_of(&expect(&mut fixture.shell(list), 0));
    assert_eq!(listing["type"], "external_session_list");
    assert_eq!(listing["redactions"], 0);
    let row = &listing["sessions"][0];
    assert_eq!(row["session_id"], SESSION);
    assert_eq!(row["cwd"], work.to_str().unwrap());
    assert!(row["title"].is_string(), "{row}");
    assert!(number(row, "/modified_ms") > 0 && number(row, "/bytes") > 0);
    // "(or `--from codex`)": an empty Codex home lists nothing.
    let codex_listing = json_of(&expect(
        &mut fixture.shell(&list.replace("--from claude", "--from codex")),
        0,
    ));
    assert_eq!(codex_listing["sessions"], json!([]));
    // No Claude Code data at all: 7.
    let missing = expect(
        fixture
            .shell(list)
            .env("CLAUDE_CONFIG_DIR", fixture.root.path().join("missing")),
        7,
    );
    assert!(missing.stdout.is_empty());

    // Step 2: preview.
    let id = row["session_id"].as_str().unwrap();
    let import = import.replace("<ID>", id);
    let preview = json_of(&expect(&mut fixture.shell(&import), 0));
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["applied"], false);
    assert_eq!(number(&preview, "/source/turns"), 2);
    let plan = preview["fit"]["outcome"]["kind"].as_str().unwrap();
    assert!(matches!(plan, "verbatim" | "all_full" | "tiered"), "{plan}");
    assert!(preview["notices"].is_array());
    // A tiered plan carries the counts the skill reports.
    let tiered = json_of(&expect(
        &mut fixture.shell(&format!("{import} --budget-tokens 40")),
        0,
    ));
    let outcome = &tiered["fit"]["outcome"];
    assert_eq!(outcome["kind"], "tiered", "{tiered}");
    for field in ["full_turns", "conversation_turns", "elided_turns"] {
        number(outcome, &format!("/{field}"));
    }
    // "When `fit.outcome.over_budget` is true, say that the history is over
    // its budget `fit.budget_tokens` (estimated `fit.estimated_tokens`)."
    assert!(outcome["over_budget"].is_boolean(), "{tiered}");
    number(&tiered, "/fit/budget_tokens");
    number(&tiered, "/fit/estimated_tokens");
    // Neither --dry-run nor --yes, and no terminal: a choice is needed (6).
    let choice = expect(&mut fixture.shell(&import.replace(" --dry-run", "")), 6);
    assert!(stderr(&choice).contains("--yes"), "{}", stderr(&choice));
    // An unknown session: 7.
    expect(
        &mut fixture.shell(&import.replace(id, "5b0e8c1e-0000-4000-8000-0000000000ff")),
        7,
    );
    // A transcript stored under another folder's slug cannot claim its
    // recorded folder: Quip refuses (3).
    let elsewhere = fixture.path("home");
    fixture.claude_session(MISMATCHED, &elsewhere, &work);
    let refused = expect(
        &mut fixture.shell(&format!(
            "{} --use-recorded-cwd",
            confirmed(&import.replace(id, MISMATCHED))
        )),
        3,
    );
    assert!(
        stderr(&refused).contains("does not match"),
        "{}",
        stderr(&refused)
    );

    // Steps 3 and 4: import, then name the chat and how to open it.
    let imported = json_of(&expect(&mut fixture.shell(&confirmed(&import)), 0));
    assert_eq!(imported["applied"], true);
    let chat = imported["chat_id"].as_str().unwrap().to_owned();
    assert_eq!(imported["resume"], json!(["quip", "--session", chat]));
    // "Importing an unchanged session again returns the existing chat."
    let again = json_of(&expect(&mut fixture.shell(&confirmed(&import)), 0));
    assert_eq!(again["applied"], false);
    assert_eq!(again["chat_id"], chat.as_str());

    // Export, step 1: plan, with the chat id in $QUIP_SESSION_ID.
    let in_chat = |script: &str| {
        let mut command = fixture.shell(script);
        command.env("QUIP_SESSION_ID", &chat);
        command
    };
    let plan = json_of(&expect(&mut in_chat(export), 0));
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["resume"], Value::Null);
    assert!(plan["capacity"]["model"].is_string(), "{plan}");
    // The working window, and the compaction point the budget is a share of.
    let working = number(&plan, "/capacity/window/working");
    let limit = number(&plan, "/capacity/limit_tokens");
    let budget = number(&plan, "/fit/budget_tokens");
    assert!(budget > 0 && budget < limit && limit <= working, "{plan}");
    assert!(plan["fit"]["over_budget"].is_boolean(), "{plan}");
    number(&plan, "/fit/estimated_tokens");
    let kept = number(&plan, "/fit/verbatim_turns")
        + number(&plan, "/fit/condensed_turns")
        + number(&plan, "/fit/summarized_turns");
    assert!(kept > 0);
    assert!(plan["warnings"].is_array());
    let choice = expect(&mut in_chat(&export.replace(" --dry-run", "")), 6);
    assert!(stderr(&choice).contains("--yes"));
    let mut unknown = fixture.shell(export);
    unknown.env("QUIP_SESSION_ID", UNKNOWN_CHAT);
    expect(&mut unknown, 7);

    // Steps 2 and 3: write, then hand over the resume command and folder.
    let written = json_of(&expect(&mut in_chat(&confirmed(export)), 0));
    assert_eq!(written["written"], true);
    let session = written["external_session_id"].as_str().unwrap();
    assert_eq!(written["resume"], json!(["claude", "--resume", session]));
    assert_eq!(written["resume_cwd"], work.to_str().unwrap());
    let path = PathBuf::from(written["path"].as_str().unwrap());
    assert!(path.starts_with(fixture.path("claude").join("projects")));
    assert!(path.is_file());

    // "(or `--to codex`)": the provider is reported, and an unconfigured
    // one is refused (3).
    let codex = export.replace("--to claude", "--to codex");
    std::fs::write(
        fixture.path("codex").join("config.toml"),
        "model_provider = \"ghost\"\n",
    )
    .unwrap();
    let refused = expect(&mut in_chat(&codex), 3);
    assert!(stderr(&refused).contains("\"ghost\""));
    std::fs::write(
        fixture.path("codex").join("config.toml"),
        "model_provider = \"lb\"\n[model_providers.lb]\nname = \"Local\"\n",
    )
    .unwrap();
    let plan = json_of(&expect(&mut in_chat(&codex), 0));
    assert_eq!(plan["provider"]["id"], "lb");
    assert!(plan["capacity"]["model"].is_string());
    assert!(
        number(&plan, "/capacity/limit_tokens") <= number(&plan, "/capacity/window/working"),
        "{plan}"
    );
    let written = json_of(&expect(&mut in_chat(&confirmed(&codex)), 0));
    let thread = written["external_session_id"].as_str().unwrap();
    assert_eq!(written["resume"], json!(["codex", "resume", thread]));
    assert!(PathBuf::from(written["path"].as_str().unwrap()).is_file());

    // Following the skill ran only the allowlisted version and catalog
    // queries: no resume, no session mode.
    for run in fixture.invocations() {
        assert!(
            matches!(
                run.as_str(),
                "claude --version" | "codex --version" | "codex debug models --bundled"
            ),
            "{run}"
        );
    }
}

// ---------------------------------------------------------------------------
// The skill run by a chat's own `bash` tool

/// A fake chat-completions endpoint that plays a model following the skill:
/// a request ending in a user prompt gets the bash call `script` picks for
/// it, a request ending in a tool result gets a short reply. It keeps every
/// request body.
struct FakeModel {
    endpoint: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeModel {
    fn start(script: fn(&str) -> Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, stopping) = (requests.clone(), stop.clone());
        let thread = thread::spawn(move || {
            let mut calls = 0;
            while !stopping.load(Ordering::SeqCst) {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => panic!("accept failed: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let request = read_request(&stream);
                let last = request["messages"]
                    .as_array()
                    .and_then(|messages| messages.last())
                    .cloned()
                    .unwrap_or_default();
                let command = (last["role"] == "user")
                    .then(|| script(&message_text(&last)))
                    .flatten();
                seen.lock().unwrap().push(request);
                match command {
                    Some(command) => {
                        calls += 1;
                        let call = json!({"content": "I will run the transfer.", "tool_calls": [{
                            "index": 0, "id": format!("call_{calls}"),
                            "type": "function", "function": {"name": "bash",
                            "arguments": json!({"command": command}).to_string()}}]});
                        respond(stream, &chunk(call, json!("tool_calls")));
                    }
                    None => respond(stream, &chunk(json!({"content": "Done."}), json!("stop"))),
                }
            }
        });
        Self {
            endpoint,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    /// The text of every tool result the model was sent, oldest first, each
    /// once, without the untrusted-data delimiters Quip encloses it in.
    fn tool_outputs(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        let mut outputs: Vec<String> = Vec::new();
        for request in requests.iter() {
            for message in request["messages"].as_array().into_iter().flatten() {
                if message["role"] == "tool" {
                    let text = unwrap_untrusted(message_text(message));
                    if !outputs.contains(&text) {
                        outputs.push(text);
                    }
                }
            }
        }
        outputs
    }
}

impl Drop for FakeModel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn message_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect(),
        other => other.to_string(),
    }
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

fn chunk(delta: Value, finish: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

fn respond(mut stream: TcpStream, event: &Value) {
    let body = format!("data: {event}\n\ndata: [DONE]\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).unwrap();
}

/// The skill's commands as a model following it runs them, keyed by the
/// user's request.
fn follow_the_skill(prompt: &str) -> Option<String> {
    let commands = skill_commands(skill_markdown());
    if prompt.contains("Import the Claude Code session") {
        let import = commands[1]
            .replace("<ID>", SESSION)
            .replace("--dry-run", "--yes");
        Some(format!(
            "printf 'QUIP_HOME=[%s] QUIP_CONFIG_HOME=[%s]\\n' \"$QUIP_HOME\" \"$QUIP_CONFIG_HOME\"; {import}"
        ))
    } else if prompt.contains("Hand this chat over to Claude Code") {
        Some(commands[2].replace("--dry-run", "--yes"))
    } else {
        None
    }
}

fn chat_ids(listing: &Output) -> String {
    String::from_utf8_lossy(&listing.stdout).into_owned()
}

/// A chat whose daemon was started with `--state-dir` and `--config-dir`
/// runs the skill's commands through its `bash` tool. They reach that daemon,
/// not the one the default directories name, and an export the chat makes
/// of itself ends by saying the request for it was answered.
#[test]
fn a_chat_following_the_skill_imports_into_and_exports_from_its_own_daemon() {
    let fixture = Fixture::new();
    let work = fixture.path("work");
    fixture.claude_session(SESSION, &work, &work);
    // The daemon at the default directories under HOME, standing in for an
    // installed Quip.
    let default_state = fixture.path("home").join(".local/share/quip");
    let _default = fixture.spawn_daemon(
        fixture
            .plain_shell("exec quip daemon run --endpoint http://127.0.0.1:1/v1/chat/completions"),
        &default_state.join("daemon.sock"),
    );
    let model = FakeModel::start(follow_the_skill);
    let _daemon = fixture.spawn_daemon(
        {
            let mut command = fixture.flagged(&["daemon", "run", "--endpoint", &model.endpoint]);
            command.stdout(Stdio::null());
            command
        },
        &fixture.root.path().join("state/daemon.sock"),
    );
    let created = json_of(&expect(
        &mut fixture.flagged(&["session", "new", "--cwd", work.to_str().unwrap()]),
        0,
    ));
    let chat = created["data"]["result"]["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Import, through the chat's bash tool.
    expect(
        &mut fixture.flagged(&[
            "--print",
            "--session",
            &chat,
            &format!("Import the Claude Code session {SESSION}."),
        ]),
        0,
    );
    let outputs = model.tool_outputs();
    assert_eq!(outputs.len(), 1, "{outputs:?}");
    let (variables, report) = outputs[0].split_once('\n').unwrap();
    assert_eq!(
        variables,
        format!(
            "QUIP_HOME=[{}] QUIP_CONFIG_HOME=[{}]",
            fixture.path("state").display(),
            fixture.path("config").display()
        )
    );
    let imported: Value =
        serde_json::from_str(report.trim()).unwrap_or_else(|error| panic!("{error}: {report}"));
    assert_eq!(imported["applied"], true, "{imported}");
    let imported = imported["chat_id"].as_str().unwrap();
    let here = chat_ids(&expect(&mut fixture.flagged(&["session", "list"]), 0));
    assert!(here.contains(imported) && here.contains(&chat), "{here}");
    let default = chat_ids(&expect(
        &mut fixture.plain_shell("exec quip session list"),
        0,
    ));
    assert!(
        !default.contains(imported) && !default.contains(&chat),
        "the default daemon got the import: {default}"
    );

    // Export this chat, through its bash tool: the step running the export
    // is left out, and a closing reply answers the request.
    expect(
        &mut fixture.flagged(&[
            "--print",
            "--session",
            &chat,
            "Hand this chat over to Claude Code.",
        ]),
        0,
    );
    let outputs = model.tool_outputs();
    assert_eq!(outputs.len(), 2, "{outputs:?}");
    let written: Value = serde_json::from_str(outputs[1].trim())
        .unwrap_or_else(|error| panic!("{error}: {}", outputs[1]));
    assert_eq!(written["written"], true, "{written}");
    assert_eq!(written["chat_id"], chat.as_str());
    assert_eq!(written["in_flight_excluded"], true);
    assert!(
        written["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|notice| notice
                .as_str()
                .unwrap()
                .starts_with("The step making this export")),
        "{written}"
    );
    let path = PathBuf::from(written["path"].as_str().unwrap());
    assert!(path.starts_with(fixture.path("claude").join("projects")));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("--to claude --yes"),
        "the running export step was written"
    );
    let messages: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| matches!(line["type"].as_str(), Some("user" | "assistant")))
        .collect();
    let [.., request, closing] = messages.as_slice() else {
        panic!("too few messages: {text}");
    };
    assert_eq!(request["type"], "user");
    assert!(
        request
            .to_string()
            .contains("Hand this chat over to Claude Code."),
        "{request}"
    );
    assert_eq!(closing["type"], "assistant");
    let reply = closing["message"]["content"][0]["text"].as_str().unwrap();
    assert!(
        reply.starts_with("[Quip] The Quip chat was exported to Claude Code here")
            && reply.contains("do not export the chat again"),
        "{reply}"
    );
}

/// Execute the returned Quip argv in print mode and verify the history
/// the model actually sees before the new prompt, in a single request.
fn resume_in_quip(
    fixture: &Fixture,
    model: &FakeModel,
    imported: &Value,
    earlier: &str,
    next: &str,
) {
    let argv = &imported["resume"];
    assert_eq!(*argv, json!(["quip", "--session", imported["chat_id"]]));
    let before = model.requests.lock().unwrap().len();
    let output = expect(
        fixture
            .shell(r#"exec "$@""#)
            .arg("resume")
            .args(argv.as_array().unwrap().iter().map(|v| v.as_str().unwrap()))
            .args(["--print", next]),
        0,
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Done."));
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), before + 1);
    let messages = requests[before]["messages"].as_array().unwrap();
    let (last, history) = messages.split_last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(message_text(last).contains(next));
    assert!(
        history.iter().any(|m| message_text(m).contains(earlier)),
        "{history:?}"
    );
}

#[test]
fn conversation_transfer_imports_and_resumes_claude_and_codex_by_id() {
    let fixture = Fixture::new();
    let work = fixture.path("work");
    fixture.claude_session(SESSION, &work, &work);
    fixture.codex_thread();
    let model = FakeModel::start(|_| None);
    let daemon = fixture.with_model(&model);
    let commands = skill_commands(skill_markdown());
    let list = || json_of(&expect(&mut fixture.shell("quip session list"), 0))["data"].clone();
    let mut chats = Vec::new();
    for (source, id, earlier) in [
        ("claude", SESSION, "Summarize notes.txt next time."),
        ("codex", THREAD, "Rename foo to bar."),
    ] {
        let command =
            |index: usize| commands[index].replace("--from claude", &format!("--from {source}"));
        let listing = json_of(&expect(&mut fixture.shell(&command(0)), 0));
        let label = if source == "claude" {
            "claude_code"
        } else {
            source
        };
        assert_eq!(listing["from"], label);
        let row = listing["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == id)
            .unwrap();
        assert_eq!(row["cwd"], work.to_str().unwrap());
        let preview = command(1).replace("<ID>", row["session_id"].as_str().unwrap());
        let plan = json_of(&expect(&mut fixture.shell(&preview), 0));
        assert_eq!(plan["dry_run"], true);
        assert_eq!(plan["source"]["agent"], label);
        assert_eq!(plan["source"]["session_id"], id);
        assert_eq!(plan["cwd"]["path"], work.to_str().unwrap());
        assert_eq!(plan["read_only"], false);
        assert!(number(&plan, "/source/turns") > 0);
        assert!(plan["fit"]["outcome"]["kind"].is_string());
        assert!(plan["notices"].is_array());
        // No confirmation on a noninteractive stdin means no write.
        expect(&mut fixture.shell(&preview.replace(" --dry-run", "")), 6);
        assert_eq!(list().as_array().unwrap().len(), chats.len());
        let confirmed = preview.replace("--dry-run", "--yes");
        let imported = json_of(&expect(&mut fixture.shell(&confirmed), 0));
        assert_eq!(imported["applied"], true);
        assert_eq!(imported["source"]["session_id"], id);
        let again = json_of(&expect(&mut fixture.shell(&confirmed), 0));
        assert_eq!(again["applied"], false);
        assert_eq!(again["chat_id"], imported["chat_id"]);
        assert!(!chats.contains(&imported["chat_id"]));
        chats.push(imported["chat_id"].clone());
        assert_eq!(list().as_array().unwrap().len(), chats.len());
        resume_in_quip(
            &fixture,
            &model,
            &imported,
            earlier,
            "Continue the selected project.",
        );
    }
    assert!(!work.join("claude-replayed").exists());
    assert_eq!(std::fs::read_to_string(work.join("x.rs")).unwrap(), "foo");
    drop(daemon);
    expect(&mut fixture.shell(&commands[1].replace("<ID>", SESSION)), 8);
}

/// No real client or credentials. The child checks the requested methods
/// and reports only the workspace in which it was launched.
#[test]
fn antigravity_requires_workspace_consent_and_exports_a_local_document() {
    let fixture = Fixture::new();
    let client = fixture.path("bin").join("agy");
    let calls = fixture.path("home").join("calls");
    let work = fixture.path("work");
    let source = work.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(&client, r#"#!/bin/sh
set -eu
test "$*" = "acp --process-per-session"
test -z "${UNRELATED_API_KEY_FOR_TEST-}" || exit 1
pwd >> "$HOME/calls"
IFS= read -r call
case "$call" in *'"method":"initialize"'*) ;; *) exit 2 ;; esac
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"list":{}},"loadSession":true}}}'
IFS= read -r call
case "$call" in *'"method":"session/list"'*) ;; *) exit 3 ;; esac
printf '{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"chosen","cwd":"%s","title":"Review"}]}}\n' "$(pwd)"
IFS= read -r call || exit 0
case "$call" in *'"method":"session/load"'*'"sessionId":"chosen"'*) ;; *) exit 4 ;; esac
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"chosen","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Check the bindings."}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"chosen","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"private-thought-marker"}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"chosen","update":{"sessionUpdate":"tool_call","toolCallId":"first","title":"Check","name":"check","rawInput":{"private":"private-argument-marker"}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"chosen","update":{"sessionUpdate":"tool_call_update","toolCallId":"first","status":"completed","content":[{"type":"content","content":{"type":"text","text":"recorded-check-output"}}]}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"chosen","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"audio","mimeType":"audio/wav","data":"private-audio-marker"}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"chosen","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Two bindings were checked."}}}}'
echo '{"jsonrpc":"2.0","id":3,"result":{}}'
"#).unwrap();
    std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o700)).unwrap();
    let model = FakeModel::start(|_| None);
    let _daemon = fixture.with_model(&model);
    let cli = |args: &str, code| {
        expect(
            fixture
                .shell(args)
                .env("UNRELATED_API_KEY_FOR_TEST", "unrelated"),
            code,
        )
    };
    let commands = skill_commands(skill_markdown());
    let list = commands[3].replace("<SOURCE>", "source");
    let preview_import = commands[4]
        .replace("<SOURCE>", "source")
        .replace("<ID>", "chosen");
    let import = preview_import.replace(" --dry-run", "");
    assert!(stderr(&cli(&list.replace(" --allow-acp", ""), 6)).contains("--allow-acp"));
    assert!(stderr(&cli(&import.replace("--allow-acp", "--yes"), 6)).contains("--allow-acp"));
    cli(&import, 6);
    assert!(!calls.exists());
    cli(&preview_import.replace("chosen", "missing"), 7);
    let listing = json_of(&cli(&list, 0));
    assert_eq!(listing["cwd"], source.to_str().unwrap());
    assert_eq!(listing["sessions"][0]["session_id"], "chosen");
    let preview = json_of(&cli(&preview_import, 0));
    assert_eq!(preview["source"]["agent"], "antigravity");
    assert_eq!(preview["cwd"]["path"], work.to_str().unwrap());
    assert_eq!(json_of(&cli("quip session list", 0))["data"], json!([]));
    let apply = || json_of(&cli(&format!("{import} --yes"), 0));
    let imported = apply();
    assert_eq!(imported["applied"], true);
    let duplicate = apply();
    assert_eq!(duplicate["applied"], false);
    assert_eq!(duplicate["chat_id"], imported["chat_id"]);
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap(),
        format!("{}\n", source.display()).repeat(5)
    );
    std::fs::remove_file(&client).unwrap();
    resume_in_quip(
        &fixture,
        &model,
        &imported,
        "Check the bindings.",
        "Continue with testing.",
    );
    let chat = imported["chat_id"].as_str().unwrap();
    let export = format!("quip session export {chat} --to antigravity --json");
    cli(&format!("{export} --dry-run"), 2);
    let preview_export = commands[5]
        .replace("$QUIP_SESSION_ID", chat)
        .replace("<BUDGET>", "32000");
    let plan = json_of(&cli(&preview_export, 0));
    let export = preview_export.replace(
        "--dry-run",
        &format!("--node {}", plan["head"].as_str().unwrap()),
    );
    assert_eq!(plan["format"], "markdown");
    assert_eq!(number(&plan, "/fit/budget_tokens"), 32000);
    assert!(!work.join(plan["file"].as_str().unwrap()).exists());
    cli(&export, 6);
    let saved = json_of(&cli(&format!("{export} --yes"), 0));
    assert!(saved["resume"].is_null());
    assert_eq!(saved["written"], true);
    let path = Path::new(saved["path"].as_str().unwrap());
    assert_eq!(path.parent(), Some(work.as_path()));
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("Two bindings were checked."));
    assert!(text.contains("Continue with testing."));
    assert!(text.contains("recorded-check-output"));
    assert!(!text.contains("private-argument-marker"));
    assert!(!text.contains("private-audio-marker"));
    assert!(!text.contains("private-thought-marker"));
}

#[test]
fn confirming_a_preview_after_the_tool_finishes_keeps_the_same_boundary() {
    let fixture = Fixture::new();
    let model = FakeModel::start(|_| {
        Some(skill_commands(skill_markdown())[5].replace("<BUDGET>", "32000"))
    });
    let _daemon = fixture.with_model(&model);
    let work = fixture.path("work");
    let created = json_of(&expect(
        &mut fixture.flagged(&["session", "new", "--cwd", work.to_str().unwrap()]),
        0,
    ));
    let chat = created["data"]["result"]["data"]["id"].as_str().unwrap();
    let prompt = "Prepare a document for the next chat.";
    expect(
        &mut fixture.flagged(&["--print", "--session", chat, prompt]),
        0,
    );
    let outputs = model.tool_outputs();
    assert_eq!(outputs.len(), 1, "{outputs:?}");
    let preview: Value = serde_json::from_str(outputs[0].trim()).unwrap();
    assert_eq!(preview["in_flight_excluded"], true);

    // The preview's own call and the final reply are now in history.
    let head = preview["head"].as_str().unwrap();
    let confirm = skill_commands(skill_markdown())[5]
        .replace("<BUDGET>", "32000")
        .replace("--dry-run", &format!("--yes --node {head}"));
    let saved = json_of(&expect(
        fixture.shell(&confirm).env("QUIP_SESSION_ID", chat),
        0,
    ));
    assert_eq!(saved["head"], preview["head"]);
    assert_eq!(saved["in_flight_excluded"], true);
    let document = std::fs::read_to_string(saved["path"].as_str().unwrap()).unwrap();
    assert!(document.contains(prompt));
    assert!(document.contains("Quip prepared this document in response to the last request."));
    assert!(!document.contains("--to antigravity"));
}

/// Follow each installed destination skill. The offline readers independently
/// resolve the returned resume ID and reconstruct the new history. The
/// real external binaries have their own opt-in sandbox in resume_gates.
#[test]
fn companion_skills_preview_and_create_resumable_histories() {
    use quip_external_session::{claude, codex};

    let fixture = Fixture::new();
    let model = FakeModel::start(|_| None);
    let daemon = fixture.with_model(&model);
    let work = fixture.path("work");
    std::fs::create_dir(work.join("destination folder")).unwrap();
    let destination = fixture.path("work/destination folder");
    let from_destination = |script: &str| {
        let mut shell = fixture.shell(script);
        shell.current_dir(&destination).env("PWD", &destination);
        shell
    };
    fixture.claude_session(SESSION, &work, &work);
    let import = format!("quip session import --from claude --session-id {SESSION} --yes --json");
    let imported = json_of(&expect(&mut fixture.shell(&import), 0));
    let chat = imported["chat_id"].as_str().unwrap();
    expect(
        fixture
            .shell("quip skills companion install")
            .env("QUIP_CONFIG_HOME", fixture.path("home").join("config")),
        0,
    );
    for agent in ["claude", "codex"] {
        let home = fixture.path(agent);
        let skill = home.join(format!("skills/import-quip-to-{agent}/SKILL.md"));
        let text = std::fs::read_to_string(&skill).unwrap();
        let commands = skill_commands(&text);
        let [list, preview] = commands.as_slice() else {
            panic!("missing transfer commands")
        };
        assert_eq!(list, "quip session list");
        assert_eq!(
            *preview,
            format!("quip session export <CHAT> --to {agent} --dry-run --json")
        );
        for flag in ["--dry-run", "--yes", "--node"] {
            assert!(text.contains(&format!("`{flag}`")));
        }
        let chats = json_of(&expect(&mut from_destination(list), 0));
        let selected = chats["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == chat)
            .unwrap();
        assert_eq!(selected["cwd"], work.to_str().unwrap());
        assert!(selected["name"].is_string());
        number(selected, "/updated_at");
        let preview = preview.replace("<CHAT>", chat);
        let plan = json_of(&expect(&mut from_destination(&preview), 0));
        assert_eq!(plan["dry_run"], true);
        assert_eq!(plan["chat_id"], chat);
        assert_eq!(plan["target"], agent);
        assert_eq!(plan["resume_cwd"], destination.to_str().unwrap());
        assert!(plan["resume"].is_null());
        assert!(plan["capacity"]["model"].is_string());
        if agent == "codex" {
            assert!(plan["provider"]["id"].is_string());
        }
        assert!(number(&plan, "/fit/estimated_tokens") > 0);
        assert!(number(&plan, "/fit/budget_tokens") > 0);
        assert_eq!(
            number(&plan, "/fit/verbatim_turns")
                + number(&plan, "/fit/condensed_turns")
                + number(&plan, "/fit/summarized_turns"),
            number(&plan, "/fit/turns"),
        );
        assert!(plan["fit"]["over_budget"].is_boolean());
        assert!(plan["in_flight_excluded"].is_boolean());
        assert!(plan["notices"].is_array());
        assert!(plan["warnings"].is_array());
        for key in [
            "stored_omitted",
            "images_omitted",
            "thinking_omitted",
            "redactions",
        ] {
            number(&plan, &format!("/{key}"));
        }
        // Declining the proposed transfer leaves no session to find.
        let discover = |id: &str| {
            if agent == "claude" {
                claude::discover::find_by_id(&home, id, Default::default())
                    .unwrap()
                    .map(|found| found.newest.path)
            } else {
                codex::discover::find_by_id(&home, id, false, Default::default())
                    .unwrap()
                    .map(|found| found.newest.path)
            }
        };
        let proposed = plan["external_session_id"].as_str().unwrap();
        assert!(discover(proposed).is_none());
        expect(&mut from_destination(&preview.replace(" --dry-run", "")), 6);
        assert!(discover(proposed).is_none());
        // The source grows before confirmation. --node must keep this
        // later message out of the destination.
        let later = format!("Unpreviewed {agent} message.");
        resume_in_quip(
            &fixture,
            &model,
            &imported,
            "Summarize notes.txt next time.",
            &later,
        );
        let head = plan["head"].as_str().unwrap();
        let confirm = preview.replace("--dry-run", &format!("--yes --node {head}"));
        let written = json_of(&expect(&mut from_destination(&confirm), 0));
        assert_eq!(written["head"], head);
        assert_eq!(written["resume_cwd"], plan["resume_cwd"]);
        assert_eq!(written["written"], true);
        let id = written["external_session_id"].as_str().unwrap();
        let path = discover(id).unwrap();
        assert_eq!(written["path"], path.to_str().unwrap());
        let bytes = std::fs::read(&path).unwrap();
        let transcript = std::str::from_utf8(&bytes).unwrap();
        assert!(transcript.contains("Summarize notes.txt next time."));
        assert!(!transcript.contains(&later));
        if agent == "claude" {
            assert_eq!(written["resume"], json!(["claude", "--resume", id]));
            let history = claude::read::read(&bytes, &Default::default()).unwrap();
            assert_eq!(history.session_id.as_deref(), Some(id));
            assert_eq!(history.cwd.as_deref(), destination.to_str());
            assert!(!history.entries.is_empty());
            assert!(!transcript.contains(r#""type":"tool_use""#));
        } else {
            assert_eq!(written["resume"], json!(["codex", "resume", id]));
            let history = codex::read::read(&bytes, &Default::default()).unwrap();
            assert_eq!(history.meta.thread_id.as_deref(), Some(id));
            assert_eq!(history.meta.cwd.as_deref(), destination.to_str());
            assert_eq!(
                history.meta.model_provider.as_deref(),
                written["provider"]["id"].as_str()
            );
            assert!(!history.items.is_empty());
            assert!(!transcript.contains(r#""type":"function_call""#));
        }
        // Use the built-in skill to bring that exact destination back
        // through its native discovery layout and continue in Quip.
        let import = skill_commands(skill_markdown())[1]
            .replace("--from claude", &format!("--from {agent}"))
            .replace("<ID>", id)
            .replace("--dry-run", "--yes");
        let copied = json_of(&expect(&mut from_destination(&import), 0));
        assert_eq!(copied["source"]["session_id"], id);
        assert_ne!(copied["chat_id"], chat);
        resume_in_quip(
            &fixture,
            &model,
            &copied,
            "Summarize notes.txt next time.",
            "What was next?",
        );
        let again = json_of(&expect(&mut from_destination(&confirm), 0));
        assert_ne!(again["external_session_id"], id);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    assert!(!work.join("claude-replayed").exists());
    assert!(!destination.join("claude-replayed").exists());
    for run in fixture.invocations() {
        assert!(
            matches!(
                run.as_str(),
                "claude --version"
                    | "claude auth status --json"
                    | "codex --version"
                    | "codex debug models --bundled"
            ),
            "{run}"
        );
    }
    drop(daemon);
    expect(&mut fixture.shell("quip session list"), 8);
}

#[test]
fn companion_installation_preserves_custom_files_edits_and_links() {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};
    let fixture = Fixture::new();
    let admin = |operation: &str, exit| {
        let mut cmd = fixture.shell(&format!("quip skills companion {operation}"));
        cmd.env("QUIP_CONFIG_HOME", fixture.path("home").join("config"));
        expect(&mut cmd, exit)
    };
    let claude = fixture.path("claude");
    let codex = fixture.path("codex");
    admin("status", 0);
    assert!(!claude.join("skills").exists());
    let mine = claude.join("skills/import-quip-to-claude/SKILL.md");
    fs::create_dir_all(mine.parent().unwrap()).unwrap();
    fs::write(&mine, "my instructions").unwrap();
    let managed = codex.join("skills/import-quip-to-codex/SKILL.md");
    admin("install", 0);
    let current = fs::read(&managed).unwrap();
    // Replace with a correctly stamped earlier version, then upgrade.
    use sha2::{Digest, Sha256};
    let old = "---\nname: import-quip-to-codex\ndescription: Previous instructions\n---\n";
    fs::write(
        &managed,
        format!(
            "{old}\n<!-- Quip codex companion v1 {} -->\n",
            Sha256::digest(old)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ),
    )
    .unwrap();
    admin("install", 0);
    assert_eq!(fs::read(&managed).unwrap(), current);
    let before = managed.metadata().unwrap();
    admin("install", 0);
    assert_eq!(before.ino(), managed.metadata().unwrap().ino());
    let edited = format!("{}\nUser edits\n", fs::read_to_string(&managed).unwrap());
    fs::write(&managed, &edited).unwrap();
    admin("install", 0);
    admin("remove", 0);
    assert_eq!(fs::read_to_string(&managed).unwrap(), edited);
    assert_eq!(fs::read_to_string(&mine).unwrap(), "my instructions");

    fs::remove_file(&managed).unwrap();
    symlink(&mine, &managed).unwrap();
    admin("install codex", 1);
    assert_eq!(fs::read_link(&managed).unwrap(), mine);
    fs::remove_file(&managed).unwrap();
    fs::remove_dir(managed.parent().unwrap()).unwrap();
    fs::remove_dir(codex.join("skills")).unwrap();
    let other = fixture.path("work");
    symlink(&other, codex.join("skills")).unwrap();
    admin("install codex", 1);
    assert_eq!(fs::read_dir(other).unwrap().count(), 0);
}
