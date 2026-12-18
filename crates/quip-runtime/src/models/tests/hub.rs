//! A loopback Hugging Face for model job tests: each model's files at
//! `/<model>/<path>`, with strong ETags and range resumes, and scripted
//! refusals, cut transfers, stalls and redirects. The source that points
//! the service at it verifies by hashing the small files it serves, and
//! can hold a model's plans so a test can act while the service waits.
//!
//! The server is this file's own rather than the workspace's test harness:
//! these are unit tests of a published crate, whose package Cargo builds
//! without the harness.

use super::super::{
    disk::{DiskSpace, Space},
    source::{ModelPlan, ModelSource, PlanError},
};
use quip_models::{
    catalog::catalog_entry,
    download::{Artifact, ArtifactManifest, DownloadCancellation, DownloadProgress},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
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
    pub(super) http: Http,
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
        let http = Http::start(move |request| answer(&answers, request)).await;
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
    pub(super) fn requests_for(&self, path: &str) -> Vec<Request> {
        self.http
            .requests()
            .into_iter()
            .filter(|request| request.path() == path)
            .collect()
    }
}

fn answer(script: &Mutex<Script>, request: &Request) -> Reply {
    let path = request.path().to_owned();
    let fault = {
        let mut script = script.lock().unwrap();
        if let Some(status) = script.always.get(&path) {
            return Reply::new(*status, Vec::new());
        }
        script.once.get_mut(&path).and_then(VecDeque::pop_front)
    };
    if let Some(Fault::Redirect(target)) = &fault {
        return Reply::new(302, Vec::new()).with_header("Location", target);
    }
    let mut parts = path.trim_start_matches('/').splitn(2, '/');
    let (Some(model), Some(file)) = (parts.next(), parts.next()) else {
        return Reply::new(404, Vec::new());
    };
    if !FILES.contains(&file) {
        return Reply::new(404, Vec::new());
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
        Some(Fault::Pause(sent, pause)) => Reply {
            pause: Some((sent.min(body.len()), pause)),
            ..Reply::new(status, body)
        },
        Some(Fault::Corrupt) => {
            let mut body = body;
            body[0] ^= 0xff;
            Reply::new(status, body)
        }
        Some(Fault::Cut(sent)) => Reply {
            cut: Some(sent),
            ..Reply::new(status, body)
        },
        _ => Reply::new(status, body),
    };
    reply = reply.with_header("ETag", &etag);
    if let Some(range) = range {
        reply = reply.with_header("Content-Range", &range);
    }
    reply
}

/// A request the hub read, in arrival order.
#[derive(Clone, Debug)]
pub(super) struct Request {
    /// The path and any query.
    pub(super) target: String,
    /// Header names and values as sent.
    headers: Vec<(String, String)>,
}

impl Request {
    /// The target without its query.
    pub(super) fn path(&self) -> &str {
        self.target
            .split_once('?')
            .map_or(self.target.as_str(), |(path, _)| path)
    }

    /// The first header with this name, compared without case.
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A reply with a `Content-Length` for its whole body, sent whole unless
/// `cut` or `pause` says otherwise.
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Send this many body bytes, then close the connection.
    cut: Option<usize>,
    /// Send this many body bytes, then the rest after this long.
    pause: Option<(usize, Duration)>,
}

