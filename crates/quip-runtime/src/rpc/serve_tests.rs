//! The command loop against a fake daemon, with small stdin and stdout
//! budgets and a host that stops reading.

use super::*;
use crate::rpc::{
    input::MIN_RECORD_COST,
    pool::Binding,
    test_daemon::{Fixture, ShellFault, fixture},
};
use quip_types::{
    BlobRef, BranchId, CommandId, ContentBlock, ConversationNode, ErrorCode, MAX_BLOB_CHUNK_BYTES,
    Message, NodeId, NodePayload, Role, TextBlobKind, UserShellRecord, UserShellRequest,
    UserShellStatus,
};
use serde_json::json;
use std::{collections::HashMap, sync::atomic::Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, DuplexStream};

pub(super) const LIMIT: Duration = Duration::from_secs(5);

/// What the loop shares, writing to `stdout` within a 1 KiB response
/// budget.
pub(super) async fn shared(fixture: &Fixture, stdout: DuplexStream) -> Arc<Shared> {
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
        settings: None,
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

pub(super) fn spawn_serve<R: AsyncBufRead + Unpin + Send + 'static>(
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
        item: None,
        seal: None,
    };
    let mut parent = None;
    for (role, block) in [(Role::User, stored('a')), (Role::Assistant, stored('b'))] {
        let id = NodeId::new();
        fixture.daemon.nodes.lock().unwrap().push(ConversationNode {
            step_ms: None,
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
        let request = commands::Request {
            ticket: &ticket,
            id: None,
            command,
        };
        let record = json!({"type": command});
        let error = commands::run(&shared, request, &mut Slot::empty(), record)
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
pub(super) async fn send(stdin: &mut DuplexStream, records: &[Value]) {
    let text: String = records.iter().map(|record| format!("{record}\n")).collect();
    stdin.write_all(text.as_bytes()).await.unwrap();
}

/// The next `count` responses, by `id`.
pub(super) async fn answers(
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

/// These two cases require the private request table or a held write.
/// Read their response fields here because the published crate has no
/// development dependency on the workspace's fixture harness.
fn wire_case(name: &str) -> Option<(Vec<Value>, Vec<Value>)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let file = root.join("fixtures/rpc/v1").join(format!("{name}.jsonl"));
    let lines = match std::fs::read_to_string(file) {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && !root.join(".git").exists() =>
        {
            return None;
        }
        other => other.unwrap(),
    };
    let mut commands = Vec::new();
    let mut replies = Vec::new();
    for line in lines.lines() {
        let mut row: Value = serde_json::from_str(line).unwrap();
        match row["dir"].as_str() {
            Some("in") => commands.push(row["record"].take()),
            Some("out") => replies.push(row["record"].take()),
            _ => panic!("invalid record {row}"),
        }
    }
    assert!(!commands.is_empty());
    assert_eq!(commands.len(), replies.len());
    Some((commands, replies))
}

fn check_replies(expected: &[Value], actual: &[Value]) {
    assert_eq!(expected.len(), actual.len());
    for pattern in expected {
        let reply = actual
            .iter()
            .find(|row| row["id"] == pattern["id"])
            .expect("reply for ID");
        for (key, value) in pattern.as_object().unwrap() {
            if key == "commandId" {
                assert!(reply[key].as_str().unwrap().parse::<CommandId>().is_ok());
            } else {
                assert_eq!(&reply[key], value, "{reply}");
            }
        }
    }
}

#[tokio::test]
async fn a_full_request_table_and_an_oversize_record_leave_control_available() {
    let Some((commands, expected)) = wire_case("admission") else {
        return;
    };
    let fixture = fixture();
    let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(&fixture, rpc_stdout).await;
    // Hold every ordinary slot across all four records. The first has an ID
    // that must still win over the full-table error.
    let _slots: Vec<_> = (0..quip_types::rpc::MAX_RPC_IN_FLIGHT)
        .map(|i| {
            shared
                .requests
                .admit((i == 0).then_some("active"), Lane::Read)
                .unwrap()
        })
        .collect();
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let (_signals, receiver) = mpsc::channel(1);
    let input = Input::with_limits(BufReader::new(rpc_stdin), 64, 4 * MIN_RECORD_COST);
    let serving = spawn_serve(shared, input, receiver);
    let mut lines = BufReader::new(stdout).lines();
    send(&mut stdin, &commands).await;
    let mut records = Vec::new();
    while records.len() < commands.len() {
        let line = tokio::time::timeout(LIMIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let row: Value = serde_json::from_str(&line).unwrap();
        if row["type"] == "response" {
            records.push(row);
        }
    }
    check_replies(&expected, &records);
    serving.abort();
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
    let case = wire_case("cancel-submitted");
    let commands = case
        .as_ref()
        .map(|(commands, _)| commands.clone())
        .unwrap_or_else(|| {
            vec![
                json!({"id": "rename", "type": "set_session_name", "name": "a"}),
                json!({"id": "stop rename", "type": "cancel", "targetId": "rename"}),
            ]
        });
    send(&mut stdin, &commands[..1]).await;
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
            commands[1].clone(),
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
    if let Some((_, expected)) = case {
        check_replies(
            &expected,
            &[first["stop rename"].clone(), rest[0].1.clone()],
        );
    }
    assert_eq!(rest[0].0, "rename", "{rest:?}");
    assert_eq!(rest[0].1["success"], true, "{}", rest[0].1);
    assert!(rest[0].1["commandId"].is_string(), "{}", rest[0].1);
    assert_eq!(rest[1].0, "read", "{rest:?}");
    assert_eq!(rest[1].1["success"], true, "{}", rest[1].1);
    assert_eq!(fixture.daemon.commands.load(Ordering::SeqCst), 1);
    serving.abort();
}

/// A shell record the fake daemon's script gives; the daemon fills in the
/// command it started.
fn shell(status: UserShellStatus, output: &str, output_offset: u64) -> UserShellRecord {
    UserShellRecord {
        request: UserShellRequest {
            id: CommandId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            command: String::new(),
            exclude_from_context: false,
        },
        status,
        output: output.into(),
        truncated: output_offset > 0,
        artifact: None,
        output_offset,
        printed_bytes: None,
        output_raw_end: None,
    }
}

/// Every record up to the response with `id`, which comes last.
async fn until_answer(
    lines: &mut tokio::io::Lines<BufReader<DuplexStream>>,
    id: &str,
) -> Vec<Value> {
    let mut records = Vec::new();
    loop {
        let line = tokio::time::timeout(LIMIT, lines.next_line())
            .await
            .expect("a record arrives")
            .unwrap()
            .unwrap();
        let record: Value = serde_json::from_str(&line).unwrap();
        let done = record["type"] == "response" && record["id"] == id;
        records.push(record);
        if done {
            return records;
        }
    }
}

/// The `bash_execution_update` records among `records`, as delta and gap.
fn updates(records: &[Value]) -> Vec<(String, bool)> {
    records
        .iter()
        .filter(|record| record["type"] == "bash_execution_update")
        .map(|record| {
            (
                record["delta"].as_str().unwrap().to_owned(),
                record["gap"] == true,
            )
        })
        .collect()
}

#[tokio::test]
async fn bash_streams_its_output_exactly_and_marks_what_fell_between_polls() {
    let fixture = fixture();
    fixture.daemon.shells.lock().unwrap().extend([
        shell(UserShellStatus::Running, "0123", 0),
        // Bytes 4 to 8 came and went between two polls.
        shell(UserShellStatus::Running, "89", 8),
        shell(
            UserShellStatus::Completed { exit_code: 3 },
            "0123456789ab",
            0,
        ),
    ]);
    let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(&fixture, rpc_stdout).await;
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let (_signals, receiver) = mpsc::channel(1);
    let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
    let mut lines = BufReader::new(stdout).lines();
    lines.next_line().await.unwrap();
    send(
        &mut stdin,
        &[json!({"id": "b1", "type": "bash", "command": "seq 1 9", "excludeFromContext": true})],
    )
    .await;
    let records = until_answer(&mut lines, "b1").await;
    assert_eq!(
        updates(&records),
        [
            ("0123".to_owned(), false),
            ("89".to_owned(), true),
            ("ab".to_owned(), false)
        ]
    );
    assert!(
        records[..records.len() - 1]
            .iter()
            .all(|record| record["id"] == "b1")
    );
    let answer = records.last().unwrap();
    assert_eq!(
        answer["data"],
        json!({"output": "0123456789ab", "exitCode": 3, "cancelled": false, "truncated": false}),
        "{answer}"
    );
    let started = fixture.daemon.shell.lock().unwrap().clone().unwrap();
    assert_eq!(started.command, "seq 1 9");
    assert!(started.exclude_from_context);
    serving.abort();
}

#[tokio::test]
async fn a_shortened_final_output_is_finished_from_the_full_captured_output() {
    let fixture = fixture();
    // The last character spans the first chunk read of the captured output.
    let mut full = "abc".to_owned();
    full.push_str(&"x".repeat(MAX_BLOB_CHUNK_BYTES as usize + 2 - 3));
    full.push_str("éyz");
    let artifact = BlobRef {
        sha256: "f".repeat(64),
        byte_length: full.len() as u64,
        media_type: "application/octet-stream".into(),
    };
    fixture
        .daemon
        .blobs
        .lock()
        .unwrap()
        .insert(artifact.sha256.clone(), full.clone().into_bytes());
    fixture.daemon.shells.lock().unwrap().extend([
        shell(UserShellStatus::Running, "abc", 0),
        UserShellRecord {
            truncated: true,
            artifact: Some(artifact.clone()),
            ..shell(UserShellStatus::Completed { exit_code: 0 }, "xxéyz", 0)
        },
    ]);
    let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(&fixture, rpc_stdout).await;
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let (_signals, receiver) = mpsc::channel(1);
    let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
    let mut lines = BufReader::new(stdout).lines();
    lines.next_line().await.unwrap();
    // A command without an id writes records without one.
    send(&mut stdin, &[json!({"type": "bash", "command": "big"})]).await;
    let mut records = Vec::new();
    while records
        .last()
        .is_none_or(|record: &Value| record["type"] != "response")
    {
        let line = tokio::time::timeout(LIMIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        records.push(serde_json::from_str(&line).unwrap());
    }
    let written = updates(&records);
    assert_eq!(written.len(), 3, "one record per chunk read");
    assert!(written.iter().all(|(_, gap)| !gap));
    let text: String = written.iter().map(|(delta, _)| delta.as_str()).collect();
    assert_eq!(text, full);
    assert_eq!(written[2].0, "éyz", "a split character waits for its rest");
    assert!(records.iter().all(|record| record.get("id").is_none()));
    let answer = &records.last().unwrap()["data"];
    assert_eq!(answer["output"], "xxéyz");
    assert_eq!(answer["truncated"], true);
    assert_eq!(
        answer["fullOutput"],
        serde_json::to_value(quip_types::rpc::RpcBlobRef::from(artifact)).unwrap()
    );
    serving.abort();
}

#[tokio::test]
async fn a_shortened_output_after_a_replaced_byte_goes_on_from_the_raw_byte_the_daemon_names() {
    let fixture = fixture();
    // One invalid byte decodes to three; the running output ends after it
    // at raw byte 3 and decoded byte 5.
    let mut full = b"a\xffb".to_vec();
    full.extend_from_slice(&[b'x'; 64]);
    full.extend_from_slice("\u{FFFD}yz".as_bytes());
    let artifact = BlobRef {
        sha256: "e".repeat(64),
        byte_length: full.len() as u64,
        media_type: "application/octet-stream".into(),
    };
    fixture
        .daemon
        .blobs
        .lock()
        .unwrap()
        .insert(artifact.sha256.clone(), full.clone());
    fixture.daemon.shells.lock().unwrap().extend([
        UserShellRecord {
            output_raw_end: Some(3),
            ..shell(UserShellStatus::Running, "a\u{FFFD}b", 0)
        },
        UserShellRecord {
            truncated: true,
            artifact: Some(artifact),
            printed_bytes: Some(5),
            ..shell(UserShellStatus::Completed { exit_code: 0 }, "\u{FFFD}yz", 0)
        },
    ]);
    let (mut stdin, mut lines, serving) = serving(&fixture).await;
    send(
        &mut stdin,
        &[json!({"id": "b", "type": "bash", "command": "binary"})],
    )
    .await;
    let records = until_answer(&mut lines, "b").await;
    let written = updates(&records);
    assert!(written.iter().all(|(_, gap)| !gap), "{written:?}");
    let text: String = written.iter().map(|(delta, _)| delta.as_str()).collect();
    assert_eq!(text, String::from_utf8_lossy(&full));
    serving.abort();
}

#[tokio::test]
async fn cancelling_bash_stops_the_shell_and_answers_with_what_it_wrote() {
    let fixture = fixture();
    fixture.daemon.shells.lock().unwrap().push_back(shell(
        UserShellStatus::Running,
        "working\n",
        0,
    ));
    let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(&fixture, rpc_stdout).await;
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let (_signals, receiver) = mpsc::channel(1);
    let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
    let mut lines = BufReader::new(stdout).lines();
    lines.next_line().await.unwrap();
    send(
        &mut stdin,
        &[json!({"id": "slow", "type": "bash", "command": "sleep 60"})],
    )
    .await;
    let first: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(first["type"], "bash_execution_update", "{first}");
    assert_eq!(first["delta"], "working\n");
    // Once started, the shell gave up its place: a change read after it
    // runs while the shell still does.
    send(
        &mut stdin,
        &[json!({"id": "mode", "type": "set_steering_mode", "mode": "one-at-a-time"})],
    )
    .await;
    let mode = answers(&mut lines, 1).await;
    assert_eq!(mode[0].0, "mode", "{mode:?}");
    send(
        &mut stdin,
        &[json!({"id": "stop", "type": "cancel", "targetId": "slow"})],
    )
    .await;
    let answered: HashMap<_, _> = answers(&mut lines, 2).await.into_iter().collect();
    assert_eq!(answered["stop"]["data"], json!({"state": "cancelled"}));
    let slow = &answered["slow"];
    assert_eq!(slow["success"], true, "{slow}");
    assert_eq!(
        slow["data"],
        json!({"output": "working\n", "cancelled": true, "truncated": false})
    );
    let actions = fixture.daemon.shell_actions.lock().unwrap().clone();
    assert_eq!(actions.first(), Some(&"start"));
    assert_eq!(
        actions.iter().filter(|action| **action == "cancel").count(),
        1,
        "{actions:?}"
    );
    serving.abort();
}

#[tokio::test]
async fn abort_bash_cancels_the_running_shell_and_succeeds_without_one() {
    let fixture = fixture();
    let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(&fixture, rpc_stdout).await;
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let (_signals, receiver) = mpsc::channel(1);
    let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
    let mut lines = BufReader::new(stdout).lines();
    lines.next_line().await.unwrap();
    send(&mut stdin, &[json!({"id": "none", "type": "abort_bash"})]).await;
    let none = answers(&mut lines, 1).await;
    assert_eq!(none[0].1["success"], true, "{:?}", none[0]);
    assert!(none[0].1.get("data").is_none(), "{:?}", none[0]);
    assert_eq!(*fixture.daemon.shell_actions.lock().unwrap(), ["active"]);

    // A shell another client started.
    fixture
        .daemon
        .shells
        .lock()
        .unwrap()
        .push_back(shell(UserShellStatus::Running, "", 0));
    send(&mut stdin, &[json!({"id": "abort", "type": "abort_bash"})]).await;
    let abort = answers(&mut lines, 1).await;
    assert_eq!(abort[0].1["success"], true, "{:?}", abort[0]);
    assert_eq!(
        *fixture.daemon.shell_actions.lock().unwrap(),
        ["active", "active", "cancel"]
    );
    serving.abort();
}

#[tokio::test]
async fn abort_bash_cancels_this_process_s_shell_after_another_branch_was_selected() {
    let fixture = fixture();
    fixture.daemon.shells.lock().unwrap().push_back(shell(
        UserShellStatus::Running,
        "working\n",
        0,
    ));
    let (mut stdin, mut lines, serving) = serving(&fixture).await;
    send(
        &mut stdin,
        &[json!({"id": "mine", "type": "bash", "command": "sleep 600"})],
    )
    .await;
    let first: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(first["delta"], "working\n", "{first}");
    // Another client selected another branch, where no shell runs.
    fixture
        .daemon
        .shell_faults
        .lock()
        .unwrap()
        .push_back(("active", ShellFault::Missing));
    send(&mut stdin, &[json!({"id": "abort", "type": "abort_bash"})]).await;
    let answered: HashMap<_, _> = answers(&mut lines, 2).await.into_iter().collect();
    assert_eq!(answered["abort"]["success"], true, "{}", answered["abort"]);
    let mine = &answered["mine"];
    assert_eq!(mine["success"], true, "{mine}");
    assert_eq!(mine["data"]["cancelled"], true, "{mine}");
    let actions = fixture.daemon.shell_actions.lock().unwrap().clone();
    assert_eq!(
        actions.iter().filter(|action| **action == "cancel").count(),
        1,
        "the shell cancels itself once: {actions:?}"
    );
    assert!(fixture.daemon.shell_faults.lock().unwrap().is_empty());
    serving.abort();
}

fn extension_command(name: &str) -> quip_types::ExtensionCommandInfo {
    quip_types::ExtensionCommandInfo {
        extension: "hello".into(),
        name: name.into(),
        description: String::new(),
        argument_hint: None,
    }
}

#[tokio::test]
async fn a_slash_message_lists_the_commands_once_and_holds_its_place_meanwhile() {
    let fixture = fixture();
    fixture
        .daemon
        .extension_commands
        .lock()
        .unwrap()
        .push(extension_command("hello"));
    // An extension that hangs at startup holds the first listing.
    fixture.daemon.hold_listings.store(true, Ordering::SeqCst);
    let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(&fixture, rpc_stdout).await;
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let (_signals, receiver) = mpsc::channel(1);
    let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
    let mut lines = BufReader::new(stdout).lines();
    lines.next_line().await.unwrap();
    send(
        &mut stdin,
        &[json!({"id": "slow", "type": "prompt", "message": "/hello Ada"})],
    )
    .await;
    tokio::time::timeout(LIMIT, async {
        while fixture.daemon.listings.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the prompt must list the commands");
    // A read waits for the changes read before it, the listing included.
    send(
        &mut stdin,
        &[json!({"id": "mode", "type": "set_steering_mode", "mode": "all"})],
    )
    .await;
    let quiet = tokio::time::timeout(Duration::from_millis(150), lines.next_line());
    assert!(quiet.await.is_err(), "the read waits for the listing");
    send(
        &mut stdin,
        &[json!({"id": "stop", "type": "cancel", "targetId": "slow"})],
    )
    .await;
    let stopped: HashMap<_, _> = answers(&mut lines, 3).await.into_iter().collect();
    assert_eq!(stopped["slow"]["code"], "cancelled", "{}", stopped["slow"]);
    assert_eq!(
        stopped["mode"]["code"], "unsupported",
        "{}",
        stopped["mode"]
    );

    // The next lookup lists them, and later ones check that list. A
    // message that names no command is a turn's.
    fixture.daemon.hold_listings.store(false, Ordering::SeqCst);
    send(
        &mut stdin,
        &[
            json!({"id": "other", "type": "prompt", "message": "/goodbye"}),
            json!({"id": "queued", "type": "follow_up", "message": "/hello Ada"}),
        ],
    )
    .await;
    let looked: HashMap<_, _> = answers(&mut lines, 2).await.into_iter().collect();
    assert_eq!(
        looked["other"]["data"]["disposition"], "started",
        "{}",
        looked["other"]
    );
    assert_eq!(
        looked["queued"]["error"],
        "Extension command \"/hello\" cannot be queued. Use prompt() or execute the command when not streaming."
    );
    send(
        &mut stdin,
        &[json!({"id": "steer", "type": "steer", "message": "/goodbye"})],
    )
    .await;
    let steered = answers(&mut lines, 1).await;
    assert_eq!(
        steered[0].1["data"]["disposition"], "queued",
        "{:?}",
        steered[0]
    );
    assert_eq!(fixture.daemon.listings.load(Ordering::SeqCst), 2);

    // get_commands lists them again, and messages check its list.
    fixture
        .daemon
        .extension_commands
        .lock()
        .unwrap()
        .push(extension_command("goodbye"));
    send(&mut stdin, &[json!({"id": "list", "type": "get_commands"})]).await;
    let listed = answers(&mut lines, 1).await;
    let names: Vec<_> = listed[0].1["data"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].clone())
        .collect();
    assert_eq!(names, [json!("hello"), json!("goodbye")]);
    send(
        &mut stdin,
        &[json!({"id": "steer", "type": "steer", "message": "/goodbye"})],
    )
    .await;
    let refused = answers(&mut lines, 1).await;
    assert_eq!(refused[0].1["code"], "invalid_request", "{:?}", refused[0]);
    assert_eq!(fixture.daemon.listings.load(Ordering::SeqCst), 3);
    serving.abort();
}

/// The command loop serving `fixture`'s daemon: its stdin, and its stdout
/// after `rpc_ready`.
async fn serving(
    fixture: &Fixture,
) -> (
    DuplexStream,
    tokio::io::Lines<BufReader<DuplexStream>>,
    tokio::task::JoinHandle<(RpcExit, bool)>,
) {
    let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
    let shared = shared(fixture, rpc_stdout).await;
    let (stdin, rpc_stdin) = tokio::io::duplex(4096);
    let (signals, receiver) = mpsc::channel(1);
    // The loop stops when its signals end.
    std::mem::forget(signals);
    let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
    let mut lines = BufReader::new(stdout).lines();
    lines.next_line().await.unwrap();
    (stdin, lines, serving)
}

const QUEUE_FULL: ShellFault = ShellFault::Refuse(
    ErrorCode::Busy,
    "execution queue is full; retry the same command ID",
);

#[tokio::test]
async fn bash_sends_a_start_or_poll_the_daemon_was_too_busy_for_again() {
    let fixture = fixture();
    fixture.daemon.shells.lock().unwrap().extend([
        shell(UserShellStatus::Running, "one\n", 0),
        shell(UserShellStatus::Running, "one\ntwo\n", 0),
        shell(UserShellStatus::Completed { exit_code: 0 }, "one\ntwo\n", 0),
    ]);
    fixture.daemon.shell_faults.lock().unwrap().extend([
        ("start", QUEUE_FULL),
        ("start", ShellFault::HangUp),
        ("inspect", QUEUE_FULL),
        ("inspect", ShellFault::HangUp),
        ("inspect", QUEUE_FULL),
    ]);
    let (mut stdin, mut lines, serving) = serving(&fixture).await;
    send(
        &mut stdin,
        &[json!({"id": "b", "type": "bash", "command": "two"})],
    )
    .await;
    let records = until_answer(&mut lines, "b").await;
    assert_eq!(
        updates(&records),
        [("one\n".to_owned(), false), ("two\n".to_owned(), false)]
    );
    let answer = records.last().unwrap();
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["data"]["exitCode"], 0, "{answer}");
    assert!(fixture.daemon.shell_faults.lock().unwrap().is_empty());
    serving.abort();
}

#[tokio::test]
async fn a_shell_that_may_have_started_is_never_answered_as_retryable() {
    // Every start reaches the daemon, which never answers. A reused
    // connection's first send may be sent once more on a new one.
    let fixture = fixture();
    fixture
        .daemon
        .shell_faults
        .lock()
        .unwrap()
        .extend(std::iter::repeat_n(("start", ShellFault::HangUp), 10));
    let (mut stdin, mut lines, serving) = serving(&fixture).await;
    send(
        &mut stdin,
        &[json!({"id": "b", "type": "bash", "command": "git push"})],
    )
    .await;
    let records = until_answer(&mut lines, "b").await;
    let answer = records.last().unwrap();
    assert_eq!(answer["code"], "internal", "{answer}");
    assert_eq!(answer["retryable"], false, "{answer}");
    assert!(
        answer["error"]
            .as_str()
            .unwrap()
            .ends_with("the quip daemon may have started the shell command; check what it did before running it again"),
        "{answer}"
    );

    assert!(fixture.daemon.shell_actions.lock().unwrap().is_empty());

    // A busy refusal started nothing, so it may be sent again; only a full
    // queue is waited out.
    fixture.daemon.shell_faults.lock().unwrap().clear();
    fixture.daemon.shell_faults.lock().unwrap().push_back((
        "start",
        ShellFault::Refuse(ErrorCode::Busy, "daemon is busy; retry the shell command"),
    ));
    send(
        &mut stdin,
        &[json!({"id": "busy", "type": "bash", "command": "true"})],
    )
    .await;
    let records = until_answer(&mut lines, "busy").await;
    let answer = records.last().unwrap();
    assert_eq!(answer["code"], "busy", "{answer}");
    assert_eq!(answer["retryable"], true, "{answer}");
    assert_eq!(answer["error"], "daemon is busy; retry the shell command");
    assert!(fixture.daemon.shell_faults.lock().unwrap().is_empty());
    assert!(fixture.daemon.shell_actions.lock().unwrap().is_empty());

    // A poll the daemon refuses ends the records with a gap, and the shell
    // may still run.
    fixture
        .daemon
        .shells
        .lock()
        .unwrap()
        .push_back(shell(UserShellStatus::Running, "partial", 0));
    fixture.daemon.shell_faults.lock().unwrap().push_back((
        "inspect",
        ShellFault::Refuse(ErrorCode::Internal, "the shell's record is unreadable"),
    ));
    send(
        &mut stdin,
        &[json!({"id": "lost", "type": "bash", "command": "sleep 60"})],
    )
    .await;
    let records = until_answer(&mut lines, "lost").await;
    assert_eq!(
        updates(&records),
        [("partial".to_owned(), false), (String::new(), true)]
    );
    let answer = records.last().unwrap();
    assert_eq!(answer["code"], "internal", "{answer}");
    assert_eq!(answer["retryable"], false, "{answer}");
    assert_eq!(
        answer["error"],
        "the shell's record is unreadable; the shell command may still be running; check what it did before running it again"
    );
    serving.abort();
}
