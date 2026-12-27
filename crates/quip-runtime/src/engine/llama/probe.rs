//! A capacity probe's llama.cpp router and the oracle that loads and asks it.
//!
//! The probe router is the production router with probe-only staging
//! ([`ProbePreset`]). Its preset is production's at the candidate context,
//! with the production placement keys, so a context that does not fit fails
//! at load instead of moving tensors to the CPU. It also passes
//! `--models-memory-margin`, with which `GET /v1/models` carries llama.cpp's
//! own estimate at that context (`memory.min`, from a short-lived measure
//! child the probe owns the GPU for) and what the loaded worker allocated
//! (`memory.effective`). Production leaves the flag out, because the measure
//! child creates a CUDA context whenever a router starts. The probe router
//! runs in the probe's directory under the engine lease the probe holds,
//! without Quip's idle controller, and with its output discarded like
//! production's. Its process group runs at nice 19, so under the BFQ and CFQ
//! I/O schedulers a cold load's disk reads also drop to the lowest
//! best-effort priority.
//!
//! [`LlamaOracle`] loads the model explicitly, reports a failed worker's
//! exit code, checks placement from the router's memory report and the
//! worker's file-backed RSS as every production load does, reads the
//! router's memory figures, and sends recall prompts with `ignore_eos`.

use super::{
    Control, GpuRead, GpuSet, Launch, ListenerCheck, LlamaConfig, LlamaError, ModelState, Prepared,
    Router, STARTUP_TIMEOUT, STOP_TIMEOUT, Spawned, WeightPlacement,
    gpu::{GpuState, MINIMUM_AVAILABLE_RAM_KIB},
    load::{PoolBudget, SplitLoad, lower_bound_mib},
    placement::{
        self, Evidence, Mark, MemoryReport, MemoryReports, PlacementCheck, SseTask, Verdict,
    },
    wait_for_router,
};
use crate::{
    capacity::{
        PlacementFacts, PlacementSignal, PlacementVerdict, ProbeDeviceMemory,
        probe::{
            Answer, GPU_CHOICE_CHANGED, GpuRefusal, Oracle, OracleError, RecallPrompt, collect,
            overlap::{Trial, devices},
        },
    },
    engine::{ProbeEngineClaim, ProbeGenerations},
};
use quip_models::{EndpointConfig, OpenAiProvider, ProviderProfile, StreamLimits};
use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use serde::Deserialize;
use std::{
    fs::File,
    io,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    process::Child,
    time::{sleep, timeout},
};

mod diagnostic;

/// MiB of GPU memory the probe router's memory accounting keeps free. With
/// one model and no other to unload it changes nothing the router does; it
/// turns on the router's memory figures.
pub const PROBE_MEMORY_MARGIN_MIB: u32 = 1_024;
/// The nice value of the probe router's process group.
pub const PROBE_NICE: i32 = 19;
/// Router options a probe adds to production's.
pub(super) const ROUTER_ARGUMENTS: [&str; 2] = ["--models-memory-margin", "1024"];

/// How long the oracle waits for the router.
#[derive(Clone, Copy, Debug)]
pub(super) struct ProbeTiming {
    pub poll: Duration,
    /// A load that reports no progress for this long is stuck.
    pub stall: Duration,
    /// The longest a progressing load may take.
    pub limit: Duration,
    pub unload: Duration,
    /// Consecutive failed status reads that end a load.
    pub unresponsive_polls: u32,
}

pub(super) const PROBE_TIMING: ProbeTiming = ProbeTiming {
    poll: Duration::from_millis(250),
    stall: Duration::from_secs(300),
    limit: Duration::from_secs(3600),
    unload: Duration::from_secs(30),
    unresponsive_polls: 12,
};

type ChoiceCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// How a capacity probe's router is staged: in the probe's directory, under
/// the engine lease the probe holds, with the production preset and
/// placement keys and the router's memory figures turned on.
pub struct ProbePreset {
    pub(super) lease: File,
    /// The probe's directory, which holds the router's generation.
    pub(super) directory: PathBuf,
    /// The engine lease directory, the probe directory's parent.
    pub(super) lease_directory: PathBuf,
    /// The probe's engine claim, which the router keeps until its process
    /// group has exited.
    pub(super) claim: ProbeEngineClaim,
    /// The active probe can run independently of the production GPU watch.
    pub(in crate::engine) gpu_choice: Option<ChoiceCheck>,
    /// Ordinary capacity probes always leave this unset.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(in crate::engine) diagnostic: Option<super::DiagnosticPreset>,
}

impl ProbePreset {
    /// Stage a router in `probe`'s directory. Its working directory must be
    /// a new empty private directory there, such as
    /// [`ProbeGenerations::next_generation`] created with mode 0700. The
    /// preset takes the probe's engine claim, so it is refused while an
    /// earlier router of the probe has not stopped.
    pub fn new(probe: &ProbeGenerations) -> io::Result<Self> {
        let claim = probe.claim_engine()?;
        let directory = probe.directory().canonicalize()?;
        let lease_directory = directory
            .parent()
            .ok_or_else(|| io::Error::other("a probe directory has a parent"))?
            .to_owned();
        Ok(Self {
            gpu_choice: None,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            diagnostic: None,
            lease: probe.lease()?,
            directory,
            lease_directory,
            claim,
        })
    }

    pub(super) fn worker(&self) -> Result<super::LinuxLayout, LlamaError> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(target) = &self.diagnostic {
            let worker = target.worker;
            if worker.sequences() != 2 || worker.kv_cache != super::KvCache::F16 {
                return Err(LlamaError::Invalid("unsupported diagnostic worker"));
            }
            if self.gpu_choice.is_none() {
                return Err(LlamaError::Invalid("missing diagnostic GPU choice check"));
            }
            return Ok(worker);
        }
        Ok(super::LinuxLayout::default())
    }
}

