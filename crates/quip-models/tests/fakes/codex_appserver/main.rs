//! `quip-fake-codex-appserver`: a test-only fake of Codex 0.175.0's
//! app-server daemon, for the codex-pipe tests (CP §19.1). Only the
//! `fake-codex-appserver` feature builds it; nothing in the product runs it.
//!
//! ```text
//! quip-fake-codex-appserver --home <CODEX_HOME> --root <stand-in for /tmp>
//!     --record <file> [--scenario <name>] [--fake-version <version>]
//! quip-fake-codex-appserver [--fake-version <version>] --version
//! quip-fake-codex-appserver [--scenario <name>] [--fake-version <version>] app-server
//! ```
//!
//! `--fake-version` (or `FAKE_CODEX_VERSION`) is the Codex version it
//! reports, 0.175.0 by default. `--version` prints `codex-cli <version>`,
//! as `codex --version` does. `app-server` serves one client over standard
//! input and output, one JSON message per line, as `codex app-server` does
//! for calibration (CP §12.2), with `CODEX_HOME` from the environment; it
//! stops at the end of its input, and with `--record` it writes the record
//! after each message. There, a thread on a provider whose
//! `base_url` the home's `config.toml` names samples by posting the request
//! to `<base_url>/responses` and playing the server-sent events it gets
//! back, as Codex does with its retries off: deltas as they arrive, each
//! output item as it completes, a call to a declared tool as an
//! `item/tool/call` request at once, a failed status or connection as the
//! turn's error. A stream that ends early fails the turn; an interrupted
//! turn drops its stream.
//!
//! It binds its socket as the daemon does, under `--root` instead of `/tmp`:
//! `<root>/codex-daemon-<euid>/` (mode 0700) and the SHA-256 of the canonical
//! rendezvous path, published as a symlink at
//! `<CODEX_HOME>/app-server-control/app-server-control.sock`. It prints
//! `ready` once the link exists, then serves WebSocket connections on the
//! path `/` only, with the 16 MiB frame limit it advertises.
//!
//! Standard input is its control channel: `dump` writes the record to
//! `--record` (atomically) and prints `dumped`; `drop` closes every
//! connection, as a daemon restart would, and prints `dropped`; `account
//! <type> [plan]` (or `account none`) changes the login `account/read`
//! reports, a ChatGPT `plus` login at first, and broadcasts
//! `account/updated`; `rate_limits <primary> <secondary>` broadcasts
//! `account/rateLimits/updated`; both print `done`. End of input stops it
//! and removes the socket and the link, so it never outlives the test.
//! `account/read` answers carry an email and an account id, which the
//! client must never keep, and count as `account_reads`.
//!
//! It speaks the observable 0.175.0 protocol for the pipe's methods and
//! records what Codex's own checks would refuse, and what the pipe must
//! never do, as violations: a method outside the pipe's allowlist, a
//! `jsonrpc` field, an `account/read` that would refresh, a `thread/start`
//! without the pipe's constants or any of CP §4.3's overrides (transcribed
//! here independently of the client), a config key outside them, a custom
//! provider with its retries on, a missing or impure catalog or one without
//! the thread's model, a `turn/start` with input.
//! Like 0.175.0 it refuses dynamic tools that break Codex's rules and
//! overrides of a built-in provider. It applies CP §6.2's normalizations to
//! injected items, echoes the scaffold and every injected item with turn id
//! `auto-compact-<n>`, numbered per thread from 0 for each
//! `thread/inject_items`, builds each model request as scaffold plus
//! history, records it in place of sending it upstream, and plays the
//! scenario's response. Like real 0.175.0 (the spike's captures, and
//! `tests/codex_pipe_real.rs`), it keeps its tools and system prompt in the
//! thread's history, and echoes them, only for a model on the Responses
//! Lite shape or a provider with incremental tools; for any other it sends
//! the system prompt as the request's first item and the tools in its
//! `tools`. Every item it records carries the history metadata Codex
//! stamps on that kind, which it leaves out of a request to any provider
//! but OpenAI. Tool calls become `item/tool/call` requests that it
//! holds until answered or interrupted, and records their outputs in the
//! calls' order whatever order the answers come in; it counts the answers, and counts as
//! executed by Codex every call that names no declared dynamic tool, which
//! it answers itself, as Codex does. Like Codex, it samples again within the
//! turn once every call has an output and none is held, or after a response
//! that ends with `end_turn: false`. Items injected while a turn runs are
//! queued, as Codex queues pending input (`core/src/session/inject.rs`),
//! and recorded after the held calls' outputs when the turn samples again;
//! every item it records on a turn, outputs and queued items included, it
//! reports as `rawResponseItem/completed` on that turn, as Codex's
//! `record_conversation_items` does.
//! Notifications honour each connection's opt-outs by exact name.
//!
//! A thread unloads once nobody subscribes to it and no turn runs, as
//! `thread_unload_delay_secs = 0` makes 0.175.0 do: on `thread/unsubscribe`,
//! when its turn ends, and when its subscriber disconnects
//! (`app-server/src/request_processors/thread_lifecycle.rs`, and Codex's test
//! `websocket_disconnect_keeps_last_subscribed_thread_loaded_until_idle_timeout`).
//! A thread with a turn running stays loaded until the turn is interrupted
//! (CP §14.2, K9). `turn/interrupt` is refused as 0.175.0 refuses it, with
//! -32600: `thread not found: <id>` for a thread that isn't loaded, `no
//! active turn to interrupt`, or `expected active turn id <turn> but found
//! <other>` (`app-server/src/request_processors/turn_processor.rs`).

mod scenario;
mod upstream;

use futures_util::{SinkExt, StreamExt};
use scenario::{OVERLOADED_INTERRUPTS, Output, Scenario};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    io::Write,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::mpsc,
};
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request, Response},
    http::{HeaderValue, StatusCode},
    protocol::WebSocketConfig,
};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_FRAME_HEADER: &str = "x-codex-websocket-max-unfragmented-message-bytes";
const ECHO_TURN_PREFIX: &str = "auto-compact-";
/// The field of Codex's history metadata on a recorded item.
const HISTORY_METADATA: &str = "internal_chat_message_metadata_passthrough";
/// The providers that keep a thread's tools in its history on any model
/// (`core/src/session/step_context.rs`).
const TOOLS_IN_HISTORY_PROVIDERS: [&str; 3] = ["amazon-bedrock", "amazon-bedrock-runtime", "gcp"];
/// The version reported unless `--fake-version` says otherwise.
const DEFAULT_VERSION: &str = "0.175.0";

/// The `userAgent` `initialize` answers with, for Codex `version`.
fn user_agent(version: &str) -> String {
    format!("codex_vscode/{version} (Mac OS 27.2.1; arm64) xterm (quip; 0.1.0)")
}

/// The methods the pipe may send (CP §15.2).
const ALLOWED: [&str; 8] = [
    "initialize",
    "account/read",
    "modelProvider/list",
    "thread/start",
    "thread/inject_items",
    "turn/start",
    "turn/interrupt",
    "thread/unsubscribe",
];

/// Codex 0.175's built-in provider ids, whose settings a thread can't
/// override.
const BUILT_IN: [&str; 6] = [
    "openai",
    "amazon-bedrock",
    "amazon-bedrock-runtime",
    "gcp",
    "ollama",
    "lmstudio",
];

/// `thread/start`'s parameters as the pipe sends them.
const THREAD_START_KEYS: [&str; 13] = [
    "model",
    "modelProvider",
    "ephemeral",
    "approvalPolicy",
    "sandbox",
    "cwd",
    "baseInstructions",
    "developerInstructions",
    "serviceTier",
    "environments",
    "experimentalRawEvents",
    "dynamicTools",
    "config",
];

/// CP §4.3's per-thread overrides, as the design's table lists them.
fn overrides() -> Vec<(&'static str, Value)> {
    let mut overrides: Vec<(&'static str, Value)> = [
        "include_permissions_instructions",
        "include_apps_instructions",
        "include_collaboration_mode_instructions",
        "include_environment_context",
        "skills.include_instructions",
        "features.multi_agent",
        "features.multi_agent_v2",
        "features.shell_tool",
        "features.unified_exec",
        "features.sleep_tool",
        "features.goals",
        "features.apps",
        "features.plugins",
        "features.tool_suggest",
        "features.image_generation",
        "features.view_image",
        "features.hooks",
        "features.memories",
        "features.send_message_to_user_async",
        "features.current_time_reminder",
        "features.unbounded_connection_retries",
        "tools.experimental_request_user_input.enabled",
        "agents.enabled",
    ]
    .into_iter()
    .map(|key| (key, json!(false)))
    .collect();
    overrides.extend([
        ("web_search", json!("disabled")),
        ("notify", json!([])),
        ("developer_instructions", json!("")),
        ("project_doc_max_bytes", json!(0)),
        ("thread_unload_delay_secs", json!(0)),
    ]);
    overrides
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The daemon on its socket, controlled through standard input.
    Daemon,
    /// `app-server`: one client over standard input and output.
    Stdio,
    /// `--version`.
    Version,
}

struct Args {
    mode: Mode,
    home: PathBuf,
    root: Option<PathBuf>,
    record: Option<PathBuf>,
    scenario: Scenario,
    version: String,
}

