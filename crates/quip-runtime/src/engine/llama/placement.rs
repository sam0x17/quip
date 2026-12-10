//! Placement verification after every model load with full GPU offload.
//!
//! The preset asks llama.cpp for every layer on the GPU with its fit logic
//! off, so a model that does not fit fails to load instead of moving tensors
//! to the CPU. Each load is still checked, from three signals that carry no
//! payload data:
//!
//! 1. The per-device memory report the worker sends the router when it is
//!    ready, forwarded in the router's `status_change` event on `/models/sse`.
//!    Full offload holds at least 99% of the weight bytes the pinned backend
//!    allocates on the GPU on `CUDA0` and at most the host-side file bytes
//!    plus 5% on `Host`. The projector is not in this report.
//! 2. The worker's file-backed RSS right after load. Full offload keeps
//!    0.2-0.8 GiB of the mmapped model file resident; a load with tensors on
//!    the CPU kept 15.7 GiB. The limit is 25% of the GPU bytes.
//! 3. The worker's VRAM, once an earlier full load of the same preset and
//!    context recorded it. A load within the larger of 0.5% and 128 MiB of
//!    that record is full; one below the band is spilled. Full loads of one
//!    preset and context measured 22,908-22,966 MiB, and a spilled load held
//!    23,090 MiB against the 23,265 MiB a full one needed, so the band sits
//!    between the two. A worker above the band holds more than any spill
//!    leaves, so the signal abstains. It also
//!    abstains when the memory report and the file-backed RSS both say full:
//!    they observe the weights directly, so a worker below the record then
//!    means the record is stale, and the full load replaces it.
//!
//! The thresholds hold only for the llama.cpp revision they were measured on,
//! `b13085` (`aa16847d7`); a test fails when the backend pin changes. The
//! capacity profile's preset digest includes the rules through
//! [`rules_identity`], so changing one makes Linux capacity receipts stale.
//!
//! A load is full when every available signal says so and at least two are
//! available, or when only the RSS signal is available and says so. Any spill
//! signal makes it spilled; everything else is unknown.

#[cfg(test)]
mod tests;

use super::{CONTROL_TIMEOUT, Router};
use crate::capacity::grouped;
use quip_models::catalog::LinuxFileBytes;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{sleep, timeout},
};

/// Wait this long after the router reports a model loaded for its memory
/// report to arrive on the event stream.
const REPORT_GRACE: Duration = Duration::from_secs(2);
const MAX_EVENT_BYTES: usize = 1024 * 1024;
const RECONNECT_MIN: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
const MIB: u64 = 1024 * 1024;
/// The version of how the verdict combines its signals. Bump it with any
/// change to [`classify`] or to the signal sources that the thresholds below
/// do not show, so receipts measured under the old rules become stale.
const RULES_VERSION: u32 = 1;
/// The router's `CUDA0` model bytes must reach this share of the GPU bytes.
const MINIMUM_GPU_PERCENT: u128 = 99;
/// The router's `Host` model bytes must stay within this share of the
/// host-side file bytes.
const MAXIMUM_HOST_PERCENT: u128 = 105;
/// The worker's file-backed RSS must stay below the GPU bytes divided by this.
const FILE_RESIDENT_DIVISOR: u64 = 4;
/// The worker VRAM band: the larger of the expected size divided by this
/// (0.5%) and the minimum below.
const VRAM_TOLERANCE_DIVISOR: u64 = 200;
const VRAM_TOLERANCE_MINIMUM_MIB: u64 = 128;

/// The llama.cpp source revision (`b13085`) these placement rules were
/// measured on. The MTP exclusion, the tolerances and the file-backed RSS
/// signal all depend on how that backend allocates and maps weights, so a new
/// backend pin must recheck them on hardware before this constant follows it.
#[cfg(test)]
const RULES_BACKEND_REVISION: &str = "aa16847d7c49c1094d076dc8e1cdd2413b485a98";

/// The rules a full-offload verdict rests on: the signals, their thresholds
/// and how they combine. The capacity profile's preset digest includes them,
/// so a receipt whose loads were judged full under other rules is stale.
pub(super) fn rules_identity() -> String {
    format!(
        "placement-rules-v{RULES_VERSION} memory_report:cuda0>={MINIMUM_GPU_PERCENT}%,\
         host<={MAXIMUM_HOST_PERCENT}% rss_file:<gpu/{FILE_RESIDENT_DIVISOR} \
         worker_vram:max(expected/{VRAM_TOLERANCE_DIVISOR},{VRAM_TOLERANCE_MINIMUM_MIB}MiB) \
         full:all-agree-and-two-or-rss-only"
    )
}

