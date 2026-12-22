use super::*;
use crate::network::{older_build_note, older_pause_note, older_service_note};

/// A little over the second between reads of a running job.
const AFTER_SLOW: Duration = Duration::from_millis(1_050);

type Answer = Box<dyn FnOnce(&ClientAction) -> Result<ServerResult, ProtocolError> + Send>;

fn answer(
    reply: impl FnOnce(&ClientAction) -> Result<ServerResult, ProtocolError> + Send + 'static,
) -> Answer {
    Box::new(reply)
}

fn lifecycle(paths: &RuntimePaths) -> ServerResult {
    ServerResult::Lifecycle(LifecycleStatus {
        identity: DaemonIdentity {
            instance_id: CommandId::new(),
            pid: std::process::id(),
            state_dir: paths.state.canonicalize().unwrap(),
            config_dir: paths.config.canonicalize().unwrap(),
            executable: "/fixture/quip".into(),
            service_id: None,
        },
        generation: 0,
        admission_open: true,
        operation: None,
        settings: None,
        goals_paused_at_startup: 0,
        update_busy: false,
    })
}

/// A service that answers the model requests of every connection, in the order
/// they arrive, from `answers`, and reports each model request with the number
/// of its connection. A request with no answer left closes its connection.
fn serve_models(listener: UnixListener, answers: Vec<Answer>) -> Seen {
    let address = listener.local_addr().unwrap();
    let state = address.as_pathname().unwrap().parent().unwrap();
    let paths = RuntimePaths::new(state, state.join("config")).unwrap();
    std::fs::create_dir(&paths.config).unwrap();
    let status = lifecycle(&paths);
    let (seen, requests) = mpsc::unbounded_channel();
    let answers = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::from(answers)));
    tokio::spawn(async move {
        for connection in 0usize.. {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let (seen, answers) = (seen.clone(), answers.clone());
            let status = status.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let request: ClientRequest = serde_json::from_str(&line).unwrap();
                    if matches!(
                        request.action,
                        ClientAction::Lifecycle(LifecycleCommand::Inspect)
                    ) {
                        reply(&mut stream, &request, status.clone()).await;
                        continue;
                    }
                    let _ = seen.send((connection, request.action.clone()));
                    let Some(answer) = answers.lock().unwrap().pop_front() else {
                        return;
                    };
                    let result = answer(&request.action);
                    reply_result(&mut stream, &request, result).await;
                }
            });
        }
    });
    requests
}

fn job(model: &str, phase: ModelJobPhase, present: u64) -> ModelJob {
    ModelJob {
        id: ModelJobId::new(),
        model: model.into(),
        name: "Qwen4 35B A3B Standard (8-bit)".into(),
        phase,
        message: format!("{phase:?} {model}."),
        next_step: None,
        failure: None,
        progress: ModelJobProgress {
            total_bytes: 62_060_000_000,
            present_bytes: present,
            ..ModelJobProgress::default()
        },
        destination: None,
        created_at: 1,
        updated_at: 1,
    }
}

fn jobs_reply(revision: u64, jobs: Vec<ModelJob>) -> Result<ServerResult, ProtocolError> {
    Ok(ServerResult::Models(Box::new(ModelReply::Jobs(
        ModelJobList { revision, jobs },
    ))))
}

fn job_reply(job: ModelJob) -> Result<ServerResult, ProtocolError> {
    Ok(ServerResult::Models(Box::new(ModelReply::Job(Box::new(
        job,
    )))))
}

/// A list request naming `since`.
fn expect_jobs(since: Option<u64>, reply: Result<ServerResult, ProtocolError>) -> Answer {
    answer(move |action| {
        let ClientAction::Models(command) = action else {
            panic!("expected a model request, got {action:?}");
        };
        assert_eq!(
            **command,
            ModelCommand::Jobs {
                since_revision: since
            }
        );
        reply
    })
}

/// An install of `request`, by its command ID.
fn expect_install(
    request: &ModelInstallRequest,
    reply: Result<ServerResult, ProtocolError>,
) -> Answer {
    let request = request.clone();
    answer(move |action| {
        let ClientAction::Models(command) = action else {
            panic!("expected a model request, got {action:?}");
        };
        assert_eq!(**command, ModelCommand::Install(request));
        reply
    })
}

