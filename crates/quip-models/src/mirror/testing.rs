//! Loopback fixtures for the Pirate Face fallback: a small bencoder and
//! torrent builder (F3), a scripted Pirate Face site (F2), an in-process
//! BitTorrent seeder (F4), and [`fetch_model_on`], which runs
//! [`super::fetch_model`] against them. The mirror's own tests use them, and
//! other crates' tests reach them through the `test-fixtures` feature, which
//! no release build enables.

use super::{
    NoticeDecision, SwarmNotice,
    api::PirateFace,
    fetch::{FetchError, FetchNetwork, FetchOptions, FetchSummary, FetchUpdate, fetch_with},
    plan::Pin,
    swarm::{LoopbackNetwork, SwarmConfig, SwarmNetwork},
};
use crate::{
    catalog::PinnedArtifact,
    download::{ArtifactManifest, DownloadCancellation, Network},
    test_http::{Action, Framing, Recorded, Server},
};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Where a test fetch finds Pirate Face and the swarm. Hugging Face is
/// whatever loopback URLs the manifest names.
#[derive(Clone, Debug)]
pub struct LoopbackMirror {
    /// The origin of a scripted site, such as [`SiteFixture::url`].
    pub site: String,
    /// Seeders given to every torrent directly: the swarm runs with no DHT,
    /// no trackers and no peer blocklist, and listens on 127.0.0.1.
    pub peers: Vec<SocketAddr>,
    /// How long the swarm waits for the first verified byte.
    pub first_data: Duration,
    /// How long it waits for a new verified byte after that.
    pub stall: Duration,
    /// Counts the swarm sessions fetches through this mirror created.
    pub sessions: Arc<AtomicUsize>,
}

impl LoopbackMirror {
    pub fn new(site: &SiteFixture, peers: &[SocketAddr], first_data: Duration) -> Self {
        Self {
            site: site.url(),
            peers: peers.to_vec(),
            first_data,
            stall: Duration::from_secs(30),
            sessions: Arc::default(),
        }
    }

    /// Swarm sessions created so far.
    pub fn sessions(&self) -> usize {
        self.sessions.load(Ordering::SeqCst)
    }
}

/// [`super::fetch_model`] with the Pirate Face site and the swarm of
/// `mirror`. The Hugging Face phase is the production one.
pub async fn fetch_model_on<G>(
    mirror: &LoopbackMirror,
    manifest: &ArtifactManifest,
    source: &PinnedArtifact,
    destination: &Path,
    options: FetchOptions<G>,
    cancellation: &DownloadCancellation,
    on_update: impl FnMut(FetchUpdate),
) -> Result<FetchSummary, FetchError>
where
    G: AsyncFnMut(&SwarmNotice) -> NoticeDecision,
{
    let sessions = Arc::clone(&mirror.sessions);
    let network = FetchNetwork {
        http: Network::system(),
        mirror: Some(PirateFace::for_tests(&mirror.site)),
        swarm: SwarmConfig {
            first_data: mirror.first_data,
            stall: mirror.stall,
            tick: Duration::from_millis(100),
            network: SwarmNetwork::Loopback(LoopbackNetwork {
                peers: mirror.peers.clone(),
                on_session: Some(Arc::new(move |_| {
                    sessions.fetch_add(1, Ordering::SeqCst);
                })),
                ..LoopbackNetwork::default()
            }),
        },
    };
    fetch_with(
        &network,
        manifest,
        source,
        destination,
        options,
        cancellation,
        on_update,
    )
    .await
}

pub const KIB: u64 = 1024;

/// A bencode value for building test input.
#[derive(Clone, Debug)]
pub enum B {
    I(i64),
    S(Vec<u8>),
    L(Vec<B>),
    /// Entries are written in the given order, so tests can write unsorted
    /// or repeated keys on purpose. [`dict`] sorts.
    D(Vec<(Vec<u8>, B)>),
}

