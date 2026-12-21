//! Runtime capacity health (design sections 5.5a and 6.6).
//!
//! `capacity/health-<backend>-<model>.json` keeps, for the measurement the
//! engine runs with, the capacity errors model requests met and the
//! llama.cpp loads that did not land entirely on the GPU. A new receipt
//! starts the record again.
//!
//! - Two capacity errors within 24 hours at prompt sizes at or below 90% of
//!   the generation's ceiling set a temporary cap at 90% of the smallest
//!   failing prompt, never below the 32,768-token minimum supported
//!   ceiling, with a notice. A run counts once: the executor reports each
//!   model turn's first error, and a later error of a run that already
//!   reported one is not recorded. The cap lives in memory only: the next
//!   engine launch, a daemon restart or a new receipt clears it, because a
//!   Mac's guard depends on what else runs at the time.
//! - Three loads within 24 hours that were Spilled or Unknown with no
//!   foreign compute process on the GPU mark the receipt suspect, so status
//!   and the TUI suggest a re-probe. A load `allow_partial_offload` kept at
//!   a context above the receipt's full-offload measurement, or without
//!   one, spills by design and does not count; it still shows its notice.
//!
//! The record holds sizes, kinds and times only, never prompts or backend
//! output. Like the other capacity records it is owner-only, versioned,
//! bounded and rejects unknown fields; older builds ignore the file.

use super::{
    RECEIPT_DIRECTORY, grouped,
    plan::MINIMUM_CONTEXT,
    profile_file_stem,
    records::{
        AppliedCapacity, CAPACITY_RECORD_SCHEMA_VERSION, PlacementVerdict, read_record,
        write_record,
    },
};
use quip_types::{RunId, TimestampMs};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// How far back errors and loads count.
pub const HEALTH_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;
/// Errors count toward the cap at or below this share of the ceiling, and
/// the cap is this share of the smallest failing prompt.
pub const CAP_PERCENT: u64 = 90;
/// Errors within the window that set the cap.
pub const CAP_ERRORS: usize = 2;
/// Unexplained degraded loads within the window that mark the receipt
/// suspect.
pub const SUSPECT_LOADS: usize = 3;
/// Entries each list keeps; older ones are dropped first.
pub const MAX_HEALTH_ENTRIES: usize = 16;
/// Runs the monitor remembers as having reported a capacity error.
const REMEMBERED_RUNS: usize = 64;
pub const MAX_HEALTH_BYTES: usize = 16 * 1024;

/// What kind of capacity error a request met.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityErrorKind {
    /// The backend's memory guard refused the prompt, or llama.cpp could not
    /// allocate for it.
    MemoryAdmission,
    /// The prompt did not fit the backend's context.
    ContextOverflow,
}

/// One capacity error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityError {
    pub at_ms: TimestampMs,
    pub kind: CapacityErrorKind,
    /// The request's prompt size, counted or estimated.
    pub prompt_tokens: u64,
    /// The generation's ceiling when the error happened.
    pub ceiling_tokens: u64,
}

impl CapacityError {
    /// The prompt was at or below 90% of the ceiling, so the ceiling, not
    /// the prompt, is the likely problem.
    pub fn below_ceiling(&self) -> bool {
        u128::from(self.prompt_tokens) * 100
            <= u128::from(self.ceiling_tokens) * u128::from(CAP_PERCENT)
    }
}

/// One llama.cpp load that did not land entirely on the GPU.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DegradedLoad {
    pub at_ms: TimestampMs,
    pub verdict: PlacementVerdict,
    pub context_tokens: u64,
    /// Another process's compute context was on the GPU, which explains a
    /// shortfall without the receipt being wrong.
    pub foreign_compute: bool,
    /// `allow_partial_offload` kept the load instead of unloading it.
    pub kept: bool,
    /// The kept load's context was above the receipt's full-offload
    /// measurement, or no measurement applied, so it spilled by design and
    /// says nothing about the receipt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expected: bool,
}

