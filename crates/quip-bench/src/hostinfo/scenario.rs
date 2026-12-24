//! What the host did during one gated scenario (performance design 4.12).
//!
//! A [`ScenarioSampler`] runs beside a scenario. Once a second it samples
//! memory and CPU pressure and the CPU time of the measured processes, the
//! harness and their descendants. When it stops it reports how many cores
//! the rest of the host kept busy. Host CPU and the measured processes' CPU
//! time are always compared over the same span:
//!
//! - On Linux, host CPU comes from `/proc/stat`, read where the window
//!   starts and ends, each time right after the measured processes are
//!   sampled. When the harness, the measured processes and their descendants
//!   may run on only some of the host's CPUs (`Cpus_allowed_list`, as under
//!   `taskset`), only those CPUs' lines count: all the measured CPU time
//!   lands there, and the other CPUs are not theirs to share.
//! - On macOS, host CPU comes from `iostat -n 0 -w 1`, the one source there
//!   that needs no privilege. Each row covers the time since the previous
//!   one, so the measured processes are sampled as each row arrives and the
//!   window is compared over whole rows. The part after the last row is left
//!   out, and a window shorter than one row is compared over the first row
//!   that ends after it. The `iostat` child is measured as part of the
//!   harness.
//!
//! A process that exits during the window loses at most one interval of CPU
//! time to "other".
//!
//! [`neighbor_processes`] records the engines and other Quip processes
//! running beside a run, by command name and footprint. They are never
//! stopped; an idle one does not disqualify a run, a busy one does through
//! the CPU rule.

use super::{MAX_CPU_SOME_AVG10, Platform, Pressure, pressure};
use crate::{metrics, report};
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The cores a qualified scenario lets the rest of the host use, on average.
pub const MAX_OTHER_CPU_CORES: f64 = 0.5;
/// How often a [`ScenarioSampler`] samples.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// Command-name prefixes of the processes reported beside a run: model
/// engines, the browser, and Quip itself.
pub const NEIGHBOR_COMMANDS: &[&str] = &[
    "omlx",
    "llama",
    "mlx",
    "vllm",
    "ollama",
    "lightpanda",
    "quip",
];
/// The most CPUs a CPU list may name; a longer one is not believed.
const MAX_CPUS: usize = 1 << 16;

/// The CPUs a window's host CPU covers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CpuScope {
    /// Every CPU of the host.
    #[default]
    Host,
    /// Only these CPUs, sorted: the harness, the measured processes and
    /// their descendants were allowed no others (Linux).
    Cpus(Vec<u32>),
}

impl fmt::Display for CpuScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CpuScope::Host => formatter.write_str("the host"),
            CpuScope::Cpus(cpus) => write!(formatter, "CPUs {}", format_cpu_list(cpus)),
        }
    }
}

/// Host and measured CPU over the same span of time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuSpan {
    pub scope: CpuScope,
    pub span: Duration,
    /// Core-seconds the scope's CPUs were busy.
    pub host: f64,
    /// CPU time the measured processes, the harness and their descendants
    /// used.
    pub measured: Duration,
}

/// What one scenario's window saw.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScenarioConditions {
    pub wall: Duration,
    /// The CPUs host CPU covers.
    pub cpu_scope: CpuScope,
    /// The span host and measured CPU were compared over: about the window
    /// on Linux, whole `iostat` rows on macOS (shorter than the window by
    /// the part after the last row, or longer when the window is shorter
    /// than one row). Zero when host CPU is unknown.
    pub cpu_span: Duration,
    /// Average cores busy in the scope over `cpu_span`.
    pub host_cpu_cores: Option<f64>,
    /// Average cores the measured processes, the harness and their
    /// descendants used over `cpu_span`, or over the whole window when host
    /// CPU is unknown.
    pub measured_cpu_cores: f64,
    /// The rest: host minus measured, at least 0.
    pub other_cpu_cores: Option<f64>,
    /// The worst memory pressure sampled.
    pub memory_pressure: Option<String>,
    /// The highest Linux PSI `some avg10` values sampled.
    pub memory_some_avg10: Option<f64>,
    pub cpu_some_avg10: Option<f64>,
    /// Pressure samples taken.
    pub samples: usize,
}

impl ScenarioConditions {
    /// Summarizes a window: its length, host and measured CPU over one span
    /// (`None` when host CPU is unknown), the CPU time the measured
    /// processes used in the whole window, and the pressure samples.
    pub fn from_samples(
        wall: Duration,
        cpu: Option<CpuSpan>,
        measured_in_window: Duration,
        pressures: &[Pressure],
    ) -> Self {
        let cores = |time: f64, span: Duration| {
            if span.is_zero() {
                0.0
            } else {
                time / span.as_secs_f64()
            }
        };
        let cpu = cpu.filter(|cpu| !cpu.span.is_zero());
        let host_cpu_cores = cpu.as_ref().map(|cpu| cores(cpu.host, cpu.span));
        let measured_cpu_cores = match &cpu {
            Some(cpu) => cores(cpu.measured.as_secs_f64(), cpu.span),
            None => cores(measured_in_window.as_secs_f64(), wall),
        };
        let (cpu_scope, cpu_span) = cpu.map_or((CpuScope::Host, Duration::ZERO), |cpu| {
            (cpu.scope, cpu.span)
        });
        Self {
            wall,
            cpu_scope,
            cpu_span,
            host_cpu_cores,
            measured_cpu_cores,
            other_cpu_cores: host_cpu_cores.map(|host| (host - measured_cpu_cores).max(0.0)),
            memory_pressure: worst_pressure(
                pressures
                    .iter()
                    .filter_map(|pressure| pressure.memory.as_deref()),
            ),
            memory_some_avg10: highest(pressures.iter().filter_map(|p| p.memory_some_avg10)),
            cpu_some_avg10: highest(pressures.iter().filter_map(|p| p.cpu_some_avg10)),
            samples: pressures.len(),
        }
    }

