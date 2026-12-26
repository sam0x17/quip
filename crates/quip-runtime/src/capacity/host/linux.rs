//! Linux host facts from `/proc` and `/sys/fs/cgroup`, and page-cache
//! residency from `fincore`.
//!
//! The parsers run on every platform so their tests do; only the readers
//! need Linux files. A [`LinuxRoot`] can point at a fake tree.

use super::command;
use std::{
    io,
    path::{Path, PathBuf},
};

/// The fixed `fincore` path (util-linux), so `PATH` cannot redirect it.
pub const FINCORE: &str = "/usr/bin/fincore";
/// How long to wait for the NVIDIA driver to initialize a GPU whose
/// information file has no UUID yet.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const DEVICE_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Where the `/proc` and cgroup v2 trees are: the system's, or a fake one
/// under a test directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxRoot {
    proc: PathBuf,
    cgroup: PathBuf,
}

/// The hardware facts Linux reports, read the same way in every process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinuxFacts {
    /// `MemTotal` from `/proc/meminfo`.
    pub memory_total_kib: Option<u64>,
    /// The first `model name` in `/proc/cpuinfo`.
    pub cpu: Option<String>,
    /// Each GPU the NVIDIA kernel module lists.
    pub gpus: Vec<KernelGpu>,
    /// The NVIDIA kernel module version from `/proc/driver/nvidia/version`.
    pub driver: Option<String>,
}

/// A GPU as the NVIDIA kernel module lists it under
/// `/proc/driver/nvidia/gpus/*/information`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelGpu {
    /// Such as `NVIDIA GeForce RTX 4090`.
    pub model: String,
    /// Absent until the driver has initialized the GPU.
    pub uuid: Option<String>,
}

impl LinuxRoot {
    /// Use the same process tree that the router checked at placement.
    pub(crate) fn with_proc(proc: PathBuf) -> Self {
        Self {
            proc,
            ..Self::system()
        }
    }

    /// `/proc` and `/sys/fs/cgroup`.
    pub fn system() -> Self {
        Self {
            proc: "/proc".into(),
            cgroup: "/sys/fs/cgroup".into(),
        }
    }

    /// `root/proc` and `root/sys/fs/cgroup`, for tests.
    pub fn at(root: &Path) -> Self {
        Self {
            proc: root.join("proc"),
            cgroup: root.join("sys/fs/cgroup"),
        }
    }

    /// The hardware facts. Unreadable sources are left out. A GPU listed
    /// without a UUID is opened so the driver records it (see
    /// [`LinuxRoot::facts_with`]), at most once per process.
    pub fn facts(&self) -> LinuxFacts {
        #[cfg(target_os = "linux")]
        let open = open_nvidia_device_once;
        #[cfg(not(target_os = "linux"))]
        let open = |_: u32| false;
        self.facts_with(open)
    }

    /// The hardware facts, with `open` opening `/dev/nvidia<minor>`.
    ///
    /// The NVIDIA driver prints a GPU's `GPU UUID:` line only after it has
    /// initialized the GPU, which the first open of its device file does,
    /// and keeps it until the module is unloaded. Without a persistence
    /// daemon, a process that read the file before anything opened the GPU
    /// would otherwise see different facts from one that read it later. So a
    /// GPU listed without a UUID is opened once, as `nvidia-smi` would open
    /// it, and its file is read again.
    pub fn facts_with(&self, open: impl Fn(u32) -> bool) -> LinuxFacts {
        let read = |path: &str| std::fs::read_to_string(self.proc.join(path)).ok();
        let gpus = gpu_information(&self.proc.join("driver/nvidia/gpus"), open)
            .iter()
            .filter_map(|info| {
                Some(KernelGpu {
                    model: information_field(info, "Model")?,
                    uuid: gpu_uuid(info),
                })
            })
            .collect();
        LinuxFacts {
            memory_total_kib: read("meminfo").and_then(|text| MemInfo::parse(&text).total_kib),
            cpu: read("cpuinfo").and_then(|text| cpu_model(&text)),
            gpus,
            driver: read("driver/nvidia/version").and_then(|text| driver_version(&text)),
        }
    }

