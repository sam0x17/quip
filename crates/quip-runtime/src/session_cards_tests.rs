//! A request for many cards reads one chat per journal job, so another
//! client's read waits for at most one card, and stops after its time bound.

use super::*;
use crate::journal::Job;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

/// A journal with `count` chats, each with one prompt, oldest first.
fn chats(directory: &std::path::Path, count: usize) -> (Store, Vec<SessionId>) {
    let mut store = Store::open(directory.join("journal.sqlite3")).unwrap();
    let ids = (0..count)
        .map(|index| {
            let (id, branch_id) = (SessionId::new(), BranchId::new());
            store
                .execute(
                    &CommandRequest::new(Command::CreateSession {
                        id,
                        branch_id,
                        parent_id: None,
                        cwd: "/".into(),
                        name: String::new(),
                        environment: None,
                        tools: None,
                    }),
                    1,
                )
                .unwrap();
            let revision = store.get_branch(branch_id).unwrap().context_revision;
            store
                .execute(
                    &CommandRequest::new(Command::AppendNode {
                        session_id: id,
                        branch_id,
                        expected_revision: revision,
                        id: NodeId::new(),
                        payload: NodePayload::Message(Message::text(
                            Role::User,
                            format!("Prompt {index}"),
                        )),
                        lease: None,
                        consume_mail: None,
                    }),
                    2,
                )
                .unwrap();
            id
        })
        .collect();
    (store, ids)
}

/// A private directory, as the daemon's state directory is.
fn directory() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    directory
}

fn blobs(directory: &std::path::Path) -> Arc<BlobStore> {
    Arc::new(BlobStore::open(directory.join("blobs")).unwrap())
}

fn read_ids(result: &ServerResult) -> (Vec<SessionId>, Vec<SessionId>) {
    let ServerResult::SessionCards { cards, more } = result else {
        panic!("expected cards, got {result:?}");
    };
    (
        cards.iter().map(|entry| entry.session_id).collect(),
        more.clone(),
    )
}

/// The worker takes the request's first card, and another client asks for
/// a chat meanwhile. That read runs next, before the request's second card,
/// where a request read as one job would have held the worker for all
/// three cards.
#[tokio::test]
async fn another_clients_read_runs_between_two_cards() {
    let directory = directory();
    let (mut store, ids) = chats(directory.path(), 3);
    let blobs = blobs(directory.path());
    let (sender, mut jobs) = mpsc::channel::<Job>(8);
    let journal = JournalHandle::new(sender);
    let other = journal.clone();
    let asked = ids.clone();
    let request = tokio::spawn(async move {
        read(
            &journal,
            &blobs,
            MailView::STOPPED,
            false,
            asked,
            Duration::MAX,
        )
        .await
    });

    let first = jobs.recv().await.unwrap();
    let answered = Arc::new(AtomicBool::new(false));
    let flag = answered.clone();
    let wanted = ids[2];
    let client = tokio::spawn(async move {
        other
            .call(move |store| {
                flag.store(true, Ordering::SeqCst);
                store.get_session(wanted)
            })
            .await
    });
    while jobs.is_empty() {
        tokio::task::yield_now().await;
    }
    first(&mut store);
    let next = jobs.recv().await.unwrap();
    next(&mut store);
    assert!(
        answered.load(Ordering::SeqCst),
        "the other client's read ran second"
    );
    assert_eq!(client.await.unwrap().unwrap().id, wanted);

    // The rest of the request, until it drops the last handle.
    let worker = std::thread::spawn(move || {
        let mut count = 0;
        while let Some(job) = jobs.blocking_recv() {
            job(&mut store);
            count += 1;
        }
        count
    });
    let result = request.await.unwrap().unwrap();
    assert_eq!(1 + worker.join().unwrap(), 3, "one job per card");
    assert_eq!(read_ids(&result), (ids, Vec::new()));
}

/// Once the time bound has passed, the chats not yet read are named for
/// the next request, but the first card is always read, even after chats
/// the journal does not hold.
#[tokio::test]
async fn cards_past_the_time_bound_are_named_for_the_next_request() {
    let directory = directory();
    let (mut store, ids) = chats(directory.path(), 3);
    let blobs = blobs(directory.path());
    let (sender, mut jobs) = mpsc::channel::<Job>(8);
    let journal = JournalHandle::new(sender);
    let worker = std::thread::spawn(move || {
        while let Some(job) = jobs.blocking_recv() {
            job(&mut store);
        }
    });

    let unknown = SessionId::new();
    let asked = [vec![unknown], ids.clone()].concat();
    let reply = read(
        &journal,
        &blobs,
        MailView::STOPPED,
        false,
        asked,
        Duration::ZERO,
    )
    .await
    .unwrap();
    assert_eq!(read_ids(&reply), (vec![ids[0]], ids[1..].to_vec()));
    let ServerResult::SessionCards { cards, .. } = &reply else {
        unreachable!("checked above");
    };
    assert_eq!(cards[0].card.first_prompt.as_deref(), Some("Prompt 0"));
    assert_eq!(cards[0].card.message_count, 1);

    let reply = read(
        &journal,
        &blobs,
        MailView::STOPPED,
        false,
        ids.clone(),
        Duration::MAX,
    )
    .await
    .unwrap();
    assert_eq!(read_ids(&reply), (ids, Vec::new()));
    drop(journal);
    worker.join().unwrap();
}
