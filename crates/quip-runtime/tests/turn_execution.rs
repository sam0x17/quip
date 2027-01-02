#![cfg(all(feature = "client", feature = "server"))]

use quip_runtime::{Client, EnvironmentStore, ExecutionConfig, RuntimeError, RuntimePaths};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    future::Future,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

#[path = "turn_execution/agents.rs"]
mod agents;
#[path = "turn_execution/anonymous.rs"]
mod anonymous;
#[path = "failure_matrix/backend.rs"]
mod backend_failures;
#[path = "turn_execution/browser.rs"]
mod browser;
#[path = "turn_execution/builtin_skills.rs"]
mod builtin_skills;
#[path = "turn_execution/chat_models.rs"]
mod chat_models;
#[path = "turn_execution/chat_references.rs"]
mod chat_references;
#[path = "turn_execution/chat_setup.rs"]
mod chat_setup;
#[path = "turn_execution/child_permissions.rs"]
mod child_permissions;
#[path = "turn_execution/claude.rs"]
mod claude;
#[path = "turn_execution/codex.rs"]
mod codex;
#[path = "turn_execution/environment.rs"]
mod environment;
#[path = "turn_execution/extensions.rs"]
mod extensions;
#[path = "turn_execution/external_mail.rs"]
mod external_mail;
#[path = "turn_execution/first_turn.rs"]
mod first_turn;
#[path = "turn_execution/goals.rs"]
mod goals;
#[path = "turn_execution/imports.rs"]
mod imports;
#[path = "turn_execution/job_ack.rs"]
mod job_ack;
#[path = "turn_execution/live.rs"]
mod live;
#[path = "turn_execution/mcp.rs"]
mod mcp;
#[path = "turn_execution/mcp_host.rs"]
mod mcp_host;
#[path = "turn_execution/measured.rs"]
mod measured;
#[path = "turn_execution/media.rs"]
mod media;
#[path = "turn_execution/memory.rs"]
mod memory;
#[path = "failure_matrix/memory.rs"]
mod memory_failures;
#[path = "turn_execution/observer.rs"]
mod observer;
#[path = "turn_execution/permission_goals.rs"]
mod permission_goals;
#[path = "turn_execution/permission_notes.rs"]
mod permission_notes;
#[path = "turn_execution/permissions_live.rs"]
mod permissions_live;
#[path = "turn_execution/project_trust.rs"]
mod project_trust;
#[path = "turn_execution/provider_checks.rs"]
mod provider_checks;
#[path = "turn_execution/queue_modes.rs"]
mod queue_modes;
#[path = "turn_execution/quip_paths.rs"]
mod quip_paths;
#[path = "turn_execution/refusals.rs"]
mod refusals;
#[path = "turn_execution/reload.rs"]
mod reload;
#[path = "turn_execution/reply_first.rs"]
mod reply_first;
#[path = "turn_execution/resources.rs"]
mod resources;
#[path = "turn_execution/retry.rs"]
mod retry;
#[path = "turn_execution/settings.rs"]
mod settings;
#[path = "turn_execution/settings_reads.rs"]
mod settings_reads;
#[path = "turn_execution/supersede.rs"]
mod supersede;
#[path = "turn_execution/system_files.rs"]
mod system_files;
#[path = "turn_execution/tool_patch.rs"]
mod tool_patch;
#[path = "turn_execution/tool_selection.rs"]
mod tool_selection;
#[path = "turn_execution/tool_summaries.rs"]
mod tool_summaries;
#[path = "turn_execution/update_handoff.rs"]
mod update_handoff;

/// What a tool result's model-visible `text` holds without the
/// `<untrusted-ID …>` and `</untrusted-ID>` delimiters that enclose every
/// tool result Quip does not write itself under the default `[security]`
/// settings: the data, then anything Quip put after the footer, such as an
/// agent permissions note. Text without a delimiter is returned as it is.
fn without_delimiters(text: &str) -> String {
    let Some(rest) = text.strip_prefix("<untrusted-") else {
        return text.to_owned();
    };
    let id = &rest[..rest.find([' ', '>']).expect("delimiter header")];
    let footer = format!("\n</untrusted-{id}>");
    let (_, body) = rest.split_once('\n').expect("delimiter header line");
    let (data, after) = body
        .split_once(&footer)
        .unwrap_or_else(|| panic!("unclosed delimiter: {text}"));
    format!("{data}{after}")
}

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(10), future)
        .await
        .expect("fixture operation must complete without an unbounded wait")
}

/// Writes an executable script through a child `sh`, so this process never
/// holds it open for writing. A descriptor opened here would be copied into
/// any process another test thread is starting at that moment, and Linux
/// refuses to execute a file that is open for writing anywhere ("Text file
/// busy").
fn write_executable(path: &std::path::Path, script: &str) {
    use std::io::Write;
    let mut writer = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());
}

