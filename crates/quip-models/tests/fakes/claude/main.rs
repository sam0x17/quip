//! `quip-fake-claude`: a test-only stand-in for `claude -p` as the
//! claude-session transport runs it (CT §19.1), modelled on Claude Code
//! 2.1.340/2.1.341.
//!
//! - **Command line.** Exactly the transport's flag set (CT §5.2), or exit
//!   97 with "unexpected invocation".
//! - **Environment.** No variable the transport removes, `CLAUDE_CODE_TMPDIR`
//!   an empty, owner-only directory of this user's outside the step
//!   directory, and every overlay variable also in the process environment
//!   with the same value, or exit 98 naming the variable only.
//! - **Socket.** As Claude Code 2.1.341 does, it binds a Unix socket at
//!   `$XDG_RUNTIME_DIR/cc-socks/<pid>.sock` when that is set, else at
//!   `$CLAUDE_CODE_TMPDIR/cc-socks/<pid>.sock`, when the path fits
//!   `sun_path`, and otherwise in a shared per-user directory, here
//!   `$FAKE_CLAUDE_SHARED_SOCKS` when set. It removes the socket when it
//!   exits normally; a killed fake leaves it, as Claude Code does.
//! - **Files.** An owner-only step directory and files, an empty working
//!   directory, and a session whose lines form one chain, whose file stem is
//!   its session id and whose line before the last is the
//!   `--resume-session-at` uuid, or exit 99. With `--debug-file`, an empty
//!   owner-only `debug.log`, which it appends to as Claude Code does.
//! - **Record.** One JSON line per run, appended to `$FAKE_CLAUDE_LOG`, or
//!   to `$CLAUDE_CONFIG_DIR/fake-claude.jsonl` when only that is set (a
//!   calibration step passes no other variable): the arguments, the
//!   environment's names (never a value), the working directory, its
//!   `CLAUDE_CODE_TMPDIR` and socket, its process and group ids and those of
//!   its grandchild.
//! - **Protocol.** Answers `initialize`, prints `system/init`, reads the user
//!   message, then makes one request to `$ANTHROPIC_BASE_URL/v1/messages`
//!   (loopback only, or exit 96) built from the session and the stdin
//!   message, and replays its SSE as `stream_event` frames, then an
//!   `assistant` frame and a `result`. It exits once stdin is closed.
//! - **Stdin EOF.** As Claude Code 2.1.341 does, EOF before the user message
//!   ends it at once, and EOF during the request lets the request finish
//!   first. Failed writes to stdout are ignored.
//!
//! `FAKE_CLAUDE_SCENARIO` picks a variation:
//!
//! | Scenario | Behaviour |
//! | --- | --- |
//! | `text` (default) | as above |
//! | `crash_before_init` | prints to stderr and exits 1 before any stdout |
//! | `slow_init` | waits `FAKE_CLAUDE_DELAY_MS` (default 30 s) before any stdout |
//! | `hang_after_stop` | after `message_stop` prints nothing more and never exits |
//! | `stderr_flood` | prints about 1 MiB to stderr before `system/init` |
//! | `stderr_secret` | prints `$ANTHROPIC_API_KEY` to stderr twice, the second time across byte 512, and exits 1 before any stdout |
//!
//! `FAKE_CLAUDE_GRANDCHILD=1` starts a long `sleep` in its process group
//! first, as a child Claude Code might leave behind.

use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    env,
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpStream,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio, exit},
    sync::{OnceLock, mpsc},
    thread,
    time::Duration,
};

const VERSION: &str = "2.1.340";
const MCP_CONFIG: &str = r#"{"mcpServers":{"quip":{"type":"sdk","name":"quip"}}}"#;
const REMOVED: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_PID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
    "CLAUDE_EFFORT",
    "CLAUDE_PLUGIN_DATA",
    "CLAUDE_PLUGIN_ROOT",
    "CLAUDE_PROJECT_DIR",
    "CLAUDE_ENV_FILE",
    "CLAUDE_CODE_SIMPLE",
];
const REMOVED_PREFIXES: &[&str] = &["CLAUDE_CODE_CHILD_", "CLAUDE_CODE_RETRY_WATCHDOG"];
/// The longest Unix socket path, less its NUL.
const MAX_SOCKET_PATH: usize = if cfg!(target_os = "linux") { 107 } else { 103 };