/// Where full offload puts the weights file's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WeightPlacement {
    /// Tensor bytes of the weights file that full offload allocates on the
    /// GPU.
    pub gpu_bytes: u64,
    /// File bytes that stay in host memory, an upper bound on host tensors.
    pub host_bytes: u64,
    /// Tensor bytes of the projector, which full offload also puts on the
    /// GPU. The router's memory report leaves them out.
    pub projector_bytes: u64,
}

impl WeightPlacement {
    /// Full offload of a pinned weights file by llama.cpp `b13085` with
    /// `spec-type = none`. That backend allocates no multi-token prediction
    /// tensors without speculative decoding: on the RTX 4090 it reported 17,157,376,512 `CUDA0` bytes for
    /// the Q3_K_M weights, 30,720 bytes of buffer padding above their
    /// 17,157,345,792 tensor bytes outside the MTP block.
    pub fn full_offload(bytes: LinuxFileBytes, projector: LinuxFileBytes) -> Self {
        Self {
            gpu_bytes: bytes.gpu_resident_without_mtp(),
            host_bytes: bytes.host_resident(),
            projector_bytes: projector.gpu_resident,
        }
    }

    /// The weights and projector on the GPU, in whole MiB.
    pub fn gpu_mib(self) -> u64 {
        (self.gpu_bytes + self.projector_bytes).div_ceil(MIB)
    }

    // GPU buffers only pad tensors up, and both Q3_K_M variants have the same
    // tensor table, so the measured load sits 30,720 bytes above `gpu_bytes`.
    // The 1% tolerance (163 MiB for Q3_K_M) is about half the smallest
    // layer-sized spill: the expert tensors of one layer take 330-528 MiB.
    // With fit off llama.cpp moves no tensor to the CPU at all, so this
    // signal is a backstop.
    fn minimum_gpu(self) -> u64 {
        (u128::from(self.gpu_bytes) * MINIMUM_GPU_PERCENT / 100) as u64
    }

    fn maximum_host(self) -> u64 {
        (u128::from(self.host_bytes) * MAXIMUM_HOST_PERCENT / 100) as u64
    }

    fn maximum_file_resident(self) -> u64 {
        self.gpu_bytes / FILE_RESIDENT_DIVISOR
    }
}

/// The `model` bytes of the router's memory report. Nothing else from the
/// event is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MemoryReport {
    pub gpu_model: u64,
    pub host_model: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Full,
    Spilled(Evidence),
    Unknown(Evidence),
}

/// The worker's VRAM after a load and the last full load's, in MiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkerVram {
    pub used_mib: u64,
    pub expected_mib: u64,
}

impl WorkerVram {
    /// The larger of 0.5% of the expected size and 128 MiB. On the RTX 4090
    /// at 184,320 tokens, full loads held 22,908 to 22,966 MiB, a 58 MiB
    /// spread that includes the creep after new request shapes, and the
    /// measured spill sat 175 MiB below a full load.
    fn tolerance_mib(self) -> u64 {
        (self.expected_mib / VRAM_TOLERANCE_DIVISOR).max(VRAM_TOLERANCE_MINIMUM_MIB)
    }

    fn minimum_mib(self) -> u64 {
        self.expected_mib.saturating_sub(self.tolerance_mib())
    }

    fn maximum_mib(self) -> u64 {
        self.expected_mib.saturating_add(self.tolerance_mib())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Evidence {
    GpuShort {
        reported: u64,
        minimum: u64,
    },
    HostOver {
        reported: u64,
        maximum: u64,
    },
    FileResident {
        resident: u64,
        maximum: u64,
    },
    /// In MiB, as the driver reports it.
    VramShort {
        used: u64,
        expected: u64,
        minimum: u64,
    },
    NoSignals,
    WorkerUnreadable,
}

impl fmt::Display for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mib = |bytes: u64| grouped(bytes / MIB);
        match *self {
            Self::GpuShort { reported, minimum } => write!(
                f,
                "the router reports {} MiB of weights on the GPU; full offload puts at least {} MiB there",
                mib(reported),
                mib(minimum)
            ),
            Self::HostOver { reported, maximum } => write!(
                f,
                "the router reports {} MiB of weights in host memory; full offload keeps at most {} MiB there",
                mib(reported),
                mib(maximum)
            ),
            Self::FileResident { resident, maximum } => write!(
                f,
                "the worker holds {} MiB of the model file in memory; full offload stays under {} MiB",
                mib(resident),
                mib(maximum)
            ),
            Self::VramShort {
                used,
                expected,
                minimum,
            } => write!(
                f,
                "the worker holds {} MiB of GPU memory; the last full load of this context held {} \
                 MiB, and a full load holds at least {} MiB",
                grouped(used),
                grouped(expected),
                grouped(minimum)
            ),
            Self::NoSignals => f.write_str(
                "the router sent no memory report and the worker's memory could not be read",
            ),
            Self::WorkerUnreadable => f.write_str("the worker's memory could not be read"),
        }
    }
}

