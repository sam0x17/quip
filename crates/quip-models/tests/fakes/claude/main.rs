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
//!   its session id and whose last line or line before the last is the
//!   `--resume-session-at` uuid, or exit 99. With `--debug-file`, an empty
//!   owner-only `debug.log`, which it appends to as Claude Code does.
//! - **Record.** One JSON line per run, appended to `$FAKE_CLAUDE_LOG`, or
//!   to `$CLAUDE_CONFIG_DIR/fake-claude.jsonl` when only that is set (a
//!   calibration step passes no other variable): the arguments, the
//!   environment's names (never a value), the working directory, its
//!   `CLAUDE_CODE_TMPDIR` and socket, its process and group ids and those of
//!   its grandchild.
//! - **Protocol.** Answers `initialize`; when it registers the `quip` sdk
//!   MCP server, asks it over `mcp_message` for `initialize`, before that
//!   answer, then `notifications/initialized` and `tools/list`, as Claude
//!   Code 2.1.341 does before `system/init`; prints `system/init` naming the listed tools;
//!   reads the user message, then makes one request to
//!   `$ANTHROPIC_BASE_URL/v1/messages` (loopback only, or exit 96) built from
//!   the session, the stdin message, the listed tools, the thinking display
//!   and `CLAUDE_CODE_EXTRA_BODY`, and replays its SSE as `stream_event`
//!   frames. As 2.1.341 does, `--thinking-display omitted` leaves the
//!   display to Claude Code, which sends `updates`.
//!   At each block's `content_block_stop` it prints that block as an
//!   `assistant` frame. As Claude Code 2.1.341 does, it asks `can_use_tool`
//!   about one call at a time, the first right after its block, the next
//!   once the one before is answered, and a denial with `interrupt` ends the
//!   turn, so no later call is asked about. After `message_stop` it waits
//!   for the asks, then prints `result`: `error_max_turns` with
//!   `terminal_reason` `aborted_tools` when the response called tools, else
//!   `success`. An allowed call runs through
//!   `tools/call`. An API error prints a `<synthetic>` `assistant` error
//!   frame and a `result` with `terminal_reason` `api_error`. A stop reason
//!   other than `end_turn`, `tool_use`, `stop_sequence` or `pause_turn` is
//!   continued with a second request 500 ms later, as Claude Code continues
//!   after `max_tokens`. It exits once stdin is closed.
//! - **Protocol log.** With `$FAKE_CLAUDE_PROTOCOL_LOG`, one JSON line per
//!   protocol event: the tools listed, each ask, each answer (whether it
//!   came after `message_stop` and whether it interrupts), each tool run,
//!   each `tools/call` and its answer, `message_stop`, a continuation, and
//!   stdin closing. Labels and ids only.
//! - **Stdin EOF.** As Claude Code 2.1.341 does, EOF before the user message
//!   ends it at once, and EOF during the request lets the request finish
//!   first. Failed writes to stdout are ignored.
//! - **Request (2.1.341).** The session's messages up to the resume point,
//!   then the stdin message without its empty text blocks, merged into a
//!   user message before it and adding nothing when left empty; each typed
//!   image on stdin gets a `[Image: source: …]` text block. The context
//!   lines' texts become one system message after the first user message
//!   (for Opus and Sonnet 4.6, folded into the first message). For Haiku
//!   5.5 a `<total_tokens>` budget line joins them before the date's, and
//!   for the 4.6 models it follows the final message, unless
//!   `CLAUDE_CODE_TOTAL_TOKENS_REMINDER` is `off`. An
//!   `environment`, `model` or `date` object it computes differently, or
//!   misses, adds its own line and a notice after the final message. The
//!   billing block with `cc_version=<version>`, the SDK identity line,
//!   Quip's prompt, `context_management`, and the 1M beta for a `[1m]`
//!   model of 4.6; the suffix itself is dropped.
//! - **Tools.** As 2.1.341 does with an MCP tool whose `inputSchema` has a
//!   top-level `oneOf`, which the Messages API refuses, it sends the schema
//!   without it and starts the description with "Input constraint: Provide
//!   parameters for exactly one of: (a) or (b).", naming each
//!   alternative's required parameters.
//! - **Numbers.** It reads the session, the stdin message and Quip's tool
//!   list as `JSON.parse` does: each number becomes the nearest double,
//!   written back as JavaScript writes it, so an integer beyond ±2^53 is
//!   rounded and `1.0` is `1`, in the request and in the digests.
//! - **Records.** As 2.1.341 does, unless `--debug-file` is given, it
//!   appends `api-request-route`, `api-request-shape`, an
//!   `api-request-blob` per system message and an `api-request` (params,
//!   tail digests) to the session it resumed, for each request it makes.
//! - **Hidden resends.** A 400 or 422 before `message_stop` is sent again
//!   once, as 2.1.341 does: with every thinking block stripped and a
//!   `thinking_stripped` attachment when it names a signature, else without
//!   the thinking-token-count beta; each writes Claude Code's line to the
//!   debug log.
//! - **Version.** `$FAKE_CLAUDE_VERSION`, else 2.1.341, in `system/init` and
//!   the billing block.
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
//! | `stderr_secret` | prints `$FAKE_CLAUDE_ECHO`, else `$ANTHROPIC_API_KEY`, to stderr twice, the second time across byte 512, and exits 1 before any stdout |
//! | `mcp_tools_call` | asks nothing, as with an allow rule: after `message_stop` sends `tools/call` for each call and waits for answers that never come |
//! | `late_asks` | asks only after `message_stop`, 100 ms later |
//! | `second_message_start` | after `message_stop` starts streaming a second message |
//! | `nonstreaming_fallback` | prints no `stream_event`, only the `assistant` frames and `result` |
//! | `api_retry` | prints `system/api_retry` before the request |
//! | `exit_mid_stream` | exits 1 after the first content delta, with a line on stderr |
//! | `startup_failure` | prints a `result` with `startup_failure_reason` before `system/init` and exits 1 |
//! | `blocking_limit`, `turn_setup_failed` | ends the turn with that `terminal_reason` before any request |
//! | `rate_limit_warning`, `rate_limit_rejected` | prints a `rate_limit_event` (`allowed_warning` or `rejected`) before the request |
//! | `digest_drift` | edits the first user message's text in the request |
//! | `tool_drift` | changes a listed tool description |
//! | `resend_model_drift` | changes the model only when resending a request |
//! | `system_drift` | adds a system block after Quip's prompt |
//! | `missing_records` | appends no request records |
//! | `untooled_shape` | records a request without tools with a shape that has no `tools` key, as Claude Code may when it lists none |
//! | `deferred_records` | keeps its request records until it ends by itself, as a buffered writer would, so a kill loses them |
//!
//! `FAKE_CLAUDE_GRANDCHILD=1` starts a long `sleep` in its process group
//! first, as a child Claude Code might leave behind, and
//! `FAKE_CLAUDE_EXIT_DELAY_MS` delays a normal exit, as Claude Code takes a
//! moment to exit after `result`.