/// A failure of shared admission, independent of any one prompt's size.
/// These events never count against a chat's token ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolEventKind {
    /// Memory ran short during overlapping requests.
    Pressure,
    /// A cancelled request exceeded the wait for backend confirmation.
    Orphaned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolEvent {
    pub at_ms: TimestampMs,
    pub kind: PoolEventKind,
}

/// `capacity/health-<backend>-<model>.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthRecord {
    pub schema_version: u32,
    pub backend: String,
    pub model: String,
    /// The receipt the engine ran with, as [`AppliedCapacity::receipt_digest`]
    /// names it, or `None` for a pin or the fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<CapacityError>,
    /// History only. Active row limits belong to the running engine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pool_events: Vec<PoolEvent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loads: Vec<DegradedLoad>,
    /// When unexplained degraded loads marked the receipt suspect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspect_at_ms: Option<TimestampMs>,
}

/// The temporary ceiling repeated capacity errors call for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HealthCap {
    pub tokens: u64,
    /// Errors within the window at or below 90% of their ceiling.
    pub errors: usize,
    /// The smallest prompt among them.
    pub smallest_prompt: u64,
}

impl HealthCap {
    /// `Capacity errors at 412,000 tokens (2 in 24 h); …`.
    pub fn notice(&self) -> String {
        format!(
            "Capacity errors at {} tokens ({} in 24 h); the measured ceiling may be too high \
             for current memory use. Choose a lower ceiling in /model.",
            grouped(self.smallest_prompt),
            self.errors
        )
    }
}

impl HealthRecord {
    pub fn new(backend: &str, model: &str, receipt_digest: Option<String>) -> Self {
        Self {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            backend: backend.to_owned(),
            model: model.to_owned(),
            receipt_digest,
            errors: Vec::new(),
            pool_events: Vec::new(),
            loads: Vec::new(),
            suspect_at_ms: None,
        }
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != CAPACITY_RECORD_SCHEMA_VERSION {
            return Err("unsupported capacity health schema");
        }
        if self.backend.is_empty()
            || self.model.is_empty()
            || self.errors.len() > MAX_HEALTH_ENTRIES
            || self.pool_events.len() > MAX_HEALTH_ENTRIES
            || self.loads.len() > MAX_HEALTH_ENTRIES
            || self.receipt_digest.as_deref().is_some_and(|digest| {
                digest.strip_prefix("sha256:").is_none_or(|hex| {
                    hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit())
                })
            })
        {
            return Err("capacity health record is malformed");
        }
        Ok(())
    }

    fn recent(at_ms: TimestampMs, now: TimestampMs) -> bool {
        at_ms <= now && now - at_ms < HEALTH_WINDOW_MS
    }

    /// The cap the errors of the last 24 hours call for, if two or more
    /// were at or below 90% of their ceiling. It never goes below the
    /// backend's minimum supported ceiling.
    pub fn cap(&self, now: TimestampMs) -> Option<HealthCap> {
        let counted: Vec<&CapacityError> = self
            .errors
            .iter()
            .filter(|error| Self::recent(error.at_ms, now) && error.below_ceiling())
            .collect();
        if counted.len() < CAP_ERRORS {
            return None;
        }
        let smallest_prompt = counted.iter().map(|error| error.prompt_tokens).min()?;
        Some(HealthCap {
            tokens: (smallest_prompt * CAP_PERCENT / 100).max(MINIMUM_CONTEXT),
            errors: counted.len(),
            smallest_prompt,
        })
    }

    /// Capacity errors within the last 24 hours, whatever their size.
    pub fn recent_errors(&self, now: TimestampMs) -> usize {
        self.errors
            .iter()
            .filter(|error| Self::recent(error.at_ms, now))
            .count()
    }

    /// Degraded loads within the last 24 hours with no foreign compute
    /// process to explain them and no partial offload that expected them.
    pub fn unexplained_loads(&self, now: TimestampMs) -> usize {
        self.loads
            .iter()
            .filter(|load| Self::recent(load.at_ms, now) && !load.foreign_compute && !load.expected)
            .count()
    }

    fn push_error(&mut self, error: CapacityError) {
        self.errors.push(error);
        let excess = self.errors.len().saturating_sub(MAX_HEALTH_ENTRIES);
        self.errors.drain(..excess);
    }

    /// Record `load`, and mark the receipt suspect once enough loads have
    /// no other explanation.
    fn push_load(&mut self, load: DegradedLoad) {
        let now = load.at_ms;
        self.loads.push(load);
        let excess = self.loads.len().saturating_sub(MAX_HEALTH_ENTRIES);
        self.loads.drain(..excess);
        if self.suspect_at_ms.is_none() && self.unexplained_loads(now) >= SUSPECT_LOADS {
            self.suspect_at_ms = Some(now);
        }
    }

    /// What to tell the user about a suspect receipt, which names the GPUs
    /// of a `split` across several of them.
    pub fn suspect_notice(&self, split: bool) -> Option<String> {
        self.suspect_reason(split)
            .map(|reason| format!("{reason} Run /probe to measure it again."))
    }

    /// Doctor also reports this when the user has disabled probe suggestions.
    pub fn suspect_reason(&self, split: bool) -> Option<String> {
        self.suspect_at_ms?;
        let (gpu, this) = if split {
            ("GPUs", "these GPUs")
        } else {
            ("GPU", "this GPU")
        };
        Some(format!(
            "{SUSPECT_LOADS} llama.cpp loads in 24 hours did not land entirely on the {gpu} while \
             no other GPU job ran, so the measured capacity may no longer fit {this}; a driver \
             or desktop change may have taken GPU memory."
        ))
    }
}

