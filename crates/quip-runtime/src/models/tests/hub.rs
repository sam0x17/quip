//! A loopback Hugging Face for model job tests: each model's files at
//! `/<model>/<path>`, with strong ETags and range resumes, and scripted
//! refusals, cut transfers, stalls and redirects. The source that points
//! the service at it verifies by hashing the small files it serves.

use super::super::{
    disk::{DiskSpace, Space},
    source::{ModelPlan, ModelSource, PlanError},
};
use quip_models::{
    catalog::catalog_entry,
    download::{Artifact, ArtifactManifest, DownloadCancellation, DownloadProgress},
};
use quip_test_support::http::{Body, CapturedRequest, FakeHttp, Framing, Reply, WireFault};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// A pause no test waits out.
pub(super) const STALL: Duration = Duration::from_secs(3600);

/// The large file of every fixture model, which faults usually target.
pub(super) const WEIGHTS: &str = "model-00001-of-00001.safetensors";
pub(super) const WEIGHTS_BYTES: usize = 256 * 1024;

/// What the hub does with the next request for a path, instead of serving
/// it.
#[derive(Clone, Debug)]
pub(super) enum Fault {
    /// Send this many body bytes, then close the connection.
    Cut(usize),
    /// Send this many body bytes, then the rest after this long.
    Pause(usize, Duration),
    /// Serve the file with its first byte changed.
    Corrupt,
    /// Answer 302 to this target on the same server.
    Redirect(String),
}

#[derive(Default)]
struct Script {
    /// Faults for the next requests to a path, in order.
    once: HashMap<String, VecDeque<Fault>>,
    /// A status every request to a path gets.
    always: HashMap<String, u16>,
}

pub(super) struct Hub {
    pub(super) http: FakeHttp,
    script: Arc<Mutex<Script>>,
}

/// The bytes of `model`'s file `path`, different for every model and file.
pub(super) fn content(model: &str, path: &str) -> Vec<u8> {
    let size = if path == WEIGHTS { WEIGHTS_BYTES } else { 300 };
    let seed = format!("{model}/{path}:");
    seed.bytes().cycle().take(size).collect()
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) const FILES: [&str; 2] = ["config.json", WEIGHTS];

impl Hub {
    pub(super) async fn start() -> Self {
        let script = Arc::new(Mutex::new(Script::default()));
        let answers = Arc::clone(&script);
        let http = FakeHttp::respond_with(move |request| answer(&answers, request)).await;
        Self { http, script }
    }

    /// `/<model>/<file>`.
    pub(super) fn path(model: &str, file: &str) -> String {
        format!("/{model}/{file}")
    }

    pub(super) fn fault(&self, path: &str, fault: Fault) {
        self.script
            .lock()
            .unwrap()
            .once
            .entry(path.to_owned())
            .or_default()
            .push_back(fault);
    }

    pub(super) fn always(&self, path: &str, status: u16) {
        self.script
            .lock()
            .unwrap()
            .always
            .insert(path.to_owned(), status);
    }

    /// The requests for `path` so far.
    pub(super) fn requests_for(&self, path: &str) -> Vec<CapturedRequest> {
        self.http
            .requests()
            .into_iter()
            .filter(|request| request.path() == path)
            .collect()
    }
}

fn answer(script: &Mutex<Script>, request: &CapturedRequest) -> Result<Reply, String> {
    let path = request.path().to_owned();
    let fault = {
        let mut script = script.lock().unwrap();
        if let Some(status) = script.always.get(&path) {
            return Ok(Reply::new(*status, Body::Raw(Vec::new())));
        }
        script.once.get_mut(&path).and_then(VecDeque::pop_front)
    };
    if let Some(Fault::Redirect(target)) = &fault {
        return Ok(Reply::new(302, Body::Raw(Vec::new())).with_header("Location", target));
    }
    let mut parts = path.trim_start_matches('/').splitn(2, '/');
    let (Some(model), Some(file)) = (parts.next(), parts.next()) else {
        return Ok(Reply::new(404, Body::Raw(Vec::new())));
    };
    if !FILES.contains(&file) {
        return Ok(Reply::new(404, Body::Raw(Vec::new())));
    }
    let bytes = content(model, file);
    let etag = format!("\"{}\"", sha256_hex(&bytes));
    let resume = request
        .header("range")
        .and_then(|range| range.strip_prefix("bytes="))
        .and_then(|range| range.strip_suffix('-'))
        .and_then(|offset| offset.parse::<usize>().ok())
        .filter(|offset| *offset < bytes.len() && request.header("if-range") == Some(&etag));
    let (status, body, range) = match resume {
        Some(offset) => (
            206,
            bytes[offset..].to_vec(),
            Some(format!(
                "bytes {offset}-{}/{}",
                bytes.len() - 1,
                bytes.len()
            )),
        ),
        None => (200, bytes, None),
    };
    let mut reply = match fault {
        Some(Fault::Pause(sent, pause)) => {
            let sent = sent.min(body.len());
            Reply::new(
                status,
                Body::Chunks(vec![body[..sent].to_vec(), body[sent..].to_vec()]),
            )
            .with_framing(Framing::ContentLength)
            .with_header("Content-Type", "application/octet-stream")
            .with_schedule(vec![Duration::ZERO, pause])
        }
        Some(Fault::Corrupt) => {
            let mut body = body;
            body[0] ^= 0xff;
            Reply::new(status, Body::Raw(body))
        }
        Some(Fault::Cut(sent)) => {
            Reply::new(status, Body::Raw(body)).with_fault(WireFault::TruncateAfter(sent))
        }
        _ => Reply::new(status, Body::Raw(body)),
    };
    reply = reply.with_header("ETag", &etag);
    if let Some(range) = range {
        reply = reply.with_header("Content-Range", &range);
    }
    Ok(reply)
}

