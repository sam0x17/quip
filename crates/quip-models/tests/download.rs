#![cfg(unix)]

use quip_models::download::{
    Artifact, ArtifactManifest, DownloadCancellation, DownloadError, DownloadOptions,
    DownloadProgress, DownloadSummary, Downloader, FileOutcome, RetryPolicy, TransportFailure,
};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(10);
const PREFIX: usize = 1024 * 1024;
const MODEL: &str = "weights/model.gguf";
const ORIGINAL: &str = "\"original-validator\"";
const REPLACEMENT: &str = "\"replacement-validator\"";

struct Reply {
    status: &'static str,
    etag: &'static str,
    length: usize,
    range: Option<String>,
    bytes: Vec<u8>,
    hold_open: Option<Arc<Notify>>,
}

impl Reply {
    fn full(bytes: &[u8], etag: &'static str) -> Self {
        Self {
            status: "200 OK",
            etag,
            length: bytes.len(),
            range: None,
            bytes: bytes.to_vec(),
            hold_open: None,
        }
    }

    fn interrupted(bytes: &[u8]) -> Self {
        let mut reply = Self::full(&bytes[..PREFIX], ORIGINAL);
        reply.length = bytes.len();
        reply
    }

    fn range(bytes: &[u8], etag: &'static str) -> Self {
        Self {
            status: "206 Partial Content",
            etag,
            length: bytes.len() - PREFIX,
            range: Some(format!(
                "bytes {PREFIX}-{}/{}",
                bytes.len() - 1,
                bytes.len()
            )),
            bytes: bytes[PREFIX..].to_vec(),
            hold_open: None,
        }
    }
}

