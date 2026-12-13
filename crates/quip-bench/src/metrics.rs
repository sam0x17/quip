//! Process memory and CPU time (performance design 4.7).
//!
//! The measured processes are the daemon and the terminal the harness
//! spawned. A budget counts the platform's private-memory measure (design
//! Q3): the physical footprint on macOS and the proportional set size on
//! Linux. Resident size and the anonymous and file parts are reported beside
//! it. The daemon's descendants (engines, the browser, MCP servers, extension
//! hosts, shells) are measured separately and reported as excluded, by
//! command name.
//!
//! macOS values come from `proc_pid_rusage` (`RUSAGE_INFO_V4`): the physical
//! footprint, resident size, lifetime maximum footprint, and user and system
//! time in Mach ticks, converted with `hw.tbfrequency`. Linux values come from
//! `/proc/<pid>/smaps_rollup`, `status` and `stat`. The `/proc` readers take
//! the directory as an argument, so they are tested on every platform against
//! captured files.
//!
//! A sampler that runs beside a scenario reads as little as it can: [`tree`]
//! walks overlapping subtrees once, through each visited process's threads'
//! `children` files on Linux rather than every process on the host, and
//! [`cpu_time`] reads only `/proc/<pid>/stat`, never the memory maps.

use crate::{Error, report};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::Path,
    time::Duration,
};

/// What one process uses at one instant. A value the platform does not
/// report, or does not let this process read, is `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessSample {
    pub pid: u32,
    /// macOS `ri_phys_footprint`.
    pub phys_footprint: Option<u64>,
    /// Resident set size.
    pub rss: Option<u64>,
    /// Linux proportional set size, and its anonymous, file and shared
    /// memory parts.
    pub pss: Option<u64>,
    pub pss_anon: Option<u64>,
    pub pss_file: Option<u64>,
    pub pss_shmem: Option<u64>,
    /// Linux private dirty pages.
    pub private_dirty: Option<u64>,
    /// Linux resident anonymous, file and shared memory pages.
    pub rss_anon: Option<u64>,
    pub rss_file: Option<u64>,
    pub rss_shmem: Option<u64>,
    /// The process's peak: macOS lifetime maximum footprint, Linux `VmHWM`.
    pub peak: Option<u64>,
    pub user_time: Option<Duration>,
    pub system_time: Option<Duration>,
}

impl ProcessSample {
    /// The bytes a memory budget counts: macOS physical footprint, Linux PSS.
    pub fn gated(&self) -> Option<u64> {
        self.phys_footprint.or(self.pss)
    }

    /// User plus system time.
    pub fn cpu_time(&self) -> Option<Duration> {
        Some(self.user_time? + self.system_time?)
    }

    /// The report's view: the gated measure, resident size and the
    /// anonymous and file split.
    pub fn memory(&self) -> report::ProcessMemory {
        report::ProcessMemory {
            footprint: self.phys_footprint,
            rss: self.rss,
            pss: self.pss,
            anon: self.pss_anon.or(self.rss_anon),
            file: self.pss_file.or(self.rss_file),
        }
    }
}

/// The CPU a process used between two samples, as a percentage of one core.
pub fn cpu_percent(before: &ProcessSample, after: &ProcessSample, wall: Duration) -> Option<f64> {
    if wall.is_zero() {
        return None;
    }
    let used = after.cpu_time()?.checked_sub(before.cpu_time()?)?;
    Some(used.as_secs_f64() / wall.as_secs_f64() * 100.0)
}

/// Samples a process now.
pub fn sample(pid: u32) -> Result<ProcessSample, Error> {
    platform::sample(pid)
}

/// A process's user plus system time so far. On Linux it reads only
/// `/proc/<pid>/stat`.
pub fn cpu_time(pid: u32) -> Option<Duration> {
    platform::cpu_time(pid)
}

/// A process's command name, never its arguments.
pub fn command_name(pid: u32) -> Option<String> {
    platform::command_name(pid)
}

/// The processes whose parent is `pid`.
pub fn children(pid: u32) -> Vec<u32> {
    platform::children(pid)
}

