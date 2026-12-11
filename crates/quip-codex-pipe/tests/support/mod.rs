//! An in-process fake of Codex 0.175.0's app-server daemon, on a temporary
//! Unix socket laid out as the daemon lays it out, with a temporary directory
//! standing in for `/tmp`: the socket in `<root>/codex-daemon-<uid>` (mode
//! 0700), named by the SHA-256 of the canonical rendezvous path, and a
//! symlink to it at `<CODEX_HOME>/app-server-control/app-server-control.sock`.
//! Every home and value here is synthetic; nothing touches a real Codex or
//! the real `/tmp/codex-daemon-<uid>`.
//!
//! It speaks the observable protocol for the pipe's methods, records every
//! frame the client sends, and records as a violation any method outside the
//! pipe's allowlist, an `account/read` that doesn't say
//! `refreshToken: false`, a `jsonrpc` field, or a `thread/start` without the
//! pipe's constants. Notifications honour each connection's
//! `optOutNotificationMethods` by exact name, as Codex's transport does;
//! the daemon's requests are never filtered.
#![allow(dead_code)]

use std::collections::HashSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use quip_codex_pipe::socket::{self, TrustedSocket};
use quip_codex_pipe::{ConnectOptions, Connection, Error};
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request, Response},
    http::{HeaderValue, StatusCode},
    protocol::WebSocketConfig,
};

pub const MAX_FRAME_HEADER: &str = "x-codex-websocket-max-unfragmented-message-bytes";
pub const SIXTEEN_MIB: usize = 16 * 1024 * 1024;

/// What the fake answers with.
#[derive(Clone, Debug)]
pub struct Script {
    pub user_agent: String,
    /// The `codexHome` `initialize` reports; the fake's own home when `None`.
    pub codex_home: Option<PathBuf>,
    /// The inbound limit advertised on the upgrade.
    pub advertise: usize,
    pub account: Value,
    pub providers: Value,
    /// How long `thread/start` waits before answering.
    pub thread_start_delay: Duration,
    /// Whether `thread/start` reports an MCP server starting for the new
    /// thread, and for another, before it answers, as Codex can.
    pub early_startup_notice: bool,
    /// A method to answer with a JSON-RPC error, and the error.
    pub refuse: Option<(&'static str, i64, String)>,
    /// Whether `thread/start` answers with the new thread's id alone, as a
    /// later Codex might, instead of 0.175.0's whole answer.
    pub bare_thread_start: bool,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            user_agent: "codex_vscode/0.175.0 (Mac OS 27.2.1; arm64) xterm (quip; 0.1.0)".into(),
            codex_home: None,
            advertise: SIXTEEN_MIB,
            account: json!({"account": null, "requiresOpenaiAuth": true}),
            providers: json!({"data": [], "defaultProviderId": "openai", "canChangeDefault": false}),
            thread_start_delay: Duration::ZERO,
            early_startup_notice: false,
            refuse: None,
            bare_thread_start: false,
        }
    }
}

struct Client {
    sender: mpsc::UnboundedSender<Message>,
    opt_out: HashSet<String>,
}

#[derive(Default)]
struct State {
    upgrade_paths: Vec<String>,
    frames: Vec<Value>,
    violations: Vec<String>,
    /// The opt-outs each connection asked for, in connection order.
    opt_outs: Vec<HashSet<String>>,
    clients: Vec<Client>,
    threads: u32,
    turns: u32,
}

pub struct FakeDaemon {
    home: tempfile::TempDir,
    root: tempfile::TempDir,
    socket: PathBuf,
    state: Arc<Mutex<State>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// A short stand-in for `/tmp`: socket paths must stay under `sun_path`'s
/// limit, and the daemon's name for a socket is 64 characters long.
pub fn temporary_root() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("q")
        .rand_bytes(4)
        .tempdir_in("/tmp")
        .unwrap()
}

/// The current effective uid: the owner of whatever the tests create.
pub fn uid(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().uid()
}

/// `<root>/codex-daemon-<uid>`, created as Codex creates it, with mode 0700.
pub fn daemon_directory(root: &Path) -> PathBuf {
    let directory = std::fs::canonicalize(root)
        .unwrap()
        .join(format!("codex-daemon-{}", uid(root)));
    if !directory.exists() {
        std::fs::create_dir(&directory).unwrap();
    }
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    directory
}

