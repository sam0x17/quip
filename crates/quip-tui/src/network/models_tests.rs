use super::*;
use quip_types::models::{older_build_state, older_service_state};

type Answer = Box<dyn FnOnce(&ClientAction) -> Result<ServerResult, ProtocolError> + Send>;

fn answer(
    reply: impl FnOnce(&ClientAction) -> Result<ServerResult, ProtocolError> + Send + 'static,
) -> Answer {
    Box::new(reply)
}

/// A service that answers the requests of every connection, in the order
/// they arrive, from `answers`, and reports each request with the number
/// of its connection. A request with no answer left closes its connection.
fn serve_models(listener: UnixListener, answers: Vec<Answer>) -> Seen {
    let (seen, requests) = mpsc::unbounded_channel();
    let answers = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::from(answers)));
    tokio::spawn(async move {
        for connection in 0usize.. {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let (seen, answers) = (seen.clone(), answers.clone());
            tokio::spawn(async move {
                let mut stream = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let request: ClientRequest = serde_json::from_str(&line).unwrap();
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

async fn next_model_update(rx: &mut mpsc::Receiver<Update>) -> ModelJobsUpdate {
    loop {
        if let Update::ModelJobs(update) = rx.recv().await.expect("an update") {
            return update;
        }
    }
}

/// A read lists the jobs; a read of the same revision is answered
/// `unchanged` and says nothing. A running job is read again once a second,
/// four times as often while a progress screen shows, and not at all once
/// every job has finished.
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
        assert_eq!(worker.model_jobs.interval(), None);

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
/// state for the app, naming the model an install asked for, and no more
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
                state: older_service_state(None),
                requested: false,
            }]
        );
        assert_eq!(worker.model_jobs.interval(), None);

        worker.model_jobs(ModelJobs::Install(request.clone())).await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Older {
                state: older_service_state(Some("qwen4-standard")),
                requested: true,
            }]
        );
        // Nothing is sent again.
        worker.poll_model_jobs().await;

        // A build older than this client may have model jobs, so its
        // state names only the older build.
        worker.model_jobs(ModelJobs::Install(request.clone())).await;
        assert_eq!(
            model_updates(&mut rx),
            [ModelJobsUpdate::Older {
                state: older_build_state(Some("qwen4-standard")),
                requested: true,
            }]
        );
        assert_eq!(drain_requests(&mut seen).len(), 3);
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
        worker.model_jobs(ModelJobs::Install(request.clone())).await;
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
                ModelJobsUpdate::Job(Box::new(queued.clone())),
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
        let ModelJobsUpdate::CancelFailed(reason) = next_model_update(&mut rx).await else {
            panic!("expected why the stop failed");
        };
        assert!(
            reason.starts_with("The download did not stop: ")
                && reason.ends_with(". Esc and Yes try again."),
            "{reason}"
        );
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
        worker.model_jobs(ModelJobs::Install(request.clone())).await;
        let updates = model_updates(&mut rx);
        assert!(
            matches!(
                updates.as_slice(),
                [ModelJobsUpdate::Away(Some(state))]
                    if state.starts_with("The Quip service is not running; the install starts")
            ),
            "{updates:?}"
        );
        worker
            .model_jobs(ModelJobs::Forget(request.command_id))
            .await;
        worker.poll_model_jobs().await;
        assert_eq!(model_updates(&mut rx), []);
        drop(directory);
    })
    .await
    .unwrap();
}