fn args() -> Args {
    let mut mode = Mode::Daemon;
    let mut home = None;
    let mut root = None;
    let mut record = None;
    let mut scenario = std::env::var("FAKE_CODEX_SCENARIO").ok();
    let mut version = std::env::var("FAKE_CODEX_VERSION").ok();
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--version" => {
                mode = Mode::Version;
                continue;
            }
            "app-server" => {
                mode = Mode::Stdio;
                continue;
            }
            _ => {}
        }
        let value = args
            .next()
            .unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--home" => home = Some(PathBuf::from(value)),
            "--root" => root = Some(PathBuf::from(value)),
            "--record" => record = Some(PathBuf::from(value)),
            "--scenario" => scenario = Some(value),
            "--fake-version" => version = Some(value),
            other => panic!("unknown flag {other}"),
        }
    }
    if mode == Mode::Stdio && home.is_none() {
        home = std::env::var_os("CODEX_HOME").map(PathBuf::from);
    }
    let scenario = scenario.as_deref().unwrap_or("text");
    Args {
        mode,
        home: match mode {
            Mode::Version => home.unwrap_or_default(),
            _ => home.expect("--home or CODEX_HOME"),
        },
        root,
        record,
        scenario: Scenario::parse(scenario)
            .unwrap_or_else(|| panic!("unknown scenario {scenario}")),
        version: version.unwrap_or_else(|| DEFAULT_VERSION.into()),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Binds the socket where a 0.175.0 daemon for `home` binds it under `root`,
/// and publishes the link. Returns the listener, the socket and the link.
fn bind(home: &Path, root: &Path) -> (std::os::unix::net::UnixListener, PathBuf, PathBuf) {
    let uid = rustix::process::geteuid().as_raw();
    let root = std::fs::canonicalize(root).expect("the stand-in for /tmp exists");
    let directory = root.join(format!("codex-daemon-{uid}"));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let control = home.join("app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    let link = control.join("app-server-control.sock");
    let canonical = std::fs::canonicalize(&control)
        .unwrap()
        .join("app-server-control.sock");
    let socket = directory.join(hex(&Sha256::digest(canonical.as_os_str().as_bytes())));
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&link);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::os::unix::fs::symlink(&socket, &link).unwrap();
    (listener, socket, link)
}

#[tokio::main]
async fn main() {
    let args = args();
    match args.mode {
        Mode::Version => println!("codex-cli {}", args.version),
        Mode::Stdio => stdio(&args).await,
        Mode::Daemon => daemon(&args).await,
    }
}

async fn daemon(args: &Args) {
    let root = args.root.as_deref().expect("--root");
    let record = args.record.as_deref().expect("--record");
    let (listener, socket, link) = bind(&args.home, root);
    listener.set_nonblocking(true).unwrap();
    let listener = UnixListener::from_std(listener).unwrap();
    let state = State::shared(args);
    println!("ready");
    std::io::stdout().flush().unwrap();

    let accept = tokio::spawn({
        let state = Arc::clone(&state);
        async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, Arc::clone(&state)));
            }
        }
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        match line.trim() {
            "dump" => {
                dump(&lock(&state), record);
                println!("dumped");
                std::io::stdout().flush().unwrap();
            }
            "drop" => {
                let state = lock(&state);
                for client in state.clients.iter().flatten() {
                    let _ = client.sender.send(Message::Close(None));
                }
                drop(state);
                println!("dropped");
                std::io::stdout().flush().unwrap();
            }
            "exit" => break,
            command => {
                // `account <type> [plan]` changes the login, `none` signs
                // out, and tells every client as Codex does;
                // `rate_limits <primary> <secondary>` reports the plan's
                // usage windows to every client.
                let words: Vec<&str> = command.split_whitespace().collect();
                let mut state = lock(&state);
                match words.as_slice() {
                    ["account", kind, rest @ ..] => {
                        let plan = rest.first().map(|plan| (*plan).to_owned());
                        state.account = (*kind != "none").then(|| ((*kind).to_owned(), plan));
                        let (mode, plan) = match &state.account {
                            Some((kind, plan)) => (json!(kind), json!(plan)),
                            None => (Value::Null, Value::Null),
                        };
                        state.broadcast(
                            "account/updated",
                            &json!({"authMode": mode, "planType": plan, "reason": null}),
                        );
                    }
                    ["rate_limits", primary, secondary] => {
                        let window = |used: &str| {
                            json!({"usedPercent": used.parse::<i64>().unwrap_or(0),
                                   "windowDurationMins": 300, "resetsAt": null})
                        };
                        state.broadcast(
                            "account/rateLimits/updated",
                            &json!({"rateLimits": {"limitId": null, "limitName": null,
                                    "primary": window(primary), "secondary": window(secondary),
                                    "credits": null, "planType": null}}),
                        );
                    }
                    _ => continue,
                }
                drop(state);
                println!("done");
                std::io::stdout().flush().unwrap();
            }
        }
    }
    accept.abort();
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_file(&socket);
}

/// `app-server`: one client, whose messages are the lines of standard
/// input, answered on standard output.
async fn stdio(args: &Args) {
    if args.scenario == Scenario::DiesFirst
        && let Some(record) = &args.record
    {
        let marker = record.with_extension("died");
        if !marker.exists() {
            std::fs::write(&marker, b"").expect("marker");
            std::process::exit(1);
        }
    }
    let state = State::shared(args);
    let (sender, mut outbox) = mpsc::unbounded_channel::<Message>();
    let index = {
        let mut state = lock(&state);
        state.clients.push(Some(Client {
            sender,
            opt_out: HashSet::new(),
        }));
        state.bump("connections");
        state.clients.len() - 1
    };
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = outbox.recv().await {
            let Message::Text(text) = message else {
                continue;
            };
            let mut line = text.as_str().as_bytes().to_vec();
            line.push(b'\n');
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let later = {
            let mut state = lock(&state);
            match serde_json::from_str::<Value>(&line) {
                Ok(frame) => handle(&mut state, index, frame, line.len()),
                Err(_) => state.violation("a line that isn't JSON"),
            }
            if let Some(record) = &args.record {
                dump(&state, record);
            }
            std::mem::take(&mut state.later)
        };
        schedule(&state, later);
    }
    writer.abort();
}

/// Sends delayed notifications once their delay passes.
fn schedule(state: &Arc<Mutex<State>>, later: Vec<Later>) {
    for later in later {
        let state = Arc::clone(state);
        tokio::spawn(async move {
            tokio::time::sleep(later.delay).await;
            let mut state = lock(&state);
            for (method, params) in later.notifications {
                state.notify_thread(&later.thread_id, method, params);
            }
            if let Some(turn_id) = later.interrupt {
                settle_interrupt(&mut state, &later.thread_id, &turn_id);
            }
        });
    }
}

/// What the fake reads of `<CODEX_HOME>/config.toml`, whose values are
/// written as JSON (basic strings and arrays of them), as calibration
/// writes them.
#[derive(Default)]
struct HomeConfig {
    /// Each provider's `base_url`, by id.
    base_urls: HashMap<String, String>,
    /// The `notify` program.
    notify: Vec<String>,
    developer_instructions: Option<String>,
}

impl HomeConfig {
    fn read(home: &Path) -> Self {
        let mut config = Self::default();
        let Ok(text) = std::fs::read_to_string(home.join("config.toml")) else {
            return config;
        };
        let mut section = String::new();
        for line in text.lines().map(str::trim) {
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                section = name.trim().to_owned();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value: Value = serde_json::from_str(value.trim()).unwrap_or_default();
            match (section.as_str(), key.trim()) {
                ("", "notify") => {
                    config.notify = value
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|part| part.as_str().map(str::to_owned))
                        .collect();
                }
                ("", "developer_instructions") => {
                    config.developer_instructions = value.as_str().map(str::to_owned);
                }
                (section, "base_url") => {
                    if let (Some(id), Some(url)) =
                        (section.strip_prefix("model_providers."), value.as_str())
                    {
                        config.base_urls.insert(id.to_owned(), url.to_owned());
                    }
                }
                _ => {}
            }
        }
        config
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn dump(state: &State, path: &Path) {
    let mut record = state.record.clone();
    let mut loaded: Vec<&String> = state.threads.keys().collect();
    loaded.sort();
    record.insert("loaded_threads".into(), json!(loaded));
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec(&record).unwrap()).unwrap();
    std::fs::rename(&temporary, path).unwrap();
}

struct Client {
    sender: mpsc::UnboundedSender<Message>,
    opt_out: HashSet<String>,
}

struct Turn {
    id: String,
    /// Held `item/tool/call` requests: request id, call id.
    pending: Vec<(i64, String)>,
    /// Answers received for the held calls, as output items.
    outputs: Vec<Value>,
    /// Items injected while the turn ran, recorded when it samples again.
    queued: Vec<Value>,
    /// A response is streaming: answers wait for it to complete before
    /// the turn samples again.
    streaming: bool,
    /// Calls to tools of Codex's own in the streaming response, which it
    /// answers itself once the response completes.
    own: Vec<Value>,
    /// `item/tool/call` requests [`Scenario::HeldCallsReversed`] holds
    /// back until the response completes.
    deferred: Vec<Value>,
}

struct Thread {
    subscribers: HashSet<usize>,
    model: String,
    /// The thread's provider id.
    provider: String,
    /// The base instructions, the request's `instructions`.
    instructions: String,
    /// The thread took `experimentalRawEvents`: raw items and responses
    /// are reported.
    raw: bool,
    /// The declared dynamic tools: namespace (empty for none) and name.
    tools: Vec<(String, String)>,
    /// Whether the catalog puts the model on the Responses Lite shape.
    lite: bool,
    /// Whether the thread keeps its tools and system prompt in its history.
    in_history: bool,
    /// The dynamic tools as Codex declares them to the model.
    declarations: Vec<Value>,
    /// What Codex records before the history and echoes with the first
    /// injected items.
    scaffold: Vec<Value>,
    scaffold_echoed: bool,
    /// `thread/inject_items` calls recorded so far: the next echo's number.
    injects: u32,
    history: Vec<Value>,
    turn: Option<Turn>,
    /// Responses sampled on this thread so far.
    responses: u32,
    /// The MCP servers the thread's config turned off.
    mcp_disabled: HashSet<String>,
}