/// The socket this run bound, and its listener, kept open until exit.
static SOCKET: OnceLock<(PathBuf, UnixListener)> = OnceLock::new();

/// What the command line named.
struct Invocation {
    args: Vec<String>,
    step: PathBuf,
    session: PathBuf,
    resume_at: String,
    overlay: PathBuf,
    system: PathBuf,
    /// `--debug-file`, with `audit = "debug-log"`.
    debug_file: Option<PathBuf>,
    model: String,
}

fn fail(code: i32, message: &str) -> ! {
    eprintln!("{message}");
    exit(code)
}

/// Exits as Claude Code does when it ends normally, removing its socket.
fn finish(code: i32) -> ! {
    if let Some((path, _)) = SOCKET.get() {
        let _ = std::fs::remove_file(path);
    }
    exit(code)
}

/// Binds the messaging socket where Claude Code 2.1.341 would: under
/// `XDG_RUNTIME_DIR`, or `CLAUDE_CODE_TMPDIR` without it, when the path
/// fits, else in the shared directory.
fn bind_socket() {
    let pid = std::process::id();
    let own = env::var_os("XDG_RUNTIME_DIR")
        .or_else(|| env::var_os("CLAUDE_CODE_TMPDIR"))
        .map(|tmp| PathBuf::from(tmp).join("cc-socks"))
        .filter(|dir| dir.join(format!("{pid}.sock")).as_os_str().len() <= MAX_SOCKET_PATH);
    let Some(dir) = own.or_else(|| env::var_os("FAKE_CLAUDE_SHARED_SOCKS").map(PathBuf::from))
    else {
        return;
    };
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let path = dir.join(format!("{pid}.sock"));
    match UnixListener::bind(&path) {
        Ok(listener) => {
            let _ = SOCKET.set((path, listener));
        }
        Err(_) => fail(95, "fake claude: the socket could not be bound"),
    }
}

fn main() {
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .unwrap_or_else(|_| fail(97, "unexpected invocation: not UTF-8"))
        })
        .collect();
    let invocation =
        parse(args).unwrap_or_else(|why| fail(97, &format!("unexpected invocation: {why}")));
    if let Err(name) = check_environment(&invocation) {
        fail(98, &format!("unexpected environment: {name}"));
    }
    let session = check_files(&invocation)
        .unwrap_or_else(|why| fail(99, &format!("unexpected files: {why}")));
    bind_socket();
    let scenario = env::var("FAKE_CLAUDE_SCENARIO").unwrap_or_else(|_| "text".into());
    let grandchild = (env::var("FAKE_CLAUDE_GRANDCHILD").as_deref() == Ok("1")).then(|| {
        Command::new("sleep")
            .arg("600")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|_| fail(95, "the grandchild did not start"))
    });
    record(
        &invocation,
        &scenario,
        grandchild.as_ref().map(|child| child.id()),
    );
    match scenario.as_str() {
        "crash_before_init" => fail(1, "fake claude: crashed before init"),
        "stderr_secret" => {
            // As a failing client might print its credential: once whole,
            // once starting just before the transport's 512-byte cut.
            let key = env::var("ANTHROPIC_API_KEY").unwrap_or_default();
            let first = format!("fake claude: auth failed for {key}\n");
            let filler = "x".repeat(500_usize.saturating_sub(first.len() + 1));
            fail(1, &format!("{first}{filler} {key}"))
        }
        "slow_init" => {
            let delay = env::var("FAKE_CLAUDE_DELAY_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(30_000);
            thread::sleep(Duration::from_millis(delay));
        }
        "stderr_flood" => {
            let chunk = "fake claude: noise on stderr\n".repeat(2048);
            for _ in 0..16 {
                let _ = io::stderr().write_all(chunk.as_bytes());
            }
        }
        _ => {}
    }
    run(&invocation, &scenario, session);
}

