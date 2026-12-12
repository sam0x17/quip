//! Failure classification, retries and per-file outcomes against scripted
//! loopback servers (F1). DNS answers come from a scripted resolver, so no
//! test depends on the machine's network.

use super::{resolve::scripted::ScriptedResolver, *};
use crate::test_http::{Action, Framing, Recorded, Server, UntrustedTls};
use std::{fs, os::unix::fs::PermissionsExt};

const DEADLINE: Duration = Duration::from_secs(30);

fn immediate() -> RetryPolicy {
    RetryPolicy {
        backoff: vec![Duration::ZERO; 2],
        dns_confirm: Some(Duration::ZERO),
        ..RetryPolicy::default()
    }
}

fn downloader_with(resolver: Arc<ScriptedResolver>, options: DownloadOptions) -> Downloader {
    Downloader::with_network(
        options,
        &Network {
            resolver,
            loopback_redirects: true,
        },
    )
    .unwrap()
}

fn downloader(resolver: Arc<ScriptedResolver>, concurrency: usize) -> Downloader {
    downloader_with(
        resolver,
        DownloadOptions {
            max_concurrency: concurrency,
            read_timeout: Duration::from_secs(10),
            retry: immediate(),
            ..DownloadOptions::default()
        },
    )
}

fn resolving() -> Arc<ScriptedResolver> {
    ScriptedResolver::new([])
}

fn private_directory() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn sha(bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(bytes);
    digest_hex(hash)
}

fn manifest(files: &[(&str, &str, &[u8])]) -> ArtifactManifest {
    let artifacts = files
        .iter()
        .map(|(path, url, bytes)| {
            Artifact::new(*path, url, bytes.len() as u64, &sha(bytes)).unwrap()
        })
        .collect();
    ArtifactManifest::new("fixture-revision", artifacts).unwrap()
}

async fn report(
    downloader: &Downloader,
    manifest: &ArtifactManifest,
    destination: &Path,
) -> DownloadReport {
    tokio::time::timeout(
        DEADLINE,
        downloader.download_report(manifest, destination, &DownloadCancellation::new(), |_| {}),
    )
    .await
    .expect("download deadline")
    .expect("download report")
}

async fn single_failure(downloader: &Downloader, url: &str) -> DownloadError {
    let destination = private_directory();
    let manifest = manifest(&[("model", url, b"model bytes")]);
    report(downloader, &manifest, destination.path())
        .await
        .into_result()
        .unwrap_err()
}

fn remote(error: &DownloadError) -> (&RemoteHost, &DownloadError) {
    match error {
        DownloadError::Artifact {
            remote: Some(remote),
            source,
            ..
        } => (remote, source),
        other => panic!("expected a remote artifact failure, got {other:?}"),
    }
}

fn serving(body: &'static [u8]) -> impl Fn(&Recorded) -> Action + Send + Sync {
    move |_| Action::bytes(200, "application/octet-stream", body)
}

#[tokio::test]
async fn a_dns_failure_is_confirmed_once_then_allows_the_fallback() {
    let resolver = ScriptedResolver::failing();
    let error = single_failure(&downloader(resolver.clone(), 1), "http://localhost:9/model").await;
    assert_eq!(resolver.calls(), 2, "one lookup and one confirmation");
    let (host, source) = remote(&error);
    assert!(matches!(
        source,
        DownloadError::Transport(TransportFailure::Dns)
    ));
    assert_eq!(
        host,
        &RemoteHost {
            host: "localhost".into(),
            redirected: false,
            attempts: 2,
            failures: 2
        }
    );
    let reason = error.fallback_reason().unwrap();
    assert_eq!(
        reason,
        FallbackReason::Unreachable {
            host: "localhost".into(),
            failure: TransportFailure::Dns,
            failures: 2
        }
    );
    assert_eq!(
        reason.to_string(),
        "could not be reached (DNS lookup for localhost failed twice)"
    );
    assert_eq!(
        error.to_string(),
        "artifact model: artifact download transport failed: DNS lookup failed (localhost, 2 attempts)"
    );
}

#[tokio::test]
async fn a_dns_failure_that_clears_on_confirmation_downloads() {
    let server = Server::start(serving(b"model bytes")).await;
    let resolver = ScriptedResolver::new([false]);
    let destination = private_directory();
    let manifest = manifest(&[("model", &server.localhost_url("/model"), b"model bytes")]);
    let summary = report(
        &downloader(resolver.clone(), 1),
        &manifest,
        destination.path(),
    )
    .await
    .into_result()
    .unwrap();
    assert_eq!(summary.downloaded_files, 1);
    assert_eq!(resolver.calls(), 2);
    assert_eq!(
        fs::read(destination.path().join("model")).unwrap(),
        b"model bytes"
    );
}