struct Fixture {
    _directory: tempfile::TempDir,
    paths: RuntimePaths,
    cwd: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("quip-turn-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let paths = RuntimePaths::new(
            directory.path().join("state"),
            directory.path().join("config"),
        )
        .unwrap();
        let cwd = directory.path().join("project with spaces");
        for path in [&paths.state, &paths.config, &cwd] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        Self {
            _directory: directory,
            paths,
            cwd: fs::canonicalize(cwd).unwrap(),
        }
    }

    async fn start(&self, endpoint: &str) -> (Daemon, Client) {
        let mut config = ExecutionConfig::qwen(
            endpoint,
            "fixture-qwen",
            // These fixtures use file tools only. The helper must exist, but
            // must never be invoked by the fake model's supplied calls. This
            // binary has a harness, so it cannot serve as a shell's gate or
            // guard; tests that run a shell are in real_shell.rs.
            std::env::current_exe().unwrap(),
            65_536,
            4096,
        )
        .unwrap();
        // A replay must succeed even while the original occupies this sole slot.
        config.max_active_runs = 1;
        self.start_config(Some(config)).await
    }

    async fn start_config(&self, config: Option<ExecutionConfig>) -> (Daemon, Client) {
        self.start_options(quip_runtime::ServeOptions {
            execution: config,
            ..Default::default()
        })
        .await
    }

    async fn start_options(&self, options: quip_runtime::ServeOptions) -> (Daemon, Client) {
        let (shutdown, receiver) = oneshot::channel();
        let paths = self.paths.clone();
        let task = tokio::spawn(async move {
            let shutdown = async {
                let _ = receiver.await;
            };
            quip_runtime::serve_with_options(paths, options, shutdown).await
        });
        let mut daemon = Daemon {
            shutdown: Some(shutdown),
            task: Some(task),
        };
        let client = bounded(async {
            loop {
                match Client::connect(&self.paths).await {
                    Ok(client) => break client,
                    Err(RuntimeError::Io(error))
                        if matches!(
                            error.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) => {}
                    Err(error) => panic!("could not connect to fixture daemon: {error}"),
                }
                if daemon.task.as_ref().unwrap().is_finished() {
                    panic!(
                        "fixture daemon exited before accepting clients: {:?}",
                        daemon.task.take().unwrap().await
                    );
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        (daemon, client)
    }

    fn ephemeral_create(&self) -> ClientAction {
        // An empty captured environment keeps fixture turns independent of the
        // developer's global skills and prompt resources.
        ClientAction::OpenEphemeral {
            request: Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: self.cwd.to_string_lossy().into_owned(),
                name: String::new(),
                environment: None,
                tools: None,
            })),
            environment: InlineEnvironment(String::new()),
        }
    }

    async fn session(&self, client: &mut Client) -> Session {
        self.session_with_environment(
            client,
            vec![
                (OsString::from("SHELL"), OsString::from("/bin/sh")),
                (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
                (
                    OsString::from("PRIVATE_TEST_VALUE"),
                    OsString::from("never put this in model context"),
                ),
            ],
        )
        .await
    }

    async fn session_with_environment(
        &self,
        client: &mut Client,
        variables: Vec<(OsString, OsString)>,
    ) -> Session {
        let environment = EnvironmentStore::open(&self.paths.state)
            .unwrap()
            .save(variables)
            .unwrap();
        let response = ask(
            client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: self.cwd.to_str().unwrap().into(),
                name: "daemon turn fixture".into(),
                environment: Some(environment),
                tools: None,
            }))),
        )
        .await;
        let CommandResult::Session(session) = command(response).result else {
            panic!("expected session");
        };
        session
    }
}

struct Daemon {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<quip_runtime::Result<()>>>,
}

impl Daemon {
    async fn stop(mut self) {
        self.shutdown.take().unwrap().send(()).unwrap();
        bounded(self.task.as_mut().unwrap()).await.unwrap().unwrap();
        self.task.take();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

struct ProviderTask(Option<JoinHandle<Vec<Value>>>);

impl ProviderTask {
    async fn finish(mut self) -> Vec<Value> {
        let requests = bounded(self.0.as_mut().unwrap()).await.unwrap();
        self.0.take();
        requests
    }
}

impl Drop for ProviderTask {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    bounded(client.request(action)).await.unwrap()
}

/// A journal transition can be visible before its executor exits. For
/// successful test setup only, repeat the same turn command on that
/// precise refusal. Tests of admission errors use the raw client.
async fn accept_turn(client: &mut Client, action: ClientAction) -> CommandOutcome {
    bounded(async {
        let mut delay = Duration::from_millis(5);
        loop {
            match client.request(action.clone()).await {
                Ok(response) => return command(response),
                Err(RuntimeError::Remote(error))
                    if error.code == ErrorCode::Busy && error.message == EXECUTOR_FINISHING => {}
                Err(error) => panic!("turn command failed: {error}"),
            }
            sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(100));
        }
    })
    .await
}

fn command(response: ServerResult) -> CommandOutcome {
    let ServerResult::Command(outcome) = response else {
        panic!("expected command receipt, got {response:?}");
    };
    *outcome
}

fn prompt(session: &Session, revision: Revision) -> CommandRequest {
    CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: revision,
        user_node_id: NodeId::new(),
        message: Message::text(
            Role::User,
            "Write output.txt, read it, and report the result.",
        ),
        from_queue: None,
        supersede: None,
    })
}

