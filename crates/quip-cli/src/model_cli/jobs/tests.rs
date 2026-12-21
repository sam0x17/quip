use super::*;
use crate::{Action, Arguments};
use clap::Parser;
use quip_runtime::NEWER_DAEMON_HINT;
use quip_types::SHUTDOWN_ADMISSION_CLOSED;
use quip_types::{ModelJobFailure, ModelJobId, ModelJobList, ModelJobProgress};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

const ID: &str = "01938a3e-9a4b-7cc0-8000-0000000000aa";
const UNREADABLE: &str = "the daemon cannot read this request (unknown variant `models`); if Quip \
                          was updated, run `quip restart` so the daemon matches this client";
/// A protocol-12 service's answer to a client of a later protocol: older,
/// yet it may have model installs.
const MISMATCH: &str = "protocol 14 is unsupported; daemon uses 12; upgrade client/daemon \
                        together; the daemon is older than this client: if Quip was updated, run \
                        `quip restart`";

#[test]
fn a_published_update_keeps_job_history_but_cannot_start_a_foreground_download() {
    let root = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    std::fs::create_dir_all(paths.config.join("service")).unwrap();
    std::fs::write(
        paths.config.join("service/update.json"),
        r#"{"phase":{"drain":{"step":"published"}}}"#,
    )
    .unwrap();
    let service = Service::new(&paths);
    let Unanswered::Failed(error) = service.gone(&ModelCommand::Install(request())) else {
        panic!("a published update requires activation");
    };
    assert!(error.to_string().contains("awaiting activation"));
    let Unanswered::Failed(error) = service.gone(&ModelCommand::Remove {
        model: "qwen4-standard".into(),
        keep_files: false,
    }) else {
        panic!("a pending activation must also be visible after a lost removal reply");
    };
    assert!(error.to_string().contains("awaiting activation"));
    assert!(matches!(
        service.gone(&ModelCommand::Jobs {
            since_revision: None
        }),
        Unanswered::Gone { coming_back: false }
    ));
}

/// A service that answers from a script and counts the requests.
struct Fake {
    replies: VecDeque<std::result::Result<ModelReply, Unanswered>>,
    sent: Vec<ModelCommand>,
    asked: Arc<AtomicUsize>,
}

impl Fake {
    fn new(replies: impl IntoIterator<Item = std::result::Result<ModelReply, Unanswered>>) -> Self {
        Self {
            replies: replies.into_iter().collect(),
            sent: Vec::new(),
            asked: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl JobService for Fake {
    async fn request(
        &mut self,
        command: ModelCommand,
    ) -> std::result::Result<ModelReply, Unanswered> {
        self.sent.push(command);
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.replies.pop_front().expect("a scripted reply")
    }
}

/// Time that moves only when the follower sleeps.
struct FakeClock(Duration);

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        self.0
    }

    async fn sleep(&mut self, duration: Duration) {
        self.0 += duration;
    }
}

/// Ctrl-C once the service has been asked `at` times.
struct InterruptAt {
    asked: Arc<AtomicUsize>,
    at: usize,
}

impl Interrupts for InterruptAt {
    async fn next(&mut self) {
        if self.asked.load(Ordering::SeqCst) < self.at {
            std::future::pending::<()>().await;
        }
    }
}

fn never(fake: &Fake) -> InterruptAt {
    InterruptAt {
        asked: Arc::clone(&fake.asked),
        at: usize::MAX,
    }
}

fn job(phase: ModelJobPhase, message: &str, present: u64) -> ModelJob {
    ModelJob {
        id: ID.parse().unwrap(),
        model: "qwen4-standard".into(),
        name: "Qwen4 35B A3B Standard".into(),
        phase,
        message: message.into(),
        next_step: None,
        failure: None,
        progress: ModelJobProgress {
            total_bytes: 1_000_000,
            present_bytes: present,
            total_files: 2,
            ..ModelJobProgress::default()
        },
        destination: None,
        created_at: 1,
        updated_at: 1,
    }
}

fn reply(job: ModelJob) -> std::result::Result<ModelReply, Unanswered> {
    Ok(ModelReply::Job(Box::new(job)))
}

fn installed() -> ModelJob {
    ModelJob {
        next_step: Some(
            "To use it for all agents, choose it in /settings on the Model row.".into(),
        ),
        ..job(
            ModelJobPhase::Installed,
            "Qwen4 35B A3B Standard is installed in /models/qwen4-standard.",
            1_000_000,
        )
    }
}

fn request() -> ModelInstallRequest {
    ModelInstallRequest {
        command_id: CommandId::new(),
        model: "qwen4-standard".into(),
    }
}

fn entry() -> &'static CatalogEntry {
    catalog_entry("qwen4-standard").unwrap()
}

fn draining() -> std::result::Result<ModelReply, Unanswered> {
    match lost(RuntimeError::Remote(ProtocolError::new(
        ErrorCode::Busy,
        SHUTDOWN_ADMISSION_CLOSED,
    ))) {
        Lost::Draining => Err(Unanswered::Gone { coming_back: true }),
        _ => panic!("a draining service is restarting"),
    }
}