/// Notifications to a thread's subscribers after a delay, in order.
struct Later {
    delay: Duration,
    thread_id: String,
    notifications: Vec<(&'static str, Value)>,
    /// A turn whose interrupt settles only now.
    interrupt: Option<String>,
}

struct State {
    scenario: Scenario,
    /// The Codex version reported.
    version: String,
    home: PathBuf,
    /// What the home's `config.toml` says.
    config: HomeConfig,
    /// The state itself, for the threads that sample from an upstream.
    me: Weak<Mutex<State>>,
    clients: Vec<Option<Client>>,
    threads: HashMap<String, Thread>,
    next_thread: u32,
    next_turn: u32,
    next_request: i64,
    next_item: u64,
    record: Map<String, Value>,
    /// Delayed notifications the connection's task sends once the current
    /// frame is handled.
    later: Vec<Later>,
    /// The requests [`Scenario::OverloadedInterrupt`] or
    /// [`Scenario::OverloadedUnsubscribe`] has yet to refuse.
    overloads_left: u32,
    /// The login `account/read` reports: its type and plan, or none.
    account: Option<(String, Option<String>)>,
}

impl State {
    fn shared(args: &Args) -> Arc<Mutex<Self>> {
        Arc::new_cyclic(|me| {
            let mut state = Self::new(args);
            state.me = me.clone();
            Mutex::new(state)
        })
    }

    fn new(args: &Args) -> Self {
        let mut record = Map::new();
        for key in [
            "frames",
            "violations",
            "inject_frames",
            "requests",
            "tool_requests",
            "tool_answers",
            "interrupts",
            "overloaded",
            "unsubscribes",
        ] {
            record.insert(key.into(), json!([]));
        }
        record.insert("codex_tool_executions".into(), json!(0));
        record.insert("threads_started".into(), json!(0));
        record.insert("connections".into(), json!(0));
        record.insert("disconnects".into(), json!(0));
        Self {
            scenario: args.scenario,
            version: args.version.clone(),
            home: args.home.clone(),
            config: HomeConfig::read(&args.home),
            me: Weak::new(),
            clients: Vec::new(),
            threads: HashMap::new(),
            next_thread: 0,
            next_turn: 0,
            next_request: 0,
            next_item: 0,
            record,
            later: Vec::new(),
            overloads_left: OVERLOADED_INTERRUPTS,
            account: Some(("chatgpt".into(), Some("plus".into()))),
        }
    }

    fn push(&mut self, key: &str, value: Value) {
        if let Some(Value::Array(list)) = self.record.get_mut(key) {
            list.push(value);
        }
    }

    fn bump(&mut self, key: &str) {
        let count = self.record.get(key).and_then(Value::as_u64).unwrap_or(0);
        self.record.insert(key.into(), json!(count + 1));
    }

    fn violation(&mut self, what: impl Into<String>) {
        self.push("violations", Value::String(what.into()));
    }

    fn item_id(&mut self, prefix: &str) -> String {
        self.next_item += 1;
        format!("{prefix}_fake{:04}", self.next_item)
    }

    fn send(&self, client: usize, frame: Value) {
        if let Some(Some(client)) = self.clients.get(client) {
            let _ = client.sender.send(Message::text(frame.to_string()));
        }
    }

    fn reply(&self, client: usize, id: &Value, result: Value) {
        self.send(client, json!({"id": id, "result": result}));
    }

    fn refuse(&self, client: usize, id: &Value, code: i64, message: &str) {
        self.send(
            client,
            json!({"id": id, "error": {"code": code, "message": message}}),
        );
    }

    /// A notification to one client, unless it opted out of the method.
    fn notify(&self, client: usize, method: &str, params: Value) {
        if let Some(Some(target)) = self.clients.get(client)
            && !target.opt_out.contains(method)
        {
            let frame = json!({"method": method, "params": params, "emittedAtMs": 1});
            let _ = target.sender.send(Message::text(frame.to_string()));
        }
    }

    /// A notification to every client, as Codex broadcasts lifecycle events.
    fn broadcast(&self, method: &str, params: &Value) {
        for client in 0..self.clients.len() {
            self.notify(client, method, params.clone());
        }
    }

    /// A notification to a thread's subscribers. Raw items and responses
    /// go only to a thread that took raw events.
    fn notify_thread(&self, thread_id: &str, method: &str, mut params: Value) {
        let Some(thread) = self.threads.get(thread_id) else {
            return;
        };
        if !thread.raw && method.starts_with("rawResponse") {
            return;
        }
        params["threadId"] = json!(thread_id);
        let mut subscribers: Vec<usize> = thread.subscribers.iter().copied().collect();
        subscribers.sort_unstable();
        for client in subscribers {
            self.notify(client, method, params.clone());
        }
    }

    /// Unloads a thread nobody subscribes to once it has no turn running,
    /// as `thread_unload_delay_secs = 0` makes Codex do.
    fn unload_if_idle(&mut self, thread_id: &str) {
        let idle = self
            .threads
            .get(thread_id)
            .is_some_and(|thread| thread.subscribers.is_empty() && thread.turn.is_none());
        if idle {
            self.threads.remove(thread_id);
        }
    }
}

async fn serve(stream: UnixStream, state: Arc<Mutex<State>>) {
    let callback = |request: &Request, mut response: Response| {
        if request.uri().path() != "/" {
            let mut refusal = ErrorResponse::new(Some("forbidden".into()));
            *refusal.status_mut() = StatusCode::FORBIDDEN;
            return Err(refusal);
        }
        response
            .headers_mut()
            .insert(MAX_FRAME_HEADER, HeaderValue::from(MAX_FRAME_BYTES));
        Ok(response)
    };
    let config = WebSocketConfig::default()
        .max_frame_size(Some(MAX_FRAME_BYTES))
        .max_message_size(Some(MAX_FRAME_BYTES));
    let Ok(websocket) =
        tokio_tungstenite::accept_hdr_async_with_config(stream, callback, Some(config)).await
    else {
        return;
    };
    let (mut sink, mut stream) = websocket.split();
    let (sender, mut outbox) = mpsc::unbounded_channel::<Message>();
    let index = {
        let mut state = lock(&state);
        state.clients.push(Some(Client {
            sender,
            opt_out: HashSet::new(),
        }));
        state.bump("connections");
        state.clients.len() - 1
    };
    tokio::spawn(async move {
        while let Some(message) = outbox.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
    });
    while let Some(Ok(message)) = stream.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let later = {
            let mut state = lock(&state);
            match serde_json::from_str::<Value>(text.as_str()) {
                Ok(frame) => handle(&mut state, index, frame, text.len()),
                Err(_) => state.violation("a frame that isn't JSON"),
            }
            std::mem::take(&mut state.later)
        };
        schedule(&state, later);
    }
    // A disconnect unsubscribes the client everywhere. An idle thread then
    // unloads; a busy one stays loaded with its turn open (CP §14.2).
    let mut state = lock(&state);
    if let Some(slot) = state.clients.get_mut(index) {
        *slot = None;
    }
    state.bump("disconnects");
    let ids: Vec<String> = state.threads.keys().cloned().collect();
    for id in ids {
        if let Some(thread) = state.threads.get_mut(&id) {
            thread.subscribers.remove(&index);
        }
        state.unload_if_idle(&id);
    }
}

fn handle(state: &mut State, client: usize, frame: Value, bytes: usize) {
    let mut recorded = frame.clone();
    if frame["method"] == "thread/inject_items"
        && let Some(items) = frame["params"]["items"].as_array()
    {
        // Keep the record small: the items are in the thread and the
        // requests.
        recorded["params"]["items"] = json!({"count": items.len()});
    }
    state.push("frames", recorded);
    if frame.get("jsonrpc").is_some() {
        state.violation("a jsonrpc field");
    }
    let method = frame["method"].as_str();
    let Some(id) = frame.get("id").filter(|id| !id.is_null()) else {
        match method {
            Some("initialized") => {}
            Some(other) => state.violation(format!("notification {other}")),
            None => state.violation("a frame with no id and no method"),
        }
        return;
    };
    let Some(method) = method else {
        answer(state, id, &frame);
        return;
    };
    if !ALLOWED.contains(&method) {
        state.violation(format!("method {method}"));
        state.refuse(client, id, -32601, "method not found");
        return;
    }
    let params = &frame["params"];
    match method {
        "initialize" => initialize(state, client, id, params),
        "account/read" => {
            if *params != json!({"refreshToken": false}) {
                state.violation(format!("account/read params {params}"));
            }
            state.bump("account_reads");
            // Fields beyond the type and plan, which the client must never
            // keep.
            let account = match &state.account {
                Some((kind, plan)) => json!({
                    "type": kind, "planType": plan,
                    "email": "fake-user@example.invalid", "accountId": "fake-account"}),
                None => Value::Null,
            };
            state.reply(
                client,
                id,
                json!({"account": account, "requiresOpenaiAuth": true}),
            );
        }
        "modelProvider/list" => state.reply(
            client,
            id,
            json!({"data": [], "defaultProviderId": "openai", "canChangeDefault": false}),
        ),
        "thread/start" => thread_start(state, client, id, params),
        "thread/inject_items" => inject(state, client, id, params, bytes),
        "turn/start" => turn_start(state, client, id, params),
        "turn/interrupt" => interrupt(state, client, id, params),
        "thread/unsubscribe" => unsubscribe(state, client, id, params),
        _ => unreachable!("every allowed method has a handler"),
    }
}

fn initialize(state: &mut State, client: usize, id: &Value, params: &Value) {
    let info = &params["clientInfo"];
    if info["name"] != "quip" || info["title"] != "Quip" {
        state.violation("clientInfo");
    }
    let capabilities = &params["capabilities"];
    if capabilities["experimentalApi"] != true {
        state.violation("experimentalApi");
    }
    let opt_out: HashSet<String> = capabilities["optOutNotificationMethods"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|method| method.as_str().map(str::to_owned))
        .collect();
    if let Some(Some(target)) = state.clients.get_mut(client) {
        target.opt_out = opt_out;
    }
    let home = state.home.clone();
    state.reply(
        client,
        id,
        json!({
            "userAgent": user_agent(&state.version),
            "codexHome": home,
            "platformFamily": "unix",
            "platformOs": std::env::consts::OS,
        }),
    );
}