/// The catalog's models with fixture files on the hub, verified by hashing
/// them; a verified directory is remembered in place of a receipt.
pub(super) struct HubSource {
    base: String,
    receipts: Mutex<BTreeMap<String, PathBuf>>,
}

impl HubSource {
    pub(super) fn new(hub: &Hub) -> Self {
        Self {
            base: hub.http.url(""),
            receipts: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) fn manifest(&self, model: &str) -> ArtifactManifest {
        let artifacts = FILES
            .iter()
            .map(|file| {
                let bytes = content(model, file);
                Artifact::new(
                    *file,
                    &format!("{}{}", self.base, Hub::path(model, file)),
                    bytes.len() as u64,
                    &sha256_hex(&bytes),
                )
                .unwrap()
            })
            .collect();
        ArtifactManifest::new("fixture-revision", artifacts).unwrap()
    }
}

impl ModelSource for HubSource {
    fn plan(&self, model: &str) -> Result<ModelPlan, PlanError> {
        let entry = catalog_entry(model).ok_or(PlanError::UnknownModel)?;
        Ok(ModelPlan {
            entry,
            name: format!("Fixture {model}"),
            manifest: self.manifest(model),
        })
    }

    fn verified(&self, _config: &Path, model: &str, directory: &Path) -> Option<PathBuf> {
        let canonical = directory.canonicalize().ok()?;
        self.receipts
            .lock()
            .unwrap()
            .get(model)
            .filter(|verified| **verified == canonical)
            .cloned()
    }

    fn verify(
        &self,
        _config: &Path,
        model: &str,
        directory: &Path,
        cancellation: &DownloadCancellation,
        progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<PathBuf, String> {
        let manifest = self.manifest(model);
        let total = manifest.total_bytes();
        let mut hashed = 0;
        let verified = manifest
            .verify_existing(directory, cancellation, |artifact| {
                hashed += artifact.size();
                progress(DownloadProgress {
                    total_bytes: total,
                    available_bytes: hashed,
                    verified_bytes: hashed,
                    transferred_bytes: 0,
                    total_files: manifest.artifacts().len(),
                    verified_files: 0,
                    bytes_per_second: 0.0,
                    eta: None,
                    swarm: None,
                });
            })
            .map_err(|error| error.to_string())?;
        self.receipts
            .lock()
            .unwrap()
            .insert(model.to_owned(), verified.clone());
        Ok(verified)
    }
}

/// Free space from a script: each answer in turn, then the last one again.
pub(super) struct FakeDisk {
    answers: Mutex<VecDeque<u64>>,
    last: AtomicU64,
}

impl FakeDisk {
    pub(super) const TOTAL: u64 = 100 << 30;

    pub(super) fn free(free: u64) -> Self {
        Self::answers([free])
    }

    pub(super) fn answers(answers: impl IntoIterator<Item = u64>) -> Self {
        let answers: VecDeque<u64> = answers.into_iter().collect();
        let last = *answers.back().expect("at least one answer");
        Self {
            answers: Mutex::new(answers),
            last: AtomicU64::new(last),
        }
    }
}

impl DiskSpace for FakeDisk {
    fn space(&self, _path: &Path) -> io::Result<Space> {
        let free = match self.answers.lock().unwrap().pop_front() {
            Some(free) => {
                self.last.store(free, Ordering::SeqCst);
                free
            }
            None => self.last.load(Ordering::SeqCst),
        };
        Ok(Space {
            free,
            total: Self::TOTAL,
        })
    }
}