    /// The why of each rule the window broke; empty when it qualifies. The
    /// caller names the scenario.
    pub fn unqualified_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        let scope = match &self.cpu_scope {
            CpuScope::Host => String::new(),
            scope => format!(" on {scope}"),
        };
        match self.other_cpu_cores {
            Some(cores) if cores <= MAX_OTHER_CPU_CORES => {}
            Some(cores) => reasons.push(format!(
                "CPU outside the measured processes{scope}: {cores:.2} cores, limit {MAX_OTHER_CPU_CORES}"
            )),
            None => reasons.push("CPU outside the measured processes unknown".into()),
        }
        match self.memory_pressure.as_deref() {
            Some("normal") => {}
            Some(level) => reasons.push(format!("memory pressure: {level}")),
            None => reasons.push("memory pressure unknown".into()),
        }
        if let Some(avg10) = self.cpu_some_avg10
            && avg10 >= MAX_CPU_SOME_AVG10
        {
            reasons.push(format!(
                "CPU pressure: some avg10 {avg10:.2}, limit {MAX_CPU_SOME_AVG10}"
            ));
        }
        reasons
    }
}

fn highest(values: impl Iterator<Item = f64>) -> Option<f64> {
    values.fold(None, |high, value| {
        Some(high.map_or(value, |high: f64| high.max(value)))
    })
}

fn pressure_rank(level: &str) -> u8 {
    match level {
        "normal" => 0,
        "critical" => 2,
        _ => 1,
    }
}

/// The worst of some memory pressure levels: `critical` over `warn` or
/// `elevated` over `normal`.
pub fn worst_pressure<'a>(levels: impl Iterator<Item = &'a str>) -> Option<String> {
    levels
        .fold(None, |worst: Option<&str>, level| match worst {
            Some(worst) if pressure_rank(worst) >= pressure_rank(level) => Some(worst),
            _ => Some(level),
        })
        .map(str::to_owned)
}

/// The report's `environment.neighbors`: the processes found beside the run
/// and its worst window.
pub fn neighbors(
    engines: Vec<report::ProcessFootprint>,
    windows: &[ScenarioConditions],
) -> report::Neighbors {
    report::Neighbors {
        engines,
        other_cpu_cores: highest(windows.iter().filter_map(|window| window.other_cpu_cores))
            .map(report::tidy),
        memory_pressure: worst_pressure(
            windows
                .iter()
                .filter_map(|window| window.memory_pressure.as_deref()),
        ),
    }
}

/// Whether a command name is an engine, the browser or Quip.
pub fn is_neighbor(command: &str) -> bool {
    let command = command.to_ascii_lowercase();
    NEIGHBOR_COMMANDS
        .iter()
        .any(|prefix| command.starts_with(prefix))
}

/// The engines and other Quip processes running now, outside the measured
/// processes, the harness and their descendants: command name and
/// footprint, by name. Another user's process reads as 0 bytes.
pub fn neighbor_processes(measured: &[u32]) -> Vec<report::ProcessFootprint> {
    let mut found: Vec<report::ProcessFootprint> = neighbor_pids(measured)
        .into_iter()
        .map(metrics::footprint)
        .collect();
    found.sort_by(|a, b| {
        a.command
            .cmp(&b.command)
            .then(b.footprint.cmp(&a.footprint))
    });
    found
}

/// The processes [`neighbor_processes`] describes.
fn neighbor_pids(measured: &[u32]) -> Vec<u32> {
    let own = tree(measured);
    metrics::processes()
        .into_iter()
        .filter(|pid| own.binary_search(pid).is_err())
        .filter(|pid| metrics::command_name(*pid).is_some_and(|command| is_neighbor(&command)))
        .collect()
}

/// The measured processes and this process.
fn roots(measured: &[u32]) -> Vec<u32> {
    let mut roots = measured.to_vec();
    roots.push(std::process::id());
    roots
}

/// The measured processes, this process and their descendants, sorted.
fn tree(measured: &[u32]) -> Vec<u32> {
    metrics::tree(&roots(measured))
}

/// CPU time of a changing set of processes across a window.
#[derive(Debug, Default)]
struct TreeCpu {
    /// Per process, its CPU time when first and last seen.
    seen: HashMap<u32, (Duration, Duration)>,
    /// Time of processes whose ID was reused.
    retired: Duration,
}

impl TreeCpu {
    /// A process seen at the window's start counts from there; one first
    /// seen later started inside the window and counts whole. A time below
    /// the last one means its ID now names another process.
    fn record(&mut self, pid: u32, cpu: Duration, at_start: bool) {
        let first = if at_start { cpu } else { Duration::ZERO };
        let (base, last) = self.seen.entry(pid).or_insert((first, cpu));
        if cpu < *last {
            self.retired += last.saturating_sub(*base);
            *base = Duration::ZERO;
        }
        *last = cpu;
    }

    /// Reads the CPU time of each process in the tree, and nothing else.
    fn sample(&mut self, measured: &[u32], at_start: bool) {
        for pid in tree(measured) {
            if let Some(cpu) = metrics::cpu_time(pid) {
                self.record(pid, cpu, at_start);
            }
        }
    }

    /// CPU time used since the window started, as of the last sample. It
    /// never decreases.
    fn used(&self) -> Duration {
        self.retired
            + self
                .seen
                .values()
                .map(|(base, last)| last.saturating_sub(*base))
                .sum::<Duration>()
    }
}

/// Builds a [`CpuSpan`] from readings of host CPU and of the measured
/// processes taken together. Each mark gives the measured processes' CPU
/// time so far and the scope's average busy cores since the previous mark;
/// an interval whose host CPU is unknown is left out of both.
#[derive(Clone, Debug, Default)]
struct CpuMarks {
    last: Option<(Instant, Duration)>,
    span: Duration,
    host: f64,
    measured: Duration,
}

impl CpuMarks {
    fn mark(&mut self, at: Instant, host_cores: Option<f64>, measured: Duration) {
        if let (Some((before, measured_before)), Some(cores)) = (self.last, host_cores) {
            let interval = at.saturating_duration_since(before);
            self.span += interval;
            self.host += cores * interval.as_secs_f64();
            self.measured += measured.saturating_sub(measured_before);
        }
        self.last = Some((at, measured));
    }

    /// The intervals marked so far; `None` before the first whole one.
    fn span(&self, scope: CpuScope) -> Option<CpuSpan> {
        (!self.span.is_zero()).then_some(CpuSpan {
            scope,
            span: self.span,
            host: self.host,
            measured: self.measured,
        })
    }
}

/// A host CPU reading that arrived: when, and the host's average busy
/// cores since the previous one (`None` for the first, and when unknown).
/// Only macOS's `iostat` sends them.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
struct HostRow {
    at: Instant,
    cores: Option<f64>,
}

/// What wakes the sampler thread.
enum Wake {
    Stop,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Row(HostRow),
}