    pub fn meminfo(&self) -> io::Result<MemInfo> {
        Ok(MemInfo::parse(&self.read("meminfo")?))
    }

    /// `/proc/pressure/<resource>`. Fails on kernels without pressure stall
    /// information.
    pub fn pressure(&self, resource: PressureResource) -> io::Result<Pressure> {
        Pressure::parse(&self.read(&format!("pressure/{}", resource.name()))?)
            .ok_or_else(|| unparsable("pressure"))
    }

    pub fn vmstat(&self) -> io::Result<VmStat> {
        VmStat::parse(&self.read("vmstat")?).ok_or_else(|| unparsable("vmstat"))
    }

    /// `/proc/<pid>/io`, readable for the user's own processes.
    pub fn process_io(&self, pid: u32) -> io::Result<ProcessIo> {
        ProcessIo::parse(&self.read(&format!("{pid}/io"))?).ok_or_else(|| unparsable("io"))
    }

    /// The state, process group and start time in `/proc/<pid>/stat`.
    pub fn process_stat(&self, pid: u32) -> io::Result<ProcessStat> {
        ProcessStat::parse(&self.read(&format!("{pid}/stat"))?).ok_or_else(|| unparsable("stat"))
    }

    /// Only attribute counters to the worker if its identity is still
    /// current after reading the separate files under `/proc/<pid>`.
    pub(crate) fn read_live_process<T>(
        &self,
        pid: u32,
        start: u64,
        read: impl FnOnce() -> T,
    ) -> Option<T> {
        let current = || {
            self.process_stat(pid)
                .is_ok_and(|stat| stat.start_time == start && !stat.is_zombie())
        };
        if !current() {
            return None;
        }
        let result = read();
        current().then_some(result)
    }

    /// The resident memory in `/proc/<pid>/status`.
    pub fn process_memory(&self, pid: u32) -> io::Result<ProcessMemory> {
        Ok(ProcessMemory::parse(&self.read(&format!("{pid}/status"))?))
    }

    /// The command name in `/proc/<pid>/comm`, for local messages only: at
    /// most 16 characters, anything but printable ASCII replaced.
    pub fn process_name(&self, pid: u32) -> Option<String> {
        let name: String = self
            .read(&format!("{pid}/comm"))
            .ok()?
            .trim_end_matches('\n')
            .chars()
            .take(16)
            .map(|c| {
                if c.is_ascii_graphic() || c == ' ' {
                    c
                } else {
                    '?'
                }
            })
            .collect();
        (!name.is_empty()).then_some(name)
    }

    /// The cgroup v2 memory limits of process `pid`. Each process reads its
    /// own: a terminal's `quip doctor` and the service's daemon sit in
    /// different cgroups, so these limits are budget inputs and never host
    /// facts.
    pub fn cgroup_memory(&self, pid: u32) -> io::Result<CgroupMemory> {
        let path = cgroup_path(&self.read(&format!("{pid}/cgroup"))?)
            .ok_or_else(|| unparsable("cgroup"))?;
        Ok(CgroupMemory::read(&self.cgroup, &path))
    }