/// Every process this one can see, by ID.
pub fn processes() -> Vec<u32> {
    platform::processes()
}

/// Every process below `pid`, parents before their children.
pub fn descendants(pid: u32) -> Vec<u32> {
    platform::below(&[pid])
}

/// `roots` and every process below them, each once, sorted. A root inside
/// another root's subtree is walked once.
pub fn tree(roots: &[u32]) -> Vec<u32> {
    let mut pids = roots.to_vec();
    pids.extend(platform::below(roots));
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// The processes below `roots`, none of the roots, each once, parents
/// before their children. `children` is asked once per process visited.
pub fn walk(roots: &[u32], mut children: impl FnMut(u32) -> Vec<u32>) -> Vec<u32> {
    let mut seen = HashSet::new();
    let mut queue: VecDeque<u32> = roots
        .iter()
        .copied()
        .filter(|root| seen.insert(*root))
        .collect();
    let mut found = Vec::new();
    while let Some(parent) = queue.pop_front() {
        for child in children(parent) {
            if seen.insert(child) {
                found.push(child);
                queue.push_back(child);
            }
        }
    }
    found
}

/// What a process takes, by command name: its gated bytes, or its resident
/// size where the gated measure is not readable, or 0.
pub fn footprint(pid: u32) -> report::ProcessFootprint {
    let bytes = sample(pid)
        .ok()
        .and_then(|sample| sample.gated().or(sample.rss))
        .unwrap_or(0);
    report::ProcessFootprint {
        command: command_name(pid).unwrap_or_else(|| "?".into()),
        footprint: bytes,
    }
}

/// The daemon's descendants, which budgets exclude and reports list.
pub fn excluded(daemon: u32) -> Vec<report::ProcessFootprint> {
    descendants(daemon).into_iter().map(footprint).collect()
}

fn gone(pid: u32) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("process {pid} cannot be read"),
    ))
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    const PROC: &str = "/proc";

    pub(super) fn sample(pid: u32) -> Result<ProcessSample, Error> {
        read_procfs(
            Path::new(PROC),
            pid,
            rustix::param::clock_ticks_per_second(),
        )
    }

    pub(super) fn cpu_time(pid: u32) -> Option<Duration> {
        procfs_cpu_time(
            Path::new(PROC),
            pid,
            rustix::param::clock_ticks_per_second(),
        )
    }

    pub(super) fn command_name(pid: u32) -> Option<String> {
        procfs_command_name(Path::new(PROC), pid)
    }

    pub(super) fn children(pid: u32) -> Vec<u32> {
        let root = Path::new(PROC);
        match has_children_files(root, &[pid]) {
            Some(true) => procfs_task_children(root, pid),
            Some(false) => procfs_children(root, pid),
            None => Vec::new(),
        }
    }

    pub(super) fn below(roots: &[u32]) -> Vec<u32> {
        procfs_below(Path::new(PROC), roots)
    }

    pub(super) fn processes() -> Vec<u32> {
        procfs_processes(Path::new(PROC))
            .into_iter()
            .map(|(pid, _)| pid)
            .collect()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use libproc::{
        libproc::pid_rusage::{RUsageInfoV4, pidrusage},
        processes::{ProcFilter, pids_by_type},
    };
    use std::sync::OnceLock;

    /// `hw.tbfrequency`: Mach ticks per second (24 MHz on Apple silicon,
    /// 10^9 on Intel, whose ticks are nanoseconds).
    fn timebase() -> Option<u64> {
        static FREQUENCY: OnceLock<Option<u64>> = OnceLock::new();
        *FREQUENCY.get_or_init(|| crate::hostinfo::sysctl_number("hw.tbfrequency"))
    }

    pub(super) fn sample(pid: u32) -> Result<ProcessSample, Error> {
        let raw = i32::try_from(pid).map_err(|_| gone(pid))?;
        let usage = pidrusage::<RUsageInfoV4>(raw).map_err(|_| gone(pid))?;
        let time = |ticks: u64| mach_ticks(ticks, timebase()?);
        Ok(ProcessSample {
            pid,
            phys_footprint: Some(usage.ri_phys_footprint),
            rss: Some(usage.ri_resident_size),
            peak: Some(usage.ri_lifetime_max_phys_footprint),
            user_time: time(usage.ri_user_time),
            system_time: time(usage.ri_system_time),
            ..ProcessSample::default()
        })
    }

    pub(super) fn cpu_time(pid: u32) -> Option<Duration> {
        sample(pid).ok()?.cpu_time()
    }

    pub(super) fn command_name(pid: u32) -> Option<String> {
        let name = libproc::proc_pid::name(i32::try_from(pid).ok()?).ok()?;
        (!name.is_empty()).then_some(name)
    }

    pub(super) fn below(roots: &[u32]) -> Vec<u32> {
        walk(roots, children)
    }

    pub(super) fn children(pid: u32) -> Vec<u32> {
        let mut children: Vec<u32> = pids_by_type(ProcFilter::ByParentProcess { ppid: pid })
            .unwrap_or_default()
            .into_iter()
            .filter(|child| *child != 0 && *child != pid)
            .collect();
        children.sort_unstable();
        children.dedup();
        children
    }

    pub(super) fn processes() -> Vec<u32> {
        let mut processes: Vec<u32> = pids_by_type(ProcFilter::All)
            .unwrap_or_default()
            .into_iter()
            .filter(|pid| *pid != 0)
            .collect();
        processes.sort_unstable();
        processes.dedup();
        processes
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;

    pub(super) fn sample(pid: u32) -> Result<ProcessSample, Error> {
        Err(gone(pid))
    }

    pub(super) fn cpu_time(_: u32) -> Option<Duration> {
        None
    }

    pub(super) fn command_name(_: u32) -> Option<String> {
        None
    }

    pub(super) fn children(_: u32) -> Vec<u32> {
        Vec::new()
    }

    pub(super) fn below(_: &[u32]) -> Vec<u32> {
        Vec::new()
    }

    pub(super) fn processes() -> Vec<u32> {
        Vec::new()
    }
}

/// Mach ticks as a duration: ticks × 10^9 / `frequency`.
pub fn mach_ticks(ticks: u64, frequency: u64) -> Option<Duration> {
    let nanos = u128::from(ticks) * 1_000_000_000 / u128::from(frequency.max(1));
    (frequency > 0).then(|| Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX)))
}

