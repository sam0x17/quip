use super::*;
use std::{future, sync::mpsc as blocking_mpsc};

#[tokio::test]
async fn cancelling_supervisor_keeps_lock_until_worker_exits() {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let (started, ready) = oneshot::channel();
    let (release, blocked) = blocking_mpsc::channel();
    let task = tokio::spawn(serve_with_worker_start(
        paths.clone(),
        future::pending(),
        move || {
            started.send(()).unwrap();
            blocked.recv().unwrap();
        },
    ));
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();

    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(
        StateGuard::acquire(&paths).is_err(),
        "the live worker must still own the state directory"
    );

    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(guard) = StateGuard::acquire(&paths) {
                drop(guard);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the worker must release ownership after observing cancellation");
}

#[tokio::test]
async fn disconnected_client_does_not_release_an_accepted_journal_jobs_admission() {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let guard = StateGuard::acquire(&paths).unwrap();
    let (sender, mut jobs) = mpsc::channel::<Job>(4);
    let (lifecycle, _lifecycle_requests) = mpsc::channel(4);
    let admission = Admission::new();
    let services = ConnectionServices {
        review_peer: None,
        inspector: std::sync::Arc::new(crate::prompt_inspection::Inspector::new(None, None)),
        resources: crate::resources::SessionResources::new(&paths, None),
        ephemeral_chats: EphemeralChats::default(),
        journal: JournalHandle::new(sender),
        display_profile: None,
        control: None,
        estimates: None,
        mail_views: None,
        previews: None,
        settings_hold: None,
        blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
        blob_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        stats_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        admission: admission.clone(),
        lifecycle,
        engine: mpsc::channel(1).0,
        idle_limit: None,
        transfer: TransferServices {
            database: guard.paths.database(),
            state: guard.paths.state.clone(),
            staging: guard.paths.state.clone(),
            journal: JournalHandle::new(mpsc::channel(1).0),
            blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
            ephemeral: EphemeralChats::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            foreign: crate::interchange::ForeignServices::new(None, None),
        },
        state: guard.paths.state.clone(),
        models: ModelService::start(&guard.paths, ModelEnvironment::system()).await,
    };
    let (mut client, server) = UnixStream::pair().unwrap();
    let connection = tokio::spawn(connection(server, services));
    let session_id = SessionId::new();
    let request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: session_id,
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: directory.path().to_str().unwrap().into(),
            name: "queued".into(),
            environment: None,
            tools: None,
        }))),
    };
    framing::write_frame(&mut client, &request).await.unwrap();
    let job = tokio::time::timeout(Duration::from_secs(5), jobs.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admission.pending(), 1);
    connection.abort();
    assert!(connection.await.unwrap_err().is_cancelled());
    assert_eq!(
        admission.pending(),
        1,
        "journal owns the admitted mutation after disconnect"
    );
    admission.set_open(false);
    assert!(admission.enter().is_err());
    let mut store = Store::in_memory().unwrap();
    job(&mut store);
    assert_eq!(admission.pending(), 0);
    assert_eq!(store.get_session(session_id).unwrap().name, "queued");
}

#[tokio::test]
async fn a_test_idle_limit_closes_a_silent_client_sooner() {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let guard = StateGuard::acquire(&paths).unwrap();
    let (lifecycle, _lifecycle_requests) = mpsc::channel(4);
    let services = ConnectionServices {
        review_peer: None,
        inspector: std::sync::Arc::new(crate::prompt_inspection::Inspector::new(None, None)),
        resources: crate::resources::SessionResources::new(&paths, None),
        ephemeral_chats: EphemeralChats::default(),
        journal: JournalHandle::new(mpsc::channel(1).0),
        display_profile: None,
        control: None,
        estimates: None,
        mail_views: None,
        previews: None,
        settings_hold: None,
        blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
        blob_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        stats_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        admission: Admission::new(),
        lifecycle,
        engine: mpsc::channel(1).0,
        idle_limit: Some(Duration::from_millis(200)),
        transfer: TransferServices {
            database: guard.paths.database(),
            state: guard.paths.state.clone(),
            staging: guard.paths.state.clone(),
            journal: JournalHandle::new(mpsc::channel(1).0),
            blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
            ephemeral: EphemeralChats::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            foreign: crate::interchange::ForeignServices::new(None, None),
        },
        state: guard.paths.state.clone(),
        models: ModelService::start(&guard.paths, ModelEnvironment::system()).await,
    };
    let (_client, server) = UnixStream::pair().unwrap();
    let started = std::time::Instant::now();
    let closed = tokio::time::timeout(Duration::from_secs(5), connection(server, services))
        .await
        .expect("the connection must close at the idle limit, not after 60 s");
    assert!(
        matches!(&closed, Err(RuntimeError::State(message)) if message == "idle local client timed out"),
        "{closed:?}"
    );
    assert!(started.elapsed() >= Duration::from_millis(200));
}

