//! Exercise capacity recovery through the daemon and its real journal.

use super::*;
use quip_test_support::{provider::FakeProvider, sse, store_oracle::consistent};

const OLD: &str = "old-fixture-message|";
const SUMMARY: &str = "The fixture result is 42.";
const LATEST: &str = "What was the result?";

#[tokio::test]
async fn persistent_memory_admission_compacts_once_then_blocks_and_recovers_on_a_smaller_context() {
    memory_failure(false).await;
}

#[tokio::test]
async fn memory_refusal_during_the_summary_blocks_without_repeating_the_request() {
    memory_failure(true).await;
}

async fn memory_failure(summary_fails: bool) {
    // Keep the entire transcript under the minimum summary chunk so a
    // refusal cannot lead to another attempt with a smaller chunk.
    let fixture = Fixture::new();
    let mut replies = vec![sse::answer(OLD), sse::memory_admission()];
    if summary_fails {
        replies.push(sse::memory_admission());
    } else {
        replies.extend([
            sse::answer(SUMMARY),
            sse::memory_admission(),
            sse::answer("42"),
        ]);
    }
    let provider = FakeProvider::start(replies).await;
    let mut config = chat_models::context_config(&provider.endpoint(), 262_144);
    config.retry = retry::QUICK;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture.session(&mut client).await;
    let first = settings::turn(&mut client, &session, "Record the result.").await;
    assert_eq!(
        finished_run(&mut client, first.id).await.state,
        RunState::Completed
    );
    let original = history(&mut client, session.active_branch).await;
    let run = settings::turn(&mut client, &session, LATEST).await;
    let blocked = finished_run(&mut client, run.id).await;
    assert_eq!(blocked.state, RunState::Blocked, "{:?}", blocked.reason);
    let reason = blocked.reason.as_deref().unwrap();
    assert!(reason.to_lowercase().contains("memory"), "{reason}");
    let nodes = history(&mut client, session.active_branch).await;
    assert!(nodes.starts_with(&original));
    assert_eq!(
        nodes
            .iter()
            .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
            .count(),
        usize::from(!summary_fails)
    );
    let count = if summary_fails { 3 } else { 4 };
    backend_failures::quiet(&provider, count).await;
    let requests = provider.request_bodies();
    assert!(requests[1]["messages"].to_string().contains(OLD));
    let summary = requests[2]["messages"].to_string();
    assert!(summary.contains(OLD));
    // The unanswered question survives verbatim outside the summary.
    assert!(!summary.contains(LATEST));
    assert_eq!(
        reason.contains("summary request"),
        summary_fails,
        "{reason}"
    );
    if !summary_fails {
        let retry = requests[3]["messages"].to_string();
        assert!(retry.contains(SUMMARY) && !retry.contains(OLD));
        assert_eq!(retry.matches(LATEST).count(), 1);
        let before = chat_models::state(&mut client, session.id).await;
        let smaller = before.context_choices[0];
        assert!(smaller < before.display.context_tokens);
        chat_models::change(
            &mut client,
            &before,
            ChatModelChange::Context(Some(smaller)),
        )
        .await;
        backend_failures::resume(&mut client, &blocked).await;
        let recovered = provider.wait_for_request(5).await;
        assert_eq!(recovered["max_tokens"], smaller / 8);
        assert_ne!(recovered["max_tokens"], requests[3]["max_tokens"]);
        assert!(recovered["messages"].to_string().contains(SUMMARY));
        assert_eq!(recovered["messages"].to_string().matches(LATEST).count(), 1);
        assert!(
            history(&mut client, session.active_branch)
                .await
                .starts_with(&nodes)
        );
    }
    daemon.stop().await;
    assert_eq!(
        provider.finish().await.len(),
        count + usize::from(!summary_fails)
    );
    consistent(&fixture.paths.database());
}