#[tokio::test]
async fn without_confirmation_the_first_dns_failure_is_final() {
    let resolver = ScriptedResolver::failing();
    let options = DownloadOptions {
        retry: RetryPolicy::none(),
        ..DownloadOptions::default()
    };
    let error = single_failure(
        &downloader_with(resolver.clone(), options),
        "http://localhost:9/model",
    )
    .await;
    assert_eq!(resolver.calls(), 1);
    assert_eq!(
        error.fallback_reason().unwrap().to_string(),
        "could not be reached (DNS lookup for localhost failed)"
    );
}

#[tokio::test]
async fn a_refused_connection_is_retried_three_times() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/model", closed.local_addr().unwrap());
    drop(closed);
    let error = single_failure(&downloader(resolving(), 1), &url).await;
    let (host, source) = remote(&error);
    assert!(matches!(
        source,
        DownloadError::Transport(TransportFailure::Connect)
    ));
    assert_eq!(host.attempts, 3);
    assert_eq!(
        error.fallback_reason().unwrap().to_string(),
        "could not be reached (connection to 127.0.0.1 failed)"
    );
}

#[tokio::test]
async fn an_untrusted_certificate_is_a_tls_failure_and_is_not_retried() {
    let tls = UntrustedTls::start();
    let url = format!("https://{}/model", tls.addr);
    let error = single_failure(&downloader(resolving(), 1), &url).await;
    let (host, source) = remote(&error);
    assert!(
        matches!(source, DownloadError::Transport(TransportFailure::Tls)),
        "{error:?}"
    );
    assert_eq!(host.attempts, 1);
    assert_eq!(tls.connections(), 1);
    assert_eq!(
        error.fallback_reason().unwrap().to_string(),
        "could not be reached (TLS handshake with 127.0.0.1 failed)"
    );
}

#[test]
fn the_tls_cause_is_found_inside_an_io_error() {
    // `io::Error::source` skips the error it wraps, so the walk must use `get_ref`.
    let wrapped = io::Error::new(
        io::ErrorKind::InvalidData,
        rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
    );
    assert!(std::error::Error::source(&wrapped).is_none());
    assert!(resolve::chain_contains(&wrapped, &|cause| cause
        .is::<rustls::Error>(
    )));
    let plain = io::Error::new(io::ErrorKind::InvalidData, "not TLS");
    assert!(!resolve::chain_contains(&plain, &|cause| cause
        .is::<rustls::Error>(
    )));
}

#[tokio::test]
async fn a_server_that_never_answers_times_out_three_times() {
    let server = Server::start(|_| Action::Hang).await;
    let options = DownloadOptions {
        read_timeout: Duration::from_millis(300),
        retry: immediate(),
        ..DownloadOptions::default()
    };
    let error = single_failure(
        &downloader_with(resolving(), options),
        &server.url("/model"),
    )
    .await;
    let (host, source) = remote(&error);
    assert!(matches!(
        source,
        DownloadError::Transport(TransportFailure::Timeout)
    ));
    assert_eq!(host.attempts, 3);
    assert_eq!(server.requests().len(), 3);
    assert_eq!(
        error.fallback_reason().unwrap().to_string(),
        "did not answer in time (127.0.0.1)"
    );
}

#[tokio::test]
async fn a_connection_closed_before_the_answer_is_interrupted() {
    let server = Server::start(|_| Action::Close).await;
    let error = single_failure(&downloader(resolving(), 1), &server.url("/model")).await;
    let (host, source) = remote(&error);
    assert!(matches!(
        source,
        DownloadError::Transport(TransportFailure::Interrupted)
    ));
    assert_eq!(host.attempts, 3);
    assert_eq!(server.requests().len(), 3);
}

const PREFIX: usize = 300 * 1024;

fn large_model() -> Vec<u8> {
    (0..PREFIX + 4096)
        .map(|index| (index % 251) as u8)
        .collect()
}

#[tokio::test]
async fn a_reset_transfer_resumes_with_one_ranged_retry_and_counts_bytes_once() {
    let bytes: &'static [u8] = large_model().leak();
    let server = Server::start(move |request| {
        if request.header("range").is_none() {
            Action::bytes(200, "application/octet-stream", &bytes[..PREFIX])
                .header("ETag", "\"v1\"")
                .framing(Framing::Truncated(bytes.len()))
        } else {
            Action::bytes(206, "application/octet-stream", &bytes[PREFIX..])
                .header("ETag", "\"v1\"")
                .header(
                    "Content-Range",
                    &format!("bytes {PREFIX}-{}/{}", bytes.len() - 1, bytes.len()),
                )
        }
    })
    .await;
    let destination = private_directory();
    let manifest = manifest(&[("model", &server.url("/model"), bytes)]);
    let summary = report(&downloader(resolving(), 1), &manifest, destination.path())
        .await
        .into_result()
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].header("range"), None);
    assert_eq!(
        requests[1].header("range"),
        Some(format!("bytes={PREFIX}-").as_str())
    );
    assert_eq!(requests[1].header("if-range"), Some("\"v1\""));
    assert_eq!(summary.transferred_bytes, bytes.len() as u64);
    assert_eq!(fs::read(destination.path().join("model")).unwrap(), bytes);
}

