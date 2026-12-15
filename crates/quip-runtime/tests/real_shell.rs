//! Real shell commands through the daemon: a model's `bash` call, a user's
//! `!` command, the session RPC's `bash` and `abort_bash`, and its `abort`
//! during a model's `bash` call, after which the turn goes on once the
//! call's effect is recorded. The shell's process gate and guard re-execute the
//! current binary, so this target has no test harness: its `main` serves
//! those helper roles before running the tests. A target with a harness
//! cannot serve them; its shells fail before their commands start.

use quip_runtime::{
    Client, EnvironmentStore, ExecutionConfig, RuntimeError, RuntimePaths,
    chat_setup::PreparedSetup,
    rpc::{RpcOptions, RpcSelection, RpcTuning, serve_rpc},
    serve_with_executor,
};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    pin::Pin,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};

type Test = fn() -> Pin<Box<dyn Future<Output = ()>>>;

/// The tests, run one after another, each on its own runtime.
const TESTS: [(&str, Test); 4] = [
    ("root_continues_after_a_bash_timeout", || {
        Box::pin(root_continues_after_a_bash_timeout())
    }),
    ("deleting_a_chat_is_refused_while_it_runs_a_shell", || {
        Box::pin(deleting_a_chat_is_refused_while_it_runs_a_shell())
    }),
    (
        "rpc_bash_streams_its_output_and_cancel_or_abort_bash_stops_it",
        || Box::pin(rpc_bash_streams_its_output_and_cancel_or_abort_bash_stops_it()),
    ),
    (
        "rpc_abort_during_a_tool_blocks_the_turn_until_the_call_s_effect_is_recorded",
        || Box::pin(rpc_abort_during_a_tool_blocks_the_turn_until_the_call_s_effect_is_recorded()),
    ),
];

fn main() {
    let mut args = std::env::args().skip(1);
    // The helper roles must run before any async worker thread starts.
    match args.next().as_deref() {
        Some("__exec-gate") => return helper(quip_tools::exec_shell_gate()),
        Some("__shell-guard") => return helper(quip_tools::run_shell_guard()),
        _ => {}
    }
    let (list, selected) = selection(std::env::args().skip(1));
    let tests = TESTS.iter().filter(|(name, _)| selected(name));
    if list {
        for (name, _) in tests {
            println!("{name}: test");
        }
        return;
    }
    let mut passed = 0;
    for (name, test) in tests {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test());
        println!("test {name} ... ok");
        passed += 1;
    }
    println!(
        "test result: ok. {passed} passed; 0 failed; {} filtered out",
        TESTS.len() - passed
    );
}

/// The libtest options whose value follows as a separate argument.
const VALUED: [&str; 6] = [
    "--test-threads",
    "--format",
    "--color",
    "--logfile",
    "--shuffle-seed",
    "-Z",
];

/// Read libtest arguments as the harness would: whether to list, and which
/// tests the filters, `--skip`, `--exact` and `--ignored` select. Option
/// values are not filters.
fn selection(args: impl IntoIterator<Item = String>) -> (bool, impl Fn(&str) -> bool) {
    let (mut list, mut exact, mut ignored) = (false, false, false);
    let (mut filters, mut skips) = (Vec::new(), Vec::new());
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--list" => list = true,
            "--exact" => exact = true,
            "--ignored" => ignored = true,
            "--skip" => skips.extend(args.next()),
            option if VALUED.contains(&option) => {
                args.next();
            }
            option if option.starts_with('-') => {
                if let Some(skip) = option.strip_prefix("--skip=") {
                    skips.push(skip.to_owned());
                }
            }
            _ => filters.push(arg),
        }
    }
    let selected = move |name: &str| {
        let matches = |pattern: &String| {
            if exact {
                name == pattern
            } else {
                name.contains(pattern.as_str())
            }
        };
        !ignored
            && (filters.is_empty() || filters.iter().any(matches))
            && !skips.iter().any(matches)
    };
    (list, selected)
}

