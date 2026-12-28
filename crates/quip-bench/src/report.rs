//! Performance reports: schema `quip-perf-report/1` (performance design
//! 4.12), its Markdown rendering, redaction and publication.
//!
//! A run writes `report.json` and `report.md` into its raw run directory
//! under ignored `.local/perf/`. Publishing writes a redacted copy as
//! `<YYYY-MM-DD>-<profile-id>-<git short>.md` with a `.json` sidecar of
//! summary statistics. Live reports add `-live` before both extensions.
//! Publishing refreshes the report index in the README beside the reports
//! directory.

pub mod baseline;
pub mod build_info;
pub mod criterion;
mod markdown;
pub mod redact;

pub use markdown::{MARKDOWN_VERSION, render as render_markdown, version as markdown_version};

use crate::{
    Error,
    stats::{self, MetricClass, RegressionStatus, Statistic},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub const SCHEMA: &str = "quip-perf-report/1";
/// Where a checkout keeps accepted baselines and published reports.
pub const BASELINE_DIRECTORY: &str = "docs/performance/baselines";
pub const REPORT_DIRECTORY: &str = "docs/performance/reports";
/// The largest sidecar `publish` writes and `--check` accepts. A sidecar
/// holds summary statistics only, about 0.5 KB per result and 0.15 KB per
/// regression: the full catalog of about 120 results, every one compared
/// with a baseline, is about 80 KB.
pub const MAX_SIDECAR_BYTES: u64 = 256 * 1024;
/// The README markers between which the report index is generated.
pub const INDEX_START: &str = "<!-- quip-perf:reports -->";
pub const INDEX_END: &str = "<!-- /quip-perf:reports -->";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Release builds on a qualified host; budgets and baselines gate.
    Full,
    /// CI: debug builds, deterministic gates only.
    Smoke,
    /// A real engine behind the recording proxy; reported only, never
    /// gated.
    Live,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Full => "full",
            Mode::Smoke => "smoke",
            Mode::Live => "live",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub schema: String,
    /// `<UTC timestamp>-<profile-id>-<git short>`, see [`report_id`].
    pub id: String,
    pub mode: Mode,
    pub qualified: bool,
    #[serde(default)]
    pub unqualified_reasons: Vec<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub build: Build,
    #[serde(default)]
    pub hardware: Hardware,
    #[serde(default)]
    pub environment: Environment,
    #[serde(default)]
    pub budgets: Budgets,
    #[serde(default)]
    pub results: Vec<Measurement>,
    /// IPC counts per window (`attach`), from the traced pass.
    #[serde(default)]
    pub ipc: BTreeMap<String, IpcWindow>,
    #[serde(default)]
    pub resources: Resources,
    #[serde(default)]
    pub timings: Vec<Timing>,
    #[serde(default)]
    pub live: Option<Live>,
    #[serde(default)]
    pub regressions: Vec<Regression>,
    #[serde(default)]
    pub notes: String,
}

/// How the measured binary and the harness were built.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Build {
    pub git_commit: Option<String>,
    pub git_dirty: Option<bool>,
    pub cargo_lock_sha256: Option<String>,
    /// `rustc --version` of the checkout's toolchain.
    pub rustc: Option<String>,
    pub target: Option<String>,
    pub cargo_profile: Option<String>,
    pub profile_settings: Option<ProfileSettings>,
    pub rustflags: String,
    /// `sha256:` over the profile settings, flags, target and compiler.
    pub profile_hash: Option<String>,
    pub quip_binary_sha256: Option<String>,
    /// `sha256:` over `cargo tree -p quip-cli -e features --locked`.
    pub quip_features_digest: Option<String>,
    /// The measured binary's own build identity, once Quip reports one.
    pub quip_build_identity: Option<String>,
    pub harness_binary_sha256: Option<String>,
}