/// Samples the host while one scenario runs.
#[derive(Debug)]
pub struct ScenarioSampler {
    wake: mpsc::Sender<Wake>,
    thread: Option<thread::JoinHandle<ScenarioConditions>>,
}

impl ScenarioSampler {
    /// Starts a window beside the processes a scenario measures, usually the
    /// daemon and the terminal.
    pub fn start(measured: &[u32]) -> Self {
        Self::every(measured, SAMPLE_INTERVAL)
    }

    /// [`start`](Self::start) with another sampling interval.
    pub fn every(measured: &[u32], interval: Duration) -> Self {
        let (wake, wakes) = mpsc::channel();
        let window = Window::start(measured.to_vec(), &wake);
        let thread = thread::Builder::new()
            .name("quip-perf-sampler".into())
            .spawn(move || window.run(&wakes, interval))
            .ok();
        Self { wake, thread }
    }

    /// Ends the window and summarizes it. On macOS this waits for iostat's
    /// first whole row when the window was shorter than one.
    pub fn stop(mut self) -> ScenarioConditions {
        let _ = self.wake.send(Wake::Stop);
        self.thread
            .take()
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for ScenarioSampler {
    /// A sampler dropped without [`stop`](Self::stop) still ends its window,
    /// which stops `iostat`.
    fn drop(&mut self) {
        let _ = self.wake.send(Wake::Stop);
    }
}

/// One window, sampled on the sampler thread.
struct Window {
    measured: Vec<u32>,
    started: Instant,
    tree: TreeCpu,
    host: HostCpu,
    marks: CpuMarks,
    pressures: Vec<Pressure>,
}

impl Window {
    fn start(measured: Vec<u32>, wake: &mpsc::Sender<Wake>) -> Self {
        let started = Instant::now();
        let mut tree = TreeCpu::default();
        tree.sample(&measured, true);
        let mut marks = CpuMarks::default();
        let host = HostCpu::start(&measured, wake);
        if let HostCpu::ProcStat { at, .. } = &host {
            marks.mark(*at, None, tree.used());
        }
        let pressures = vec![pressure()];
        Self {
            measured,
            started,
            tree,
            host,
            marks,
            pressures,
        }
    }

    fn run(mut self, wakes: &mpsc::Receiver<Wake>, interval: Duration) -> ScenarioConditions {
        let mut next = Instant::now() + interval;
        loop {
            match wakes.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(Wake::Row(row)) => self.row(row),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.tree.sample(&self.measured, false);
                    self.pressures.push(pressure());
                    next = Instant::now() + interval;
                }
                Ok(Wake::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.tree.sample(&self.measured, false);
        let wall = self.started.elapsed();
        let used = self.tree.used();
        let cpu = self.finish_host(wakes);
        self.pressures.push(pressure());
        ScenarioConditions::from_samples(wall, cpu, used, &self.pressures)
    }

    /// Samples the measured processes as a host row arrives.
    fn row(&mut self, row: HostRow) {
        self.tree.sample(&self.measured, false);
        self.marks.mark(row.at, row.cores, self.tree.used());
    }

    /// The last host reading, right after the measured processes' last
    /// sample, and the span both cover.
    fn finish_host(&mut self, wakes: &mpsc::Receiver<Wake>) -> Option<CpuSpan> {
        match std::mem::replace(&mut self.host, HostCpu::Unknown) {
            HostCpu::ProcStat {
                before,
                at: _,
                mut allowed,
            } => {
                let after = read_proc_stat();
                let at = Instant::now();
                let after = after?;
                for pid in tree(&self.measured) {
                    allowed.extend(allowed_cpus(pid).into_iter().flatten());
                }
                let scope = cpu_scope(&allowed, &before, &after);
                self.marks
                    .mark(at, busy_cores(&before, &after, &scope), self.tree.used());
                self.marks.span(scope)
            }
            #[cfg(target_os = "macos")]
            HostCpu::Iostat(mut iostat) => {
                let deadline = self.started + macos::FIRST_ROW;
                while self.marks.span(CpuScope::Host).is_none() {
                    match wakes.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(Wake::Row(row)) => self.row(row),
                        _ => break,
                    }
                }
                iostat.stop();
                self.marks.span(CpuScope::Host)
            }
            HostCpu::Unknown => {
                let _ = wakes;
                None
            }
        }
    }
}

/// Where host CPU comes from.
enum HostCpu {
    /// `/proc/stat` when the window started, when it was read, and the CPUs
    /// the harness and the measured processes were allowed then.
    ProcStat {
        before: ProcStatCpus,
        at: Instant,
        allowed: BTreeSet<u32>,
    },
    /// Rows arrive as [`Wake::Row`].
    #[cfg(target_os = "macos")]
    Iostat(macos::Iostat),
    Unknown,
}

impl HostCpu {
    fn start(measured: &[u32], wake: &mpsc::Sender<Wake>) -> Self {
        match Platform::current() {
            Platform::Linux => {
                let allowed = roots(measured)
                    .into_iter()
                    .filter_map(allowed_cpus)
                    .flatten()
                    .collect();
                let before = read_proc_stat();
                let at = Instant::now();
                before.map_or(HostCpu::Unknown, |before| HostCpu::ProcStat {
                    before,
                    at,
                    allowed,
                })
            }
            #[cfg(target_os = "macos")]
            Platform::MacOs => {
                macos::Iostat::start(wake.clone()).map_or(HostCpu::Unknown, HostCpu::Iostat)
            }
            _ => {
                let _ = wake;
                HostCpu::Unknown
            }
        }
    }
}

/// Busy and total time of a `/proc/stat` CPU line, in clock ticks. Guest
/// time is already in user time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuTicks {
    /// user + nice + system + irq + softirq + steal.
    pub busy: u64,
    /// busy + idle + iowait.
    pub total: u64,
}

/// The CPU lines of `/proc/stat`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcStatCpus {
    /// The `cpu` line: every CPU together.
    pub all: CpuTicks,
    /// The `cpuN` lines of the online CPUs, by N, sorted.
    pub each: Vec<(u32, CpuTicks)>,
}

impl ProcStatCpus {
    fn cpu(&self, cpu: u32) -> Option<CpuTicks> {
        self.each
            .binary_search_by_key(&cpu, |(number, _)| *number)
            .ok()
            .map(|index| self.each[index].1)
    }
}