fn helper(result: std::io::Result<()>) {
    if let Err(error) = result {
        eprintln!("test exec helper failed: {error}");
        std::process::exit(1);
    }
}

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(20), future)
        .await
        .expect("fixture step timed out")
}

async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    bounded(client.request(action)).await.unwrap()
}

async fn request(listener: &TcpListener) -> (TcpStream, Value) {
    let (stream, _) = bounded(listener.accept()).await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut length = None;
    loop {
        let mut line = String::new();
        assert!(bounded(stream.read_line(&mut line)).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.expect("request has a content length")];
    bounded(stream.read_exact(&mut body)).await.unwrap();
    (stream.into_inner(), serde_json::from_slice(&body).unwrap())
}

async fn reply(stream: &mut TcpStream, delta: Value, finish: &str) {
    let body = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    bounded(stream.write_all(response.as_bytes()))
        .await
        .unwrap();
    bounded(stream.shutdown()).await.unwrap();
}

/// What stops a fixture daemon and removes its directories.
struct Daemon {
    _directory: tempfile::TempDir,
    paths: RuntimePaths,
    cwd: std::path::PathBuf,
    shutdown: oneshot::Sender<()>,
    server: JoinHandle<Result<(), RuntimeError>>,
}

impl Daemon {
    async fn stop(self) {
        self.shutdown.send(()).unwrap();
        bounded(self.server).await.unwrap().unwrap();
    }
}

/// Starts a daemon whose shell helpers are this binary, with a fake model
/// endpoint and one chat.
async fn start() -> (Daemon, TcpListener, Client, Session) {
    let directory = tempfile::Builder::new()
        .prefix("quip-real-shell-")
        .tempdir_in("/tmp")
        .unwrap();
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let cwd = directory.path().join("project");
    for path in [&paths.state, &paths.config, &cwd] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.max_active_runs = 1;
    let (shutdown, receiver) = oneshot::channel();
    let server = tokio::spawn(serve_with_executor(paths.clone(), config, async {
        let _ = receiver.await;
    }));
    let mut client = bounded(async {
        loop {
            if let Ok(client) = Client::connect(&paths).await {
                break client;
            }
            assert!(!server.is_finished(), "fixture daemon exited early");
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let environment = EnvironmentStore::open(&paths.state)
        .unwrap()
        .save(vec![
            (OsString::from("SHELL"), OsString::from("/bin/sh")),
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        ])
        .unwrap();
    let ServerResult::Command(created) = ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: cwd.to_str().unwrap().into(),
            name: "real shell fixture".into(),
            environment: Some(environment),
            tools: None,
        }))),
    )
    .await
    else {
        panic!("expected a session receipt");
    };
    let CommandResult::Session(session) = created.result else {
        panic!("expected a session");
    };
    let daemon = Daemon {
        _directory: directory,
        paths,
        cwd,
        shutdown,
        server,
    };
    (daemon, listener, client, session)
}