    /// The bytes another allocation by `pid` can use without crossing a
    /// visible cgroup v2 memory.max or memory.high. Charge each limit its
    /// own group's usage, including siblings. Do not credit swap or cache.
    pub(crate) fn cgroup_headroom(&self, pid: u32) -> io::Result<CgroupLimit> {
        let membership = self.read(&format!("{pid}/cgroup"))?;
        // On a hybrid host a v2 membership can coexist with a v1 memory
        // controller. An empty v2 tree then says nothing about the cap.
        let mut unified = false;
        for line in membership.lines() {
            let (id, rest) = line.split_once(':').ok_or_else(|| unparsable("cgroup"))?;
            let (controllers, path) = rest.split_once(':').ok_or_else(|| unparsable("cgroup"))?;
            if !path.starts_with('/') {
                return Err(unparsable("cgroup"));
            }
            match id.parse::<u32>() {
                Ok(0) if id == "0" && controllers.is_empty() && !unified => unified = true,
                Ok(1..) if !controllers.is_empty() => {
                    if controllers.split(',').any(|name| name == "memory") {
                        return Err(io::ErrorKind::Unsupported.into());
                    }
                }
                _ => return Err(unparsable("cgroup")),
            }
        }
        if !unified && !membership.is_empty() {
            return Ok(CgroupLimit::Unlimited);
        }
        let path = cgroup_path(&membership).ok_or_else(|| unparsable("cgroup"))?;
        let mut room = CgroupLimit::Unlimited;
        for directory in cgroup_levels(&self.cgroup, &path) {
            let limit = |name: &str| match std::fs::read_to_string(directory.join(name)) {
                Ok(text) => CgroupLimit::parse(&text)
                    .map(Some)
                    .ok_or_else(|| unparsable(name)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            };
            let current = directory.join("memory.current");
            let cap = match (limit("memory.max")?, limit("memory.high")?) {
                (Some(max), Some(high)) => max.min(high),
                // The host root and groups without a memory controller have
                // no counters. A missing group or partial set is ambiguous.
                (None, None) if directory.is_dir() && !current.try_exists()? => continue,
                _ => return Err(unparsable("cgroup memory limits")),
            };
            if let CgroupLimit::Bytes(bytes) = cap {
                let used = std::fs::read_to_string(current)?
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| unparsable("memory.current"))?;
                room = room.min(CgroupLimit::Bytes(bytes.saturating_sub(used)));
            }
        }
        Ok(room)
    }

    fn read(&self, path: &str) -> io::Result<String> {
        std::fs::read_to_string(self.proc.join(path))
    }
}

fn unparsable(file: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("could not parse {file}"),
    )
}

/// Memory and swap from `/proc/meminfo`, in KiB. A field without the `kB`
/// unit counts as absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemInfo {
    pub total_kib: Option<u64>,
    pub available_kib: Option<u64>,
    pub swap_total_kib: Option<u64>,
    pub swap_free_kib: Option<u64>,
}

impl MemInfo {
    pub fn parse(text: &str) -> Self {
        let field = |name: &str| {
            let value = text.lines().find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix(':'))
            })?;
            let mut fields = value.split_whitespace();
            let kib = fields.next()?.parse().ok()?;
            (fields.next() == Some("kB") && fields.next().is_none()).then_some(kib)
        };
        Self {
            total_kib: field("MemTotal"),
            available_kib: field("MemAvailable"),
            swap_total_kib: field("SwapTotal"),
            swap_free_kib: field("SwapFree"),
        }
    }
}

/// A `/proc/pressure` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressureResource {
    Memory,
    Io,
}

impl PressureResource {
    fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Io => "io",
        }
    }
}

/// Pressure stall information for one resource.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pressure {
    /// Time some task stalled.
    pub some: PressureLine,
    /// Time every non-idle task stalled at once. Older kernels omit it for
    /// some resources.
    pub full: Option<PressureLine>,
}

/// One `some` or `full` line: stall percentages over 10, 60 and 300
/// seconds, and the total stall time in microseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PressureLine {
    pub avg10: f64,
    pub avg60: f64,
    pub avg300: f64,
    pub total_us: u64,
}

impl Pressure {
    pub fn parse(text: &str) -> Option<Self> {
        let line = |kind: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(kind)?.strip_prefix(' '))
        };
        Some(Self {
            some: PressureLine::parse(line("some")?)?,
            full: line("full").and_then(PressureLine::parse),
        })
    }
}