#[tokio::test]
async fn a_transfer_cut_every_time_is_eligible_after_three_attempts() {
    let bytes: &'static [u8] = large_model().leak();
    let server = Server::start(move |_| {
        Action::bytes(200, "application/octet-stream", &bytes[..PREFIX])
            .header("ETag", "\"v1\"")
            .framing(Framing::Truncated(bytes.len()))
    })
    .await;
    let destination = private_directory();
    let manifest = manifest(&[("model", &server.url("/model"), bytes)]);
    let error = report(&downloader(resolving(), 1), &manifest, destination.path())
        .await
        .into_result()
        .unwrap_err();
    let (host, source) = remote(&error);
    assert!(matches!(
        source,
        DownloadError::Transport(TransportFailure::Interrupted)
    ));
    assert_eq!(host.attempts, 3);
    assert_eq!(
        error.fallback_reason().unwrap().to_string(),
        "cut the connection during a transfer (127.0.0.1)"
    );
}

#[tokio::test]
async fn server_errors_are_retried_three_times_then_allow_the_fallback() {
    for status in [500, 502, 503, 504] {
        let server = Server::start(move |_| Action::status(status)).await;
        let error = single_failure(&downloader(resolving(), 1), &server.url("/model")).await;
        assert_eq!(server.requests().len(), 3, "HTTP {status}");
        let reason = error.fallback_reason().unwrap();
        assert_eq!(
            reason,
            FallbackReason::ServerError {
                host: "127.0.0.1".into(),
                status,
                failures: 3
            }
        );
        assert_eq!(
            reason.to_string(),
            format!("failed with HTTP {status} three times")
        );
    }
    let server = Server::start(|_| Action::status(501)).await;
    let error = single_failure(&downloader(resolving(), 1), &server.url("/model")).await;
    assert_eq!(server.requests().len(), 1);
    assert!(matches!(
        error.fallback_reason(),
        Some(FallbackReason::ServerError {
            status: 501,
            failures: 1,
            ..
        })
    ));
}

#[tokio::test]
async fn messages_count_only_the_failures_like_the_last_one() {
    // A cut connection, then a DNS failure and its confirmation.
    let server = Server::start(|_| Action::Close).await;
    let resolver = ScriptedResolver::new([true, false, false]);
    let error = single_failure(
        &downloader(resolver.clone(), 1),
        &server.localhost_url("/model"),
    )
    .await;
    assert_eq!(resolver.calls(), 3);
    let (host, source) = remote(&error);
    assert!(matches!(
        source,
        DownloadError::Transport(TransportFailure::Dns)
    ));
    assert_eq!((host.attempts, host.failures), (3, 2));
    assert_eq!(
        error.fallback_reason().unwrap().to_string(),
        "could not be reached (DNS lookup for localhost failed twice)"
    );
    assert!(
        error.to_string().ends_with("(localhost, 3 attempts)"),
        "{error}"
    );

    // A cut connection, then two 503 answers.
    let served = std::sync::atomic::AtomicUsize::new(0);
    let server = Server::start(move |_| {
        if served.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Action::Close
        } else {
            Action::status(503)
        }
    })
    .await;
    let error = single_failure(&downloader(resolving(), 1), &server.url("/model")).await;
    assert_eq!(server.requests().len(), 3);
    let (host, _) = remote(&error);
    assert_eq!((host.attempts, host.failures), (3, 2));
    assert_eq!(
        error.fallback_reason().unwrap(),
        FallbackReason::ServerError {
            host: "127.0.0.1".into(),
            status: 503,
            failures: 2
        }
    );
    assert_eq!(
        error.fallback_reason().unwrap().to_string(),
        "failed with HTTP 503 twice"
    );

    // Without the fresh request from the origin, a CDN 403 after a cut
    // connection was seen once.
    let server = Server::start(cdn(|count| {
        if count == 0 {
            Action::Close
        } else {
            Action::status(403)
        }
    }))
    .await;
    let options = DownloadOptions {
        read_timeout: Duration::from_secs(10),
        retry: RetryPolicy {
            origin_retry_on_redirect_403: false,
            ..immediate()
        },
        ..DownloadOptions::default()
    };
    let error = single_failure(
        &downloader_with(resolving(), options),
        &server.localhost_url("/model"),
    )
    .await;
    let (host, _) = remote(&error);
    assert_eq!((host.attempts, host.failures), (2, 1));
    assert_eq!(
        error.fallback_reason().unwrap().to_string(),
        "refused access to this model (HTTP 403 from 127.0.0.1)"
    );
}