fn parse_cpu_ticks(fields: &str) -> Option<CpuTicks> {
    let fields: Vec<u64> = fields
        .split_whitespace()
        .map(|field| field.parse().ok())
        .collect::<Option<_>>()?;
    if fields.len() < 4 {
        return None;
    }
    let field = |index: usize| fields.get(index).copied().unwrap_or(0);
    let busy = [0, 1, 2, 5, 6, 7]
        .into_iter()
        .fold(0u64, |sum, index| sum.saturating_add(field(index)));
    Some(CpuTicks {
        busy,
        total: busy.saturating_add(field(3)).saturating_add(field(4)),
    })
}

/// Parses the CPU lines of `/proc/stat`.
pub fn parse_proc_stat(text: &str) -> Option<ProcStatCpus> {
    let mut all = None;
    let mut each = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        if let Some(fields) = rest.strip_prefix(' ') {
            all = Some(parse_cpu_ticks(fields)?);
        } else if let Some((number, fields)) = rest.split_once(' ')
            && let Ok(number) = number.parse::<u32>()
        {
            each.push((number, parse_cpu_ticks(fields)?));
        }
    }
    each.sort_unstable_by_key(|(number, _)| *number);
    each.dedup_by_key(|(number, _)| *number);
    Some(ProcStatCpus { all: all?, each })
}

/// The scope for the CPUs in `allowed` between two `/proc/stat` readings:
/// the host when `allowed` is empty (unknown) or holds every CPU online in
/// both, else the allowed CPUs online in both.
pub fn cpu_scope(allowed: &BTreeSet<u32>, before: &ProcStatCpus, after: &ProcStatCpus) -> CpuScope {
    let online: Vec<u32> = after
        .each
        .iter()
        .map(|(cpu, _)| *cpu)
        .filter(|cpu| before.cpu(*cpu).is_some())
        .collect();
    let scoped: Vec<u32> = online
        .iter()
        .copied()
        .filter(|cpu| allowed.contains(cpu))
        .collect();
    if scoped.is_empty() || scoped.len() == online.len() {
        CpuScope::Host
    } else {
        CpuScope::Cpus(scoped)
    }
}

/// Average cores busy in `scope` between two `/proc/stat` readings.
pub fn busy_cores(before: &ProcStatCpus, after: &ProcStatCpus, scope: &CpuScope) -> Option<f64> {
    let (busy, total, cpus) = match scope {
        CpuScope::Host => (
            after.all.busy.checked_sub(before.all.busy)?,
            after.all.total.checked_sub(before.all.total)?,
            after.each.len(),
        ),
        CpuScope::Cpus(scope) => {
            let (mut busy, mut total, mut cpus) = (0u64, 0u64, 0usize);
            for cpu in scope {
                let (Some(start), Some(end)) = (before.cpu(*cpu), after.cpu(*cpu)) else {
                    continue;
                };
                busy = busy.saturating_add(end.busy.checked_sub(start.busy)?);
                total = total.saturating_add(end.total.checked_sub(start.total)?);
                cpus += 1;
            }
            (busy, total, cpus)
        }
    };
    if total == 0 || cpus == 0 {
        return None;
    }
    Some(busy as f64 / total as f64 * cpus as f64)
}

fn read_proc_stat() -> Option<ProcStatCpus> {
    parse_proc_stat(&super::read("/proc/stat")?)
}

/// The CPUs a Linux process may run on.
fn allowed_cpus(pid: u32) -> Option<Vec<u32>> {
    let status = super::read(&format!("/proc/{pid}/status"))?;
    parse_cpu_list(&super::parse_status_cpus(&status)?)
}

/// A Linux CPU list such as `0-3,8,10-11` (`Cpus_allowed_list`), sorted.
/// `None` when it is malformed or names implausibly many CPUs.
pub fn parse_cpu_list(text: &str) -> Option<Vec<u32>> {
    let mut cpus = BTreeSet::new();
    for part in text.trim().split(',') {
        let (first, last) = match part.split_once('-') {
            Some((first, last)) => (first.trim().parse().ok()?, last.trim().parse().ok()?),
            None => {
                let cpu: u32 = part.trim().parse().ok()?;
                (cpu, cpu)
            }
        };
        if last < first || (last - first) as usize >= MAX_CPUS - cpus.len().min(MAX_CPUS) {
            return None;
        }
        cpus.extend(first..=last);
    }
    Some(cpus.into_iter().collect())
}

