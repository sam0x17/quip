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
//! The identity is the file's, so an update behind a stable path, such as a
//! version manager's shim or a wrapper script, keeps it. Each step checks
//! the version `system/init` reports against its calibration's
//! ([`ClaudeSessionGate::version_changed`]): another version ends the step
//! before its request, transient, or blocked when older than the minimum,
//! and the binary calibrates afresh before the next one; when that
//! calibration still sees the old version, the steps run another binary
//! than the calibration (a wrapper picking the version from the
//! environment), and steps are refused with `CALIBRATION_FAILED` instead.
//! A version detected for the chat ([`ClaudeSessionSettings::version`])
//! that isn't the record's does the same before any step, once per
//! detected version, which is the only way out of a block kept for an
//! earlier version behind the same path.
//!
//! [`ClaudeSessionGate::observe`] takes each step's audit and drift
//! (CT §12.4): a changed system prompt, tools or model blocks the binary at
//! once; a changed conversation recalibrates the model and retries the
//! step, and blocks with "Claude Code changed the conversation it sent"
//! only when a step prepared from that fresh calibration changes it again
//! before any step is clean. The allowance follows the calibration a step
//! was prepared from, not the model: steps that see the same change at once
//! all retry on one recalibration, and a verdict from a calibration that
//! has since been replaced only retries. A step whose date line Claude
//! Code rewrote because the UTC date turned while it ran is retried with
//! nothing recalibrated. A step that Claude Code answered and ended by itself without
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
        calibration_key, compare_versions, tested, too_old,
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
    /// Which of the key's calibrations in this daemon the step was
    /// prepared from: a verdict counts against that one only.
    pub generation: u64,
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
    /// Each calibration key's state.
    keys: HashMap<String, KeyState>,
    /// When a step last left no request records: steps until
    /// [`RECORDS_RECHECK`] after it use the debug-log audit.
    debug_log: Option<Instant>,
    /// The binary behind the identity reported another version than the
    /// record's: calibrate afresh before the next step.
    stale: bool,
    /// The detected version a mismatch last made stale, so that each one
    /// calibrates once.
    rechecked: Option<String>,
    /// The version a step's `system/init` last reported against the
    /// record: when the calibration it caused still saw the record's, the
    /// steps run another binary than the calibration does.
    reported: Option<String>,
}

/// One calibration key's state in this daemon (CT §12.4).
#[derive(Debug, Default)]
struct KeyState {
    /// The key's calibrations so far: 0 for a record loaded from disk.
    generation: u64,
    /// A step prepared from the current calibration sent a changed
    /// conversation: calibrate again before the next step.
    recalibrate: bool,
    /// The current calibration came from such a recalibration and no step
    /// prepared from it was clean yet: another change blocks.
    after_drift: bool,
}

/// What the gate does with a step's verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// The response stands.
    Stand,
    /// The response stands, and the binary falls back to the debug-log
    /// audit.
    DebugLog,
    /// The step goes again on the key's newest calibration, which exists
    /// or another step already asked for.
    Retry,
    /// The key calibrates again, then the step goes again.
    Recalibrate,
    /// The binary is blocked.
    Block,
}

impl KeyState {
    /// The action for `verdict` from a step prepared from calibration
    /// `generation`.
    fn act(&mut self, generation: u64, verdict: Verdict) -> Action {
        let current = generation == self.generation;
        match verdict {
            Verdict::Clean | Verdict::Notice => {
                if current {
                    self.after_drift = false;
                }
                Action::Stand
            }
            Verdict::DebugLog => Action::DebugLog,
            // The conversation was Quip's but for the date, which turned
            // while the step ran: the step goes again, written for today.
            Verdict::Retry => Action::Retry,
            // Prepared from a calibration since replaced, or another step
            // prepared from the same one already asked for the next.
            Verdict::Recalibrate if !current || self.recalibrate => Action::Retry,
            Verdict::Recalibrate if !self.after_drift => {
                self.recalibrate = true;
                Action::Recalibrate
            }
            Verdict::Recalibrate | Verdict::Block => Action::Block,
        }
    }

    /// The key calibrated again; `after_drift` when a changed conversation
    /// asked for it.
    fn calibrated(&mut self, after_drift: bool) {
        self.generation += 1;
        self.recalibrate = false;
        self.after_drift = after_drift;
    }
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