fn health_name(backend: &str, model: &str) -> String {
    format!("health-{}.json", profile_file_stem(backend, model))
}

/// `<state>/capacity/health-<backend>-<model>.json`.
pub fn health_path(state_dir: &Path, backend: &str, model: &str) -> PathBuf {
    state_dir
        .join(RECEIPT_DIRECTORY)
        .join(health_name(backend, model))
}

/// Read the health record for `backend` and `model`. A record naming
/// another backend or model is refused.
pub fn read_health(
    state_dir: &Path,
    backend: &str,
    model: &str,
) -> io::Result<Option<HealthRecord>> {
    let record: Option<HealthRecord> = read_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        &health_name(backend, model),
        MAX_HEALTH_BYTES,
        HealthRecord::validate,
    )?;
    if record
        .as_ref()
        .is_some_and(|record| record.backend != backend || record.model != model)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "capacity health record names another backend or model",
        ));
    }
    Ok(record)
}

pub fn write_health(state_dir: &Path, record: &HealthRecord) -> io::Result<()> {
    write_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        &health_name(&record.backend, &record.model),
        record,
        MAX_HEALTH_BYTES,
        HealthRecord::validate,
    )
}

/// The current time for health records, which tests replace.
pub type HealthClock = Arc<dyn Fn() -> TimestampMs + Send + Sync>;

/// The daemon's health of the managed engine, shared by its routes, which
/// see capacity errors, and the llama.cpp loader, which sees placements.
/// Recording never blocks a request: a record that cannot be written is
/// reported once on stderr and the in-memory state still applies.
pub struct HealthMonitor {
    /// Where the record is kept, or `None` to keep it in memory only.
    state_dir: Option<PathBuf>,
    clock: HealthClock,
    state: Mutex<MonitorState>,
    #[cfg(test)]
    ceiling_changed: tokio::sync::Notify,
    /// Run ids stay in this daemon even when a model changes its place
    /// in the next generation. Only installed catalog models are tracked.
    runs: Arc<Mutex<RecentRuns>>,
}

#[derive(Default)]
struct RecentRuns {
    by_model: BTreeMap<(String, String), VecDeque<RunId>>,
}