/// Where a daemon for `home` binds its socket under `root`, by Codex's rule.
pub fn protected_path(home: &Path, root: &Path) -> PathBuf {
    std::fs::create_dir_all(home.join("app-server-control")).unwrap();
    let root_path = std::fs::canonicalize(root).unwrap();
    socket::protected_path(&socket::control_socket(home), &root_path, uid(root)).unwrap()
}

/// Publishes `target` at `home`'s control socket path.
pub fn publish(home: &Path, target: &Path) {
    let parent = home.join("app-server-control");
    std::fs::create_dir_all(&parent).unwrap();
    std::os::unix::fs::symlink(target, parent.join("app-server-control.sock")).unwrap();
}

/// Binds a socket for `home` where the daemon would bind it under `root`,
/// and publishes it, as the daemon does.
pub fn bind(home: &Path, root: &Path) -> (std::os::unix::net::UnixListener, PathBuf) {
    daemon_directory(root);
    let path = protected_path(home, root);
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    publish(home, &path);
    (listener, path)
}

/// [`socket::verify`] for a home laid out under `root`.
pub fn verify(home: &Path, root: &Path) -> Result<TrustedSocket, Error> {
    socket::verify_in(home, root, uid(root))
}

/// [`Connection::connect`] for a home laid out under `root`.
pub async fn connect_in(
    home: &Path,
    root: &Path,
    options: ConnectOptions,
) -> Result<Connection, Error> {
    let socket = verify(home, root)?;
    Connection::connect_to(&socket, home, options).await
}