fn expect_origin(
    request: &ModelInstallRequest,
    reply: Result<ServerResult, ProtocolError>,
) -> Answer {
    let request = request.clone();
    answer(move |action| {
        let ClientAction::Models(command) = action else {
            panic!("expected a model request, got {action:?}");
        };
        assert_eq!(**command, ModelCommand::InstallOrigin(request));
        reply
    })
}

/// What a service from before model jobs answers a request it cannot read.
fn unread() -> Result<ServerResult, ProtocolError> {
    Err(ProtocolError::new(
        ErrorCode::InvalidRequest,
        "the daemon cannot read this request: unknown variant `models`",
    ))
}

fn model_worker(paths: RuntimePaths) -> (Worker, mpsc::Receiver<Update>) {
    let mut worker = worker(paths);
    let (updates, rx) = mpsc::channel(64);
    worker.updates = updates;
    (worker, rx)
}

fn model_updates(rx: &mut mpsc::Receiver<Update>) -> Vec<ModelJobsUpdate> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|update| match update {
            Update::ModelJobs(update) => Some(update),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn wrong_config_blocks_model_changes_and_measurement_but_still_lists_jobs() {
    let (_directory, mut paths, listener) = fixture();
    paths.config = paths.state.join("another config");
    std::fs::create_dir(&paths.config).unwrap();
    let mut seen = serve_models(listener, vec![expect_jobs(None, jobs_reply(1, vec![]))]);
    let (mut worker, mut rx) = model_worker(paths);
    worker.model_jobs(ModelJobs::Check).await;
    assert_eq!(model_updates(&mut rx), [ModelJobsUpdate::Jobs(vec![])]);
    let install = ModelJobs::Install(
        ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        },
        None,
    );
    let job = ModelJobId::new();
    for request in [install, ModelJobs::Resume(job), ModelJobs::Cancel(job)] {
        worker.model_jobs(request.clone()).await;
        let update = tokio::time::timeout(Duration::from_secs(5), next_model_update(&mut rx))
            .await
            .unwrap();
        let reason = match (request, update) {
            (ModelJobs::Install(..), ModelJobsUpdate::InstallFailed { reason, .. })
            | (
                ModelJobs::Resume(_),
                ModelJobsUpdate::ResumeFailed {
                    reason,
                    away: false,
                    ..
                },
            )
            | (
                ModelJobs::Cancel(_),
                ModelJobsUpdate::CancelFailed {
                    reason,
                    away: false,
                    ..
                },
            ) => reason,
            other => panic!("expected a refusal, got {other:?}"),
        };
        assert!(reason.contains("state and config directories"), "{reason}");
    }
    worker.model_jobs.age_pending(AFTER_SLOW);
    worker.poll_model_jobs().await;
    assert!(model_updates(&mut rx).is_empty());

    for command in [
        CapacityCommand::ProbeModel {
            model: "qwen4-standard".into(),
            request: Default::default(),
        },
        CapacityCommand::CancelRun {
            model: "qwen4-standard".into(),
            run_id: "r1".into(),
        },
    ] {
        worker.capacity(command, true).await;
        assert!(matches!(
            rx.try_recv(),
            Ok(Update::Capacity { status: Err(reason), requested: true, .. })
                if reason.contains("state and config directories")
        ));
    }
    assert_eq!(drain_requests(&mut seen).len(), 1);
}

async fn next_model_update(rx: &mut mpsc::Receiver<Update>) -> ModelJobsUpdate {
    loop {
        if let Update::ModelJobs(update) = rx.recv().await.expect("an update") {
            return update;
        }
    }
}