/// A Cargo profile's code-generation settings, spelled as Cargo accepts them
/// (`lto` may be `"thin"` or a boolean, `opt-level` a number or `"s"`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileSettings {
    pub lto: serde_json::Value,
    #[serde(rename = "codegen-units")]
    pub codegen_units: serde_json::Value,
    pub strip: serde_json::Value,
    #[serde(rename = "opt-level")]
    pub opt_level: serde_json::Value,
    pub debug: serde_json::Value,
}

/// The host a report was measured on. Never a host name: hardware profiles
/// are matched by [`host_fingerprint`](Self::host_fingerprint).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hardware {
    /// `mac-m5max-128g`, `linux-x86_64-<cpu-class>-<ram>`.
    pub profile_id: String,
    /// [`hardware_fingerprint`](crate::hostinfo::hardware_fingerprint): the
    /// capacity code's host fingerprint without GPU UUIDs, so it names the
    /// hardware rather than one machine.
    pub host_fingerprint: String,
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub cpu: Option<String>,
    pub cores_physical: Option<u32>,
    pub cores_performance: Option<u32>,
    pub memory_bytes: Option<u64>,
    pub storage: Option<String>,
    /// `ac`, `battery` or `ups`.
    pub power: Option<String>,
    /// macOS: `nominal`, `warning` or `throttled`.
    pub thermal: Option<String>,
    pub low_power_mode: Option<bool>,
    pub virtualized: Option<bool>,
    pub gpu: Option<String>,
    pub gpu_driver: Option<String>,
    pub cpu_governor: Option<String>,
    /// The CPUs this process may run on (Linux `Cpus_allowed_list`).
    pub cpuset: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Environment {
    pub pty: Option<Pty>,
    /// `fullscreen` or `regular`.
    pub tui_mode: Option<String>,
    /// How the daemon ran, e.g. `foreground-isolated`.
    pub daemon: Option<String>,
    pub backend: Option<Backend>,
    pub fixtures: Vec<FixtureRef>,
    pub neighbors: Neighbors,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pty {
    pub cols: u16,
    pub rows: u16,
    pub term: String,
    /// `dark`, `light` or `none`.
    pub terminal_replies: String,
    /// The encoding each special key was sent with.
    pub keys: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Backend {
    /// `fake-sse` or `proxy`.
    pub kind: String,
    /// Scripted token rate; `None` streams as fast as possible.
    pub rate_tok_s: Option<u32>,
    pub ttft_ms: Option<u32>,
    pub context_tokens: Option<u64>,
}

/// A fixture a report measured, as its manifest names it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FixtureRef {
    pub profile: String,
    pub seed: u64,
    pub synth_version: u32,
    pub digest: String,
    pub nominal_tokens: u64,
    pub nodes: u64,
}

impl From<&crate::fixtures::Manifest> for FixtureRef {
    fn from(manifest: &crate::fixtures::Manifest) -> Self {
        Self {
            profile: manifest.profile.clone(),
            seed: manifest.seed,
            synth_version: manifest.synth_version,
            digest: manifest.digest.clone(),
            nominal_tokens: manifest.target.nominal_tokens,
            nodes: manifest.stats.nodes as u64,
        }
    }
}

/// Other load on the host while the report ran. Engines are recorded and
/// never stopped.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Neighbors {
    pub engines: Vec<ProcessFootprint>,
    /// Average cores used outside the measured process tree.
    pub other_cpu_cores: Option<f64>,
    /// `normal`, `warn`, `critical` or `elevated`.
    pub memory_pressure: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProcessFootprint {
    /// The command name, never its arguments.
    pub command: String,
    /// Bytes: macOS physical footprint, Linux PSS.
    pub footprint: u64,
}

/// The plan's budgets (implementation plan L252).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Budgets {
    pub attach_warm_p95_ms: u32,
    pub keystroke_p95_ms: u32,
    pub frame_p95_ms: u32,
    pub idle_footprint_mib: u32,
}

