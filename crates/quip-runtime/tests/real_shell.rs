//! Real shell commands through the daemon: a model's `bash` call, a user's
//! `!` command, the session RPC's `bash` and `abort_bash`, and its `abort`
//! during a model's `bash` call. After verified cleanup the turn can
//! resume directly. The shell's process gate and guard re-execute the
//! current binary, so this target has no test harness: its `main` serves
//! those helper roles before running the tests. A target with a harness
//! cannot serve them; its shells fail before their commands start.

use quip_runtime::{
    Client, EnvironmentStore, ExecutionConfig, RuntimeError, RuntimePaths,
    chat_setup::PreparedSetup,
    rpc::{RpcOptions, RpcSelection, RpcTuning, serve_rpc},
    serve_with_executor,
};
use quip_test_support::{http::Reply, ledger::EffectLedger, sse};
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
const TESTS: [(&str, Test); 12] = [
    (
        "a_long_quiet_monitor_delivers_the_end_in_the_first_request_on_a_small_window",
        || Box::pin(a_long_quiet_monitor_delivers_the_end_in_the_first_request_on_a_small_window()),
    ),
    (
        "a_quiet_monitor_shows_readings_and_only_wakes_for_changes_and_completion",
        || Box::pin(a_quiet_monitor_shows_readings_and_only_wakes_for_changes_and_completion()),
    ),
    (
        "a_busy_chat_receives_a_monitor_batch_at_its_next_request",
        || Box::pin(a_busy_chat_receives_a_monitor_batch_at_its_next_request()),
    ),
    (
        "monitor_lines_wake_a_saved_chat_while_it_accepts_messages",
        || Box::pin(monitor_lines_wake_a_saved_chat_while_it_accepts_messages()),
    ),
    (
        "cancelling_a_first_shell_during_preparation_prevents_late_execution",
        || Box::pin(cancelling_a_first_shell_during_preparation_prevents_late_execution()),
    ),
    ("first_shell_replay_cannot_repeat_a_process", || {
        Box::pin(first_shell_replay_cannot_repeat_a_process())
    }),
    (
        "a_draft_running_a_shell_keeps_its_cancellation_route",
        || Box::pin(a_draft_running_a_shell_keeps_its_cancellation_route()),
    ),
    ("root_continues_after_a_bash_timeout", || {
        Box::pin(root_continues_after_a_bash_timeout())
    }),
    (
        "foreground_memory_append_survives_in_turn_compaction",
        || Box::pin(foreground_memory_append_survives_in_turn_compaction()),
    ),
    ("deleting_a_chat_is_refused_while_it_runs_a_shell", || {
        Box::pin(deleting_a_chat_is_refused_while_it_runs_a_shell())
    }),
    (
        "rpc_bash_streams_its_output_and_cancel_or_abort_bash_stops_it",
        || Box::pin(rpc_bash_streams_its_output_and_cancel_or_abort_bash_stops_it()),
    ),
    (
        "rpc_abort_during_bash_pauses_then_resumes_with_a_partial_effect_warning",
        || Box::pin(rpc_abort_during_bash_pauses_then_resumes_with_a_partial_effect_warning()),
    ),
];