fn exit_code(error: &(dyn Error + 'static)) -> ExitCode {
    error
        .downcast_ref::<CliExit>()
        .unwrap_or_else(|| panic!("expected an exit, got {error}"))
        .code()
}

#[test]
fn the_job_commands_parse() {
    let parsed = |args: &[&str]| -> ModelAction {
        match Arguments::try_parse_from(args).unwrap().command {
            Some(Action::Model {
                command: Some(command),
                ..
            }) => command,
            _ => panic!("expected a model command"),
        }
    };
    let ModelAction::Install(install) = parsed(&[
        "quip",
        "model",
        "install",
        "qwen4-standard",
        "--detach",
        "--destination",
        "/models/here",
    ]) else {
        panic!("expected an install");
    };
    assert_eq!(install.model, "qwen4-standard");
    assert!(install.detach);
    assert_eq!(
        install.destination.as_deref(),
        Some("/models/here".as_ref())
    );
    // Any ID parses, so an unknown one exits 7 rather than as a usage error.
    assert!(matches!(
        parsed(&["quip", "model", "install", "qwen9"]),
        ModelAction::Install(_)
    ));
    let ModelAction::Jobs(listing) = parsed(&["quip", "model", "jobs", "--json"]) else {
        panic!("expected the jobs");
    };
    assert!(listing.json);
    let ModelAction::Cancel(cancel) = parsed(&["quip", "model", "cancel", "01938a3e"]) else {
        panic!("expected a cancel");
    };
    assert_eq!(cancel.job, "01938a3e");
    let ModelAction::Pause(pause) = parsed(&["quip", "model", "pause", "qwen4-standard"]) else {
        panic!("expected a pause");
    };
    assert_eq!(pause.job, "qwen4-standard");
    let ModelAction::Resume(resume) = parsed(&["quip", "model", "resume", "00aa"]) else {
        panic!("expected a resume");
    };
    assert_eq!(resume.job, "00aa");
    for action in ["install", "jobs", "cancel", "pause", "resume"] {
        let mut args = vec!["quip", "model", action];
        if action != "jobs" {
            args.push("qwen4-standard");
        }
        assert!(parsed(&args).uses_service(), "{action}");
    }
    assert!(!parsed(&["quip", "model", "list"]).uses_service());
}

#[tokio::test]
async fn following_shows_each_new_message_once_and_ends_with_the_job() {
    let downloading = "Downloading Qwen4 35B A3B Standard from Hugging Face.";
    let verifying = "Verifying Qwen4 35B A3B Standard's files against their pinned SHA-256.";
    let mut fake = Fake::new([
        reply(job(ModelJobPhase::Checking, "Checking the files.", 0)),
        reply(job(ModelJobPhase::Downloading, downloading, 400_000)),
        reply(job(ModelJobPhase::Downloading, downloading, 800_000)),
        reply(job(ModelJobPhase::Verifying, verifying, 1_000_000)),
        reply(installed()),
    ]);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let interrupts = never(&fake);
    let followed = follow(
        &mut fake,
        job(ModelJobPhase::Queued, "Starting.", 0),
        &mut Screen::captured(Arc::clone(&lines)),
        FakeClock(Duration::ZERO),
        interrupts,
    )
    .await
    .unwrap();
    let Followed::Ended(ended) = &followed else {
        panic!("expected the end, got {followed:?}");
    };
    assert_eq!(ended.phase, ModelJobPhase::Installed);
    assert!(
        fake.sent
            .iter()
            .all(|command| matches!(command, ModelCommand::Job { .. }))
    );
    let lines = lines.lock().unwrap().clone();
    let messages: Vec<&String> = lines
        .iter()
        .filter(|line| !line.starts_with("Download ") && !line.starts_with("Verify "))
        .collect();
    assert_eq!(
        messages,
        [
            "Starting.",
            "Checking the files.",
            downloading,
            verifying,
            installed().message.as_str()
        ],
        "{lines:#?}"
    );
    assert!(
        lines.iter().any(|line| line.starts_with("Download ")),
        "the download progress shows: {lines:#?}"
    );
    let (code, text) = report(&followed);
    assert_eq!(code, ExitCode::Ok);
    assert_eq!(
        text,
        "Qwen4 35B A3B Standard is installed in /models/qwen4-standard.\nTo use it for all \
         agents, choose it in /settings on the Model row."
    );
}

#[tokio::test]
async fn ctrl_c_stops_following_and_leaves_the_job_running() {
    let downloading = job(ModelJobPhase::Downloading, "Downloading.", 1000);
    let mut fake = Fake::new((0..5).map(|_| reply(downloading.clone())));
    let interrupts = InterruptAt {
        asked: Arc::clone(&fake.asked),
        at: 2,
    };
    let followed = follow(
        &mut fake,
        downloading.clone(),
        &mut Screen::captured(Arc::default()),
        FakeClock(Duration::ZERO),
        interrupts,
    )
    .await
    .unwrap();
    assert!(matches!(followed, Followed::Detached(_)), "{followed:?}");
    assert_eq!(fake.sent.len(), 2);
    assert!(
        fake.sent
            .iter()
            .all(|command| !matches!(command, ModelCommand::Cancel { .. })),
        "the job is not cancelled"
    );
    let (code, text) = report(&followed);
    assert_eq!(code, ExitCode::CtrlC);
    assert_eq!(code.code(), 130);
    assert!(text.contains("keeps running"), "{text}");
    assert!(text.contains("quip model jobs"), "{text}");
    assert!(text.contains(&format!("quip model cancel {ID}")), "{text}");
}

/// A service that takes a request and never answers.
struct Hung;

impl JobService for Hung {
    async fn request(
        &mut self,
        _command: ModelCommand,
    ) -> std::result::Result<ModelReply, Unanswered> {
        std::future::pending().await
    }
}

/// Ctrl-C a moment after each wait starts, in real time.
struct Soon;

impl Interrupts for Soon {
    async fn next(&mut self) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Ctrl-C detaches while a request waits for a service that took it and
/// answers nothing.
#[tokio::test]
async fn ctrl_c_detaches_while_a_request_waits_for_its_answer() {
    let downloading = job(ModelJobPhase::Downloading, "Downloading.", 1000);
    let followed = tokio::time::timeout(
        Duration::from_secs(5),
        follow(
            &mut Hung,
            downloading,
            &mut Screen::captured(Arc::default()),
            FakeClock(Duration::ZERO),
            Soon,
        ),
    )
    .await
    .expect("Ctrl-C ends the wait")
    .unwrap();
    assert!(matches!(followed, Followed::Detached(_)), "{followed:?}");
}

/// A service that takes a request and answers nothing in time counts as
/// one that is restarting, and the next request connects again.
#[tokio::test]
async fn a_service_that_does_not_answer_in_time_is_waited_for() {
    // A short private path, as a socket's must be.
    let directory = tempfile::Builder::new()
        .prefix("quip-jobs-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(
        directory.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let paths = RuntimePaths::new(directory.path(), directory.path().join("config")).unwrap();
    let listener = tokio::net::UnixListener::bind(paths.socket()).unwrap();
    let held = tokio::spawn(async move {
        let mut connections = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            connections.push(socket);
        }
    });
    let mut service = Service {
        wait: Duration::from_millis(100),
        ..Service::new(&paths)
    };
    let answer = service
        .request(ModelCommand::Jobs {
            since_revision: None,
        })
        .await;
    assert!(
        matches!(answer, Err(Unanswered::Gone { coming_back: true })),
        "{}",
        match answer {
            Ok(reply) => format!("{reply:?}"),
            Err(Unanswered::Gone { coming_back }) => format!("gone, coming back {coming_back}"),
            Err(Unanswered::Refused(error)) => error.message,
            Err(Unanswered::Failed(error)) => error.to_string(),
        }
    );
    assert!(service.client.is_none());
    let listing = listing_jobs_from(&mut service, &paths).await;
    assert!(matches!(listing.source, JobSource::Unanswered(_)));
    held.abort();
}

#[tokio::test]
async fn a_restarting_service_is_a_state_and_following_resumes_when_it_is_back() {
    let gone = || Err(Unanswered::Gone { coming_back: true });
    let mut fake = Fake::new([gone(), gone(), gone(), reply(installed())]);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let interrupts = never(&fake);
    let followed = follow(
        &mut fake,
        job(ModelJobPhase::Queued, "Starting.", 0),
        &mut Screen::captured(Arc::clone(&lines)),
        FakeClock(Duration::ZERO),
        interrupts,
    )
    .await
    .unwrap();
    assert!(matches!(followed, Followed::Ended(_)), "{followed:?}");
    let lines = lines.lock().unwrap().clone();
    assert_eq!(
        lines,
        ["Starting.", RESTARTING, BACK, installed().message.as_str()]
    );
}

#[tokio::test]
async fn a_service_that_does_not_come_back_ends_following_with_where_the_job_is() {
    let mut fake = Fake::new((0..100).map(|_| Err(Unanswered::Gone { coming_back: false })));
    let interrupts = never(&fake);
    let followed = follow(
        &mut fake,
        job(ModelJobPhase::Downloading, "Downloading.", 10),
        &mut Screen::captured(Arc::default()),
        FakeClock(Duration::ZERO),
        interrupts,
    )
    .await
    .unwrap();
    assert!(matches!(followed, Followed::ServiceGone(_)), "{followed:?}");
    // Polled for the grace period, not for a restart's.
    assert_eq!(
        fake.sent.len() as u128,
        GONE_WAIT.as_millis() / POLL.as_millis() + 1
    );
    let (code, text) = report(&followed);
    assert_eq!(code, ExitCode::Unreachable);
    assert!(text.contains("continues when it starts again"), "{text}");
}

/// Start `request` on `fake` with a fake clock, and the lines it showed.
async fn started(fake: &mut Fake, request: &ModelInstallRequest) -> (Result<Started>, Vec<String>) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let result = start(
        fake,
        request,
        &mut Screen::captured(Arc::clone(&lines)),
        FakeClock(Duration::ZERO),
    )
    .await;
    let lines = lines.lock().unwrap().clone();
    (result, lines)
}

#[tokio::test]
async fn an_older_service_is_a_state_and_other_refusals_keep_their_codes() {
    let request = request();
    let mut older = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::InvalidRequest,
        UNREADABLE,
    )))]);
    let error = started(&mut older, &request).await.0.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);
    assert_eq!(
        error.to_string(),
        older_service_state(Some("qwen4-standard"))
    );

    // An older protocol says only that the build is older.
    let mut mismatch = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::VersionMismatch,
        MISMATCH,
    )))]);
    let error = started(&mut mismatch, &request).await.0.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);
    assert_eq!(error.to_string(), older_build_state(Some("qwen4-standard")));

    // A newer one cannot be helped by a restart: its own words stay.
    let newer = format!(
        "protocol 14 is unsupported; daemon uses 15; upgrade client/daemon together\
         {NEWER_DAEMON_HINT}"
    );
    let mut newer_service = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::VersionMismatch,
        newer.clone(),
    )))]);
    let error = started(&mut newer_service, &request).await.0.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);
    assert_eq!(error.to_string(), newer);

    let mut refusing = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::NotFound,
        "qwen4-standard is not a curated model; quip model available lists them",
    )))]);
    let error = started(&mut refusing, &request).await.0.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::NotFound);

    // No service: the caller downloads in this terminal instead, at once.
    let mut absent = Fake::new([Err(Unanswered::Gone { coming_back: false })]);
    let (result, lines) = started(&mut absent, &request).await;
    assert!(
        matches!(result.unwrap(), Started::NoService { waited: false }),
        "{lines:?}"
    );
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(absent.sent.len(), 1);

    let mut running = Fake::new([reply(job(ModelJobPhase::Queued, "Starting.", 0))]);
    let Started::Job(job) = started(&mut running, &request).await.0.unwrap() else {
        panic!("expected the job");
    };
    assert_eq!(job.phase, ModelJobPhase::Queued);
    assert_eq!(running.sent, [ModelCommand::Install(request)]);
}