impl Default for Budgets {
    fn default() -> Self {
        Self {
            attach_warm_p95_ms: 500,
            keystroke_p95_ms: 50,
            frame_p95_ms: 50,
            idle_footprint_mib: 150,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Fail,
    /// Reported, not gated: no budget, an informational metric, or a timing
    /// in a smoke run.
    Info,
    /// A timing or resource result of a run that missed a qualification
    /// precondition.
    Unqualified,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Fail => "fail",
            Status::Info => "info",
            Status::Unqualified => "unqualified",
        }
    }
}

/// One metric's result. Statistics that are not finite (timeouts) or were
/// not measured are `null`, here and in every other optional number of a
/// report: JSON has no infinity, and a plain number written as `null` would
/// not read back.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Measurement {
    pub id: String,
    pub unit: String,
    pub n: u64,
    #[serde(default)]
    pub timeouts: u64,
    #[serde(default)]
    pub p50: Option<f64>,
    #[serde(default)]
    pub p95: Option<f64>,
    #[serde(default)]
    pub p99: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub mean: Option<f64>,
    #[serde(default)]
    pub stddev: Option<f64>,
    #[serde(default)]
    pub ci95: Option<[f64; 2]>,
    /// The unscaled MAD, which the baseline comparison of budget and idle
    /// CPU metrics uses.
    #[serde(default)]
    pub mad: Option<f64>,
    #[serde(default)]
    pub budget: Option<f64>,
    pub status: Status,
    /// Further values, such as `first_frame_ms` and `settled_ms`; `null`
    /// when not finite (a settle timeout).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub breakdown: BTreeMap<String, Option<f64>>,
    /// Work per iteration of a microbenchmark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub throughput: Option<Throughput>,
}

/// Criterion's throughput: how much one iteration processes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Throughput {
    /// `bytes`, `elements` or `bits`.
    pub unit: String,
    pub per_iteration: u64,
}

/// `value` at report precision, if finite.
fn finite(value: f64) -> Option<f64> {
    value.is_finite().then(|| tidy(value))
}

/// Rounds a reported number to six decimal places, or to a whole number from
/// 10^9 up. Such a number reads back from JSON as exactly the same `f64`, so
/// a report written, read and written again is byte for byte the same.
pub fn tidy(value: f64) -> f64 {
    if !value.is_finite() || value.abs() >= 9e15 {
        value
    } else if value.abs() >= 1e9 {
        value.round()
    } else {
        (value * 1e6).round() / 1e6
    }
}

