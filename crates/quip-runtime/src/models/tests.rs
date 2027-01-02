//! The model job service against a loopback Hugging Face ([`hub`]):
//! installs, resumed transfers, refusals, cancels, restarts, the queue, the
//! lock shared with `quip model download`, the saved location, the disk
//! checks, pruning and failed writes, and the same through a daemon, with a
//! chat running beside a download.

mod hub;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod retirement;

use super::{
    Entry, KEPT_FINISHED_JOBS, ModelEnvironment, ModelService, Next, Outcome,
    disk::RECHECK_BYTES,
    jobs_directory, read_jobs,
    records::{JobRecord, JobStore},
    source::ModelSource,
    storage,
};
use crate::{
    Client, ExecutionConfig, RuntimeError, RuntimePaths, refused_unread,
    server::{ServeOptions, serve_with_options},
    settings::{SettingsError, SettingsStore},
};
use hub::{
    FILES, FakeDisk, Fault, Hub, HubSource, Request, STALL, WEIGHTS, WEIGHTS_BYTES, content,
};
use quip_models::{
    catalog::catalog_entry,
    download::{DownloadCancellation, DownloadError, DownloadOptions, RetryPolicy},
};
use quip_types::*;
use std::{
    fs,
    io::{self, ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixStream},
    sync::oneshot,
    task::JoinHandle,
};

const MODEL: &str = "qwen4-standard";
const OTHER: &str = "qwen4-abliterated";
const PLENTY: u64 = 50 << 30;
const TOTAL: u64 = 300 + WEIGHTS_BYTES as u64;
/// Weights bytes a stalled transfer sends before it stalls.
const SENT: usize = 100_000;
/// The bound for one fixture operation.
const DEFAULT: Duration = Duration::from_secs(10);

/// Awaits `future`, failing the test if it takes longer than [`DEFAULT`].
async fn bounded<T>(future: impl Future<Output = T>) -> T {
    bounded_for(DEFAULT, "a fixture operation", future).await
}

/// Awaits `future`, failing the test with `what` if it takes longer than
/// `timeout`.
async fn bounded_for<T>(timeout: Duration, what: &str, future: impl Future<Output = T>) -> T {
    match tokio::time::timeout(timeout, future).await {
        Ok(value) => value,
        Err(_) => panic!("timed out after {timeout:?} waiting for {what}"),
    }
}

struct Fixture {
    root: tempfile::TempDir,
    paths: RuntimePaths,
    hub: Hub,
    source: Arc<HubSource>,
}

async fn fixture() -> Fixture {
    let root = tempfile::Builder::new()
        .prefix("quip-models-")
        .tempdir_in("/tmp")
        .unwrap();
    let base = root.path().canonicalize().unwrap();
    let paths = RuntimePaths::new(base.join("state dir"), base.join("config dir")).unwrap();
    for path in [&paths.state, &paths.config] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let hub = Hub::start().await;
    let source = Arc::new(HubSource::new(&hub));
    Fixture {
        root,
        paths,
        hub,
        source,
    }
}

impl Fixture {
    fn environment(&self, disk: FakeDisk) -> ModelEnvironment {
        ModelEnvironment {
            catalog: None,
            source: Arc::clone(&self.source) as Arc<dyn ModelSource>,
            disk: Arc::new(disk),
            download: DownloadOptions {
                retry: RetryPolicy {
                    attempts: 3,
                    backoff: vec![Duration::from_millis(10)],
                    dns_confirm: None,
                    origin_retry_on_redirect_403: true,
                },
                ..DownloadOptions::default()
            },
            lock_retry: Duration::from_millis(100),
            recheck_bytes: RECHECK_BYTES,
        }
    }

    async fn start(&self, disk: FakeDisk) -> ModelService {
        ModelService::start(&self.paths, self.environment(disk)).await
    }

    /// Where a model goes without a `--destination`.
    fn destination(&self, model: &str) -> PathBuf {
        self.paths.config.join("models").join(model)
    }

    fn assert_files(&self, model: &str) {
        for file in FILES {
            let path = self.destination(model).join(file);
            let bytes = fs::read(&path).unwrap_or_else(|error| panic!("{path:?}: {error}"));
            assert!(bytes == content(model, file), "{path:?} differs");
        }
    }

    /// Bytes of `model` in its directory, partial files included.
    fn present(&self, model: &str) -> u64 {
        self.source
            .manifest(model)
            .present_bytes(&self.destination(model))
            .unwrap()
    }

    /// Start a daemon whose model jobs use the hub, and connect.
    async fn daemon(&self, disk: FakeDisk) -> (Daemon, Client) {
        self.daemon_with(disk, None).await
    }

    /// [`Self::daemon`] with chats that ask `execution`'s model.
    async fn daemon_with(
        &self,
        disk: FakeDisk,
        execution: Option<ExecutionConfig>,
    ) -> (Daemon, Client) {
        self.daemon_with_options(ServeOptions {
            execution,
            models: Some(self.environment(disk)),
            ..ServeOptions::default()
        })
        .await
    }

    async fn daemon_with_options(&self, options: ServeOptions) -> (Daemon, Client) {
        let (stop, stopped) = oneshot::channel::<()>();
        let paths = self.paths.clone();
        let task = tokio::spawn(async move {
            serve_with_options(paths, options, async {
                let _ = stopped.await;
            })
            .await
            .map_err(|error| error.to_string())
        });
        let client = bounded(async {
            loop {
                match Client::connect(&self.paths).await {
                    Ok(client) => break client,
                    Err(RuntimeError::Io(_)) if !task.is_finished() => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("the daemon did not start: {error}"),
                }
            }
        })
        .await;
        (
            Daemon {
                stop: Some(stop),
                task,
            },
            client,
        )
    }
}

struct Daemon {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn stop(mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        bounded(self.task).await.unwrap().unwrap();
    }
}

fn request(model: &str) -> ModelInstallRequest {
    ModelInstallRequest {
        command_id: CommandId::new(),
        model: model.into(),
    }
}

/// A private directory, made as a user's would be.
fn private_directory(path: &Path) -> PathBuf {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
    path.canonicalize().unwrap()
}

/// A job's record as the service wrote it, with the fields a test checks.
fn record(paths: &RuntimePaths, job: &ModelJob) -> serde_json::Value {
    let path = jobs_directory(&paths.state).join(format!("{}.json", job.id));
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn reply(result: ServerResult) -> ModelReply {
    match result {
        ServerResult::Models(reply) => *reply,
        other => panic!("expected a model reply, got {other:?}"),
    }
}

fn job(reply: ModelReply) -> ModelJob {
    match reply {
        ModelReply::Job(job) => *job,
        other => panic!("expected a job, got {other:?}"),
    }
}

async fn install(service: &ModelService, request: ModelInstallRequest) -> ModelJob {
    job(reply(
        service
            .handle(ModelCommand::Install(request))
            .await
            .unwrap(),
    ))
}

async fn cancel(service: &ModelService, id: ModelJobId) -> ModelJob {
    job(reply(
        bounded(service.handle(ModelCommand::Cancel { job: id }))
            .await
            .unwrap(),
    ))
}

async fn pause(service: &ModelService, id: ModelJobId) -> ModelJob {
    job(reply(
        bounded(service.handle(ModelCommand::Pause { job: id }))
            .await
            .unwrap(),
    ))
}

async fn resume(service: &ModelService, id: ModelJobId) -> ModelJob {
    job(reply(
        bounded(service.handle(ModelCommand::Resume { job: id }))
            .await
            .unwrap(),
    ))
}

async fn list(service: &ModelService, since_revision: Option<u64>) -> ModelReply {
    reply(
        service
            .handle(ModelCommand::Jobs { since_revision })
            .await
            .unwrap(),
    )
}

async fn refused(service: &ModelService, command: ModelCommand) -> ProtocolError {
    service.handle(command).await.unwrap_err()
}

/// Wait for job `id` to meet `condition`, and return it.
async fn until(
    service: &ModelService,
    id: ModelJobId,
    what: &str,
    condition: impl Fn(&ModelJob) -> bool,
) -> ModelJob {
    let mut changes = service.0.changed.subscribe();
    let waited = tokio::time::timeout(DEFAULT, async {
        loop {
            changes.borrow_and_update();
            if let Some(job) = service.job(id).filter(&condition) {
                return job;
            }
            changes
                .changed()
                .await
                .expect("the service outlives the test");
        }
    })
    .await;
    waited.unwrap_or_else(|_| panic!("{what}; the job is {:#?}", service.job(id)))
}

async fn settled(service: &ModelService, id: ModelJobId) -> ModelJob {
    until(service, id, "the job finishes", |job| {
        job.phase.is_finished()
    })
    .await
}

/// Waits until the weights transfer has sent [`SENT`] bytes and stalled.
async fn stalled(service: &ModelService, id: ModelJobId) -> ModelJob {
    until(service, id, "the transfer stalls", |job| {
        job.phase == ModelJobPhase::Downloading && job.progress.present_bytes >= 300 + SENT as u64
    })
    .await
}

/// The offset a request resumes from.
fn resumed_from(request: &Request) -> u64 {
    request
        .header("range")
        .and_then(|range| range.strip_prefix("bytes="))
        .and_then(|range| range.strip_suffix('-'))
        .and_then(|offset| offset.parse().ok())
        .unwrap_or_else(|| panic!("{} resumes nothing", request.target))
}

#[tokio::test]
async fn a_model_installs_from_hugging_face_and_installing_it_again_downloads_nothing() {
    let fixture = fixture().await;
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let queued = install(&service, request(MODEL)).await;
    assert_eq!(queued.model, MODEL);
    assert_eq!(queued.name, "Fixture qwen4-standard");
    assert_eq!(queued.progress.total_bytes, TOTAL);
    assert_eq!(queued.progress.total_files, 2);

    let installed = settled(&service, queued.id).await;
    assert_eq!(installed.phase, ModelJobPhase::Installed, "{installed:#?}");
    let place = fixture.destination(MODEL);
    assert_eq!(installed.destination.as_deref(), Some(place.as_path()));
    assert_eq!(
        installed.message,
        format!(
            "Fixture qwen4-standard is installed in {}.",
            place.display()
        )
    );
    assert!(
        installed
            .next_step
            .as_deref()
            .is_some_and(|step| step.contains("/settings on the Model row")),
        "{installed:#?}"
    );
    assert!(
        installed
            .next_step
            .as_deref()
            .is_some_and(|step| step.contains("/model for this chat")
                && step.contains("Once the engine lists the model, chats without their own model")
                && step.contains("next turn")
                && !step.contains("service restarts")),
        "{installed:#?}"
    );
    assert_eq!(installed.progress.present_bytes, TOTAL);
    assert_eq!(installed.progress.verified_bytes, TOTAL);
    assert_eq!(installed.progress.verified_files, 2);
    fixture.assert_files(MODEL);
    let downloaded = fixture.hub.http.requests().len();
    assert_eq!(downloaded, 2);

    // Installed already, so a new job only checks the receipt.
    let again = install(&service, request(MODEL)).await;
    assert_ne!(again.id, installed.id);
    let again = settled(&service, again.id).await;
    assert_eq!(again.phase, ModelJobPhase::Installed, "{again:#?}");
    assert_eq!(fixture.hub.http.requests().len(), downloaded);

    // The records say what the service says, for `quip model jobs` when it
    // is not running.
    service.shutdown().await;
    let ModelReply::Jobs(listed) = list(&service, None).await else {
        panic!("expected the jobs");
    };
    let mut recorded = read_jobs(&fixture.paths.state).unwrap();
    recorded.reverse();
    assert_eq!(recorded, listed.jobs);
    assert_eq!(recorded.len(), 2);
}

#[tokio::test]
async fn a_cut_transfer_resumes_from_its_partial_file() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Cut(SENT));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");
    let requests = fixture.hub.requests_for(&weights);
    assert_eq!(requests.len(), 2);
    let offset = resumed_from(&requests[1]);
    assert!(offset > 0 && offset <= SENT as u64, "resumed from {offset}");
    fixture.assert_files(MODEL);
    service.shutdown().await;
}

