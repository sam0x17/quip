//! The progress display, and model downloads end to end through the CLI's
//! fetch with its notice gate, messages and exit codes. Hugging Face is a
//! scripted loopback server, Pirate Face a scripted loopback site and the
//! swarm in-process seeders on 127.0.0.1, so nothing leaves the machine.

use super::*;
use crate::exit::{ExitCode, code_for};
use quip_models::{
    download::{Artifact, SwarmProgress},
    mirror::{
        fetch::human_bytes,
        testing::{
            Answer, KIB, ListingJson, LoopbackMirror, Seeder, Seeding, Site, SiteFixture,
            TorrentBuilder, content, sha256_hex,
        },
    },
    test_http::{Action, Server},
};
use std::{error::Error, fs, os::unix::fs::PermissionsExt};

fn progress() -> DownloadProgress {
    DownloadProgress {
        total_bytes: u64::MAX,
        available_bytes: u64::MAX,
        verified_bytes: 0,
        transferred_bytes: 0,
        total_files: 1,
        verified_files: 0,
        bytes_per_second: f64::INFINITY,
        eta: None,
        swarm: None,
    }
}

#[test]
fn progress_formats_large_byte_totals_and_unavailable_rate() {
    assert!(progress_line("Download", progress()).starts_with("Download 100%"));
    assert!(progress_line("Download", progress()).ends_with("--/s  ETA --:--  files 0/1"));
    assert_eq!(format_eta(Duration::from_secs(3661)), "1:01:01");
}

#[test]
fn non_terminal_updates_keep_the_latest_sample_between_log_lines() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let mut display = ProgressDisplay::captured("Download", Arc::clone(&lines));
    display.update(progress());
    let last_line = display.last_line.unwrap();
    display.update(DownloadProgress {
        verified_files: 1,
        ..progress()
    });
    assert_eq!(display.last_line, Some(last_line));
    assert_eq!(display.latest.unwrap().verified_files, 1);
    // A message logs the next sample at once, so the log shows what followed.
    display.println("Hugging Face refused access.\nLooking on Pirate Face.");
    display.update(DownloadProgress {
        verified_files: 1,
        ..progress()
    });
    assert_eq!(
        lines.lock().unwrap().len(),
        4,
        "{:?}",
        lines.lock().unwrap()
    );
    display.finish(true);
    assert_eq!(lines.lock().unwrap().len(), 4);
}

#[test]
fn swarm_progress_names_the_phase_peers_and_seeders() {
    const GB: u64 = 1_000_000_000;
    let swarm = |phase, peers_live, seeders_live| SwarmProgress {
        phase,
        peers_live,
        seeders_live,
        peers_seen_max: 9,
        peers_connected_max: 5,
        listed_seeders: 3,
        fetched_bytes: 0,
    };
    let sample = |phase, peers, seeders| DownloadProgress {
        total_bytes: 62 * GB,
        available_bytes: 41 * GB,
        verified_bytes: 30 * GB,
        transferred_bytes: 11 * GB,
        total_files: 28,
        verified_files: 20,
        bytes_per_second: 12_300_000.0,
        eta: Some(Duration::from_secs(1707)),
        swarm: Some(swarm(phase, peers, seeders)),
    };
    assert_eq!(
        progress_line("Download", sample(SwarmPhase::Downloading, 5, 2)),
        "Download  66% Pirate Face: 5 peers, 2 seeders · 41.00 GB/62.00 GB  12.30 MB/s  ETA 28:27  files 20/28"
    );
    assert_eq!(
        progress_line(
            "Download",
            sample(
                SwarmPhase::LookingForPeers {
                    remaining: Duration::from_secs(105)
                },
                1,
                0
            )
        ),
        "Download  66% Pirate Face: looking for peers (01:45 left) · 1 peer, 0 seeders · listed seeders 3  files 20/28"
    );
    assert_eq!(
        progress_summary(sample(SwarmPhase::Checking, 0, 0)).1,
        "Pirate Face: checking existing data  files 20/28"
    );
    // A Hugging Face sample keeps its form.
    let http = DownloadProgress {
        swarm: None,
        ..sample(SwarmPhase::Downloading, 0, 0)
    };
    assert_eq!(
        progress_summary(http).1,
        "41.00 GB/62.00 GB  12.30 MB/s  ETA 28:27  files 20/28"
    );
}

