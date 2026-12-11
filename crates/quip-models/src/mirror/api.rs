//! The Pirate Face API client.
//!
//! It is separate from the artifact downloader, so no code path exists that
//! could attach an artifact header such as a bearer token. Requests carry
//! `User-Agent: quip/<version>` and nothing that identifies the user: no
//! cookies, no `Authorization`, no `Accept-Language`. Only public catalog data
//! is sent: a repository id, a quant id taken from a listing, and the SHA-256
//! values of Quip's own pins. Redirects are never followed.

use super::torrent::MAX_TORRENT_BYTES;
use crate::download::{
    TransportFailure, classify_body_error, classify_request_error, resolve::ClassifyingResolver,
};
use reqwest::{
    Client, Method, Response, StatusCode, Url,
    header::{ACCEPT, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap},
    redirect::Policy,
};
use serde::Deserialize;
use std::{collections::BTreeMap, time::Duration};

/// The only origin production builds talk to.
pub const ORIGIN: &str = "https://pirateface.co";
pub const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_TRACKER_LIST_BYTES: usize = 64 * 1024;
/// Hashes sent in one `POST /api/files/by-sha256`.
pub const MAX_HASHES_PER_REQUEST: usize = 64;
/// The by-SHA-256 index only holds listed files of at least this size.
pub const MIN_INDEXED_BYTES: u64 = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_BACKOFF: Duration = Duration::from_secs(2);
const MAX_TRACKERS_LISTED: usize = 64;

/// Why Pirate Face gave no usable answer. Every variant means the site is
/// unavailable for this run, never that a model is not mirrored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Outage {
    #[error("{0}")]
    Transport(TransportFailure),
    #[error("HTTP {0}")]
    Status(u16),
    #[error("returned a web page instead of its API")]
    WebPage,
    #[error("returned an unreadable answer")]
    Unreadable,
}

/// One file of a listing. Listings carry no sizes; sizes come from the torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedFile {
    pub path: String,
    /// 64 lowercase hex digits.
    pub sha256: String,
}

/// Another quantization of a listed repository. It carries no torrent; its
/// torrent needs a listing request with `quant`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedQuant {
    pub quant: String,
    pub revision: Option<String>,
    pub files: Vec<ListedFile>,
}

/// A listing. Any uploader can write one, so nothing here is trusted for
/// integrity; it only says where content claiming Quip's pins might be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing {
    pub repository: String,
    pub revision: Option<String>,
    pub quant: Option<String>,
    pub files: Vec<ListedFile>,
    pub quants: Vec<ListedQuant>,
    /// The `/api/torrents/<infohash>.torrent` path. Absent for listings gated
    /// by a licence.
    pub torrent: Option<String>,
    pub infohash: Option<String>,
    pub magnet: Option<String>,
    pub seeders: u64,
    pub leechers: u64,
    /// The site also says the repository is on Hugging Face.
    pub on_hugging_face: Option<bool>,
}

/// The site's answer about one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListingAnswer {
    Found(Box<Listing>),
    NotListed,
    /// A JSON 401 or 403: a signed-in user must accept the licence first.
    LicenceRequired {
        status: u16,
    },
}

/// The site's answer for a `.torrent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TorrentAnswer {
    Metainfo(Vec<u8>),
    /// A JSON 401 or 403.
    LicenceRequired {
        status: u16,
    },
    /// 404, 410 or another 4xx: there is no torrent at that path now.
    Withdrawn {
        status: u16,
    },
    /// More than [`MAX_TORRENT_BYTES`].
    TooLarge,
}

/// A repository file the by-SHA-256 index holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedFile {
    pub repository: String,
    pub path: String,
}

#[derive(Clone)]
pub struct PirateFace {
    client: Client,
    base: Url,
    backoff: Duration,
}

impl std::fmt::Debug for PirateFace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PirateFace")
            .field("base", &self.base.as_str())
            .finish_non_exhaustive()
    }
}

struct Reply {
    status: StatusCode,
    kind: BodyKind,
    body: Vec<u8>,
    oversize: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    Json,
    Html,
    Other,
}

impl PirateFace {
    /// A client for `https://pirateface.co`. Production has no way to change
    /// the origin.
    pub fn new() -> Result<Self, Outage> {
        Self::build(Url::parse(ORIGIN).expect("constant origin"), RETRY_BACKOFF)
    }