    /// [`standing_block`] for `program`, with its kept record: why its
    /// steps are refused before anything runs, when they are.
    pub fn standing_block(
        &self,
        program: &Path,
        detected: Option<&str>,
    ) -> Option<(&'static str, String)> {
        let record = BinaryIdentity::of(program)
            .ok()
            .and_then(|identity| self.inner.store.load(&identity.hash, &self.inner.quip));
        standing_block(record.as_ref(), detected)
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
            if let Some(detected) = &settings.version
                && binary
                    .record
                    .as_ref()
                    .is_some_and(|record| compare_versions(detected, &record.version).is_ne())
                && binary.rechecked.as_ref() != Some(detected)
            {
                binary.rechecked = Some(detected.clone());
                binary.stale = true;
            }
            let stale = binary.stale;
            if let Some(record) = &binary.record
                && !record.passed
                && !stale
            {
                return Err(blocked(record));
            }
            let known = !stale
                && binary
                    .record
                    .as_ref()
                    .and_then(|record| record.models.get(&key))
                    .is_some();
            let probed = !stale
                && binary
                    .record
                    .as_ref()
                    .is_some_and(|record| record.resend_probe);
            let drifted = binary.keys.get(&key).is_some_and(|state| state.recalibrate);
            (!known || drifted).then_some((probed, known && drifted))
        };
        if let Some((probed, after_drift)) = needed {
            self.run(
                &identity,
                &shared,
                host,
                settings,
                &key,
                !probed,
                after_drift,
            )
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
        let generation = binary.keys.get(&key).map_or(0, |state| state.generation);
        Ok(Prepared {
            identity: identity.hash.clone(),
            key,
            generation,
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
    /// and keeps the result under `key`, as the key's next generation;
    /// `after_drift` when a changed conversation asked for it. The caller
    /// holds the binary's calibration mutex.
    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        identity: &BinaryIdentity,
        shared: &Cell,
        host: &ClaudeSessionHost,
        settings: &ClaudeSessionSettings,
        key: &str,
        resend_probe: bool,
        after_drift: bool,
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
        record.path_hash = identity.path_hash.clone();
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
        binary
            .keys
            .entry(key.to_owned())
            .or_default()
            .calibrated(after_drift);
        binary.debug_log = None;
        binary.stale = false;
        // A record that can't be kept still holds for this daemon.
        let _ = self.inner.store.save(&record);
        binary.record = Some(record);
        Ok(())
    }

    /// Claude Code reported `reported` in a step's `system/init` where the
    /// step's calibration says [`Prepared::version`]: the binary changed
    /// behind its identity, as an update behind a shim or a wrapper script
    /// does. The step fails with the error returned, before its request:
    /// transient, so that it runs again after the next step's fresh
    /// calibration, or blocked when `reported` is older than the minimum
    /// (CT §12.3). When that calibration saw the old version again, the
    /// steps run another binary than the calibration does, a wrapper that
    /// picks the version from the environment say, and the step is refused
    /// instead of calibrating again and again.
    pub fn version_changed(&self, prepared: &Prepared, reported: &str) -> ModelError {
        let shared = self.binary(&prepared.identity);
        let mut binary = lock(&shared.state);
        // A step prepared before the binary calibrated afresh changes nothing.
        let current = binary
            .record
            .as_ref()
            .is_none_or(|record| record.version == prepared.version);
        if too_old(reported) {
            binary.stale |= current;
            return version_blocked(reported);
        }
        if current && !binary.stale && binary.reported.as_deref() == Some(reported) {
            // The calibration this version's first step caused saw the
            // record's version again: another calibration wouldn't differ.
            return refused(
                CALIBRATION_FAILED,
                format!(
                    "Claude Code is {} when Quip checks it but {reported} when it runs a request, so Quip can't check the binary it runs; point the claude-session program at Claude Code itself, not a wrapper that picks the version",
                    prepared.version
                ),
            );
        }
        if current {
            binary.stale = true;
            binary.reported = Some(reported.to_owned());
        }
        ModelError::transient(
            ErrorKind::Transport,
            format!(
                "Claude Code is {reported} now, not the {} Quip checked; Quip checks it again before the request",
                prepared.version
            ),
            TransientCause::Connect,
        )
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
        let verdict = audit.verdict();
        let action = binary
            .keys
            .entry(prepared.key.clone())
            .or_default()
            .act(prepared.generation, verdict);
        match action {
            Action::Stand => None,
            Action::DebugLog => {
                binary.debug_log = Some(Instant::now());
                self.notice(identity, GateNotice::RecordsMissing { version });
                None
            }
            Action::Retry if verdict == Verdict::Retry => Some(retry_after_rollover()),
            Action::Retry | Action::Recalibrate => Some(retry_after_drift()),
            Action::Block if verdict == Verdict::Recalibrate => Some(self.block(
                &mut binary,
                &audit.failures(),
                format!("Claude Code {version} changed the conversation it sent; the Claude-session transport is blocked for this Claude Code"),
            )),
            Action::Block => Some(self.block(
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

/// Why every step on a binary is refused before it calibrates or sends
/// anything, as [`ClaudeSessionGate::prepare`] decides it (CT §12.3): the
/// code and the message. `detected` is the version `claude --version`
/// reported, `record` the binary's kept calibration record. A version
/// older than the minimum is blocked; so is a record that failed, unless
/// the detected version is another, which calibrates again. Reports use it
/// to say a login is blocked without running a step.
pub fn standing_block(
    record: Option<&CalibrationRecord>,
    detected: Option<&str>,
) -> Option<(&'static str, String)> {
    if let Some(version) = detected
        && too_old(version)
    {
        return Some((VERSION_BLOCKED, version_blocked(version).message));
    }
    let record = record.filter(|record| !record.passed)?;
    if detected.is_some_and(|detected| compare_versions(detected, &record.version).is_ne()) {
        return None;
    }
    let error = blocked(record);
    let code = if error.provider_code.as_deref() == Some(VERSION_BLOCKED) {
        VERSION_BLOCKED
    } else {
        CALIBRATION_FAILED
    };
    Some((code, error.message))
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

/// The error that has the executor run the step again after the UTC date
/// turned while Claude Code ran it.
fn retry_after_rollover() -> ModelError {
    ModelError::transient(
        ErrorKind::UncertainResponse,
        "the date changed while Claude Code ran the request; Quip sends it again",
        TransientCause::ProviderFinishError,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The retry allowance follows the calibration a step was prepared
    /// from (CT §12.4).
    #[test]
    fn a_changed_conversation_counts_against_its_own_calibration() {
        let mut state = KeyState::default();
        state.calibrated(false);
        // Two steps prepared from the first calibration see the same
        // change: one recalibration, and both go again.
        assert_eq!(state.act(1, Verdict::Recalibrate), Action::Recalibrate);
        assert_eq!(state.act(1, Verdict::Recalibrate), Action::Retry);
        state.calibrated(true);
        // A step prepared before the recalibration only goes again, and its
        // clean answer doesn't vouch for the new calibration.
        assert_eq!(state.act(1, Verdict::Recalibrate), Action::Retry);
        assert_eq!(state.act(1, Verdict::Clean), Action::Stand);
        assert!(state.after_drift);
        // The change again, from the fresh calibration: blocked.
        assert_eq!(state.act(2, Verdict::Recalibrate), Action::Block);

        let mut state = KeyState::default();
        state.calibrated(false);
        assert_eq!(state.act(1, Verdict::Recalibrate), Action::Recalibrate);
        state.calibrated(true);
        // A clean step from the fresh calibration restores the allowance.
        assert_eq!(state.act(2, Verdict::Notice), Action::Stand);
        assert_eq!(state.act(2, Verdict::Recalibrate), Action::Recalibrate);
        // A turned date retries and changes nothing; a purity failure
        // blocks whatever the calibration.
        assert_eq!(state.act(2, Verdict::Retry), Action::Retry);
        assert!(state.recalibrate && !state.after_drift);
        assert_eq!(state.act(1, Verdict::Block), Action::Block);
        assert_eq!(state.act(2, Verdict::DebugLog), Action::DebugLog);
    }

    /// What a report says before any step (CT §12.3): a version older than
    /// the minimum, or a failed record that the detected version doesn't
    /// replace, blocks every step.
    #[test]
    fn a_standing_block_is_what_prepare_refuses_before_anything_runs() {
        let record = |version: &str, passed: bool, failures: &[&str]| CalibrationRecord {
            version: version.into(),
            passed,
            failures: failures
                .iter()
                .map(|failure| (*failure).to_owned())
                .collect(),
            ..CalibrationRecord::default()
        };
        let (code, message) = standing_block(None, Some("2.1.100")).unwrap();
        assert_eq!(code, VERSION_BLOCKED);
        assert!(message.starts_with("Claude Code 2.1.100 is older than 2.1.299"));
        assert_eq!(standing_block(None, Some("2.1.340")), None);
        assert_eq!(standing_block(None, None), None);

        let failed = record("2.1.340", false, &["resend probe"]);
        let (code, message) = standing_block(Some(&failed), Some("2.1.340")).unwrap();
        assert_eq!(code, CALIBRATION_FAILED);
        assert!(message.contains("(resend probe)"), "{message}");
        assert_eq!(
            standing_block(Some(&failed), None).map(|(code, _)| code),
            Some(CALIBRATION_FAILED)
        );
        // Another version behind the same path calibrates again.
        assert_eq!(standing_block(Some(&failed), Some("2.1.341")), None);
        assert_eq!(
            standing_block(Some(&record("2.1.340", true, &[])), Some("2.1.340")),
            None
        );
        let old = record("2.1.200", false, &["version"]);
        assert_eq!(
            standing_block(Some(&old), None).map(|(code, _)| code),
            Some(VERSION_BLOCKED)
        );
    }
}