async fn root_continues_after_a_bash_timeout() {
    let (daemon, listener, mut client, session) = start().await;
    let run_id = RunId::new();
    ask(
        &mut client,
        ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
            id: run_id,
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: 0,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "Run the slow check."),
            from_queue: None,
            supersede: None,
        }))),
    )
    .await;

    let (mut call, _) = request(&listener).await;
    let arguments = json!({"command": "sleep 30", "timeout": 1.0}).to_string();
    reply(
        &mut call,
        json!({"tool_calls":[{"index":0,"id":"slow","type":"function","function":{"name":"bash","arguments":arguments}}]}),
        "tool_calls",
    )
    .await;
    // The timeout is a result the model reads, not a call to reconcile.
    let (mut call, body) = request(&listener).await;
    assert!(
        body["messages"]
            .to_string()
            .contains("Command timed out after 1 seconds and its process group was stopped."),
        "{body}"
    );
    reply(
        &mut call,
        json!({"content": "The check timed out; I will run a shorter one."}),
        "stop",
    )
    .await;

    let run = bounded(async {
        loop {
            let ServerResult::Run(run) = ask(&mut client, ClientAction::GetRun { run_id }).await
            else {
                panic!("expected a run");
            };
            if !matches!(run.state, RunState::Running | RunState::Waiting) {
                break run;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(run.state, RunState::Completed, "{run:?}");
    let ServerResult::Tools(tools) = ask(
        &mut client,
        ClientAction::ListRunTools {
            run_id,
            after: None,
            limit: 10,
        },
    )
    .await
    else {
        panic!("expected tools");
    };
    let [tool] = &tools[..] else {
        panic!("expected one bash call: {tools:?}");
    };
    assert_eq!(tool.state, ToolState::Settled);
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(outcome.is_error);
    assert_eq!(outcome.structured_content["timed_out"], true);
    assert_eq!(outcome.structured_content["outcome_unknown"], false);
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

async fn user_shell(client: &mut Client, action: UserShellAction) -> UserShellRecord {
    match ask(client, ClientAction::UserShell(Box::new(action))).await {
        ServerResult::UserShell(Some(record)) => *record,
        other => panic!("expected a shell record, got {other:?}"),
    }
}

/// Inspects a `!` command until `until` accepts its record.
async fn inspect_until(
    client: &mut Client,
    scope: UserShellScope,
    id: CommandId,
    until: impl Fn(&UserShellRecord) -> bool,
) -> UserShellRecord {
    bounded(async {
        loop {
            let record = user_shell(client, UserShellAction::Inspect { scope, id }).await;
            if until(&record) {
                break record;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

/// A `!` command holds its chat until it ends.
async fn deleting_a_chat_is_refused_while_it_runs_a_shell() {
    let (daemon, _listener, mut client, session) = start().await;
    let shell = UserShellRequest {
        id: CommandId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        command: "echo started; sleep 30".into(),
        exclude_from_context: true,
    };
    let (scope, id) = (shell.scope(), shell.id);
    let started = user_shell(&mut client, UserShellAction::Start(shell)).await;
    assert_eq!(started.status, UserShellStatus::Running, "{started:?}");
    // Until the command prints, only the shell's helpers have started, and a
    // shell whose helpers fail also holds the chat for that moment.
    let running = inspect_until(&mut client, scope, id, |shell| {
        shell.status != UserShellStatus::Running || shell.output.contains("started")
    })
    .await;
    assert_eq!(running.status, UserShellStatus::Running, "{running:?}");

    let refused = archive(&mut client, &session).await;
    let shell = user_shell(&mut client, UserShellAction::Inspect { scope, id }).await;
    assert!(
        matches!(
            &refused,
            Err(RuntimeError::Remote(ProtocolError { code: ErrorCode::Busy, message, .. }))
                if message.contains("A shell command in this chat is still running")
        ),
        "{refused:?}\nshell: {shell:?}"
    );
    assert_eq!(shell.status, UserShellStatus::Running, "{shell:?}");

    user_shell(&mut client, UserShellAction::Cancel { scope, id }).await;
    let ended = inspect_until(&mut client, scope, id, |shell| {
        shell.status != UserShellStatus::Running
    })
    .await;
    assert_eq!(ended.status, UserShellStatus::Cancelled, "{ended:?}");
    let deleted = archive(&mut client, &session).await;
    let Ok(ServerResult::Command(deleted)) = deleted else {
        panic!("expected the chat to be deleted: {deleted:?}");
    };
    let CommandResult::Session(deleted) = deleted.result else {
        panic!("expected the deleted chat");
    };
    assert!(deleted.archived);
    drop(client);
    daemon.stop().await;
}

/// The host's side of a session RPC process.
struct Host {
    stdin: DuplexStream,
    stdout: Lines<BufReader<DuplexStream>>,
}

impl Host {
    async fn send(&mut self, record: Value) {
        bounded(self.stdin.write_all(format!("{record}\n").as_bytes()))
            .await
            .unwrap();
    }

    async fn next(&mut self) -> Value {
        let line = bounded(self.stdout.next_line())
            .await
            .unwrap()
            .expect("stdout ended early");
        serde_json::from_str(&line).unwrap()
    }

    /// The `bash_execution_update` deltas up to the response with `id`, and
    /// that response.
    async fn bash(&mut self, id: &str) -> (String, Value) {
        let mut output = String::new();
        loop {
            let record = self.next().await;
            match record["type"].as_str() {
                Some("bash_execution_update") => {
                    assert_eq!(record["id"], id, "{record}");
                    assert!(record.get("gap").is_none(), "{record}");
                    output.push_str(record["delta"].as_str().unwrap());
                }
                Some("response") if record["id"] == id => return (output, record),
                _ => {}
            }
        }
    }

    /// Waits for the `bash_execution_update` of command `id` that contains
    /// `text`.
    async fn printed(&mut self, id: &str, text: &str) {
        let mut output = String::new();
        while !output.contains(text) {
            let record = self.next().await;
            if record["type"] == "bash_execution_update" && record["id"] == id {
                output.push_str(record["delta"].as_str().unwrap());
            }
        }
    }

    /// The next `count` responses, by `id`.
    async fn responses(&mut self, count: usize) -> std::collections::HashMap<String, Value> {
        self.responses_and_deltas(count).await.0
    }

    /// The next `count` responses, by `id`, and the deltas of the
    /// `bash_execution_update` records written before them.
    async fn responses_and_deltas(
        &mut self,
        count: usize,
    ) -> (std::collections::HashMap<String, Value>, String) {
        let (mut responses, mut deltas) = (std::collections::HashMap::new(), String::new());
        while responses.len() < count {
            let record = self.next().await;
            if record["type"] == "response" {
                responses.insert(record["id"].as_str().unwrap().to_owned(), record);
            } else if record["type"] == "bash_execution_update" {
                assert!(record.get("gap").is_none(), "{record}");
                deltas.push_str(record["delta"].as_str().unwrap());
            }
        }
        (responses, deltas)
    }
}

/// `bash` runs a real shell through the session RPC.
async fn rpc_bash_streams_its_output_and_cancel_or_abort_bash_stops_it() {
    let (daemon, _listener, client, session) = start().await;
    let (stdin, rpc_stdin) = tokio::io::duplex(64 * 1024);
    let (rpc_stdout, stdout) = tokio::io::duplex(1024 * 1024);
    let (_signals, receiver) = mpsc::channel(1);
    let options = RpcOptions {
        settings: None,
        selection: RpcSelection::Existing(session.id),
        setup: PreparedSetup::default(),
        cwd: daemon.cwd.clone(),
        tuning: RpcTuning::default(),
    };
    let paths = daemon.paths.clone();
    let rpc =
        tokio::spawn(
            async move { serve_rpc(&paths, options, rpc_stdin, rpc_stdout, receiver).await },
        );
    let mut host = Host {
        stdin,
        stdout: BufReader::new(stdout).lines(),
    };
    assert_eq!(host.next().await["type"], "rpc_ready");

    let command = quip_test_support::rpc_fixture::inputs("bash-stream").remove(0);
    host.send(command).await;
    let mut records = Vec::new();
    loop {
        let record = host.next().await;
        let done = record["type"] == "response";
        records.push(record);
        if done {
            break;
        }
    }
    quip_test_support::rpc_fixture::verify("bash-stream", &records);
    quip_test_support::rpc_fixture::compare("bash-stream", &records);

    host.send(json!({
        "id": "two", "type": "bash",
        "command": "printf 'first\\n'; sleep 0.3; printf 'second\\n'; exit 3",
    }))
    .await;
    let (streamed, answer) = host.bash("two").await;
    assert_eq!(streamed, "first\nsecond\n");
    assert_eq!(
        answer["data"],
        json!({"output": "first\nsecond\n", "exitCode": 3, "cancelled": false, "truncated": false}),
        "{answer}"
    );

    host.send(json!({"id": "slow", "type": "bash", "command": "echo started; sleep 30"}))
        .await;
    host.printed("slow", "started").await;
    host.send(json!({"id": "stop", "type": "cancel", "targetId": "slow"}))
        .await;
    let (answers, deltas) = host.responses_and_deltas(2).await;
    assert_eq!(answers["stop"]["data"], json!({"state": "cancelled"}));
    let slow = &answers["slow"];
    assert_eq!(slow["success"], true, "{slow}");
    assert_eq!(slow["data"]["cancelled"], true, "{slow}");
    assert!(slow["data"].get("exitCode").is_none(), "{slow}");
    // The answer's output ends with the note about the cancel, which no
    // record writes as if the command had printed it.
    let output = slow["data"]["output"].as_str().unwrap();
    assert!(
        output.starts_with("started\n") && output.contains("Command cancelled"),
        "{slow}"
    );
    assert_eq!(deltas, "", "{slow}");

    // Work left in the background gets a note too.
    host.send(
        json!({"id": "left", "type": "bash", "command": "echo left; sleep 100 >/dev/null 2>&1 &"}),
    )
    .await;
    let (streamed, answer) = host.bash("left").await;
    assert_eq!(streamed, "left\n", "{answer}");
    let output = answer["data"]["output"].as_str().unwrap();
    assert!(output.contains("Background work remained"), "{answer}");

    host.send(json!({"id": "again", "type": "bash", "command": "echo again; sleep 30"}))
        .await;
    host.printed("again", "again").await;
    host.send(json!({"id": "abort", "type": "abort_bash"}))
        .await;
    let answers = host.responses(2).await;
    assert_eq!(answers["abort"]["success"], true, "{}", answers["abort"]);
    assert_eq!(
        answers["again"]["data"]["cancelled"], true,
        "{}",
        answers["again"]
    );

    drop(host);
    bounded(rpc).await.unwrap().unwrap();
    drop(client);
    daemon.stop().await;
}

/// `abort` during a model's `bash` call stops the turn and answers once its
/// stop is written, and the model is sent nothing more. The stop cuts the
/// command short, so its effect is uncertain and the turn is blocked until
/// that is recorded, aborted all the same. A prompt and `resume_run` then
/// say how to record it, and once it is recorded, `resume_run` goes on.
async fn rpc_abort_during_a_tool_blocks_the_turn_until_the_call_s_effect_is_recorded() {
    let (daemon, listener, mut client, session) = start().await;
    let (stdin, rpc_stdin) = tokio::io::duplex(64 * 1024);
    let (rpc_stdout, stdout) = tokio::io::duplex(1024 * 1024);
    let (_signals, receiver) = mpsc::channel(1);
    let options = RpcOptions {
        settings: None,
        selection: RpcSelection::Existing(session.id),
        setup: PreparedSetup::default(),
        cwd: daemon.cwd.clone(),
        tuning: RpcTuning::default(),
    };
    let paths = daemon.paths.clone();
    let rpc =
        tokio::spawn(
            async move { serve_rpc(&paths, options, rpc_stdin, rpc_stdout, receiver).await },
        );
    let mut host = Host {
        stdin,
        stdout: BufReader::new(stdout).lines(),
    };
    assert_eq!(host.next().await["type"], "rpc_ready");

    host.send(json!({"id": "check", "type": "prompt", "message": "Run the slow check."}))
        .await;
    let (mut call, _) = request(&listener).await;
    let marker = daemon.cwd.join("called");
    let arguments = json!({"command": "echo entered >> called; sleep 30"}).to_string();
    reply(
        &mut call,
        json!({"tool_calls":[{"index":0,"id":"slow","type":"function","function":{"name":"bash","arguments":arguments}}]}),
        "tool_calls",
    )
    .await;
    let mut run_id = Value::Null;
    loop {
        let record = host.next().await;
        if record["type"] == "response" && record["id"] == "check" {
            run_id = record["data"]["runId"].clone();
        }
        if record["type"] == "tool_execution_start" {
            break;
        }
    }
    // The start event can precede the shell's exec gate. Cancelling
    // there can safely pause the turn. Exercise the uncertain case by
    // waiting for the command itself to have changed the project.
    bounded(async {
        while fs::read(&marker).unwrap_or_default().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    host.send(json!({"id": "abort", "type": "abort"})).await;
    let mut records = Vec::new();
    let aborted = loop {
        let record = host.next().await;
        if record["type"] == "response" && record["id"] == "abort" {
            break record;
        }
        records.push(record);
    };
    assert_eq!(aborted["success"], true, "{aborted}");
    assert_eq!(aborted["data"]["state"], "blocked", "{aborted}");
    assert_eq!(aborted["data"]["runId"], run_id, "{aborted}");
    let settled = records
        .iter()
        .find(|record| record["type"] == "agent_settled")
        .unwrap_or_else(|| panic!("the stop is written before the answer: {records:#?}"));
    assert_eq!(settled["aborted"], true);
    assert!(
        timeout(Duration::from_millis(500), listener.accept())
            .await
            .is_err(),
        "the model is sent nothing more"
    );

    // A prompt cannot start over, nor can the turn resume, until the call's
    // effect is recorded, and both answers say how.
    let unknown = bounded(client.unknown_tools(session.id)).await.unwrap();
    let [call] = unknown.as_slice() else {
        panic!("one call's effect is unknown: {unknown:?}");
    };
    let how = format!(
        "The turn is blocked on a tool call whose effect is unknown (bash {}). Check what it did, record it with `quip run reconcile-effect {} {} succeeded|failed`, then send resume_run.",
        call.id,
        run_id.as_str().unwrap(),
        call.id
    );
    host.send(json!({"id": "again", "type": "prompt", "message": "Go on."}))
        .await;
    host.send(json!({"id": "resume", "type": "resume_run"}))
        .await;
    for (id, reason) in [
        (
            "again",
            "The unfinished turn is blocked: tool reported an uncertain external effect",
        ),
        (
            "resume",
            "conflict: unknown tool outcomes require reconciliation before resume",
        ),
    ] {
        let answer = host.next().await;
        assert_eq!(answer["id"], id, "{answer}");
        assert_eq!(answer["code"], "conflict", "{answer}");
        assert_eq!(answer["error"], format!("{reason}\n{how}"), "{answer}");
    }

    // Once it is recorded, the turn resumes and the model reads the record.
    bounded(client.reconcile_tool(call.id, false))
        .await
        .unwrap();
    host.send(json!({"id": "resume", "type": "resume_run"}))
        .await;
    let (mut call, body) = request(&listener).await;
    assert!(
        body["messages"]
            .to_string()
            .contains("The user checked this call and recorded that it failed."),
        "{body}"
    );
    reply(
        &mut call,
        json!({"content": "The check was stopped."}),
        "stop",
    )
    .await;
    let (mut resumed, mut settled) = (None, None);
    while resumed.is_none() || settled.is_none() {
        let record = host.next().await;
        if record["type"] == "response" && record["id"] == "resume" {
            resumed = Some(record);
        } else if record["type"] == "agent_settled" {
            settled = Some(record);
        }
    }
    let (resumed, settled) = (resumed.unwrap(), settled.unwrap());
    assert_eq!(resumed["data"]["runId"], run_id, "{resumed}");
    assert_eq!(fs::read(marker).unwrap(), b"entered\n", "the call ran once");
    assert_eq!(settled["aborted"], false, "{settled}");

    drop(host);
    bounded(rpc).await.unwrap().unwrap();
    drop(client);
    daemon.stop().await;
}