struct Request(Vec<String>);

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.0.iter().find_map(|line| {
            let (field, value) = line.split_once(':')?;
            field.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    fn assert_full(&self) {
        assert_eq!(self.header("range"), None);
        assert_eq!(self.header("if-range"), None);
    }

    fn assert_resume(&self) {
        assert_eq!(
            self.header("range"),
            Some(format!("bytes={PREFIX}-").as_str())
        );
        assert_eq!(self.header("if-range"), Some(ORIGINAL));
    }
}

struct Fixture {
    url: String,
    requests: mpsc::UnboundedReceiver<Request>,
    task: JoinHandle<()>,
}

impl Fixture {
    async fn serve(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/model.gguf", listener.local_addr().unwrap());
        let (send, requests) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            for reply in replies {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = Vec::new();
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    request.push(line);
                }
                assert!(request[0].starts_with("GET /model.gguf"));
                send.send(Request(request)).unwrap();
                let mut stream = reader.into_inner();
                let mut headers = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nETag: {}\r\nConnection: close\r\n",
                    reply.status, reply.length, reply.etag,
                );
                if let Some(range) = reply.range {
                    headers.push_str(&format!("Content-Range: {range}\r\n"));
                }
                headers.push_str("\r\n");
                stream.write_all(headers.as_bytes()).await.unwrap();
                // A client may reject a response before reading its body.
                let _ = stream.write_all(&reply.bytes).await;
                if let Some(hold) = reply.hold_open {
                    hold.notified().await;
                }
                let _ = stream.shutdown().await;
            }
        });
        Self {
            url,
            requests,
            task,
        }
    }

    async fn request(&mut self) -> Request {
        timeout(DEADLINE, self.requests.recv())
            .await
            .expect("HTTP request deadline")
            .expect("HTTP fixture closed before the expected request")
    }

    async fn finish(mut self) {
        timeout(DEADLINE, &mut self.task)
            .await
            .expect("HTTP fixture deadline")
            .expect("HTTP fixture failed");
        assert!(
            self.requests.try_recv().is_err(),
            "unexpected extra request"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn manifest(url: &str, bytes: &[u8]) -> ArtifactManifest {
    let artifact = Artifact::new(MODEL, url, bytes.len() as u64, &sha256(bytes)).unwrap();
    ArtifactManifest::new("fixture-revision", vec![artifact]).unwrap()
}

/// One request per file, so each scripted reply answers one attempt.
fn downloader() -> Downloader {
    Downloader::new(DownloadOptions {
        read_timeout: DEADLINE,
        retry: RetryPolicy::none(),
        ..DownloadOptions::default()
    })
    .unwrap()
}

/// The default retries without their delays.
fn retrying_downloader() -> Downloader {
    Downloader::new(DownloadOptions {
        read_timeout: DEADLINE,
        retry: RetryPolicy {
            backoff: vec![Duration::ZERO],
            dns_confirm: Some(Duration::ZERO),
            ..RetryPolicy::default()
        },
        ..DownloadOptions::default()
    })
    .unwrap()
}

fn model() -> Vec<u8> {
    [&vec![0x3c; PREFIX][..], b"verified suffix"].concat()
}

fn private_directory() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

#[test]
fn verifies_a_read_only_model_without_creating_a_download_cache() {
    let root = private_directory();
    let weights = root.path().join("weights");
    fs::create_dir(&weights).unwrap();
    let path = root.path().join(MODEL);
    fs::write(&path, b"model").unwrap();
    fs::set_permissions(&weights, fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    let manifest = manifest("http://127.0.0.1:1/weights", b"model");
    let mut verified = Vec::new();
    let token = DownloadCancellation::new();
    assert_eq!(
        manifest
            .verify_existing(root.path(), &token, |artifact| verified
                .push(artifact.path().to_owned()))
            .unwrap(),
        root.path().canonicalize().unwrap()
    );
    assert_eq!(verified, [MODEL]);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    assert_eq!(fs::read(&path).unwrap(), b"model");

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&path, b"wrong").unwrap();
    assert!(matches!(
        manifest.verify_existing(root.path(), &token, |_| panic!("corrupt artifact verified")),
        Err(DownloadError::Artifact { source, .. }) if matches!(*source, DownloadError::DigestMismatch)
    ));
    fs::set_permissions(&weights, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(root.path().join("something-else"), &path).unwrap();
    assert!(matches!(
        manifest.verify_existing(root.path(), &token, |_| panic!("symlink verified")),
        Err(DownloadError::Artifact { source, .. }) if matches!(*source, DownloadError::UnsafeDestination(_))
    ));
}

async fn fetch(
    manifest: &ArtifactManifest,
    destination: &Path,
    observe: impl FnMut(DownloadProgress),
) -> Result<DownloadSummary, DownloadError> {
    timeout(
        DEADLINE,
        downloader().download(manifest, destination, &DownloadCancellation::new(), observe),
    )
    .await
    .expect("download deadline")
}

#[tokio::test]
async fn cancelled_transfer_resumes_with_if_range_and_reuses_the_verified_cache() {
    let destination = private_directory();
    let bytes = model();
    let release = Arc::new(Notify::new());
    let mut interrupted = Reply::interrupted(&bytes);
    interrupted.hold_open = Some(release.clone());
    let mut server = Fixture::serve(vec![interrupted, Reply::range(&bytes, ORIGINAL)]).await;
    let manifest = manifest(&server.url, &bytes);
    let cancellation = DownloadCancellation::new();
    let prefix_written = Notify::new();
    let first = downloader();
    let transfer = first.download(&manifest, destination.path(), &cancellation, |progress| {
        if progress.available_bytes >= PREFIX as u64 {
            prefix_written.notify_one();
        }
    });
    let compete = async {
        prefix_written.notified().await;
        let result = fetch(&manifest, destination.path(), |_| {}).await;
        cancellation.cancel();
        assert!(matches!(result, Err(DownloadError::Busy)));
    };
    let interrupted = timeout(DEADLINE, async { tokio::join!(transfer, compete).0 })
        .await
        .expect("waiting for cancellation after receiving a complete prefix");
    release.notify_one();
    assert!(matches!(interrupted, Err(DownloadError::Cancelled)));
    assert!(!destination.path().join(MODEL).exists());
    server.request().await.assert_full();
    let suffix = (bytes.len() - PREFIX) as u64;
    assert_eq!(
        manifest
            .additional_disk_bytes(destination.path(), &DownloadCancellation::new())
            .unwrap(),
        suffix,
    );
    assert!(matches!(
        manifest.additional_disk_bytes(destination.path(), &cancellation),
        Err(DownloadError::Cancelled)
    ));

    let mut snapshots = Vec::new();
    let resumed = fetch(&manifest, destination.path(), |p| snapshots.push(p))
        .await
        .unwrap();
    server.request().await.assert_resume();
    server.finish().await;
    assert_eq!(resumed.downloaded_files, 1);
    assert_eq!(resumed.cached_files, 0);
    assert_eq!(resumed.transferred_bytes, suffix);
    assert!(snapshots.iter().all(|p| p.available_bytes <= p.total_bytes));
    let last = snapshots.last().expect("terminal progress update");
    assert_eq!(last.total_bytes, bytes.len() as u64);
    assert_eq!(last.available_bytes, last.total_bytes);
    assert_eq!(last.verified_bytes, last.total_bytes);
    assert_eq!(last.verified_files, last.total_files);
    assert_eq!(last.transferred_bytes, suffix);
    assert_eq!(fs::read(destination.path().join(MODEL)).unwrap(), bytes);

    let cached = fetch(&manifest, destination.path(), |_| {}).await.unwrap();
    assert_eq!(cached.cached_files, 1);
    assert_eq!(cached.downloaded_files, 0);
    assert_eq!(cached.transferred_bytes, 0);
    let fresh = DownloadCancellation::new();
    assert_eq!(
        manifest
            .additional_disk_bytes(destination.path(), &fresh)
            .unwrap(),
        0
    );
    fs::write(destination.path().join(MODEL), vec![0; bytes.len()]).unwrap();
    assert_eq!(
        manifest
            .additional_disk_bytes(destination.path(), &fresh)
            .unwrap(),
        bytes.len() as u64
    );
}

async fn replacement_after_truncation(invalid_range: bool) {
    let destination = private_directory();
    let bytes = model();
    let mut replies = vec![Reply::interrupted(&bytes)];
    if invalid_range {
        replies.push(Reply::range(&bytes, REPLACEMENT));
    }
    replies.push(Reply::full(&bytes, REPLACEMENT));
    let mut server = Fixture::serve(replies).await;
    let manifest = manifest(&server.url, &bytes);
    assert!(fetch(&manifest, destination.path(), |_| {}).await.is_err());
    assert!(!destination.path().join(MODEL).exists());
    server.request().await.assert_full();
    let summary = fetch(&manifest, destination.path(), |_| {}).await.unwrap();
    server.request().await.assert_resume();
    if invalid_range {
        server.request().await.assert_full();
    }
    server.finish().await;
    assert_eq!(summary.transferred_bytes, bytes.len() as u64);
    assert_eq!(fs::read(destination.path().join(MODEL)).unwrap(), bytes);
}

#[tokio::test]
async fn truncated_transfer_restarts_when_the_server_ignores_range() {
    replacement_after_truncation(false).await;
}

#[tokio::test]
async fn mismatched_partial_validator_falls_back_to_an_unconditional_get() {
    replacement_after_truncation(true).await;
}

#[tokio::test]
async fn changed_revision_or_url_invalidates_a_saved_prefix() {
    let bytes = model();
    let digest = sha256(&bytes);
    for change_revision in [true, false] {
        let destination = private_directory();
        let mut server = Fixture::serve(vec![
            Reply::interrupted(&bytes),
            Reply::full(&bytes, ORIGINAL),
        ])
        .await;
        let initial = manifest(&server.url, &bytes);
        assert!(fetch(&initial, destination.path(), |_| {}).await.is_err());
        server.request().await.assert_full();

        let (revision, url) = if change_revision {
            ("new-revision", server.url.clone())
        } else {
            (
                "fixture-revision",
                format!("{}?signature=changed", server.url),
            )
        };
        let artifact = Artifact::new(MODEL, &url, bytes.len() as u64, &digest).unwrap();
        let updated = ArtifactManifest::new(revision, vec![artifact]).unwrap();
        let summary = fetch(&updated, destination.path(), |_| {}).await.unwrap();
        server.request().await.assert_full();
        server.finish().await;
        assert_eq!(summary.transferred_bytes, bytes.len() as u64);
    }
}

#[tokio::test]
async fn download_errors_and_artifact_debug_redact_credentials() {
    let destination = private_directory();
    let mut reply = Reply::full(b"", ORIGINAL);
    reply.status = "403 Forbidden";
    let mut server = Fixture::serve(vec![reply]).await;
    let url = format!("{}?signature=fixture-query-secret", server.url);
    let artifact = Artifact::new(MODEL, &url, 1, &sha256(b"x"))
        .unwrap()
        .with_bearer_token("fixture-bearer-secret")
        .unwrap();
    let manifest = ArtifactManifest::new("fixture-revision", vec![artifact]).unwrap();

    let error = fetch(&manifest, destination.path(), |_| {})
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        DownloadError::Artifact { source, .. }
            if matches!(source.as_ref(), DownloadError::HttpStatus(403))
    ));
    let request = server.request().await;
    assert!(request.0[0].contains("fixture-query-secret"));
    assert_eq!(
        request.header("authorization"),
        Some("Bearer fixture-bearer-secret")
    );
    server.finish().await;
    let diagnostics = format!("{manifest:?} {error:?} {error}");
    assert!(!diagnostics.contains("fixture-query-secret"));
    assert!(!diagnostics.contains("fixture-bearer-secret"));
}

#[tokio::test]
async fn corrupt_replacement_leaves_the_old_artifact_until_digest_verification() {
    let destination = private_directory();
    let path = destination.path().join(MODEL);
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&path, b"prior artifact").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut server = Fixture::serve(vec![
        Reply::full(b"falsify", ORIGINAL),
        Reply::full(b"replace", REPLACEMENT),
    ])
    .await;
    let manifest = manifest(&server.url, b"replace");
    assert!(fetch(&manifest, destination.path(), |_| {}).await.is_err());
    assert_eq!(fs::read(&path).unwrap(), b"prior artifact");
    server.request().await.assert_full();

    fetch(&manifest, destination.path(), |_| {}).await.unwrap();
    server.request().await.assert_full();
    server.finish().await;
    assert_eq!(fs::read(&path).unwrap(), b"replace");
}