/// Classify one load from the router's memory report, the worker's
/// file-backed RSS in bytes and the worker's VRAM against the last full load.
pub(super) fn classify(
    expected: WeightPlacement,
    report: Option<MemoryReport>,
    rss_file: Option<u64>,
    vram: Option<WorkerVram>,
) -> Verdict {
    let reported = report.map(|report| {
        if report.gpu_model < expected.minimum_gpu() {
            Err(Evidence::GpuShort {
                reported: report.gpu_model,
                minimum: expected.minimum_gpu(),
            })
        } else if report.host_model > expected.maximum_host() {
            Err(Evidence::HostOver {
                reported: report.host_model,
                maximum: expected.maximum_host(),
            })
        } else {
            Ok(())
        }
    });
    let resident = rss_file.map(|resident| {
        if resident < expected.maximum_file_resident() {
            Ok(())
        } else {
            Err(Evidence::FileResident {
                resident,
                maximum: expected.maximum_file_resident(),
            })
        }
    });
    // Two direct signals that agree on a full load outrank the record.
    let direct_full = matches!((reported, resident), (Some(Ok(())), Some(Ok(()))));
    let held = vram.filter(|_| !direct_full).and_then(|vram| {
        if vram.used_mib < vram.minimum_mib() {
            Some(Err(Evidence::VramShort {
                used: vram.used_mib,
                expected: vram.expected_mib,
                minimum: vram.minimum_mib(),
            }))
        } else {
            (vram.used_mib <= vram.maximum_mib()).then_some(Ok(()))
        }
    });
    let signals = [reported, resident, held];
    if let Some(evidence) = signals.iter().flatten().find_map(|signal| signal.err()) {
        return Verdict::Spilled(evidence);
    }
    match signals.iter().flatten().count() {
        2.. => Verdict::Full,
        // An older router without the memory report, and no earlier full load.
        1 if resident.is_some() => Verdict::Full,
        _ if reported.is_some() && resident.is_none() => {
            Verdict::Unknown(Evidence::WorkerUnreadable)
        }
        _ => Verdict::Unknown(Evidence::NoSignals),
    }
}

/// Whether the memory report and the file-backed RSS each say full, for the
/// signals that are available.
pub(super) fn votes(
    expected: WeightPlacement,
    report: Option<MemoryReport>,
    rss_file: Option<u64>,
) -> (Option<bool>, Option<bool>) {
    (
        report.map(|report| {
            report.gpu_model >= expected.minimum_gpu()
                && report.host_model <= expected.maximum_host()
        }),
        rss_file.map(|resident| resident < expected.maximum_file_resident()),
    )
}

/// A worker process, identified by PID and start time so that a reused PID
/// is never taken for an already verified worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Worker {
    pub pid: u32,
    start: u64,
}

/// The router's only child process, from `/proc/<pid>/stat`. The production
/// router starts no measure or download children, so any other count leaves
/// the worker unknown.
fn find_worker(proc_root: &Path, router: u32) -> Option<Worker> {
    let mut found = None;
    for entry in fs::read_dir(proc_root).ok()? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // A process can exit while the directory is read.
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((parent, start)) = parent_and_start(&stat) else {
            continue;
        };
        if parent == router && found.replace(Worker { pid, start }).is_some() {
            return None;
        }
    }
    found
}

fn parent_and_start(stat: &str) -> Option<(u32, u64)> {
    // The command name may contain spaces and parentheses; fields follow the
    // last closing parenthesis, starting with field 3 (state).
    let fields: Vec<_> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    Some((fields.get(1)?.parse().ok()?, fields.get(19)?.parse().ok()?))
}

