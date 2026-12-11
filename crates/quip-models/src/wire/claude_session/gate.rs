//! The transport's hard gates (CT §12.2-§12.4): no step on a binary that
//! hasn't passed calibration for the step's model, and every step's audit
//! acted on.
//!
//! [`ClaudeSessionGate::prepare`] runs before each step. It finds the
//! binary's identity, loads its [`CalibrationRecord`] or calibrates
//! (one binary at a time, steps queuing behind its mutex), and hands back
//! what the step needs: the version, the [`Templates`] of the model and
//! the snapshot's shell ([`calibration_key`]), and what the audit expects. The version policy:
//!
//! - older than [`super::MIN_CLAUDE_SESSION`]: blocked,
//!   `claude.session_version`;
//! - calibration fails: blocked for that binary,
//!   `claude.session_calibration_failed`, naming the failed check;
//! - untested and passing: allowed, with a one-time notice.
//!
//! A run that failed for its surroundings isn't kept: the step fails
//! `Transport`, transient, and the next one calibrates again.
//!
//! [`ClaudeSessionGate::observe`] takes each step's audit and drift
//! (CT §12.4): a changed system prompt, tools or model blocks the binary at
//! once; a changed conversation recalibrates the model and retries the
//! step once, then blocks with "Claude Code changed the conversation it
//! sent"; a step that Claude Code answered and ended by itself without
//! request records switches the binary to the debug-log audit for
//! [`RECORDS_RECHECK`], after which a step reads its records again, and
//! the first one that has them, or a calibration, ends the fallback; a
//! step with nothing to audit (no request went out, or a kill may have cut
//! the records off) leaves the binary as it was; a hidden resend and the
//! stream's drift give one notice per binary and kind. A block is kept in the record, so it holds
//! until Claude Code is updated. Blocks are `ErrorKind::Refused`, never
//! retried, and never fall back to another transport.

use super::{
    Audit, ClaudeSessionHost, ClaudeSessionSettings, Drift,
    audit::{AuditReport, Finding, Verdict},
    calibrate::{
        BinaryIdentity, CalibrationRecord, CalibrationStore, CalibrationTarget, calibrate,
        calibration_key, tested, too_old,
    },
    context::Templates,
};
use crate::{ErrorKind, ModelError, TransientCause, wire::anthropic::model::ModelTraits};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// The code of a binary blocked by calibration.
pub const CALIBRATION_FAILED: &str = "claude.session_calibration_failed";

/// The code of a binary older than the minimum.
pub const VERSION_BLOCKED: &str = "claude.session_version";

/// The code of a binary blocked by a step's audit.
pub const DRIFT_BLOCKED: &str = "claude.session_drift";

/// How long a binary that left no request records stays on the debug-log
/// audit before a step reads its records again (CT §12.4).
pub const RECORDS_RECHECK: Duration = Duration::from_secs(600);

/// Something the gate tells the user once per binary (CT §12.3, §12.4).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GateNotice {
    /// A version Quip hasn't tested passed calibration.
    UntestedVersion { version: String },
    /// Claude Code did something the transport doesn't expect; the step's
    /// own outcome stood.
    Drift { version: String, kind: String },
    /// No request records: the debug-log audit stands in until a step
    /// finds them again.
    RecordsMissing { version: String },
    /// The route's requests went out with another credential kind.
    CredentialLabel { label: String },
}

impl fmt::Display for GateNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UntestedVersion { version } => write!(
                f,
                "Claude Code {version} hasn't been tested with Quip's Claude-session transport; it passed Quip's local checks"
            ),
            Self::Drift { version, kind } => write!(
                f,
                "Claude Code {version} did something Quip's Claude-session transport doesn't expect ({kind}); the response stood"
            ),
            Self::RecordsMissing { version } => write!(
                f,
                "Claude Code {version} didn't record its requests; Quip checks its debug log instead until they come back"
            ),
            Self::CredentialLabel { label } => write!(
                f,
                "Claude Code sent this route's requests with a {label} credential"
            ),
        }
    }
}

/// What a step needs from a passed calibration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prepared {
    /// The binary, for [`ClaudeSessionGate::observe`].
    pub identity: String,
    /// The model's calibration key: the model and the snapshot's shell.
    pub key: String,
    pub version: String,
    pub templates: Templates,
    pub sdk_line: Option<String>,
    pub thinking_type: Option<String>,
    pub context_management: Option<Value>,
    /// The binary falls back to the debug-log audit.
    pub debug_log: bool,
}