#[tokio::test]
async fn refusals_the_mirror_could_get_around_end_as_needs_terminal() {
    for status in [403, 451, 503] {
        let fixture = fixture().await;
        let weights = Hub::path(MODEL, WEIGHTS);
        fixture.hub.always(&weights, status);
        let service = fixture.start(FakeDisk::free(PLENTY)).await;
        let id = install(&service, request(MODEL)).await.id;
        let job = settled(&service, id).await;
        assert_eq!(
            job.phase,
            ModelJobPhase::NeedsTerminal,
            "HTTP {status}: {job:#?}"
        );
        let failure = job.failure.clone().unwrap();
        assert_eq!(failure.kind, ModelFailureKind::Source);
        assert!(failure.resumable);
        assert!(
            job.message.starts_with("Hugging Face ")
                && job
                    .message
                    .ends_with("The Quip service downloads models from Hugging Face only."),
            "HTTP {status}: {}",
            job.message
        );
        // A server error may pass, so it is worth asking the service again.
        let step = job.next_step.unwrap();
        let expected = if status == 503 {
            "Run quip model install qwen4-standard again later, or download in this terminal \
             with quip model download qwen4-standard"
        } else {
            "Download in this terminal with quip model download qwen4-standard"
        };
        assert!(step.starts_with(expected), "HTTP {status}: {step}");
        // 5xx is retried first; refusals are not.
        let expected = if status == 503 { 3 } else { 1 };
        assert_eq!(fixture.hub.requests_for(&weights).len(), expected);
        service.shutdown().await;
    }
}

#[tokio::test]
async fn a_missing_file_fails_without_sending_the_user_to_the_terminal() {
    let fixture = fixture().await;
    fixture.hub.always(&Hub::path(MODEL, WEIGHTS), 404);
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Failed, "{job:#?}");
    assert_eq!(job.failure.unwrap().kind, ModelFailureKind::Download);
    assert!(job.message.contains("HTTP 404"), "{}", job.message);
    assert_eq!(
        job.next_step.as_deref(),
        Some("Run quip model install qwen4-standard again; the files already downloaded are kept.")
    );
    service.shutdown().await;
}

#[tokio::test]
async fn a_file_that_differs_from_its_pin_fails_as_an_integrity_failure() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Corrupt);
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Failed, "{job:#?}");
    assert_eq!(job.failure.unwrap().kind, ModelFailureKind::Integrity);

    // The next install downloads the file again and verifies it.
    let id = install(&service, request(MODEL)).await.id;
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");
    fixture.assert_files(MODEL);
    service.shutdown().await;
}

/// A signed redirect's query is a credential, so neither the job nor its
/// record repeats it.
#[tokio::test]
async fn a_refused_signed_redirect_keeps_its_signature_out_of_the_job() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    let signed = "/cdn/weights?X-Amz-Signature=do-not-show-this-signature";
    // The download asks the origin again for a fresh redirect, once.
    for _ in 0..2 {
        fixture.hub.fault(&weights, Fault::Redirect(signed.into()));
    }
    fixture.hub.always("/cdn/weights", 403);
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::NeedsTerminal, "{job:#?}");
    assert!(job.message.contains("HTTP 403"), "{}", job.message);
    service.shutdown().await;
    let record =
        fs::read_to_string(jobs_directory(&fixture.paths.state).join(format!("{id}.json")))
            .unwrap();
    for text in [&record, &job.message, job.next_step.as_ref().unwrap()] {
        assert!(!text.contains("do-not-show"), "{text}");
    }
}

#[tokio::test]
async fn a_cancel_keeps_the_partial_files_and_the_next_install_continues_from_them() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    stalled(&service, id).await;

    let cancelled = cancel(&service, id).await;
    assert_eq!(cancelled.phase, ModelJobPhase::Cancelled, "{cancelled:#?}");
    let kept = 300 + SENT as u64;
    assert_eq!(cancelled.progress.present_bytes, kept);
    assert_eq!(fixture.present(MODEL), kept);
    assert_eq!(
        cancelled.message,
        format!(
            "Cancelled. {} of Fixture qwen4-standard is kept in {}.",
            models::human_bytes(kept),
            fixture.destination(MODEL).display()
        )
    );
    assert_eq!(
        cancelled.next_step.as_deref(),
        Some("quip model install qwen4-standard continues from the files already downloaded.")
    );
    assert_eq!(
        cancel(&service, id).await,
        cancelled,
        "a second cancel changes nothing"
    );

    let id = install(&service, request(MODEL)).await.id;
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");
    let requests = fixture.hub.requests_for(&weights);
    assert_eq!(requests.len(), 2);
    assert_eq!(resumed_from(&requests[1]), SENT as u64);
    assert_eq!(
        fixture
            .hub
            .requests_for(&Hub::path(MODEL, "config.json"))
            .len(),
        1,
        "a finished file is not downloaded again"
    );
    fixture.assert_files(MODEL);
    service.shutdown().await;
}

/// A paused job keeps its verified and partial files and gives the one
/// download slot to the next job. It stays paused when the service
/// restarts, an install of its model gets it back as it is, and it
/// continues from its files only when resumed.
#[tokio::test]
async fn a_paused_job_lets_the_next_one_run_and_continues_only_when_resumed() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    stalled(&service, id).await;
    let other = install(&service, request(OTHER)).await;
    assert_eq!(
        other.message,
        "Waiting for Fixture qwen4-standard to finish; one model downloads at a time."
    );

    let held = pause(&service, id).await;
    assert_eq!(held.phase, ModelJobPhase::Paused, "{held:#?}");
    let kept = 300 + SENT as u64;
    assert_eq!(held.progress.present_bytes, kept);
    assert_eq!(held.progress.bytes_per_second, 0);
    assert_eq!(held.progress.eta_seconds, None);
    assert_eq!(fixture.present(MODEL), kept);
    assert_eq!(
        held.message,
        format!(
            "Paused. {} of Fixture qwen4-standard is kept in {}.",
            models::human_bytes(kept),
            fixture.destination(MODEL).display()
        )
    );
    assert_eq!(
        held.next_step.as_deref(),
        Some(
            "quip model resume qwen4-standard continues it from the files already downloaded; \
             quip model cancel qwen4-standard ends it."
        )
    );
    assert_eq!(record(&fixture.paths, &held)["job"]["phase"], "paused");
    assert_eq!(
        pause(&service, id).await,
        held,
        "a second pause changes nothing"
    );

    // The slot is free: the next model installs while the first waits.
    let other = settled(&service, other.id).await;
    assert_eq!(other.phase, ModelJobPhase::Installed, "{other:#?}");
    fixture.assert_files(OTHER);
    assert_eq!(service.job(id).unwrap(), held);
    // An install of the model gets the paused job back, still paused.
    let again = install(&service, request(MODEL)).await;
    assert_eq!((again.id, again.phase), (id, ModelJobPhase::Paused));
    service.shutdown().await;

    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    // The worker has had its chance to pick the job up: it stays paused.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let ModelReply::Jobs(listed) = list(&service, None).await else {
        panic!("expected the jobs");
    };
    assert_eq!(listed.jobs[1], held, "paused across the restart");
    assert_eq!(fixture.hub.requests_for(&weights).len(), 1);

    let resumed = resume(&service, id).await;
    assert_eq!(resumed.id, id);
    assert!(
        matches!(
            resumed.phase,
            ModelJobPhase::Queued
                | ModelJobPhase::Checking
                | ModelJobPhase::Downloading
                | ModelJobPhase::Verifying
                | ModelJobPhase::Installed
        ),
        "{resumed:#?}"
    );
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");
    let requests = fixture.hub.requests_for(&weights);
    assert_eq!(requests.len(), 2);
    assert_eq!(resumed_from(&requests[1]), SENT as u64);
    fixture.assert_files(MODEL);
    // Resuming a job that is not paused changes nothing.
    assert_eq!(resume(&service, id).await, job);
    service.shutdown().await;
}

/// A queued job pauses at once and is not started while paused; a resumed
/// one says what it waits for; a paused job can be cancelled.
#[tokio::test]
async fn a_queued_job_pauses_at_once_and_a_paused_one_can_be_cancelled() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let first = install(&service, request(MODEL)).await.id;
    stalled(&service, first).await;
    let second = install(&service, request(OTHER)).await.id;

    let held = pause(&service, second).await;
    assert_eq!(held.phase, ModelJobPhase::Paused, "{held:#?}");
    assert_eq!(held.message, "Paused.");
    assert_eq!(
        held.next_step.as_deref(),
        Some(
            "quip model resume qwen4-abliterated continues it; quip model cancel \
             qwen4-abliterated ends it."
        )
    );
    // A new install waits for the running job, not the paused one.
    let resumed = resume(&service, second).await;
    assert_eq!(resumed.phase, ModelJobPhase::Queued);
    assert_eq!(
        resumed.message,
        "Waiting for Fixture qwen4-standard to finish; one model downloads at a time."
    );
    assert_eq!(pause(&service, second).await.phase, ModelJobPhase::Paused);

    // The running job ends; the paused one does not start.
    assert_eq!(
        cancel(&service, first).await.phase,
        ModelJobPhase::Cancelled
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(service.job(second).unwrap().phase, ModelJobPhase::Paused);
    assert!(
        fixture
            .hub
            .http
            .requests()
            .iter()
            .all(|request| request.path().starts_with("/qwen4-standard/")),
        "the paused model downloads nothing"
    );

    let cancelled = cancel(&service, second).await;
    assert_eq!(cancelled.phase, ModelJobPhase::Cancelled, "{cancelled:#?}");
    assert_eq!(cancelled.message, "Cancelled.");
    // A finished job is answered as it is.
    assert_eq!(pause(&service, second).await, cancelled);
    assert_eq!(resume(&service, second).await, cancelled);
    service.shutdown().await;
}

/// Keep both jobs queued so the worker cannot race this test and replace a
/// stale waiting message with a download update.
#[tokio::test]
async fn queued_jobs_name_only_the_model_still_ahead() {
    let fixture = fixture().await;
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let worker = super::lock(&service.0.worker).take().unwrap();
    worker.abort();
    let _ = worker.await;
    let first = install(&service, request(MODEL)).await;
    let other = request(OTHER);
    let second = install(&service, other.clone()).await;
    assert!(
        second
            .message
            .starts_with("Waiting for Fixture qwen4-standard")
    );
    let ModelReply::Jobs(before) = list(&service, None).await else {
        panic!("expected the jobs");
    };

    pause(&service, first.id).await;
    let ModelReply::Jobs(after) = list(&service, Some(before.revision)).await else {
        panic!("expected a changed queue");
    };
    let ready = &after.jobs[0];
    assert_eq!(ready.phase, ModelJobPhase::Queued);
    assert_eq!(ready.message, "Starting.");
    assert_eq!(&service.job(second.id).unwrap(), ready);
    assert_eq!(&install(&service, other).await, ready);
    assert_eq!(
        record(&fixture.paths, ready)["job"]["message"],
        ready.message
    );

    // A resume restores the older job's place. A lock held by another
    // process leaves the slot free and keeps its own explanation.
    resume(&service, first.id).await;
    assert_eq!(service.job(second.id).unwrap().message, second.message);
    service.finish(first.id, Outcome::Busy, None).await;
    assert!(
        service
            .job(first.id)
            .unwrap()
            .message
            .starts_with("Another Quip process")
    );
    assert_eq!(service.job(second.id).unwrap().message, "Starting.");
    service.shutdown().await;
}