fn rss_file_bytes(proc_root: &Path, pid: u32) -> Option<u64> {
    let status = fs::read_to_string(proc_root.join(pid.to_string()).join("status")).ok()?;
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("RssFile:"))?;
    let mut fields = value.split_whitespace();
    let kib: u64 = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB") && fields.next().is_none()).then(|| kib.saturating_mul(1024))
}

/// The memory report and worker readings for loads through one router.
pub(super) struct PlacementCheck {
    expected: WeightPlacement,
    reports: Arc<MemoryReports>,
    proc_root: PathBuf,
    grace: Duration,
}

impl PlacementCheck {
    pub fn new(expected: WeightPlacement, reports: Arc<MemoryReports>) -> Self {
        Self {
            expected,
            reports,
            proc_root: PathBuf::from("/proc"),
            grace: REPORT_GRACE,
        }
    }

    #[cfg(test)]
    pub fn with_proc_root(mut self, root: PathBuf, grace: Duration) -> Self {
        self.proc_root = root;
        self.grace = grace;
        self
    }

    pub fn expected(&self) -> WeightPlacement {
        self.expected
    }

    pub async fn worker(&self, router: u32) -> Option<Worker> {
        let root = self.proc_root.clone();
        tokio::task::spawn_blocking(move || find_worker(&root, router))
            .await
            .ok()
            .flatten()
    }

    pub async fn rss_file(&self, worker: Worker) -> Option<u64> {
        let root = self.proc_root.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = rss_file_bytes(&root, worker.pid)?;
            // The PID must still name the same process.
            (find_start(&root, worker.pid)? == worker.start).then_some(bytes)
        })
        .await
        .ok()
        .flatten()
    }

    /// Note the event stream's position before a load request.
    pub async fn mark(&self) -> Mark {
        self.reports.wait_connected(self.grace).await;
        self.reports.mark()
    }

    /// The memory report of the first load the router finished after `mark`.
    pub async fn report_after(&self, mark: Mark) -> Option<MemoryReport> {
        self.reports.report_after(mark, self.grace).await
    }

    /// The memory report of the load the router finished last, for a model
    /// that was already loading or loaded when dispatch began.
    pub async fn current_report(&self) -> Option<MemoryReport> {
        self.reports.current(self.grace).await
    }

    /// How many times the router has reported loading progress. The count
    /// changes only when a stage or its value changes.
    pub fn load_progress(&self) -> u64 {
        self.reports.advances()
    }
}

fn find_start(proc_root: &Path, pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    parent_and_start(&stat).map(|(_, start)| start)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StreamState {
    /// Incremented for each connection, so a report is never matched across
    /// a reconnect that may have missed events.
    connection: u64,
    connected: bool,
    /// `loaded` events seen for the model on this connection.
    loads: u64,
    /// Whether the model's latest `status_change` was `loaded`.
    loaded: bool,
    /// The memory report of that `loaded` event, if it carried a valid one.
    report: Option<MemoryReport>,
    /// The latest loading progress of the model. Kept across reconnects, so
    /// that a replayed event is not taken for progress.
    progress: Option<Progress>,
    /// Changes of `progress` on every connection, never reset.
    advances: u64,
}

/// One loading progress report: the stage's position in the router's stage
/// list and its completed fraction in millionths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Progress {
    stage: u32,
    value: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mark {
    connection: u64,
    loads: u64,
}

/// The latest memory report for one model, fed by [`watch_memory_reports`].
pub(super) struct MemoryReports(watch::Sender<StreamState>);

impl MemoryReports {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(watch::channel(StreamState::default()).0))
    }

    fn mark(&self) -> Mark {
        let state = *self.0.borrow();
        Mark {
            connection: state.connection,
            loads: state.loads,
        }
    }

    async fn wait_connected(&self, grace: Duration) {
        let mut state = self.0.subscribe();
        let _ = timeout(grace, state.wait_for(|state| state.connected)).await;
    }

    async fn report_after(&self, mark: Mark, grace: Duration) -> Option<MemoryReport> {
        let mut state = self.0.subscribe();
        let _ = timeout(
            grace,
            state.wait_for(|state| state.connection != mark.connection || state.loads > mark.loads),
        )
        .await;
        let state = *self.0.borrow();
        (state.connection == mark.connection && state.loads > mark.loads && state.loaded)
            .then_some(state.report)
            .flatten()
    }

    async fn current(&self, grace: Duration) -> Option<MemoryReport> {
        let mut state = self.0.subscribe();
        let _ = timeout(
            grace,
            state.wait_for(|state| state.loaded || !state.connected),
        )
        .await;
        let state = *self.0.borrow();
        state.loaded.then_some(state.report).flatten()
    }

    pub fn advances(&self) -> u64 {
        self.0.borrow().advances
    }

    fn connected(&self) {
        self.0.send_modify(|state| {
            *state = StreamState {
                connection: state.connection + 1,
                connected: true,
                progress: state.progress,
                advances: state.advances,
                ..StreamState::default()
            };
        });
    }

    fn disconnected(&self) {
        self.0.send_modify(|state| {
            *state = StreamState {
                connection: state.connection,
                progress: state.progress,
                advances: state.advances,
                ..StreamState::default()
            };
        });
    }

    fn status(&self, status: Option<Status>) {
        self.0.send_modify(|state| match status {
            Some(Status::Loaded(report)) => {
                state.loads += 1;
                state.loaded = true;
                state.report = report;
                state.progress = None;
            }
            // Loading ends the previous load's report. Only a changed stage
            // or value counts as progress.
            Some(Status::Loading(progress)) => {
                state.loaded = false;
                state.report = None;
                if progress.is_some() && progress != state.progress {
                    state.progress = progress;
                    state.advances += 1;
                }
            }
            // Unloaded, sleeping, unknown or unreadable statuses end the
            // previous load's report and progress.
            Some(Status::Other) | None => {
                state.loaded = false;
                state.report = None;
                state.progress = None;
            }
        });
    }

    #[cfg(test)]
    fn snapshot(&self) -> StreamState {
        *self.0.borrow()
    }
}