/// Matches the arguments against CT §5.2's flag set.
fn parse(args: Vec<String>) -> Result<Invocation, String> {
    const FIXED: &[&str] = &[
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--resume",
        "<session>",
        "--resume-session-at",
        "<uuid>",
        "--setting-sources",
        "<sources>",
        "--settings",
        "<overlay>",
        "--strict-mcp-config",
        "--mcp-config",
        MCP_CONFIG,
        "--tools",
        "",
        "--permission-mode",
        "default",
        "--permission-prompt-tool",
        "stdio",
        "--max-turns",
        "1",
        "--system-prompt-file",
        "<system>",
        "--model",
        "<model>",
        "--thinking-display",
        "summarized",
        "--disable-slash-commands",
    ];
    let debug = args.len() == FIXED.len() + 3;
    if args.len() != FIXED.len() && !debug {
        return Err(format!("{} arguments", args.len()));
    }
    let mut values = std::collections::HashMap::new();
    for (index, expected) in FIXED.iter().enumerate() {
        let given = &args[index];
        if expected.starts_with('<') && expected.len() > 2 {
            values.insert(*expected, given.clone());
        } else if given != expected {
            return Err(format!("argument {index}"));
        }
    }
    let session = PathBuf::from(&values["<session>"]);
    let step = session
        .parent()
        .filter(|dir| dir.file_name().is_some_and(|name| name == "s"))
        .and_then(Path::parent)
        .ok_or("the session is not in a step's s/")?
        .to_owned();
    if !session.is_absolute() || session.extension().is_none_or(|ext| ext != "jsonl") {
        return Err("the session path".into());
    }
    let overlay = PathBuf::from(&values["<overlay>"]);
    let system = PathBuf::from(&values["<system>"]);
    if overlay != step.join("overlay.json") || system != step.join("system.txt") {
        return Err("a file outside the step".into());
    }
    if !matches!(values["<sources>"].as_str(), "" | "user") {
        return Err("--setting-sources".into());
    }
    let resume_at = values["<uuid>"].clone();
    if resume_at.len() != 36 {
        return Err("--resume-session-at".into());
    }
    let debug_file = if debug {
        let tail = &args[FIXED.len()..];
        let debug_file = step.join("debug.log");
        if tail[0] != "--no-session-persistence"
            || tail[1] != "--debug-file"
            || Path::new(&tail[2]) != debug_file
        {
            return Err("the debug-log flags".into());
        }
        Some(debug_file)
    } else {
        None
    };
    Ok(Invocation {
        debug_file,
        model: values["<model>"].clone(),
        args,
        step,
        session,
        resume_at,
        overlay,
        system,
    })
}

/// Checks the environment; an error names the offending variable.
fn check_environment(invocation: &Invocation) -> Result<(), String> {
    for (name, _) in env::vars_os() {
        let name = name.to_string_lossy();
        if REMOVED.contains(&name.as_ref())
            || REMOVED_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            return Err(name.into_owned());
        }
    }
    let tmp = PathBuf::from(env::var_os("CLAUDE_CODE_TMPDIR").ok_or("CLAUDE_CODE_TMPDIR")?);
    let private = std::fs::symlink_metadata(&tmp).is_ok_and(|metadata| {
        metadata.file_type().is_dir()
            && metadata.mode() & 0o777 == 0o700
            && metadata.uid() == rustix::process::geteuid().as_raw()
    });
    let empty = std::fs::read_dir(&tmp).is_ok_and(|mut entries| entries.next().is_none());
    if !tmp.is_absolute() || !private || !empty || tmp.starts_with(&invocation.step) {
        return Err("CLAUDE_CODE_TMPDIR".into());
    }
    let overlay: Value = std::fs::read(&invocation.overlay)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or("the overlay")?;
    if overlay["disableAllHooks"] != true || overlay["autoMemoryEnabled"] != false {
        return Err("the overlay".into());
    }
    let variables = overlay["env"].as_object().ok_or("the overlay")?;
    for (name, value) in variables {
        if env::var(name).ok().as_deref() != value.as_str() {
            return Err(name.clone());
        }
    }
    for name in ["CLAUDE_CODE_MAX_RETRIES", "CLAUDE_AGENT_SDK_MCP_NO_PREFIX"] {
        if !variables.contains_key(name) {
            return Err(name.into());
        }
    }
    Ok(())
}