/// Waits until a plan of a held model waits for the hold to end.
async fn plan_waits(fixture: &Fixture) {
    bounded_for(DEFAULT, "a plan to wait for the hold", async {
        while fixture.source.held_plans() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// A resume that comes while the pause of a queued job is still being
/// settled stands: the pause leaves the job queued, and it installs once
/// the running job ends.
#[tokio::test]
async fn a_resume_while_a_queued_job_pauses_stands() {
    let fixture = fixture().await;
    fixture
        .hub
        .fault(&Hub::path(MODEL, WEIGHTS), Fault::Pause(SENT, STALL));
    fixture
        .hub
        .fault(&Hub::path(OTHER, WEIGHTS), Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    // A job with files kept, queued behind a running one.
    let id = install(&service, request(MODEL)).await.id;
    stalled(&service, id).await;
    assert_eq!(pause(&service, id).await.phase, ModelJobPhase::Paused);
    let other = install(&service, request(OTHER)).await.id;
    stalled(&service, other).await;
    assert_eq!(resume(&service, id).await.phase, ModelJobPhase::Queued);

    // The pause counts the kept files on a blocking thread, which waits
    // here until the resume has come.
    let held = fixture.source.hold_plans(MODEL);
    let pausing = tokio::spawn({
        let service = service.clone();
        async move { pause(&service, id).await }
    });
    plan_waits(&fixture).await;
    assert_eq!(service.job(id).unwrap().phase, ModelJobPhase::Paused);
    let resumed = resume(&service, id).await;
    assert_eq!(resumed.phase, ModelJobPhase::Queued, "{resumed:#?}");
    drop(held);
    let paused = bounded(pausing).await.unwrap();
    assert_eq!(paused.phase, ModelJobPhase::Queued, "{paused:#?}");
    let job = service.job(id).unwrap();
    assert_eq!(
        (job.phase, &job.message),
        (ModelJobPhase::Queued, &resumed.message),
        "the resume stands"
    );
    assert_eq!(record(&fixture.paths, &job)["job"]["phase"], "queued");

    // It runs once the running job ends, from the files already downloaded.
    assert_eq!(
        cancel(&service, other).await.phase,
        ModelJobPhase::Cancelled
    );
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");
    fixture.assert_files(MODEL);
    service.shutdown().await;
}

/// A resume that comes while the pause of a running job is still being
/// settled stands: the pause answers without stopping the run the resume
/// started, nor pausing the job when that run waits for its lock again.
#[tokio::test]
async fn a_resume_while_a_running_job_pauses_stands() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    stalled(&service, id).await;

    // The stopped run counts the kept files, settles the job paused, writes
    // it and only then lets it go. The count waits here until the job's
    // writes are held, and those until the resume has come.
    let held = fixture.source.hold_plans(MODEL);
    let pausing = tokio::spawn({
        let service = service.clone();
        async move { service.handle(ModelCommand::Pause { job: id }).await }
    });
    plan_waits(&fixture).await;
    // The run has let the model's lock go: `quip model download` takes it,
    // so the run the resume starts waits for it.
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let lock = store.lock_model_download(MODEL).unwrap();
    let (locked, writes_held) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let writes = std::thread::spawn({
        let service = service.clone();
        move || {
            let _saving = service.0.saving.lock().unwrap();
            let _ = locked.send(());
            let _ = released.recv();
        }
    });
    bounded(writes_held).await.unwrap();
    drop(held);
    until(&service, id, "the run settles the job paused", |job| {
        job.phase == ModelJobPhase::Paused
    })
    .await;
    let resuming = tokio::spawn({
        let service = service.clone();
        async move { resume(&service, id).await }
    });
    until(&service, id, "the resume queues the job", |job| {
        job.phase == ModelJobPhase::Queued
    })
    .await;
    drop(release);
    writes.join().unwrap();

    let paused = job(reply(
        bounded_for(Duration::from_secs(3), "the pause to answer", pausing)
            .await
            .unwrap()
            .unwrap(),
    ));
    assert_ne!(paused.phase, ModelJobPhase::Paused, "{paused:#?}");
    // Queued, or claimed by the worker already.
    let resumed = bounded(resuming).await.unwrap();
    assert!(
        matches!(
            resumed.phase,
            ModelJobPhase::Queued | ModelJobPhase::Checking
        ),
        "{resumed:#?}"
    );
    let waits_for_lock = |job: &ModelJob| job.message.starts_with("Another Quip process");
    let waiting = until(&service, id, "the job waits for the lock", waits_for_lock).await;
    assert_eq!(waiting.phase, ModelJobPhase::Queued, "{waiting:#?}");
    // The worker asks for the lock again every `lock_retry`, and the job
    // shows checking while it does, so it is read once it waits again
    // rather than after a fixed time. A paused job would not ask again.
    let again = until(&service, id, "the job asks for the lock again", |job| {
        job.phase == ModelJobPhase::Paused
            || (waits_for_lock(job) && job.updated_at > waiting.updated_at)
    })
    .await;
    assert_eq!(again.phase, ModelJobPhase::Queued, "the resume stands");

    drop(lock);
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");
    let requests = fixture.hub.requests_for(&weights);
    assert_eq!(requests.len(), 2);
    assert_eq!(resumed_from(&requests[1]), SENT as u64);
    service.shutdown().await;
}

/// A pause whose record cannot be written says that the job continues if
/// the service restarts; pausing again writes it.
#[tokio::test]
async fn a_pause_whose_record_cannot_be_written_says_it_may_not_last() {
    let fixture = fixture().await;
    fixture
        .hub
        .fault(&Hub::path(MODEL, WEIGHTS), Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    let running = stalled(&service, id).await;
    let store = service.0.store.as_ref().unwrap();
    store.fail_writes.store(true, Ordering::SeqCst);
    let held = pause(&service, id).await;
    assert_eq!(held.phase, ModelJobPhase::Paused, "{held:#?}");
    assert!(
        held.next_step.as_deref().unwrap().starts_with(&format!(
            "The pause could not be written to the job's record (injected write failure), so \
             the job continues if the Quip service restarts; quip model pause {id} pauses it \
             then. quip model resume qwen4-standard"
        )),
        "{held:#?}"
    );
    assert_eq!(
        record(&fixture.paths, &running)["job"]["phase"],
        "downloading"
    );
    store.fail_writes.store(false, Ordering::SeqCst);
    let again = pause(&service, id).await;
    assert!(
        again
            .next_step
            .as_deref()
            .unwrap()
            .starts_with("quip model resume qwen4-standard"),
        "{again:#?}"
    );
    assert_eq!(record(&fixture.paths, &running)["job"]["phase"], "paused");
    service.shutdown().await;
}

#[tokio::test]
async fn a_service_stopped_mid_download_resumes_the_job_when_it_starts_again() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    stalled(&service, id).await;
    service.shutdown().await;

    let recorded = read_jobs(&fixture.paths.state).unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].phase, ModelJobPhase::Queued, "{recorded:#?}");
    assert_eq!(
        recorded[0].message,
        "The Quip service stopped during this job; it continues when the service starts again."
    );
    assert_eq!(fixture.present(MODEL), 300 + SENT as u64);

    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");
    let requests = fixture.hub.requests_for(&weights);
    assert_eq!(requests.len(), 2);
    assert_eq!(resumed_from(&requests[1]), SENT as u64);
    assert_eq!(
        fixture
            .hub
            .requests_for(&Hub::path(MODEL, "config.json"))
            .len(),
        1
    );
    fixture.assert_files(MODEL);
    service.shutdown().await;
}

/// A job as a record holds it, in `phase`, created at `created_at`.
fn recorded_job(model: &str, phase: ModelJobPhase, created_at: u64) -> ModelJob {
    ModelJob {
        id: ModelJobId::new(),
        model: model.into(),
        name: format!("Fixture {model}"),
        phase,
        message: format!("{} Fixture {model}.", phase.as_str()),
        next_step: None,
        failure: None,
        progress: ModelJobProgress {
            total_bytes: TOTAL,
            present_bytes: 300,
            total_files: 2,
            bytes_per_second: 1000,
            eta_seconds: Some(262),
            ..ModelJobProgress::default()
        },
        destination: None,
        created_at,
        updated_at: created_at,
    }
}

fn write_record(paths: &RuntimePaths, job: &ModelJob) {
    JobStore::open(&paths.state)
        .unwrap()
        .save(&JobRecord::new(job.clone(), CommandId::new()))
        .unwrap();
}

/// Write `text` as the record file of a new job ID, as another build would.
fn write_foreign_record(paths: &RuntimePaths, text: &str) -> PathBuf {
    let path = jobs_directory(&paths.state).join(format!("{}.json", ModelJobId::new()));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    path
}

/// A crash leaves the record as the job last was, in any phase that runs;
/// the next start puts it back in the queue. A record of another schema is
/// not touched.
#[tokio::test]
async fn a_job_a_crash_left_running_runs_again_and_other_records_are_left_alone() {
    for phase in [
        ModelJobPhase::Checking,
        ModelJobPhase::Downloading,
        ModelJobPhase::Verifying,
    ] {
        let fixture = fixture().await;
        let crashed = ModelJob {
            destination: Some(fixture.destination(MODEL)),
            ..recorded_job(MODEL, phase, crate::now_ms())
        };
        write_record(&fixture.paths, &crashed);
        let later_record = r#"{"schema_version":2,"job":{"phase":"verifying"}}"#;
        let later = write_foreign_record(&fixture.paths, later_record);

        let service = fixture.start(FakeDisk::free(PLENTY)).await;
        let job = settled(&service, crashed.id).await;
        assert_eq!(job.phase, ModelJobPhase::Installed, "{phase:?}: {job:#?}");
        assert_eq!(job.created_at, crashed.created_at);
        let ModelReply::Jobs(listed) = list(&service, None).await else {
            panic!("expected the jobs");
        };
        assert_eq!(listed.jobs, vec![job]);
        service.shutdown().await;
        assert_eq!(fs::read_to_string(&later).unwrap(), later_record);
        fixture.assert_files(MODEL);
    }
}

#[tokio::test]
async fn one_model_downloads_at_a_time_and_repeated_requests_get_the_same_job() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let first_request = request(MODEL);
    let first = install(&service, first_request.clone()).await;
    stalled(&service, first.id).await;

    let second_request = request(OTHER);
    let second = install(&service, second_request.clone()).await;
    assert_eq!(second.phase, ModelJobPhase::Queued);
    assert_eq!(
        second.message,
        "Waiting for Fixture qwen4-standard to finish; one model downloads at a time."
    );
    // A request for a model with an unfinished job gets that job, from any
    // client, and so does a repeated request.
    assert_eq!(install(&service, request(MODEL)).await.id, first.id);
    assert_eq!(install(&service, first_request).await.id, first.id);
    assert_eq!(install(&service, second_request).await.id, second.id);

    let ModelReply::Jobs(listed) = list(&service, None).await else {
        panic!("expected the jobs");
    };
    let ids: Vec<ModelJobId> = listed.jobs.iter().map(|job| job.id).collect();
    assert_eq!(ids, [second.id, first.id], "newest first");
    assert_eq!(listed.jobs[0].phase, ModelJobPhase::Queued);
    assert!(
        fixture
            .hub
            .http
            .requests()
            .iter()
            .all(|request| request.path().starts_with("/qwen4-standard/")),
        "the second model waits"
    );

    assert_eq!(
        cancel(&service, first.id).await.phase,
        ModelJobPhase::Cancelled
    );
    let second = settled(&service, second.id).await;
    assert_eq!(second.phase, ModelJobPhase::Installed, "{second:#?}");
    fixture.assert_files(OTHER);
    service.shutdown().await;
}