impl FakeDaemon {
    pub async fn start(script: Script) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = temporary_root();
        let (listener, socket) = bind(home.path(), root.path());
        listener.set_nonblocking(true).unwrap();
        let listener = UnixListener::from_std(listener).unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let mut script = script;
        script
            .codex_home
            .get_or_insert_with(|| home.path().to_owned());
        let script = Arc::new(script);
        let accept = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve(stream, Arc::clone(&state), Arc::clone(&script)));
                }
            }
        });
        Self {
            home,
            root,
            socket,
            state,
            accept,
        }
    }

    /// Connects to the fake as [`Connection::connect`] would.
    pub async fn connect(&self, options: ConnectOptions) -> Result<Connection, Error> {
        connect_in(self.home.path(), self.root.path(), options).await
    }

    /// The stand-in for `/tmp`.
    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn codex_home(&self) -> &Path {
        self.home.path()
    }

    pub fn upgrade_paths(&self) -> Vec<String> {
        self.state.lock().unwrap().upgrade_paths.clone()
    }

    pub fn frames(&self) -> Vec<Value> {
        self.state.lock().unwrap().frames.clone()
    }

    pub fn violations(&self) -> Vec<String> {
        self.state.lock().unwrap().violations.clone()
    }

    /// The opt-outs each connection asked for, in connection order.
    pub fn opt_outs(&self) -> Vec<HashSet<String>> {
        self.state.lock().unwrap().opt_outs.clone()
    }

    /// Sends a notification to every client that hasn't opted out of it.
    /// Returns the connections it went to, by index.
    pub fn notify(&self, method: &str, params: Value) -> Vec<usize> {
        let text = json!({"method": method, "params": params, "emittedAtMs": 1}).to_string();
        let mut sent = Vec::new();
        for (index, client) in self.state.lock().unwrap().clients.iter().enumerate() {
            if !client.opt_out.contains(method) {
                let _ = client.sender.send(Message::text(text.clone()));
                sent.push(index);
            }
        }
        sent
    }

    /// Sends a request from the daemon. Requests are never filtered.
    pub fn request(&self, id: Value, method: &str, params: Value) {
        self.send_raw(json!({"id": id, "method": method, "params": params}).to_string());
    }

    pub fn send_raw(&self, text: String) {
        for client in &self.state.lock().unwrap().clients {
            let _ = client.sender.send(Message::text(text.clone()));
        }
    }

    /// Closes every connection from the daemon's side.
    pub fn disconnect(&self) {
        for client in &self.state.lock().unwrap().clients {
            let _ = client.sender.send(Message::Close(None));
        }
    }

    /// Waits for a client frame that matches.
    pub async fn wait_frame(&self, matches: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..500 {
            if let Some(frame) = self.frames().into_iter().find(&matches) {
                return frame;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no matching frame in {:#?}", self.frames());
    }
}

async fn serve(stream: UnixStream, state: Arc<Mutex<State>>, script: Arc<Script>) {
    let callback = {
        let state = Arc::clone(&state);
        let advertise = script.advertise;
        move |request: &Request, mut response: Response| -> Result<Response, ErrorResponse> {
            let path = request.uri().path().to_owned();
            state.lock().unwrap().upgrade_paths.push(path.clone());
            if path != "/" {
                let mut refusal = ErrorResponse::new(Some("forbidden".into()));
                *refusal.status_mut() = StatusCode::FORBIDDEN;
                return Err(refusal);
            }
            response
                .headers_mut()
                .insert(MAX_FRAME_HEADER, HeaderValue::from(advertise));
            Ok(response)
        }
    };
    let Ok(websocket) = tokio_tungstenite::accept_hdr_async_with_config(
        stream,
        callback,
        Some(WebSocketConfig::default()),
    )
    .await
    else {
        return;
    };
    let (mut sink, mut stream) = websocket.split();
    let (sender, mut outbox) = mpsc::unbounded_channel::<Message>();
    let index = {
        let mut state = state.lock().unwrap();
        state.clients.push(Client {
            sender: sender.clone(),
            opt_out: HashSet::new(),
        });
        state.clients.len() - 1
    };
    tokio::spawn(async move {
        while let Some(message) = outbox.recv().await {
            let close = matches!(message, Message::Close(_));
            if sink.send(message).await.is_err() || close {
                break;
            }
        }
    });
    while let Some(Ok(message)) = stream.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let frame: Value = match serde_json::from_str(text.as_str()) {
            Ok(frame) => frame,
            Err(_) => {
                state
                    .lock()
                    .unwrap()
                    .violations
                    .push("a frame that isn't JSON".into());
                continue;
            }
        };
        handle(&frame, &state, &script, &sender, index).await;
    }
}

async fn handle(
    frame: &Value,
    state: &Arc<Mutex<State>>,
    script: &Script,
    client: &mpsc::UnboundedSender<Message>,
    index: usize,
) {
    {
        let mut state = state.lock().unwrap();
        state.frames.push(frame.clone());
        if frame.get("jsonrpc").is_some() {
            state.violations.push("a jsonrpc field".into());
        }
    }
    let (Some(id), Some(method)) = (frame.get("id"), frame["method"].as_str()) else {
        // A notification, or an answer to one of the daemon's requests.
        if let Some(method) = frame["method"].as_str()
            && method != "initialized"
        {
            violation(state, format!("notification {method}"));
        }
        return;
    };
    let params = &frame["params"];
    let reply = |result: Value| {
        let _ = client.send(Message::text(
            json!({"id": id, "result": result}).to_string(),
        ));
    };
    let refuse = |code: i64, message: &str| {
        let _ = client.send(Message::text(
            json!({"id": id, "error": {"code": code, "message": message}}).to_string(),
        ));
    };
    let notify = |method: &str, params: Value| {
        let opted_out = state
            .lock()
            .unwrap()
            .clients
            .get(index)
            .is_some_and(|client| client.opt_out.contains(method));
        if opted_out {
            return;
        }
        let text = json!({"method": method, "params": params, "emittedAtMs": 1}).to_string();
        let _ = client.send(Message::text(text));
    };
    if let Some((refused, code, message)) = &script.refuse
        && method == *refused
    {
        refuse(*code, message);
        return;
    }
    match method {
        "initialize" => {
            let info = &params["clientInfo"];
            let capabilities = &params["capabilities"];
            if info["name"] != "quip" || info["title"] != "Quip" {
                violation(state, "clientInfo".into());
            }
            if capabilities["experimentalApi"] != true {
                violation(state, "experimentalApi".into());
            }
            let opt_out: HashSet<String> = capabilities["optOutNotificationMethods"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|method| method.as_str().map(str::to_owned))
                .collect();
            let mut state = state.lock().unwrap();
            if let Some(client) = state.clients.get_mut(index) {
                client.opt_out = opt_out.clone();
            }
            state.opt_outs.push(opt_out);
            drop(state);
            reply(json!({
                "userAgent": script.user_agent,
                "codexHome": script.codex_home,
                "platformFamily": "unix",
                "platformOs": std::env::consts::OS,
            }));
        }
        "account/read" => {
            if *params != json!({"refreshToken": false}) {
                violation(state, format!("account/read params {params}"));
            }
            reply(script.account.clone());
        }
        "modelProvider/list" => reply(script.providers.clone()),
        "thread/start" => {
            for (key, expected) in [
                ("ephemeral", json!(true)),
                ("approvalPolicy", json!("never")),
                ("sandbox", json!("read-only")),
                ("developerInstructions", json!("")),
                ("environments", json!([])),
                ("experimentalRawEvents", json!(true)),
            ] {
                if params[key] != expected {
                    violation(state, format!("thread/start {key}"));
                }
            }
            for key in ["notify", "developer_instructions"] {
                if params["config"].get(key).is_none() {
                    violation(state, format!("thread/start config {key}"));
                }
            }
            if params.get("serviceTier").is_none() {
                violation(state, "thread/start serviceTier".into());
            }
            if let Err(error) = validate_dynamic_tools(&params["dynamicTools"]) {
                refuse(-32600, &error);
                return;
            }
            tokio::time::sleep(script.thread_start_delay).await;
            let number = {
                let mut state = state.lock().unwrap();
                state.threads += 1;
                state.threads
            };
            if script.early_startup_notice {
                for thread in [format!("thr-{number}"), "thr-other".into()] {
                    notify(
                        "mcpServer/startupStatus/updated",
                        json!({"threadId": thread, "name": "docs", "status": "starting"}),
                    );
                }
            }
            if script.bare_thread_start {
                reply(json!({"thread": {"id": format!("thr-{number}")}}));
                return;
            }
            reply(json!({
                "thread": {"id": format!("thr-{number}"), "ephemeral": true, "preview": "",
                           "turns": [], "status": {"type": "idle"}},
                "model": params["model"],
                "modelProvider": params["modelProvider"],
                "serviceTier": null,
                "disabledPluginIds": [],
                "cwd": params["cwd"],
                "runtimeWorkspaceRoots": [],
                "instructionSources": [],
                "approvalPolicy": "never",
                "approvalsReviewer": "user",
                "sandbox": {"type": "readOnly", "networkAccess": false},
                "activePermissionProfile": null,
                "reasoningEffort": params["config"]["model_reasoning_effort"],
                "multiAgentMode": "explicitRequestOnly",
            }));
        }
        "thread/inject_items" => {
            reply(json!({}));
            for item in params["items"].as_array().into_iter().flatten() {
                notify(
                    "rawResponseItem/completed",
                    json!({"threadId": params["threadId"], "turnId": "auto-compact-0", "item": item}),
                );
            }
        }
        "turn/start" => {
            if params["input"] != json!([]) {
                violation(state, "turn/start input".into());
            }
            let number = {
                let mut state = state.lock().unwrap();
                state.turns += 1;
                state.turns
            };
            let turn = json!({"id": format!("turn-{number}"), "items": [], "status": "inProgress",
                              "error": null});
            reply(json!({"turn": turn}));
            notify(
                "turn/started",
                json!({"threadId": params["threadId"], "turn": turn}),
            );
        }
        "turn/interrupt" => {
            reply(json!({}));
            notify(
                "turn/completed",
                json!({"threadId": params["threadId"],
                       "turn": {"id": params["turnId"], "items": [], "status": "interrupted",
                                "error": null}}),
            );
        }
        "thread/unsubscribe" => reply(json!({"status": "unsubscribed"})),
        other => {
            violation(state, format!("method {other}"));
            refuse(-32601, "method not found");
        }
    }
}

fn violation(state: &Arc<Mutex<State>>, what: String) {
    state.lock().unwrap().violations.push(what);
}

/// Codex 0.175.0's `validate_dynamic_tools`, transcribed for `thread/start`
/// (`app-server/src/request_processors/thread_processor.rs`).
pub fn validate_dynamic_tools(tools: &Value) -> Result<(), String> {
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
        if name.trim() != name {
            return Err(format!(
                "dynamic tool name has leading/trailing whitespace: {name}"
            ));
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
                if spec["description"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .count()
                    > 1024
                {
                    return Err("dynamic tool namespace description is too long".into());
                }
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
