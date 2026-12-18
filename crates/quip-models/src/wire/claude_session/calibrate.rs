//! Calibration (CT §12.2): what a Claude Code binary does with what the
//! transport writes, checked once per binary identity and model against
//! Quip's loopback Messages server ([`Loopback`]), with zero tokens.
//! A model is calibrated per shell too ([`calibration_key`]): the
//! templates' `environment` line names it.
//!
//! Every calibration step is an ordinary transport step
//! ([`ClaudeSessionProvider::stream`]) under the calibration profile: a
//! fresh `HOME` and config dir, `ANTHROPIC_BASE_URL` at the loopback
//! server, the dummy key, and only the snapshot's `PATH`, `SHELL`, `LANG`
//! and `CLAUDE_CODE_SHELL`. Nothing connects anywhere but loopback. The
//! steps:
//!
//! 1. **Templates.** A three-message history without context lines: Claude
//!    Code writes its own `environment`, `model` and `date` attachment lines
//!    into the session file it resumed, and their objects become the
//!    model's [`Templates`]. The request gives the SDK identity line, the
//!    thinking type and `context_management`, and `system/init` the version.
//! 2. **Canary.** Three rounds of [`canary_requests`] with the pinned lines:
//!    a first message with an image, which goes from the file (CT §6.4);
//!    signed and redacted thinking with
//!    parallel tool calls and mixed `is_error` results, one call's input
//!    holding an integer beyond 2^53 and a tool's schema an integral float
//!    and `u64::MAX`, which `JSON.parse` changes; a turn of another
//!    model with its reasoning, a mapped call id, an image tool result, a
//!    later system note and a final message starting with `/clear`. Each
//!    round must make exactly one request, carrying the billing block,
//!    the SDK line and Quip's prompt, exactly the projection's messages
//!    with the context lines' system message ([`Encoded::request_messages`],
//!    `cache_control` aside), Quip's tools, and the requested effort and
//!    `max_tokens`; and the step's audit must find nothing.
//! 3. **Resend probe**, once per binary. A round answered with a 400 naming
//!    a signature: the audit must report Claude Code's hidden strip and
//!    resend. A change to the model, system or tools fails the calibration.
//!
//! A [`CalibrationRecord`] is kept per binary in
//! `$QUIP_STATE/claude-session/calibration/<version>-<identity>.json`,
//! owner-only, for the Quip version that ran it; each model's result is
//! added, by its calibration key, as the model is first used, and each save
//! keeps the newest [`RECORDS_PER_PATH`] records of the binary's path.
//! Failures are named, never with content. A run that fails for its
//! surroundings rather than for anything Claude Code did
//! ([`Calibration::environmental`]) isn't kept.

use super::{
    ClaudeSessionHost, ClaudeSessionProvider, ClaudeSessionSettings, Profile,
    audit::{AuditReport, Verdict, js_normalized},
    context::{Templates, pinned_lines, utc_date},
    loopback::{Loopback, Reply},
    step::private_dir,
};
use crate::{
    AssistantPart, CompletionRequest, ImageSource, RequestMessage, ToolCall, UserContent,
    external::http::EndpointKey,
    wire::anthropic::model::{ModelTraits, ThinkingDisplay},
};
use quip_external_config::EnvView;
use quip_types::{ReasoningSeal, SealFamily, SealKind, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// The Claude Code versions the transport was tested with (CT §12.3).
pub const TESTED_CLAUDE_SESSION: &[&str] = &["2.1.340", "2.1.341"];

/// The oldest Claude Code the transport runs on: the first with
/// `CLAUDE_CODE_DISABLE_FILE_MENTIONS` (CT §12.3).
pub const MIN_CLAUDE_SESSION: &str = "2.1.299";

/// The calibration records' directory under `$QUIP_STATE/claude-session`.
pub const CALIBRATION_DIR: &str = "calibration";

/// How many records the store keeps per binary path (CT §14.2): each
/// update is a new identity, and the newest two cover a downgrade.
pub const RECORDS_PER_PATH: usize = 2;

/// How old a save's temporary file is before the store takes it for one
/// a stopped daemon left.
const LEFT_TEMPORARY: Duration = Duration::from_secs(3600);

/// How long one model's calibration may take in all.
pub const CALIBRATION_LIMIT: Duration = Duration::from_secs(90);

/// The system prompt of every calibration step.
pub const CALIBRATION_PROMPT: &str = "You are Quip's calibration.";

/// The chat start date calibration's context lines show.
const CALIBRATION_STARTED: &str = "1970-01-01";

/// The 400 the resend probe answers with.
const SIGNATURE_REJECTED: &str = "messages.1.content.0: Invalid `signature` in `thinking` block";

static SCRATCH: AtomicU64 = AtomicU64::new(0);

/// The key a model's calibration is kept under in a [`CalibrationRecord`]:
/// the wire model, then each of [`super::SHELL_VARIABLES`] the snapshot
/// sets, as `NAME=value`. Claude Code's `environment` line names the shell,
/// so chats whose snapshots name different shells each get templates of
/// their own instead of recalibrating each other.
pub fn calibration_key(model: &str, snapshot: &EnvView) -> String {
    let mut key = model.to_owned();
    for name in super::SHELL_VARIABLES {
        if let Some(value) = snapshot.get_os(name) {
            key.push(' ');
            key.push_str(name);
            key.push('=');
            key.push_str(&value.to_string_lossy());
        }
    }
    key
}

/// Whether `version` is one the transport was tested with.
pub fn tested(version: &str) -> bool {
    TESTED_CLAUDE_SESSION.contains(&version)
}

/// Whether `version` is older than [`MIN_CLAUDE_SESSION`].
pub fn too_old(version: &str) -> bool {
    compare_versions(version, MIN_CLAUDE_SESSION).is_lt()
}

/// Dotted numeric versions compared part by part; a part that isn't a
/// number counts as 0.
pub fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let parts = |text: &str| -> Vec<u64> {
        text.split(['.', '-', '+'])
            .take(3)
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    };
    parts(left).cmp(&parts(right))
}

