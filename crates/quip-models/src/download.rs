//! Download immutable artifacts into a private staging directory. Individual
//! files are published only after verification. Use the completed manifest as
//! a prerequisite for backend activation.

mod cache;
mod http;
pub(crate) mod resolve;
#[cfg(test)]
mod tests;

use crate::ProxyPolicy;
pub(crate) use cache::Cache;
#[cfg(all(test, feature = "mirror"))]
pub(crate) use cache::MAX_REJECTED;
#[cfg(feature = "mirror")]
pub(crate) use cache::{RejectedTorrent, SwarmSlot};
pub(crate) use http::Network;
#[cfg(feature = "mirror")]
pub(crate) use http::{classify_body_error, classify_request_error};
use reqwest::{Url, header::HeaderValue};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::task::{JoinSet, spawn_blocking};

pub use tokio_util::sync::CancellationToken as DownloadCancellation;

/// Exclude a transfer in another Quip configuration that names the same
/// destination. Hold through all moves out of a model store.
pub fn lock_destination(path: &Path) -> Result<impl Drop, DownloadError> {
    Cache::open(path)
}

const MAX_WORKERS: usize = 16;
const MAX_ARTIFACTS: usize = 16_384;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// A file pinned by its relative path, exact byte count, and SHA256.
#[derive(Clone)]
pub struct Artifact {
    path: String,
    url: Url,
    size: u64,
    sha256: String,
    authorization: Option<HeaderValue>,
}

impl Artifact {
    pub fn new(
        path: impl Into<String>,
        url: &str,
        size: u64,
        sha256: &str,
    ) -> Result<Self, DownloadError> {
        let path = path.into();
        validate_path(&path)?;
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(DownloadError::InvalidManifest(
                "artifact needs a 64-digit SHA256",
            ));
        }
        if url.len() > 16 * 1024 {
            return Err(DownloadError::InvalidManifest(
                "artifact URL exceeds its limit",
            ));
        }
        let url =
            Url::parse(url).map_err(|_| DownloadError::InvalidManifest("invalid artifact URL"))?;
        if !valid_download_url(&url) {
            return Err(DownloadError::InvalidManifest(
                "artifact URL must use HTTPS or loopback HTTP and omit userinfo and fragments",
            ));
        }
        Ok(Self {
            path,
            url,
            size,
            sha256: sha256.to_ascii_lowercase(),
            authorization: None,
        })
    }

    pub fn with_bearer_token(mut self, token: &str) -> Result<Self, DownloadError> {
        if token.is_empty()
            || token.len() > 8192
            || !token.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(DownloadError::InvalidManifest("invalid bearer credential"));
        }
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| DownloadError::InvalidManifest("invalid bearer credential"))?;
        value.set_sensitive(true);
        self.authorization = Some(value);
        Ok(self)
    }

    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    fn redirected(&self, host: &str) -> bool {
        self.url.host_str() != Some(host)
    }
}

impl fmt::Debug for Artifact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Artifact")
            .field("path", &self.path)
            .field("size", &self.size)
            .field("sha256", &self.sha256)
            .finish_non_exhaustive()
    }
}

fn is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

