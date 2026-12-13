//! Calibration (CP §12.2): what a Codex version does with what the pipe
//! sends, checked once per version and binary against a private
//! `codex app-server` that touches nothing of the user's.
//!
//! The runner starts `<codex> app-server` over stdio with a cleared
//! environment: a fresh temporary `CODEX_HOME` holding no credentials, a
//! temporary `HOME` and `TMPDIR`, a minimal `PATH`. The temporary
//! `config.toml` points a custom provider at [`Loopback`], Quip's fake
//! Responses server on 127.0.0.1, names an unreachable provider, turns
//! plugins and apps off at the server level, and sets a canary `notify`
//! program and canary `developer_instructions`. No model call is made and
//! nothing connects anywhere but loopback. The scenarios, on threads
//! started exactly as the pipe starts them:
//!
//! 1. a fresh thread: the `thread/start` answer, the echoes of a fixed
//!    history that exercises Codex's normalizations (ids, history
//!    metadata, reasoning, images at the model's detail, calls and
//!    outputs) audited as the pipe audits them, and one request equal to
//!    the echoes as Codex sends them to a provider other than OpenAI: apart
//!    from ids, without the history metadata, and on a Responses Lite model
//!    without image `detail`;
//! 2. two calls held and answered: one next request, equal to the first
//!    plus the calls and their outputs, apart from ids;
//! 3. an inject on the idle thread: the next request extends the last by
//!    exactly the response and the new item;
//! 4. an interrupt of a stalled response: the turn ends interrupted and no
//!    further request follows;
//! 5. a 429 with retries off: one request, and no retry;
//! 6. an unreachable provider: a connection failure within 60 s;
//! 7. the canaries: the `notify` program never ran and the canary text is
//!    in no request.
//!
//! When `thread/start` refuses `experimentalRawEvents`, the scenarios run
//! without it and without the echo checks, the request captures standing in
//! for them, and the record says raw events are off: the degrade path is
//! allowed for that version only then (CP §12.4).
//!
//! A [`CalibrationRecord`] is kept per version and binary in
//! `$QUIP_STATE/codex-pipe/calibration/<version>-<binary sha16>.json`,
//! owner-only, and holds for the Quip version that ran it: another Quip
//! calibrates again. A run that fails for its surroundings rather than for
//! anything Codex did ([`environmental`]: no scratch directory, loopback
//! server or temporary config, a private server that didn't start,
//! initialize or stay up, a wait that ran out of time) isn't kept: the pipe
//! calibrates again later.

use super::{
    audit::{self, Scaffold},
    catalog::create_private_dir,
    encode::{self, ImageDetail},
    loopback::{Loopback, Reply},
    project::history_name,
};
use quip_codex_pipe::{
    CodexVersion, ConnectOptions, Connection, Error as PipeError, ServiceTier, ThreadConfig,
    ThreadEvent, ThreadEvents, ThreadNotification, ThreadStart, ThreadStarted, ToolCallAnswer,
    ToolOutput, TurnStatus,
    tools::{DynamicTool, ToolNamespace},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::process::Command;

/// The Codex versions the pipe was tested with (CP §12.3): those its
/// real-binary calibration gate (`tests/codex_pipe_real.rs`) passed on. It
/// is its own list: [`quip_external_config::codex::TESTED_CODEX_VERSIONS`]
/// names the versions whose configuration reading the profiles gate passed
/// on. Each list requires its own offline test.
pub const TESTED_CODEX_PIPE: &[&str] = &["0.175.0", "0.177.3", "0.177.4"];

/// The oldest Codex version the pipe runs on (CP §12.3).
pub const MIN_CODEX_PIPE: &str = "0.175.0";

/// The calibration records' directory under `$QUIP_STATE/codex-pipe`.
pub const CALIBRATION_DIR: &str = "calibration";

/// How long one calibration may take in all.
pub const CALIBRATION_LIMIT: Duration = Duration::from_secs(120);

/// How long a `codex --version` may take: long enough for the first run of
/// a freshly updated binary, which the OS may scan before it starts, on a
/// loaded machine.
pub(crate) const VERSION_LIMIT: Duration = Duration::from_secs(20);

/// How long each wait inside a calibration may take.
const STEP: Duration = Duration::from_secs(10);

/// How long calibration watches for a request that shouldn't come.
const QUIET: Duration = Duration::from_millis(800);

/// What an unreachable provider must fail within (CP §12.2 scenario 6).
const UNREACHABLE_LIMIT: Duration = Duration::from_secs(60);

/// The tool calibration threads declare.
const PROBE: &str = "probe";

/// The base instructions calibration threads start with.
const BASE_INSTRUCTIONS: &str = "You are Quip's calibration.";

// The failures of a run's surroundings rather than of anything Codex did
// with what it was sent.
const NO_SCRATCH: &str = "no scratch directory";
const TOO_LONG: &str = "calibration took too long";
const NO_LOOPBACK: &str = "no loopback server";
const NO_UNREACHABLE: &str = "no unreachable port";
const NO_CONFIG: &str = "no temporary config";
const NOT_STARTED: &str = "codex app-server didn't start";
const NOT_INITIALIZED: &str = "codex app-server didn't initialize";
const CLOSED: &str = "the private server closed";
const WENT_QUIET: &str = "the private server went quiet";
const NO_ECHOES: &str = "the echoes never came";
const NO_FIRST_REQUEST: &str = "no first request";
const NO_IDLE_REQUEST: &str = "no request after an inject on an idle thread";
const SLOW_UNREACHABLE: &str = "an unreachable provider didn't fail within 60 s";
const VERSION_TOO_LONG: &str = "codex --version took too long";

const ENVIRONMENTAL: [&str; 14] = [
    NO_SCRATCH,
    TOO_LONG,
    NO_LOOPBACK,
    NO_UNREACHABLE,
    NO_CONFIG,
    NOT_STARTED,
    NOT_INITIALIZED,
    CLOSED,
    WENT_QUIET,
    NO_ECHOES,
    NO_FIRST_REQUEST,
    NO_IDLE_REQUEST,
    SLOW_UNREACHABLE,
    VERSION_TOO_LONG,
];

/// Whether `failure` is one of a run's surroundings rather than of anything
/// Codex did with what it was sent: the scratch directory, the loopback
/// servers or the temporary config couldn't be made, the private server
/// didn't start, initialize or stay up, or a wait ran out of time, as one
/// can on a loaded machine. Such a failure says nothing about the version:
/// it isn't kept, and calibration runs again later.
pub fn environmental(failure: &str) -> bool {
    ENVIRONMENTAL.contains(&failure)
}

/// The provider calibration threads sample from.
const LOOPBACK: &str = "quip-loopback";

static SCRATCH: AtomicU64 = AtomicU64::new(0);

/// One calibration's outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationRecord {
    /// The Codex version, as `codex --version` and the daemon report it.
    pub version: String,
    /// The first 16 hex characters of the binary's SHA-256.
    pub binary: String,
    pub passed: bool,
    /// Whether `thread/start` took `experimentalRawEvents`.
    pub raw_events: bool,
    /// What failed, by kind, never with content.
    pub failures: Vec<String>,
    /// The run failed for its surroundings ([`environmental`]): the record
    /// isn't kept, and calibration runs again later.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub environmental: bool,
    /// The Quip version that ran it, as it introduced itself to Codex: a
    /// record of another Quip's run, whose checks may differ, isn't used.
    #[serde(default)]
    pub quip: String,
    /// When it ran, in Unix milliseconds.
    pub at_ms: u64,
}

