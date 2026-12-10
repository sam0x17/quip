use super::*;
use crate::{ephemeral::EphemeralChats, journal::JournalHandle};
use quip_store::{BlobStore, StoreError};
use quip_types::*;
use std::{sync::Arc, thread::JoinHandle, time::Duration};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

/// A journal served by `run_jobs` over an in-memory store, as the daemon
/// serves its own.
fn worker() -> (JournalHandle, Arc<CommitBus>, JoinHandle<()>) {
    worker_over(Store::in_memory().unwrap())
}

fn worker_over(mut store: Store) -> (JournalHandle, Arc<CommitBus>, JoinHandle<()>) {
    let (sender, mut jobs) = mpsc::channel::<Job>(8);
    let commits = Arc::new(CommitBus::default());
    let worker_commits = commits.clone();
    let (ready, started) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        worker_commits.publish(&store);
        ready.send(()).unwrap();
        run_jobs(&mut store, &mut jobs, &worker_commits);
    });
    started.recv().unwrap();
    (
        JournalHandle(sender, None, commits.clone()),
        commits,
        thread,
    )
}

fn create_session(id: SessionId) -> CommandRequest {
    CommandRequest::new(Command::CreateSession {
        id,
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: "/synthetic/project".into(),
        name: "watched".into(),
        environment: None,
    })
}

async fn execute(journal: &JournalHandle, request: CommandRequest) -> CommandOutcome {
    journal
        .call(move |store| store.execute(&request, 1000))
        .await
        .unwrap()
}

async fn create(journal: &JournalHandle) -> SessionId {
    let id = SessionId::new();
    execute(journal, create_session(id)).await;
    id
}

async fn rename(journal: &JournalHandle, id: SessionId, name: &str) -> CommandOutcome {
    let revision = journal
        .call(move |store| store.get_session(id))
        .await
        .unwrap()
        .metadata_revision;
    execute(
        journal,
        CommandRequest::new(Command::RenameSession {
            session_id: id,
            expected_revision: revision,
            name: name.into(),
        }),
    )
    .await
}

/// The worker publishes a job's commits before it starts the next job, so
/// once this job has run, every earlier job's commits are published. A job
/// replies before its commits are published, so a watcher made right after
/// a call returns may still be woken by that call; settle first to rule it
/// out.
async fn settle(journal: &JournalHandle) {
    journal.call(|_| Ok(())).await.unwrap();
}

fn state(bus: &CommitBus) -> (Option<EventSequence>, usize) {
    let commits = bus.lock();
    (commits.seen, commits.watches.len())
}

fn no_heads(_: EventSequence) -> quip_store::Result<Heads> {
    panic!("no commit needed telling apart")
}

#[tokio::test]
async fn a_commit_wakes_only_the_chat_it_touched() {
    let (journal, _, _worker) = worker();
    let first = create(&journal).await;
    let second = create(&journal).await;
    settle(&journal).await;
    let mut first_commits = journal.watch_commits(first);
    let mut second_commits = journal.watch_commits(second);
    let renamed = rename(&journal, first, "renamed").await;
    timeout(WAIT, first_commits.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*first_commits.borrow_and_update(), renamed.last_event);
    settle(&journal).await;
    assert!(!second_commits.has_changed().unwrap());

    let renamed = rename(&journal, second, "also renamed").await;
    timeout(WAIT, second_commits.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*second_commits.borrow_and_update(), renamed.last_event);
    settle(&journal).await;
    assert!(!first_commits.has_changed().unwrap());

    // A refused command commits nothing and wakes nobody.
    let stale = CommandRequest::new(Command::RenameSession {
        session_id: first,
        expected_revision: 0,
        name: "stale".into(),
    });
    assert!(matches!(
        journal.call(move |store| store.execute(&stale, 1000)).await,
        Err(StoreError::Conflict(_))
    ));
    settle(&journal).await;
    assert!(!first_commits.has_changed().unwrap());
}

