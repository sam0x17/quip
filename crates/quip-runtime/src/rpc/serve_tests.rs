//! The command loop against a fake daemon, with small stdin and stdout
//! budgets and a host that stops reading.

use super::*;
use crate::rpc::{
    input::MIN_RECORD_COST,
    pool::Binding,
    test_daemon::{Fixture, fixture},
};
use quip_types::{
    BlobRef, BranchId, ContentBlock, ConversationNode, Message, NodeId, NodePayload, Role,
    TextBlobKind,
};
use serde_json::json;
use std::{collections::HashMap, sync::atomic::Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, DuplexStream};

const LIMIT: Duration = Duration::from_secs(5);

/// What the loop shares, writing to `stdout` within a 1 KiB response
/// budget.
async fn shared(fixture: &Fixture, stdout: DuplexStream) -> Arc<Shared> {
    let (control, pid) = pool::handshake(&fixture.paths, LIMIT).await.unwrap();
    let tuning = RpcTuning {
        drain: Duration::from_millis(200),
        ..RpcTuning::default()
    };
    let binding = Binding::saved(SessionId::new(), pid, 0);
    let pool = Pool::new(fixture.paths.clone(), tuning, binding, control);
    let limits = OutputLimits {
        response_bytes: 1024,
        ..OutputLimits::default()
    };
    let (output, _writer) = Output::start(stdout, b"{\"type\":\"rpc_ready\"}".to_vec(), limits, 0);
    let context = Context {
        paths: fixture.paths.clone(),
        setup: PreparedSetup::default(),
        cwd: fixture.paths.state.clone(),
        ephemeral: false,
    };
    Arc::new(Shared::new(
        pool,
        output,
        EventStream::idle(),
        tuning,
        context,
    ))
}

fn spawn_serve<R: AsyncBufRead + Unpin + Send + 'static>(
    shared: Arc<Shared>,
    input: Input<R>,
    mut signals: mpsc::Receiver<RpcSignal>,
) -> tokio::task::JoinHandle<(RpcExit, bool)> {
    tokio::spawn(async move { serve(&shared, input, &mut signals).await })
}

#[tokio::test]
async fn control_commands_hold_their_stdin_budget_until_their_responses_are_queued() {
    let fixture = fixture();
    // The host never reads stdout.
    let (rpc_stdout, _stdout) = tokio::io::duplex(64);
    let shared = shared(&fixture, rpc_stdout).await;
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let input = Input::with_limits(
        BufReader::with_capacity(4096, rpc_stdin),
        64 * 1024,
        4 * MIN_RECORD_COST,
    );
    let (_signals, receiver) = mpsc::channel(1);
    let serving = spawn_serve(shared, input, receiver);
    let line = b"{\"type\":\"cancel\",\"targetId\":\"x\"}\n";
    let mut sent = 0;
    while sent < 5000 {
        match tokio::time::timeout(Duration::from_millis(500), stdin.write_all(line)).await {
            Ok(written) => {
                written.unwrap();
                sent += 1;
            }
            Err(_) => break,
        }
    }
    // About 10 responses fit the budget and four commands wait for room,
    // holding the rest of stdin's budget; the pipes hold a few hundred more.
    assert!(
        sent < 1000,
        "{sent} cancel lines read from a host that reads nothing"
    );
    serving.abort();
}

#[tokio::test]
async fn signals_and_a_closed_stdout_stop_the_loop_while_a_refused_line_waits_for_room() {
    let lines = "{\"type\":\"teleport\"}\n".repeat(200);
    for signal in [
        Some(RpcSignal::Terminate { exit_code: 143 }),
        Some(RpcSignal::Interrupt),
        None,
    ] {
        let fixture = fixture();
        let (rpc_stdout, stdout) = tokio::io::duplex(64);
        let shared = shared(&fixture, rpc_stdout).await;
        let (mut stdin, rpc_stdin) = tokio::io::duplex(64 * 1024);
        stdin.write_all(lines.as_bytes()).await.unwrap();
        let (signals, receiver) = mpsc::channel(1);
        let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
        // The unknown commands' failures fill the response budget, and the
        // loop waits for room for the next.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!serving.is_finished());
        let expected = match signal {
            Some(signal) => {
                signals.send(signal).await.unwrap();
                match signal {
                    RpcSignal::Interrupt => RpcExit::Interrupted,
                    RpcSignal::Terminate { exit_code } => RpcExit::Terminated { exit_code },
                }
            }
            None => {
                drop(stdout);
                RpcExit::OutputClosed
            }
        };
        let (exit, _) = tokio::time::timeout(LIMIT, serving)
            .await
            .expect("the loop must stop while a response waits for room")
            .unwrap();
        assert_eq!(exit, expected);
    }
}