fn valid_download_url(url: &Url) -> bool {
    (url.scheme() == "https" || (url.scheme() == "http" && is_loopback(url)))
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

/// Artifact paths use portable ASCII names. Reject prefix collisions and case
/// aliases so the manifest also has distinct destinations on case-folding disks.
fn validate_path(path: &str) -> Result<(), DownloadError> {
    if path.len() > 4096
        || path.split('/').count() > 16
        || path.split('/').any(|part| {
            part.is_empty()
                || part.len() > 255
                || matches!(part, "." | "..")
                || part.eq_ignore_ascii_case(cache::STAGING_DIR)
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._- ".contains(&byte))
        })
    {
        return Err(DownloadError::InvalidManifest(
            "unsafe or nonportable artifact path",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct ArtifactManifest {
    revision: String,
    artifacts: Vec<Artifact>,
    bytes: u64,
}

/// Check that no two artifacts share a path, and that no path names a file
/// where another uses a directory, compared without ASCII case so that a
/// case-insensitive file system cannot alias two of them. Partial slots are
/// keyed by path, so two such artifacts would share one. Returns the total
/// size.
pub(crate) fn check_artifact_paths(artifacts: &[Artifact]) -> Result<u64, DownloadError> {
    let mut paths = BTreeMap::<String, (&str, bool)>::new();
    let mut bytes = 0u64;
    for artifact in artifacts {
        bytes = bytes
            .checked_add(artifact.size)
            .ok_or(DownloadError::InvalidManifest(
                "manifest byte count overflow",
            ))?;
        for (prefix, file) in artifact
            .path
            .match_indices('/')
            .map(|(end, _)| (&artifact.path[..end], false))
            .chain(std::iter::once((artifact.path.as_str(), true)))
        {
            use std::collections::btree_map::Entry;
            match paths.entry(prefix.to_ascii_lowercase()) {
                Entry::Vacant(entry) => {
                    entry.insert((prefix, file));
                }
                Entry::Occupied(entry) if *entry.get() == (prefix, false) && !file => {}
                Entry::Occupied(_) => {
                    return Err(DownloadError::InvalidManifest("colliding artifact paths"));
                }
            }
        }
    }
    Ok(bytes)
}

impl ArtifactManifest {
    pub fn new(
        revision: impl Into<String>,
        artifacts: Vec<Artifact>,
    ) -> Result<Self, DownloadError> {
        let revision = revision.into();
        if revision.is_empty() || revision.len() > 256 || revision.chars().any(char::is_control) {
            return Err(DownloadError::InvalidManifest("invalid artifact revision"));
        }
        if artifacts.is_empty() || artifacts.len() > MAX_ARTIFACTS {
            return Err(DownloadError::InvalidManifest("invalid artifact count"));
        }
        let bytes = check_artifact_paths(&artifacts)?;
        Ok(Self {
            revision,
            artifacts,
            bytes,
        })
    }

    pub fn total_bytes(&self) -> u64 {
        self.bytes
    }
    pub fn artifacts(&self) -> &[Artifact] {
        &self.artifacts
    }

    /// Return bytes that a new download may still need on this destination.
    ///
    /// Uses the same cache and file pins as a transfer. An occupied partial
    /// slot can be extended or reused after truncation.
    pub fn additional_disk_bytes(
        &self,
        destination: &Path,
        cancellation: &DownloadCancellation,
    ) -> Result<u64, DownloadError> {
        check_cancelled(cancellation)?;
        let cache = Arc::new(Cache::open(destination)?);
        let mut needed = 0_u64;
        for artifact in self.artifacts() {
            let Some(partial) = cache
                .clone()
                .prepare(artifact, &self.revision, cancellation)?
            else {
                continue;
            };
            needed =
                needed.saturating_add(artifact.size().saturating_sub(partial.allocated_bytes()?));
        }
        check_cancelled(cancellation)?;
        Ok(needed)
    }

    /// Bytes of this manifest already at `destination`, for showing a
    /// partial download: each final file of its pinned length, else the
    /// bytes its partial slot holds, at most the file's size: an HTTP
    /// part's length, or the allocated blocks of a part the swarm writes at
    /// piece offsets. Only metadata and the small partial records are read;
    /// nothing is hashed, locked or created, so a file counted here may
    /// still fail verification. A missing destination holds 0 bytes.
    pub fn present_bytes(&self, destination: &Path) -> io::Result<u64> {
        cache::present_bytes(destination, &self.artifacts)
    }

    /// Verify a complete model in place without opening a writable cache or using the network.
    /// This performs blocking I/O. The returned path is canonical and can be reused by setup.
    pub fn verify_existing(
        &self,
        source: &Path,
        token: &DownloadCancellation,
        on_verified: impl FnMut(&Artifact),
    ) -> Result<PathBuf, DownloadError> {
        cache::verify_existing(source, self, token, on_verified)
    }
}

#[derive(Clone, Debug)]
pub struct DownloadOptions {
    pub max_concurrency: usize,
    pub connect_timeout: Duration,
    /// Maximum inactivity between reads, independent of total model size.
    pub read_timeout: Duration,
    pub proxy: ProxyPolicy,
    pub retry: RetryPolicy,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            max_concurrency: 4,
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(60),
            proxy: ProxyPolicy::Disabled,
            retry: RetryPolicy::default(),
        }
    }
}

/// When a worker requests a file again after a failure. Every retry goes back
/// through the cache, so it resumes from the checkpointed partial with its
/// strong validator, exactly as a new run would.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Requests for a transient failure, the first included: a timeout, a
    /// failed connection, a connection cut during the transfer, or HTTP 500,
    /// 502, 503 or 504.
    pub attempts: u32,
    /// Delay before each retry of a transient failure. The last entry repeats;
    /// an empty list retries at once.
    pub backoff: Vec<Duration>,
    /// One more request after this delay when DNS fails, to confirm the
    /// failure. `None` makes the first DNS failure final.
    pub dns_confirm: Option<Duration>,
    /// One more request from the artifact URL when a redirect host, such as a
    /// CDN whose signed URL expired, answers 403. The artifact URL issues a
    /// fresh redirect.
    pub origin_retry_on_redirect_403: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 3,
            backoff: vec![Duration::from_secs(1), Duration::from_secs(4)],
            dns_confirm: Some(Duration::from_secs(2)),
            origin_retry_on_redirect_403: true,
        }
    }
}