/// A service that drains for an update or restart, or that its manager is
/// starting again, is a state: the same request goes to the service that
/// comes back, which a second terminal download would only race.
#[tokio::test]
async fn an_install_waits_for_a_restarting_service_and_sends_the_same_request_again() {
    let request = request();
    let mut fake = Fake::new([
        draining(),
        Err(Unanswered::Gone { coming_back: true }),
        Err(Unanswered::Gone { coming_back: true }),
        reply(job(ModelJobPhase::Queued, "Starting.", 0)),
    ]);
    let (result, lines) = started(&mut fake, &request).await;
    let Started::Job(job) = result.unwrap() else {
        panic!("expected the job: {lines:?}");
    };
    assert_eq!(job.id.to_string(), ID);
    assert_eq!(lines, [RESTARTING_BEFORE_START, BACK]);
    assert_eq!(fake.sent.len(), 4);
    assert!(
        fake.sent
            .iter()
            .all(|sent| *sent == ModelCommand::Install(request.clone())),
        "the same command ID each time: {:?}",
        fake.sent
    );

    // One that does not come back in time leaves the terminal download.
    let mut gone = Fake::new((0..1000).map(|_| draining()));
    let (result, lines) = started(&mut gone, &request).await;
    assert!(matches!(
        result.unwrap(),
        Started::NoService { waited: true }
    ));
    assert_eq!(lines, [RESTARTING_BEFORE_START]);
    assert_eq!(
        gone.sent.len() as u128,
        RESTART_WAIT.as_millis() / POLL.as_millis() + 1
    );
}