/// A read lists the jobs; a read of the same revision is answered
/// `unchanged` and says nothing. A running job is read again once a second,
/// four times as often while a progress screen shows, and every half minute
/// once every job has finished, for a job another client starts.
#[tokio::test]
async fn the_jobs_are_read_by_revision_and_followed_while_one_runs() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let running = job("qwen4-standard", ModelJobPhase::Downloading, 12_300_000_000);
        let installed = ModelJob {
            phase: ModelJobPhase::Installed,
            ..running.clone()
        };
        let mut seen = serve_models(
            listener,
            vec![
                expect_jobs(None, jobs_reply(7, vec![running.clone()])),
                expect_jobs(
                    Some(7),
                    Ok(ServerResult::Models(Box::new(ModelReply::Unchanged {
                        revision: 7,
                    }))),
                ),
                expect_jobs(Some(7), jobs_reply(8, vec![installed.clone()])),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        // Nothing is read before the app asks.
        assert_eq!(worker.model_jobs.interval(), None);

        worker.model_jobs(ModelJobs::Check).await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Jobs(vec![running.clone()])]
        );
        assert_eq!(worker.model_jobs.interval(), Some(Duration::from_secs(1)));
        worker.model_jobs(ModelJobs::Watch(true)).await;
        assert_eq!(
            worker.model_jobs.interval(),
            Some(Duration::from_millis(200))
        );
        worker.model_jobs(ModelJobs::Watch(false)).await;
        assert_eq!(worker.model_jobs.interval(), Some(Duration::from_secs(1)));

        // Within the second, the tick reads nothing.
        worker.poll_model_jobs().await;
        worker.model_jobs(ModelJobs::Check).await;
        assert_eq!(model_updates(&mut rx), []);

        worker.model_jobs(ModelJobs::Check).await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Jobs(vec![installed])]
        );
        assert_eq!(worker.model_jobs.interval(), Some(Duration::from_secs(30)));

        // A new connection, which may reach a new service, is read once.
        worker.model_jobs.reconnected();
        assert_eq!(worker.model_jobs.interval(), Some(Duration::ZERO));

        let requests = drain_requests(&mut seen);
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(requests.iter().all(|(connection, _)| *connection == 0));
    })
    .await
    .unwrap();
}

/// A service from before model jobs refuses their requests as unread: a
/// state for the app, naming the rejected command IDs, and no more
/// reads on that connection.
#[tokio::test]
async fn an_older_service_is_a_state_and_is_not_read_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        };
        let mismatch = Err(ProtocolError::new(
            ErrorCode::VersionMismatch,
            "protocol version 10 is not supported",
        ));
        let mut seen = serve_models(
            listener,
            vec![
                expect_jobs(None, unread()),
                expect_install(&request, unread()),
                expect_install(&request, mismatch),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker.model_jobs(ModelJobs::Check).await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Older {
                state: older_service_note(),
                rejected: Vec::new(),
            }]
        );
        assert_eq!(worker.model_jobs.interval(), None);

        worker
            .model_jobs(ModelJobs::Install(request.clone(), None))
            .await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Older {
                state: older_service_note(),
                rejected: vec![request.command_id],
            }]
        );
        // Nothing is sent again.
        worker.poll_model_jobs().await;

        // A build older than this client may have model jobs, so its
        // state names only the older build.
        worker
            .model_jobs(ModelJobs::Install(request.clone(), None))
            .await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Older {
                state: older_build_note(),
                rejected: vec![request.command_id],
            }]
        );
        assert!(!older_service_note().contains("quip model download"));
        assert_eq!(drain_requests(&mut seen).len(), 3);
    })
    .await
    .unwrap();
}

/// A guarded retry stays guarded across restart waits. An old service
/// cannot turn it into a fresh install at the current configured location.
#[tokio::test]
async fn a_retry_is_never_downgraded_to_an_ordinary_install() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        };
        let previous = ModelJobId::new();
        let destination = PathBuf::from("/Local Models/qwen4-standard");
        let mut seen = serve_models(
            listener,
            vec![
                answer(|_| {
                    Err(ProtocolError::new(
                        ErrorCode::Busy,
                        SHUTDOWN_ADMISSION_CLOSED,
                    ))
                }),
                answer(|_| unread()),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker
            .model_jobs(ModelJobs::Install(
                request.clone(),
                Some((previous, destination.clone())),
            ))
            .await;
        worker.model_jobs.age_pending(AFTER_SLOW);
        worker.poll_model_jobs().await;
        assert!(matches!(
            model_updates(&mut rx).last(),
            Some(ModelJobsUpdate::InstallFailed { command_id, reason })
                if *command_id == request.command_id && reason.contains("previous download location")
        ));
        let requests = drain_requests(&mut seen);
        assert_eq!(requests.len(), 2);
        let expected = ModelCommand::RetryInstall {
            request,
            job: previous,
            destination,
        };
        for (_, action) in requests {
            assert!(matches!(action, ClientAction::Models(command) if *command == expected));
        }
    })
    .await
    .unwrap();
}