/// A sorted CPU list in `Cpus_allowed_list` form: `0-3,8,10-11`.
pub fn format_cpu_list(cpus: &[u32]) -> String {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for &cpu in cpus {
        match ranges.last_mut() {
            Some((_, last)) if last.checked_add(1) == Some(cpu) => *last = cpu,
            _ => ranges.push((cpu, cpu)),
        }
    }
    ranges
        .into_iter()
        .map(|(first, last)| {
            if first == last {
                first.to_string()
            } else {
                format!("{first}-{last}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// One data row of `iostat`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IostatRow {
    /// The percentage of the host's CPU the row found busy since the
    /// previous row; `None` for the first row, which covers the time since
    /// boot, and for an idle value out of range.
    pub busy_percent: Option<f64>,
}

/// Reads `iostat -n 0 -w 1` line by line, finding the idle column from its
/// header.
#[derive(Clone, Debug, Default)]
pub struct IostatRows {
    idle_column: Option<usize>,
    rows: usize,
}

impl IostatRows {
    /// The row a line holds; `None` for a header and for a line before the
    /// first header.
    pub fn line(&mut self, line: &str) -> Option<IostatRow> {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if let Some(idle) = fields.iter().position(|field| *field == "id") {
            self.idle_column = Some(idle);
            return None;
        }
        let idle: f64 = fields.get(self.idle_column?)?.parse().ok()?;
        self.rows += 1;
        Some(IostatRow {
            busy_percent: (self.rows > 1 && (0.0..=100.0).contains(&idle)).then_some(100.0 - idle),
        })
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
    };

    /// How long after the window's start to wait for iostat's first whole
    /// row.
    pub(super) const FIRST_ROW: Duration = Duration::from_millis(2_500);
    /// By path, like the rest of the host's tools: what runs decides
    /// whether a window passes the CPU rule.
    const IOSTAT: &str = "/usr/sbin/iostat";

    pub(super) struct Iostat {
        child: Child,
        reader: Option<thread::JoinHandle<()>>,
    }

    impl Iostat {
        /// Starts `iostat`, whose rows are sent to `wake` as they arrive.
        pub(super) fn start(wake: mpsc::Sender<Wake>) -> Option<Self> {
            let cpus = super::super::sysctl_number("hw.logicalcpu")? as f64;
            let mut child = Command::new(IOSTAT)
                .args(["-n", "0", "-w", "1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let stdout = child.stdout.take();
            let reader = stdout.and_then(|stdout| {
                thread::Builder::new()
                    .name("quip-perf-iostat".into())
                    .spawn(move || {
                        let mut parser = IostatRows::default();
                        for line in BufReader::new(stdout).lines() {
                            let at = Instant::now();
                            let Ok(line) = line else { break };
                            let Some(row) = parser.line(&line) else {
                                continue;
                            };
                            let row = HostRow {
                                at,
                                cores: row.busy_percent.map(|busy| busy / 100.0 * cpus),
                            };
                            if wake.send(Wake::Row(row)).is_err() {
                                break;
                            }
                        }
                    })
                    .ok()
            });
            Some(Self { child, reader })
        }

        pub(super) fn stop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
        }
    }

    impl Drop for Iostat {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };

    const PROC_STAT: &str = "\
cpu  10132153 290696 3084719 46828483 16683 0 25195 1000 175628 0
cpu0 1393280 32966 572056 13343292 6130 0 17875 0 23933 0
cpu1 1335466 32713 570321 13356917 5100 0 3014 0 23925 0
intr 114930548 113199788 3 0 5 263 0 4
ctxt 1990473
btime 1062191376
processes 2915
procs_running 1
procs_blocked 0
softirq 183433 0 21755 12 39 1137 231 21459 2263
";

    #[test]
    fn proc_stat_gives_busy_cores() {
        let before = parse_proc_stat(PROC_STAT).unwrap();
        assert_eq!(
            before.all,
            CpuTicks {
                busy: 10_132_153 + 290_696 + 3_084_719 + 25_195 + 1_000,
                total: 10_132_153 + 290_696 + 3_084_719 + 25_195 + 1_000 + 46_828_483 + 16_683,
            }
        );
        assert_eq!(
            before.each,
            [
                (
                    0,
                    CpuTicks {
                        busy: 1_393_280 + 32_966 + 572_056 + 17_875,
                        total: 1_393_280 + 32_966 + 572_056 + 17_875 + 13_343_292 + 6_130,
                    }
                ),
                (
                    1,
                    CpuTicks {
                        busy: 1_335_466 + 32_713 + 570_321 + 3_014,
                        total: 1_335_466 + 32_713 + 570_321 + 3_014 + 13_356_917 + 5_100,
                    }
                ),
            ]
        );
        // 150 busy ticks of 200 on two CPUs: one and a half cores.
        let after = ProcStatCpus {
            all: CpuTicks {
                busy: before.all.busy + 150,
                total: before.all.total + 200,
            },
            ..before.clone()
        };
        assert_eq!(busy_cores(&before, &after, &CpuScope::Host), Some(1.5));
        assert_eq!(busy_cores(&after, &before, &CpuScope::Host), None);
        assert_eq!(busy_cores(&before, &before, &CpuScope::Host), None);
        assert_eq!(parse_proc_stat("cpu  1 2 x 4\n"), None);
        assert_eq!(parse_proc_stat("cpu  1 2\n"), None);
        assert_eq!(parse_proc_stat("cpu  1 2 3 4\ncpu0 1 2\n"), None);
        assert_eq!(parse_proc_stat("intr 1 2 3\n"), None);
        assert_eq!(parse_proc_stat("cpu0 1 2 3 4\n"), None);
    }

    /// `/proc/stat` on a four-CPU host 100 ticks later, with each CPU's
    /// busy ticks given.
    fn four_cpus(busy: [u64; 4]) -> (ProcStatCpus, ProcStatCpus) {
        let line =
            |name: &str, user: u64, idle: u64| format!("{name} {user} 0 0 {idle} 0 0 0 0 0 0\n");
        let start = [
            line("cpu ", 4_000, 36_000),
            line("cpu0", 1_000, 9_000),
            line("cpu1", 1_000, 9_000),
            line("cpu2", 1_000, 9_000),
            line("cpu3", 1_000, 9_000),
            "intr 1 2 3\n".to_owned(),
        ]
        .concat();
        let total: u64 = busy.iter().sum();
        let mut end = line("cpu ", 4_000 + total, 36_000 + 400 - total);
        for (cpu, busy) in busy.iter().enumerate() {
            end.push_str(&line(
                &format!("cpu{cpu}"),
                1_000 + busy,
                9_000 + 100 - busy,
            ));
        }
        (
            parse_proc_stat(&start).unwrap(),
            parse_proc_stat(&end).unwrap(),
        )
    }

    #[test]
    fn a_cpuset_counts_only_its_own_cpus() {
        // Training jobs keep CPUs 0 and 1 busy; 2 and 3, the run's, are
        // idle but for the measured processes' 30 ticks on CPU 2.
        let (before, after) = four_cpus([100, 100, 30, 0]);
        let pinned = BTreeSet::from([2, 3]);
        let scope = cpu_scope(&pinned, &before, &after);
        assert_eq!(scope, CpuScope::Cpus(vec![2, 3]));
        assert_eq!(scope.to_string(), "CPUs 2-3");
        assert_eq!(busy_cores(&before, &after, &scope), Some(0.3));
        assert_eq!(busy_cores(&before, &before, &scope), None);
        assert_eq!(busy_cores(&before, &after, &CpuScope::Cpus(vec![])), None);
        assert_eq!(busy_cores(&before, &after, &CpuScope::Host), Some(2.3));

        // Over the same 100 ticks, one second at 100 Hz, the measured
        // processes used 30: nothing else ran beside them.
        let span = |scope: CpuScope| {
            let started = Instant::now();
            let mut marks = CpuMarks::default();
            marks.mark(started, None, Duration::ZERO);
            marks.mark(
                started + Duration::from_secs(1),
                busy_cores(&before, &after, &scope),
                Duration::from_millis(300),
            );
            marks.span(scope)
        };
        let pinned_run = ScenarioConditions::from_samples(
            Duration::from_secs(1),
            span(scope.clone()),
            Duration::from_millis(300),
            &[],
        );
        assert_eq!(pinned_run.cpu_scope, scope);
        assert!(pinned_run.other_cpu_cores.unwrap() < 1e-9, "{pinned_run:?}");
        // Counted over the whole host, the training jobs disqualify it.
        let host_run = ScenarioConditions::from_samples(
            Duration::from_secs(1),
            span(CpuScope::Host),
            Duration::from_millis(300),
            &[],
        );
        assert!((host_run.other_cpu_cores.unwrap() - 2.0).abs() < 1e-9);

        // A busy neighbor on the run's CPUs still counts.
        let (before, after) = four_cpus([0, 0, 30, 90]);
        assert_eq!(busy_cores(&before, &after, &scope), Some(1.2));

        // Every CPU, or an unknown set, is the host.
        assert_eq!(
            cpu_scope(&BTreeSet::from([0, 1, 2, 3, 7]), &before, &after),
            CpuScope::Host
        );
        assert_eq!(cpu_scope(&BTreeSet::new(), &before, &after), CpuScope::Host);
        assert_eq!(
            cpu_scope(&BTreeSet::from([9]), &before, &after),
            CpuScope::Host
        );
        // A CPU offline in either reading is left out.
        let mut offline = after.clone();
        offline.each.retain(|(cpu, _)| *cpu != 3);
        assert_eq!(
            cpu_scope(&BTreeSet::from([2, 3]), &before, &offline),
            CpuScope::Cpus(vec![2])
        );
        assert_eq!(
            busy_cores(&before, &offline, &CpuScope::Cpus(vec![2, 3])),
            Some(0.3)
        );
        assert_eq!(busy_cores(&before, &after, &CpuScope::Cpus(vec![9])), None);
    }

    #[test]
    fn cpu_lists_parse_and_format() {
        assert_eq!(parse_cpu_list("2-3\n"), Some(vec![2, 3]));
        assert_eq!(
            parse_cpu_list("0-3,8,10-11"),
            Some(vec![0, 1, 2, 3, 8, 10, 11])
        );
        assert_eq!(parse_cpu_list("5"), Some(vec![5]));
        assert_eq!(parse_cpu_list("3,1-2,2"), Some(vec![1, 2, 3]));
        for malformed in ["", "a", "3-1", "1-", "1,,2", "0-4294967295"] {
            assert_eq!(parse_cpu_list(malformed), None, "{malformed}");
        }
        assert_eq!(format_cpu_list(&[0, 1, 2, 3, 8, 10, 11]), "0-3,8,10-11");
        assert_eq!(format_cpu_list(&[2]), "2");
        assert_eq!(format_cpu_list(&[]), "");
        assert_eq!(
            format_cpu_list(&[u32::MAX - 1, u32::MAX]),
            "4294967294-4294967295"
        );
        assert_eq!(
            parse_cpu_list(&format_cpu_list(&[1, 4, 5, 6, 9])),
            Some(vec![1, 4, 5, 6, 9])
        );
    }

    #[test]
    fn iostat_rows_skip_the_boot_row_and_headers() {
        let text = "\
      cpu    load average
 us sy id   1m   5m   15m
 13  6 81  8.97 10.97 10.13
 37  8 55  8.97 10.97 10.13
 22  3 74  8.97 10.97 10.13
      cpu    load average
 us sy id   1m   5m   15m
  0  0 100  1.00 1.00 1.00
";
        let mut rows = IostatRows::default();
        let busy: Vec<Option<f64>> = text
            .lines()
            .filter_map(|line| rows.line(line))
            .map(|row| row.busy_percent)
            .collect();
        assert_eq!(busy, [None, Some(45.0), Some(26.0), Some(0.0)]);
        // A row before any header has no idle column.
        assert_eq!(IostatRows::default().line(" 13  6 81  8.97"), None);
        // The idle column follows the header, wherever it is.
        let mut disks = IostatRows::default();
        let row = |busy_percent| Some(IostatRow { busy_percent });
        assert_eq!(disks.line("  KB/t  tps  MB/s  us sy id"), None);
        assert_eq!(disks.line("  20.1   5  0.10   1  1 98"), row(None));
        assert_eq!(disks.line("  20.1   5  0.10   1  2 97"), row(Some(3.0)));
        assert_eq!(disks.line("  20.1   5  0.10   1  2 197"), row(None));
        assert_eq!(disks.line("  20.1   5  0.10   1  2"), None);
    }

    /// A window sampled the macOS way: an `iostat` row every second from
    /// 10 ms after the start, the measured processes sampled as each row
    /// arrives, and a stop at `stop`. `measured` and `neighbor` give the
    /// cores each keeps busy at a time since the start. Returns the
    /// conditions and how long the stop waited past `stop`.
    fn row_window(
        stop: Duration,
        measured: impl Fn(Duration) -> f64,
        neighbor: impl Fn(Duration) -> f64,
    ) -> (ScenarioConditions, Duration) {
        let step = Duration::from_millis(10);
        let used = |from: Duration, to: Duration| {
            let mut time = 0.0;
            let mut at = from;
            while at < to {
                time += measured(at) * step.as_secs_f64();
                at += step;
            }
            time
        };
        let host = |from: Duration, to: Duration| {
            let mut cores = 0.0;
            let mut at = from;
            while at < to {
                cores += measured(at) + neighbor(at);
                at += step;
            }
            cores / ((to - from).as_secs_f64() / step.as_secs_f64())
        };
        let started = Instant::now();
        let mut marks = CpuMarks::default();
        let mut row = Duration::from_millis(10);
        let mut previous = None;
        // The rows that arrived by the stop, then, if none was whole, the
        // next one.
        while row <= stop || marks.span(CpuScope::Host).is_none() {
            let cores = previous.map(|previous| host(previous, row));
            let tree = Duration::from_secs_f64(used(Duration::ZERO, row));
            marks.mark(started + row, cores, tree);
            previous = Some(row);
            row += Duration::from_secs(1);
        }
        let waited = previous.unwrap().saturating_sub(stop);
        let conditions = ScenarioConditions::from_samples(
            stop,
            marks.span(CpuScope::Host),
            Duration::from_secs_f64(used(Duration::ZERO, stop)),
            &[],
        );
        (conditions, waited)
    }

    #[test]
    fn rows_compare_host_and_measured_cpu_over_the_same_span() {
        // Four cores of measured work for 0.85 s at the start or at the end
        // of a 1.9 s window, beside a neighbor that keeps 0.3 cores busy.
        let stop = Duration::from_millis(1_900);
        let neighbor = |_| 0.3;
        let early = |at: Duration| {
            if at < Duration::from_millis(850) {
                4.0
            } else {
                0.0
            }
        };
        let late = |at: Duration| {
            if at >= Duration::from_millis(1_050) {
                4.0
            } else {
                0.0
            }
        };
        let (early, _) = row_window(stop, early, neighbor);
        let (late, _) = row_window(stop, late, neighbor);
        for window in [&early, &late] {
            assert_eq!(window.cpu_span, Duration::from_secs(1), "{window:?}");
            let other = window.other_cpu_cores.unwrap();
            assert!((other - 0.3).abs() < 0.01, "{window:?}");
            assert!(window.unqualified_reasons()[0].starts_with("memory"));
        }
        // The early work is inside the one whole row, the late work after
        // it.
        assert!((early.measured_cpu_cores - 3.36).abs() < 0.01, "{early:?}");
        assert!(late.measured_cpu_cores < 0.01, "{late:?}");

        // A window shorter than a row waits for the first whole one, and
        // what the measured processes did meanwhile still counts as theirs.
        let (short, waited) = row_window(Duration::from_millis(400), |_| 2.0, |_| 1.0);
        assert_eq!(waited, Duration::from_millis(610));
        assert_eq!(short.cpu_span, Duration::from_secs(1));
        assert!((short.measured_cpu_cores - 2.0).abs() < 0.01, "{short:?}");
        assert!((short.other_cpu_cores.unwrap() - 1.0).abs() < 0.01);
        assert_eq!(
            short.unqualified_reasons()[0],
            "CPU outside the measured processes: 1.00 cores, limit 0.5"
        );

        // A row whose CPU is unknown is left out of both sides.
        let started = Instant::now();
        let mut marks = CpuMarks::default();
        let second = Duration::from_secs(1);
        marks.mark(started, None, Duration::ZERO);
        marks.mark(started + second, Some(1.5), second);
        marks.mark(started + 2 * second, None, 5 * second);
        marks.mark(started + 3 * second, Some(2.5), 7 * second);
        let span = marks.span(CpuScope::Host).unwrap();
        assert_eq!(
            (span.span, span.host, span.measured),
            (2 * second, 4.0, 3 * second)
        );
        assert_eq!(CpuMarks::default().span(CpuScope::Host), None);
    }

    fn sampled(memory: &str, cpu_avg10: Option<f64>) -> Pressure {
        Pressure {
            memory: Some(memory.into()),
            memory_some_avg10: None,
            cpu_some_avg10: cpu_avg10,
        }
    }

    fn host_span(seconds: u64, host_cores: f64, measured: Duration) -> Option<CpuSpan> {
        Some(CpuSpan {
            scope: CpuScope::Host,
            span: Duration::from_secs(seconds),
            host: host_cores * seconds as f64,
            measured,
        })
    }

    #[test]
    fn a_window_judges_other_cpu_and_the_worst_pressure() {
        let quiet = ScenarioConditions::from_samples(
            Duration::from_secs(5),
            host_span(4, 2.25, Duration::from_secs(8)),
            Duration::from_secs(9),
            &[sampled("normal", None), sampled("normal", None)],
        );
        assert_eq!(quiet.cpu_span, Duration::from_secs(4));
        assert_eq!(quiet.measured_cpu_cores, 2.0);
        assert_eq!(quiet.other_cpu_cores, Some(0.25));
        assert_eq!(quiet.memory_pressure.as_deref(), Some("normal"));
        assert_eq!(quiet.samples, 2);
        assert!(quiet.unqualified_reasons().is_empty());

        let busy = ScenarioConditions::from_samples(
            Duration::from_secs(2),
            host_span(2, 3.5, Duration::from_secs(2)),
            Duration::from_secs(2),
            &[
                sampled("normal", Some(2.0)),
                sampled("warn", Some(12.5)),
                sampled("normal", Some(3.0)),
            ],
        );
        assert_eq!(busy.other_cpu_cores, Some(2.5));
        assert_eq!(busy.cpu_some_avg10, Some(12.5));
        assert_eq!(
            busy.unqualified_reasons(),
            [
                "CPU outside the measured processes: 2.50 cores, limit 0.5",
                "memory pressure: warn",
                "CPU pressure: some avg10 12.50, limit 10",
            ]
        );
        let pinned = ScenarioConditions {
            cpu_scope: CpuScope::Cpus(vec![2, 3]),
            ..busy.clone()
        };
        assert_eq!(
            pinned.unqualified_reasons()[0],
            "CPU outside the measured processes on CPUs 2-3: 2.50 cores, limit 0.5"
        );

        // Without host CPU, the measured share is over the whole window.
        let unknown = ScenarioConditions::from_samples(
            Duration::from_secs(4),
            None,
            Duration::from_secs(2),
            &[],
        );
        assert_eq!(unknown.measured_cpu_cores, 0.5);
        assert_eq!(
            (unknown.host_cpu_cores, unknown.cpu_span),
            (None, Duration::ZERO)
        );
        assert_eq!(
            ScenarioConditions::from_samples(Duration::ZERO, None, Duration::from_secs(1), &[])
                .measured_cpu_cores,
            0.0
        );
        // An empty span is no host CPU.
        assert_eq!(
            ScenarioConditions::from_samples(
                Duration::from_secs(1),
                host_span(0, 1.0, Duration::ZERO),
                Duration::ZERO,
                &[]
            )
            .other_cpu_cores,
            None
        );
        // Other CPU never goes below zero.
        assert_eq!(
            ScenarioConditions::from_samples(
                Duration::from_secs(1),
                host_span(1, 0.5, Duration::from_secs(1)),
                Duration::from_secs(1),
                &[]
            )
            .other_cpu_cores,
            Some(0.0)
        );
        assert_eq!(
            unknown.unqualified_reasons(),
            [
                "CPU outside the measured processes unknown",
                "memory pressure unknown"
            ]
        );

        assert_eq!(
            worst_pressure(["normal", "elevated", "normal"].into_iter()).as_deref(),
            Some("elevated")
        );
        assert_eq!(
            worst_pressure(["warn", "critical", "warn"].into_iter()).as_deref(),
            Some("critical")
        );
        assert_eq!(worst_pressure([].into_iter()), None);

        let engines = vec![report::ProcessFootprint {
            command: "omlx-server".into(),
            footprint: 1 << 30,
        }];
        let report = neighbors(engines.clone(), &[quiet, busy, unknown]);
        assert_eq!(
            report,
            report::Neighbors {
                engines,
                other_cpu_cores: Some(2.5),
                memory_pressure: Some("warn".into()),
            }
        );
        assert_eq!(neighbors(Vec::new(), &[]), report::Neighbors::default());
    }

    #[test]
    fn tree_cpu_counts_each_process_inside_the_window() {
        let second = Duration::from_secs(1);
        let mut tree = TreeCpu::default();
        // Seen at the start: counts from there.
        tree.record(1, 10 * second, true);
        tree.record(1, 13 * second, false);
        // First seen later: started inside the window.
        tree.record(2, 2 * second, false);
        tree.record(2, 4 * second, false);
        assert_eq!(tree.used(), 7 * second);
        // Process 1's ID now names a new process.
        tree.record(1, second, false);
        assert_eq!(tree.used(), 8 * second);
        tree.record(1, 2 * second, false);
        assert_eq!(tree.used(), 9 * second);
    }

    #[test]
    fn neighbors_are_engines_the_browser_and_quip() {
        for command in [
            "omlx-server",
            "llama-server",
            "mlx_lm.server",
            "vllm",
            "ollama",
            "lightpanda",
            "quip",
            "Quip",
            "quip-perf",
        ] {
            assert!(is_neighbor(command), "{command}");
        }
        for command in ["Python", "sleep", "zsh", "cargo", "", "squip"] {
            assert!(!is_neighbor(command), "{command}");
        }
    }

    // Sleeps as a process with this test binary's name, `quip_bench-<hash>`.
    quip_test_support::helper!(neighbor_probe, {
        std::thread::sleep(Duration::from_secs(30));
    });

    #[test]
    fn neighbors_leave_out_the_measured_processes_and_the_harness() {
        if Platform::current() == Platform::Other {
            return;
        }
        // A shell, orphaned so that it is not below this process, runs the
        // probe as its child and prints both process IDs.
        let probe = quip_test_support::reexec!(neighbor_probe);
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"(sh -c 'echo $$; "$@" </dev/null >/dev/null 2>&1 & echo $!; wait' sh "$@" &); exec sleep 30"#,
                "sh",
            ])
            .arg(probe.get_program())
            .args(probe.get_args())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in probe.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            }
        }
        // Killing the group stops the shell and the probe.
        let mut group = quip_test_support::process::ChildGuard::spawn(&mut command).unwrap();
        let mut output = BufReader::new(group.stdout().unwrap());
        let mut pid = || {
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            line.trim().parse::<u32>().unwrap()
        };
        let (shell, probe) = (pid(), pid());
        let own = std::process::id();
        let name = metrics::command_name(own).unwrap();
        // This binary's own name is a neighbor's: only the harness rule
        // leaves it out.
        assert!(is_neighbor(&name), "{name}");
        let deadline = Instant::now() + Duration::from_secs(10);
        while metrics::tree(&[own]).contains(&shell)
            || metrics::command_name(probe).as_deref() != Some(name.as_str())
        {
            assert!(Instant::now() < deadline, "the probe did not start");
            thread::sleep(Duration::from_millis(10));
        }
        let unmeasured = neighbor_pids(&[]);
        let measured = neighbor_pids(&[shell]);
        assert!(unmeasured.contains(&probe), "{unmeasured:?}");
        assert!(!unmeasured.contains(&shell), "{unmeasured:?}");
        // The probe is below a measured process.
        assert!(!measured.contains(&probe), "{measured:?}");
        assert!(!unmeasured.contains(&own) && !measured.contains(&own));
        assert!(
            neighbor_processes(&[])
                .iter()
                .any(|process| process.command == name && process.footprint > 0)
        );
        group.kill();
    }

    /// Spins this thread for `time`.
    fn spin(time: Duration) {
        let started = Instant::now();
        let mut spin = 0u64;
        while started.elapsed() < time {
            spin = spin.wrapping_add(std::hint::black_box(1));
        }
        std::hint::black_box(spin);
    }

    #[test]
    fn a_window_measures_the_host_beside_the_measured_processes() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let sampler = ScenarioSampler::every(&[child.id()], Duration::from_millis(200));
        // The harness spins about one core: measured, never "other".
        spin(Duration::from_millis(1_200));
        let conditions = sampler.stop();
        let _ = child.kill();
        let _ = child.wait();
        assert!(conditions.wall >= Duration::from_millis(1_200));
        assert!(conditions.samples >= 3, "{conditions:?}");
        if Platform::current() == Platform::Other {
            return;
        }
        // The spin keeps some of a core even on a loaded host.
        assert!(conditions.measured_cpu_cores > 0.2, "{conditions:?}");
        let host = conditions.host_cpu_cores.expect("host CPU");
        // Host CPU covers the measured processes over the same span, give or
        // take iostat's whole percentages and the moments each was read.
        assert!(
            host + 0.3 >= 0.9 * conditions.measured_cpu_cores,
            "{conditions:?}"
        );
        assert!(conditions.other_cpu_cores.is_some());
        assert!(!conditions.cpu_span.is_zero());
        if Platform::current() == Platform::MacOs {
            assert!(conditions.memory_pressure.is_some(), "{conditions:?}");
            assert_eq!(conditions.cpu_scope, CpuScope::Host);
        }
    }

    #[test]
    fn a_window_shorter_than_a_row_is_measured_over_one() {
        let sampler = ScenarioSampler::every(&[], Duration::from_millis(100));
        spin(Duration::from_millis(150));
        let conditions = sampler.stop();
        if Platform::current() == Platform::Other {
            return;
        }
        assert!(conditions.host_cpu_cores.is_some(), "{conditions:?}");
        if Platform::current() == Platform::MacOs {
            assert!(
                conditions.cpu_span > conditions.wall
                    && conditions.cpu_span > Duration::from_millis(500),
                "{conditions:?}"
            );
        }
    }

    #[test]
    fn a_dropped_sampler_ends_its_window() {
        let mut sampler = ScenarioSampler::every(&[], Duration::from_millis(50));
        let thread = sampler.thread.take().unwrap();
        // On macOS iostat's reader holds a sender too, so the window must be
        // told to end rather than find its channel closed.
        drop(sampler);
        let (ended, end) = mpsc::channel();
        thread::spawn(move || ended.send(thread.join().is_ok()));
        assert_eq!(end.recv_timeout(Duration::from_secs(10)), Ok(true));
    }
}
