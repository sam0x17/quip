use super::*;
use crate::{Action, Arguments};
use clap::Parser;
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
            Some(Action::Model { command }) => command,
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
    for action in ["install", "jobs", "cancel"] {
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
        [
            "Starting.",
            RESTARTING,
            "The Quip service is back.",
            installed().message.as_str()
        ]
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

#[tokio::test]
async fn an_older_service_is_a_state_and_other_refusals_keep_their_codes() {
    let request = ModelInstallRequest {
        command_id: CommandId::new(),
        model: "qwen4-standard".into(),
        destination: None,
    };
    let mut older = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::InvalidRequest,
        UNREADABLE,
    )))]);
    let error = start(&mut older, &request).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);
    assert_eq!(
        error.to_string(),
        older_service_state(Some("qwen4-standard"))
    );

    let mut refusing = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::NotFound,
        "qwen4-standard is not a curated model; quip model available lists them",
    )))]);
    let error = start(&mut refusing, &request).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::NotFound);

    let mut conflict = Fake::new([Err(Unanswered::Refused(ProtocolError::new(
        ErrorCode::Conflict,
        "already being installed",
    )))]);
    let error = start(&mut conflict, &request).await.unwrap_err();
    assert_eq!(exit_code(error.as_ref()), ExitCode::Blocked);

    // No service: the caller downloads in this terminal instead.
    let mut absent = Fake::new([Err(Unanswered::Gone { coming_back: false })]);
    assert!(start(&mut absent, &request).await.unwrap().is_none());

    let mut running = Fake::new([reply(job(ModelJobPhase::Queued, "Starting.", 0))]);
    let started = start(&mut running, &request).await.unwrap().unwrap();
    assert_eq!(started.phase, ModelJobPhase::Queued);
    assert_eq!(running.sent, [ModelCommand::Install(request)]);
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
    write_jobs(source, jobs, json, &mut output).unwrap();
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
    let older: serde_json::Value =
        serde_json::from_str(&written(Source::Older, &[], true)).unwrap();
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
}