async fn queued_services(
    guard: &StateGuard,
    sender: mpsc::Sender<Job>,
    control: mpsc::Sender<Control>,
    admission: Admission,
    lifecycle: mpsc::Sender<LifecycleControl>,
) -> ConnectionServices {
    ConnectionServices {
        review_peer: None,
        inspector: std::sync::Arc::new(crate::prompt_inspection::Inspector::new(None, None)),
        resources: crate::resources::SessionResources::new(&guard.paths, None),
        ephemeral_chats: EphemeralChats::default(),
        journal: JournalHandle::new(sender),
        display_profile: None,
        control: Some(control),
        estimates: None,
        mail_views: None,
        previews: None,
        settings_hold: None,
        blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
        blob_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        stats_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        admission,
        lifecycle,
        engine: mpsc::channel(1).0,
        idle_limit: None,
        transfer: TransferServices {
            database: guard.paths.database(),
            state: guard.paths.state.clone(),
            staging: guard.paths.state.clone(),
            journal: JournalHandle::new(mpsc::channel(1).0),
            blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
            ephemeral: EphemeralChats::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            foreign: crate::interchange::ForeignServices::new(None, None),
        },
        state: guard.paths.state.clone(),
        models: ModelService::start(&guard.paths, ModelEnvironment::system()).await,
    }
}

#[tokio::test]
async fn a_busy_supervisor_cannot_hold_up_the_first_agent_page() {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let guard = StateGuard::acquire(&paths).unwrap();
    let (sender, mut jobs) = mpsc::channel::<Job>(1);
    let (lifecycle, _requests) = mpsc::channel(4);
    let (control, mut controls) = mpsc::channel(1);
    let (estimates, mut requests) = mpsc::channel::<EstimateRequest>(1);
    let admission = Admission::new();
    let mut services = queued_services(
        &guard,
        sender.clone(),
        control,
        admission.clone(),
        lifecycle,
    )
    .await;
    services.estimates = Some(estimates);
    let (client, server) = UnixStream::pair().unwrap();
    let connection = tokio::spawn(connection(server, services));
    let mut client = BufReader::new(client);
    let (mut store, parent_id, _) = statistics_store();
    // A full journal must refuse the list before asking for an estimate.
    // Then exercise an estimate with a stalled journal, a withheld
    // snapshot and a full snapshot queue. No page is requested twice.
    for attempt in 0..4 {
        let request = ClientRequest {
            version: PROTOCOL_VERSION,
            request_id: CommandId::new(),
            action: ClientAction::ListAgents {
                parent_id,
                after: None,
                limit: 8,
                visible_only: false,
                include_capacity: true,
            },
        };
        if attempt == 0 {
            sender.try_send(Box::new(|_| {})).unwrap();
        }
        framing::write_frame(client.get_mut(), &request)
            .await
            .unwrap();
        let deadline = Duration::from_secs(5);
        if attempt != 0 {
            let job = tokio::time::timeout(deadline, jobs.recv())
                .await
                .unwrap()
                .unwrap();
            job(&mut store);
        }
        if attempt == 1 {
            let (parent, reply) = tokio::time::timeout(deadline, requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(parent, parent_id);
            let journal = JournalHandle::new(sender.clone());
            assert!(
                reply
                    .send(Box::pin(async move {
                        journal.call(|_| Ok(())).await.unwrap();
                        None
                    }))
                    .is_ok()
            );
        }
        let frame = tokio::time::timeout(deadline, framing::read_frame(&mut client))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: ServerResponse = serde_json::from_slice(&frame).unwrap();
        assert_eq!(response.request_id, request.request_id);
        if attempt == 0 {
            assert!(matches!(response.result, Err(error) if error.code == ErrorCode::Busy));
            assert!(requests.try_recv().is_err());
        } else {
            assert!(
                matches!(response.result, Ok(ServerResult::Agents(records)) if records.is_empty())
            );
        }
        if attempt < 2 {
            jobs.try_recv().unwrap()(&mut store);
        }
        assert!(jobs.try_recv().is_err());
        assert!(controls.try_recv().is_err());
        assert_eq!(admission.pending(), 0);
    }
    let (_, queued) = requests.try_recv().unwrap();
    assert!(queued.is_closed());
    assert!(requests.try_recv().is_err());
    connection.abort();
}

#[tokio::test]
async fn queued_turn_holds_admission_until_control_dispatch_or_rejection() {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let guard = StateGuard::acquire(&paths).unwrap();
    let (sender, _jobs) = mpsc::channel::<Job>(4);
    let (lifecycle, _lifecycle_requests) = mpsc::channel(4);
    let (control, mut controls) = mpsc::channel(4);
    let admission = Admission::new();
    let services = queued_services(&guard, sender, control, admission.clone(), lifecycle).await;
    let (mut client, server) = UnixStream::pair().unwrap();
    let connection = tokio::spawn(connection(server, services));
    let request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
            run_id: RunId::new(),
            expected_epoch: 1,
        }))),
    };
    framing::write_frame(&mut client, &request).await.unwrap();
    let queued = tokio::time::timeout(Duration::from_secs(5), controls.recv())
        .await
        .unwrap()
        .unwrap();
    connection.abort();
    assert!(connection.await.unwrap_err().is_cancelled());
    assert_eq!(admission.pending(), 1);
    admission.set_open(false);
    drop(queued);
    assert_eq!(admission.pending(), 0);
    assert!(admission.enter().is_err());
}