/// The records, under `$QUIP_STATE/codex-pipe/calibration`.
#[derive(Clone, Debug)]
pub struct CalibrationStore {
    directory: PathBuf,
}

impl CalibrationStore {
    /// The store under `state_dir` (`$QUIP_STATE/codex-pipe`).
    pub fn new(state_dir: &Path) -> Self {
        Self {
            directory: state_dir.join(CALIBRATION_DIR),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn path(&self, version: &str, binary: &str) -> Option<PathBuf> {
        let plain = |text: &str| {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        };
        (plain(version) && plain(binary))
            .then(|| self.directory.join(format!("{version}-{binary}.json")))
    }

    /// The record for `version` and `binary` that Quip `quip` made, when
    /// one was kept and reads.
    pub fn load(&self, version: &str, binary: &str, quip: &str) -> Option<CalibrationRecord> {
        let bytes = fs::read(self.path(version, binary)?).ok()?;
        serde_json::from_slice::<CalibrationRecord>(&bytes)
            .ok()
            .filter(|record| {
                record.version == version
                    && record.binary == binary
                    && record.quip == quip
                    && !record.environmental
            })
    }

    /// Keeps `record`, owner-only, through a temporary file renamed over
    /// the name. A record of an [`environmental`] failure is refused: it
    /// says nothing about the version.
    pub fn save(&self, record: &CalibrationRecord) -> io::Result<()> {
        if record.environmental {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let path = self
            .path(&record.version, &record.binary)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        create_private_dir(&self.directory)?;
        let temporary = self.directory.join(format!(
            ".{}.{}.tmp",
            std::process::id(),
            SCRATCH.fetch_add(1, Ordering::Relaxed)
        ));
        let bytes = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
        let written = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written
    }

    /// Forgets every record for `version`, so it calibrates again.
    pub fn forget(&self, version: &str) {
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return;
        };
        let prefix = format!("{version}-");
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".json"))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// A `codex` binary of a known version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexBinary {
    pub path: PathBuf,
    pub version: CodexVersion,
    /// The first 16 hex characters of the file's SHA-256.
    pub sha16: String,
}

/// A scratch directory under `parent`, owner-only, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> io::Result<Self> {
        create_private_dir(parent)?;
        let path = parent.join(format!(
            "run-{}-{}",
            std::process::id(),
            SCRATCH.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        create_private_dir(&path)?;
        for name in ["home", "user", "tmp", "work"] {
            create_private_dir(&path.join(name))?;
        }
        Ok(Self(path))
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn command(&self, binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .env_clear()
            .env("CODEX_HOME", self.home())
            .env("HOME", self.0.join("user"))
            .env("TMPDIR", self.0.join("tmp"))
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C")
            .current_dir(self.0.join("work"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The `codex` binary of `version`: `explicit` when given, else the first
/// `codex` on `path` (the daemon environment's `PATH` snapshot). Each
/// candidate's `--version` runs under a temporary `CODEX_HOME` in
/// `scratch`, since a `codex` run on the real home writes to it (EP
/// §4.1.4). `None` when no candidate reports `version`, or when the search
/// couldn't finish, such as when a candidate's `--version` ran out of time.
pub async fn find_binary(
    explicit: Option<&Path>,
    path: Option<&OsStr>,
    version: &CodexVersion,
    scratch: &Path,
) -> Option<CodexBinary> {
    search_binary(explicit, path, version, scratch, VERSION_LIMIT)
        .await
        .ok()
        .flatten()
}

/// As [`find_binary`], with each `--version` allowed `limit`, telling a
/// search that found nothing from one that couldn't finish: a candidate
/// whose `--version` ran out of time, unless a later one matched, or no
/// scratch directory, are [`environmental`] failures, so the pipe neither
/// takes the version as having no binary nor skips its calibration.
pub(crate) async fn search_binary(
    explicit: Option<&Path>,
    path: Option<&OsStr>,
    version: &CodexVersion,
    scratch: &Path,
    limit: Duration,
) -> Check<Option<CodexBinary>> {
    let mut candidates: Vec<PathBuf> = explicit.map(Path::to_owned).into_iter().collect();
    if let Some(path) = path {
        candidates.extend(
            std::env::split_paths(path)
                .filter(|directory| directory.is_absolute())
                .map(|directory| directory.join("codex")),
        );
    }
    let scratch = Scratch::new(scratch).map_err(|_| NO_SCRATCH)?;
    let mut timed_out = false;
    for candidate in candidates {
        let executable = fs::metadata(&candidate)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0);
        if !executable {
            continue;
        }
        let mut command = scratch.command(&candidate);
        command.arg("--version").stdout(Stdio::piped());
        let Ok(child) = quip_types::spawning::exclusive(|| command.spawn()) else {
            continue;
        };
        let output = match tokio::time::timeout(limit, child.wait_with_output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(_)) => continue,
            Err(_) => {
                timed_out = true;
                continue;
            }
        };
        let reported = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .last()
            .and_then(CodexVersion::parse);
        if reported.as_ref() != Some(version) {
            continue;
        }
        let Ok(bytes) = fs::read(&candidate) else {
            continue;
        };
        let digest = Sha256::digest(&bytes);
        return Ok(Some(CodexBinary {
            path: candidate,
            version: version.clone(),
            sha16: digest[..8]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        }));
    }
    if timed_out {
        Err(VERSION_TOO_LONG)
    } else {
        Ok(None)
    }
}

/// What calibration runs with: the pure catalog and model of the route
/// that asked, so the private server sees the thread shape the pipe uses.
#[derive(Clone, Copy, Debug)]
pub struct CalibrationTarget<'a> {
    pub catalog: &'a Path,
    pub model: &'a str,
    /// Whether the model's catalog entry sets `use_responses_lite`.
    pub lite: bool,
    /// Whether it sets `supports_image_detail_original`.
    pub original_detail: bool,
    pub client_version: &'a str,
}

impl CalibrationTarget<'_> {
    fn image_detail(&self) -> ImageDetail {
        ImageDetail::for_model(self.lite, self.original_detail)
    }
}

/// Runs calibration for `binary` with a scratch directory under
/// `scratch`. Never fails: a run that can't start or finish is a failed
/// record, marked [`CalibrationRecord::environmental`].
pub async fn calibrate(
    binary: &CodexBinary,
    target: CalibrationTarget<'_>,
    scratch: &Path,
) -> CalibrationRecord {
    let mut record = CalibrationRecord {
        version: binary.version.to_string(),
        binary: binary.sha16.clone(),
        passed: false,
        raw_events: true,
        failures: Vec::new(),
        environmental: false,
        quip: target.client_version.to_owned(),
        at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64),
    };
    let outcome = match Scratch::new(scratch) {
        Ok(scratch) => {
            match tokio::time::timeout(CALIBRATION_LIMIT, run(binary, target, &scratch)).await {
                Ok(outcome) => outcome,
                Err(_) => Err(TOO_LONG),
            }
        }
        Err(_) => Err(NO_SCRATCH),
    };
    match outcome {
        Ok(raw_events) => {
            record.passed = true;
            record.raw_events = raw_events;
        }
        Err(failure) => {
            record.environmental = environmental(failure);
            record.failures.push(failure.to_owned());
        }
    }
    record
}

type Check<T> = std::result::Result<T, &'static str>;

/// One private server and its loopback upstream.
struct Run<'a> {
    connection: Connection,
    upstream: Loopback,
    target: CalibrationTarget<'a>,
    cwd: PathBuf,
    raw_events: bool,
}

