use super::*;
use crate::journal::{CommitBus, Job};
use quip_store::{BlobStore, Store, StoreError};
use std::{
    cell::RefCell,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};

type Landing = Pin<Box<dyn Future<Output = ()> + Send>>;

tokio::task_local! {
    /// What lands once between a wait's journal read and its answer, for a
    /// wait running on this task.
    static AFTER_READ: RefCell<Option<Landing>>;
}

/// Runs what the test set with [`AFTER_READ`], the first time it is called.
pub(super) async fn after_read() {
    if let Some(landing) = AFTER_READ
        .try_with(|landing| landing.borrow_mut().take())
        .ok()
        .flatten()
    {
        landing.await;
    }
}

const WAIT: Duration = Duration::from_secs(5);
/// A wake must come well before a long wait's deadline.
const WAKE: Duration = Duration::from_secs(2);

/// A journal served as the daemon serves its own, counting the jobs it runs
/// so a test can tell whether a wait read the journal.
struct Fixture {
    journal: JournalHandle,
    jobs: Arc<AtomicUsize>,
    previews: LivePreviews,
    /// Set by a job whose commits the worker must not publish.
    unpublished: Arc<AtomicBool>,
}

impl Fixture {
    fn new() -> Self {
        Self::over(Store::in_memory().unwrap())
    }

    fn over(mut store: Store) -> Self {
        let (sender, mut receiver) = mpsc::channel::<Job>(8);
        let journal = JournalHandle::new(sender);
        let commits = journal.2.clone();
        let jobs = Arc::new(AtomicUsize::new(0));
        let counted = jobs.clone();
        let unpublished = Arc::new(AtomicBool::new(false));
        let skip = unpublished.clone();
        let (ready, started) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // As `run_jobs` does, close the bus however the loop ends.
            struct Close(Arc<CommitBus>);
            impl Drop for Close {
                fn drop(&mut self) {
                    self.0.close();
                }
            }
            let commits = Close(commits);
            commits.0.publish(&store);
            ready.send(()).unwrap();
            while let Some(job) = receiver.blocking_recv() {
                counted.fetch_add(1, Ordering::SeqCst);
                job(&mut store);
                if !skip.swap(false, Ordering::SeqCst) {
                    commits.0.publish(&store);
                }
            }
        });
        started.recv().unwrap();
        Self {
            journal,
            jobs,
            previews: LivePreviews::default(),
            unpublished,
        }
    }

    async fn execute(&self, request: CommandRequest) -> CommandOutcome {
        self.journal
            .call(move |store| store.execute(&request, 1000))
            .await
            .unwrap()
    }

    /// Commits `request` without publishing it, as when the executor stores
    /// a snapshot before the worker has published the commit ahead of it.
    /// The next job publishes it.
    async fn execute_unpublished(&self, request: CommandRequest) -> CommandOutcome {
        let unpublished = self.unpublished.clone();
        self.journal
            .call(move |store| {
                unpublished.store(true, Ordering::SeqCst);
                store.execute(&request, 1000)
            })
            .await
            .unwrap()
    }

    async fn create(&self) -> SessionId {
        let id = SessionId::new();
        self.execute(CommandRequest::new(Command::CreateSession {
            id,
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/synthetic/project".into(),
            name: "waited on".into(),
            environment: None,
            tools: None,
        }))
        .await;
        id
    }

    async fn rename(&self, id: SessionId, name: &str) -> CommandOutcome {
        self.execute(self.renaming(id, name).await).await
    }

    async fn renaming(&self, id: SessionId, name: &str) -> CommandRequest {
        let revision = self
            .journal
            .call(move |store| store.get_session(id))
            .await
            .unwrap()
            .metadata_revision;
        CommandRequest::new(Command::RenameSession {
            session_id: id,
            expected_revision: revision,
            name: name.into(),
        })
    }

    /// The chat's newest event.
    async fn head(&self, id: SessionId) -> EventSequence {
        self.journal
            .call(move |store| store.session_head(id))
            .await
            .unwrap()
    }

    /// Once this job has run, every earlier job's commits are published.
    async fn settle(&self) {
        self.journal.call(|_| Ok(())).await.unwrap();
    }

    fn jobs(&self) -> usize {
        self.jobs.load(Ordering::SeqCst)
    }

    fn spawn(
        self: &Arc<Self>,
        request: WaitEvents,
    ) -> JoinHandle<Result<EventWait, ProtocolError>> {
        let fixture = self.clone();
        tokio::spawn(async move {
            written(wait_events(&fixture.journal, Some(&fixture.previews), request).await)
        })
    }

    async fn wait(&self, request: WaitEvents) -> Result<EventWait, ProtocolError> {
        written(
            timeout(
                WAIT,
                wait_events(&self.journal, Some(&self.previews), request),
            )
            .await
            .unwrap(),
        )
    }
}