#[test]
fn request_pace_admits_four_at_once_then_four_a_second() {
    let start = Instant::now();
    let mut pace = RequestPace::default();
    let at = |millis| start + Duration::from_millis(millis);
    for _ in 0..4 {
        assert!(pace.admit(at(0), 4));
    }
    assert!(!pace.admit(at(0), 4));
    assert!(!pace.admit(at(249), 4));
    // The bucket refills by one request every 250 ms.
    assert!(pace.admit(at(250), 4));
    assert!(!pace.admit(at(499), 4));
    assert!(pace.admit(at(500), 4));
    // A refused request takes nothing from it.
    for _ in 0..10 {
        assert!(!pace.admit(at(600), 4));
    }
    assert!(pace.admit(at(750), 4));
    // After a quiet second it holds four again, and no more.
    for _ in 0..4 {
        assert!(pace.admit(at(2000), 4));
    }
    assert!(!pace.admit(at(2000), 4));
}

/// The terminal asks at most once per 250 ms refresh tick, some time after
/// the tick, depending on the requests the refresh made before.
#[test]
fn request_pace_never_refuses_a_request_per_quarter_second_tick() {
    let start = Instant::now();
    let at = |tick: u64, delay: u64| start + Duration::from_millis(tick * 250 + delay);
    // Five History refreshes in a row, the first asking 10 ms after its
    // tick and the rest 5 ms after theirs: the fifth comes 995 ms after the
    // first, which a count of the last second refused.
    let mut pace = RequestPace::default();
    let admitted = [10, 5, 5, 5, 5]
        .into_iter()
        .enumerate()
        .map(|(tick, delay)| pace.admit(at(tick as u64, delay), 4))
        .collect::<Vec<_>>();
    assert_eq!(admitted, [true; 5]);
    // Any delay within a tick, over a long run with every tick asking.
    let mut pace = RequestPace::default();
    for tick in 0..400 {
        let delay = (tick * 37 + tick * tick * 11) % 249;
        assert!(pace.admit(at(tick, delay), 4), "tick {tick}");
    }
    // A client asking five times a second, over 9.8 s, gets the four the
    // bucket held and one more each 250 ms.
    let mut pace = RequestPace::default();
    let admitted = (0..50)
        .filter(|&request| pace.admit(start + Duration::from_millis(request * 200), 4))
        .count();
    assert_eq!(admitted, 4 + 9800 / 250);
}