/// A `claude` binary as calibration knows it: its real path, size and
/// modification time (EP §8.1), hashed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BinaryIdentity {
    pub path: PathBuf,
    /// The first 16 hex characters of the SHA-256 of the real path, size
    /// and modification time: it changes with every update.
    pub hash: String,
    /// The first 16 hex characters of the SHA-256 of the real path alone:
    /// the store keeps [`RECORDS_PER_PATH`] records per path.
    pub path_hash: String,
}

impl BinaryIdentity {
    /// The identity of `program` as it is now.
    pub fn of(program: &Path) -> io::Result<Self> {
        let path = fs::canonicalize(program)?;
        let metadata = fs::metadata(&path)?;
        let mut hasher = Sha256::new();
        hasher.update(b"quip-claude-binary-v1\n");
        hasher.update(path.as_os_str().as_encoded_bytes());
        hasher.update(
            format!(
                "\n{}\n{}.{}",
                metadata.len(),
                metadata.mtime(),
                metadata.mtime_nsec()
            )
            .as_bytes(),
        );
        let hash = short_hex(hasher);
        let mut hasher = Sha256::new();
        hasher.update(b"quip-claude-path-v1\n");
        hasher.update(path.as_os_str().as_encoded_bytes());
        let path_hash = short_hex(hasher);
        Ok(Self {
            path,
            hash,
            path_hash,
        })
    }
}

/// The first 16 hex characters of `hasher`'s digest.
fn short_hex(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// One model's calibration on a binary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCalibration {
    pub passed: bool,
    /// What failed, by name, never with content.
    pub failures: Vec<String>,
    pub templates: Templates,
    /// The request's `thinking.type` and `context_management`, which the
    /// audit expects from then on.
    pub thinking_type: Option<String>,
    pub context_management: Option<Value>,
    pub at_ms: u64,
}

/// One binary's calibration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationRecord {
    /// Claude Code's version, as `system/init` reported it.
    pub version: String,
    /// [`BinaryIdentity::hash`].
    pub identity: String,
    /// [`BinaryIdentity::path_hash`]: empty in a record from before it,
    /// which the store never prunes.
    #[serde(default)]
    pub path_hash: String,
    /// The Quip version that ran it: another Quip's record isn't used.
    pub quip: String,
    /// Whether the binary-level checks passed: the version and the resend
    /// probe. A binary blocked by a step's audit is kept failed too.
    pub passed: bool,
    pub failures: Vec<String>,
    /// Claude Code's SDK identity line, the first system block after the
    /// billing block.
    pub sdk_line: Option<String>,
    /// Whether the resend probe ran.
    pub resend_probe: bool,
    /// Each model's calibration, by [`calibration_key`].
    pub models: BTreeMap<String, ModelCalibration>,
    pub at_ms: u64,
}

// Old Quip builds compared the original descriptions with Claude Code's
// NFKC text. Keep the audit revision on disk even for source updates that
// share a package version.
#[derive(Deserialize, Serialize)]
struct SavedCalibration<T> {
    #[serde(default)]
    tool_audit_revision: u32,
    #[serde(flatten)]
    record: T,
}

/// The records, under `$QUIP_STATE/claude-session/calibration`.
#[derive(Clone, Debug)]
pub struct CalibrationStore {
    directory: PathBuf,
}