async fn get_run(client: &mut Client, id: RunId) -> Run {
    let ServerResult::Run(run) = ask(client, ClientAction::GetRun { run_id: id }).await else {
        panic!("expected run");
    };
    run
}

async fn finished_run(client: &mut Client, id: RunId) -> Run {
    bounded(async {
        loop {
            let run = get_run(client, id).await;
            if !matches!(run.state, RunState::Running | RunState::Waiting) {
                break run;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

async fn history(client: &mut Client, branch_id: BranchId) -> Vec<ConversationNode> {
    let ServerResult::Nodes(mut nodes) = ask(
        client,
        ClientAction::ReadBranch {
            branch_id,
            before: None,
            limit: 100,
            compact: false,
        },
    )
    .await
    else {
        panic!("expected history");
    };
    nodes.reverse();
    nodes
}

async fn invocations(client: &mut Client, run_id: RunId) -> Vec<ToolInvocation> {
    let ServerResult::Tools(tools) = ask(
        client,
        ClientAction::ListRunTools {
            run_id,
            after: None,
            limit: 100,
        },
    )
    .await
    else {
        panic!("expected tools");
    };
    tools
}

async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    (listener, endpoint)
}

async fn request(listener: &TcpListener) -> (TcpStream, Value) {
    let (stream, _) = bounded(listener.accept()).await.unwrap();
    read_request(stream).await
}

/// The next request if one arrives within `wait`. Only the accept is timed:
/// a request accepted just before `wait` ends is read in full, as dropping
/// it half read would fail the model call it carries.
async fn request_within(listener: &TcpListener, wait: Duration) -> Option<(TcpStream, Value)> {
    let (stream, _) = timeout(wait, listener.accept()).await.ok()?.unwrap();
    Some(read_request(stream).await)
}

async fn read_request(mut stream: TcpStream) -> (TcpStream, Value) {
    let request = quip_test_support::http::receive(&mut stream).await;
    (stream, request.chat_request())
}

fn delta(value: Value, finish: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":value,"finish_reason":finish}]})
    )
}

fn tool(id: &str, name: &str, arguments: Value) -> String {
    quip_test_support::sse::text("I'll check.") + &silent_tool(id, name, arguments)
}

/// A complete call without a reply, for continuations and non-user turns.
fn silent_tool(id: &str, name: &str, arguments: Value) -> String {
    delta(
        json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]}),
        json!("tool_calls"),
    ) + "data: [DONE]\n\n"
}