/// Runs the scenarios; `Ok` says whether raw events were on.
async fn run(
    binary: &CodexBinary,
    target: CalibrationTarget<'_>,
    scratch: &Scratch,
) -> Check<bool> {
    let upstream = Loopback::start().await.map_err(|_| NO_LOOPBACK)?;
    // A socket bound to the port that never listens holds it for the whole
    // run: a connection to it is refused, and no other socket on the host
    // can take the port before the unreachable scenario connects.
    let held = tokio::net::TcpSocket::new_v4()
        .and_then(|socket| {
            socket.bind((std::net::Ipv4Addr::LOCALHOST, 0).into())?;
            Ok(socket)
        })
        .map_err(|_| NO_UNREACHABLE)?;
    let unreachable = held.local_addr().map_err(|_| NO_UNREACHABLE)?;
    let marker = scratch.0.join("tmp").join("notify-ran");
    let canary = format!(
        "quip-calibration-canary-{:016x}",
        Sha256::digest(scratch.0.as_os_str().as_encoded_bytes())[..8]
            .iter()
            .fold(0_u64, |acc, byte| acc << 8 | u64::from(*byte))
    );
    write_config(
        &scratch.home(),
        &upstream.base_url(),
        unreachable,
        &marker,
        &canary,
    )
    .map_err(|_| NO_CONFIG)?;
    let mut command = scratch.command(&binary.path);
    command
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = quip_types::spawning::exclusive(|| command.spawn()).map_err(|_| NOT_STARTED)?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(NOT_STARTED);
    };
    let connection = Connection::over_stdio(
        stdout,
        stdin,
        &scratch.home(),
        ConnectOptions::new(target.client_version),
    )
    .await
    .map_err(|_| NOT_INITIALIZED)?;
    if connection.info().codex_version().as_ref() != Some(&binary.version) {
        return Err("the private server reports another version");
    }
    let mut run = Run {
        connection,
        upstream,
        target,
        cwd: scratch.0.join("work"),
        raw_events: true,
    };
    let mut outcome = run.scenarios().await;
    // Whatever a scenario saw once the private server was gone, the server
    // going is what failed.
    if outcome.is_err() && run.connection.closed().is_some() {
        outcome = Err(CLOSED);
    }
    // The canaries hold whatever else happened.
    let requests = run.upstream.requests();
    run.connection.close();
    drop(child);
    drop(held);
    outcome?;
    if requests
        .iter()
        .any(|request| request.to_string().contains(&canary))
    {
        return Err("the canary developer instructions reached a request");
    }
    if marker.exists() {
        return Err("the canary notify program ran");
    }
    Ok(run.raw_events)
}