    /// A client for a loopback fixture, for tests only.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub(crate) fn for_tests(base: &str) -> Self {
        Self::build(Url::parse(base).expect("fixture origin"), Duration::ZERO).expect("client")
    }

    fn build(base: Url, backoff: Duration) -> Result<Self, Outage> {
        let client = Client::builder()
            .user_agent(concat!("quip/", env!("CARGO_PKG_VERSION")))
            .redirect(Policy::none())
            .no_proxy()
            .referer(false)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .pool_max_idle_per_host(0)
            .https_only(base.scheme() == "https")
            .dns_resolver(ClassifyingResolver::system())
            .build()
            .map_err(|_| Outage::Transport(TransportFailure::Other))?;
        Ok(Self {
            client,
            base,
            backoff,
        })
    }

    /// `GET /api/torrents?repo=<repository>[&quant=<quant>]`.
    pub async fn listing(
        &self,
        repository: &str,
        quant: Option<&str>,
    ) -> Result<ListingAnswer, Outage> {
        let mut url = self.endpoint("/api/torrents");
        url.query_pairs_mut().append_pair("repo", repository);
        if let Some(quant) = quant {
            url.query_pairs_mut().append_pair("quant", quant);
        }
        let reply = self
            .send(Method::GET, url, "application/json", None, MAX_JSON_BYTES)
            .await?;
        match reply.status.as_u16() {
            200 => {
                let value = reply.json()?;
                let wire: WireListing =
                    serde_json::from_value(value).map_err(|_| Outage::Unreadable)?;
                Ok(ListingAnswer::Found(Box::new(wire.into_listing())))
            }
            404 => reply.json().map(|_| ListingAnswer::NotListed),
            status @ (401 | 403) => reply
                .json()
                .map(|_| ListingAnswer::LicenceRequired { status }),
            status => Err(reply.json().err().unwrap_or(Outage::Status(status))),
        }
    }

    /// `POST /api/files/by-sha256` for at most [`MAX_HASHES_PER_REQUEST`]
    /// hashes. Returns the indexed files per hash; a hash the index does not
    /// hold maps to nothing. Crate-internal because it panics on more hashes:
    /// the planner, its only caller, splits its queries.
    pub(crate) async fn by_sha256(
        &self,
        hashes: &[&str],
    ) -> Result<BTreeMap<String, Vec<IndexedFile>>, Outage> {
        assert!(
            hashes.len() <= MAX_HASHES_PER_REQUEST,
            "callers split by-SHA-256 queries"
        );
        let body =
            serde_json::to_vec(&serde_json::json!({ "hashes": hashes })).expect("serialize hashes");
        let reply = self
            .send(
                Method::POST,
                self.endpoint("/api/files/by-sha256"),
                "application/json",
                Some(body),
                MAX_JSON_BYTES,
            )
            .await?;
        match reply.status.as_u16() {
            200 => {}
            // No index entry, or an index only for signed-in users: either
            // way the planner learns nothing from it.
            401 | 403 | 404 => return reply.json().map(|_| BTreeMap::new()),
            status => return Err(reply.json().err().unwrap_or(Outage::Status(status))),
        }
        let serde_json::Value::Object(map) = reply.json()? else {
            return Err(Outage::Unreadable);
        };
        let mut found = BTreeMap::new();
        for (hash, rows) in map {
            let hash = hash.to_ascii_lowercase();
            if !hashes.iter().any(|asked| asked.eq_ignore_ascii_case(&hash)) {
                continue;
            }
            let serde_json::Value::Array(rows) = rows else {
                return Err(Outage::Unreadable);
            };
            let files: Vec<IndexedFile> = rows
                .iter()
                .filter_map(|row| {
                    Some(IndexedFile {
                        repository: row.get("repoId")?.as_str()?.to_owned(),
                        path: row.get("path")?.as_str()?.to_owned(),
                    })
                })
                .collect();
            found.insert(hash, files);
        }
        Ok(found)
    }

    /// `GET /api/torrents/<infohash>.torrent`. Crate-internal because it
    /// panics on an infohash that is not 40 lowercase hex digits, which could
    /// otherwise name another path: the planner, its only caller, checks it
    /// first.
    pub(crate) async fn torrent(&self, infohash: &str) -> Result<TorrentAnswer, Outage> {
        assert!(valid_infohash(infohash), "callers validate the infohash");
        let reply = self
            .send(
                Method::GET,
                self.endpoint(&format!("/api/torrents/{infohash}.torrent")),
                "application/x-bittorrent",
                None,
                MAX_TORRENT_BYTES,
            )
            .await?;
        if reply.kind == BodyKind::Html {
            return Err(Outage::WebPage);
        }
        match reply.status.as_u16() {
            200 if reply.oversize => Ok(TorrentAnswer::TooLarge),
            200 => Ok(TorrentAnswer::Metainfo(reply.body)),
            status @ (401 | 403) if reply.kind == BodyKind::Json && reply.json().is_ok() => {
                Ok(TorrentAnswer::LicenceRequired { status })
            }
            status @ 400..=499 => Ok(TorrentAnswer::Withdrawn { status }),
            status => Err(Outage::Status(status)),
        }
    }

    /// `GET /api/trackers`: announce URLs separated by whitespace.
    pub async fn trackers(&self) -> Result<Vec<String>, Outage> {
        let reply = self
            .send(
                Method::GET,
                self.endpoint("/api/trackers"),
                "text/plain",
                None,
                MAX_TRACKER_LIST_BYTES,
            )
            .await?;
        if reply.kind == BodyKind::Html {
            return Err(Outage::WebPage);
        }
        if reply.status != StatusCode::OK {
            return Err(Outage::Status(reply.status.as_u16()));
        }
        if reply.oversize {
            return Err(Outage::Unreadable);
        }
        let text = std::str::from_utf8(&reply.body).map_err(|_| Outage::Unreadable)?;
        Ok(text
            .split_whitespace()
            .take(MAX_TRACKERS_LISTED)
            .map(str::to_owned)
            .collect())
    }

    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.base.clone();
        url.set_path(path);
        url.set_query(None);
        url
    }

    /// Send a request, retrying once after a 5xx, 408, 429 or 3xx answer.
    /// A transport failure is an outage at once.
    async fn send(
        &self,
        method: Method,
        url: Url,
        accept: &'static str,
        body: Option<Vec<u8>>,
        limit: usize,
    ) -> Result<Reply, Outage> {
        let mut retried = false;
        loop {
            let mut request = self
                .client
                .request(method.clone(), url.clone())
                .header(ACCEPT, accept);
            if let Some(body) = &body {
                request = request
                    .header(CONTENT_TYPE, "application/json")
                    .body(body.clone());
            }
            let response = request
                .send()
                .await
                .map_err(|error| Outage::Transport(classify_request_error(&error)))?;
            let status = response.status();
            if retryable(status) {
                if !retried {
                    retried = true;
                    if !self.backoff.is_zero() {
                        tokio::time::sleep(self.backoff).await;
                    }
                    continue;
                }
                return Err(Outage::Status(status.as_u16()));
            }
            return read(response, limit).await;
        }
    }
}

