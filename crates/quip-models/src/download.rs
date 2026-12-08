//! Download immutable artifacts into a private staging directory. Individual
//! files are published only after verification. Use the completed manifest as
//! a prerequisite for backend activation.

mod cache;
mod http;

use crate::ProxyPolicy;
use cache::Cache;
use reqwest::{Url, header::HeaderValue};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::task::{JoinSet, spawn_blocking};

pub use tokio_util::sync::CancellationToken as DownloadCancellation;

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

fn valid_download_url(url: &Url) -> bool {
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    (url.scheme() == "https" || (url.scheme() == "http" && loopback))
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
        let mut paths = BTreeMap::<String, (&str, bool)>::new();
        let mut bytes = 0u64;
        for artifact in &artifacts {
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
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            max_concurrency: 4,
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(60),
            proxy: ProxyPolicy::Disabled,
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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DownloadSummary {
    pub cached_files: usize,
    pub downloaded_files: usize,
    pub transferred_bytes: u64,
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
    #[error("artifact download transport failed")]
    Transport,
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
    #[error("artifact {path}: {source}")]
    Artifact {
        path: String,
        #[source]
        source: Box<Self>,
    },
}

/// Downloader for a caller-owned generation directory. The caller activates
/// the generation separately after every artifact passes verification.
#[derive(Clone)]
pub struct Downloader {
    client: reqwest::Client,
    concurrency: usize,
}

impl fmt::Debug for Downloader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Downloader")
            .field("concurrency", &self.concurrency)
            .finish_non_exhaustive()
    }
}

impl Downloader {
    pub fn new(options: DownloadOptions) -> Result<Self, DownloadError> {
        if !(1..=MAX_WORKERS).contains(&options.max_concurrency) {
            return Err(DownloadError::InvalidOptions(
                "worker count is outside the supported range",
            ));
        }
        Ok(Self {
            client: http::client(&options)?,
            concurrency: options.max_concurrency,
        })
    }

    /// Download the manifest into an existing private directory. Progress is
    /// serialized on the caller and emitted at a bounded cadence. The same
    /// destination can be reopened to reuse verified files and partials.
    pub async fn download(
        &self,
        manifest: &ArtifactManifest,
        destination: &Path,
        cancellation: &DownloadCancellation,
        mut progress: impl FnMut(DownloadProgress),
    ) -> Result<DownloadSummary, DownloadError> {
        check_cancelled(cancellation)?;
        let destination = destination.to_path_buf();
        let cache = blocking(move || Cache::open(&destination).map(Arc::new)).await?;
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
        let mut outcome = Ok(());
        progress(statistics.progress());
        loop {
            while outcome.is_ok() && !token.is_cancelled() && workers.len() < self.concurrency {
                let Some((index, artifact)) = artifacts.next() else {
                    break;
                };
                let worker = Worker {
                    client: self.client.clone(),
                    cache: Arc::clone(&cache),
                    artifact: artifact.clone(),
                    revision: manifest.revision.clone(),
                    token: token.clone(),
                    statistics: Arc::clone(&statistics),
                    index,
                };
                workers.spawn(worker.run());
            }
            if workers.is_empty() {
                break;
            }
            tokio::select! {
                completed = workers.join_next() => {
                    let result = completed.expect("worker exists").unwrap_or(Err(DownloadError::WorkerStopped));
                    if result.is_err() && outcome.is_ok() {
                        outcome = result;
                        token.cancel();
                    }
                }
                _ = cadence.tick() => progress(statistics.progress()),
            }
        }
        progress(statistics.progress());
        outcome?;
        check_cancelled(cancellation)?;
        Ok(statistics.summary())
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
}

impl Worker {
    async fn run(self) -> Result<(), DownloadError> {
        self.run_inner().await.map_err(|source| {
            if matches!(source, DownloadError::Cancelled) {
                return source;
            }
            if matches!(source, DownloadError::DigestMismatch) {
                self.statistics.available(self.index, 0);
            }
            DownloadError::Artifact {
                path: self.artifact.path,
                source: Box::new(source),
            }
        })
    }

    async fn run_inner(&self) -> Result<(), DownloadError> {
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
        let mut transfer =
            http::transfer(&self.client, &self.artifact, resume, &self.token).await?;
        if transfer.offset == 0 {
            self.statistics.available(self.index, 0);
            let etag = transfer.etag.take();
            partial = blocking(move || partial.restart(etag)).await?;
        }
        loop {
            let chunk = tokio::select! {
                biased;
                _ = self.token.cancelled() => Err(DownloadError::Cancelled),
                result = transfer.response.chunk() => result.map_err(|_| DownloadError::Transport),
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

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, DownloadError> + Send + 'static,
) -> Result<T, DownloadError> {
    spawn_blocking(operation)
        .await
        .map_err(|_| DownloadError::WorkerStopped)?
}

fn check_cancelled(token: &DownloadCancellation) -> Result<(), DownloadError> {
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
        }
    }
    fn summary(&self) -> DownloadSummary {
        let state = self.state.lock().expect("statistics lock");
        let cached_files = state.files.iter().filter(|file| file.cached).count();
        DownloadSummary {
            cached_files,
            downloaded_files: state.files.len() - cached_files,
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