fn main() {
    let mut args = std::env::args().skip(1);
    // The helper roles must run before any async worker thread starts.
    match args.next().as_deref() {
        Some("__exec-gate") => return helper(quip_tools::exec_shell_gate()),
        Some("__shell-guard") => return helper(quip_tools::run_shell_guard()),
        Some("__job-spool") => {
            return helper(quip_tools::run_job_spool(
                args.next().unwrap().parse().unwrap(),
            ));
        }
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
    let mut events = Vec::new();
    if finish == "tool_calls" {
        events.push(sse::text("I'll check."));
    }
    events.extend([sse::delta(delta, json!(finish)), sse::done()]);
    send_reply(stream, Reply::sse(events)).await;
}

async fn send_reply(stream: &mut TcpStream, reply: Reply) {
    let (status, mime) = match reply.status() {
        200 => ("200 OK", "text/event-stream"),
        400 => ("400 Bad Request", "application/json"),
        status => panic!("unexpected fixture status {status}"),
    };
    let body = String::from_utf8(reply.body_bytes()).unwrap();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
    start_with_limit(1).await
}

async fn start_with_limit(limit: usize) -> (Daemon, TcpListener, Client, Session) {
    start_with_window(limit, 65_536).await
}

async fn start_with_window(limit: usize, window: u64) -> (Daemon, TcpListener, Client, Session) {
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
    let cwd = fs::canonicalize(directory.path()).unwrap().join("project");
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
        window,
        4096,
    )
    .unwrap();
    config.max_active_runs = limit;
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

async fn begin_turn(client: &mut Client, session: &Session, text: &str) -> RunId {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("missing chat branch")
    };
    let id = RunId::new();
    let action = ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
        id,
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: branch.context_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, text),
        from_queue: None,
        supersede: None,
    })));
    // The journal can finish before the executor releases its only slot.
    // Retry only an explicit admission refusal with the identical request.
    bounded(async {
        loop {
            match client.request(action.clone()).await {
                Ok(ServerResult::Command(_)) => break,
                Err(RuntimeError::Remote(error))
                    if error.code == ErrorCode::Busy
                        && matches!(
                            error.message.as_str(),
                            EXECUTOR_FINISHING
                                | "active-run limit reached; retry the same command ID"
                        ) =>
                {
                    sleep(Duration::from_millis(10)).await;
                }
                other => panic!("unexpected turn response: {other:?}"),
            }
        }
    })
    .await;
    id
}