#[tokio::test]
async fn a_timed_out_drain_never_falls_back_to_a_foreground_install() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    fs::create_dir_all(paths.config.join("service")).unwrap();
    fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o700)).unwrap();
    let marker = paths.config.join("service/update.json");
    let registration = serde_json::json!({
        "executable": "/quip", "contents": "", "digest": "", "installed": true,
        "enabled": true, "inhibited": true,
    });
    let mut update = serde_json::json!({
        "version": 1, "restart": false, "candidate": registration,
        "before": {
            "application": "quip", "version": 1, "generation": 1, "current": registration,
            "identity": {
                "service_id": "quip", "platform": "systemd", "uid": 1000,
                "state": paths.state, "config": paths.config, "home": "/", "registration": "/unit"
            }
        },
        "phase": {"drain": {
            "approval": ID, "sha256": "", "install_path": "/quip", "source": "/candidate",
            "directory": [1,2], "entry": [1,2,3,4], "instance": ID,
            "settings": {"revision": 1, "digest": ""}
        }}
    });
    let service = Service::new(&paths);
    for step in [
        "install",
        "unpinning",
        "starting",
        "recovering",
        "cancelling",
    ] {
        update["phase"]["drain"]["step"] = step.into();
        fs::write(&marker, update.to_string()).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        let install = request();
        let Unanswered::Gone { coming_back } =
            service.gone(&ModelCommand::Install(install.clone()))
        else {
            panic!("a stalled {step} should wait for a restart");
        };
        let mut fake = Fake::new((0..1000).map(|_| Err(Unanswered::Gone { coming_back })));
        let Started::NoService { waited } = started(&mut fake, &install).await.0.unwrap() else {
            panic!("the service never returned");
        };
        assert!(waited);
        // A job that requested a terminal transfer before the update
        // must check the same reservation when the user accepts.
        use quip_tui::settings::{DownloadFailure, SaveControl, TerminalDownload};
        let (control, _) = SaveControl::new();
        let error = crate::settings_tui::SettingsSource
            .download(
                &paths,
                "qwen4-standard",
                &paths.config.join("models/qwen4-standard"),
                control,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, DownloadFailure::Failed(why) if why.contains("drained update is pending")),
            "{step}: {error:?}"
        );
        for detach in [false, true] {
            let error = without_service(&paths, waited, detach, entry()).unwrap_err();
            assert_eq!(error.code(), ExitCode::Unreachable);
            assert!(
                error.to_string().contains("drained update is pending"),
                "{error}"
            );
        }
    }
    update["phase"] = "applying".into();
    fs::write(&marker, update.to_string()).unwrap();
    assert!(without_service(&paths, true, false, entry()).is_ok());
    fs::write(&marker, "{").unwrap();
    let error = without_service(&paths, false, false, entry()).unwrap_err();
    assert!(error.to_string().contains("quip doctor"), "{error}");
}

#[test]
fn without_a_service_an_install_downloads_here_unless_it_was_to_run_in_the_background() {
    let root = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    assert_eq!(
        without_service(&paths, false, false, entry()).unwrap(),
        format!(
            "No Quip service is running, so {} downloads in this terminal.",
            model_name(entry())
        )
    );
    assert!(
        without_service(&paths, true, false, entry())
            .unwrap()
            .starts_with("The Quip service did not come back, so ")
    );
    let detached = without_service(&paths, false, true, entry()).unwrap_err();
    assert_eq!(detached.code(), ExitCode::Unreachable);
    let text = detached.to_string();
    assert!(text.contains("nothing can install"), "{text}");
    assert!(text.contains("quip start"), "{text}");
    assert!(
        text.contains("quip model download qwen4-standard"),
        "{text}"
    );
}

