//! The Linux sampler.

use super::{Sampler, Timed};
use crate::capacity::{
    host::{
        GpuInventory, LinuxRoot, NvidiaSmi,
        linux::{MemInfo, Pressure, PressureResource, VmStat},
    },
    probe::Clock,
};
use std::{sync::Arc, time::Duration};

/// Linux samples once a second, because each sample runs `nvidia-smi`
/// twice, which takes about 100 ms each time.
pub const LINUX_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// One reading of a Linux host and the GPUs a probe measures on.
#[derive(Clone, Debug, PartialEq)]
pub struct LinuxSample {
    pub at: Duration,
    /// Each GPU the probe measures on, in CUDA order, or `None` when their
    /// compute processes could not be read.
    pub gpus: Option<Vec<GpuSample>>,
    /// `/proc/meminfo`.
    pub memory: Option<MemInfo>,
    /// `/proc/pressure/memory`; `None` also on kernels without pressure
    /// stall information.
    pub pressure: Option<Pressure>,
    /// Swap-in and swap-out page counters.
    pub vmstat: Option<VmStat>,
    /// The probe's llama.cpp worker, once the sampler watches one.
    pub worker: Option<WorkerSample>,
}

impl Timed for LinuxSample {
    fn at(&self) -> Duration {
        self.at
    }
}

impl LinuxSample {
    /// `MemAvailable` in KiB.
    pub fn available_kib(&self) -> Option<u64> {
        self.memory?.available_kib
    }

    /// The GPUs of the sample, in CUDA order; none when their compute
    /// processes could not be read.
    pub fn gpu_samples(&self) -> &[GpuSample] {
        self.gpus.as_deref().unwrap_or_default()
    }

    /// The first compute process outside the probe on any of its GPUs, in
    /// CUDA order.
    pub fn foreign(&self) -> Option<&GpuProcess> {
        self.gpu_samples()
            .iter()
            .find_map(|gpu| gpu.foreign.first())
    }

    /// The free memory of every GPU together, in MiB, when each was read.
    pub fn free_mib(&self) -> Option<u64> {
        self.gpus.as_ref()?.iter().try_fold(0_u64, |total, gpu| {
            Some(total.saturating_add(gpu.free_mib?))
        })
    }

    /// The GPU memory the probe's own processes hold on every GPU together,
    /// when the driver reports all of it.
    pub fn owned_mib(&self) -> Option<u64> {
        self.gpus.as_ref()?.iter().try_fold(0_u64, |total, gpu| {
            Some(total.saturating_add(gpu.owned_mib()?))
        })
    }
}

/// How a text names a GPU of the probe: its label, such as
/// `GPU 1 (GPU-f3a81c52…)`, when the probe measures on several, and
/// `the GPU` when it measures on one.
pub fn gpu_name(label: Option<&str>) -> &str {
    label.unwrap_or("the GPU")
}

/// One GPU of the probe in one sample.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuSample {
    /// Such as `GPU 1 (GPU-f3a81c52…)` when the probe measures on several
    /// GPUs; `None` on one, which texts call `the GPU`.
    pub label: Option<String>,
    /// `memory.free`, which already leaves out the driver's reservation.
    pub free_mib: Option<u64>,
    /// `utilization.gpu`.
    pub utilization_percent: Option<u8>,
    /// Optional die temperature from the same usage query.
    pub temperature_c: Option<u16>,
    /// Compute processes in the probe router's process group.
    pub owned: Vec<GpuProcess>,
    /// Every other compute process on the GPU, including one whose process
    /// group could not be read.
    pub foreign: Vec<GpuProcess>,
}

impl GpuSample {
    /// The GPU memory the probe's own processes hold, when the driver
    /// reports all of it.
    pub fn owned_mib(&self) -> Option<u64> {
        self.owned
            .iter()
            .try_fold(0_u64, |total, process| total.checked_add(process.used_mib?))
    }
}

/// A compute process on a GPU of the probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuProcess {
    pub pid: u32,
    /// Its command name, only for local messages; `None` for the probe's
    /// own processes and for a process Quip cannot see.
    pub name: Option<String>,
    /// Its GPU memory, when the driver attributes memory to it.
    pub used_mib: Option<u64>,
    /// The label of the GPU it computes on, when the probe measures on
    /// several GPUs; `None` on one.
    pub gpu: Option<String>,
}