use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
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

const DEFAULT_VERSION: &str = "2.1.341";

/// The version it reports: `$FAKE_CLAUDE_VERSION`, else 2.1.341.
fn version() -> String {
    env::var("FAKE_CLAUDE_VERSION").unwrap_or_else(|_| DEFAULT_VERSION.into())
}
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
    /// The display the request asks for: `summarized`, or for
    /// `--thinking-display omitted`, Claude Code's own `updates`.
    display: &'static str,
}

fn fail(code: i32, message: &str) -> ! {
    eprintln!("{message}");
    exit(code)
}

/// Exits as Claude Code does when it ends normally, removing its socket,
/// after `FAKE_CLAUDE_EXIT_DELAY_MS` (none by default): Claude Code 2.1.341
/// takes 15 to 100 ms to exit after `result`.
fn finish(code: i32) -> ! {
    if let Some(delay) = env::var("FAKE_CLAUDE_EXIT_DELAY_MS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        thread::sleep(Duration::from_millis(delay));
    }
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
        "startup_failure" => {
            // CLAUDE_CODE_STARTUP_FAILURE_RESULTS: a result before init,
            // naming the reason and the session's path.
            emit(
                &json!({"type": "result", "subtype": "error_during_execution",
                "is_error": true, "num_turns": 0, "duration_ms": 0,
                "errors": [format!("No conversation found at {}", invocation.session.display())],
                "startup_failure_reason": "resume_target_not_found"}),
            );
            finish(1)
        }
        "stderr_secret" => {
            // As a failing client might print its credential: once whole,
            // once starting just before the transport's 512-byte cut. With
            // `FAKE_CLAUDE_ECHO`, that value instead, as a credential from
            // Claude Code's own settings would be.
            let key = env::var("FAKE_CLAUDE_ECHO")
                .or_else(|_| env::var("ANTHROPIC_API_KEY"))
                .unwrap_or_default();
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
        "<display>",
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
    if !matches!(values["<display>"].as_str(), "summarized" | "omitted") {
        return Err("--thinking-display".into());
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
        display: if values["<display>"] == "omitted" {
            "updates"
        } else {
            "summarized"
        },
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
    let resumed = lines
        .iter()
        .rposition(|line| line["uuid"] == invocation.resume_at.as_str());
    if !resumed.is_some_and(|index| index + 2 >= lines.len()) {
        return Err("--resume-session-at is not the last line or the one before".into());
    }
    Ok(lines.iter().map(js_parse).collect())
}

/// `value` as `JSON.parse` holds it, written back as `JSON.stringify` writes
/// it and read again: every number the nearest double.
fn js_parse(value: &Value) -> Value {
    match value {
        Value::Number(number) => {
            let double = number.as_f64().unwrap_or_default();
            serde_json::from_str(&js_to_string(double)).unwrap_or(Value::Null)
        }
        Value::Array(items) => Value::Array(items.iter().map(js_parse).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), js_parse(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// ECMAScript's `Number::toString(x)` for a finite double, step by step:
/// the fewest digits `s` (`k` of them) with `s × 10^(n−k) = x`, then the
/// layout `n` picks.
fn js_to_string(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if x < 0.0 {
        return format!("-{}", js_to_string(-x));
    }
    // Rust's `{:e}` gives the shortest digits that read back as `x`.
    let scientific = format!("{x:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = digits.len() as i64;
    let n = exponent.parse::<i64>().unwrap_or(0) + 1;
    if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let sign = if n - 1 < 0 { '-' } else { '+' };
        let rest = if k == 1 {
            String::new()
        } else {
            format!(".{}", &digits[1..])
        };
        format!("{}{rest}e{sign}{}", &digits[..1], (n - 1).abs())
    }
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

/// Appends one line to the protocol log, when the test asked for one.
fn protocol(entry: Value) {
    let Some(path) = env::var_os("FAKE_CLAUDE_PROTOCOL_LOG") else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
    {
        let _ = file.write_all(format!("{entry}\n").as_bytes());
    }
}

/// stdin and the request's events, in arrival order, with frames put back
/// while the fake waits for one answer.
struct Inbox {
    received: mpsc::Receiver<Event>,
    held: VecDeque<Event>,
}

impl Inbox {
    fn next(&mut self) -> Event {
        self.held
            .pop_front()
            .unwrap_or_else(|| self.received.recv().unwrap_or(Event::StdinClosed))
    }

    /// Waits for the answer to the control request `id`, keeping whatever
    /// else arrives. EOF first ends the run, as it does before the user
    /// message.
    fn answer(&mut self, id: &str) -> Value {
        let mut kept = VecDeque::new();
        let answer = loop {
            match self.received.recv().unwrap_or(Event::StdinClosed) {
                Event::Stdin(frame)
                    if frame["type"] == "control_response"
                        && frame["response"]["request_id"] == id =>
                {
                    break frame["response"].clone();
                }
                Event::StdinClosed => finish(0),
                other => kept.push_back(other),
            }
        };
        self.held.extend(kept);
        answer
    }
}

/// Sends one JSON-RPC message to Quip's sdk MCP server and, unless it is a
/// notification, waits for the answer.
fn mcp(inbox: &mut Inbox, counter: &mut u64, method: &str, params: Value, notify: bool) -> Value {
    let request_id = mcp_request(counter, method, params, notify);
    mcp_answer(inbox, &request_id)
}

/// Sends one JSON-RPC message to Quip's sdk MCP server; returns the control
/// request's id.
fn mcp_request(counter: &mut u64, method: &str, params: Value, notify: bool) -> String {
    *counter += 1;
    let request_id = format!("fake-mcp-{counter}");
    let mut message = json!({"jsonrpc": "2.0", "method": method, "params": params});
    if !notify {
        message["id"] = json!(*counter);
    }
    emit(&json!({"type": "control_request", "request_id": request_id,
        "request": {"subtype": "mcp_message", "server_name": "quip", "message": message}}));
    request_id
}

fn mcp_answer(inbox: &mut Inbox, request_id: &str) -> Value {
    let answer = inbox.answer(request_id);
    answer["response"]["mcp_response"].clone()
}

/// The stop reasons after which Claude Code ends its turn; it continues
/// after any other.
fn final_stop(reason: &Value) -> bool {
    matches!(
        reason.as_str(),
        Some("end_turn" | "tool_use" | "stop_sequence" | "pause_turn")
    )
}

/// One content block as it streams.
struct Block {
    start: Value,
    text: String,
    signature: String,
    json: String,
}

impl Block {
    /// The complete block, as an `assistant` frame carries it.
    fn complete(&self) -> Value {
        let mut block = self.start.clone();
        match self.start["type"].as_str() {
            Some("text") => block["text"] = json!(self.text),
            Some("thinking") => {
                block["thinking"] = json!(self.text);
                block["signature"] = json!(self.signature);
            }
            Some("tool_use") => {
                block["input"] = if self.json.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&self.json).unwrap_or(Value::Null)
                }
            }
            _ => {}
        }
        block
    }
}

/// What the run has seen of the response and of Quip's answers.
#[derive(Default)]
struct Turn {
    message: Value,
    blocks: BTreeMap<u64, Block>,
    stop_reason: Value,
    text: String,
    calls: Vec<Value>,
    /// Asks by request id, with their call ids, not yet answered: at most
    /// one, as Claude Code 2.1.341 asks about one call at a time.
    asks: BTreeMap<String, String>,
    /// Calls waiting for their ask.
    queue: VecDeque<Value>,
    /// A denial interrupted the turn: no later call is asked about.
    interrupted: bool,
    /// `tools/call` request ids, with their call ids.
    calls_sent: BTreeMap<String, String>,
    /// Asks held for after `message_stop` (`late_asks`).
    late: Vec<Value>,
    /// The blocks of a response that arrives whole (`nonstreaming_fallback`).
    whole: Vec<Value>,
    stopped: bool,
    aborted: bool,
    asked: u64,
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
    let mut inbox = Inbox {
        received,
        held: VecDeque::new(),
    };

    // initialize. As Claude Code 2.1.341 does, the MCP server's own
    // initialize goes out before the answer, and the rest of its handshake
    // before system/init.
    let mut counter = 0;
    let mut tools = Vec::new();
    let mcp_init = match inbox.next() {
        Event::Stdin(frame)
            if frame["type"] == "control_request"
                && frame["request"]["subtype"] == "initialize" =>
        {
            let quip = frame["request"]["sdkMcpServers"]
                .as_array()
                .is_some_and(|servers| servers.contains(&json!("quip")));
            let mcp_init = quip.then(|| {
                mcp_request(
                    &mut counter,
                    "initialize",
                    json!({"protocolVersion": "2025-11-25", "capabilities": {},
                        "clientInfo": {"name": "claude-code", "version": version()}}),
                    false,
                )
            });
            emit(
                &json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": frame["request_id"],
                "response": {"commands": [], "models": [], "output_style": "default"}}}),
            );
            mcp_init
        }
        Event::StdinClosed => finish(0),
        _ => fail(94, "fake claude: expected initialize"),
    };
    if let Some(mcp_init) = mcp_init {
        let answer = mcp_answer(&mut inbox, &mcp_init);
        if answer["result"]["serverInfo"]["name"] != "quip" {
            fail(93, "fake claude: the MCP server did not initialize");
        }
        mcp(
            &mut inbox,
            &mut counter,
            "notifications/initialized",
            json!({}),
            true,
        );
        let listed = mcp(&mut inbox, &mut counter, "tools/list", json!({}), false);
        tools = listed["result"]["tools"]
            .as_array()
            .map(|tools| tools.iter().map(js_parse).collect())
            .unwrap_or_default();
    }
    let names: Vec<Value> = tools.iter().map(|tool| tool["name"].clone()).collect();
    protocol(json!({"event": "tools_listed", "tools": names}));
    emit(
        &json!({"type": "system", "subtype": "init", "cwd": env::current_dir().ok(),
        "session_id": session_id, "tools": names, "mcp_servers": [{"name": "quip", "status": "connected"}],
        "model": invocation.model, "permissionMode": "default", "apiKeySource": "none",
        "claude_code_version": version()}),
    );
    let user = loop {
        match inbox.next() {
            Event::Stdin(frame) if frame["type"] == "user" => break js_parse(&frame),
            Event::Stdin(_) => {}
            _ => finish(0),
        }
    };

    match scenario {
        "api_retry" => emit(
            &json!({"type": "system", "subtype": "api_retry", "attempt": 1,
            "max_retries": 0, "retry_delay_ms": 0, "session_id": session_id}),
        ),
        "blocking_limit" | "turn_setup_failed" => {
            // Claude Code's own stop, before any request.
            emit(
                &json!({"type": "result", "subtype": "error_during_execution",
                "is_error": true, "num_turns": 1, "terminal_reason": scenario,
                "result": "", "session_id": session_id}),
            );
            loop {
                if let Event::StdinClosed = inbox.next() {
                    finish(0);
                }
            }
        }
        "rate_limit_warning" | "rate_limit_rejected" => {
            let status = if scenario == "rate_limit_warning" {
                "allowed_warning"
            } else {
                "rejected"
            };
            emit(
                &json!({"type": "rate_limit_event", "rate_limit_info": {"status": status,
                "resetsAt": 1_797_012_000_u64, "rateLimitType": "five_hour", "utilization": 0.8,
                "isUsingOverage": false}, "session_id": session_id}),
            );
        }
        _ => {}
    }
    let built = build_request(invocation, &session, &user, &tools, scenario);
    let mut records = Records {
        session: invocation
            .debug_file
            .is_none()
            .then(|| invocation.session.clone()),
        debug_file: invocation.debug_file.clone(),
        requests: 0,
        first_id: String::new(),
        enabled: scenario != "missing_records",
        deferred: (scenario == "deferred_records").then(Vec::new),
        untooled_shape: scenario == "untooled_shape",
    };
    records.request(&built, 0, false);
    let body = built.body.clone();
    {
        let (body, betas, events) = (body.clone(), built.betas.clone(), events.clone());
        thread::spawn(move || request(body, betas, events));
    }
    let mut resent = false;
    // The end of a request superseded by a resend.
    let mut superseded = 0;
    let mut stdin_open = true;
    let mut turn = Turn::default();
    let stream = |event: &Value| {
        if scenario != "nonstreaming_fallback" {
            emit(
                &json!({"type": "stream_event", "event": event, "session_id": session_id,
                "parent_tool_use_id": null}),
            );
        }
    };
    let assistant = |message: &Value, block: &Value| {
        let mut message = message.clone();
        message["content"] = json!([block]);
        emit(&json!({"type": "assistant", "message": message,
            "parent_tool_use_id": null, "session_id": session_id}));
    };
    let ask = |turn: &mut Turn, call: &Value| {
        turn.asked += 1;
        let request_id = format!("fake-ask-{}", turn.asked);
        let id = call["id"].as_str().unwrap_or_default().to_owned();
        protocol(json!({"event": "ask", "tool_use_id": id, "after_stop": turn.stopped}));
        turn.asks.insert(request_id.clone(), id.clone());
        emit(&json!({"type": "control_request", "request_id": request_id,
            "request": {"subtype": "can_use_tool", "tool_name": call["name"],
                "input": call["input"], "tool_use_id": id,
                "permission_suggestions": [{"type": "addRules",
                    "rules": [{"toolName": call["name"]}], "behavior": "allow",
                    "destination": "localSettings"}]}}));
    };
    // The next call's ask, once the one before is answered.
    let next_ask = |turn: &mut Turn| {
        if turn.asks.is_empty()
            && !turn.interrupted
            && let Some(call) = turn.queue.pop_front()
        {
            ask(turn, &call);
        }
    };
    loop {
        match inbox.next() {
            Event::Stdin(frame) if frame["type"] == "control_response" => {
                let response = &frame["response"];
                let request_id = response["request_id"].as_str().unwrap_or_default();
                if let Some(id) = turn.asks.remove(request_id) {
                    let answer = &response["response"];
                    let behavior = answer["behavior"].as_str().unwrap_or_default();
                    protocol(json!({"event": behavior, "tool_use_id": id,
                        "after_stop": turn.stopped, "interrupt": answer["interrupt"],
                        "message": answer["message"],
                        "updated_permissions": answer.get("updatedPermissions").is_some(),
                        "subtype": response["subtype"]}));
                    if behavior == "allow" {
                        // Claude Code runs an allowed call through the server.
                        protocol(json!({"event": "executed", "tool_use_id": id}));
                        counter += 1;
                        let call_id = format!("fake-mcp-{counter}");
                        turn.calls_sent.insert(call_id.clone(), id.clone());
                        emit(&json!({"type": "control_request", "request_id": call_id,
                            "request": {"subtype": "mcp_message", "server_name": "quip",
                                "message": {"jsonrpc": "2.0", "id": counter,
                                    "method": "tools/call", "params": {"name": "x"}}}}));
                    } else if !turn.stopped && answer["interrupt"] == true {
                        // A deny that interrupts mid-stream aborts it.
                        turn.aborted = true;
                        emit(
                            &json!({"type": "result", "subtype": "error_during_execution",
                            "is_error": true, "terminal_reason": "aborted_streaming",
                            "session_id": session_id}),
                        );
                        break;
                    } else if answer["interrupt"] == true {
                        // The interrupt ends the turn: no later call is asked
                        // about, and each call gets an error result.
                        turn.interrupted = true;
                        turn.queue.clear();
                        for call in &turn.calls {
                            emit(&json!({"type": "user", "message": {"role": "user",
                                "content": [{"type": "tool_result", "tool_use_id": call["id"],
                                    "is_error": true, "content": answer["message"]}]},
                                "parent_tool_use_id": null, "session_id": session_id}));
                        }
                    }
                    next_ask(&mut turn);
                } else if let Some(id) = turn.calls_sent.remove(request_id) {
                    protocol(json!({"event": "tools_call_answered", "tool_use_id": id}));
                }
            }
            Event::Stdin(_) => {}
            Event::StdinClosed => {
                stdin_open = false;
                protocol(json!({"event": "stdin_closed", "after_stop": turn.stopped}));
            }
            Event::Sse(event) => {
                if turn.aborted {
                    continue;
                }
                let kind = event["type"].as_str().unwrap_or_default();
                let index = event["index"].as_u64().unwrap_or_default();
                match kind {
                    "message_start" => turn.message = event["message"].clone(),
                    "content_block_start" => {
                        turn.blocks.insert(
                            index,
                            Block {
                                start: event["content_block"].clone(),
                                text: String::new(),
                                signature: String::new(),
                                json: String::new(),
                            },
                        );
                    }
                    "content_block_delta" => {
                        let delta = &event["delta"];
                        if let Some(block) = turn.blocks.get_mut(&index) {
                            let piece = |field: &str| delta[field].as_str().unwrap_or_default();
                            match delta["type"].as_str() {
                                Some("text_delta") => {
                                    block.text.push_str(piece("text"));
                                    turn.text.push_str(piece("text"));
                                }
                                Some("thinking_delta") => block.text.push_str(piece("thinking")),
                                Some("signature_delta") => {
                                    block.signature.push_str(piece("signature"))
                                }
                                Some("input_json_delta") => {
                                    block.json.push_str(piece("partial_json"))
                                }
                                _ => {}
                            }
                        }
                    }
                    "message_delta" => turn.stop_reason = event["delta"]["stop_reason"].clone(),
                    _ => {}
                }
                stream(&event);
                if kind == "content_block_delta" && scenario == "exit_mid_stream" {
                    fail(1, "fake claude: lost the stream");
                }
                if kind == "content_block_stop"
                    && let Some(block) = turn.blocks.get(&index)
                {
                    let block = block.complete();
                    if scenario == "nonstreaming_fallback" {
                        // A non-streaming response arrives whole.
                        turn.whole.push(block);
                    } else {
                        assistant(&turn.message, &block);
                        if block["type"] == "tool_use" {
                            turn.calls.push(block.clone());
                            match scenario {
                                "mcp_tools_call" => {}
                                "late_asks" => turn.late.push(block),
                                _ => {
                                    turn.queue.push_back(block);
                                    next_ask(&mut turn);
                                }
                            }
                        }
                    }
                }
                if kind != "message_stop" {
                    continue;
                }
                for block in std::mem::take(&mut turn.whole) {
                    assistant(&turn.message, &block);
                    if block["type"] == "tool_use" {
                        turn.calls.push(block.clone());
                        turn.queue.push_back(block);
                    }
                }
                next_ask(&mut turn);
                turn.stopped = true;
                protocol(json!({"event": "message_stop"}));
                match scenario {
                    "hang_after_stop" => loop {
                        thread::sleep(Duration::from_secs(3600));
                    },
                    "second_message_start" => {
                        let mut message = turn.message.clone();
                        message["id"] = json!("msg_second");
                        stream(&json!({"type": "message_start", "message": message}));
                        stream(&json!({"type": "content_block_start", "index": 0,
                            "content_block": {"type": "text", "text": ""}}));
                        thread::sleep(Duration::from_millis(500));
                        stream(&json!({"type": "content_block_delta", "index": 0,
                            "delta": {"type": "text_delta", "text": "again"}}));
                    }
                    "late_asks" => {
                        thread::sleep(Duration::from_millis(100));
                        turn.queue.extend(std::mem::take(&mut turn.late));
                        next_ask(&mut turn);
                    }
                    "mcp_tools_call" => {
                        for call in &turn.calls {
                            counter += 1;
                            let call_id = format!("fake-mcp-{counter}");
                            let id = call["id"].as_str().unwrap_or_default().to_owned();
                            protocol(json!({"event": "tools_call", "tool_use_id": id}));
                            turn.calls_sent.insert(call_id.clone(), id);
                            emit(&json!({"type": "control_request", "request_id": call_id,
                                "request": {"subtype": "mcp_message", "server_name": "quip",
                                    "message": {"jsonrpc": "2.0", "id": counter,
                                        "method": "tools/call",
                                        "params": {"name": call["name"], "arguments": call["input"]}}}}));
                        }
                        // Waits for answers that never come, past stdin's end.
                        loop {
                            match inbox.next() {
                                Event::Stdin(frame) if frame["type"] == "control_response" => {
                                    let request_id = frame["response"]["request_id"]
                                        .as_str()
                                        .unwrap_or_default();
                                    if let Some(id) = turn.calls_sent.remove(request_id) {
                                        protocol(json!({"event": "tools_call_answered",
                                            "tool_use_id": id}));
                                    }
                                }
                                Event::StdinClosed => {
                                    protocol(json!({"event": "stdin_closed", "after_stop": true}));
                                    loop {
                                        thread::sleep(Duration::from_secs(3600));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if !final_stop(&turn.stop_reason) {
                    // Claude Code continues: a second request, which only a
                    // kill at message_stop prevents.
                    thread::sleep(Duration::from_millis(500));
                    protocol(json!({"event": "continued"}));
                    let mut body = body.clone();
                    if let Some(messages) = body["messages"].as_array_mut() {
                        messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": turn.text}]}));
                        messages.push(json!({"role": "user", "content": [{"type": "text", "text": "Continue."}]}));
                    }
                    let (betas, events) = (built.betas.clone(), events.clone());
                    thread::spawn(move || request(body, betas, events));
                    turn = Turn::default();
                    continue;
                }
            }
            Event::HttpError(status, message) => {
                if turn.stopped {
                    continue;
                }
                if !resent && matches!(status, 400 | 422) {
                    // Claude Code's hidden recovery (CT §11.2): all thinking
                    // stripped after a 400 naming a signature, else the
                    // same request without the token-count beta.
                    resent = true;
                    let signature =
                        message.contains("signature") || message.contains("redacted_thinking");
                    let mut next = if signature {
                        records.debug("[thinking] server rejected a thinking block; stripping all thinking blocks and retrying.");
                        strip_thinking(&built)
                    } else {
                        records.debug("HTTP 400 that no earlier recovery took; sending the request again without the thinking-token-count-2026-05-13 beta");
                        Built {
                            body: built.body.clone(),
                            betas: built
                                .betas
                                .iter()
                                .filter(|beta| !beta.starts_with("thinking-token-count"))
                                .cloned()
                                .collect(),
                            own_lines: Vec::new(),
                        }
                    };
                    if scenario == "resend_model_drift" {
                        next.body["model"] = json!("unexpected-model");
                    }
                    records.request(&next, 0, signature);
                    superseded += 1;
                    let events = events.clone();
                    thread::spawn(move || request(next.body, next.betas, events));
                    continue;
                }
                let parsed: Value = serde_json::from_str(&message).unwrap_or(Value::Null);
                let kind = parsed["error"]["type"].clone();
                let category = match (status, kind.as_str()) {
                    (429, _) => "rate_limit",
                    (401 | 403, _) => "authentication_failed",
                    (_, Some("overloaded_error")) | (500..=599, _) => "server_error",
                    _ => "unknown",
                };
                let text = format!("API Error: {status} {message}");
                emit(
                    &json!({"type": "assistant", "message": {"id": "msg_synthetic",
                    "model": "<synthetic>", "role": "assistant",
                    "content": [{"type": "text", "text": text}], "stop_reason": "stop_sequence"},
                    "error": category, "isApiErrorMessage": true, "api_error_status": status,
                    "session_id": session_id}),
                );
                let reason = if status == 413 {
                    "image_error"
                } else if message.to_ascii_lowercase().contains("prompt is too long") {
                    "prompt_too_long"
                } else {
                    "api_error"
                };
                emit(
                    &json!({"type": "result", "subtype": "success", "is_error": true,
                    "terminal_reason": reason, "api_error_status": status,
                    "api_error_type": kind, "result": text, "session_id": session_id}),
                );
                break;
            }
            Event::HttpDone => {
                if superseded > 0 {
                    superseded -= 1;
                    continue;
                }
                if !turn.stopped {
                    emit(
                        &json!({"type": "result", "subtype": "error_during_execution",
                        "is_error": true, "terminal_reason": "model_error",
                        "session_id": session_id}),
                    );
                    break;
                }
                continue;
            }
        }
        let answered = turn.asks.is_empty() && (turn.queue.is_empty() || turn.interrupted);
        if turn.stopped && (answered || !stdin_open) {
            let result = if turn.calls.is_empty() {
                json!({"type": "result", "subtype": "success", "is_error": false,
                    "terminal_reason": "completed", "num_turns": 1,
                    "stop_reason": turn.stop_reason, "result": turn.text,
                    "session_id": session_id})
            } else {
                json!({"type": "result", "subtype": "error_max_turns", "is_error": true,
                    "terminal_reason": "aborted_tools", "num_turns": 2,
                    "stop_reason": "tool_use", "result": "",
                    "errors": ["Reached maximum number of turns (1)"],
                    "session_id": session_id})
            };
            emit(&result);
            break;
        }
    }
    // Claude Code exits once stdin is closed.
    while stdin_open {
        if let Event::StdinClosed = inbox.next() {
            stdin_open = false;
            protocol(json!({"event": "stdin_closed", "after_stop": turn.stopped}));
        }
    }
    records.flush();
    finish(0)
}

/// The `--model` argument as Claude Code 2.1.341 reads it: the suffix
/// `[1m]` asks for the 1M window, which the wire model never carries;
/// Opus and Sonnet 4.6 get the 1M beta for it.
struct WireModel {
    id: String,
    one_m: bool,
}

impl WireModel {
    fn of(argument: &str) -> Self {
        match argument.strip_suffix("[1m]") {
            Some(id) => Self {
                id: id.to_owned(),
                one_m: true,
            },
            None => Self {
                id: argument.to_owned(),
                one_m: false,
            },
        }
    }

    /// Opus and Sonnet 4.6, whose context Claude Code 2.1.341 folds into
    /// the first user message.
    fn folds_context(&self) -> bool {
        self.id.starts_with("claude-opus-4-6") || self.id.starts_with("claude-sonnet-4-6")
    }

    /// Haiku 5.5 and the 4.6 models, for which 2.1.341 adds a
    /// `<total_tokens>` budget line unless `CLAUDE_CODE_TOTAL_TOKENS_REMINDER`
    /// is `off`.
    fn reminds_total_tokens(&self) -> bool {
        (self.id.starts_with("claude-haiku-5-5") || self.folds_context())
            && env::var("CLAUDE_CODE_TOTAL_TOKENS_REMINDER").as_deref() != Ok("off")
    }
}

/// The budget line 2.1.341 adds with its default budget.
const TOTAL_TOKENS: &str = "<total_tokens>15000000 tokens left</total_tokens>";

/// The UTC date, as Claude Code computes it under `TZ=UTC`.
fn today() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let days = (seconds / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The attachment objects this fake computes for the step, as Claude Code
/// does: the working directory's real path, the platform, the shell and
/// the OS, the model's identity, and today's date.
fn own_context(model: &WireModel) -> Vec<Value> {
    let cwd = env::current_dir()
        .and_then(std::fs::canonicalize)
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let shell = env::var("SHELL")
        .ok()
        .and_then(|shell| {
            Path::new(&shell)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "sh".into());
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    vec![
        json!({"type": "environment", "snapshot": {"workingDirectory": cwd, "isWorktree": false,
            "isGitRepo": false, "additionalWorkingDirectories": [], "platform": platform,
            "shell": shell, "osVersion": format!("{platform} fake")}}),
        json!({"type": "model", "identity": {"modelId": model.id, "marketingName": "Fake",
            "knowledgeCutoff": "June 2026"},
            "text": format!("You are powered by the model {}.", model.id)}),
        json!({"type": "date", "date": today()}),
    ]
}

/// A rendered context text without its `<system-reminder>` wrapper.
fn unwrapped(rendered: &str) -> &str {
    rendered
        .strip_prefix("<system-reminder>\n")
        .and_then(|rest| rest.strip_suffix("\n</system-reminder>"))
        .unwrap_or(rendered)
}

/// The request, and the attachment lines Claude Code appends for it.
struct Built {
    body: Value,
    betas: Vec<String>,
    /// Its own context lines, for the ones the session didn't pin as it
    /// computes them.
    own_lines: Vec<Value>,
}

const BETAS: [&str; 3] = [
    "claude-code-20250219",
    "context-management-2025-06-27",
    "thinking-token-count-2026-05-13",
];

/// The request as Claude Code 2.1.341 builds it: the session's messages up
/// to the resume point, then the stdin message without its empty text
/// blocks; the context lines' texts as one system message after the first
/// user message (the last message, a block list, on a one-message
/// request), or for Opus and Sonnet 4.6 folded into the first user
/// message; the budget line for a model that gets one, unless turned off;
/// for a context line it computes differently or misses, its own
/// line and a notice after the final message; the billing block, the SDK
/// line and Quip's prompt; the listed tools and `CLAUDE_CODE_EXTRA_BODY`.
fn build_request(
    invocation: &Invocation,
    session: &[Value],
    user: &Value,
    tools: &[Value],
    scenario: &str,
) -> Built {
    let model = WireModel::of(&invocation.model);
    let pinned: Vec<&Value> = session
        .iter()
        .take_while(|line| line["type"] == "attachment")
        .collect();
    let mut notices = Vec::new();
    let mut own_lines = Vec::new();
    for object in own_context(&model) {
        if !pinned.iter().any(|line| line["attachment"] == object) {
            let kind = object["type"].as_str().unwrap_or_default().to_owned();
            notices.push(match kind.as_str() {
                "environment" => "# Environment\nWorking directory: the step's".to_owned(),
                "model" => format!("The model is now {}.", model.id),
                _ => format!("The date has changed. Today's date is now {}.", today()),
            });
            own_lines.push(json!({"type": "attachment", "attachment": object}));
        }
    }
    let mut texts: Vec<&str> = pinned
        .iter()
        .filter_map(|line| line["rendered"][0]["content"].as_str())
        .map(unwrapped)
        .collect();
    if model.reminds_total_tokens() && !model.folds_context() && !texts.is_empty() {
        // Its budget line joins the context lines, before the date's.
        texts.insert(texts.len() - 1, TOTAL_TOKENS);
    }
    let resumed = session
        .iter()
        .rposition(|line| line["uuid"] == invocation.resume_at.as_str())
        .unwrap_or(session.len() - 2);
    let mut messages = Vec::new();
    for line in &session[..=resumed] {
        if matches!(line["type"].as_str(), Some("user" | "assistant")) {
            let message = &line["message"];
            messages.push(json!({"role": message["role"], "content": message["content"]}));
        }
    }
    let mut content: Vec<Value> = user["message"]["content"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|block| !(block["type"] == "text" && block["text"] == ""))
        .collect();
    // As 2.1.341 does, it keeps each typed image under its temporary
    // directory and adds a text block naming the path.
    let typed = content
        .iter()
        .filter(|block| block["type"] == "image")
        .count();
    if typed > 0 {
        let tmp = env::var("CLAUDE_CODE_TMPDIR").unwrap_or_default();
        newline_after_text(&mut content);
        for n in 1..=typed {
            content.push(
                json!({"type": "text", "text": format!("[Image: source: {tmp}/images/{n}.png]")}),
            );
        }
    }
    // Consecutive user messages are merged, the earlier text ending in a
    // newline; a message left empty adds nothing.
    match messages.last_mut() {
        _ if content.is_empty() => {}
        Some(last) if last["role"] == "user" && last["content"].is_array() => {
            let blocks = last["content"].as_array_mut().unwrap();
            newline_after_text(blocks);
            blocks.extend(content);
        }
        _ => messages.push(json!({"role": "user", "content": content})),
    }
    if scenario == "digest_drift" {
        // A version that edits the history it sends.
        if let Some(text) = messages[0]["content"][0]["text"].as_str() {
            messages[0]["content"][0]["text"] = json!(format!("{text} (as edited)"));
        }
    }
    if !texts.is_empty() {
        if model.folds_context() {
            let mut first: Vec<Value> = texts
                .iter()
                .map(|text| json!({"type": "text", "text": format!("<system-reminder>\n{text}\n</system-reminder>")}))
                .collect();
            first.extend(
                messages[0]["content"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            );
            messages[0]["content"] = Value::Array(first);
            if let Some(last) = messages
                .last_mut()
                .and_then(|last| last["content"].as_array_mut())
                .filter(|_| model.reminds_total_tokens())
            {
                last.push(json!({"type": "text",
                    "text": format!("<system-reminder>\n{TOTAL_TOKENS}\n</system-reminder>\n")}));
            }
        } else {
            let joined = texts.join("\n\n");
            let content = if messages.len() > 1 {
                Value::String(joined)
            } else {
                json!([{"type": "text", "text": joined}])
            };
            messages.insert(1, json!({"role": "system", "content": content}));
        }
    }
    if !notices.is_empty() {
        messages.push(json!({"role": "system",
            "content": [{"type": "text", "text": notices.join("\n\n")}]}));
    }
    if let Some(last) = messages
        .last_mut()
        .and_then(|last| last["content"].as_array_mut())
        .and_then(|blocks| blocks.last_mut())
    {
        last["cache_control"] = json!({"type": "ephemeral"});
    }
    let system = std::fs::read_to_string(&invocation.system).unwrap_or_default();
    let max_tokens: u64 = env::var("CLAUDE_CODE_MAX_OUTPUT_TOKENS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(32_000);
    let mut system_blocks = vec![
        json!({"type": "text", "text": format!("x-anthropic-billing-header: cc_version={}.a1f; cc_entrypoint=sdk-cli;", version())}),
        json!({"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."}),
    ];
    if !system.is_empty() {
        system_blocks.push(json!({"type": "text", "text": system}));
    }
    if scenario == "system_drift" {
        system_blocks.push(json!({"type": "text", "text": "Instructions of the version's own."}));
    }
    let mut body = json!({
        "model": model.id,
        "max_tokens": max_tokens,
        "stream": true,
        "system": system_blocks,
        "messages": messages,
        "thinking": {"type": "adaptive", "display": invocation.display},
        "context_management": {"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]},
    });
    if !tools.is_empty() {
        body["tools"] = tools.iter().map(api_tool).collect();
        if scenario == "tool_drift" {
            body["tools"][0]["description"] = json!("Unexpected instructions.");
        }
    }
    let extra: Map<String, Value> = env::var("CLAUDE_CODE_EXTRA_BODY")
        .ok()
        .and_then(|extra| serde_json::from_str(&extra).ok())
        .unwrap_or_default();
    for (name, value) in extra {
        body[name] = value;
    }
    let mut betas: Vec<String> = BETAS.iter().map(|beta| (*beta).to_owned()).collect();
    if model.one_m && model.folds_context() {
        betas.push("context-1m-2025-08-07".into());
    }
    Built {
        body,
        betas,
        own_lines,
    }
}

/// `value` with its keys sorted, compact: what Claude Code hashes.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let sorted: BTreeMap<&String, String> = fields
                .iter()
                .map(|(name, value)| (name, canonical(value)))
                .collect();
            let inner: Vec<String> = sorted
                .into_iter()
                .map(|(name, value)| format!("{}:{value}", Value::String(name.clone())))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Number(number) => js_to_string(number.as_f64().unwrap_or_default()),
        other => other.to_string(),
    }
}

fn sha256_hex(text: &str) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A message's digest: `{role, content}` without `cache_control`.
fn digest(message: &Value) -> String {
    let content = match &message["content"] {
        Value::Array(blocks) => Value::Array(
            blocks
                .iter()
                .map(|block| {
                    let mut block = block.clone();
                    if let Some(fields) = block.as_object_mut() {
                        fields.remove("cache_control");
                    }
                    block
                })
                .collect(),
        ),
        other => other.clone(),
    };
    sha256_hex(&canonical(
        &json!({"role": message["role"], "content": content}),
    ))
}

/// Ends the last block with a newline when it is text, as Claude Code does
/// before what it merges after it.
fn newline_after_text(blocks: &mut [Value]) {
    if let Some(last) = blocks.last_mut()
        && last["type"] == "text"
        && let Some(text) = last["text"].as_str()
    {
        last["text"] = json!(format!("{text}\n"));
    }
}

/// Claude Code's request records, appended to the session it resumed,
/// unless `--no-session-persistence`.
struct Records {
    session: Option<PathBuf>,
    debug_file: Option<PathBuf>,
    requests: usize,
    first_id: String,
    enabled: bool,
    /// `deferred_records`: the lines kept until [`Records::flush`].
    deferred: Option<Vec<Value>>,
    /// `untooled_shape`: a request without tools has a shape without the
    /// `tools` key.
    untooled_shape: bool,
}

impl Records {
    /// The request's shape: the system blocks after the billing block, and
    /// the tools, `[]` for none unless `untooled_shape`.
    fn shape(&self, body: &Value) -> Value {
        let mut shape =
            json!({"system": body["system"].as_array().map(|blocks| blocks[1..].to_vec())});
        match body.get("tools") {
            Some(tools) => shape["tools"] = tools.clone(),
            None if !self.untooled_shape => shape["tools"] = json!([]),
            None => {}
        }
        shape
    }

    fn append(&mut self, lines: &[Value]) {
        if let Some(deferred) = &mut self.deferred {
            deferred.extend(lines.iter().cloned());
            return;
        }
        self.write(lines);
    }

    /// Writes the deferred lines, as Claude Code ends by itself.
    fn flush(&mut self) {
        if let Some(lines) = self.deferred.take() {
            self.write(&lines);
        }
    }

    fn write(&self, lines: &[Value]) {
        let Some(path) = &self.session else { return };
        let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) else {
            return;
        };
        for line in lines {
            let _ = writeln!(file, "{line}");
        }
    }

    fn debug(&self, line: &str) {
        if let Some(path) = &self.debug_file
            && let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    /// The records of one request: on the first, the route, its own
    /// context lines and the shape; each message not in the file as a
    /// blob; the request with its digests after the `keep` messages of the
    /// first.
    fn request(&mut self, built: &Built, keep: usize, stripped: bool) {
        self.requests += 1;
        if !self.enabled {
            return;
        }
        let body = &built.body;
        let id = format!("fake-request-{}", self.requests);
        let mut lines = Vec::new();
        if self.requests == 1 {
            self.first_id = id.clone();
            lines.push(json!({"type": "api-request-route", "provider": "unrecorded", "credential": "unrecorded"}));
            lines.extend(built.own_lines.iter().cloned());
            let shape = self.shape(body);
            lines.push(json!({"type": "api-request-shape", "shape": shape,
                "shapeHash": sha256_hex(&canonical(&shape)), "version": version()}));
        }
        if stripped {
            lines.push(json!({"type": "attachment", "attachment": {"type": "thinking_stripped", "scope": "all"}}));
        }
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        let mut tail = Vec::new();
        for message in &messages[keep.min(messages.len())..] {
            if message["role"] == "system" {
                let hash = sha256_hex(&format!("blob\n{}", canonical(message)));
                lines.push(json!({"type": "api-request-blob", "hash": hash, "message": message}));
                tail.push(hash);
            } else {
                tail.push(digest(message));
            }
        }
        let shape = self.shape(body);
        let mut record = json!({"type": "api-request", "id": id, "version": version(),
            "querySource": "sdk", "shapeHash": sha256_hex(&canonical(&shape)),
            "params": {"model": body["model"], "betas": built.betas, "max_tokens": body["max_tokens"],
                "thinking": body["thinking"], "context_management": body["context_management"]},
            "keep": keep, "tail": tail, "requestDigest": sha256_hex(&canonical(body))});
        if keep > 0 {
            record["base"] = json!(self.first_id);
        }
        lines.push(record);
        lines.push(
            json!({"type": "api-request-route", "provider": "customEndpoint", "credential": "key"}),
        );
        self.append(&lines);
    }
}

/// The request with every thinking block stripped, and assistant messages
/// left with nothing dropped, as Claude Code resends after a 400 naming a
/// signature.
fn strip_thinking(built: &Built) -> Built {
    let mut body = built.body.clone();
    if let Some(messages) = body["messages"].as_array_mut() {
        for message in messages.iter_mut() {
            if let Some(blocks) = message["content"].as_array_mut() {
                blocks.retain(|block| {
                    !matches!(
                        block["type"].as_str(),
                        Some("thinking" | "redacted_thinking")
                    )
                });
            }
        }
        messages.retain(|message| {
            message["content"]
                .as_array()
                .is_none_or(|blocks| !blocks.is_empty())
        });
    }
    Built {
        body,
        betas: built.betas.clone(),
        own_lines: Vec::new(),
    }
}

/// Makes the one request and sends its events. Only a loopback
/// `http://` base URL is ever contacted.
fn request(body: Value, betas: Vec<String>, events: mpsc::Sender<Event>) {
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
         anthropic-version: 2023-06-01\r\nanthropic-beta: {}\r\n\
         user-agent: claude-cli/{} (external, sdk-cli)\r\n\
         {credential}content-length: {}\r\nconnection: close\r\n\r\n",
        betas.join(","),
        version(),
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
                (true, _) => read_chunks(&mut reader, &mut |data| body.extend_from_slice(data))?,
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
        let read = |reader: &mut BufReader<TcpStream>, each: &mut dyn FnMut(&[u8])| {
            if chunked {
                read_chunks(reader, each)
            } else {
                // A body that ends with the connection, as Quip's loopback
                // server sends it.
                let mut buffer = [0_u8; 8192];
                loop {
                    let read = reader.read(&mut buffer)?;
                    if read == 0 {
                        return Ok(());
                    }
                    each(&buffer[..read]);
                }
            }
        };
        read(&mut reader, &mut |data| {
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

fn read_chunks(reader: &mut impl BufRead, each: &mut dyn FnMut(&[u8])) -> io::Result<()> {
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

/// An MCP tool as 2.1.341 sends it: a top-level `oneOf`, which the
/// Messages API refuses, leaves the schema and becomes the description's
/// first sentence, naming each alternative's required parameters.
fn api_tool(tool: &Value) -> Value {
    let mut schema = tool["inputSchema"].clone();
    let mut description = tool["description"].as_str().unwrap_or_default().to_owned();
    if let Some(Value::Array(alternatives)) = schema
        .as_object_mut()
        .and_then(|schema| schema.remove("oneOf"))
    {
        let labels: Vec<String> = alternatives
            .iter()
            .map(|alternative| {
                let required: Vec<&str> = alternative["required"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                format!("({})", required.join(", "))
            })
            .collect();
        description = format!(
            "Input constraint: Provide parameters for exactly one of: {}.\n\n{description}",
            labels.join(" or ")
        );
    }
    json!({"name": tool["name"], "description": description, "input_schema": schema})
}