/// Only a dropped connection or a draining service mean the service is
/// going. An answer this quip cannot read, as a later build's, says to
/// restart; it is not a missing service, which would download here too.
#[test]
fn only_a_dropped_connection_or_a_drain_count_as_the_service_going() {
    let dropped = RuntimeError::Io(io::Error::from(io::ErrorKind::UnexpectedEof));
    assert!(matches!(lost(dropped), Lost::Dropped));
    assert!(matches!(
        lost(RuntimeError::Remote(ProtocolError::new(
            ErrorCode::Busy,
            format!("{SHUTDOWN_ADMISSION_CLOSED}; the Quip service is stopping"),
        ))),
        Lost::Draining
    ));
    let busy = lost(RuntimeError::Remote(ProtocolError::new(
        ErrorCode::Busy,
        "a capacity probe holds new work",
    )));
    assert!(matches!(
        busy,
        Lost::Answered(Unanswered::Refused(ProtocolError {
            code: ErrorCode::Busy,
            ..
        }))
    ));
    let unreadable = serde_json::from_str::<ModelReply>(r#"{"type":"later","data":{}}"#)
        .map_err(RuntimeError::from)
        .unwrap_err();
    let Lost::Answered(Unanswered::Failed(error)) = lost(unreadable) else {
        panic!("an unreadable answer is a failure");
    };
    let text = error.to_string();
    assert!(
        text.contains("cannot read the Quip service's answer"),
        "{text}"
    );
    assert!(text.contains("quip restart"), "{text}");
}

#[test]
fn a_held_lock_names_the_service_job_that_holds_it() {
    let downloading = job(ModelJobPhase::Downloading, "Downloading.", 400_000);
    let held = lock_held(Some(&downloading), entry());
    assert_eq!(held.code(), ExitCode::Blocked);
    assert_eq!(
        held.to_string(),
        format!(
            "The Quip service is installing {} as model job {ID} (downloading, 400.0 kB of \
             1.0 MB); quip model install qwen4-standard follows it, and quip model cancel {ID} \
             stops it and keeps its files.",
            model_name(entry())
        )
    );
    let other = lock_held(None, entry());
    assert_eq!(other.code(), ExitCode::Blocked);
    assert!(
        other
            .to_string()
            .starts_with("Another Quip process is downloading "),
        "{other}"
    );
}

#[tokio::test]
async fn only_a_job_that_holds_the_lock_is_named() {
    let list = |jobs: Vec<ModelJob>| Ok(ModelReply::Jobs(ModelJobList { revision: 1, jobs }));
    let other_model = ModelJob {
        model: "qwen4-abliterated".into(),
        ..job(ModelJobPhase::Downloading, "Downloading.", 10)
    };
    let queued = job(ModelJobPhase::Queued, "Waiting.", 10);
    let verifying = job(ModelJobPhase::Verifying, "Verifying.", 10);
    let mut fake = Fake::new([
        list(vec![other_model.clone(), queued.clone()]),
        list(vec![other_model, queued, verifying.clone()]),
        Err(Unanswered::Gone { coming_back: false }),
    ]);
    assert_eq!(installing(&mut fake, "qwen4-standard").await, None);
    assert_eq!(
        installing(&mut fake, "qwen4-standard").await,
        Some(verifying)
    );
    assert_eq!(installing(&mut fake, "qwen4-standard").await, None);
}

#[test]
fn end_states_have_the_shared_exit_codes() {
    let failed = |kind| ModelJob {
        failure: Some(ModelJobFailure {
            kind,
            resumable: true,
            needed_bytes: None,
            free_bytes: None,
        }),
        ..job(ModelJobPhase::Failed, "Failed.", 0)
    };
    assert_eq!(exit_for(&installed()), ExitCode::Ok);
    assert_eq!(
        exit_for(&job(ModelJobPhase::NeedsTerminal, "Refused.", 0)),
        ExitCode::Unreachable
    );
    assert_eq!(
        exit_for(&failed(ModelFailureKind::DiskSpace)),
        ExitCode::Blocked
    );
    assert_eq!(
        exit_for(&failed(ModelFailureKind::Storage)),
        ExitCode::Blocked
    );
    assert_eq!(
        exit_for(&failed(ModelFailureKind::Download)),
        ExitCode::Error
    );
    assert_eq!(
        exit_for(&failed(ModelFailureKind::Integrity)),
        ExitCode::Error
    );
    assert_eq!(
        exit_for(&job(ModelJobPhase::Cancelled, "Cancelled.", 0)),
        ExitCode::Error
    );
    assert_eq!(
        exit_for(&job(ModelJobPhase::Paused, "Paused.", 0)),
        ExitCode::Blocked
    );
    let (code, text) = report(&Followed::Ended(job(
        ModelJobPhase::Unknown,
        "Unpacking.",
        0,
    )));
    assert_eq!(code, ExitCode::Error);
    assert!(text.contains("does not know"), "{text}");
}

fn written(source: Source, jobs: &[ModelJob], json: bool) -> String {
    let mut output = Vec::new();
    write_jobs(&source, jobs, json, &mut output).unwrap();
    String::from_utf8(output).unwrap()
}

#[test]
fn jobs_list_as_text_and_as_json() {
    assert_eq!(written(Source::Running, &[], false), "No model jobs.\n");
    let needs_terminal = ModelJob {
        id: ModelJobId::new(),
        next_step: Some(
            "Download in this terminal with quip model download qwen4-standard.".into(),
        ),
        ..job(
            ModelJobPhase::NeedsTerminal,
            "Hugging Face refused access.",
            300,
        )
    };
    let text = written(
        Source::Running,
        &[needs_terminal.clone(), installed()],
        false,
    );
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        format!(
            "{}  qwen4-standard  needs_terminal  300 B of 1.0 MB",
            needs_terminal.id
        )
    );
    assert_eq!(lines[1], "    Hugging Face refused access.");
    assert_eq!(
        lines[2],
        "    Next: Download in this terminal with quip model download qwen4-standard."
    );
    assert!(lines[3].starts_with(ID), "{text}");

    let recorded = written(Source::NotRunning, &[installed()], false);
    assert!(
        recorded.starts_with("The Quip service is not running; these are the jobs it recorded"),
        "{recorded}"
    );

    let value: serde_json::Value =
        serde_json::from_str(&written(Source::Running, &[installed()], true)).unwrap();
    assert_eq!(value["service"], "running");
    assert!(value.get("message").is_none());
    assert_eq!(value["jobs"][0]["phase"], "installed");
    let older: serde_json::Value = serde_json::from_str(&written(
        Source::Older(older_service_state(None)),
        &[],
        true,
    ))
    .unwrap();
    assert_eq!(older["service"], "older");
    assert_eq!(older["jobs"], serde_json::json!([]));
    assert_eq!(older["message"], older_service_state(None));
}

#[test]
fn cancel_finds_a_job_by_its_id_the_start_of_it_or_its_model() {
    let other: ModelJobId = "01938a3e-9a4b-7cc0-8000-0000000000bb".parse().unwrap();
    let unfinished = job(ModelJobPhase::Downloading, "Downloading.", 10);
    let finished = ModelJob {
        id: other,
        model: "qwen4-abliterated".into(),
        ..installed()
    };
    let jobs = [unfinished.clone(), finished.clone()];
    assert_eq!(resolve(&jobs, ID).unwrap().id, unfinished.id);
    assert_eq!(resolve(&jobs, &other.to_string()).unwrap().id, other);
    assert_eq!(resolve(&jobs, "qwen4-standard").unwrap().id, unfinished.id);
    let error = resolve(&jobs, "qwen4-abliterated").unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::NotFound);
    let error = resolve(&jobs, "01938a3e").unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Usage);
    assert!(
        error.to_string().contains("matches 2 model jobs"),
        "{error}"
    );
    let error = resolve(&jobs, "0193").unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Usage);
    assert_eq!(
        resolve(&jobs, "01938a3e-9a4b-7cc0-8000-0000000000b")
            .unwrap()
            .id,
        other
    );
    let error = resolve(&jobs, "ffff").unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::NotFound);
    // The end of an ID is random, so a few characters of it find one job.
    assert_eq!(resolve(&jobs, "00aa").unwrap().id, unfinished.id);
    assert_eq!(resolve(&jobs, "00bb").unwrap().id, other);
    // Too short to be the start of an ID.
    let error = resolve(&jobs, "019").unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::NotFound);
}