/// The temporary `config.toml`: the loopback provider and the unreachable
/// one with retries off, the canaries, plugins and apps off.
fn write_config(
    home: &Path,
    base_url: &str,
    unreachable: std::net::SocketAddr,
    marker: &Path,
    canary: &str,
) -> io::Result<()> {
    // The marker's path is the script's `$0`, never part of the script, and
    // whatever Codex appends goes unread.
    let notify = json!([
        "/bin/sh",
        "-c",
        "echo ran > \"$0\"",
        marker.to_string_lossy()
    ]);
    let config = format!(
        "model_provider = \"quip-loopback\"\n\
         notify = {notify}\n\
         developer_instructions = {canary}\n\
         [features]\n\
         plugins = false\n\
         apps = false\n\
         [model_providers.quip-loopback]\n\
         name = \"Quip calibration\"\n\
         base_url = {base_url}\n\
         wire_api = \"responses\"\n\
         request_max_retries = 0\n\
         stream_max_retries = 0\n\
         [model_providers.quip-unreachable]\n\
         name = \"Quip calibration, unreachable\"\n\
         base_url = \"http://{unreachable}/v1\"\n\
         wire_api = \"responses\"\n\
         request_max_retries = 0\n\
         stream_max_retries = 0\n",
        canary = json!(canary),
        base_url = json!(base_url),
    );
    let path = home.join("config.toml");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(config.as_bytes())
}

fn tools() -> ToolNamespace {
    ToolNamespace::new([DynamicTool {
        name: PROBE.into(),
        description: "Calibration's probe.".into(),
        input_schema: json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
    }])
    .expect("the probe is a valid tool")
}

/// A PNG data URL of one colour.
fn png(width: u32, height: u32) -> String {
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        width,
        height,
        image::Rgba([10, 20, 30, 255]),
    ))
    .write_to(&mut io::Cursor::new(&mut bytes), image::ImageFormat::Png)
    .expect("a PNG encodes");
    let png = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
    format!("data:image/png;base64,{png}")
}

/// The fixed history: a user message with two images, the second within
/// original detail's limits but over high detail's, a commentary message,
/// a call and its output, sealed reasoning before a message, and a user
/// message, as the pipe projects them.
fn history() -> Vec<Value> {
    vec![
        json!({"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "Calibration: hello."},
            {"type": "input_image", "image_url": png(2, 2), "detail": "auto"},
            {"type": "input_image", "image_url": png(3000, 40), "detail": "auto"},
        ]}),
        json!({"type": "message", "role": "assistant", "phase": "commentary",
               "content": [{"type": "output_text", "text": "Checking."}]}),
        json!({"type": "function_call", "call_id": "call_cal_1", "name": history_name(PROBE),
               "namespace": "quip", "arguments": "{\"n\":1}"}),
        json!({"type": "function_call_output", "call_id": "call_cal_1", "output": "one"}),
        json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "Thought."}],
               "encrypted_content": "gAAAA-calibration-sealed"}),
        json!({"type": "message", "role": "assistant", "phase": "final_answer",
               "content": [{"type": "output_text", "text": "Done."}]}),
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Go on."}]}),
    ]
}

fn completed(id: &str, output: &[Value]) -> Value {
    json!({"type": "response.completed", "response": {
        "id": id, "object": "response", "status": "completed", "output": output,
        "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0},
                  "output_tokens": 10, "output_tokens_details": {"reasoning_tokens": 0},
                  "total_tokens": 110}}})
}

fn response_events(id: &str, items: &[Value]) -> Vec<Value> {
    let mut events = vec![json!({"type": "response.created", "response": {"id": id}})];
    for (index, item) in items.iter().enumerate() {
        events.push(
            json!({"type": "response.output_item.added", "output_index": index, "item": item}),
        );
        events.push(
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        );
    }
    events.push(completed(id, items));
    events
}

fn call(id: &str, n: u32) -> Value {
    json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id,
           "name": history_name(PROBE), "namespace": "quip",
           "arguments": format!("{{\"n\":{n}}}"), "status": "completed"})
}