impl Reply {
    fn new(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body,
            cut: None,
            pause: None,
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

type Answer = dyn Fn(&Request) -> Reply + Send + Sync;

/// A loopback HTTP/1.1 server that reads one request from each connection,
/// records it and sends the reply `answer` gives, then closes. Dropping it
/// closes the listener and every connection, paused ones too.
pub(super) struct Http {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    task: JoinHandle<()>,
}

impl Http {
    async fn start(answer: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let answer: Arc<Answer> = Arc::new(answer);
        let recorded = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                connections.spawn(serve(stream, Arc::clone(&answer), Arc::clone(&recorded)));
                while connections.try_join_next().is_some() {}
            }
        });
        Self {
            address,
            requests,
            task,
        }
    }

    /// `http://127.0.0.1:<port><path>`.
    pub(super) fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// Every request read so far, in arrival order.
    pub(super) fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(stream: TcpStream, answer: Arc<Answer>, requests: Arc<Mutex<Vec<Request>>>) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
        return;
    }
    let target = line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let request = Request { target, headers };
    let length = request
        .header("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if reader.read_exact(&mut vec![0; length]).await.is_err() {
        return;
    }
    requests.lock().unwrap().push(request.clone());
    let reply = answer(&request);
    let mut stream = reader.into_inner();
    let reason = match reply.status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        403 => "Forbidden",
        404 => "Not Found",
        451 => "Unavailable For Legal Reasons",
        503 => "Service Unavailable",
        _ => "Fixture",
    };
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", reply.status);
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        reply.body.len()
    ));
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let body = &reply.body;
    let written = match (reply.cut, reply.pause) {
        (Some(sent), _) => stream.write_all(&body[..sent.min(body.len())]).await,
        (None, Some((sent, pause))) => {
            if stream.write_all(&body[..sent]).await.is_err() || stream.flush().await.is_err() {
                return;
            }
            tokio::time::sleep(pause).await;
            stream.write_all(&body[sent..]).await
        }
        (None, None) => stream.write_all(body).await,
    };
    if written.is_ok() && stream.flush().await.is_ok() {
        let _ = stream.shutdown().await;
    }
}

/// The catalog's models with fixture files on the hub, verified by hashing
/// them; a verified directory is remembered in place of a receipt.
pub(super) struct HubSource {
    base: String,
    receipts: Mutex<BTreeMap<String, PathBuf>>,
    /// The model whose plans wait while a test holds them.
    held: Mutex<Option<String>>,
    released: Condvar,
    /// Plans waiting for the hold to end.
    waiting: AtomicUsize,
}

/// Plans of a model wait while this lives, even when a test fails.
pub(super) struct HeldPlans<'a>(&'a HubSource);

impl Drop for HeldPlans<'_> {
    fn drop(&mut self) {
        *self.0.held.lock().unwrap() = None;
        self.0.released.notify_all();
    }
}

impl HubSource {
    pub(super) fn new(hub: &Hub) -> Self {
        Self {
            base: hub.http.url(""),
            receipts: Mutex::new(BTreeMap::new()),
            held: Mutex::new(None),
            released: Condvar::new(),
            waiting: AtomicUsize::new(0),
        }
    }

    /// Make every plan of `model`, which the service makes on a blocking
    /// thread, wait until the hold is dropped.
    pub(super) fn hold_plans(&self, model: &str) -> HeldPlans<'_> {
        *self.held.lock().unwrap() = Some(model.to_owned());
        HeldPlans(self)
    }

    /// How many plans wait for a hold to end.
    pub(super) fn held_plans(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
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
        let mut held = self.held.lock().unwrap();
        if held.as_deref() == Some(model) {
            self.waiting.fetch_add(1, Ordering::SeqCst);
            while held.as_deref() == Some(model) {
                held = self.released.wait(held).unwrap();
            }
            self.waiting.fetch_sub(1, Ordering::SeqCst);
        }
        drop(held);
        let entry = catalog_entry(model).ok_or(PlanError::UnknownModel)?;
        Ok(ModelPlan {
            entry,
            name: format!("Fixture {model}"),
            manifest: self.manifest(model),
        })
    }

    fn verified(
        &self,
        _config: &Path,
        model: &str,
        directory: &Path,
    ) -> Option<crate::models::storage::Installation> {
        let canonical = directory.canonicalize().ok()?;
        self.receipts
            .lock()
            .unwrap()
            .get(model)
            .filter(|verified| **verified == canonical)
            .map(|verified| crate::models::storage::Installation {
                location: verified.clone(),
                name: format!("Fixture {model}"),
                manifest: self.manifest(model),
            })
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