fn tidy_numbers(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Number(number) if number.is_f64() => {
            if let Some(tidied) = number
                .as_f64()
                .and_then(|float| serde_json::Number::from_f64(tidy(float)))
            {
                *number = tidied;
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(tidy_numbers),
        serde_json::Value::Object(map) => map.values_mut().for_each(tidy_numbers),
        _ => {}
    }
}

impl Measurement {
    /// Summarizes `samples` (timeouts as `f64::INFINITY`). The status is
    /// `info` until [`Report::settle`] judges it.
    pub fn from_samples(
        id: impl Into<String>,
        unit: impl Into<String>,
        samples: &[f64],
        budget: Option<f64>,
    ) -> Self {
        let summary = stats::summarize(samples);
        let summary = summary.as_ref();
        Self {
            id: id.into(),
            unit: unit.into(),
            n: samples.len() as u64,
            timeouts: summary.map_or(0, |summary| summary.timeouts as u64),
            p50: summary.and_then(|summary| finite(summary.p50)),
            p95: summary.and_then(|summary| finite(summary.p95)),
            p99: summary.and_then(|summary| finite(summary.p99)),
            max: summary.and_then(|summary| finite(summary.max)),
            mean: summary.and_then(|summary| finite(summary.mean)),
            stddev: summary.and_then(|summary| summary.stddev).and_then(finite),
            ci95: summary
                .and_then(|summary| summary.ci95)
                .filter(|bounds| bounds.iter().all(|bound| bound.is_finite()))
                .map(|bounds| bounds.map(tidy)),
            mad: summary.and_then(|summary| finite(summary.mad)),
            budget,
            status: Status::Info,
            breakdown: BTreeMap::new(),
            throughput: None,
        }
    }

    pub fn class(&self) -> MetricClass {
        MetricClass::of(&self.id)
    }

    pub fn statistic(&self) -> Statistic {
        Statistic::of(&self.id)
    }

    /// The statistic the budget and the baseline judge; `None` when it is
    /// not finite or was not measured.
    pub fn value(&self) -> Option<f64> {
        match self.statistic() {
            Statistic::P95 => self.p95,
            Statistic::Median => self.p50,
            Statistic::Max => self.max,
        }
    }

    /// The status this result has in a run of `mode`.
    pub fn judge(&self, mode: Mode, qualified: bool) -> Status {
        let class = self.class();
        if class == MetricClass::Informational || mode == Mode::Live {
            return Status::Info;
        }
        if class.needs_qualification() {
            if mode == Mode::Smoke {
                return Status::Info;
            }
            if !qualified {
                return Status::Unqualified;
            }
        }
        match (self.budget, self.value()) {
            (None, _) => Status::Info,
            (Some(budget), Some(value)) if class.within_budget(value, budget) => Status::Pass,
            (Some(_), _) => Status::Fail,
        }
    }
}

/// IPC during one window of the traced pass.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IpcWindow {
    pub requests_before_attach_done: u64,
    /// Response bytes in the window.
    pub bytes: u64,
    pub actions: BTreeMap<String, IpcAction>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IpcAction {
    pub requests: u64,
    pub max_response_bytes: u64,
    /// Journal record bytes the daemon read for this action.
    pub record_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Resources {
    pub idle_fresh: Option<IdleFootprint>,
    pub idle_after_activity: Option<IdleFootprint>,
    /// The terminal's peak footprint during attach (macOS lifetime maximum,
    /// Linux `VmHWM`), in bytes.
    pub attach_peak: Option<u64>,
    pub idle_cpu_pct: Option<CpuShare>,
}

/// The gated footprint of the daemon and terminal, and what was excluded.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdleFootprint {
    pub daemon: ProcessMemory,
    pub tui: ProcessMemory,
    pub gated_total_mib: Option<f64>,
    /// Engines, Lightpanda, MCP servers and extensions.
    pub excluded: Vec<ProcessFootprint>,
}

/// Bytes, as the platform reports them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProcessMemory {
    /// macOS `ri_phys_footprint`.
    pub footprint: Option<u64>,
    pub rss: Option<u64>,
    /// Linux `Pss`.
    pub pss: Option<u64>,
    pub anon: Option<u64>,
    pub file: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CpuShare {
    pub daemon: Option<f64>,
    pub tui: Option<f64>,
}

/// Where a turn's time went (design 4.10), in milliseconds per category and
/// span; `null` for a value that is not finite.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Timing {
    pub scenario: String,
    /// The turn's runs, from their start to their outcome in the daemon.
    pub wall_ms: Option<f64>,
    pub harness_ms: BTreeMap<String, Option<f64>>,
    pub backend_ms: BTreeMap<String, Option<f64>>,
    /// The executor's own time reading, decoding and assembling its open
    /// model streams. It lies within the backend's `generate` time and is
    /// not added to the categories.
    pub stream_cpu_ms: Option<f64>,
    pub queue_ms: BTreeMap<String, Option<f64>>,
    pub retry_ms: BTreeMap<String, Option<f64>>,
    pub tool_ms: BTreeMap<String, Option<f64>>,
    /// Turn wall time not covered by a category.
    pub residual_pct: Option<f64>,
}

