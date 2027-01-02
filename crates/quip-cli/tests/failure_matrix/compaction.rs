//! Check the raw journal as well as the projection sent after recovery.
use super::{
    journal::{client, receipt},
    tools::{completed, get_run, resume, start, tools},
    *,
};
use quip_test_support::{
    bounded::bounded,
    fault::{Action, FaultPlan, wait_reached},
    http::{CapturedRequest, FakeHttp, Reply, WireFault},
    ledger::EffectLedger,
    provider::COMPLETIONS_PATH,
    sse,
    store_oracle::consistent,
};
use quip_types::{ClientAction, ConversationNode, NodePayload, RunState, ServerResult, ToolState};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn summary(request: &CapturedRequest) -> bool {
    request.json()["messages"][0]["content"]
        .as_str()
        .is_some_and(|s| s.contains("Maintain a handoff summary"))
}

async fn launch<'a>(
    dirs: &'a RuntimeDirs,
    server: &FakeHttp,
    fault: Option<&FaultPlan>,
) -> ProcessDaemon<'a> {
    let mut service = ProcessDaemon::spawn(
        Path::new(QUIP),
        dirs,
        // One worker parks at the checkpoint. A second must serve the
        // inspection requests even when the runner has only one CPU.
        &[("TOKIO_WORKER_THREADS".into(), "2".into())],
        &[
            "--endpoint",
            &server.url(COMPLETIONS_PATH),
            "--context-tokens",
            "16384",
            "--output-tokens",
            "2048",
        ],
        fault,
    );
    service.ready().await;
    service
}

#[derive(Clone, Copy, PartialEq)]
enum Crash {
    BetweenChunks,
    AfterCommit,
}