/// A running probe router. Nothing routes chats to it.
pub struct ProbeRouter {
    pub(crate) store_lease: Option<crate::engine::weight_removal::Serving>,
    child: Child,
    pid: u32,
    #[cfg(target_os = "linux")]
    executable: PathBuf,
    control: Arc<Control>,
    owned: ListenerCheck,
    endpoint: EndpointConfig,
    model_id: String,
    /// What each load must put where.
    expected: placement::Expectation,
    preset_digest: String,
    /// Reads the GPU before each load, with what each load needs free;
    /// `None` for the CPU fixture profile.
    gpu: Option<(GpuRead, ProbeNeed)>,
    /// The preset lets llama.cpp fit the model, so a load may put part of it
    /// on the CPU (`--allow-partial-offload`).
    partial_offload: bool,
    kv_cache: super::KvCache,
    /// Given back once the router's process group has exited.
    claim: Option<ProbeEngineClaim>,
    gpu_choice: Option<ChoiceCheck>,
}

impl ProbeRouter {
    /// Start a probe router for `config` on this host's supported GPU.
    /// `config.working_directory` must be a new generation in `preset`'s
    /// probe directory.
    ///
    /// The router's measure child creates a CUDA context on each GPU of its
    /// set as soon as it starts, so the GPUs are checked first: any compute
    /// process on one, including a worker of an earlier router that is
    /// still exiting, less than 16 GiB of available system memory (with a
    /// split's pinned graph inputs at the preset's context on top), or less
    /// free memory on a GPU than its share of the model needs before any
    /// context refuses the start with [`LlamaError::GpuRefused`] before
    /// anything is staged. Before that the
    /// driver must still list every GPU of the set, which the probe read at
    /// its start: CUDA hides every GPU after a `CUDA_VISIBLE_DEVICES` entry
    /// it does not know, so a GPU that left the bus since fails the start
    /// with [`LlamaError::GpuNotListed`] naming it, instead of each load
    /// failing without a reason.
    pub async fn start(config: LlamaConfig, preset: ProbePreset) -> Result<Self, LlamaError> {
        let device = GpuSet::launched_on(config.gpu_reading.as_deref())?;
        Self::launch(config, preset, Some(device)).await
    }

    pub(super) async fn launch(
        config: LlamaConfig,
        preset: ProbePreset,
        device: Option<GpuSet>,
    ) -> Result<Self, LlamaError> {
        let mut router = Self::spawn_on(config, preset, device).await?;
        if let Err(error) = router.wait_ready().await {
            router.stop().await?;
            return Err(error);
        }
        Ok(router)
    }

    /// The daemon must record the process and own its leases before
    /// awaiting the listener. There is no suspension after spawning.
    pub(in crate::engine) async fn spawn(
        config: LlamaConfig,
        preset: ProbePreset,
    ) -> Result<Self, LlamaError> {
        let device = GpuSet::launched_on(config.gpu_reading.as_deref())?;
        Self::spawn_on(config, preset, Some(device)).await
    }

    async fn prepare_on(
        config: &LlamaConfig,
        preset: ProbePreset,
        device: Option<&GpuSet>,
    ) -> Result<(Prepared, Option<(GpuRead, ProbeNeed)>), LlamaError> {
        if let Some(device) = device {
            check_listed(device).await?;
        }
        let worker = preset.worker()?;
        // A unified pool can move blocks between cards. Only ordinary
        // searches use the one-slot split and forecast for admission.
        let mut gpu = match device {
            Some(device) if worker == super::LinuxLayout::default() => {
                let split = config
                    .layout(Some(device))?
                    .split_load(config.compute(true), config.context_tokens);
                Some((
                    device.read.clone(),
                    ProbeNeed::new(config.placement, split.as_ref()),
                ))
            }
            _ => None,
        };
        if let Some((read, need)) = &mut gpu {
            let state = cold_state(read).await?;
            if state.limited() {
                let overhead = config.overhead.ok_or_else(|| {
                    LlamaError::Admission(
                        "Cannot estimate VRAM for a probe with GPU memory limits.".into(),
                    )
                })?;
                let estimate = super::VramModel {
                    weights_bytes: config.placement.gpu_bytes,
                    projector_bytes: config.placement.projector_bytes,
                    overhead,
                };
                let split = config
                    .layout(device)?
                    .split_load(config.compute(true), config.context_tokens);
                need.gpu_mib = super::load::forecast_mib(
                    &estimate,
                    u64::from(config.context_tokens),
                    split.as_ref(),
                );
                need.check_limits(&state).map_err(LlamaError::Admission)?;
            }
            admit(&state, need).map_err(LlamaError::GpuRefused)?;
        }
        let mut prepared = config.prepare_models(device, Launch::Probe(preset), &[], worker)?;
        if worker != super::LinuxLayout::default() {
            let device = device.ok_or(LlamaError::Invalid("a probe slot pool needs a GPU"))?;
            let pool = prepared
                .pool
                .take()
                .filter(|pool| pool.worker == worker)
                .ok_or(LlamaError::Invalid("missing diagnostic slot pool"))?;
            let need = ProbeNeed::staged(pool);
            let state = cold_state(&device.read).await?;
            need.check_limits(&state).map_err(LlamaError::Admission)?;
            admit(&state, &need).map_err(LlamaError::GpuRefused)?;
            gpu = Some((device.read.clone(), need));
        }
        Ok((prepared, gpu))
    }

    async fn spawn_on(
        config: LlamaConfig,
        preset: ProbePreset,
        device: Option<GpuSet>,
    ) -> Result<Self, LlamaError> {
        let gpu_choice = preset.gpu_choice.clone();
        let (prepared, gpu) = Self::prepare_on(&config, preset, device.as_ref()).await?;
        let Prepared {
            command,
            api_key,
            preset_digest,
            probe_claim,
            expected,
            ..
        } = prepared;
        if gpu_choice.as_ref().is_some_and(|current| !current()) {
            return Err(LlamaError::Admission(GPU_CHOICE_CHANGED.into()));
        }
        let Spawned {
            child,
            pid,
            control,
            endpoint,
            owned,
        } = Spawned::start(command, api_key, &config.weights)?;
        Ok(Self {
            child,
            pid,
            #[cfg(target_os = "linux")]
            executable: config.executable,
            control,
            owned,
            endpoint,
            model_id: config.model_id.clone(),
            expected,
            preset_digest,
            gpu,
            partial_offload: config.allow_partial_offload,
            kv_cache: config.kv_cache,
            store_lease: None,
            claim: probe_claim,
            gpu_choice,
        })
    }