impl RecentRuns {
    fn first_error(&mut self, record: &HealthRecord, run: RunId) -> bool {
        let key = (record.backend.clone(), record.model.clone());
        let runs = self.by_model.entry(key).or_default();
        if runs.contains(&run) {
            return false;
        }
        if runs.len() == REMEMBERED_RUNS {
            runs.pop_front();
        }
        runs.push_back(run);
        true
    }
}

#[derive(Default)]
struct MonitorState {
    /// The record of the launched generation's receipt.
    record: Option<HealthRecord>,
    /// The launched generation's ceiling.
    ceiling: u64,
    /// The launched generation is split across several GPUs.
    split: bool,
    /// The full-offload ceiling of the receipt the generation launched
    /// with, which a context pin with `allow_partial_offload` may exceed.
    measured: Option<u64>,
    cap: Option<HealthCap>,
    /// A hard limit from token counting, independent of memory errors.
    backend_limit: Option<u64>,
    /// The notice of a degraded load `allow_partial_offload` kept.
    degraded: Option<String>,
    /// The notice of a split load whose pipeline parallelism llama.cpp
    /// turned off.
    pipeline_off: Option<String>,
    write_failed: bool,
}

impl HealthMonitor {
    /// A monitor that keeps its record under `state_dir`.
    pub fn new(state_dir: &Path) -> Self {
        Self::with_clock(Some(state_dir), Arc::new(crate::now_ms))
    }

    /// A monitor that keeps nothing on disk, for routes built without a
    /// state directory.
    pub fn in_memory() -> Self {
        Self::with_clock(None, Arc::new(crate::now_ms))
    }

