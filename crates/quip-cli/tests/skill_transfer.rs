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
                {"type": "tool_use", "id": "toolu_01", "name": "Bash", "input": {"command": "ls"}}]}),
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
                        let call = json!({"tool_calls": [{"index": 0, "id": format!("call_{calls}"),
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
    serde_json::from_slice(&body).unwrap()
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