#[tokio::test]
async fn cancel_says_what_is_kept_and_needs_a_running_service() {
    let root = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let downloading = job(ModelJobPhase::Downloading, "Downloading.", 10);
    let cancelled = ModelJob {
        next_step: Some(
            "quip model install qwen4-standard continues from the files already downloaded.".into(),
        ),
        ..job(
            ModelJobPhase::Cancelled,
            "Cancelled. 10 B of Qwen4 35B A3B Standard is kept in /models.",
            10,
        )
    };
    let mut fake = Fake::new([
        Ok(ModelReply::Jobs(ModelJobList {
            revision: 1,
            jobs: vec![downloading.clone()],
        })),
        reply(cancelled.clone()),
    ]);
    let text = cancel_job(&mut fake, &paths, "qwen4-standard")
        .await
        .unwrap();
    assert_eq!(
        text,
        format!(
            "{}\n{}",
            cancelled.message,
            cancelled.next_step.as_deref().unwrap()
        )
    );
    assert_eq!(
        fake.sent[1],
        ModelCommand::Cancel {
            job: downloading.id
        }
    );

    // Without a service, its records are read and nothing is cancelled.
    let mut absent = Fake::new([Err(Unanswered::Gone { coming_back: false })]);
    let error = cancel_job(&mut absent, &paths, ID).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Unreachable);
    assert!(!paths.state.exists(), "reading the records creates nothing");

    let mut older = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::InvalidRequest,
        UNREADABLE,
    )))]);
    let error = cancel_job(&mut older, &paths, ID).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);
    assert_eq!(error.to_string(), older_service_state(None));

    let mut mismatch = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::VersionMismatch,
        MISMATCH,
    )))]);
    let error = cancel_job(&mut mismatch, &paths, ID).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);
    assert_eq!(error.to_string(), older_build_state(None));
}

fn paused() -> ModelJob {
    ModelJob {
        next_step: Some(
            "quip model resume qwen4-standard continues it from the files already downloaded; \
             quip model cancel qwen4-standard ends it."
                .into(),
        ),
        ..job(
            ModelJobPhase::Paused,
            "Paused. 10 B of Qwen4 35B A3B Standard is kept in /models.",
            10,
        )
    }
}

fn listing(jobs: Vec<ModelJob>) -> std::result::Result<ModelReply, Unanswered> {
    Ok(ModelReply::Jobs(ModelJobList { revision: 1, jobs }))
}

fn throwaway_paths(root: &tempfile::TempDir) -> RuntimePaths {
    RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap()
}

/// A job another client pauses ends the following with how to resume it,
/// exit 3, and the display closes as unfinished.
#[tokio::test]
async fn following_stops_at_a_pause_with_how_to_resume() {
    let downloading = job(ModelJobPhase::Downloading, "Downloading.", 400_000);
    let mut fake = Fake::new([reply(downloading.clone()), reply(paused())]);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let interrupts = never(&fake);
    let followed = follow(
        &mut fake,
        downloading,
        &mut Screen::captured(Arc::clone(&lines)),
        FakeClock(Duration::ZERO),
        interrupts,
    )
    .await
    .unwrap();
    assert!(
        matches!(&followed, Followed::Ended(job) if job.phase == ModelJobPhase::Paused),
        "{followed:?}"
    );
    assert_eq!(fake.sent.len(), 2, "nothing is asked after the pause");
    let (code, text) = report(&followed);
    assert_eq!(code, ExitCode::Blocked);
    assert_eq!(
        text,
        "Paused. 10 B of Qwen4 35B A3B Standard is kept in /models.\nquip model resume \
         qwen4-standard continues it from the files already downloaded; quip model cancel \
         qwen4-standard ends it."
    );
}

#[tokio::test]
async fn pause_says_what_is_kept_and_pausing_again_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let paths = throwaway_paths(&root);
    let downloading = job(ModelJobPhase::Downloading, "Downloading.", 10);
    let mut fake = Fake::new([listing(vec![downloading.clone()]), reply(paused())]);
    let text = pause_job(&mut fake, &paths, "qwen4-standard")
        .await
        .unwrap();
    assert_eq!(text, summary(&paused()));
    assert_eq!(
        fake.sent[1],
        ModelCommand::Pause {
            job: downloading.id
        }
    );

    // A paused job, or one that has ended, is not asked again.
    let mut fake = Fake::new([listing(vec![paused()])]);
    let text = pause_job(&mut fake, &paths, ID).await.unwrap();
    assert_eq!(
        text,
        format!("Model job {ID} is paused already: {}", summary(&paused()))
    );
    assert_eq!(fake.sent.len(), 1);
    let mut fake = Fake::new([listing(vec![installed()])]);
    let text = pause_job(&mut fake, &paths, ID).await.unwrap();
    assert!(text.starts_with("Model job "), "{text}");
    assert!(text.contains("had already ended"), "{text}");
    assert_eq!(fake.sent.len(), 1);

    // A job still stopping when the service answers says so.
    let mut fake = Fake::new([listing(vec![downloading.clone()]), reply(downloading)]);
    let text = pause_job(&mut fake, &paths, ID).await.unwrap();
    assert!(text.contains("is still pausing"), "{text}");

    // Without a service nothing pauses: its records are read, and the
    // state says so.
    let mut absent = Fake::new([Err(Unanswered::Gone { coming_back: false })]);
    let error = pause_job(&mut absent, &paths, ID).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Unreachable);
    assert!(
        error
            .to_string()
            .starts_with("The Quip service is not running"),
        "{error}"
    );
}