enum Status {
    Loaded(Option<MemoryReport>),
    /// A loading status, with its progress when the event carries a valid one.
    Loading(Option<Progress>),
    Other,
}

/// What one `/models/sse` event means for `model_id`: `None` for events about
/// other models or of other kinds, `Some(None)` for an unreadable status
/// change of this model.
fn status_event(payload: &[u8], model_id: &str) -> Option<Option<Status>> {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(default)]
        event: String,
        #[serde(default)]
        model: String,
    }
    #[derive(Deserialize)]
    struct StatusChange {
        data: Data,
    }
    // Other fields, such as `info`, are skipped unread.
    #[derive(Deserialize)]
    struct Data {
        status: String,
        #[serde(default)]
        memory: Option<serde_json::Value>,
        #[serde(default)]
        progress: Option<serde_json::Value>,
    }

    let envelope: Envelope = serde_json::from_slice(payload).ok()?;
    if envelope.event != "status_change" || envelope.model != model_id {
        return None;
    }
    let Ok(change) = serde_json::from_slice::<StatusChange>(payload) else {
        return Some(None);
    };
    Some(Some(match change.data.status.as_str() {
        "loaded" => Status::Loaded(change.data.memory.and_then(memory_report)),
        "loading" => Status::Loading(change.data.progress.and_then(load_progress)),
        _ => Status::Other,
    }))
}

/// The router forwards the worker's `{"stages", "current", "value"}` object,
/// sent at most every 200 ms while the text model and projector load.
fn load_progress(progress: serde_json::Value) -> Option<Progress> {
    #[derive(Deserialize)]
    struct LoadProgress {
        #[serde(default)]
        stages: Vec<String>,
        current: String,
        value: f64,
    }

    let progress: LoadProgress = serde_json::from_value(progress).ok()?;
    if !(0.0..=1.0).contains(&progress.value) {
        return None;
    }
    let stage = progress
        .stages
        .iter()
        .position(|stage| *stage == progress.current)
        .map_or(u32::MAX, |stage| u32::try_from(stage).unwrap_or(u32::MAX));
    Some(Progress {
        stage,
        value: (progress.value * 1_000_000.0) as u32,
    })
}

fn memory_report(memory: serde_json::Value) -> Option<MemoryReport> {
    #[derive(Deserialize)]
    struct Memory {
        devices: Vec<Device>,
    }
    #[derive(Deserialize)]
    struct Device {
        kind: String,
        name: String,
        model: u64,
    }

    let memory: Memory = serde_json::from_value(memory).ok()?;
    let (mut gpu, mut host) = (None, None);
    for device in memory.devices {
        let slot = match (device.kind.as_str(), device.name.as_str()) {
            ("device", "CUDA0") => &mut gpu,
            ("host", "Host") => &mut host,
            _ => continue,
        };
        if slot.replace(device.model).is_some() {
            return None;
        }
    }
    // A report without a CUDA0 row placed nothing on the GPU.
    Some(MemoryReport {
        gpu_model: gpu.unwrap_or(0),
        host_model: host.unwrap_or(0),
    })
}