#[tokio::test]
async fn whole_stored_text_is_not_read_past_what_a_record_can_hold() {
    let fixture = fixture();
    let branch_id = BranchId::new();
    let stored = |sha: char| ContentBlock::TextBlob {
        source: BlobRef {
            sha256: sha.to_string().repeat(64),
            media_type: "text/plain".into(),
            byte_length: 65 * 1024 * 1024,
        },
        preview: "the start".into(),
        kind: TextBlobKind::Text,
    };
    let mut parent = None;
    for (role, block) in [(Role::User, stored('a')), (Role::Assistant, stored('b'))] {
        let id = NodeId::new();
        fixture.daemon.nodes.lock().unwrap().push(ConversationNode {
            id,
            session_id: SessionId::new(),
            branch_id,
            parent,
            payload: NodePayload::Message(Message {
                role,
                content: vec![block],
                tool_call_id: None,
                model: None,
                usage: None,
            }),
            created_at: 0,
        });
        parent = Some(id);
    }
    let (rpc_stdout, _stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(&fixture, rpc_stdout).await;
    for command in ["get_fork_messages", "get_last_assistant_text"] {
        let ticket = shared.requests.admit(None, Lane::Large).unwrap();
        let error = commands::run(&shared, &ticket, command, json!({"type": command}))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, RpcErrorCode::TooLarge, "{command}: {error:?}");
    }
    assert_eq!(fixture.daemon.blob_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelling_an_export_removes_its_partial_file_and_closes_its_connection() {
    let fixture = fixture();
    let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(&fixture, rpc_stdout).await;
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let (_signals, receiver) = mpsc::channel(1);
    let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("chat.jsonl");
    let export = json!({"id": "export", "type": "export_jsonl", "outputPath": destination});
    stdin
        .write_all(format!("{export}\n").as_bytes())
        .await
        .unwrap();
    // The first chunk arrives and the second never does.
    let partial = tokio::time::timeout(LIMIT, async {
        loop {
            let entries: Vec<_> = std::fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            if fixture.daemon.export_reads.load(Ordering::SeqCst) == 2 && entries.len() == 1 {
                break entries[0].clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the export must stall on its second chunk");
    assert!(
        partial.to_string_lossy().ends_with(".part"),
        "{}",
        partial.display()
    );
    assert!(std::fs::metadata(&partial).unwrap().len() > 0);
    let closed = fixture.daemon.closed.load(Ordering::SeqCst);
    stdin
        .write_all(b"{\"id\":\"stop\",\"type\":\"cancel\",\"targetId\":\"export\"}\n")
        .await
        .unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut answers = HashMap::new();
    while answers.len() < 2 {
        let line = tokio::time::timeout(LIMIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let record: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = record["id"].as_str() {
            answers.insert(id.to_owned(), record);
        }
    }
    assert_eq!(answers["stop"]["data"], json!({"state": "cancelled"}));
    assert_eq!(
        answers["export"]["code"], "cancelled",
        "{}",
        answers["export"]
    );
    let left: Vec<_> = std::fs::read_dir(directory.path()).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
    // The export's own connection closed, which discards what the daemon
    // staged.
    tokio::time::timeout(LIMIT, async {
        while fixture.daemon.closed.load(Ordering::SeqCst) == closed {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the export's connection must close");
    serving.abort();
}

/// Writes each record on a line of its own.
async fn send(stdin: &mut DuplexStream, records: &[Value]) {
    let text: String = records.iter().map(|record| format!("{record}\n")).collect();
    stdin.write_all(text.as_bytes()).await.unwrap();
}

/// The next `count` responses, by `id`.
async fn answers(
    lines: &mut tokio::io::Lines<BufReader<DuplexStream>>,
    count: usize,
) -> Vec<(String, Value)> {
    let mut answers = Vec::new();
    while answers.len() < count {
        let line = tokio::time::timeout(LIMIT, lines.next_line())
            .await
            .expect("a response arrives")
            .unwrap()
            .unwrap();
        let record: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = record["id"].as_str() {
            answers.push((id.to_owned(), record));
        }
    }
    answers
}

#[tokio::test]
async fn a_read_waits_for_a_change_read_before_it_which_cancel_cannot_stop_once_sent() {
    let fixture = fixture();
    let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(&fixture, rpc_stdout).await;
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let (_signals, receiver) = mpsc::channel(1);
    let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
    let mut lines = BufReader::new(stdout).lines();
    send(
        &mut stdin,
        &[json!({"id": "rename", "type": "set_session_name", "name": "a"})],
    )
    .await;
    // The daemon holds the rename's durable command.
    tokio::time::timeout(LIMIT, async {
        while fixture.daemon.commands.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the rename must reach the daemon");
    send(
        &mut stdin,
        &[
            json!({"id": "read", "type": "set_steering_mode", "mode": "one-at-a-time"}),
            json!({"id": "later", "type": "set_session_name", "name": "b"}),
            json!({"id": "ping", "type": "ping"}),
            json!({"id": "stop later", "type": "cancel", "targetId": "later"}),
            json!({"id": "stop rename", "type": "cancel", "targetId": "rename"}),
        ],
    )
    .await;
    let first: HashMap<_, _> = answers(&mut lines, 4).await.into_iter().collect();
    assert!(
        !first.contains_key("read") && !first.contains_key("rename"),
        "{first:?}"
    );
    assert_eq!(first["ping"]["success"], true, "{}", first["ping"]);
    // The change waiting for its place stops; the one sent completes.
    assert_eq!(first["stop later"]["data"], json!({"state": "cancelled"}));
    assert_eq!(first["later"]["code"], "cancelled", "{}", first["later"]);
    assert_eq!(first["stop rename"]["data"], json!({"state": "too_late"}));
    let quiet = tokio::time::timeout(Duration::from_millis(100), lines.next_line()).await;
    assert!(
        quiet.is_err(),
        "the read must wait for the rename: {quiet:?}"
    );

    fixture.daemon.release.notify_one();
    let rest = answers(&mut lines, 2).await;
    assert_eq!(rest[0].0, "rename", "{rest:?}");
    assert_eq!(rest[0].1["success"], true, "{}", rest[0].1);
    assert!(rest[0].1["commandId"].is_string(), "{}", rest[0].1);
    assert_eq!(rest[1].0, "read", "{rest:?}");
    assert_eq!(rest[1].1["success"], true, "{}", rest[1].1);
    assert_eq!(fixture.daemon.commands.load(Ordering::SeqCst), 1);
    serving.abort();
}