/// Reads one process from a `/proc` directory. `smaps_rollup` is optional
/// (another user's process, or a kernel before 4.14); `status` and `stat`
/// are not.
pub fn read_procfs(root: &Path, pid: u32, ticks_per_second: u64) -> Result<ProcessSample, Error> {
    let directory = root.join(pid.to_string());
    let status = fs::read_to_string(directory.join("status")).map_err(|_| gone(pid))?;
    let stat = fs::read_to_string(directory.join("stat")).map_err(|_| gone(pid))?;
    let status = parse_status(&status);
    let stat = parse_stat(&stat).ok_or_else(|| gone(pid))?;
    let rollup = fs::read_to_string(directory.join("smaps_rollup"))
        .ok()
        .map(|text| parse_smaps_rollup(&text))
        .unwrap_or_default();
    let ticks = |count: u64| clock_ticks(count, ticks_per_second);
    Ok(ProcessSample {
        pid,
        phys_footprint: None,
        rss: rollup.rss.or(status.vm_rss),
        pss: rollup.pss,
        pss_anon: rollup.pss_anon,
        pss_file: rollup.pss_file,
        pss_shmem: rollup.pss_shmem,
        private_dirty: rollup.private_dirty,
        rss_anon: status.rss_anon,
        rss_file: status.rss_file,
        rss_shmem: status.rss_shmem,
        peak: status.vm_hwm,
        user_time: ticks(stat.utime),
        system_time: ticks(stat.stime),
    })
}