impl GpuProcess {
    /// How a text names the GPU it computes on.
    pub fn gpu_name(&self) -> &str {
        gpu_name(self.gpu.as_deref())
    }
}

impl std::fmt::Display for GpuProcess {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "process {}", self.pid)?;
        if let Some(name) = &self.name {
            write!(formatter, " ({name})")?;
        }
        Ok(())
    }
}

/// The probe's llama.cpp worker in one sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkerSample {
    pub pid: u32,
    /// `RssFile`: weight pages it keeps in host memory.
    pub rss_file_bytes: Option<u64>,
    /// `RssAnon`.
    pub rss_anon_bytes: Option<u64>,
    /// `read_bytes` from `/proc/<pid>/io`: what it read from storage rather
    /// than the page cache since it started.
    pub read_bytes: Option<u64>,
}

impl WorkerSample {
    /// File-backed and anonymous resident memory together.
    pub fn resident_bytes(&self) -> Option<u64> {
        Some(self.rss_file_bytes?.saturating_add(self.rss_anon_bytes?))
    }
}

/// A process the sampler was told about, known by the start time it had
/// then, so a later process with the same PID is never taken for it.
#[derive(Clone, Copy, Debug)]
struct Known {
    pid: u32,
    /// `None` when the start time could not be read then: the process had
    /// already exited, so nothing with its PID is ever taken for it.
    start_time: Option<u64>,
}

/// A GPU the sampler reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SampledGpu {
    pub uuid: String,
    /// Such as `GPU 1 (GPU-f3a81c52…)` when the probe measures on several
    /// GPUs; `None` on one.
    pub label: Option<String>,
}

/// Samples a Linux host, the GPUs a probe measures on and, once told, the
/// probe router's processes.
pub struct LinuxSampler {
    gpus: Arc<dyn GpuInventory>,
    root: LinuxRoot,
    clock: Arc<dyn Clock>,
    /// The GPUs of the probe, in CUDA order.
    watched: Vec<SampledGpu>,
    /// The probe router's process group, known by its leader.
    group: Option<Known>,
    worker: Option<Known>,
}

impl LinuxSampler {
    /// Sample GPU `gpu_uuid`, the probe's only one, through `gpus` and the
    /// `/proc` tree at `root`.
    pub fn new(
        gpus: Arc<dyn GpuInventory>,
        root: LinuxRoot,
        clock: Arc<dyn Clock>,
        gpu_uuid: impl Into<String>,
    ) -> Self {
        Self::watching(
            gpus,
            root,
            clock,
            vec![SampledGpu {
                uuid: gpu_uuid.into(),
                label: None,
            }],
        )
    }

    /// Sample each of `watched`, the probe's GPUs in CUDA order, through
    /// `gpus` and the `/proc` tree at `root`. One query of each kind reads
    /// them all.
    pub fn watching(
        gpus: Arc<dyn GpuInventory>,
        root: LinuxRoot,
        clock: Arc<dyn Clock>,
        watched: Vec<SampledGpu>,
    ) -> Self {
        Self {
            gpus,
            root,
            clock,
            watched,
            group: None,
            worker: None,
        }
    }

    /// This host's GPUs `watched` through the system's `nvidia-smi`.
    pub fn system(watched: Vec<SampledGpu>, clock: Arc<dyn Clock>) -> Self {
        Self::watching(
            Arc::new(NvidiaSmi::system()),
            LinuxRoot::system(),
            clock,
            watched,
        )
    }

    /// The UUIDs of the GPUs it samples, in CUDA order.
    pub fn gpu_uuids(&self) -> Vec<&str> {
        self.watched.iter().map(|gpu| gpu.uuid.as_str()).collect()
    }

    /// Count compute processes in process group `group` as the probe's own:
    /// the probe router leads its group, which its measure child and worker
    /// join. The leader's start time is noted now, and the group stops
    /// being the probe's once a process with another start time holds the
    /// leader's PID, or at once if the leader had already exited. With no
    /// group, every compute process is foreign.
    pub fn own_group(&mut self, group: Option<u32>) {
        self.group = group.map(|pid| self.known(pid));
    }