#[tokio::test]
async fn artifact_paths_cannot_escape_the_destination() {
    use std::os::unix::fs::symlink;

    let destination = private_directory();
    let outside = private_directory();
    let bytes = b"test bytes";
    let server = Fixture::serve(vec![Reply::full(bytes, ORIGINAL)]).await;
    assert!(
        Artifact::new(
            "../model.gguf",
            &server.url,
            bytes.len() as u64,
            &sha256(bytes)
        )
        .is_err()
    );
    symlink(outside.path(), destination.path().join("weights")).unwrap();
    let manifest = manifest(&server.url, bytes);
    assert!(fetch(&manifest, destination.path(), |_| {}).await.is_err());
    assert!(!outside.path().join("model.gguf").exists());
}

#[tokio::test]
async fn manifest_bounds_workers_and_aggregates_cached_and_transferred_bytes() {
    async fn send_fixture(stream: TcpStream, bytes: &[u8]) {
        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
        }
        let mut stream = reader.into_inner();
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        stream.write_all(header.as_bytes()).await.unwrap();
        stream.write_all(bytes).await.unwrap();
        stream.shutdown().await.unwrap();
    }

    let destination = private_directory();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/artifact", listener.local_addr().unwrap());
    let bytes = b"fixture artifact";
    fs::write(destination.path().join("cached"), bytes).unwrap();
    let artifacts = ["cached", "with spaces/first", "with spaces/second"]
        .map(|path| Artifact::new(path, &url, bytes.len() as u64, &sha256(bytes)).unwrap());
    let manifest = ArtifactManifest::new("fixture-revision", artifacts.into()).unwrap();
    let downloader = Downloader::new(DownloadOptions {
        max_concurrency: 1,
        ..DownloadOptions::default()
    })
    .unwrap();
    let token = DownloadCancellation::new();
    let mut final_progress = None;
    let transfer = downloader.download(&manifest, destination.path(), &token, |snapshot| {
        final_progress = Some(snapshot);
    });
    let server = async {
        let (first, _) = listener.accept().await.unwrap();
        assert!(
            timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "second artifact started before the first request settled"
        );
        send_fixture(first, bytes).await;
        let (second, _) = listener.accept().await.unwrap();
        send_fixture(second, bytes).await;
    };
    let (result, ()) = timeout(DEADLINE, async { tokio::join!(transfer, server) })
        .await
        .expect("concurrent artifact deadline");
    let summary = result.unwrap();
    assert_eq!(summary.cached_files, 1);
    assert_eq!(summary.downloaded_files, 2);
    assert_eq!(summary.transferred_bytes, 2 * bytes.len() as u64);
    let progress = final_progress.unwrap();
    assert_eq!(progress.verified_files, 3);
    assert_eq!(progress.available_bytes, 3 * bytes.len() as u64);
    assert_eq!(progress.verified_bytes, progress.total_bytes);
    assert_eq!(progress.transferred_bytes, summary.transferred_bytes);
    assert_eq!(progress.eta, Some(Duration::ZERO));
}