fn plain(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

impl CalibrationStore {
    /// The store under `state_dir` (`$QUIP_STATE/claude-session`).
    pub fn new(state_dir: &Path) -> Self {
        Self {
            directory: state_dir.join(CALIBRATION_DIR),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The newest record for the binary `identity` that Quip `quip` made,
    /// when one was kept and reads: behind a stable path the identity can
    /// hold several versions.
    pub fn load(&self, identity: &str, quip: &str) -> Option<CalibrationRecord> {
        if !plain(identity) {
            return None;
        }
        let suffix = format!("-{identity}.json");
        let saved = fs::read_dir(&self.directory)
            .ok()?
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with(&suffix) && !name.starts_with('.'))
            })
            .filter_map(|entry| fs::read(entry.path()).ok())
            .filter_map(|bytes| {
                serde_json::from_slice::<SavedCalibration<CalibrationRecord>>(&bytes).ok()
            })
            .filter(|saved| saved.record.identity == identity && saved.record.quip == quip)
            .max_by_key(|saved| saved.record.at_ms)?;
        let record = saved.record;
        // Discard only the obsolete verdict, after selecting the latest
        // record. No older success can take its place. The caller must
        // complete a new calibration, including the resend probe.
        if saved.tool_audit_revision == 0
            && !record.passed
            && record.resend_probe
            && record.failures == ["tools changed"]
            && !record.models.is_empty()
            && record
                .models
                .values()
                .all(|model| model.passed && model.failures.is_empty())
        {
            return None;
        }
        Some(record)
    }

    /// Keeps `record`, owner-only, through a temporary file renamed over
    /// the name, then prunes the binary path's older records to
    /// [`RECORDS_PER_PATH`] in all, whichever Quip made them, and the
    /// temporary files stopped daemons left (CT §14.2).
    pub fn save(&self, record: &CalibrationRecord) -> io::Result<()> {
        if !plain(&record.version) || !plain(&record.identity) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let path = self
            .directory
            .join(format!("{}-{}.json", record.version, record.identity));
        private_dir(&self.directory)?;
        let temporary = self.directory.join(format!(
            ".{}.{}.tmp",
            std::process::id(),
            SCRATCH.fetch_add(1, Ordering::Relaxed)
        ));
        let bytes = serde_json::to_vec_pretty(&SavedCalibration {
            tool_audit_revision: 1,
            record,
        })
        .map_err(io::Error::other)?;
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
        written?;
        self.prune(&record.path_hash, &path);
        Ok(())
    }

    /// Removes the records of the binary path `path_hash` but the newest
    /// others beside `kept`, and temporary files older than an hour. What
    /// can't be read or removed stays.
    fn prune(&self, path_hash: &str, kept: &Path) {
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return;
        };
        let mut others = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') {
                let left = name.ends_with(".tmp")
                    && entry
                        .metadata()
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|modified| modified.elapsed().ok())
                        .is_some_and(|age| age > LEFT_TEMPORARY);
                if left {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if path_hash.is_empty() || !name.ends_with(".json") || path == kept {
                continue;
            }
            let Some(record) = fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<CalibrationRecord>(&bytes).ok())
            else {
                continue;
            };
            if record.path_hash == path_hash {
                others.push((record.at_ms, path));
            }
        }
        others.sort_by(|left, right| right.cmp(left));
        for (_, path) in others.into_iter().skip(RECORDS_PER_PATH - 1) {
            let _ = fs::remove_file(path);
        }
    }
}

/// What calibrating one model needs.
#[derive(Clone)]
pub struct CalibrationTarget<'a> {
    pub host: &'a ClaudeSessionHost,
    pub program: &'a Path,
    /// The exact wire model id.
    pub model: &'a str,
    /// Whether steps ask for the 1M window (`--model <id>[1m]`).
    pub one_m: bool,
    pub traits: &'a ModelTraits,
    pub display: ThinkingDisplay,
    /// The chat's snapshot: only [`super::CALIBRATION_KEPT`] of it reaches
    /// the calibration steps.
    pub snapshot: &'a Arc<EnvView>,
    /// Whether the binary still needs its resend probe.
    pub resend_probe: bool,
}

/// One model's calibration run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Calibration {
    /// `system/init`'s version, if a step got that far.
    pub version: Option<String>,
    pub sdk_line: Option<String>,
    pub model: ModelCalibration,
    /// Whether the resend probe ran and passed: `None` when it didn't run.
    pub resend_probe: Option<bool>,
    /// The run failed for its surroundings: nothing is kept.
    pub environmental: bool,
}

impl Calibration {
    fn fail(&mut self, failure: impl Into<String>) {
        self.model.passed = false;
        self.model.failures.push(failure.into());
    }

    fn surroundings(&mut self, failure: impl Into<String>) -> Self {
        self.environmental = true;
        self.fail(failure);
        self.clone()
    }
}

/// The calibration tools, as Quip's MCP server lists them.
pub fn canary_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "get_time".into(),
            description: "The current time in a time zone.".into(),
            parameters: json!({"type": "object", "properties": {"tz": {"type": "string"}},
                "required": ["tz"]}),
        },
        // Numbers Claude Code reads with `JSON.parse`: an integral float,
        // as schemars writes `minimum`, and an integer beyond 2^53.
        ToolDefinition {
            name: "calibration_probe".into(),
            description: "Never called.".into(),
            parameters: json!({"type": "object", "properties": {"count":
                {"type": "integer", "minimum": 0.0, "maximum": u64::MAX}}}),
        },
    ]
}

