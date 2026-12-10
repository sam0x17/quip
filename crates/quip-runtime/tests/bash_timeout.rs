//! A real `bash` call through the daemon. The shell's process gate and guard
//! re-execute the current binary, so this target has no test harness: its
//! `main` serves those helper roles before running the test.

use quip_runtime::{Client, EnvironmentStore, ExecutionConfig, RuntimePaths, serve_with_executor};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::{sleep, timeout},
};

const NAME: &str = "root_continues_after_a_bash_timeout";

fn main() {
    let mut args = std::env::args().skip(1);
    // The helper roles must run before any async worker thread starts.
    match args.next().as_deref() {
        Some("__exec-gate") => return helper(quip_tools::exec_shell_gate()),
        Some("__shell-guard") => return helper(quip_tools::run_shell_guard()),
        _ => {}
    }
    let (list, selected) = selection(std::env::args().skip(1));
    if list {
        if selected {
            println!("{NAME}: test");
        }
        return;
    }
    if !selected {
        println!("test result: ok. 0 passed; 0 failed; 1 filtered out");
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(root_continues_after_a_bash_timeout());
    println!("test {NAME} ... ok");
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

/// Read libtest arguments as the harness would: whether to list, and whether
/// this one test is selected by the filters, `--skip`, `--exact` and
/// `--ignored`. Option values are not filters.
fn selection(args: impl IntoIterator<Item = String>) -> (bool, bool) {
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
    let matches = |pattern: &String| {
        if exact {
            NAME == pattern
        } else {
            NAME.contains(pattern.as_str())
        }
    };
    let selected = !ignored
        && (filters.is_empty() || filters.iter().any(matches))
        && !skips.iter().any(matches);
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

async fn root_continues_after_a_bash_timeout() {
    let directory = tempfile::Builder::new()
        .prefix("quip-bash-timeout-")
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
            name: "bash timeout fixture".into(),
            environment: Some(environment),
        }))),
    )
    .await
    else {
        panic!("expected a session receipt");
    };
    let CommandResult::Session(session) = created.result else {
        panic!("expected a session");
    };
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
    shutdown.send(()).unwrap();
    bounded(server).await.unwrap().unwrap();
}
