//! Swarm transfers against in-process seeders on loopback (F4). The leecher
//! has no DHT, no trackers and no blocklist unless a test asks for one, and
//! every tracker is a loopback fixture, so nothing leaves the machine.

use super::super::{
    fetch::MAX_REPLACEMENTS,
    plan::{
        LookupCache, MAX_TORRENTS, MirrorPlan, MissingReason, PlanError, PlanRequest,
        PlannedTorrent, plan,
    },
    storage::{PinnedShared, StorageAbort},
    swarm::{
        BLOCKLIST_FILE, IntegrityCause, LoopbackNetwork, MAX_PEER_SOCKETS, MIN_PEERS_PER_TORRENT,
        NoPeersDetail, PEER_BUDGET, SessionHook, SwarmConfig, SwarmError, SwarmNetwork, SwarmSlots,
        SwarmSummary, TorrentHook, blocklist, peer_limit, replacement_peer_limit, session_options,
        transfer_with,
    },
    torrent::{Torrent, TrackerAllowlist, select_trackers},
};
use super::{
    KIB, ListingJson, Rng, Seeder, Seeding, Site, SiteFixture, TorrentBuilder, content, pin,
    sha256_hex,
};
use crate::download::{
    Artifact, ArtifactManifest, Cache, DownloadCancellation, DownloadError, DownloadOptions,
    DownloadProgress, Downloader, MAX_REJECTED, RejectedTorrent, RetryPolicy, SwarmPhase,
};
use crate::test_http::{Action, Framing, Server, UntrustedTls};
use librqbit::{ListenerMode, Session};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    net::{IpAddr, SocketAddr},
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const PIECE: u64 = 16 * KIB;
const REPOSITORY: &str = "org/model";
const DEADLINE: Duration = Duration::from_secs(90);
/// The first-data timer of runs expected to find no data.
const SHORT: Duration = Duration::from_secs(3);
/// Timers of runs expected to finish; long enough for a slow CI machine.
const LONG: Duration = Duration::from_secs(30);
const CHILD_MARKER: &str = "QUIP_SWARM_ISOLATION_CHILD";

/// Swarm runs one at a time: the timers stay meaningful on a busy machine,
/// and the descriptor count is the run's own.
pub(super) static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn private_directory() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn artifact(path: &str, bytes: &[u8]) -> Artifact {
    Artifact::new(
        path,
        &format!("https://huggingface.co/{REPOSITORY}/resolve/main/{path}"),
        bytes.len() as u64,
        &sha256_hex(bytes),
    )
    .unwrap()
}

/// A planned torrent fetching `(pin index, torrent path)` pairs, with the
/// builder's metainfo as is.
fn planned(builder: &TorrentBuilder, files: &[(usize, &str)]) -> PlannedTorrent {
    planned_with(builder, builder.build(), files)
}

fn planned_with(
    builder: &TorrentBuilder,
    metainfo: Vec<u8>,
    files: &[(usize, &str)],
) -> PlannedTorrent {
    let torrent = Torrent::parse(&metainfo).unwrap();
    assert_eq!(torrent.infohash(), builder.infohash());
    let files = files
        .iter()
        .map(|(pin, path)| (*pin, torrent.find(path).expect("torrent path")))
        .collect();
    PlannedTorrent {
        infohash: torrent.infohash().to_owned(),
        repository: REPOSITORY.into(),
        quant: None,
        torrent: Arc::new(torrent),
        metainfo,
        files,
        listed_seeders: 2,
    }
}

fn one(builder: &TorrentBuilder, files: &[(usize, &str)]) -> MirrorPlan {
    MirrorPlan {
        torrents: vec![planned(builder, files)],
    }
}

fn peers(addresses: &[SocketAddr]) -> LoopbackNetwork {
    LoopbackNetwork {
        peers: addresses.to_vec(),
        ..LoopbackNetwork::default()
    }
}

fn config(network: LoopbackNetwork, first_data: Duration, stall: Duration) -> SwarmConfig {
    SwarmConfig {
        first_data,
        stall,
        tick: Duration::from_millis(100),
        network: SwarmNetwork::Loopback(network),
    }
}

fn finishing(network: LoopbackNetwork) -> SwarmConfig {
    config(network, LONG, LONG)
}

fn impatient(network: LoopbackNetwork) -> SwarmConfig {
    config(network, SHORT, LONG)
}

struct Run {
    result: Result<SwarmSummary, SwarmError>,
    progress: Vec<DownloadProgress>,
    elapsed: Duration,
}

impl Run {
    fn summary(self) -> SwarmSummary {
        match self.result {
            Ok(summary) => summary,
            Err(error) => panic!("swarm transfer failed: {error}"),
        }
    }

    fn error(&self) -> &SwarmError {
        match &self.result {
            Ok(summary) => panic!("swarm transfer succeeded: {summary:?}"),
            Err(error) => error,
        }
    }

    fn no_peers(&self) -> NoPeersDetail {
        match self.error() {
            SwarmError::NoPeers {
                detail,
                listed_seeders,
                waited,
            } => {
                assert_eq!(*listed_seeders, 2);
                assert_eq!(*waited, SHORT);
                *detail
            }
            other => panic!("expected NoPeers, got {other}"),
        }
    }

    fn last(&self) -> DownloadProgress {
        *self.progress.last().expect("progress")
    }
}

async fn swarm_run(config: &SwarmConfig, plan: &MirrorPlan, slots: &SwarmSlots) -> Run {
    swarm_run_with(config, plan, slots, &DownloadCancellation::new(), |_| {}).await
}

async fn swarm_run_with(
    config: &SwarmConfig,
    plan: &MirrorPlan,
    slots: &SwarmSlots,
    cancellation: &DownloadCancellation,
    mut each: impl FnMut(&DownloadProgress),
) -> Run {
    let started = Instant::now();
    let mut progress = Vec::new();
    let result = tokio::time::timeout(
        DEADLINE,
        transfer_with(config, plan, slots, cancellation, |update| {
            each(&update);
            progress.push(update);
        }),
    )
    .await
    .expect("swarm deadline");
    Run {
        result,
        progress,
        elapsed: started.elapsed(),
    }
}

fn staging(destination: &Path) -> PathBuf {
    destination.join(".quip-download")
}