/// A 2×2 PNG.
fn tiny_png() -> ImageSource {
    let mut bytes = Vec::new();
    let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([40, 90, 160, 255]));
    let _ = image::DynamicImage::ImageRgba8(image)
        .write_to(&mut io::Cursor::new(&mut bytes), image::ImageFormat::Png);
    ImageSource::Inline {
        media_type: "image/png".into(),
        bytes,
    }
}

fn seal(
    kind: SealKind,
    family: SealFamily,
    payload: &str,
    model: &str,
    endpoint: &EndpointKey,
) -> Option<Box<ReasoningSeal>> {
    Some(Box::new(ReasoningSeal {
        family,
        model: model.into(),
        endpoint: endpoint.as_str().into(),
        kind,
        payload: payload.into(),
        item_id: None,
        summary: Vec::new(),
    }))
}

/// The canary's three rounds (CT §12.2 step 2) for `model`, its seals bound
/// to `endpoint`.
pub fn canary_requests(model: &str, endpoint: &EndpointKey) -> Vec<CompletionRequest> {
    let mut messages = vec![
        RequestMessage::system(CALIBRATION_PROMPT),
        RequestMessage::User {
            content: vec![
                UserContent::Text("Quip calibration, round one: what is in this image?".into()),
                UserContent::Image(tiny_png()),
            ],
        },
    ];
    let round = |messages: &[RequestMessage]| CompletionRequest {
        messages: messages.to_vec(),
        tools: canary_tools(),
        ..CompletionRequest::default()
    };
    let mut rounds = vec![round(&messages)];
    messages.extend([
        RequestMessage::Assistant {
            parts: vec![
                AssistantPart::Thinking {
                    text: "Two lookups, one per city.".into(),
                    seal: seal(
                        SealKind::Signature,
                        SealFamily::Anthropic,
                        "Q0FMSUJSQVRJT04tU0lHTkFUVVJF",
                        model,
                        endpoint,
                    ),
                },
                AssistantPart::Thinking {
                    text: String::new(),
                    seal: seal(
                        SealKind::Redacted,
                        SealFamily::Anthropic,
                        "Q0FMSUJSQVRJT04tUkVEQUNURUQ=",
                        model,
                        endpoint,
                    ),
                },
                AssistantPart::text("A blue square. Checking two clocks."),
                // An integer beyond 2^53, which Claude Code reads rounded.
                AssistantPart::tool_call(ToolCall {
                    id: "toolu_calibration_01".into(),
                    name: "get_time".into(),
                    arguments: json!({"tz": "Asia/Tokyo", "since_ns": 1_765_400_000_000_000_001_u64}),
                }),
                AssistantPart::tool_call(ToolCall {
                    id: "toolu_calibration_02".into(),
                    name: "get_time".into(),
                    arguments: json!({"tz": "Europe/Atlantis"}),
                }),
            ],
        },
        RequestMessage::Tool {
            call_id: "toolu_calibration_01".into(),
            content: "14:02 JST".into(),
            images: Vec::new(),
            image_frame: None,
        },
        RequestMessage::Tool {
            call_id: "toolu_calibration_02".into(),
            content: "Tool reported an error: no such zone".into(),
            images: Vec::new(),
            image_frame: None,
        },
    ]);
    rounds.push(round(&messages));
    messages.extend([
        // Another model's turn: its reasoning is left out and its call id,
        // which the API would refuse, mapped.
        RequestMessage::Assistant {
            parts: vec![
                AssistantPart::Thinking {
                    text: "Retry with a real zone.".into(),
                    seal: seal(
                        SealKind::Encrypted,
                        SealFamily::OpenAiResponses,
                        "gAAAAABcalibration",
                        "gpt-5.5",
                        endpoint,
                    ),
                },
                AssistantPart::text("Atlantis isn't a zone; Paris instead."),
                AssistantPart::tool_call(ToolCall {
                    id: "call_calibration.03".into(),
                    name: "get_time".into(),
                    arguments: json!({"tz": "Europe/Paris"}),
                }),
            ],
        },
        RequestMessage::Tool {
            call_id: "call_calibration.03".into(),
            content: String::new(),
            images: vec![tiny_png()],
            image_frame: None,
        },
        RequestMessage::system("Calibration note: a later system message."),
        RequestMessage::user("/clear the calibration and answer once more"),
    ]);
    rounds.push(round(&messages));
    rounds
}