fn retryable(status: StatusCode) -> bool {
    status.is_server_error() || status.is_redirection() || matches!(status.as_u16(), 408 | 429)
}

fn body_kind(headers: &HeaderMap) -> BodyKind {
    let Some(value) = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return BodyKind::Other;
    };
    let media = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media == "application/json" || media.ends_with("+json") {
        BodyKind::Json
    } else if media.contains("html") {
        BodyKind::Html
    } else {
        BodyKind::Other
    }
}

async fn read(mut response: Response, limit: usize) -> Result<Reply, Outage> {
    let status = response.status();
    let kind = body_kind(response.headers());
    let declared = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let mut body = Vec::new();
    let mut oversize = declared.is_some_and(|length| length > limit as u64);
    while !oversize {
        let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| Outage::Transport(classify_body_error(&error)))?
        else {
            break;
        };
        if body.len() + chunk.len() > limit {
            oversize = true;
        } else {
            body.extend_from_slice(&chunk);
        }
    }
    if oversize {
        body.clear();
    }
    Ok(Reply {
        status,
        kind,
        body,
        oversize,
    })
}

impl Reply {
    /// The body as JSON. Anything else is an outage: a captive portal, proxy
    /// or WAF in front of the site is not an answer, even at 401 or 403.
    fn json(&self) -> Result<serde_json::Value, Outage> {
        match self.kind {
            BodyKind::Html => Err(Outage::WebPage),
            _ if self.oversize => Err(Outage::Unreadable),
            BodyKind::Other => Err(Outage::Unreadable),
            BodyKind::Json => serde_json::from_slice(&self.body).map_err(|_| Outage::Unreadable),
        }
    }
}

/// 40 lowercase hex digits.
pub fn valid_infohash(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 64 hex digits.
fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireListing {
    repo_id: String,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    quant: Option<String>,
    #[serde(default)]
    files: Option<Vec<WireFile>>,
    #[serde(default)]
    quants: Option<Vec<WireQuant>>,
    #[serde(default)]
    torrent: Option<String>,
    #[serde(default)]
    infohash: Option<String>,
    #[serde(default)]
    magnet: Option<String>,
    #[serde(default)]
    seeders: Option<serde_json::Value>,
    #[serde(default)]
    leechers: Option<serde_json::Value>,
    #[serde(default)]
    hf: Option<bool>,
}

#[derive(Deserialize)]
struct WireQuant {
    quant: String,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    files: Option<Vec<WireFile>>,
}

#[derive(Deserialize)]
struct WireFile {
    path: String,
    #[serde(default)]
    sha256: Option<String>,
}

fn files(wire: Option<Vec<WireFile>>) -> Vec<ListedFile> {
    wire.unwrap_or_default()
        .into_iter()
        .filter_map(|file| {
            let sha256 = file.sha256.filter(|hash| valid_sha256(hash))?;
            Some(ListedFile {
                path: file.path,
                sha256: sha256.to_ascii_lowercase(),
            })
        })
        .collect()
}

fn count(value: Option<serde_json::Value>) -> u64 {
    value.and_then(|value| value.as_u64()).unwrap_or(0)
}

impl WireListing {
    fn into_listing(self) -> Listing {
        Listing {
            repository: self.repo_id,
            revision: self.revision,
            quant: self.quant,
            files: files(self.files),
            quants: self
                .quants
                .unwrap_or_default()
                .into_iter()
                .map(|quant| ListedQuant {
                    quant: quant.quant,
                    revision: quant.revision,
                    files: files(quant.files),
                })
                .collect(),
            torrent: self.torrent.filter(|path| !path.is_empty()),
            infohash: self.infohash.filter(|hash| !hash.is_empty()),
            magnet: self.magnet,
            seeders: count(self.seeders),
            leechers: count(self.leechers),
            on_hugging_face: self.hf,
        }
    }
}