async fn exercise(crash: Crash) {
    let dirs = RuntimeDirs::new("summary-recovery");
    let ledger = EffectLedger::new(dirs.cwd.join("effects"));
    let command = format!("{} && cat fixture.txt", ledger.shell_append("read"));
    // A real shell effect whose result is too large for the next request.
    // Its text spans several bounded summary chunks.
    std::fs::write(
        dirs.cwd.join("fixture.txt"),
        format!("start-of-file {} end-of-file", "~".repeat(36_000)),
    )
    .unwrap();
    let summaries = AtomicUsize::new(0);
    let generation = AtomicUsize::new(0);
    let provider = FakeHttp::respond_with(move |request| {
        if request.path() != COMPLETIONS_PATH {
            return Err(format!("unexpected path {}", request.path()));
        }
        if summary(request) {
            let index = summaries.fetch_add(1, Ordering::SeqCst);
            if crash == Crash::BetweenChunks && index == 1 {
                return Ok(
                    Reply::sse(vec![]).with_fault(WireFault::HoldBeforeReply(Arc::default()))
                );
            }
            return Ok(sse::answer(&format!("durable segment {index}")));
        }
        match generation.fetch_add(1, Ordering::SeqCst) {
            0 => Ok(sse::reply_then_tool(
                "read_once",
                "bash",
                json!({"command":command}),
            )),
            1 => Ok(sse::answer("complete")),
            _ => Err("unexpected extra generation".into()),
        }
    })
    .await;
    let point = "compaction.after_checkpoint";
    let plan = FaultPlan::new()
        .daemon(point, Action::Pause)
        .markers(dirs.path());
    let mut service = launch(
        &dirs,
        &provider,
        (crash == Crash::AfterCommit).then_some(&plan),
    )
    .await;
    let mut rpc = client(&dirs).await;
    let run = start(&dirs, &mut rpc).await;
    match crash {
        Crash::BetweenChunks => {
            provider
                .wait_for("second summary chunk", DEFAULT, |requests| {
                    requests.iter().filter(|r| summary(r)).count() >= 2
                })
                .await;
        }
        Crash::AfterCommit => {
            assert_eq!(
                wait_reached(dirs.path(), point, DEFAULT).await,
                service.id()
            );
        }
    }
    let before = history(&mut rpc, run.branch_id).await;
    let ServerResult::Branch(branch) = bounded(rpc.request(ClientAction::GetBranch {
        branch_id: run.branch_id,
    }))
    .await
    .unwrap() else {
        panic!("expected branch")
    };
    let original = tools(&mut rpc, run.id).await;
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].state, ToolState::Settled);
    let checkpoint =
        |node: &&ConversationNode| matches!(node.payload, NodePayload::Compaction { .. });
    assert_eq!(
        before.iter().filter(checkpoint).count(),
        usize::from(crash == Crash::AfterCommit)
    );
    let seen = provider.requests().iter().filter(|r| summary(r)).count();
    assert!(seen >= 2);
    service.sigkill();
    drop(rpc);
    let mut restarted = launch(&dirs, &provider, None).await;
    let mut rpc = client(&dirs).await;
    let recovered = get_run(&mut rpc, run.id).await;
    assert_eq!(recovered.state, RunState::Interrupted);
    assert_eq!(recovered.epoch, run.epoch + 1);
    assert_eq!(recovered.reason.as_deref(), Some("daemon_interrupted"));
    let restored = history(&mut rpc, run.branch_id).await;
    assert!(restored == before, "raw history changed on restart");
    receipt(&mut rpc, resume(&recovered)).await;
    completed(&mut rpc, run.id).await;
    let final_history = history(&mut rpc, run.branch_id).await;
    assert!(final_history.starts_with(&before));
    assert_eq!(final_history.iter().filter(checkpoint).count(), 1);
    let NodePayload::Compaction {
        source_revision,
        summary: committed,
        ..
    } = &final_history.iter().find(checkpoint).unwrap().payload
    else {
        unreachable!()
    };
    assert_eq!(
        *source_revision,
        branch.context_revision - u64::from(crash == Crash::AfterCommit)
    );
    assert_eq!(tools(&mut rpc, run.id).await, original);
    assert_eq!(ledger.entries(), ["read"]);
    restarted.sigkill();
    consistent(&dirs.state.join("journal.sqlite3"));
    let requests = provider.finish().await;
    let chunks: Vec<_> = requests
        .iter()
        .filter(|r| summary(r))
        .map(CapturedRequest::chat_request)
        .collect();
    let generations: Vec<_> = requests
        .iter()
        .filter(|r| !summary(r))
        .map(CapturedRequest::chat_request)
        .collect();
    assert_eq!(generations.len(), 2);
    assert!(generations[1]["messages"].to_string().contains(committed));
    assert_ne!(generations[0]["messages"], generations[1]["messages"]);
    let first = match crash {
        Crash::BetweenChunks => {
            assert_eq!(seen, 2);
            assert!(chunks.len() > seen);
            assert!(
                chunks[2]["messages"][2]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("start-of-file")
            );
            assert_eq!(chunks[0]["messages"][1], chunks[2]["messages"][1]);
            2
        }
        Crash::AfterCommit => {
            assert_eq!(seen, chunks.len());
            0
        }
    };
    let segments = chunks[first..]
        .iter()
        .map(|request| {
            request["messages"][2]["content"][0]["text"]
                .as_str()
                .unwrap()
        })
        .collect::<String>();
    assert_eq!(segments.matches("start-of-file").count(), 1);
    assert_eq!(segments.matches("end-of-file").count(), 1);
    assert_eq!(segments.matches('~').count(), 36_000);
    assert!(
        chunks.len() - first <= 5,
        "unexpected retries in a crash-free pass"
    );
    for (index, request) in chunks.iter().enumerate().skip(first + 1) {
        let carry = request["messages"][1]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(carry.ends_with(&format!("durable segment {}", index - 1)));
    }
}

#[tokio::test]
async fn daemon_killed_between_summary_chunks_keeps_raw_history_and_no_checkpoint() {
    exercise(Crash::BetweenChunks).await;
}

#[tokio::test]
async fn daemon_killed_after_checkpoint_commit_does_not_compact_twice() {
    exercise(Crash::AfterCommit).await;
}
