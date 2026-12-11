//! The fetch orchestrator end to end: a scripted Hugging Face server (F1), a
//! scripted Pirate Face site (F2) and in-process seeders (F4), all on
//! loopback. DNS answers come from a scripted resolver, and the swarm has no
//! DHT, trackers or blocklist, so nothing leaves the machine.

use super::super::{
    api::Outage,
    fetch::{
        Decision, Fallback, FetchError, FetchNetwork, FetchNotice, FetchOptions, FetchSummary,
        FetchUpdate, MAX_REPLACEMENTS, NoGate, NoticeDecision, NoticeTorrent, SwarmNotice, decide,
        fetch_model, fetch_with, handover, human_bytes,
    },
    plan::{LicenceGate, MissingFile, MissingReason},
    storage::{PinnedShared, StorageAbort},
    swarm::{
        IntegrityCause, LoopbackNetwork, NoPeersDetail, SessionHook, SwarmConfig, SwarmError,
        SwarmNetwork, TorrentHook,
    },
};
use super::{
    Answer, KIB, ListingJson, Seeder, Seeding, Site, SiteFixture, TorrentBuilder, content,
    sha256_hex,
    swarm::{SERIAL, eventually},
};
use crate::{
    catalog::PinnedArtifact,
    download::{
        Artifact, ArtifactManifest, Cache, DownloadCancellation, DownloadError, DownloadOptions,
        DownloadProgress, DownloadReport, DownloadSummary, FallbackReason, FileOutcome, Network,
        RemoteHost, RetryPolicy, TransportFailure, resolve::scripted::ScriptedResolver,
    },
    test_http::{Action, Framing, Server, UntrustedTls},
};
use librqbit::Session;
use std::{
    fs,
    net::SocketAddr,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const REPOSITORY: &str = "org/model";
const REVISION: &str = "pinned-revision";
const SOURCE: PinnedArtifact = PinnedArtifact {
    repository: REPOSITORY,
    revision: REVISION,
    directory: None,
};
const MODEL: &str = "Fixture Model";
const PIECE: u64 = 16 * KIB;
const MIB: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(120);
/// The first-data timer of runs expected to find no data.
const SHORT: Duration = Duration::from_secs(3);
/// Timers of runs expected to finish; long enough for a slow CI machine.
const LONG: Duration = Duration::from_secs(30);

fn private_directory() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn hf_url(port: u16, path: &str) -> String {
    format!("http://localhost:{port}/{REPOSITORY}/resolve/{REVISION}/{path}")
}

fn artifact(path: &str, url: &str, bytes: &[u8]) -> Artifact {
    Artifact::new(path, url, bytes.len() as u64, &sha256_hex(bytes)).unwrap()
}

fn manifest(artifacts: Vec<Artifact>) -> ArtifactManifest {
    ArtifactManifest::new(REVISION, artifacts).unwrap()
}

fn options<G>(fallback: Fallback<G>) -> FetchOptions<G> {
    FetchOptions {
        model: MODEL.into(),
        download: DownloadOptions {
            max_concurrency: 4,
            read_timeout: Duration::from_secs(2),
            retry: RetryPolicy {
                backoff: vec![Duration::ZERO; 2],
                dns_confirm: Some(Duration::ZERO),
                ..RetryPolicy::default()
            },
            ..DownloadOptions::default()
        },
        fallback,
    }
}

fn swarm_config(network: LoopbackNetwork, first_data: Duration) -> SwarmConfig {
    SwarmConfig {
        first_data,
        stall: LONG,
        tick: Duration::from_millis(100),
        network: SwarmNetwork::Loopback(network),
    }
}

fn fetch_network(
    resolver: Arc<ScriptedResolver>,
    site: &SiteFixture,
    peers: &[SocketAddr],
    first_data: Duration,
) -> FetchNetwork {
    FetchNetwork {
        http: Network {
            resolver,
            loopback_redirects: true,
        },
        mirror: Some(site.api.clone()),
        swarm: swarm_config(
            LoopbackNetwork {
                peers: peers.to_vec(),
                ..LoopbackNetwork::default()
            },
            first_data,
        ),
    }
}

/// Records every notice the gate saw and answers each with one decision.
#[derive(Clone, Default)]
struct Gate(Arc<Mutex<Vec<SwarmNotice>>>);

impl Gate {
    fn answering(
        &self,
        decision: NoticeDecision,
    ) -> impl AsyncFnMut(&SwarmNotice) -> NoticeDecision + use<> {
        let seen = Arc::clone(&self.0);
        async move |notice: &SwarmNotice| {
            seen.lock().unwrap().push(notice.clone());
            decision
        }
    }

    fn calls(&self) -> Vec<SwarmNotice> {
        self.0.lock().unwrap().clone()
    }
}

struct Run {
    result: Result<FetchSummary, FetchError>,
    updates: Vec<FetchUpdate>,
}

impl Run {
    fn summary(&self) -> &FetchSummary {
        match &self.result {
            Ok(summary) => summary,
            Err(error) => panic!("fetch failed: {error}"),
        }
    }

    fn error(&self) -> &FetchError {
        match &self.result {
            Ok(summary) => panic!("fetch succeeded: {summary:?}"),
            Err(error) => error,
        }
    }

    fn notices(&self) -> Vec<FetchNotice> {
        self.updates
            .iter()
            .filter_map(|update| match update {
                FetchUpdate::Notice(notice) => Some(notice.clone()),
                FetchUpdate::Progress(_) => None,
            })
            .collect()
    }

    fn last_progress(&self) -> DownloadProgress {
        self.updates
            .iter()
            .rev()
            .find_map(|update| match update {
                FetchUpdate::Progress(progress) => Some(*progress),
                FetchUpdate::Notice(_) => None,
            })
            .expect("progress")
    }
}

async fn fetch<G>(
    network: &FetchNetwork,
    manifest: &ArtifactManifest,
    destination: &Path,
    options: FetchOptions<G>,
    cancellation: &DownloadCancellation,
) -> Run
where
    G: AsyncFnMut(&SwarmNotice) -> NoticeDecision,
{
    let mut updates = Vec::new();
    let result = tokio::time::timeout(
        DEADLINE,
        fetch_with(
            network,
            manifest,
            &SOURCE,
            destination,
            options,
            cancellation,
            |update| updates.push(update),
        ),
    )
    .await
    .expect("fetch deadline");
    Run { result, updates }
}

/// Every request to the site carries Quip's user agent and nothing that
/// identifies the user.
fn assert_anonymous(site: &SiteFixture) {
    for request in site.requests() {
        let agent = request.header("user-agent").unwrap_or_default();
        assert!(agent.starts_with("quip/"), "{agent}");
        assert_eq!(request.header("authorization"), None);
        assert_eq!(request.header("cookie"), None);
    }
}

fn staging_names(destination: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(destination.join(".quip-download"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn rejected(destination: &Path) -> Vec<String> {
    Cache::open(destination)
        .unwrap()
        .rejected()
        .unwrap()
        .into_iter()
        .map(|entry| entry.infohash)
        .collect()
}

fn write_private(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

// --- End to end -------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_transfers_continue_from_the_swarm_matched_by_content() {
    let _serial = SERIAL.lock().await;
    let weights: &'static [u8] = content(41, 512 * KIB as usize).leak();
    let config: &'static [u8] = content(42, 2048).leak();
    let prefix = 200 * KIB as usize;
    let hf = Server::start(move |request| {
        if request.path().ends_with("/config.json") {
            Action::bytes(200, "application/json", config)
        } else {
            // Every request for the weights is cut after the same prefix.
            Action::bytes(200, "application/octet-stream", &weights[..prefix])
                .header("ETag", "\"w1\"")
                .framing(Framing::Truncated(weights.len()))
        }
    })
    .await;
    let port = hf.addr.port();
    let manifest = manifest(vec![
        artifact("config.json", &hf_url(port, "config.json"), config)
            .with_bearer_token("hf_fixture_secret")
            .unwrap(),
        artifact(
            "weights/model.safetensors",
            &hf_url(port, "weights/model.safetensors"),
            weights,
        )
        .with_bearer_token("hf_fixture_secret")
        .unwrap(),
    ]);

    // The listing names other paths at another revision; only the content
    // matches the pins.
    let torrent = TorrentBuilder::new(PIECE)
        .file("model-00001-of-00001.safetensors", weights)
        .file("config.json", config);
    let mut site = Site::default();
    let infohash = site.serve(&torrent);
    let mut listing = ListingJson::new(
        REPOSITORY,
        vec![
            ("model-00001-of-00001.safetensors", sha256_hex(weights)),
            ("config.json", sha256_hex(config)),
        ],
        Some(&infohash),
    );
    listing.revision = "another-revision";
    site.listing(REPOSITORY, None, vec![listing.answer()]);
    let site = SiteFixture::start(site).await;
    let seeder = Seeder::start(&torrent, Seeding::Complete).await;

    let destination = private_directory();
    let gate = Gate::default();
    let network = fetch_network(ScriptedResolver::new([]), &site, &[seeder.addr], LONG);
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options(Fallback::On(gate.answering(NoticeDecision::Proceed))),
        &DownloadCancellation::new(),
    )
    .await;
    let summary = run.summary();
    let reason = FallbackReason::Unreachable {
        host: "localhost".into(),
        failure: TransportFailure::Interrupted,
        failures: 3,
    };
    assert_eq!(summary.fallback, Some(reason.clone()));
    assert_eq!(summary.http.downloaded_files, 1);
    assert_eq!(summary.verified_on_disk, 0);
    assert_eq!(summary.replacements, 0);
    let swarm = summary.swarm.expect("swarm phase");
    assert_eq!(swarm.published_files, 1);
    assert_eq!(swarm.published_bytes, weights.len() as u64);
    // The HTTP prefix's 12 complete pieces were reused.
    assert_eq!(
        swarm.transferred_bytes,
        weights.len() as u64 - (prefix as u64 / PIECE) * PIECE
    );
    assert_eq!(
        fs::read(destination.path().join("weights/model.safetensors")).unwrap(),
        weights
    );
    assert_eq!(
        fs::read(destination.path().join("config.json")).unwrap(),
        config
    );
    assert!(!destination.path().join("config.json.part").exists());

    assert_eq!(
        run.notices(),
        [
            FetchNotice::LookingOnPirateFace {
                model: MODEL.into(),
                reason: reason.clone(),
            },
            // config.json came from Hugging Face before the cut transfers.
            FetchNotice::Found {
                files: 1,
                verified: 1,
                repositories: vec![REPOSITORY.into()],
                listed_seeders: 0,
            },
        ]
    );
    assert_eq!(
        run.notices()[1].to_string(),
        format!(
            "Found the 1 file still needed on Pirate Face in {REPOSITORY} (listed seeders: 0). 1 file was already verified."
        )
    );
    assert_eq!(
        gate.calls(),
        [SwarmNotice {
            model: MODEL.into(),
            reason,
            files: 1,
            bytes: weights.len() as u64,
            torrents: vec![NoticeTorrent {
                repository: REPOSITORY.into(),
                infohash: infohash.clone(),
                listed_seeders: 0,
            }],
        }]
    );
    let last = run.last_progress();
    assert_eq!((last.verified_files, last.total_files), (2, 2));
    assert_eq!(last.verified_bytes, manifest.total_bytes());
    assert!(last.swarm.is_some());

    // One listing, one torrent and the tracker list, none of them carrying
    // the Hugging Face token, which Hugging Face did receive.
    assert_eq!(
        site.listing_requests(),
        [(REPOSITORY.to_owned(), None::<String>)]
    );
    assert_eq!(site.torrent_requests(), 1);
    assert!(site.index_requests().is_empty());
    assert_anonymous(&site);
    assert!(
        hf.requests()
            .iter()
            .all(|request| request.header("authorization") == Some("Bearer hf_fixture_secret"))
    );
    assert_eq!(hf.requests().len(), 4);
    seeder.stop().await;
}

// --- Triggers and non-triggers ------------------------------------------------

/// A Hugging Face stand-in whose path names the answer: `/status/<code>/…`,
/// `/hang/…`, `/close/…`, `/long/…` (one byte too many, with no declared
/// length), `/other/…` (the pinned length with other bytes), and anything
/// else the pinned bytes.
async fn scripted_hugging_face(pinned: &'static [u8]) -> Server {
    Server::start(move |request| {
        let path = request.path();
        let mut parts = path.trim_start_matches('/').split('/');
        match parts.next().unwrap_or_default() {
            "status" => Action::status(parts.next().unwrap().parse().unwrap()),
            "hang" => Action::Hang,
            "close" => Action::Close,
            "long" => {
                let mut longer = pinned.to_vec();
                longer.push(0);
                Action::bytes(200, "application/octet-stream", longer)
                    .framing(Framing::CloseDelimited)
            }
            "other" => Action::bytes(
                200,
                "application/octet-stream",
                pinned.iter().map(|byte| !byte).collect::<Vec<u8>>(),
            ),
            _ => Action::bytes(200, "application/octet-stream", pinned),
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_trigger_moves_the_download_to_the_mirror() {
    let pinned: &'static [u8] = content(3, 4096).leak();
    let hf = scripted_hugging_face(pinned).await;
    let port = hf.addr.port();
    let tls = UntrustedTls::start();
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    // Nothing is listed, so every fallback ends at the lookup.
    let site = SiteFixture::start(Site::default()).await;
    let unreachable = |host: &str, failure, failures| FallbackReason::Unreachable {
        host: host.into(),
        failure,
        failures,
    };
    let cases: Vec<(String, Arc<ScriptedResolver>, FallbackReason)> = vec![
        (
            hf_url(port, "model.bin"),
            ScriptedResolver::failing(),
            unreachable("localhost", TransportFailure::Dns, 2),
        ),
        (
            format!("http://{closed}/model.bin"),
            ScriptedResolver::new([]),
            unreachable("127.0.0.1", TransportFailure::Connect, 3),
        ),
        (
            format!("https://{}/model.bin", tls.addr),
            ScriptedResolver::new([]),
            unreachable("127.0.0.1", TransportFailure::Tls, 1),
        ),
        (
            format!("http://localhost:{port}/hang/model.bin"),
            ScriptedResolver::new([]),
            unreachable("localhost", TransportFailure::Timeout, 3),
        ),
        (
            format!("http://localhost:{port}/close/model.bin"),
            ScriptedResolver::new([]),
            unreachable("localhost", TransportFailure::Interrupted, 3),
        ),
        (
            format!("http://localhost:{port}/status/401/model.bin"),
            ScriptedResolver::new([]),
            FallbackReason::AuthenticationRequired {
                host: "localhost".into(),
                status: 401,
                redirected: false,
                failures: 1,
            },
        ),
        (
            format!("http://localhost:{port}/status/403/model.bin"),
            ScriptedResolver::new([]),
            FallbackReason::AuthenticationRequired {
                host: "localhost".into(),
                status: 403,
                redirected: false,
                failures: 1,
            },
        ),
        (
            format!("http://localhost:{port}/status/451/model.bin"),
            ScriptedResolver::new([]),
            FallbackReason::LegalReasons {
                host: "localhost".into(),
            },
        ),
    ]
    .into_iter()
    .chain([500, 502, 503, 504].map(|status| {
        (
            format!("http://localhost:{port}/status/{status}/model.bin"),
            ScriptedResolver::new([]),
            FallbackReason::ServerError {
                host: "localhost".into(),
                status,
                failures: 3,
            },
        )
    }))
    .collect();
    for (index, (url, resolver, expected)) in cases.into_iter().enumerate() {
        let destination = private_directory();
        let manifest = manifest(vec![artifact("model.bin", &url, pinned)]);
        let network = fetch_network(resolver, &site, &[], SHORT);
        let mut options = options(Fallback::On(
            Gate::default().answering(NoticeDecision::Proceed),
        ));
        options.download.read_timeout = Duration::from_millis(300);
        let run = fetch(
            &network,
            &manifest,
            destination.path(),
            options,
            &DownloadCancellation::new(),
        )
        .await;
        match run.error() {
            FetchError::NotMirrored {
                model,
                reason,
                missing,
                found_in,
            } => {
                assert_eq!(model, MODEL);
                assert_eq!(reason, &expected, "{url}");
                assert_eq!(
                    missing,
                    &[MissingFile {
                        path: "model.bin".into(),
                        size: pinned.len() as u64,
                        reason: MissingReason::NotListed,
                    }]
                );
                assert!(found_in.is_empty());
            }
            other => panic!("{url}: expected NotMirrored, got {other}"),
        }
        assert_eq!(
            run.notices()[0],
            FetchNotice::LookingOnPirateFace {
                model: MODEL.into(),
                reason: expected,
            }
        );
        // One catalog listing per run, and no by-SHA-256 query for a small file.
        assert_eq!(site.listing_requests().len(), index + 1, "{url}");
    }
    assert!(site.index_requests().is_empty());
    assert_eq!(site.torrent_requests(), 0);
    assert_anonymous(&site);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn other_failures_never_contact_pirate_face() {
    let pinned: &'static [u8] = content(4, 4096).leak();
    let hf = scripted_hugging_face(pinned).await;
    let port = hf.addr.port();
    let site = SiteFixture::start(Site::default()).await;
    let network = fetch_network(ScriptedResolver::new([]), &site, &[], SHORT);
    let gate = Gate::default();
    let attempt = async |route: &str, destination: &Path, cancellation: &DownloadCancellation| {
        let url = format!("http://localhost:{port}/{route}/model.bin");
        let manifest = manifest(vec![artifact("model.bin", &url, pinned)]);
        fetch(
            &network,
            &manifest,
            destination,
            options(Fallback::On(gate.answering(NoticeDecision::Proceed))),
            cancellation,
        )
        .await
    };
    let source = |run: &Run| match run.error() {
        FetchError::Source {
            reason: None,
            error,
        } => error.to_string(),
        other => panic!("expected an unchanged error, got {other}"),
    };

    for status in [404, 410, 429] {
        let destination = private_directory();
        let run = attempt(
            &format!("status/{status}"),
            destination.path(),
            &DownloadCancellation::new(),
        )
        .await;
        assert!(source(&run).contains(&format!("HTTP {status}")));
        assert!(run.notices().is_empty());
    }
    for route in ["long", "other"] {
        let destination = private_directory();
        let run = attempt(route, destination.path(), &DownloadCancellation::new()).await;
        let message = run.error().to_string();
        assert!(
            message.ends_with(
                "\nThis is an integrity failure; Quip does not fall back to a mirror for it."
            ),
            "{message}"
        );
        assert!(matches!(
            run.error(),
            FetchError::Source { reason: None, error } if error.is_integrity_failure()
        ));
    }

    // A destination others can read is unsafe, and a held lock is busy.
    let open = tempfile::tempdir().unwrap();
    fs::set_permissions(open.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let run = attempt("served", open.path(), &DownloadCancellation::new()).await;
    assert!(matches!(
        run.error(),
        FetchError::Source {
            reason: None,
            error: DownloadError::UnsafeDestination(_)
        }
    ));
    let destination = private_directory();
    let held = Cache::open(destination.path()).unwrap();
    let run = attempt(
        "status/503",
        destination.path(),
        &DownloadCancellation::new(),
    )
    .await;
    assert!(matches!(
        run.error(),
        FetchError::Source {
            reason: None,
            error: DownloadError::Busy
        }
    ));
    drop(held);

    // Cancelled before the run, and while Hugging Face does not answer.
    let cancelled = DownloadCancellation::new();
    cancelled.cancel();
    let run = attempt("status/503", destination.path(), &cancelled).await;
    assert!(matches!(run.error(), FetchError::Cancelled));
    let cancellation = DownloadCancellation::new();
    let later = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        later.cancel();
    });
    let run = attempt("hang", destination.path(), &cancellation).await;
    assert!(matches!(run.error(), FetchError::Cancelled));

    assert!(site.requests().is_empty());
    assert!(gate.calls().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_the_fallback_off_the_hugging_face_failure_ends_the_run() {
    let pinned: &'static [u8] = content(5, 4096).leak();
    let site = SiteFixture::start(Site::default()).await;
    let network = fetch_network(ScriptedResolver::failing(), &site, &[], SHORT);
    let destination = private_directory();
    let manifest = manifest(vec![artifact("model.bin", &hf_url(9, "model.bin"), pinned)]);
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options(Fallback::off()),
        &DownloadCancellation::new(),
    )
    .await;
    match run.error() {
        FetchError::Source {
            reason: Some(reason),
            error,
        } => {
            assert_eq!(
                reason,
                &FallbackReason::Unreachable {
                    host: "localhost".into(),
                    failure: TransportFailure::Dns,
                    failures: 2,
                }
            );
            assert_eq!(error.fallback_reason().as_ref(), Some(reason));
        }
        other => panic!("expected the Hugging Face failure, got {other}"),
    }
    let message = run.error().to_string();
    assert!(
        message.ends_with("\nPirate Face fallback is off (pirate_face_fallback = false)."),
        "{message}"
    );
    assert!(run.notices().is_empty());
    assert!(site.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_hugging_face_completes_never_calls_the_gate() {
    let pinned: &'static [u8] = content(6, 4096).leak();
    let hf = scripted_hugging_face(pinned).await;
    let site = SiteFixture::start(Site::default()).await;
    let network = fetch_network(ScriptedResolver::new([]), &site, &[], SHORT);
    let destination = private_directory();
    let manifest = manifest(vec![artifact(
        "model.bin",
        &hf_url(hf.addr.port(), "model.bin"),
        pinned,
    )]);
    let gate = Gate::default();
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options(Fallback::On(gate.answering(NoticeDecision::Proceed))),
        &DownloadCancellation::new(),
    )
    .await;
    assert_eq!(
        run.summary(),
        &FetchSummary {
            http: DownloadSummary {
                cached_files: 0,
                downloaded_files: 1,
                transferred_bytes: pinned.len() as u64,
            },
            ..FetchSummary::default()
        }
    );
    assert!(gate.calls().is_empty());
    assert!(site.requests().is_empty());
}

// --- The decision and the handover --------------------------------------------

fn failed(path: &str, source: DownloadError) -> FileOutcome {
    FileOutcome::Failed(DownloadError::Artifact {
        path: path.into(),
        remote: Some(RemoteHost {
            host: "huggingface.co".into(),
            redirected: false,
            attempts: 2,
            failures: 2,
        }),
        source: Box::new(source),
    })
}

fn report(outcomes: Vec<FileOutcome>, first_failure: Option<usize>) -> DownloadReport {
    DownloadReport {
        summary: DownloadSummary::default(),
        outcomes,
        first_failure,
    }
}

#[test]
fn an_integrity_failure_wins_over_an_earlier_eligible_failure() {
    // Worker A failed DNS first; worker B, already past its last cancellation
    // check, then failed its pin. The decision returns B's integrity error.
    let dns = || failed("a.bin", DownloadError::Transport(TransportFailure::Dns));
    let mismatch = || failed("b.bin", DownloadError::DigestMismatch);
    for (outcomes, first) in [
        (vec![dns(), mismatch(), FileOutcome::Cancelled], Some(0)),
        (vec![mismatch(), dns(), FileOutcome::NotStarted], Some(1)),
    ] {
        match decide(report(outcomes, first), false) {
            Err(FetchError::Source {
                reason: None,
                error,
            }) => {
                assert!(error.is_integrity_failure());
                assert!(error.to_string().starts_with("artifact b.bin:"));
            }
            other => panic!("expected the integrity error, got {other:?}"),
        }
    }
    // Even when the caller also cancelled.
    assert!(matches!(
        decide(report(vec![dns(), mismatch()], Some(0)), true),
        Err(FetchError::Source { reason: None, .. })
    ));
}

#[test]
fn a_failure_that_allows_no_mirror_is_returned_unchanged() {
    let dns = || failed("a.bin", DownloadError::Transport(TransportFailure::Dns));
    let missing = failed("b.bin", DownloadError::HttpStatus(404));
    match decide(report(vec![dns(), missing], Some(0)), false) {
        Err(FetchError::Source {
            reason: None,
            error,
        }) => assert_eq!(
            error.to_string(),
            "artifact b.bin: artifact server returned HTTP 404 (huggingface.co, 2 attempts)"
        ),
        other => panic!("expected the 404, got {other:?}"),
    }
    // Only eligible failures: the first in completion order is the reason,
    // and every unverified file goes on.
    match decide(
        report(
            vec![
                FileOutcome::Verified,
                failed("b.bin", DownloadError::HttpStatus(503)),
                dns(),
                FileOutcome::NotStarted,
            ],
            Some(2),
        ),
        false,
    ) {
        Ok(Decision::Eligible {
            reason, unverified, ..
        }) => {
            assert!(matches!(
                reason,
                FallbackReason::Unreachable {
                    failure: TransportFailure::Dns,
                    ..
                }
            ));
            assert_eq!(unverified, [1, 2, 3]);
        }
        other => panic!("expected a fallback, got {other:?}"),
    }
    assert!(matches!(
        decide(report(vec![dns()], Some(0)), true),
        Err(FetchError::Cancelled)
    ));
    assert!(matches!(
        decide(
            report(vec![FileOutcome::Verified, FileOutcome::Cancelled], Some(1)),
            false
        ),
        Err(FetchError::Cancelled)
    ));
    assert!(matches!(
        decide(report(vec![FileOutcome::Verified], None), false),
        Ok(Decision::Done(_))
    ));
}

#[tokio::test]
async fn the_handover_checks_only_files_the_http_phase_did_not_verify() {
    let destination = private_directory();
    let cache = Arc::new(Cache::open(destination.path()).unwrap());
    let bytes = [content(1, 1000), content(2, 2000), content(3, 3000)];
    let manifest = manifest(
        ["first.bin", "second.bin", "third.bin"]
            .iter()
            .zip(&bytes)
            .map(|(path, bytes)| artifact(path, &hf_url(9, path), bytes))
            .collect(),
    );
    // The first file was verified by the HTTP phase and has since gone: a
    // second check would find it missing. The third is in place.
    write_private(&destination.path().join("third.bin"), &bytes[2]);
    let mut updates = Vec::new();
    let needed = handover(
        &cache,
        &manifest,
        &[1, 2],
        77,
        1,
        &DownloadCancellation::new(),
        &mut |update| updates.push(update),
    )
    .await
    .unwrap();
    assert_eq!(needed, [1]);
    let progress: Vec<(usize, u64, u64)> = updates
        .iter()
        .map(|update| match update {
            FetchUpdate::Progress(progress) => (
                progress.verified_files,
                progress.verified_bytes,
                progress.transferred_bytes,
            ),
            FetchUpdate::Notice(notice) => panic!("unexpected notice {notice:?}"),
        })
        .collect();
    assert_eq!(progress, [(1, 1000, 77), (2, 4000, 77)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_handover_checks_several_files_at_once_and_stops_on_a_failure() {
    let destination = private_directory();
    let cache = Arc::new(Cache::open(destination.path()).unwrap());
    let files: Vec<(String, Vec<u8>)> = (0..12u8)
        .map(|index| {
            (
                format!("shard-{index:02}.bin"),
                content(index, 64 * KIB as usize + usize::from(index)),
            )
        })
        .collect();
    let manifest = manifest(
        files
            .iter()
            .map(|(path, bytes)| artifact(path, &hf_url(9, path), bytes))
            .collect(),
    );
    // Of every three files, the first is missing, the second has other
    // bytes of its pinned length, and the third is in place.
    let mut in_place = 0;
    for (index, (path, bytes)) in files.iter().enumerate() {
        let path = destination.path().join(path);
        match index % 3 {
            0 => {}
            1 => write_private(&path, &content(99, bytes.len())),
            _ => {
                write_private(&path, bytes);
                in_place += bytes.len() as u64;
            }
        }
    }
    let all: Vec<usize> = (0..files.len()).collect();
    let mut updates = Vec::new();
    let needed = handover(
        &cache,
        &manifest,
        &all,
        0,
        4,
        &DownloadCancellation::new(),
        &mut |update| updates.push(update),
    )
    .await
    .unwrap();
    // In manifest order, whatever order the checks ended in.
    assert_eq!(needed, [0, 1, 3, 4, 6, 7, 9, 10]);
    // The starting totals, then one update per verified file.
    assert_eq!(updates.len(), 1 + 4);
    match updates.last() {
        Some(FetchUpdate::Progress(progress)) => assert_eq!(
            (progress.verified_files, progress.verified_bytes),
            (4, in_place)
        ),
        other => panic!("expected progress, got {other:?}"),
    }

    // The caller's cancellation ends the handover as cancelled.
    let cancelled = DownloadCancellation::new();
    cancelled.cancel();
    let result = handover(&cache, &manifest, &all, 0, 4, &cancelled, &mut |_| {}).await;
    assert!(matches!(result, Err(FetchError::Cancelled)), "{result:?}");

    // A directory in a pin's path that is a file ends it with that error.
    let nested = content(7, 1000);
    let unsafe_manifest = ArtifactManifest::new(
        REVISION,
        vec![
            artifact("dir/nested.bin", &hf_url(9, "dir/nested.bin"), &nested),
            artifact("shard-02.bin", &hf_url(9, "shard-02.bin"), &files[2].1),
        ],
    )
    .unwrap();
    write_private(&destination.path().join("dir"), b"not a directory");
    let result = handover(
        &cache,
        &unsafe_manifest,
        &[0, 1],
        0,
        4,
        &DownloadCancellation::new(),
        &mut |_| {},
    )
    .await;
    assert!(
        matches!(
            result,
            Err(FetchError::Source {
                reason: None,
                error: DownloadError::UnsafeDestination(_)
            })
        ),
        "{result:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_seven_of_twenty_eight_files_on_disk_send_one_pin_to_the_mirror() {
    let _serial = SERIAL.lock().await;
    let files: Vec<(String, Vec<u8>)> = (0..28)
        .map(|index| (format!("shard-{index:02}.bin"), content(index as u8, MIB)))
        .collect();
    let destination = private_directory();
    // Every shard but the first is already installed.
    for (path, bytes) in &files[1..] {
        write_private(&destination.path().join(path), bytes);
    }
    let manifest = manifest(
        files
            .iter()
            .map(|(path, bytes)| artifact(path, &hf_url(9, path), bytes))
            .collect(),
    );
    // The catalog repository is not listed; the index names another one for
    // the missing shard only.
    let torrent = TorrentBuilder::new(64 * KIB).file("x.bin", &files[0].1);
    let mut site = Site::default();
    let infohash = site.serve(&torrent);
    let missing = sha256_hex(&files[0].1);
    site.indexed(&missing, "other/shards", "x.bin");
    site.listing(
        "other/shards",
        None,
        vec![
            ListingJson::new(
                "other/shards",
                vec![("x.bin", missing.clone())],
                Some(&infohash),
            )
            .answer(),
        ],
    );
    let site = SiteFixture::start(site).await;
    let seeder = Seeder::start(&torrent, Seeding::Complete).await;
    // One worker starts with the missing shard and fails DNS, so the HTTP
    // phase reaches no other file and the handover checks all 27.
    let network = fetch_network(ScriptedResolver::failing(), &site, &[seeder.addr], LONG);
    let gate = Gate::default();
    let mut options = options(Fallback::On(gate.answering(NoticeDecision::Proceed)));
    options.download.max_concurrency = 1;
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options,
        &DownloadCancellation::new(),
    )
    .await;
    let summary = run.summary();
    assert_eq!(summary.http.cached_files, 0);
    assert_eq!(summary.verified_on_disk, 27);
    let swarm = summary.swarm.expect("swarm phase");
    assert_eq!(swarm.published_files, 1);
    assert_eq!(swarm.transferred_bytes, MIB as u64);
    assert_eq!(gate.calls()[0].files, 1);
    assert_eq!(
        run.notices()[1],
        FetchNotice::Found {
            files: 1,
            verified: summary.verified_on_disk,
            repositories: vec!["other/shards".into()],
            listed_seeders: 0,
        }
    );
    // Only the missing shard's hash was sent.
    assert_eq!(site.index_requests(), [vec![missing]]);
    assert_eq!(
        fs::read(destination.path().join("shard-00.bin")).unwrap(),
        files[0].1
    );
    assert_eq!(run.last_progress().verified_files, 28);
    seeder.stop().await;
}

// --- Rejected torrents ----------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejected_torrent_is_replaced_in_the_same_run_with_one_gate_call() {
    let _serial = SERIAL.lock().await;
    let a = content(20, 100 * KIB as usize);
    let b = content(21, MIB);
    let bad = content(22, MIB);
    let ta = TorrentBuilder::new(PIECE).file("a.bin", &a);
    // Its pieces match its own bytes, but not b.bin's pin.
    let t1 = TorrentBuilder::new(PIECE).file("b.bin", &bad);
    let t2 = TorrentBuilder::new(PIECE).file("weights/b.bin", &b);
    let mut site = Site::default();
    let (ha, h1, h2) = (site.serve(&ta), site.serve(&t1), site.serve(&t2));
    site.listing(
        REPOSITORY,
        None,
        vec![ListingJson::new(REPOSITORY, vec![("a.bin", sha256_hex(&a))], Some(&ha)).answer()],
    );
    site.indexed(&sha256_hex(&b), "x/claims", "b.bin");
    site.indexed(&sha256_hex(&b), "y/good", "weights/b.bin");
    // More listed seeders rank the bad torrent first.
    let mut claims = ListingJson::new("x/claims", vec![("b.bin", sha256_hex(&b))], Some(&h1));
    claims.seeders = 5;
    site.listing("x/claims", None, vec![claims.answer()]);
    let mut good = ListingJson::new("y/good", vec![("weights/b.bin", sha256_hex(&b))], Some(&h2));
    good.seeders = 1;
    site.listing("y/good", None, vec![good.answer()]);
    let site = SiteFixture::start(site).await;
    let seeder = Arc::new(Seeder::serving(&[&ta, &t1, &t2], Seeding::Complete).await);

    // The gate waits a little and records what the seeder saw meanwhile; the
    // session hook records when the session started.
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let gate = {
        let (events, seeder) = (Arc::clone(&events), Arc::clone(&seeder));
        async move |notice: &SwarmNotice| {
            tokio::time::sleep(Duration::from_millis(300)).await;
            events.lock().unwrap().push(format!(
                "gate {} files, {} torrents, {} peers",
                notice.files,
                notice.torrents.len(),
                seeder.live_peers()
            ));
            NoticeDecision::Proceed
        }
    };
    let session_events = Arc::clone(&events);
    let hook: SessionHook = Arc::new(move |_: &Arc<Session>| {
        session_events.lock().unwrap().push("session".into());
    });
    let mut network = fetch_network(ScriptedResolver::failing(), &site, &[seeder.addr], LONG);
    network.swarm.network = SwarmNetwork::Loopback(LoopbackNetwork {
        peers: vec![seeder.addr],
        on_session: Some(hook),
        ..LoopbackNetwork::default()
    });
    let destination = private_directory();
    let manifest = manifest(vec![
        artifact("a.bin", &hf_url(9, "a.bin"), &a),
        artifact("b.bin", &hf_url(9, "b.bin"), &b),
    ]);
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options(Fallback::On(gate)),
        &DownloadCancellation::new(),
    )
    .await;
    let summary = run.summary();
    assert_eq!(summary.replacements, 1);
    assert_eq!(summary.swarm.expect("swarm").published_files, 2);
    assert_eq!(fs::read(destination.path().join("a.bin")).unwrap(), a);
    assert_eq!(fs::read(destination.path().join("b.bin")).unwrap(), b);
    assert_eq!(
        *events.lock().unwrap(),
        ["gate 2 files, 2 torrents, 0 peers", "session"]
    );
    let rejection = FetchNotice::TorrentRejected {
        path: "b.bin".into(),
        repository: "x/claims".into(),
        infohash: h1.clone(),
        cause: IntegrityCause::DigestMismatch,
        unlisted: None,
        replaced_by: vec!["y/good".into()],
    };
    assert_eq!(run.notices().last(), Some(&rejection));
    assert_eq!(
        rejection.to_string(),
        format!(
            "b.bin from Pirate Face (x/claims, torrent {h1}) does not match the pinned SHA-256 and was discarded; Quip will not use that torrent again. Continuing with y/good."
        )
    );
    // The replacement came from the run's lookups: no listing, index query or
    // torrent was requested twice.
    let listings = site.listing_requests();
    for repository in [REPOSITORY, "x/claims", "y/good"] {
        assert_eq!(
            listings
                .iter()
                .filter(|(listed, _)| listed == repository)
                .count(),
            1,
            "{repository}: {listings:?}"
        );
    }
    assert_eq!(site.index_requests().len(), 1);
    assert_eq!(site.torrent_requests(), 3);
    assert_eq!(rejected(destination.path()), [h1]);
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_another_torrent_the_rejection_ends_the_run() {
    let _serial = SERIAL.lock().await;
    let b = content(30, MIB);
    let bad = content(31, MIB);
    let t1 = TorrentBuilder::new(PIECE).file("b.bin", &bad);
    let mut site = Site::default();
    let h1 = site.serve(&t1);
    site.listing(
        REPOSITORY,
        None,
        vec![ListingJson::new(REPOSITORY, vec![("b.bin", sha256_hex(&b))], Some(&h1)).answer()],
    );
    let site = SiteFixture::start(site).await;
    let seeder = Seeder::start(&t1, Seeding::Complete).await;
    let network = fetch_network(ScriptedResolver::failing(), &site, &[seeder.addr], LONG);
    let destination = private_directory();
    let manifest = manifest(vec![artifact("b.bin", &hf_url(9, "b.bin"), &b)]);
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options(Fallback::On(
            Gate::default().answering(NoticeDecision::Proceed),
        )),
        &DownloadCancellation::new(),
    )
    .await;
    match run.error() {
        FetchError::MirrorIntegrity {
            path,
            repository,
            infohash,
            cause,
            kept,
            unlisted,
        } => {
            assert_eq!(
                (
                    path.as_str(),
                    repository.as_str(),
                    infohash,
                    *cause,
                    *kept,
                    unlisted
                ),
                (
                    "b.bin",
                    REPOSITORY,
                    &h1,
                    IntegrityCause::DigestMismatch,
                    0,
                    &None
                )
            );
        }
        other => panic!("expected MirrorIntegrity, got {other}"),
    }
    assert_eq!(
        run.error().to_string(),
        format!(
            "b.bin from Pirate Face ({REPOSITORY}, torrent {h1}) does not match the pinned SHA-256; the file was discarded and the torrent will not be used again"
        )
    );
    // The replacement asked the index, which had nothing.
    assert_eq!(site.index_requests(), [vec![sha256_hex(&b)]]);
    assert!(!destination.path().join("b.bin").exists());
    assert_eq!(rejected(destination.path()), [h1]);
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_replaces_at_most_two_torrents() {
    let _serial = SERIAL.lock().await;
    let b = content(40, MIB);
    let torrents: Vec<TorrentBuilder> = (0..4)
        .map(|index| TorrentBuilder::new(PIECE).file("b.bin", &content(50 + index, MIB)))
        .collect();
    let mut site = Site::default();
    let mut infohashes = Vec::new();
    for (index, torrent) in torrents.iter().enumerate() {
        let infohash = site.serve(torrent);
        let repository = format!("claims/number-{index}");
        site.indexed(&sha256_hex(&b), &repository, "b.bin");
        let mut listing = ListingJson::new(
            &repository,
            vec![("b.bin", sha256_hex(&b))],
            Some(&infohash),
        );
        // Ranked in order.
        listing.seeders = 10 - index as u64;
        let answer = listing.answer();
        site.listing(&repository, None, vec![answer]);
        infohashes.push(infohash);
    }
    let site = SiteFixture::start(site).await;
    let built: Vec<&TorrentBuilder> = torrents.iter().collect();
    let seeder = Seeder::serving(&built, Seeding::Complete).await;
    let network = fetch_network(ScriptedResolver::failing(), &site, &[seeder.addr], LONG);
    let destination = private_directory();
    let manifest = manifest(vec![artifact("b.bin", &hf_url(9, "b.bin"), &b)]);
    let gate = Gate::default();
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options(Fallback::On(gate.answering(NoticeDecision::Proceed))),
        &DownloadCancellation::new(),
    )
    .await;
    match run.error() {
        FetchError::MirrorIntegrity { infohash, .. } => assert_eq!(infohash, &infohashes[2]),
        other => panic!("expected MirrorIntegrity, got {other}"),
    }
    let rejections: Vec<String> = run
        .notices()
        .into_iter()
        .filter_map(|notice| match notice {
            FetchNotice::TorrentRejected { infohash, .. } => Some(infohash),
            _ => None,
        })
        .collect();
    assert_eq!(rejections, infohashes[..MAX_REPLACEMENTS]);
    assert_eq!(gate.calls().len(), 1);
    // The fourth torrent was never fetched.
    assert_eq!(site.torrent_requests(), 3);
    let mut listed = rejected(destination.path());
    listed.sort();
    let mut expected = infohashes[..3].to_vec();
    expected.sort();
    assert_eq!(listed, expected);
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gate_left_as_the_only_route_after_a_rejection_ends_the_run_with_the_licence() {
    let _serial = SERIAL.lock().await;
    let b = content(80, MIB);
    let bad = content(81, MIB);
    // Its pieces match its own bytes, but not b.bin's pin.
    let t1 = TorrentBuilder::new(PIECE).file("b.bin", &bad);
    let mut site = Site::default();
    let h1 = site.serve(&t1);
    // The catalog repository is not listed. The index names an open listing
    // and a gated one for the pin. The open one ranks first by name, so the
    // gate is skipped while that listing's torrent holds the pin.
    site.indexed(&sha256_hex(&b), "a/claims", "b.bin");
    site.indexed(&sha256_hex(&b), "z/gated", "b.bin");
    site.listing(
        "a/claims",
        None,
        vec![ListingJson::new("a/claims", vec![("b.bin", sha256_hex(&b))], Some(&h1)).answer()],
    );
    site.listing(
        "z/gated",
        None,
        vec![Answer::Json(403, r#"{"error":"licence"}"#.into())],
    );
    let site = SiteFixture::start(site).await;
    let seeder = Seeder::start(&t1, Seeding::Complete).await;
    let network = fetch_network(ScriptedResolver::failing(), &site, &[seeder.addr], LONG);
    let destination = private_directory();
    let manifest = manifest(vec![artifact("b.bin", &hf_url(9, "b.bin"), &b)]);
    let gate = Gate::default();
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options(Fallback::On(gate.answering(NoticeDecision::Proceed))),
        &DownloadCancellation::new(),
    )
    .await;
    assert!(
        matches!(
            run.error(),
            FetchError::LicenceRequired { repository, gate: LicenceGate::Status(403) }
                if repository == "z/gated"
        ),
        "{}",
        run.error()
    );
    assert_eq!(
        run.error().to_string(),
        "Pirate Face lists z/gated only for signed-in users who accepted its licence (HTTP 403).\nSign in at https://pirateface.co, accept the terms on https://pirateface.co/z/gated, then run the download again."
    );
    // The rejection comes first, with nothing to continue with.
    let rejection = FetchNotice::TorrentRejected {
        path: "b.bin".into(),
        repository: "a/claims".into(),
        infohash: h1.clone(),
        cause: IntegrityCause::DigestMismatch,
        unlisted: None,
        replaced_by: Vec::new(),
    };
    assert_eq!(run.notices().last(), Some(&rejection));
    assert_eq!(
        rejection.to_string(),
        format!(
            "b.bin from Pirate Face (a/claims, torrent {h1}) does not match the pinned SHA-256 and was discarded; Quip will not use that torrent again."
        )
    );
    assert_eq!(gate.calls().len(), 1);
    assert_eq!(rejected(destination.path()), [h1]);
    assert!(!destination.path().join("b.bin").exists());
    // The replacement plan met the gate in the run's lookups: no listing,
    // index query or torrent was requested twice.
    let listings = site.listing_requests();
    for repository in [REPOSITORY, "a/claims", "z/gated"] {
        assert_eq!(
            listings
                .iter()
                .filter(|(listed, _)| listed == repository)
                .count(),
            1,
            "{repository}: {listings:?}"
        );
    }
    assert_eq!(site.index_requests(), [vec![sha256_hex(&b)]]);
    assert_eq!(site.torrent_requests(), 1);
    assert_anonymous(&site);
    seeder.stop().await;
}

/// Bytes in the partial files of a destination's staging directory.
fn part_bytes(destination: &Path) -> u64 {
    staging_names(destination)
        .iter()
        .filter(|name| name.ends_with(".part"))
        .map(|name| {
            fs::metadata(destination.join(".quip-download").join(name))
                .map_or(0, |metadata| metadata.len())
        })
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_whose_storage_aborts_is_replaced_over_the_bytes_it_wrote() {
    let _serial = SERIAL.lock().await;
    let first = content(90, 32 * KIB as usize);
    let second = content(91, MIB);
    let garbage = content(92, MIB);
    // The catalog torrent holds both pins, but other bytes for the second
    // one, whose pieces match only themselves. It writes some of them into
    // the second pin's part before the test seals that file.
    let t1 = TorrentBuilder::new(PIECE)
        .file("first.bin", &first)
        .file("second.bin", &garbage);
    let t2 = TorrentBuilder::new(PIECE).file("weights/second.bin", &second);
    let mut site = Site::default();
    let (h1, h2) = (site.serve(&t1), site.serve(&t2));
    site.listing(
        REPOSITORY,
        None,
        vec![
            ListingJson::new(
                REPOSITORY,
                vec![
                    ("first.bin", sha256_hex(&first)),
                    ("second.bin", sha256_hex(&second)),
                ],
                Some(&h1),
            )
            .answer(),
        ],
    );
    site.indexed(&sha256_hex(&second), "y/good", "weights/second.bin");
    site.listing(
        "y/good",
        None,
        vec![
            ListingJson::new(
                "y/good",
                vec![("weights/second.bin", sha256_hex(&second))],
                Some(&h2),
            )
            .answer(),
        ],
    );
    let site = SiteFixture::start(site).await;
    let slow = Seeder::start(&t1, Seeding::RateLimited(64 * 1024)).await;
    let quick = Seeder::start(&t2, Seeding::Complete).await;
    let storage: Arc<Mutex<Option<Arc<PinnedShared>>>> = Arc::default();
    let on_torrent: TorrentHook = {
        let (storage, h1) = (Arc::clone(&storage), h1.clone());
        Arc::new(move |infohash: &str, shared: &Arc<PinnedShared>| {
            if infohash == h1 {
                *storage.lock().unwrap() = Some(Arc::clone(shared));
            }
        })
    };
    let mut network = fetch_network(ScriptedResolver::failing(), &site, &[], LONG);
    network.swarm.network = SwarmNetwork::Loopback(LoopbackNetwork {
        peers_for: [
            (h1.clone(), vec![slow.addr]),
            (h2.clone(), vec![quick.addr]),
        ]
        .into(),
        on_torrent: Some(on_torrent),
        ..LoopbackNetwork::default()
    });
    let destination = private_directory();
    let manifest = manifest(vec![
        artifact("first.bin", &hf_url(9, "first.bin"), &first),
        artifact("second.bin", &hf_url(9, "second.bin"), &second),
    ]);
    let published = destination.path().join("first.bin");
    let cancellation = DownloadCancellation::new();
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options(Fallback::On(
            Gate::default().answering(NoticeDecision::Proceed),
        )),
        &cancellation,
    );
    let seal = async {
        assert!(eventually(LONG, || published.exists()).await);
        let before = fs::metadata(&published).unwrap();
        // The only part left is the second pin's.
        assert!(eventually(LONG, || part_bytes(destination.path()) >= PIECE).await);
        let shared = storage.lock().unwrap().clone().expect("storage");
        let file = (0..t1.entries().len())
            .find(|&file| shared.mapped(file).is_some_and(|mapped| mapped.pin == 1))
            .expect("the second pin's file");
        // As if the second file were verified: the torrent's next write to it
        // is refused and gives up on the torrent.
        shared.seal(file);
        before
    };
    let (run, before) = tokio::join!(run, seal);
    let summary = run.summary();
    assert_eq!(summary.replacements, 1);
    assert_eq!(summary.swarm.expect("swarm").published_files, 2);
    assert_eq!(
        fs::read(destination.path().join("second.bin")).unwrap(),
        second
    );
    let after = fs::metadata(&published).unwrap();
    assert_eq!(
        (after.ino(), after.mtime(), after.mtime_nsec()),
        (before.ino(), before.mtime(), before.mtime_nsec())
    );
    assert_eq!(fs::read(&published).unwrap(), first);
    assert_eq!(
        run.notices().last(),
        Some(&FetchNotice::TorrentRejected {
            path: "second.bin".into(),
            repository: REPOSITORY.into(),
            infohash: h1.clone(),
            cause: IntegrityCause::Storage(StorageAbort::WroteVerifiedFile),
            unlisted: None,
            replaced_by: vec!["y/good".into()],
        })
    );
    // The storage kept here holds the destination's lock through its slots.
    storage.lock().unwrap().take();
    assert_eq!(rejected(destination.path()), [h1]);
    assert_eq!(part_bytes(destination.path()), 0);
    slow.stop().await;
    quick.stop().await;
}

// --- The notice gate -------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gate_that_cancels_ends_the_run_before_any_swarm_contact() {
    let _serial = SERIAL.lock().await;
    let b = content(60, 256 * KIB as usize);
    let torrent = TorrentBuilder::new(PIECE).file("b.bin", &b);
    let mut site = Site::default();
    let infohash = site.serve(&torrent);
    site.listing(
        REPOSITORY,
        None,
        vec![
            ListingJson::new(REPOSITORY, vec![("b.bin", sha256_hex(&b))], Some(&infohash)).answer(),
        ],
    );
    let site = SiteFixture::start(site).await;
    let seeder = Seeder::start(&torrent, Seeding::Complete).await;
    let sessions = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&sessions);
    let mut network = fetch_network(ScriptedResolver::failing(), &site, &[seeder.addr], LONG);
    network.swarm.network = SwarmNetwork::Loopback(LoopbackNetwork {
        peers: vec![seeder.addr],
        on_session: Some(Arc::new(move |_: &Arc<Session>| {
            counted.fetch_add(1, Ordering::SeqCst);
        })),
        ..LoopbackNetwork::default()
    });
    let manifest = manifest(vec![artifact("b.bin", &hf_url(9, "b.bin"), &b)]);

    let destination = private_directory();
    let gate = Gate::default();
    let run = fetch(
        &network,
        &manifest,
        destination.path(),
        options(Fallback::On(gate.answering(NoticeDecision::Cancel))),
        &DownloadCancellation::new(),
    )
    .await;
    assert!(matches!(run.error(), FetchError::Cancelled));
    assert_eq!(gate.calls().len(), 1);

    // Cancelled while the gate is still counting down.
    let cancellation = DownloadCancellation::new();
    let later = cancellation.clone();
    let waiting = Arc::new(AtomicUsize::new(0));
    let entered = Arc::clone(&waiting);
    let pending = async move |_: &SwarmNotice| {
        entered.fetch_add(1, Ordering::SeqCst);
        later.cancel();
        std::future::pending::<NoticeDecision>().await
    };
    let second = private_directory();
    let run = fetch(
        &network,
        &manifest,
        second.path(),
        options(Fallback::On(pending)),
        &cancellation,
    )
    .await;
    assert!(matches!(run.error(), FetchError::Cancelled));
    assert_eq!(waiting.load(Ordering::SeqCst), 1);

    // No session started, no partial slot was opened and the seeder never
    // saw a peer.
    assert_eq!(sessions.load(Ordering::SeqCst), 0);
    for directory in [&destination, &second] {
        assert!(
            staging_names(directory.path())
                .iter()
                .all(|name| !name.ends_with(".part")),
            "{:?}",
            staging_names(directory.path())
        );
    }
    let stats = seeder.handles[0].stats();
    assert_eq!(
        stats.live.map_or(0, |live| live.snapshot.peer_stats.seen),
        0
    );
    seeder.stop().await;
}

// --- Pirate Face answers -----------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn licence_gates_outages_and_empty_swarms_end_with_their_messages() {
    let _serial = SERIAL.lock().await;
    let b = content(70, 64 * KIB as usize);
    let manifest = manifest(vec![artifact("b.bin", &hf_url(9, "b.bin"), &b)]);
    let attempt = async |site: Site| {
        let site = SiteFixture::start(site).await;
        let network = fetch_network(ScriptedResolver::failing(), &site, &[], SHORT);
        let destination = private_directory();
        let gate = Gate::default();
        let run = fetch(
            &network,
            &manifest,
            destination.path(),
            options(Fallback::On(gate.answering(NoticeDecision::Proceed))),
            &DownloadCancellation::new(),
        )
        .await;
        (run, gate.calls().len())
    };

    let mut gated = Site::default();
    gated.listing(
        REPOSITORY,
        None,
        vec![Answer::Json(403, r#"{"error":"licence"}"#.into())],
    );
    let (run, gates) = attempt(gated).await;
    assert!(matches!(
        run.error(),
        FetchError::LicenceRequired { repository, gate: LicenceGate::Status(403) } if repository == REPOSITORY
    ));
    assert_eq!(
        run.error().to_string(),
        format!(
            "Pirate Face lists {REPOSITORY} only for signed-in users who accepted its licence (HTTP 403).\nSign in at https://pirateface.co, accept the terms on https://pirateface.co/{REPOSITORY}, then run the download again."
        )
    );
    assert_eq!(gates, 0);

    let mut outage = Site::default();
    outage.listing(REPOSITORY, None, vec![Answer::Html(200)]);
    let (run, gates) = attempt(outage).await;
    assert!(matches!(
        run.error(),
        FetchError::MirrorUnavailable {
            outage: Outage::WebPage,
            ..
        }
    ));
    assert_eq!(
        run.error().to_string(),
        "Hugging Face could not be reached (DNS lookup for localhost failed twice), and Pirate Face is unavailable too (returned a web page instead of its API). Try again later."
    );
    assert_eq!(gates, 0);

    // Listed, but nobody seeds it.
    let torrent = TorrentBuilder::new(PIECE).file("b.bin", &b);
    let mut empty = Site::default();
    let infohash = empty.serve(&torrent);
    let mut listing =
        ListingJson::new(REPOSITORY, vec![("b.bin", sha256_hex(&b))], Some(&infohash));
    listing.seeders = 3;
    empty.listing(REPOSITORY, None, vec![listing.answer()]);
    let (run, gates) = attempt(empty).await;
    assert!(matches!(
        run.error(),
        FetchError::NoPeers {
            detail: NoPeersDetail::NoneFound,
            listed_seeders: 3,
            ..
        }
    ));
    assert_eq!(
        run.error().to_string(),
        format!(
            "No data from Pirate Face peers for {MODEL} after 3 seconds (no peers found; listed seeders: 3). Partial files were kept."
        )
    );
    assert_eq!(gates, 1);
}

// --- Messages ----------------------------------------------------------------------

#[test]
fn notices_and_errors_read_as_the_design_says() {
    let dns = FallbackReason::Unreachable {
        host: "huggingface.co".into(),
        failure: TransportFailure::Dns,
        failures: 2,
    };
    let notice = SwarmNotice {
        model: "Qwen4 35B A3B".into(),
        reason: dns.clone(),
        files: 28,
        bytes: 62_060_000_000,
        torrents: Vec::new(),
    };
    assert_eq!(
        notice.to_string(),
        "Hugging Face could not be reached (DNS lookup for huggingface.co failed twice), so Quip is downloading Qwen4 35B A3B (62.1 GB) from the Pirate Face BitTorrent swarm.\n\
         Trackers, DHT nodes and peers in the swarm can see your IP address and which model you are downloading.\n\
         Quip checks every file against its own pinned SHA-256 before installing it, and stops sharing each torrent as soon as all of its files are verified.\n\
         To turn this fallback off: quip settings set pirate_face_fallback false"
    );
    assert_eq!(
        FetchNotice::LookingOnPirateFace {
            model: "Qwen4 35B A3B".into(),
            reason: dns.clone(),
        }
        .to_string(),
        "Hugging Face could not be reached (DNS lookup for huggingface.co failed twice). Looking for Qwen4 35B A3B on Pirate Face…"
    );
    let found = |files, verified| FetchNotice::Found {
        files,
        verified,
        repositories: vec!["mlx-community/Qwen4-35B-A3B-oQ8e-mtp".into()],
        listed_seeders: 0,
    };
    assert_eq!(
        found(28, 0).to_string(),
        "Found 28 of 28 files on Pirate Face in mlx-community/Qwen4-35B-A3B-oQ8e-mtp (listed seeders: 0)."
    );
    assert_eq!(
        found(1, 27).to_string(),
        "Found the 1 file still needed on Pirate Face in mlx-community/Qwen4-35B-A3B-oQ8e-mtp (listed seeders: 0). 27 files were already verified."
    );
    // Hugging Face verified 20 files before it failed.
    assert_eq!(
        found(8, 20).to_string(),
        "Found the 8 files still needed on Pirate Face in mlx-community/Qwen4-35B-A3B-oQ8e-mtp (listed seeders: 0). 20 files were already verified."
    );
    let rejected = |replaced_by: Vec<String>| FetchNotice::TorrentRejected {
        path: "b.bin".into(),
        repository: "x/claims".into(),
        infohash: "ab".repeat(20),
        cause: IntegrityCause::Storage(StorageAbort::WroteOutsidePins),
        unlisted: Some("disk full".into()),
        replaced_by,
    };
    assert_eq!(
        rejected(vec!["y/good".into(), "z/other".into()]).to_string(),
        format!(
            "Pirate Face torrent {} (x/claims) was dropped: torrent wrote outside its pinned files; it could not be added to the reject list (disk full). Continuing with y/good, z/other.",
            "ab".repeat(20)
        )
    );
    // Nothing replaced it; the error that ended the run follows.
    assert_eq!(
        rejected(Vec::new()).to_string(),
        format!(
            "Pirate Face torrent {} (x/claims) was dropped: torrent wrote outside its pinned files; it could not be added to the reject list (disk full).",
            "ab".repeat(20)
        )
    );

    let missing: Vec<MissingFile> = (0..7)
        .map(|index| MissingFile {
            path: format!("model-{index}.safetensors"),
            size: 4_000_000_000,
            reason: if index == 2 {
                MissingReason::Unusable("torrent layout unsupported: unaligned".into())
            } else {
                MissingReason::NotListed
            },
        })
        .collect();
    assert_eq!(
        FetchError::NotMirrored {
            model: "Qwen4 35B A3B".into(),
            reason: dns.clone(),
            missing,
            found_in: Vec::new(),
        }
        .to_string(),
        "Hugging Face could not be reached (DNS lookup for huggingface.co failed twice), and Pirate Face does not have every file of Qwen4 35B A3B. Missing: model-0.safetensors, model-1.safetensors, model-2.safetensors, model-3.safetensors, model-4.safetensors (+2 more, 28.0 GB). Pirate Face lists model-2.safetensors, but torrent layout unsupported: unaligned. Nothing was downloaded from the swarm."
    );
    assert_eq!(
        FetchError::LicenceRequired {
            repository: "org/gated".into(),
            gate: LicenceGate::NoTorrent,
        }
        .to_string(),
        "Pirate Face lists org/gated but publishes no torrent for it to anonymous clients.\nSign in at https://pirateface.co, accept the terms on https://pirateface.co/org/gated, then run the download again."
    );
    assert_eq!(
        FetchError::MirrorUnavailable {
            reason: FallbackReason::LegalReasons {
                host: "huggingface.co".into()
            },
            outage: Outage::Status(503),
        }
        .to_string(),
        "Hugging Face blocks this model for legal reasons (HTTP 451), and Pirate Face is unavailable too (HTTP 503). Try again later."
    );
    assert_eq!(
        FetchError::NoPeers {
            model: "Qwen4 35B A3B".into(),
            detail: NoPeersDetail::NoneSentData { connected: 2 },
            listed_seeders: 0,
            waited: Duration::from_secs(120),
        }
        .to_string(),
        "No data from Pirate Face peers for Qwen4 35B A3B after 2 minutes (connected to 2 peers, none sent data; listed seeders: 0). Partial files were kept."
    );
    assert_eq!(
        FetchError::Stalled {
            model: "Qwen4 35B A3B".into(),
            live: 1,
            seeders: 0,
            available: 41_200_000_000,
            total: 62_100_000_000,
            waited: Duration::from_secs(600),
        }
        .to_string(),
        "The Pirate Face swarm sent no verified data for Qwen4 35B A3B in 10 minutes (1 peer, 0 seeders). 41.2 GB of 62.1 GB are kept for the next download from Pirate Face."
    );
    assert_eq!(
        FetchError::DuplicateContent {
            model: "Qwen4 35B A3B".into(),
            first: "a.json".into(),
            second: "b.json".into(),
        }
        .to_string(),
        "Qwen4 35B A3B pins the same content at a.json and b.json; the Pirate Face fallback does not support that."
    );
    assert_eq!(
        FetchError::Swarm(SwarmError::Session("no IPv6".into())).to_string(),
        "Pirate Face download failed: the BitTorrent session could not start: no IPv6"
    );
    assert_eq!(
        [
            0,
            999,
            1000,
            999_949,
            999_950,
            62_060_000_000,
            4_398_046_511_104
        ]
        .map(human_bytes),
        [
            "0 B", "999 B", "1.0 kB", "999.9 kB", "1.0 MB", "62.1 GB", "4.4 TB"
        ]
    );
}

#[test]
fn fetch_futures_can_move_to_another_thread() {
    fn sendable<T: Send>(_: T) {}
    let manifest = manifest(vec![artifact("b.bin", &hf_url(9, "b.bin"), b"bytes")]);
    let token = DownloadCancellation::new();
    let destination = Path::new("/nonexistent");
    sendable(fetch_model(
        &manifest,
        &SOURCE,
        destination,
        FetchOptions::<NoGate>::new(MODEL, Fallback::off()),
        &token,
        |_| {},
    ));
    sendable(fetch_model(
        &manifest,
        &SOURCE,
        destination,
        FetchOptions::new(
            MODEL,
            Fallback::On(async |_: &SwarmNotice| NoticeDecision::Proceed),
        ),
        &token,
        |_| {},
    ));
}
