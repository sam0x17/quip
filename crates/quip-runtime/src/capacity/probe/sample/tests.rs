//! Fakes for the samplers, the contract and the load costs: a Mac whose
//! libproc and sysctl readings follow a script, a GPU inventory whose rows
//! and compute processes change over time, and a fake `/proc` tree, all on a
//! [`ManualClock`].

use super::*;
use crate::capacity::{
    host::{
        GpuInventory, LinuxRoot, NvidiaSmi,
        gpu::{
            GpuComputeApp, GpuDetails, GpuDevice, GpuFreeMemory, GpuUsage, tests::FIXTURE_LIMIT,
        },
        mac::{
            FREE_LEVEL_SYSCTL, FootprintCounters, MacReader, ProcessFootprint, SWAP_USAGE_SYSCTL,
        },
    },
    probe::{Clock, ManualClock},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

pub(crate) const SELECTED: &str = "GPU-00000001-2345-6789-abcd-ef0123456789";
pub(crate) const OTHER_GPU: &str = "GPU-00000002-2345-6789-abcd-ef0123456789";
pub(crate) const GIB: u64 = 1 << 30;
pub(crate) const MIB: u64 = 1 << 20;

pub(crate) fn seconds(value: f64) -> Duration {
    Duration::from_secs_f64(value)
}

/// Frames that take effect at given clock times: each read sees the last
/// frame whose time has come.
pub(crate) struct Script<F> {
    clock: Arc<ManualClock>,
    frames: Mutex<Vec<(Duration, F)>>,
}

impl<F: Clone> Script<F> {
    pub fn new(clock: Arc<ManualClock>, first: F) -> Self {
        Self {
            clock,
            frames: Mutex::new(vec![(Duration::ZERO, first)]),
        }
    }

    /// From `at` on, reads see `frame`.
    pub fn at(&self, at: Duration, frame: F) {
        let mut frames = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
        frames.push((at, frame));
        frames.sort_by_key(|(at, _)| *at);
    }

    /// Change the frame in effect now and every later one with `change`.
    pub fn change(&self, change: impl Fn(&mut F)) {
        let now = self.clock.now();
        let mut frames = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
        let current = frames
            .iter()
            .rposition(|(at, _)| *at <= now)
            .unwrap_or_default();
        let mut frame = frames[current].1.clone();
        change(&mut frame);
        frames.insert(current + 1, (now, frame));
        for (_, later) in frames.iter_mut().skip(current + 2) {
            change(later);
        }
    }

    fn current(&self) -> F {
        let now = self.clock.now();
        let frames = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
        frames
            .iter()
            .rev()
            .find(|(at, _)| *at <= now)
            .map(|(_, frame)| frame.clone())
            .expect("a frame at time zero")
    }
}

/// A Mac's raw readings at one time.
#[derive(Clone, Debug, Default)]
pub(crate) struct MacFrame {
    /// `kern.memorystatus_level` as sysctl prints it.
    pub free_level: Option<String>,
    /// `vm.swapusage` as struct bytes.
    pub swap: Option<Vec<u8>>,
    /// The engine's `proc_pid_rusage` counters; `None` fails the call.
    pub rusage: Option<FootprintCounters>,
}

impl MacFrame {
    pub fn new(free_percent: u8, swap_used: u64) -> Self {
        Self {
            free_level: Some(format!("{free_percent}\n")),
            swap: Some(xsw_usage(4 * GIB, swap_used)),
            rusage: None,
        }
    }

    pub fn with_footprint(mut self, current: u64, lifetime_max: u64) -> Self {
        self.rusage = Some(FootprintCounters {
            phys_footprint: current,
            lifetime_max_phys_footprint: lifetime_max,
            proc_start_abstime: ENGINE_START,
        });
        self
    }
}

/// `struct xsw_usage` bytes with `used` of `total` swap in use.
pub(crate) fn xsw_usage(total: u64, used: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    for value in [total, total - used, used] {
        bytes.extend_from_slice(&value.to_ne_bytes());
    }
    bytes.extend_from_slice(&16_384_u32.to_ne_bytes());
    bytes.extend_from_slice(&1_u32.to_ne_bytes());
    bytes
}

/// libproc and sysctl readings that follow a script. Only the engine
/// `ENGINE` has a footprint.
pub(crate) struct FakeMac(pub Script<MacFrame>);

pub(crate) const ENGINE: u32 = 31_337;
/// When `ENGINE` started, in Mach absolute time.
pub(crate) const ENGINE_START: u64 = 4_000_000;

impl MacReader for FakeMac {
    fn rusage(&self, pid: u32) -> io::Result<FootprintCounters> {
        match self.0.current().rusage {
            Some(counters) if pid == ENGINE => Ok(counters),
            _ => Err(io::Error::from(io::ErrorKind::NotFound)),
        }
    }

    fn sysctl_text(&self, name: &str) -> Option<String> {
        (name == FREE_LEVEL_SYSCTL).then(|| self.0.current().free_level)?
    }

    fn sysctl_bytes(&self, name: &str) -> Option<Vec<u8>> {
        (name == SWAP_USAGE_SYSCTL).then(|| self.0.current().swap)?
    }
}

/// A Mac sampler over a scripted Mac, watching `ENGINE`.
pub(crate) fn mac_sampler(clock: &Arc<ManualClock>, first: MacFrame) -> (MacSampler, Arc<FakeMac>) {
    let mac = Arc::new(FakeMac(Script::new(clock.clone(), first)));
    let mut sampler = MacSampler::new(mac.clone(), clock.clone());
    sampler.watch_engine(Some(ENGINE));
    (sampler, mac)
}

/// The selected GPU, the other GPU and the compute processes at one time.
#[derive(Clone, Debug)]
pub(crate) struct GpuFrame {
    pub free_mib: Option<u64>,
    pub utilization_percent: Option<u8>,
    /// `OTHER_GPU`'s, which only a split's sampler reads: nearly full and
    /// busy unless a test says otherwise.
    pub other_free_mib: Option<u64>,
    pub other_utilization_percent: Option<u8>,
    pub apps: Vec<GpuComputeApp>,
    /// The compute-process query fails.
    pub apps_fail: bool,
    /// The usage query fails.
    pub usage_fail: bool,
}

impl GpuFrame {
    /// An idle RTX 4090 with no Quip worker: 24,066 MiB free.
    pub fn idle() -> Self {
        Self {
            free_mib: Some(24_066),
            utilization_percent: Some(0),
            other_free_mib: Some(1),
            other_utilization_percent: Some(100),
            apps: Vec::new(),
            apps_fail: false,
            usage_fail: false,
        }
    }

    pub fn with_app(mut self, gpu: &str, pid: u32, used_mib: Option<u64>) -> Self {
        self.apps.push(GpuComputeApp {
            gpu_uuid: gpu.into(),
            pid,
            used_mib,
        });
        self
    }
}

/// A GPU inventory whose rows follow a script. It counts the queries a
/// sample runs.
pub(crate) struct ScriptedGpus {
    pub script: Script<GpuFrame>,
    pub queries: Mutex<u32>,
}

impl ScriptedGpus {
    pub fn new(clock: &Arc<ManualClock>, first: GpuFrame) -> Arc<Self> {
        Arc::new(Self {
            script: Script::new(clock.clone(), first),
            queries: Mutex::new(0),
        })
    }

    fn count(&self) {
        *self.queries.lock().unwrap_or_else(PoisonError::into_inner) += 1;
    }
}

impl GpuInventory for ScriptedGpus {
    fn devices(&self) -> io::Result<Vec<GpuDevice>> {
        unreachable!("a sampler reads no device rows")
    }

    fn details(&self) -> io::Result<Vec<GpuDetails>> {
        unreachable!("a sampler reads no device details")
    }

    fn free_memory(&self) -> io::Result<Vec<GpuFreeMemory>> {
        unreachable!("a sampler reads free memory with utilization")
    }

    fn usage(&self) -> io::Result<Vec<GpuUsage>> {
        self.count();
        let frame = self.script.current();
        if frame.usage_fail {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        Ok(vec![
            GpuUsage {
                uuid: OTHER_GPU.into(),
                free_mib: frame.other_free_mib,
                utilization_percent: frame.other_utilization_percent,
                temperature_c: None,
            },
            GpuUsage {
                uuid: SELECTED.into(),
                free_mib: frame.free_mib,
                utilization_percent: frame.utilization_percent,
                temperature_c: Some(65),
            },
        ])
    }

    fn compute_apps(&self) -> io::Result<Vec<GpuComputeApp>> {
        self.count();
        let frame = self.script.current();
        if frame.apps_fail {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        Ok(frame.apps)
    }
}

/// A fake `/proc` tree in a directory with spaces in its path.
pub(crate) struct FakeProc {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl FakeProc {
    /// A host with 41 GiB available, quiet pressure and swap counters at
    /// zero.
    pub fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("quip fake proc ")
            .tempdir()
            .unwrap();
        let root = directory.path().join("host root");
        fs::create_dir_all(root.join("proc/pressure")).unwrap();
        let proc = Self {
            _directory: directory,
            root,
        };
        proc.meminfo(41 * 1024 * 1024);
        proc.pressure(0.0, 0.0);
        proc.vmstat(0, 0);
        proc
    }

    pub fn root(&self) -> LinuxRoot {
        LinuxRoot::at(&self.root)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root.join("proc").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    pub fn meminfo(&self, available_kib: u64) {
        self.write(
            "meminfo",
            &format!(
                "MemTotal:       64295880 kB\nMemFree:          812344 kB\n\
                 MemAvailable:   {available_kib} kB\nSwapTotal:      41943036 kB\n\
                 SwapFree:       30408700 kB\n"
            ),
        );
    }

    pub fn pressure(&self, some_avg10: f64, full_avg10: f64) {
        self.write(
            "pressure/memory",
            &format!(
                "some avg10={some_avg10:.2} avg60=0.00 avg300=0.00 total=1000\n\
                 full avg10={full_avg10:.2} avg60=0.00 avg300=0.00 total=10\n"
            ),
        );
    }

    /// A kernel without pressure stall information.
    pub fn no_pressure(&self) {
        let _ = fs::remove_file(self.root.join("proc/pressure/memory"));
    }

    pub fn vmstat(&self, pswpin: u64, pswpout: u64) {
        self.write(
            "vmstat",
            &format!("nr_free_pages 203086\npswpin {pswpin}\npswpout {pswpout}\n"),
        );
    }

    /// Process `pid` in process group `group`, started at `start`.
    pub fn process(&self, pid: u32, group: u32, start: u64, name: &str) {
        self.write(
            &format!("{pid}/stat"),
            &format!(
                "{pid} ({name}) S 1 {group} {group} 0 -1 4194560 1 0 0 0 7 3 0 0 39 19 12 0 \
                 {start} 25165824000 1024\n"
            ),
        );
        self.write(&format!("{pid}/comm"), &format!("{name}\n"));
    }

    /// Worker `pid`'s resident memory and storage reads.
    pub fn worker(&self, pid: u32, rss_file_kib: u64, rss_anon_kib: u64, read_bytes: u64) {
        self.write(
            &format!("{pid}/status"),
            &format!(
                "Name:\tllama-server\nRssAnon:\t{rss_anon_kib} kB\nRssFile:\t{rss_file_kib} kB\n"
            ),
        );
        self.write(
            &format!("{pid}/io"),
            &format!("rchar: {read_bytes}\nwchar: 0\nread_bytes: {read_bytes}\nwrite_bytes: 0\n"),
        );
    }

    pub fn remove(&self, pid: u32) {
        fs::remove_dir_all(self.root.join("proc").join(pid.to_string())).unwrap();
    }
}

/// The probe router's process group, a worker in it and a foreign job.
pub(crate) const ROUTER: u32 = 48_200;
pub(crate) const WORKER: u32 = 48_213;
pub(crate) const FOREIGN: u32 = 61_002;

/// A Linux sampler over a scripted GPU and a fake `/proc`.
pub(crate) fn linux_sampler(
    clock: &Arc<ManualClock>,
    first: GpuFrame,
) -> (LinuxSampler, Arc<ScriptedGpus>, FakeProc) {
    let gpus = ScriptedGpus::new(clock, first);
    let proc = FakeProc::new();
    let sampler = LinuxSampler::new(gpus.clone(), proc.root(), clock.clone(), SELECTED);
    (sampler, gpus, proc)
}

#[test]
fn a_mac_sample_reads_the_free_level_swap_and_engine_footprint_through_the_reader() {
    let clock = Arc::new(ManualClock::default());
    let first = MacFrame::new(81, 2 * GIB).with_footprint(600 * MIB, 700 * MIB);
    let (mut sampler, mac) = mac_sampler(&clock, first);
    assert_eq!(sampler.interval(), Duration::from_millis(250));
    let sample = sampler.sample();
    assert_eq!(
        sample,
        MacSample {
            at: Duration::ZERO,
            free_percent: Some(81),
            swap_used_bytes: Some(2 * GIB),
            engine: Some(ENGINE),
            footprint: Some(ProcessFootprint {
                current_bytes: 600 * MIB,
                lifetime_max_bytes: Some(700 * MIB),
            }),
            neighbor: Neighbor::Absent,
        }
    );

    // Unreadable values are absent from the sample, not errors.
    clock.advance(MAC_SAMPLE_INTERVAL);
    mac.0.change(|frame| {
        frame.free_level = Some("lots".into());
        frame.swap = Some(vec![0; 31]);
        frame.rusage = None;
    });
    let sample = sampler.sample();
    assert_eq!(sample.at, Duration::from_millis(250));
    assert_eq!(
        (
            sample.free_percent,
            sample.swap_used_bytes,
            sample.footprint
        ),
        (None, None, None)
    );
    assert_eq!(sample.engine, Some(ENGINE));

    // Another process with the engine's PID is never read as the engine.
    mac.0.change(|frame| {
        *frame = MacFrame::new(81, 2 * GIB).with_footprint(9 * GIB, 9 * GIB);
    });
    assert!(sampler.sample().footprint.is_some());
    mac.0.change(|frame| {
        frame.rusage.as_mut().unwrap().proc_start_abstime = ENGINE_START + 1;
    });
    let sample = sampler.sample();
    assert_eq!((sample.engine, sample.footprint), (Some(ENGINE), None));
    // Nor is any process when the engine's start time could not be read
    // when the sampler was told: it had already exited.
    mac.0.change(|frame| frame.rusage = None);
    sampler.watch_engine(Some(ENGINE));
    mac.0.change(|frame| {
        *frame = MacFrame::new(81, 2 * GIB).with_footprint(9 * GIB, 9 * GIB);
    });
    let sample = sampler.sample();
    assert_eq!((sample.engine, sample.footprint), (Some(ENGINE), None));

    // Without an engine, no footprint is read.
    sampler.watch_engine(None);
    assert_eq!(sampler.sample().engine, None);

    // A neighbouring backend's status comes from its reader.
    let mut sampler = sampler.with_neighbor(Arc::new(|| Neighbor::Running {
        loaded_models: 1,
        loading_models: 0,
        requests: 2,
    }));
    let neighbor = sampler.sample().neighbor;
    assert!(!neighbor.is_idle());
    assert_eq!(neighbor.loaded_models(), 1);
    assert_eq!(
        neighbor.to_string(),
        "the legacy Qwen backend has 1 model loaded, 0 models loading and 2 requests active \
         or queued"
    );
}

#[test]
fn a_step_peak_uses_the_lifetime_maximum_and_falls_back_to_sampling_without_one() {
    let clock = Arc::new(ManualClock::default());
    // The kernel keeps a lifetime maximum. Between two samples the
    // footprint spiked to 90 GiB, which no sample saw.
    let (mut sampler, mac) = mac_sampler(
        &clock,
        MacFrame::new(80, 0).with_footprint(60 * GIB, 61 * GIB),
    );
    let mut peak = StepPeak::new();
    assert_eq!(peak.peak(), None);
    peak.observe(&sampler.sample());
    for (current, lifetime) in [(70, 61), (75, 90), (72, 90)] {
        clock.advance(MAC_SAMPLE_INTERVAL);
        mac.0
            .change(|frame| *frame = frame.clone().with_footprint(current * GIB, lifetime * GIB));
        peak.observe(&sampler.sample());
    }
    assert_eq!(
        peak.peak(),
        Some(Peak {
            bytes: 90 * GIB,
            source: PeakSource::LifetimeMaximum,
        })
    );

    // The kernel keeps none: `ri_lifetime_max_phys_footprint` reads 0, and
    // the peak is the largest sampled footprint.
    let (mut sampler, mac) = mac_sampler(&clock, MacFrame::new(80, 0).with_footprint(60 * GIB, 0));
    let mut peak = StepPeak::new();
    let first = sampler.sample();
    assert_eq!(first.footprint.unwrap().lifetime_max_bytes, None);
    peak.observe(&first);
    for current in [70, 75, 72] {
        clock.advance(MAC_SAMPLE_INTERVAL);
        mac.0
            .change(|frame| *frame = frame.clone().with_footprint(current * GIB, 0));
        peak.observe(&sampler.sample());
    }
    assert_eq!(
        peak.peak(),
        Some(Peak {
            bytes: 75 * GIB,
            source: PeakSource::Sampled,
        })
    );

    // A lifetime maximum that did not rise during the step belongs to an
    // earlier step, such as the load, so the step samples its own peak.
    let (mut sampler, mac) = mac_sampler(
        &clock,
        MacFrame::new(80, 0).with_footprint(60 * GIB, 95 * GIB),
    );
    let mut peak = StepPeak::new();
    peak.observe(&sampler.sample());
    clock.advance(MAC_SAMPLE_INTERVAL);
    mac.0
        .change(|frame| *frame = frame.clone().with_footprint(66 * GIB, 95 * GIB));
    peak.observe(&sampler.sample());
    assert_eq!(
        peak.peak(),
        Some(Peak {
            bytes: 66 * GIB,
            source: PeakSource::Sampled,
        })
    );

    // Samples without a footprint change nothing.
    let mut sample = sampler.sample();
    sample.footprint = None;
    peak.observe(&sample);
    assert_eq!(peak.peak().unwrap().bytes, 66 * GIB);
}

#[test]
fn a_linux_sample_reads_the_selected_gpu_host_memory_pressure_swap_and_worker() {
    let clock = Arc::new(ManualClock::at(Duration::from_secs(100)));
    let (mut sampler, gpus, proc) = linux_sampler(
        &clock,
        GpuFrame {
            free_mib: Some(1_104),
            utilization_percent: Some(97),
            ..GpuFrame::idle()
        }
        .with_app(SELECTED, WORKER, Some(22_944))
        .with_app(SELECTED, FOREIGN, Some(9_216))
        // Another GPU's process is not the probe's concern.
        .with_app(OTHER_GPU, 70_000, Some(4_000)),
    );
    proc.process(ROUTER, ROUTER, 98_765_000, "llama-server");
    proc.process(WORKER, ROUTER, 98_765_432, "llama-server");
    proc.process(FOREIGN, FOREIGN, 5, "python3");
    proc.worker(WORKER, 576_716, 390_484, 18_534_510_592);
    proc.meminfo(38_342 * 1024);
    proc.pressure(1.25, 0.5);
    proc.vmstat(4_567, 891_011);
    assert_eq!(sampler.interval(), Duration::from_secs(1));
    assert_eq!(sampler.gpu_uuids(), [SELECTED]);

    // Before the router's group is known, every compute process is foreign.
    let sample = sampler.sample();
    let gpu = &sample.gpus.as_ref().unwrap()[0];
    assert_eq!(
        gpu.foreign.iter().map(|app| app.pid).collect::<Vec<_>>(),
        [WORKER, FOREIGN]
    );
    assert_eq!(sample.worker, None);
    assert_eq!(
        *gpus.queries.lock().unwrap(),
        2,
        "two nvidia-smi queries a sample"
    );

    sampler.own_group(Some(ROUTER));
    sampler.watch_worker(Some(WORKER));
    clock.advance(LINUX_SAMPLE_INTERVAL);
    let sample = sampler.sample();
    assert_eq!(sample.at, Duration::from_secs(101));
    assert_eq!(
        sample.gpus,
        Some(vec![GpuSample {
            label: None,
            free_mib: Some(1_104),
            utilization_percent: Some(97),
            temperature_c: Some(65),
            owned: vec![GpuProcess {
                pid: WORKER,
                name: None,
                used_mib: Some(22_944),
                gpu: None,
            }],
            foreign: vec![GpuProcess {
                pid: FOREIGN,
                name: Some("python3".into()),
                used_mib: Some(9_216),
                gpu: None,
            }],
        }])
    );
    assert_eq!(sample.owned_mib(), Some(22_944));
    assert_eq!(sample.free_mib(), Some(1_104));
    assert_eq!(sample.available_kib(), Some(38_342 * 1024));
    let pressure = sample.pressure.unwrap();
    assert_eq!(
        (pressure.some.avg10, pressure.full.unwrap().avg10),
        (1.25, 0.5)
    );
    let vmstat = sample.vmstat.unwrap();
    assert_eq!((vmstat.pswpin, vmstat.pswpout), (4_567, 891_011));
    assert_eq!(
        sample.worker,
        Some(WorkerSample {
            pid: WORKER,
            rss_file_bytes: Some(576_716 * 1024),
            rss_anon_bytes: Some(390_484 * 1024),
            read_bytes: Some(18_534_510_592),
        })
    );
    assert_eq!(
        sample.worker.unwrap().resident_bytes(),
        Some((576_716 + 390_484) * 1024)
    );

    // A process whose group cannot be read counts as foreign, and one Quip
    // cannot see has no name. Each sample sees the GPU as it is at the
    // sample's time.
    proc.remove(FOREIGN);
    let mut later = gpus.script.current();
    later.apps.push(GpuComputeApp {
        gpu_uuid: SELECTED.into(),
        pid: 61_003,
        used_mib: None,
    });
    gpus.script.at(Duration::from_secs(102), later);
    assert_eq!(sampler.sample().gpu_samples()[0].foreign.len(), 1);
    clock.advance(LINUX_SAMPLE_INTERVAL);
    let foreign = sampler.sample().gpus.unwrap().remove(0).foreign;
    assert_eq!(
        foreign,
        [
            GpuProcess {
                pid: FOREIGN,
                name: None,
                used_mib: Some(9_216),
                gpu: None,
            },
            GpuProcess {
                pid: 61_003,
                name: None,
                used_mib: None,
                gpu: None,
            },
        ]
    );
}

/// A split's sampler reads each of its GPUs from the same two queries, in
/// CUDA order, and labels each GPU and its processes so a message names
/// the GPU at fault. Totals need every GPU's reading.
#[test]
fn a_linux_sample_reads_every_gpu_of_a_split_from_one_query_of_each_kind() {
    const FIRST: &str = "GPU 0 (GPU-00000001…)";
    const SECOND: &str = "GPU 1 (GPU-00000002…)";
    let clock = Arc::new(ManualClock::at(Duration::from_secs(100)));
    let gpus = ScriptedGpus::new(
        &clock,
        GpuFrame {
            free_mib: Some(1_130),
            utilization_percent: Some(3),
            other_free_mib: Some(2_060),
            other_utilization_percent: Some(4),
            ..GpuFrame::idle()
        }
        .with_app(SELECTED, WORKER, Some(22_880))
        .with_app(OTHER_GPU, WORKER, Some(22_150))
        .with_app(OTHER_GPU, FOREIGN, Some(642))
        // A GPU outside the split is not the probe's concern.
        .with_app(
            "GPU-00000003-2345-6789-abcd-ef0123456789",
            70_000,
            Some(4_000),
        ),
    );
    let proc = FakeProc::new();
    let mut sampler = LinuxSampler::watching(
        gpus.clone(),
        proc.root(),
        clock.clone(),
        vec![
            SampledGpu {
                uuid: SELECTED.into(),
                label: Some(FIRST.into()),
            },
            SampledGpu {
                uuid: OTHER_GPU.into(),
                label: Some(SECOND.into()),
            },
        ],
    );
    proc.process(ROUTER, ROUTER, 900, "llama-server");
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    proc.process(FOREIGN, FOREIGN, 5, "python3");
    sampler.own_group(Some(ROUTER));
    assert_eq!(sampler.gpu_uuids(), [SELECTED, OTHER_GPU]);

    let sample = sampler.sample();
    assert_eq!(
        *gpus.queries.lock().unwrap(),
        2,
        "two queries for both GPUs"
    );
    let worker = |used_mib, gpu: &str| GpuProcess {
        pid: WORKER,
        name: None,
        used_mib: Some(used_mib),
        gpu: Some(gpu.into()),
    };
    assert_eq!(
        sample.gpus,
        Some(vec![
            GpuSample {
                label: Some(FIRST.into()),
                free_mib: Some(1_130),
                utilization_percent: Some(3),
                temperature_c: Some(65),
                owned: vec![worker(22_880, FIRST)],
                foreign: Vec::new(),
            },
            GpuSample {
                label: Some(SECOND.into()),
                free_mib: Some(2_060),
                utilization_percent: Some(4),
                temperature_c: None,
                owned: vec![worker(22_150, SECOND)],
                foreign: vec![GpuProcess {
                    pid: FOREIGN,
                    name: Some("python3".into()),
                    used_mib: Some(642),
                    gpu: Some(SECOND.into()),
                }],
            },
        ])
    );
    assert_eq!(sample.free_mib(), Some(3_190));
    assert_eq!(sample.owned_mib(), Some(45_030));
    let foreign = sample.foreign().unwrap();
    assert_eq!(
        format!("{foreign} is using {}", foreign.gpu_name()),
        "process 61002 (python3) is using GPU 1 (GPU-00000002…)"
    );

    // One GPU without its free memory leaves the total unknown; a failed
    // compute-process query leaves every GPU out.
    gpus.script.change(|frame| frame.other_free_mib = None);
    let sample = sampler.sample();
    assert_eq!(sample.gpu_samples()[0].free_mib, Some(1_130));
    assert_eq!(sample.free_mib(), None);
    gpus.script.change(|frame| frame.apps_fail = true);
    let sample = sampler.sample();
    assert_eq!((sample.foreign(), sample.gpus.as_ref()), (None, None));
}

#[test]
fn watching_after_warmup_keeps_the_original_router_and_worker_identities() {
    use crate::capacity::probe::{ProbeSampler, Watched};
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, _, proc) = linux_sampler(
        &clock,
        GpuFrame::idle().with_app(SELECTED, WORKER, Some(9_216)),
    );
    proc.process(ROUTER, ROUTER, 900, "router");
    let mut processes = Watched {
        engine: Some(ROUTER),
        worker: None,
    };
    sampler.watch(processes);
    processes.worker = Some(WORKER);
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    proc.worker(WORKER, 234, 567, 89);
    let placement = Some((WORKER, 1_000));
    sampler.watch_loaded(processes, placement);
    let sample = sampler.sample();
    assert_eq!(sample.worker.unwrap().read_bytes, Some(89));
    assert!(sample.foreign().is_none());

    // Neither an absent placement nor a different worker is a reason
    // to rediscover the PID from the current contents of /proc.
    for unverified in [None, Some((FOREIGN, 1_000))] {
        sampler.watch_loaded(processes, unverified);
        assert!(sampler.sample().worker.is_none());
    }
    proc.process(WORKER, ROUTER, 2_000, "replacement");
    proc.process(ROUTER, ROUTER, 1_900, "replacement");
    sampler.watch_loaded(processes, placement);
    let sample = sampler.sample();
    assert!(sample.worker.is_none());
    assert_eq!(sample.foreign().unwrap().pid, WORKER);
}

#[test]
fn worker_readings_are_discarded_if_the_process_changes_during_sampling() {
    let proc = FakeProc::new();
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    let root = proc.root();
    let replaced = root.read_live_process(WORKER, 1_000, || {
        proc.process(WORKER, 1, 2_000, "replacement");
        proc.worker(WORKER, 5_000, 6_000, 777);
        root.process_memory(WORKER).unwrap().rss_anon_bytes
    });
    assert_eq!(replaced, None);
    assert_eq!(
        root.read_live_process(WORKER, 1_000, || panic!()),
        None::<u64>
    );
    assert_eq!(
        root.read_live_process(WORKER, 2_000, || {
            let value = root.process_memory(WORKER).unwrap().rss_anon_bytes;
            proc.remove(WORKER);
            value
        }),
        None
    );
}

#[test]
fn invalid_worker_rss_does_not_replace_a_missing_reading_with_a_peak() {
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, _, proc) = linux_sampler(&clock, GpuFrame::idle());
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    sampler.watch_worker(Some(WORKER));
    for anon in [
        "RssAnon: 1 kB\nRssAnon: 2 kB",
        "RssAnon: 18014398509481984 kB",
    ] {
        proc.write(
            &format!("{WORKER}/status"),
            &format!("RssFile: 7 kB\n{anon}\n"),
        );
        let seen = sampler.sample().worker.unwrap();
        assert_eq!(seen.rss_file_bytes, Some(7 * 1024));
        assert_eq!(seen.rss_anon_bytes, None);
    }
}

#[test]
fn a_linux_sample_leaves_unreadable_values_out_and_never_reads_a_reused_worker_pid() {
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, gpus, proc) = linux_sampler(&clock, GpuFrame::idle());
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    proc.worker(WORKER, 576_716, 390_484, 0);
    sampler.own_group(Some(ROUTER));
    sampler.watch_worker(Some(WORKER));
    assert!(sampler.sample().worker.is_some());

    // A failed compute-process query leaves the GPU out; a failed usage
    // query leaves only its fields unknown.
    gpus.script.change(|frame| frame.apps_fail = true);
    assert_eq!(sampler.sample().gpus, None);
    gpus.script.change(|frame| {
        frame.apps_fail = false;
        frame.usage_fail = true;
    });
    let gpu = sampler.sample().gpus.unwrap().remove(0);
    assert_eq!((gpu.free_mib, gpu.utilization_percent), (None, None));

    // A kernel without pressure stall information.
    proc.no_pressure();
    assert_eq!(sampler.sample().pressure, None);

    // The worker exited and its PID went to a new process.
    proc.process(WORKER, 1, 2_000, "bash");
    assert_eq!(sampler.sample().worker, None);
    // A zombie worker has released its memory.
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    let stat = proc.root.join(format!("proc/{WORKER}/stat"));
    fs::write(
        &stat,
        fs::read_to_string(&stat).unwrap().replace(") S ", ") Z "),
    )
    .unwrap();
    assert_eq!(sampler.sample().worker, None);
    proc.remove(WORKER);
    assert_eq!(sampler.sample().worker, None);
    // A worker told to the sampler after it exited, such as after a failed
    // load, is never read, even once a new process has its PID.
    sampler.watch_worker(Some(WORKER));
    proc.process(WORKER, 1, 2_000, "bash");
    proc.worker(WORKER, 5_000, 6_000, 777);
    assert_eq!(sampler.sample().worker, None);

    // Without a readable /proc, the host values are absent.
    let empty = tempfile::tempdir().unwrap();
    let mut sampler = LinuxSampler::new(gpus, LinuxRoot::at(empty.path()), clock, SELECTED);
    let sample = sampler.sample();
    assert_eq!(
        (sample.memory, sample.pressure, sample.vmstat),
        (None, None, None)
    );
}

#[test]
fn a_process_group_stays_the_probes_only_while_its_leader_is_the_router() {
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, gpus, proc) = linux_sampler(
        &clock,
        GpuFrame::idle().with_app(SELECTED, WORKER, Some(22_944)),
    );
    proc.process(ROUTER, ROUTER, 900, "llama-server");
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    sampler.own_group(Some(ROUTER));
    let owned = |sampler: &mut LinuxSampler| {
        let gpu = sampler.sample().gpus.unwrap().remove(0);
        (
            gpu.owned.iter().map(|app| app.pid).collect::<Vec<_>>(),
            gpu.foreign.iter().map(|app| app.pid).collect::<Vec<_>>(),
        )
    };
    assert_eq!(owned(&mut sampler), (vec![WORKER], vec![]));

    // The router exited and was reaped, leaving its worker: the group's ID
    // cannot go to a new process while the worker runs, so it is still the
    // probe's.
    proc.remove(ROUTER);
    assert_eq!(owned(&mut sampler), (vec![WORKER], vec![]));

    // The group emptied and another job's leader now has its ID: the job's
    // compute process is foreign, though it is in a group with that ID.
    proc.remove(WORKER);
    proc.process(ROUTER, ROUTER, 5_000, "bash");
    proc.process(FOREIGN, ROUTER, 5_100, "python3");
    gpus.script.change(|frame| {
        *frame = GpuFrame::idle().with_app(SELECTED, FOREIGN, Some(9_216));
    });
    assert_eq!(owned(&mut sampler), (vec![], vec![FOREIGN]));

    // A group whose leader had exited before the sampler was told owns
    // nothing.
    proc.remove(ROUTER);
    sampler.own_group(Some(ROUTER));
    proc.process(ROUTER, ROUTER, 5_000, "bash");
    assert_eq!(owned(&mut sampler), (vec![], vec![FOREIGN]));
}