#[tokio::test]
async fn a_chat_created_after_its_watcher_arrives_wakes_it() {
    let (journal, _, _worker) = worker();
    create(&journal).await;
    let id = SessionId::new();
    let mut commits = journal.watch_commits(id);
    let created = execute(&journal, create_session(id)).await;
    timeout(WAIT, commits.changed()).await.unwrap().unwrap();
    assert_eq!(*commits.borrow_and_update(), created.last_event);
}

#[tokio::test]
async fn a_rolled_back_job_wakes_nobody_and_the_commit_reusing_its_sequence_does() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let (journal, bus, _worker) = worker_over(store);
    let committed = create(&journal).await;
    // The journal ends with the rolled-back chat's own event, so reporting
    // the event at the cursor would wake it too.
    let rolled_back = create(&journal).await;
    settle(&journal).await;
    let cursor = journal
        .call(|store| store.last_event_sequence())
        .await
        .unwrap();
    let rolled_back_commits = journal.watch_commits(rolled_back);
    let mut committed_commits = journal.watch_commits(committed);

    // One job inserts an event for one chat, then its transaction fails and
    // rolls back.
    let revision = journal
        .call(move |store| store.get_session(rolled_back))
        .await
        .unwrap()
        .metadata_revision;
    let request = CommandRequest::new(Command::RenameSession {
        session_id: rolled_back,
        expected_revision: revision,
        name: "never saved".into(),
    });
    let (inserted, failed) = journal
        .call(move |store| {
            let mut inserted = None;
            let failed = store.execute_goal_operation(
                &BlobStore::in_memory(),
                CommandId::new(),
                &"rolled back",
                1000,
                |operation| {
                    inserted = Some(operation.execute_command(&request)?.outcome.first_event);
                    Err(StoreError::Conflict(
                        "injected failure after the insert".into(),
                    ))
                },
            );
            Ok((inserted, failed.err()))
        })
        .await
        .unwrap();
    assert_eq!(inserted, Some(cursor + 1));
    assert!(matches!(failed, Some(StoreError::Conflict(_))));
    settle(&journal).await;
    assert!(!rolled_back_commits.has_changed().unwrap());
    assert!(!committed_commits.has_changed().unwrap());
    assert_eq!(state(&bus), (Some(cursor), 2));

    // The next job commits the same number for the other chat.
    let renamed = rename(&journal, committed, "saved").await;
    assert_eq!(renamed.first_event, cursor + 1);
    timeout(WAIT, committed_commits.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*committed_commits.borrow_and_update(), renamed.last_event);
    settle(&journal).await;
    assert!(!rolled_back_commits.has_changed().unwrap());
    assert_eq!(state(&bus), (Some(renamed.last_event), 2));
}

#[test]
fn a_failed_read_wakes_every_watcher_and_keeps_its_place() {
    let bus = CommitBus::default();
    bus.publish_with(|| Ok(4), no_heads);
    let first = SessionId::new();
    let second = SessionId::new();
    let mut first_commits = bus.watch(first);
    let mut second_commits = bus.watch(second);
    bus.publish_with(
        || Ok(6),
        |_| Err(StoreError::Corrupt("injected read failure".into())),
    );
    assert!(first_commits.has_changed().unwrap());
    assert!(second_commits.has_changed().unwrap());
    assert_eq!(*first_commits.borrow_and_update(), 0);
    second_commits.borrow_and_update();
    assert_eq!(state(&bus), (Some(4), 2));
    bus.publish_with(
        || Ok(7),
        |after| {
            assert_eq!(after, 4, "the next job compares from the last good read");
            Ok(vec![(first, 5), (second, 7)])
        },
    );
    assert_eq!(*first_commits.borrow_and_update(), 5);
    assert_eq!(*second_commits.borrow_and_update(), 7);
    bus.publish_with(
        || Err(StoreError::Corrupt("injected read failure".into())),
        no_heads,
    );
    assert!(first_commits.has_changed().unwrap());
    assert_eq!(state(&bus), (Some(7), 2));
}

#[test]
fn watchers_from_before_the_first_read_all_wake_once() {
    let bus = CommitBus::default();
    let id = SessionId::new();
    let mut commits = bus.watch(id);
    bus.publish_with(|| Ok(3), no_heads);
    assert!(commits.has_changed().unwrap());
    assert_eq!(*commits.borrow_and_update(), 0);
    assert_eq!(state(&bus), (Some(3), 1));
    bus.publish_with(|| Ok(3), no_heads);
    assert!(!commits.has_changed().unwrap());
}