/// Clock ticks as a duration.
fn clock_ticks(count: u64, ticks_per_second: u64) -> Option<Duration> {
    (ticks_per_second > 0).then(|| {
        Duration::from_nanos(
            u64::try_from(u128::from(count) * 1_000_000_000 / u128::from(ticks_per_second))
                .unwrap_or(u64::MAX),
        )
    })
}

/// A process's user plus system time from a `/proc` directory, read from
/// its `stat` alone.
pub fn procfs_cpu_time(root: &Path, pid: u32, ticks_per_second: u64) -> Option<Duration> {
    let stat = fs::read_to_string(root.join(pid.to_string()).join("stat")).ok()?;
    let stat = parse_stat(&stat)?;
    clock_ticks(stat.utime.saturating_add(stat.stime), ticks_per_second)
}

/// A process's command name from a `/proc` directory.
pub fn procfs_command_name(root: &Path, pid: u32) -> Option<String> {
    let stat = fs::read_to_string(root.join(pid.to_string()).join("stat")).ok()?;
    Some(parse_stat(&stat)?.command)
}

/// Every process in a `/proc` directory, with its parent and command name.
pub fn procfs_processes(root: &Path) -> Vec<(u32, ProcStat)> {
    let mut processes: Vec<(u32, ProcStat)> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
            Some((pid, parse_stat(&stat)?))
        })
        .collect();
    processes.sort_by_key(|(pid, _)| *pid);
    processes
}

/// The children of `pid` in a `/proc` directory, from every process's
/// `stat`.
pub fn procfs_children(root: &Path, pid: u32) -> Vec<u32> {
    procfs_processes(root)
        .into_iter()
        .filter(|(_, stat)| stat.parent == pid)
        .map(|(child, _)| child)
        .collect()
}

/// The children of `pid` in a `/proc` directory, from its threads'
/// `task/<tid>/children` files: a child is listed under the thread that
/// started it. Sorted.
pub fn procfs_task_children(root: &Path, pid: u32) -> Vec<u32> {
    let tasks = fs::read_dir(root.join(pid.to_string()).join("task"));
    let mut children: Vec<u32> = tasks
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|task| fs::read_to_string(task.path().join("children")).ok())
        .flat_map(|text| {
            text.split_whitespace()
                .filter_map(|child| child.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect();
    children.sort_unstable();
    children.dedup();
    children
}

/// Whether the kernel lists children in `task/<tid>/children` (built with
/// `CONFIG_PROC_CHILDREN`), judged by the main thread of the first of
/// `pids` that exists; `None` when none does.
fn has_children_files(root: &Path, pids: &[u32]) -> Option<bool> {
    pids.iter().find_map(|pid| {
        let process = root.join(pid.to_string());
        process
            .is_dir()
            .then(|| process.join(format!("task/{pid}/children")).is_file())
    })
}

/// The processes below `roots` in a `/proc` directory, as [`walk`] gives
/// them. It reads the `children` files of the processes it visits, or, on a
/// kernel without them, every process's `stat` once.
pub fn procfs_below(root: &Path, roots: &[u32]) -> Vec<u32> {
    match has_children_files(root, roots) {
        Some(true) => walk(roots, |pid| procfs_task_children(root, pid)),
        Some(false) => {
            let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
            for (pid, stat) in procfs_processes(root) {
                children.entry(stat.parent).or_default().push(pid);
            }
            walk(roots, |pid| children.remove(&pid).unwrap_or_default())
        }
        None => Vec::new(),
    }
}

/// `/proc/<pid>/smaps_rollup`, in bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SmapsRollup {
    pub rss: Option<u64>,
    pub pss: Option<u64>,
    pub pss_anon: Option<u64>,
    pub pss_file: Option<u64>,
    pub pss_shmem: Option<u64>,
    pub private_dirty: Option<u64>,
}

/// The `<value> kB` of a `Name: value kB` line, in bytes.
fn kib_field(line: &str, name: &str) -> Option<u64> {
    let rest = line.strip_prefix(name)?.strip_prefix(':')?;
    let mut fields = rest.split_whitespace();
    let value: u64 = fields.next()?.parse().ok()?;
    match fields.next() {
        Some("kB") | None => value.checked_mul(1024),
        Some(_) => None,
    }
}

pub fn parse_smaps_rollup(text: &str) -> SmapsRollup {
    let mut rollup = SmapsRollup::default();
    for line in text.lines() {
        let fields: [(&str, &mut Option<u64>); 6] = [
            ("Rss", &mut rollup.rss),
            ("Pss", &mut rollup.pss),
            ("Pss_Anon", &mut rollup.pss_anon),
            ("Pss_File", &mut rollup.pss_file),
            ("Pss_Shmem", &mut rollup.pss_shmem),
            ("Private_Dirty", &mut rollup.private_dirty),
        ];
        for (name, slot) in fields {
            if let Some(bytes) = kib_field(line, name) {
                *slot = Some(bytes);
            }
        }
    }
    rollup
}

/// The memory lines of `/proc/<pid>/status`, in bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcStatus {
    pub vm_rss: Option<u64>,
    pub vm_hwm: Option<u64>,
    pub rss_anon: Option<u64>,
    pub rss_file: Option<u64>,
    pub rss_shmem: Option<u64>,
}