/// A three-message request without anything the canary checks, for the
/// templates step and the resend probe.
fn plain_request(model: &str, endpoint: &EndpointKey, signed: bool) -> CompletionRequest {
    let mut parts = Vec::new();
    if signed {
        parts.push(AssistantPart::Thinking {
            text: "A plain answer.".into(),
            seal: seal(
                SealKind::Signature,
                SealFamily::Anthropic,
                "Q0FMSUJSQVRJT04tUFJPQkU=",
                model,
                endpoint,
            ),
        });
    }
    parts.push(AssistantPart::text("Noted."));
    CompletionRequest {
        messages: vec![
            RequestMessage::system(CALIBRATION_PROMPT),
            RequestMessage::user("Quip calibration: a plain message."),
            RequestMessage::Assistant { parts },
            RequestMessage::user("Quip calibration: another plain message."),
        ],
        tools: canary_tools(),
        ..CompletionRequest::default()
    }
}

/// `cache_control` removed from every block of `value`'s content and from
/// each tool.
fn without_cache_control(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(without_cache_control).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .filter(|(name, _)| *name != "cache_control")
                .map(|(name, value)| (name.clone(), without_cache_control(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Whether `text` is Claude Code's billing block for `version`:
/// `x-anthropic-billing-header: cc_version=<version>.<3 hex>;
/// cc_entrypoint=sdk-cli;`.
pub fn is_billing_block(text: &str, version: &str) -> bool {
    text.strip_prefix("x-anthropic-billing-header: cc_version=")
        .and_then(|rest| rest.strip_prefix(version))
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| {
            let (hex, rest) = rest.split_at_checked(3)?;
            hex.bytes()
                .all(|byte| byte.is_ascii_hexdigit())
                .then_some(rest)
        })
        == Some("; cc_entrypoint=sdk-cli;")
}

/// A finished calibration step: the stream ran to its end.
struct Ran {
    stream: super::ClaudeSessionStream,
    failed: Option<crate::ModelError>,
}

async fn run(provider: &ClaudeSessionProvider, request: CompletionRequest) -> Result<Ran, String> {
    let mut stream = provider
        .stream(request)
        .await
        .map_err(|error| format!("the step didn't start ({:?})", error.kind))?;
    let mut failed = None;
    loop {
        match stream.next_event().await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => failed = Some(error),
        }
    }
    Ok(Ran { stream, failed })
}

fn audit_failures(round: &str, audit: Option<&AuditReport>) -> Vec<String> {
    match audit {
        None => vec![format!("{round}: no audit")],
        Some(report) => report
            .failures()
            .into_iter()
            .map(|failure| format!("{round}: audit: {failure}"))
            .collect(),
    }
}

/// Calibrates `target`'s model on its binary (CT §12.2).
///
/// Its steps run through a provider without a gate, whose own steps pass
/// the gate that calls this: the future is boxed so that a step's future
/// doesn't contain itself.
pub fn calibrate<'a>(
    target: &'a CalibrationTarget<'a>,
) -> Pin<Box<dyn Future<Output = Calibration> + Send + 'a>> {
    Box::pin(async move {
        match tokio::time::timeout(CALIBRATION_LIMIT, calibrate_inner(target)).await {
            Ok(calibration) => calibration,
            Err(_) => Calibration::default().surroundings("calibration took too long"),
        }
    })
}