#[test]
fn clients_cannot_send_executor_retry_records() {
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    for update in [
        ModelRetryUpdate::Schedule {
            attempt: 1,
            max_attempts: 2,
            delay_ms: 2_000,
            cause: TransientCause::ServerError,
            error: String::new(),
        },
        ModelRetryUpdate::Begin,
        ModelRetryUpdate::Succeeded,
        ModelRetryUpdate::Fail {
            retry_after_ms: None,
            attempt: 0,
            max_attempts: 0,
            cause: None,
            error: String::new(),
            reason: String::new(),
        },
    ] {
        let action =
            ClientAction::Execute(Box::new(CommandRequest::new(Command::RecordModelRetry {
                lease,
                update,
            })));
        assert!(actor_command(&action));
    }
}

/// A chat's tool selection is a journal read, as `GetSession` is: even a
/// daemon with an execution supervisor answers it from the journal worker,
/// without asking the supervisor, and it takes no admission, so it is
/// answered while admission is closed for shutdown.
#[tokio::test]
async fn a_chats_tool_selection_is_read_by_the_journal_worker_without_admission() {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let guard = StateGuard::acquire(&paths).unwrap();
    let (sender, mut jobs) = mpsc::channel::<Job>(4);
    let (lifecycle, _lifecycle_requests) = mpsc::channel(4);
    let (control, mut controls) = mpsc::channel(4);
    let admission = Admission::new();
    admission.set_open(false);
    let services = ConnectionServices {
        review_peer: None,
        inspector: std::sync::Arc::new(crate::prompt_inspection::Inspector::new(None, None)),
        resources: crate::resources::SessionResources::new(&paths, None),
        ephemeral_chats: EphemeralChats::default(),
        journal: JournalHandle::new(sender),
        display_profile: None,
        control: Some(control),
        estimates: None,
        mail_views: None,
        previews: None,
        settings_hold: None,
        blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
        blob_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        stats_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        admission: admission.clone(),
        lifecycle,
        engine: mpsc::channel(1).0,
        idle_limit: None,
        transfer: TransferServices {
            database: guard.paths.database(),
            state: guard.paths.state.clone(),
            staging: guard.paths.state.clone(),
            journal: JournalHandle::new(mpsc::channel(1).0),
            blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
            ephemeral: EphemeralChats::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            foreign: crate::interchange::ForeignServices::new(None, None),
        },
        state: guard.paths.state.clone(),
        models: ModelService::start(&guard.paths, ModelEnvironment::system()).await,
    };
    let mut store = Store::in_memory().unwrap();
    let session_id = SessionId::new();
    let flags = ToolFlags {
        no_tools: Some(NoTools::Builtin),
        ..ToolFlags::default()
    };
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session_id,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: directory.path().to_str().unwrap().into(),
                name: String::new(),
                environment: None,
                tools: Some(flags.clone()),
            }),
            1,
        )
        .unwrap();

    let (client, server) = UnixStream::pair().unwrap();
    let connection = tokio::spawn(connection(server, services));
    let mut client = BufReader::new(client);
    let request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::GetChatTools { session_id },
    };
    framing::write_frame(client.get_mut(), &request)
        .await
        .unwrap();
    let job = tokio::time::timeout(Duration::from_secs(5), jobs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(controls.try_recv().is_err(), "the supervisor is not asked");
    job(&mut store);
    let frame = tokio::time::timeout(Duration::from_secs(5), framing::read_frame(&mut client))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let response: ServerResponse = serde_json::from_slice(&frame).unwrap();
    assert_eq!(response.request_id, request.request_id);
    let Ok(ServerResult::ChatTools(state)) = response.result else {
        panic!("expected a chat's tool state, got {:?}", response.result);
    };
    assert_eq!(
        state,
        ChatToolsState {
            session_id,
            record: ToolFlagRecord { revision: 0, flags },
            ancestors: Vec::new(),
        }
    );
    assert_eq!(mutation_session(&request.action), None);
    assert!(!unsupported_ephemeral(&request.action));
    connection.abort();
}

