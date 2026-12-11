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
        resources: crate::resources::SessionResources::new(&paths),
        ephemeral_chats: EphemeralChats::default(),
        journal: JournalHandle::new(sender),
        display_profile: None,
        control: None,
        mail_views: None,
        previews: None,
        blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
        blob_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        admission: admission.clone(),
        lifecycle,
        engine: mpsc::channel(1).0,
        idle_limit: None,
        transfer: TransferServices {
            database: guard.paths.database(),
            staging: guard.paths.state.clone(),
            journal: JournalHandle::new(mpsc::channel(1).0),
            blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
            ephemeral: EphemeralChats::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            foreign: crate::interchange::ForeignServices::new(None, None),
        },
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
        resources: crate::resources::SessionResources::new(&paths),
        ephemeral_chats: EphemeralChats::default(),
        journal: JournalHandle::new(mpsc::channel(1).0),
        display_profile: None,
        control: None,
        mail_views: None,
        previews: None,
        blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
        blob_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        admission: Admission::new(),
        lifecycle,
        engine: mpsc::channel(1).0,
        idle_limit: Some(Duration::from_millis(200)),
        transfer: TransferServices {
            database: guard.paths.database(),
            staging: guard.paths.state.clone(),
            journal: JournalHandle::new(mpsc::channel(1).0),
            blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
            ephemeral: EphemeralChats::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            foreign: crate::interchange::ForeignServices::new(None, None),
        },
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
    let services = ConnectionServices {
        resources: crate::resources::SessionResources::new(&paths),
        ephemeral_chats: EphemeralChats::default(),
        journal: JournalHandle::new(sender),
        display_profile: None,
        control: Some(control),
        mail_views: None,
        previews: None,
        blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
        blob_admission: Arc::new(tokio::sync::Semaphore::new(1)),
        admission: admission.clone(),
        lifecycle,
        engine: mpsc::channel(1).0,
        idle_limit: None,
        transfer: TransferServices {
            database: guard.paths.database(),
            staging: guard.paths.state.clone(),
            journal: JournalHandle::new(mpsc::channel(1).0),
            blobs: Arc::new(BlobStore::open(guard.paths.state.join("blobs")).unwrap()),
            ephemeral: EphemeralChats::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            foreign: crate::interchange::ForeignServices::new(None, None),
        },
    };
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