    pub fn with_clock(state_dir: Option<&Path>, clock: HealthClock) -> Self {
        Self {
            state_dir: state_dir.map(Path::to_owned),
            clock,
            state: Mutex::default(),
            #[cfg(test)]
            ceiling_changed: tokio::sync::Notify::new(),
            runs: Arc::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MonitorState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn write(&self, state: &mut MonitorState) {
        let (Some(state_dir), Some(record)) = (&self.state_dir, &state.record) else {
            return;
        };
        match write_health(state_dir, record) {
            Ok(()) => state.write_failed = false,
            Err(error) if !state.write_failed => {
                state.write_failed = true;
                eprintln!("quip: could not record the engine's capacity health: {error}");
            }
            Err(_) => {}
        }
    }

    /// A generation launched as `applied` records, with `measured`, the
    /// full-offload ceiling of its receipt. Its cap starts empty, and a
    /// receipt other than the record's starts the record again.
    pub fn launched(&self, applied: &AppliedCapacity, measured: Option<u64>) {
        self.begin(
            &applied.backend,
            &applied.model,
            applied.receipt_digest.as_deref(),
            applied.context_tokens,
            applied.gpus.len() > 1,
            measured,
        );
    }

    /// One other served model has its own receipt, ceiling and recent
    /// failures. A launch without an applied profile can enforce an
    /// in-memory cap but must leave saved measurements alone.
    pub(crate) fn for_other(
        primary: Option<&Self>,
        launch: Option<&AppliedCapacity>,
        model: &str,
        capacity: &super::ContextCapacity,
    ) -> Self {
        let monitor = Self::pending_other(primary, launch, model);
        monitor.launched_other(launch, model, capacity);
        monitor
    }

    /// Share the daemon's error accounting without opening or writing a
    /// health record until the new router has actually started.
    pub(crate) fn pending_other(
        primary: Option<&Self>,
        launch: Option<&AppliedCapacity>,
        model: &str,
    ) -> Self {
        let Some(parent) = primary else {
            return Self::in_memory();
        };
        let applied = launch.and_then(|record| record.models.iter().find(|m| m.model == model));
        Self {
            state_dir: applied.and(parent.state_dir.clone()),
            clock: parent.clock.clone(),
            runs: parent.runs.clone(),
            state: Mutex::default(),
            #[cfg(test)]
            ceiling_changed: tokio::sync::Notify::new(),
        }
    }

    pub(crate) fn launched_other(
        &self,
        launch: Option<&AppliedCapacity>,
        model: &str,
        capacity: &super::ContextCapacity,
    ) {
        let applied = launch.and_then(|record| record.models.iter().find(|m| m.model == model));
        self.begin(
            launch.map_or("managed", |record| record.backend.as_str()),
            model,
            applied.and_then(|m| m.receipt_digest.as_deref()),
            capacity.limit,
            capacity.gpus > 1,
            capacity.measured.map(|m| m.tokens),
        );
    }

    fn begin(
        &self,
        backend: &str,
        model: &str,
        digest: Option<&str>,
        ceiling: u64,
        split: bool,
        measured: Option<u64>,
    ) {
        let mut state = self.lock();
        state.cap = None;
        state.backend_limit = None;
        state.degraded = None;
        state.pipeline_off = None;
        state.ceiling = ceiling;
        state.split = split;
        state.measured = measured;
        let kept = state
            .record
            .take()
            .filter(|record| record.backend == backend && record.model == model)
            .or_else(|| {
                let state_dir = self.state_dir.as_deref()?;
                read_health(state_dir, backend, model).ok().flatten()
            })
            .filter(|record| record.receipt_digest.as_deref() == digest);
        match kept {
            Some(record) => state.record = Some(record),
            None => {
                state.record = Some(HealthRecord::new(backend, model, digest.map(str::to_owned)));
                self.write(&mut state);
            }
        }
    }

    /// A request of `prompt_tokens` for `run` met a capacity error. A run
    /// that already reported one in this daemon is not recorded again.
    pub fn capacity_error(&self, prompt_tokens: u64, kind: CapacityErrorKind, run: Option<RunId>) {
        self.capacity_error_at(prompt_tokens, kind, run, 0);
    }

    /// A unified worker can serve an explicit request above its launch
    /// default. Judge such a failure against the window actually granted.
    pub(crate) fn capacity_error_at(
        &self,
        prompt_tokens: u64,
        kind: CapacityErrorKind,
        run: Option<RunId>,
        window: u64,
    ) {
        let now = (self.clock)();
        let mut state = self.lock();
        let ceiling_tokens = state.ceiling.max(window);
        let Some(record) = &mut state.record else {
            return;
        };
        if let Some(run) = run
            && !self
                .runs
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .first_error(record, run)
        {
            return;
        }
        record.push_error(CapacityError {
            at_ms: now,
            kind,
            prompt_tokens,
            ceiling_tokens,
        });
        let cap = record.cap(now);
        self.write(&mut state);
        if let Some(cap) = cap {
            // The cap only ever lowers the ceiling.
            match &mut state.cap {
                Some(current) if current.tokens <= cap.tokens => current.errors = cap.errors,
                current => {
                    *current = Some(cap);
                    #[cfg(test)]
                    self.ceiling_changed.notify_waiters();
                }
            }
        }
    }

    /// A llama.cpp load at `context_tokens` did not land entirely on the
    /// GPU. `kept` is the notice when `allow_partial_offload` kept it. A
    /// kept load above the receipt's full-offload measurement, or without
    /// one, was expected to spill and never marks the receipt suspect.
    pub fn degraded_load(
        &self,
        verdict: PlacementVerdict,
        context_tokens: u64,
        foreign_compute: bool,
        kept: Option<String>,
    ) {
        let now = (self.clock)();
        let mut state = self.lock();
        let expected = kept.is_some()
            && state
                .measured
                .is_none_or(|measured| context_tokens > measured);
        if let Some(record) = &mut state.record {
            record.push_load(DegradedLoad {
                at_ms: now,
                verdict,
                context_tokens,
                foreign_compute,
                kept: kept.is_some(),
                expected,
            });
            self.write(&mut state);
        }
        state.degraded = kept;
        state.pipeline_off = None;
    }

    /// A load landed entirely on the GPU, ending a kept degraded load. With
    /// `pipeline_off`, llama.cpp turned pipeline parallelism off for this
    /// split load, which the notice says until a later load keeps it.
    pub fn full_load(&self, pipeline_off: Option<String>) {
        let mut state = self.lock();
        state.degraded = None;
        state.pipeline_off = pipeline_off;
    }

    /// The record of the launched generation, as it would be written.
    #[cfg(test)]
    pub(crate) fn record(&self) -> Option<HealthRecord> {
        self.lock().record.clone()
    }

    /// A stopped engine may preview a different model before its next
    /// launch. Never lend the last launch's health to its replacement.
    pub(crate) fn tracks(&self, model: &str) -> bool {
        self.lock()
            .record
            .as_ref()
            .is_some_and(|record| record.model == model)
    }

    /// Record one overlap or drain failure. Unlike a request error, it
    /// changes neither the single-chat limit nor the per-run error budget.
    pub(crate) fn pool_event(&self, kind: PoolEventKind) {
        let at_ms = (self.clock)();
        let mut state = self.lock();
        if let Some(record) = &mut state.record {
            let events = &mut record.pool_events;
            events.push(PoolEvent { at_ms, kind });
            events.drain(..events.len().saturating_sub(MAX_HEALTH_ENTRIES));
            self.write(&mut state);
        }
    }

    /// Do not strand a queued request when a reduction makes it
    /// ineligible. Register before inspecting the cap so a concurrent
    /// change cannot be missed. A different model has its own ceiling.
    #[cfg(test)]
    pub(crate) async fn wait_until_too_large(&self, model: &str, window: u64) {
        loop {
            let changed = self.ceiling_changed.notified();
            {
                let state = self.lock();
                if state.record.as_ref().is_some_and(|r| r.model == model)
                    && state.cap.is_some_and(|cap| window > cap.tokens)
                {
                    return;
                }
            }
            changed.await;
        }
    }

    /// A tokenizer can reveal a smaller model window after assignment.
    /// Keep this bound for this model and generation only. This is not
    /// a failed prompt and should never make a receipt look unreliable.
    pub(crate) fn limit_backend(&self, tokens: u64) -> bool {
        if tokens < MINIMUM_CONTEXT {
            return false;
        }
        let mut state = self.lock();
        state.backend_limit = Some(
            state
                .backend_limit
                .map_or(tokens, |limit| limit.min(tokens)),
        );
        true
    }

    pub(crate) fn backend_limit(&self) -> Option<u64> {
        self.lock().backend_limit
    }

    /// The ceiling requests are held to below the generation's, if any.
    pub fn cap(&self) -> Option<u64> {
        let state = self.lock();
        state
            .cap
            .map(|cap| cap.tokens)
            .into_iter()
            .chain(state.backend_limit)
            .min()
    }

    /// What clients show, or `None` when everything is healthy.
    pub fn status(&self) -> Option<quip_types::CapacityHealth> {
        let state = self.lock();
        let mut health = quip_types::CapacityHealth {
            pool_notice: None,
            cap_tokens: state.cap.map(|cap| cap.tokens),
            cap_notice: state.cap.map(|cap| cap.notice()),
            suspect: state
                .record
                .as_ref()
                .and_then(|record| record.suspect_notice(state.split)),
            degraded: state.degraded.clone(),
            pipeline_off: state.pipeline_off.clone(),
        };
        if let Some(limit) = state.backend_limit
            && health.cap_tokens.is_none_or(|cap| limit < cap)
        {
            health.cap_tokens = Some(limit);
            health.cap_notice = Some(format!(
                "The model reports a maximum context of {} tokens.",
                grouped(limit)
            ));
        }
        (health != quip_types::CapacityHealth::default()).then_some(health)
    }
}

#[cfg(test)]
mod tests;