#[test]
fn unwatched_chats_are_pruned_without_losing_the_journals_end() {
    let bus = CommitBus::default();
    bus.publish_with(|| Ok(3), no_heads);
    let id = SessionId::new();
    let mut commits = bus.watch(id);
    bus.publish_with(|| Ok(4), |_| Ok(vec![(id, 4)]));
    assert_eq!(*commits.borrow_and_update(), 4);
    drop(commits);
    // With nobody watching, the worker tells no chats apart but keeps
    // reading where the journal ends.
    bus.publish_with(|| Ok(5), no_heads);
    assert_eq!(state(&bus), (Some(5), 0));

    // The pruned watch took the chat's last published sequence with it, so a
    // new watch starts at 0 again: the value is a wake signal, not a head.
    let mut commits = bus.watch(id);
    assert_eq!(*commits.borrow(), 0);
    bus.publish_with(
        || Ok(9),
        |after| {
            assert_eq!(after, 5);
            Ok(vec![(id, 7), (SessionId::new(), 9)])
        },
    );
    assert_eq!(*commits.borrow_and_update(), 7);
    assert_eq!(state(&bus), (Some(9), 1));
}

#[tokio::test]
async fn a_stopped_worker_ends_every_wait() {
    let (journal, bus, worker) = worker();
    let id = create(&journal).await;
    settle(&journal).await;
    let mut commits = journal.watch_commits(id);
    drop(journal);
    worker.join().unwrap();
    assert!(timeout(WAIT, commits.changed()).await.unwrap().is_err());
    assert!(bus.watch(id).changed().await.is_err());
    assert_eq!(state(&bus), (None, 0));
}

#[tokio::test]
async fn a_job_that_panics_ends_every_wait_while_handles_remain() {
    let (journal, bus, worker) = worker();
    let id = create(&journal).await;
    settle(&journal).await;
    let mut commits = journal.watch_commits(id);
    assert!(
        journal
            .call(|_| -> quip_store::Result<()> { panic!("injected job panic") })
            .await
            .is_err()
    );
    assert!(worker.join().is_err());
    assert!(timeout(WAIT, commits.changed()).await.unwrap().is_err());
    assert!(journal.watch_commits(id).changed().await.is_err());
    assert_eq!(state(&bus), (None, 0));
}

#[tokio::test]
async fn an_ephemeral_chat_publishes_its_own_commits_on_its_own_bus() {
    let (durable, durable_bus, _worker) = worker();
    for _ in 0..3 {
        create(&durable).await;
    }
    let id = SessionId::new();
    let (chat, opened) = EphemeralChats::default()
        .open(
            create_session(id),
            InlineEnvironment(String::new()),
            &durable,
        )
        .await
        .unwrap();
    let ServerResult::Command(created) = opened else {
        panic!("unexpected {opened:?}");
    };
    // The chat's bus knows where its journal ends before anyone can watch it.
    assert_eq!(state(&chat.journal.2), (Some(created.last_event), 0));
    let mut commits = chat.journal.watch_commits(id);
    let durable_commits = durable.watch_commits(id);
    let renamed = rename(&chat.journal, id, "ephemeral").await;
    timeout(WAIT, commits.changed()).await.unwrap().unwrap();
    assert_eq!(*commits.borrow_and_update(), renamed.last_event);
    // The chat's journal numbers its own events; the durable journal is ahead.
    let durable_head = durable
        .call(|store| store.last_event_sequence())
        .await
        .unwrap();
    assert!(renamed.last_event < durable_head);
    rename(&durable, create(&durable).await, "durable").await;
    settle(&durable).await;
    assert!(!durable_commits.has_changed().unwrap());
    assert_eq!(state(&durable_bus).1, 1);

    // The last holder releases the chat, which stops its journal.
    drop(chat);
    assert!(timeout(WAIT, commits.changed()).await.unwrap().is_err());
}