#[tokio::test]
async fn a_server_error_that_clears_on_retry_downloads() {
    let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = served.clone();
    let server = Server::start(move |_| {
        if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Action::status(503)
        } else {
            Action::bytes(200, "application/octet-stream", b"model bytes".as_slice())
        }
    })
    .await;
    let destination = private_directory();
    let manifest = manifest(&[("model", &server.url("/model"), b"model bytes")]);
    report(&downloader(resolving(), 1), &manifest, destination.path())
        .await
        .into_result()
        .unwrap();
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn refusals_from_the_origin_are_final_and_allow_the_fallback() {
    for (status, phrase) in [
        (
            401,
            "refused anonymous access (HTTP 401: sign-in required, or the repository is no longer public)",
        ),
        (403, "refused access to this model (HTTP 403)"),
        (451, "blocks this model for legal reasons (HTTP 451)"),
    ] {
        let server = Server::start(move |_| Action::status(status)).await;
        let error = single_failure(&downloader(resolving(), 1), &server.url("/model")).await;
        assert_eq!(server.requests().len(), 1, "HTTP {status}");
        let reason = error.fallback_reason().unwrap();
        assert_eq!(reason.to_string(), phrase);
        assert_eq!(reason.host(), "127.0.0.1");
    }
}

/// `localhost` is the artifact origin; `127.0.0.1` on the same port stands in
/// for a CDN host it redirects to.
fn cdn(
    cdn_status: impl Fn(usize) -> Action + Send + Sync + 'static,
) -> impl Fn(&Recorded) -> Action + Send + Sync {
    let cdn_requests = std::sync::atomic::AtomicUsize::new(0);
    move |request| {
        if request.host() == "localhost" {
            let port = request
                .header("host")
                .and_then(|host| host.rsplit_once(':'))
                .map(|(_, port)| port.to_owned())
                .unwrap();
            Action::redirect(&format!(
                "http://127.0.0.1:{port}/cdn/model?signature=fixture-secret"
            ))
        } else {
            cdn_status(cdn_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
        }
    }
}

#[tokio::test]
async fn a_403_from_a_redirect_host_is_retried_once_from_the_origin() {
    let server = Server::start(cdn(|_| Action::status(403))).await;
    let error = single_failure(&downloader(resolving(), 1), &server.localhost_url("/model")).await;
    let origin = server.count(|request| request.host() == "localhost");
    let redirected = server.count(|request| request.path() == "/cdn/model");
    assert_eq!((origin, redirected), (2, 2));
    let (host, source) = remote(&error);
    assert!(matches!(source, DownloadError::HttpStatus(403)));
    assert_eq!(
        host,
        &RemoteHost {
            host: "127.0.0.1".into(),
            redirected: true,
            attempts: 2,
            failures: 2
        }
    );
    let reason = error.fallback_reason().unwrap();
    assert_eq!(
        reason.to_string(),
        "refused access to this model (HTTP 403 from 127.0.0.1, also after a fresh request)"
    );
    let diagnostics = format!("{error} {error:?} {reason:?}");
    assert!(!diagnostics.contains("fixture-secret"), "{diagnostics}");
}

#[tokio::test]
async fn a_fresh_redirect_after_a_cdn_403_downloads() {
    let server = Server::start(cdn(|count| {
        if count == 0 {
            Action::status(403)
        } else {
            Action::bytes(200, "application/octet-stream", b"model bytes".as_slice())
        }
    }))
    .await;
    let destination = private_directory();
    let manifest = manifest(&[("model", &server.localhost_url("/model"), b"model bytes")]);
    report(&downloader(resolving(), 1), &manifest, destination.path())
        .await
        .into_result()
        .unwrap();
    assert_eq!(server.count(|request| request.host() == "localhost"), 2);
}

#[tokio::test]
async fn other_statuses_and_integrity_failures_never_allow_the_fallback() {
    for status in [404, 410, 429, 400] {
        let server = Server::start(move |_| Action::status(status)).await;
        let error = single_failure(&downloader(resolving(), 1), &server.url("/model")).await;
        assert_eq!(server.requests().len(), 1, "HTTP {status}");
        assert_eq!(error.fallback_reason(), None, "HTTP {status}");
        assert!(!error.is_integrity_failure());
    }

    // More bytes than pinned, on a response without a declared length.
    let server = Server::start(|_| {
        Action::bytes(
            200,
            "application/octet-stream",
            b"model bytes and more".as_slice(),
        )
        .framing(Framing::CloseDelimited)
    })
    .await;
    let error = single_failure(&downloader(resolving(), 1), &server.url("/model")).await;
    assert!(
        matches!(remote_source(&error), DownloadError::Length { .. }),
        "{error:?}"
    );
    assert_eq!(error.fallback_reason(), None);
    assert!(error.is_integrity_failure());
    assert_eq!(server.requests().len(), 1);

    let server = Server::start(serving(b"wrong bytes")).await;
    let error = single_failure(&downloader(resolving(), 1), &server.url("/model")).await;
    assert!(matches!(
        remote_source(&error),
        DownloadError::DigestMismatch
    ));
    assert_eq!(error.fallback_reason(), None);
    assert!(error.is_integrity_failure());
    assert_eq!(server.requests().len(), 1);

    // A declared length that differs from the pin is an invalid response.
    let server = Server::start(serving(b"short")).await;
    let error = single_failure(&downloader(resolving(), 1), &server.url("/model")).await;
    assert!(matches!(remote_source(&error), DownloadError::Protocol(_)));
    assert_eq!(error.fallback_reason(), None);

    for local in [
        DownloadError::Busy,
        DownloadError::Cancelled,
        DownloadError::UnsafeDestination("fixture"),
        DownloadError::Io(io::Error::other("fixture")),
        DownloadError::Transport(TransportFailure::Dns),
        DownloadError::Artifact {
            path: "model".into(),
            remote: None,
            source: Box::new(DownloadError::UnsafeDestination("fixture")),
        },
    ] {
        assert_eq!(local.fallback_reason(), None, "{local:?}");
    }
}

fn remote_source(error: &DownloadError) -> &DownloadError {
    match error {
        DownloadError::Artifact { source, .. } => source,
        other => other,
    }
}

#[tokio::test]
async fn an_unsafe_destination_and_a_busy_cache_are_not_eligible() {
    let server = Server::start(serving(b"model bytes")).await;
    let destination = private_directory();
    let outside = private_directory();
    std::os::unix::fs::symlink(outside.path(), destination.path().join("weights")).unwrap();
    let manifest = manifest(&[("weights/model", &server.url("/model"), b"model bytes")]);
    let error = report(&downloader(resolving(), 1), &manifest, destination.path())
        .await
        .into_result()
        .unwrap_err();
    assert!(
        matches!(
            remote_source(&error),
            DownloadError::UnsafeDestination(_) | DownloadError::Io(_)
        ),
        "{error:?}"
    );
    assert_eq!(error.fallback_reason(), None);
    assert!(server.requests().is_empty());

    let other = private_directory();
    let _held = Cache::open(other.path()).unwrap();
    let busy = downloader(resolving(), 1)
        .download_report(
            &manifest,
            other.path(),
            &DownloadCancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert!(matches!(busy, DownloadError::Busy));
    assert_eq!(busy.fallback_reason(), None);
}

#[tokio::test]
async fn the_report_marks_verified_failed_and_unstarted_files() {
    let server = Server::start(|request| match request.path() {
        "/second" => Action::status(404),
        _ => Action::bytes(200, "application/octet-stream", b"model bytes".as_slice()),
    })
    .await;
    let destination = private_directory();
    let manifest = manifest(&[
        ("first", &server.url("/first"), b"model bytes"),
        ("second", &server.url("/second"), b"model bytes"),
        ("third", &server.url("/third"), b"model bytes"),
    ]);
    let report = report(&downloader(resolving(), 1), &manifest, destination.path()).await;
    assert!(matches!(report.outcomes[0], FileOutcome::Verified));
    assert!(matches!(
        &report.outcomes[1],
        FileOutcome::Failed(error) if matches!(remote_source(error), DownloadError::HttpStatus(404))
    ));
    assert!(matches!(report.outcomes[2], FileOutcome::NotStarted));
    assert_eq!(report.first_failure, Some(1));
    assert_eq!(report.summary.downloaded_files, 1);
    assert!(server.count(|request| request.path() == "/third") == 0);
    assert!(matches!(
        report.into_result(),
        Err(DownloadError::Artifact { path, .. }) if path == "second"
    ));
}

#[tokio::test]
async fn workers_running_when_another_fails_are_cancelled() {
    let server = Server::start(|request| match request.path() {
        "/second" => Action::status(404),
        _ => Action::Hang,
    })
    .await;
    let destination = private_directory();
    let manifest = manifest(&[
        ("first", &server.url("/first"), b"model bytes"),
        ("second", &server.url("/second"), b"model bytes"),
        ("third", &server.url("/third"), b"model bytes"),
    ]);
    let report = report(&downloader(resolving(), 3), &manifest, destination.path()).await;
    assert!(matches!(report.outcomes[0], FileOutcome::Cancelled));
    assert!(matches!(report.outcomes[1], FileOutcome::Failed(_)));
    assert!(matches!(report.outcomes[2], FileOutcome::Cancelled));
    assert_eq!(report.first_failure, Some(1));
}

#[tokio::test]
async fn a_run_cancelled_before_any_worker_starts_is_not_a_success() {
    let server = Server::start(serving(b"model bytes")).await;
    let destination = private_directory();
    let manifest = manifest(&[
        ("first", &server.url("/first"), b"model bytes"),
        ("second", &server.url("/second"), b"model bytes"),
    ]);
    let cancellation = DownloadCancellation::new();
    let caller = cancellation.clone();
    let report = tokio::time::timeout(
        DEADLINE,
        downloader(resolving(), 1).download_report(
            &manifest,
            destination.path(),
            &cancellation,
            move |_| caller.cancel(),
        ),
    )
    .await
    .expect("download deadline")
    .expect("download report");
    assert!(
        report
            .outcomes
            .iter()
            .all(|outcome| matches!(outcome, FileOutcome::Cancelled)),
        "{:?}",
        report.outcomes
    );
    assert_eq!(report.first_failure, Some(0));
    assert_eq!(report.summary, DownloadSummary::default());
    assert!(server.requests().is_empty());
    assert!(matches!(
        report.into_result(),
        Err(DownloadError::Cancelled)
    ));
}

#[tokio::test]
async fn a_run_cancelled_after_one_of_two_files_verified_is_not_a_success() {
    let server = Server::start(|request| match request.path() {
        "/second" => Action::Hang,
        _ => Action::bytes(200, "application/octet-stream", b"model bytes".as_slice()),
    })
    .await;
    let destination = private_directory();
    let manifest = manifest(&[
        ("first", &server.url("/first"), b"model bytes"),
        ("second", &server.url("/second"), b"model bytes"),
    ]);
    let cancellation = DownloadCancellation::new();
    let caller = cancellation.clone();
    let report = tokio::time::timeout(
        DEADLINE,
        downloader(resolving(), 1).download_report(
            &manifest,
            destination.path(),
            &cancellation,
            move |progress| {
                if progress.verified_files == 1 {
                    caller.cancel();
                }
            },
        ),
    )
    .await
    .expect("download deadline")
    .expect("download report");
    assert!(matches!(report.outcomes[0], FileOutcome::Verified));
    assert!(
        matches!(report.outcomes[1], FileOutcome::Cancelled),
        "{:?}",
        report.outcomes
    );
    assert_eq!(report.first_failure, Some(1));
    assert_eq!(report.summary.downloaded_files, 1);
    assert!(matches!(
        report.into_result(),
        Err(DownloadError::Cancelled)
    ));
}

#[test]
fn a_cancellation_between_two_workers_leaves_no_success() {
    // The caller cancels after the first worker verified its file and before
    // the next one starts, so no worker sees the cancellation. The real loop
    // has no await in that gap, so the bookkeeping is tested directly.
    let mut outcomes = Outcomes::new(3);
    assert!(!outcomes.record(0, Ok(())));
    let summary = DownloadSummary {
        cached_files: 0,
        downloaded_files: 1,
        transferred_bytes: 11,
    };
    let report = outcomes.into_report(summary);
    assert!(matches!(report.outcomes[0], FileOutcome::Verified));
    assert!(matches!(report.outcomes[1], FileOutcome::Cancelled));
    assert!(matches!(report.outcomes[2], FileOutcome::Cancelled));
    assert_eq!(report.first_failure, Some(1));
    assert!(matches!(
        report.into_result(),
        Err(DownloadError::Cancelled)
    ));

    // A report built without a recorded failure is not a success either.
    let report = DownloadReport {
        summary,
        outcomes: vec![FileOutcome::Verified, FileOutcome::NotStarted],
        first_failure: None,
    };
    assert!(matches!(
        report.into_result(),
        Err(DownloadError::Cancelled)
    ));
    let report = DownloadReport {
        summary,
        outcomes: vec![FileOutcome::Verified],
        first_failure: None,
    };
    assert_eq!(report.into_result().unwrap(), summary);
}

#[test]
fn a_later_integrity_failure_is_kept_beside_the_first_eligible_failure() {
    // Worker A fails DNS first; worker B, already past its last cancellation
    // check, then reports a digest mismatch. Both outcomes stay in the report.
    let failure = |source| {
        Err(DownloadError::Artifact {
            path: "file".into(),
            remote: Some(RemoteHost {
                host: "huggingface.co".into(),
                redirected: false,
                attempts: 2,
                failures: 2,
            }),
            source: Box::new(source),
        })
    };
    let mut outcomes = Outcomes::new(3);
    assert!(outcomes.record(0, failure(DownloadError::Transport(TransportFailure::Dns))));
    assert!(!outcomes.record(1, failure(DownloadError::DigestMismatch)));
    assert!(!outcomes.record(2, Err(DownloadError::Cancelled)));
    let report = outcomes.into_report(DownloadSummary::default());
    assert_eq!(report.first_failure, Some(0));
    let FileOutcome::Failed(first) = &report.outcomes[0] else {
        panic!("first outcome")
    };
    assert!(first.fallback_reason().is_some());
    assert!(
        matches!(&report.outcomes[1], FileOutcome::Failed(error) if error.is_integrity_failure())
    );
    assert!(matches!(report.outcomes[2], FileOutcome::Cancelled));
}

#[tokio::test]
async fn verify_final_checks_the_installed_file_without_side_effects() {
    let destination = private_directory();
    let cache = Cache::open(destination.path()).unwrap();
    let token = DownloadCancellation::new();
    let artifact = Artifact::new(
        "weights/model",
        "https://huggingface.co/model",
        11,
        &sha(b"model bytes"),
    )
    .unwrap();
    assert!(!cache.verify_final(&artifact, &token).unwrap());
    assert!(
        !destination.path().join("weights").exists(),
        "no directory is created"
    );

    let weights = destination.path().join("weights");
    fs::create_dir(&weights).unwrap();
    fs::set_permissions(&weights, fs::Permissions::from_mode(0o700)).unwrap();
    let path = weights.join("model");
    fs::write(&path, b"model bytes").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(cache.verify_final(&artifact, &token).unwrap());
    fs::write(&path, b"other bytes").unwrap();
    assert!(!cache.verify_final(&artifact, &token).unwrap());
    fs::write(&path, b"short").unwrap();
    assert!(!cache.verify_final(&artifact, &token).unwrap());

    token.cancel();
    assert!(matches!(
        cache.verify_final(&artifact, &token),
        Err(DownloadError::Cancelled)
    ));
    let staging: Vec<_> = fs::read_dir(destination.path().join(cache::STAGING_DIR))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(staging, ["lock"], "no partial or sidecar is created");
}

#[tokio::test]
async fn download_into_keeps_the_callers_cache_lock() {
    let server = Server::start(serving(b"model bytes")).await;
    let destination = private_directory();
    let manifest = manifest(&[("model", &server.url("/model"), b"model bytes")]);
    let cache = Arc::new(Cache::open(destination.path()).unwrap());
    let downloader = downloader(resolving(), 1);
    let report = downloader
        .download_into(&cache, &manifest, &DownloadCancellation::new(), |_| {})
        .await;
    assert_eq!(report.into_result().unwrap().downloaded_files, 1);
    assert!(matches!(
        downloader
            .download_report(
                &manifest,
                destination.path(),
                &DownloadCancellation::new(),
                |_| {}
            )
            .await,
        Err(DownloadError::Busy)
    ));
    let artifact = &manifest.artifacts()[0];
    assert!(
        cache
            .verify_final(artifact, &DownloadCancellation::new())
            .unwrap()
    );
}

#[test]
fn retry_policies_outside_the_supported_range_are_refused() {
    for retry in [
        RetryPolicy {
            attempts: 0,
            ..RetryPolicy::default()
        },
        RetryPolicy {
            attempts: 11,
            ..RetryPolicy::default()
        },
        RetryPolicy {
            backoff: vec![Duration::from_secs(601)],
            ..RetryPolicy::default()
        },
        RetryPolicy {
            dns_confirm: Some(Duration::from_secs(601)),
            ..RetryPolicy::default()
        },
    ] {
        assert!(matches!(
            Downloader::new(DownloadOptions {
                retry,
                ..DownloadOptions::default()
            }),
            Err(DownloadError::InvalidOptions(_))
        ));
    }
}

#[test]
fn the_default_policy_backs_off_one_then_four_seconds() {
    let policy = RetryPolicy::default();
    let mut used = RetriesUsed::default();
    let timeout = DownloadError::Transport(TransportFailure::Timeout);
    assert_eq!(
        policy.next_delay(&timeout, false, &mut used),
        Some(Duration::from_secs(1))
    );
    assert_eq!(
        policy.next_delay(&DownloadError::HttpStatus(503), false, &mut used),
        Some(Duration::from_secs(4))
    );
    assert_eq!(policy.next_delay(&timeout, false, &mut used), None);
    let mut used = RetriesUsed::default();
    let dns = DownloadError::Transport(TransportFailure::Dns);
    assert_eq!(
        policy.next_delay(&dns, false, &mut used),
        Some(Duration::from_secs(2))
    );
    assert_eq!(policy.next_delay(&dns, false, &mut used), None);
    let forbidden = DownloadError::HttpStatus(403);
    assert_eq!(policy.next_delay(&forbidden, false, &mut used), None);
    assert_eq!(
        policy.next_delay(&forbidden, true, &mut used),
        Some(Duration::ZERO)
    );
    assert_eq!(policy.next_delay(&forbidden, true, &mut used), None);
    for final_error in [
        DownloadError::Transport(TransportFailure::Tls),
        DownloadError::HttpStatus(401),
        DownloadError::HttpStatus(451),
        DownloadError::HttpStatus(404),
        DownloadError::DigestMismatch,
    ] {
        assert_eq!(
            policy.next_delay(&final_error, true, &mut RetriesUsed::default()),
            None
        );
    }
}

/// `present_bytes` counts final files of their pinned length and the bytes
/// a partial slot holds, without hashing, locking or creating anything.
#[test]
fn present_bytes_counts_final_files_and_partial_slots() {
    let root = private_directory();
    let destination = root.path().join("model");
    let manifest = manifest(&[
        (
            "config.json",
            "https://example.com/config.json",
            b"{\"a\":1}",
        ),
        (
            "weights/model.bin",
            "https://example.com/model.bin",
            b"0123456789",
        ),
        (
            "tokenizer.json",
            "https://example.com/tokenizer.json",
            b"tokens",
        ),
    ]);
    // Nothing there yet, and nothing created by asking.
    assert_eq!(manifest.present_bytes(&destination).unwrap(), 0);
    assert!(!destination.exists());

    fs::create_dir(&destination).unwrap();
    fs::set_permissions(&destination, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(destination.join("config.json"), b"{\"a\":1}").unwrap();
    // A final file of another length counts nothing.
    fs::write(destination.join("tokenizer.json"), b"tok").unwrap();
    let weights = &manifest.artifacts()[1];
    let cache = Arc::new(Cache::open(&destination).unwrap());
    let partial = cache
        .clone()
        .prepare(weights, "fixture-revision", &DownloadCancellation::new())
        .unwrap()
        .expect("the weights are missing");
    partial
        .restart(Some("\"etag\"".into()))
        .unwrap()
        .append(b"01234")
        .unwrap()
        .flush()
        .unwrap();
    assert_eq!(manifest.present_bytes(&destination).unwrap(), 7 + 5);
    drop(cache);

    // Every file in place counts its pinned size.
    fs::create_dir_all(destination.join("weights")).unwrap();
    fs::write(destination.join("weights/model.bin"), b"0123456789").unwrap();
    fs::write(destination.join("tokenizer.json"), b"tokens").unwrap();
    assert_eq!(
        manifest.present_bytes(&destination).unwrap(),
        manifest.total_bytes()
    );
}

/// An HTTP part is written in order, so its length counts, even where the
/// file system reports its blocks late; a part the swarm claimed is written
/// at piece offsets, so only its allocated blocks count.
#[test]
fn present_bytes_counts_an_http_part_by_length_and_a_swarm_part_by_blocks() {
    let root = private_directory();
    let destination = root.path().join("model");
    let manifest = manifest(&[(
        "weights.bin",
        "https://example.com/weights.bin",
        &[7; 64 * 1024],
    )]);
    let artifact = &manifest.artifacts()[0];
    let staging = destination.join(cache::STAGING_DIR);
    fs::create_dir_all(&staging).unwrap();
    let key = cache::path_key(&artifact.path);
    // A sparse part: its length is set, but no block holds data.
    fs::File::create(staging.join(format!("{key}.part")))
        .unwrap()
        .set_len(48 * 1024)
        .unwrap();
    let record = |identity: &str| {
        fs::write(
            staging.join(format!("{key}.json")),
            serde_json::json!({ "identity": identity, "etag": "\"etag\"" }).to_string(),
        )
        .unwrap();
    };
    record("an HTTP slot's identity");
    assert_eq!(manifest.present_bytes(&destination).unwrap(), 48 * 1024);
    // No sidecar is no swarm claim either.
    fs::remove_file(staging.join(format!("{key}.json"))).unwrap();
    assert_eq!(manifest.present_bytes(&destination).unwrap(), 48 * 1024);
    record(&cache::swarm_identity(artifact));
    assert!(manifest.present_bytes(&destination).unwrap() < 48 * 1024);
}