#[tokio::test]
async fn an_interrupted_transfer_is_retried_with_a_range_and_counted_once() {
    let destination = private_directory();
    let bytes = model();
    let mut server = Fixture::serve(vec![
        Reply::interrupted(&bytes),
        Reply::range(&bytes, ORIGINAL),
    ])
    .await;
    let manifest = manifest(&server.url, &bytes);
    let mut last = None;
    let summary = timeout(
        DEADLINE,
        retrying_downloader().download(
            &manifest,
            destination.path(),
            &DownloadCancellation::new(),
            |progress| last = Some(progress),
        ),
    )
    .await
    .expect("download deadline")
    .unwrap();
    server.request().await.assert_full();
    server.request().await.assert_resume();
    server.finish().await;
    assert_eq!(summary.downloaded_files, 1);
    assert_eq!(summary.transferred_bytes, bytes.len() as u64);
    let last = last.unwrap();
    assert_eq!(last.transferred_bytes, bytes.len() as u64);
    assert_eq!(last.available_bytes, bytes.len() as u64);
    assert_eq!(fs::read(destination.path().join(MODEL)).unwrap(), bytes);
}

#[tokio::test]
async fn the_report_names_each_outcome_and_the_transport_cause() {
    let destination = private_directory();
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unreachable = format!("http://{}/model", closed.local_addr().unwrap());
    drop(closed);
    let bytes = b"cached artifact";
    fs::write(destination.path().join("cached"), bytes).unwrap();
    let artifacts = ["cached", "missing", "later"]
        .map(|path| Artifact::new(path, &unreachable, bytes.len() as u64, &sha256(bytes)).unwrap());
    let manifest = ArtifactManifest::new("fixture-revision", artifacts.into()).unwrap();
    let downloader = Downloader::new(DownloadOptions {
        max_concurrency: 1,
        retry: RetryPolicy::none(),
        ..DownloadOptions::default()
    })
    .unwrap();
    let report = timeout(
        DEADLINE,
        downloader.download_report(
            &manifest,
            destination.path(),
            &DownloadCancellation::new(),
            |_| {},
        ),
    )
    .await
    .expect("download deadline")
    .unwrap();
    assert!(matches!(report.outcomes[0], FileOutcome::Verified));
    let FileOutcome::Failed(error) = &report.outcomes[1] else {
        panic!("the second file failed: {:?}", report.outcomes[1]);
    };
    assert!(matches!(
        error,
        DownloadError::Artifact { source, .. }
            if matches!(**source, DownloadError::Transport(TransportFailure::Connect))
    ));
    assert_eq!(
        error.to_string(),
        "artifact missing: artifact download transport failed: connection failed (127.0.0.1)"
    );
    assert!(error.fallback_reason().is_some());
    assert!(matches!(report.outcomes[2], FileOutcome::NotStarted));
    assert_eq!(report.first_failure, Some(1));
    assert_eq!(report.summary.cached_files, 1);
    assert_eq!(report.summary.downloaded_files, 0);
}
