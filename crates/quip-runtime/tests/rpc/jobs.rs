//! `compact` against a daemon in this process, whose summary comes from the
//! fake model endpoint. Real `bash` commands need the shell helpers only a
//! test without a harness can serve; tests/real_shell.rs runs them.

use super::*;

/// Runs one turn of the chat whose reply is `answer`.
async fn turn(client: &mut Client, listener: &TcpListener, session: &Session, answer: &str) {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the branch");
    };
    let run_id = RunId::new();
    let turn = CommandRequest::new(Command::BeginTurn {
        id: run_id,
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: branch.context_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Tell me more."),
        from_queue: None,
        supersede: None,
    });
    let ServerResult::Command(_) = ask(client, ClientAction::StartTurn(Box::new(turn))).await
    else {
        panic!("expected a turn receipt");
    };
    let mut stream = request(listener).await;
    reply(&mut stream, answer).await;
    bounded(async {
        loop {
            let ServerResult::Run(run) = ask(client, ClientAction::GetRun { run_id }).await else {
                panic!("expected a run");
            };
            if !matches!(run.state, RunState::Running | RunState::Waiting) {
                assert_eq!(run.state, RunState::Completed, "{run:?}");
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// A chat with an older turn larger than the recent tokens a 64K window
/// keeps, so `compact` has something to summarize, and the RPC bound to it.
async fn compactable(fixture: &Fixture, client: &mut Client, listener: &TcpListener) -> Host {
    let session = fixture.session(client, "compactable").await;
    let padding = "older-turn-padding|".repeat(480);
    turn(client, listener, &session, &padding).await;
    turn(client, listener, &session, "newest-turn-marker").await;
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    fixture.rpc(options, 1024 * 1024).await.0
}

/// The records up to the response with `id`, and that response.
async fn answer_among_events(host: &mut Host, id: &str) -> (Value, Vec<Value>) {
    let mut others = Vec::new();
    loop {
        let record = host.next().await;
        if record["type"] == "response" && record["id"] == id {
            return (record, others);
        }
        others.push(record);
    }
}

fn compaction_records(records: &[Value]) -> Vec<&Value> {
    records
        .iter()
        .filter(|record| {
            matches!(
                record["type"].as_str(),
                Some("compaction_start" | "compaction_end")
            )
        })
        .collect()
}

#[tokio::test]
async fn compact_writes_manual_records_and_answers_with_its_checkpoint() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let mut host = compactable(&fixture, &mut client, &listener).await;

    host.send_all(&quip_test_support::rpc_fixture::inputs("compact"))
        .await;
    let mut summary = request(&listener).await;
    // While the summary is written, the process reports its own compaction.
    let (state, before) = host
        .call_among_events(json!({"id": "state", "type": "get_state"}))
        .await;
    assert_eq!(data(&state)["isCompacting"], true, "{state}");
    assert_eq!(
        compaction_records(&before),
        [&json!({"type": "compaction_start", "reason": "manual"})]
    );
    reply(&mut summary, "Summary of the earlier turns.").await;
    let (answer, records) = answer_among_events(&mut host, "c").await;
    let mut wire = before;
    wire.extend(records.iter().cloned());
    wire.push(answer.clone());
    quip_test_support::rpc_fixture::verify("compact", &wire);
    let answer = data(&answer);
    assert!(
        answer["summary"]
            .as_str()
            .unwrap()
            .contains("Summary of the earlier turns."),
        "{answer}"
    );
    assert_eq!(answer["tokensBefore"], Value::Null);
    assert_eq!(answer["estimatedTokensAfter"], Value::Null);
    let first_kept = answer["firstKeptEntryId"].as_str().unwrap();
    // The checkpoint's end is written before the answer, with the stream's
    // sequence, and no threshold record names it.
    let [end] = &compaction_records(&records)[..] else {
        panic!("expected one compaction record: {records:#?}");
    };
    assert_eq!(end["reason"], "manual", "{end}");
    assert!(end["seq"].is_u64(), "{end}");
    assert_eq!(
        end["result"],
        json!({"summary": answer["summary"], "firstKeptEntryId": first_kept})
    );
    assert_eq!(end["aborted"], false);
    assert_eq!(end["willRetry"], false);
    let state = host.call(json!({"id": "after", "type": "get_state"})).await;
    assert_eq!(data(&state)["isCompacting"], false, "{state}");
    let stats = host
        .call(json!({"id": "after-stats", "type": "get_session_stats"}))
        .await;
    let usage = &data(&stats)["contextUsage"];
    assert_eq!(usage.get("tokens"), Some(&Value::Null));
    assert_eq!(usage.get("percent"), Some(&Value::Null));

    // Nothing was said since: the second one fails, after its own records.
    host.send_all(&[json!({"id": "again", "type": "compact"})])
        .await;
    let (again, records) = answer_among_events(&mut host, "again").await;
    assert_eq!(failure(&again, "conflict"), "Already compacted");
    assert_eq!(
        compaction_records(&records),
        [
            &json!({"type": "compaction_start", "reason": "manual"}),
            &json!({
                "type": "compaction_end", "reason": "manual", "aborted": false,
                "willRetry": false, "errorMessage": "Compaction failed: Already compacted",
            }),
        ]
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn a_cancelled_compact_ends_aborted_and_a_new_chat_has_nothing_to_compact() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let mut host = compactable(&fixture, &mut client, &listener).await;

    host.send_all(&[json!({"id": "c", "type": "compact"})])
        .await;
    // The model is asked for the summary and never answers.
    let _summary = request(&listener).await;
    host.send_all(&[json!({"id": "stop", "type": "cancel", "targetId": "c"})])
        .await;
    let mut records = Vec::new();
    let mut answers = HashMap::new();
    while answers.len() < 2 {
        let record = host.next().await;
        if record["type"] == "response" {
            answers.insert(record["id"].as_str().unwrap().to_owned(), record);
        } else {
            records.push(record);
        }
    }
    assert_eq!(data(&answers["stop"]), &json!({"state": "cancelled"}));
    assert_eq!(failure(&answers["c"], "cancelled"), "Compaction cancelled");
    assert_eq!(
        compaction_records(&records),
        [
            &json!({"type": "compaction_start", "reason": "manual"}),
            &json!({
                "type": "compaction_end", "reason": "manual", "aborted": true, "willRetry": false,
            }),
        ]
    );
    let state = host.call(json!({"id": "state", "type": "get_state"})).await;
    assert_eq!(data(&state)["isCompacting"], false, "{state}");
    // This fixture reports no prompt counts. Without a committed checkpoint
    // the original zero reading survives cancellation.
    let stats = host
        .call(json!({"id": "cancelled-stats", "type": "get_session_stats"}))
        .await;
    let usage = &data(&stats)["contextUsage"];
    assert_eq!(usage["tokens"], 0);
    assert_eq!(usage["percent"], 0.0);
    assert_eq!(host.close().await, RpcExit::InputClosed);

    let empty = fixture.session(&mut client, "empty").await;
    let options = fixture.options(
        RpcSelection::Existing(empty.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, _) = fixture.rpc(options, 1024 * 1024).await;
    let too_long = "x".repeat(MAX_COMPACTION_INSTRUCTIONS_BYTES + 1);
    let refused = host
        .call(json!({"id": "long", "type": "compact", "customInstructions": too_long}))
        .await;
    assert_eq!(
        failure(&refused, "invalid_request"),
        "Compaction instructions must be valid text up to 8192 bytes."
    );
    host.send_all(&[json!({"id": "small", "type": "compact"})])
        .await;
    let (small, records) = answer_among_events(&mut host, "small").await;
    assert_eq!(
        failure(&small, "conflict"),
        "Nothing to compact (session too small)"
    );
    assert_eq!(
        compaction_records(&records)[1]["errorMessage"],
        "Compaction failed: Nothing to compact (session too small)"
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}