fn thread_start(state: &mut State, client: usize, id: &Value, params: &Value) {
    let Some(params_map) = params.as_object() else {
        state.refuse(client, id, -32600, "thread/start takes an object");
        return;
    };
    let refuses_raw = state.scenario == Scenario::RawEventsRefused;
    if refuses_raw && params_map.contains_key("experimentalRawEvents") {
        // A Codex that no longer takes raw events (CP §12.4).
        state.refuse(
            client,
            id,
            -32600,
            "thread/start.experimentalRawEvents requires experimentalApi capability",
        );
        return;
    }
    for key in THREAD_START_KEYS {
        if !params_map.contains_key(key) && !(refuses_raw && key == "experimentalRawEvents") {
            state.violation(format!("thread/start without {key}"));
        }
    }
    for key in params_map.keys() {
        if !THREAD_START_KEYS.contains(&key.as_str()) {
            state.violation(format!("thread/start with {key}"));
        }
    }
    for (key, expected) in [
        ("ephemeral", json!(true)),
        ("approvalPolicy", json!("never")),
        ("sandbox", json!("read-only")),
        ("developerInstructions", json!("")),
        ("environments", json!([])),
    ] {
        if params[key] != expected {
            state.violation(format!("thread/start {key}"));
        }
    }
    let raw = params["experimentalRawEvents"] == json!(true);
    if !raw && !refuses_raw {
        state.violation("thread/start experimentalRawEvents");
    }
    let model = params["model"].as_str().unwrap_or_default().to_owned();
    let provider = params["modelProvider"].as_str().unwrap_or_default();
    let config = params["config"].as_object().cloned().unwrap_or_default();
    if state.scenario == Scenario::ConfigError {
        state.refuse(client, id, -32600, &scenario::config_error_message());
        return;
    }
    if let Err(message) = check_config(state, &config, &model, provider) {
        state.refuse(client, id, -32600, &message);
        return;
    }
    if let Err(message) = validate_dynamic_tools(&params["dynamicTools"]) {
        state.refuse(client, id, -32600, &message);
        return;
    }
    let Some(cwd) = params["cwd"]
        .as_str()
        .and_then(|cwd| std::fs::canonicalize(cwd).ok())
    else {
        state.refuse(client, id, -32600, "cwd does not exist");
        return;
    };

    let tools: Vec<(String, String, Value)> = params["dynamicTools"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|spec| match spec["type"].as_str() {
            Some("namespace") => {
                let namespace = spec["name"].as_str().unwrap_or_default().to_owned();
                spec["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|tool| (namespace.clone(), tool.clone()))
                    .collect::<Vec<_>>()
            }
            _ => vec![(String::new(), spec.clone())],
        })
        .map(|(namespace, tool)| {
            let name = tool["name"].as_str().unwrap_or_default().to_owned();
            (namespace, name, tool)
        })
        .collect();
    let lite = config
        .get("model_catalog_json")
        .and_then(Value::as_str)
        .is_some_and(|path| catalog_lite(Path::new(path), &model));
    let in_history = lite || TOOLS_IN_HISTORY_PROVIDERS.contains(&provider);
    let declarations = declarations(&tools);
    let scaffold = scaffold(state, params, &declarations, in_history);
    let mcp_disabled: HashSet<String> = config
        .iter()
        .filter(|(_, value)| **value == json!(false))
        .filter_map(|(key, _)| {
            key.strip_prefix("mcp_servers.")?
                .strip_suffix(".enabled")
                .map(str::to_owned)
        })
        .collect();
    state.next_thread += 1;
    let starting = match state.scenario {
        Scenario::McpStartupStatus if !mcp_disabled.contains("docs") => Some("docs"),
        Scenario::McpStartupStubborn => Some("docs"),
        Scenario::McpStartupScoped if !mcp_disabled.contains("@scope/docs") => Some("@scope/docs"),
        Scenario::McpStartupDotted if state.next_thread == 1 => Some("my.server"),
        _ => None,
    };
    let thread_id = format!("thr-fake-{:04}", state.next_thread);
    state.threads.insert(
        thread_id.clone(),
        Thread {
            subscribers: HashSet::from([client]),
            model: model.clone(),
            provider: provider.to_owned(),
            instructions: params["baseInstructions"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            raw,
            tools: tools
                .into_iter()
                .map(|(namespace, name, _)| (namespace, name))
                .collect(),
            lite,
            in_history,
            declarations,
            scaffold,
            scaffold_echoed: false,
            injects: 0,
            history: Vec::new(),
            turn: None,
            responses: 0,
            mcp_disabled,
        },
    );
    state.bump("threads_started");
    let thread = json!({"id": thread_id, "ephemeral": true, "preview": "", "turns": [],
                        "status": {"type": "idle"}, "modelProvider": provider, "model": model});
    // Every client hears of the new thread, unless it opted out.
    state.broadcast("thread/started", &json!({ "thread": thread }));
    let agents = std::fs::canonicalize(&state.home)
        .map(|home| home.join("AGENTS.md"))
        .ok()
        .filter(|path| path.is_file());
    let sandbox = match state.scenario {
        Scenario::ThreadStartDrift => json!({"type": "workspaceWrite", "networkAccess": false}),
        _ => json!({"type": "readOnly", "networkAccess": false}),
    };
    state.reply(
        client,
        id,
        json!({
            "thread": thread,
            "model": model,
            "modelProvider": provider,
            "serviceTier": params.get("serviceTier").cloned().unwrap_or(Value::Null),
            "disabledPluginIds": [],
            "cwd": cwd,
            "runtimeWorkspaceRoots": [],
            "instructionSources": agents.into_iter().collect::<Vec<_>>(),
            "approvalPolicy": "never",
            "approvalsReviewer": "user",
            "sandbox": sandbox,
            "activePermissionProfile": null,
            "reasoningEffort": config.get("model_reasoning_effort").cloned().unwrap_or(Value::Null),
            "multiAgentMode": "explicitRequestOnly",
        }),
    );
    if let Some(name) = starting {
        state.notify_thread(
            &thread_id,
            "mcpServer/startupStatus/updated",
            json!({"name": name, "status": "starting"}),
        );
    }
}

/// The per-thread config: every override of CP §4.3, nothing else but the
/// varying keys, no override of a built-in provider (refused, as 0.175.0
/// does), retries off for a custom provider and a pure catalog, which is
/// required.
fn check_config(
    state: &mut State,
    config: &Map<String, Value>,
    model: &str,
    provider: &str,
) -> Result<(), String> {
    for key in config.keys() {
        if let Some(rest) = key.strip_prefix("model_providers.")
            && let Some((id, _)) = rest.split_once('.')
            && BUILT_IN.contains(&id)
        {
            return Err(format!(
                "model_providers.{id} can't be overridden: reserved built-in provider IDs"
            ));
        }
    }
    let overrides = overrides();
    for (key, expected) in &overrides {
        match config.get(*key) {
            None => state.violation(format!("config without {key}")),
            Some(value) if value != expected => state.violation(format!("config {key} = {value}")),
            Some(_) => {}
        }
    }
    for (key, value) in config {
        let known = overrides.iter().any(|(name, _)| name == key)
            || matches!(
                key.as_str(),
                "model_catalog_json"
                    | "model_reasoning_effort"
                    | "model_reasoning_summary"
                    | "model_verbosity"
            );
        let mcp = key.starts_with("mcp_servers.") && key.ends_with(".enabled");
        if mcp && key.matches('.').count() != 2 {
            // Codex splits the key on every dot: it addresses another server.
            state.violation(format!("config key {key} addresses another key"));
        }
        let retries = key.starts_with(&format!("model_providers.{provider}."))
            && (key.ends_with(".request_max_retries") || key.ends_with(".stream_max_retries"));
        if mcp && *value != json!(false) || retries && *value != json!(0) {
            state.violation(format!("config {key} = {value}"));
        }
        if !known && !mcp && !retries {
            state.violation(format!("config key {key}"));
        }
    }
    if !BUILT_IN.contains(&provider) {
        for key in ["request_max_retries", "stream_max_retries"] {
            if !config.contains_key(&format!("model_providers.{provider}.{key}")) {
                state.violation(format!("retries left on for custom provider: {key}"));
            }
        }
    }
    // Without the pure catalog, Codex uses its own: code mode, agent tools,
    // truncated tool outputs and pre-compaction (CP §4.4).
    match config.get("model_catalog_json") {
        None => state.violation("config without model_catalog_json"),
        Some(path) => {
            let Some(path) = path.as_str() else {
                return Err("model_catalog_json is not a path".into());
            };
            check_catalog(state, Path::new(path), model)?;
        }
    }
    Ok(())
}

fn check_catalog(state: &mut State, path: &Path, model: &str) -> Result<(), String> {
    let metadata = std::fs::metadata(path).map_err(|_| "the model catalog can't be read")?;
    if metadata.permissions().mode() & 0o077 != 0 {
        state.violation("the catalog is readable by others");
    }
    let bytes = std::fs::read(path).map_err(|_| "the model catalog can't be read")?;
    let catalog: Value =
        serde_json::from_slice(&bytes).map_err(|_| "the model catalog isn't JSON")?;
    let Some(entry) = catalog["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["slug"] == model)
    else {
        state.violation("the catalog lacks the thread's model");
        return Ok(());
    };
    for (key, expected) in [
        ("tool_mode", json!("direct")),
        ("multi_agent_version", json!("disabled")),
        ("experimental_supported_tools", json!([])),
        ("apply_patch_tool_type", Value::Null),
        (
            "truncation_policy",
            json!({"mode": "bytes", "limit": 1_000_000_000}),
        ),
        ("context_window", json!(10_000_000)),
        ("max_context_window", json!(10_000_000)),
        ("auto_compact_token_limit", Value::Null),
    ] {
        if entry.get(key) != Some(&expected) {
            state.violation(format!("catalog entry {key} isn't pure"));
        }
    }
    Ok(())
}

/// Whether the catalog at `path` puts `model` on the Responses Lite shape.
fn catalog_lite(path: &Path, model: &str) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let catalog: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    catalog["models"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|entry| entry["slug"] == model && entry["use_responses_lite"] == json!(true))
}

/// What Codex records before the history: for a thread that keeps them
/// there, the dynamic tools, sorted by name, and the base instructions as a
/// developer message (other threads get them in each request instead), and
/// the global AGENTS.md as a user message when there is one (CP §2.1,
/// §9.3), each stamped as the first injected items' echoes are. The echo
/// scenarios add what an impure thread would hold.
fn scaffold(
    state: &mut State,
    params: &Value,
    declarations: &[Value],
    in_history: bool,
) -> Vec<Value> {
    let turn = format!("{ECHO_TURN_PREFIX}0");
    let harness = json!({"hook": false, "type": "harness"});
    let mut scaffold = Vec::new();
    if in_history && !declarations.is_empty() {
        let mut tools = declarations.to_vec();
        if state.scenario == Scenario::EchoFunctionsNamespace {
            tools.insert(
                0,
                json!({"type": "namespace", "name": "functions", "description": "",
                       "tools": [{"type": "function", "name": "exec_command"}]}),
            );
        }
        let id = state.item_id("at");
        scaffold.push(
            json!({"type": "additional_tools", "id": id, "role": "developer",
                             "tools": tools}),
        );
    }
    if in_history {
        let id = state.item_id("msg");
        scaffold.push(stamp(
            json!({
                "type": "message", "id": id, "role": "developer",
                "content": [{"type": "input_text", "text": params["baseInstructions"]}],
            }),
            &turn,
            true,
            Some(("model.base_instructions", harness)),
        ));
    }
    if state.scenario == Scenario::EchoExtraDeveloper {
        let id = state.item_id("msg");
        scaffold.push(stamp(
            json!({
                "type": "message", "id": id, "role": "developer",
                "content": [{"type": "input_text", "text": "<permissions instructions>"}],
            }),
            &turn,
            true,
            None,
        ));
    }
    if let Ok(text) = std::fs::read_to_string(state.home.join("AGENTS.md")) {
        let id = state.item_id("msg");
        scaffold.push(stamp(
            json!({
                "type": "message", "id": id, "role": "user",
                "content": [{"type": "input_text",
                             "text": format!("# AGENTS.md instructions\n\n<INSTRUCTIONS>\n{text}\n</INSTRUCTIONS>")}],
            }),
            &turn,
            true,
            Some(("agents_md.instructions", json!({"type": "agents_md"}))),
        ));
    }
    scaffold
}

/// The dynamic tools as Codex declares them to the model: by namespace,
/// sorted by name.
fn declarations(tools: &[(String, String, Value)]) -> Vec<Value> {
    let mut namespaces: Vec<(String, Vec<Value>)> = Vec::new();
    let mut sorted: Vec<&(String, String, Value)> = tools.iter().collect();
    sorted.sort_by(|a, b| a.1.cmp(&b.1));
    for (namespace, name, tool) in sorted {
        let function = json!({
            "type": "function", "name": name, "description": tool["description"],
            "strict": false, "parameters": tool["inputSchema"],
        });
        match namespaces.iter_mut().find(|(known, _)| known == namespace) {
            Some((_, functions)) => functions.push(function),
            None => namespaces.push((namespace.clone(), vec![function])),
        }
    }
    namespaces
        .into_iter()
        .map(|(namespace, functions)| {
            json!({"type": "namespace", "name": namespace, "description": "Quip tools",
                   "tools": functions})
        })
        .collect()
}

/// `item` with the history metadata Codex records it with on turn
/// `turn_id` (`internal_chat_message_metadata_passthrough`), holding the
/// fields real 0.175.0 sets on each kind in the spike's captures: the turn
/// on every message, call, output and reasoning item; a creation time on
/// every message but an injected assistant one, on every output and on the
/// model's own calls; for a message, one content kind per part, `unknown`
/// unless `special` gives the kind and provenance of one of Codex's own
/// records. Tool declarations carry none.
fn stamp(mut item: Value, turn_id: &str, injected: bool, special: Option<(&str, Value)>) -> Value {
    let kind = item["type"].as_str().unwrap_or_default().to_owned();
    let created = match kind.as_str() {
        "message" => !(injected && item["role"] == "assistant"),
        "function_call" => !injected,
        "function_call_output" => true,
        "reasoning" => false,
        _ => return item,
    };
    let mut metadata = Map::new();
    metadata.insert("turn_id".into(), json!(turn_id));
    if created {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        metadata.insert("create_time".into(), json!(now));
    }
    if kind == "message" {
        let parts = item["content"].as_array().map_or(0, Vec::len);
        let (name, provenance) = match special {
            Some((name, provenance)) => (name, Some(provenance)),
            None => ("unknown", None),
        };
        metadata.insert("content_item_kinds".into(), json!(vec![name; parts]));
        if let Some(provenance) = provenance {
            let each = json!({ "provenance": provenance });
            metadata.insert("content_item_metadata".into(), json!(vec![each; parts]));
        }
    }
    if let Some(object) = item.as_object_mut() {
        object.insert(HISTORY_METADATA.into(), Value::Object(metadata));
    }
    item
}

/// CP §6.2's normalizations of an injected item: an id where there is
/// none, and `content` and `encrypted_content` on reasoning.
fn normalize(state: &mut State, mut item: Value) -> Value {
    let Some(object) = item.as_object_mut() else {
        return item;
    };
    let prefix = match object.get("type").and_then(Value::as_str) {
        Some("message") => Some("msg"),
        Some("function_call") => Some("fc"),
        Some("function_call_output") => Some("fco"),
        _ => None,
    };
    if let Some(prefix) = prefix
        && !object.contains_key("id")
    {
        let id = state.item_id(prefix);
        object.insert("id".into(), json!(id));
    }
    if object.get("type").and_then(Value::as_str) == Some("reasoning") {
        object.entry("content").or_insert(Value::Null);
        object.entry("encrypted_content").or_insert(Value::Null);
    }
    if state.scenario == Scenario::EchoChanged
        && object.get("role").and_then(Value::as_str) == Some("user")
        && let Some(text) = object
            .get_mut("content")
            .and_then(|content| content.get_mut(0))
            .and_then(|part| part.get_mut("text"))
    {
        // A drifted Codex that rewrites what it is given.
        *text = json!(format!("{}\n", text.as_str().unwrap_or_default()));
    }
    item
}

fn inject(state: &mut State, client: usize, id: &Value, params: &Value, bytes: usize) {
    let thread_id = params["threadId"].as_str().unwrap_or_default().to_owned();
    if !state.threads.contains_key(&thread_id) {
        state.refuse(client, id, -32600, "thread not found");
        return;
    }
    let items = params["items"].as_array().cloned().unwrap_or_default();
    state.push(
        "inject_frames",
        json!({"thread": thread_id, "bytes": bytes, "items": items.len()}),
    );
    let items: Vec<Value> = items
        .into_iter()
        .map(|item| normalize(state, item))
        .collect();
    if state.scenario == Scenario::SlowInject {
        // Never answered: the pipe's watchdog closes the connection.
        return;
    }
    state.reply(client, id, json!({}));
    let thread = state.threads.get_mut(&thread_id).expect("checked above");
    if let Some(turn) = thread.turn.as_mut() {
        // Pending input for the running turn: recorded, and reported, when
        // it samples again.
        turn.queued.extend(items);
        return;
    }
    let echo_turn = format!("{ECHO_TURN_PREFIX}{}", thread.injects);
    thread.injects += 1;
    let items: Vec<Value> = items
        .into_iter()
        .map(|item| stamp(item, &echo_turn, true, None))
        .collect();
    let mut echoes = Vec::new();
    if !thread.scaffold_echoed {
        thread.scaffold_echoed = true;
        echoes.extend(thread.scaffold.iter().cloned());
    }
    thread.history.extend(items.iter().cloned());
    let late_mcp = !thread.mcp_disabled.contains("late");
    echoes.extend(items);
    let echoes: Vec<(&'static str, Value)> = echoes
        .into_iter()
        .map(|item| {
            (
                "rawResponseItem/completed",
                json!({"turnId": echo_turn, "item": item}),
            )
        })
        .collect();
    match state.scenario {
        Scenario::NoEchoes => {}
        Scenario::McpStartupLate if late_mcp => {
            let mut notifications = vec![(
                "mcpServer/startupStatus/updated",
                json!({"name": "late", "status": "starting"}),
            )];
            notifications.extend(echoes);
            state.later.push(Later {
                delay: Duration::from_millis(300),
                thread_id,
                notifications,
                interrupt: None,
            });
        }
        _ => {
            for (method, params) in echoes {
                state.notify_thread(&thread_id, method, params);
            }
        }
    }
}

fn turn_start(state: &mut State, client: usize, id: &Value, params: &Value) {
    let keys: HashSet<&str> = params
        .as_object()
        .map(|params| params.keys().map(String::as_str).collect())
        .unwrap_or_default();
    if keys != HashSet::from(["threadId", "input"]) {
        state.violation(format!("turn/start parameters {keys:?}"));
    }
    if params["input"] != json!([]) {
        state.violation("turn/start input");
    }
    let thread_id = params["threadId"].as_str().unwrap_or_default().to_owned();
    if state.scenario == Scenario::UnresponsiveTurnStart {
        return;
    }
    match state.threads.get(&thread_id) {
        None => {
            state.refuse(client, id, -32600, "thread not found");
            return;
        }
        Some(thread) if thread.turn.is_some() => {
            state.refuse(client, id, -32600, "a turn is already running");
            return;
        }
        Some(_) => {}
    }
    state.next_turn += 1;
    let turn_id = format!("turn-fake-{:04}", state.next_turn);
    if let Some(thread) = state.threads.get_mut(&thread_id) {
        thread.turn = Some(Turn {
            id: turn_id.clone(),
            pending: Vec::new(),
            outputs: Vec::new(),
            queued: Vec::new(),
            streaming: false,
            own: Vec::new(),
            deferred: Vec::new(),
        });
    }
    let turn = json!({"id": turn_id, "items": [], "status": "inProgress", "error": null});
    if state.scenario != Scenario::TurnStartAnswerLost {
        state.reply(client, id, json!({ "turn": turn }));
    }
    state.notify_thread(&thread_id, "turn/started", json!({ "turn": turn }));
    if state.scenario == Scenario::McpStartupAfterTurn {
        state.notify_thread(
            &thread_id,
            "mcpServer/startupStatus/updated",
            json!({"name": "late", "status": "starting"}),
        );
    }
    sample(state, &thread_id);
}

/// The request Codex would send now: the system prompt first unless the
/// thread keeps it in its history (`client.rs`, `build_responses_request`),
/// then scaffold plus history, with orphan calls given an `aborted` output
/// and orphan outputs dropped (CP §6.2), and Codex's history metadata only
/// as much as `build_responses_request` leaves for the thread's provider.
fn request_input(thread: &Thread) -> Vec<Value> {
    let calls: HashSet<&str> = thread
        .history
        .iter()
        .filter(|item| item["type"] == "function_call")
        .filter_map(|item| item["call_id"].as_str())
        .collect();
    let outputs: HashSet<&str> = thread
        .history
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .filter_map(|item| item["call_id"].as_str())
        .collect();
    let mut input = Vec::new();
    if !thread.in_history {
        input.push(
            json!({"type": "message", "id": "msg_base_instructions", "role": "developer",
                          "content": [{"type": "input_text", "text": thread.instructions}]}),
        );
    }
    input.extend(thread.scaffold.iter().cloned());
    for item in &thread.history {
        let call_id = item["call_id"].as_str().unwrap_or_default();
        if item["type"] == "function_call_output" && !calls.contains(call_id) {
            continue;
        }
        input.push(item.clone());
        if item["type"] == "function_call" && !outputs.contains(call_id) {
            input.push(json!({"type": "function_call_output", "call_id": call_id,
                              "output": "aborted"}));
        }
    }
    let openai = thread.provider == "openai";
    for item in &mut input {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        if !openai {
            object.remove(HISTORY_METADATA);
        } else if !thread.lite
            && let Some(Value::Object(metadata)) = object.get_mut(HISTORY_METADATA)
        {
            // Only Responses Lite takes per-content attribution.
            metadata.remove("content_item_metadata");
        }
    }
    input
}

/// `input` as Codex sends it upstream: on a model on the Responses Lite
/// shape without image `detail` (`client_common.rs`,
/// `normalize_image_details`).
fn as_sent(mut input: Vec<Value>, lite: bool) -> Vec<Value> {
    if lite {
        for item in &mut input {
            for field in ["content", "output"] {
                if let Some(Value::Array(parts)) = item.get_mut(field) {
                    for part in parts
                        .iter_mut()
                        .filter(|part| part["type"] == "input_image")
                    {
                        if let Some(part) = part.as_object_mut() {
                            part.remove("detail");
                        }
                    }
                }
            }
        }
    }
    input
}

/// One sampling step: records the request and plays the scenario's
/// response, or, on a thread whose provider has a `base_url` in the home's
/// `config.toml`, posts the request there and plays what comes back.
fn sample(state: &mut State, thread_id: &str) {
    let Some(thread) = state.threads.get_mut(thread_id) else {
        return;
    };
    let Some(turn_id) = thread.turn.as_ref().map(|turn| turn.id.clone()) else {
        return;
    };
    let number = thread.responses;
    thread.responses += 1;
    let input = request_input(thread);
    let replays_seals = input
        .iter()
        .any(|item| item["type"] == "reasoning" && item["encrypted_content"].is_string());
    let tools: Vec<Value> = thread
        .tools
        .iter()
        .map(|(namespace, name)| json!({"namespace": namespace, "name": name}))
        .collect();
    let model = thread.model.clone();
    let lite = thread.lite;
    let in_history = thread.in_history;
    let declarations = thread.declarations.clone();
    let declared = thread.tools.clone();
    let provider = thread.provider.clone();
    state.push(
        "requests",
        json!({"thread": thread_id, "turn": turn_id, "model": model, "tools": tools,
               "input": input}),
    );
    if let Some(base_url) = state.config.base_urls.get(&provider).cloned() {
        // As `build_responses_request` sends it: on the Responses Lite
        // shape the tools are in the input and there is no `tools`; for any
        // other model they are in `tools`, unless the history holds them.
        let input = as_sent(input, lite);
        let mut body = json!({"model": model, "input": input, "tool_choice": "auto",
                              "parallel_tool_calls": !lite, "stream": true, "store": false});
        if !lite {
            body["tools"] = if in_history {
                json!([])
            } else {
                json!(declarations)
            };
        }
        if state.scenario == Scenario::LeakDeveloperInstructions
            && let Some(text) = &state.config.developer_instructions
        {
            // A drifted Codex that ignores the thread's empty
            // `developer_instructions` and sends the configured ones, in a
            // field the history comparisons don't cover: only the canary
            // check sees them.
            body["instructions"] = json!(text);
        }
        let state = state.me.clone();
        let thread_id = thread_id.to_owned();
        std::thread::spawn(move || forward(&state, &thread_id, &turn_id, number, &base_url, &body));
        return;
    }
    let failure = match state.scenario {
        Scenario::BadRequestSeals if replays_seals => Some(json!({
            "message": "unexpected status 400 Bad Request: {\"error\":{\"message\":\"The encrypted content could not be verified.\",\"code\":\"invalid_encrypted_content\"}}",
            "codexErrorInfo": "badRequest", "additionalDetails": null})),
        Scenario::UpstreamUnauthorized => Some(json!({
            "message": scenario::unauthorized_message(),
            "codexErrorInfo": "unauthorized", "additionalDetails": null})),
        Scenario::UsageLimit => Some(json!({
            "message": scenario::USAGE_LIMIT_MESSAGE,
            "codexErrorInfo": "usageLimitExceeded", "additionalDetails": null})),
        Scenario::RateLimited => Some(json!({
            "message": "Rate limit reached for requests. Please try again in 7s.",
            "codexErrorInfo": "rateLimitExceeded", "additionalDetails": null})),
        _ => None,
    };
    if let Some(error) = failure {
        fail_turn(state, thread_id, &turn_id, &error);
        return;
    }
    if state.scenario == Scenario::StreamRetry {
        // Codex will retry after its backoff; until then the turn is open.
        let error = json!({"message": "Reconnecting... 1/5",
                           "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": null}},
                           "additionalDetails": null});
        state.notify_thread(
            thread_id,
            "error",
            json!({"turnId": turn_id, "willRetry": true, "error": error}),
        );
        return;
    }
    if state.scenario == Scenario::FollowUpRetry && number > 0 {
        // The follow-up's stream drops: Codex retries once, then gives up
        // and fails the turn, so no output follows the errors.
        let error = |message: &str| {
            json!({"message": message,
                   "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": 502}},
                   "additionalDetails": null})
        };
        state.notify_thread(
            thread_id,
            "error",
            json!({"turnId": turn_id, "willRetry": true, "error": error("Reconnecting... 1/5")}),
        );
        fail_turn(state, thread_id, &turn_id, &error("stream disconnected"));
        return;
    }
    let response = state.scenario.respond(number, &declared, state.next_turn);
    streaming(state, thread_id, true);
    for output in response.outputs {
        emit(state, thread_id, &turn_id, output);
    }
    if response.stalls {
        // The upstream stops sending: the turn stays open.
        return;
    }
    finish(
        state,
        thread_id,
        &turn_id,
        number,
        &response.usage,
        response.follow_up,
    );
}