/// An install answers with its job. A service draining to restart gets the
/// same command ID again a second later, and the screen says meanwhile
/// that the install starts when the service is back.
#[tokio::test]
async fn an_install_waits_for_a_restarting_service_with_the_same_command() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        };
        let queued = job("qwen4-standard", ModelJobPhase::Queued, 0);
        let draining = Err(ProtocolError::new(
            ErrorCode::Busy,
            SHUTDOWN_ADMISSION_CLOSED,
        ));
        let mut seen = serve_models(
            listener,
            vec![
                expect_install(&request, draining),
                expect_install(&request, job_reply(queued.clone())),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker
            .model_jobs(ModelJobs::Install(request.clone(), None))
            .await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Away(Some(
                "The Quip service is restarting; the install starts when it is back.".into()
            ))]
        );
        // Within the second the tick sends nothing; after it, the same
        // command again.
        worker.poll_model_jobs().await;
        assert_eq!(drain_requests(&mut seen).len(), 1);
        tokio::time::sleep(Duration::from_millis(1050)).await;
        worker.poll_model_jobs().await;
        let updates = model_updates(&mut rx);
        assert_eq!(
            updates,
            [
                ModelJobsUpdate::Away(None),
                ModelJobsUpdate::InstallJob(request.command_id, Box::new(queued.clone())),
            ]
        );
        // The queued job is followed, and the new connection's jobs are
        // read at once: they may have changed while the service restarted.
        assert_eq!(worker.model_jobs.interval(), Some(Duration::ZERO));
        assert_eq!(drain_requests(&mut seen).len(), 1);
    })
    .await
    .unwrap();
}

/// A stop can take the service ten seconds, so it goes on a connection of
/// its own and its answer arrives as an update; a stop the service refuses
/// says why and what to do.
#[tokio::test]
async fn a_stop_goes_on_its_own_connection() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let running = job("qwen4-standard", ModelJobPhase::Downloading, 1_000);
        let stopped = ModelJob {
            phase: ModelJobPhase::Cancelled,
            ..running.clone()
        };
        let id = running.id;
        let mut seen = serve_models(
            listener,
            vec![
                expect_jobs(None, jobs_reply(1, vec![running.clone()])),
                answer(move |action| {
                    assert!(
                        matches!(
                            action,
                            ClientAction::Models(command)
                                if **command == ModelCommand::Cancel { job: id }
                        ),
                        "{action:?}"
                    );
                    job_reply(stopped)
                }),
                answer(|_| {
                    Err(ProtocolError::new(
                        ErrorCode::NotFound,
                        "model job was not found",
                    ))
                }),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker.model_jobs(ModelJobs::Check).await;
        model_updates(&mut rx);
        worker.model_jobs(ModelJobs::Cancel(id)).await;
        let ModelJobsUpdate::Job(job) = next_model_update(&mut rx).await else {
            panic!("expected the stopped job");
        };
        assert_eq!(job.phase, ModelJobPhase::Cancelled);
        let requests = drain_requests(&mut seen);
        assert_eq!(
            requests
                .iter()
                .map(|(connection, _)| *connection)
                .collect::<Vec<_>>(),
            [0, 1]
        );

        worker.model_jobs(ModelJobs::Cancel(id)).await;
        let ModelJobsUpdate::CancelFailed { job, reason, away } = next_model_update(&mut rx).await
        else {
            panic!("expected why the stop failed");
        };
        assert_eq!(job, id);
        assert!(
            reason.starts_with("The install did not stop: ")
                && reason.ends_with(". Choose Stop, then Yes to try again."),
            "{reason}"
        );
        assert!(!away);
    })
    .await
    .unwrap();
}