/// One binary's state in this daemon.
#[derive(Debug, Default)]
struct Binary {
    record: Option<CalibrationRecord>,
    /// Calibration keys to calibrate again before their next step.
    recalibrate: HashSet<String>,
    /// Calibration keys already recalibrated for a changed conversation:
    /// the next change blocks.
    retried: HashSet<String>,
    /// When a step last left no request records: steps until
    /// [`RECORDS_RECHECK`] after it use the debug-log audit.
    debug_log: Option<Instant>,
}

/// A binary's state, and the mutex its calibrations queue on.
#[derive(Debug, Default)]
struct Cell {
    calibrating: tokio::sync::Mutex<()>,
    state: Mutex<Binary>,
}

type Shared = Arc<Cell>;

/// The gate. Clones share the state.
#[derive(Clone)]
pub struct ClaudeSessionGate {
    inner: Arc<Inner>,
}

struct Inner {
    store: CalibrationStore,
    quip: String,
    binaries: Mutex<HashMap<String, Shared>>,
    notices: Mutex<Vec<GateNotice>>,
    /// `(identity, notice)` pairs already handed out.
    told: Mutex<HashSet<(String, GateNotice)>>,
    /// [`RECORDS_RECHECK`], in milliseconds.
    recheck_ms: AtomicU64,
}

impl fmt::Debug for ClaudeSessionGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeSessionGate")
            .field("store", &self.inner.store.directory())
            .field("quip", &self.inner.quip)
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refused(code: &str, message: String) -> ModelError {
    ModelError {
        provider_code: Some(code.into()),
        ..ModelError::new(ErrorKind::Refused, message)
    }
}