#[tokio::test]
async fn install_origin_recognizes_only_the_creator_across_restart() {
    let fixture = fixture().await;
    // Claim the empty state directory as the daemon would before the
    // model service writes its first durable job.
    let guard = crate::StateGuard::acquire(&fixture.paths).unwrap();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let lock = store.lock_model_download(MODEL).unwrap();
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let creator = request(MODEL);
    let joined = request(MODEL);
    let query = ModelCommand::InstallOrigin(creator.clone());
    let missing = refused(&service, query.clone()).await;
    assert_eq!(missing.code, ErrorCode::NotFound);
    assert!(service.state().jobs.is_empty());

    let id = install(&service, creator.clone()).await.id;
    let held = pause(&service, id).await;
    assert_eq!(held.phase, ModelJobPhase::Paused);
    drop(lock);
    assert_eq!(install(&service, joined.clone()).await.id, id);
    let wrong_model = ModelInstallRequest {
        model: OTHER.into(),
        command_id: creator.command_id,
    };
    assert_eq!(install(&service, creator).await.id, id);
    let before = list(&service, None).await;
    let saved = record(&fixture.paths, &held);
    let answer = service.handle(query.clone()).await.unwrap();
    assert_eq!(job(reply(answer)), held);
    for other in [joined.clone(), wrong_model, request(MODEL)] {
        let error = refused(&service, ModelCommand::InstallOrigin(other)).await;
        assert_eq!(error, missing);
    }
    assert_eq!(list(&service, None).await, before);
    assert_eq!(record(&fixture.paths, &held), saved);
    service.shutdown().await;
    drop(service);
    drop(store);
    drop(guard);

    let (daemon, mut client) = fixture.daemon(FakeDisk::free(PLENTY)).await;
    assert_eq!(job(ask(&mut client, query).await), held);
    let action = ClientAction::Models(Box::new(ModelCommand::InstallOrigin(joined)));
    let error = bounded(client.request(action)).await.unwrap_err();
    assert!(matches!(error, RuntimeError::Remote(error) if error == missing));
    assert!(fixture.hub.http.requests().is_empty());
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn install_origin_rejects_a_full_history_before_and_after_eviction() {
    let fixture = fixture().await;
    let paused = recorded_job(MODEL, ModelJobPhase::Paused, 1);
    let creator = request(MODEL);
    let joined = request(MODEL);
    let mut record = JobRecord::new(paused.clone(), creator.command_id);
    record.command_ids.push(joined.command_id);
    record
        .command_ids
        .resize_with(super::MAX_COMMAND_IDS - 1, CommandId::new);
    JobStore::open(&fixture.paths.state)
        .unwrap()
        .save(&record)
        .unwrap();
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let query = ModelCommand::InstallOrigin(creator.clone());
    assert_eq!(job(reply(service.handle(query).await.unwrap())), paused);
    // Exactly full, then full with the original ID evicted. The oldest
    // ID in either case cannot be assumed to be the creator.
    for oldest in [creator, joined] {
        assert_eq!(install(&service, request(MODEL)).await.id, paused.id);
        let error = refused(&service, ModelCommand::InstallOrigin(oldest)).await;
        assert_eq!(error.code, ErrorCode::NotFound);
    }
    service.shutdown().await;
}

#[tokio::test]
async fn install_origin_rejects_missing_and_ambiguous_histories() {
    let fixture = fixture().await;
    let store = JobStore::open(&fixture.paths.state).unwrap();
    let creator = request(MODEL);
    for time in 1..=3 {
        let finished = recorded_job(MODEL, ModelJobPhase::Installed, time);
        let mut record = JobRecord::new(finished, creator.command_id);
        if time == 3 {
            record.command_ids.clear();
        }
        store.save(&record).unwrap();
    }
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    for candidate in [creator, request(MODEL)] {
        let error = refused(&service, ModelCommand::InstallOrigin(candidate)).await;
        assert_eq!(error.code, ErrorCode::NotFound);
    }
    service.shutdown().await;
}

#[tokio::test]
async fn joining_an_unattributed_install_cannot_claim_it() {
    let fixture = fixture().await;
    let paused = recorded_job(MODEL, ModelJobPhase::Paused, 1);
    let mut saved = JobRecord::new(paused.clone(), CommandId::new());
    saved.command_ids.clear();
    JobStore::open(&fixture.paths.state)
        .unwrap()
        .save(&saved)
        .unwrap();
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let before = record(&fixture.paths, &paused);
    let joined = request(MODEL);
    let result = service.handle(ModelCommand::Install(joined.clone())).await;
    let error = refused(&service, ModelCommand::InstallOrigin(joined)).await;
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(result.unwrap_err().code, ErrorCode::Internal);
    assert_eq!(record(&fixture.paths, &paused), before);
    assert_eq!(
        cancel(&service, paused.id).await.phase,
        ModelJobPhase::Cancelled
    );
    service.shutdown().await;
}

#[tokio::test]
async fn install_origin_waits_for_the_first_save_to_settle() {
    let fixture = fixture().await;
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    // Simulate the gap between inserting the job and withdrawing it
    // after a failed write. A paused fixture keeps the worker idle.
    let changes = service.0.changes.lock().await;
    let creator = request(MODEL);
    let paused = recorded_job(MODEL, ModelJobPhase::Paused, 1);
    let record = JobRecord::new(paused, creator.command_id);
    service.state().jobs.push(Entry::new(record));
    let pending = service.handle(ModelCommand::InstallOrigin(creator));
    tokio::pin!(pending);
    tokio::select! {
        biased;
        _ = &mut pending => panic!("the lookup raced the first save"),
        () = std::future::ready(()) => {}
    }
    service.state().jobs.clear();
    drop(changes);
    assert_eq!(
        bounded(pending).await.unwrap_err().code,
        ErrorCode::NotFound
    );
    service.shutdown().await;
}

#[tokio::test]
async fn the_model_lock_is_shared_with_the_download_in_a_terminal() {
    let fixture = fixture().await;
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    // `quip model download` holds the lock: the job waits for it.
    let held = store.lock_model_download(MODEL).unwrap();
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    let waiting = until(&service, id, "the job waits for the lock", |job| {
        job.message.starts_with("Another Quip process")
    })
    .await;
    assert_eq!(waiting.phase, ModelJobPhase::Queued);
    assert_eq!(
        waiting.message,
        "Another Quip process is downloading Fixture qwen4-standard; the service tries again \
         every 1 s."
    );
    assert!(fixture.hub.http.requests().is_empty());
    drop(held);
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");

    // A running job holds it: `quip model download` cannot take it.
    let weights = Hub::path(OTHER, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let id = install(&service, request(OTHER)).await.id;
    stalled(&service, id).await;
    match store.lock_model_download(OTHER) {
        Err(SettingsError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
        Err(error) => panic!("expected a held lock, got {error}"),
        Ok(_) => panic!("the lock was free during the job"),
    }
    assert_eq!(cancel(&service, id).await.phase, ModelJobPhase::Cancelled);
    drop(store.lock_model_download(OTHER).unwrap());
    service.shutdown().await;
}

#[tokio::test]
async fn a_disk_without_room_for_the_model_and_its_margin_fails_before_downloading() {
    let fixture = fixture().await;
    let service = fixture.start(FakeDisk::free(1 << 30)).await;
    let id = install(&service, request(MODEL)).await.id;
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Failed, "{job:#?}");
    let failure = job.failure.unwrap();
    assert_eq!(failure.kind, ModelFailureKind::DiskSpace);
    assert!(failure.resumable);
    assert_eq!(failure.needed_bytes, Some(TOTAL + (2 << 30)));
    assert_eq!(failure.free_bytes, Some(1 << 30));
    assert!(
        job.message
            .starts_with("Not enough disk space for Fixture qwen4-standard: it needs "),
        "{}",
        job.message
    );
    // The terminal download keeps no margin, which the next step says.
    assert_eq!(
        job.next_step.unwrap(),
        format!(
            "Free {} there and run quip model install qwen4-standard again, which continues \
             from the files already downloaded; quip model download qwen4-standard downloads \
             in this terminal without the safety margin.",
            models::human_bytes(TOTAL + (2 << 30) - (1 << 30))
        )
    );
    assert!(fixture.hub.http.requests().is_empty());
    service.shutdown().await;
}

#[tokio::test]
async fn a_disk_that_fills_during_the_download_stops_it_and_keeps_the_files() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    // Room at the start; then, at the recheck, the disk is nearly full.
    // The files download side by side in no set order, so the recheck
    // comes only once every byte the hub sends before the stall is on
    // disk: the small file and the weights' first part.
    let environment = ModelEnvironment {
        recheck_bytes: 300 + SENT as u64,
        ..fixture.environment(FakeDisk::answers([PLENTY, 1 << 30]))
    };
    let service = ModelService::start(&fixture.paths, environment).await;
    let id = install(&service, request(MODEL)).await.id;
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Failed, "{job:#?}");
    assert_eq!(job.failure.unwrap().kind, ModelFailureKind::DiskSpace);
    assert!(
        job.message.starts_with("Not enough disk space"),
        "{}",
        job.message
    );
    assert_eq!(fixture.present(MODEL), 300 + SENT as u64);
    service.shutdown().await;
}

#[tokio::test]
async fn requests_the_service_cannot_take_are_refused_with_the_reason() {
    let fixture = fixture().await;
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let unknown = refused(&service, ModelCommand::Install(request("qwen9-huge"))).await;
    assert_eq!(unknown.code, ErrorCode::NotFound);
    assert_eq!(
        unknown.message,
        "qwen9-huge is not a curated model; quip model available lists them"
    );
    let missing = ModelJobId::new();
    for command in [
        ModelCommand::Job { job: missing },
        ModelCommand::Cancel { job: missing },
        ModelCommand::Pause { job: missing },
        ModelCommand::Resume { job: missing },
    ] {
        let error = refused(&service, command).await;
        assert_eq!(error.code, ErrorCode::NotFound);
        assert_eq!(error.message, format!("no model job {missing}"));
    }

    // Polling with the last revision is answered `unchanged` until a job
    // changes.
    let ModelReply::Jobs(empty) = list(&service, None).await else {
        panic!("expected the jobs");
    };
    assert!(empty.jobs.is_empty());
    assert_eq!(
        list(&service, Some(empty.revision)).await,
        ModelReply::Unchanged {
            revision: empty.revision
        }
    );
    let id = install(&service, request(MODEL)).await.id;
    let ModelReply::Jobs(listed) = list(&service, Some(empty.revision)).await else {
        panic!("a new job changes the revision");
    };
    assert_eq!(listed.jobs[0].id, id);
    settled(&service, id).await;
    service.shutdown().await;
    // Worded as a daemon's drain, so a client waits for the next daemon.
    let stopping = refused(&service, ModelCommand::Install(request(OTHER))).await;
    assert_eq!(stopping.code, ErrorCode::Busy);
    assert!(is_shutdown_refusal(&stopping), "{stopping:?}");
}

