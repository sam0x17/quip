//! Fixtures for the mirror tests: a small bencoder and torrent builder (F3),
//! a scripted Pirate Face site (F2) and a seeded generator for property tests.

mod api;
mod bencode;
mod plan;
mod torrent;

use super::{api::PirateFace, plan::Pin};
use crate::test_http::{Action, Framing, Recorded, Server};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

pub(super) const KIB: u64 = 1024;

/// A bencode value for building test input.
#[derive(Clone, Debug)]
pub(super) enum B {
    I(i64),
    S(Vec<u8>),
    L(Vec<B>),
    /// Entries are written in the given order, so tests can write unsorted
    /// or repeated keys on purpose. [`dict`] sorts.
    D(Vec<(Vec<u8>, B)>),
}

pub(super) fn s(text: &str) -> B {
    B::S(text.as_bytes().to_vec())
}

pub(super) fn dict(entries: Vec<(&str, B)>) -> B {
    let mut entries: Vec<(Vec<u8>, B)> = entries
        .into_iter()
        .map(|(key, value)| (key.as_bytes().to_vec(), value))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    B::D(entries)
}

pub(super) fn encode(value: &B) -> Vec<u8> {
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

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(super) fn sha1_hex(bytes: &[u8]) -> String {
    hex(&Sha1::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Deterministic content of `size` bytes.
pub(super) fn content(seed: u8, size: usize) -> Vec<u8> {
    (0..size)
        .map(|index| {
            (index as u32)
                .wrapping_mul(31)
                .wrapping_add(u32::from(seed) * 7) as u8
        })
        .collect()
}

pub(super) fn pin(path: &str, bytes: &[u8]) -> Pin {
    Pin {
        path: path.into(),
        size: bytes.len() as u64,
        sha256: sha256_hex(bytes),
    }
}

/// One entry of a generated file list.
#[derive(Clone, Debug)]
pub(super) struct Entry {
    pub path: Vec<String>,
    pub data: Vec<u8>,
    pub attr: Option<String>,
    pub symlink: bool,
}

/// Builds v1 metainfo from in-memory files (F3).
#[derive(Clone, Debug)]
pub(super) struct TorrentBuilder {
    pub piece_length: u64,
    pub name: String,
    pub files: Vec<Entry>,
    pub aligned: bool,
    pub single: bool,
    pub hybrid: bool,
    pub trackers: Vec<String>,
}

impl TorrentBuilder {
    pub(super) fn new(piece_length: u64) -> Self {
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

    pub(super) fn file(mut self, path: &str, data: &[u8]) -> Self {
        self.files.push(Entry {
            path: path.split('/').map(str::to_owned).collect(),
            data: data.to_vec(),
            attr: None,
            symlink: false,
        });
        self
    }

    pub(super) fn unaligned(mut self) -> Self {
        self.aligned = false;
        self
    }

    pub(super) fn single(mut self, name: &str, data: &[u8]) -> Self {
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

    pub(super) fn hybrid(mut self) -> Self {
        self.hybrid = true;
        self
    }

    pub(super) fn trackers(mut self, trackers: &[&str]) -> Self {
        self.trackers = trackers
            .iter()
            .map(|tracker| (*tracker).to_owned())
            .collect();
        self
    }

    /// The file list as written, pads included.
    pub(super) fn entries(&self) -> Vec<Entry> {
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

    pub(super) fn pieces(&self, entries: &[Entry]) -> Vec<u8> {
        let data: Vec<u8> = entries
            .iter()
            .flat_map(|entry| entry.data.clone())
            .collect();
        data.chunks(self.piece_length as usize)
            .flat_map(|piece| Sha1::digest(piece).to_vec())
            .collect()
    }

    pub(super) fn info_entries(&self, entries: &[Entry]) -> Vec<(&'static str, B)> {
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

    pub(super) fn info(&self) -> B {
        dict(self.info_entries(&self.entries()))
    }

    pub(super) fn with_info(&self, info: B) -> Vec<u8> {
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

    pub(super) fn build(&self) -> Vec<u8> {
        self.with_info(self.info())
    }

    pub(super) fn infohash(&self) -> String {
        sha1_hex(&encode(&self.info()))
    }
}

/// A seeded generator for property tests, so failures reproduce.
pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    pub(super) fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(super) fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }
}

/// How the scripted site answers one request.
#[derive(Clone, Debug)]
pub(super) enum Answer {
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

    pub(super) fn not_listed() -> Self {
        Self::Json(404, r#"{"error":"not listed"}"#.into())
    }
}

/// The scripted Pirate Face site (F2). Listings are keyed by repository and
/// optional quant, torrents by infohash, and the by-SHA-256 index by hash.
#[derive(Default)]
pub(super) struct Site {
    pub listings: HashMap<(String, Option<String>), Vec<Answer>>,
    pub torrents: HashMap<String, Vec<Answer>>,
    pub index: BTreeMap<String, Vec<(String, String)>>,
    pub index_answer: Option<Answer>,
    pub trackers: Option<Answer>,
}

impl Site {
    /// Answer a listing request; several answers are served in turn, the
    /// last one repeating.
    pub(super) fn listing(&mut self, repository: &str, quant: Option<&str>, answers: Vec<Answer>) {
        self.listings
            .insert((repository.into(), quant.map(str::to_owned)), answers);
    }

    pub(super) fn torrent(&mut self, infohash: &str, answers: Vec<Answer>) {
        self.torrents.insert(infohash.into(), answers);
    }

    /// Serve a built torrent at its infohash.
    pub(super) fn serve(&mut self, torrent: &TorrentBuilder) -> String {
        let infohash = torrent.infohash();
        self.torrent(&infohash, vec![Answer::Bytes(200, torrent.build())]);
        infohash
    }

    pub(super) fn indexed(&mut self, sha256: &str, repository: &str, path: &str) {
        self.index
            .entry(sha256.into())
            .or_default()
            .push((repository.into(), path.into()));
    }
}

/// `(path, sha256)` pairs of a listing.
pub(super) type ListedFiles<'a> = Vec<(&'a str, String)>;

/// A listing answer in the site's JSON shape.
pub(super) struct ListingJson<'a> {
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
    pub(super) fn new(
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

    pub(super) fn answer(&self) -> Answer {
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

pub(super) struct SiteFixture {
    pub server: Server,
    pub api: PirateFace,
}

impl SiteFixture {
    pub(super) async fn start(site: Site) -> Self {
        let site = Arc::new(Mutex::new(site));
        let served = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let server = Server::start(move |request| route(&site, &served, request)).await;
        let api = PirateFace::for_tests(&server.url("/"));
        Self { server, api }
    }

    pub(super) fn requests(&self) -> Vec<Recorded> {
        self.server.requests()
    }

    pub(super) fn count(&self, path_prefix: &str) -> usize {
        self.server
            .count(|request| request.path().starts_with(path_prefix))
    }

    pub(super) fn listing_requests(&self) -> Vec<(String, Option<String>)> {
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

    pub(super) fn torrent_requests(&self) -> usize {
        self.server
            .count(|request| request.path().ends_with(".torrent"))
    }

    pub(super) fn index_requests(&self) -> Vec<Vec<String>> {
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