/// A command line's chat reference is resolved by the persistent journal's
/// worker, without admission and without asking the supervisor, so a daemon
/// that runs no model answers it too.
#[tokio::test]
async fn a_chat_reference_is_resolved_by_the_persistent_journal_without_admission() {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let guard = StateGuard::acquire(&paths).unwrap();
    let (sender, mut jobs) = mpsc::channel::<Job>(4);
    let (lifecycle, _lifecycle_requests) = mpsc::channel(4);
    let (control, mut controls) = mpsc::channel(4);
    let admission = Admission::new();
    admission.set_open(false);
    let services = ConnectionServices {
        review_peer: None,
        inspector: std::sync::Arc::new(crate::prompt_inspection::Inspector::new(None, None)),
        resources: crate::resources::SessionResources::new(&paths, None),
        ephemeral_chats: EphemeralChats::default(),
        journal: JournalHandle::new(sender),
        display_profile: None,
        control: Some(control),
        estimates: None,
        mail_views: None,
        previews: None,
        settings_hold: None,
        blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
        blob_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        stats_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        admission: admission.clone(),
        lifecycle,
        engine: mpsc::channel(1).0,
        idle_limit: None,
        transfer: TransferServices {
            database: guard.paths.database(),
            state: guard.paths.state.clone(),
            staging: guard.paths.state.clone(),
            journal: JournalHandle::new(mpsc::channel(1).0),
            blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
            ephemeral: EphemeralChats::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            foreign: crate::interchange::ForeignServices::new(None, None),
        },
        state: guard.paths.state.clone(),
        models: ModelService::start(&guard.paths, ModelEnvironment::system()).await,
    };
    let mut store = Store::in_memory().unwrap();
    let session_id = SessionId::new();
    let cwd = directory.path().to_str().unwrap().to_owned();
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session_id,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: cwd.clone(),
                name: "Earlier work".into(),
                environment: None,
                tools: None,
            }),
            1,
        )
        .unwrap();

    let (client, server) = UnixStream::pair().unwrap();
    let connection = tokio::spawn(connection(server, services));
    let mut client = BufReader::new(client);
    let mut resolve = async |reference: String| {
        let request = ClientRequest {
            version: PROTOCOL_VERSION,
            request_id: CommandId::new(),
            action: ClientAction::ResolveSession {
                reference,
                cwd: cwd.clone(),
            },
        };
        framing::write_frame(client.get_mut(), &request)
            .await
            .unwrap();
        let job = tokio::time::timeout(Duration::from_secs(5), jobs.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(controls.try_recv().is_err(), "the supervisor is not asked");
        job(&mut store);
        let frame = tokio::time::timeout(Duration::from_secs(5), framing::read_frame(&mut client))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: ServerResponse = serde_json::from_slice(&frame).unwrap();
        assert_eq!(response.request_id, request.request_id);
        assert_eq!(mutation_session(&request.action), None);
        assert!(!unsupported_ephemeral(&request.action));
        match response.result {
            Ok(ServerResult::SessionMatch(found)) => found.map(|session| session.id),
            result => panic!("expected a session match, got {result:?}"),
        }
    };
    let prefix = session_id.to_string()[..6].to_uppercase();
    assert_eq!(resolve(prefix).await, Some(session_id));
    assert_eq!(resolve("not-an-id".into()).await, None);
    connection.abort();
}

fn statistics_store() -> (Store, SessionId, BranchId) {
    let mut store = Store::in_memory().unwrap();
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let create = CommandRequest::new(Command::CreateSession {
        id: session_id,
        branch_id,
        parent_id: None,
        cwd: "/project".into(),
        name: "statistics".into(),
        environment: None,
        tools: None,
    });
    store.execute(&create, 1).unwrap();
    (store, session_id, branch_id)
}