pub fn s(text: &str) -> B {
    B::S(text.as_bytes().to_vec())
}

pub fn dict(entries: Vec<(&str, B)>) -> B {
    let mut entries: Vec<(Vec<u8>, B)> = entries
        .into_iter()
        .map(|(key, value)| (key.as_bytes().to_vec(), value))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    B::D(entries)
}

pub fn encode(value: &B) -> Vec<u8> {
    let mut out = Vec::new();
    write(value, &mut out);
    out
}

fn write(value: &B, out: &mut Vec<u8>) {
    match value {
        B::I(number) => out.extend_from_slice(format!("i{number}e").as_bytes()),
        B::S(bytes) => super::bencode::put_bytes(out, bytes),
        B::L(items) => {
            out.push(b'l');
            items.iter().for_each(|item| write(item, out));
            out.push(b'e');
        }
        B::D(entries) => {
            out.push(b'd');
            for (key, value) in entries {
                super::bencode::put_bytes(out, key);
                write(value, out);
            }
            out.push(b'e');
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub fn sha1_hex(bytes: &[u8]) -> String {
    hex(&Sha1::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Deterministic content of `size` bytes.
pub fn content(seed: u8, size: usize) -> Vec<u8> {
    (0..size)
        .map(|index| {
            (index as u32)
                .wrapping_mul(31)
                .wrapping_add(u32::from(seed) * 7) as u8
        })
        .collect()
}

pub fn pin(path: &str, bytes: &[u8]) -> Pin {
    Pin {
        path: path.into(),
        size: bytes.len() as u64,
        sha256: sha256_hex(bytes),
    }
}

/// One entry of a generated file list.
#[derive(Clone, Debug)]
pub struct Entry {
    pub path: Vec<String>,
    pub data: Vec<u8>,
    pub attr: Option<String>,
    pub symlink: bool,
}

/// Builds v1 metainfo from in-memory files (F3).
#[derive(Clone, Debug)]
pub struct TorrentBuilder {
    pub piece_length: u64,
    pub name: String,
    pub files: Vec<Entry>,
    pub aligned: bool,
    pub single: bool,
    pub hybrid: bool,
    pub trackers: Vec<String>,
}

impl TorrentBuilder {
    pub fn new(piece_length: u64) -> Self {
        Self {
            piece_length,
            name: "fixture".into(),
            files: Vec::new(),
            aligned: true,
            single: false,
            hybrid: false,
            trackers: vec!["udp://tracker.pirateface.co:6969/announce".into()],
        }
    }

    pub fn file(mut self, path: &str, data: &[u8]) -> Self {
        self.files.push(Entry {
            path: path.split('/').map(str::to_owned).collect(),
            data: data.to_vec(),
            attr: None,
            symlink: false,
        });
        self
    }

    pub fn unaligned(mut self) -> Self {
        self.aligned = false;
        self
    }

    pub fn single(mut self, name: &str, data: &[u8]) -> Self {
        self.single = true;
        self.name = name.into();
        self.files = vec![Entry {
            path: vec![name.into()],
            data: data.to_vec(),
            attr: None,
            symlink: false,
        }];
        self
    }

    pub fn hybrid(mut self) -> Self {
        self.hybrid = true;
        self
    }

    pub fn trackers(mut self, trackers: &[&str]) -> Self {
        self.trackers = trackers
            .iter()
            .map(|tracker| (*tracker).to_owned())
            .collect();
        self
    }

    /// The file list as written, pads included.
    pub fn entries(&self) -> Vec<Entry> {
        let mut entries = Vec::new();
        let count = self.files.len();
        for (index, file) in self.files.iter().enumerate() {
            entries.push(file.clone());
            let remainder = file.data.len() as u64 % self.piece_length;
            if self.aligned && remainder != 0 && index + 1 < count {
                let pad = self.piece_length - remainder;
                entries.push(Entry {
                    path: vec![".pad".into(), pad.to_string()],
                    data: vec![0; pad as usize],
                    attr: Some("p".into()),
                    symlink: false,
                });
            }
        }
        entries
    }

    pub fn pieces(&self, entries: &[Entry]) -> Vec<u8> {
        let data: Vec<u8> = entries
            .iter()
            .flat_map(|entry| entry.data.clone())
            .collect();
        data.chunks(self.piece_length as usize)
            .flat_map(|piece| Sha1::digest(piece).to_vec())
            .collect()
    }

    pub fn info_entries(&self, entries: &[Entry]) -> Vec<(&'static str, B)> {
        let mut info = vec![
            ("name", s(&self.name)),
            ("piece length", B::I(self.piece_length as i64)),
            ("pieces", B::S(self.pieces(entries))),
        ];
        if self.single {
            info.push(("length", B::I(entries[0].data.len() as i64)));
        } else {
            let list = entries
                .iter()
                .map(|entry| {
                    let mut fields = vec![
                        ("length", B::I(entry.data.len() as i64)),
                        (
                            "path",
                            B::L(entry.path.iter().map(|part| s(part)).collect()),
                        ),
                    ];
                    if let Some(attr) = &entry.attr {
                        fields.push(("attr", s(attr)));
                    }
                    if entry.symlink {
                        fields.push(("symlink path", B::L(vec![s("target")])));
                    }
                    dict(fields)
                })
                .collect();
            info.push(("files", B::L(list)));
        }
        if self.hybrid {
            info.push(("meta version", B::I(2)));
            info.push((
                "file tree",
                dict(vec![(
                    "weights",
                    dict(vec![(
                        "",
                        dict(vec![
                            ("length", B::I(1)),
                            ("pieces root", B::S(vec![7; 32])),
                        ]),
                    )]),
                )]),
            ));
        }
        info
    }

    pub fn info(&self) -> B {
        dict(self.info_entries(&self.entries()))
    }

    pub fn with_info(&self, info: B) -> Vec<u8> {
        let mut outer = vec![
            ("info", info),
            ("comment", s("generated")),
            ("created by", s("fixture")),
            (
                "url-list",
                B::L(vec![s("https://pirateface.co/api/ws/fixture/")]),
            ),
        ];
        if let Some(first) = self.trackers.first() {
            outer.push(("announce", s(first)));
            outer.push((
                "announce-list",
                B::L(
                    self.trackers
                        .iter()
                        .map(|tracker| B::L(vec![s(tracker)]))
                        .collect(),
                ),
            ));
        }
        if self.hybrid {
            outer.push(("piece layers", dict(vec![])));
        }
        encode(&dict(outer))
    }

    pub fn build(&self) -> Vec<u8> {
        self.with_info(self.info())
    }

    pub fn infohash(&self) -> String {
        sha1_hex(&encode(&self.info()))
    }
}

/// How the scripted site answers one request.
#[derive(Clone, Debug)]
pub enum Answer {
    Json(u16, String),
    Html(u16),
    Status(u16),
    Bytes(u16, Vec<u8>),
    Redirect(String),
    /// Declares a body longer than `limit` and sends little of it.
    Oversize(&'static str, usize),
}

impl Answer {
    fn action(&self) -> Action {
        match self {
            Self::Json(status, body) => Action::json(*status, body.clone()),
            Self::Html(status) => Action::html(*status),
            Self::Status(status) => Action::status(*status),
            Self::Bytes(status, bytes) => {
                Action::bytes(*status, "application/x-bittorrent", bytes.clone())
            }
            Self::Redirect(location) => Action::redirect(location),
            Self::Oversize(content_type, limit) => Action::bytes(200, content_type, b"{".to_vec())
                .framing(Framing::Truncated(limit + 1)),
        }
    }

    pub fn not_listed() -> Self {
        Self::Json(404, r#"{"error":"not listed"}"#.into())
    }
}

/// The scripted Pirate Face site (F2). Listings are keyed by repository and
/// optional quant, torrents by infohash, and the by-SHA-256 index by hash.
#[derive(Default)]
pub struct Site {
    pub listings: HashMap<(String, Option<String>), Vec<Answer>>,
    pub torrents: HashMap<String, Vec<Answer>>,
    pub index: BTreeMap<String, Vec<(String, String)>>,
    pub index_answer: Option<Answer>,
    pub trackers: Option<Answer>,
}

impl Site {
    /// Answer a listing request; several answers are served in turn, the
    /// last one repeating.
    pub fn listing(&mut self, repository: &str, quant: Option<&str>, answers: Vec<Answer>) {
        self.listings
            .insert((repository.into(), quant.map(str::to_owned)), answers);
    }

    pub fn torrent(&mut self, infohash: &str, answers: Vec<Answer>) {
        self.torrents.insert(infohash.into(), answers);
    }

    /// Serve a built torrent at its infohash.
    pub fn serve(&mut self, torrent: &TorrentBuilder) -> String {
        let infohash = torrent.infohash();
        self.torrent(&infohash, vec![Answer::Bytes(200, torrent.build())]);
        infohash
    }

    pub fn indexed(&mut self, sha256: &str, repository: &str, path: &str) {
        self.index
            .entry(sha256.into())
            .or_default()
            .push((repository.into(), path.into()));
    }
}

/// `(path, sha256)` pairs of a listing.
pub type ListedFiles<'a> = Vec<(&'a str, String)>;

/// A listing answer in the site's JSON shape.
pub struct ListingJson<'a> {
    pub repository: &'a str,
    pub revision: &'a str,
    pub files: ListedFiles<'a>,
    pub infohash: Option<&'a str>,
    pub seeders: u64,
    pub quant: Option<&'a str>,
    /// `(quant, revision, files)`.
    pub quants: Vec<(&'a str, &'a str, ListedFiles<'a>)>,
    /// Overrides the `torrent` path derived from `infohash`.
    pub torrent: Option<&'a str>,
}

impl<'a> ListingJson<'a> {
    pub fn new(
        repository: &'a str,
        files: Vec<(&'a str, String)>,
        infohash: Option<&'a str>,
    ) -> Self {
        Self {
            repository,
            revision: "listing-revision",
            files,
            infohash,
            seeders: 0,
            quant: None,
            quants: Vec::new(),
            torrent: None,
        }
    }

    pub fn answer(&self) -> Answer {
        let files = |files: &[(&str, String)]| {
            files
                .iter()
                .map(|(path, sha256)| serde_json::json!({ "path": path, "sha256": sha256 }))
                .collect::<Vec<_>>()
        };
        let mut value = serde_json::json!({
            "repoId": self.repository,
            "revision": self.revision,
            "source": "community",
            "status": "approved",
            "seeders": self.seeders,
            "leechers": 0,
            "files": files(&self.files),
            "hf": true,
            "quant": self.quant,
            "quants": self.quants.iter().map(|(quant, revision, quant_files)| serde_json::json!({
                "quant": quant, "revision": revision, "files": files(quant_files)
            })).collect::<Vec<_>>(),
        });
        if let Some(infohash) = self.infohash {
            value["infohash"] = infohash.into();
            value["torrent"] = format!("/api/torrents/{infohash}.torrent").into();
            value["magnet"] = format!("magnet:?xt=urn:btih:{infohash}").into();
        }
        if let Some(torrent) = self.torrent {
            value["torrent"] = torrent.into();
        }
        Answer::Json(200, value.to_string())
    }
}

pub struct SiteFixture {
    pub server: Server,
    pub api: PirateFace,
}

impl SiteFixture {
    pub async fn start(site: Site) -> Self {
        let site = Arc::new(Mutex::new(site));
        let served = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let server = Server::start(move |request| route(&site, &served, request)).await;
        let api = PirateFace::for_tests(&server.url("/"));
        Self { server, api }
    }

    /// The site's origin.
    pub fn url(&self) -> String {
        self.server.url("/")
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.server.requests()
    }

    pub fn count(&self, path_prefix: &str) -> usize {
        self.server
            .count(|request| request.path().starts_with(path_prefix))
    }

    pub fn listing_requests(&self) -> Vec<(String, Option<String>)> {
        self.requests()
            .iter()
            .filter(|request| request.path() == "/api/torrents")
            .map(|request| {
                (
                    request.query("repo").unwrap_or_default(),
                    request.query("quant"),
                )
            })
            .collect()
    }

    pub fn torrent_requests(&self) -> usize {
        self.server
            .count(|request| request.path().ends_with(".torrent"))
    }

    pub fn index_requests(&self) -> Vec<Vec<String>> {
        self.requests()
            .iter()
            .filter(|request| request.path() == "/api/files/by-sha256")
            .map(|request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                body["hashes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|hash| hash.as_str().unwrap().to_owned())
                    .collect()
            })
            .collect()
    }
}

fn next(answers: &[Answer], served: &Mutex<HashMap<String, usize>>, key: String) -> Action {
    let mut served = served.lock().unwrap();
    let count = served.entry(key).or_default();
    let answer = &answers[(*count).min(answers.len() - 1)];
    *count += 1;
    answer.action()
}

fn route(site: &Mutex<Site>, served: &Mutex<HashMap<String, usize>>, request: &Recorded) -> Action {
    let site = site.lock().unwrap();
    let path = request.path();
    if path == "/api/torrents" && request.method == "GET" {
        let key = (
            request.query("repo").unwrap_or_default(),
            request.query("quant"),
        );
        return match site.listings.get(&key) {
            Some(answers) => next(answers, served, format!("listing {key:?}")),
            None => Answer::not_listed().action(),
        };
    }
    if let Some(infohash) = path
        .strip_prefix("/api/torrents/")
        .and_then(|rest| rest.strip_suffix(".torrent"))
    {
        return match site.torrents.get(infohash) {
            Some(answers) => next(answers, served, format!("torrent {infohash}")),
            None => Answer::not_listed().action(),
        };
    }
    if path == "/api/files/by-sha256" && request.method == "POST" {
        if let Some(answer) = &site.index_answer {
            return answer.action();
        }
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let mut found = serde_json::Map::new();
        for hash in body["hashes"].as_array().into_iter().flatten() {
            let hash = hash.as_str().unwrap_or_default();
            if let Some(rows) = site.index.get(hash) {
                found.insert(
                    hash.into(),
                    rows.iter()
                        .map(|(repository, path)| {
                            serde_json::json!({ "repoId": repository, "path": path, "length": 1 })
                        })
                        .collect(),
                );
            }
        }
        return Action::json(200, serde_json::Value::Object(found).to_string());
    }
    if path == "/api/trackers" {
        return site.trackers.as_ref().map_or_else(
            || {
                Action::bytes(
                    200,
                    "text/plain",
                    "udp://tracker.pirateface.co:6969/announce\nhttp://tracker.pirateface.co:6969/announce\n",
                )
            },
            Answer::action,
        );
    }
    Action::status(404)
}

/// An in-process librqbit session serving torrents on 127.0.0.1 from a
/// temporary directory (F4). DHT, trackers and local service discovery are
/// off; leechers are given its address directly.
pub struct Seeder {
    pub session: Arc<librqbit::Session>,
    pub handles: Vec<Arc<librqbit::ManagedTorrent>>,
    pub addr: std::net::SocketAddr,
    pub dir: std::path::PathBuf,
    _temporary: Option<tempfile::TempDir>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seeding {
    /// Every file in place.
    Complete,
    /// Every file in place, uploads limited to this many bytes per second
    /// (at least one 16 KiB chunk).
    RateLimited(u32),
    /// The torrent added over an empty directory: a live peer with no pieces.
    Empty,
}

impl Seeder {
    pub async fn start(torrent: &TorrentBuilder, seeding: Seeding) -> Self {
        Self::serving(&[torrent], seeding).await
    }

    /// One session serving every torrent in `torrents`.
    pub async fn serving(torrents: &[&TorrentBuilder], seeding: Seeding) -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let dir = temporary.path().to_path_buf();
        let mut seeder = Self::serving_in(&dir, torrents, seeding).await;
        seeder._temporary = Some(temporary);
        seeder
    }

    /// Like [`Self::serving`], in a directory the caller owns.
    pub async fn serving_in(
        dir: &std::path::Path,
        torrents: &[&TorrentBuilder],
        seeding: Seeding,
    ) -> Self {
        use librqbit::{
            AddTorrent, AddTorrentOptions, ListenerMode, ListenerOptions, Session, SessionOptions,
            limits::LimitsConfig,
        };
        let upload_bps = match seeding {
            Seeding::RateLimited(bps) => std::num::NonZeroU32::new(bps),
            _ => None,
        };
        let session = Session::new_with_opts(
            dir.to_path_buf(),
            SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                persistence: None,
                fastresume: false,
                listen: Some(ListenerOptions {
                    mode: ListenerMode::TcpOnly,
                    listen_addr: (std::net::Ipv4Addr::LOCALHOST, 0).into(),
                    ipv4_only: true,
                    ..ListenerOptions::default()
                }),
                ratelimits: LimitsConfig {
                    upload_bps,
                    download_bps: None,
                },
                ..SessionOptions::default()
            },
        )
        .await
        .unwrap();
        let mut handles = Vec::new();
        for (index, torrent) in torrents.iter().enumerate() {
            let folder = dir.join(format!("torrent-{index}"));
            std::fs::create_dir_all(&folder).unwrap();
            if seeding != Seeding::Empty {
                for entry in torrent
                    .entries()
                    .iter()
                    .filter(|entry| entry.attr.is_none())
                {
                    let path = entry
                        .path
                        .iter()
                        .fold(folder.clone(), |path, part| path.join(part));
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, &entry.data).unwrap();
                }
            }
            let handle = session
                .add_torrent(
                    AddTorrent::from_bytes(torrent.build()),
                    Some(AddTorrentOptions {
                        overwrite: true,
                        output_folder: Some(folder.to_string_lossy().into_owned()),
                        ..AddTorrentOptions::default()
                    }),
                )
                .await
                .unwrap()
                .into_handle()
                .unwrap();
            handles.push(handle);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        for handle in &handles {
            loop {
                let stats = handle.stats();
                let ready = match seeding {
                    Seeding::Empty => matches!(stats.state, librqbit::TorrentStatsState::Live),
                    _ => stats.finished,
                };
                if ready {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "seeder never became ready"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
        let addr = session.listen_addr().unwrap();
        Self {
            session,
            handles,
            addr,
            dir: dir.to_path_buf(),
            _temporary: None,
        }
    }

    /// Peers connected to every torrent of this seeder now.
    pub fn live_peers(&self) -> u32 {
        self.handles
            .iter()
            .filter_map(|handle| handle.stats().live)
            .map(|live| live.snapshot.peer_stats.live)
            .sum()
    }

    /// Peer addresses every torrent of this seeder has seen, connected or not.
    pub fn peers_seen(&self) -> u32 {
        self.handles
            .iter()
            .filter_map(|handle| handle.stats().live)
            .map(|live| live.snapshot.peer_stats.seen)
            .sum()
    }

    /// Overwrite a served file on disk after the seeder's own check, so it
    /// serves pieces that fail their hash.
    pub fn corrupt(&self, torrent: usize, path: &str) {
        let path = self.dir.join(format!("torrent-{torrent}")).join(path);
        let bytes: Vec<u8> = std::fs::read(&path)
            .unwrap()
            .iter()
            .map(|byte| !byte)
            .collect();
        std::fs::write(path, bytes).unwrap();
    }

    pub async fn stop(&self) {
        self.session.stop().await;
    }
}