impl RetryPolicy {
    /// One request per file, as downloads behaved before retries existed.
    pub fn none() -> Self {
        Self {
            attempts: 1,
            backoff: Vec::new(),
            dns_confirm: None,
            origin_retry_on_redirect_403: false,
        }
    }

    fn validate(&self) -> Result<(), DownloadError> {
        const LONGEST: Duration = Duration::from_secs(600);
        if !(1..=10).contains(&self.attempts)
            || self.backoff.len() > 16
            || self
                .backoff
                .iter()
                .chain(&self.dns_confirm)
                .any(|delay| *delay > LONGEST)
        {
            return Err(DownloadError::InvalidOptions(
                "retry policy is outside the supported range",
            ));
        }
        Ok(())
    }

    /// The delay before the next request, or `None` when `error` is final.
    fn next_delay(
        &self,
        error: &DownloadError,
        redirected: bool,
        used: &mut RetriesUsed,
    ) -> Option<Duration> {
        match error {
            DownloadError::Transport(TransportFailure::Dns) => {
                let delay = self.dns_confirm.filter(|_| used.dns == 0)?;
                used.dns += 1;
                Some(delay)
            }
            DownloadError::Transport(
                TransportFailure::Timeout
                | TransportFailure::Connect
                | TransportFailure::Interrupted,
            )
            | DownloadError::HttpStatus(500 | 502 | 503 | 504) => {
                if used.transient + 1 >= self.attempts {
                    return None;
                }
                let delay = self
                    .backoff
                    .get(used.transient as usize)
                    .or(self.backoff.last())
                    .copied()
                    .unwrap_or_default();
                used.transient += 1;
                Some(delay)
            }
            DownloadError::HttpStatus(403)
                if redirected && self.origin_retry_on_redirect_403 && used.origin == 0 =>
            {
                used.origin += 1;
                Some(Duration::ZERO)
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct RetriesUsed {
    transient: u32,
    dns: u32,
    origin: u32,
}

/// What two failed requests are compared by when a message says how often a
/// failure happened.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FailureCause {
    Transport(TransportFailure),
    Status(u16),
    Other,
}

impl FailureCause {
    fn of(error: &DownloadError) -> Self {
        match error {
            DownloadError::Transport(failure) => Self::Transport(*failure),
            DownloadError::HttpStatus(status) => Self::Status(*status),
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DownloadProgress {
    pub total_bytes: u64,
    /// Cached, resumed, and newly staged bytes counted once. May decrease if a
    /// validator changes or a corrupt partial is discarded.
    pub available_bytes: u64,
    pub verified_bytes: u64,
    pub transferred_bytes: u64,
    pub total_files: usize,
    pub verified_files: usize,
    pub bytes_per_second: f64,
    pub eta: Option<Duration>,
    /// Set while the files come from a BitTorrent swarm instead of HTTP.
    pub swarm: Option<SwarmProgress>,
}

/// The state of a swarm transfer, for progress lines.
///
/// In a swarm, `DownloadProgress::available_bytes` counts the bytes of the
/// pinned files whose pieces passed their torrent hash (including pieces found
/// in existing partial files), `transferred_bytes` the payload of pieces that
/// arrived and passed their hash in this run, and `bytes_per_second` every
/// byte received, including pieces that later fail their hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwarmProgress {
    pub phase: SwarmPhase,
    /// Peers connected now, across every torrent.
    pub peers_live: u32,
    /// Connected peers that have every piece.
    pub seeders_live: u32,
    /// Peer addresses found during the run, from trackers, the DHT and other
    /// peers, including any the peer blocklist refused.
    pub peers_seen_max: u32,
    /// The most peers connected at once during the run.
    pub peers_connected_max: u32,
    /// Seeders the mirror's listings reported. Informational only.
    pub listed_seeders: u32,
    /// Every payload byte received, including pieces that failed their hash.
    pub fetched_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwarmPhase {
    /// Existing partial files are checked against the torrents' piece hashes.
    Checking,
    /// No verified byte has arrived yet; the run gives up after `remaining`.
    LookingForPeers { remaining: Duration },
    /// Verified data has arrived.
    Downloading,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DownloadSummary {
    pub cached_files: usize,
    pub downloaded_files: usize,
    pub transferred_bytes: u64,
}

/// How one manifest artifact ended in a download run.
#[derive(Debug)]
pub enum FileOutcome {
    /// The file was verified, from the cache or after a transfer.
    Verified,
    Failed(DownloadError),
    /// The run was cancelled before the file was verified: its worker stopped
    /// because the caller cancelled or another worker failed, or the caller
    /// cancelled before a worker started on it while no worker had failed.
    Cancelled,
    /// No worker started on the file, because another worker failed first.
    NotStarted,
}

/// Every artifact's outcome, so a caller can tell which files were verified,
/// which were never reached, and whether any worker hit an integrity failure.
#[derive(Debug)]
pub struct DownloadReport {
    /// Counts over the verified files.
    pub summary: DownloadSummary,
    /// One outcome per manifest artifact, in manifest order.
    pub outcomes: Vec<FileOutcome>,
    /// The outcome that ended the run, in completion order: the first failure,
    /// or the first worker that saw the caller's cancellation. When the caller
    /// cancelled before any worker saw it, the first file left unverified.
    /// `None` only when every file was verified.
    pub first_failure: Option<usize>,
}

impl DownloadReport {
    /// The summary when every file was verified, else the error that ended the
    /// run. A file that is not verified without a recorded failure counts as
    /// cancelled.
    pub fn into_result(mut self) -> Result<DownloadSummary, DownloadError> {
        let Some(index) = self.first_failure.or_else(|| {
            self.outcomes
                .iter()
                .position(|outcome| !matches!(outcome, FileOutcome::Verified))
        }) else {
            return Ok(self.summary);
        };
        Err(
            match std::mem::replace(&mut self.outcomes[index], FileOutcome::NotStarted) {
                FileOutcome::Failed(error) => error,
                FileOutcome::Cancelled | FileOutcome::Verified | FileOutcome::NotStarted => {
                    DownloadError::Cancelled
                }
            },
        )
    }
}

/// Why a request failed before any HTTP answer arrived. No URL is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportFailure {
    Dns,
    Connect,
    Tls,
    Timeout,
    /// The connection was closed or reset after it was established, before or
    /// during the response.
    Interrupted,
    /// Anything else, such as a client that could not be built.
    Other,
}

impl fmt::Display for TransportFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dns => "DNS lookup failed",
            Self::Connect => "connection failed",
            Self::Tls => "TLS handshake failed",
            Self::Timeout => "timed out",
            Self::Interrupted => "connection was cut during the transfer",
            Self::Other => "request failed",
        })
    }
}

/// The server an artifact's last request reached or tried to reach. Only the
/// host is kept, because redirect URLs carry signed query strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteHost {
    pub host: String,
    /// The host is not the artifact URL's host, so a redirect led there.
    pub redirected: bool,
    /// Requests made for the artifact in this run, retries included.
    pub attempts: u32,
    /// Requests in this run that failed like the last one: with the same
    /// transport cause or HTTP status, at a redirect host if the last one was
    /// and at the artifact URL's host if it was not. At most `attempts`.
    pub failures: u32,
}

fn remote_suffix(remote: &Option<RemoteHost>) -> String {
    match remote {
        None => String::new(),
        Some(remote) if remote.attempts > 1 => {
            format!(" ({}, {} attempts)", remote.host, remote.attempts)
        }
        Some(remote) => format!(" ({})", remote.host),
    }
}

/// Why a model download may continue from a mirror: the artifact server is
/// unreachable or refuses the download. Integrity failures never qualify.
/// Each `failures` counts the requests that failed this way
/// ([`RemoteHost::failures`]), not every attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    Unreachable {
        host: String,
        failure: TransportFailure,
        failures: u32,
    },
    /// HTTP 401 or 403.
    AuthenticationRequired {
        host: String,
        status: u16,
        redirected: bool,
        failures: u32,
    },
    /// HTTP 451.
    LegalReasons { host: String },
    /// HTTP 5xx, after the retries.
    ServerError {
        host: String,
        status: u16,
        failures: u32,
    },
}