async fn ask(client: &mut Client, command: ModelCommand) -> ModelReply {
    reply(
        bounded(client.request(ClientAction::Models(Box::new(command))))
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn a_remote_inventory_reads_the_daemon_config_without_relaxing_model_changes() {
    use quip_types::models::ModelCatalog;

    let fixture = fixture().await;
    let (daemon, mut client) = fixture
        .daemon_with_options(ServeOptions {
            model_catalog: Some(|config| {
                config
                    .ends_with("config dir")
                    .then_some(ModelCatalog::ExternalEndpoint)
            }),
            models: Some(fixture.environment(FakeDisk::free(PLENTY))),
            ..ServeOptions::default()
        })
        .await;
    let expected = ModelReply::Inventory(Some(Box::new(ModelCatalog::ExternalEndpoint)));
    assert_eq!(ask(&mut client, ModelCommand::Inventory).await, expected);

    // A forwarded socket has local placeholder paths. The remote catalog
    // is available, but unconditional deletion still requires a local binding.
    let mut paths = fixture.paths.clone();
    paths.config = private_directory(&fixture.root.path().join("local config"));
    let mut local = Client::connect(&paths).await.unwrap();
    paths.remote = true;
    let mut remote = Client::connect(&paths).await.unwrap();
    assert_eq!(ask(&mut remote, ModelCommand::Inventory).await, expected);
    for (client, command) in [
        (&mut local, ModelCommand::Inventory),
        (
            &mut remote,
            ModelCommand::Remove {
                model: MODEL.into(),
                keep_files: false,
            },
        ),
    ] {
        let error = bounded(client.request(ClientAction::Models(Box::new(command))))
            .await
            .unwrap_err();
        assert!(matches!(error, RuntimeError::Remote(error) if error.code == ErrorCode::Conflict));
    }
    drop((client, local, remote));
    daemon.stop().await;
}

#[tokio::test]
async fn remote_install_tracks_the_host_job_and_verifies_the_location_on_retry() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let (daemon, client) = fixture.daemon(FakeDisk::free(PLENTY)).await;
    let mut paths = fixture.paths.clone();
    paths.config = private_directory(&fixture.root.path().join("laptop"));
    let mut local = Client::connect(&paths).await.unwrap();
    let install = request(MODEL);
    let error = bounded(
        local.request(ClientAction::Models(Box::new(ModelCommand::Install(
            install.clone(),
        )))),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, RuntimeError::Remote(error) if error.code == ErrorCode::Conflict));
    paths.remote = true;
    let mut remote = Client::connect(&paths).await.unwrap();
    let started = job(ask(&mut remote, ModelCommand::Install(install.clone())).await);
    let id = started.id;
    poll(&mut remote, id, "partial host download", |job| {
        job.progress.present_bytes >= 300 + SENT as u64
    })
    .await;
    assert_eq!(
        job(ask(&mut remote, ModelCommand::InstallOrigin(install)).await).id,
        id
    );
    let paused = job(ask(&mut remote, ModelCommand::Pause { job: id }).await);
    assert_eq!(paused.phase, ModelJobPhase::Paused);
    let cancelled = job(ask(&mut remote, ModelCommand::Cancel { job: id }).await);
    assert_eq!(cancelled.phase, ModelJobPhase::Cancelled);
    let retry = |destination| ModelCommand::RetryInstall {
        request: request(MODEL),
        job: id,
        destination,
    };
    let error =
        bounded(remote.request(ClientAction::Models(Box::new(retry(paths.config.clone())))))
            .await
            .unwrap_err();
    assert!(matches!(error, RuntimeError::Remote(error) if error.code == ErrorCode::Conflict));
    let retry = job(ask(&mut remote, retry(cancelled.destination.unwrap())).await);
    let installed = poll(&mut remote, retry.id, "host install", |job| {
        job.phase.is_finished()
    })
    .await;
    assert_eq!(installed.phase, ModelJobPhase::Installed);
    assert_eq!(installed.destination, Some(fixture.destination(MODEL)));
    fixture.assert_files(MODEL);
    assert_eq!(fs::read_dir(&paths.config).unwrap().count(), 0);
    drop((remote, local, client));
    daemon.stop().await;
}

#[tokio::test]
async fn a_busy_inventory_leaves_jobs_available_and_an_empty_catalog_is_an_answer() {
    let fixture = fixture().await;
    let mut environment = fixture.environment(FakeDisk::free(PLENTY));
    environment.catalog = Some(|_| None);
    let service = ModelService::start(&fixture.paths, environment).await;
    let held = service.0.catalog_reads.acquire().await.unwrap();
    let pending = service.handle(ModelCommand::Inventory);
    tokio::pin!(pending);
    let revision = tokio::select! {
        biased;
        _ = &mut pending => panic!("a second reader ran"),
        ModelReply::Jobs(jobs) = list(&service, None) => jobs.revision,
    };
    let error = bounded(pending).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    assert!(!refused_unread(&error));
    drop(held);
    assert_eq!(
        reply(service.handle(ModelCommand::Inventory).await.unwrap()),
        ModelReply::Inventory(None)
    );
    assert_eq!(
        list(&service, Some(revision)).await,
        ModelReply::Unchanged { revision }
    );
    service.shutdown().await;
}

#[tokio::test]
async fn a_daemon_without_an_inventory_reader_refuses_the_request_unread() {
    let fixture = fixture().await;
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let error = refused(&service, ModelCommand::Inventory).await;
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(refused_unread(&error));
    service.shutdown().await;
}