/// An executable `/bin/sh` script, as the host tool fixtures write them.
pub(crate) fn script(directory: &Path, name: &str, body: &str) -> PathBuf {
    let path = directory.join(name);
    crate::test_support::write_executable(&path, &format!("#!/bin/sh\n{body}"));
    path
}

#[test]
fn usage_joins_case_insensitively_and_overflow_is_unknown() {
    let clock = Arc::new(ManualClock::default());
    let frame = GpuFrame::idle()
        .with_app(SELECTED, WORKER, Some(u64::MAX))
        .with_app(SELECTED, ROUTER, Some(1));
    let gpus = ScriptedGpus::new(&clock, frame);
    let proc = FakeProc::new();
    proc.process(ROUTER, ROUTER, 900, "llama-server");
    proc.process(WORKER, ROUTER, 1000, "llama-server");
    let mut sampler = LinuxSampler::new(gpus, proc.root(), clock, SELECTED.to_ascii_uppercase());
    sampler.own_group(Some(ROUTER));
    let sample = sampler.sample();
    let card = &sample.gpu_samples()[0];
    assert_eq!(card.temperature_c, Some(65));
    assert_eq!(card.free_mib, Some(24_066));
    assert_eq!(card.owned.len(), 2);
    assert_eq!(card.owned_mib(), None);
}