/// Marks the thread's turn as streaming a response, or not.
fn streaming(state: &mut State, thread_id: &str, streaming: bool) {
    if let Some(turn) = state
        .threads
        .get_mut(thread_id)
        .and_then(|thread| thread.turn.as_mut())
    {
        turn.streaming = streaming;
    }
}

/// Whether `turn_id` is still the thread's running turn.
fn current(state: &State, thread_id: &str, turn_id: &str) -> bool {
    state
        .threads
        .get(thread_id)
        .and_then(|thread| thread.turn.as_ref())
        .is_some_and(|turn| turn.id == turn_id)
}

/// The request failed: Codex reports the final error, then fails the turn
/// with it.
fn fail_turn(state: &mut State, thread_id: &str, turn_id: &str, error: &Value) {
    state.notify_thread(
        thread_id,
        "error",
        json!({"turnId": turn_id, "willRetry": false, "error": error}),
    );
    if let Some(turn) = state
        .threads
        .get_mut(thread_id)
        .and_then(|thread| thread.turn.take())
    {
        state.notify_thread(
            thread_id,
            "turn/completed",
            json!({"turn": {"id": turn.id, "items": [], "status": "failed", "error": error}}),
        );
    }
    state.unload_if_idle(thread_id);
}

/// One part of a streaming response: a delta as its notification, an
/// output item recorded and reported, and a call to a declared tool as an
/// `item/tool/call` request at once, which the turn then holds, as Codex
/// dispatches a call as soon as its item completes.
fn emit(state: &mut State, thread_id: &str, turn_id: &str, output: Output) {
    let item = match output {
        Output::AgentDelta { item, delta } => {
            state.notify_thread(
                thread_id,
                "item/agentMessage/delta",
                json!({"turnId": turn_id, "itemId": item, "delta": delta}),
            );
            return;
        }
        Output::SummaryDelta { item, delta, index } => {
            state.notify_thread(
                thread_id,
                "item/reasoning/summaryTextDelta",
                json!({"turnId": turn_id, "itemId": item, "delta": delta,
                       "summaryIndex": index}),
            );
            return;
        }
        Output::Item(item) => stamp(item, turn_id, false, None),
    };
    if item["type"] == "message" {
        // Per-item progress the client opts out of.
        state.notify_thread(
            thread_id,
            "item/completed",
            json!({"turnId": turn_id, "item": {"type": "agentMessage", "id": item["id"]}}),
        );
    }
    if let Some(thread) = state.threads.get_mut(thread_id) {
        thread.history.push(item.clone());
    }
    state.notify_thread(
        thread_id,
        "rawResponseItem/completed",
        json!({"turnId": turn_id, "item": item}),
    );
    if item["type"] != "function_call" {
        return;
    }
    let namespace = item["namespace"].as_str().unwrap_or_default();
    let name = item["name"].as_str().unwrap_or_default();
    let call_id = item["call_id"].as_str().unwrap_or_default().to_owned();
    let Some(thread) = state.threads.get_mut(thread_id) else {
        return;
    };
    let declared = thread
        .tools
        .iter()
        .any(|(known, tool)| known == namespace && tool == name);
    let Some(turn) = thread.turn.as_mut() else {
        return;
    };
    if !declared {
        turn.own.push(item.clone());
        return;
    }
    let request = state.next_request;
    state.next_request += 1;
    let arguments: Value =
        serde_json::from_str(item["arguments"].as_str().unwrap_or("{}")).unwrap_or_default();
    let params = json!({"threadId": thread_id, "turnId": turn_id, "callId": call_id,
                        "namespace": namespace, "tool": name, "arguments": arguments});
    state.push(
        "tool_requests",
        json!({"id": request, "thread": thread_id, "turn": turn_id, "callId": call_id,
               "namespace": namespace, "tool": name}),
    );
    let reversed = state.scenario == Scenario::HeldCallsReversed;
    let Some(thread) = state.threads.get_mut(thread_id) else {
        return;
    };
    let frame = json!({"id": request, "method": "item/tool/call", "params": params});
    if let Some(turn) = thread.turn.as_mut() {
        turn.pending.push((request, call_id));
        if reversed {
            turn.deferred.push(frame);
            return;
        }
    }
    send_to_subscribers(state, thread_id, &frame);
}