/// Stops the daemon as `kill -9` would: its task ends where it is, with no
/// shutdown, and the next daemon finds the journal as the crash left it.
async fn crash(fixture: &Fixture, mut daemon: Daemon) {
    let task = daemon.task.take().unwrap();
    task.abort();
    let _ = task.await;
    drop(daemon);
    bounded(async {
        loop {
            if let Ok(guard) = quip_runtime::StateGuard::acquire(&fixture.paths) {
                drop(guard);
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

async fn reject_capacity(call: &mut TcpStream) {
    let error = r#"{"error":{"code":"context_length_exceeded","message":"Fixture context capacity exceeded"}}"#;
    let response = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
        error.len()
    );
    bounded(call.write_all(response.as_bytes())).await.unwrap();
    bounded(call.shutdown()).await.unwrap();
}

async fn reply(stream: &mut TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    bounded(stream.write_all(response.as_bytes()))
        .await
        .unwrap();
    bounded(stream.shutdown()).await.unwrap();
}

fn receipt_run(receipt: &CommandOutcome) -> Run {
    let CommandResult::Run(run) = &receipt.result else {
        panic!("expected run receipt");
    };
    run.clone()
}

#[tokio::test]
async fn stale_ephemeral_start_cannot_repeat_a_previous_daemons_external_effect() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let create = fixture.ephemeral_create();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let created = command(ask(&mut client, create.clone()).await);
    let CommandResult::Session(session) = created.result else {
        panic!("expected session")
    };
    let turn = prompt(&session, 0);
    let Command::BeginTurn { id, .. } = turn.command else {
        panic!("expected begin_turn")
    };
    drop(client);
    daemon.stop().await;
    {
        let mut durable = quip_store::Store::open(fixture.paths.database()).unwrap();
        assert!(
            durable
                .start_ephemeral_effect(id, ToolInvocationId::new())
                .unwrap()
        );
    }
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let _ = ask(&mut client, create).await;
    assert!(matches!(
        client
            .request(ClientAction::StartTurn(Box::new(turn)))
            .await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        }))
    ));
    assert!(
        timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err()
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn session_totals_omit_only_the_model_rows_for_the_requested_read() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(None).await;
    let session = fixture.session(&mut client).await;
    let session_id = session.id;
    let usage = TokenUsage {
        input: 81,
        output: 13,
        cache_read: 17,
        ..Default::default()
    };
    for (expected_revision, model) in [(0, "alpha"), (1, "beta")] {
        let message = Message {
            model: Some(model.into()),
            usage: Some(usage.clone()),
            ..Message::text(Role::Assistant, "Answer")
        };
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
                session_id,
                branch_id: session.active_branch,
                expected_revision,
                id: NodeId::new(),
                payload: NodePayload::Message(message),
                lease: None,
                consume_mail: None,
            }))),
        )
        .await;
    }
    let action = ClientAction::GetSessionStats {
        session_id,
        aggregate_only: false,
    };
    let ServerResult::SessionStats(report) = ask(&mut client, action.clone()).await else {
        panic!("expected statistics");
    };
    assert_eq!(report.by_model.len(), 2);
    assert_eq!(report.usage.input, 162);
    assert_eq!(report.usage.output, 26);
    let mut totals = report.clone();
    totals.by_model.clear();
    assert!(json!(totals).get("by_model").is_none());

    // A proxy must forward the hint only for this request. The absent and
    // explicit false cases both preserve the full reply for old clients.
    for hint in [Some(true), None, Some(false)] {
        let request = ClientRequest {
            version: PROTOCOL_VERSION,
            request_id: CommandId::new(),
            action: action.clone(),
        };
        let mut frame = json!(request);
        let data = &mut frame["action"]["data"];
        assert_eq!(*data, json!({"session_id": session_id}));
        if let Some(value) = hint {
            data["aggregate_only"] = value.into();
        }
        let mut input = serde_json::to_vec(&frame).unwrap();
        input.push(b'\n');
        let mut output = Vec::new();
        bounded(quip_runtime::proxy_ipc(
            &mut client,
            &mut input.as_slice(),
            &mut output,
        ))
        .await
        .unwrap();
        let response: ServerResponse = serde_json::from_slice(&output).unwrap();
        assert_eq!(response.request_id, request.request_id);
        let ServerResult::SessionStats(stats) = response.result.unwrap() else {
            panic!("expected statistics");
        };
        assert_eq!(&stats, if hint == Some(true) { &totals } else { &report });
    }
    assert!(matches!(ask(&mut client, action).await,
        ServerResult::SessionStats(stats) if stats == report));
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn idle_ephemeral_side_connections_require_the_original_creation() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut owner) = fixture.start(&endpoint).await;
    let mut side = Client::connect(&fixture.paths).await.unwrap();
    let saved = fixture.session(&mut side).await;
    let create = fixture.ephemeral_create();
    let ClientAction::OpenEphemeral { request, .. } = &create else {
        unreachable!()
    };
    let creation = request.id;
    let CommandResult::Session(chat) = command(ask(&mut owner, create).await).result else {
        panic!("expected a temporary chat");
    };
    let session_id = chat.id;
    let join = ClientAction::BindEphemeral {
        session_id,
        creation,
    };
    let totals = ClientAction::GetSessionStats {
        session_id,
        aggregate_only: true,
    };
    for refused in [
        totals.clone(),
        ClientAction::BindSession { session_id },
        ClientAction::BindEphemeral {
            session_id,
            creation: CommandId::new(),
        },
        ClientAction::BindEphemeral {
            session_id: saved.id,
            creation,
        },
    ] {
        assert!(matches!(
            bounded(side.request(refused)).await,
            Err(RuntimeError::Remote(ProtocolError {
                code: ErrorCode::NotFound,
                ..
            }))
        ));
    }
    assert!(matches!(ask(&mut side, ClientAction::ListEphemeral).await,
        ServerResult::Sessions(rows) if rows.is_empty()));
    assert!(matches!(ask(&mut side, join.clone()).await,
        ServerResult::BoundSession { session, ephemeral: true } if session == chat));
    assert!(matches!(
        ask(&mut side, totals).await,
        ServerResult::SessionStats(_)
    ));
    assert!(matches!(
        ask(
            &mut side,
            ClientAction::GetSessionStats {
                session_id,
                aggregate_only: false
            }
        )
        .await,
        ServerResult::SessionStats(_)
    ));
    assert!(matches!(
        ask(
            &mut side,
            ClientAction::ListExtensionCommands {
                session_id,
                reload: false
            }
        )
        .await,
        ServerResult::ExtensionCommands(_)
    ));
    for client in [&mut owner, &mut side] {
        ask(
            client,
            ClientAction::BindSession {
                session_id: saved.id,
            },
        )
        .await;
    }
    assert!(matches!(
        bounded(side.request(join)).await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::NotFound,
            ..
        }))
    ));
    // Reusing a public session ID cannot redirect delayed reads to a new chat.
    let mut replacement = fixture.ephemeral_create();
    let ClientAction::OpenEphemeral { request, .. } = &mut replacement else {
        unreachable!()
    };
    let Command::CreateSession { id, .. } = &mut request.command else {
        unreachable!()
    };
    *id = session_id;
    ask(&mut owner, replacement).await;
    assert!(matches!(
        bounded(side.request(ClientAction::BindEphemeral {
            session_id,
            creation
        }))
        .await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::NotFound,
            ..
        }))
    ));
    drop((owner, side));
    daemon.stop().await;
}