#[test]
fn a_linux_sample_reads_nvidia_smi_at_its_fixed_queries() {
    let directory = tempfile::tempdir().unwrap();
    let smi = NvidiaSmi::new(script(
        directory.path(),
        "nvidia-smi",
        &format!(
            "case \"$1\" in\n\
             --query-gpu=uuid,memory.free,utilization.gpu) printf '%s\\n' '{OTHER_GPU}, 10, \
             100' '{SELECTED}, 1104, 97' ;;\n\
             --query-compute-apps=*) echo '{SELECTED}, 61002, 9216' ;;\n\
             *) exit 1 ;;\n\
             esac\n"
        ),
    ))
    .within(FIXTURE_LIMIT);
    let proc = FakeProc::new();
    let clock = Arc::new(ManualClock::default());
    let mut sampler = LinuxSampler::new(Arc::new(smi), proc.root(), clock, SELECTED);
    // Another test's fork can briefly hold the new script open for writing.
    let mut gpu = None;
    for _ in 0..50 {
        gpu = sampler
            .sample()
            .gpus
            .map(|mut gpus| gpus.remove(0))
            .filter(|gpu| gpu.free_mib.is_some());
        if gpu.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        gpu,
        Some(GpuSample {
            label: None,
            free_mib: Some(1_104),
            utilization_percent: Some(97),
            temperature_c: None,
            owned: Vec::new(),
            foreign: vec![GpuProcess {
                pid: FOREIGN,
                name: None,
                used_mib: Some(9_216),
                gpu: None,
            }],
        })
    );
}