    /// Read worker `pid`'s resident memory and storage reads in each
    /// sample, or no worker's. The worker's start time is noted now, and a
    /// later process with the same PID is not read. A worker that had
    /// already exited is never read.
    pub fn watch_worker(&mut self, pid: Option<u32>) {
        self.worker = pid.map(|pid| self.known(pid));
    }

    pub(in crate::capacity::probe) fn watch_verified_worker(&mut self, worker: Option<(u32, u64)>) {
        self.worker = worker.map(|(pid, start)| Known {
            pid,
            start_time: Some(start),
        });
    }

    fn known(&self, pid: u32) -> Known {
        Known {
            pid,
            start_time: self.root.process_stat(pid).ok().map(|stat| stat.start_time),
        }
    }

    /// The probe router's process group, while it is still the one the
    /// sampler was told about: its leader runs with the start time it had
    /// then, or has exited and been reaped. A process group's ID is not
    /// given to a new process while any member of the group runs, so the
    /// members a reaped leader left are still the probe's.
    fn own_group_now(&self) -> Option<u32> {
        let group = self.group?;
        let start_time = group.start_time?;
        match self.root.process_stat(group.pid) {
            Ok(stat) => (stat.start_time == start_time).then_some(group.pid),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(group.pid),
            Err(_) => None,
        }
    }

    fn gpus(&self) -> Option<Vec<GpuSample>> {
        let apps = self.gpus.compute_apps().ok()?;
        let usage = self.gpus.usage().ok();
        let group = self.own_group_now();
        let sample = |watched: &SampledGpu| {
            let mut matching = usage
                .iter()
                .flatten()
                .filter(|row| row.uuid.eq_ignore_ascii_case(&watched.uuid));
            let usage = matching.next().filter(|_| matching.next().is_none());
            let mut sample = GpuSample {
                label: watched.label.clone(),
                free_mib: usage.and_then(|row| row.free_mib),
                utilization_percent: usage.and_then(|row| row.utilization_percent),
                temperature_c: usage.and_then(|row| row.temperature_c),
                ..GpuSample::default()
            };
            for app in apps
                .iter()
                .filter(|app| app.gpu_uuid.eq_ignore_ascii_case(&watched.uuid))
            {
                // A process whose group cannot be read counts as foreign.
                let owned = group.is_some_and(|group| {
                    self.root
                        .process_stat(app.pid)
                        .is_ok_and(|stat| stat.process_group == group)
                });
                if owned {
                    sample.owned.push(GpuProcess {
                        pid: app.pid,
                        name: None,
                        used_mib: app.used_mib,
                        gpu: watched.label.clone(),
                    });
                } else {
                    sample.foreign.push(GpuProcess {
                        pid: app.pid,
                        name: self.root.process_name(app.pid),
                        used_mib: app.used_mib,
                        gpu: watched.label.clone(),
                    });
                }
            }
            sample
        };
        Some(self.watched.iter().map(sample).collect())
    }

    fn worker(&self) -> Option<WorkerSample> {
        let watched = self.worker?;
        let pid = watched.pid;
        self.root.read_live_process(pid, watched.start_time?, || {
            let memory = self.root.process_memory(pid).ok();
            WorkerSample {
                pid,
                rss_file_bytes: memory.and_then(|memory| memory.rss_file_bytes),
                rss_anon_bytes: memory.and_then(|memory| memory.rss_anon_bytes),
                read_bytes: self.root.process_io(pid).ok().map(|io| io.read_bytes),
            }
        })
    }
}

impl Sampler for LinuxSampler {
    type Sample = LinuxSample;

    fn interval(&self) -> Duration {
        LINUX_SAMPLE_INTERVAL
    }

    fn sample(&mut self) -> LinuxSample {
        let at = self.clock.now();
        LinuxSample {
            at,
            gpus: self.gpus(),
            memory: self.root.meminfo().ok(),
            pressure: self.root.pressure(PressureResource::Memory).ok(),
            vmstat: self.root.vmstat().ok(),
            worker: self.worker(),
        }
    }
}