fn mode(path: &Path) -> Option<u32> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|metadata| metadata.mode() & 0o777)
}

/// Checks the step's files and reads the session's lines.
fn check_files(invocation: &Invocation) -> Result<Vec<Value>, String> {
    for (path, expected) in [
        (invocation.step.clone(), 0o700),
        (invocation.step.join("s"), 0o700),
        (invocation.session.clone(), 0o600),
        (invocation.overlay.clone(), 0o600),
        (invocation.system.clone(), 0o600),
    ] {
        if mode(&path) != Some(expected) {
            return Err(format!("the mode of {}", path.display()));
        }
    }
    // Quip makes the debug log, empty and owner-only; Claude Code 2.1.341
    // appends to it and keeps its mode.
    if let Some(debug_file) = &invocation.debug_file {
        let empty = std::fs::symlink_metadata(debug_file).is_ok_and(|metadata| metadata.len() == 0);
        if mode(debug_file) != Some(0o600) || !empty {
            return Err("the debug log".into());
        }
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(debug_file)
            .map_err(|_| "the debug log")?;
        let _ = file.write_all(b"[DEBUG] fake claude started\n");
    }
    let cwd = env::current_dir().map_err(|_| "the working directory")?;
    if std::fs::read_dir(&cwd).map_or(true, |mut entries| entries.next().is_some()) {
        return Err("the working directory is not empty".into());
    }
    let text = std::fs::read_to_string(&invocation.session).map_err(|_| "the session")?;
    let lines: Vec<Value> = text
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .map_err(|_| "a session line")?;
    let stem = invocation
        .session
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let mut parent = Value::Null;
    for line in &lines {
        if line["sessionId"] != stem || line["parentUuid"] != parent {
            return Err("the session's chain".into());
        }
        parent = line["uuid"].clone();
    }
    if lines.len() < 2 || lines[lines.len() - 2]["uuid"] != invocation.resume_at.as_str() {
        return Err("--resume-session-at is not the line before the last".into());
    }
    Ok(lines)
}

/// Appends this run's record: names, never values.
fn record(invocation: &Invocation, scenario: &str, grandchild: Option<u32>) {
    let path = env::var_os("FAKE_CLAUDE_LOG")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("CLAUDE_CONFIG_DIR").map(|dir| PathBuf::from(dir).join("fake-claude.jsonl"))
        });
    let Some(path) = path else {
        return;
    };
    let names: BTreeSet<String> = env::vars_os()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    let pid = std::process::id();
    let group = rustix::process::getpgid(None)
        .map(|group| group.as_raw_nonzero().get())
        .unwrap_or_default();
    let line = json!({
        "args": invocation.args,
        "env": names,
        "cwd": env::current_dir().ok(),
        "tmpdir": env::var_os("CLAUDE_CODE_TMPDIR").map(PathBuf::from),
        "socket": SOCKET.get().map(|(path, _)| path),
        "pid": pid,
        "pgid": group,
        "scenario": scenario,
        "grandchild": grandchild,
    });
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .unwrap_or_else(|_| fail(95, "the record could not be written"));
    let _ = file.write_all(format!("{line}\n").as_bytes());
}

enum Event {
    Stdin(Value),
    StdinClosed,
    Sse(Value),
    HttpError(u16, String),
    HttpDone,
}

/// Writes one stdout line, ignoring a reader that went away.
fn emit(value: &Value) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(format!("{value}\n").as_bytes());
    let _ = stdout.flush();
}