#[tokio::test]
async fn a_session_count_yields_to_other_journal_requests_and_keeps_its_boundary() {
    let (mut store, session_id, branch_id) = statistics_store();
    let append = move |store: &mut Store| {
        let branch = store.get_branch(branch_id)?;
        let request = CommandRequest::new(Command::AppendNode {
            session_id,
            branch_id,
            expected_revision: branch.context_revision,
            id: NodeId::new(),
            lease: None,
            consume_mail: None,
            payload: NodePayload::Message(Message::text(Role::User, "question")),
        });
        store.execute(&request, 2)
    };
    for _ in 0..129 {
        append(&mut store).unwrap();
    }
    let (sender, mut jobs) = mpsc::channel::<Job>(4);
    let journal = JournalHandle::new(sender);
    let blobs = Arc::new(BlobStore::in_memory());
    let permits = Arc::new(tokio::sync::Semaphore::new(1));
    tokio::time::timeout(Duration::from_secs(5), async {
        let scans = Arc::new(tokio::sync::Semaphore::new(1));
        let count = session_stats(&journal, session_id, false, &blobs, &scans, &permits);
        tokio::pin!(count);
        // Drive the real queue one job at a time. Queue a write while
        // the first page is being read, before the next can be submitted.
        for _ in 0..2 {
            tokio::select! {
                job = jobs.recv() => job.unwrap()(&mut store),
                _ = &mut count => panic!("count ended before releasing the first page"),
            }
        }
        assert_eq!(scans.available_permits(), 0);
        assert_eq!(permits.available_permits(), 1);
        let write = journal.call(append);
        tokio::pin!(write);
        tokio::select! {
            job = jobs.recv() => job.unwrap()(&mut store),
            _ = &mut write => panic!("no write has run yet"),
        }
        write.await.unwrap();
        let page = tokio::select! {
            job = jobs.recv() => job.unwrap(),
            _ = &mut count => panic!("the second page must run separately"),
        };
        page(&mut store);
        let ServerResult::SessionStats(stats) = count.await.unwrap() else {
            panic!()
        };
        assert_eq!(stats.user_messages, 129);
        assert_eq!(scans.available_permits(), 1);
        assert_eq!(
            store
                .session_stats(session_id, &blobs)
                .unwrap()
                .user_messages,
            130
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_disconnected_count_keeps_its_slot_until_the_journal_releases_the_job() {
    let (sender, mut jobs) = mpsc::channel::<Job>(4);
    let journal = JournalHandle::new(sender);
    let blobs = Arc::new(BlobStore::in_memory());
    let scans = Arc::new(tokio::sync::Semaphore::new(1));
    let permits = Arc::new(tokio::sync::Semaphore::new(1));
    let count = || session_stats(&journal, SessionId::new(), false, &blobs, &scans, &permits);
    let mut first = Box::pin(count());
    let mut second = Box::pin(count());
    // Poll each request just until it needs a slot or a journal reply.
    async fn poll_once<F: std::future::Future>(request: &mut std::pin::Pin<Box<F>>) {
        std::future::poll_fn(|cx| {
            assert!(request.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }
    poll_once(&mut first).await;
    let accepted = jobs.try_recv().unwrap();
    drop(first);
    poll_once(&mut second).await;
    assert!(jobs.is_empty());
    assert_eq!(scans.available_permits(), 0);
    assert_eq!(permits.available_permits(), 1);
    accepted(&mut Store::in_memory().unwrap());
    poll_once(&mut second).await;
    assert_eq!(jobs.len(), 1);
    drop(second);
    drop(jobs);
    assert_eq!(scans.available_permits(), 1);
}

#[tokio::test]
async fn disconnected_readers_cancel_both_source_reads_before_the_next_file() {
    let scans = Arc::new(tokio::sync::Semaphore::new(2));
    let blobs = Arc::new(tokio::sync::Semaphore::new(2));
    let mut reads = Vec::new();
    for _ in 0..2 {
        let slot = scans.clone().acquire_owned().await.unwrap();
        let blob = blobs.clone().acquire_owned().await.unwrap();
        let (started, ready) = oneshot::channel();
        let (release, blocked) = blocking_mpsc::channel();
        let (stopped, finished) = oneshot::channel();
        let request = tokio::spawn(read_stats_sources(move |cancelled| {
            let _permits = (slot, blob);
            assert!(!cancelled());
            started.send(()).unwrap();
            // Simulate a file read that cannot be interrupted mid-call.
            blocked.recv().unwrap();
            stopped.send(cancelled()).unwrap();
            Ok(SessionStats::default())
        }));
        ready.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        reads.push((release, finished));
    }
    // A retry still waits for its predecessor to leave the blocking pool.
    assert_eq!(scans.available_permits(), 0);
    assert_eq!(blobs.available_permits(), 0);
    for (release, finished) in reads {
        release.send(()).unwrap();
        assert!(finished.await.unwrap());
        let _next = scans.acquire().await.unwrap();
        let _blob = blobs.acquire().await.unwrap();
    }
}

#[tokio::test]
async fn anonymous_count_keeps_partial_frames_and_stops_with_the_connection() {
    use tokio::io::AsyncWriteExt;

    let (mut client, server) = tokio::io::duplex(64);
    let mut stream = BufReader::new(server);
    let (finish, wait) = oneshot::channel();
    let mut count = AnonymousCount::Counting(Box::pin(async move {
        wait.await.unwrap();
        Err(protocol(ErrorCode::Busy, "fixture"))
    }));
    // A complete foreground request need not wait for the result.
    client.write_all(b"steer\n").await.unwrap();
    assert_eq!(
        count.read_frame(&mut stream).await.unwrap().unwrap(),
        b"steer"
    );
    client.write_all(b"can").await.unwrap();
    {
        let mut frame = Box::pin(count.read_frame(&mut stream));
        future::poll_fn(|cx| {
            assert!(frame.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        // The read consumed the prefix. Complete the count mid-frame.
        finish.send(()).unwrap();
        future::poll_fn(|cx| {
            assert!(frame.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        client.write_all(b"cel\n").await.unwrap();
        assert_eq!(frame.await.unwrap().unwrap(), b"cancel");
    }
    assert!(matches!(count, AnonymousCount::Ready(_)));

    let (still_waiting, wait) = oneshot::channel::<()>();
    count = AnonymousCount::Counting(Box::pin(async move {
        wait.await.unwrap();
        unreachable!()
    }));
    drop(client);
    assert!(count.read_frame(&mut stream).await.unwrap().is_none());
    drop(count);
    assert!(still_waiting.is_closed());
}

#[tokio::test]
async fn anonymous_count_yields_for_large_records_and_never_needs_shared_permits() {
    let (mut store, session_id, branch_id) = statistics_store();
    for _ in 0..2 {
        let branch = store.get_branch(branch_id).unwrap();
        let append = CommandRequest::new(Command::AppendNode {
            session_id,
            branch_id,
            expected_revision: branch.context_revision,
            id: NodeId::new(),
            lease: None,
            consume_mail: None,
            payload: NodePayload::Message(Message::text(Role::User, "a".repeat(600 * 1024))),
        });
        store.execute(&append, 2).unwrap();
    }
    let (sender, mut jobs) = mpsc::channel::<Job>(4);
    let journal = JournalHandle::new(sender);
    let blobs = Arc::new(BlobStore::in_memory());
    let scans = Arc::new(tokio::sync::Semaphore::new(1));
    let permits = Arc::new(tokio::sync::Semaphore::new(1));
    let _blob = permits.acquire().await.unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        let anonymous = anonymous_stats(journal.clone(), session_id, blobs.clone());
        let foreground = session_stats(&journal, session_id, false, &blobs, &scans, &permits);
        tokio::pin!(anonymous, foreground);

        // Hold the owner's first page. An ordinary count can take the
        // only scan slot and the journal before the owner continues.
        tokio::select! {
            job = jobs.recv() => job.unwrap()(&mut store),
            _ = &mut anonymous => panic!("expected owner snapshot"),
        }
        let page = tokio::select! {
            job = jobs.recv() => job.unwrap(),
            _ = &mut anonymous => panic!("expected first page"),
        };
        assert_eq!(scans.available_permits(), 1);
        tokio::select! {
            job = jobs.recv() => job.unwrap()(&mut store),
            _ = &mut foreground => panic!("expected ordinary snapshot"),
        }
        assert_eq!(scans.available_permits(), 0);
        assert_eq!(permits.available_permits(), 0);
        page(&mut store);
        // The two large messages must be separate jobs despite fitting
        // the row limit. Neither job needs the shared permits.
        tokio::select! {
            job = jobs.recv() => job.unwrap()(&mut store),
            _ = &mut anonymous => panic!("expected second page"),
        }
        let (branch, stats) = anonymous.await.unwrap();
        assert_eq!(stats.user_messages, 2);
        assert_eq!(branch, store.get_branch(branch_id).unwrap());
        // Saved chats use the same byte limit as anonymous chats.
        for _ in 0..2 {
            tokio::select! {
                job = jobs.recv() => job.unwrap()(&mut store),
                _ = &mut foreground => panic!("expected ordinary page"),
            }
        }
        assert!(matches!(foreground.await.unwrap(), ServerResult::SessionStats(ordinary) if ordinary == stats));
        assert_eq!(scans.available_permits(), 1);
    }).await.unwrap();
}