#[tokio::test]
async fn ephemeral_turn_detaches_replays_only_its_receipt_and_disappears_on_completion() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut original) = fixture.start(&endpoint).await;
    let create = fixture.ephemeral_create();
    let receipt = command(ask(&mut original, create.clone()).await);
    let CommandResult::Session(ref session) = receipt.result else {
        panic!("expected session")
    };
    let id = session.id;
    let start = prompt(session, 0);
    let turn = command(
        ask(
            &mut original,
            ClientAction::StartTurn(Box::new(start.clone())),
        )
        .await,
    );
    let run = receipt_run(&turn);
    let (mut stream, _) = request(&listener).await;
    drop(original);

    let mut observer = Client::connect(&fixture.paths).await.unwrap();
    assert!(
        matches!(ask(&mut observer, ClientAction::ListEphemeral).await,
        ServerResult::Sessions(rows) if rows.len() == 1 && rows[0].id == id)
    );
    assert!(
        matches!(ask(&mut observer, ClientAction::ReadEvents { after: 0, limit: 100 }).await,
        ServerResult::Events(events) if events.is_empty())
    );
    assert!(matches!(
        ask(&mut observer, ClientAction::BindSession { session_id: id }).await,
        ServerResult::BoundSession {
            ephemeral: true,
            ..
        }
    ));
    assert_eq!(command(ask(&mut observer, create).await), receipt);
    assert_eq!(
        command(ask(&mut observer, ClientAction::StartTurn(Box::new(start))).await),
        turn
    );

    let answer = "ephemeral-private-answer-123479";
    reply(
        &mut stream,
        &(delta(json!({"content":answer}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut observer, run.id).await.state,
        RunState::Completed
    );
    let mut picker = Client::connect(&fixture.paths).await.unwrap();
    bounded(async {
        while !matches!(ask(&mut picker, ClientAction::ListEphemeral).await, ServerResult::Sessions(rows) if rows.is_empty()) {
            sleep(Duration::from_millis(5)).await;
        }
    }).await;
    assert!(
        picker
            .request(ClientAction::BindSession { session_id: id })
            .await
            .is_err()
    );
    let nodes = history(&mut observer, session.active_branch).await;
    assert!(serde_json::to_string(&nodes).unwrap().contains(answer));
    drop((observer, picker));
    daemon.stop().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    assert!(
        matches!(ask(&mut client, ClientAction::ListEphemeral).await, ServerResult::Sessions(rows) if rows.is_empty())
    );
    assert!(
        client
            .request(ClientAction::GetRun { run_id: run.id })
            .await
            .is_err()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn detached_turn_executes_once_and_survives_daemon_restart() {
    let (listener, endpoint) = listener().await;
    let (seen, received) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&listener).await;
        seen.send(()).unwrap();
        bounded(resume).await.unwrap();
        reply(
            &mut stream,
            &tool(
                "write-once",
                "write",
                json!({"path":"output.txt","content":"written once\n"}),
            ),
        )
        .await;
        let (mut stream, second) = request(&listener).await;
        let messages = second["messages"].as_array().unwrap();
        let write_call = messages
            .iter()
            .find_map(|message| {
                message["tool_calls"]
                    .as_array()?
                    .iter()
                    .find(|call| call["function"]["name"] == "write")
            })
            .expect("assistant write call must be replayed with the result");
        assert!(messages.iter().any(|message| {
            message["role"] == "tool"
                && message["tool_call_id"] == write_call["id"]
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("output.txt"))
        }));
        reply(
            &mut stream,
            &silent_tool("read-once", "read", json!({"path":"output.txt"})),
        )
        .await;
        let (mut stream, third) = request(&listener).await;
        assert!(third["messages"].as_array().unwrap().iter().any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("written once"))
        }));
        reply(
            &mut stream,
            &(delta(
                json!({"content":"The saved file contains written once."}),
                json!("stop"),
            ) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first, second, third]
    })));
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let start = prompt(&session, 0);
    let accepted = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(start.clone())),
        )
        .await,
    );
    let run = receipt_run(&accepted);
    bounded(received).await.unwrap();
    let replay = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(start.clone())),
        )
        .await,
    );
    assert_eq!(
        replay, accepted,
        "replay must bypass occupied active-run capacity"
    );
    drop(client);
    release.send(()).unwrap();

    let mut observer = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let completed = finished_run(&mut observer, run.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    let requests = provider.finish().await;
    assert_eq!(requests.len(), 3);
    assert!(
        !serde_json::to_string(&requests)
            .unwrap()
            .contains("never put this in model context")
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("output.txt")).unwrap(),
        "written once\n"
    );
    let tools = invocations(&mut observer, run.id).await;
    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .all(|tool| tool.state == ToolState::Settled && tool.result_node_id.is_some())
    );
    let before = history(&mut observer, session.active_branch).await;
    assert_eq!(before.iter().filter(|node| matches!(&node.payload, NodePayload::Message(message) if message.role == Role::User)).count(), 1);
    assert_eq!(before.iter().filter(|node| matches!(&node.payload, NodePayload::Message(message) if message.role == Role::Tool)).count(), 2);
    assert_eq!(before.iter().filter(|node| matches!(&node.payload, NodePayload::Message(message)
        if message.role == Role::Assistant && message.content.iter().any(|block|
            matches!(block, ContentBlock::Text { text, .. } if text == "The saved file contains written once.")))).count(), 1);

    // Environment/path checks must not invalidate an already durable receipt.
    fs::rename(&fixture.cwd, fixture.cwd.with_file_name("moved project")).unwrap();
    assert_eq!(
        command(
            ask(
                &mut observer,
                ClientAction::StartTurn(Box::new(start.clone()))
            )
            .await
        ),
        accepted
    );
    drop(observer);
    daemon.stop().await;
    let (daemon, mut observer) = fixture.start(&endpoint).await;
    assert_eq!(get_run(&mut observer, run.id).await, completed);
    assert_eq!(history(&mut observer, session.active_branch).await, before);
    assert_eq!(
        command(ask(&mut observer, ClientAction::StartTurn(Box::new(start))).await),
        accepted
    );
    assert_eq!(invocations(&mut observer, run.id).await, tools);
    drop(observer);
    daemon.stop().await;
}