fn run(invocation: &Invocation, scenario: &str, session: Vec<Value>) -> ! {
    let session_id = invocation
        .session
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (events, received) = mpsc::channel();
    let stdin_events = events.clone();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Ok(value) = serde_json::from_str(&line) {
                let _ = stdin_events.send(Event::Stdin(value));
            }
        }
        let _ = stdin_events.send(Event::StdinClosed);
    });
    let next = || received.recv().unwrap_or(Event::StdinClosed);

    // initialize
    match next() {
        Event::Stdin(frame)
            if frame["type"] == "control_request"
                && frame["request"]["subtype"] == "initialize" =>
        {
            emit(
                &json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": frame["request_id"],
                "response": {"commands": [], "models": [], "output_style": "default"}}}),
            );
        }
        Event::StdinClosed => finish(0),
        _ => fail(94, "fake claude: expected initialize"),
    }
    emit(
        &json!({"type": "system", "subtype": "init", "cwd": env::current_dir().ok(),
        "session_id": session_id, "tools": [], "mcp_servers": [{"name": "quip", "status": "connected"}],
        "model": invocation.model, "permissionMode": "default", "apiKeySource": "none",
        "claude_code_version": VERSION}),
    );
    let user = loop {
        match next() {
            Event::Stdin(frame) if frame["type"] == "user" => break frame,
            Event::Stdin(_) => {}
            _ => finish(0),
        }
    };

    let body = request_body(invocation, &session, &user);
    thread::spawn(move || request(body, events));
    let mut stdin_open = true;
    let mut text = String::new();
    let mut stop_reason = Value::Null;
    loop {
        match next() {
            Event::Stdin(_) => {}
            Event::StdinClosed => stdin_open = false,
            Event::Sse(event) => {
                if event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta"
                {
                    text.push_str(event["delta"]["text"].as_str().unwrap_or_default());
                }
                if event["type"] == "message_delta" {
                    stop_reason = event["delta"]["stop_reason"].clone();
                }
                let stop = event["type"] == "message_stop";
                emit(
                    &json!({"type": "stream_event", "event": event, "session_id": session_id,
                    "parent_tool_use_id": null}),
                );
                if stop {
                    if scenario == "hang_after_stop" {
                        loop {
                            thread::sleep(Duration::from_secs(3600));
                        }
                    }
                    emit(&json!({"type": "assistant", "session_id": session_id,
                        "message": {"role": "assistant", "model": invocation.model,
                            "content": [{"type": "text", "text": text}]}}));
                    emit(
                        &json!({"type": "result", "subtype": "success", "is_error": false,
                        "num_turns": 1, "stop_reason": stop_reason, "result": text,
                        "session_id": session_id}),
                    );
                    break;
                }
            }
            Event::HttpError(status, message) => {
                emit(
                    &json!({"type": "result", "subtype": "success", "is_error": true,
                    "api_error_status": status, "result": message, "session_id": session_id}),
                );
                break;
            }
            Event::HttpDone => {
                emit(
                    &json!({"type": "result", "subtype": "error_during_execution",
                    "is_error": true, "session_id": session_id}),
                );
                break;
            }
        }
    }
    // Claude Code exits once stdin is closed.
    while stdin_open {
        if let Event::StdinClosed = next() {
            stdin_open = false;
        }
    }
    finish(0)
}