/// A service with model jobs but from before pausing refuses the command
/// unread: the state that it is older, exit 3, never a bare error.
#[tokio::test]
async fn a_service_from_before_pausing_is_a_state() {
    let root = tempfile::tempdir().unwrap();
    let paths = throwaway_paths(&root);
    let unread = || {
        Err(Unanswered::Refused(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "the daemon cannot read this request (unknown variant `pause`); if Quip was \
             updated, run `quip restart` so the daemon matches this client",
        )))
    };
    let downloading = job(ModelJobPhase::Downloading, "Downloading.", 10);
    let mut fake = Fake::new([listing(vec![downloading]), unread()]);
    let error = pause_job(&mut fake, &paths, ID).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);
    assert_eq!(error.to_string(), older_pause_state());

    let mut fake = Fake::new([listing(vec![paused()]), unread()]);
    let error = resume_job(&mut fake, &paths, ID).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);
    assert_eq!(error.to_string(), older_pause_state());

    // A service from before model jobs refuses the listing first.
    let mut fake = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::InvalidRequest,
        UNREADABLE,
    )))]);
    let error = pause_job(&mut fake, &paths, ID).await.unwrap_err();
    assert_eq!(error.to_string(), older_service_state(None));
}

#[tokio::test]
async fn resume_queues_a_paused_job_and_says_what_else_it_cannot_continue() {
    let root = tempfile::tempdir().unwrap();
    let paths = throwaway_paths(&root);
    let queued = job(ModelJobPhase::Queued, "Resuming.", 10);
    let mut fake = Fake::new([listing(vec![paused()]), reply(queued.clone())]);
    let text = resume_job(&mut fake, &paths, "qwen4-standard")
        .await
        .unwrap();
    assert_eq!(
        text,
        format!(
            "Model job {ID} continues: Resuming.\nquip model install qwen4-standard follows it, \
             and quip model pause qwen4-standard pauses it again."
        )
    );
    assert_eq!(fake.sent[1], ModelCommand::Resume { job: paused().id });

    // A job that runs is not paused; an installed one has ended well.
    let mut fake = Fake::new([listing(vec![queued])]);
    let text = resume_job(&mut fake, &paths, ID).await.unwrap();
    assert_eq!(
        text,
        format!("Model job {ID} is not paused; it is queued: Resuming.")
    );
    let mut fake = Fake::new([listing(vec![installed()])]);
    let text = resume_job(&mut fake, &paths, ID).await.unwrap();
    assert!(text.contains("had already ended"), "{text}");

    // A cancelled job cannot continue: a new install continues its files.
    let cancelled = job(
        ModelJobPhase::Cancelled,
        "Cancelled. 10 B of Qwen4 35B A3B Standard is kept in /models.",
        10,
    );
    let mut fake = Fake::new([listing(vec![cancelled])]);
    let error = resume_job(&mut fake, &paths, ID).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);
    assert_eq!(
        error.to_string(),
        format!(
            "Model job {ID} had already ended, so it cannot continue: Cancelled. 10 B of Qwen4 \
             35B A3B Standard is kept in /models. quip model install qwen4-standard starts a new \
             job, which continues from the files already downloaded."
        )
    );
    assert_eq!(fake.sent.len(), 1);
}

/// An install that gets back the model's paused job resumes it, since the
/// command asks for the model.
#[tokio::test]
async fn an_install_resumes_a_paused_job_of_its_model() {
    let queued = job(ModelJobPhase::Queued, "Resuming.", 10);
    let mut fake = Fake::new([reply(queued.clone())]);
    assert_eq!(
        resume_for_install(&mut fake, &paused()).await.unwrap(),
        queued
    );
    assert_eq!(fake.sent, [ModelCommand::Resume { job: paused().id }]);
    let mut gone = Fake::new([Err(Unanswered::Gone { coming_back: false })]);
    let error = resume_for_install(&mut gone, &paused()).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Unreachable);
    assert!(
        error
            .to_string()
            .contains("quip model resume qwen4-standard"),
        "{error}"
    );
}