impl PressureLine {
    fn parse(fields: &str) -> Option<Self> {
        let mut values = [None; 4];
        for field in fields.split_whitespace() {
            let (key, value) = field.split_once('=')?;
            // Later kernels may add fields.
            if let Some(slot) = ["avg10", "avg60", "avg300", "total"]
                .iter()
                .position(|name| *name == key)
            {
                values[slot] = Some(value);
            }
        }
        let percent = |value: Option<&str>| {
            value?
                .parse::<f64>()
                .ok()
                .filter(|percent| (0.0..=100.0).contains(percent))
        };
        Some(Self {
            avg10: percent(values[0])?,
            avg60: percent(values[1])?,
            avg300: percent(values[2])?,
            total_us: values[3]?.parse().ok()?,
        })
    }
}

/// Swap-in and swap-out page counts since boot from `/proc/vmstat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmStat {
    pub pswpin: u64,
    pub pswpout: u64,
}

impl VmStat {
    pub fn parse(text: &str) -> Option<Self> {
        let field = |name: &str| {
            text.lines().find_map(|line| {
                let (key, value) = line.split_once(' ')?;
                (key == name).then(|| value.trim().parse().ok()).flatten()
            })
        };
        Some(Self {
            pswpin: field("pswpin")?,
            pswpout: field("pswpout")?,
        })
    }
}

/// I/O counters of one process from `/proc/<pid>/io`. `read_bytes` counts
/// only what came from storage, so after a load it tells a cold load from a
/// warm one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessIo {
    pub read_bytes: u64,
    /// Bytes read through any read call, including from the page cache.
    pub rchar: Option<u64>,
    pub write_bytes: Option<u64>,
}

impl ProcessIo {
    pub fn parse(text: &str) -> Option<Self> {
        let field = |name: &str| {
            text.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key.trim() == name)
                    .then(|| value.trim().parse().ok())
                    .flatten()
            })
        };
        Some(Self {
            read_bytes: field("read_bytes")?,
            rchar: field("rchar"),
            write_bytes: field("write_bytes"),
        })
    }
}

/// Fields of `/proc/<pid>/stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessStat {
    /// Such as `R`, `S`, or `Z` for a zombie.
    pub state: char,
    pub process_group: u32,
    /// Clock ticks after boot, which tells a reused PID from the process
    /// that had it.
    pub start_time: u64,
}

impl ProcessStat {
    /// Parse a stat line, whose command name may hold spaces and
    /// parentheses: fields follow the last `)`, starting with the state.
    pub fn parse(text: &str) -> Option<Self> {
        let fields: Vec<_> = text
            .get(text.rfind(')')? + 1..)?
            .split_whitespace()
            .collect();
        let mut state = fields.first()?.chars();
        let (state, rest) = (state.next()?, state.next());
        Some(Self {
            state: rest.is_none().then_some(state)?,
            process_group: fields.get(2)?.parse().ok()?,
            start_time: fields.get(19)?.parse().ok()?,
        })
    }

    /// The process has exited and only waits to be reaped.
    pub fn is_zombie(self) -> bool {
        matches!(self.state, 'Z' | 'X')
    }
}

/// Resident memory from `/proc/<pid>/status`. A field without the `kB` unit
/// counts as absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessMemory {
    /// `RssFile`: file pages mapped and resident, such as model weights
    /// llama.cpp kept in host memory.
    pub rss_file_bytes: Option<u64>,
    /// `RssAnon`: anonymous resident memory.
    pub rss_anon_bytes: Option<u64>,
}

impl ProcessMemory {
    pub fn parse(text: &str) -> Self {
        let field = |name: &str| {
            let mut values = text.lines().filter_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix(':'))
            });
            let mut fields = values.next()?.split_whitespace();
            let kib: u64 = fields.next()?.parse().ok()?;
            if values.next().is_some() || fields.next() != Some("kB") || fields.next().is_some() {
                return None;
            }
            kib.checked_mul(1024)
        };
        Self {
            rss_file_bytes: field("RssFile"),
            rss_anon_bytes: field("RssAnon"),
        }
    }

    /// File-backed and anonymous resident memory together, when both are
    /// known.
    pub fn resident_bytes(self) -> Option<u64> {
        Some(self.rss_file_bytes?.saturating_add(self.rss_anon_bytes?))
    }
}