#[tokio::test]
async fn invalid_start_and_direct_actor_commands_leave_no_partial_prompt() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let stale = prompt(&session, 1);
    let error = bounded(client.request(ClientAction::StartTurn(Box::new(stale))))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        })
    ));
    for command in [
        prompt(&session, 0),
        CommandRequest::new(Command::BeginRun {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
        }),
        // Only the executor may schedule or settle an automatic model retry.
        CommandRequest::new(Command::RecordModelRetry {
            lease: RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
            update: ModelRetryUpdate::Begin,
        }),
    ] {
        let error = bounded(client.request(ClientAction::Execute(Box::new(command))))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::Remote(ProtocolError {
                code: ErrorCode::InvalidRequest,
                ..
            })
        ));
    }
    assert!(history(&mut client, session.active_branch).await.is_empty());
    let ServerResult::Runs(runs) = ask(
        &mut client,
        ClientAction::ListRuns {
            session_id: Some(session.id),
            after: None,
            limit: 100,
        },
    )
    .await
    else {
        panic!("expected runs");
    };
    assert!(
        runs.is_empty(),
        "rejected starts must not leave running records"
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn cancelled_inference_stays_paused_after_restart_and_resumes_without_executing_tools() {
    let (listener, endpoint) = listener().await;
    let (sent, response_started) = oneshot::channel();
    let (resumed_seen, resumed_received) = oneshot::channel();
    let (release, proceed) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&listener).await;
        let body = delta(
            json!({"content":"Preparing a write.","tool_calls":[{"index":0,"id":"never-write","type":"function","function":{"name":"write","arguments":"{\"path\":\"output.txt\","}}]}),
            Value::Null,
        );
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
        stream
            .write_all(format!("{:x}\r\n{body}\r\n", body.len()).as_bytes())
            .await
            .unwrap();
        sent.send(()).unwrap();
        let mut byte = [0];
        match bounded(stream.read(&mut byte)).await {
            Ok(0) => {}
            Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
            result => panic!("cancel must close the inference stream: {result:?}"),
        }
        let (mut stream, second) = request(&listener).await;
        assert!(
            !serde_json::to_string(&second["messages"])
                .unwrap()
                .contains("never-write")
        );
        resumed_seen.send(()).unwrap();
        bounded(proceed).await.unwrap();
        reply(
            &mut stream,
            &(delta(
                json!({"content":"Resumed without executing the interrupted write."}),
                json!("stop"),
            ) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first, second]
    })));
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let accepted = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = receipt_run(&accepted);
    bounded(response_started).await.unwrap();
    // Socket delivery does not prove a delta has been consumed. This tests
    // cancellation of live inference; the truncation fixture below separately
    // proves partial text and tool arguments are preserved without execution.
    let cancel = CommandRequest::new(Command::RequestRunPause { lease: run.lease() });
    let pause_receipt = command(
        ask(
            &mut client,
            ClientAction::CancelTurn(Box::new(cancel.clone())),
        )
        .await,
    );
    let cancelled = finished_run(&mut client, run.id).await;
    assert_eq!(cancelled.state, RunState::Paused, "{:?}", cancelled.reason);
    assert!(invocations(&mut client, run.id).await.is_empty());
    assert!(!fixture.cwd.join("output.txt").exists());
    let nodes = history(&mut client, session.active_branch).await;
    assert!(
        nodes
            .iter()
            .any(|node| matches!(node.payload, NodePayload::InterruptedAssistant { .. }))
    );
    assert!(!nodes.iter().any(|node| matches!(&node.payload, NodePayload::Message(message) if message.content.iter().any(|block| matches!(block, ContentBlock::ToolCall { .. })))));
    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    assert_eq!(get_run(&mut client, run.id).await, cancelled);
    let resume = CommandRequest::new(Command::ResumeRun {
        run_id: run.id,
        expected_epoch: cancelled.epoch,
    });
    let resumed = command(
        ask(
            &mut client,
            ClientAction::ResumeTurn(Box::new(resume.clone())),
        )
        .await,
    );
    assert!(receipt_run(&resumed).epoch > cancelled.epoch);
    bounded(resumed_received).await.unwrap();
    assert_eq!(
        command(ask(&mut client, ClientAction::CancelTurn(Box::new(cancel))).await),
        pause_receipt
    );
    release.send(()).unwrap();
    let completed = finished_run(&mut client, run.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    assert_eq!(
        command(ask(&mut client, ClientAction::ResumeTurn(Box::new(resume))).await),
        resumed
    );
    assert!(invocations(&mut client, run.id).await.is_empty());
    assert!(!fixture.cwd.join("output.txt").exists());
    assert_eq!(provider.finish().await.len(), 2);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn truncated_response_preserves_partial_text_and_never_dispatches_tool() {
    let (listener, endpoint) = listener().await;
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, request) = request(&listener).await;
        let body = delta(
            json!({"content":"Visible interrupted progress.","tool_calls":[{"index":0,"id":"incomplete-write","type":"function","function":{"name":"write","arguments":"{\"path\":\"output.txt\","}}]}),
            Value::Null,
        );
        reply(&mut stream, &body).await;
        vec![request]
    })));
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let accepted = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = receipt_run(&accepted);
    let stopped = finished_run(&mut client, run.id).await;
    assert_eq!(stopped.state, RunState::Blocked, "{:?}", stopped.reason);
    let nodes = history(&mut client, session.active_branch).await;
    let interrupted: Vec<_> = nodes
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::InterruptedAssistant {
                content,
                partial_response,
                ..
            } => Some((content, partial_response)),
            _ => None,
        })
        .collect();
    assert_eq!(interrupted.len(), 1);
    assert!(interrupted[0].0.iter().any(|block| matches!(block, ContentBlock::Text { text, .. } if text == "Visible interrupted progress.")));
    assert!(
        !interrupted[0]
            .0
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
    );
    assert!(
        serde_json::to_string(interrupted[0].1)
            .unwrap()
            .contains("incomplete-write")
    );
    assert!(invocations(&mut client, run.id).await.is_empty());
    assert!(!fixture.cwd.join("output.txt").exists());
    assert_eq!(provider.finish().await.len(), 1);
    drop(client);
    daemon.stop().await;
}