#[test]
fn opens_the_same_private_destination_without_discarding_existing_files() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("model");
    prepare_destination(&destination).unwrap();
    assert_eq!(
        destination.metadata().unwrap().permissions().mode() & 0o077,
        0
    );
    let existing = destination.join("existing-artifact");
    std::fs::write(&existing, b"cached data").unwrap();
    prepare_destination(&destination).unwrap();
    assert_eq!(std::fs::read(&existing).unwrap(), b"cached data");
}

/// Every model download builds its fetch with `for_settings`, so the stored
/// `pirate_face_fallback` decides whether it may reach the swarm.
#[test]
fn a_model_fetch_falls_back_only_when_the_settings_allow_it() {
    let model = quip_models::catalog::catalog_entry("qwen4-standard").unwrap();
    let manifest = crate::model_cli::platform_manifest(model).unwrap();
    let destination = Path::new("/nonexistent/quip-model");
    for fallback in [true, false] {
        let settings = Settings {
            pirate_face_fallback: fallback,
            ..Settings::default()
        };
        let fetch = ModelFetch::for_settings(&settings, model, &manifest, destination);
        assert_eq!(fetch.fallback, fallback);
        assert_eq!(*fetch.source, *platform_source(model));
        assert_eq!(fetch.label, model_name(model));
        assert_eq!(fetch.destination, destination);
        assert!(std::ptr::eq(fetch.manifest, &manifest));
    }
    let default = ModelFetch::for_settings(&Settings::default(), model, &manifest, destination);
    assert!(default.fallback);
}

/// A terminal gets the five-second countdown, one second at a time; a run
/// without one goes on at once.
#[test]
fn only_a_terminal_counts_down_before_the_swarm() {
    assert_eq!(
        countdown_for(true),
        Some(Countdown {
            seconds: 5,
            tick: Duration::from_secs(1),
        })
    );
    assert_eq!(countdown_for(false), None);
}

// --- Model downloads through the fallback ------------------------------------