/// The answer, delivering its notices as the daemon does once it is written.
fn written(
    answer: Result<(EventWait, Option<Delivery>), ProtocolError>,
) -> Result<EventWait, ProtocolError> {
    answer.map(|(wait, delivery)| {
        if let Some(delivery) = delivery {
            delivery.deliver();
        }
        wait
    })
}

fn after(session_id: SessionId, after: EventSequence) -> WaitEvents {
    WaitEvents {
        session_id,
        after,
        limit: 100,
        preview: None,
        wait_ms: MAX_EVENT_WAIT_MS,
    }
}

fn sequences(wait: &EventWait) -> Vec<EventSequence> {
    wait.events.iter().map(|event| event.sequence).collect()
}

/// Waits until a spawned wait has subscribed and read, which shows as its
/// read job, then until no more jobs run.
async fn parked(fixture: &Fixture, jobs: usize) {
    timeout(WAIT, async {
        while fixture.jobs() < jobs {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

fn preview(lease: RunLease, stream_id: &str, revision: u64) -> TurnPreview {
    TurnPreview {
        steerable: true,
        settled_tools: None,
        cache_apart: None,
        lease,
        stream_id: stream_id.into(),
        revision,
        phase: TurnPhase::Generating,
        text: format!("{stream_id} {revision}"),
        thinking: String::new(),
        tools: Vec::new(),
        usage: TokenUsage::default(),
        truncated: false,
        notices: Vec::new(),
        text_offset: 0,
        thinking_offset: 0,
        settings_keys: None,
        summarized_bytes: None,
        prefill: None,
        wait: None,
    }
}

fn cursor(preview: &TurnPreview) -> PreviewCursor {
    PreviewCursor {
        stream_id: preview.stream_id.clone(),
        revision: preview.revision,
    }
}

#[test]
fn a_wait_lasts_at_most_25_seconds() {
    assert_eq!(wait_limit(0), Duration::ZERO);
    assert_eq!(wait_limit(15_000), Duration::from_secs(15));
    assert_eq!(wait_limit(MAX_EVENT_WAIT_MS), Duration::from_secs(25));
    assert_eq!(wait_limit(MAX_EVENT_WAIT_MS + 1), Duration::from_secs(25));
    assert_eq!(wait_limit(u32::MAX), Duration::from_secs(25));
}

#[tokio::test]
async fn pending_events_answer_at_once_and_an_idle_wait_times_out_empty() {
    let fixture = Fixture::new();
    let id = fixture.create().await;
    let renamed = fixture.rename(id, "renamed").await;
    let pending = fixture.wait(after(id, 0)).await.unwrap();
    assert_eq!(
        sequences(&pending),
        (1..=renamed.last_event).collect::<Vec<_>>()
    );
    assert_eq!(
        (pending.head, pending.session_head),
        (renamed.last_event, renamed.last_event)
    );
    assert!(!pending.timed_out && pending.preview.is_none());

    let idle = fixture
        .wait(WaitEvents {
            wait_ms: 50,
            ..after(id, renamed.last_event)
        })
        .await
        .unwrap();
    assert!(idle.events.is_empty() && idle.timed_out);
    assert_eq!(idle.session_head, renamed.last_event);
    let zero = fixture
        .wait(WaitEvents {
            wait_ms: 0,
            ..after(id, renamed.last_event)
        })
        .await
        .unwrap();
    assert!(zero.events.is_empty() && zero.timed_out);
}

#[tokio::test]
async fn heads_only_answers_at_once_and_unknown_chats_are_not_found() {
    let fixture = Fixture::new();
    let id = fixture.create().await;
    let other = fixture.create().await;
    let renamed = fixture.rename(other, "newer").await;
    let heads = fixture
        .wait(WaitEvents {
            limit: 0,
            ..after(id, 0)
        })
        .await
        .unwrap();
    assert!(heads.events.is_empty() && !heads.timed_out);
    assert_eq!(
        (heads.head, heads.session_head),
        (renamed.last_event, fixture.head(id).await)
    );
    let error = fixture.wait(after(SessionId::new(), 0)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    let error = fixture
        .wait(WaitEvents {
            limit: MAX_QUERY_ITEMS + 1,
            ..after(id, 0)
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn a_commit_to_the_chat_wakes_the_wait_and_other_chats_do_not() {
    let fixture = Arc::new(Fixture::new());
    let id = fixture.create().await;
    let other = fixture.create().await;
    fixture.settle().await;
    let head = fixture
        .wait(WaitEvents {
            limit: 0,
            ..after(id, 0)
        })
        .await
        .unwrap()
        .head;
    let jobs = fixture.jobs();
    let waiting = fixture.spawn(after(id, head));
    parked(&fixture, jobs + 1).await;

    // Another chat's commit wakes nobody here, so nothing is read again.
    fixture.rename(other, "elsewhere").await;
    fixture.settle().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());
    assert_eq!(fixture.jobs(), jobs + 1 + 3);

    let renamed = fixture.rename(id, "here").await;
    let woken = timeout(WAKE, waiting).await.unwrap().unwrap().unwrap();
    assert_eq!(sequences(&woken), vec![renamed.last_event]);
    assert_eq!(
        (woken.head, woken.session_head),
        (renamed.last_event, renamed.last_event)
    );
    assert!(!woken.timed_out);
}

#[tokio::test]
async fn a_rolled_back_job_wakes_nobody_and_the_commit_reusing_its_number_does() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = Arc::new(Fixture::over(
        Store::open(directory.path().join("journal.sqlite3")).unwrap(),
    ));
    let id = fixture.create().await;
    let head = fixture.head(id).await;
    let jobs = fixture.jobs();
    let waiting = fixture.spawn(after(id, head));
    parked(&fixture, jobs + 1).await;

    // One job inserts an event for the chat, then its transaction rolls back.
    let request = fixture.renaming(id, "never saved").await;
    let (inserted, failed) = fixture
        .journal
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
    assert_eq!(inserted, Some(head + 1));
    assert!(matches!(failed, Some(StoreError::Conflict(_))));
    fixture.settle().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());
    assert_eq!(fixture.jobs(), jobs + 1 + 3, "the wait read nothing again");

    let renamed = fixture.rename(id, "saved").await;
    assert_eq!(renamed.first_event, head + 1);
    let woken = timeout(WAKE, waiting).await.unwrap().unwrap().unwrap();
    assert_eq!(sequences(&woken), vec![head + 1]);
}

#[tokio::test]
async fn a_snapshot_of_the_followed_stream_answers_without_reading_the_journal() {
    let fixture = Arc::new(Fixture::new());
    let id = fixture.create().await;
    fixture.settle().await;
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let observer = fixture.previews.begin(lease);
    let first = preview(lease, "one", 1);
    observer.observe(&first);
    let head = fixture.head(id).await;
    let watching = |cursor: Option<PreviewCursor>| WaitEvents {
        preview: Some(PreviewWatch {
            run_id: lease.run_id,
            after: cursor,
        }),
        ..after(id, head)
    };

    // A snapshot the client lacks answers at once, read with the journal.
    let jobs = fixture.jobs();
    let answered = fixture.wait(watching(None)).await.unwrap();
    assert_eq!(answered.preview, Some(first.clone()));
    assert!(answered.events.is_empty() && !answered.timed_out);
    assert_eq!(fixture.jobs(), jobs + 1);

    // Growth of the generating stream the client follows wakes the wait,
    // which answers from its first read.
    let jobs = fixture.jobs();
    let waiting = fixture.spawn(watching(Some(cursor(&first))));
    parked(&fixture, jobs + 1).await;
    let grown = preview(lease, "one", 2);
    observer.observe(&grown);
    let woken = timeout(WAKE, waiting).await.unwrap().unwrap().unwrap();
    assert_eq!(woken.preview, Some(grown.clone()));
    assert_eq!((woken.head, woken.session_head), (head, head));
    assert_eq!(
        fixture.jobs(),
        jobs + 1,
        "a preview-only wake reads nothing"
    );

    // A new stream is read with the journal, after the snapshot is taken.
    let jobs = fixture.jobs();
    let waiting = fixture.spawn(watching(Some(cursor(&grown))));
    parked(&fixture, jobs + 1).await;
    let next = preview(lease, "two", 3);
    observer.observe(&next);
    let woken = timeout(WAKE, waiting).await.unwrap().unwrap().unwrap();
    assert_eq!(woken.preview, Some(next));
    assert_eq!(fixture.jobs(), jobs + 2);
}

#[tokio::test]
async fn a_later_phase_of_the_followed_stream_is_answered_with_the_commits_before_it() {
    let fixture = Arc::new(Fixture::new());
    let id = fixture.create().await;
    fixture.settle().await;
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let observer = fixture.previews.begin(lease);
    let mut followed = preview(lease, "one", 1);
    observer.observe(&followed);
    let mut head = fixture.head(id).await;
    // The executor publishes each of these phases in the stream it was
    // generating, after it commits: the stream's message and the tool's
    // start, the tool's result, a hold for an unreadable settings file,
    // compaction, the run's end.
    for phase in [
        TurnPhase::ExecutingTool,
        TurnPhase::WaitingForModel,
        TurnPhase::WaitingForSettings,
        TurnPhase::CountingTokens,
        TurnPhase::Compacting,
        TurnPhase::Paused,
        TurnPhase::Blocked,
        TurnPhase::Completed,
    ] {
        let jobs = fixture.jobs();
        let waiting = fixture.spawn(WaitEvents {
            preview: Some(PreviewWatch {
                run_id: lease.run_id,
                after: Some(cursor(&followed)),
            }),
            ..after(id, head)
        });
        parked(&fixture, jobs + 1).await;
        // The worker has not published the commit yet, so only the snapshot
        // stored after it wakes the wait.
        let request = fixture.renaming(id, &format!("before {phase:?}")).await;
        let committed = fixture.execute_unpublished(request).await;
        let snapshot = TurnPreview {
            revision: followed.revision + 1,
            phase,
            ..followed.clone()
        };
        observer.observe(&snapshot);
        let woken = timeout(WAKE, waiting).await.unwrap().unwrap().unwrap();
        assert_eq!(sequences(&woken), vec![committed.last_event], "{phase:?}");
        assert_eq!(woken.session_head, committed.last_event, "{phase:?}");
        assert_eq!(woken.preview, Some(snapshot.clone()), "{phase:?}");
        (followed, head) = (snapshot, committed.last_event);
    }
}

#[tokio::test]
async fn a_wait_answers_with_the_snapshot_it_took_before_reading() {
    let fixture = Arc::new(Fixture::new());
    let id = fixture.create().await;
    let head = fixture.head(id).await;
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let observer = fixture.previews.begin(lease);
    let watching = |after_event| WaitEvents {
        preview: Some(PreviewWatch {
            run_id: lease.run_id,
            after: None,
        }),
        ..after(id, after_event)
    };
    // Between the wait's read and its answer, the executor commits one
    // stream's message and begins the next stream.
    let next = preview(lease, "next", 1);
    let landing: Landing = Box::pin({
        let (fixture, observer, next) = (fixture.clone(), observer.clone(), next.clone());
        async move {
            fixture.rename(id, "the message before it").await;
            observer.observe(&next);
        }
    });
    let answered = AFTER_READ
        .scope(RefCell::new(Some(landing)), fixture.wait(watching(0)))
        .await
        .unwrap();
    assert_eq!(sequences(&answered), (1..=head).collect::<Vec<_>>());
    assert_eq!(answered.session_head, head);
    assert!(
        answered.preview.is_none(),
        "the answer carries a stream that began after its read"
    );

    // The next wait has the message, then the stream after it.
    let following = fixture.wait(watching(answered.head)).await.unwrap();
    assert_eq!(sequences(&following), vec![head + 1]);
    assert_eq!(following.preview, Some(next));
}

#[tokio::test]
async fn a_watcher_waits_for_a_run_that_has_not_begun() {
    let fixture = Arc::new(Fixture::new());
    let id = fixture.create().await;
    let head = fixture.head(id).await;
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let jobs = fixture.jobs();
    let waiting = fixture.spawn(WaitEvents {
        preview: Some(PreviewWatch {
            run_id: lease.run_id,
            after: None,
        }),
        ..after(id, head)
    });
    parked(&fixture, jobs + 1).await;
    let snapshot = preview(lease, "first", 1);
    fixture.previews.begin(lease).observe(&snapshot);
    let woken = timeout(WAKE, waiting).await.unwrap().unwrap().unwrap();
    assert_eq!(woken.preview, Some(snapshot));
}

#[tokio::test]
async fn a_preview_is_withheld_until_the_page_reaches_the_chats_head() {
    let fixture = Fixture::new();
    let id = fixture.create().await;
    let renamed = fixture.rename(id, "renamed").await;
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let snapshot = preview(lease, "ahead", 1);
    fixture.previews.begin(lease).observe(&snapshot);
    let watching = |after_event, limit| WaitEvents {
        limit,
        preview: Some(PreviewWatch {
            run_id: lease.run_id,
            after: None,
        }),
        ..after(id, after_event)
    };
    let partial = fixture.wait(watching(0, 1)).await.unwrap();
    assert_eq!(sequences(&partial), vec![1]);
    assert!(partial.preview.is_none());
    assert_eq!(partial.session_head, renamed.last_event);
    let rest = fixture
        .wait(watching(renamed.last_event - 1, 1))
        .await
        .unwrap();
    assert_eq!(sequences(&rest), vec![renamed.last_event]);
    assert_eq!(rest.preview, Some(snapshot.clone()));

    // Heads alone reach the chat's head only once the cursor has.
    let heads = fixture.wait(watching(0, 0)).await.unwrap();
    assert!(heads.events.is_empty() && heads.preview.is_none());
    assert_eq!(heads.session_head, renamed.last_event);
    let heads = fixture
        .wait(watching(renamed.last_event - 1, 0))
        .await
        .unwrap();
    assert!(heads.preview.is_none());
    let heads = fixture.wait(watching(renamed.last_event, 0)).await.unwrap();
    assert!(heads.events.is_empty() && !heads.timed_out);
    assert_eq!(heads.preview, Some(snapshot));
}

/// A preview withheld because the page stopped short of the chat's head
/// hands its notices to nobody. The answer that holds it carries their
/// delivery, which the run's receipt hears only once it is made.
#[tokio::test]
async fn only_an_answered_preview_carries_the_delivery_of_its_notices() {
    let fixture = Fixture::new();
    let id = fixture.create().await;
    let renamed = fixture.rename(id, "renamed").await;
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let heard = Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
    let receipt: crate::live::NoticeReceipt = {
        let heard = heard.clone();
        Arc::new(move |notices: &[String]| heard.lock().unwrap().push(notices.to_vec()))
    };
    let snapshot = TurnPreview {
        notices: vec!["Quip is using the Codex pipe.".into()],
        ..preview(lease, "ahead", 1)
    };
    fixture
        .previews
        .begin_with(lease, Some(receipt))
        .observe(&snapshot);
    let watching = |after_event| WaitEvents {
        limit: 1,
        preview: Some(PreviewWatch {
            run_id: lease.run_id,
            after: None,
        }),
        ..after(id, after_event)
    };
    let answer = |request| {
        timeout(
            WAIT,
            wait_events(&fixture.journal, Some(&fixture.previews), request),
        )
    };
    let (partial, delivery) = answer(watching(0)).await.unwrap().unwrap();
    assert!(partial.preview.is_none() && delivery.is_none());
    let (rest, delivery) = answer(watching(renamed.last_event - 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rest.preview, Some(snapshot.clone()));
    assert!(heard.lock().unwrap().is_empty());
    delivery.expect("the answered preview's notices").deliver();
    assert_eq!(*heard.lock().unwrap(), [snapshot.notices]);
}

#[tokio::test]
async fn a_stopped_journal_ends_the_wait() {
    let fixture = Arc::new(Fixture::new());
    let id = fixture.create().await;
    let head = fixture.head(id).await;
    let jobs = fixture.jobs();
    let waiting = fixture.spawn(after(id, head));
    parked(&fixture, jobs + 1).await;
    assert!(
        fixture
            .journal
            .call(|_| -> quip_store::Result<()> { panic!("injected job panic") })
            .await
            .is_err()
    );
    let ended = timeout(WAKE, waiting).await.unwrap().unwrap();
    assert!(ended.is_err());
}

#[tokio::test]
async fn a_daemon_without_previews_waits_on_commits_alone() {
    let fixture = Fixture::new();
    let id = fixture.create().await;
    let head = fixture.head(id).await;
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let (idle, delivery) = timeout(
        WAIT,
        wait_events(
            &fixture.journal,
            None,
            WaitEvents {
                wait_ms: 20,
                preview: Some(PreviewWatch {
                    run_id: lease.run_id,
                    after: None,
                }),
                ..after(id, head)
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(idle.timed_out && idle.preview.is_none() && delivery.is_none());
}