async fn calibrate_inner(target: &CalibrationTarget<'_>) -> Calibration {
    let mut calibration = Calibration {
        model: ModelCalibration {
            passed: true,
            at_ms: crate::wire::common::now_ms(),
            ..ModelCalibration::default()
        },
        ..Calibration::default()
    };
    let Ok(loopback) = Loopback::start().await else {
        return calibration.surroundings("no loopback server");
    };
    let Ok(dirs) = target.host.calibration_dirs() else {
        return calibration.surroundings("no calibration directories");
    };
    let base_url = loopback.base_url();
    let endpoint = EndpointKey::claude_session(&dirs.config_dir(), "calibration", Some("loopback"));
    let mut settings = ClaudeSessionSettings::new(
        target.model,
        target.traits.clone(),
        target.program,
        endpoint.clone(),
        Arc::clone(target.snapshot),
    );
    settings.profile = Profile::Calibration {
        home: dirs.home(),
        config_dir: dirs.config_dir(),
        base_url,
    };
    settings.display = target.display;
    settings.one_m = target.one_m;
    settings.effort = target.traits.efforts.first().cloned();
    let provider = ClaudeSessionProvider::new(target.host.clone(), settings.clone());

    // 1. Templates: Claude Code's own context lines.
    loopback.push(Reply::text(target.model, "Noted."));
    let templates_step = match run(&provider, plain_request(target.model, &endpoint, false)).await {
        Ok(ran) => ran,
        Err(failure) => return calibration.surroundings(format!("templates: {failure}")),
    };
    let report = templates_step.stream.report();
    calibration.version = report.init.as_ref().and_then(|init| init.version.clone());
    if report.init.is_none() {
        return calibration.surroundings("templates: Claude Code didn't start");
    }
    if let Some(version) = &calibration.version
        && too_old(version)
    {
        calibration.fail("version");
        return calibration;
    }
    if templates_step.failed.is_some() {
        calibration.fail("templates: the step failed");
        return calibration;
    }
    let templates = Templates::from_attachments(
        report
            .records
            .as_ref()
            .map(|records| records.attachments.iter())
            .into_iter()
            .flatten(),
    );
    if !templates.complete() {
        calibration.fail("templates: context lines");
        return calibration;
    }
    let requests = loopback.requests();
    let Some(first) = requests.first() else {
        calibration.fail("templates: no request");
        return calibration;
    };
    calibration.sdk_line = first.body["system"][1]["text"].as_str().map(str::to_owned);
    calibration.model.thinking_type = first.body["thinking"]["type"].as_str().map(str::to_owned);
    calibration.model.context_management = first
        .body
        .get("context_management")
        .filter(|edits| !edits.is_null())
        .cloned();
    calibration.model.templates = templates.clone();
    let version = calibration.version.clone().unwrap_or_default();

    // 2. The canary, with the pinned lines.
    let today = utc_date(crate::wire::common::now_ms());
    let pinned = match pinned_lines(&templates, target.model, CALIBRATION_STARTED, &today) {
        Ok(pinned) => pinned,
        Err(_) => {
            calibration.fail("templates: context lines");
            return calibration;
        }
    };
    let mut pinned_settings = settings.clone();
    pinned_settings.pinned = pinned;
    pinned_settings.version = calibration.version.clone();
    pinned_settings.calibrated = Some(super::Calibrated {
        sdk_line: calibration.sdk_line.clone(),
        thinking_type: calibration.model.thinking_type.clone(),
        context_management: calibration.model.context_management.clone(),
    });
    let provider = provider.with_settings(pinned_settings);
    for (index, request) in canary_requests(target.model, &endpoint)
        .into_iter()
        .enumerate()
    {
        let round = format!("round {}", index + 1);
        loopback.reset();
        loopback.push(Reply::text(target.model, "Calibrated."));
        let encoded = match provider.encode(&request) {
            Ok(encoded) => encoded,
            Err(error) => {
                calibration.fail(format!("{round}: encoding ({:?})", error.kind));
                continue;
            }
        };
        let controls = provider.controls(&request);
        let ran = match run(&provider, request).await {
            Ok(ran) => ran,
            Err(failure) => return calibration.surroundings(format!("{round}: {failure}")),
        };
        if ran
            .stream
            .report()
            .audit
            .as_ref()
            .is_some_and(|report| report.findings.contains(&super::Finding::DateRolled))
        {
            // The UTC date turned during the round: nothing Claude Code did.
            return calibration.surroundings(format!("{round}: the date turned"));
        }
        if let Some(error) = &ran.failed {
            calibration.fail(format!("{round}: the step failed ({:?})", error.kind));
        }
        let requests = loopback.requests();
        if requests.len() != 1 {
            calibration.fail(format!("{round}: {} requests", requests.len()));
        }
        if loopback.rejected() > 0 || loopback.other() > 0 {
            calibration.fail(format!("{round}: another HTTP request"));
        }
        if let Some(sent) = requests.first() {
            for failure in compare(
                sent,
                &encoded,
                &controls,
                &version,
                calibration.sdk_line.as_deref(),
            ) {
                calibration.fail(format!("{round}: {failure}"));
            }
        }
        for failure in audit_failures(&round, ran.stream.report().audit.as_ref()) {
            calibration.fail(failure);
        }
    }

    // 3. The resend probe.
    if target.resend_probe {
        loopback.reset();
        loopback.push(Reply::error(
            400,
            "invalid_request_error",
            SIGNATURE_REJECTED,
        ));
        loopback.push(Reply::text(target.model, "Calibrated."));
        let probed = match run(&provider, plain_request(target.model, &endpoint, true)).await {
            Ok(ran) => ran,
            Err(failure) => return calibration.surroundings(format!("resend probe: {failure}")),
        };
        let report = probed.stream.report().audit.as_ref();
        let stripped = report.is_some_and(AuditReport::thinking_stripped);
        calibration.resend_probe = Some(stripped);
        if !stripped {
            calibration.fail("resend probe: no thinking_stripped");
        }
        // A strip proves the binary emits the marker. The request for
        // this model must also pass the same hard checks as a chat step.
        if let Some(report) = report.filter(|report| report.verdict() == Verdict::Block) {
            calibration.fail(format!("resend probe: {}", report.findings[0].name()));
        }
    }
    drop(dirs);
    calibration
}