    pub(in crate::engine) async fn wait_ready(&mut self) -> Result<(), LlamaError> {
        // The router leads its own process group. Its early children
        // receive the same priority and later children inherit it.
        let leader = self.process_id()?;
        // An exited group may no longer accept priority changes.
        if exited(leader)? {
            return Err(LlamaError::StartupExit);
        }
        lower_priority(self.pid)?;
        timeout(
            STARTUP_TIMEOUT,
            wait_for_router(|| exited(leader), &self.control, self.pid, &self.model_id),
        )
        .await
        .unwrap_or(Err(LlamaError::StartupTimeout))
    }

    /// A router can exit immediately after spawn and leave a worker.
    /// Its unreaped leader still has a start time and a reserved group
    /// even though its executable link disappeared.
    pub(in crate::engine) fn recovery_identity(
        &self,
        directory: &std::path::Path,
    ) -> Option<crate::capacity::ProbeEngine> {
        #[cfg(target_os = "linux")]
        {
            let pid = self.child.id()?;
            let stat = crate::capacity::host::linux::LinuxRoot::system()
                .process_stat(pid)
                .ok()?;
            let executable = std::fs::read_link(format!("/proc/{pid}/exe"))
                .unwrap_or_else(|_| self.executable.clone());
            Some(crate::capacity::ProbeEngine {
                pid,
                start_time: stat.start_time,
                executable,
                generation: directory.to_owned(),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = directory;
            None
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The key of the worker VRAM records for this launch apart from its
    /// context, which is production's for the same weights, preset and GPU:
    /// the probe's memory margin is a router option its worker never gets.
    /// A VRAM measured here applies to production's loads at the same
    /// context.
    pub fn preset_digest(&self) -> &str {
        &self.preset_digest
    }

    /// An oracle that loads and asks this router's model.
    pub fn oracle(&self) -> Result<LlamaOracle, LlamaError> {
        let router = || Router {
            control: self.control.clone(),
            model_id: self.model_id.clone(),
            owned: self.owned.clone(),
        };
        let reports = MemoryReports::for_gpus(self.expected.gpus());
        let mut oracle = LlamaOracle::new(
            router(),
            router(),
            self.pid,
            PlacementCheck::expecting(self.expected.clone(), reports.clone())
                .with_cache(self.kv_cache),
            reports,
            self.endpoint.clone(),
            PROBE_TIMING,
        )?
        .with_partial_offload(self.partial_offload);
        oracle.gpu_choice = self.gpu_choice.clone();
        Ok(match &self.gpu {
            Some((gpu, need)) => oracle.with_gpu(gpu.clone(), need.clone()),
            None => oracle,
        })
    }

    /// Stop the router and every process of its group, and wait until none
    /// of them runs. A running router gets SIGTERM, which stops its worker,
    /// and the group is killed if the router has not exited in time. Its
    /// worker and measure child are then killed whether the router exited on
    /// SIGTERM, crashed or exited on its own: until Quip reaps the router,
    /// its process ID pins the group's ID, so the signal reaches only
    /// processes it started. On Linux the stop returns once no process of the
    /// group still runs, so the GPU memory they held is free, and only then
    /// gives the probe's engine claim back.
    pub async fn stop(&mut self) -> Result<(), LlamaError> {
        // An earlier stop reaped the router and its group.
        if self.child.id().is_none() {
            self.claim = None;
            return Ok(());
        }
        let pid = self.process_id()?;
        if !exited(pid)? {
            match kill_process(pid, Signal::TERM) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(error) => return Err(io::Error::from(error).into()),
            }
            let deadline = Instant::now() + STOP_TIMEOUT;
            while !exited(pid)? && Instant::now() < deadline {
                sleep(EXIT_POLL).await;
            }
        }
        match kill_process_group(pid, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            #[cfg(target_os = "macos")]
            Err(rustix::io::Errno::PERM) if exited_alone(pid)? => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
        // The group's ID stays pinned until the router is reaped below.
        let deadline = Instant::now() + STOP_TIMEOUT;
        while !exited(pid)? || group_running(self.pid)? {
            if Instant::now() >= deadline {
                return Err(LlamaError::ShutdownTimeout);
            }
            sleep(EXIT_POLL).await;
        }
        timeout(STOP_TIMEOUT, self.child.wait())
            .await
            .map_err(|_| LlamaError::ShutdownTimeout)??;
        self.claim = None;
        Ok(())
    }

    fn process_id(&self) -> Result<Pid, LlamaError> {
        i32::try_from(self.pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or(LlamaError::Invalid("invalid llama.cpp process ID"))
    }
}

impl Drop for ProbeRouter {
    fn drop(&mut self) {
        // The probe engine serves nobody, so killing its group is always
        // safe. Until the router is reaped, running or not, its process ID
        // pins the group's ID, so a worker that outlived a crashed router is
        // killed too. The engine claim goes back as the signal is sent,
        // before the group has finished exiting.
        if self.child.id().is_some()
            && let Ok(pid) = self.process_id()
        {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

/// How often a stop checks whether the router's processes have exited.
const EXIT_POLL: Duration = Duration::from_millis(50);

/// Whether the child `pid` has exited, without reaping it: its process ID
/// stays reserved, and with it the ID of the process group it leads.
fn exited(pid: Pid) -> io::Result<bool> {
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
    Ok(waitid(WaitId::Pid(pid), options)?.is_some())
}

/// Darwin rejects even signal zero with EPERM when only the unreaped
/// leader remains. Never dismiss a denial for a live or unverified group.
#[cfg(target_os = "macos")]
fn exited_alone(pid: Pid) -> io::Result<bool> {
    use libproc::processes::{ProcFilter, pids_by_type};
    if !exited(pid)? {
        return Ok(false);
    }
    let pgrpid = pid.as_raw_nonzero().get() as u32;
    Ok(pids_by_type(ProcFilter::ByProgramGroup { pgrpid })? == [pgrpid])
}

/// Linux kernel threads can have group zero. Use a signed return type
/// while scanning arbitrary processes, before constructing a nonzero ID.
#[cfg(target_os = "linux")]
pub(in crate::engine) fn process_group(pid: Pid) -> io::Result<Option<Pid>> {
    use nix::unistd::{Pid as RawPid, getpgid};
    let result = getpgid(Some(RawPid::from_raw(pid.as_raw_nonzero().get())));
    observed_group(result.map(RawPid::as_raw).map_err(io::Error::from))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn process_group(pid: Pid) -> io::Result<Option<Pid>> {
    Ok(Some(rustix::process::getpgid(Some(pid))?))
}

#[cfg(any(target_os = "linux", test))]
fn observed_group(result: io::Result<i32>) -> io::Result<Option<Pid>> {
    match result {
        Ok(group) if group < 0 => Err(io::Error::other("Invalid process group.")),
        Ok(group) => Ok(Pid::from_raw(group)),
        Err(error) if error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Whether a process of group `group` is still running. Linux lists only
/// thread group leaders at the top of /proc. A zombie leader can still
/// have live threads holding the worker's resources.
#[cfg(target_os = "linux")]
pub(in crate::engine) fn group_running(group: u32) -> io::Result<bool> {
    let Some(group) = i32::try_from(group).ok().and_then(Pid::from_raw) else {
        return Ok(false);
    };
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        if process_group(pid)? != Some(group) {
            continue;
        }
        let stat = std::fs::read(entry.path().join("stat"));
        if member_running(group, stat, || process_group(pid))? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn group_running(_group: u32) -> io::Result<bool> {
    Ok(false)
}

/// A member can be reaped after getpgid succeeds. A racing Linux stat
/// read can fail with ESRCH or return a dying task with group -1. Only
/// dismiss a failed read if the kernel confirms the member has left.
#[cfg(any(target_os = "linux", test))]
fn member_running(
    group: Pid,
    stat: io::Result<Vec<u8>>,
    recheck: impl FnOnce() -> io::Result<Option<Pid>>,
) -> io::Result<bool> {
    let reading = stat.and_then(|bytes| {
        // The command name need not be UTF-8.
        process_state(&String::from_utf8_lossy(&bytes))
            .ok_or_else(|| io::Error::other("Could not verify the probe process group."))
    });
    match reading {
        Ok((running, id)) => Ok(id == group.as_raw_nonzero().get() as u32 && running),
        Err(error) => match recheck() {
            Ok(id) if id != Some(group) => Ok(false),
            _ => Err(error),
        },
    }
}

/// Whether the process can still be running and its process group.
/// The command in field 2 can contain spaces and parentheses.
#[cfg(any(target_os = "linux", test))]
fn process_state(stat: &str) -> Option<(bool, u32)> {
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?;
    let _parent = fields.next()?;
    let group = fields.next()?.parse().ok()?;
    // Field 20 includes the leader until it is reaped. Only a lone
    // zombie or dead leader proves there are no remaining threads.
    let running = match state {
        "Z" | "X" => fields.nth(14)?.parse::<std::num::NonZeroU32>().ok()?.get() > 1,
        _ => true,
    };
    Some((running, group))
}

/// What a probe load needs before it starts.
#[derive(Clone, Debug)]
pub(super) struct ProbeNeed {
    /// The same model section supplies cold limits and the exact
    /// per-device allocation to check before a simultaneous recall.
    pool: Option<Arc<PoolBudget>>,
    /// Free MiB in CUDA order. Ordinary uncapped searches start at the
    /// weight and reserve floor. Dedicated pools include the full staged
    /// allocation, since the exact target must fit on every card.
    pub gpu_mib: Vec<u64>,
    /// The available system memory it needs: 16 GiB, and for a split also
    /// its pinned graph inputs at the preset's context.
    pub ram_kib: u64,
}

impl ProbeNeed {
    fn reserve_mib(&self) -> u64 {
        self.pool
            .as_ref()
            .map_or(super::load::RESERVE_MIB, |pool| pool.reserve_mib)
    }

    fn staged(pool: PoolBudget) -> Self {
        Self {
            gpu_mib: pool.free_mib.clone(),
            ram_kib: MINIMUM_AVAILABLE_RAM_KIB + pool.host_bytes.div_ceil(1024),
            pool: Some(Arc::new(pool)),
        }
    }

    /// After load the graph and checkpoint buffers are already resident.
    fn resident(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            gpu_mib: vec![self.reserve_mib(); self.gpu_mib.len()],
            ram_kib: MINIMUM_AVAILABLE_RAM_KIB,
        }
    }

    /// A probe cannot start while a previous allocation still occupies
    /// the budget. Decline this attempt instead of delaying a measurement.
    fn check_limits(&self, state: &GpuState) -> Result<(), String> {
        match state.load_limit_wait(&self.gpu_mib, self.reserve_mib())? {
            Some(wait) => Err(wait),
            None => Ok(()),
        }
    }

    /// What a load of `placement`'s weights needs on one GPU, or across
    /// `split`'s GPUs.
    pub(super) fn new(placement: WeightPlacement, split: Option<&SplitLoad>) -> Self {
        Self {
            pool: None,
            gpu_mib: lower_bound_mib(placement, split),
            ram_kib: MINIMUM_AVAILABLE_RAM_KIB
                + split.map_or(0, |split| split.host_bytes.div_ceil(1024)),
        }
    }
}

/// No process of this router exists yet. Any compute is someone else's.
async fn cold_state(read: &GpuRead) -> Result<GpuState, LlamaError> {
    let mut state = read_gpu(read, std::process::id())
        .await
        .map_err(LlamaError::GpuRefused)?;
    for gpu in &mut state.devices {
        gpu.foreign.append(&mut gpu.owned);
    }
    Ok(state)
}

/// Whether the driver still lists every GPU of `device`: a listing that
/// cannot be read refuses the start as an unreadable GPU does.
async fn check_listed(device: &GpuSet) -> Result<(), LlamaError> {
    let list = device.list.clone();
    let listed = tokio::task::spawn_blocking(move || list())
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(LlamaError::GpuRefused(GpuRefusal::Unreadable))?;
    match device.unlisted(&listed) {
        Some(gpu) => Err(LlamaError::GpuNotListed(gpu.label.clone())),
        None => Ok(()),
    }
}

async fn read_gpu(read: &GpuRead, router: u32) -> Result<GpuState, GpuRefusal> {
    let read = read.clone();
    tokio::task::spawn_blocking(move || read(router))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(GpuRefusal::Unreadable)
}

/// Whether a probe may use the GPUs as `state` shows them: no compute
/// process outside the probe router's group on any of them, the available
/// system memory `need` asks, and each GPU's share of `need` free. A GPU
/// the driver no longer lists, or a reading of other GPUs than `need`
/// counts, is unreadable. A split names the GPU that refuses.
fn admit(state: &GpuState, need: &ProbeNeed) -> Result<(), GpuRefusal> {
    if state.devices.is_empty()
        || state.devices.len() != need.gpu_mib.len()
        || state.devices.iter().any(|gpu| gpu.unlisted)
    {
        return Err(GpuRefusal::Unreadable);
    }
    let split = state.devices.len() > 1;
    let label = |gpu: &super::gpu::DeviceState| split.then(|| gpu.label());
    if let Some((gpu, first)) = state
        .devices
        .iter()
        .find_map(|gpu| Some((gpu, gpu.foreign.first()?)))
    {
        let mut processes: Vec<u32> = state
            .devices
            .iter()
            .flat_map(|gpu| gpu.foreign.iter().map(|app| app.pid))
            .collect();
        processes.sort_unstable();
        processes.dedup();
        return Err(GpuRefusal::ForeignCompute {
            pid: first.pid,
            used_mib: first.used_mib,
            processes: processes.len(),
            gpu: label(gpu),
        });
    }
    if state.available_ram_kib < need.ram_kib {
        return Err(GpuRefusal::HostMemory {
            available_mib: state.available_ram_kib / 1024,
            need_kib: need.ram_kib,
        });
    }
    if let Some((gpu, &need_mib)) = state
        .devices
        .iter()
        .zip(&need.gpu_mib)
        .find(|(gpu, need_mib)| gpu.free_mib < **need_mib)
    {
        return Err(GpuRefusal::InsufficientVram {
            free_mib: gpu.free_mib,
            need_mib,
            gpu: label(gpu),
        });
    }
    Ok(())
}

/// Lower process group `group` to [`PROBE_NICE`].
pub(super) fn lower_priority(group: u32) -> io::Result<()> {
    let group = i32::try_from(group)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    rustix::process::setpriority_pgrp(Some(group), PROBE_NICE).map_err(io::Error::from)
}

/// The memory figures of `GET /v1/models` with `--models-memory-margin`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RouterMemory {
    /// The measure child reported its estimate.
    pub measured: bool,
    /// llama.cpp's own estimate at the preset's context. The projector is
    /// not included.
    pub min: Option<DeviceMemory>,
    /// What the loaded worker allocated, without the projector.
    pub effective: Option<DeviceMemory>,
}

/// One of the router's memory figures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceMemory {
    pub context_tokens: u64,
    /// Model, context and compute bytes on every GPU together.
    pub gpu_bytes: u64,
    /// Model, context and compute bytes in host memory.
    pub host_bytes: u64,
}

/// What a probe load reported.
#[derive(Clone, Debug, PartialEq)]
pub struct LlamaLoad {
    /// From the load request until the router reported the model loaded.
    pub load_time: Duration,
    pub worker_pid: Option<u32>,
    pub placement: PlacementFacts,
    /// The weight bytes the router's memory report put on the GPU and in
    /// host memory.
    pub reported_gpu_model_bytes: Option<u64>,
    pub reported_host_model_bytes: Option<u64>,
    /// The memory report's row of each GPU, in CUDA order, and its host
    /// compute bytes; empty and `None` without a report.
    pub device_memory: Vec<ProbeDeviceMemory>,
    pub host_compute: Option<u64>,
    pub memory: RouterMemory,
    /// The short request after the load.
    pub warmup: Answer,
}

/// Loads a probe router's model and sends it recall prompts.
pub struct LlamaOracle {
    router: Router,
    router_pid: u32,
    placement: PlacementCheck,
    _reports: SseTask,
    /// Reads the GPU before each load, with what each load needs free;
    /// `None` without GPU offload.
    gpu: Option<(GpuRead, ProbeNeed)>,
    /// Identity, cap state and resident floors checked before counting,
    /// warmup and recall. Ordinary uncapped probes do not have this check.
    checked_worker: Option<CheckedWorker>,
    /// The worker whose placement was checked before warmup.
    loaded_worker: Option<placement::Worker>,
    overlap_polls: devices::Polls,
    gpu_choice: Option<ChoiceCheck>,
    provider: OpenAiProvider,
    timing: ProbeTiming,
    /// A load off the GPU is the measurement, not a failure.
    partial_offload: bool,
    /// The load [`Oracle::ready_to_count`] started, which the next
    /// [`Oracle::load`] continues instead of requesting another.
    started: Option<StartedLoad>,
}

struct CheckedWorker {
    identity: placement::Worker,
    limited: bool,
    resident: Option<ProbeNeed>,
}

/// A load the router reported loaded, not yet checked or warmed up.
#[derive(Clone, Copy)]
struct StartedLoad {
    /// The event stream's position before the load request.
    mark: Mark,
    /// From the load request until the router reported the model loaded.
    load_time: Duration,
}

impl LlamaOracle {
    /// `router` sends control requests and `events` reads the event stream
    /// for `placement`'s `reports`.
    pub(super) fn new(
        router: Router,
        events: Router,
        router_pid: u32,
        placement: PlacementCheck,
        reports: Arc<MemoryReports>,
        endpoint: EndpointConfig,
        timing: ProbeTiming,
    ) -> Result<Self, LlamaError> {
        let provider = OpenAiProvider::new(
            endpoint,
            ProviderProfile::managed_llama_cpp(router.model_id.as_str()),
            StreamLimits::default(),
        )
        .map_err(|_| LlamaError::Invalid("invalid llama.cpp probe endpoint"))?;
        Ok(Self {
            _reports: placement::watch_memory_reports(events, reports),
            router,
            router_pid,
            placement,
            gpu: None,
            checked_worker: None,
            loaded_worker: None,
            overlap_polls: devices::Polls::default(),
            gpu_choice: None,
            provider,
            timing,
            partial_offload: false,
            started: None,
        })
    }

    /// Keep a load whatever its placement, for a router whose preset lets
    /// llama.cpp fit the model; the load reports the placement it found.
    pub(super) fn with_partial_offload(mut self, partial_offload: bool) -> Self {
        self.partial_offload = partial_offload;
        self
    }

    /// Check each load against the GPUs `gpu` reads first, for `need`.
    pub(super) fn with_gpu(mut self, gpu: GpuRead, need: ProbeNeed) -> Self {
        self.gpu = Some((gpu, need));
        self
    }

    /// Check the GPUs before a load: no compute process outside the
    /// router's group, the system memory the load needs, and room on each
    /// GPU for its share of the model before its context. The router's own
    /// processes may hold memory, such as its measure child, and a worker
    /// that is still exiting leaves too little free.
    async fn admit(&self) -> Result<bool, OracleError> {
        let Some((read, need)) = &self.gpu else {
            return Ok(false);
        };
        let state = read_gpu(read, self.router_pid)
            .await
            .map_err(OracleError::Gpu)?;
        admit(&state, need).map_err(OracleError::Gpu)?;
        if state.limited() {
            need.check_limits(&state).map_err(OracleError::Backend)?;
        }
        Ok(state.limited())
    }

    /// A load forecast cannot qualify a worker. Check the process and
    /// its actual footprint before token counting, warmup and each recall.
    async fn check_worker(&self) -> Result<Option<GpuState>, OracleError> {
        let Some(checked) = &self.checked_worker else {
            return Ok(None);
        };
        let (read, need) = self
            .gpu
            .as_ref()
            .ok_or(OracleError::Gpu(GpuRefusal::Unreadable))?;
        let state = read_gpu(read, self.router_pid)
            .await
            .map_err(OracleError::Gpu)?;
        if state.limited() != checked.limited
            || state.devices.len() != need.gpu_mib.len()
            || self.placement.worker(self.router_pid).await != Some(checked.identity)
        {
            return Err(OracleError::Gpu(GpuRefusal::Unreadable));
        }
        if let Some(budget) = &checked.resident {
            admit(&state, budget).map_err(OracleError::Gpu)?;
        }
        // Uncapped measurements guard admission but cannot contribute to
        // the comparison of busy peaks.
        if !checked.limited {
            return Ok(None);
        }
        state
            .check_resident_limits(checked.identity.pid, need.reserve_mib())
            .map_err(OracleError::Backend)?;
        Ok(Some(state))
    }

    /// Both mandatory samples must identify the same cards, limits
    /// and owner. Only the second lies after the slot observation.
    /// Missing measurements never change slot or memory admission.
    fn overlap_readings(
        &self,
        worker: placement::Worker,
        before: Option<GpuState>,
        after: Option<GpuState>,
    ) -> Option<Vec<devices::Reading>> {
        let (_, need) = self.gpu.as_ref()?;
        let before = before?.devices;
        let after = after?.devices;
        if before.len() != need.gpu_mib.len() || after.len() != before.len() {
            return None;
        }
        let reading = |gpu: super::gpu::DeviceState| {
            let [owner] = gpu.owned.as_slice() else {
                return None;
            };
            if gpu.unlisted || !gpu.foreign.is_empty() || owner.pid != worker.pid {
                return None;
            }
            Some(devices::Reading {
                uuid: gpu.uuid,
                total_mib: gpu.total_mib?,
                limit_mib: gpu.limit_mib,
                worker_mib: owner.used_mib?,
                free_mib: gpu.free_mib,
            })
        };
        before
            .into_iter()
            .zip(after)
            .map(|(left, right)| {
                let a = reading(left)?;
                let b = reading(right)?;
                (a.valid() && b.valid() && a.same_device(&b)).then_some(b)
            })
            .collect()
    }

    /// Poll a dedicated simultaneous recall trial. Consuming the trial
    /// prevents a timeout or a cancelled read from preserving stale proof.
    /// The caller retains the reservations until the streams drain.
    pub async fn poll_overlap<'a>(
        &self,
        mut trial: Trial<'a>,
    ) -> Result<(Trial<'a>, bool), OracleError> {
        let worker = self.loaded_worker.ok_or(OracleError::Evicted)?;
        let poll = self.overlap_polls.begin();
        timeout(super::CONTROL_TIMEOUT, async {
            let before = self.check_overlap_worker(worker).await?;
            let path = format!("/slots?model={}&autoload=false", self.router.model_id);
            let slots = self.router.control.get(&path).await.map_err(|_| {
                OracleError::Backend("Could not read the probe worker’s slots.".into())
            })?;
            // Timestamp the counters before the second resource check.
            // Only pass them on if the worker is still the same.
            let read_at = Instant::now();
            let after = self.check_overlap_worker(worker).await?;
            let readings = self.overlap_readings(worker, before, after);
            let first = trial
                .observe_local(
                    (worker.pid, worker.start),
                    &slots,
                    read_at,
                    self.placement.process_files(),
                    readings.map(|rows| (poll, rows)),
                )
                .await?;
            Ok((trial, first))
        })
        .await
        .map_err(|_| OracleError::Backend("The probe worker’s slot check timed out.".into()))?
    }

    async fn admit_prompt(&self) -> Result<(), OracleError> {
        if let Err(error) = self
            .check_worker()
            .await
            .and_then(|_| self.check_gpu_choice())
        {
            self.unload().await;
            return Err(error);
        }
        self.verify()
    }

    fn verify(&self) -> Result<(), OracleError> {
        self.router
            .verify()
            .map_err(|error| OracleError::Backend(error.to_string()))
    }

    async fn request_load(&self) -> Result<(Mark, Instant, bool), OracleError> {
        self.verify()?;
        let mark = self.placement.mark().await;
        let limited = self.admit().await?;
        self.verify()?;
        self.check_gpu_choice()?;
        let started = Instant::now();
        // With --models-memory-margin the router waits for its measurement
        // child before acknowledging the load. A fitted split can take
        // longer than the three seconds allowed for a status query.
        match self
            .router
            .control
            .load_with_timeout(&self.router.model_id, STARTUP_TIMEOUT)
            .await
        {
            // A load already under way is followed like a new one.
            Ok(_) => Ok((mark, started, limited)),
            Err(LlamaError::Starting | LlamaError::Unreachable) => Err(OracleError::Disconnected),
            Err(error) => Err(OracleError::Backend(error.to_string())),
        }
    }

    /// Request a load and wait until the router reports the model loaded.
    async fn start_load(&mut self) -> Result<StartedLoad, OracleError> {
        self.loaded_worker = None;
        self.checked_worker = None;
        let (mark, started, limited) = self.request_load().await?;
        self.wait_loaded(started).await?;
        let load_time = started.elapsed();
        let resident = self
            .gpu
            .as_ref()
            .filter(|(_, need)| need.pool.is_some())
            .map(|(_, need)| need.resident());
        if limited || resident.is_some() {
            let Some(worker) = self.placement.worker(self.router_pid).await else {
                self.unload().await;
                return Err(OracleError::Gpu(GpuRefusal::Unreadable));
            };
            self.checked_worker = Some(CheckedWorker {
                identity: worker,
                limited,
                resident,
            });
            self.admit_prompt().await?;
        }
        Ok(StartedLoad { mark, load_time })
    }

    async fn wait_loaded(&self, started: Instant) -> Result<(), OracleError> {
        let (mut progress, mut progressed) = (self.placement.load_progress(), Instant::now());
        let mut unreachable = 0;
        loop {
            match self.router.state().await {
                Ok(ModelState::Loaded | ModelState::Sleeping) => return Ok(()),
                Ok(ModelState::Failed { exit_code }) => {
                    return Err(OracleError::LoadFailed { exit_code });
                }
                Ok(ModelState::Unloaded) => {
                    return Err(OracleError::Backend(
                        "llama.cpp stopped loading the model before it was ready".into(),
                    ));
                }
                Ok(ModelState::Loading) => unreachable = 0,
                Err(LlamaError::Starting | LlamaError::Unreachable) => {
                    unreachable += 1;
                    if unreachable >= self.timing.unresponsive_polls {
                        return Err(OracleError::Disconnected);
                    }
                }
                Err(error) => return Err(OracleError::Backend(error.to_string())),
            }
            let now = Instant::now();
            let current = self.placement.load_progress();
            if current != progress {
                (progress, progressed) = (current, now);
            }
            if now >= progressed + self.timing.stall || now >= started + self.timing.limit {
                // The router kills a worker that is still loading.
                self.unload().await;
                return Err(OracleError::LoadTimeout {
                    seconds: now.duration_since(started).as_secs(),
                });
            }
            sleep(self.timing.poll).await;
        }
    }

    /// The router's memory figures, or none when it reports none.
    async fn memory(&self) -> RouterMemory {
        if self.router.verify().is_err() {
            return RouterMemory::default();
        }
        match self.router.control.get("/v1/models").await {
            Ok(bytes) => router_memory(&bytes, &self.router.model_id),
            Err(_) => RouterMemory::default(),
        }
    }

    /// Ask the router to unload the model and wait until it reports the
    /// worker gone, for at most the unload timeout.
    async fn unload(&self) {
        if self.router.verify().is_err()
            || self
                .router
                .control
                .unload(&self.router.model_id)
                .await
                .is_err()
        {
            return;
        }
        let deadline = Instant::now() + self.timing.unload;
        while Instant::now() < deadline {
            if matches!(
                self.router.state().await,
                Ok(ModelState::Unloaded | ModelState::Failed { .. })
            ) {
                return;
            }
            sleep(self.timing.poll).await;
        }
    }

    fn facts(
        &self,
        verdict: &Verdict,
        report: Option<&MemoryReport>,
        rss_file: Option<u64>,
    ) -> PlacementFacts {
        let (reported, resident) = placement::votes(self.placement.expectation(), report, rss_file);
        let (verdict, agreeing) = match verdict {
            Verdict::Full | Verdict::FellBack => (PlacementVerdict::Full, Some(true)),
            Verdict::Spilled(_) => (PlacementVerdict::Spilled, Some(false)),
            Verdict::Unknown(_) => (PlacementVerdict::Unknown, None),
        };
        PlacementFacts {
            verdict,
            signals: [
                (PlacementSignal::MemoryReport, reported),
                (PlacementSignal::RssFile, resident),
            ]
            .into_iter()
            .filter(|(_, vote)| agreeing.is_some() && *vote == agreeing)
            .map(|(signal, _)| signal)
            .collect(),
            worker_vram_bytes: None,
            expected_vram_bytes: None,
            rss_file_bytes: rss_file,
            gpu_free_bytes: None,
        }
    }

    fn placement_message(&self, verdict: &Verdict) -> String {
        let model = &self.router.model_id;
        let gpu = self.placement.expectation().gpu_noun();
        match verdict {
            Verdict::Spilled(
                evidence @ (Evidence::DeviceShort { .. } | Evidence::DeviceVramShort { .. }),
            ) => {
                format!("llama.cpp put part of {model} on the CPU: {evidence}")
            }
            Verdict::Spilled(evidence) => format!(
                "llama.cpp loaded {model} with part of it on the CPU instead of the {gpu} ({evidence})"
            ),
            Verdict::Unknown(evidence) => format!(
                "Quip could not confirm that llama.cpp loaded {model} entirely on the {gpu} ({evidence})"
            ),
            Verdict::Full | Verdict::FellBack => String::new(),
        }
    }
}

impl Oracle for LlamaOracle {
    type Load = LlamaLoad;

    fn loaded_worker(&self) -> Option<(u32, u64)> {
        self.loaded_worker.map(|worker| (worker.pid, worker.start))
    }

    fn provider(&self) -> &OpenAiProvider {
        &self.provider
    }

    fn check_gpu_choice(&self) -> Result<(), OracleError> {
        if self.gpu_choice.as_ref().is_some_and(|current| !current()) {
            return Err(OracleError::Backend(GPU_CHOICE_CHANGED.into()));
        }
        Ok(())
    }

    /// The router refuses to count tokens for a model that is not loaded,
    /// and starts no worker for the request, so the model loads first. The
    /// GPU is checked before the load request, as in [`Oracle::load`].
    async fn ready_to_count(&mut self) -> Result<(), OracleError> {
        self.started = None;
        self.started = Some(self.start_load().await?);
        Ok(())
    }

    /// Load the model explicitly, unless [`Oracle::ready_to_count`] already
    /// did, check its placement, read the router's memory figures and answer
    /// `warmup`. The GPU is checked first, and a load it refuses fails with
    /// [`OracleError::Gpu`] without a load request. A load that is not on the
    /// GPU in full is unloaded and fails, unless the router measures partial
    /// offload.
    async fn load(&mut self, warmup: &RecallPrompt) -> Result<LlamaLoad, OracleError> {
        let StartedLoad { mark, load_time } = match self.started.take() {
            Some(started) => started,
            None => self.start_load().await?,
        };
        let worker = self.placement.worker(self.router_pid).await;
        let report = self.placement.report_after(mark).await;
        if !self.placement.cache_matches(report.as_ref()) {
            self.unload().await;
            return Err(OracleError::Backend(
                "The worker did not confirm the expected q8_0 context allocation.".into(),
            ));
        }
        let rss_file = match worker {
            Some(worker) => self.placement.rss_file(worker).await,
            None => None,
        };
        let verdict = self.placement.classify(report.as_ref(), rss_file, &[]);
        let facts = self.facts(&verdict, report.as_ref(), rss_file);
        let memory = self.memory().await;
        if let Some((_, need)) = &self.gpu
            && let Some(pool) = &need.pool
            && (worker.is_none()
                || memory.effective.map(|row| row.context_tokens) != Some(pool.physical_tokens)
                || report
                    .as_ref()
                    .is_none_or(|row| !row.matches_pool(&pool.context_bytes)))
        {
            self.unload().await;
            return Err(OracleError::Backend(
                "The probe worker did not confirm its context size and cache on every GPU.".into(),
            ));
        }
        // A load that fit only without pipeline parallelism did not fit.
        if verdict == Verdict::FellBack {
            self.unload().await;
            return Err(OracleError::PipelineFellBack);
        }
        if verdict != Verdict::Full && !self.partial_offload {
            self.unload().await;
            return Err(OracleError::Placement {
                facts,
                message: self.placement_message(&verdict),
            });
        }
        let warmup = self.ask(warmup).await?;
        if worker.is_some() && self.placement.worker(self.router_pid).await != worker {
            self.unload().await;
            return Err(OracleError::Backend(
                "The probe worker changed during warmup.".into(),
            ));
        }
        self.loaded_worker = worker;
        self.overlap_polls = devices::Polls::default();
        Ok(LlamaLoad {
            load_time,
            worker_pid: worker.map(|worker| worker.pid),
            placement: facts,
            reported_gpu_model_bytes: report.as_ref().map(MemoryReport::gpu_model),
            reported_host_model_bytes: report.as_ref().map(MemoryReport::host_model),
            device_memory: report.as_ref().map_or_else(Vec::new, |report| {
                report
                    .devices
                    .iter()
                    .enumerate()
                    .map(|(index, row)| ProbeDeviceMemory {
                        cuda_index: index as u32,
                        model: Some(row.model),
                        context: row.context,
                        compute: row.compute,
                        worker_mib: None,
                        free_mib: None,
                    })
                    .collect()
            }),
            host_compute: report.as_ref().and_then(|report| report.host.compute),
            memory,
            warmup,
        })
    }

    /// Send `prompt`, which generates its full output past any
    /// end-of-sequence token. A worker that exits during the request reports
    /// its exit code.
    async fn ask(&mut self, prompt: &RecallPrompt) -> Result<Answer, OracleError> {
        // Even an interrupted prompt makes a subsequent worker peak
        // incomparable with the previous overlap trial.
        self.overlap_polls = devices::Polls::default();
        self.admit_prompt().await?;
        match collect(&self.provider, prompt).await {
            Ok(answer) => Ok(answer),
            Err(error) => Err(match self.router.state().await {
                Ok(ModelState::Failed { exit_code }) => OracleError::WorkerExited { exit_code },
                Ok(ModelState::Unloaded) => OracleError::Evicted,
                _ => error.into(),
            }),
        }
    }
}

/// The memory figures of `model_id` in a `GET /v1/models` response.
fn router_memory(bytes: &[u8], model_id: &str) -> RouterMemory {
    // Accept new fields, but require objects at every level. A value's
    // position in an array cannot establish its meaning.
    #[derive(Deserialize)]
    struct Models {
        data: Vec<Model>,
        #[serde(flatten)]
        _other: serde::de::IgnoredAny,
    }
    #[derive(Deserialize)]
    struct Model {
        id: String,
        #[serde(default)]
        memory: Option<Memory>,
        #[serde(flatten)]
        _other: serde::de::IgnoredAny,
    }
    #[derive(Deserialize)]
    struct Memory {
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        min: Option<Measured>,
        #[serde(default)]
        effective: Option<Measured>,
        #[serde(flatten)]
        _other: serde::de::IgnoredAny,
    }
    #[derive(Deserialize)]
    struct Measured {
        n_ctx: u64,
        devices: Vec<Device>,
        #[serde(flatten)]
        _other: serde::de::IgnoredAny,
    }
    #[derive(Deserialize)]
    struct Device {
        kind: String,
        name: String,
        model: u64,
        context: u64,
        compute: u64,
        #[serde(flatten)]
        _other: serde::de::IgnoredAny,
    }

    let device_memory = |measured: Measured| {
        let mut figures = DeviceMemory {
            context_tokens: measured.n_ctx,
            gpu_bytes: 0,
            host_bytes: 0,
        };
        for device in measured.devices {
            let bytes = device
                .model
                .saturating_add(device.context)
                .saturating_add(device.compute);
            match (device.kind.as_str(), device.name.as_str()) {
                ("device", name) if name.starts_with("CUDA") => {
                    figures.gpu_bytes = figures.gpu_bytes.saturating_add(bytes);
                }
                ("host", _) => figures.host_bytes = figures.host_bytes.saturating_add(bytes),
                _ => {}
            }
        }
        figures
    };
    let Ok(models) = serde_json::from_slice::<Models>(bytes) else {
        return RouterMemory::default();
    };
    let mut matching = models.data.into_iter().filter(|model| model.id == model_id);
    let Some(memory) = matching.next().and_then(|model| model.memory) else {
        return RouterMemory::default();
    };
    if matching.next().is_some() {
        return RouterMemory::default();
    };
    RouterMemory {
        measured: memory.status.as_deref() == Some("measured"),
        min: memory.min.map(device_memory),
        effective: memory.effective.map(device_memory),
    }
}

#[cfg(test)]
mod tests;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(crate) use tests::{DedicatedFixture, PendingPair};