/// A cgroup v2 memory limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CgroupLimit {
    /// `max`.
    Unlimited,
    Bytes(u64),
}

impl CgroupLimit {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "max" => Some(Self::Unlimited),
            value => value.parse().ok().map(Self::Bytes),
        }
    }

    /// The tighter of two limits.
    fn min(self, other: Self) -> Self {
        match (self, other) {
            (Self::Bytes(a), Self::Bytes(b)) => Self::Bytes(a.min(b)),
            (Self::Bytes(bytes), Self::Unlimited) | (Self::Unlimited, Self::Bytes(bytes)) => {
                Self::Bytes(bytes)
            }
            (Self::Unlimited, Self::Unlimited) => Self::Unlimited,
        }
    }
}

/// A process's cgroup v2 memory limits. Each limit is the tightest of the
/// cgroup's and its ancestors' files up to the root of the mounted tree,
/// because any of them caps the process. Inside a container's cgroup
/// namespace that root is the container's own cgroup: the process reads as
/// `/` or a path below it, and the root's files hold the container's limit.
/// Limits above a namespace's root are not visible. A limit is `None` when
/// no level has the file: the host's root cgroup, which has no limit files,
/// or a tree without the memory controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CgroupMemory {
    /// Such as `/user.slice/user-1000.slice/user@1000.service/app.slice/quip.service`.
    pub path: String,
    pub max: Option<CgroupLimit>,
    pub high: Option<CgroupLimit>,
    pub swap_max: Option<CgroupLimit>,
    /// `memory.current` of the process's own cgroup.
    pub current_bytes: Option<u64>,
}

/// Include the mount root, which can itself be limited in a container.
fn cgroup_levels(root: &Path, path: &str) -> Vec<PathBuf> {
    Path::new(path.trim_start_matches('/'))
        .ancestors()
        .map(|level| root.join(level))
        .collect()
}

impl CgroupMemory {
    fn read(root: &Path, path: &str) -> Self {
        let levels = cgroup_levels(root, path);
        let read =
            |directory: &Path, file: &str| std::fs::read_to_string(directory.join(file)).ok();
        let tightest = |file: &str| {
            levels
                .iter()
                .filter_map(|directory| CgroupLimit::parse(&read(directory, file)?))
                .reduce(CgroupLimit::min)
        };
        Self {
            path: path.to_owned(),
            max: tightest("memory.max"),
            high: tightest("memory.high"),
            swap_max: tightest("memory.swap.max"),
            current_bytes: levels
                .first()
                .and_then(|directory| read(directory, "memory.current")?.trim().parse().ok()),
        }
    }
}

/// The cgroup v2 path in `/proc/<pid>/cgroup`, from its `0::` line. Paths
/// that leave the tree are refused.
pub fn cgroup_path(text: &str) -> Option<String> {
    let path = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    (path.starts_with('/')
        && !path
            .split('/')
            .any(|component| component == ".." || component == "."))
    .then(|| path.to_owned())
}

/// Whether a file's pages are in the page cache, which decides whether a
/// load reads it from storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Residency {
    /// This many bytes of the file are cached.
    Resident(u64),
    /// Treat the load as possibly cold.
    Unknown(ResidencyUnknown),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidencyUnknown {
    /// `fincore` is not installed.
    NoTool,
    /// `fincore` failed or timed out.
    Failed,
    /// `fincore` printed something other than one byte count.
    Unparsable,
}

/// util-linux `fincore`, which reports page-cache residency with
/// `mincore(2)` without touching the file's pages. Quip cannot call
/// `mincore` itself, because the workspace forbids `unsafe` code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fincore {
    executable: PathBuf,
}