/// Poll the daemon until job `id` meets `condition`.
async fn poll(
    client: &mut Client,
    id: ModelJobId,
    what: &str,
    condition: impl Fn(&ModelJob) -> bool,
) -> ModelJob {
    bounded_for(DEFAULT, what, async {
        let mut revision = None;
        loop {
            match ask(
                client,
                ModelCommand::Jobs {
                    since_revision: revision,
                },
            )
            .await
            {
                ModelReply::Jobs(listed) => {
                    revision = Some(listed.revision);
                    let job = listed.jobs.into_iter().find(|job| job.id == id).unwrap();
                    if condition(&job) {
                        return job;
                    }
                }
                ModelReply::Unchanged { .. } => {}
                other => panic!("expected the jobs, got {other:?}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

/// Send `action` as JSON the way a client of another build would.
async fn raw(fixture: &Fixture, action: serde_json::Value) -> ProtocolError {
    let mut stream = BufReader::new(UnixStream::connect(fixture.paths.socket()).await.unwrap());
    let mut frame = serde_json::to_vec(&serde_json::json!({
        "version": PROTOCOL_VERSION,
        "request_id": CommandId::new(),
        "action": action,
    }))
    .unwrap();
    frame.push(b'\n');
    stream.get_mut().write_all(&frame).await.unwrap();
    let mut line = String::new();
    bounded(stream.read_line(&mut line)).await.unwrap();
    let response: ServerResponse = serde_json::from_str(&line).unwrap();
    response.result.unwrap_err()
}

#[tokio::test]
async fn a_daemon_restarted_mid_download_resumes_its_job() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let (daemon, mut client) = fixture.daemon(FakeDisk::free(PLENTY)).await;
    let started = job(ask(&mut client, ModelCommand::Install(request(MODEL))).await);
    poll(&mut client, started.id, "the transfer stalls", |job| {
        job.progress.present_bytes >= 300 + SENT as u64
    })
    .await;
    drop(client);
    daemon.stop().await;
    assert_eq!(
        read_jobs(&fixture.paths.state).unwrap()[0].phase,
        ModelJobPhase::Queued
    );

    let (daemon, mut client) = fixture.daemon(FakeDisk::free(PLENTY)).await;
    let installed = poll(&mut client, started.id, "the job finishes", |job| {
        job.phase.is_finished()
    })
    .await;
    assert_eq!(installed.phase, ModelJobPhase::Installed, "{installed:#?}");
    let requests = fixture.hub.requests_for(&weights);
    assert_eq!(requests.len(), 2);
    assert_eq!(resumed_from(&requests[1]), SENT as u64);
    fixture.assert_files(MODEL);
    let one = job(ask(&mut client, ModelCommand::Job { job: started.id }).await);
    assert_eq!(one, installed);
    let ModelReply::Jobs(listed) = ask(
        &mut client,
        ModelCommand::Jobs {
            since_revision: None,
        },
    )
    .await
    else {
        panic!("expected the jobs");
    };
    assert_eq!(
        ask(
            &mut client,
            ModelCommand::Jobs {
                since_revision: Some(listed.revision)
            }
        )
        .await,
        ModelReply::Unchanged {
            revision: listed.revision
        }
    );

    // A model request this daemon cannot read, as one from a later build,
    // is refused unread: the refusal a daemon from before model jobs gives
    // `models`, and one from before pausing gives `pause`, which clients
    // show as the state that it is older.
    for action in [
        serde_json::json!({"type": "models", "data": {"type": "remove", "data": {}}}),
        serde_json::json!({"type": "models_later", "data": {}}),
    ] {
        let error = raw(&fixture, action).await;
        assert!(refused_unread(&error), "{error:?}");
    }
    drop(client);
    daemon.stop().await;
}

/// Through a real daemon: a job paused mid-download stays paused when the
/// daemon restarts and continues from its partial file once resumed.
#[tokio::test]
async fn a_job_paused_through_the_daemon_stays_paused_across_a_restart() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let (daemon, mut client) = fixture.daemon(FakeDisk::free(PLENTY)).await;
    let started = job(ask(&mut client, ModelCommand::Install(request(MODEL))).await);
    poll(&mut client, started.id, "the transfer stalls", |job| {
        job.progress.present_bytes >= 300 + SENT as u64
    })
    .await;
    let held = job(ask(&mut client, ModelCommand::Pause { job: started.id }).await);
    assert_eq!(held.phase, ModelJobPhase::Paused, "{held:#?}");
    drop(client);
    daemon.stop().await;
    assert_eq!(
        read_jobs(&fixture.paths.state).unwrap()[0].phase,
        ModelJobPhase::Paused
    );

    let (daemon, mut client) = fixture.daemon(FakeDisk::free(PLENTY)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let still = job(ask(&mut client, ModelCommand::Job { job: started.id }).await);
    assert_eq!(still, held, "the restarted daemon leaves it paused");
    assert_eq!(fixture.hub.requests_for(&weights).len(), 1);
    ask(&mut client, ModelCommand::Resume { job: started.id }).await;
    let installed = poll(&mut client, started.id, "the job finishes", |job| {
        job.phase.is_finished()
    })
    .await;
    assert_eq!(installed.phase, ModelJobPhase::Installed, "{installed:#?}");
    let requests = fixture.hub.requests_for(&weights);
    assert_eq!(requests.len(), 2);
    assert_eq!(resumed_from(&requests[1]), SENT as u64);
    fixture.assert_files(MODEL);
    drop(client);
    daemon.stop().await;
}

/// Write `bytes` to `path` private to this user, as a download leaves it.
fn write_private(path: &Path, bytes: &[u8]) {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

/// The user saw a terminal handoff, but the last durable record still
/// tells the next daemon to resume the ordinary job.
async fn retry_after_failed_final_write(
    f: &Fixture,
    service: &ModelService,
) -> (ModelJobId, ModelCommand) {
    let store = service.0.store.as_ref().unwrap();
    let mut downloading = recorded_job(MODEL, ModelJobPhase::Downloading, 1);
    downloading.destination = Some(private_directory(&f.destination(MODEL)));
    let id = downloading.id;
    let record = JobRecord::new(downloading, CommandId::new());
    store.save(&record).unwrap();
    service.state().jobs.push(Entry::new(record));
    store.fail_writes.store(true, Ordering::SeqCst);
    service
        .finish(
            id,
            Outcome::NeedsTerminal {
                reason: "Source unavailable.".into(),
                transient: false,
            },
            None,
        )
        .await;
    let reviewed = service.job(id).unwrap();
    assert_eq!(reviewed.phase, ModelJobPhase::NeedsTerminal);
    assert_eq!(
        read_jobs(&f.paths.state).unwrap()[0].phase,
        ModelJobPhase::Downloading
    );
    let command = ModelCommand::RetryInstall {
        request: request(MODEL),
        job: id,
        destination: reviewed.destination.unwrap(),
    };
    (id, command)
}

fn change_retry_location(f: &Fixture) -> PathBuf {
    let changed = f.paths.config.join("new target");
    let mut settings = crate::Settings::default();
    settings
        .model_storage
        .locations
        .insert(MODEL.into(), changed.clone());
    SettingsStore::open(&f.paths.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
    changed
}

#[tokio::test]
async fn a_retry_sent_during_restart_rejects_the_same_job_at_a_different_location() {
    let f = fixture().await;
    let service = f.start(FakeDisk::free(PLENTY)).await;
    let (id, command) = retry_after_failed_final_write(&f, &service).await;
    service.shutdown().await;
    assert_eq!(
        refused(&service, command.clone()).await.code,
        ErrorCode::Busy
    );

    // The ordinary job follows the new setting and fails its disk check
    // before the pending retry reaches the replacement service.
    let changed = change_retry_location(&f);
    let restarted = f.start(FakeDisk::answers([0, PLENTY])).await;
    let resumed = settled(&restarted, id).await;
    assert_eq!(resumed.phase, ModelJobPhase::Failed);
    assert!(resumed.failure.as_ref().unwrap().resumable);
    assert_eq!(resumed.destination, Some(changed));
    assert_eq!(refused(&restarted, command).await.code, ErrorCode::Conflict);
    assert_eq!(restarted.state().jobs.len(), 1);
    restarted.shutdown().await;
    assert!(f.hub.http.requests().is_empty());
}

#[tokio::test]
async fn a_retry_first_saves_the_ended_job_even_after_a_failed_final_write() {
    let f = fixture().await;
    let service = f.start(FakeDisk::free(PLENTY)).await;
    let (id, command) = retry_after_failed_final_write(&f, &service).await;
    assert_eq!(
        refused(&service, command.clone()).await.code,
        ErrorCode::Internal
    );
    assert_eq!(service.state().jobs.len(), 1);
    assert_eq!(
        read_jobs(&f.paths.state).unwrap()[0].phase,
        ModelJobPhase::Downloading
    );

    let changed = change_retry_location(&f);
    let store = service.0.store.as_ref().unwrap();
    store.fail_writes.store(false, Ordering::SeqCst);
    let retry = job(reply(service.handle(command).await.unwrap()));
    let failed = settled(&service, retry.id).await;
    assert!(failed.message.contains("location changed"));
    service.shutdown().await;
    let saved = read_jobs(&f.paths.state).unwrap();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].phase, ModelJobPhase::NeedsTerminal);
    let restarted = f.start(FakeDisk::free(PLENTY)).await;
    assert_eq!(
        restarted.job(id).unwrap().phase,
        ModelJobPhase::NeedsTerminal
    );
    restarted.shutdown().await;
    assert!(!changed.exists());
    assert!(f.hub.http.requests().is_empty());
}

#[tokio::test]
async fn a_legacy_pause_survives_a_backward_clock_change() {
    for phase in [ModelJobPhase::Paused, ModelJobPhase::Downloading] {
        let f = fixture().await;
        let mut cancelled = recorded_job(MODEL, ModelJobPhase::Cancelled, 2_000);
        cancelled.destination = Some(private_directory(&f.destination(MODEL)));
        write_record(&f.paths, &cancelled);
        // Older services used wall time even if it moved backwards.
        let paused = recorded_job(MODEL, phase, 1_000);
        write_record(&f.paths, &paused);
        let service = f.start(FakeDisk::free(PLENTY)).await;
        assert_eq!(service.job(paused.id).unwrap().phase, ModelJobPhase::Paused);
        let retry = ModelCommand::RetryInstall {
            request: request(MODEL),
            job: cancelled.id,
            destination: cancelled.destination.unwrap(),
        };
        assert_eq!(refused(&service, retry).await.code, ErrorCode::Conflict);
        assert_eq!(service.job(paused.id).unwrap().phase, ModelJobPhase::Paused);
        service.shutdown().await;
        assert!(f.hub.http.requests().is_empty());
        assert_eq!(
            read_jobs(&f.paths.state).unwrap()[0].phase,
            ModelJobPhase::Paused
        );
    }
}

#[tokio::test]
async fn a_superseded_retry_stays_stopped_after_a_rollback_and_upgrade() {
    let f = fixture().await;
    let older = recorded_job(MODEL, ModelJobPhase::Downloading, 1);
    let mut record = JobRecord::new(older.clone(), CommandId::new());
    record.retry_destination = Some(f.destination(MODEL));
    JobStore::open(&f.paths.state)
        .unwrap()
        .save(&record)
        .unwrap();
    // The intervening daemon skipped the unfamiliar retry record.
    let newer = recorded_job(MODEL, ModelJobPhase::Cancelled, 2);
    write_record(&f.paths, &newer);
    let service = f.start(FakeDisk::free(PLENTY)).await;
    let prior = service.job(older.id).unwrap();
    assert_eq!(prior.phase, ModelJobPhase::Cancelled);
    assert!(prior.message.contains("newer"));
    assert_eq!(service.job(newer.id).unwrap(), newer);
    service.shutdown().await;
    assert!(f.hub.http.requests().is_empty());
    assert_eq!(
        read_jobs(&f.paths.state).unwrap()[0].phase,
        ModelJobPhase::Cancelled
    );
}

#[tokio::test]
async fn a_picker_retry_cannot_follow_a_changed_destination_even_after_a_restart() {
    for queued in [false, true] {
        let f = fixture().await;
        let initial = f.start(FakeDisk::free(0)).await;
        let previous = install(&initial, request(MODEL)).await;
        let previous = settled(&initial, previous.id).await;
        assert_eq!(previous.phase, ModelJobPhase::Failed);
        assert!(previous.failure.as_ref().unwrap().resumable);
        let reviewed = f.destination(MODEL);
        assert_eq!(previous.destination.as_ref(), Some(&reviewed));
        initial.shutdown().await;

        let store = SettingsStore::open(&f.paths.config).unwrap();
        let changed = f.paths.config.join("other destination");
        let relocate = || {
            let mut settings = crate::Settings::default();
            settings
                .model_storage
                .locations
                .insert(MODEL.into(), changed.clone());
            store.initialize(settings).unwrap();
        };
        let command = ModelCommand::RetryInstall {
            request: request(MODEL),
            job: previous.id,
            destination: reviewed.clone(),
        };
        let service = f.start(FakeDisk::free(PLENTY)).await;
        let lock = store.lock_model_download(MODEL).unwrap();
        if !queued {
            relocate();
        }
        let started = job(reply(service.handle(command.clone()).await.unwrap()));
        let service = if queued {
            until(&service, started.id, "retry waiting for lock", |job| {
                job.message.starts_with("Another Quip process")
            })
            .await;
            service.shutdown().await;
            assert_eq!(
                record(&f.paths, &started)["retry_destination"],
                serde_json::json!(reviewed)
            );
            relocate();
            f.start(FakeDisk::free(PLENTY)).await
        } else {
            service
        };
        drop(lock);
        let stopped = settled(&service, started.id).await;
        assert_eq!(stopped.phase, ModelJobPhase::Failed, "{stopped:?}");
        assert!(!stopped.failure.as_ref().unwrap().resumable);
        assert!(stopped.message.contains("location changed"));
        assert!(
            stopped
                .next_step
                .as_ref()
                .unwrap()
                .contains("/model install")
        );
        assert_eq!(
            job(reply(service.handle(command).await.unwrap())).id,
            stopped.id
        );
        assert!(!changed.exists());
        assert!(f.hub.http.requests().is_empty());
        service.shutdown().await;
        assert!(
            record(&f.paths, &stopped)
                .get("retry_destination")
                .is_none()
        );
    }
}

#[tokio::test]
async fn a_retry_uses_its_reviewed_job_once_and_rejects_an_outdated_result() {
    let f = fixture().await;
    let mut previous = recorded_job(MODEL, ModelJobPhase::Cancelled, 1);
    previous.destination = Some(private_directory(&f.destination(MODEL)));
    write_record(&f.paths, &previous);
    let service = f.start(FakeDisk::free(PLENTY)).await;
    let retry = || ModelCommand::RetryInstall {
        request: request(MODEL),
        job: previous.id,
        destination: previous.destination.clone().unwrap(),
    };
    let command = retry();
    let started = job(reply(service.handle(command.clone()).await.unwrap()));
    let installed = settled(&service, started.id).await;
    assert_eq!(installed.phase, ModelJobPhase::Installed, "{installed:?}");
    assert_eq!(installed.destination, previous.destination);
    f.assert_files(MODEL);
    assert_eq!(
        job(reply(service.handle(command).await.unwrap())).id,
        installed.id
    );
    assert_eq!(refused(&service, retry()).await.code, ErrorCode::Conflict);
    service.shutdown().await;
}

/// A job takes the location saved when it runs and never writes the
/// settings. A download in a terminal that installed the model elsewhere
/// while the job waited leaves the job nothing to download.
#[tokio::test]
async fn a_waiting_job_installs_where_the_model_is_saved_when_it_runs_and_writes_no_settings() {
    let fixture = fixture().await;
    fixture
        .hub
        .fault(&Hub::path(MODEL, WEIGHTS), Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let first = install(&service, request(MODEL)).await;
    stalled(&service, first.id).await;
    let waiting = install(&service, request(OTHER)).await;
    assert_eq!(waiting.phase, ModelJobPhase::Queued);

    // Meanwhile `quip model download OTHER --destination ELSEWHERE` saves
    // that location under the model's lock and installs the model there.
    let elsewhere = private_directory(&fixture.root.path().join("elsewhere"));
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    {
        let _lock = store.lock_model_download(OTHER).unwrap();
        let entry = catalog_entry(OTHER).unwrap();
        storage::model_destination(&store, &fixture.paths.config, entry, Some(&elsewhere)).unwrap();
        for file in FILES {
            write_private(&elsewhere.join(file), &content(OTHER, file));
        }
        fixture
            .source
            .verify(
                &fixture.paths.config,
                OTHER,
                &elsewhere,
                &DownloadCancellation::new(),
                &mut |_| {},
            )
            .unwrap();
    }
    let settings = fixture.paths.config.join("settings.toml");
    let saved = fs::read(&settings).unwrap();

    assert_eq!(
        cancel(&service, first.id).await.phase,
        ModelJobPhase::Cancelled
    );
    let installed = settled(&service, waiting.id).await;
    assert_eq!(installed.phase, ModelJobPhase::Installed, "{installed:#?}");
    assert_eq!(installed.destination.as_deref(), Some(elsewhere.as_path()));
    assert!(
        fixture
            .hub
            .http
            .requests()
            .iter()
            .all(|request| !request.path().starts_with("/qwen4-abliterated/")),
        "nothing downloads again"
    );
    assert!(!fixture.destination(OTHER).exists());
    assert_eq!(
        fs::read(&settings).unwrap(),
        saved,
        "the service writes no settings"
    );
    service.shutdown().await;
}

/// A cancel that comes as the worker claims a job stops it before it
/// starts: the job is claimed with its choice, so the cancel finds it
/// running and stops it there.
#[tokio::test]
async fn a_cancel_as_the_job_is_claimed_stops_it_before_anything_downloads() {
    let fixture = fixture().await;
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    // A job the worker was not told about, which this test claims the way
    // the worker does.
    let queued = recorded_job(MODEL, ModelJobPhase::Queued, crate::now_ms());
    service
        .state()
        .jobs
        .push(Entry::new(JobRecord::new(queued.clone(), CommandId::new())));
    let Next::Run(id, token) = service.next() else {
        panic!("the queued job is claimed");
    };
    assert_eq!(id, queued.id);
    assert!(
        matches!(service.next(), Next::Idle),
        "one job runs at a time"
    );
    let cancelling = tokio::spawn({
        let service = service.clone();
        async move { service.handle(ModelCommand::Cancel { job: id }).await }
    });
    bounded(async {
        while !token.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    service.run(id, token).await;
    let cancelled = job(reply(bounded(cancelling).await.unwrap().unwrap()));
    assert_eq!(cancelled.phase, ModelJobPhase::Cancelled, "{cancelled:#?}");
    assert!(fixture.hub.http.requests().is_empty());
    assert!(!fixture.destination(MODEL).exists());
    service.shutdown().await;
}

/// Pruning keeps the newest finished jobs and never removes a record whose
/// phase this build does not know, such as a later build's job left by a
/// rollback.
#[tokio::test]
async fn pruning_keeps_the_newest_finished_jobs_and_every_phase_it_does_not_know() {
    let fixture = fixture().await;
    let now = crate::now_ms();
    let later = recorded_job(MODEL, ModelJobPhase::Queued, now - 1000);
    let later_text = serde_json::to_string(&JobRecord::new(later.clone(), CommandId::new()))
        .unwrap()
        .replace(r#""phase":"queued""#, r#""phase":"unpacking""#);
    JobStore::open(&fixture.paths.state).unwrap();
    let later_path = jobs_directory(&fixture.paths.state).join(format!("{}.json", later.id));
    write_private(&later_path, later_text.as_bytes());
    let cancelled: Vec<ModelJob> = (0..=KEPT_FINISHED_JOBS as u64)
        .map(|index| recorded_job(OTHER, ModelJobPhase::Cancelled, now + index))
        .collect();
    for job in &cancelled {
        write_record(&fixture.paths, job);
    }
    let file =
        |job: &ModelJob| jobs_directory(&fixture.paths.state).join(format!("{}.json", job.id));

    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    assert_eq!(
        service.job(later.id).map(|job| job.phase),
        Some(ModelJobPhase::Unknown)
    );
    // The new job is not the later build's: this build cannot run that one.
    let id = install(&service, request(MODEL)).await.id;
    assert_ne!(id, later.id);
    assert!(
        !file(&cancelled[0]).exists(),
        "the oldest finished job goes"
    );
    assert_eq!(settled(&service, id).await.phase, ModelJobPhase::Installed);
    bounded(async {
        while file(&cancelled[1]).exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    service.shutdown().await;
    assert_eq!(fs::read_to_string(&later_path).unwrap(), later_text);
    for job in &cancelled[2..] {
        assert!(file(job).exists(), "{job:#?}");
    }
    let recorded = read_jobs(&fixture.paths.state).unwrap();
    let finished = recorded
        .iter()
        .filter(|job| job.phase.is_finished())
        .count();
    assert_eq!(finished, KEPT_FINISHED_JOBS);
    assert!(recorded.iter().any(|job| job.id == later.id));
}

/// A revision from an earlier service, even one started in the same
/// second with the same jobs, is never answered `unchanged`.
#[tokio::test]
async fn a_restarted_service_never_answers_unchanged_to_an_earlier_revision() {
    let fixture = fixture().await;
    let first = fixture.start(FakeDisk::free(PLENTY)).await;
    let ModelReply::Jobs(before) = list(&first, None).await else {
        panic!("expected the jobs");
    };
    first.shutdown().await;
    let started = Instant::now();
    let second = fixture.start(FakeDisk::free(PLENTY)).await;
    let ModelReply::Jobs(after) = list(&second, Some(before.revision)).await else {
        panic!(
            "a new service answered an earlier service's revision unchanged ({:?} later)",
            started.elapsed()
        );
    };
    assert_ne!(after.revision, before.revision);
    assert_eq!(after.jobs, before.jobs);
    second.shutdown().await;
}

/// A cancel whose record cannot be written says that it may not outlast
/// the service; once writes work, cancelling again writes it.
#[tokio::test]
async fn a_cancel_whose_record_cannot_be_written_says_it_may_not_last() {
    let fixture = fixture().await;
    fixture
        .hub
        .fault(&Hub::path(MODEL, WEIGHTS), Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    let running = stalled(&service, id).await;
    let store = service.0.store.as_ref().unwrap();
    store.fail_writes.store(true, Ordering::SeqCst);
    let cancelled = cancel(&service, id).await;
    assert_eq!(cancelled.phase, ModelJobPhase::Cancelled, "{cancelled:#?}");
    let step = cancelled.next_step.clone().unwrap();
    assert_eq!(
        step,
        format!(
            "The cancel could not be written to the job's record (injected write failure), so \
             the job starts again if the Quip service restarts; quip model cancel {id} stops it \
             then. quip model install qwen4-standard continues from the files already \
             downloaded."
        )
    );
    assert_eq!(
        record(&fixture.paths, &running)["job"]["phase"],
        "downloading"
    );

    store.fail_writes.store(false, Ordering::SeqCst);
    let again = cancel(&service, id).await;
    assert_eq!(
        again.next_step.as_deref(),
        Some("quip model install qwen4-standard continues from the files already downloaded.")
    );
    assert_eq!(
        record(&fixture.paths, &running)["job"]["phase"],
        "cancelled"
    );
    service.shutdown().await;
}

#[tokio::test]
async fn a_cancel_that_cannot_be_saved_preserves_a_recorded_pause_after_restart() {
    let fixture = fixture().await;
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let _held = store.lock_model_download(MODEL).unwrap();
    let mut service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    let paused = pause(&service, id).await;
    assert_eq!(paused.phase, ModelJobPhase::Paused);
    // The original service remembers its successful write. The next one
    // learns of the pause from the saved record.
    for _ in 0..2 {
        let store = service.0.store.as_ref().unwrap();
        store.fail_writes.store(true, Ordering::SeqCst);
        let cancelled = cancel(&service, paused.id).await;
        assert_eq!(cancelled.phase, ModelJobPhase::Cancelled);
        let step = cancelled.next_step.as_deref().unwrap();
        assert!(
            step.contains("stays paused if the Quip service restarts"),
            "{step}"
        );
        assert!(
            step.contains(&format!("quip model cancel {}", paused.id)),
            "{step}"
        );
        assert_eq!(cancel(&service, id).await, cancelled);
        service.shutdown().await;
        service = fixture.start(FakeDisk::free(PLENTY)).await;
        assert_eq!(service.job(paused.id).unwrap(), paused);
    }
    service.shutdown().await;
}

/// Another download writing the model's directory without its lock makes
/// the job wait, as a held lock does.
#[tokio::test]
async fn a_directory_another_download_writes_makes_the_job_wait() {
    let fixture = fixture().await;
    let destination = private_directory(&fixture.destination(MODEL));
    let staging = private_directory(&destination.join(".quip-download"));
    let held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(staging.join("lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    let waiting = until(&service, id, "the job waits for the directory", |job| {
        job.message.starts_with("Another Quip process")
    })
    .await;
    assert_eq!(waiting.phase, ModelJobPhase::Queued);
    assert!(fixture.hub.http.requests().is_empty());
    drop(held);
    let job = settled(&service, id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");
    fixture.assert_files(MODEL);
    service.shutdown().await;
}

/// A disk that fills while files are written fails the job as a disk
/// state with the free space, whichever layer reports it.
#[tokio::test]
async fn a_full_disk_while_writing_is_a_disk_state() {
    let fixture = fixture().await;
    let service = fixture.start(FakeDisk::free(1 << 20)).await;
    let full = || io::Error::from_raw_os_error(rustix::io::Errno::NOSPC.raw_os_error());
    for error in [
        DownloadError::Io(full()),
        DownloadError::Io(io::Error::from(ErrorKind::StorageFull)),
        DownloadError::Artifact {
            path: WEIGHTS.into(),
            remote: None,
            source: Box::new(DownloadError::Io(full())),
        },
    ] {
        let Outcome::Failed {
            failure,
            message,
            next_step,
        } = service
            .download_failure("Fixture qwen4-standard", MODEL, "/models/here", &error)
            .await
        else {
            panic!("{error} is a failure");
        };
        assert_eq!(failure.kind, ModelFailureKind::DiskSpace, "{error}");
        assert!(failure.resumable);
        assert_eq!(failure.free_bytes, Some(1 << 20));
        assert_eq!(
            message,
            "The disk holding /models/here filled up while Fixture qwen4-standard downloaded \
             (1.0 MB free)."
        );
        assert!(next_step.unwrap().starts_with("Free space there"));
    }
    // Other local failures are not about the disk.
    let other = DownloadError::Io(io::Error::from(ErrorKind::PermissionDenied));
    let Outcome::Failed { failure, .. } = service
        .download_failure("Fixture qwen4-standard", MODEL, "/models/here", &other)
        .await
    else {
        panic!("a failure");
    };
    assert_eq!(failure.kind, ModelFailureKind::Download);
    assert!(matches!(
        service
            .download_failure(
                "Fixture qwen4-standard",
                MODEL,
                "/models/here",
                &DownloadError::Busy
            )
            .await,
        Outcome::Busy
    ));
    service.shutdown().await;
}

/// The design's case: a chat keeps answering while a model downloads in
/// the same daemon.
#[tokio::test]
async fn a_chat_answers_while_a_model_installs() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        provider.local_addr().unwrap()
    );
    let answer = "Answered during the download.";
    let model = tokio::spawn(async move {
        let (stream, _) = provider.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert!(stream.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        let chunk = serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": answer}, "finish_reason": "stop"}]
        });
        let events = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{events}",
            events.len()
        );
        let mut stream = stream.into_inner();
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    });
    let execution = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    let (daemon, mut client) = fixture
        .daemon_with(FakeDisk::free(PLENTY), Some(execution))
        .await;
    let started = job(ask(&mut client, ModelCommand::Install(request(MODEL))).await);
    poll(&mut client, started.id, "the transfer stalls", |job| {
        job.progress.present_bytes >= 300 + SENT as u64
    })
    .await;

    let cwd = private_directory(&fixture.root.path().join("project"));
    let opened = bounded(client.request(ClientAction::OpenEphemeral {
        request: Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: cwd.to_string_lossy().into_owned(),
            name: String::new(),
            environment: None,
            tools: None,
        })),
        environment: InlineEnvironment(String::new()),
    }))
    .await
    .unwrap();
    let ServerResult::Command(opened) = opened else {
        panic!("expected the chat, got {opened:?}");
    };
    let CommandResult::Session(session) = opened.result else {
        panic!("expected the chat");
    };
    let turn = bounded(
        client.request(ClientAction::StartTurn(Box::new(CommandRequest::new(
            Command::BeginTurn {
                id: RunId::new(),
                session_id: session.id,
                branch_id: session.active_branch,
                expected_revision: 0,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "Are you there?"),
                from_queue: None,
                supersede: None,
            },
        )))),
    )
    .await
    .unwrap();
    let ServerResult::Command(turn) = turn else {
        panic!("expected the turn, got {turn:?}");
    };
    let CommandResult::Run(run) = turn.result else {
        panic!("expected the run");
    };
    let finished = bounded_for(DEFAULT, "the chat's turn", async {
        loop {
            let ServerResult::Run(run) = client
                .request(ClientAction::GetRun { run_id: run.id })
                .await
                .unwrap()
            else {
                panic!("expected the run");
            };
            if !matches!(run.state, RunState::Running | RunState::Waiting) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(finished.state, RunState::Completed, "{:?}", finished.reason);
    bounded(model).await.unwrap();

    // The download is where it was, still running.
    let during = job(ask(&mut client, ModelCommand::Job { job: started.id }).await);
    assert_eq!(during.phase, ModelJobPhase::Downloading, "{during:#?}");
    let cancelled = job(ask(&mut client, ModelCommand::Cancel { job: started.id }).await);
    assert_eq!(cancelled.phase, ModelJobPhase::Cancelled);
    drop(client);
    daemon.stop().await;
}

/// The CI rule, here too: the service's model code never names the Pirate
/// Face mirror's module or fetch, so it cannot reach the fallback.
#[test]
fn the_model_service_never_names_the_mirror() {
    let reach = [
        ["mirror", "::"].concat(),
        ["::", "mirror"].concat(),
        ["fetch", "_model"].concat(),
        ["Fallback", "::On"].concat(),
    ];
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut sources = vec![root.join("models.rs")];
    let mut pending = vec![root.join("models")];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                sources.push(path);
            }
        }
    }
    assert!(sources.len() >= 7, "{sources:?}");
    for path in sources {
        let text = fs::read_to_string(&path).unwrap();
        for (number, line) in text.lines().enumerate() {
            let bytes = line.as_bytes();
            for pattern in &reach {
                for (at, _) in line.match_indices(pattern.as_str()) {
                    let end = at + pattern.len();
                    let starts_word = pattern.as_bytes()[0] != b':';
                    let ends_word = !pattern.ends_with(':');
                    let before = starts_word && at > 0 && word(bytes[at - 1]);
                    let after = ends_word && end < bytes.len() && word(bytes[end]);
                    assert!(
                        before || after,
                        "{}:{}: the model service names the mirror: {}",
                        path.display(),
                        number + 1,
                        line.trim()
                    );
                }
            }
        }
    }
}

/// The catalog source the daemon uses: the platform's pinned files, and a
/// model whose receipt matches counts as installed without reading them.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
#[test]
fn the_catalog_source_plans_the_pinned_files_and_trusts_a_matching_receipt() {
    use super::{
        source::{CatalogSource, PlanError},
        storage::platform_weights,
    };
    let root = tempfile::tempdir().unwrap();
    let config = root.path().canonicalize().unwrap().join("config");
    fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
    let weights = config.join("models").join(MODEL);

    let plan = CatalogSource.plan(MODEL).unwrap();
    assert_eq!(plan.entry.id, MODEL);
    assert!(plan.manifest.total_bytes() > 1 << 30);
    assert_eq!(
        CatalogSource.plan("qwen9-huge").err(),
        Some(PlanError::UnknownModel)
    );

    assert!(CatalogSource.verified(&config, MODEL, &weights).is_none());
    platform_weights::sparse_verified_fixture(&config, MODEL, &weights);
    let canonical = weights.canonicalize().unwrap();
    assert_eq!(
        CatalogSource
            .verified(&config, MODEL, &weights)
            .map(|install| install.location),
        Some(canonical.clone())
    );
    assert!(CatalogSource.verified(&config, OTHER, &weights).is_none());

    // Verifying goes through the receipts `quip model download` writes: a
    // directory whose receipt matches is checked again without hashing,
    // and keeps its receipt. On Linux the check also reads each GGUF
    // header, which the sparse stand-ins do not have.
    let verified = CatalogSource.verify(
        &config,
        MODEL,
        &weights,
        &DownloadCancellation::new(),
        &mut |_| {},
    );
    if cfg!(target_os = "linux") {
        assert!(verified.is_err(), "{verified:?}");
    } else {
        assert_eq!(verified, Ok(canonical.clone()));
    }
    assert_eq!(
        platform_weights::verified_model_path(&config, MODEL, &weights).unwrap(),
        canonical
    );
    // A file of another size fails at once, and loses its receipt's match.
    let other = config.join("models").join(OTHER);
    platform_weights::sparse_verified_fixture(&config, OTHER, &other);
    let first = &plan_files(OTHER)[0];
    fs::OpenOptions::new()
        .write(true)
        .open(other.join(first.path()))
        .unwrap()
        .set_len(first.size() - 1)
        .unwrap();
    let refused = CatalogSource.verify(
        &config,
        OTHER,
        &other,
        &DownloadCancellation::new(),
        &mut |_| {},
    );
    assert!(refused.is_err(), "{refused:?}");
    assert!(CatalogSource.verified(&config, OTHER, &other).is_none());
    assert!(platform_weights::verified_model_path(&config, OTHER, &other).is_err());
}

/// The pinned files of `model` on this platform.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn plan_files(model: &str) -> Vec<quip_models::download::Artifact> {
    use super::source::CatalogSource;
    CatalogSource
        .plan(model)
        .unwrap()
        .manifest
        .artifacts()
        .to_vec()
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[tokio::test]
async fn the_service_checks_the_displayed_removal_revision_before_withdrawal() {
    check_removal_revision(false).await;
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[tokio::test]
async fn remote_install_removal_requires_the_displayed_host_revision() {
    check_removal_revision(true).await;
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
async fn check_removal_revision(remote: bool) {
    use crate::models::storage::{platform_manifest, platform_weights};
    let f = fixture().await;
    let config = &f.paths.config;
    let weights = config.join("models").join(MODEL);
    platform_weights::sparse_verified_fixture(config, MODEL, &weights);
    let (daemon, mut client) = f.daemon(FakeDisk::free(PLENTY)).await;
    if remote {
        let mut paths = f.paths.clone();
        paths.config = private_directory(&f.root.path().join("laptop"));
        paths.remote = true;
        client = Client::connect(&paths).await.unwrap();
    }
    let query = ModelCommand::PreviewRemoval {
        model: MODEL.into(),
    };
    let ModelReply::RemovalPreview(plan) = ask(&mut client, query.clone()).await else {
        panic!("expected a preview");
    };
    assert_eq!(plan.model, MODEL);
    assert!(plan.owned);
    let manifest = platform_manifest(catalog_entry(MODEL).unwrap()).unwrap();
    assert_eq!(plan.removable_bytes, manifest.total_bytes());
    let rejected = client
        .request(ClientAction::Models(Box::new(
            ModelCommand::ConfirmRemoval {
                model: MODEL.into(),
                revision: "stale".into(),
            },
        )))
        .await;
    assert!(
        matches!(rejected, Err(crate::RuntimeError::Remote(error)) if error.code == ErrorCode::Conflict)
    );
    assert!(platform_weights::verified_model_path(config, MODEL, &weights).is_ok());
    assert_eq!(
        ask(&mut client, query).await,
        ModelReply::RemovalPreview(plan.clone())
    );
    let result = ask(
        &mut client,
        ModelCommand::ConfirmRemoval {
            model: MODEL.into(),
            revision: plan.revision,
        },
    )
    .await;
    assert!(
        matches!(result, ModelReply::Removed { removed_bytes, .. } if removed_bytes == manifest.total_bytes())
    );
    assert!(platform_weights::verified_model_path(config, MODEL, &weights).is_err());
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn an_older_clock_cannot_restart_a_retry_over_a_legacy_pause() {
    for phase in [ModelJobPhase::Paused, ModelJobPhase::Downloading] {
        let f = fixture().await;
        let guarded = recorded_job(MODEL, ModelJobPhase::Downloading, 2_000);
        let mut record = JobRecord::new(guarded.clone(), CommandId::new());
        record.retry_destination = Some(private_directory(&f.destination(MODEL)));
        JobStore::open(&f.paths.state)
            .unwrap()
            .save(&record)
            .unwrap();
        let legacy = recorded_job(MODEL, phase, 1_000);
        write_record(&f.paths, &legacy);
        for _ in 0..2 {
            let service = f.start(FakeDisk::free(PLENTY)).await;
            let prior = service.job(guarded.id).unwrap();
            let saved = service.job(legacy.id).unwrap();
            service.shutdown().await;
            assert_eq!(prior.phase, ModelJobPhase::Cancelled);
            assert_eq!(saved.phase, ModelJobPhase::Paused);
            assert!(f.hub.http.requests().is_empty());
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn an_existing_alternate_install_reports_its_verified_tier_and_size() {
    let fixture = fixture().await;
    let entry = quip_models::catalog::catalog_entry(MODEL).unwrap();
    let tier = quip_models::catalog::find_tier(quip_models::catalog::linux_ladder(entry), "Q4_K_M")
        .unwrap();
    let weights = fixture.destination(MODEL);
    storage::platform_weights::sparse_tier_fixture(&fixture.paths.config, MODEL, &weights, tier.id);
    let mut environment = fixture.environment(FakeDisk::free(0));
    environment.source = Arc::new(super::CatalogSource);
    let service = ModelService::start(&fixture.paths, environment).await;
    let queued = install(&service, request(MODEL)).await;
    let installed = settled(&service, queued.id).await;
    assert_eq!(installed.phase, ModelJobPhase::Installed, "{installed:#?}");
    assert_eq!(installed.name, storage::linux_tier_name(entry, tier.id));
    assert!(installed.message.contains("Q4_K_M"));
    assert_eq!(installed.progress.total_bytes, tier.total_bytes());
    assert_eq!(installed.progress.present_bytes, tier.total_bytes());
    assert_eq!(installed.progress.verified_bytes, tier.total_bytes());
    assert!(
        !weights
            .join(quip_models::catalog::linux_model_files(entry).weights)
            .exists()
    );
    service.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_different_tier_blocks_default_downloads_before_saving_or_writing() {
    use quip_models::catalog::{catalog_entry, find_tier, linux_ladder};
    let fixture = fixture().await;
    let config = &fixture.paths.config;
    let store = SettingsStore::open(config).unwrap();
    let model = catalog_entry(MODEL).unwrap();
    let path = fixture.destination(MODEL);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)
        .unwrap();
    let q4 = find_tier(linux_ladder(model), "Q4_K_M")
        .unwrap()
        .linux_files()
        .unwrap();
    let file = path.join(q4.weights);
    std::os::unix::fs::symlink("missing", &file).unwrap();
    assert!(matches!(
        storage::model_destination(&store, config, model, Some(&path)),
        Err(storage::StorageError::DifferentWeights)
    ));
    assert!(matches!(store.load(), Err(SettingsError::Missing)));
    fs::remove_file(&file).unwrap();
    fs::write(&file, b"partial").unwrap();
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let job = install(&service, request(MODEL)).await;
    let refused = settled(&service, job.id).await;
    assert_eq!(refused.phase, ModelJobPhase::Failed, "{refused:#?}");
    assert!(refused.message.contains("separate directory"));
    assert_eq!(fs::read(&file).unwrap(), b"partial");
    assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
    service.shutdown().await;
}

#[cfg(target_os = "linux")]
async fn assert_separate_download(f: &Fixture, model: &str, has_receipt: bool) {
    use crate::models::remove::{StoreCheck, inspect};

    let config = &f.paths.config;
    let path = f.destination(model);
    let store = SettingsStore::open(config).unwrap();
    let entry = catalog_entry(model).unwrap();
    assert!(matches!(
        storage::model_destination(&store, config, entry, Some(&path)),
        Err(storage::StorageError::DifferentWeights)
    ));
    assert!(matches!(store.load(), Err(SettingsError::Missing)));
    let checks = inspect(&f.paths);
    assert!(
        checks.iter().any(|check| {
            let text = match check {
                StoreCheck::Failed(text) if has_receipt => text,
                StoreCheck::Notice(text) if !has_receipt => text,
                _ => return false,
            };
            text.contains(&format!(
                "quip model download {model} --destination DIRECTORY"
            )) && text.contains("Q3_K_M")
                && !text.contains("to repair it")
        }),
        "{checks:?}"
    );

    let service = f.start(FakeDisk::free(PLENTY)).await;
    let job = install(&service, request(model)).await;
    let refused = settled(&service, job.id).await;
    service.shutdown().await;
    assert_eq!(refused.phase, ModelJobPhase::Failed, "{refused:#?}");
    assert!(refused.message.contains("separate directory"));
    assert!(f.hub.http.requests().is_empty());
    assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
    assert!(matches!(store.load(), Err(SettingsError::Missing)));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn missing_alternate_weights_keep_the_original_tier_until_the_directory_is_replaced() {
    use crate::{engine::weight_removal::receipt_digest, settings::filesystem::Directory};

    for model in [MODEL, OTHER] {
        let f = fixture().await;
        let config = &f.paths.config;
        let path = f.destination(model);
        let entry = catalog_entry(model).unwrap();
        storage::platform_weights::sparse_tier_fixture(config, model, &path, "Q4_K_M");
        let files = storage::platform_weights::verified_weights(config, model, &path)
            .unwrap()
            .tier
            .files;
        let records = Directory::open(config).unwrap().unwrap();
        let original = receipt_digest(&records, model, &path).unwrap();
        fs::remove_file(path.join(files.weights)).unwrap();
        assert_separate_download(&f, model, true).await;
        assert!(path.join(files.projector.unwrap()).is_file());
        assert_eq!(receipt_digest(&records, model, &path).unwrap(), original);

        // Reusing a pathname does not turn a new directory into the old store.
        fs::rename(&path, config.join("previous")).unwrap();
        private_directory(&path);
        storage::check_default_download(config, entry, &path).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_foreign_projector_blocks_the_download_even_as_a_dangling_link() {
    use quip_models::catalog::linux_model_files;

    for (model, other) in [(MODEL, OTHER), (OTHER, MODEL)] {
        for link in [false, true] {
            let f = fixture().await;
            let path = private_directory(&f.destination(model));
            let file = path.join(
                linux_model_files(catalog_entry(other).unwrap())
                    .projector
                    .unwrap(),
            );
            if link {
                std::os::unix::fs::symlink("missing", &file).unwrap();
            } else {
                fs::write(&file, b"partial").unwrap();
            }
            assert_separate_download(&f, model, false).await;
            assert_eq!(file.is_symlink(), link);
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn default_repairs_accept_their_own_projector_with_or_without_a_receipt() {
    use crate::models::remove::{StoreCheck, inspect};
    use quip_models::catalog::linux_model_files;

    for model in [MODEL, OTHER] {
        let f = fixture().await;
        let config = &f.paths.config;
        let path = private_directory(&f.destination(model));
        let entry = catalog_entry(model).unwrap();
        let files = linux_model_files(entry);
        fs::write(path.join(files.projector.unwrap()), b"partial").unwrap();
        storage::check_default_download(config, entry, &path).unwrap();
        fs::remove_file(path.join(files.projector.unwrap())).unwrap();
        storage::platform_weights::sparse_verified_fixture(config, model, &path);
        fs::remove_file(path.join(files.weights)).unwrap();
        storage::check_default_download(config, entry, &path).unwrap();
        assert!(inspect(&f.paths).iter().any(|check| matches!(check,
            StoreCheck::Failed(text) if text.contains(&format!("quip model download {model} to repair it"))
        )));
    }
}