/// An install that was forgotten before the service answered is not sent
/// again.
#[tokio::test]
async fn a_forgotten_install_is_not_sent_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (directory, paths, listener) = fixture();
        // No service listens.
        drop(listener);
        std::fs::remove_file(paths.socket()).unwrap();
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        };
        let (mut worker, mut rx) = model_worker(paths);
        worker
            .model_jobs(ModelJobs::Install(request.clone(), None))
            .await;
        let updates = model_updates(&mut rx);
        assert!(
            matches!(
                updates.as_slice(),
                [ModelJobsUpdate::Away(Some(state))]
                    if state.starts_with("The Quip service is not running; the install starts")
            ),
            "{updates:?}"
        );
        worker.model_jobs(ModelJobs::Forget(request)).await;
        worker.poll_model_jobs().await;
        assert_eq!(model_updates(&mut rx), []);
        drop(directory);
    })
    .await
    .unwrap();
}

/// The tick reads a followed job even while the chat's refresh fails, as it
/// does while the service is away: the screen says what that means for the
/// download, once, and the worker keeps trying at the job's pace.
#[tokio::test]
async fn a_followed_job_says_the_service_is_away_while_the_chat_cannot_refresh() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let running = job("qwen4-standard", ModelJobPhase::Downloading, 1_000);
        let mut seen = serve_models(
            listener,
            vec![expect_jobs(None, jobs_reply(1, vec![running.clone()]))],
        );
        let (mut worker, mut rx) = model_worker(paths.clone());
        worker.model_jobs(ModelJobs::Check).await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Jobs(vec![running])]
        );

        // The service goes away under an open chat, whose refresh fails.
        std::fs::remove_file(paths.socket()).unwrap();
        worker.client = None;
        worker.attached = Some(session().0);
        tokio::time::sleep(AFTER_SLOW).await;
        assert!(worker.tick().await.is_err());
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Away(Some(
                "The Quip service is not running; the download continues when it starts again \
                 (quip start)."
                    .into()
            ))]
        );
        // The same state is not said twice.
        tokio::time::sleep(AFTER_SLOW).await;
        assert!(worker.tick().await.is_err());
        assert_eq!(model_updates(&mut rx), []);
        assert_eq!(drain_requests(&mut seen).len(), 1);
    })
    .await
    .unwrap();
}

/// An install that waits for the service is sent again from the tick while
/// the chat's refresh fails, says again when the service goes from
/// restarting to stopped, and fails once it has waited two minutes.
#[tokio::test]
async fn an_install_waiting_for_the_service_ends_while_the_chat_cannot_refresh() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        };
        let draining = Err(ProtocolError::new(
            ErrorCode::Busy,
            SHUTDOWN_ADMISSION_CLOSED,
        ));
        let mut seen = serve_models(listener, vec![expect_install(&request, draining)]);
        let (mut worker, mut rx) = model_worker(paths.clone());
        worker
            .model_jobs(ModelJobs::Install(request.clone(), None))
            .await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Away(Some(
                "The Quip service is restarting; the install starts when it is back.".into()
            ))]
        );

        // The draining service stops, under an open chat.
        std::fs::remove_file(paths.socket()).unwrap();
        worker.client = None;
        worker.attached = Some(session().0);
        worker.model_jobs.age_pending(Duration::from_secs(1));
        assert!(worker.tick().await.is_err());
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Away(Some(
                "The Quip service is not running; the install starts when it starts again (quip \
                 start)."
                    .into()
            ))]
        );

        // Two minutes on, the install gives up and says what to do.
        worker.model_jobs.age_pending(Duration::from_secs(120));
        assert!(worker.tick().await.is_err());
        let updates = model_updates(&mut rx);
        assert!(
            matches!(
                updates.as_slice(),
                [ModelJobsUpdate::InstallFailed { command_id, reason }]
                    if *command_id == request.command_id
                        && reason.contains("check /model for the qwen4-standard install before trying again")
            ),
            "{updates:?}"
        );
        // Nothing is sent again.
        worker.model_jobs.age_pending(Duration::from_secs(1));
        let _ = worker.tick().await;
        assert_eq!(model_updates(&mut rx), []);
        assert_eq!(drain_requests(&mut seen).len(), 1);
    })
    .await
    .unwrap();
}