/// Active and paused jobs report progress. Completed, cancelled and
/// unrecognized jobs do not need attention here.
fn without_receipts(list: ModelJobList) -> Option<StatusModels> {
    status_block(list, |_| false)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn status_shows_failures_only_at_the_current_location_until_verified() {
    use super::super::inventory::obsolete_failure;
    #[cfg(target_os = "linux")]
    use quip_runtime::engine::llama_weights::sparse_verified_fixture;
    #[cfg(target_os = "macos")]
    use quip_runtime::engine::omlx::sparse_verified_fixture;
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let config = root.path().canonicalize().unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut rejected = job(ModelJobPhase::NeedsTerminal, "Use the terminal.", 0);
    let store = config.join("models").join(&rejected.model);
    rejected.destination = Some(store.clone());
    let status = |job| {
        status_block(
            ModelJobList {
                revision: 1,
                jobs: vec![job],
            },
            |job| obsolete_failure(&config, job),
        )
    };
    assert!(status(rejected.clone()).is_some());
    sparse_verified_fixture(&config, &rejected.model, &store);
    assert!(status(rejected.clone()).is_none());
    rejected.phase = ModelJobPhase::Paused;
    assert!(status(rejected.clone()).is_some());
    rejected.phase = ModelJobPhase::Failed;
    rejected.failure = Some(ModelJobFailure {
        kind: ModelFailureKind::DiskSpace,
        resumable: true,
        needed_bytes: Some(200),
        free_bytes: Some(100),
    });
    assert!(status(rejected.clone()).is_none());
    rejected.destination = Some(config.join("another-store"));
    assert!(status(rejected.clone()).is_none());
    std::fs::rename(&store, config.join("moved")).unwrap();
    assert!(status(rejected.clone()).is_none());
    rejected.phase = ModelJobPhase::NeedsTerminal;
    assert!(status(rejected.clone()).is_none());
    rejected.phase = ModelJobPhase::Paused;
    assert!(status(rejected.clone()).is_some());
    rejected.phase = ModelJobPhase::Failed;
    rejected.destination = Some(store.clone());
    assert!(status(rejected).is_some());
}

#[test]
fn the_status_block_shows_running_and_paused_jobs() {
    let finished = ModelJobList {
        revision: 4,
        jobs: vec![
            installed(),
            job(ModelJobPhase::Cancelled, "Cancelled.", 0),
            job(ModelJobPhase::Unknown, "Unpacking.", 0),
        ],
    };
    assert_eq!(without_receipts(finished), None);
    assert_eq!(without_receipts(ModelJobList::default()), None);

    let downloading = ModelJob {
        model: "qwen4-abliterated".into(),
        progress: ModelJobProgress {
            total_bytes: 62_100_000_000,
            present_bytes: 12_300_000_000,
            bytes_per_second: 85_200_000,
            eta_seconds: Some(590),
            ..ModelJobProgress::default()
        },
        ..job(ModelJobPhase::Downloading, "Downloading.", 0)
    };
    let list = ModelJobList {
        revision: 9,
        jobs: vec![downloading.clone(), paused(), installed()],
    };
    let block = without_receipts(list).unwrap();
    assert_eq!(
        block.lines,
        [
            "Models:",
            "  qwen4-abliterated  downloading 19%  12.3 GB of 62.1 GB · 85.2 MB/s · ETA 9m 50s",
            "  qwen4-standard  paused 0%  10 B of 1.0 MB",
            "    Paused. 10 B of Qwen4 35B A3B Standard is kept in /models.",
            "    Next: quip model resume qwen4-standard continues it from the files already \
             downloaded; quip model cancel qwen4-standard ends it.",
        ]
    );
    assert_eq!(block.value["revision"], 9);
    assert_eq!(
        block.value["jobs"],
        serde_json::to_value([downloading, paused()]).unwrap()
    );
}

#[test]
fn status_shows_how_to_continue_a_failure_until_the_next_attempt() {
    let mut failed = ModelJob {
        failure: Some(ModelJobFailure {
            kind: ModelFailureKind::DiskSpace,
            resumable: true,
            needed_bytes: Some(200),
            free_bytes: Some(100),
        }),
        next_step: Some("Run quip model install qwen4-standard again.".into()),
        ..job(ModelJobPhase::Failed, "Free 100 B.", 10)
    };
    let terminal = ModelJob {
        id: ModelJobId::new(),
        model: "qwen4-abliterated".into(),
        next_step: Some("Run quip model download qwen4-abliterated.".into()),
        ..job(
            ModelJobPhase::NeedsTerminal,
            "Hugging Face refused access.",
            0,
        )
    };
    let block = without_receipts(ModelJobList {
        revision: 6,
        jobs: vec![terminal.clone(), failed.clone()],
    })
    .unwrap();
    assert_eq!(
        block.lines,
        [
            "Models:",
            "  qwen4-abliterated  needs_terminal  0 B of 1.0 MB",
            "    Hugging Face refused access.",
            "    Next: Run quip model download qwen4-abliterated.",
            "  qwen4-standard  failed  10 B of 1.0 MB",
            "    Free 100 B.",
            "    Next: Run quip model install qwen4-standard again.",
        ]
    );
    assert_eq!(
        block.value["jobs"],
        serde_json::to_value([terminal, failed.clone()]).unwrap()
    );
    assert_eq!(
        without_receipts(ModelJobList {
            revision: 7,
            jobs: vec![installed(), failed.clone()],
        }),
        None
    );
    failed.failure.as_mut().unwrap().resumable = false;
    assert_eq!(
        without_receipts(ModelJobList {
            revision: 8,
            jobs: vec![failed]
        }),
        None
    );
}

/// `quip model list` and `available` take the running service's jobs, the
/// recorded ones when it is not running or does not answer, and none from a
/// service from before model jobs; only jobs that have not ended, newest
/// first. None of that is an error.
#[tokio::test]
async fn listings_take_the_unfinished_jobs_from_the_service_or_its_records() {
    let root = tempfile::tempdir().unwrap();
    let paths = throwaway_paths(&root);
    let downloading = job(ModelJobPhase::Downloading, "Downloading.", 10);
    let mut running = Fake::new([listing(vec![
        downloading.clone(),
        installed(),
        paused(),
        job(ModelJobPhase::Unknown, "Unpacking.", 0),
    ])]);
    let jobs = listing_jobs_from(&mut running, &paths).await;
    assert_eq!(jobs.source, JobSource::Running);
    assert_eq!(jobs.jobs, [downloading, paused()]);
    assert_eq!(
        running.sent,
        [ModelCommand::Jobs {
            since_revision: None
        }]
    );

    // No records yet: no jobs.
    let mut gone = Fake::new([Err(Unanswered::Gone { coming_back: false })]);
    let jobs = listing_jobs_from(&mut gone, &paths).await;
    assert_eq!(jobs.source, JobSource::NotRunning);
    assert!(jobs.jobs.is_empty());

    let mut restarting = Fake::new([draining(), draining(), draining()]);
    let jobs = listing_jobs_from(&mut restarting, &paths).await;
    assert!(matches!(jobs.source, JobSource::Unanswered(_)));
    let (source, recorded) = listed(&mut restarting, &paths).await.unwrap();
    let data: serde_json::Value = serde_json::from_str(&written(source, &recorded, true)).unwrap();
    assert_eq!(data["service"], "unanswered");
    assert!(data["message"].as_str().unwrap().contains("recorded"));
    let error = cancel_job(&mut restarting, &paths, ID).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Unreachable);
    assert!(error.to_string().contains("did not answer"));

    let mut older = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::InvalidRequest,
        UNREADABLE,
    )))]);
    let jobs = listing_jobs_from(&mut older, &paths).await;
    assert_eq!(jobs.source, JobSource::Older);
    assert!(jobs.jobs.is_empty());

    let mut refused = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::Internal,
        "the registry is busy",
    )))]);
    let jobs = listing_jobs_from(&mut refused, &paths).await;
    assert_eq!(
        jobs.source,
        JobSource::Unanswered("the registry is busy".into())
    );
    let mut failed = Fake::new([Err(Unanswered::Failed("permission denied".into()))]);
    let jobs = listing_jobs_from(&mut failed, &paths).await;
    assert_eq!(
        jobs.source,
        JobSource::Unanswered("permission denied".into())
    );
}