fn staging_names(destination: &Path) -> BTreeSet<String> {
    fs::read_dir(staging(destination))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// The partial files in staging, with their lengths.
fn parts(destination: &Path) -> Vec<u64> {
    fs::read_dir(staging(destination))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
        .map(|entry| entry.metadata().unwrap().len())
        .collect()
}

/// Every path under `destination` outside staging, relative and sorted.
fn tree(destination: &Path) -> Vec<String> {
    fn walk(root: &Path, directory: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path == staging(root) {
                continue;
            }
            found.push(
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
            if path.is_dir() {
                walk(root, &path, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(destination, destination, &mut found);
    found.sort();
    found
}

/// The one partial file in staging.
fn part_path(destination: &Path) -> PathBuf {
    let found: Vec<PathBuf> = fs::read_dir(staging(destination))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "part")
        })
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found.into_iter().next().unwrap()
}

fn open_descriptors() -> usize {
    fs::read_dir("/dev/fd").unwrap().count()
}

/// Poll `condition` every 20 ms for up to `limit`.
pub(super) async fn eventually(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Keeps the session a run creates, for checks after the run.
#[derive(Clone, Default)]
struct SessionProbe(Arc<Mutex<Option<Arc<Session>>>>);

impl SessionProbe {
    fn hook(&self) -> Option<SessionHook> {
        let slot = Arc::clone(&self.0);
        Some(Arc::new(move |session: &Arc<Session>| {
            *slot.lock().unwrap() = Some(Arc::clone(session));
        }))
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.0.lock().unwrap().clone()
    }
}

fn http_downloader() -> Downloader {
    Downloader::new(DownloadOptions {
        max_concurrency: 1,
        read_timeout: Duration::from_secs(10),
        retry: RetryPolicy {
            attempts: 1,
            backoff: Vec::new(),
            dns_confirm: None,
            origin_retry_on_redirect_403: false,
        },
        ..DownloadOptions::default()
    })
    .unwrap()
}

fn http_manifest(path: &str, url: &str, bytes: &[u8]) -> ArtifactManifest {
    let artifact = Artifact::new(path, url, bytes.len() as u64, &sha256_hex(bytes)).unwrap();
    ArtifactManifest::new("fixture-revision", vec![artifact]).unwrap()
}

// --- Metainfo -----------------------------------------------------------

#[test]
fn librqbit_core_reads_generated_torrents_as_quip_does() {
    let mut rng = Rng::new(11);
    let mut compared = 0;
    for round in 0..300 {
        let piece = [16 * KIB, 32 * KIB, 64 * KIB][rng.below(3)];
        let mut builder = TorrentBuilder::new(piece);
        if round % 7 == 0 {
            builder = builder.single("only.bin", &content(round as u8, 1 + rng.below(200_000)));
        } else {
            for index in 0..1 + rng.below(6) {
                let path = match rng.below(3) {
                    0 => format!("file-{index}.bin"),
                    1 => format!("weights/part-{index}.safetensors"),
                    _ => format!("a/b/c-{index}.json"),
                };
                let size = match rng.below(4) {
                    0 => piece as usize,
                    1 => 1 + rng.below(100),
                    _ => 1 + rng.below(150_000),
                };
                builder = builder.file(&path, &content(index as u8 ^ round as u8, size));
            }
            if rng.below(3) == 0 {
                builder = builder.unaligned();
            }
        }
        if rng.below(4) == 0 {
            builder = builder.hybrid();
        }
        let bytes = builder.build();
        let ours = Torrent::parse(&bytes).expect("generated torrents are valid");
        let theirs = librqbit_core::torrent_metainfo::torrent_from_bytes(&bytes)
            .expect("librqbit-core parses the torrent");
        assert_eq!(theirs.info_hash.as_string(), ours.infohash());
        // The validation a session runs before it adds the torrent.
        let theirs = theirs
            .info
            .data
            .validate()
            .expect("librqbit-core validates the torrent");
        assert_eq!(u64::from(theirs.info().piece_length), ours.piece_length());
        let files: Vec<(String, u64, bool)> = theirs
            .iter_file_details()
            .map(|file| {
                (
                    file.filename.to_vec().join("/"),
                    file.len,
                    file.attrs().padding,
                )
            })
            .collect();
        let expected: Vec<(String, u64, bool)> = ours
            .files()
            .iter()
            .map(|file| (file.path.clone(), file.length, file.pad))
            .collect();
        assert_eq!(files, expected, "round {round}");
        let offsets: Vec<u64> = theirs
            .iter_file_details_ext()
            .map(|file| file.offset)
            .collect();
        let expected: Vec<u64> = ours.files().iter().map(|file| file.offset).collect();
        assert_eq!(offsets, expected, "round {round}");
        compared += 1;
    }
    assert_eq!(compared, 300);
}

// --- Session options ------------------------------------------------------

#[test]
fn production_sessions_keep_no_state_and_announce_nothing_of_their_own() {
    let url = "file:///destination/.quip-download/mirror-blocklist.txt".to_owned();
    let options = session_options(&SwarmNetwork::Public, Some(url.clone()));
    let dht = options.dht.as_ref().expect("DHT on");
    assert!(dht.persistence.is_none());
    assert!(dht.port.is_none());
    assert!(dht.bootstrap_addrs.is_none());
    assert!(options.persistence.is_none());
    assert!(!options.fastresume);
    assert!(options.disable_local_service_discovery);
    assert!(!options.disable_trackers);
    assert!(options.trackers.is_empty());
    assert!(options.client_name_and_version.is_none());
    assert_eq!(librqbit::client_name_and_version(), "rqbit 9.1.0");
    assert_eq!(options.blocklist_url.as_deref(), Some(url.as_str()));
    assert!(options.allowlist_url.is_none());
    assert!(options.peer_limit.is_none());
    assert!(options.connect.is_none());
    let listen = options.listen.as_ref().expect("listener");
    assert!(matches!(listen.mode, ListenerMode::TcpOnly));
    assert!(!listen.enable_upnp_port_forwarding);
    assert!(listen.announce_port.is_none());
    assert_eq!(listen.listen_addr.port(), 0);
    assert!(listen.listen_addr.ip().is_unspecified());
}

#[test]
fn the_peer_budget_splits_sixty_four_sockets_with_eight_per_torrent_at_least() {
    assert_eq!(peer_limit(0), 64);
    assert_eq!(peer_limit(1), 64);
    assert_eq!(peer_limit(2), 32);
    assert_eq!(peer_limit(3), 21);
    assert_eq!(peer_limit(8), 8);
    assert_eq!(peer_limit(9), 8);
}

/// Every way a run can go, as the peer limits of its live torrents: any live
/// torrent may finish, or be rejected and replaced by 1 to the rest of the
/// run's torrents, at most [`MAX_REPLACEMENTS`] times. Returns the most peer
/// slots held at once from `live` on.
fn peak_peers(
    live: &mut Vec<usize>,
    used: usize,
    replacements: usize,
    seen: &mut HashMap<(Vec<usize>, usize, usize), usize>,
) -> usize {
    let mut key = live.clone();
    key.sort_unstable();
    let key = (key, used, replacements);
    if let Some(&peak) = seen.get(&key) {
        return peak;
    }
    let mut peak: usize = live.iter().sum();
    for index in 0..live.len() {
        let gone = live.remove(index);
        // Finished, or rejected with nothing to replace it.
        peak = peak.max(peak_peers(live, used, replacements, seen));
        if replacements < MAX_REPLACEMENTS {
            for added in 1..=MAX_TORRENTS - used {
                let limit = replacement_peer_limit(live.iter().sum(), added);
                live.extend(std::iter::repeat_n(limit, added));
                peak = peak.max(peak_peers(live, used + added, replacements + 1, seen));
                live.truncate(live.len() - added);
            }
        }
        live.insert(index, gone);
    }
    seen.insert(key, peak);
    peak
}

#[test]
fn replacements_take_a_run_to_at_most_eighty_two_peers() {
    assert_eq!(replacement_peer_limit(0, 1), 64);
    assert_eq!(replacement_peer_limit(42, 2), 11);
    assert_eq!(replacement_peer_limit(42, 5), 8);
    assert_eq!(replacement_peer_limit(70, 1), 8);
    let mut seen = HashMap::new();
    let mut worst = (0, 0);
    for torrents in 1..=MAX_TORRENTS {
        let mut live = vec![peer_limit(torrents); torrents];
        // A plan alone stays within the budget.
        assert!(live.iter().sum::<usize>() <= PEER_BUDGET, "{torrents}");
        let peak = peak_peers(&mut live, torrents, 0, &mut seen);
        worst = worst.max((peak, torrents));
    }
    // Three torrents at 21; one is rejected, and five replacements at 8 join
    // the two left: 42 + 40.
    assert_eq!(worst, (MAX_PEER_SOCKETS, 3));
    assert_eq!(
        MAX_PEER_SOCKETS,
        2 * peer_limit(3) + 5 * MIN_PEERS_PER_TORRENT
    );
}

#[test]
fn the_blocklist_names_every_range_in_librqbit_s_format() {
    let text = blocklist();
    let lines: Vec<&str> = text.lines().filter(|line| !line.starts_with('#')).collect();
    assert_eq!(lines.len(), 9 + 9 + 5);
    for line in &lines {
        let (name, range) = line.split_once(':').unwrap();
        assert!(!name.is_empty() && !name.contains(char::is_whitespace));
        let (start, end) = range.split_once('-').unwrap();
        let (start, end): (IpAddr, IpAddr) = (start.parse().unwrap(), end.parse().unwrap());
        assert_eq!(start.is_ipv4(), end.is_ipv4(), "{line}");
        assert!(start <= end, "{line}");
    }
}

// --- Tracker filtering, blocklist and peer budget ---------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_tracker_is_never_contacted_and_a_kept_one_is() {
    let _serial = SERIAL.lock().await;
    let tracker =
        Server::start(|_| Action::bytes(200, "text/plain", "d14:failure reason4:nonee")).await;
    let bytes = content(1, 40_000);
    let torrent = TorrentBuilder::new(PIECE)
        .file("model.bin", &bytes)
        .trackers(&[tracker.url("/announce").as_str()]);
    let original = Torrent::parse(&torrent.build()).unwrap();
    let kept = select_trackers(original.trackers(), &[], &TrackerAllowlist::default());
    assert!(kept.is_empty(), "plain HTTP on an IP literal is dropped");
    let network = LoopbackNetwork {
        trackers: true,
        ..LoopbackNetwork::default()
    };

    let destination = private_directory();
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", &bytes)])
        .await
        .unwrap();
    let plan = MirrorPlan {
        torrents: vec![planned_with(
            &torrent,
            original.rebuild(&kept),
            &[(0, "model.bin")],
        )],
    };
    let run = swarm_run(&impatient(network.clone()), &plan, &slots).await;
    assert_eq!(run.no_peers(), NoPeersDetail::NoneFound);
    assert!(tracker.requests().is_empty());

    // The control: the same run with the tracker left in the metainfo announces.
    let plan = one(&torrent, &[(0, "model.bin")]);
    let run = swarm_run(&impatient(network), &plan, &slots).await;
    assert_eq!(run.no_peers(), NoPeersDetail::NoneFound);
    let requests = tracker.requests();
    assert!(!requests.is_empty());
    assert_eq!(requests[0].path(), "/announce");
    assert_eq!(requests[0].header("user-agent"), Some("rqbit 9.1.0"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_production_blocklist_keeps_a_loopback_seeder_out() {
    let _serial = SERIAL.lock().await;
    let bytes = content(2, 40_000);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &bytes);
    let seeder = Seeder::start(&torrent, Seeding::Complete).await;
    let destination = private_directory();
    let probe = SessionProbe::default();
    // What the list file holds while the session runs.
    let written = Arc::new(Mutex::new(None));
    let on_session: SessionHook = {
        let keep = probe.hook().unwrap();
        let written = Arc::clone(&written);
        let list = staging(destination.path()).join(BLOCKLIST_FILE);
        Arc::new(move |session: &Arc<Session>| {
            keep(session);
            *written.lock().unwrap() = Some(fs::read_to_string(&list).unwrap());
        })
    };
    let network = LoopbackNetwork {
        peers: vec![seeder.addr],
        blocklist: true,
        on_session: Some(on_session),
        ..LoopbackNetwork::default()
    };
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", &bytes)])
        .await
        .unwrap();
    let run = swarm_run(
        &impatient(network),
        &one(&torrent, &[(0, "model.bin")]),
        &slots,
    )
    .await;
    assert_eq!(run.no_peers(), NoPeersDetail::NoneConnected { found: 1 });
    assert_eq!(
        run.error().to_string(),
        "no data from Pirate Face peers after 3 seconds (found 1 peer but could not connect to any; listed seeders: 2); partial files were kept"
    );
    assert_eq!(seeder.live_peers(), 0);
    assert_eq!(seeder.session.stats_snapshot().counters.uploaded_bytes, 0);

    let session = probe.session().expect("session");
    let stats = session.stats_snapshot();
    assert!(stats.counters.blocked_outgoing >= 1);
    assert_eq!(stats.connections.tcp.v4.successes, 0);
    for blocked in [
        "0.1.2.3",
        "10.1.2.3",
        "100.64.0.1",
        "127.0.0.1",
        "169.254.1.1",
        "172.16.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "224.0.0.1",
        "255.255.255.254",
        "::",
        "::1",
        "::ffff:127.0.0.1",
        "::ffff:10.0.0.1",
        "::ffff:192.168.0.1",
        "fc00::1",
        "fd12:3456::1",
        "fe80::1",
        "ff02::1",
    ] {
        assert!(session.blocklist.has(blocked.parse().unwrap()), "{blocked}");
    }
    // librqbit's ranges end one past the last address, saturating, so the
    // limited broadcast address cannot be listed; TCP cannot connect to it.
    assert!(!session.blocklist.has("255.255.255.255".parse().unwrap()));
    for allowed in [
        "1.1.1.1",
        "100.63.255.255",
        "100.128.0.0",
        "172.32.0.1",
        "8.8.8.8",
        "2606:4700::1111",
        "::ffff:1.1.1.1",
    ] {
        assert!(
            !session.blocklist.has(allowed.parse().unwrap()),
            "{allowed}"
        );
    }
    // The list is written inside the destination's staging directory for
    // the session and removed after it.
    assert_eq!(
        written.lock().unwrap().as_deref(),
        Some(blocklist().as_str())
    );
    assert!(!staging(destination.path()).join(BLOCKLIST_FILE).exists());
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eight_torrents_share_the_peer_budget_within_a_few_descriptors() {
    let _serial = SERIAL.lock().await;
    let files: Vec<Vec<u8>> = (0..8).map(|seed| content(seed, 48 * 1024 + 100)).collect();
    let torrents: Vec<TorrentBuilder> = files
        .iter()
        .enumerate()
        .map(|(index, bytes)| {
            let mut torrent = TorrentBuilder::new(PIECE).file(&format!("part-{index}.bin"), bytes);
            torrent.name = format!("torrent-{index}");
            torrent
        })
        .collect();
    let seeder = Seeder::serving(&torrents.iter().collect::<Vec<_>>(), Seeding::Complete).await;
    let destination = private_directory();
    let pins = files
        .iter()
        .enumerate()
        .map(|(index, bytes)| artifact(&format!("part-{index}.bin"), bytes))
        .collect();
    let slots = SwarmSlots::open(destination.path(), pins).await.unwrap();
    let plan = MirrorPlan {
        torrents: torrents
            .iter()
            .enumerate()
            .map(|(index, torrent)| planned(torrent, &[(index, &format!("part-{index}.bin"))]))
            .collect(),
    };
    assert_eq!(peer_limit(plan.torrents.len()), 8);
    let most = AtomicUsize::new(open_descriptors());
    let run = swarm_run_with(
        &finishing(peers(&[seeder.addr])),
        &plan,
        &slots,
        &DownloadCancellation::new(),
        |_| {
            most.fetch_max(open_descriptors(), Ordering::Relaxed);
        },
    )
    .await;
    let summary = run.summary();
    assert_eq!(summary.published_files, 8);
    for (index, bytes) in files.iter().enumerate() {
        assert_eq!(
            &fs::read(destination.path().join(format!("part-{index}.bin"))).unwrap(),
            bytes
        );
    }
    let most = most.into_inner();
    assert!(most < 200, "{most} descriptors open");
    seeder.stop().await;
}

/// Peers on loopback that accept a connection, read the BitTorrent
/// handshake and never answer, so each connection holds one of the
/// torrent's peer permits until librqbit's handshake timeout. They count the
/// open connections of each infohash.
struct SilentPeers {
    addrs: Vec<SocketAddr>,
    /// Per infohash: connections open now, and the most open at once.
    counts: Arc<Mutex<HashMap<String, (usize, usize)>>>,
    tasks: tokio::task::JoinSet<()>,
}

impl SilentPeers {
    async fn start(count: usize) -> Self {
        use tokio::io::AsyncReadExt;
        let counts = Arc::new(Mutex::new(HashMap::<String, (usize, usize)>::new()));
        let mut tasks = tokio::task::JoinSet::new();
        let mut addrs = Vec::new();
        for _ in 0..count {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            addrs.push(listener.local_addr().unwrap());
            let counts = Arc::clone(&counts);
            tasks.spawn(async move {
                let mut connections = tokio::task::JoinSet::new();
                while let Ok((mut stream, _)) = listener.accept().await {
                    let counts = Arc::clone(&counts);
                    connections.spawn(async move {
                        // 19, "BitTorrent protocol", 8 reserved bytes, the
                        // infohash and the peer ID.
                        let mut handshake = [0; 68];
                        if stream.read_exact(&mut handshake).await.is_err() {
                            return;
                        }
                        let infohash: String = handshake[28..48]
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect();
                        {
                            let mut counts = counts.lock().unwrap();
                            let (open, most) = counts.entry(infohash.clone()).or_default();
                            *open += 1;
                            *most = (*most).max(*open);
                        }
                        let mut rest = [0; 256];
                        while matches!(stream.read(&mut rest).await, Ok(read) if read > 0) {}
                        counts.lock().unwrap().get_mut(&infohash).unwrap().0 -= 1;
                    });
                }
            });
        }
        Self {
            addrs,
            counts,
            tasks,
        }
    }

    /// The most connections of `infohash` open at once.
    fn most(&self, infohash: &str) -> usize {
        self.counts
            .lock()
            .unwrap()
            .get(infohash)
            .map_or(0, |(_, most)| *most)
    }

    fn open(&self) -> usize {
        self.counts
            .lock()
            .unwrap()
            .values()
            .map(|(open, _)| open)
            .sum()
    }
}

/// A loopback relay to a seeder that passes the seeder's first `pieces` piece
/// messages, over all connections, and holds the rest until
/// [`Self::release`], so a test can look at a transfer stopped part way
/// through a file instead of racing it.
struct PieceGate {
    addr: SocketAddr,
    open: tokio::sync::watch::Sender<bool>,
    _tasks: tokio::task::JoinSet<()>,
}

impl PieceGate {
    async fn start(seeder: SocketAddr, pieces: usize) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (open, opened) = tokio::sync::watch::channel(false);
        let passed = Arc::new(AtomicUsize::new(0));
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((leecher, _)) = listener.accept().await {
                let Ok(upstream) = tokio::net::TcpStream::connect(seeder).await else {
                    continue;
                };
                let mut opened = opened.clone();
                let passed = Arc::clone(&passed);
                connections.spawn(async move {
                    let (mut from_leecher, mut to_leecher) = leecher.into_split();
                    let (mut from_seeder, mut to_seeder) = upstream.into_split();
                    let requests = tokio::io::copy(&mut from_leecher, &mut to_seeder);
                    let replies = async {
                        // The 68-byte handshake, then length-prefixed
                        // messages whose first byte is the ID; 7 is a piece.
                        let mut handshake = [0; 68];
                        from_seeder.read_exact(&mut handshake).await?;
                        to_leecher.write_all(&handshake).await?;
                        loop {
                            let length = from_seeder.read_u32().await?;
                            let mut message = vec![0; length as usize];
                            from_seeder.read_exact(&mut message).await?;
                            if message.first() == Some(&7)
                                && passed.fetch_add(1, Ordering::SeqCst) >= pieces
                                && opened.wait_for(|open| *open).await.is_err()
                            {
                                return Ok(());
                            }
                            to_leecher.write_all(&length.to_be_bytes()).await?;
                            to_leecher.write_all(&message).await?;
                        }
                    };
                    let _: std::io::Result<()> = tokio::select! {
                        result = requests => result.map(drop),
                        result = replies => result,
                    };
                });
            }
        });
        Self {
            addr,
            open,
            _tasks: tasks,
        }
    }

    fn release(&self) {
        self.open.send_replace(true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn librqbit_holds_each_of_eight_torrents_to_eight_peers() {
    let _serial = SERIAL.lock().await;
    let files: Vec<Vec<u8>> = (0..8).map(|seed| content(40 + seed, 20_000)).collect();
    let torrents: Vec<TorrentBuilder> = files
        .iter()
        .enumerate()
        .map(|(index, bytes)| {
            let mut torrent = TorrentBuilder::new(PIECE).file(&format!("part-{index}.bin"), bytes);
            torrent.name = format!("limited-{index}");
            torrent
        })
        .collect();
    // More peers than the limit, for every torrent.
    let silent = SilentPeers::start(10).await;
    let destination = private_directory();
    let pins = files
        .iter()
        .enumerate()
        .map(|(index, bytes)| artifact(&format!("part-{index}.bin"), bytes))
        .collect();
    let slots = SwarmSlots::open(destination.path(), pins).await.unwrap();
    let plan = MirrorPlan {
        torrents: torrents
            .iter()
            .enumerate()
            .map(|(index, torrent)| planned(torrent, &[(index, &format!("part-{index}.bin"))]))
            .collect(),
    };
    let limit = peer_limit(plan.torrents.len());
    assert_eq!(limit, 8);
    let run = swarm_run(&impatient(peers(&silent.addrs)), &plan, &slots).await;
    assert!(
        matches!(
            run.error(),
            SwarmError::NoPeers {
                detail: NoPeersDetail::NoneSentData { .. },
                ..
            }
        ),
        "{}",
        run.error()
    );
    // Every torrent used its whole share of the budget and never more, so
    // librqbit received the limit and enforces it per torrent.
    for torrent in &torrents {
        assert_eq!(silent.most(&torrent.infohash()), limit, "{}", torrent.name);
    }
    assert!(eventually(Duration::from_secs(5), || silent.open() == 0).await);
    drop(silent.tasks);
}

// --- No peers, stalls and integrity ---------------------------------------

async fn no_peers_run(peers_given: &[SocketAddr], bytes: &[u8], torrent: &TorrentBuilder) -> Run {
    let destination = private_directory();
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", bytes)])
        .await
        .unwrap();
    let run = swarm_run(
        &impatient(peers(peers_given)),
        &one(torrent, &[(0, "model.bin")]),
        &slots,
    )
    .await;
    // The timer runs from the end of the check, and the session stop takes a second.
    assert!(run.elapsed >= SHORT, "{:?}", run.elapsed);
    assert!(
        run.elapsed < SHORT + Duration::from_secs(8),
        "{:?}",
        run.elapsed
    );
    assert!(run.progress.iter().any(|progress| matches!(
        progress.swarm.unwrap().phase,
        SwarmPhase::LookingForPeers { .. }
    )));
    assert_eq!(run.last().transferred_bytes, 0);
    // The slot is kept for the next run, and nothing was installed.
    assert_eq!(parts(destination.path()).len(), 1);
    assert!(tree(destination.path()).is_empty());
    run
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_no_peer_at_all_the_run_ends_with_no_peers_found() {
    let _serial = SERIAL.lock().await;
    let bytes = content(3, 40_000);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &bytes);
    let run = no_peers_run(&[], &bytes, &torrent).await;
    assert_eq!(run.no_peers(), NoPeersDetail::NoneFound);
    assert_eq!(
        run.error().to_string(),
        "no data from Pirate Face peers after 3 seconds (no peers found; listed seeders: 2); partial files were kept"
    );
    assert_eq!(run.last().swarm.unwrap().listed_seeders, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_refuses_connections_is_found_but_never_connected() {
    let _serial = SERIAL.lock().await;
    let bytes = content(4, 40_000);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &bytes);
    let refused = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let run = no_peers_run(&[refused], &bytes, &torrent).await;
    assert_eq!(run.no_peers(), NoPeersDetail::NoneConnected { found: 1 });
    assert!(
        run.error()
            .to_string()
            .contains("(found 1 peer but could not connect to any; listed seeders: 2)")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_peer_without_pieces_counts_as_connected_but_sends_no_data() {
    let _serial = SERIAL.lock().await;
    let bytes = content(5, 40_000);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &bytes);
    let seeder = Seeder::start(&torrent, Seeding::Empty).await;
    let run = no_peers_run(&[seeder.addr], &bytes, &torrent).await;
    assert_eq!(run.no_peers(), NoPeersDetail::NoneSentData { connected: 1 });
    assert!(
        run.error()
            .to_string()
            .contains("(connected to 1 peer, none sent data; listed seeders: 2)")
    );
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_pieces_do_not_hold_the_first_data_timer_open() {
    let _serial = SERIAL.lock().await;
    let bytes = content(6, 64 * 1024);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &bytes);
    let seeder = Seeder::start(&torrent, Seeding::Complete).await;
    seeder.corrupt(0, "model.bin");
    let run = no_peers_run(&[seeder.addr], &bytes, &torrent).await;
    assert!(matches!(run.no_peers(), NoPeersDetail::NoneSentData { .. }));
    let swarm = run.last().swarm.unwrap();
    assert!(swarm.fetched_bytes > 0, "{swarm:?}");
    assert!(swarm.peers_connected_max >= 1);
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_swarm_keeps_the_slot_and_a_new_seeder_finishes_it() {
    let _serial = SERIAL.lock().await;
    let bytes = content(7, 512 * 1024);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &bytes);
    let destination = private_directory();
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", &bytes)])
        .await
        .unwrap();
    let plan = one(&torrent, &[(0, "model.bin")]);

    let slow = Seeder::start(&torrent, Seeding::RateLimited(32 * 1024)).await;
    let verified = AtomicU64::new(0);
    let stalling = config(peers(&[slow.addr]), LONG, SHORT);
    let cancellation = DownloadCancellation::new();
    let transfer = swarm_run_with(&stalling, &plan, &slots, &cancellation, |progress| {
        verified.fetch_max(progress.transferred_bytes, Ordering::Relaxed);
    });
    let stop = async {
        assert!(
            eventually(LONG, || verified.load(Ordering::Relaxed) > 0).await,
            "no verified data"
        );
        slow.stop().await;
    };
    let (run, ()) = tokio::join!(transfer, stop);
    let SwarmError::Stalled {
        live,
        available,
        total,
        waited,
        ..
    } = *run.error()
    else {
        panic!("expected Stalled, got {}", run.error());
    };
    assert_eq!(live, 0);
    assert_eq!(waited, SHORT);
    assert_eq!(total, bytes.len() as u64);
    assert!(available > 0 && available < total, "{available}");
    assert_eq!(
        run.error().to_string(),
        format!(
            "the Pirate Face swarm sent no verified data for 3 seconds (0 peers, 0 seeders); {available} of {total} bytes are kept for the next download from Pirate Face"
        )
    );
    // The part holds what arrived; pieces extend it, nothing pads it out.
    let kept = parts(destination.path());
    assert_eq!(kept.len(), 1);
    assert!(kept[0] > 0 && kept[0] <= total, "{kept:?}");
    assert!(tree(destination.path()).is_empty());

    let fresh = Seeder::start(&torrent, Seeding::Complete).await;
    let summary = run_ok(&finishing(peers(&[fresh.addr])), &plan, &slots).await;
    assert_eq!(summary.published_files, 1);
    assert!(summary.transferred_bytes < bytes.len() as u64);
    assert!(summary.transferred_bytes > 0);
    assert_eq!(
        fs::read(destination.path().join("model.bin")).unwrap(),
        bytes
    );
    assert!(parts(destination.path()).is_empty());
    fresh.stop().await;
}

async fn run_ok(config: &SwarmConfig, plan: &MirrorPlan, slots: &SwarmSlots) -> SwarmSummary {
    swarm_run(config, plan, slots).await.summary()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_whose_file_fails_its_pin_is_rejected_and_never_planned_again() {
    let _serial = SERIAL.lock().await;
    let pinned = content(8, 64 * 1024);
    let served = content(9, 64 * 1024);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &served);
    let pins = [pin("model.bin", &pinned)];

    // The listing claims the pinned content; the torrent's pieces are another file.
    let mut site = Site::default();
    let infohash = site.serve(&torrent);
    site.listing(
        REPOSITORY,
        None,
        vec![
            ListingJson::new(
                REPOSITORY,
                vec![("model.bin", sha256_hex(&pinned))],
                Some(&infohash),
            )
            .answer(),
        ],
    );
    let fixture = SiteFixture::start(site).await;
    let request = |rejected| PlanRequest {
        repository: REPOSITORY,
        revision: "pinned-revision",
        pins: &pins,
        rejected,
    };
    let cancellation = DownloadCancellation::new();
    let none = BTreeSet::new();
    let mirror_plan = plan(
        &fixture.api,
        &mut LookupCache::default(),
        request(&none),
        &cancellation,
    )
    .await
    .unwrap();
    assert_eq!(mirror_plan.torrents[0].infohash, infohash);

    let seeder = Seeder::start(&torrent, Seeding::Complete).await;
    let destination = private_directory();
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", &pinned)])
        .await
        .unwrap();
    let run = swarm_run(&finishing(peers(&[seeder.addr])), &mirror_plan, &slots).await;
    match run.error() {
        SwarmError::Integrity {
            path,
            repository,
            infohash: rejected,
            cause,
            kept,
            unlisted,
        } => {
            assert_eq!(path, "model.bin");
            assert_eq!(repository, REPOSITORY);
            assert_eq!(rejected, &infohash);
            assert_eq!(*cause, IntegrityCause::DigestMismatch);
            assert_eq!(*kept, 0);
            assert_eq!(*unlisted, None);
        }
        other => panic!("expected Integrity, got {other}"),
    }
    assert_eq!(
        run.error().to_string(),
        format!(
            "model.bin from Pirate Face ({REPOSITORY}, torrent {infohash}) does not match the pinned SHA-256; the file was discarded and the torrent will not be used again"
        )
    );
    // The part file and its sidecar are gone, and nothing was installed.
    assert!(
        staging_names(destination.path())
            .iter()
            .all(
                |name| (!name.ends_with(".part") && !name.ends_with(".json"))
                    || name == "mirror-rejected.json"
            ),
        "{:?}",
        staging_names(destination.path())
    );
    assert!(tree(destination.path()).is_empty());
    let rejected = slots.rejected().await.unwrap();
    assert_eq!(rejected, BTreeSet::from([infohash.clone()]));
    drop(slots);

    // Another run into the same destination reads the list and plans around it.
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", &pinned)])
        .await
        .unwrap();
    let rejected = slots.rejected().await.unwrap();
    let result = plan(
        &fixture.api,
        &mut LookupCache::default(),
        request(&rejected),
        &cancellation,
    )
    .await;
    let Err(PlanError::NotMirrored { missing, .. }) = result else {
        panic!("expected NotMirrored, got {result:?}");
    };
    assert_eq!(
        missing[0].reason,
        MissingReason::Unusable("its torrent delivered content that did not match before".into())
    );
    seeder.stop().await;
}

#[test]
fn the_reject_list_keeps_the_newest_entries_and_ignores_an_unreadable_file() {
    let destination = private_directory();
    let cache = Cache::open(destination.path()).unwrap();
    let entry = |index: usize| RejectedTorrent {
        infohash: format!("{index:040x}"),
        repository: REPOSITORY.into(),
        path: format!("model-{index}.bin"),
        sha256: "a".repeat(64),
    };
    for index in 0..MAX_REJECTED + 44 {
        cache.reject(entry(index)).unwrap();
    }
    let rejected = cache.rejected().unwrap();
    assert_eq!(rejected.len(), MAX_REJECTED);
    assert_eq!(rejected[0], entry(44));
    assert_eq!(rejected[MAX_REJECTED - 1], entry(MAX_REJECTED + 43));

    // Rejecting a listed torrent again moves it to the newest end.
    cache.reject(entry(100)).unwrap();
    let rejected = cache.rejected().unwrap();
    assert_eq!(rejected.len(), MAX_REJECTED);
    assert_eq!(rejected[MAX_REJECTED - 1], entry(100));
    assert_eq!(
        rejected
            .iter()
            .filter(|known| **known == entry(100))
            .count(),
        1
    );

    let list = staging(destination.path()).join("mirror-rejected.json");
    fs::write(&list, b"{not json").unwrap();
    assert!(cache.rejected().unwrap().is_empty());
    fs::write(&list, br#"{"version":2,"rejected":[]}"#).unwrap();
    assert!(cache.rejected().unwrap().is_empty());
    cache.reject(entry(1)).unwrap();
    assert_eq!(cache.rejected().unwrap(), [entry(1)]);
}

// --- Complete slots and resumed downloads -----------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_complete_swarm_slot_publishes_with_no_peer_and_no_wait() {
    let _serial = SERIAL.lock().await;
    let bytes = content(10, 100_000);
    let torrent = TorrentBuilder::new(PIECE).file("weights/model.bin", &bytes);
    let destination = private_directory();
    let pinned = artifact("model.bin", &bytes);
    {
        // An earlier run wrote every byte and stopped before publishing.
        let cache = Arc::new(Cache::open(destination.path()).unwrap());
        let slot = cache.swarm_slot(&pinned).unwrap();
        slot.claim().unwrap();
        slot.file().write_all_at(&bytes, 0).unwrap();
    }
    let slots = SwarmSlots::open(destination.path(), vec![pinned])
        .await
        .unwrap();
    let run = swarm_run(
        &config(peers(&[]), Duration::from_secs(60), Duration::from_secs(60)),
        &one(&torrent, &[(0, "weights/model.bin")]),
        &slots,
    )
    .await;
    assert!(run.elapsed < Duration::from_secs(20), "{:?}", run.elapsed);
    let last = run.last();
    let summary = run.summary();
    assert_eq!(
        summary,
        SwarmSummary {
            published_files: 1,
            published_bytes: bytes.len() as u64,
            transferred_bytes: 0,
            fetched_bytes: 0,
        }
    );
    assert_eq!(last.verified_files, 1);
    assert_eq!(last.eta, Some(Duration::ZERO));
    assert_eq!(
        fs::read(destination.path().join("model.bin")).unwrap(),
        bytes
    );
    assert!(parts(destination.path()).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_complete_http_part_publishes_with_no_peer_and_no_wait() {
    let _serial = SERIAL.lock().await;
    let bytes: &'static [u8] = content(11, 100_000).leak();
    let prefix = 30_000;
    let server = Server::start(move |_| {
        Action::bytes(200, "application/octet-stream", &bytes[..prefix])
            .header("ETag", "\"v1\"")
            .framing(Framing::Truncated(bytes.len()))
    })
    .await;
    let destination = private_directory();
    let manifest = http_manifest("model.bin", &server.url("/model.bin"), bytes);
    assert!(
        http_downloader()
            .download(
                &manifest,
                destination.path(),
                &DownloadCancellation::new(),
                |_| {}
            )
            .await
            .is_err()
    );
    // A later HTTP transfer wrote the rest, and the process ended before the
    // file was hashed and published.
    let part = part_path(destination.path());
    let mut file = fs::OpenOptions::new().append(true).open(&part).unwrap();
    std::io::Write::write_all(&mut file, &bytes[prefix..]).unwrap();
    drop(file);
    assert_eq!(parts(destination.path()), [bytes.len() as u64]);

    let torrent = TorrentBuilder::new(PIECE).file("model.bin", bytes);
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", bytes)])
        .await
        .unwrap();
    let run = swarm_run(
        &config(peers(&[]), Duration::from_secs(60), Duration::from_secs(60)),
        &one(&torrent, &[(0, "model.bin")]),
        &slots,
    )
    .await;
    assert!(run.elapsed < Duration::from_secs(20), "{:?}", run.elapsed);
    let summary = run.summary();
    assert_eq!(summary.published_files, 1);
    assert_eq!(summary.transferred_bytes, 0);
    assert_eq!(
        fs::read(destination.path().join("model.bin")).unwrap(),
        bytes
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_http_prefix_hands_over_with_its_complete_pieces_reused() {
    let _serial = SERIAL.lock().await;
    let bytes: &'static [u8] = content(12, 512 * 1024).leak();
    let prefix = 200 * 1024;
    let server = Server::start(move |_| {
        Action::bytes(200, "application/octet-stream", &bytes[..prefix])
            .header("ETag", "\"v1\"")
            .framing(Framing::Truncated(bytes.len()))
    })
    .await;
    let destination = private_directory();
    let manifest = http_manifest("model.bin", &server.url("/model.bin"), bytes);
    assert!(
        http_downloader()
            .download(
                &manifest,
                destination.path(),
                &DownloadCancellation::new(),
                |_| {}
            )
            .await
            .is_err()
    );
    assert_eq!(parts(destination.path()), [prefix as u64]);

    let torrent = TorrentBuilder::new(PIECE).file("model.bin", bytes);
    let seeder = Seeder::start(&torrent, Seeding::Complete).await;
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", bytes)])
        .await
        .unwrap();
    let summary = run_ok(
        &finishing(peers(&[seeder.addr])),
        &one(&torrent, &[(0, "model.bin")]),
        &slots,
    )
    .await;
    // The prefix's twelve whole pieces are reused; only the rest is fetched.
    let reused = (prefix as u64 / PIECE) * PIECE;
    assert_eq!(summary.transferred_bytes, bytes.len() as u64 - reused);
    assert_eq!(
        fs::read(destination.path().join("model.bin")).unwrap(),
        bytes
    );
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swarm_run_that_fetches_nothing_leaves_an_http_prefix_resumable() {
    let _serial = SERIAL.lock().await;
    let bytes: &'static [u8] = content(35, 512 * 1024).leak();
    let prefix = 200 * 1024;
    let server = Server::start(move |request| {
        if request.header("range").is_none() {
            Action::bytes(200, "application/octet-stream", &bytes[..prefix])
                .header("ETag", "\"v1\"")
                .framing(Framing::Truncated(bytes.len()))
        } else {
            Action::bytes(206, "application/octet-stream", &bytes[prefix..])
                .header("ETag", "\"v1\"")
                .header(
                    "Content-Range",
                    &format!("bytes {prefix}-{}/{}", bytes.len() - 1, bytes.len()),
                )
        }
    })
    .await;
    let destination = private_directory();
    let manifest = http_manifest("model.bin", &server.url("/model.bin"), bytes);
    assert!(
        http_downloader()
            .download(
                &manifest,
                destination.path(),
                &DownloadCancellation::new(),
                |_| {}
            )
            .await
            .is_err()
    );
    let sidecar = || {
        let found: Vec<String> = staging_names(destination.path())
            .iter()
            .filter(|name| name.ends_with(".json"))
            .map(|name| fs::read_to_string(staging(destination.path()).join(name)).unwrap())
            .collect();
        assert_eq!(found.len(), 1);
        found.into_iter().next().unwrap()
    };
    let http_record = sidecar();
    assert_eq!(parts(destination.path()), [prefix as u64]);

    // Hugging Face failed, and the swarm has no peers.
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", bytes);
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", bytes)])
        .await
        .unwrap();
    let run = swarm_run(
        &impatient(peers(&[])),
        &one(&torrent, &[(0, "model.bin")]),
        &slots,
    )
    .await;
    assert_eq!(run.no_peers(), NoPeersDetail::NoneFound);
    // The initial check saw the prefix's pieces, but nothing was written.
    assert!(run.last().available_bytes >= (prefix as u64 / PIECE) * PIECE);
    drop(slots);
    assert_eq!(parts(destination.path()), [prefix as u64]);
    assert_eq!(sidecar(), http_record);

    // Hugging Face is back: the next run resumes the prefix over HTTP.
    let summary = http_downloader()
        .download(
            &manifest,
            destination.path(),
            &DownloadCancellation::new(),
            |_| {},
        )
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].header("range"),
        Some(format!("bytes={prefix}-").as_str())
    );
    assert_eq!(summary.transferred_bytes, (bytes.len() - prefix) as u64);
    assert_eq!(
        fs::read(destination.path().join("model.bin")).unwrap(),
        bytes
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_swarm_partial_survives_an_unreachable_hugging_face_and_resumes() {
    let _serial = SERIAL.lock().await;
    let bytes = content(13, 512 * 1024);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &bytes);
    let destination = private_directory();
    let plan = one(&torrent, &[(0, "model.bin")]);
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", &bytes)])
        .await
        .unwrap();
    let slow = Seeder::start(&torrent, Seeding::RateLimited(32 * 1024)).await;
    let cancellation = DownloadCancellation::new();
    let run = swarm_run_with(
        &finishing(peers(&[slow.addr])),
        &plan,
        &slots,
        &cancellation,
        |progress| {
            if progress.transferred_bytes > 0 {
                cancellation.cancel();
            }
        },
    )
    .await;
    assert!(matches!(run.error(), SwarmError::Cancelled));
    slow.stop().await;
    drop(slots);
    let part = || fs::read(part_path(destination.path())).unwrap();
    let partial = part();
    assert!(!partial.is_empty() && partial.len() <= bytes.len());

    // Hugging Face cannot be reached: the swarm slot is left as it was.
    let refused = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let manifest = http_manifest("model.bin", &format!("http://{refused}/model.bin"), &bytes);
    assert!(
        http_downloader()
            .download(
                &manifest,
                destination.path(),
                &DownloadCancellation::new(),
                |_| {}
            )
            .await
            .is_err()
    );
    assert_eq!(part(), partial);

    let fresh = Seeder::start(&torrent, Seeding::Complete).await;
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", &bytes)])
        .await
        .unwrap();
    let summary = run_ok(&finishing(peers(&[fresh.addr])), &plan, &slots).await;
    assert!(summary.transferred_bytes > 0);
    assert!(summary.transferred_bytes < bytes.len() as u64);
    assert_eq!(
        fs::read(destination.path().join("model.bin")).unwrap(),
        bytes
    );
    fresh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reachable_hugging_face_replaces_a_swarm_partial_from_the_start() {
    let _serial = SERIAL.lock().await;
    let bytes: &'static [u8] = content(14, 100_000).leak();
    let destination = private_directory();
    let pinned = artifact("model.bin", bytes);
    {
        let cache = Arc::new(Cache::open(destination.path()).unwrap());
        let slot = cache.swarm_slot(&pinned).unwrap();
        slot.claim().unwrap();
        slot.file().write_all_at(&bytes[..40_000], 0).unwrap();
    }
    let server = Server::start(move |_| {
        Action::bytes(200, "application/octet-stream", bytes).header("ETag", "\"v1\"")
    })
    .await;
    let manifest = http_manifest("model.bin", &server.url("/model.bin"), bytes);
    http_downloader()
        .download(
            &manifest,
            destination.path(),
            &DownloadCancellation::new(),
            |_| {},
        )
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("range"), None);
    assert_eq!(
        fs::read(destination.path().join("model.bin")).unwrap(),
        bytes
    );
    assert!(parts(destination.path()).is_empty());
}

// --- Storage in a live session --------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_middle_file_alone_completes_with_no_foreign_writes() {
    let _serial = SERIAL.lock().await;
    let (first, middle, last) = (content(15, 20_000), content(16, 40_000), content(17, 700));
    let torrent = TorrentBuilder::new(PIECE)
        .file("weights/a.bin", &first)
        .file("weights/b.bin", &middle)
        .file("README.md", &last);
    assert!(torrent.entries().iter().any(|entry| entry.attr.is_some()));
    let seeder = Seeder::start(&torrent, Seeding::Complete).await;
    // The middle file has three pieces. The gate passes one and holds the
    // rest, so the slot is claimed and cannot be published until the test
    // has seen its sidecar.
    let gate = PieceGate::start(seeder.addr, 1).await;
    let destination = private_directory();
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model/b.bin", &middle)])
        .await
        .unwrap();
    // Record every name staging holds while the transfer runs.
    let done = std::sync::atomic::AtomicBool::new(false);
    let config = finishing(peers(&[gate.addr]));
    let plan = one(&torrent, &[(0, "weights/b.bin")]);
    let transfer = async {
        let run = swarm_run(&config, &plan, &slots).await;
        done.store(true, Ordering::Relaxed);
        run
    };
    let watch = async {
        let mut during = BTreeSet::new();
        let mut held = None;
        while !done.load(Ordering::Relaxed) {
            let names = staging_names(destination.path());
            if held.is_none() && names.iter().any(|name| name.ends_with(".json")) {
                held = Some((names.clone(), tree(destination.path())));
                gate.release();
            }
            during.extend(names);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        (during, held)
    };
    let (run, (during, held)) = tokio::join!(transfer, watch);
    let summary = run.summary();
    // While the gate held the transfer, staging had the lock, the slot and
    // its sidecar, and nothing was published.
    let (held, tree_held) = held.expect("the sidecar never appeared while the gate held");
    let count = |names: &BTreeSet<String>, suffix: &str| {
        names.iter().filter(|name| name.ends_with(suffix)).count()
    };
    assert_eq!(
        (held.len(), count(&held, ".part"), count(&held, ".json")),
        (3, 1, 1),
        "{held:?}"
    );
    assert!(held.contains("lock"), "{held:?}");
    assert_eq!(tree_held, ["model"]);
    assert_eq!(summary.published_files, 1);
    assert_eq!(
        fs::read(destination.path().join("model/b.bin")).unwrap(),
        middle
    );
    // Only the selected file's slot ever existed: no pad, neighbour or
    // torrent-named file, in staging or anywhere else. Sidecars are written
    // through a temporary file.
    assert_eq!(
        (count(&during, ".part"), count(&during, ".json")),
        (1, 1),
        "{during:?}"
    );
    assert!(
        during.iter().all(|name| name == "lock"
            || name.ends_with(".part")
            || name.ends_with(".json")
            || name.ends_with(".tmp")),
        "{during:?}"
    );
    assert_eq!(tree(destination.path()), ["model", "model/b.bin"]);
    assert_eq!(
        staging_names(destination.path()),
        BTreeSet::from(["lock".to_owned()])
    );
    drop(gate);
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pausing_after_a_publish_keeps_the_published_file_sealed() {
    let _serial = SERIAL.lock().await;
    let first = content(18, 32 * 1024);
    let second = content(19, 384 * 1024);
    let torrent = TorrentBuilder::new(PIECE)
        .file("first.bin", &first)
        .file("second.bin", &second);
    let seeder = Seeder::start(&torrent, Seeding::RateLimited(64 * 1024)).await;
    let destination = private_directory();
    let slots = SwarmSlots::open(
        destination.path(),
        vec![
            artifact("first.bin", &first),
            artifact("second.bin", &second),
        ],
    )
    .await
    .unwrap();
    let probe = SessionProbe::default();
    let network = LoopbackNetwork {
        peers: vec![seeder.addr],
        on_session: probe.hook(),
        ..LoopbackNetwork::default()
    };
    let plan = one(&torrent, &[(0, "first.bin"), (1, "second.bin")]);
    let published = destination.path().join("first.bin");
    let config = finishing(network);
    let transfer = swarm_run(&config, &plan, &slots);
    let pause = async {
        assert!(eventually(LONG, || published.exists()).await);
        let before = fs::metadata(&published).unwrap();
        let second_done = destination.path().join("second.bin").exists();
        let session = probe.session().expect("session");
        let handle = session
            .with_torrents(|torrents| torrents.map(|(_, handle)| Arc::clone(handle)).next())
            .expect("torrent");
        // Pausing replaces the storage through take(); resuming goes live again.
        session.pause(&handle).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        session.unpause(&handle).await.unwrap();
        (before, second_done)
    };
    let (run, (before, second_done)) = tokio::join!(transfer, pause);
    assert!(!second_done, "the second file finished before the pause");
    let summary = run.summary();
    assert_eq!(summary.published_files, 2);
    let after = fs::metadata(&published).unwrap();
    assert_eq!(
        (after.ino(), after.mtime(), after.mtime_nsec()),
        (before.ino(), before.mtime(), before.mtime_nsec())
    );
    assert_eq!(fs::read(&published).unwrap(), first);
    assert_eq!(
        fs::read(destination.path().join("second.bin")).unwrap(),
        second
    );
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_refused_in_a_live_session_rejects_the_torrent_and_keeps_its_published_file() {
    let _serial = SERIAL.lock().await;
    let first = content(32, 32 * 1024);
    let second = content(33, 384 * 1024);
    let torrent = TorrentBuilder::new(PIECE)
        .file("first.bin", &first)
        .file("second.bin", &second);
    let seeder = Seeder::start(&torrent, Seeding::RateLimited(64 * 1024)).await;
    let destination = private_directory();
    let slots = SwarmSlots::open(
        destination.path(),
        vec![
            artifact("first.bin", &first),
            artifact("second.bin", &second),
        ],
    )
    .await
    .unwrap();
    let probe = SessionProbe::default();
    let storage: Arc<Mutex<Option<Arc<PinnedShared>>>> = Arc::default();
    let on_torrent: TorrentHook = {
        let storage = Arc::clone(&storage);
        Arc::new(move |_: &str, shared: &Arc<PinnedShared>| {
            *storage.lock().unwrap() = Some(Arc::clone(shared));
        })
    };
    let network = LoopbackNetwork {
        peers: vec![seeder.addr],
        on_session: probe.hook(),
        on_torrent: Some(on_torrent),
        ..LoopbackNetwork::default()
    };
    let plan = one(&torrent, &[(0, "first.bin"), (1, "second.bin")]);
    let second_file = plan.torrents[0].files[1].1;
    let published = destination.path().join("first.bin");
    let config = finishing(network);
    let transfer = swarm_run(&config, &plan, &slots);
    let seal = async {
        assert!(eventually(LONG, || published.exists()).await);
        // As if the second file were already verified: its next piece write
        // is refused and gives up on the torrent.
        let shared = storage.lock().unwrap().clone().expect("storage");
        shared.seal(second_file);
        destination.path().join("second.bin").exists()
    };
    let (run, second_done) = tokio::join!(transfer, seal);
    assert!(!second_done, "the second file finished before the seal");
    let infohash = torrent.infohash();
    match run.error() {
        SwarmError::Integrity {
            path,
            infohash: rejected,
            cause,
            kept,
            unlisted,
            ..
        } => {
            assert_eq!(path, "second.bin");
            assert_eq!(rejected, &infohash);
            assert_eq!(
                *cause,
                IntegrityCause::Storage(StorageAbort::WroteVerifiedFile)
            );
            assert_eq!(*kept, 1);
            assert_eq!(*unlisted, None);
        }
        other => panic!("expected Integrity, got {other}"),
    }
    assert_eq!(
        run.error().to_string(),
        format!(
            "Pirate Face torrent {infohash} ({REPOSITORY}) was dropped: torrent wrote to a verified file; 1 verified file from it was kept and the torrent will not be used again"
        )
    );
    assert_eq!(fs::read(&published).unwrap(), first);
    assert!(!destination.path().join("second.bin").exists());
    assert_eq!(
        slots.rejected().await.unwrap(),
        BTreeSet::from([infohash.clone()])
    );
    let session = probe.session().expect("session");
    assert_eq!(session.with_torrents(|torrents| torrents.count()), 0);
    assert!(eventually(Duration::from_secs(5), || seeder.live_peers() == 0).await);
    seeder.stop().await;
}

// --- No seeding after download ----------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_torrent_stops_serving_when_its_files_publish_and_the_listener_closes() {
    let _serial = SERIAL.lock().await;
    let small = content(20, 32 * 1024);
    let large = content(21, 384 * 1024);
    let mut first = TorrentBuilder::new(PIECE).file("small.bin", &small);
    first.name = "first".into();
    let mut second = TorrentBuilder::new(PIECE).file("large.bin", &large);
    second.name = "second".into();
    let quick = Seeder::start(&first, Seeding::Complete).await;
    let slow = Seeder::start(&second, Seeding::RateLimited(64 * 1024)).await;
    let destination = private_directory();
    let slots = SwarmSlots::open(
        destination.path(),
        vec![artifact("small.bin", &small), artifact("large.bin", &large)],
    )
    .await
    .unwrap();
    let probe = SessionProbe::default();
    let network = LoopbackNetwork {
        peers_for: [
            (first.infohash(), vec![quick.addr]),
            (second.infohash(), vec![slow.addr]),
        ]
        .into(),
        on_session: probe.hook(),
        ..LoopbackNetwork::default()
    };
    let plan = MirrorPlan {
        torrents: vec![
            planned(&first, &[(0, "small.bin")]),
            planned(&second, &[(1, "large.bin")]),
        ],
    };
    let config = finishing(network);
    let transfer = swarm_run(&config, &plan, &slots);
    let watch = async {
        assert!(eventually(LONG, || destination.path().join("small.bin").exists()).await);
        let listen = probe
            .session()
            .expect("session")
            .listen_addr()
            .expect("listener");
        let disconnected = eventually(Duration::from_secs(5), || quick.live_peers() == 0).await;
        let second_running =
            !destination.path().join("large.bin").exists() && slow.live_peers() >= 1;
        (listen, disconnected, second_running)
    };
    let (run, (listen, disconnected, second_running)) = tokio::join!(transfer, watch);
    assert!(disconnected, "the first seeder still sees the peer");
    assert!(
        second_running,
        "the second torrent was not still downloading"
    );
    assert_eq!(run.summary().published_files, 2);

    let closed = eventually(Duration::from_secs(5), || {
        std::net::TcpStream::connect_timeout(&listen, Duration::from_millis(200)).is_err()
            && quick.live_peers() == 0
            && slow.live_peers() == 0
    })
    .await;
    assert!(
        closed,
        "the listener or a peer connection outlived the transfer"
    );
    quick.stop().await;
    slow.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_transfer_stops_listening_and_serving_at_once() {
    let _serial = SERIAL.lock().await;
    let bytes = content(34, 512 * 1024);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &bytes);
    let slow = Seeder::start(&torrent, Seeding::RateLimited(32 * 1024)).await;
    let destination = private_directory();
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", &bytes)])
        .await
        .unwrap();
    let probe = SessionProbe::default();
    let network = LoopbackNetwork {
        peers: vec![slow.addr],
        on_session: probe.hook(),
        ..LoopbackNetwork::default()
    };
    let config = finishing(network);
    let plan = one(&torrent, &[(0, "model.bin")]);
    let cancellation = DownloadCancellation::new();
    let verified = AtomicU64::new(0);
    let transfer = transfer_with(&config, &plan, &slots, &cancellation, |progress| {
        verified.fetch_max(progress.transferred_bytes, Ordering::Relaxed);
    });
    // The caller stops polling mid-transfer, as `select!`, a timeout or an
    // aborted task would: no cancellation and no shutdown run.
    tokio::select! {
        result = transfer => panic!("the transfer ended first: {result:?}"),
        arrived = eventually(LONG, || verified.load(Ordering::Relaxed) > 0) => {
            assert!(arrived, "no verified data");
        }
    }
    assert!(!cancellation.is_cancelled());
    let session = probe.session().expect("session");
    let listen = session.listen_addr().expect("listener");
    let stopped = eventually(Duration::from_secs(5), || {
        std::net::TcpStream::connect_timeout(&listen, Duration::from_millis(200)).is_err()
            && slow.live_peers() == 0
    })
    .await;
    assert!(
        stopped,
        "the listener or the peer connection outlived the dropped transfer"
    );
    drop(session);
    slow.stop().await;
}

// --- TLS providers ----------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_https_announce_fails_on_the_certificate_without_a_panic() {
    let _serial = SERIAL.lock().await;
    let tls = UntrustedTls::start();
    let bytes = content(22, 40_000);
    let torrent = TorrentBuilder::new(PIECE)
        .file("model.bin", &bytes)
        .trackers(&[format!("https://{}/announce", tls.addr).as_str()]);
    let destination = private_directory();
    let slots = SwarmSlots::open(destination.path(), vec![artifact("model.bin", &bytes)])
        .await
        .unwrap();
    let network = LoopbackNetwork {
        trackers: true,
        ..LoopbackNetwork::default()
    };
    let run = swarm_run(
        &impatient(network),
        &one(&torrent, &[(0, "model.bin")]),
        &slots,
    )
    .await;
    assert_eq!(run.no_peers(), NoPeersDetail::NoneFound);
    assert!(tls.connections() >= 1);
    let errors = tls.errors();
    // The fixture answered the ClientHello with its certificate, and the
    // client refused it.
    assert!(
        errors
            .iter()
            .any(|error| error.contains("received fatal alert")),
        "{errors:?}"
    );
}

// --- Isolation ---------------------------------------------------------------

/// Run by the test below in a child process whose home, cache, config, data
/// and temporary directories are empty: one loopback transfer with the
/// in-memory DHT on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run in a child process by a_swarm_session_writes_nothing_outside_the_destination"]
async fn isolation_child() {
    let Some(work) = std::env::var_os(CHILD_MARKER) else {
        return;
    };
    let work = PathBuf::from(work);
    let (seed, destination) = (work.join("seed"), work.join("destination"));
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(&seed).unwrap();
    builder.create(&destination).unwrap();
    let bytes = content(23, 200 * 1024);
    let torrent = TorrentBuilder::new(PIECE).file("model.bin", &bytes);
    let seeder = Seeder::serving_in(&seed, &[&torrent], Seeding::Complete).await;
    let slots = SwarmSlots::open(&destination, vec![artifact("model.bin", &bytes)])
        .await
        .unwrap();
    let network = LoopbackNetwork {
        peers: vec![seeder.addr],
        dht_bootstrap: Some(vec!["127.0.0.1:9".into()]),
        ..LoopbackNetwork::default()
    };
    let summary = run_ok(
        &finishing(network),
        &one(&torrent, &[(0, "model.bin")]),
        &slots,
    )
    .await;
    assert_eq!(summary.published_files, 1);
    seeder.stop().await;
    assert_eq!(fs::read(destination.join("model.bin")).unwrap(), bytes);
}

#[test]
fn a_swarm_session_writes_nothing_outside_the_destination() {
    let _serial = SERIAL.blocking_lock();
    let root = tempfile::tempdir().unwrap();
    let directory = |name: &str| {
        let path = root.path().join(name);
        fs::create_dir(&path).unwrap();
        path
    };
    let isolated = [
        ("HOME", directory("home")),
        ("XDG_CACHE_HOME", directory("cache")),
        ("XDG_CONFIG_HOME", directory("config")),
        ("XDG_DATA_HOME", directory("data")),
        ("TMPDIR", directory("tmp")),
    ];
    let work = directory("work");
    let child = |arguments: &[&str]| {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(arguments)
            .env(CHILD_MARKER, &work)
            .envs(isolated.iter().map(|(name, path)| (name, path)))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    };
    let contents = || {
        isolated
            .iter()
            .map(|(name, path)| (*name, files_under(path)))
            .collect::<Vec<_>>()
    };
    // Starting the binary without running a test shows what the platform
    // itself leaves: an x86_64 emulator, for one, keeps a cache under HOME.
    child(&["--list"]);
    let baseline = contents();
    let stdout = child(&[
        "--exact",
        "mirror::tests::swarm::isolation_child",
        "--ignored",
        "--test-threads=1",
    ]);
    assert!(stdout.contains("1 passed"), "{stdout}");
    assert!(work.join("destination/model.bin").exists());
    assert_eq!(contents(), baseline);
}

/// Every path under `root`, relative and sorted.
fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path.clone());
            }
            found.push(path.strip_prefix(root).unwrap().to_path_buf());
        }
    }
    found.sort();
    found
}

#[test]
fn storage_abort_messages_name_the_cause() {
    let infohash = "ab".repeat(20);
    let message = |cause, kept, unlisted: Option<&str>| {
        SwarmError::Integrity {
            path: "model.bin".into(),
            repository: REPOSITORY.into(),
            infohash: infohash.clone(),
            cause,
            kept,
            unlisted: unlisted.map(str::to_owned),
        }
        .to_string()
    };
    assert_eq!(
        message(
            IntegrityCause::Storage(StorageAbort::WroteOutsidePins),
            0,
            None
        ),
        format!(
            "Pirate Face torrent {infohash} ({REPOSITORY}) was dropped: torrent wrote outside its pinned files; nothing was installed from it and the torrent will not be used again"
        )
    );
    // Files of the torrent verified earlier in the run stay installed.
    assert_eq!(
        message(
            IntegrityCause::Storage(StorageAbort::WroteVerifiedFile),
            2,
            None
        ),
        format!(
            "Pirate Face torrent {infohash} ({REPOSITORY}) was dropped: torrent wrote to a verified file; 2 verified files from it were kept and the torrent will not be used again"
        )
    );
    assert_eq!(
        message(IntegrityCause::DigestMismatch, 1, None),
        format!(
            "model.bin from Pirate Face ({REPOSITORY}, torrent {infohash}) does not match the pinned SHA-256; the file was discarded, 1 verified file from that torrent was kept and the torrent will not be used again"
        )
    );
    // A reject list that could not be written promises nothing.
    assert_eq!(
        message(
            IntegrityCause::Storage(StorageAbort::WrotePastEnd),
            0,
            Some("No space left on device")
        ),
        format!(
            "Pirate Face torrent {infohash} ({REPOSITORY}) was dropped: torrent wrote past the end of a pinned file; nothing was installed from it; the torrent could not be added to the reject list, so a later download may try it again: No space left on device"
        )
    );
    assert_eq!(
        message(IntegrityCause::DigestMismatch, 0, Some("denied")),
        format!(
            "model.bin from Pirate Face ({REPOSITORY}, torrent {infohash}) does not match the pinned SHA-256; the file was discarded; the torrent could not be added to the reject list, so a later download may try it again: denied"
        )
    );
}

#[tokio::test]
async fn pins_that_would_share_a_partial_slot_are_refused() {
    let destination = private_directory();
    let (one, other) = (content(30, 100), content(31, 100));
    let colliding = [
        vec![artifact("model.bin", &one), artifact("model.bin", &other)],
        vec![artifact("Model.bin", &one), artifact("model.bin", &other)],
        vec![artifact("weights", &one), artifact("weights/a.bin", &other)],
    ];
    for pins in colliding.clone() {
        let error = SwarmSlots::open(destination.path(), pins)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                DownloadError::InvalidManifest("colliding artifact paths")
            ),
            "{error}"
        );
    }
    let cache = Arc::new(Cache::open(destination.path()).unwrap());
    for pins in colliding {
        assert!(SwarmSlots::with_cache(Arc::clone(&cache), pins).is_err());
    }
    let distinct = vec![
        artifact("a/model.bin", &one),
        artifact("b/model.bin", &other),
    ];
    let slots = SwarmSlots::with_cache(cache, distinct).unwrap();
    let paths: Vec<&str> = slots.pins().iter().map(Artifact::path).collect();
    assert_eq!(paths, ["a/model.bin", "b/model.bin"]);
}