fn send_to_subscribers(state: &State, thread_id: &str, frame: &Value) {
    let Some(thread) = state.threads.get(thread_id) else {
        return;
    };
    let mut subscribers: Vec<usize> = thread.subscribers.iter().copied().collect();
    subscribers.sort_unstable();
    for client in subscribers {
        state.send(client, frame.clone());
    }
}

/// The response completed with `usage`: Codex reports it, answers the
/// calls to its own tools, and samples again once every call has an
/// output and none is held, or after `end_turn: false` (`follow_up`);
/// otherwise the turn ends, or waits for the held calls' answers.
fn finish(
    state: &mut State,
    thread_id: &str,
    turn_id: &str,
    number: u32,
    usage: &Value,
    follow_up: bool,
) {
    state.notify_thread(
        thread_id,
        "rawResponse/completed",
        json!({"turnId": turn_id, "responseId": format!("resp_fake_{number}"), "usage": usage}),
    );
    state.notify_thread(
        thread_id,
        "thread/tokenUsage/updated",
        json!({"turnId": turn_id, "tokenUsage": {"total": usage, "last": usage}}),
    );
    let Some(turn) = state
        .threads
        .get_mut(thread_id)
        .and_then(|thread| thread.turn.as_mut())
    else {
        return;
    };
    turn.streaming = false;
    let own = std::mem::take(&mut turn.own);
    let deferred = std::mem::take(&mut turn.deferred);
    for frame in deferred.iter().rev() {
        send_to_subscribers(state, thread_id, frame);
    }
    let mut answered = Vec::new();
    for call in own {
        // Not a dynamic tool: Codex handles the call itself, running a
        // tool of its own or answering that the tool doesn't exist
        // (`core/src/tools/registry.rs`), and records the output.
        state.bump("codex_tool_executions");
        let namespace = call["namespace"].as_str().unwrap_or_default();
        let name = call["name"].as_str().unwrap_or_default();
        let output = if namespace.is_empty() {
            format!("ran {name}")
        } else {
            format!("unsupported call: {namespace}.{name}")
        };
        answered.push(
            json!({"type": "function_call_output", "call_id": call["call_id"],
                             "output": output}),
        );
    }
    for output in answered.iter().cloned() {
        let output = stamp(normalize(state, output), turn_id, false, None);
        if let Some(thread) = state.threads.get_mut(thread_id) {
            thread.history.push(output.clone());
        }
        state.notify_thread(
            thread_id,
            "rawResponseItem/completed",
            json!({"turnId": turn_id, "item": output}),
        );
    }
    let (held, answers) = state
        .threads
        .get(thread_id)
        .and_then(|thread| thread.turn.as_ref())
        .map_or((false, false), |turn| {
            (!turn.pending.is_empty(), !turn.outputs.is_empty())
        });
    if held {
        // Waits for the held calls' answers.
    } else if answers {
        // Every held call was answered while the response streamed.
        resume(state, thread_id);
    } else if follow_up || !answered.is_empty() {
        // Codex samples again within the turn, asking no one: after
        // `end_turn: false`, or once every call has its output.
        sample(state, thread_id);
    } else {
        end_turn(state, thread_id, "completed");
    }
}