pub(crate) const REPOSITORY: &str = "org/model";
pub(crate) const REVISION: &str = "pinned-revision";
pub(crate) const SOURCE: PinnedArtifact = PinnedArtifact {
    repository: REPOSITORY,
    revision: REVISION,
    directory: None,
};
pub(crate) const LABEL: &str = "Fixture Model";
const PIECE: u64 = 16 * KIB;
/// The first-data timer of runs expected to find no data.
const SHORT: Duration = Duration::from_secs(3);
/// The first-data timer of runs expected to finish.
pub(crate) const LONG: Duration = Duration::from_secs(30);
const DEADLINE: Duration = Duration::from_secs(120);
/// A countdown fast enough for tests.
pub(crate) const QUICK: Countdown = Countdown {
    seconds: 5,
    tick: Duration::from_millis(10),
};
/// The swarm tests run one at a time, as the mirror's own do.
pub(crate) static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A two-file model, its torrent and a Hugging Face server that answers every
/// request with the files or with one status.
pub(crate) struct Model {
    pub files: Vec<(&'static str, Vec<u8>)>,
    pub hf: Server,
    pub manifest: ArtifactManifest,
    pub torrent: TorrentBuilder,
}

impl Model {
    pub(crate) async fn served_with(status: u16) -> Self {
        let files = vec![
            ("config.json", content(11, 2048)),
            ("weights/model.safetensors", content(12, 96 * KIB as usize)),
        ];
        let served = files.clone();
        let hf = Server::start(move |request| {
            if status != 200 {
                return Action::json(status, r#"{"error":"Access to this model is restricted"}"#);
            }
            match served
                .iter()
                .find(|(path, _)| request.path().ends_with(&format!("/{path}")))
            {
                Some((_, bytes)) => Action::bytes(200, "application/octet-stream", bytes.clone()),
                None => Action::status(404),
            }
        })
        .await;
        let artifacts = files
            .iter()
            .map(|(path, bytes)| {
                let url = hf.url(&format!("/{REPOSITORY}/resolve/{REVISION}/{path}"));
                Artifact::new(*path, &url, bytes.len() as u64, &sha256_hex(bytes)).unwrap()
            })
            .collect();
        let manifest = ArtifactManifest::new(REVISION, artifacts).unwrap();
        // The torrent names the files differently; only their content matches.
        let torrent = TorrentBuilder::new(PIECE)
            .file("model-00001-of-00001.safetensors", &files[1].1)
            .file("config.json", &files[0].1);
        Self {
            files,
            hf,
            manifest,
            torrent,
        }
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.files.iter().map(|(_, bytes)| bytes.len() as u64).sum()
    }

    /// A site that lists this model's torrent for the catalog repository.
    pub(crate) async fn listed(&self) -> SiteFixture {
        self.listed_as(REPOSITORY).await
    }

    /// A site that lists this model's torrent for `repository`.
    pub(crate) async fn listed_as(&self, repository: &str) -> SiteFixture {
        let mut site = Site::default();
        let infohash = site.serve(&self.torrent);
        let listing = ListingJson::new(
            repository,
            vec![
                (
                    "model-00001-of-00001.safetensors",
                    sha256_hex(&self.files[1].1),
                ),
                ("config.json", sha256_hex(&self.files[0].1)),
            ],
            Some(&infohash),
        );
        site.listing(repository, None, vec![listing.answer()]);
        SiteFixture::start(site).await
    }

    pub(crate) fn installed(&self, destination: &Path) -> bool {
        self.files.iter().all(|(path, bytes)| {
            fs::read(destination.join(path)).is_ok_and(|found| found == *bytes)
        })
    }
}

pub(crate) fn private_directory() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

/// What one run printed and how the CLI would exit.
struct Run {
    lines: Vec<String>,
    code: ExitCode,
    message: Option<String>,
}

impl Run {
    fn position(&self, line: &str) -> usize {
        self.lines
            .iter()
            .position(|found| found == line)
            .unwrap_or_else(|| panic!("missing {line:?} in {:#?}", self.lines))
    }