/// Splits a server-sent event stream into `data` payloads, holding at most
/// [`MAX_EVENT_BYTES`] of a line and of an event.
#[derive(Default)]
struct EventParser {
    line: Vec<u8>,
    /// The current line exceeded the limit; its bytes are discarded.
    line_overflow: bool,
    data: Vec<u8>,
    /// The current event exceeded the limit and is being discarded.
    oversized: bool,
}

enum Frame {
    Data(Vec<u8>),
    /// An event too large to read; its meaning is unknown.
    Dropped,
}

impl EventParser {
    fn feed(&mut self, mut bytes: &[u8], frames: &mut Vec<Frame>) {
        while !bytes.is_empty() {
            let (chunk, rest, complete) = match bytes.iter().position(|&byte| byte == b'\n') {
                Some(end) => (&bytes[..end], &bytes[end + 1..], true),
                None => (bytes, &[][..], false),
            };
            bytes = rest;
            if !self.line_overflow {
                if self.line.len() + chunk.len() > MAX_EVENT_BYTES {
                    self.line_overflow = true;
                    self.line = Vec::new();
                } else {
                    self.line.extend_from_slice(chunk);
                }
            }
            if complete {
                self.end_line(frames);
            }
        }
    }

    fn end_line(&mut self, frames: &mut Vec<Frame>) {
        let overflow = std::mem::take(&mut self.line_overflow);
        let line = std::mem::take(&mut self.line);
        let line = line.strip_suffix(b"\r").unwrap_or(&line);
        if overflow {
            self.discard();
        } else if line.is_empty() {
            if std::mem::take(&mut self.oversized) {
                frames.push(Frame::Dropped);
            } else if !self.data.is_empty() {
                frames.push(Frame::Data(std::mem::take(&mut self.data)));
            }
        } else if self.oversized {
            // Discard the rest of the event.
        } else if let Some(value) = line.strip_prefix(b"data:") {
            let value = value.strip_prefix(b" ").unwrap_or(value);
            if self.data.len() + value.len() + 1 > MAX_EVENT_BYTES {
                self.discard();
            } else {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(value);
            }
        }
        // Comments and the `event`, `id` and `retry` fields carry nothing used.
    }

    fn discard(&mut self) {
        self.oversized = true;
        self.data = Vec::new();
    }
}

/// Reads the router's `/models/sse` stream until dropped.
pub(super) struct SseTask(JoinHandle<()>);

impl Drop for SseTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keep one authenticated `/models/sse` connection to the router and record
/// the memory report of each load of `router.model_id`. The stream is
/// reconnected whenever it ends. The key is sent only after the listener is
/// confirmed to belong to the owned router.
pub(super) fn watch_memory_reports(router: Router, reports: Arc<MemoryReports>) -> SseTask {
    SseTask(tokio::spawn(async move {
        let Ok(client) = Client::builder()
            .connect_timeout(CONTROL_TIMEOUT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            return;
        };
        let url = format!("http://{}/models/sse", router.control.address);
        let mut backoff = RECONNECT_MIN;
        loop {
            if router.verify().is_ok() {
                let read = read_stream(&client, &url, &router, &reports).await;
                reports.disconnected();
                if read.is_ok() {
                    backoff = RECONNECT_MIN;
                }
            }
            sleep(backoff).await;
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }
    }))
}

/// Returns `Ok` when a stream was opened, however it ended.
async fn read_stream(
    client: &Client,
    url: &str,
    router: &Router,
    reports: &MemoryReports,
) -> io::Result<()> {
    let mut response = client
        .get(url)
        .bearer_auth(&router.control.api_key)
        .send()
        .await
        .map_err(io::Error::other)?;
    if response.status() != StatusCode::OK {
        return Err(io::Error::other("the router refused the event stream"));
    }
    reports.connected();
    let mut parser = EventParser::default();
    let mut frames = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        parser.feed(&chunk, &mut frames);
        for frame in frames.drain(..) {
            match frame {
                Frame::Data(payload) => {
                    if let Some(status) = status_event(&payload, &router.model_id) {
                        reports.status(status);
                    }
                }
                Frame::Dropped => reports.status(None),
            }
        }
    }
    Ok(())
}