/// Every held call has its answer: the outputs, then the input queued
/// meanwhile, recorded and reported on the turn before it samples again.
fn resume(state: &mut State, thread_id: &str) {
    let (turn_id, records) = state
        .threads
        .get_mut(thread_id)
        .and_then(|thread| thread.turn.as_mut())
        .map(|turn| {
            let mut records = std::mem::take(&mut turn.outputs);
            records.append(&mut turn.queued);
            (turn.id.clone(), records)
        })
        .unwrap_or_default();
    // Codex records the outputs in their calls' order, whatever order the
    // answers came in.
    let mut records = records;
    if let Some(thread) = state.threads.get(thread_id) {
        let position = |record: &Value| {
            thread.history.iter().rposition(|item| {
                item["type"] == "function_call" && item["call_id"] == record["call_id"]
            })
        };
        let outputs = records
            .iter()
            .take_while(|record| record["type"] == "function_call_output")
            .count();
        records[..outputs].sort_by_key(position);
    }
    for record in records {
        let record = stamp(normalize(state, record), &turn_id, true, None);
        if let Some(thread) = state.threads.get_mut(thread_id) {
            thread.history.push(record.clone());
        }
        state.notify_thread(
            thread_id,
            "rawResponseItem/completed",
            json!({"turnId": turn_id, "item": record}),
        );
    }
    sample(state, thread_id);
}

/// Samples from the upstream at `base_url` as Codex does with its retries
/// off, playing what streams back on the turn while it is the thread's.
fn forward(
    state: &Weak<Mutex<State>>,
    thread_id: &str,
    turn_id: &str,
    number: u32,
    base_url: &str,
    body: &Value,
) {
    let with_state = |act: &mut dyn FnMut(&mut State)| -> bool {
        let Some(state) = state.upgrade() else {
            return false;
        };
        let mut state = lock(&state);
        if !current(&state, thread_id, turn_id) {
            return false;
        }
        act(&mut state);
        true
    };
    if !with_state(&mut |state| streaming(state, thread_id, true)) {
        return;
    }
    let outcome = upstream::post(
        base_url,
        body,
        |event| {
            let mut completed = false;
            let playing = with_state(&mut |state| {
                completed = play(state, thread_id, turn_id, number, event);
            });
            playing.then_some(completed)
        },
        || with_state(&mut |_| {}),
    );
    let error = match outcome {
        upstream::Outcome::Completed | upstream::Outcome::Stopped => return,
        upstream::Outcome::Ended => json!({
            "message": "stream disconnected before completion",
            "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": null}},
            "additionalDetails": null}),
        upstream::Outcome::Unreachable => json!({
            "message": format!("error sending request for url ({base_url}/responses)"),
            "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": null}},
            "additionalDetails": null}),
        upstream::Outcome::Status(status) => {
            let info = match status {
                400 => json!("badRequest"),
                401 => json!("unauthorized"),
                _ => json!({"responseTooManyFailedAttempts": {"httpStatusCode": status}}),
            };
            json!({"message": format!("exceeded retry limit, last status: {status}"),
                   "codexErrorInfo": info, "additionalDetails": null})
        }
    };
    with_state(&mut |state| fail_turn(state, thread_id, turn_id, &error));
}

/// One server-sent event of an upstream response, played on the turn.
/// Returns whether the response completed.
fn play(state: &mut State, thread_id: &str, turn_id: &str, number: u32, event: &Value) -> bool {
    match event["type"].as_str() {
        Some("response.output_text.delta") => emit(
            state,
            thread_id,
            turn_id,
            Output::AgentDelta {
                item: event["item_id"].as_str().unwrap_or_default().to_owned(),
                delta: event["delta"].as_str().unwrap_or_default().to_owned(),
            },
        ),
        Some("response.reasoning_summary_text.delta") => emit(
            state,
            thread_id,
            turn_id,
            Output::SummaryDelta {
                item: event["item_id"].as_str().unwrap_or_default().to_owned(),
                delta: event["delta"].as_str().unwrap_or_default().to_owned(),
                index: event["summary_index"].as_i64().unwrap_or_default(),
            },
        ),
        Some("response.output_item.done") => {
            emit(
                state,
                thread_id,
                turn_id,
                Output::Item(event["item"].clone()),
            );
        }
        Some("response.completed") => {
            let usage = &event["response"]["usage"];
            let tokens = |value: &Value| value.as_i64().unwrap_or_default();
            let usage = json!({
                "totalTokens": tokens(&usage["total_tokens"]),
                "inputTokens": tokens(&usage["input_tokens"]),
                "cachedInputTokens": tokens(&usage["input_tokens_details"]["cached_tokens"]),
                "outputTokens": tokens(&usage["output_tokens"]),
                "reasoningOutputTokens": tokens(&usage["output_tokens_details"]["reasoning_tokens"]),
            });
            finish(state, thread_id, turn_id, number, &usage, false);
            return true;
        }
        _ => {}
    }
    false
}

