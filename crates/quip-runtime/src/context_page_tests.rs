use super::*;
use crate::journal::Job;
use quip_store::Store;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::mpsc;

fn appending(store: &Store, session_id: SessionId, text: &str) -> CommandRequest {
    let session = store.get_session(session_id).unwrap();
    let branch = store.get_branch(session.active_branch).unwrap();
    CommandRequest::new(Command::AppendNode {
        session_id,
        branch_id: branch.id,
        expected_revision: branch.context_revision,
        id: NodeId::new(),
        payload: NodePayload::Message(Message::text(Role::User, text)),
        lease: None,
        consume_mail: None,
    })
}

/// A chat with one message, whose journal worker lets another client's
/// message land before each job that `lands_before` picks, by job number
/// from 1. Returns the journal, the chat and the count of jobs run.
fn chat_journal(
    lands_before: impl Fn(usize) -> bool + Send + 'static,
) -> (JournalHandle, SessionId, Arc<AtomicUsize>) {
    let mut store = Store::in_memory().unwrap();
    let session_id = SessionId::new();
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session_id,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: "/synthetic/project".into(),
                name: "projected".into(),
                environment: None,
                tools: None,
            }),
            1000,
        )
        .unwrap();
    store
        .execute(&appending(&store, session_id, "first"), 1000)
        .unwrap();
    let (sender, mut receiver) = mpsc::channel::<Job>(8);
    let jobs = Arc::new(AtomicUsize::new(0));
    let counted = jobs.clone();
    std::thread::spawn(move || {
        while let Some(job) = receiver.blocking_recv() {
            let number = counted.fetch_add(1, Ordering::SeqCst) + 1;
            if lands_before(number) {
                let request = appending(&store, session_id, &format!("landed {number}"));
                store.execute(&request, 1000).unwrap();
            }
            job(&mut store);
        }
    });
    (JournalHandle::new(sender), session_id, jobs)
}

fn texts(page: &ContextPage) -> Vec<&str> {
    page.messages
        .iter()
        .map(|message| match message.message.content.as_slice() {
            [ContentBlock::Text { text, .. }] => text.as_str(),
            other => panic!("expected one text block, got {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn a_commit_between_a_projections_reads_projects_again() {
    // First select the chat, then project a stable branch in one job.
    // A new message lands just before we collect node timestamps.
    let (journal, session_id, jobs) = chat_journal(|number| number == 3);
    let page = read_context(&journal, session_id, 0, 10).await.unwrap();
    assert_eq!(texts(&page), ["first", "landed 3"]);
    assert_eq!(page.total, 2);
    assert_eq!(page.context_revision, 2);
    assert_eq!(jobs.load(Ordering::SeqCst), 6);
}

#[tokio::test]
async fn a_commit_before_the_snapshot_needs_no_retry() {
    let (journal, session_id, jobs) = chat_journal(|number| number == 2);
    let page = read_context(&journal, session_id, 0, 10).await.unwrap();
    assert_eq!(texts(&page), ["first", "landed 2"]);
    assert_eq!(jobs.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_branch_that_keeps_moving_fails_the_read_as_a_conflict() {
    let (journal, session_id, jobs) = chat_journal(|number| number > 1);
    let error = read_context(&journal, session_id, 0, 10).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(
        error.message.contains("branch changed"),
        "{}",
        error.message
    );
    assert_eq!(jobs.load(Ordering::SeqCst), ATTEMPTS * 3);
    // A count has no node timestamps, but still checks its revision.
    let (journal, session_id, jobs) = chat_journal(|number| number % 3 == 0);
    let error = read_context(&journal, session_id, 0, 0).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(jobs.load(Ordering::SeqCst), ATTEMPTS * 3);
}

#[tokio::test]
async fn a_context_past_the_executors_bounds_fails_the_read_as_a_conflict() {
    // A message lands before the first job, so the chat holds two.
    let (journal, session_id, _) = chat_journal(|number| number == 1);
    let messages = RequestOptions {
        max_messages: 1,
        ..RequestOptions::default()
    };
    let text = RequestOptions {
        max_text_bytes: 8,
        ..RequestOptions::default()
    };
    for (options, reason) in [(messages, "1-message limit"), (text, "8-byte text limit")] {
        let error = read_context_within(&journal, session_id, 0, 10, &options)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict, "{}", error.message);
        assert!(error.message.contains(reason), "{}", error.message);
        assert!(
            error.message.contains("earlier branch point") && error.message.contains("new chat"),
            "{}",
            error.message
        );
        assert!(!error.message.contains("executor invariant"));
    }
    // Within the executor's own bounds, the same read succeeds.
    let page = read_context(&journal, session_id, 0, 10).await.unwrap();
    assert_eq!(texts(&page), ["first", "landed 1"]);
}