async fn run_tools(client: &mut Client, run_id: RunId) -> Vec<ToolInvocation> {
    let ServerResult::Tools(tools) = ask(
        client,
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
    tools
}

async fn finish_answer(mut call: TcpStream, client: &mut Client, session_id: SessionId) {
    reply(&mut call, json!({"content":"Noted."}), "stop").await;
    bounded(async {
        loop {
            if matches!(
                ask(client, ClientAction::GetActiveRun { session_id }).await,
                ServerResult::ActiveRun(None)
            ) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

async fn monitor_writer(path: &std::path::Path) -> tokio::net::unix::pipe::Sender {
    bounded(async {
        loop {
            match tokio::net::unix::pipe::OpenOptions::new().open_sender(path) {
                Ok(sender) => break sender,
                Err(error)
                    if error.raw_os_error() == Some(rustix::io::Errno::NXIO.raw_os_error()) =>
                {
                    sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("could not send a sample: {error}"),
            }
        }
    })
    .await
}

/// While the provider is answering, two readings and a clean finish
/// accumulate. A single follow-up brings both observations to this turn.
async fn a_busy_chat_receives_a_monitor_batch_at_its_next_request() {
    let (daemon, listener, mut client, session) = start().await;
    let fifo = daemon.cwd.join("events");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    begin_turn(&mut client, &session, "Report health while we chat.").await;
    let (mut call, _) = request(&listener).await;
    let arguments = json!({"command":"cat events", "monitor":"cluster", "timeout":60});
    reply(&mut call, json!({"tool_calls":[{"index":0,"id":"observe","type":"function","function":{"name":"bash","arguments":arguments.to_string()}}]}), "tool_calls").await;

    let (mut current, body) = request(&listener).await;
    assert!(!body["messages"].to_string().contains("Monitor event:"));
    let mut writer = monitor_writer(&fifo).await;
    writer.write_all(b"healthy\ndegraded").await.unwrap();
    drop(writer);
    bounded(async {
        loop {
            let ServerResult::Jobs(jobs) = ask(
                &mut client,
                ClientAction::ListJobs {
                    session_id: Some(session.id),
                },
            )
            .await
            else {
                panic!("missing job list")
            };
            if jobs.is_empty() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    reply(&mut current, json!({"content":"Reading."}), "stop").await;
    let (next, request) = request(&listener).await;
    let text = request["messages"].to_string();
    let first = "Monitor event: healthy · cluster";
    let later = "Monitor event: degraded · cluster";
    assert_eq!(text.matches(first).count(), 1, "{text}");
    assert_eq!(text.matches(later).count(), 1, "{text}");
    assert!(text.find(first) < text.find(later));
    assert_eq!(text.matches("Monitor ended (job ").count(), 1, "{text}");
    assert!(!text.contains("Captured output:"));
    finish_answer(next, &mut client, session.id).await;
    drop(client);
    daemon.stop().await;
}

async fn a_long_quiet_monitor_delivers_the_end_in_the_first_request_on_a_small_window() {
    let (daemon, listener, mut client, session) = start_with_window(1, 32_768).await;
    let path = daemon.cwd.join("readings");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    begin_turn(
        &mut client,
        &session,
        "Watch traffic until the stream closes.",
    )
    .await;
    let (mut call, _) = request(&listener).await;
    let args = json!({"command":"cat readings", "monitor":"traffic", "timeout":60});
    reply(&mut call, json!({"tool_calls":[{"index":0,"id":"watch","type":"function","function":{"name":"bash","arguments":args.to_string()}}]}), "tool_calls").await;
    let (call, _) = request(&listener).await;
    finish_answer(call, &mut client, session.id).await;
    let mut writer = monitor_writer(&path).await;
    writer.write_all(&b"healthy\n".repeat(70)).await.unwrap();
    let summary = || ClientAction::GetMailboxSummary {
        gent_secrets: false,
        session_id: session.id,
    };
    bounded(async {
        loop {
            let ServerResult::MailboxSummary(state) = ask(&mut client, summary()).await else {
                panic!("missing monitor summary")
            };
            if state.monitor_readings.len() == 70 {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    drop(writer);
    let (call, body) = request(&listener).await;
    let text = body["messages"].to_string();
    assert!(text.contains("64 quiet monitor readings"), "{text}");
    assert!(text.contains("6 quiet monitor readings"), "{text}");
    assert_eq!(
        text.matches("Monitor event: healthy · traffic").count(),
        2,
        "{text}"
    );
    assert_eq!(
        text.matches("Give one brief final summary").count(),
        1,
        "{text}"
    );
    finish_answer(call, &mut client, session.id).await;
    let ServerResult::MailboxSummary(state) = ask(&mut client, summary()).await else {
        panic!("missing monitor summary")
    };
    assert!(state.monitor_readings.is_empty() && state.monitor.is_none());
    assert_eq!(state.cursor.accepted, state.cursor.consumed);
    assert!(
        timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    );
    drop(client);
    daemon.stop().await;
}

async fn a_quiet_monitor_shows_readings_and_only_wakes_for_changes_and_completion() {
    let (daemon, listener, mut client, session) = start().await;
    let path = daemon.cwd.join("readings");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    begin_turn(&mut client, &session, "Watch traffic.").await;
    let (mut call, _) = request(&listener).await;
    let arguments = json!({"command":"cat readings", "monitor":"traffic", "timeout":60});
    reply(&mut call, json!({"tool_calls":[{"index":0,"id":"traffic","type":"function","function":{"name":"bash","arguments":arguments.to_string()}}]}), "tool_calls").await;
    let (call, _) = request(&listener).await;
    finish_answer(call, &mut client, session.id).await;
    let mut writer = monitor_writer(&path).await;
    for (sample, pending) in [
        ("02:55Z ok", 1),
        ("02:56Z ok", 2),
        ("02:57Z ! offline", 0),
        ("02:58Z ! offline", 1),
        ("02:59Z ok", 0),
    ] {
        writer
            .write_all(format!("{sample}\n").as_bytes())
            .await
            .unwrap();
        if pending == 0 {
            let (call, body) = request(&listener).await;
            let text = body["messages"].to_string();
            assert_eq!(
                text.matches(&format!("Monitor event: {sample} · traffic"))
                    .count(),
                1,
                "{text}"
            );
            assert!(text.contains("Follow the user's reporting request here in chat."));
            finish_answer(call, &mut client, session.id).await;
            continue;
        }
        bounded(async {
            loop {
                let ServerResult::MailboxSummary(summary) = ask(
                    &mut client,
                    ClientAction::GetMailboxSummary {
                        gent_secrets: false,
                        session_id: session.id,
                    },
                )
                .await
                else {
                    panic!("missing monitor summary")
                };
                if summary.monitor_readings.len() == pending {
                    let latest = &summary.monitor_readings[pending - 1];
                    assert!(latest.body.contains(sample));
                    assert_eq!(
                        summary.monitor.unwrap().last_reading_at,
                        Some(latest.accepted_at)
                    );
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        );
        if pending == 2 {
            begin_turn(&mut client, &session, "Can you still hear me?").await;
            let (call, body) = request(&listener).await;
            let text = body["messages"].to_string();
            assert!(text.contains("Can you still hear me?"));
            assert!(text.contains("No separate reply for this reading."));
            assert!(text.find("02:55Z ok").unwrap() < text.find("02:56Z ok").unwrap());
            finish_answer(call, &mut client, session.id).await;
        }
    }
    drop(writer);
    let (call, body) = request(&listener).await;
    let text = body["messages"].to_string();
    assert_eq!(
        text.matches("Give one brief final summary").count(),
        1,
        "{text}"
    );
    assert_eq!(text.matches(" · traffic").count(), 5, "{text}");
    finish_answer(call, &mut client, session.id).await;
    drop(client);
    daemon.stop().await;
}

async fn monitor_lines_wake_a_saved_chat_while_it_accepts_messages() {
    let (daemon, listener, mut client, session) = start().await;
    let path = daemon.cwd.join("ticks");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    begin_turn(
        &mut client,
        &session,
        "Monitor the counts and report every reading.",
    )
    .await;
    let (mut call, _) = request(&listener).await;
    let arguments =
        json!({"command":"cat ticks", "monitor":"fixture counts", "timeout":60, "report_each":true}).to_string();
    reply(&mut call, json!({"tool_calls":[{"index":0,"id":"watch","type":"function","function":{"name":"bash","arguments":arguments}}]}), "tool_calls").await;
    let (call, body) = request(&listener).await;
    let ServerResult::Jobs(jobs) = ask(
        &mut client,
        ClientAction::ListJobs {
            session_id: Some(session.id),
        },
    )
    .await
    else {
        panic!("expected a monitor job: {body}");
    };
    let [job] = jobs.as_slice() else {
        panic!("expected one job: {body}")
    };
    assert!(job.command.contains("fixture counts"));
    assert_eq!(job.state, JobState::Running);
    assert!(!body["messages"].to_string().contains("Monitor event:"));
    const HINT: &str = "[Quip background jobs in this chat: ";
    let check_hint = |body: &Value| {
        let messages = body["messages"].to_string();
        assert_eq!(messages.matches(HINT).count(), 1);
        let (_, jobs) = messages.split_once(HINT).unwrap();
        let (hint, _) = jobs.split_once(']').unwrap();
        assert!(hint.starts_with(&format!("1 running ({} monitor ", job.id.short())));
        assert!(!hint.contains("no timeout"));
        assert!(!hint.contains("fixture counts") && !hint.contains("cat ticks"));
    };
    check_hint(&body);
    let mut call = call;
    reply(
        &mut call,
        json!({"tool_calls":[{"index":0,"id":"list","type":"function",
            "function":{"name":"background_jobs","arguments":"{}"}}]}),
        "tool_calls",
    )
    .await;
    let (call, body) = request(&listener).await;
    let messages = body["messages"].as_array().unwrap();
    let listing = messages.last().unwrap();
    let request_call = &messages[messages.len() - 2]["tool_calls"][0];
    assert_eq!(request_call["function"]["name"], "background_jobs");
    assert_eq!(listing["role"], "tool");
    assert_eq!(listing["tool_call_id"], request_call["id"]);
    let text = listing["content"].as_str().unwrap();
    assert!(text.contains("\"kind\":\"monitor\""), "{text}");
    assert!(text.contains("fixture counts"));
    assert!(text.contains(&job.id.to_string()));
    assert!(!text.contains("cat ticks"));

    // Omit the job entirely from the checkpoint. The fresh request must
    // still show the live watch, without copying its label into the hint.
    let mut call = call;
    send_reply(&mut call, sse::context_overflow()).await;
    let (mut call, summary) = request(&listener).await;
    assert!(
        summary["messages"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with(quip_agent::compaction::SUMMARY_SYSTEM)
    );
    assert!(!summary["messages"].to_string().contains(HINT));
    let handoff = "Continue after the checkpoint.";
    send_reply(&mut call, sse::answer(handoff)).await;
    let (call, resumed) = request(&listener).await;
    assert!(resumed["messages"].to_string().contains(handoff));
    check_hint(&resumed);
    finish_answer(call, &mut client, session.id).await;

    let mut writer = monitor_writer(&path).await;
    writer.write_all(b"first ha").await.unwrap();
    begin_turn(&mut client, &session, "Still taking messages?").await;
    let (call, body) = request(&listener).await;
    assert!(
        body["messages"]
            .to_string()
            .contains("Still taking messages?")
    );
    assert!(!body["messages"].to_string().contains("first ha"));
    check_hint(&body);
    finish_answer(call, &mut client, session.id).await;
    for (index, chunk) in [b"lf\n\n".as_slice(), b"first half\n"]
        .into_iter()
        .enumerate()
    {
        writer.write_all(chunk).await.unwrap();
        let (call, body) = request(&listener).await;
        let text = body["messages"].to_string();
        assert!(text.contains("Follow the user's reporting request here in chat."));
        assert_eq!(
            text.matches("Monitor event: first half · fixture counts")
                .count(),
            index + 1,
            "{text}"
        );
        finish_answer(call, &mut client, session.id).await;
    }
    let ServerResult::Jobs(stopped) =
        ask(&mut client, ClientAction::KillJob { job_id: job.id }).await
    else {
        panic!("missing stop result");
    };
    assert_eq!(stopped[0].state, JobState::Killed);
    assert!(stopped[0].output.is_some());
    let (call, body) = request(&listener).await;
    assert!(!body["messages"].to_string().contains(HINT));
    assert_eq!(
        body["messages"]
            .to_string()
            .matches("Monitor event: first half · fixture counts")
            .count(),
        2
    );
    finish_answer(call, &mut client, session.id).await;
    drop(writer);
    drop(client);
    daemon.stop().await;
}

async fn foreground_memory_append_survives_in_turn_compaction() {
    // The command itself contains the marker. Inspect only the live memory
    // suffix when checking what the model can see in the preview.
    fn memory(body: &Value) -> (&str, &str) {
        let content = &body["messages"].as_array().unwrap().last().unwrap()["content"];
        let text = content
            .as_str()
            .or_else(|| content.as_array()?.last()?["text"].as_str())
            .unwrap();
        text.rsplit_once("\nQuip chat memory file: ")
            .unwrap()
            .1
            .split_once('\n')
            .unwrap()
    }

    let (daemon, listener, mut client, session) = start().await;
    let run_id = begin_turn(&mut client, &session, "Record the decision.").await;
    let (mut call, first) = request(&listener).await;
    let path = memory(&first).0;
    let working = EffectLedger::new(path);
    let saved = daemon
        .paths
        .state
        .join("memory")
        .join(session.id.to_string())
        .join("MEMORY.md");
    assert!(working.path.is_absolute() && working.path.ends_with("MEMORY.md"));
    assert_ne!(working.path, saved);
    let marker = "- Use the local feed.";
    let prefix = "- Earlier decision.\n".repeat(256);
    let expected = format!("{prefix}{marker}\n");
    let check = |body: &Value, notes: &str| {
        let (active, preview) = memory(body);
        assert_eq!(active, path);
        assert!(preview.contains("More notes in MEMORY.md"));
        assert!(!preview.contains(marker));
        assert_eq!(fs::read_to_string(active).unwrap(), notes);
        assert_eq!(fs::read_to_string(&saved).unwrap(), notes);
    };
    let seed = sse::reply_then_tool("seed", "write", json!({"path":path, "content":prefix}));
    send_reply(&mut call, seed).await;
    let (mut call, seeded) = request(&listener).await;
    check(&seeded, &prefix);

    let append = sse::tool(
        "append",
        "bash",
        json!({"command":working.shell_append(marker)}),
    );
    send_reply(&mut call, append).await;
    let (mut call, after) = request(&listener).await;
    check(&after, &expected);
    send_reply(&mut call, sse::context_overflow()).await;
    let (mut call, summary) = request(&listener).await;
    assert!(
        summary["messages"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with(quip_agent::compaction::SUMMARY_SYSTEM)
    );
    let handoff = "Continue the review after the checkpoint.";
    send_reply(&mut call, sse::answer(handoff)).await;
    let (mut call, resumed) = request(&listener).await;
    assert!(resumed["messages"].to_string().contains(handoff));
    check(&resumed, &expected);

    // The same run records both successful foreground exits. Only the
    // first command should have changed the file, exactly once.
    send_reply(&mut call, sse::tool("noop", "bash", json!({"command":":"}))).await;
    let (call, after_noop) = request(&listener).await;
    check(&after_noop, &expected);
    finish_answer(call, &mut client, session.id).await;
    let tools = run_tools(&mut client, run_id).await;
    assert_eq!(tools.len(), 3);
    for (tool, name) in tools.iter().zip(["write", "bash", "bash"]) {
        assert_eq!(tool.name, name);
        assert_eq!(tool.state, ToolState::Settled);
        let outcome = tool.outcome.as_ref().unwrap();
        assert!(!outcome.is_error);
        let data = &outcome.structured_content;
        assert_ne!(data["memory_sync_failed"], true);
        if name == "bash" {
            assert_eq!(data["exit_code"], 0);
            assert!(data["job"].is_null());
        }
    }
    begin_turn(&mut client, &session, "Check the decision.").await;
    let (call, reopened) = request(&listener).await;
    check(&reopened, &expected);
    finish_answer(call, &mut client, session.id).await;
    daemon.stop().await;
}

async fn root_continues_after_a_bash_timeout() {
    let (daemon, listener, mut client, session) = start().await;
    let run_id = begin_turn(&mut client, &session, "Run the slow check.").await;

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
    let tools = run_tools(&mut client, run_id).await;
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

async fn draft_shell(
    owner: &mut Client,
    session: &Session,
) -> (BranchId, FirstTurnRequest<UserShellRequest>) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let draft = SessionId::new();
    let branch = BranchId::new();
    let create = CommandRequest::new(Command::CreateSession {
        id: draft,
        branch_id: branch,
        parent_id: None,
        cwd: session.cwd.clone(),
        name: String::new(),
        environment: None,
        tools: None,
    });
    let creation = create.id;
    ask(
        owner,
        ClientAction::OpenEphemeral {
            request: Box::new(create),
            environment: InlineEnvironment(STANDARD.encode(b"SHELL=/bin/sh\0PATH=/usr/bin:/bin\0")),
        },
    )
    .await;
    let ServerResult::ProjectTrust(view) =
        ask(owner, ClientAction::GetProjectTrust { session_id: draft }).await
    else {
        panic!("draft trust")
    };
    let ServerResult::ChatModels(models) =
        ask(owner, ClientAction::GetChatModels { session_id: draft }).await
    else {
        panic!("draft preferences")
    };
    let turn = UserShellRequest {
        id: CommandId::new(),
        session_id: SessionId::new(),
        branch_id: BranchId::new(),
        command: "printf x >> launches; echo started; sleep 30".into(),
        exclude_from_context: true,
    };
    (
        branch,
        FirstTurnRequest {
            draft,
            creation,
            trust: FirstTurnTrust::from(view.as_ref()),
            preferences: models.preferences,
            create: Command::CreateSession {
                id: turn.session_id,
                branch_id: turn.branch_id,
                parent_id: None,
                cwd: session.cwd.clone(),
                name: String::new(),
                environment: session.environment,
                tools: None,
            },
            turn,
        },
    )
}

async fn stop_shell(client: &mut Client, request: &UserShellRequest) -> UserShellRecord {
    let (scope, id) = (request.scope(), request.id);
    let running = inspect_until(client, scope, id, |r| {
        r.status != UserShellStatus::Running || r.output.contains("started")
    })
    .await;
    assert_eq!(running.status, UserShellStatus::Running, "{running:?}");
    user_shell(client, UserShellAction::Cancel { scope, id }).await;
    let ended = inspect_until(client, scope, id, |r| r.status != UserShellStatus::Running).await;
    assert_eq!(ended.status, UserShellStatus::Cancelled, "{ended:?}");
    ended
}

async fn cancelling_a_first_shell_during_preparation_prevents_late_execution() {
    let (daemon, _listener, mut owner, session) = start_with_limit(2).await;
    let (_, mut first) = draft_shell(&mut owner, &session).await;
    let mut sender = Client::connect(&daemon.paths).await.unwrap();
    let mut canceller = Client::connect(&daemon.paths).await.unwrap();
    let slow = fault::FaultPlan::new()
        .at(
            "first_turn.prepare",
            fault::Action::Delay(Duration::from_millis(750)),
        )
        .scoped(daemon.paths.state.clone())
        .install();
    let start = || ClientAction::StartFirstShell(Box::new(first.clone()));
    let cancel = || ClientAction::CancelFirstShell(Box::new(first.clone()));
    let (delayed, ()) = tokio::join!(bounded(sender.request(start())), async {
        bounded(async {
            while slow.hits("first_turn.prepare") == 0 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(matches!(
            ask(&mut canceller, cancel()).await,
            ServerResult::UserShell(None)
        ));
    });
    drop(slow);
    for result in [delayed, bounded(sender.request(start())).await] {
        assert!(
            matches!(result,Err(RuntimeError::Remote(ProtocolError{code:ErrorCode::Conflict,ref message,..})) if message.contains("cancelled")),
            "{result:?}"
        );
    }
    assert!(matches!(
        ask(&mut canceller, cancel()).await,
        ServerResult::UserShell(None)
    ));
    assert!(matches!(
        bounded(sender.request(ClientAction::GetSession {
            session_id: first.turn.session_id
        }))
        .await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::NotFound,
            ..
        }))
    ));
    assert!(!daemon.cwd.join("launches").exists());
    // A different command can still save the same draft.
    first.turn.id = CommandId::new();
    first.turn.command = "echo new".into();
    first.turn.exclude_from_context = false;
    ask(
        &mut sender,
        ClientAction::StartFirstShell(Box::new(first.clone())),
    )
    .await;
    let ended = inspect_until(&mut sender, first.turn.scope(), first.turn.id, |r| {
        r.status != UserShellStatus::Running
    })
    .await;
    assert_eq!(ended.status, UserShellStatus::Completed { exit_code: 0 });
    assert_eq!(ended.output.trim(), "new");
    assert!(!daemon.cwd.join("launches").exists());
    drop((owner, canceller, sender));
    daemon.stop().await;
}

async fn first_shell_replay_cannot_repeat_a_process() {
    let (daemon, listener, mut owner, session) = start_with_limit(2).await;
    let (_, first) = draft_shell(&mut owner, &session).await;
    let mut one = Client::connect(&daemon.paths).await.unwrap();
    let mut two = Client::connect(&daemon.paths).await.unwrap();
    let start = || ClientAction::StartFirstShell(Box::new(first.clone()));
    let (a, b) = tokio::join!(ask(&mut one, start()), ask(&mut two, start()));
    for reply in [a, b] {
        let ServerResult::UserShell(Some(record)) = reply else {
            panic!("expected a shell record")
        };
        assert_eq!(record.request, first.turn);
        assert_eq!(record.status, UserShellStatus::Running);
    }
    drop((one, owner));
    let (scope, id) = (first.turn.scope(), first.turn.id);
    let running = inspect_until(&mut two, scope, id, |r| {
        r.status != UserShellStatus::Running || r.output.contains("started")
    })
    .await;
    assert_eq!(running.status, UserShellStatus::Running, "{running:?}");
    let cancel = || ClientAction::CancelFirstShell(Box::new(first.clone()));
    let ServerResult::UserShell(Some(cancelling)) = ask(&mut two, cancel()).await else {
        panic!("expected a shell receipt")
    };
    assert_eq!(cancelling.request, first.turn);
    let ended = inspect_until(&mut two, scope, id, |r| {
        r.status != UserShellStatus::Running
    })
    .await;
    assert_eq!(ended.status, UserShellStatus::Cancelled);
    let ServerResult::UserShell(Some(cancelled)) = ask(&mut two, cancel()).await else {
        panic!("expected the stopped shell")
    };
    assert_eq!(*cancelled, ended);
    let ServerResult::UserShell(Some(replayed)) = ask(&mut two, start()).await else {
        panic!("expected the original receipt")
    };
    assert_eq!(*replayed, ended);
    let mut changed = first.clone();
    changed.turn.exclude_from_context = false;
    assert!(matches!(
        bounded(two.request(ClientAction::StartFirstShell(Box::new(changed)))).await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        }))
    ));
    assert_eq!(fs::read(daemon.cwd.join("launches")).unwrap(), b"x");
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    drop(two);
    daemon.stop().await;
}

async fn a_draft_running_a_shell_keeps_its_cancellation_route() {
    let (daemon, _listener, mut owner, session) = start_with_limit(2).await;
    let (branch, first) = draft_shell(&mut owner, &session).await;
    let shell = UserShellRequest {
        session_id: first.draft,
        branch_id: branch,
        ..first.turn.clone()
    };
    user_shell(&mut owner, UserShellAction::Start(shell.clone())).await;
    let session_id = first.turn.session_id;
    let mut sender = Client::connect(&daemon.paths).await.unwrap();
    let prompt = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id,
        branch_id: first.turn.branch_id,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Hello"),
        from_queue: None,
        supersede: None,
    });
    let goal = GoalRequest {
        id: CommandId::new(),
        session_id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: "Review the fixture".into(),
                criteria: vec!["Report results".into()],
            },
        },
    };
    for action in [
        ClientAction::StartFirstGoal(Box::new(FirstTurnRequest {
            draft: first.draft,
            creation: first.creation,
            create: first.create.clone(),
            trust: first.trust.clone(),
            preferences: first.preferences.clone(),
            turn: goal,
        })),
        ClientAction::StartFirstTurn(Box::new(FirstTurnRequest {
            draft: first.draft,
            creation: first.creation,
            create: first.create.clone(),
            trust: first.trust.clone(),
            preferences: first.preferences.clone(),
            turn: prompt,
        })),
        ClientAction::StartFirstShell(Box::new(first)),
    ] {
        let result = bounded(sender.request(action)).await;
        assert!(
            matches!(
                result,
                Err(RuntimeError::Remote(ProtocolError {
                    code: ErrorCode::Busy,
                    ..
                }))
            ),
            "{result:?}"
        );
    }
    assert!(matches!(
        bounded(sender.request(ClientAction::GetSession { session_id })).await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::NotFound,
            ..
        }))
    ));
    stop_shell(&mut owner, &shell).await;
    assert_eq!(fs::read(daemon.cwd.join("launches")).unwrap(), b"x");
    drop((owner, sender));
    daemon.stop().await;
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

/// A deliberate stop with verified process group cleanup leaves a paused
/// turn. Resume reports the interruption without repeating the command.
async fn rpc_abort_during_bash_pauses_then_resumes_with_a_partial_effect_warning() {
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
    // there can safely pause the turn. Exercise a partial effect by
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
    assert_eq!(aborted["data"]["state"], "paused", "{aborted}");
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

    let unknown = bounded(client.unknown_tools(session.id)).await.unwrap();
    assert!(unknown.is_empty(), "unexpected unknown calls: {unknown:?}");
    host.send(json!({"id": "resume", "type": "resume_run"}))
        .await;
    let (mut call, body) = request(&listener).await;
    assert!(
        body["messages"].to_string().contains(
            "Command cancelled. The process group was stopped. Check for partial changes"
        ),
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