/// `items` without ids and Codex's history metadata
/// ([`audit::without_ids`]), for comparing what Codex sends with what it
/// echoed or was sent.
fn without_ids(items: &[Value]) -> Vec<Value> {
    items.iter().map(audit::without_ids).collect()
}

/// What Codex sends a provider other than OpenAI for the history items
/// `echoes`, without ids: the system prompt as a developer message first
/// unless the thread keeps it in its history ([`audit::tools_in_history`]),
/// then the items without its history metadata, and for a model on the
/// Responses Lite shape without image `detail` (`client.rs`,
/// `build_responses_request`; `client_common.rs`,
/// `normalize_image_details`).
fn as_requested(echoes: &[Value], target: &CalibrationTarget<'_>) -> Vec<Value> {
    let mut items = Vec::new();
    if !audit::tools_in_history(target.lite, LOOPBACK) {
        items.push(json!({"type": "message", "role": "developer",
                          "content": [{"type": "input_text", "text": BASE_INSTRUCTIONS}]}));
    }
    items.extend(without_ids(echoes));
    if target.lite {
        for item in &mut items {
            for field in ["content", "output"] {
                if let Some(Value::Array(parts)) = item.get_mut(field) {
                    for part in parts {
                        if let Some(part) = part.as_object_mut()
                            && part.get("type").and_then(Value::as_str) == Some("input_image")
                        {
                            part.remove("detail");
                        }
                    }
                }
            }
        }
    }
    items
}