/// How one canary request differs from what Quip expected, by name.
fn compare(
    sent: &super::loopback::Recorded,
    encoded: &super::Encoded,
    controls: &super::Controls,
    version: &str,
    sdk_line: Option<&str>,
) -> Vec<String> {
    let mut failures = Vec::new();
    let body = &sent.body;
    let system: Vec<Option<&str>> = body["system"]
        .as_array()
        .map(|blocks| blocks.iter().map(|block| block["text"].as_str()).collect())
        .unwrap_or_default();
    if !system
        .first()
        .copied()
        .flatten()
        .is_some_and(|text| is_billing_block(text, version))
    {
        failures.push("billing block".to_owned());
    }
    if system.get(1).copied().flatten() != sdk_line {
        failures.push("SDK line".to_owned());
    }
    let prompt: Vec<Option<&str>> = if encoded.system_prompt.is_empty() {
        Vec::new()
    } else {
        vec![Some(encoded.system_prompt.as_str())]
    };
    if system.get(2..).unwrap_or_default() != prompt.as_slice() {
        failures.push("system prompt".to_owned());
    }
    let messages = without_cache_control(&body["messages"]);
    let expected = encoded.request_messages();
    let sent_messages = messages.as_array().map_or(&[][..], Vec::as_slice);
    if sent_messages != expected.as_slice() {
        let index = sent_messages
            .iter()
            .zip(&expected)
            .position(|(sent, expected)| sent != expected)
            .unwrap_or(sent_messages.len().min(expected.len()));
        failures.push(format!("message {index}"));
    }
    let tools: Vec<Value> = encoded
        .tools
        .iter()
        .map(|tool| json!({"name": tool.name, "description": tool.description, "input_schema": tool.parameters}))
        .collect();
    if js_normalized(&without_cache_control(&body["tools"])) != js_normalized(&Value::Array(tools))
    {
        failures.push("tools".to_owned());
    }
    let effort = body["output_config"]["effort"].as_str();
    if effort != controls.effort.as_deref() {
        failures.push("effort".to_owned());
    }
    if body["max_tokens"].as_u64() != Some(u64::from(controls.max_output_tokens)) {
        failures.push("max_tokens".to_owned());
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number() {
        assert!(too_old("2.1.298"));
        assert!(!too_old("2.1.299"));
        assert!(!too_old("2.1.1000"));
        assert!(too_old("1.9.999"));
        assert!(tested("2.1.341"));
        assert!(!tested("2.1.342"));
    }

    #[test]
    fn the_billing_block_pattern() {
        assert!(is_billing_block(
            "x-anthropic-billing-header: cc_version=2.1.341.a3f; cc_entrypoint=sdk-cli;",
            "2.1.341"
        ));
        for other in [
            "x-anthropic-billing-header: cc_version=2.1.341.a3; cc_entrypoint=sdk-cli;",
            "x-anthropic-billing-header: cc_version=2.1.340.a3f; cc_entrypoint=sdk-cli;",
            "x-anthropic-billing-header: cc_version=2.1.341.a3g; cc_entrypoint=sdk-cli;",
            "x-anthropic-billing-header: cc_version=2.1.341.a3f; cc_entrypoint=cli;",
        ] {
            assert!(!is_billing_block(other, "2.1.341"), "{other}");
        }
    }

    /// Records are kept per binary identity, owner-only, for the Quip that
    /// made them.
    #[test]
    fn the_store_keeps_records_by_identity() {
        let dir = tempfile::tempdir().unwrap();
        let store = CalibrationStore::new(dir.path());
        assert_eq!(store.load("0123456789abcdef", "0.1.0"), None);
        let record = CalibrationRecord {
            version: "2.1.341".into(),
            identity: "0123456789abcdef".into(),
            quip: "0.1.0".into(),
            passed: true,
            ..CalibrationRecord::default()
        };
        store.save(&record).unwrap();
        let path = store.directory().join("2.1.341-0123456789abcdef.json");
        assert_eq!(
            fs::metadata(&path).unwrap().mode() & 0o777,
            0o600,
            "owner-only"
        );
        assert_eq!(
            store.load("0123456789abcdef", "0.1.0"),
            Some(record.clone())
        );
        assert_eq!(store.load("0123456789abcdef", "0.2.0"), None);
        assert_eq!(store.load("fedcba9876543210", "0.1.0"), None);
        let bad = CalibrationRecord {
            version: "../x".into(),
            ..record
        };
        assert!(store.save(&bad).is_err());
    }

    #[test]
    fn obsolete_tool_drift_never_revives_an_older_success_or_clears_other_failures() {
        let dir = tempfile::tempdir().unwrap();
        let store = CalibrationStore::new(dir.path());
        let mut record = CalibrationRecord {
            version: "2.1.341".into(),
            identity: "1234".into(),
            quip: "test".into(),
            passed: true,
            resend_probe: true,
            at_ms: 1,
            models: BTreeMap::from([(
                "model".into(),
                ModelCalibration {
                    passed: true,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        store.save(&record).unwrap();
        record.at_ms = 2;
        record.version = "2.1.347".into();
        record.passed = false;
        record.failures.push("tools changed".into());
        let path = store.directory().join("2.1.347-1234.json");
        let legacy = |record: &CalibrationRecord| {
            fs::write(&path, serde_json::to_vec(record).unwrap()).unwrap();
            store.load("1234", "test")
        };
        assert_eq!(legacy(&record), None);
        record.failures.push("system prompt changed".into());
        assert_eq!(legacy(&record), Some(record.clone()));
        record.failures.pop();
        record.models.get_mut("model").unwrap().passed = false;
        assert_eq!(legacy(&record), Some(record.clone()));
        record.models.get_mut("model").unwrap().passed = true;
        store.save(&record).unwrap();
        assert_eq!(store.load("1234", "test"), Some(record));
    }

    /// Behind a stable path one identity holds a record per version it ran:
    /// the newest is loaded, whichever name the directory lists first.
    #[test]
    fn the_newest_record_of_an_identity_is_loaded() {
        for newest in ["2.1.341", "2.1.400"] {
            let dir = tempfile::tempdir().unwrap();
            let store = CalibrationStore::new(dir.path());
            for (version, at_ms) in [("2.1.341", 1), ("2.1.400", 2)] {
                let at_ms = if version == newest { 3 } else { at_ms };
                store
                    .save(&CalibrationRecord {
                        version: version.into(),
                        identity: "0123456789abcdef".into(),
                        quip: "0.1.0".into(),
                        passed: true,
                        at_ms,
                        ..CalibrationRecord::default()
                    })
                    .unwrap();
            }
            let loaded = store.load("0123456789abcdef", "0.1.0").unwrap();
            assert_eq!(loaded.version, newest);
        }
    }

    /// Each save keeps the newest two records of the binary's path (CT
    /// §14.2), the one just saved among them whatever its time, and leaves
    /// other paths, records from before the path hash, and a save in
    /// progress alone; a temporary file a stopped daemon left goes.
    #[test]
    fn the_store_keeps_the_newest_two_records_per_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = CalibrationStore::new(dir.path());
        let record = |version: &str, identity: &str, path_hash: &str, at_ms| CalibrationRecord {
            version: version.into(),
            identity: identity.into(),
            path_hash: path_hash.into(),
            quip: "0.1.0".into(),
            passed: true,
            at_ms,
            ..CalibrationRecord::default()
        };
        let names = || {
            let mut names: Vec<String> = fs::read_dir(store.directory())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        store
            .save(&record("2.1.300", "0000000000000000", "", 0))
            .unwrap();
        store
            .save(&record("2.1.300", "00000000000000ff", "ffff", 0))
            .unwrap();
        store
            .save(&record("2.1.340", "1111111111111111", "aaaa", 1))
            .unwrap();
        store
            .save(&record("2.1.341", "2222222222222222", "aaaa", 2))
            .unwrap();
        assert_eq!(names().len(), 4);
        let left = store.directory().join(".1.0.tmp");
        let fresh = store.directory().join(".1.1.tmp");
        fs::write(&left, b"").unwrap();
        fs::write(&fresh, b"").unwrap();
        fs::File::options()
            .write(true)
            .open(&left)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        store
            .save(&record("2.1.342", "3333333333333333", "aaaa", 3))
            .unwrap();
        assert_eq!(
            names(),
            [
                ".1.1.tmp",
                "2.1.300-0000000000000000.json",
                "2.1.300-00000000000000ff.json",
                "2.1.341-2222222222222222.json",
                "2.1.342-3333333333333333.json",
            ]
        );
        // A clock set back keeps the record just saved.
        store
            .save(&record("2.1.340", "1111111111111111", "aaaa", 1))
            .unwrap();
        assert_eq!(
            &names()[3..],
            [
                "2.1.340-1111111111111111.json",
                "2.1.342-3333333333333333.json",
            ]
        );
    }

    /// A model's calibration is kept per shell: the key names the model and
    /// each shell variable the snapshot sets.
    #[test]
    fn the_key_names_the_model_and_the_shell() {
        let bare = EnvView::from_vars([("PATH", "/usr/bin")]);
        assert_eq!(calibration_key("claude-opus-5-5", &bare), "claude-opus-5-5");
        let both = EnvView::from_vars([
            ("CLAUDE_CODE_SHELL", "/opt/bin/bash"),
            ("SHELL", "/bin/zsh"),
            ("TERM", "xterm"),
        ]);
        assert_eq!(
            calibration_key("claude-opus-5-5", &both),
            "claude-opus-5-5 SHELL=/bin/zsh CLAUDE_CODE_SHELL=/opt/bin/bash"
        );
    }

    /// The identity changes when the binary is replaced.
    #[test]
    fn the_identity_follows_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("claude");
        fs::write(&program, b"one").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&program, &link).unwrap();
        let first = BinaryIdentity::of(&program).unwrap();
        assert_eq!(BinaryIdentity::of(&link).unwrap(), first);
        assert_eq!(first.hash.len(), 16);
        assert_eq!(first.path_hash.len(), 16);
        assert_ne!(first.path_hash, first.hash);
        fs::write(&program, b"two, longer").unwrap();
        let second = BinaryIdentity::of(&program).unwrap();
        assert_ne!(second.hash, first.hash);
        assert_eq!(second.path_hash, first.path_hash, "the path is the same");
    }
}