impl Fincore {
    /// `fincore` at `executable`. Production uses [`Fincore::system`].
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
        }
    }

    /// The system's `fincore` at [`FINCORE`].
    pub fn system() -> Self {
        Self::new(FINCORE)
    }

    /// How much of `file` is in the page cache. Runs with a cleared
    /// environment and a 2-second limit.
    pub fn residency(&self, file: &Path) -> Residency {
        let args = [
            Path::new("--bytes"),
            Path::new("--noheadings"),
            Path::new("--raw"),
            Path::new("--output"),
            Path::new("RES"),
            Path::new("--"),
            file,
        ];
        match command::run(&self.executable, &args) {
            Ok(output) => parse_fincore(&output)
                .map_or(Residency::Unknown(ResidencyUnknown::Unparsable), |bytes| {
                    Residency::Resident(bytes)
                }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Residency::Unknown(ResidencyUnknown::NoTool)
            }
            Err(_) => Residency::Unknown(ResidencyUnknown::Failed),
        }
    }
}

/// The resident bytes in `fincore --bytes --noheadings --raw --output RES`
/// output for one file: a single number.
pub fn parse_fincore(output: &str) -> Option<u64> {
    let mut lines = output.lines().filter(|line| !line.trim().is_empty());
    let value = lines.next()?.trim();
    (lines.next().is_none() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

/// Each GPU's `information` file under `root`, opening a GPU listed
/// without a UUID once with `open(minor)` and reading its file again.
fn gpu_information(root: &Path, open: impl Fn(u32) -> bool) -> Vec<String> {
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path().join("information");
            let info = read(&path)?;
            if gpu_uuid(&info).is_some() {
                return Some(info);
            }
            let opened = information_field(&info, "Device Minor")
                .and_then(|minor| minor.parse::<u32>().ok())
                .is_some_and(&open);
            Some(opened.then(|| read(&path)).flatten().unwrap_or(info))
        })
        .collect()
}

/// [`open_nvidia_device`], at most once per device in this process. The
/// daemon detects the facts at each engine launch. After one open the driver
/// keeps the UUID until its module is unloaded, and a driver that does not
/// answer would otherwise cost every launch the timeout and a stuck thread.
#[cfg(target_os = "linux")]
fn open_nvidia_device_once(minor: u32) -> bool {
    static ATTEMPTED: std::sync::Mutex<std::collections::BTreeSet<u32>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let first = ATTEMPTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(minor);
    first && open_nvidia_device(minor)
}

/// Open and close `/dev/nvidia<minor>`, which makes the driver initialize
/// the GPU and cache its UUID. The open runs on its own thread so a stuck
/// driver delays the facts by at most [`DEVICE_OPEN_TIMEOUT`].
#[cfg(target_os = "linux")]
fn open_nvidia_device(minor: u32) -> bool {
    let (sender, receiver) = std::sync::mpsc::channel();
    let path = format!("/dev/nvidia{minor}");
    let spawned = std::thread::Builder::new()
        .name("quip-gpu-open".into())
        .spawn(move || {
            let _ = sender.send(std::fs::File::open(path).is_ok());
        });
    spawned.is_ok() && receiver.recv_timeout(DEVICE_OPEN_TIMEOUT) == Ok(true)
}

fn cpu_model(cpuinfo: &str) -> Option<String> {
    cpuinfo.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "model name").then(|| value.trim().to_owned())
    })
}

/// A nonempty `key: value` field of a GPU's `information` file.
fn information_field(info: &str, key: &str) -> Option<String> {
    info.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim() == key)
            .then(|| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

/// The GPU's UUID, such as `GPU-0b3c56a1-8d2e-…`. Older closed drivers print
/// `GPU-????????-…` before the GPU is initialized, which counts as absent.
fn gpu_uuid(info: &str) -> Option<String> {
    information_field(info, "GPU UUID").filter(|uuid| {
        uuid.strip_prefix("GPU-").is_some_and(|hex| {
            hex.bytes().any(|byte| byte.is_ascii_hexdigit())
                && hex
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        })
    })
}

/// The kernel module version from `/proc/driver/nvidia/version`, such as
/// `NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  595.91.07  ...`.
fn driver_version(text: &str) -> Option<String> {
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("NVRM version:"))?;
    line.split_whitespace()
        .find(|word| {
            word.contains('.')
                && word
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
        .map(str::to_owned)
}

#[cfg(test)]
pub(crate) mod tests;