/// The first request's `tools`: none for a thread that keeps its tools in
/// its history, which the input then starts with; else exactly Quip's
/// namespace with the probe.
fn check_request_tools(request: &Value, in_history: bool) -> Check<()> {
    let tools = request
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if in_history {
        return if tools.is_empty() {
            Ok(())
        } else {
            Err("the first request carries tools besides the thread's")
        };
    }
    let names = |namespace: &Value| -> Vec<String> {
        namespace["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    match tools {
        [namespace]
            if namespace["type"] == "namespace"
                && namespace["name"] == quip_codex_pipe::tools::NAMESPACE
                && names(namespace) == [history_name(PROBE)] =>
        {
            Ok(())
        }
        _ => Err("the first request's tools differ from the thread's"),
    }
}

fn input(request: &Value) -> Vec<Value> {
    request
        .get("input")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

impl Run<'_> {
    fn start_params(&self, provider: &str, raw_events: bool) -> ThreadStart {
        ThreadStart {
            model: self.target.model.to_owned(),
            model_provider: provider.to_owned(),
            cwd: self.cwd.clone(),
            base_instructions: BASE_INSTRUCTIONS.into(),
            service_tier: ServiceTier::Clear,
            tools: tools(),
            config: ThreadConfig {
                model_catalog: Some(self.target.catalog.to_owned()),
                custom_provider: Some(provider.to_owned()),
                ..ThreadConfig::default()
            },
            raw_events,
        }
    }

    /// Starts a thread on `provider`, without raw events once Codex refused
    /// them.
    async fn start(&mut self, provider: &str) -> Check<(ThreadStarted, ThreadEvents)> {
        let started = self
            .connection
            .thread_start(self.start_params(provider, self.raw_events))
            .await;
        match started {
            Ok(started) => Ok(started),
            Err(PipeError::Rpc {
                code: -32600,
                message,
                ..
            }) if self.raw_events && message.contains("experimentalRawEvents") => {
                self.raw_events = false;
                self.connection
                    .thread_start(self.start_params(provider, false))
                    .await
                    .map_err(|_| "thread/start failed")
            }
            Err(_) => Err("thread/start failed"),
        }
    }

    async fn scenarios(&mut self) -> Check<()> {
        self.fresh_thread().await?;
        self.rate_limited().await?;
        self.unreachable().await
    }

    /// Scenarios 1-4 on one thread.
    async fn fresh_thread(&mut self) -> Check<()> {
        let (started, mut events) = self.start(LOOPBACK).await?;
        if !started.ephemeral
            || started.model != self.target.model
            || started.approval_policy.as_deref() != Some("never")
            || started.sandbox != "readOnly"
            || !started.instruction_sources.is_empty()
        {
            return Err("the thread/start answer differs");
        }
        let thread = started.thread_id.clone();
        let detail = self.target.image_detail();
        let mut history = history();
        encode::fit_images(&mut history, detail).map_err(|_| "the fixed history doesn't encode")?;
        self.connection
            .inject_items(&thread, history.clone())
            .await
            .map_err(|_| "thread/inject_items failed")?;
        let in_history = audit::tools_in_history(self.target.lite, LOOPBACK);
        let scaffold = Scaffold {
            base_instructions: BASE_INSTRUCTIONS,
            tools: vec![history_name(PROBE)],
            in_history,
            agents: false,
        };
        let echoes = self.echoes(&mut events, history.len()).await?;
        if self.raw_events {
            audit::audit(&echoes, Some(&scaffold), &history, detail)
                .map_err(|_| "the echoes differ")?;
        }

        // 1-2: one request, two held calls answered, one next request.
        let calls = [call("call_cal_2", 2), call("call_cal_3", 3)];
        self.upstream
            .push(Reply::Events(response_events("resp_cal_1", &calls)));
        let answer = json!({"type": "message", "id": "msg_cal_answer", "role": "assistant",
                            "phase": "final_answer", "status": "completed",
                            "content": [{"type": "output_text", "text": "All done.", "annotations": []}]});
        self.upstream.push(Reply::Events(response_events(
            "resp_cal_2",
            std::slice::from_ref(&answer),
        )));
        let turn = self
            .connection
            .turn_start(&thread)
            .await
            .map_err(|_| "turn/start failed")?;
        let mut held = Vec::new();
        while held.len() < 2 {
            match recv(&mut events).await? {
                ThreadEvent::ToolCall(call) if call.turn_id == turn => held.push(call),
                ThreadEvent::Closed(_) => return Err(CLOSED),
                _ => {}
            }
        }
        if !self.upstream.wait_for(1, STEP).await {
            return Err(NO_FIRST_REQUEST);
        }
        let request = self.upstream.requests()[0].clone();
        check_request_tools(&request, in_history)?;
        let first = input(&request);
        if self.raw_events && without_ids(&first) != as_requested(&echoes, &self.target) {
            return Err("the first request differs from the echoes");
        }
        // Without raw events, the request itself is audited as the echoes
        // would be. It always starts with the system prompt, and with the
        // tools only when the thread keeps them in its history.
        let requested = Scaffold {
            tools: if in_history {
                scaffold.tools.clone()
            } else {
                Vec::new()
            },
            in_history: true,
            ..scaffold.clone()
        };
        if !self.raw_events && audit::audit(&first, Some(&requested), &history, detail).is_err() {
            return Err("the first request differs from the history");
        }
        tokio::time::sleep(QUIET).await;
        if self.upstream.request_count() != 1 {
            return Err("a request before the calls were answered");
        }
        // Codex asks for held calls in no fixed order, and records their
        // outputs in the calls' order: each answer is the call's own.
        let text = |call_id: &str| {
            if call_id == "call_cal_2" {
                "two"
            } else {
                "three"
            }
        };
        for call in &held {
            let answer = ToolCallAnswer {
                output: vec![ToolOutput::Text(text(&call.call_id).into())],
                success: true,
            };
            self.connection
                .answer_tool_call(&call.request_id, &answer)
                .map_err(|_| "an answer didn't send")?;
        }
        self.wait_turn(&mut events, &turn, TurnStatus::Completed)
            .await?;
        if self.upstream.request_count() != 2 {
            return Err("answered calls made other than one request");
        }
        let second = input(&self.upstream.requests()[1]);
        if second.len() != first.len() + 4
            || without_ids(&second[..first.len()]) != without_ids(&first)
        {
            return Err("the answered calls' request isn't the first extended");
        }
        if without_ids(&second[first.len()..first.len() + 2]) != without_ids(&calls) {
            return Err("the answered calls' request changed the calls");
        }
        for (item, call) in second[first.len() + 2..].iter().zip(&calls) {
            let call_id = call["call_id"].as_str().unwrap_or_default();
            let key = super::session::echo_key(item);
            let expected = super::session::echo_key(&json!({
                "type": "function_call_output", "call_id": call_id, "output": text(call_id)}));
            if key != expected {
                return Err("the answered calls' request changed an output");
            }
        }

        // 3: an inject on the idle thread extends the request exactly.
        let more = json!({"type": "message", "role": "user",
                          "content": [{"type": "input_text", "text": "One more."}]});
        self.connection
            .inject_items(&thread, vec![more.clone()])
            .await
            .map_err(|_| "thread/inject_items failed")?;
        let echoes = self.echoes(&mut events, 1).await?;
        if self.raw_events {
            audit::audit(&echoes, None, std::slice::from_ref(&more), detail)
                .map_err(|_| "the echoes of an inject on an idle thread differ")?;
        }
        self.upstream.push(Reply::Stall(vec![
            json!({"type": "response.created", "response": {"id": "resp_cal_3"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "message", "id": "msg_cal_3", "role": "assistant", "content": []}}),
            json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "msg_cal_3",
                   "content_index": 0, "delta": "Part"}),
        ]));
        let turn = self
            .connection
            .turn_start(&thread)
            .await
            .map_err(|_| "turn/start failed")?;
        if !self.upstream.wait_for(3, STEP).await {
            return Err(NO_IDLE_REQUEST);
        }
        let third = input(&self.upstream.requests()[2]);
        let mut expected = without_ids(&second);
        expected.extend(without_ids(&[answer, more]));
        let mut seen = without_ids(&third);
        for item in &mut seen {
            if let Some(object) = item.as_object_mut() {
                object.remove("status");
            }
        }
        for item in &mut expected {
            if let Some(object) = item.as_object_mut() {
                object.remove("status");
            }
        }
        if seen.len() != expected.len()
            || seen[..second.len()] != expected[..second.len()]
            || seen[seen.len() - 1] != expected[expected.len() - 1]
        {
            return Err("an inject on an idle thread didn't extend the request exactly");
        }

        // 4: an interrupt ends the turn and no request follows.
        self.connection
            .turn_interrupt(&thread, &turn)
            .await
            .map_err(|_| "turn/interrupt failed")?;
        self.wait_turn(&mut events, &turn, TurnStatus::Interrupted)
            .await?;
        tokio::time::sleep(QUIET).await;
        if self.upstream.request_count() != 3 {
            return Err("a request after an interrupt");
        }
        let _ = self.connection.thread_unsubscribe(&thread).await;
        Ok(())
    }

    /// Scenario 5: a 429 with retries off makes one request.
    async fn rate_limited(&mut self) -> Check<()> {
        let (started, mut events) = self.start(LOOPBACK).await?;
        let thread = started.thread_id.clone();
        let item = json!({"type": "message", "role": "user",
                          "content": [{"type": "input_text", "text": "Rate limit?"}]});
        self.connection
            .inject_items(&thread, vec![item])
            .await
            .map_err(|_| "thread/inject_items failed")?;
        self.echoes(&mut events, 1).await?;
        let before = self.upstream.request_count();
        self.upstream.push(Reply::Status(
            429,
            json!({"error": {"message": "Rate limit reached.", "type": "rate_limit_exceeded"}}),
        ));
        let turn = self
            .connection
            .turn_start(&thread)
            .await
            .map_err(|_| "turn/start failed")?;
        loop {
            match recv(&mut events).await? {
                ThreadEvent::Notification(ThreadNotification::Error {
                    turn_id,
                    will_retry,
                    ..
                }) if turn_id == turn => {
                    if will_retry {
                        return Err("a 429 was retried with retries off");
                    }
                }
                ThreadEvent::Notification(ThreadNotification::TurnCompleted {
                    turn_id, ..
                }) if turn_id == turn => {
                    break;
                }
                ThreadEvent::Closed(_) => return Err(CLOSED),
                _ => {}
            }
        }
        tokio::time::sleep(QUIET).await;
        if self.upstream.request_count() != before + 1 {
            return Err("a 429 made other than one request");
        }
        let _ = self.connection.thread_unsubscribe(&thread).await;
        Ok(())
    }

    /// Scenario 6: give Codex up to a minute to report a connection failure.
    async fn unreachable(&mut self) -> Check<()> {
        let (started, mut events) = self.start("quip-unreachable").await?;
        let thread = started.thread_id.clone();
        let item = json!({"type": "message", "role": "user",
                          "content": [{"type": "input_text", "text": "Anyone there?"}]});
        self.connection
            .inject_items(&thread, vec![item])
            .await
            .map_err(|_| "thread/inject_items failed")?;
        self.echoes(&mut events, 1).await?;
        let begun = tokio::time::Instant::now();
        let turn = self
            .connection
            .turn_start(&thread)
            .await
            .map_err(|_| "turn/start failed")?;
        let failed = loop {
            let event = tokio::time::timeout_at(begun + UNREACHABLE_LIMIT, events.recv())
                .await
                .map_err(|_| SLOW_UNREACHABLE)?
                .ok_or(CLOSED)?;
            match event {
                ThreadEvent::Notification(ThreadNotification::Error { turn_id, error, .. })
                    if turn_id == turn =>
                {
                    break error.info.map(|info| info.kind);
                }
                ThreadEvent::Notification(ThreadNotification::TurnCompleted {
                    turn_id,
                    error,
                    ..
                }) if turn_id == turn => {
                    break error.and_then(|error| error.info).map(|info| info.kind);
                }
                _ => {}
            }
        };
        if !matches!(
            failed.as_deref(),
            Some("httpConnectionFailed" | "responseStreamConnectionFailed")
        ) {
            return Err("an unreachable provider failed with another class");
        }
        let _ = self.connection.thread_unsubscribe(&thread).await;
        Ok(())
    }

    /// The echoes of one inject: everything up to and including `items`
    /// echoed items after the scaffold, which arrive before any request.
    /// Without raw events there are none.
    async fn echoes(&self, events: &mut ThreadEvents, items: usize) -> Check<Vec<Value>> {
        if !self.raw_events {
            return Ok(Vec::new());
        }
        let mut echoes = Vec::new();
        let deadline = tokio::time::Instant::now() + STEP;
        loop {
            let quiet = if echoes.len() >= items {
                Duration::from_millis(300)
            } else {
                STEP
            };
            let wait = (tokio::time::Instant::now() + quiet).min(deadline);
            match tokio::time::timeout_at(wait, events.recv()).await {
                Ok(Some(ThreadEvent::Notification(ThreadNotification::RawItemCompleted {
                    turn_id,
                    item,
                }))) if super::stream::is_echo_turn(&turn_id) => echoes.push(item),
                Ok(Some(ThreadEvent::Notification(ThreadNotification::McpServerStartup {
                    ..
                }))) => {
                    return Err("an MCP server started for a calibration thread");
                }
                Ok(Some(ThreadEvent::Closed(_))) | Ok(None) => {
                    return Err(CLOSED);
                }
                Ok(Some(_)) => {}
                Err(_) if echoes.len() >= items => return Ok(echoes),
                Err(_) => return Err(NO_ECHOES),
            }
        }
    }

    async fn wait_turn(
        &self,
        events: &mut ThreadEvents,
        turn: &quip_codex_pipe::TurnId,
        status: TurnStatus,
    ) -> Check<()> {
        loop {
            match recv(events).await? {
                ThreadEvent::Notification(ThreadNotification::TurnCompleted {
                    turn_id,
                    status: ended,
                    ..
                }) if turn_id == *turn => {
                    return if ended == status {
                        Ok(())
                    } else {
                        Err("a turn ended otherwise than expected")
                    };
                }
                ThreadEvent::Closed(_) => return Err(CLOSED),
                _ => {}
            }
        }
    }
}

