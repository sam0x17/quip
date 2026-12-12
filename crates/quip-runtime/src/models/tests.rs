//! The model job service against a loopback Hugging Face ([`hub`]):
//! installs, resumed transfers, refusals, cancels, restarts, the queue, the
//! lock shared with `quip model download`, the disk checks, and the same
//! through a daemon.

mod hub;

use super::{
    ModelEnvironment, ModelService,
    disk::RECHECK_BYTES,
    jobs_directory, read_jobs,
    records::{JobRecord, JobStore},
    source::ModelSource,
};
use crate::{
    Client, RuntimeError, RuntimePaths, refused_unread,
    server::{ServeOptions, serve_with_options},
    settings::{SettingsError, SettingsStore},
};
use hub::{FILES, FakeDisk, Fault, Hub, HubSource, STALL, WEIGHTS, WEIGHTS_BYTES, content};
use quip_models::download::{DownloadOptions, RetryPolicy};
use quip_test_support::{
    bounded::{DEFAULT, bounded, bounded_for},
    http::CapturedRequest,
};
use quip_types::*;
use std::{
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::oneshot,
    task::JoinHandle,
};

const MODEL: &str = "qwen4-standard";
const OTHER: &str = "qwen4-abliterated";
const PLENTY: u64 = 50 << 30;
const TOTAL: u64 = 300 + WEIGHTS_BYTES as u64;
/// Weights bytes a paused transfer sends before it pauses.
const SENT: usize = 100_000;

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
        let (stop, stopped) = oneshot::channel::<()>();
        let options = ServeOptions {
            models: Some(self.environment(disk)),
            ..ServeOptions::default()
        };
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
        destination: None,
    }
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

/// Waits until the weights transfer has sent [`SENT`] bytes and paused.
async fn paused(service: &ModelService, id: ModelJobId) -> ModelJob {
    until(service, id, "the transfer pauses", |job| {
        job.phase == ModelJobPhase::Downloading && job.progress.present_bytes >= 300 + SENT as u64
    })
    .await
}

/// The offset a request resumes from.
fn resumed_from(request: &CapturedRequest) -> u64 {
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
        let step = job.next_step.unwrap();
        assert!(
            step.starts_with("Download in this terminal with quip model download qwen4-standard"),
            "{step}"
        );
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
    paused(&service, id).await;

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

#[tokio::test]
async fn a_service_stopped_mid_download_resumes_the_job_when_it_starts_again() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let id = install(&service, request(MODEL)).await.id;
    paused(&service, id).await;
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

/// A crash leaves the record as the job last was; the next start puts it
/// back in the queue. A record of another schema is not touched.
#[tokio::test]
async fn a_job_a_crash_left_downloading_runs_again_and_other_records_are_left_alone() {
    let fixture = fixture().await;
    let now = crate::now_ms();
    let crashed = ModelJob {
        id: ModelJobId::new(),
        model: MODEL.into(),
        name: "Fixture qwen4-standard".into(),
        phase: ModelJobPhase::Downloading,
        message: "Downloading Fixture qwen4-standard from Hugging Face.".into(),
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
        destination: Some(fixture.destination(MODEL)),
        created_at: now,
        updated_at: now,
    };
    JobStore::open(&fixture.paths.state)
        .unwrap()
        .save(&JobRecord::new(crashed.clone(), CommandId::new(), None))
        .unwrap();
    let later = jobs_directory(&fixture.paths.state).join(format!("{}.json", ModelJobId::new()));
    let later_record = r#"{"schema_version":2,"job":{"phase":"verifying"}}"#;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&later)
        .unwrap()
        .write_all(later_record.as_bytes())
        .unwrap();

    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let job = settled(&service, crashed.id).await;
    assert_eq!(job.phase, ModelJobPhase::Installed, "{job:#?}");
    assert_eq!(job.created_at, crashed.created_at);
    let ModelReply::Jobs(listed) = list(&service, None).await else {
        panic!("expected the jobs");
    };
    assert_eq!(listed.jobs, vec![job]);
    service.shutdown().await;
    assert_eq!(fs::read_to_string(&later).unwrap(), later_record);
}

#[tokio::test]
async fn one_model_downloads_at_a_time_and_repeated_requests_get_the_same_job() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    let service = fixture.start(FakeDisk::free(PLENTY)).await;
    let first_request = request(MODEL);
    let first = install(&service, first_request.clone()).await;
    paused(&service, first.id).await;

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
    // Unless it names another directory.
    let elsewhere = refused(
        &service,
        ModelCommand::Install(ModelInstallRequest {
            destination: Some(fixture.root.path().join("elsewhere")),
            ..request(MODEL)
        }),
    )
    .await;
    assert_eq!(elsewhere.code, ErrorCode::Conflict, "{elsewhere:?}");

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
    paused(&service, id).await;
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
    assert!(job.next_step.unwrap().starts_with("Free "));
    assert!(fixture.hub.http.requests().is_empty());
    service.shutdown().await;
}

#[tokio::test]
async fn a_disk_that_fills_during_the_download_stops_it_and_keeps_the_files() {
    let fixture = fixture().await;
    let weights = Hub::path(MODEL, WEIGHTS);
    fixture.hub.fault(&weights, Fault::Pause(SENT, STALL));
    // Room at the start; then, a recheck later, the disk is nearly full.
    let environment = ModelEnvironment {
        recheck_bytes: 64 * 1024,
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
    let relative = refused(
        &service,
        ModelCommand::Install(ModelInstallRequest {
            destination: Some("models/here".into()),
            ..request(MODEL)
        }),
    )
    .await;
    assert_eq!(relative.code, ErrorCode::InvalidRequest);
    let missing = ModelJobId::new();
    for command in [
        ModelCommand::Job { job: missing },
        ModelCommand::Cancel { job: missing },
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
    let stopping = refused(&service, ModelCommand::Install(request(OTHER))).await;
    assert_eq!(stopping.code, ErrorCode::Busy);
}

async fn ask(client: &mut Client, command: ModelCommand) -> ModelReply {
    reply(
        bounded(client.request(ClientAction::Models(Box::new(command))))
            .await
            .unwrap(),
    )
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
    poll(&mut client, started.id, "the transfer pauses", |job| {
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
    // `models`, which clients show as the state that it is older.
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

    assert_eq!(CatalogSource.verified(&config, MODEL, &weights), None);
    platform_weights::sparse_verified_fixture(&config, MODEL, &weights);
    assert_eq!(
        CatalogSource.verified(&config, MODEL, &weights),
        Some(weights.canonicalize().unwrap())
    );
    assert_eq!(CatalogSource.verified(&config, OTHER, &weights), None);
}