/// Sends `ArchiveSession` for the chat at its current revision.
async fn archive(client: &mut Client, session: &Session) -> Result<ServerResult, RuntimeError> {
    let ServerResult::Session(current) = ask(
        client,
        ClientAction::GetSession {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected session");
    };
    let archive = CommandRequest::new(Command::ArchiveSession {
        session_id: session.id,
        expected_revision: current.metadata_revision,
    });
    bounded(client.request(ClientAction::Execute(Box::new(archive)))).await
}

fn busy(result: Result<ServerResult, RuntimeError>, expected: &str) {
    assert!(
        matches!(
            &result,
            Err(RuntimeError::Remote(ProtocolError { code: ErrorCode::Busy, message, .. }))
                if message.contains(expected)
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn deleting_a_chat_is_refused_while_it_compacts() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    // An older turn larger than the recent tokens a 64K window keeps gives
    // `/compact` something to summarize.
    let padding = "older-turn-padding|".repeat(480);
    for answer in [padding.as_str(), "newest-turn-marker"] {
        let ServerResult::Branch(branch) = ask(
            &mut client,
            ClientAction::GetBranch {
                branch_id: session.active_branch,
            },
        )
        .await
        else {
            panic!("expected branch");
        };
        let receipt = command(
            ask(
                &mut client,
                ClientAction::StartTurn(Box::new(prompt(&session, branch.context_revision))),
            )
            .await,
        );
        let (mut stream, _) = request(&listener).await;
        reply(
            &mut stream,
            &(delta(json!({ "content": answer }), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        assert_eq!(
            finished_run(&mut client, receipt_run(&receipt).id)
                .await
                .state,
            RunState::Completed
        );
    }

    // The store knows nothing of a summary in progress, so the daemon is the
    // only guard against deleting the chat under it.
    let ServerResult::Session(current) = ask(
        &mut client,
        ClientAction::GetSession {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected session");
    };
    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected branch");
    };
    let compaction = CompactionRequest {
        id: CommandId::new(),
        session_id: session.id,
        expected_revision: current.metadata_revision,
        expected_context_revision: branch.context_revision,
        summary_node_id: NodeId::new(),
        instructions: None,
    };
    let compact = |action: fn(CompactionRequest) -> CompactionAction| {
        ClientAction::Compact(Box::new(action(compaction.clone())))
    };
    let started = ask(&mut client, compact(CompactionAction::Start)).await;
    assert!(
        matches!(started, ServerResult::Compaction(CompactionStatus::Running)),
        "{started:?}"
    );
    let (mut stream, _) = request(&listener).await;
    busy(archive(&mut client, &session).await, "still summarizing");
    reply(
        &mut stream,
        &(delta(
            json!({"content":"Summary of the earlier turns."}),
            json!("stop"),
        ) + "data: [DONE]\n\n"),
    )
    .await;
    bounded(async {
        loop {
            match ask(&mut client, compact(CompactionAction::Inspect)).await {
                ServerResult::Compaction(CompactionStatus::Completed(_)) => break,
                ServerResult::Compaction(CompactionStatus::Running) => {
                    sleep(Duration::from_millis(5)).await;
                }
                other => panic!("unexpected compaction status: {other:?}"),
            }
        }
    })
    .await;

    // With the summary committed, the chat can be deleted. real_shell.rs
    // tests that a `!` command holds the chat too.
    let deleted = command(archive(&mut client, &session).await.unwrap());
    let CommandResult::Session(deleted) = deleted.result else {
        panic!("expected the deleted chat");
    };
    assert!(deleted.archived);
    daemon.stop().await;
}

#[tokio::test]
async fn deleting_a_chat_waits_for_its_turn_and_requires_an_ephemeral_binding() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let turn = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = receipt_run(&turn);
    let (mut stream, _) = request(&listener).await;
    let ServerResult::Session(current) = ask(
        &mut client,
        ClientAction::GetSession {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected session");
    };
    let archive = CommandRequest::new(Command::ArchiveSession {
        session_id: session.id,
        expected_revision: current.metadata_revision,
    });
    let error = bounded(client.request(ClientAction::Execute(Box::new(archive.clone()))))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            RuntimeError::Remote(ProtocolError { code: ErrorCode::Busy, message, .. })
                if message.contains("still working")
        ),
        "{error:?}"
    );
    reply(
        &mut stream,
        &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    // The executor releases its in-memory claim shortly after the final write.
    let deleted = bounded(async {
        loop {
            match client
                .request(ClientAction::Execute(Box::new(archive.clone())))
                .await
            {
                Ok(result) => break command(result),
                Err(RuntimeError::Remote(ProtocolError {
                    code: ErrorCode::Busy,
                    ..
                })) => sleep(Duration::from_millis(5)).await,
                Err(error) => panic!("unexpected delete failure: {error:?}"),
            }
        }
    })
    .await;
    let CommandResult::Session(deleted) = deleted.result else {
        panic!("expected the deleted chat");
    };
    assert!(deleted.archived);

    let mut owner = Client::connect(&fixture.paths).await.unwrap();
    let receipt = command(ask(&mut owner, fixture.ephemeral_create()).await);
    let CommandResult::Session(ephemeral) = receipt.result else {
        panic!("expected session");
    };
    let delete_ephemeral = || {
        ClientAction::Execute(Box::new(CommandRequest::new(Command::ArchiveSession {
            session_id: ephemeral.id,
            expected_revision: 0,
        })))
    };
    let error = bounded(client.request(delete_ephemeral()))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            RuntimeError::Remote(ProtocolError { code: ErrorCode::InvalidRequest, message, .. })
                if message.contains("bind the ephemeral session")
        ),
        "{error:?}"
    );
    let CommandResult::Session(gone) = command(ask(&mut owner, delete_ephemeral()).await).result
    else {
        panic!("expected the deleted ephemeral chat");
    };
    assert!(gone.archived);
    assert!(
        matches!(ask(&mut client, ClientAction::ListEphemeral).await, ServerResult::Sessions(rows) if rows.is_empty())
    );
    drop(owner);
    daemon.stop().await;
}