/// Each install waits on its own: a second model's does not replace the
/// first's, and each is answered with its job.
#[tokio::test]
async fn installs_of_two_models_wait_on_their_own() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let first = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        };
        let second = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-abliterated".into(),
        };
        let draining = || {
            Err(ProtocolError::new(
                ErrorCode::Busy,
                SHUTDOWN_ADMISSION_CLOSED,
            ))
        };
        let standard = job("qwen4-standard", ModelJobPhase::Queued, 0);
        let abliterated = job("qwen4-abliterated", ModelJobPhase::Queued, 0);
        let mut seen = serve_models(
            listener,
            vec![
                expect_install(&first, draining()),
                expect_install(&second, draining()),
                expect_install(&first, job_reply(standard.clone())),
                expect_install(&second, job_reply(abliterated.clone())),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker
            .model_jobs(ModelJobs::Install(first.clone(), None))
            .await;
        worker
            .model_jobs(ModelJobs::Install(second.clone(), None))
            .await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Away(Some(
                "The Quip service is restarting; the install starts when it is back.".into()
            ))]
        );
        worker.model_jobs.age_pending(Duration::from_secs(1));
        worker.poll_model_jobs().await;
        assert_eq!(
            model_updates(&mut rx),
            [
                ModelJobsUpdate::Away(None),
                ModelJobsUpdate::InstallJob(first.command_id, Box::new(standard)),
                ModelJobsUpdate::InstallJob(second.command_id, Box::new(abliterated)),
            ]
        );
        assert_eq!(drain_requests(&mut seen).len(), 4);
    })
    .await
    .unwrap();
}

/// An install forgotten after the service answered it stops the job it
/// started, on a connection of its own.
#[tokio::test]
async fn forgetting_an_answered_install_stops_its_job() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        };
        let queued = job("qwen4-standard", ModelJobPhase::Queued, 0);
        let stopped = ModelJob {
            phase: ModelJobPhase::Cancelled,
            ..queued.clone()
        };
        let id = queued.id;
        let mut seen = serve_models(
            listener,
            vec![
                expect_install(&request, job_reply(queued.clone())),
                expect_jobs(None, jobs_reply(1, vec![queued.clone()])),
                expect_origin(&request, job_reply(queued.clone())),
                answer(move |action| {
                    assert!(
                        matches!(
                            action,
                            ClientAction::Models(command)
                                if **command == ModelCommand::Cancel { job: id }
                        ),
                        "{action:?}"
                    );
                    job_reply(stopped)
                }),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker
            .model_jobs(ModelJobs::Install(request.clone(), None))
            .await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::InstallJob(
                request.command_id,
                Box::new(queued)
            )]
        );
        worker.model_jobs(ModelJobs::Forget(request)).await;
        worker.poll_model_jobs().await;
        assert!(matches!(
            next_model_update(&mut rx).await,
            ModelJobsUpdate::Jobs(_)
        ));
        let ModelJobsUpdate::Job(job) = next_model_update(&mut rx).await else {
            panic!("expected the stopped job");
        };
        assert_eq!(job.phase, ModelJobPhase::Cancelled);
        let connections: Vec<usize> = drain_requests(&mut seen)
            .into_iter()
            .map(|(connection, _)| connection)
            .collect();
        assert_eq!(connections, [0, 0, 0, 1]);
    })
    .await
    .unwrap();
}