    fn first(&self, test: impl Fn(&str) -> bool) -> Option<usize> {
        self.lines.iter().position(|line| test(line))
    }
}

async fn run(
    model: &Model,
    mirror: &LoopbackMirror,
    destination: &Path,
    fallback: bool,
    countdown: Option<Countdown>,
    token: &DownloadCancellation,
) -> Run {
    run_watching(
        model,
        mirror,
        destination,
        fallback,
        countdown,
        token,
        |_| {},
    )
    .await
}

/// [`run`], calling `watch` with the lines printed so far whenever a line
/// is printed.
async fn run_watching(
    model: &Model,
    mirror: &LoopbackMirror,
    destination: &Path,
    fallback: bool,
    countdown: Option<Countdown>,
    token: &DownloadCancellation,
    watch: impl Fn(&[String]) + Send + 'static,
) -> Run {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let watched = Arc::clone(&lines);
    let watcher = tokio::spawn(async move {
        loop {
            watch(&watched.lock().unwrap().clone());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let display = ProgressDisplay::captured("Download", Arc::clone(&lines));
    let fetch = ModelFetch {
        manifest: &model.manifest,
        source: &SOURCE,
        destination,
        label: LABEL,
        fallback,
    };
    let route = Route::Loopback(mirror.clone());
    let result = tokio::time::timeout(
        DEADLINE,
        fetch_through(&route, fetch, display, countdown, token),
    )
    .await
    .expect("download deadline");
    watcher.abort();
    let (code, message) = match result {
        Ok(_) => (ExitCode::Ok, None),
        Err(error) => {
            let error: Box<dyn Error> = Box::new(error);
            (code_for(error.as_ref()), Some(error.to_string()))
        }
    };
    let lines = lines.lock().unwrap().clone();
    Run {
        lines,
        code,
        message,
    }
}

/// The notice for a model whose Hugging Face download answered 403.
pub(crate) fn refused_notice(model: &Model) -> [String; 4] {
    [
        format!(
            "Hugging Face refused access to this model (HTTP 403), so Quip is downloading {LABEL} ({}) from the Pirate Face BitTorrent swarm.",
            human_bytes(model.bytes())
        ),
        "Trackers, DHT nodes and peers in the swarm can see your IP address and which model you are downloading.".into(),
        "Quip checks every file against its own pinned SHA-256 before installing it, and stops sharing each torrent as soon as all of its files are verified.".into(),
        "To turn this fallback off: quip settings set pirate_face_fallback false".into(),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_hugging_face_serves_never_contacts_pirate_face() {
    let _serial = SERIAL.lock().await;
    let model = Model::served_with(200).await;
    let site = model.listed().await;
    let seeder = Seeder::start(&model.torrent, Seeding::Complete).await;
    let mirror = LoopbackMirror::new(&site, &[seeder.addr], LONG);
    let destination = private_directory();

    let run = run(
        &model,
        &mirror,
        destination.path(),
        true,
        Some(QUICK),
        &DownloadCancellation::new(),
    )
    .await;
    assert_eq!(run.code, ExitCode::Ok, "{:?}", run.message);
    assert!(model.installed(destination.path()));
    assert!(run.lines[0].starts_with(&format!("Preparing {LABEL} (")));
    assert!(run.first(|line| line.contains("Pirate Face")).is_none());
    assert_eq!(model.hf.requests().len(), 2);
    assert!(site.requests().is_empty());
    assert_eq!(mirror.sessions(), 0);
    assert_eq!(seeder.peers_seen(), 0);
    seeder.stop().await;
}

/// Without a terminal the notice is printed and the swarm phase starts at
/// once, with no countdown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_download_prints_the_notice_and_installs_from_the_swarm() {
    let _serial = SERIAL.lock().await;
    let model = Model::served_with(403).await;
    let site = model.listed().await;
    let seeder = Seeder::start(&model.torrent, Seeding::Complete).await;
    let mirror = LoopbackMirror::new(&site, &[seeder.addr], LONG);
    let destination = private_directory();

    let run = run(
        &model,
        &mirror,
        destination.path(),
        true,
        None,
        &DownloadCancellation::new(),
    )
    .await;
    assert_eq!(run.code, ExitCode::Ok, "{:?}", run.message);
    assert!(model.installed(destination.path()));
    assert_eq!(mirror.sessions(), 1);

    // The status line, the lookup's result, then the notice, each on its own
    // lines, and the swarm's progress after them.
    let looking = run.position(&format!(
        "Hugging Face refused access to this model (HTTP 403). Looking for {LABEL} on Pirate Face…"
    ));
    let found = run.position(&format!(
        "Found 2 of 2 files on Pirate Face in {REPOSITORY} (listed seeders: 0)."
    ));
    let notice = refused_notice(&model);
    let first = run.position(&notice[0]);
    for (offset, line) in notice.iter().enumerate() {
        assert_eq!(run.lines[first + offset], *line);
    }
    assert!(looking < found && found < first, "{:#?}", run.lines);
    assert!(run.first(|line| line.contains("Starting in")).is_none());
    let swarm = run
        .first(|line| line.starts_with("Download ") && line.contains("Pirate Face:"))
        .expect("a swarm progress line");
    assert!(swarm > first + 3, "{:#?}", run.lines);
    assert!(
        run.lines.iter().any(|line| line.starts_with("Download ")
            && line.contains("Pirate Face:")
            && line.contains(" peer")
            && line.contains(" seeder")),
        "{:#?}",
        run.lines
    );
    assert!(
        run.lines.last().unwrap().ends_with("files 2/2"),
        "{:#?}",
        run.lines
    );
    // The lookup carries no credential or user identifier.
    for request in site.requests() {
        assert!(request.header("user-agent").unwrap().starts_with("quip/"));
        assert_eq!(request.header("authorization"), None);
        assert_eq!(request.header("cookie"), None);
    }
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_counts_down_after_the_notice_before_joining_the_swarm() {
    let _serial = SERIAL.lock().await;
    let model = Model::served_with(403).await;
    let site = model.listed().await;
    let seeder = Seeder::start(&model.torrent, Seeding::Complete).await;
    let mirror = LoopbackMirror::new(&site, &[seeder.addr], LONG);
    let destination = private_directory();

    let run = run(
        &model,
        &mirror,
        destination.path(),
        true,
        Some(QUICK),
        &DownloadCancellation::new(),
    )
    .await;
    assert_eq!(run.code, ExitCode::Ok, "{:?}", run.message);
    assert!(model.installed(destination.path()));
    let last_notice_line = run.position(&refused_notice(&model)[3]);
    let countdown: Vec<String> = (1..=5).rev().map(countdown_line).collect();
    assert_eq!(countdown[0], "Starting in 5 s. Press Ctrl-C to cancel.");
    for (offset, line) in countdown.iter().enumerate() {
        assert_eq!(run.lines[last_notice_line + 1 + offset], *line);
    }
    let swarm = run
        .first(|line| line.contains("Pirate Face:"))
        .expect("a swarm progress line");
    assert!(swarm > last_notice_line + 5, "{:#?}", run.lines);
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ctrl_c_during_the_countdown_exits_130_before_any_swarm_contact() {
    let _serial = SERIAL.lock().await;
    let model = Model::served_with(403).await;
    let site = model.listed().await;
    let seeder = Seeder::start(&model.torrent, Seeding::Complete).await;
    let mirror = LoopbackMirror::new(&site, &[seeder.addr], LONG);
    let destination = private_directory();
    // Ctrl-C cancels the download's token, as `quip model download` and
    // `quip setup` do on SIGINT.
    let token = DownloadCancellation::new();
    let interrupt = token.clone();
    let slow = Countdown {
        seconds: 5,
        tick: Duration::from_secs(30),
    };

    let run = run_watching(
        &model,
        &mirror,
        destination.path(),
        true,
        Some(slow),
        &token,
        move |lines| {
            if lines.iter().any(|line| line == &countdown_line(5)) {
                interrupt.cancel();
            }
        },
    )
    .await;
    assert_eq!(run.code, ExitCode::CtrlC, "{:?}", run.message);
    assert_eq!(run.message.as_deref(), Some("download cancelled"));
    assert!(run.lines.contains(&refused_notice(&model)[0]));
    assert!(!run.lines.contains(&countdown_line(4)), "{:#?}", run.lines);
    // No swarm session started and the seeder never saw a peer.
    assert_eq!(mirror.sessions(), 0);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(seeder.peers_seen(), 0);
    assert!(!model.installed(destination.path()));
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_the_fallback_off_the_hugging_face_error_ends_the_download_with_8() {
    let _serial = SERIAL.lock().await;
    let model = Model::served_with(403).await;
    let site = model.listed().await;
    let seeder = Seeder::start(&model.torrent, Seeding::Complete).await;
    let mirror = LoopbackMirror::new(&site, &[seeder.addr], LONG);
    let destination = private_directory();

    let run = run(
        &model,
        &mirror,
        destination.path(),
        false,
        Some(QUICK),
        &DownloadCancellation::new(),
    )
    .await;
    assert_eq!(run.code, ExitCode::Unreachable);
    let message = run.message.clone().unwrap();
    assert!(message.contains("HTTP 403"), "{message}");
    assert!(
        message.ends_with("\nPirate Face fallback is off (pirate_face_fallback = false)."),
        "{message}"
    );
    assert!(run.first(|line| line.contains("Pirate Face")).is_none());
    assert!(site.requests().is_empty());
    assert_eq!(mirror.sessions(), 0);
    assert_eq!(seeder.peers_seen(), 0);
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_pirate_face_does_not_mirror_exits_7_before_any_torrent() {
    let model = Model::served_with(403).await;
    // The catalog repository is not listed and the index knows no file.
    let site = SiteFixture::start(Site::default()).await;
    let mirror = LoopbackMirror::new(&site, &[], SHORT);
    let destination = private_directory();

    let run = run(
        &model,
        &mirror,
        destination.path(),
        true,
        Some(QUICK),
        &DownloadCancellation::new(),
    )
    .await;
    assert_eq!(run.code, ExitCode::NotFound);
    let message = run.message.clone().unwrap();
    assert!(
        message.starts_with(&format!(
            "Hugging Face refused access to this model (HTTP 403), and Pirate Face does not have every file of {LABEL}. Missing: config.json, weights/model.safetensors (100.4 kB)."
        )),
        "{message}"
    );
    assert!(
        message.ends_with("Nothing was downloaded from the swarm."),
        "{message}"
    );
    assert!(
        run.first(|line| line.starts_with("Trackers, DHT nodes"))
            .is_none()
    );
    assert_eq!(site.torrent_requests(), 0);
    assert_eq!(mirror.sessions(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_licence_gated_listing_exits_3_with_the_sign_in_steps() {
    let model = Model::served_with(403).await;
    let mut site = Site::default();
    site.listing(
        REPOSITORY,
        None,
        vec![Answer::Json(
            403,
            r#"{"error":"accept the licence"}"#.into(),
        )],
    );
    let site = SiteFixture::start(site).await;
    let mirror = LoopbackMirror::new(&site, &[], SHORT);
    let destination = private_directory();

    let run = run(
        &model,
        &mirror,
        destination.path(),
        true,
        Some(QUICK),
        &DownloadCancellation::new(),
    )
    .await;
    assert_eq!(run.code, ExitCode::Blocked);
    assert_eq!(
        run.message.as_deref(),
        Some(
            "Pirate Face lists org/model only for signed-in users who accepted its licence (HTTP 403).\nSign in at https://pirateface.co, accept the terms on https://pirateface.co/org/model, then run the download again."
        )
    );
    assert!(
        run.first(|line| line.starts_with("Trackers, DHT nodes"))
            .is_none()
    );
    assert_eq!(site.torrent_requests(), 0);
    assert_eq!(mirror.sessions(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swarm_without_peers_exits_8_and_keeps_partial_files() {
    let _serial = SERIAL.lock().await;
    let model = Model::served_with(403).await;
    let site = model.listed().await;
    let mirror = LoopbackMirror::new(&site, &[], SHORT);
    let destination = private_directory();

    let run = run(
        &model,
        &mirror,
        destination.path(),
        true,
        None,
        &DownloadCancellation::new(),
    )
    .await;
    assert_eq!(run.code, ExitCode::Unreachable);
    let message = run.message.clone().unwrap();
    assert_eq!(
        message,
        format!(
            "No data from Pirate Face peers for {LABEL} after 3 seconds (no peers found; listed seeders: 0). Partial files were kept."
        )
    );
    // The notice came first, and the bar told the user it was looking.
    assert!(run.lines.contains(&refused_notice(&model)[3]));
    assert!(
        run.lines
            .iter()
            .any(|line| line.contains("Pirate Face: looking for peers (")
                && line.contains("0 peers, 0 seeders · listed seeders 0")),
        "{:#?}",
        run.lines
    );
    assert_eq!(mirror.sessions(), 1);
    assert!(!model.installed(destination.path()));
}

/// Lightpanda and other assets keep the plain downloader: a refused file is
/// its download error, which exits 1.
#[tokio::test]
async fn other_assets_never_fall_back_and_exit_1() {
    let model = Model::served_with(403).await;
    let destination = private_directory();
    let error = run_cancellable(
        &model.manifest,
        destination.path(),
        "Lightpanda",
        &DownloadCancellation::new(),
    )
    .await
    .unwrap_err();
    assert!(error.fallback_reason().is_some(), "{error}");
    let error: Box<dyn Error> = Box::new(error);
    assert_eq!(code_for(error.as_ref()), ExitCode::Error);
    assert!(!error.to_string().contains("Pirate Face"));
}
