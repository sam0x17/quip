//! Fake MCP servers: [`StdioScript`], a generated POSIX shell server for the
//! stdio transport, and [`FakeMcpHttp`], an in-process Streamable HTTP
//! server.
//!
//! Both record what reached them, so a test can prove that a refused call
//! never dispatched and that a lost result was not repeated: the stdio server
//! appends each `tools/call` to an
//! [`EffectLedger`](crate::ledger::EffectLedger) file, and the HTTP server
//! keeps the methods, call parameters and `Authorization` headers it
//! received.

use crate::{
    http::{Body, CapturedRequest, FakeHttp, Reply},
    ledger::shell_quote,
    script::{self, Common, Entry},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

/// The protocol version both fakes select through `initialize`: on stdio,
/// and over HTTP with [`HttpScript::legacy_sessions`].
pub const INITIALIZE_VERSION: &str = "2025-11-25";

/// The protocol version [`FakeMcpHttp`] offers through `server/discover`.
pub const DISCOVER_VERSION: &str = "2026-07-28";

/// The path [`FakeMcpHttp`] serves.
pub const PATH: &str = "/mcp";

/// The body of [`FakeMcpHttp`]'s `401` reply, which a client must not
/// repeat in its errors.
pub const UNAUTHORIZED_BODY: &str =
    "fake MCP server refused the credentials: SECRET_RESPONSE_FROM_FIXTURE";

/// The description every fake tool advertises.
const DESCRIPTION: &str = "Fixture tool";

/// How the stdio server answers one `tools/call`.
#[derive(Clone, Debug, PartialEq)]
pub enum CallBehavior {
    /// A result whose only content is this text.
    Text(String),
    /// This `result` object, verbatim.
    Result(Value),
    /// Exit with this status without answering.
    Exit(i32),
    /// Never answer, but keep reading, so a cancellation notification is
    /// still logged and the end of input still ends the server.
    Hang,
    /// Stop reading input for a minute, so only a signal ends the server
    /// within a test's bounds.
    Stall,
    /// Write the first half of a result line, then exit with status 0.
    TruncatedLine,
    /// Write a line that is not JSON, then keep reading.
    NonJson,
    /// A well-formed result whose text holds at least this many bytes.
    Oversized(usize),
    /// Write the inner reply and immediately close the transport.
    CloseAfter(Box<CallBehavior>),
    /// Send `notifications/tools/list_changed`, then behave as the inner
    /// behavior.
    NotificationThen(Box<CallBehavior>),
    /// Leave this tool out of later `tools/list` results, then behave as the
    /// inner behavior.
    Withdraw(Box<CallBehavior>),
}

impl CallBehavior {
    /// [`Self::NotificationThen`].
    pub fn notification_then(then: CallBehavior) -> Self {
        Self::NotificationThen(Box::new(then))
    }

    /// [`Self::Withdraw`].
    pub fn withdraw(then: CallBehavior) -> Self {
        Self::Withdraw(Box::new(then))
    }

    /// The shell lines for this behavior, for the tool at `index`.
    fn shell(&self, index: usize) -> String {
        match self {
            Self::Text(text) => {
                Self::Result(json!({"content": [{"type": "text", "text": text}]})).shell(index)
            }
            Self::Result(result) => {
                script::print_with_id(&json!({"jsonrpc": "2.0", "result": result}))
            }
            Self::Exit(status) => format!("exit {status}\n"),
            Self::Hang => ":\n".into(),
            Self::Stall => script::STALL.into(),
            Self::TruncatedLine => {
                script::print_truncated(&json!({
                    "jsonrpc": "2.0",
                    "result": {"content": [{"type": "text", "text": "truncated"}]},
                })) + "exit 0\n"
            }
            Self::CloseAfter(reply) => reply.shell(index) + "exit 0\n",
            Self::NonJson => script::print_line(script::NOT_JSON),
            Self::Oversized(bytes) => script::print_oversized(
                r#","jsonrpc":"2.0","result":{"content":[{"type":"text","text":""#,
                *bytes,
                r#""}]}}"#,
            ),
            Self::NotificationThen(then) => {
                script::print_line(
                    r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#,
                ) + &then.shell(index)
            }
            Self::Withdraw(then) => format!("withdrawn_{index}=1\n") + &then.shell(index),
        }
    }
}

/// A stdio MCP server generated as a POSIX shell script. It answers
/// `initialize` with [`INITIALIZE_VERSION`], lists its tools, answers `ping`,
/// and answers each `tools/call` with the tool's scripted behaviors in turn.
/// A tool's last behavior repeats; a tool with none answers with the text
/// `ok`. Unknown methods and tools get JSON-RPC errors.
///
/// [`Self::command`] passes the script as one argument. Quip's settings limit
/// each MCP server argument to 4096 bytes, which a server with many tools or
/// long results can exceed; check [`Self::script`]'s length.
///
/// ```no_run
/// use quip_test_support::mcp::{CallBehavior, StdioScript};
/// use serde_json::json;
///
/// let (executable, args) = StdioScript::new("notes")
///     .tool("write_note", json!({"type": "object"}))
///     .on_call("write_note", CallBehavior::Exit(4))
///     .ledger("/tmp/quip-example/calls")
///     .command();
/// # let _ = (executable, args);
/// ```
#[derive(Clone, Debug)]
pub struct StdioScript {
    server: String,
    common: Common,
    tools: Vec<Entry<CallBehavior>>,
    schemas: Vec<Value>,
    stall_handshake: bool,
    notification_log: Option<PathBuf>,
    initialize_log: Option<PathBuf>,
    instructions: Instructions,
}

/// The `instructions` a [`StdioScript`] answers `initialize` with.
#[derive(Clone, Debug, Default)]
enum Instructions {
    #[default]
    None,
    Text(String),
    /// A file that holds the instructions as one JSON string literal, read
    /// at each `initialize`.
    File(PathBuf),
}

impl StdioScript {
    /// A server that names itself `server` and offers no tools yet.
    pub fn new(server: &str) -> Self {
        Self {
            server: server.into(),
            common: Common::default(),
            tools: Vec::new(),
            schemas: Vec::new(),
            stall_handshake: false,
            notification_log: None,
            initialize_log: None,
            instructions: Instructions::None,
        }
    }

    /// Answers `initialize` with these `instructions`.
    pub fn instructions(mut self, text: &str) -> Self {
        self.instructions = Instructions::Text(text.into());
        self
    }

    /// Answers `initialize` with the `instructions` this file holds as one
    /// JSON string literal on one line, such as `serde_json::to_string` of
    /// the text writes. Longer instructions than an argument can carry fit
    /// this way.
    pub fn instructions_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.instructions = Instructions::File(path.into());
        self
    }

    /// Appends each `initialize` request line the client sends to this file.
    pub fn initialize_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.initialize_log = Some(path.into());
        self
    }

    /// Offers a tool with this input schema.
    pub fn tool(mut self, name: &str, schema: Value) -> Self {
        assert!(
            self.tools.iter().all(|tool| tool.name != name),
            "duplicate fake tool {name}"
        );
        assert!(
            !name.contains(['"', '\\']),
            "fake tool names must not need JSON escapes: {name:?}"
        );
        self.tools.push(Entry::new(name));
        self.schemas.push(schema);
        self
    }

    /// Adds the behavior of the next call to `tool`, which must be offered.
    pub fn on_call(mut self, tool: &str, behavior: CallBehavior) -> Self {
        script::push(&mut self.tools, tool, behavior);
        self
    }

    /// Appends the tool name of each `tools/call` to this file before
    /// answering, so it reads as an [`EffectLedger`](crate::ledger::EffectLedger).
    pub fn ledger(mut self, path: impl Into<PathBuf>) -> Self {
        self.common.ledger(path.into());
        self
    }

    /// Follows each ledger entry with a space and the value of this
    /// environment variable, to tell which client's server made the call.
    pub fn ledger_tag(mut self, variable: &str) -> Self {
        self.common.ledger_tag(variable);
        self
    }

    /// Writes the environment to this file with `env -0` at startup; read it
    /// with [`script::environment`].
    pub fn env_dump(mut self, path: impl Into<PathBuf>) -> Self {
        self.common.env_dump(path.into());
        self
    }

    /// Appends the server's PID to this file at startup; read it with
    /// [`script::pids`].
    pub fn pid_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.common.pid_file(path.into());
        self
    }

    /// Appends each notification line the client sends to this file.
    pub fn notification_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.notification_log = Some(path.into());
        self
    }

    /// Passes this argument, and exits with [`script::START_REFUSED`] at
    /// startup unless the arguments arrive exactly as given.
    pub fn arg(mut self, value: &str) -> Self {
        self.common.arg(value);
        self
    }

    /// Exits with [`script::START_REFUSED`] at startup unless the variable
    /// holds exactly this value.
    pub fn require_env(mut self, name: &str, value: &str) -> Self {
        self.common.require_env(name, value);
        self
    }

    /// Exits with [`script::START_REFUSED`] at startup if the variable is set.
    pub fn forbid_env(mut self, name: &str) -> Self {
        self.common.forbid_env(name);
        self
    }

    /// Never answers `initialize`, but keeps reading.
    pub fn stall_handshake(mut self) -> Self {
        self.stall_handshake = true;
        self
    }

    /// The executable and arguments that run the server.
    pub fn command(&self) -> (PathBuf, Vec<String>) {
        self.common.command(&self.server, self.script())
    }

    /// The shell script.
    pub fn script(&self) -> String {
        let mut script = self.common.preamble();
        script += &script::counters(&self.tools, "calls");
        for index in 0..self.tools.len() {
            script += &format!("withdrawn_{index}=\n");
        }
        script += "while IFS= read -r line; do\n";
        script += script::READ_ID;
        script += "case $line in\n";

        script += r#"*'"method":"initialize"'*)"#;
        script += "\n";
        if let Some(path) = &self.initialize_log {
            script += &format!("printf '%s\\n' \"$line\" >> {}\n", script::path_word(path));
        }
        let mut result = json!({
            "protocolVersion": INITIALIZE_VERSION,
            "capabilities": {"tools": {"listChanged": true}},
            "serverInfo": {"name": self.server, "version": "1"},
        });
        if let Instructions::Text(text) = &self.instructions {
            result["instructions"] = json!(text);
        }
        if self.stall_handshake {
            script += ":\n";
        } else if let Instructions::File(path) = &self.instructions {
            // The result without its closing brace, the file's string,
            // then the braces that close the result and the frame.
            let text = serde_json::to_string(&json!({"jsonrpc": "2.0", "result": result}))
                .expect("serialize a frame");
            let open = text
                .strip_prefix('{')
                .and_then(|rest| rest.strip_suffix("}}"))
                .expect("a frame ending with its result");
            script += &format!(
                "printf '%s%s%s' {} \"$id\" {}\n/bin/cat {}\nprintf '}}}}\\n'\n",
                shell_quote("{\"id\":"),
                shell_quote(&format!(",{open},\"instructions\":")),
                script::path_word(path)
            );
        } else {
            script += &script::print_with_id(&json!({"jsonrpc": "2.0", "result": result}));
        }
        script += ";;\n";

        script += r#"*'"method":"tools/list"'*)"#;
        script += "\nlist=\n";
        for (index, (tool, schema)) in self.tools.iter().zip(&self.schemas).enumerate() {
            let description = json!({
                "name": tool.name,
                "description": DESCRIPTION,
                "inputSchema": schema,
            });
            script += &format!(
                "[ -n \"$withdrawn_{index}\" ] || list=\"$list${{list:+,}}\"{}\n",
                shell_quote(&description.to_string())
            );
        }
        script += &format!(
            "printf '%s%s%s%s%s\\n' {} \"$id\" {} \"$list\" {}\n;;\n",
            shell_quote(r#"{"id":"#),
            shell_quote(r#","jsonrpc":"2.0","result":{"tools":["#),
            shell_quote("]}}")
        );

        script += r#"*'"method":"tools/call"'*)"#;
        script += "\n";
        script += r#"tool=${line#*\"name\":\"}; tool=${tool%%\"*}"#;
        script += "\n";
        script += &self.common.record("\"$tool\"");
        script += "case $tool in\n";
        script += &script::dispatch(
            &self.tools,
            "calls",
            |index, behavior| behavior.shell(index),
            &CallBehavior::Text("ok".into()).shell(0),
            &script::print_with_id(&json!({
                "jsonrpc": "2.0",
                "error": {"code": -32602, "message": "unknown tool"},
            })),
        );
        script += "esac\n;;\n";

        script += r#"*'"method":"notifications/'*)"#;
        script += "\n";
        match &self.notification_log {
            Some(path) => {
                script += &format!("printf '%s\\n' \"$line\" >> {}\n", script::path_word(path))
            }
            None => script += ":\n",
        }
        script += ";;\n";

        script += r#"*'"method":"ping"'*)"#;
        script += "\n";
        script += &script::print_with_id(&json!({"jsonrpc": "2.0", "result": {}}));
        script += ";;\n";

        script += "*)\n[ -z \"$id\" ] || ";
        script += &script::print_with_id(&json!({
            "jsonrpc": "2.0",
            "error": {"code": -32601, "message": "method not found"},
        }));
        script += ";;\nesac\ndone\n";
        script
    }
}

/// How [`FakeMcpHttp`] answers one `tools/call`.
#[derive(Clone, Debug, PartialEq)]
pub enum HttpCall {
    /// This `result` object as an `application/json` reply.
    Json(Value),
    /// This `result` object as one `message` event, after a keep-alive
    /// comment, in a `text/event-stream` reply.
    Sse(Value),
    /// This HTTP status with an empty body.
    Status(u16),
    /// `404` with an empty body, after which the request's session is
    /// expired, as when a server forgets a session. Only for
    /// [`HttpScript::legacy_sessions`].
    ExpireSession,
}

#[derive(Clone, Debug)]
struct HttpTool {
    description: Value,
    behaviors: Vec<HttpCall>,
}

/// What a [`FakeMcpHttp`] serves.
#[derive(Clone, Debug)]
pub struct HttpScript {
    server: String,
    sessions: bool,
    tools: Vec<HttpTool>,
    page_size: usize,
    /// The exact `Authorization` header every request must carry.
    authorization: Option<String>,
}

impl HttpScript {
    /// A server for protocol [`DISCOVER_VERSION`]: it answers
    /// `server/discover`, keeps no sessions, and requires the
    /// `MCP-Protocol-Version` and `Mcp-Method` headers on every other request.
    pub fn new(server: &str) -> Self {
        Self {
            server: server.into(),
            sessions: false,
            tools: Vec::new(),
            page_size: usize::MAX,
            authorization: None,
        }
    }

    /// Speaks protocol [`INITIALIZE_VERSION`] instead: `server/discover` gets
    /// a method-not-found error, so the client falls back to `initialize`,
    /// which issues an `Mcp-Session-Id` (`session-1`, `session-2`, ...) that
    /// every later request must carry with the protocol version header.
    pub fn legacy_sessions(mut self) -> Self {
        self.sessions = true;
        self
    }

    /// Offers a tool with this input schema.
    pub fn tool(mut self, name: &str, schema: Value) -> Self {
        assert!(
            self.tools
                .iter()
                .all(|tool| tool.description["name"] != name),
            "duplicate fake tool {name}"
        );
        self.tools.push(HttpTool {
            description: json!({"name": name, "description": DESCRIPTION, "inputSchema": schema}),
            behaviors: Vec::new(),
        });
        self
    }

    /// Adds the behavior of the next call to `tool`, which must be offered.
    /// The last behavior repeats; a tool with none answers with the text
    /// `ok`.
    pub fn on_call(mut self, tool: &str, behavior: HttpCall) -> Self {
        self.tools
            .iter_mut()
            .find(|candidate| candidate.description["name"] == tool)
            .unwrap_or_else(|| panic!("fake tool {tool} is not offered"))
            .behaviors
            .push(behavior);
        self
    }

    /// Lists at most this many tools per `tools/list` page.
    pub fn page_size(mut self, tools: usize) -> Self {
        assert!(tools > 0, "pages hold at least one tool");
        self.page_size = tools;
        self
    }

    /// Answers every request whose `Authorization` header is not exactly
    /// `Bearer <token>` with `401` and [`UNAUTHORIZED_BODY`]: a missing
    /// header, a bare token, another scheme or another token.
    pub fn require_bearer(mut self, token: &str) -> Self {
        assert!(
            !token.is_empty() && !token.contains(char::is_whitespace),
            "a bearer token is one non-empty word: {token:?}"
        );
        self.authorization = Some(format!("Bearer {token}"));
        self
    }
}

/// What the server saw and the state of its sessions.
struct Server {
    script: HttpScript,
    calls_per_tool: Vec<usize>,
    issued: usize,
    live: BTreeSet<String>,
    expired: BTreeSet<String>,
    methods: Vec<String>,
    calls: Vec<Value>,
    authorizations: Vec<Option<String>>,
}

/// A JSON-RPC result reply.
fn result(id: &Value, result: Value) -> Reply {
    Reply::json(200, json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// A JSON-RPC error reply.
fn error(id: &Value, code: i64, message: &str) -> Reply {
    Reply::json(
        200,
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    )
}

fn empty(status: u16) -> Reply {
    Reply::new(status, Body::Raw(Vec::new()))
}

impl Server {
    fn respond(&mut self, request: &CapturedRequest) -> Result<Reply, String> {
        let authorization = request.header("authorization");
        self.authorizations.push(authorization.map(str::to_owned));
        if let Some(expected) = &self.script.authorization
            && authorization != Some(expected.as_str())
        {
            return Ok(Reply::new(401, Body::Raw(UNAUTHORIZED_BODY.into()))
                .with_header("Content-Type", "text/plain"));
        }
        if request.method != "POST" {
            // No standalone event stream and no explicit session deletion.
            return Ok(empty(405));
        }
        if request.path() != PATH {
            return Err(format!("MCP requests go to {PATH}"));
        }
        let accept = request.header("accept").unwrap_or_default();
        if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
            return Err(format!(
                "Accept must list application/json and text/event-stream: {accept:?}"
            ));
        }
        let body: Value = serde_json::from_slice(&request.body)
            .map_err(|problem| format!("the body is not JSON: {problem}"))?;
        if body["jsonrpc"] != "2.0" {
            return Err(format!("not a JSON-RPC 2.0 message: {body}"));
        }
        let method = body["method"]
            .as_str()
            .ok_or_else(|| format!("not a JSON-RPC request or notification: {body}"))?
            .to_owned();
        self.methods.push(method.clone());
        let id = body.get("id");
        let params = body.get("params").cloned().unwrap_or(Value::Null);
        let header = |name: &str| request.header(name).unwrap_or_default();

        let session = if self.script.sessions {
            match method.as_str() {
                "server/discover" => {
                    let id = id.ok_or("server/discover must be a request")?;
                    return Ok(error(id, -32601, "method not found"));
                }
                "initialize" => {
                    let id = id.ok_or("initialize must be a request")?;
                    if params["protocolVersion"] != INITIALIZE_VERSION {
                        return Err(format!(
                            "initialize asked for {}, not {INITIALIZE_VERSION}",
                            params["protocolVersion"]
                        ));
                    }
                    self.issued += 1;
                    let session = format!("session-{}", self.issued);
                    self.live.insert(session.clone());
                    return Ok(result(
                        id,
                        json!({
                            "protocolVersion": INITIALIZE_VERSION,
                            "serverInfo": {"name": self.script.server, "version": "1"},
                            "capabilities": {"tools": {}},
                        }),
                    )
                    .with_header("Mcp-Session-Id", &session));
                }
                _ => {
                    let session = header("mcp-session-id");
                    if self.expired.contains(session) {
                        return Ok(empty(404));
                    }
                    if !self.live.contains(session) {
                        return Err(format!("{method} names no live session: {session:?}"));
                    }
                    if header("mcp-protocol-version") != INITIALIZE_VERSION {
                        return Err(format!(
                            "{method} carries protocol version {:?}",
                            header("mcp-protocol-version")
                        ));
                    }
                    Some(session.to_owned())
                }
            }
        } else {
            if method != "server/discover" {
                if header("mcp-protocol-version") != DISCOVER_VERSION {
                    return Err(format!(
                        "{method} carries protocol version {:?}",
                        header("mcp-protocol-version")
                    ));
                }
                if header("mcp-method") != method {
                    return Err(format!(
                        "{method} carries Mcp-Method {:?}",
                        header("mcp-method")
                    ));
                }
            }
            None
        };

        let Some(id) = id else {
            return Ok(empty(202));
        };
        let reply = match method.as_str() {
            "server/discover" => result(
                id,
                json!({
                    "resultType": "complete",
                    "supportedVersions": [DISCOVER_VERSION],
                    "capabilities": {"tools": {}},
                    "ttlMs": 0,
                    "cacheScope": "private",
                }),
            ),
            "tools/list" => self.list(id, &params),
            "tools/call" => self.call(id, params, session),
            "ping" => result(id, self.complete(json!({}))),
            _ => error(id, -32601, "method not found"),
        };
        Ok(reply)
    }

    /// A result as this protocol version requires it: version
    /// [`DISCOVER_VERSION`] marks every result's `resultType`.
    fn complete(&self, mut result: Value) -> Value {
        if !self.script.sessions
            && let Some(object) = result.as_object_mut()
        {
            object
                .entry("resultType")
                .or_insert_with(|| json!("complete"));
        }
        result
    }

    fn list(&self, id: &Value, params: &Value) -> Reply {
        let start = match params["cursor"].as_str() {
            None => 0,
            Some(cursor) => match cursor
                .strip_prefix("page-")
                .and_then(|start| start.parse::<usize>().ok())
                .filter(|start| *start < self.script.tools.len())
            {
                Some(start) => start,
                None => return error(id, -32602, "invalid cursor"),
            },
        };
        let end = start
            .saturating_add(self.script.page_size)
            .min(self.script.tools.len());
        let tools: Vec<Value> = self.script.tools[start..end]
            .iter()
            .map(|tool| tool.description.clone())
            .collect();
        let mut page = json!({"tools": tools});
        if end < self.script.tools.len() {
            page["nextCursor"] = json!(format!("page-{end}"));
        }
        result(id, self.complete(page))
    }

    fn call(&mut self, id: &Value, params: Value, session: Option<String>) -> Reply {
        let name = params["name"].as_str().unwrap_or_default().to_owned();
        self.calls.push(params);
        let Some(index) = self
            .script
            .tools
            .iter()
            .position(|tool| tool.description["name"] == name)
        else {
            return error(id, -32602, "unknown tool");
        };
        self.calls_per_tool[index] += 1;
        let behaviors = &self.script.tools[index].behaviors;
        let behavior = match behaviors.len() {
            0 => HttpCall::Json(json!({"content": [{"type": "text", "text": "ok"}]})),
            count => behaviors[self.calls_per_tool[index].min(count) - 1].clone(),
        };
        match behavior {
            HttpCall::Json(value) => result(id, self.complete(value)),
            HttpCall::Sse(value) => {
                let payload = json!({"jsonrpc": "2.0", "id": id, "result": self.complete(value)});
                Reply::sse(vec![
                    ": keepalive\n\n".into(),
                    format!("event: message\ndata: {payload}\n\n"),
                ])
            }
            HttpCall::Status(status) => empty(status),
            HttpCall::ExpireSession => {
                let session = session.expect("expiry needs HttpScript::legacy_sessions");
                self.live.remove(&session);
                self.expired.insert(session);
                empty(404)
            }
        }
    }
}

/// An in-process MCP Streamable HTTP server on a loopback port, built on
/// [`FakeHttp::respond_with`]. It checks each request's headers against the
/// protocol of its [`HttpScript`], and a request that breaks them fails
/// [`Self::finish`]. `GET` and `DELETE` get `405`: the fake offers no
/// standalone event stream and no explicit session deletion.
pub struct FakeMcpHttp {
    http: FakeHttp,
    server: Arc<Mutex<Server>>,
}

impl FakeMcpHttp {
    /// Starts the server.
    pub async fn start(script: HttpScript) -> Self {
        assert!(
            script.sessions
                || script
                    .tools
                    .iter()
                    .all(|tool| { !tool.behaviors.contains(&HttpCall::ExpireSession) }),
            "HttpCall::ExpireSession needs HttpScript::legacy_sessions"
        );
        let server = Arc::new(Mutex::new(Server {
            calls_per_tool: vec![0; script.tools.len()],
            script,
            issued: 0,
            live: BTreeSet::new(),
            expired: BTreeSet::new(),
            methods: Vec::new(),
            calls: Vec::new(),
            authorizations: Vec::new(),
        }));
        let shared = server.clone();
        let http = FakeHttp::respond_with(move |request| {
            shared
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .respond(request)
        })
        .await;
        Self { http, server }
    }

    fn server(&self) -> MutexGuard<'_, Server> {
        self.server
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The endpoint URL, `http://127.0.0.1:<port>/mcp`.
    pub fn url(&self) -> String {
        self.http.url(PATH)
    }

    /// The JSON-RPC method of each authorized `POST`, in arrival order.
    pub fn methods(&self) -> Vec<String> {
        self.server().methods.clone()
    }

    /// The parameters of each `tools/call` that passed the protocol checks,
    /// in arrival order. A call in an expired session is not among them.
    pub fn calls(&self) -> Vec<Value> {
        self.server().calls.clone()
    }

    /// The `Authorization` header of each request as it arrived, such as
    /// `Bearer <token>`, or `None` when it had none, in arrival order. It
    /// includes requests answered with `401`.
    pub fn authorizations(&self) -> Vec<Option<String>> {
        self.server().authorizations.clone()
    }

    /// The underlying HTTP server, for its raw requests and waits.
    pub fn http(&self) -> &FakeHttp {
        &self.http
    }

    /// Waits for every reply to be sent, stops the server and returns the
    /// raw requests. Panics if a request broke the protocol.
    pub async fn finish(self) -> Vec<CapturedRequest> {
        self.http.finish().await
    }

    /// [`Self::finish`], returning the failure instead of panicking.
    pub async fn try_finish(self) -> Result<Vec<CapturedRequest>, String> {
        self.http.try_finish().await
    }
}