/// What a live run measured against.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Live {
    pub engines: Vec<EngineVersion>,
    /// The attached chat's effective context ceiling.
    pub context_limit: Option<u64>,
    pub context_reason: Option<String>,
    pub receipt: Option<String>,
    pub capacity_plan: Option<serde_json::Value>,
    /// Samples excluded as cold model loads.
    pub cold_samples: u64,
    /// What the daemon counted the measured chat's context with before the
    /// warm-up: `tokenizer`, the engine's own count, or `estimate`, the
    /// daemon's byte estimate when it has no tokenizer. Absent when the
    /// turns ran in a new chat.
    pub count_source: Option<String>,
    /// The nominal tokens of that context: the fixture's chat, its fixed
    /// costs as the admission check estimates them, and the turn's prompt.
    pub nominal_tokens: Option<u64>,
    /// The daemon's count of that context.
    pub counted_tokens: Option<u64>,
    /// `counted_tokens / nominal_tokens`.
    pub count_ratio: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineVersion {
    pub name: String,
    pub version: String,
}

/// A result compared with its hardware profile's baseline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Regression {
    pub id: String,
    pub baseline: f64,
    /// `null` when the value is not finite (timeouts).
    pub value: Option<f64>,
    pub tolerance_pct: Option<f64>,
    pub status: RegressionStatus,
}

/// `<YYYY-MM-DDTHH-MM-SSZ>-<profile-id>-<git short>` for a report started at
/// `at`. A commit shorter than seven characters or none gives `nogit`.
pub fn report_id(at: time::OffsetDateTime, profile_id: &str, git_commit: Option<&str>) -> String {
    let at = at.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}-{:02}-{:02}Z-{profile_id}-{}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        git_short(git_commit)
    )
}

fn git_short(commit: Option<&str>) -> &str {
    commit
        .and_then(|commit| commit.get(..7))
        .filter(|short| short.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .unwrap_or("nogit")
}

/// Whether `id` can name a hardware profile and a baseline file: 1-64
/// characters of lower-case ASCII letters, digits, `-` and `_`, starting
/// with a letter or digit.
pub fn valid_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
        && id.as_bytes()[0].is_ascii_alphanumeric()
}

impl Report {
    /// An empty report of `mode`, measured on `hardware` and built as
    /// `build`, started at `at`.
    pub fn new(
        mode: Mode,
        at: time::OffsetDateTime,
        command: Vec<String>,
        build: Build,
        hardware: Hardware,
    ) -> Self {
        Self {
            schema: SCHEMA.into(),
            id: report_id(at, &hardware.profile_id, build.git_commit.as_deref()),
            mode,
            qualified: true,
            unqualified_reasons: Vec::new(),
            command,
            build,
            hardware,
            environment: Environment::default(),
            budgets: Budgets::default(),
            results: Vec::new(),
            ipc: BTreeMap::new(),
            resources: Resources::default(),
            timings: Vec::new(),
            live: None,
            regressions: Vec::new(),
            notes: String::new(),
        }
    }

    /// Records a missed qualification precondition.
    pub fn disqualify(&mut self, reason: impl Into<String>) {
        self.qualified = false;
        self.unqualified_reasons.push(reason.into());
    }

    /// Sets every result's status from its class, the mode and the run's
    /// qualification.
    pub fn settle(&mut self) {
        for result in &mut self.results {
            result.status = result.judge(self.mode, self.qualified);
        }
    }

    /// Replaces the microbenchmark results (`micro.*`) with `results`.
    pub fn replace_micro(&mut self, results: Vec<Measurement>) {
        self.results
            .retain(|result| MetricClass::of(&result.id) != MetricClass::Micro);
        self.results.extend(results);
    }

    /// Failing results and regressions, as `id: reason` lines.
    pub fn failures(&self) -> Vec<String> {
        let results = self
            .results
            .iter()
            .filter(|result| result.status == Status::Fail)
            .map(|result| format!("{}: over its budget", result.id));
        let regressions = self
            .regressions
            .iter()
            .filter(|regression| regression.status == RegressionStatus::Fail)
            .map(|regression| format!("{}: regressed from its baseline", regression.id));
        results.chain(regressions).collect()
    }