/// An install forgotten after it was sent but before the service answered
/// may have started a job before losing the answer. Even if a retry is
/// refused while the daemon drains, the original receipt still counts.
#[tokio::test]
async fn forgetting_an_unanswered_install_stops_the_job_it_made() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        };
        let other = job("qwen4-abliterated", ModelJobPhase::Downloading, 1_000);
        let mut made = job("qwen4-standard", ModelJobPhase::Checking, 0);
        made.created_at = 1; // Service and terminal clocks need not agree.
        let id = made.id;
        let stopped = ModelJob {
            phase: ModelJobPhase::Cancelled,
            ..made.clone()
        };
        let mut seen = serve_models(
            listener,
            vec![
                expect_install(
                    &request,
                    Err(ProtocolError::new(
                        ErrorCode::Busy,
                        SHUTDOWN_ADMISSION_CLOSED,
                    )),
                ),
                expect_jobs(None, jobs_reply(3, vec![made.clone(), other.clone()])),
                expect_origin(&request, job_reply(made.clone())),
                answer(move |action| {
                    assert!(
                        matches!(
                            action,
                            ClientAction::Models(command)
                                if **command == ModelCommand::Cancel { job: id }
                        ),
                        "{action:?}"
                    );
                    job_reply(stopped)
                }),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker
            .model_jobs(ModelJobs::Install(request.clone(), None))
            .await;
        model_updates(&mut rx);
        worker.model_jobs(ModelJobs::Forget(request)).await;
        // The jobs are read for the forgotten install.
        assert!(worker.model_jobs.interval().is_some());
        worker.poll_model_jobs().await;
        assert_eq!(
            next_model_update(&mut rx).await,
            ModelJobsUpdate::Away(None)
        );
        assert_eq!(
            next_model_update(&mut rx).await,
            ModelJobsUpdate::Jobs(vec![made, other])
        );
        let ModelJobsUpdate::Job(job) = next_model_update(&mut rx).await else {
            panic!("expected the stopped job");
        };
        assert_eq!((job.id, job.phase), (id, ModelJobPhase::Cancelled));
        assert_eq!(drain_requests(&mut seen).len(), 4);
    })
    .await
    .unwrap();
}

/// An unavailable receipt, a different job or a shared install are
/// insufficient to stop another terminal's job, even with identical dates.
#[tokio::test]
async fn stop_never_guesses_which_terminal_started_a_download() {
    use quip_types::models::CASCADE_ID;
    for case in [
        "refused",
        "joined",
        "older",
        "replaced",
        "wrong model",
        "finished",
    ] {
        let (_directory, paths, listener) = fixture();
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: CASCADE_ID.into(),
        };
        let mut live = job(CASCADE_ID, ModelJobPhase::Downloading, 1_000);
        live.created_at = quip_runtime::now_ms();
        let initial = if case == "joined" {
            job_reply(live.clone())
        } else {
            Err(ProtocolError::new(
                ErrorCode::Busy,
                SHUTDOWN_ADMISSION_CLOSED,
            ))
        };
        let lookup = match case {
            "older" => unread(),
            "replaced" => job_reply(job(CASCADE_ID, ModelJobPhase::Queued, 0)),
            "wrong model" => job_reply(ModelJob {
                model: "qwen4-standard".into(),
                ..live.clone()
            }),
            "finished" => job_reply(ModelJob {
                phase: ModelJobPhase::Installed,
                ..live.clone()
            }),
            _ => Err(ProtocolError::new(
                ErrorCode::NotFound,
                "No matching receipt.",
            )),
        };
        let mut seen = serve_models(
            listener,
            vec![
                expect_install(&request, initial),
                expect_jobs(None, jobs_reply(1, vec![live.clone()])),
                expect_origin(&request, lookup),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker
            .model_jobs(ModelJobs::Install(request.clone(), None))
            .await;
        worker.model_jobs(ModelJobs::Forget(request)).await;
        worker.poll_model_jobs().await;
        let updates = model_updates(&mut rx);
        assert_eq!(
            updates.last(),
            Some(&ModelJobsUpdate::Jobs(vec![live])),
            "{case}"
        );
        assert!(!worker.model_jobs.has_controls(), "{case}");
        assert_eq!(drain_requests(&mut seen).len(), 3, "{case}");
    }
}

/// Reinstalling the same model supersedes this terminal's previous Stop.
#[tokio::test]
async fn an_unanswered_stop_cannot_cancel_a_replacement_install() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let first = ModelInstallRequest {
            command_id: CommandId::new(),
            model: "qwen4-standard".into(),
        };
        let second = ModelInstallRequest {
            command_id: CommandId::new(),
            model: first.model.clone(),
        };
        let mut queued = job(&first.model, ModelJobPhase::Queued, 0);
        queued.created_at = u64::MAX;
        let mut seen = serve_models(
            listener,
            vec![
                expect_install(
                    &first,
                    Err(ProtocolError::new(
                        ErrorCode::Busy,
                        SHUTDOWN_ADMISSION_CLOSED,
                    )),
                ),
                expect_install(&second, job_reply(queued.clone())),
                expect_jobs(None, jobs_reply(1, vec![queued.clone()])),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker
            .model_jobs(ModelJobs::Install(first.clone(), None))
            .await;
        assert!(matches!(
            model_updates(&mut rx).as_slice(),
            [ModelJobsUpdate::Away(Some(_))]
        ));
        worker.model_jobs(ModelJobs::Forget(first)).await;
        worker
            .model_jobs(ModelJobs::Install(second.clone(), None))
            .await;
        assert_eq!(
            model_updates(&mut rx),
            [
                ModelJobsUpdate::Away(None),
                ModelJobsUpdate::InstallJob(second.command_id, Box::new(queued.clone())),
            ]
        );
        worker.poll_model_jobs().await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Jobs(vec![queued])]
        );
        assert!(!worker.model_jobs.has_controls());
        assert_eq!(drain_requests(&mut seen).len(), 3);
    })
    .await
    .unwrap();
}