/// The sampler reads this host's own `/proc`, with this test process as the
/// worker.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_sample_reads_this_hosts_proc_files() {
    let clock = Arc::new(ManualClock::default());
    let gpus = ScriptedGpus::new(&clock, GpuFrame::idle());
    let mut sampler = LinuxSampler::new(gpus, LinuxRoot::system(), clock, SELECTED);
    let pid = std::process::id();
    let group = LinuxRoot::system().process_stat(pid).unwrap().process_group;
    sampler.own_group(Some(group));
    sampler.watch_worker(Some(pid));
    let sample = sampler.sample();
    assert!(sample.available_kib().is_some(), "{sample:?}");
    assert!(sample.vmstat.is_some(), "{sample:?}");
    if std::path::Path::new("/proc/pressure/memory").exists() {
        assert!(sample.pressure.is_some(), "{sample:?}");
    }
    let worker = sample.worker.expect("this process as the worker");
    assert!(worker.resident_bytes().is_some(), "{worker:?}");
    assert!(worker.read_bytes.is_some(), "{worker:?}");
}

/// The sampler reads this Mac, with this test process as the engine.
#[cfg(target_os = "macos")]
#[test]
fn a_mac_sample_reads_this_mac() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::default());
    let mut sampler = MacSampler::system(clock);
    sampler.watch_engine(Some(std::process::id()));
    let sample = sampler.sample();
    assert!(sample.free_percent.is_some(), "{sample:?}");
    assert!(sample.swap_used_bytes.is_some(), "{sample:?}");
    let footprint = sample.footprint.expect("this process's footprint");
    assert!(footprint.current_bytes > 0, "{footprint:?}");
    assert_eq!(sample.neighbor, Neighbor::Absent);
}

#[test]
fn summaries_and_recent_windows_stay_bounded() {
    let mut summary = None;
    Summary::track(&mut summary, None);
    assert_eq!(summary, None);
    for value in [5, 3, 9, 4] {
        Summary::track(&mut summary, Some(value));
    }
    Summary::track(&mut summary, None);
    assert_eq!(
        summary,
        Some(Summary {
            start: 5,
            end: 4,
            min: 3,
            max: 9,
        })
    );

    let mut recent = Recent::new();
    assert!(recent.is_empty());
    for value in 0..(RECENT_SAMPLES + 10) {
        recent.push(value);
    }
    assert_eq!(recent.len(), RECENT_SAMPLES);
    assert_eq!(recent.as_slice().first(), Some(&10));
    assert_eq!(recent.latest(), Some(&(RECENT_SAMPLES + 9)));
}