/// The request: the session's messages up to the resume point, then the
/// stdin message, behind the billing and SDK system blocks.
fn request_body(invocation: &Invocation, session: &[Value], user: &Value) -> Value {
    let mut messages = Vec::new();
    for line in &session[..session.len() - 1] {
        if matches!(line["type"].as_str(), Some("user" | "assistant")) {
            let message = &line["message"];
            messages.push(json!({"role": message["role"], "content": message["content"]}));
        }
    }
    messages.push(json!({"role": "user", "content": user["message"]["content"]}));
    let system = std::fs::read_to_string(&invocation.system).unwrap_or_default();
    let max_tokens: u64 = env::var("CLAUDE_CODE_MAX_OUTPUT_TOKENS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(32_000);
    json!({
        "model": invocation.model,
        "max_tokens": max_tokens,
        "stream": true,
        "system": [
            {"type": "text", "text": format!("x-anthropic-billing-header: cc_version={VERSION}.fak; cc_entrypoint=sdk-cli;")},
            {"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
            {"type": "text", "text": system},
        ],
        "messages": messages,
    })
}

/// Makes the one request and sends its events. Only a loopback
/// `http://` base URL is ever contacted.
fn request(body: Value, events: mpsc::Sender<Event>) {
    let base = env::var("ANTHROPIC_BASE_URL").unwrap_or_default();
    let Some(rest) = base.strip_prefix("http://") else {
        fail(
            96,
            "fake claude: refused a base URL that isn't loopback http",
        );
    };
    let (authority, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host);
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        fail(
            96,
            "fake claude: refused a base URL that isn't loopback http",
        );
    }
    let credential = match (
        env::var("ANTHROPIC_API_KEY"),
        env::var("ANTHROPIC_AUTH_TOKEN"),
    ) {
        (Ok(key), _) => format!("x-api-key: {key}\r\n"),
        (_, Ok(token)) => format!("authorization: Bearer {token}\r\n"),
        _ => String::new(),
    };
    let payload = body.to_string();
    let path = format!(
        "/{}",
        format!("{prefix}/v1/messages?beta=true").trim_start_matches('/')
    );
    let head = format!(
        "POST {path} HTTP/1.1\r\nhost: {authority}\r\ncontent-type: application/json\r\n\
         anthropic-version: 2023-06-01\r\nuser-agent: claude-cli/{VERSION} (external, sdk-cli)\r\n\
         {credential}content-length: {}\r\nconnection: close\r\n\r\n",
        payload.len()
    );
    let result = (|| -> io::Result<()> {
        let mut stream = TcpStream::connect(authority)?;
        stream.write_all(head.as_bytes())?;
        stream.write_all(payload.as_bytes())?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .unwrap_or(0);
        let mut chunked = false;
        let mut length = None;
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let header = line.trim_end();
            if header.is_empty() {
                break;
            }
            let (name, value) = header.split_once(':').unwrap_or((header, ""));
            let name = name.trim().to_ascii_lowercase();
            if name == "transfer-encoding" && value.trim().eq_ignore_ascii_case("chunked") {
                chunked = true;
            }
            if name == "content-length" {
                length = value.trim().parse::<usize>().ok();
            }
        }
        if status != 200 {
            let mut body = Vec::new();
            match (chunked, length) {
                (true, _) => read_chunks(&mut reader, |data| body.extend_from_slice(data))?,
                (false, Some(length)) => {
                    body.resize(length, 0);
                    reader.read_exact(&mut body)?;
                }
                (false, None) => {
                    reader.read_to_end(&mut body)?;
                }
            }
            let _ = events.send(Event::HttpError(
                status,
                String::from_utf8_lossy(&body).into(),
            ));
            return Ok(());
        }
        let mut pending = Vec::new();
        read_chunks(&mut reader, |data| {
            pending.extend_from_slice(data);
            while let Some(end) = pending.windows(2).position(|window| window == b"\n\n") {
                let frame: Vec<u8> = pending.drain(..end + 2).collect();
                let text = String::from_utf8_lossy(&frame);
                if let Some(data) = text.lines().find_map(|line| line.strip_prefix("data: "))
                    && let Ok(value) = serde_json::from_str(data)
                {
                    let _ = events.send(Event::Sse(value));
                }
            }
        })
    })();
    let _ = result;
    let _ = events.send(Event::HttpDone);
}

fn read_chunks(reader: &mut impl BufRead, mut each: impl FnMut(&[u8])) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        if size == 0 {
            return Ok(());
        }
        let mut data = vec![0; size];
        reader.read_exact(&mut data)?;
        each(&data);
        line.clear();
        reader.read_line(&mut line)?;
    }
}
