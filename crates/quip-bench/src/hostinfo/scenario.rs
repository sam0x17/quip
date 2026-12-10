//! What the host did during one gated scenario (performance design 4.12).
//!
//! A [`ScenarioSampler`] runs beside a scenario. Once a second it samples
//! memory and CPU pressure and the CPU time of the measured processes, the
//! harness and their descendants. When it stops it reports how many cores
//! the rest of the host kept busy: host CPU comes from `/proc/stat` on Linux
//! and, on macOS, from `iostat -n 0 -w 1`, the one source there that needs no
//! privilege. That child runs for the window and is measured as part of the
//! harness. A process that exits during the window loses at most one
//! interval of CPU time to "other".
//!
//! [`neighbor_processes`] records the engines and other Quip processes
//! running beside a run, by command name and footprint. They are never
//! stopped; an idle one does not disqualify a run, a busy one does through
//! the CPU rule.

use super::{MAX_CPU_SOME_AVG10, Platform, Pressure, pressure};
use crate::{metrics, report};
use std::{
    collections::HashMap,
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

/// What one scenario's window saw.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScenarioConditions {
    pub wall: Duration,
    /// Average cores busy on the whole host.
    pub host_cpu_cores: Option<f64>,
    /// Average cores the measured processes, the harness and their
    /// descendants used.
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
    /// Summarizes a window: its length, the host's average busy cores, the
    /// CPU time the measured processes used and the pressure samples.
    pub fn from_samples(
        wall: Duration,
        host_cpu_cores: Option<f64>,
        measured_cpu: Duration,
        pressures: &[Pressure],
    ) -> Self {
        let measured_cpu_cores = if wall.is_zero() {
            0.0
        } else {
            measured_cpu.as_secs_f64() / wall.as_secs_f64()
        };
        Self {
            wall,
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
        match self.other_cpu_cores {
            Some(cores) if cores <= MAX_OTHER_CPU_CORES => {}
            Some(cores) => reasons.push(format!(
                "CPU outside the measured processes: {cores:.2} cores, limit {MAX_OTHER_CPU_CORES}"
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

/// The measured processes, this process and their descendants, sorted.
fn tree(measured: &[u32]) -> Vec<u32> {
    let mut roots = measured.to_vec();
    roots.push(std::process::id());
    metrics::tree(&roots)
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

    fn used(&self) -> Duration {
        self.retired
            + self
                .seen
                .values()
                .map(|(base, last)| last.saturating_sub(*base))
                .sum::<Duration>()
    }
}

/// Samples the host while one scenario runs.
#[derive(Debug)]
pub struct ScenarioSampler {
    stop: mpsc::Sender<()>,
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
        let measured = measured.to_vec();
        let started = Instant::now();
        let mut host = HostCpu::start();
        let mut tree = TreeCpu::default();
        tree.sample(&measured, true);
        let mut pressures = vec![pressure()];
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::Builder::new()
            .name("quip-perf-sampler".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(interval) {
                    tree.sample(&measured, false);
                    pressures.push(pressure());
                }
                tree.sample(&measured, false);
                pressures.push(pressure());
                let wall = started.elapsed();
                ScenarioConditions::from_samples(wall, host.finish(), tree.used(), &pressures)
            })
            .ok();
        Self { stop, thread }
    }

    /// Ends the window and summarizes it. On macOS this waits for iostat's
    /// first row when the window was shorter than its one-second interval.
    pub fn stop(self) -> ScenarioConditions {
        let Self { stop, thread } = self;
        drop(stop);
        thread
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default()
    }
}

/// Host CPU time from the `cpu` line of `/proc/stat`, in clock ticks, and
/// the number of CPUs it lists. Guest time is already in user time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuTimes {
    /// user + nice + system + irq + softirq + steal.
    pub busy: u64,
    /// busy + idle + iowait.
    pub total: u64,
    pub cpus: u32,
}

/// Parses `/proc/stat`.
pub fn parse_proc_stat(text: &str) -> Option<CpuTimes> {
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .map(|field| field.parse().ok())
        .collect::<Option<_>>()?;
    if fields.len() < 4 {
        return None;
    }
    let field = |index: usize| fields.get(index).copied().unwrap_or(0);
    let busy = [0, 1, 2, 5, 6, 7]
        .into_iter()
        .fold(0u64, |sum, index| sum.saturating_add(field(index)));
    let cpus = text
        .lines()
        .filter(|line| {
            line.strip_prefix("cpu")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        })
        .count();
    Some(CpuTimes {
        busy,
        total: busy.saturating_add(field(3)).saturating_add(field(4)),
        cpus: u32::try_from(cpus).ok()?,
    })
}

/// Average cores busy between two `/proc/stat` readings.
pub fn busy_cores(before: CpuTimes, after: CpuTimes) -> Option<f64> {
    let total = after.total.checked_sub(before.total)?;
    let busy = after.busy.checked_sub(before.busy)?;
    (total > 0 && after.cpus > 0).then(|| busy as f64 / total as f64 * f64::from(after.cpus))
}

/// Reads `iostat -n 0 -w 1` line by line, finding the idle column from its
/// header.
#[derive(Clone, Debug, Default)]
pub struct IostatRows {
    idle_column: Option<usize>,
    rows: usize,
}

impl IostatRows {
    /// The percentage of the host's CPU a row found busy; `None` for a
    /// header and for the first row, which covers the time since boot.
    pub fn line(&mut self, line: &str) -> Option<f64> {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if let Some(idle) = fields.iter().position(|field| *field == "id") {
            self.idle_column = Some(idle);
            return None;
        }
        let idle: f64 = fields.get(self.idle_column?)?.parse().ok()?;
        self.rows += 1;
        (self.rows > 1 && (0.0..=100.0).contains(&idle)).then_some(100.0 - idle)
    }
}

enum HostCpu {
    ProcStat(CpuTimes),
    #[cfg(target_os = "macos")]
    Iostat(macos::Iostat),
    Unknown,
}

impl HostCpu {
    fn start() -> Self {
        match Platform::current() {
            Platform::Linux => read_proc_stat().map_or(HostCpu::Unknown, HostCpu::ProcStat),
            #[cfg(target_os = "macos")]
            Platform::MacOs => macos::Iostat::start().map_or(HostCpu::Unknown, HostCpu::Iostat),
            _ => HostCpu::Unknown,
        }
    }

    /// Average busy cores since [`start`](Self::start).
    fn finish(&mut self) -> Option<f64> {
        match self {
            HostCpu::ProcStat(before) => busy_cores(*before, read_proc_stat()?),
            #[cfg(target_os = "macos")]
            HostCpu::Iostat(iostat) => iostat.finish(),
            HostCpu::Unknown => None,
        }
    }
}

fn read_proc_stat() -> Option<CpuTimes> {
    parse_proc_stat(&super::read("/proc/stat")?)
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
    };

    /// How long after the window's start to wait for iostat's first row.
    const FIRST_ROW: Duration = Duration::from_millis(2_500);
    /// By path, like the rest of the host's tools: what runs decides
    /// whether a window passes the CPU rule.
    const IOSTAT: &str = "/usr/sbin/iostat";

    pub(super) struct Iostat {
        child: Child,
        rows: mpsc::Receiver<f64>,
        reader: Option<thread::JoinHandle<()>>,
        cpus: f64,
        started: Instant,
    }

    impl Iostat {
        pub(super) fn start() -> Option<Self> {
            let cpus = super::super::sysctl_number("hw.logicalcpu")? as f64;
            let started = Instant::now();
            let mut child = Command::new(IOSTAT)
                .args(["-n", "0", "-w", "1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let stdout = child.stdout.take();
            let (sender, rows) = mpsc::channel();
            let reader = stdout.and_then(|stdout| {
                thread::Builder::new()
                    .name("quip-perf-iostat".into())
                    .spawn(move || {
                        let mut parser = IostatRows::default();
                        for line in BufReader::new(stdout).lines() {
                            let Ok(line) = line else { break };
                            if let Some(busy) = parser.line(&line)
                                && sender.send(busy).is_err()
                            {
                                break;
                            }
                        }
                    })
                    .ok()
            });
            Some(Self {
                child,
                rows,
                reader,
                cpus,
                started,
            })
        }

        pub(super) fn finish(&mut self) -> Option<f64> {
            let mut rows: Vec<f64> = self.rows.try_iter().collect();
            if rows.is_empty() && self.reader.is_some() {
                let wait = (self.started + FIRST_ROW).saturating_duration_since(Instant::now());
                rows.extend(self.rows.recv_timeout(wait).ok());
            }
            self.stop();
            (!rows.is_empty())
                .then(|| rows.iter().sum::<f64>() / rows.len() as f64 / 100.0 * self.cpus)
        }

        fn stop(&mut self) {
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
            before,
            CpuTimes {
                busy: 10_132_153 + 290_696 + 3_084_719 + 25_195 + 1_000,
                total: 10_132_153 + 290_696 + 3_084_719 + 25_195 + 1_000 + 46_828_483 + 16_683,
                cpus: 2,
            }
        );
        // 150 busy ticks of 200 on two CPUs: one and a half cores.
        let after = CpuTimes {
            busy: before.busy + 150,
            total: before.total + 200,
            ..before
        };
        assert_eq!(busy_cores(before, after), Some(1.5));
        assert_eq!(busy_cores(after, before), None);
        assert_eq!(busy_cores(before, before), None);
        assert_eq!(parse_proc_stat("cpu  1 2 x 4\n"), None);
        assert_eq!(parse_proc_stat("cpu  1 2\n"), None);
        assert_eq!(parse_proc_stat("intr 1 2 3\n"), None);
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
        let busy: Vec<f64> = text.lines().filter_map(|line| rows.line(line)).collect();
        assert_eq!(busy, [45.0, 26.0, 0.0]);
        // A row before any header has no idle column.
        assert_eq!(IostatRows::default().line(" 13  6 81  8.97"), None);
        // The idle column follows the header, wherever it is.
        let mut disks = IostatRows::default();
        assert_eq!(disks.line("  KB/t  tps  MB/s  us sy id"), None);
        assert_eq!(disks.line("  20.1   5  0.10   1  1 98"), None);
        assert_eq!(disks.line("  20.1   5  0.10   1  2 97"), Some(3.0));
        assert_eq!(disks.line("  20.1   5  0.10   1  2 197"), None);
    }

    fn sampled(memory: &str, cpu_avg10: Option<f64>) -> Pressure {
        Pressure {
            memory: Some(memory.into()),
            memory_some_avg10: None,
            cpu_some_avg10: cpu_avg10,
        }
    }

    #[test]
    fn a_window_judges_other_cpu_and_the_worst_pressure() {
        let quiet = ScenarioConditions::from_samples(
            Duration::from_secs(4),
            Some(2.25),
            Duration::from_secs(8),
            &[sampled("normal", None), sampled("normal", None)],
        );
        assert_eq!(quiet.measured_cpu_cores, 2.0);
        assert_eq!(quiet.other_cpu_cores, Some(0.25));
        assert_eq!(quiet.memory_pressure.as_deref(), Some("normal"));
        assert_eq!(quiet.samples, 2);
        assert!(quiet.unqualified_reasons().is_empty());

        let busy = ScenarioConditions::from_samples(
            Duration::from_secs(2),
            Some(3.5),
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

        // The host's sampling may miss some of the measured time; other
        // CPU never goes below zero.
        let unknown =
            ScenarioConditions::from_samples(Duration::ZERO, None, Duration::from_secs(1), &[]);
        assert_eq!(unknown.measured_cpu_cores, 0.0);
        assert_eq!(
            ScenarioConditions::from_samples(
                Duration::from_secs(1),
                Some(0.5),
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
        // probe as its child and prints both PIDs.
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

    #[test]
    fn a_window_measures_the_host_beside_the_measured_processes() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let sampler = ScenarioSampler::every(&[child.id()], Duration::from_millis(200));
        // The harness spins about one core: measured, never "other".
        let started = Instant::now();
        let mut spin = 0u64;
        while started.elapsed() < Duration::from_millis(1_200) {
            spin = spin.wrapping_add(std::hint::black_box(1));
        }
        std::hint::black_box(spin);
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
        assert!(conditions.host_cpu_cores.is_some_and(|host| host > 0.0));
        assert!(conditions.other_cpu_cores.is_some());
        if Platform::current() == Platform::MacOs {
            assert!(conditions.memory_pressure.is_some(), "{conditions:?}");
        }
    }
}