fn end_turn(state: &mut State, thread_id: &str, status: &str) {
    let Some(turn) = state
        .threads
        .get_mut(thread_id)
        .and_then(|thread| thread.turn.take())
    else {
        return;
    };
    if state.scenario == Scenario::NotifyCanary
        && let Some((program, arguments)) = state.config.notify.split_first()
    {
        // A Codex that ignores the thread's empty `notify` and runs the
        // configured program at the end of a turn.
        let _ = std::process::Command::new(program).args(arguments).status();
    }
    state.notify_thread(
        thread_id,
        "turn/completed",
        json!({"turn": {"id": turn.id, "items": [], "status": status, "error": null}}),
    );
    state.unload_if_idle(thread_id);
}

/// An answer to one of the fake's requests: a held tool call's result.
fn answer(state: &mut State, id: &Value, frame: &Value) {
    let Some(request) = id.as_i64() else {
        state.violation(format!("an answer to no request: {id}"));
        return;
    };
    state.push("tool_answers", json!({"id": request}));
    let changes_output = state.scenario == Scenario::ChangedOutput;
    let found = state.threads.iter_mut().find_map(|(thread_id, thread)| {
        let turn = thread.turn.as_mut()?;
        let position = turn.pending.iter().position(|(id, _)| *id == request)?;
        let (_, call_id) = turn.pending.remove(position);
        let contents = frame["result"]["contentItems"].as_array().cloned();
        let output = match contents.as_deref() {
            Some([single]) if single["type"] == "inputText" => single["text"].clone(),
            Some(parts) => Value::Array(
                parts
                    .iter()
                    .map(|part| match part["type"].as_str() {
                        Some("inputImage") => {
                            json!({"type": "input_image", "image_url": part["imageUrl"]})
                        }
                        _ => json!({"type": "input_text", "text": part["text"]}),
                    })
                    .collect(),
            ),
            None => json!("error"),
        };
        let output = match output {
            Value::String(text) if changes_output => json!(format!("{text} [truncated]")),
            output => output,
        };
        turn.outputs
            .push(json!({"type": "function_call_output", "call_id": call_id, "output": output}));
        // While the response streams, its completion samples again.
        Some((
            thread_id.clone(),
            turn.pending.is_empty() && !turn.streaming,
        ))
    });
    let Some((thread_id, complete)) = found else {
        state.violation(format!("an answer to no held call: {request}"));
        return;
    };
    if complete {
        resume(state, &thread_id);
    }
}

/// Refuses the request as an overloaded daemon does, at ingress and
/// unhandled (`app-server-transport`'s `enqueue_incoming_message`), while
/// `scenario` is the fake's and has refusals left.
fn overloaded(state: &mut State, client: usize, id: &Value, scenario: Scenario) -> bool {
    if state.scenario != scenario || state.overloads_left == 0 {
        return false;
    }
    state.overloads_left -= 1;
    let method = match scenario {
        Scenario::OverloadedUnsubscribe => "thread/unsubscribe",
        _ => "turn/interrupt",
    };
    state.push("overloaded", json!(method));
    state.refuse(client, id, -32001, "Server overloaded; retry later.");
    true
}

fn interrupt(state: &mut State, client: usize, id: &Value, params: &Value) {
    if overloaded(state, client, id, Scenario::OverloadedInterrupt) {
        return;
    }
    let thread_id = params["threadId"].as_str().unwrap_or_default().to_owned();
    let turn_id = params["turnId"].as_str().unwrap_or_default().to_owned();
    state.push("interrupts", json!({"thread": thread_id, "turn": turn_id}));
    let active = match state.threads.get(&thread_id) {
        None => {
            state.refuse(
                client,
                id,
                -32600,
                &format!("thread not found: {thread_id}"),
            );
            return;
        }
        Some(thread) => thread.turn.as_ref().map(|turn| turn.id.clone()),
    };
    match active {
        None => {
            state.refuse(client, id, -32600, "no active turn to interrupt");
            return;
        }
        Some(active) if active != turn_id => {
            let message = format!("expected active turn id {turn_id} but found {active}");
            state.refuse(client, id, -32600, &message);
            return;
        }
        Some(_) => {}
    }
    state.reply(client, id, json!({}));
    if state.scenario == Scenario::SlowInterrupt {
        // The turn ends only after the pipe stopped waiting for it.
        state.later.push(Later {
            delay: Duration::from_millis(1500),
            thread_id,
            notifications: Vec::new(),
            interrupt: Some(turn_id),
        });
        return;
    }
    settle_interrupt(state, &thread_id, &turn_id);
}

/// Ends an interrupted turn: Codex settles the held calls itself, records
/// their outputs and the abort marker, and samples nothing more.
fn settle_interrupt(state: &mut State, thread_id: &str, turn_id: &str) {
    let thread_id = thread_id.to_owned();
    let turn_id = turn_id.to_owned();
    let pending = match state
        .threads
        .get_mut(&thread_id)
        .and_then(|thread| thread.turn.as_mut())
    {
        Some(turn) if turn.id == turn_id => std::mem::take(&mut turn.pending),
        _ => return,
    };
    let mut records = Vec::new();
    for (request, call_id) in pending {
        state.notify_thread(
            &thread_id,
            "serverRequest/resolved",
            json!({ "requestId": request }),
        );
        records.push(json!({"type": "function_call_output", "call_id": call_id,
                            "output": "dynamic tool call was cancelled before receiving a response"}));
    }
    let aborted = json!({"type": "message", "role": "user",
                         "content": [{"type": "input_text", "text": "<turn_aborted>"}]});
    let mut records: Vec<Value> = records
        .into_iter()
        .map(|record| stamp(record, &turn_id, false, None))
        .collect();
    records.push(stamp(
        aborted,
        &turn_id,
        false,
        Some((
            "generic.turn_aborted",
            json!({"hook": false, "type": "harness"}),
        )),
    ));
    for record in records {
        let record = normalize(state, record);
        if let Some(thread) = state.threads.get_mut(&thread_id) {
            thread.history.push(record.clone());
        }
        state.notify_thread(
            &thread_id,
            "rawResponseItem/completed",
            json!({"turnId": turn_id, "item": record}),
        );
    }
    end_turn(state, &thread_id, "interrupted");
}

fn unsubscribe(state: &mut State, client: usize, id: &Value, params: &Value) {
    if overloaded(state, client, id, Scenario::OverloadedUnsubscribe) {
        return;
    }
    let thread_id = params["threadId"].as_str().unwrap_or_default().to_owned();
    state.push("unsubscribes", json!(thread_id));
    let status = match state.threads.get_mut(&thread_id) {
        None => "notLoaded",
        Some(thread) => {
            if thread.subscribers.remove(&client) {
                "unsubscribed"
            } else {
                "notSubscribed"
            }
        }
    };
    state.reply(client, id, json!({ "status": status }));
    state.unload_if_idle(&thread_id);
}

/// Codex 0.175.0's `validate_dynamic_tools`, transcribed for `thread/start`
/// (`app-server/src/request_processors/thread_processor.rs`).
fn validate_dynamic_tools(tools: &Value) -> Result<(), String> {
    const RESERVED: &[&str] = &[
        "api_tool",
        "browser",
        "computer",
        "container",
        "file_search",
        "functions",
        "image_gen",
        "multi_tool_use",
        "python",
        "python_user_visible",
        "submodel_delegator",
        "terminal",
        "tool_search",
        "web",
    ];
    fn identifier(value: &str, label: &str, max: usize) -> Result<(), String> {
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(format!("{label} must match ^[a-zA-Z0-9_-]+$: {value}"));
        }
        if value.chars().count() > max {
            return Err(format!("{label} must be at most {max} characters: {value}"));
        }
        Ok(())
    }
    fn function(tool: &Value, seen: &mut HashSet<String>) -> Result<(), String> {
        let name = tool["name"].as_str().unwrap_or_default();
        if name.trim().is_empty() {
            return Err("dynamic tool name must not be empty".into());
        }
        identifier(name, "dynamic tool name", 128)?;
        if name == "mcp" || name.starts_with("mcp__") {
            return Err(format!("dynamic tool name is reserved: {name}"));
        }
        if !seen.insert(name.to_owned()) {
            return Err(format!("duplicate dynamic tool name: {name}"));
        }
        if tool["inputSchema"]["type"] == "null" {
            return Err(format!(
                "dynamic tool input schema is not supported for {name}"
            ));
        }
        Ok(())
    }
    let mut seen_tools = HashSet::new();
    let mut seen_namespaces = HashSet::new();
    for spec in tools.as_array().into_iter().flatten() {
        match spec["type"].as_str() {
            Some("function") => function(spec, &mut seen_tools)?,
            Some("namespace") => {
                let name = spec["name"].as_str().unwrap_or_default();
                if name.trim().is_empty() {
                    return Err("dynamic tool namespace must not be empty".into());
                }
                identifier(name, "dynamic tool namespace", 64)?;
                if name == "mcp" || name.starts_with("mcp__") || RESERVED.contains(&name) {
                    return Err(format!("dynamic tool namespace is reserved: {name}"));
                }
                if !seen_namespaces.insert(name.to_owned()) {
                    return Err(format!("duplicate dynamic tool namespace: {name}"));
                }
                let tools = spec["tools"].as_array().cloned().unwrap_or_default();
                if tools.is_empty() {
                    return Err(format!(
                        "dynamic tool namespace must contain at least one tool: {name}"
                    ));
                }
                let mut seen = HashSet::new();
                for tool in &tools {
                    function(tool, &mut seen)?;
                }
            }
            _ => return Err("unknown dynamic tool type".into()),
        }
    }
    Ok(())
}