/// A new connection's read that the service refuses, for a reason other
/// than its age, is not tried again at every tick.
#[tokio::test]
async fn a_refused_read_after_a_reconnect_waits_for_its_turn() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let _seen = serve_models(
            listener,
            vec![
                expect_jobs(None, jobs_reply(1, Vec::new())),
                expect_jobs(
                    None,
                    Err(ProtocolError::new(
                        ErrorCode::Internal,
                        "the jobs are unreadable",
                    )),
                ),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker.model_jobs(ModelJobs::Check).await;
        worker.model_jobs.reconnected();
        assert_eq!(worker.model_jobs.interval(), Some(Duration::ZERO));
        worker.poll_model_jobs().await;
        assert_eq!(worker.model_jobs.interval(), Some(Duration::from_secs(30)));
        assert_eq!(model_updates(&mut rx), [ModelJobsUpdate::Jobs(Vec::new())]);
    })
    .await
    .unwrap();
}

/// A paused job is read once a second on screen and at the idle pace in
/// the background. A resume answers on the worker's connection with the job
/// queued again, which is followed; a service from before pausing refuses
/// it unread, which is a note on the screen, not an error.
#[tokio::test]
async fn a_paused_job_is_read_slowly_and_a_resume_queues_it() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let paused = job("qwen4-standard", ModelJobPhase::Paused, 1_000);
        let queued = ModelJob {
            phase: ModelJobPhase::Queued,
            ..paused.clone()
        };
        let id = paused.id;
        let resume = move |reply: Result<ServerResult, ProtocolError>| {
            answer(move |action| {
                assert!(
                    matches!(
                        action,
                        ClientAction::Models(command)
                            if **command == ModelCommand::Resume { job: id }
                    ),
                    "{action:?}"
                );
                reply
            })
        };
        let mut seen = serve_models(
            listener,
            vec![
                expect_jobs(None, jobs_reply(1, vec![paused.clone()])),
                resume(Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "the daemon cannot read this request: unknown variant `resume`",
                ))),
                resume(job_reply(queued.clone())),
            ],
        );
        let (mut worker, mut rx) = model_worker(paths);
        worker.model_jobs(ModelJobs::Check).await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Jobs(vec![paused])]
        );
        assert_eq!(worker.model_jobs.interval(), Some(Duration::from_secs(30)));

        worker.model_jobs(ModelJobs::Watch(true)).await;
        assert_eq!(worker.model_jobs.interval(), Some(Duration::from_secs(1)));
        worker.model_jobs(ModelJobs::Watch(false)).await;
        assert_eq!(worker.model_jobs.interval(), Some(Duration::from_secs(30)));

        worker.model_jobs(ModelJobs::Resume(id)).await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::ResumeFailed {
                job: id,
                reason: older_pause_note(),
                away: false,
            }]
        );
        worker.model_jobs(ModelJobs::Resume(id)).await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Job(Box::new(queued))]
        );
        assert_eq!(worker.model_jobs.interval(), Some(Duration::from_secs(1)));
        let requests = drain_requests(&mut seen);
        assert!(
            requests.iter().all(|(connection, _)| *connection == 0),
            "{requests:?}"
        );
    })
    .await
    .unwrap();
}

#[path = "models_removal_tests.rs"]
mod removal;