    /// `<YYYY-MM-DD>-<profile-id>-<git short>`, with `-live` appended for
    /// live runs so they can accompany a full report from the same day.
    pub fn published_stem(&self) -> Result<String, Error> {
        let date = self
            .id
            .get(..10)
            .filter(|date| valid_date(date))
            .ok_or_else(|| Error::Report(format!("report ID {:?} has no date", self.id)))?;
        if !valid_profile_id(&self.hardware.profile_id) {
            return Err(Error::Report(format!(
                "invalid hardware profile ID {:?}",
                self.hardware.profile_id
            )));
        }
        let suffix = match self.mode {
            Mode::Full | Mode::Smoke => "",
            Mode::Live => "-live",
        };
        Ok(format!(
            "{date}-{}-{}{suffix}",
            self.hardware.profile_id,
            git_short(self.build.git_commit.as_deref())
        ))
    }

    /// Reads a report, refusing another schema.
    pub fn load(path: &Path) -> Result<Self, Error> {
        let bytes = fs::read(path)?;
        let report: Report = serde_json::from_slice(&bytes)
            .map_err(|error| Error::Report(format!("{}: {error}", path.display())))?;
        if report.schema != SCHEMA {
            return Err(Error::Report(format!(
                "{}: schema {:?}, expected {SCHEMA:?}",
                path.display(),
                report.schema
            )));
        }
        Ok(report)
    }

    /// Pretty JSON with a trailing newline, numbers at report precision.
    pub fn to_json(&self) -> Result<String, Error> {
        let mut value = serde_json::to_value(self)?;
        tidy_numbers(&mut value);
        Ok(serde_json::to_string_pretty(&value)? + "\n")
    }

    /// The JSON and the Markdown of the report as the JSON reads back, so
    /// the page shows a value JSON cannot hold (infinity) as `--check` will
    /// read it.
    fn to_files(&self) -> Result<(String, String), Error> {
        let json = self.to_json()?;
        let written: Report = serde_json::from_str(&json)?;
        Ok((json, render_markdown(&written)))
    }

    /// Writes the report to `json` and its Markdown beside it, with the
    /// extension `.md`.
    pub fn write_files(&self, json: &Path) -> Result<(), Error> {
        let (text, markdown) = self.to_files()?;
        write_file(json, &text)?;
        write_file(&json.with_extension("md"), &markdown)?;
        Ok(())
    }

    /// Writes `report.json` and `report.md` into a run directory.
    pub fn write_run(&self, run: &Path) -> Result<(), Error> {
        fs::create_dir_all(run)?;
        self.write_files(&run.join("report.json"))
    }
}