impl FallbackReason {
    pub fn host(&self) -> &str {
        match self {
            Self::Unreachable { host, .. }
            | Self::AuthenticationRequired { host, .. }
            | Self::LegalReasons { host }
            | Self::ServerError { host, .. } => host,
        }
    }
}

fn times(count: u32) -> String {
    match count {
        0 | 1 => String::new(),
        2 => " twice".into(),
        3 => " three times".into(),
        count => format!(" {count} times"),
    }
}

/// How the server failed, as the rest of a sentence that starts with its
/// name, for example "Hugging Face could not be reached (…)".
impl fmt::Display for FallbackReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable {
                host,
                failure,
                failures,
            } => match failure {
                TransportFailure::Dns => write!(
                    f,
                    "could not be reached (DNS lookup for {host} failed{})",
                    times(*failures)
                ),
                TransportFailure::Connect => {
                    write!(f, "could not be reached (connection to {host} failed)")
                }
                TransportFailure::Tls => {
                    write!(f, "could not be reached (TLS handshake with {host} failed)")
                }
                TransportFailure::Timeout => write!(f, "did not answer in time ({host})"),
                TransportFailure::Interrupted => {
                    write!(f, "cut the connection during a transfer ({host})")
                }
                TransportFailure::Other => write!(f, "could not be reached ({host})"),
            },
            Self::AuthenticationRequired { status: 401, .. } => f.write_str(
                "refused anonymous access (HTTP 401: sign-in required, or the repository is no longer public)",
            ),
            Self::AuthenticationRequired {
                host,
                status,
                redirected: true,
                failures,
            } => {
                write!(f, "refused access to this model (HTTP {status} from {host}")?;
                if *failures > 1 {
                    f.write_str(", also after a fresh request")?;
                }
                f.write_str(")")
            }
            Self::AuthenticationRequired { status, .. } => {
                write!(f, "refused access to this model (HTTP {status})")
            }
            Self::LegalReasons { .. } => {
                f.write_str("blocks this model for legal reasons (HTTP 451)")
            }
            Self::ServerError {
                status, failures, ..
            } => write!(f, "failed with HTTP {status}{}", times(*failures)),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("invalid download manifest: {0}")]
    InvalidManifest(&'static str),
    #[error("invalid download options: {0}")]
    InvalidOptions(&'static str),
    #[error("another downloader owns this destination")]
    Busy,
    #[error("download cancelled")]
    Cancelled,
    #[error("artifact download transport failed: {0}")]
    Transport(TransportFailure),
    #[error("artifact server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("invalid artifact response: {0}")]
    Protocol(&'static str),
    #[error("artifact length {actual} differs from pinned length {expected}")]
    Length { expected: u64, actual: u64 },
    #[error("artifact SHA256 differs from pinned digest")]
    DigestMismatch,
    #[error("artifact download worker stopped unexpectedly")]
    WorkerStopped,
    #[error("artifact destination is unsafe: {0}")]
    UnsafeDestination(&'static str),
    #[error("artifact filesystem operation failed: {0}")]
    Io(#[from] io::Error),
    #[error("artifact {path}: {source}{}", remote_suffix(.remote))]
    Artifact {
        path: String,
        /// Set for failures that a remote server caused: transport failures,
        /// HTTP statuses and invalid responses.
        remote: Option<RemoteHost>,
        #[source]
        source: Box<Self>,
    },
}

impl DownloadError {
    /// Why this failure allows a mirror to take over, or `None` when it does
    /// not. Only an artifact's unreachable or refusing server qualifies: a DNS
    /// failure (confirmed by the retry policy), a failed connection or TLS
    /// handshake, a timeout, a connection cut during the transfer, HTTP 401,
    /// 403 or 451, or 5xx after the retries. A size or SHA-256 mismatch is an
    /// integrity failure and never qualifies; neither do 404, 410, 429, other
    /// statuses, invalid responses, local I/O, a busy cache or cancellation.
    pub fn fallback_reason(&self) -> Option<FallbackReason> {
        let Self::Artifact {
            remote: Some(remote),
            source,
            ..
        } = self
        else {
            return None;
        };
        let host = remote.host.clone();
        let failures = remote.failures;
        match **source {
            Self::Transport(
                failure @ (TransportFailure::Dns
                | TransportFailure::Connect
                | TransportFailure::Tls
                | TransportFailure::Timeout
                | TransportFailure::Interrupted),
            ) => Some(FallbackReason::Unreachable {
                host,
                failure,
                failures,
            }),
            Self::HttpStatus(status @ (401 | 403)) => {
                Some(FallbackReason::AuthenticationRequired {
                    host,
                    status,
                    redirected: remote.redirected,
                    failures,
                })
            }
            Self::HttpStatus(451) => Some(FallbackReason::LegalReasons { host }),
            Self::HttpStatus(status @ 500..=599) => Some(FallbackReason::ServerError {
                host,
                status,
                failures,
            }),
            _ => None,
        }
    }

    /// Whether a server sent bytes that do not match the pinned size or SHA-256.
    pub fn is_integrity_failure(&self) -> bool {
        match self {
            Self::Artifact { source, .. } => source.is_integrity_failure(),
            Self::Length { .. } | Self::DigestMismatch => true,
            _ => false,
        }
    }

    fn caused_remotely(&self) -> bool {
        matches!(
            self,
            Self::Transport(_) | Self::HttpStatus(_) | Self::Protocol(_)
        )
    }
}

/// Downloader for a caller-owned generation directory. The caller activates
/// the generation separately after every artifact passes verification.
#[derive(Clone)]
pub struct Downloader {
    client: reqwest::Client,
    concurrency: usize,
    retry: Arc<RetryPolicy>,
}

impl fmt::Debug for Downloader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Downloader")
            .field("concurrency", &self.concurrency)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl Downloader {
    pub fn new(options: DownloadOptions) -> Result<Self, DownloadError> {
        Self::with_network(options, &Network::system())
    }

    pub(crate) fn with_network(
        options: DownloadOptions,
        network: &Network,
    ) -> Result<Self, DownloadError> {
        if !(1..=MAX_WORKERS).contains(&options.max_concurrency) {
            return Err(DownloadError::InvalidOptions(
                "worker count is outside the supported range",
            ));
        }
        options.retry.validate()?;
        Ok(Self {
            client: http::client(&options, network)?,
            concurrency: options.max_concurrency,
            retry: Arc::new(options.retry),
        })
    }

    /// Download the manifest into an existing private directory. Progress is
    /// serialized on the caller and emitted at a bounded cadence. The same
    /// destination can be reopened to reuse verified files and partials.
    /// Returns the first error in completion order.
    pub async fn download(
        &self,
        manifest: &ArtifactManifest,
        destination: &Path,
        cancellation: &DownloadCancellation,
        progress: impl FnMut(DownloadProgress),
    ) -> Result<DownloadSummary, DownloadError> {
        let summary = self
            .download_report(manifest, destination, cancellation, progress)
            .await?
            .into_result()?;
        check_cancelled(cancellation)?;
        Ok(summary)
    }

    /// Like [`Self::download`], but keeps every artifact's outcome. The error
    /// is for failures before any worker starts, such as a busy destination.
    pub async fn download_report(
        &self,
        manifest: &ArtifactManifest,
        destination: &Path,
        cancellation: &DownloadCancellation,
        progress: impl FnMut(DownloadProgress),
    ) -> Result<DownloadReport, DownloadError> {
        check_cancelled(cancellation)?;
        let destination = destination.to_path_buf();
        let cache = blocking(move || Cache::open(&destination).map(Arc::new)).await?;
        Ok(self
            .download_into(&cache, manifest, cancellation, progress)
            .await)
    }

    /// Run the workers against a cache the caller already holds, so the
    /// caller can keep the destination's lock across later steps.
    pub(crate) async fn download_into(
        &self,
        cache: &Arc<Cache>,
        manifest: &ArtifactManifest,
        cancellation: &DownloadCancellation,
        mut progress: impl FnMut(DownloadProgress),
    ) -> DownloadReport {
        let token = cancellation.child_token();
        let _cancel_on_drop = token.clone().drop_guard();
        let statistics = Arc::new(Statistics::new(manifest));
        let mut cadence = tokio::time::interval_at(
            tokio::time::Instant::now() + PROGRESS_INTERVAL,
            PROGRESS_INTERVAL,
        );
        cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut artifacts = manifest.artifacts.iter().enumerate();
        let mut workers = JoinSet::new();
        let mut running = HashMap::new();
        let mut outcomes = Outcomes::new(manifest.artifacts.len());
        progress(statistics.progress());
        loop {
            while !outcomes.stopped() && !token.is_cancelled() && workers.len() < self.concurrency {
                let Some((index, artifact)) = artifacts.next() else {
                    break;
                };
                let worker = Worker {
                    client: self.client.clone(),
                    cache: Arc::clone(cache),
                    artifact: artifact.clone(),
                    revision: manifest.revision.clone(),
                    token: token.clone(),
                    statistics: Arc::clone(&statistics),
                    index,
                    retry: Arc::clone(&self.retry),
                    host: None,
                };
                running.insert(workers.spawn(worker.run()).id(), index);
            }
            if workers.is_empty() {
                break;
            }
            tokio::select! {
                completed = workers.join_next_with_id() => {
                    let (id, result) = match completed.expect("worker exists") {
                        Ok((id, result)) => (id, result),
                        Err(error) => (error.id(), Err(DownloadError::WorkerStopped)),
                    };
                    let index = running.remove(&id).expect("every worker has an index");
                    if outcomes.record(index, result) {
                        token.cancel();
                    }
                }
                _ = cadence.tick() => progress(statistics.progress()),
            }
        }
        progress(statistics.progress());
        outcomes.into_report(statistics.summary())
    }
}

/// Worker results in completion order.
struct Outcomes {
    outcomes: Vec<FileOutcome>,
    first_failure: Option<usize>,
}

impl Outcomes {
    fn new(count: usize) -> Self {
        Self {
            outcomes: (0..count).map(|_| FileOutcome::NotStarted).collect(),
            first_failure: None,
        }
    }

    fn stopped(&self) -> bool {
        self.first_failure.is_some()
    }

    /// Record a worker's result. True when it is the first failure, after
    /// which no more workers start and the rest are cancelled.
    fn record(&mut self, index: usize, result: Result<(), DownloadError>) -> bool {
        let failed = result.is_err();
        self.outcomes[index] = match result {
            Ok(()) => FileOutcome::Verified,
            Err(DownloadError::Cancelled) => FileOutcome::Cancelled,
            Err(error) => FileOutcome::Failed(error),
        };
        if failed && self.first_failure.is_none() {
            self.first_failure = Some(index);
            return true;
        }
        false
    }

    fn into_report(mut self, summary: DownloadSummary) -> DownloadReport {
        if self.first_failure.is_none() {
            // No worker failed, so a file that is not verified never had a
            // worker: the caller cancelled before the first one started or
            // between two of them.
            for outcome in &mut self.outcomes {
                if matches!(outcome, FileOutcome::NotStarted) {
                    *outcome = FileOutcome::Cancelled;
                }
            }
            self.first_failure = self
                .outcomes
                .iter()
                .position(|outcome| !matches!(outcome, FileOutcome::Verified));
        }
        DownloadReport {
            summary,
            outcomes: self.outcomes,
            first_failure: self.first_failure,
        }
    }
}

struct Worker {
    client: reqwest::Client,
    cache: Arc<Cache>,
    artifact: Artifact,
    revision: String,
    token: DownloadCancellation,
    statistics: Arc<Statistics>,
    index: usize,
    retry: Arc<RetryPolicy>,
    /// The host of the latest request, which can be a redirect target.
    host: Option<String>,
}

impl Worker {
    async fn run(mut self) -> Result<(), DownloadError> {
        let mut attempts = 0;
        let mut used = RetriesUsed::default();
        // Each failed request's cause and whether a redirect led to its host.
        // The retry policy bounds the list to a few entries.
        let mut causes: Vec<(FailureCause, bool)> = Vec::new();
        loop {
            attempts += 1;
            self.host = None;
            let source = match self.run_inner().await {
                Ok(()) => return Ok(()),
                Err(DownloadError::Cancelled) => return Err(DownloadError::Cancelled),
                Err(source) => source,
            };
            if matches!(source, DownloadError::DigestMismatch) {
                self.statistics.available(self.index, 0);
            }
            let redirected = self
                .host
                .as_deref()
                .is_some_and(|host| self.artifact.redirected(host));
            let cause = (FailureCause::of(&source), redirected);
            causes.push(cause);
            if let Some(delay) = self.retry.next_delay(&source, redirected, &mut used) {
                if !delay.is_zero() {
                    tokio::select! {
                        biased;
                        _ = self.token.cancelled() => return Err(DownloadError::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                check_cancelled(&self.token)?;
                continue;
            }
            let failures = causes.iter().filter(|other| **other == cause).count() as u32;
            let remote = self
                .host
                .take()
                .filter(|_| source.caused_remotely())
                .map(|host| RemoteHost {
                    host,
                    redirected,
                    attempts,
                    failures,
                });
            return Err(DownloadError::Artifact {
                path: self.artifact.path,
                remote,
                source: Box::new(source),
            });
        }
    }

    async fn run_inner(&mut self) -> Result<(), DownloadError> {
        let (cache, artifact, revision, cancel) = (
            self.cache.clone(),
            self.artifact.clone(),
            self.revision.clone(),
            self.token.clone(),
        );
        let Some(mut partial) =
            blocking(move || cache.prepare(&artifact, &revision, &cancel)).await?
        else {
            self.statistics
                .verified(self.index, self.artifact.size, true);
            return Ok(());
        };
        if partial.offset() == self.artifact.size && partial.was_complete() {
            let (expected, token) = (self.artifact.clone(), self.token.clone());
            blocking(move || partial.publish(&expected, &token)).await?;
            self.statistics
                .verified(self.index, self.artifact.size, false);
            return Ok(());
        }
        self.statistics.available(self.index, partial.offset());
        let resume = partial
            .etag()
            .filter(|_| partial.offset() > 0)
            .map(|etag| (partial.offset(), etag));
        let mut transfer = http::transfer(
            &self.client,
            &self.artifact,
            resume,
            &self.token,
            &mut self.host,
        )
        .await?;
        if transfer.offset == 0 {
            self.statistics.available(self.index, 0);
            let etag = transfer.etag.take();
            partial = blocking(move || partial.restart(etag)).await?;
        }
        loop {
            let chunk = tokio::select! {
                biased;
                _ = self.token.cancelled() => Err(DownloadError::Cancelled),
                result = transfer.response.chunk() => result.map_err(|error| {
                    DownloadError::Transport(http::classify_body_error(&error))
                }),
            };
            let Some(chunk) = (match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    blocking(move || partial.flush()).await?;
                    return Err(error);
                }
            }) else {
                break;
            };
            let additional = chunk.len() as u64;
            self.statistics.transferred(additional);
            let expected = self.artifact.size;
            let actual = partial.offset().saturating_add(additional);
            if additional > expected - partial.offset() {
                blocking(move || partial.flush()).await?;
                return Err(DownloadError::Length { expected, actual });
            }
            partial = blocking(move || partial.append(&chunk)).await?;
            self.statistics.available(self.index, partial.offset());
        }
        let (expected, token) = (self.artifact.clone(), self.token.clone());
        blocking(move || partial.publish(&expected, &token)).await?;
        self.statistics
            .verified(self.index, self.artifact.size, false);
        Ok(())
    }
}

pub(crate) async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, DownloadError> + Send + 'static,
) -> Result<T, DownloadError> {
    spawn_blocking(operation)
        .await
        .map_err(|_| DownloadError::WorkerStopped)?
}

pub(crate) fn check_cancelled(token: &DownloadCancellation) -> Result<(), DownloadError> {
    if token.is_cancelled() {
        Err(DownloadError::Cancelled)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct FileStatistics {
    available: u64,
    verified: bool,
    cached: bool,
}

struct Statistics {
    total: u64,
    start: Instant,
    state: std::sync::Mutex<Totals>,
}

struct Totals {
    files: Vec<FileStatistics>,
    transferred: u64,
}

impl Statistics {
    fn new(manifest: &ArtifactManifest) -> Self {
        Self {
            total: manifest.bytes,
            start: Instant::now(),
            state: std::sync::Mutex::new(Totals {
                files: vec![FileStatistics::default(); manifest.artifacts.len()],
                transferred: 0,
            }),
        }
    }
    fn available(&self, index: usize, bytes: u64) {
        self.state.lock().expect("statistics lock").files[index].available = bytes;
    }
    fn verified(&self, index: usize, bytes: u64, cached: bool) {
        self.state.lock().expect("statistics lock").files[index] = FileStatistics {
            available: bytes,
            verified: true,
            cached,
        };
    }
    fn transferred(&self, bytes: u64) {
        let mut state = self.state.lock().expect("statistics lock");
        state.transferred = state.transferred.saturating_add(bytes);
    }
    fn progress(&self) -> DownloadProgress {
        let state = self.state.lock().expect("statistics lock");
        let files = &state.files;
        let available_bytes = files.iter().map(|file| file.available).sum();
        let verified_bytes = files
            .iter()
            .filter(|file| file.verified)
            .map(|file| file.available)
            .sum();
        let verified_files = files.iter().filter(|file| file.verified).count();
        let transferred_bytes = state.transferred;
        let bytes_per_second =
            transferred_bytes as f64 / self.start.elapsed().as_secs_f64().max(0.001);
        let eta = if verified_files == files.len() {
            Some(Duration::ZERO)
        } else if bytes_per_second > 0.0 && self.total > available_bytes {
            Duration::try_from_secs_f64((self.total - available_bytes) as f64 / bytes_per_second)
                .ok()
        } else {
            None
        };
        DownloadProgress {
            total_bytes: self.total,
            available_bytes,
            verified_bytes,
            transferred_bytes,
            total_files: files.len(),
            verified_files,
            bytes_per_second,
            eta,
            swarm: None,
        }
    }
    fn summary(&self) -> DownloadSummary {
        let state = self.state.lock().expect("statistics lock");
        let cached_files = state.files.iter().filter(|file| file.cached).count();
        let verified_files = state.files.iter().filter(|file| file.verified).count();
        DownloadSummary {
            cached_files,
            downloaded_files: verified_files - cached_files,
            transferred_bytes: state.transferred,
        }
    }
}

fn identity(parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    for data in parts {
        hash.update((data.len() as u64).to_be_bytes());
        hash.update(data);
    }
    digest_hex(hash)
}

fn digest_hex(hash: Sha256) -> String {
    use fmt::Write as _;
    let mut encoded = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(&mut encoded, "{byte:02x}").expect("write to String");
    }
    encoded
}