pub fn parse_status(text: &str) -> ProcStatus {
    let mut status = ProcStatus::default();
    for line in text.lines() {
        let fields: [(&str, &mut Option<u64>); 5] = [
            ("VmRSS", &mut status.vm_rss),
            ("VmHWM", &mut status.vm_hwm),
            ("RssAnon", &mut status.rss_anon),
            ("RssFile", &mut status.rss_file),
            ("RssShmem", &mut status.rss_shmem),
        ];
        for (name, slot) in fields {
            if let Some(bytes) = kib_field(line, name) {
                *slot = Some(bytes);
            }
        }
    }
    status
}

/// The fields of `/proc/<pid>/stat` the harness reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcStat {
    /// The command name (`comm`), which may hold spaces and parentheses.
    pub command: String,
    pub parent: u32,
    /// User and system time, in clock ticks.
    pub utime: u64,
    pub stime: u64,
}

pub fn parse_stat(text: &str) -> Option<ProcStat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let command = text.get(open + 1..close)?.to_owned();
    // After the command: state (field 3), ppid (4), ..., utime (14),
    // stime (15).
    let fields: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    Some(ProcStat {
        command,
        parent: fields.get(1)?.parse().ok()?,
        utime: fields.get(11)?.parse().ok()?,
        stime: fields.get(12)?.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLLUP: &str = "\
55d0c3a9c000-7ffd4a3f6000 ---p 00000000 00:00 0                          [rollup]
Rss:               12345 kB
Pss:                8000 kB
Pss_Dirty:          6000 kB
Pss_Anon:           5000 kB
Pss_File:           2500 kB
Pss_Shmem:           500 kB
Shared_Clean:       4000 kB
Shared_Dirty:          0 kB
Private_Clean:      2000 kB
Private_Dirty:      6345 kB
Referenced:        12000 kB
Anonymous:          5000 kB
Swap:                  0 kB
SwapPss:               0 kB
";

    const STATUS: &str = "\
Name:\tquip
Umask:\t0022
State:\tS (sleeping)
Tgid:\t4242
Pid:\t4242
PPid:\t1
VmPeak:\t  300000 kB
VmSize:\t  290000 kB
VmHWM:\t   20000 kB
VmRSS:\t   12345 kB
RssAnon:\t    5000 kB
RssFile:\t    6845 kB
RssShmem:\t     500 kB
Threads:\t9
";

    fn stat(pid: u32, command: &str, parent: u32, utime: u64, stime: u64) -> String {
        format!(
            "{pid} ({command}) S {parent} {pid} {pid} 0 -1 4194560 1234 0 0 0 {utime} {stime} 0 0 20 0 9 0 12345 297000000 3086 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0\n"
        )
    }

    #[test]
    fn linux_files_parse_into_bytes_and_ticks() {
        assert_eq!(
            parse_smaps_rollup(ROLLUP),
            SmapsRollup {
                rss: Some(12_345 * 1024),
                pss: Some(8_000 * 1024),
                pss_anon: Some(5_000 * 1024),
                pss_file: Some(2_500 * 1024),
                pss_shmem: Some(500 * 1024),
                private_dirty: Some(6_345 * 1024),
            }
        );
        // An older kernel's rollup has no Pss_Anon/File/Shmem lines.
        let old = parse_smaps_rollup("Rss: 10 kB\nPss: 4 kB\n");
        assert_eq!((old.pss, old.pss_anon), (Some(4096), None));
        assert_eq!(
            parse_status(STATUS),
            ProcStatus {
                vm_rss: Some(12_345 * 1024),
                vm_hwm: Some(20_000 * 1024),
                rss_anon: Some(5_000 * 1024),
                rss_file: Some(6_845 * 1024),
                rss_shmem: Some(500 * 1024),
            }
        );
        // `VmRSSx` is not `VmRSS`.
        assert_eq!(parse_status("VmRSSx: 5 kB\n").vm_rss, None);
        assert_eq!(
            parse_stat(&stat(4242, "quip (worker) 2", 77, 250, 75)),
            Some(ProcStat {
                command: "quip (worker) 2".into(),
                parent: 77,
                utime: 250,
                stime: 75,
            })
        );
        assert_eq!(parse_stat("4242 (quip"), None);
        assert_eq!(parse_stat("4242 (quip) S 1"), None);
    }

    /// A `/proc` directory with captured files, from a kernel without
    /// `task/<tid>/children` files.
    fn procfs() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let process = |pid: u32, command: &str, parent: u32, rollup: bool| {
            let directory = root.path().join(pid.to_string());
            fs::create_dir_all(directory.join("task").join(pid.to_string())).unwrap();
            fs::write(directory.join("status"), STATUS).unwrap();
            fs::write(directory.join("stat"), stat(pid, command, parent, 250, 75)).unwrap();
            if rollup {
                fs::write(directory.join("smaps_rollup"), ROLLUP).unwrap();
            }
        };
        process(1, "init", 0, true);
        process(4242, "quip", 1, true);
        process(4300, "llama-server", 4242, false);
        process(4301, "sh", 4242, true);
        process(4400, "node", 4301, true);
        fs::create_dir(root.path().join("self")).unwrap();
        fs::write(root.path().join("uptime"), "1.0 1.0\n").unwrap();
        root
    }

    /// [`procfs`] from a kernel with `children` files. Process 4242's
    /// second thread started 4301. Process 5000 names 4242 as its parent
    /// but is in no `children` file, so a walk that finds it read every
    /// process's `stat` instead.
    fn procfs_with_children_files() -> tempfile::TempDir {
        let root = procfs();
        let children = |pid: u32, tid: u32, children: &str| {
            let task = root.path().join(format!("{pid}/task/{tid}"));
            fs::create_dir_all(&task).unwrap();
            fs::write(task.join("children"), children).unwrap();
        };
        children(1, 1, "4242 ");
        children(4242, 4242, "4300 ");
        children(4242, 4250, "4301 ");
        children(4300, 4300, "");
        children(4301, 4301, "4400 ");
        children(4400, 4400, "");
        stray(root.path());
        root
    }

    fn stray(root: &Path) {
        let stray = root.join("5000");
        fs::create_dir_all(stray.join("task/5000")).unwrap();
        fs::write(stray.join("stat"), stat(5000, "stray", 4242, 1, 1)).unwrap();
    }

    #[test]
    fn trees_are_walked_once_through_children_files_or_one_pass_over_stat() {
        let scanned = procfs();
        stray(scanned.path());
        for (root, below) in [
            (scanned, vec![4300, 4301, 5000, 4400]),
            (procfs_with_children_files(), vec![4300, 4301, 4400]),
        ] {
            let root = root.path();
            // Parents before their children.
            assert_eq!(procfs_below(root, &[4242]), below);
            // A root inside another root's subtree is walked once and not
            // listed below them.
            let mut overlapping = procfs_below(root, &[4301, 4242, 4242]);
            overlapping.sort_unstable();
            let mut expected: Vec<u32> = below.into_iter().filter(|pid| *pid != 4301).collect();
            expected.sort_unstable();
            assert_eq!(overlapping, expected);
            assert_eq!(procfs_below(root, &[4400]), [] as [u32; 0]);
            assert_eq!(procfs_below(root, &[9999]), [] as [u32; 0]);
            assert_eq!(procfs_below(root, &[9999, 4301]), [4400]);
        }
        let root = procfs_with_children_files();
        assert_eq!(procfs_task_children(root.path(), 4242), [4300, 4301]);
        assert_eq!(procfs_task_children(root.path(), 9999), [] as [u32; 0]);
        assert_eq!(
            procfs_cpu_time(root.path(), 4242, 100),
            Some(Duration::from_millis(3_250))
        );
        // Only `stat` is read: process 5000 has no `status`.
        assert_eq!(
            procfs_cpu_time(root.path(), 5000, 100),
            Some(Duration::from_millis(20))
        );
        assert_eq!(procfs_cpu_time(root.path(), 9999, 100), None);
        assert_eq!(procfs_cpu_time(root.path(), 4242, 0), None);
    }

    #[test]
    fn a_walk_asks_each_process_for_its_children_once() {
        // 1 -> 2 -> 3, 1 -> 4, and 3 lists 1 again.
        let tree: HashMap<u32, Vec<u32>> =
            HashMap::from([(1, vec![2, 4]), (2, vec![3]), (3, vec![1]), (4, vec![])]);
        let mut asked = Vec::new();
        let below = walk(&[2, 1, 2], |pid| {
            asked.push(pid);
            tree.get(&pid).cloned().unwrap_or_default()
        });
        assert_eq!(below, [3, 4]);
        asked.sort_unstable();
        assert_eq!(asked, [1, 2, 3, 4]);
        assert_eq!(walk(&[], |_| vec![1]), [] as [u32; 0]);
    }

    #[test]
    fn procfs_samples_processes_and_finds_children() {
        let root = procfs();
        let sample = read_procfs(root.path(), 4242, 100).unwrap();
        assert_eq!(sample.gated(), Some(8_000 * 1024));
        assert_eq!(sample.rss, Some(12_345 * 1024));
        assert_eq!(sample.peak, Some(20_000 * 1024));
        assert_eq!(sample.private_dirty, Some(6_345 * 1024));
        assert_eq!(sample.user_time, Some(Duration::from_millis(2_500)));
        assert_eq!(sample.system_time, Some(Duration::from_millis(750)));
        assert_eq!(sample.cpu_time(), Some(Duration::from_millis(3_250)));
        assert_eq!(
            sample.memory(),
            report::ProcessMemory {
                footprint: None,
                rss: Some(12_345 * 1024),
                pss: Some(8_000 * 1024),
                anon: Some(5_000 * 1024),
                file: Some(2_500 * 1024),
            }
        );
        // Without a readable rollup: no PSS, and resident size and the split
        // come from status.
        let unreadable = read_procfs(root.path(), 4300, 100).unwrap();
        assert_eq!(unreadable.gated(), None);
        assert_eq!(unreadable.rss, Some(12_345 * 1024));
        assert_eq!(unreadable.memory().anon, Some(5_000 * 1024));
        assert_eq!(unreadable.memory().file, Some(6_845 * 1024));
        assert!(read_procfs(root.path(), 9999, 100).is_err());

        assert_eq!(procfs_children(root.path(), 4242), [4300, 4301]);
        assert_eq!(procfs_children(root.path(), 4301), [4400]);
        assert_eq!(
            procfs_command_name(root.path(), 4300).as_deref(),
            Some("llama-server")
        );
        let processes: Vec<u32> = procfs_processes(root.path())
            .into_iter()
            .map(|(pid, _)| pid)
            .collect();
        assert_eq!(processes, [1, 4242, 4300, 4301, 4400]);
    }

    #[test]
    fn cpu_percent_is_cpu_time_over_wall_time() {
        let at = |user: u64, system: u64| ProcessSample {
            user_time: Some(Duration::from_millis(user)),
            system_time: Some(Duration::from_millis(system)),
            ..ProcessSample::default()
        };
        let wall = Duration::from_secs(2);
        assert_eq!(cpu_percent(&at(100, 50), &at(300, 150), wall), Some(15.0));
        assert_eq!(cpu_percent(&at(100, 50), &at(100, 50), wall), Some(0.0));
        assert_eq!(cpu_percent(&at(300, 0), &at(100, 0), wall), None);
        assert_eq!(cpu_percent(&at(0, 0), &at(1, 0), Duration::ZERO), None);
        assert_eq!(
            cpu_percent(&ProcessSample::default(), &at(1, 0), wall),
            None
        );
    }

    #[test]
    fn a_busy_child_uses_no_more_cpu_than_its_lifetime() {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return;
        }
        let spawned = std::time::Instant::now();
        let mut busy = std::process::Command::new("yes")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(400));
        let used = cpu_time(busy.id());
        let sampled = sample(busy.id()).ok().and_then(|sample| sample.cpu_time());
        let lifetime = spawned.elapsed();
        let _ = busy.kill();
        let _ = busy.wait();
        // One thread cannot use more CPU time than it has existed. Mach
        // ticks read as nanoseconds, or nanoseconds as ticks, are off by a
        // factor of 41 or more on Apple silicon.
        let used = used.unwrap();
        assert!(
            used > Duration::ZERO && used <= lifetime + Duration::from_millis(20),
            "{used:?} in {lifetime:?}"
        );
        assert!(sampled >= Some(used), "{sampled:?} {used:?}");
    }

    #[test]
    fn mach_ticks_convert_with_the_timebase() {
        // Apple silicon: 24 MHz.
        assert_eq!(
            mach_ticks(36_000_000, 24_000_000),
            Some(Duration::from_millis(1_500))
        );
        assert_eq!(mach_ticks(1, 24_000_000), Some(Duration::from_nanos(41)));
        // Intel: ticks are nanoseconds.
        assert_eq!(
            mach_ticks(2_500, 1_000_000_000),
            Some(Duration::from_nanos(2_500))
        );
        assert_eq!(mach_ticks(5, 0), None);
        assert_eq!(
            mach_ticks(u64::MAX, 1),
            Some(Duration::from_nanos(u64::MAX))
        );
    }

    /// Measures this test process and a child it starts, on the platforms
    /// that report them.
    #[test]
    fn this_process_and_its_children_are_measured() {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return;
        }
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = std::process::id();
        let before = sample(pid).unwrap();
        let mut spin = 0u64;
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_millis(200) {
            spin = spin.wrapping_add(std::hint::black_box(1));
        }
        std::hint::black_box(spin);
        let after = sample(pid).unwrap();
        let found = children(pid);
        let listed = processes();
        let name = command_name(child.id());
        let excluded = excluded(pid);
        let _ = child.kill();
        let _ = child.wait();
        assert!(after.gated().is_some_and(|bytes| bytes > 0), "{after:?}");
        assert!(after.rss.is_some_and(|bytes| bytes > 0), "{after:?}");
        assert!(after.peak.is_some_and(|bytes| bytes > 0), "{after:?}");
        assert!(after.cpu_time() > before.cpu_time(), "{before:?} {after:?}");
        let share = cpu_percent(&before, &after, started.elapsed()).unwrap();
        assert!(share > 10.0, "{share}");
        assert!(found.contains(&child.id()), "{found:?}");
        assert!(listed.contains(&pid) && listed.contains(&child.id()));
        assert_eq!(name.as_deref(), Some("sleep"));
        assert!(
            excluded
                .iter()
                .any(|process| process.command == "sleep" && process.footprint > 0),
            "{excluded:?}"
        );
        assert!(sample(u32::MAX - 1).is_err());
    }
}