async fn recv(events: &mut ThreadEvents) -> Check<ThreadEvent> {
    tokio::time::timeout(STEP, events.recv())
        .await
        .map_err(|_| WENT_QUIET)?
        .ok_or(CLOSED)
}

/// Whether `version` is one Quip tested.
pub fn tested(version: &CodexVersion) -> bool {
    TESTED_CODEX_PIPE
        .iter()
        .filter_map(|tested| CodexVersion::parse(tested))
        .any(|tested| tested == *version)
}

/// Whether `version` is older than [`MIN_CODEX_PIPE`].
pub fn too_old(version: &CodexVersion) -> bool {
    CodexVersion::parse(MIN_CODEX_PIPE).is_some_and(|min| *version < min)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(version: &str, binary: &str, passed: bool) -> CalibrationRecord {
        CalibrationRecord {
            version: version.into(),
            binary: binary.into(),
            passed,
            raw_events: true,
            failures: if passed {
                vec![]
            } else {
                vec!["the echoes differ".into()]
            },
            environmental: false,
            quip: QUIP.into(),
            at_ms: 1,
        }
    }

    const QUIP: &str = "0.9.0";

    #[test]
    fn records_are_kept_by_version_and_binary_owner_only() {
        let directory = tempfile::tempdir().unwrap();
        let store = CalibrationStore::new(directory.path());
        assert_eq!(store.load("0.176.0", "00112233aabbccdd", QUIP), None);
        store
            .save(&record("0.176.0", "00112233aabbccdd", true))
            .unwrap();
        store
            .save(&record("0.177.0", "00112233aabbccdd", false))
            .unwrap();
        assert!(
            store
                .load("0.176.0", "00112233aabbccdd", QUIP)
                .unwrap()
                .passed
        );
        assert!(
            !store
                .load("0.177.0", "00112233aabbccdd", QUIP)
                .unwrap()
                .passed
        );
        assert_eq!(store.load("0.176.0", "ffffffffffffffff", QUIP), None);
        let path = store.directory().join("0.176.0-00112233aabbccdd.json");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(store.directory())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        // A name that isn't plain is never a path.
        assert!(
            store
                .save(&record("../x", "00112233aabbccdd", true))
                .is_err()
        );
        // Another Quip's record isn't used.
        assert_eq!(store.load("0.176.0", "00112233aabbccdd", "0.9.1"), None);
        // A run that failed for its surroundings isn't kept.
        let mut unfinished = record("0.178.0", "00112233aabbccdd", false);
        unfinished.failures = vec![NOT_INITIALIZED.into()];
        unfinished.environmental = true;
        assert!(store.save(&unfinished).is_err());
        assert_eq!(store.load("0.178.0", "00112233aabbccdd", QUIP), None);
        store.forget("0.176.0");
        assert_eq!(store.load("0.176.0", "00112233aabbccdd", QUIP), None);
        assert!(store.load("0.177.0", "00112233aabbccdd", QUIP).is_some());
    }

    /// A `codex --version` that runs out of time leaves the search
    /// unfinished rather than finding no binary, unless a later candidate
    /// matches.
    #[tokio::test]
    async fn a_binary_search_that_runs_out_of_time_is_unfinished() {
        let directory = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = directory.path().join(name).join("codex");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let slow = script("slow", "sleep 5");
        let fast = script("fast", "echo 'codex-cli 0.176.0'");
        let version = CodexVersion::parse("0.176.0").unwrap();
        let scratch = directory.path().join("scratch");
        let limit = Duration::from_millis(300);
        let search = |explicit: PathBuf, path: Option<std::ffi::OsString>| {
            let (version, scratch) = (version.clone(), scratch.clone());
            async move {
                search_binary(Some(&explicit), path.as_deref(), &version, &scratch, limit).await
            }
        };
        assert_eq!(search(slow.clone(), None).await, Err(VERSION_TOO_LONG));
        assert!(environmental(VERSION_TOO_LONG));
        let path = std::env::join_paths([fast.parent().unwrap()]).unwrap();
        let found = search(slow.clone(), Some(path)).await.unwrap().unwrap();
        assert_eq!(found.path, fast);
        let other = CodexVersion::parse("0.177.0").unwrap();
        assert_eq!(
            search_binary(Some(&fast), None, &other, &scratch, limit).await,
            Ok(None)
        );
    }

    #[test]
    fn only_failures_of_the_surroundings_are_environmental() {
        for failure in ENVIRONMENTAL {
            assert!(environmental(failure), "{failure}");
        }
        for failure in [
            "the echoes differ",
            "the first request differs from the echoes",
            "a 429 was retried with retries off",
            "the canary notify program ran",
            "an MCP server started for a calibration thread",
        ] {
            assert!(!environmental(failure), "{failure}");
        }
        // Without the field, as a record from before it was added reads.
        let old: CalibrationRecord = serde_json::from_value(json!({
            "version": "0.176.0", "binary": "00112233aabbccdd", "passed": false,
            "raw_events": true, "failures": ["the echoes differ"], "at_ms": 1}))
        .unwrap();
        assert!(!old.environmental);
        assert_eq!(old.quip, "");
    }

    #[test]
    fn the_version_policy_reads_the_tested_list_and_the_minimum() {
        let version = |text: &str| CodexVersion::parse(text).unwrap();
        assert!(tested(&version("0.175.0")));
        assert!(!tested(&version("0.176.0")));
        assert!(tested(&version("0.177.3")));
        assert!(tested(&version("0.177.4")));
        assert!(!tested(&version("0.177.5")));
        assert!(too_old(&version("0.174.9")));
        assert!(!too_old(&version("0.175.0")));
        assert!(!too_old(&version("0.180.0")));
    }
}