fn valid_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| {
            if index == 4 || index == 7 {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Hold the directory lock from the first read through the last write.
/// Replacing a file leaves the lock attached to the directory, so it also
/// covers other publishers updating the shared index.
pub fn lock_parent(path: &Path) -> Result<fs::File, Error> {
    let directory = fs::File::open(parent_directory(path))?;
    fs2::FileExt::lock_exclusive(&directory)?;
    Ok(directory)
}

/// Writes `contents` through a temporary file in the same directory, so a
/// reader never sees half a report. An existing file keeps its mode, and a
/// new one gets the mode any new file would (0666 less the umask), not the
/// temporary file's owner-only 0600.
pub fn write_file(path: &Path, contents: &str) -> Result<(), Error> {
    let directory = parent_directory(path);
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut file = builder.tempfile_in(directory)?;
    #[cfg(unix)]
    if let Ok(existing) = fs::metadata(path) {
        file.as_file().set_permissions(existing.permissions())?;
    }
    std::io::Write::write_all(&mut file, contents.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// The report file of a run: `run/report.json` for a directory, otherwise
/// `run` itself.
pub fn run_report_path(run: &Path) -> PathBuf {
    if run.is_dir() {
        run.join("report.json")
    } else {
        run.to_path_buf()
    }
}

/// The paths a publication writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Published {
    pub markdown: PathBuf,
    pub sidecar: PathBuf,
    /// The README whose index was refreshed, if it has the markers.
    pub index: Option<PathBuf>,
}

/// Publishes `report` into `destination` (`docs/performance/reports`),
/// redacted with `redactor`, and refreshes the index of the README beside
/// it. An existing different publication is replaced only with `replace`.
pub fn publish(
    report: &Report,
    redactor: &redact::Redactor,
    destination: &Path,
    replace: bool,
) -> Result<Published, Error> {
    let report = redactor.report(report);
    let stem = report.published_stem()?;
    let markdown = destination.join(format!("{stem}.md"));
    let sidecar = destination.join(format!("{stem}.json"));
    let (json, rendered) = report.to_files()?;
    if json.len() as u64 > MAX_SIDECAR_BYTES {
        return Err(Error::Report(format!(
            "the sidecar would hold {} bytes, more than {MAX_SIDECAR_BYTES}",
            json.len()
        )));
    }
    fs::create_dir_all(destination)?;
    let _lock = lock_parent(&sidecar)?;
    if !replace {
        for (path, contents) in [(&sidecar, &json), (&markdown, &rendered)] {
            if path.try_exists()? && fs::read_to_string(path)? != *contents {
                return Err(Error::Report(format!(
                    "{} already holds another report; pass --replace to overwrite it",
                    path.display()
                )));
            }
        }
    }
    write_file(&sidecar, &json)?;
    write_file(&markdown, &rendered)?;
    // Directory aliases must update the same index under the same lock.
    let reports = destination.canonicalize()?;
    let index = match reports.parent().map(|parent| parent.join("README.md")) {
        Some(readme) if has_index(&readme) => {
            write_file(&readme, &refresh_index(&readme, &reports)?)?;
            Some(readme)
        }
        _ => None,
    };
    Ok(Published {
        markdown,
        sidecar,
        index,
    })
}

fn has_index(readme: &Path) -> bool {
    fs::read_to_string(readme).is_ok_and(|text| index_bounds(&text).is_some())
}

/// Byte offsets of the text between the index markers.
fn index_bounds(text: &str) -> Option<(usize, usize)> {
    let start = text.find(INDEX_START)? + INDEX_START.len();
    let end = start + text[start..].find(INDEX_END)?;
    Some((start, end))
}

/// The README's text with its index regenerated from the sidecars in
/// `reports`, newest first.
pub fn refresh_index(readme: &Path, reports: &Path) -> Result<String, Error> {
    let text = fs::read_to_string(readme)?;
    let (start, end) = index_bounds(&text).ok_or_else(|| {
        Error::Report(format!("{} has no report index markers", readme.display()))
    })?;
    let mut entries = Vec::new();
    if reports.is_dir() {
        for entry in fs::read_dir(reports)? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                entries.push((path.clone(), Report::load(&path)?));
            }
        }
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    let directory = reports
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "reports".into());
    let mut index = String::from("\n");
    if entries.is_empty() {
        index.push_str("No reports yet.\n");
    }
    for (path, report) in &entries {
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let count = |status| {
            report
                .results
                .iter()
                .filter(|result| result.status == status)
                .count()
        };
        index.push_str(&format!(
            "- [{stem}]({directory}/{stem}.md): {}, {}, {} pass, {} fail\n",
            report.mode.as_str(),
            if report.qualified {
                "qualified"
            } else {
                "unqualified"
            },
            count(Status::Pass),
            count(Status::Fail)
        ));
    }
    Ok(format!("{}{index}{}", &text[..start], &text[end..]))
}

/// How `--check` says to rewrite a publication as this build writes it,
/// keeping its statuses and regressions.
const REWRITE: &str = "rewrite it with `quip-perf report --keep-verdicts <sidecar>`";

/// Whether `file`, a sidecar as its file holds it, says what `expected`,
/// the same report as this build writes it, does. A member the file leaves
/// out read as its default, and a member this build does not know (written
/// by a newer `quip-perf`) is ignored; numbers compare by value, not
/// spelling.
fn json_agrees(file: &serde_json::Value, expected: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (file, expected) {
        (Value::Object(file), Value::Object(expected)) => expected
            .iter()
            .all(|(key, value)| file.get(key).is_none_or(|item| json_agrees(item, value))),
        (Value::Array(file), Value::Array(expected)) => {
            file.len() == expected.len()
                && file
                    .iter()
                    .zip(expected)
                    .all(|(item, value)| json_agrees(item, value))
        }
        (Value::Number(file), Value::Number(expected)) => {
            if let (Some(file), Some(expected)) = (file.as_u64(), expected.as_u64()) {
                file == expected
            } else if let (Some(file), Some(expected)) = (file.as_i64(), expected.as_i64()) {
                file == expected
            } else {
                file.as_f64() == expected.as_f64()
            }
        }
        (file, expected) => file == expected,
    }
}

/// Checks published reports: each sidecar parses at [`SCHEMA`], its file
/// name is its stem, it is no larger than [`MAX_SIDECAR_BYTES`], its values
/// are as `quip-perf` writes them, redaction leaves it unchanged, and its
/// Markdown is its rendering. A page rendered by another version of the
/// renderer ([`MARKDOWN_VERSION`]) is not compared, and a sidecar is
/// compared by its values, so one that an older `quip-perf` wrote without a
/// later field, or a newer one wrote with a field this build does not know,
/// stays valid. Returns one line per problem.
pub fn check_published(sidecar: &Path, redactor: &redact::Redactor) -> Vec<String> {
    let name = sidecar.display();
    let report = match Report::load(sidecar) {
        Ok(report) => report,
        Err(error) => return vec![error.to_string()],
    };
    let mut problems = Vec::new();
    match report.published_stem() {
        Ok(stem) => {
            if sidecar
                .file_stem()
                .is_none_or(|actual| actual != stem.as_str())
            {
                problems.push(format!("{name}: should be named {stem}.json"));
            }
        }
        Err(error) => problems.push(format!("{name}: {error}")),
    }
    let written = match fs::read_to_string(sidecar) {
        Ok(text) => text,
        Err(error) => return vec![format!("{name}: {error}")],
    };
    if written.len() as u64 > MAX_SIDECAR_BYTES {
        problems.push(format!("{name}: larger than {MAX_SIDECAR_BYTES} bytes"));
    }
    let expected = report
        .to_json()
        .and_then(|json| Ok(serde_json::from_str::<serde_json::Value>(&json)?));
    let file = serde_json::from_str::<serde_json::Value>(&written);
    match (file, expected) {
        (Ok(file), Ok(expected)) if json_agrees(&file, &expected) => {}
        (Ok(_), Ok(_)) => problems.push(format!(
            "{name}: holds values quip-perf writes differently, such as numbers \
             past report precision; {REWRITE}"
        )),
        (Err(error), _) => problems.push(format!("{name}: {error}")),
        (_, Err(error)) => problems.push(format!("{name}: {error}")),
    }
    if redactor.report(&report) != report {
        problems.push(format!("{name}: holds unredacted host or path details"));
    }
    let markdown = sidecar.with_extension("md");
    match fs::read_to_string(&markdown) {
        Ok(text) => match markdown_version(&text) {
            Some(MARKDOWN_VERSION) if text == render_markdown(&report) => {}
            Some(MARKDOWN_VERSION) => problems.push(format!(
                "{}: does not match its sidecar's rendering; {REWRITE}",
                markdown.display()
            )),
            // Rendered by another quip-perf; this build cannot say how.
            Some(_) => {}
            None => problems.push(format!(
                "{}: is not a quip-perf rendering; {REWRITE}",
                markdown.display()
            )),
        },
        Err(error) => problems.push(format!("{}: {error}", markdown.display())),
    }
    problems
}

#[cfg(test)]
mod tests;