impl ClaudeSessionGate {
    /// A gate keeping records under `state_dir` (`$QUIP_STATE/claude-session`)
    /// for the Quip version `quip`.
    pub fn new(state_dir: &Path, quip: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(Inner {
                store: CalibrationStore::new(state_dir),
                quip: quip.into(),
                binaries: Mutex::new(HashMap::new()),
                notices: Mutex::new(Vec::new()),
                told: Mutex::new(HashSet::new()),
                recheck_ms: AtomicU64::new(millis(RECORDS_RECHECK)),
            }),
        }
    }

    /// Steps read a binary's records again `after` it last left none,
    /// instead of [`RECORDS_RECHECK`]. Clones share it.
    pub fn with_records_recheck(self, after: Duration) -> Self {
        self.inner
            .recheck_ms
            .store(millis(after), Ordering::Relaxed);
        self
    }

    fn recheck(&self) -> Duration {
        Duration::from_millis(self.inner.recheck_ms.load(Ordering::Relaxed))
    }

    pub fn store(&self) -> &CalibrationStore {
        &self.inner.store
    }

    /// The notices not yet handed out, each once.
    pub fn take_notices(&self) -> Vec<GateNotice> {
        std::mem::take(&mut *lock(&self.inner.notices))
    }

    fn notice(&self, identity: &str, notice: GateNotice) {
        if lock(&self.inner.told).insert((identity.to_owned(), notice.clone())) {
            lock(&self.inner.notices).push(notice);
        }
    }

    fn binary(&self, identity: &str) -> Shared {
        Arc::clone(
            lock(&self.inner.binaries)
                .entry(identity.to_owned())
                .or_default(),
        )
    }

    /// What a step of `settings` on `host` needs, calibrating first when
    /// the binary, or the model with the snapshot's shell, hasn't been; or
    /// why the route is blocked.
    pub async fn prepare(
        &self,
        host: &ClaudeSessionHost,
        settings: &ClaudeSessionSettings,
    ) -> Result<Prepared, ModelError> {
        if let Some(version) = &settings.version
            && too_old(version)
        {
            return Err(version_blocked(version));
        }
        let identity = BinaryIdentity::of(&settings.program).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ModelError {
                    provider_code: Some("claude.cli_missing".into()),
                    ..ModelError::new(
                        ErrorKind::Unsupported,
                        "Claude Code's claude command wasn't found",
                    )
                }
            } else {
                ModelError::transient(
                    ErrorKind::Transport,
                    format!("Quip couldn't read Claude Code's binary ({})", error.kind()),
                    TransientCause::Connect,
                )
            }
        })?;
        let shared = self.binary(&identity.hash);
        let _calibrating = shared.calibrating.lock().await;
        let model = settings.model.clone();
        let key = calibration_key(&model, &settings.snapshot);
        let needed = {
            let mut binary = lock(&shared.state);
            if binary.record.is_none() {
                binary.record = self.inner.store.load(&identity.hash, &self.inner.quip);
            }
            if let Some(record) = &binary.record
                && !record.passed
            {
                return Err(blocked(record));
            }
            let known = binary
                .record
                .as_ref()
                .and_then(|record| record.models.get(&key))
                .is_some();
            (!known || binary.recalibrate.contains(&key)).then(|| {
                binary
                    .record
                    .as_ref()
                    .is_some_and(|record| record.resend_probe)
            })
        };
        if let Some(probed) = needed {
            self.run(&identity, &shared, host, settings, &key, !probed)
                .await?;
        }
        let binary = lock(&shared.state);
        let record = binary
            .record
            .as_ref()
            .ok_or_else(|| ModelError::new(ErrorKind::Protocol, "no calibration record"))?;
        if !record.passed {
            return Err(blocked(record));
        }
        let calibrated = record
            .models
            .get(&key)
            .ok_or_else(|| ModelError::new(ErrorKind::Protocol, "no model calibration"))?;
        if !calibrated.passed {
            return Err(refused(
                CALIBRATION_FAILED,
                format!(
                    "Claude Code {} failed Quip's checks for {model} ({}); the Claude-session transport is blocked for it",
                    record.version,
                    first(&calibrated.failures)
                ),
            ));
        }
        if !tested(&record.version) {
            self.notice(
                &identity.hash,
                GateNotice::UntestedVersion {
                    version: record.version.clone(),
                },
            );
        }
        Ok(Prepared {
            identity: identity.hash.clone(),
            key,
            version: record.version.clone(),
            templates: calibrated.templates.clone(),
            sdk_line: record.sdk_line.clone(),
            thinking_type: calibrated.thinking_type.clone(),
            context_management: calibrated.context_management.clone(),
            debug_log: binary
                .debug_log
                .is_some_and(|since| since.elapsed() < self.recheck()),
        })
    }

    /// Calibrates `settings.model` with the snapshot's shell on the binary
    /// and keeps the result under `key`. The caller holds the binary's
    /// calibration mutex.
    async fn run(
        &self,
        identity: &BinaryIdentity,
        shared: &Cell,
        host: &ClaudeSessionHost,
        settings: &ClaudeSessionSettings,
        key: &str,
        resend_probe: bool,
    ) -> Result<(), ModelError> {
        let model = settings.model.clone();
        let traits: &ModelTraits = &settings.traits;
        let target = CalibrationTarget {
            host,
            program: &identity.path,
            model: &model,
            one_m: settings.one_m,
            traits,
            display: settings.display,
            snapshot: &settings.snapshot,
            resend_probe,
        };
        let calibration = calibrate(&target).await;
        if calibration.environmental {
            return Err(ModelError::transient(
                ErrorKind::Transport,
                format!(
                    "Quip couldn't check Claude Code before its first request ({})",
                    first(&calibration.model.failures)
                ),
                TransientCause::Connect,
            ));
        }
        let version = calibration
            .version
            .clone()
            .unwrap_or_else(|| "unknown".into());
        let mut binary = lock(&shared.state);
        let mut record = binary
            .record
            .take()
            .filter(|record| record.version == version)
            .unwrap_or_else(|| CalibrationRecord {
                version: version.clone(),
                identity: identity.hash.clone(),
                quip: self.inner.quip.clone(),
                passed: true,
                ..CalibrationRecord::default()
            });
        record.at_ms = crate::wire::common::now_ms();
        if calibration.sdk_line.is_some() {
            record.sdk_line = calibration.sdk_line.clone();
        }
        if calibration
            .model
            .failures
            .iter()
            .any(|failure| failure == "version")
        {
            record.passed = false;
            record.failures = vec!["version".into()];
        }
        if let Some(passed) = calibration.resend_probe {
            record.resend_probe = true;
            if !passed {
                record.passed = false;
                record.failures.push("resend probe".into());
            }
        }
        record.models.insert(key.to_owned(), calibration.model);
        binary.recalibrate.remove(key);
        binary.debug_log = None;
        // A record that can't be kept still holds for this daemon.
        let _ = self.inner.store.save(&record);
        binary.record = Some(record);
        Ok(())
    }

    /// Acts on a finished step's audit and drift (CT §12.4): `Some` fails
    /// the step with that error, even when its response was complete.
    pub fn observe(
        &self,
        prepared: &Prepared,
        audit: Option<&AuditReport>,
        drift: &[Drift],
    ) -> Option<ModelError> {
        let identity = prepared.identity.as_str();
        let key = prepared.key.as_str();
        let version = prepared.version.clone();
        for kind in drift {
            self.notice(
                identity,
                GateNotice::Drift {
                    version: version.clone(),
                    kind: drift_name(*kind).into(),
                },
            );
        }
        let audit = audit?;
        for finding in &audit.findings {
            match finding {
                Finding::ExtraRequests(_) if !audit.thinking_stripped() => self.notice(
                    identity,
                    GateNotice::Drift {
                        version: version.clone(),
                        kind: "a hidden resend".into(),
                    },
                ),
                Finding::CredentialLabel => {
                    for label in &audit.credentials {
                        self.notice(
                            identity,
                            GateNotice::CredentialLabel {
                                label: label.clone(),
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        let shared = self.binary(identity);
        let mut binary = lock(&shared.state);
        if audit.source == Audit::Records && !audit.findings.contains(&Finding::MissingRecords) {
            binary.debug_log = None;
        }
        match audit.verdict() {
            Verdict::Clean | Verdict::Notice => {
                binary.retried.remove(key);
                None
            }
            Verdict::DebugLog => {
                binary.debug_log = Some(Instant::now());
                self.notice(identity, GateNotice::RecordsMissing { version });
                None
            }
            Verdict::Recalibrate if !binary.retried.contains(key) => {
                binary.retried.insert(key.to_owned());
                binary.recalibrate.insert(key.to_owned());
                Some(retry_after_drift())
            }
            Verdict::Recalibrate => {
                binary.retried.remove(key);
                Some(self.block(
                    &mut binary,
                    &audit.failures(),
                    format!("Claude Code {version} changed the conversation it sent; the Claude-session transport is blocked for this Claude Code"),
                ))
            }
            Verdict::Block => Some(self.block(
                &mut binary,
                &audit.failures(),
                format!(
                    "Claude Code {version} changed what it sent ({}); the Claude-session transport is blocked for this Claude Code",
                    first(&audit.failures())
                ),
            )),
        }
    }

    /// Blocks the binary for good: the record keeps the failure.
    fn block(&self, binary: &mut Binary, failures: &[String], message: String) -> ModelError {
        if let Some(record) = binary.record.as_mut() {
            record.passed = false;
            record.failures = failures.to_vec();
            let _ = self.inner.store.save(record);
        }
        refused(DRIFT_BLOCKED, message)
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The first failure's name, or "unknown".
fn first(failures: &[String]) -> &str {
    failures.first().map_or("unknown", String::as_str)
}

fn version_blocked(version: &str) -> ModelError {
    refused(
        VERSION_BLOCKED,
        format!(
            "Claude Code {version} is older than {}, the oldest Quip's Claude-session transport runs on; update Claude Code",
            super::calibrate::MIN_CLAUDE_SESSION
        ),
    )
}

fn blocked(record: &CalibrationRecord) -> ModelError {
    if record.failures.iter().any(|failure| failure == "version") {
        return version_blocked(&record.version);
    }
    refused(
        CALIBRATION_FAILED,
        format!(
            "Claude Code {} failed Quip's checks ({}); the Claude-session transport is blocked for it until Claude Code is updated",
            record.version,
            first(&record.failures)
        ),
    )
}

/// The error that has the executor run the step again after the gate
/// marked the model for calibration.
fn retry_after_drift() -> ModelError {
    ModelError::transient(
        ErrorKind::UncertainResponse,
        "Claude Code sent a different conversation than Quip wrote; Quip checks Claude Code again and retries",
        TransientCause::ProviderFinishError,
    )
}

fn drift_name(drift: Drift) -> &'static str {
    match drift {
        Drift::SecondRequest => "a second request",
        Drift::ApiRetry => "a retry",
        Drift::AssistantMismatch => "assistant frames that disagree with the stream",
        Drift::NonStreaming => "a non-streaming response",
        Drift::ToolCall => "a tool call it ran",
        Drift::PostStopTimeout => "no result after the response",
        Drift::OutputAfterStop => "output after the response",
        Drift::UnknownReason => "an error reason Quip doesn't know",
    }
}
