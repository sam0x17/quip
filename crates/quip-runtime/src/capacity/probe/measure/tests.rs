//! Probe runs through the controller against simulated probe engines,
//! samplers and production, on a manual clock.

mod overlap;
mod rows;
mod status;

use super::*;
use crate::capacity::{
    AppliedCapacity, CAPACITY_RECORD_SCHEMA_VERSION, CapacityProfile, CapacityReceipt,
    CapacityTarget, HostFact, InstancePolicy, PlacementFacts, PlacementVerdict, ProbeAlternative,
    ProbeConditions, ProbePhase, ProbeRun, ProbeStep, ProbeStepKind, ProbeStepOutcome,
    ReceiptLookup, current_receipt, fingerprint,
    host::{
        linux::{MemInfo, VmStat},
        mac::ProcessFootprint,
    },
    plan::{
        GIB, MIB, ProjectorPlacement, QWEN4_B13085_OVERHEAD, QWEN4_MAC_INSTANCE_ESTIMATE, VramModel,
    },
    probe::{
        Clock, GpuRefusal, GuardRejection, LoadPrediction, MacSample, ManualClock, ProbeController,
        ProbeHost, ProbeMode, ProbeOutcome, ProbeProgress, ProbeRequest, ProductionError,
        decision::{MAX_DETAIL_BYTES, MAX_METHOD_BYTES, MAX_RUN_DETAIL_BYTES, receipt_method},
        mac_probe_budget,
        recovery::{recover, recovery_plan},
        sample::{GpuProcess, GpuSample, LinuxSample, Neighbor},
        search::{VALIDATION_MARGIN_TOKENS, step_down, step_up},
    },
    read_probe_run, read_receipt, read_report, write_applied, write_probe_run, write_receipt,
};
use quip_models::catalog::{MODEL_CATALOG, linux_ladder};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const MAC_PID: u32 = 4_242;
const WORKER_PID: u32 = 5_001;
const ROUTER_PID: u32 = 5_000;
const MODEL_LIMIT: u64 = 1_048_576;

fn lock<T>(shared: &Arc<Mutex<T>>) -> std::sync::MutexGuard<'_, T> {
    shared.lock().unwrap()
}

/// What happens at one of a simulated engine's loads or requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Twist {
    cancel: bool,
    /// The step takes this long on the clock, slowly enough for the step
    /// runner to sample during it.
    slow: Option<Duration>,
}

fn twist_at(twists: &[(usize, Twist)], index: usize) -> Twist {
    twists
        .iter()
        .find(|(at, _)| *at == index)
        .map(|(_, twist)| *twist)
        .unwrap_or_default()
}

/// What `twist` does to a simulated engine's load or request. Each first
/// yields once, as a real engine's always waits on the backend, so a
/// progress watcher sees the update the measurement published before the
/// step; otherwise only the sampler's blocking reads yield, and when both
/// finish before their first poll the watcher misses the update.
async fn apply(twist: Twist, clock: &ManualClock, cancel: &ProbeCancel) {
    tokio::task::yield_now().await;
    if twist.cancel {
        cancel.cancel();
    }
    if let Some(duration) = twist.slow {
        clock.advance(duration);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn answer(prompt: u64, recalled: bool, prefill: f64, decode: f64) -> Answer {
    let first_token = Duration::from_secs_f64(prompt as f64 / prefill);
    Answer {
        recalled,
        complete: true,
        prompt_tokens: Some(prompt),
        counted_tokens: prompt,
        output_tokens: Some(256),
        first_token: Some(first_token),
        elapsed: first_token + Duration::from_secs_f64(255.0 / decode),
    }
}

#[test]
fn prefill_rate_requires_a_positive_first_token_duration() {
    let mut sample = answer(100, true, 200.0, 20.0);
    assert_eq!(prefill_rate(&sample), Some(200.0));
    sample.first_token = Some(Duration::ZERO);
    assert_eq!(prefill_rate(&sample), None);
    sample.first_token = None;
    assert_eq!(prefill_rate(&sample), None);
}

fn identity(pid: u32) -> ProbeEngine {
    ProbeEngine {
        pid,
        start_time: 1,
        executable: "/fake engines/bin/engine".into(),
        generation: "/fake engines/probe-generation".into(),
    }
}

// The simulated Mac: a probe oMLX engine whose footprint is `R` plus `s`
// per prompt token, behind a memory guard, on a 128 GiB host.

#[derive(Clone)]
struct MacScript {
    memory_bytes: u64,
    free_percent: u8,
    unloaded: u64,
    resident: u64,
    prior: crate::capacity::plan::InstanceCost,
    calibration_bytes_per_token: u64,
    validation_bytes_per_token: u64,
    /// The guard's bytes per token and limit.
    guard: Option<(u64, u64)>,
    guard_abort_above: Option<u64>,
    recall_limit: Option<u64>,
    /// Requests above this many tokens break the memory contract.
    abort_above: Option<u64>,
    stop_twist: Twist,
    /// The first this many requests above 131,072 tokens see another
    /// backend load a model.
    neighbor_loads: u32,
    prefill: f64,
    decode: f64,
    load_twists: Vec<(usize, Twist)>,
    ask_twists: Vec<(usize, Twist)>,
}

impl Default for MacScript {
    fn default() -> Self {
        Self {
            memory_bytes: 128 * GIB,
            free_percent: 85,
            unloaded: 256 * MIB,
            // `R` is 58 GiB with the engine's own footprint.
            resident: 58 * GIB - 256 * MIB,
            prior: QWEN4_MAC_INSTANCE_ESTIMATE,
            calibration_bytes_per_token: 64 * 1024,
            validation_bytes_per_token: 64 * 1024,
            guard: None,
            guard_abort_above: None,
            recall_limit: None,
            abort_above: None,
            stop_twist: Twist::default(),
            neighbor_loads: 0,
            // Leave room for all six recall attempts in search tests.
            // Timing tests set the slower measured rates explicitly.
            prefill: 4_500.0,
            decode: 40.0,
            load_twists: Vec::new(),
            ask_twists: Vec::new(),
        }
    }
}

impl MacScript {
    /// `B` for the gate's free level and the engine's footprint before
    /// its load.
    fn budget(&self) -> u64 {
        mac_probe_budget(self.memory_bytes, self.free_percent, self.unloaded).bytes
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MacStartFault {
    NoSession,
    NotReady,
    CancelReadiness,
}

struct MacWorld {
    script: MacScript,
    clock: Arc<ManualClock>,
    cancel: ProbeCancel,
    running: Option<EngineSpec>,
    loaded: bool,
    current: u64,
    /// A request's peak, which the next sample catches.
    pending: Option<u64>,
    lifetime: u64,
    neighbor_loading: bool,
    asks: Vec<u64>,
    loads: usize,
    starts: Vec<EngineSpec>,
    first_stop: Option<std::time::Instant>,
    rows: Option<(u8, u64)>,
    start_fault: Option<(usize, MacStartFault)>,
    /// A low free level on this load and its reported peak, if readable.
    load_pressure: Option<(usize, Option<u64>)>,
    refuse_stop_at: Option<usize>,
}

impl MacWorld {
    fn identity(&self) -> Option<ProbeEngine> {
        // Reuse the PID, but distinguish the row engine from the first one.
        self.running.map(|_| ProbeEngine {
            start_time: self.starts.len() as u64,
            ..identity(MAC_PID)
        })
    }

    fn resident(&self) -> u64 {
        let spec = self.running.expect("an engine runs");
        let one = if spec.ple_ssd_offload {
            self.script.resident / 2
        } else {
            self.script.resident
        };
        self.script.unloaded + one * u64::from(spec.instances)
    }
}

type Shared<T> = Arc<Mutex<T>>;

struct MacSampler(Shared<MacWorld>);

impl Sampler for MacSampler {
    type Sample = MacSample;

    fn interval(&self) -> Duration {
        Duration::from_millis(1)
    }

    fn sample(&mut self) -> MacSample {
        let mut world = lock(&self.0);
        world.clock.advance(Duration::from_millis(250));
        let mut footprint = world.running.map(|_| {
            let current = world.pending.take().unwrap_or(world.current);
            ProcessFootprint {
                current_bytes: current,
                lifetime_max_bytes: Some(world.lifetime),
            }
        });
        let mut free_percent = world.script.free_percent;
        if world.loaded
            && let Some((load, peak)) = world.load_pressure
            && load == world.loads
        {
            world.load_pressure = None;
            free_percent = 11;
            footprint = peak.map(|bytes| ProcessFootprint {
                current_bytes: world.current,
                lifetime_max_bytes: Some(bytes),
            });
        }
        let neighbor = if std::mem::take(&mut world.neighbor_loading) {
            Neighbor::Running {
                loaded_models: 0,
                loading_models: 1,
                requests: 0,
            }
        } else {
            Neighbor::Absent
        };
        MacSample {
            at: world.clock.now(),
            free_percent: Some(free_percent),
            swap_used_bytes: Some(0),
            engine: world.running.map(|_| MAC_PID),
            footprint,
            neighbor,
        }
    }
}

impl ProbeSampler for MacSampler {
    fn watch(&mut self, _: Watched) {}
}

struct MacEngines(Shared<MacWorld>);

impl ProbeEngines for MacEngines {
    type Session = MacSession;

    fn planned_rows(&self) -> Option<(u8, u64)> {
        lock(&self.0).rows
    }

    fn has_pending_engine(&self) -> bool {
        lock(&self.0).running.is_some()
    }

    fn pending_identity(&self) -> Option<ProbeEngine> {
        lock(&self.0).identity()
    }

    async fn start(&mut self, spec: EngineSpec) -> Result<StartedEngine<MacSession>, OracleError> {
        let mut world = lock(&self.0);
        world.starts.push(spec);
        world.running = Some(spec);
        world.loaded = false;
        world.current = world.script.unloaded;
        world.lifetime = world.script.unloaded;
        world.pending = None;
        if world.start_fault == Some((world.starts.len(), MacStartFault::NoSession)) {
            return Err(OracleError::Backend("no session after spawn".into()));
        }
        // Simulate an executable change between spawn and readiness.
        // A failed stop after readiness must leave the server on record.
        let mut identity = world.identity().unwrap();
        if world.start_fault.is_none() && world.refuse_stop_at == Some(world.starts.len()) {
            identity.executable = "/fixture/launcher".into();
        }
        Ok(StartedEngine {
            session: MacSession(Arc::clone(&self.0)),
            identity: Some(identity),
            processes: Watched {
                engine: Some(MAC_PID),
                worker: None,
            },
        })
    }

    async fn wait_ready(&mut self) -> Result<(), OracleError> {
        {
            let world = lock(&self.0);
            let Some((at, fault)) = world.start_fault else {
                return Ok(());
            };
            if world.starts.len() != at {
                return Ok(());
            }
            match fault {
                MacStartFault::NoSession => panic!("startup failed before readiness"),
                MacStartFault::NotReady => return Err(OracleError::Disconnected),
                MacStartFault::CancelReadiness => world.cancel.cancel(),
            }
        }
        tokio::task::yield_now().await;
        panic!("cancellation should drop the readiness wait")
    }

    async fn checked_stop(&mut self) -> bool {
        {
            let mut world = lock(&self.0);
            if world.refuse_stop_at == Some(world.starts.len()) {
                world.refuse_stop_at = None;
                return false;
            }
        }
        self.stop().await;
        true
    }

    async fn stop(&mut self) {
        let mut world = lock(&self.0);
        world.running = None;
        world.loaded = false;
        if let Some(duration) = world.script.stop_twist.slow {
            world.clock.advance(duration);
        }
        if world.script.stop_twist.cancel {
            world.cancel.cancel();
        }
        world.first_stop.get_or_insert_with(std::time::Instant::now);
    }
}

struct MacSession(Shared<MacWorld>);

impl ProbeSession for MacSession {
    async fn load(&mut self) -> Result<Loaded, OracleError> {
        let (twist, clock, cancel) = {
            let mut world = lock(&self.0);
            world.loads += 1;
            let twist = twist_at(&world.script.load_twists, world.loads - 1);
            (twist, Arc::clone(&world.clock), world.cancel.clone())
        };
        apply(twist, &clock, &cancel).await;
        let mut world = lock(&self.0);
        world.clock.advance(Duration::from_secs(21));
        let resident = world.resident();
        world.current = resident;
        world.lifetime = world.lifetime.max(resident);
        world.pending = Some(resident);
        world.loaded = true;
        let script = &world.script;
        Ok(Loaded {
            load_time: Duration::from_secs(21),
            warmup: answer(11_264, true, script.prefill, script.decode),
            guard_ceiling_bytes: Some(99 * GIB),
            worker_pid: None,
            effective_context_tokens: None,
            placement: None,
            device_memory: Vec::new(),
            host_compute: None,
        })
    }

    async fn ask(&mut self, prompt: u64, mode: super::RecallMode) -> Result<Answer, OracleError> {
        assert_eq!(
            mode == super::RecallMode::FullContext,
            prompt == quip_types::FULL_CONTEXT_MAX_INPUT
        );
        let (twist, clock, cancel) = {
            let mut world = lock(&self.0);
            world.asks.push(prompt);
            let twist = twist_at(&world.script.ask_twists, world.asks.len() - 1);
            (twist, Arc::clone(&world.clock), world.cancel.clone())
        };
        apply(twist, &clock, &cancel).await;
        let mut world = lock(&self.0);
        let resident = world.resident();
        let script = world.script.clone();
        if script.guard_abort_above.is_some_and(|n| prompt > n) {
            // oMLX stopped an admitted request between footprint samples.
            return Err(OracleError::Guard(GuardRejection {
                aborted: true,
                estimated_bytes: Some(90_000_000_000),
                ..GuardRejection::default()
            }));
        }
        if let Some((per_token, limit)) = script.guard {
            let estimated = resident + per_token * prompt;
            if estimated > limit {
                return Err(OracleError::Guard(GuardRejection {
                    aborted: false,
                    estimated_bytes: Some(estimated),
                    limit_bytes: Some(limit),
                    current_bytes: Some(resident),
                    kv_bytes: Some(per_token * prompt),
                    ceiling_bytes: Some(limit + 3 * GIB),
                    margin_bytes: Some(3 * GIB),
                }));
            }
        }
        let per_token = if prompt > 131_072 {
            script.validation_bytes_per_token
        } else {
            script.calibration_bytes_per_token
        };
        let peak = match script.abort_above {
            // A threshold crossing just over budget. Tests for larger
            // overruns set the actual per-token cost at depth instead.
            Some(above) if prompt > above => script.budget() + MIB,
            _ => resident + per_token * prompt,
        };
        if prompt > 131_072 && world.script.neighbor_loads > 0 {
            world.script.neighbor_loads -= 1;
            world.neighbor_loading = true;
        }
        world
            .clock
            .advance(Duration::from_secs_f64(prompt as f64 / script.prefill));
        world.pending = Some(peak);
        world.lifetime = world.lifetime.max(peak);
        world.current = resident;
        let recalled = script.recall_limit.is_none_or(|limit| prompt <= limit);
        Ok(answer(prompt, recalled, script.prefill, script.decode))
    }
}

struct MacProbe {
    world: Shared<MacWorld>,
    measurement: MacMeasurement<MacEngines, MacSampler>,
}

fn mac_probe(script: MacScript, instances: InstancePolicy, include_offload: bool) -> MacProbe {
    let clock = Arc::new(ManualClock::at(Duration::from_secs(1_000)));
    let world = Arc::new(Mutex::new(MacWorld {
        script: script.clone(),
        clock: Arc::clone(&clock),
        cancel: ProbeCancel::new(),
        running: None,
        loaded: false,
        current: 0,
        pending: None,
        lifetime: 0,
        neighbor_loading: false,
        asks: Vec::new(),
        loads: 0,
        starts: Vec::new(),
        first_stop: None,
        rows: None,
        start_fault: None,
        load_pressure: None,
        refuse_stop_at: None,
    }));
    let measurement = MacMeasurement::new(
        MacEngines(Arc::clone(&world)),
        MacSampler(Arc::clone(&world)),
        clock,
        MacProbeInputs {
            os_reserve_percent: 25,
            context_pin: None,
            memory_bytes: script.memory_bytes,
            model_limit: MODEL_LIMIT,
            instances,
            estimate: script.prior,
            include_offload,
        },
    );
    MacProbe { world, measurement }
}

// The simulated GPU: a 24,066 MiB RTX 4090 whose llama.cpp worker needs
// a share of the VRAM model's prediction.

#[derive(Clone)]
struct LinuxScript {
    split_warmup: Option<Answer>,
    /// Allocation limits for the fake sampler's CUDA order.
    limits_mib: Option<Vec<Option<u64>>>,
    /// One reading on the last card, indexed by requests sent (zero
    /// during warmup). Subsequent samples use the worker's usual size.
    worker_readings_mib: Vec<(usize, u64)>,
    /// A GPU exclusion on the first load, or a reduction during recall.
    change_after_recall: Option<bool>,
    replies: Vec<Answer>,
    idle_free_mib: u64,
    /// The worker's real VRAM as a share of the planning prediction.
    truth_percent: u64,
    spilled_prefill: f64,
    shallow_decode: f64,
    /// Decode at depth as a share of shallow decode.
    deep_percent: u64,
    /// Another compute process appears at this load.
    foreign_at_load: Option<usize>,
    prediction: LoadPrediction,
    /// How a load's placement is reported, by load: full by default.
    placements: Vec<(usize, Placed)>,
    load_twists: Vec<(usize, Twist)>,
    ask_twists: Vec<(usize, Twist)>,
    /// `--allow-partial-offload`: a router started for it fits a load
    /// that does not fit the GPU with part of the model on the CPU.
    partial_offload: bool,
    available_gib: u64,
    /// What the loaded worker reports when asked for the model limit.
    full_window: Option<u64>,
    /// Free GPU memory at warmup, before the post-load sample.
    warmup_free_mib: Option<u64>,
    short_spill: bool,
    miss_markers: bool,
    /// Decode of a load partly on the CPU, near the start and at depth, as
    /// a share of the same on the GPU.
    spilled_decode_percent: u64,
    /// One copy split by layers across two GPUs instead of one GPU.
    split: Option<TwoGpus>,
    /// The router's own admission refuses its start, by start.
    start_refusals: Vec<(usize, GpuRefusal)>,
}

/// Two RTX 4090s that hold one copy of the Q3_K_M weights split by layers,
/// 20 and 22 layer slots, as the probe's routers launch them.
#[derive(Clone, Copy)]
struct TwoGpus {
    idle_free_mib: [u64; 2],
    /// Each GPU's worker share as a share of its planned share, per mille.
    truth_per_mille: [u64; 2],
}

const SPLIT_LABELS: [&str; 2] = ["GPU 0 (GPU-e97ced9a…)", "GPU 1 (GPU-f3a81c52…)"];

fn two_gpu_split() -> ProbeSplit {
    use crate::capacity::plan::split::{PIPELINE_MODE, SplitDevice, plan_split};
    let layout = *quip_models::catalog::linux_model_files(&MODEL_CATALOG[0])
        .weights_bytes
        .layer_layout
        .unwrap();
    let devices: Vec<SplitDevice> = [
        "GPU-e97ced9a-61b4-0000-0000-000000000001",
        "GPU-f3a81c52-07d9-0000-0000-000000000002",
    ]
    .into_iter()
    .map(|uuid| SplitDevice {
        uuid: uuid.into(),
        memory_total_mib: 24_564,
    })
    .collect();
    let plan = plan_split(
        &devices,
        &layout,
        q3().projector_bytes,
        &QWEN4_B13085_OVERHEAD,
        PIPELINE_MODE,
        MODEL_LIMIT,
    );
    ProbeSplit {
        layout,
        counts: plan.counts,
        pipeline: PIPELINE_MODE,
        devices: plan
            .devices
            .into_iter()
            .zip(SPLIT_LABELS)
            .map(|(share, label)| SplitGpu {
                uuid: share.uuid,
                label: label.into(),
                memory_total_mib: Some(24_564),
                blocks: share.blocks,
                load: share.load,
            })
            .collect(),
    }
}

/// Each GPU's worker VRAM at `context`, and its weights.
fn split_shares(two: TwoGpus, context: u64) -> Vec<(u64, u64)> {
    let split = two_gpu_split();
    split
        .devices
        .iter()
        .zip(two.truth_per_mille)
        .map(|(gpu, per_mille)| {
            let share = |context| {
                q3().predict_device(&split.layout, &gpu.load, context) / 1_000 * per_mille
            };
            (share(context), share(0))
        })
        .collect()
}

/// How a simulated router reports a load's placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placed {
    /// The load succeeds with this verdict.
    Reported(PlacementVerdict),
    /// The load succeeds without placement facts.
    Missing,
    /// The oracle unloads the model and fails the load as spilled.
    Refused,
    /// The oracle unloads the model because llama.cpp turned pipeline
    /// parallelism off for the split load.
    FellBack,
}

fn placement(verdict: PlacementVerdict) -> PlacementFacts {
    PlacementFacts {
        verdict,
        signals: Vec::new(),
        worker_vram_bytes: None,
        expected_vram_bytes: None,
        rss_file_bytes: Some(512 * MIB),
        gpu_free_bytes: None,
    }
}

impl Default for LinuxScript {
    fn default() -> Self {
        Self {
            split_warmup: None,
            limits_mib: None,
            worker_readings_mib: Vec::new(),
            change_after_recall: None,
            replies: Vec::new(),
            idle_free_mib: 24_066,
            truth_percent: 100,
            spilled_prefill: 1_600.0,
            shallow_decode: 120.0,
            deep_percent: 90,
            foreign_at_load: None,
            prediction: LoadPrediction {
                file_bytes: 18_500_000_000,
                resident_bytes: Some(18_500_000_000),
                unknown: None,
            },
            placements: Vec::new(),
            load_twists: Vec::new(),
            ask_twists: Vec::new(),
            partial_offload: false,
            available_gib: 48,
            full_window: Some(MODEL_LIMIT),
            warmup_free_mib: None,
            short_spill: false,
            miss_markers: false,
            spilled_decode_percent: 60,
            split: None,
            start_refusals: Vec::new(),
        }
    }
}

fn q3() -> VramModel {
    let tier = *linux_ladder(&MODEL_CATALOG[0])
        .iter()
        .find(|tier| tier.id == "Q3_K_M")
        .unwrap();
    VramModel::for_tier(&tier, ProjectorPlacement::Pinned, QWEN4_B13085_OVERHEAD).unwrap()
}

#[derive(Clone, Copy, Debug)]
enum WorkerFault {
    ForeignJob,
    LowMemory,
    Cancel,
    Timeout,
}

struct LinuxWorld {
    identified: bool,
    first_worker_fault: Option<WorkerFault>,
    /// Refuse the first stop of this router (one-based start number).
    refuse_stop_at: Option<usize>,
    cancel_before_spawn: bool,
    fail_after_optional_spawn: bool,
    cancel_on_stop: bool,
    check_stopping: Option<tokio::sync::watch::Receiver<ProbeProgress>>,
    script: LinuxScript,
    caches: Vec<crate::capacity::elastic::KvCache>,
    clock: Arc<ManualClock>,
    cancel: ProbeCancel,
    running: Option<u64>,
    /// The running router lets llama.cpp fit the model.
    partial: bool,
    /// The running load is partly on the CPU.
    spilled: bool,
    worker_vram: Option<u64>,
    /// Each GPU's worker VRAM of a split.
    shares: Option<Vec<u64>>,
    foreign: bool,
    /// Every load's context and whether it fit.
    loads: Vec<(u64, bool)>,
    asks: Vec<u64>,
    starts: usize,
}

struct LinuxSampler(Shared<LinuxWorld>);

impl Sampler for LinuxSampler {
    type Sample = LinuxSample;

    fn interval(&self) -> Duration {
        Duration::from_millis(1)
    }

    fn sample(&mut self) -> LinuxSample {
        let mut world = lock(&self.0);
        world.clock.advance(Duration::from_secs(1));
        let fault = if world.identified {
            world.first_worker_fault.take()
        } else {
            None
        };
        let available_gib = match fault {
            Some(WorkerFault::LowMemory) => 7,
            _ => world.script.available_gib,
        };
        match fault {
            Some(WorkerFault::Cancel) => world.cancel.cancel(),
            Some(WorkerFault::Timeout) => world.clock.advance(Duration::from_secs(3_600)),
            _ => {}
        }
        let warmup = if world.worker_vram.is_some() || world.shares.is_some() {
            world.script.warmup_free_mib.take()
        } else {
            None
        };
        let foreign = |gpu: Option<&str>| {
            if world.foreign || matches!(fault, Some(WorkerFault::ForeignJob)) {
                vec![GpuProcess {
                    pid: 48_213,
                    name: Some("python3".into()),
                    used_mib: Some(9_216),
                    gpu: gpu.map(Into::into),
                }]
            } else {
                Vec::new()
            }
        };
        let mut gpus = if let Some(two) = world.script.split {
            // The worker on each GPU; another job shows up on GPU 1.
            (0..2)
                .map(|index| {
                    let label = SPLIT_LABELS[index];
                    let share = world.shares.as_ref().map(|shares| shares[index]);
                    GpuSample {
                        label: Some(label.into()),
                        free_mib: warmup.filter(|_| index == 1).or(Some(
                            (two.idle_free_mib[index] * MIB).saturating_sub(share.unwrap_or(0))
                                / MIB,
                        )),
                        utilization_percent: Some(0),
                        temperature_c: Some(if index == 0 { 54 } else { 67 }),
                        owned: share
                            .map(|vram| {
                                vec![GpuProcess {
                                    pid: WORKER_PID,
                                    name: None,
                                    used_mib: Some(vram.div_ceil(MIB)),
                                    gpu: Some(label.into()),
                                }]
                            })
                            .unwrap_or_default(),
                        foreign: if index == 1 {
                            foreign(Some(label))
                        } else {
                            Vec::new()
                        },
                    }
                })
                .collect()
        } else {
            let idle = world.script.idle_free_mib * MIB;
            let used = world.worker_vram.unwrap_or(0);
            vec![GpuSample {
                label: None,
                free_mib: Some(warmup.unwrap_or(idle.saturating_sub(used) / MIB)),
                utilization_percent: Some(0),
                temperature_c: Some(63),
                owned: world
                    .worker_vram
                    .map(|vram| {
                        vec![GpuProcess {
                            pid: WORKER_PID,
                            name: None,
                            used_mib: Some(vram.div_ceil(MIB)),
                            gpu: None,
                        }]
                    })
                    .unwrap_or_default(),
                foreign: foreign(None),
            }]
        };
        if let Some(&(asks, used)) = world.script.worker_readings_mib.first()
            && asks == world.asks.len()
            && let Some(card) = gpus.last_mut()
            && let Some(worker) = card.owned.first_mut()
        {
            world.script.worker_readings_mib.remove(0);
            let idle = world
                .script
                .split
                .map_or(world.script.idle_free_mib, |two| two.idle_free_mib[1]);
            worker.used_mib = Some(used);
            card.free_mib = Some(idle.saturating_sub(used));
        }
        LinuxSample {
            at: world.clock.now(),
            gpus: Some(gpus),
            memory: Some(MemInfo {
                total_kib: Some(64_u64.max(world.script.available_gib) * 1024 * 1024),
                available_kib: Some(available_gib * 1024 * 1024),
                swap_total_kib: Some(0),
                swap_free_kib: Some(0),
            }),
            pressure: None,
            vmstat: Some(VmStat {
                pswpin: 0,
                pswpout: 0,
            }),
            worker: None,
        }
    }
}

impl ProbeSampler for LinuxSampler {
    fn watch(&mut self, watched: Watched) {
        assert!(watched.worker.is_none());
        lock(&self.0).identified = false;
    }

    fn watch_loaded(&mut self, watched: Watched, worker: Option<(u32, u64)>) {
        assert_eq!(worker, Some((WORKER_PID, 1_000)));
        lock(&self.0).identified = watched.worker == Some(WORKER_PID);
    }
}

struct Routers(Shared<LinuxWorld>);

impl ProbeEngines for Routers {
    type Session = Router;

    fn has_pending_engine(&self) -> bool {
        lock(&self.0).running.is_some()
    }

    fn pending_identity(&self) -> Option<ProbeEngine> {
        self.has_pending_engine().then(|| identity(ROUTER_PID))
    }

    fn gpu_choice_current(&self) -> bool {
        let world = lock(&self.0);
        match world.script.change_after_recall {
            None => true,
            Some(false) => world.loads.is_empty(),
            Some(true) => world.asks.is_empty(),
        }
    }

    async fn start(&mut self, spec: EngineSpec) -> Result<StartedEngine<Router>, OracleError> {
        if lock(&self.0).cancel_before_spawn {
            // GPU admission is still pending. The next poll would spawn.
            lock(&self.0).cancel.cancel();
            tokio::task::yield_now().await;
        }
        let mut world = lock(&self.0);
        world.caches.push(spec.kv_cache);
        world.starts += 1;
        let start = world.starts - 1;
        if let Some((_, refusal)) = world
            .script
            .start_refusals
            .iter()
            .find(|(at, _)| *at == start)
        {
            return Err(OracleError::Gpu(refusal.clone()));
        }
        world.running = Some(spec.context_tokens);
        world.partial = spec.partial_offload;
        world.spilled = false;
        world.worker_vram = None;
        world.shares = None;
        if world.partial && world.fail_after_optional_spawn {
            return Err(OracleError::Backend("no session after spawn".into()));
        }
        Ok(StartedEngine {
            session: Router(Arc::clone(&self.0)),
            identity: Some(identity(ROUTER_PID)),
            processes: Watched {
                engine: Some(ROUTER_PID),
                worker: None,
            },
        })
    }

    async fn stop(&mut self) {
        let mut world = lock(&self.0);
        if world.cancel.is_cancelled()
            && let Some(updates) = world.check_stopping.take()
        {
            let status = updates.borrow();
            assert_eq!(status.step.detail, "Stopping the probe engine");
            assert!(status.step.eta.is_none() && status.step.estimate.is_none());
            assert!(status.prefill.is_none());
        }
        if world.cancel_on_stop {
            world.cancel.cancel();
        }
        world.running = None;
        world.worker_vram = None;
        world.shares = None;
    }

    async fn checked_stop(&mut self) -> bool {
        {
            let mut world = lock(&self.0);
            if world.running.is_some() && world.refuse_stop_at == Some(world.starts) {
                // A second attempt would succeed, making a premature retry observable.
                world.refuse_stop_at = None;
                return false;
            }
        }
        self.stop().await;
        true
    }
}

struct Router(Shared<LinuxWorld>);

impl ProbeSession for Router {
    fn loaded_worker(&self) -> Option<(u32, u64)> {
        Some((WORKER_PID, 1_000))
    }

    async fn load(&mut self) -> Result<Loaded, OracleError> {
        let (twist, clock, cancel) = {
            let world = lock(&self.0);
            let twist = twist_at(&world.script.load_twists, world.loads.len());
            (twist, Arc::clone(&world.clock), world.cancel.clone())
        };
        apply(twist, &clock, &cancel).await;
        let mut world = lock(&self.0);
        let context = world.running.expect("a router runs");
        let effective_context_tokens = if context == MODEL_LIMIT {
            world.script.full_window
        } else {
            Some(context)
        };
        if world.script.foreign_at_load == Some(world.loads.len()) {
            world.foreign = true;
        }
        world.clock.advance(Duration::from_secs(3));
        let placed = world
            .script
            .placements
            .iter()
            .find(|(at, _)| *at == world.loads.len())
            .map_or(Placed::Reported(PlacementVerdict::Full), |(_, placed)| {
                *placed
            });
        if let Some(two) = world.script.split {
            return split_load(&mut world, two, context, placed, effective_context_tokens);
        }
        let vram = q3().predict(context) / 100 * world.script.truth_percent;
        let fits = vram <= world.script.idle_free_mib * MIB;
        world.loads.push((context, fits));
        if !fits && world.partial {
            // llama.cpp's fit keeps 1 GiB free and puts the rest on the CPU.
            world.spilled = true;
            world.worker_vram = Some((world.script.idle_free_mib - 1_024) * MIB);
            let shallow =
                world.script.shallow_decode * world.script.spilled_decode_percent as f64 / 100.0;
            return Ok(Loaded {
                load_time: Duration::from_secs(3),
                warmup: answer(11_264, true, world.script.spilled_prefill, shallow),
                guard_ceiling_bytes: None,
                worker_pid: Some(WORKER_PID),
                effective_context_tokens,
                placement: Some(placement(PlacementVerdict::Spilled)),
                device_memory: Vec::new(),
                host_compute: None,
            });
        }
        if !fits {
            return Err(OracleError::LoadFailed { exit_code: 1 });
        }
        let placement = match placed {
            Placed::Reported(verdict) => Some(placement(verdict)),
            Placed::Missing => None,
            Placed::Refused => {
                return Err(OracleError::Placement {
                    facts: placement(PlacementVerdict::Spilled),
                    message: "llama.cpp loaded the model with part of it on the CPU".into(),
                });
            }
            Placed::FellBack => return Err(OracleError::PipelineFellBack),
        };
        world.worker_vram = Some(vram);
        let shallow = world.script.shallow_decode;
        Ok(Loaded {
            load_time: Duration::from_secs(3),
            warmup: answer(11_264, true, 7_000.0, shallow),
            guard_ceiling_bytes: None,
            worker_pid: Some(WORKER_PID),
            effective_context_tokens,
            placement,
            device_memory: Vec::new(),
            host_compute: None,
        })
    }

    async fn ask(&mut self, prompt: u64, mode: super::RecallMode) -> Result<Answer, OracleError> {
        assert_eq!(
            mode == super::RecallMode::FullContext,
            prompt == quip_types::FULL_CONTEXT_MAX_INPUT
        );
        let (twist, clock, cancel) = {
            let mut world = lock(&self.0);
            world.asks.push(prompt);
            let twist = twist_at(&world.script.ask_twists, world.asks.len() - 1);
            (twist, Arc::clone(&world.clock), world.cancel.clone())
        };
        apply(twist, &clock, &cancel).await;
        let world = lock(&self.0);
        if let Some(answer) = world.script.replies.get(world.asks.len() - 1) {
            world.clock.advance(answer.elapsed);
            return Ok(answer.clone());
        }
        world
            .clock
            .advance(Duration::from_secs_f64(prompt as f64 / 7_000.0));
        let spilled = if world.spilled {
            world.script.spilled_decode_percent as f64 / 100.0
        } else {
            1.0
        };
        let deep = world.script.shallow_decode * spilled * world.script.deep_percent as f64 / 100.0;
        let counted = if world.spilled && world.script.short_spill {
            32_768
        } else {
            prompt
        };
        Ok(answer(counted, !world.script.miss_markers, 7_000.0, deep))
    }
}

/// A load of a split: it fails when a share does not fit its GPU, and the
/// router's report has a row for each GPU.
fn split_load(
    world: &mut LinuxWorld,
    two: TwoGpus,
    context: u64,
    placed: Placed,
    effective_context_tokens: Option<u64>,
) -> Result<Loaded, OracleError> {
    let shares = split_shares(two, context);
    let fits = shares
        .iter()
        .zip(two.idle_free_mib)
        .all(|((vram, _), idle)| *vram <= idle * MIB);
    world.loads.push((context, fits));
    if !fits {
        return Err(OracleError::LoadFailed { exit_code: 1 });
    }
    let placement = match placed {
        Placed::Reported(verdict) => {
            use crate::capacity::PlacementSignal::{MemoryReport, RssFile};
            Some(PlacementFacts {
                signals: vec![MemoryReport, RssFile],
                ..placement(verdict)
            })
        }
        Placed::Missing => None,
        Placed::Refused => unreachable!("not scripted for a split"),
        Placed::FellBack => return Err(OracleError::PipelineFellBack),
    };
    world.shares = Some(shares.iter().map(|(vram, _)| *vram).collect());
    Ok(Loaded {
        load_time: Duration::from_secs(3),
        warmup: world
            .script
            .split_warmup
            .clone()
            .unwrap_or_else(|| answer(11_264, true, 7_000.0, world.script.shallow_decode)),
        guard_ceiling_bytes: None,
        worker_pid: Some(WORKER_PID),
        effective_context_tokens,
        placement,
        device_memory: shares
            .iter()
            .enumerate()
            .map(|(index, (vram, model))| ProbeDeviceMemory {
                cuda_index: index as u32,
                model: Some(*model),
                context: Some(vram - model),
                compute: None,
                worker_mib: None,
                free_mib: None,
            })
            .collect(),
        host_compute: Some(410 * MIB),
    })
}

struct LinuxProbe {
    world: Shared<LinuxWorld>,
    measurement: LinuxMeasurement<Routers, LinuxSampler>,
    cgroups: tempfile::TempDir,
}

fn linux_probe(script: LinuxScript) -> LinuxProbe {
    linux_probe_on(script, true)
}

/// [`linux_probe`] on a qualified GPU, or on one that
/// `allow_unqualified_gpu` accepted.
fn linux_probe_on(script: LinuxScript, qualified_gpu: bool) -> LinuxProbe {
    let clock = Arc::new(ManualClock::at(Duration::from_secs(1_000)));
    let world = Arc::new(Mutex::new(LinuxWorld {
        identified: false,
        first_worker_fault: None,
        refuse_stop_at: None,
        cancel_before_spawn: false,
        fail_after_optional_spawn: false,
        cancel_on_stop: false,
        check_stopping: None,
        script: script.clone(),
        caches: Vec::new(),
        clock: Arc::clone(&clock),
        cancel: ProbeCancel::new(),
        running: None,
        partial: false,
        spilled: false,
        worker_vram: None,
        shares: None,
        foreign: false,
        loads: Vec::new(),
        asks: Vec::new(),
        starts: 0,
    }));
    let mut measurement = LinuxMeasurement::new(
        Routers(Arc::clone(&world)),
        LinuxSampler(Arc::clone(&world)),
        clock,
        LinuxProbeInputs {
            model: q3(),
            model_limit: MODEL_LIMIT,
            quantization: "Q3_K_M".into(),
            quantizations: Vec::new(),
            prediction: script.prediction,
            last_swap_out_bytes: None,
            qualified_gpu,
            partial_offload: script.partial_offload,
            split: script.split.map(|_| two_gpu_split()),
        },
    );
    if let Some(limits) = script.limits_mib {
        measurement = measurement.with_limits(limits);
    }
    let cgroups = tempfile::tempdir().unwrap();
    let proc = cgroups.path().join(format!("proc/{}", std::process::id()));
    std::fs::create_dir_all(&proc).unwrap();
    std::fs::write(proc.join("cgroup"), "0::/\n").unwrap();
    std::fs::create_dir_all(cgroups.path().join("sys/fs/cgroup")).unwrap();
    measurement.linux = crate::capacity::host::LinuxRoot::at(cgroups.path());
    LinuxProbe {
        world,
        measurement,
        cgroups,
    }
}

// Production, the profiles and the controller.

#[derive(Default)]
struct Production {
    events: Vec<&'static str>,
    /// Dispatch is closed from the drain until it reopens.
    closed: bool,
    hang_drain: bool,
    cancel_in_drain: Option<ProbeCancel>,
    cancel_in_stop: Option<ProbeCancel>,
    stop_error: Option<ProductionError>,
    failed_launches: u32,
    replace_on_failure: Option<(PathBuf, CapacityReceipt)>,
    replace_on_stop: Option<(PathBuf, CapacityReceipt)>,
    hold_on_failure: Option<(
        PathBuf,
        tokio::sync::oneshot::Sender<crate::capacity::ReceiptGuard>,
    )>,
    expect_on_restore: Option<(PathBuf, CapacityReceipt)>,
}

impl ProbeHost for Production {
    async fn drained(&mut self) {
        self.events.push("drained");
        self.closed = true;
        if let Some(cancel) = &self.cancel_in_drain {
            cancel.cancel();
            std::future::pending::<()>().await;
        }
        if self.hang_drain {
            std::future::pending::<()>().await;
        }
    }

    async fn stop_production(&mut self) -> Result<(), ProductionError> {
        self.events.push("stop");
        if let Some(cancel) = &self.cancel_in_stop {
            cancel.cancel();
        }
        if let Some((state, receipt)) = self.replace_on_stop.take() {
            write_receipt(&state, &receipt).unwrap();
        }
        self.stop_error.take().map_or(Ok(()), Err)
    }

    async fn launch_production(&mut self) -> Result<(), String> {
        self.events.push("launch");
        if self.failed_launches > 0 {
            self.failed_launches -= 1;
            if let Some((state, receipt)) = self.replace_on_failure.take() {
                write_receipt(&state, &receipt).unwrap();
            }
            if let Some((state, held)) = self.hold_on_failure.take() {
                let guard = crate::capacity::ReceiptGuard::acquire(&state).unwrap();
                assert!(held.send(guard).is_ok());
            }
            return Err("the fake engine refused to launch".into());
        }
        if let Some((state, expected)) = self.expect_on_restore.take() {
            assert_eq!(current_receipt(&state, &expected.profile), Some(expected));
        }
        Ok(())
    }

    async fn reopen(&mut self) {
        assert!(self.closed, "dispatch reopened without a drain");
        self.events.push("reopen");
        self.closed = false;
    }
}

fn facts(platform: &str) -> Vec<HostFact> {
    let mut facts = vec![
        HostFact::new("os", platform),
        HostFact::new("arch", "aarch64"),
    ];
    if platform == "macos" {
        facts.push(HostFact::new(
            "hw.memsize",
            MacScript::default().memory_bytes.to_string(),
        ));
    }
    facts
}

fn mac_target(instances: InstancePolicy, context: Option<u64>) -> CapacityTarget {
    CapacityTarget {
        profile: CapacityProfile {
            host: fingerprint(&facts("macos")),
            backend: "omlx".into(),
            backend_revision: "0.8.5 0123456789abcdef preset:01234567".into(),
            model: "qwen4-abliterated".into(),
            weights: "fixture/qwen4@0123".into(),
            instances: match instances {
                InstancePolicy::Pinned(count) => count,
                InstancePolicy::Automatic { .. } => 1,
            },
            ple_ssd_offload: false,
        },
        configured: context.unwrap_or(MODEL_LIMIT),
        model_limit: Some(MODEL_LIMIT),
        automatic: context.is_none(),
        fallback: MODEL_LIMIT,
        instances,
        allow_partial_offload: false,
        gpus: Default::default(),
    }
}

fn linux_target() -> CapacityTarget {
    CapacityTarget {
        profile: CapacityProfile {
            host: fingerprint(&facts("linux")),
            backend: "llama".into(),
            backend_revision: "b13085 bin:01234567 cuda:89abcdef preset:01234567".into(),
            model: "qwen4-abliterated".into(),
            weights: "Q3_K_M".into(),
            instances: 1,
            ple_ssd_offload: false,
        },
        configured: MODEL_LIMIT,
        model_limit: Some(MODEL_LIMIT),
        automatic: true,
        fallback: 32_768,
        instances: InstancePolicy::Pinned(1),
        allow_partial_offload: false,
        gpus: Default::default(),
    }
}

fn request(run_id: &str, target: CapacityTarget) -> ProbeRequest {
    let platform = if target.profile.backend == "omlx" {
        "macos"
    } else {
        "linux"
    };
    ProbeRequest {
        run_id: run_id.into(),
        trigger: ProbeTrigger::Explicit,
        mode: ProbeMode::Apply,
        wait: Duration::from_secs(5),
        target,
        host_facts: facts(platform),
        cancel: ProbeCancel::new(),
    }
}

struct Run {
    outcome: ProbeOutcome,
    production: Production,
    progress: Vec<ProbeProgress>,
}

/// Run one probe, collecting every progress update, cancelled through
/// `cancel` when given.
async fn probe_run(
    state: &Path,
    production: Production,
    mut request: ProbeRequest,
    measurement: &mut impl Measurement,
    cancel: Option<ProbeCancel>,
) -> Run {
    if let Some(cancel) = cancel {
        request.cancel = cancel;
    }
    let mut controller = ProbeController::new(state, production);
    let mut updates = controller.progress();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let collector = {
        let seen = Arc::clone(&seen);
        tokio::spawn(async move {
            while updates.changed().await.is_ok() {
                lock(&seen).push(updates.borrow_and_update().clone());
            }
        })
    };
    let outcome = controller.run(request, measurement).await.unwrap();
    let host = controller.into_host();
    // Every ending reopens dispatch, last.
    assert!(!host.closed, "{:?}", host.events);
    assert_eq!(host.events.last(), Some(&"reopen"), "{:?}", host.events);
    tokio::task::yield_now().await;
    collector.abort();
    let progress = lock(&seen).clone();
    Run {
        outcome,
        production: host,
        progress,
    }
}

fn state() -> (tempfile::TempDir, PathBuf) {
    crate::capacity::tests::state()
}

fn previous_receipt(state: &Path, target: &CapacityTarget) -> CapacityReceipt {
    let receipt = CapacityReceipt::new(
        target.profile.clone(),
        262_144,
        1_796_774_400_000,
        "quip-probe v1 earlier run",
    );
    write_receipt(state, &receipt).unwrap();
    receipt
}

fn steps(
    outcome: &ProbeOutcome,
    state: &Path,
    kind: ProbeStepKind,
) -> Vec<(Option<u64>, ProbeStepOutcome)> {
    let path = outcome.report.as_ref().expect("a report");
    assert!(path.starts_with(state));
    let report = read_report(state, "omlx", "qwen4-abliterated")
        .unwrap()
        .or_else(|| read_report(state, "llama", "qwen4-abliterated").unwrap())
        .unwrap();
    report
        .steps
        .iter()
        .filter(|step| step.kind == kind)
        .map(|step| (step.context_tokens, step.outcome))
        .collect()
}

fn validations(world: &Shared<MacWorld>) -> Vec<u64> {
    lock(world)
        .asks
        .iter()
        .copied()
        .filter(|prompt| *prompt > 131_072)
        .map(|prompt| prompt + VALIDATION_MARGIN_TOKENS)
        .collect()
}

fn applied_receipt(state: &Path, target: &CapacityTarget, instances: u32) -> CapacityReceipt {
    let profile = CapacityProfile {
        instances,
        ..target.profile.clone()
    };
    match read_receipt(state, &profile) {
        ReceiptLookup::Matched(receipt) => receipt,
        other => panic!("no matching receipt: {other:?}"),
    }
}

// The Mac search.

#[tokio::test]
async fn a_mac_probe_validates_the_predicted_ceiling_and_applies_it() {
    let (_root, state) = state();
    let script = MacScript::default();
    let budget = script.budget();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let previous = previous_receipt(&state, &target);
    let mut probe = mac_probe(script, InstancePolicy::Automatic { max: 1 }, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-run-1", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
    // (B - R) / s, with R the footprint after the load.
    let resident = 58 * GIB;
    let predicted = (budget - resident) / (64 * 1024) / 4_096 * 4_096;
    assert_eq!(predicted, 581_632);
    assert_eq!(validations(&probe.world), [581_632]);
    let receipt = applied_receipt(&state, &target, 1);
    assert_eq!(receipt.context_tokens, 581_632);
    assert_eq!(run.outcome.receipt.as_ref(), Some(&receipt));
    assert!(
        receipt
            .method
            .starts_with("quip-probe v1 omlx resident k=1: validated 581632")
    );
    assert!(
        receipt.method.ends_with("; run mac-run-1"),
        "{}",
        receipt.method
    );

    let record = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(record.phase, ProbePhase::Applied);
    assert_eq!(record.previous_receipt, Some(previous));
    assert_eq!(record.candidate, Some(receipt));
    assert_eq!(record.engine, None);
    assert_eq!(record.measurements.unwrap().calibrations.len(), 2);

    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(report.decision.context_tokens, 581_632);
    assert_eq!(report.decision.output_tokens, 32_768);
    assert_eq!(report.decision.instances, 1);
    assert_eq!(report.decision.limited_by, "the memory budget B");
    assert_eq!(report.conditions.free_percent_start, Some(85));
    assert_eq!(report.conditions.omlx_final_ceiling_bytes, Some(99 * GIB));
    let model = report.memory_model.unwrap();
    assert_eq!(model.resident_bytes, resident);
    assert_eq!(model.bytes_per_token, 64 * 1024);
    let kinds: Vec<ProbeStepKind> = report.steps.iter().map(|step| step.kind).collect();
    assert_eq!(
        kinds,
        [
            ProbeStepKind::Load,
            ProbeStepKind::Calibrate,
            ProbeStepKind::Calibrate,
            ProbeStepKind::Validate
        ]
    );
    // The instance plan and the unmeasured offload alternative.
    assert!(report.alternatives.iter().any(|alternative| {
        alternative.instances == Some(2) && !alternative.available && alternative.reason.is_some()
    }));
    assert!(
        report.alternatives.iter().any(|alternative| {
            alternative.ple_ssd_offload == Some(true) && !alternative.measured
        })
    );
    assert!(!report.decision.reasons.is_empty());
    // Progress showed the phases in order, and the steps.
    let phases: Vec<ProbePhase> = run
        .progress
        .iter()
        .filter_map(|progress| progress.phase)
        .fold(Vec::new(), |mut phases, phase| {
            if phases.last() != Some(&phase) {
                phases.push(phase);
            }
            phases
        });
    let expected = [
        ProbePhase::Measuring,
        ProbePhase::Deciding,
        ProbePhase::Applying,
        ProbePhase::Applied,
    ];
    let mut order = phases.iter().filter(|phase| expected.contains(phase));
    assert!(
        expected.iter().all(|phase| order.next() == Some(phase)),
        "{phases:?}"
    );
    assert!(run.progress.iter().any(|progress| {
        progress.step.detail == "Validating 581,632 tokens" && progress.step.steps == 7
    }));
}

#[tokio::test]
async fn a_mac_guard_rejection_retries_at_the_guard_derived_ceiling() {
    let (_root, state) = state();
    let script = MacScript {
        guard: Some((80 * 1024, 96 * GIB)),
        ..MacScript::default()
    };
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let mut probe = mac_probe(script, InstancePolicy::Automatic { max: 1 }, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-guard", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    // 0.97 x (96 GiB - R) / 80 KiB.
    let resident = 58 * GIB;
    let derived = (96 * GIB - resident) as f64 / (80.0 * 1024.0) * 0.97;
    let derived = derived as u64 / 4_096 * 4_096;
    assert_eq!(
        validations(&probe.world),
        [
            581_632, derived, 528_384, 503_808, 491_520, 495_616, 499_712
        ]
    );
    assert!(run.progress.iter().any(|p| {
        p.step.detail == format!("Validating {} tokens", crate::capacity::grouped(derived))
            && p.step.notice.as_deref()
                == Some("Attempt 2 · Estimated memory exceeded the limit at 581,632 tokens")
    }));
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 495_616);
    assert_eq!(
        steps(&run.outcome, &state, ProbeStepKind::Validate),
        [
            (Some(581_632), ProbeStepOutcome::GuardRejected),
            (Some(derived), ProbeStepOutcome::Passed),
            (Some(528_384), ProbeStepOutcome::GuardRejected),
            (Some(503_808), ProbeStepOutcome::GuardRejected),
            (Some(491_520), ProbeStepOutcome::Passed),
            (Some(495_616), ProbeStepOutcome::Passed),
            (Some(499_712), ProbeStepOutcome::GuardRejected)
        ]
    );
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(
        report.decision.limited_by,
        "the memory guard refused 499,712 tokens"
    );
    assert_eq!(
        report.memory_model.unwrap().guard_bytes_per_token,
        Some(80 * 1024)
    );
}

#[tokio::test]
async fn a_mac_guard_stop_during_prefill_can_refine_without_a_sampled_overrun() {
    for manual in [true, false] {
        let (_root, state) = state();
        let target = mac_target(InstancePolicy::Pinned(1), None);
        let script = MacScript {
            free_percent: 90,
            resident: 60 * GIB - 256 * MIB,
            calibration_bytes_per_token: 35 * 1024,
            validation_bytes_per_token: 35 * 1024,
            guard_abort_above: Some(790_000),
            prefill: 40_000.0,
            ..MacScript::default()
        };
        let mut probe = mac_probe(script, target.instances, false);
        let trigger = if manual { request } else { automatic_request };
        let run = probe_run(
            &state,
            Production::default(),
            trigger("prefill-stop", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        let attempts = validations(&probe.world);
        assert!(
            attempts.starts_with(&[MODEL_LIMIT, 917_504, 802_816]),
            "{attempts:?}"
        );
        let receipt = applied_receipt(&state, &target, 1);
        let report = read_report(&state, "omlx", "qwen4-abliterated")
            .unwrap()
            .unwrap();
        if manual {
            assert_eq!(receipt.context_tokens, 790_528, "{attempts:?}");
            assert!(attempts.contains(&794_624));
            assert!(receipt.method.contains("validated 790528"));
        } else {
            assert_eq!(attempts.len(), 3);
            assert_eq!(receipt.context_tokens, 131_072);
            // An explicit retry can use the failed size to schedule work.
            // No calibration or aborted prompt counts as a validated pass.
            assert_eq!(
                crate::capacity::probe::controller::mac_search_bounds(
                    &target,
                    1,
                    None,
                    &report,
                    report.measured_at_ms,
                    None,
                ),
                Some((None, 802_816))
            );
        }
        let first = report
            .steps
            .iter()
            .find(|s| s.kind == ProbeStepKind::Validate)
            .unwrap();
        assert_eq!(first.outcome, ProbeStepOutcome::GuardRejected);
        assert!(first.limit_bytes.is_none());
        assert!(first.peak_bytes.is_none_or(|n| n < 96 * GIB));
    }
}

#[tokio::test]
async fn a_mac_contract_abort_steps_down_to_seven_eighths() {
    let (_root, state) = state();
    let script = MacScript {
        abort_above: Some(550_000),
        ..MacScript::default()
    };
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let mut probe = mac_probe(script, InstancePolicy::Automatic { max: 1 }, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-abort", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let lower = step_down(581_632);
    assert_eq!(lower, 507_904);
    assert_eq!(
        validations(&probe.world),
        [581_632, lower, 544_768, 561_152, 552_960, 548_864]
    );
    assert_eq!(
        steps(&run.outcome, &state, ProbeStepKind::Validate),
        [
            (Some(581_632), ProbeStepOutcome::ReserveShort),
            (Some(lower), ProbeStepOutcome::Passed),
            (Some(544_768), ProbeStepOutcome::Passed),
            (Some(561_152), ProbeStepOutcome::ReserveShort),
            (Some(552_960), ProbeStepOutcome::ReserveShort),
            (Some(548_864), ProbeStepOutcome::Passed)
        ]
    );
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 548_864);
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(
        report.decision.limited_by,
        "the resource contract stopped 552,960 tokens"
    );
}

#[tokio::test]
async fn a_mac_footprint_miss_retries_at_depth_before_falling_back_to_calibration() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Pinned(1), None);
    // On a 128 GiB Mac the calibration predicts the model limit. At
    // depth even the old third attempt (802,816) would exceed 96 GiB.
    let script = MacScript {
        free_percent: 90,
        resident: 60 * GIB - 256 * MIB,
        calibration_bytes_per_token: 35 * 1024,
        validation_bytes_per_token: 48 * 1024,
        ..MacScript::default()
    };
    assert_eq!(script.budget(), 96 * GIB);
    let mut probe = mac_probe(script, target.instances, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-growth", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    // 36 GiB at 48 KiB/token gives 786,432 before the usual backoff.
    assert_eq!(
        validations(&probe.world),
        [MODEL_LIMIT, 688_128, 868_352, 778_240]
    );
    assert_eq!(
        steps(&run.outcome, &state, ProbeStepKind::Validate),
        [
            (Some(MODEL_LIMIT), ProbeStepOutcome::ReserveShort),
            (Some(688_128), ProbeStepOutcome::Passed),
            (Some(868_352), ProbeStepOutcome::ReserveShort),
            (Some(778_240), ProbeStepOutcome::Passed)
        ]
    );
    let receipt = applied_receipt(&state, &target, 1);
    assert_eq!(receipt.context_tokens, 778_240);
    assert!(receipt.method.contains("validated 778240"));
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert!(report.decision.limited_by.contains("untested"));
    assert!(
        report
            .alternatives
            .iter()
            .any(|a| a.instances == Some(1) && a.measured && a.context_tokens == Some(778_240))
    );
    assert!(
        report
            .alternatives
            .iter()
            .all(|a| !a.measured || a.context_tokens != Some(MODEL_LIMIT))
    );
}

// Automatic checks retain their short retry policy, including when the
// preceding report still has an untested gap above the current pass.
fn automatic_request(id: &str, target: CapacityTarget) -> ProbeRequest {
    ProbeRequest {
        trigger: ProbeTrigger::Automatic,
        ..request(id, target)
    }
}

/// Two expensive misses before the first measured pass, as on a busy Mac.
async fn measured_after_reserve_failures(state: &Path, target: &CapacityTarget) -> CapacityReceipt {
    let mut probe = mac_probe(
        MacScript {
            abort_above: Some(470_000),
            ..MacScript::default()
        },
        target.instances,
        false,
    );
    let first = probe_run(
        state,
        Production::default(),
        automatic_request("first", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(first.outcome.phase, ProbePhase::Applied);
    assert_eq!(validations(&probe.world), [581_632, 507_904, 442_368]);
    for (size, expected) in [
        ("581,632", "Attempt 1"),
        (
            "507,904",
            "Attempt 2 · Memory limit reached at 581,632 tokens",
        ),
        (
            "442,368",
            "Attempt 3 · Memory limit reached at 507,904 tokens",
        ),
    ] {
        assert!(
            first
                .progress
                .iter()
                .any(|p| p.step.detail == format!("Validating {size} tokens")
                    && p.step.notice.as_deref() == Some(expected)),
            "missing {expected}"
        );
    }
    assert!(
        first
            .progress
            .iter()
            .filter(|p| p.step.detail.starts_with("Calibrating"))
            .all(|p| p.step.notice.is_none())
    );
    let receipt = applied_receipt(state, target, 1);
    assert_eq!(receipt.context_tokens, 442_368);
    receipt
}

#[tokio::test]
async fn an_explicit_mac_search_resumes_after_a_deadline_with_only_new_passes() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    measured_after_reserve_failures(&state, &target).await;
    let mut probe = mac_probe(
        MacScript {
            prefill: 1_380.0,
            ..MacScript::default()
        },
        target.instances,
        false,
    );
    let partial = probe_run(
        &state,
        Production::default(),
        request("partial", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(partial.outcome.phase, ProbePhase::Applied);
    assert_eq!(validations(&probe.world), [442_368, 475_136]);
    let lower = applied_receipt(&state, &target, 1);
    assert_eq!(lower.context_tokens, 475_136);
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert!(report.decision.limited_by.contains("untested"));
    let mut probe = mac_probe(MacScript::default(), target.instances, false);
    let resumed = probe_run(
        &state,
        Production::default(),
        request("resumed", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(resumed.outcome.phase, ProbePhase::Applied);
    assert_eq!(
        validations(&probe.world),
        [475_136, 491_520, 499_712, 503_808]
    );
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 503_808);
}

#[tokio::test]
async fn a_calibration_only_mac_report_can_guide_search_but_never_supplies_a_pass() {
    use crate::capacity::{RESUME_LIFETIME_MS, probe::controller::mac_search_bounds};

    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 2 }, None);
    let receipt = measured_after_reserve_failures(&state, &target).await;
    let mut report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let now = receipt.measured_at_ms;
    let budget = MacScript::default().budget();
    let bounds = |r: &crate::capacity::CapacityProbeReport, count, budget, now| {
        mac_search_bounds(&target, count, Some(budget), r, now, None)
    };
    assert_eq!(
        bounds(&report, 1, budget, now),
        Some((Some(442_368), 507_904))
    );
    report
        .steps
        .retain(|s| s.kind != ProbeStepKind::Validate || s.outcome != ProbeStepOutcome::Passed);
    report.decision.context_tokens = 131_072;
    assert_eq!(bounds(&report, 1, budget, now), Some((None, 507_904)));
    assert_eq!(bounds(&report, 2, budget, now), None);
    assert_eq!(bounds(&report, 1, budget + 1, now), None);
    assert_eq!(bounds(&report, 1, budget, now - 1), None);
    assert_eq!(bounds(&report, 1, budget, now + RESUME_LIFETIME_MS), None);
    let mut other = report.clone();
    other.profile.weights.push_str("-changed");
    assert_eq!(bounds(&other, 1, budget, now), None);
    for step in &mut report.steps {
        step.peak_bytes = None;
    }
    assert_eq!(bounds(&report, 1, budget, now), None);
}

#[tokio::test]
async fn an_ordinary_mac_repeat_rechecks_the_last_pass_without_a_speculative_increase() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let earlier = measured_after_reserve_failures(&state, &target).await;
    let mut probe = mac_probe(
        MacScript {
            // The new peak would otherwise allow a step up.
            validation_bytes_per_token: 32 * 1024,
            ..MacScript::default()
        },
        target.instances,
        false,
    );
    let repeat = probe_run(
        &state,
        Production::default(),
        automatic_request("repeat", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(repeat.outcome.phase, ProbePhase::Applied);
    assert_eq!(
        lock(&probe.world).asks,
        [442_368 - VALIDATION_MARGIN_TOKENS]
    );
    let new = applied_receipt(&state, &target, 1);
    assert_eq!(earlier.context_tokens, new.context_tokens);
    assert!(new.method.ends_with("; run repeat"));
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert!(report.decision.limited_by.contains("last verified context"));
}

#[tokio::test]
async fn a_roomier_automatic_recheck_cannot_raise_the_original_miss_budget() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let first = measured_after_reserve_failures(&state, &target).await;
    let quiet = MacScript {
        free_percent: 90,
        ..MacScript::default()
    };
    assert!(quiet.budget() > MacScript::default().budget());
    let mut probe = mac_probe(quiet.clone(), target.instances, false);
    let repeat = probe_run(
        &state,
        Production::default(),
        automatic_request("quiet", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(repeat.outcome.phase, ProbePhase::Applied);
    assert_eq!(validations(&probe.world), [first.context_tokens]);

    // The last two runs have identical budgets. The miss at 507,904
    // belongs to the first run, when another workload held more memory.
    let mut probe = mac_probe(quiet, target.instances, false);
    let next = probe_run(
        &state,
        Production::default(),
        request("explicit", target),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(next.outcome.phase, ProbePhase::Applied);
    assert!(validations(&probe.world)[0] > 507_904);
}

fn repeat_record(state: &Path, model: &str) -> Option<String> {
    let directory =
        crate::settings::filesystem::Directory::open(&state.join("capacity")).unwrap()?;
    crate::capacity::recheck::removal_file(&directory, model)
}

/// A successful recheck replaces the report. It must not erase the miss
/// that justified skipping the two larger trials or refresh its age.
#[tokio::test]
async fn repeated_mac_validation_tracks_the_original_miss_only_until_it_expires() {
    use crate::capacity::{RESUME_LIFETIME_MS, probe::controller::mac_recheck};
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let first = measured_after_reserve_failures(&state, &target).await;
    for id in ["second", "third", "fourth"] {
        let mut probe = mac_probe(MacScript::default(), target.instances, false);
        let repeat = probe_run(
            &state,
            Production::default(),
            automatic_request(id, target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(repeat.outcome.phase, ProbePhase::Applied);
        assert_eq!(validations(&probe.world), [first.context_tokens]);
        let latest = applied_receipt(&state, &target, 1);
        let report = read_report(&state, "omlx", "qwen4-abliterated")
            .unwrap()
            .unwrap();
        assert_eq!(report.run_id, id);
        assert_eq!(
            report
                .steps
                .iter()
                .filter(|s| s.kind == ProbeStepKind::Validate)
                .count(),
            1
        );
        let expiry = first.measured_at_ms + RESUME_LIFETIME_MS;
        assert!(mac_recheck(&state, &target, 1, &latest, &report, expiry - 1).is_some());
        assert!(mac_recheck(&state, &target, 1, &latest, &report, expiry).is_none());
        let mut changed = latest.clone();
        changed.method.insert_str(0, "changed ");
        assert!(mac_recheck(&state, &target, 1, &changed, &report, expiry - 1).is_none());
    }
    let name = repeat_record(&state, "qwen4-abliterated").unwrap();
    assert!(repeat_record(&state, "qwen4-standard").is_none());
    let path = state.join("capacity").join(name);
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    // Legacy records can still schedule a short automatic recheck.
    // They lack the original headroom needed to cap an explicit search.
    let mut legacy = saved.clone();
    let fields = legacy.as_object_mut().unwrap();
    fields.remove("budget_bytes");
    fields.remove("explicit_only");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let latest = applied_receipt(&state, &target, 1);
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert!(mac_recheck(&state, &target, 1, &latest, &report, latest.measured_at_ms).is_some());
    let hint = crate::capacity::probe::controller::mac_search_hint;
    assert!(hint(&state, &target, 1, None, &report, Some(&latest)).is_none());

    for (field, invalid) in [
        ("original_run", "not a run"),
        ("receipt", "wrong"),
        ("profile", ""),
    ] {
        let mut malformed = saved.clone();
        malformed[field] = serde_json::json!(invalid);
        std::fs::write(&path, serde_json::to_vec(&malformed).unwrap()).unwrap();
        assert!(repeat_record(&state, "qwen4-abliterated").is_none());
    }
    let newer = br#"{"schema_version":2,"new_data":true}"#;
    std::fs::write(&path, newer).unwrap();
    let mut probe = mac_probe(MacScript::default(), target.instances, false);
    let next = probe_run(
        &state,
        Production::default(),
        automatic_request("fifth", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(next.outcome.phase, ProbePhase::Applied);
    assert_eq!(validations(&probe.world)[0], 581_632);
    assert!(repeat_record(&state, "qwen4-abliterated").is_none());
    assert_eq!(std::fs::read(path).unwrap(), newer);
}

#[tokio::test]
async fn a_mac_recheck_still_has_to_pass_the_current_guard() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    measured_after_reserve_failures(&state, &target).await;
    let mut probe = mac_probe(
        MacScript {
            guard: Some((100 * 1024, 92 * GIB)),
            ..MacScript::default()
        },
        target.instances,
        false,
    );
    let repeat = probe_run(
        &state,
        Production::default(),
        automatic_request("guard", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(repeat.outcome.phase, ProbePhase::Applied);
    let guarded = (92 - 58) * GIB * 97 / (100 * 1024 * 100) / 4_096 * 4_096;
    assert_eq!(
        steps(&repeat.outcome, &state, ProbeStepKind::Validate),
        [
            (Some(442_368), ProbeStepOutcome::GuardRejected),
            (Some(guarded), ProbeStepOutcome::Passed),
        ]
    );
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, guarded);
    assert!(repeat_record(&state, "qwen4-abliterated").is_none());
}

#[tokio::test]
async fn including_ssd_on_an_already_pinned_profile_still_rechecks_the_previous_pass() {
    for compare in [true, false] {
        let (_root, state) = state();
        let policy = InstancePolicy::Automatic { max: 1 };
        let mut target = mac_target(policy, None);
        target.profile.ple_ssd_offload = true;
        let mut probe = mac_probe(
            MacScript {
                abort_above: Some(940_000),
                ..MacScript::default()
            },
            policy,
            false,
        );
        let first = probe_run(
            &state,
            Production::default(),
            automatic_request("pinned-pass", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(first.outcome.phase, ProbePhase::Applied);
        let earlier = applied_receipt(&state, &target, 1);
        assert_eq!(
            validations(&probe.world),
            [MODEL_LIMIT, earlier.context_tokens]
        );
        let mut repeat = mac_probe(MacScript::default(), policy, compare);
        let run = probe_run(
            &state,
            Production::default(),
            automatic_request("pinned-repeat", target.clone()),
            &mut repeat.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied);
        assert_eq!(validations(&repeat.world), [earlier.context_tokens]);
        assert_eq!(
            applied_receipt(&state, &target, 1).context_tokens,
            earlier.context_tokens
        );
    }
}

#[tokio::test]
async fn dedicated_mac_trials_and_offload_comparisons_skip_the_ordinary_recheck() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let earlier = measured_after_reserve_failures(&state, &target).await;
    for mode in [ProbeMode::FullContext, ProbeMode::DryRun] {
        let dedicated = mode == ProbeMode::FullContext;
        let mut probe = mac_probe(MacScript::default(), target.instances, !dedicated);
        let mut trial = request(
            if dedicated { "dedicated" } else { "compare" },
            target.clone(),
        );
        trial.mode = mode;
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Proposed);
        assert_eq!(applied_receipt(&state, &target, 1), earlier);
        if dedicated {
            assert_eq!(
                lock(&probe.world).asks,
                [quip_types::FULL_CONTEXT_MAX_INPUT]
            );
            assert!(target.full_window(&state).is_some());
        } else {
            // The resident search narrows the earlier gap. The separate
            // SSD comparison has its own budget and tests the model limit.
            assert_eq!(
                validations(&probe.world),
                [442_368, 475_136, 491_520, 499_712, 503_808, MODEL_LIMIT]
            );
        }
    }
}

#[tokio::test]
async fn a_mac_recheck_needs_recent_matching_evidence_of_both_the_failure_and_the_pass() {
    use crate::capacity::{
        CapacityProbeReport, RESUME_LIFETIME_MS, probe::controller::mac_recheck,
    };

    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 2 }, None);
    let receipt = measured_after_reserve_failures(&state, &target).await;
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let at = receipt.measured_at_ms;
    let check = |target: &CapacityTarget,
                 k,
                 receipt: &CapacityReceipt,
                 report: &CapacityProbeReport,
                 now| {
        mac_recheck(&state, target, k, receipt, report, now).map(|hint| hint.passed)
    };
    assert_eq!(check(&target, 1, &receipt, &report, at), Some(442_368));
    assert_eq!(check(&target, 1, &receipt, &report, at - 1), None);
    assert_eq!(
        check(&target, 1, &receipt, &report, at + RESUME_LIFETIME_MS),
        None
    );
    assert_eq!(check(&target, 2, &receipt, &report, at), None);
    let pinned = mac_target(target.instances, Some(524_288));
    assert_eq!(check(&pinned, 1, &receipt, &report, at), None);
    let mut other = target.clone();
    other.profile.ple_ssd_offload = true;
    assert_eq!(check(&other, 1, &receipt, &report, at), None);
    let mut other = target.clone();
    other.profile.weights.push_str("-changed");
    assert_eq!(check(&other, 1, &receipt, &report, at), None);
    let mut higher = receipt.clone();
    higher.context_tokens += 4_096;
    assert_eq!(check(&target, 1, &higher, &report, at), None);
    let invalid = |edit: fn(&mut CapacityProbeReport)| {
        let mut changed = report.clone();
        edit(&mut changed);
        assert_eq!(check(&target, 1, &receipt, &changed, at), None);
    };
    // A transport failure can have the same outcome as a guard stop.
    // It says nothing about how much memory a larger prompt needs.
    let mut disconnected = report.clone();
    for step in &mut disconnected.steps {
        if step.outcome == ProbeStepOutcome::ReserveShort {
            step.peak_bytes = Some(64 * GIB);
            step.detail = Some("worker disconnected".into());
        }
    }
    assert_eq!(check(&target, 1, &receipt, &disconnected, at), None);
    let missed = disconnected
        .steps
        .iter_mut()
        .find(|s| s.outcome == ProbeStepOutcome::ReserveShort)
        .unwrap();
    missed.estimated_bytes = Some(105 * GIB);
    missed.limit_bytes = Some(104 * GIB);
    assert_eq!(
        check(&target, 1, &receipt, &disconnected, at),
        Some(442_368)
    );
    // Both forms of numeric evidence survive a guard stop during
    // prefill. The outcome alone is insufficient for an automatic retry.
    let guard = |limit, peak| {
        let mut stopped = disconnected.clone();
        let missed = stopped
            .steps
            .iter_mut()
            .find(|s| s.outcome == ProbeStepOutcome::ReserveShort)
            .unwrap();
        missed.outcome = ProbeStepOutcome::GuardRejected;
        missed.limit_bytes = limit;
        missed.peak_bytes = peak;
        let failed = missed.context_tokens.unwrap();
        let hint = crate::capacity::recheck::ReserveMiss::observed(&stopped, failed);
        let result = check(&target, 1, &receipt, &stopped, at);
        assert_eq!(hint.explicit_only, result.is_none());
        result
    };
    assert_eq!(guard(Some(104 * GIB), None), Some(442_368));
    assert_eq!(guard(None, Some(97 * GIB)), Some(442_368));
    assert_eq!(guard(None, None), None);
    assert_eq!(guard(Some(105 * GIB), Some(64 * GIB)), None);
    invalid(|r| r.probe_version += 1);
    invalid(|r| r.host_facts.clear());
    invalid(|r| r.measured_at_ms -= 1);
    invalid(|r| r.run_id.push_str("-other"));
    invalid(|r| r.profile.backend_revision.push_str("-other"));
    invalid(|r| r.decision.instances += 1);
    invalid(|r| r.decision.ple_ssd_offload = true);
    invalid(|r| {
        r.alternatives
            .iter_mut()
            .find(|a| a.ple_ssd_offload.is_some())
            .unwrap()
            .measured = true
    });
    invalid(|r| {
        r.steps
            .retain(|s| s.outcome != ProbeStepOutcome::ReserveShort)
    });
    invalid(|r| r.steps.last_mut().unwrap().kind = ProbeStepKind::Calibrate);
    invalid(|r| r.steps.last_mut().unwrap().outcome = ProbeStepOutcome::RecallFailed);
    invalid(|r| r.steps.last_mut().unwrap().prompt_tokens = Some(32_768));
}

#[tokio::test]
async fn three_mac_validation_failures_fall_back_to_the_calibration_size() {
    let (_root, state) = state();
    let script = MacScript {
        recall_limit: Some(131_072),
        ..MacScript::default()
    };
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let mut probe = mac_probe(script, InstancePolicy::Automatic { max: 1 }, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-recall", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    // Each recall miss is retried once with new markers.
    let second = step_down(581_632);
    let third = step_down(second);
    assert_eq!(
        validations(&probe.world),
        [581_632, 581_632, second, second, third, third]
    );
    let last = format!(
        "Attempt 6 · Recall check failed at {} tokens",
        crate::capacity::grouped(third)
    );
    assert!(
        run.progress
            .iter()
            .any(|p| p.step.notice.as_ref() == Some(&last))
    );
    let receipt = applied_receipt(&state, &target, 1);
    assert_eq!(receipt.context_tokens, 131_072);
    assert!(
        receipt.method.contains("calibrated 131072"),
        "{}",
        receipt.method
    );
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert!(
        report
            .decision
            .limited_by
            .starts_with("validation failures")
    );
}

#[tokio::test]
async fn a_mac_guard_stop_on_the_step_up_refines_only_the_remaining_gap() {
    for manual in [true, false] {
        let (_root, state) = state();
        let target = mac_target(InstancePolicy::Pinned(1), None);
        let mut probe = mac_probe(
            MacScript {
                validation_bytes_per_token: 32 * 1024,
                guard_abort_above: Some(600_000),
                prefill: 40_000.0,
                ..MacScript::default()
            },
            target.instances,
            false,
        );
        let trigger = if manual { request } else { automatic_request };
        let run = probe_run(
            &state,
            Production::default(),
            trigger("mac-late-guard", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        let attempts = validations(&probe.world);
        let receipt = applied_receipt(&state, &target, 1);
        let up = step_up(581_632);
        assert_eq!(attempts[..2], [581_632, up]);
        if manual {
            assert_eq!(receipt.context_tokens, 598_016, "{attempts:?}");
            assert!(attempts.contains(&602_112));
            assert!(attempts[2..].iter().all(|n| (581_633..up).contains(n)));
        } else {
            assert_eq!(attempts.len(), 2);
            assert_eq!(receipt.context_tokens, 581_632);
        }
    }
}

#[tokio::test]
async fn a_mac_pass_well_inside_the_budget_steps_up_once_while_time_allows() {
    let (_root, state) = state();
    let roomy = MacScript {
        validation_bytes_per_token: 32 * 1024,
        ..MacScript::default()
    };
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let mut probe = mac_probe(roomy.clone(), InstancePolicy::Automatic { max: 1 }, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-step-up", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let up = step_up(581_632);
    assert_eq!(validations(&probe.world), [581_632, up]);
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, up);

    // At a prefill rate that leaves no room in the soft budget, it does not.
    let (_root, state) = self::state();
    let slow = MacScript {
        prefill: 1_500.0,
        ..roomy
    };
    let mut probe = mac_probe(slow, InstancePolicy::Automatic { max: 1 }, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-no-step-up", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(validations(&probe.world), [581_632]);
}

#[test]
fn the_mac_retry_window_keeps_the_reading_at_or_just_before_the_cutoff() {
    use crate::capacity::probe::mac_start_gate;

    for interval in [250, 251] {
        let mut samples: Vec<_> = (0..=120)
            .map(|i| MacSample {
                at: Duration::from_millis(i * interval),
                free_percent: Some(80),
                swap_used_bytes: Some(0),
                engine: None,
                footprint: None,
                neighbor: Neighbor::Absent,
            })
            .collect();
        // Forty intervals cover 10 or 10.04 seconds. Older pressure
        // has cleared, but pressure at the boundary must prevent a retry.
        samples[79].free_percent = Some(49);
        assert!(mac_start_gate(mac::retry_window(&samples)).is_ok());
        samples[80].free_percent = Some(49);
        let refusal = mac_start_gate(mac::retry_window(&samples)).unwrap_err();
        assert_eq!(refusal.failures, [GateFailure::FreeMemory { percent: 49 }]);
    }
}

#[tokio::test]
async fn low_free_memory_cannot_retry_an_unsafe_mac_load() {
    let script = MacScript::default();
    let over = Some(script.budget() + MIB);
    // Load 1 measures ordinary capacity. Load 2 checks the fixed rows,
    // which also require an uninterrupted series of footprint readings.
    for (load, peak) in [(1, over), (2, over), (2, None)] {
        let (_root, state) = state();
        let target = mac_target(InstancePolicy::Pinned(1), None);
        let previous = previous_receipt(&state, &target);
        let mut probe = mac_probe(script.clone(), target.instances, false);
        {
            let mut world = lock(&probe.world);
            world.rows = (load == 2).then_some((2, 32_768));
            world.load_pressure = Some((load, peak));
        }
        let run = probe_run(
            &state,
            Production::default(),
            request("mac-unsafe-load", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        let world = lock(&probe.world);
        assert!(world.load_pressure.is_none());
        assert_eq!(world.starts.len(), load);
        assert!(world.running.is_none());
    }
}

#[tokio::test]
async fn low_free_memory_retries_a_mac_load_within_budget_after_a_quiet_window() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Pinned(1), None);
    let script = MacScript::default();
    let budget = script.budget();
    let mut probe = mac_probe(script, target.instances, false);
    lock(&probe.world).load_pressure = Some((1, Some(budget)));
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-safe-load", target),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(lock(&probe.world).loads, 2);
}

#[tokio::test]
async fn a_mac_pressure_pause_times_sampling_after_stop_and_shows_the_current_reason() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    // The guard rejects the first size. Another model interrupts the smaller one.
    let script = MacScript {
        guard: Some((80 * 1024, 96 * GIB)),
        neighbor_loads: 1,
        ..MacScript::default()
    };
    let mut probe = mac_probe(script, target.instances, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-pressure-pause", target),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied);
    let wait = run
        .progress
        .iter()
        .find(|p| p.step.detail.starts_with("Waiting for memory pressure"))
        .unwrap();
    assert!(wait.step.detail.contains("Another model started loading"));
    assert!(wait.step.notice.is_none());
    assert_eq!(wait.step.eta, Some(mac::MAC_RETRY_WAIT));
    assert!(wait.step_started.unwrap() >= lock(&probe.world).first_stop.unwrap());
    let sizes = validations(&probe.world);
    assert_eq!(sizes.len(), 8);
    assert!(sizes[1] < sizes[0]);
    assert_eq!(sizes[2], sizes[1]);
    let expected = format!(
        "Attempt 3 · Another model started loading at {} tokens",
        crate::capacity::grouped(sizes[1])
    );
    assert!(
        run.progress
            .iter()
            .any(|p| p.step.detail.starts_with("Retrying validation")
                && p.step.notice.as_ref() == Some(&expected))
    );
}

#[tokio::test]
async fn another_backend_loading_retries_a_mac_step_once_then_defers() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let once = MacScript {
        neighbor_loads: 1,
        ..MacScript::default()
    };
    let mut probe = mac_probe(once, InstancePolicy::Automatic { max: 1 }, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-neighbor", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    // The engine was stopped for the wait and relaunched.
    assert_eq!(lock(&probe.world).starts.len(), 2);
    assert_eq!(validations(&probe.world), [581_632, 581_632]);
    let retry = run
        .progress
        .iter()
        .find(|p| p.step.detail == "Retrying validation at 581,632 tokens")
        .expect("the reload must give way to the retried request");
    assert!(retry.step.eta.is_some());
    assert_eq!(retry.step.step, 5);
    assert_eq!(
        retry.step.notice.as_deref(),
        Some("Attempt 2 · Another model started loading at 581,632 tokens")
    );

    let (_root, state) = self::state();
    let previous = previous_receipt(&state, &target);
    let twice = MacScript {
        neighbor_loads: 2,
        ..MacScript::default()
    };
    let mut probe = mac_probe(twice, InstancePolicy::Automatic { max: 1 }, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-neighbor-twice", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Deferred);
    assert_eq!(run.outcome.deferred, Some(DeferReason::MemoryPressure));
    assert!(
        run.outcome
            .detail
            .as_deref()
            .unwrap()
            .contains("run `quip probe`")
    );
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    assert_eq!(lock(&probe.world).running, None);
}

#[tokio::test]
async fn a_mac_offload_alternative_is_validated_only_when_asked() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        true,
    );
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-offload", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let starts = lock(&probe.world).starts.clone();
    assert_eq!(starts.len(), 2);
    assert!(starts[1].ple_ssd_offload);
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let offload = report
        .alternatives
        .iter()
        .find(|alternative| alternative.ple_ssd_offload == Some(true))
        .unwrap();
    assert!(offload.measured && offload.available);
    assert!(offload.context_tokens.unwrap() > 581_632);
    let validating = format!(
        "Validating {} tokens with SSD backing",
        crate::capacity::grouped(offload.context_tokens.unwrap())
    );
    assert!(run.progress.iter().any(|p| p.step.detail == validating
        && p.step.eta.is_some()
        && p.step.notice.as_deref() == Some("SSD attempt 1")));
    // The validated alternative names its count and its measured footprint,
    // which predicts the other counts in the same mode, each with why it
    // fits or not.
    assert_eq!(offload.instances, Some(1));
    let footprint = offload.resident_bytes.expect("offload footprint");
    assert!(footprint > 0);
    let predicted: Vec<_> = report
        .alternatives
        .iter()
        .filter(|alternative| alternative.ple_ssd_offload == Some(true))
        .filter(|alternative| alternative.instances != Some(1))
        .collect();
    assert!(!predicted.is_empty(), "{:?}", report.alternatives);
    for alternative in predicted {
        assert!(!alternative.measured, "{alternative:?}");
        assert_eq!(alternative.resident_bytes, Some(footprint));
        assert!(alternative.available || alternative.reason.is_some());
    }
    // The receipt is the resident engine's.
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 581_632);
    assert!(!report.decision.ple_ssd_offload);
    // The validated offload profile is a candidate a settings change to
    // offload applies without measuring again.
    let candidate = crate::capacity::read_candidate(&state, "mac-offload-ssd-ple")
        .unwrap()
        .expect("offload candidate");
    assert!(candidate.receipt.profile.ple_ssd_offload);
    assert_eq!(candidate.receipt.profile.instances, 1);
    assert_eq!(
        Some(candidate.receipt.context_tokens),
        offload.context_tokens
    );
    let mut offloaded = target.clone();
    offloaded.profile.ple_ssd_offload = true;
    assert!(candidate.is_applicable(&offloaded, crate::now_ms()));
    assert!(!candidate.is_applicable(&target, crate::now_ms()));
    // The run's own resident profile is kept too, so a switch back from
    // offload, whose receipt replaces this one, applies it again.
    let resident = crate::capacity::read_candidate(&state, "mac-offload-resident")
        .unwrap()
        .expect("resident candidate");
    assert_eq!(resident.receipt, applied_receipt(&state, &target, 1));
    assert!(resident.is_applicable(&target, crate::now_ms()));
    assert!(!resident.is_applicable(&offloaded, crate::now_ms()));
}

/// A pinned PLE SSD offload is the profile the probe measures: every
/// engine runs with it, and the receipt, the report and the method agree.
#[tokio::test]
async fn a_pinned_mac_offload_is_measured_and_the_resident_profile_is_the_alternative() {
    let (_root, state) = state();
    let mut target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    target.profile.ple_ssd_offload = true;
    for include_offload in [false, true] {
        let mut probe = mac_probe(
            MacScript::default(),
            InstancePolicy::Automatic { max: 1 },
            include_offload,
        );
        let run = probe_run(
            &state,
            Production::default(),
            request("mac-offload-pinned", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        let starts = lock(&probe.world).starts.clone();
        assert_eq!(starts.len(), 1);
        assert!(starts.iter().all(|spec| spec.ple_ssd_offload), "{starts:?}");
        // With offload, R is half the resident engine's, so the context
        // reaches the model limit rather than 581,632.
        assert_eq!(validations(&probe.world), [MODEL_LIMIT]);
        let receipt = applied_receipt(&state, &target, 1);
        assert!(receipt.profile.ple_ssd_offload);
        assert_eq!(receipt.context_tokens, MODEL_LIMIT);
        assert!(
            receipt
                .method
                .starts_with("quip-probe v1 omlx offload k=1: validated 1048576"),
            "{}",
            receipt.method
        );
        let report = read_report(&state, "omlx", "qwen4-abliterated")
            .unwrap()
            .unwrap();
        assert!(report.profile.ple_ssd_offload);
        assert!(report.decision.ple_ssd_offload);
        assert_eq!(
            report.memory_model.unwrap().resident_bytes,
            256 * MIB + (58 * GIB - 256 * MIB) / 2
        );
        let resident = report
            .alternatives
            .iter()
            .find(|alternative| alternative.ple_ssd_offload.is_some())
            .unwrap();
        assert_eq!(resident.ple_ssd_offload, Some(false));
        assert!(!resident.measured);
    }
}

#[tokio::test]
async fn a_validated_mac_window_does_not_prove_the_per_token_cost() {
    use crate::capacity::plan::InstanceCost;

    let policy = InstancePolicy::Pinned(1);
    let target = mac_target(policy, None);
    let slope = QWEN4_MAC_INSTANCE_ESTIMATE.bytes_per_token;
    // Flat calibration peaks force the fallback. A real fit can also
    // equal the estimate, so the saved number alone cannot tell them apart.
    for calibration in [0, slope] {
        let (_root, state) = state();
        let script = MacScript {
            calibration_bytes_per_token: calibration,
            validation_bytes_per_token: slope,
            ..MacScript::default()
        };
        let memory = script.memory_bytes;
        let mut probe = mac_probe(script, policy, false);
        let run = probe_run(
            &state,
            Production::default(),
            request("mac-cost", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        let report = read_report(&state, "omlx", "qwen4-abliterated")
            .unwrap()
            .unwrap();
        assert!(report.alternatives.iter().any(|row| {
            row.instances == Some(1)
                && row.ple_ssd_offload.is_none()
                && row.is_validated()
                && row.context_tokens == Some(report.decision.context_tokens)
        }));
        let cost = InstanceCost::for_mac(&target, policy, memory, Some(&report));
        assert_eq!(cost.resident_bytes, 58 * GIB);
        assert_eq!(cost.bytes_per_token, slope);
        assert_eq!(cost.measured, calibration == slope);
    }
}

#[tokio::test]
async fn a_low_previous_estimate_does_not_reject_a_fresh_mac_slope() {
    let (_root, state) = state();
    let policy = InstancePolicy::Pinned(1);
    let mut probe = mac_probe(
        MacScript {
            prior: crate::capacity::plan::InstanceCost {
                bytes_per_token: 8 * 1024,
                measured: true,
                ..QWEN4_MAC_INSTANCE_ESTIMATE
            },
            ..MacScript::default()
        },
        policy,
        false,
    );
    let run = probe_run(
        &state,
        Production::default(),
        request("fresh-slope", mac_target(policy, None)),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(
        lock(&probe.world).asks,
        [32_768, 131_072, 581_632 - VALIDATION_MARGIN_TOKENS]
    );
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(report.memory_model.unwrap().bytes_per_token, 64 * 1024);
}

#[tokio::test]
async fn a_mac_fallback_rechecks_the_size_after_a_change_of_instance_count() {
    let (_root, state) = state();
    let policy = InstancePolicy::Automatic { max: 2 };
    let target = mac_target(policy, None);
    // The initial estimate fits one. A smaller measured slope suggests
    // two. Only the calibration sizes work in this fixture.
    let script = MacScript {
        memory_bytes: 184 * GIB,
        calibration_bytes_per_token: 32 * 1024,
        abort_above: Some(131_072),
        ..MacScript::default()
    };
    let mut probe = mac_probe(script, policy, false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-change", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let world = lock(&probe.world);
    assert_eq!(world.starts.first().unwrap().instances, 1);
    assert_eq!(world.starts.last().unwrap().instances, 2);
    assert_eq!(world.asks.last(), Some(&131_072));
    assert_eq!(applied_receipt(&state, &target, 2).context_tokens, 131_072);
}

#[tokio::test]
async fn mac_calibrations_follow_the_loaded_count_even_with_an_automatic_target() {
    let (_root, state) = state();
    let policy = InstancePolicy::Automatic { max: 2 };
    let target = mac_target(policy, None);
    for (id, count, fresh) in [
        ("old", 2, true),
        ("single", 1, true),
        ("pair", 2, true),
        ("again", 2, false),
    ] {
        let mut probe = mac_probe(
            MacScript {
                memory_bytes: 256 * GIB,
                ..MacScript::default()
            },
            InstancePolicy::Pinned(count),
            false,
        );
        let run = probe_run(
            &state,
            Production::default(),
            request(id, target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        assert_eq!(
            lock(&probe.world).asks.starts_with(&[32_768, 131_072]),
            fresh,
            "{id}"
        );
        let saved = read_probe_run(&state)
            .unwrap()
            .unwrap()
            .measurements
            .unwrap();
        let mut profile = target.profile.clone();
        profile.instances = count;
        assert!(saved.reusable_for(&profile, saved.measured_at_ms));
        if id == "old" {
            // Earlier automatic probes labeled these two-instance points
            // with the configured count of one. Upgrading must remeasure.
            let mut record = read_probe_run(&state).unwrap().unwrap();
            let points = record.measurements.as_mut().unwrap();
            assert!(points.calibrations.len() >= 2);
            assert_eq!(target.profile.instances, 1);
            points.profile_digest = target.profile.digest();
            write_probe_run(&state, &record).unwrap();
        }
    }
}

#[tokio::test]
async fn a_pinned_mac_instance_count_is_measured_and_its_recommendation_proposed() {
    let (_root, state) = state();
    // 256 GiB hold two instances with every one at 900K tokens.
    let script = MacScript {
        memory_bytes: 256 * GIB,
        ..MacScript::default()
    };
    let target = mac_target(InstancePolicy::Pinned(1), Some(262_144));
    let mut probe = mac_probe(script, InstancePolicy::Pinned(1), false);
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-pinned", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert!(
        lock(&probe.world)
            .starts
            .iter()
            .all(|spec| spec.instances == 1)
    );
    let proposal = run.outcome.proposal.unwrap();
    assert!(
        proposal.contains("context_tokens is pinned to 262,144"),
        "{proposal}"
    );
    assert!(
        proposal.contains("instances is pinned to 1; the probe recommends 2"),
        "{proposal}"
    );
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(report.decision.instances, 1);
    assert!(
        report
            .decision
            .reasons
            .iter()
            .any(|reason| reason.contains("pinned to 1"))
    );
    assert!(report.alternatives.iter().any(|alternative| {
        alternative.instances == Some(2) && alternative.available && !alternative.measured
    }));
}

// The Linux search.

fn loads(world: &Shared<LinuxWorld>) -> Vec<(u64, bool)> {
    lock(world).loads.clone()
}

fn capped_script(split: bool, context: u64) -> (LinuxScript, u64) {
    if split {
        let split = two_gpu_split();
        let second = q3().predict_device(&split.layout, &split.devices[1].load, context);
        let limit = second.div_ceil(MIB) + 32;
        let mut script = two_gpus([1_000, 1_000]);
        script.limits_mib = Some(vec![None, Some(limit)]);
        (script, limit)
    } else {
        let limit = q3().predict(context).div_ceil(MIB) + 32;
        let script = LinuxScript {
            idle_free_mib: 48_000,
            limits_mib: Some(vec![Some(limit)]),
            ..LinuxScript::default()
        };
        (script, limit)
    }
}

#[tokio::test]
async fn a_capped_probe_loads_the_smaller_ceiling_and_keeps_physical_readings() {
    let context = 262_144;
    for split in [false, true] {
        let (_root, state) = state();
        let target = linux_target();
        let (mut script, limit) = capped_script(split, context);
        // Spending the growth allowance at depth is permitted.
        script.worker_readings_mib = vec![(1, limit)];
        let mut probe = linux_probe(script);
        let run = probe_run(
            &state,
            Production::default(),
            request("linux-capped", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        assert_eq!(loads(&probe.world), [(context, true)]);
        assert_eq!(applied_receipt(&state, &target, 1).context_tokens, context);
        let report = read_report(&state, "llama", "qwen4-abliterated")
            .unwrap()
            .unwrap();
        assert!(report.decision.limited_by.contains("GPU memory limit"));
        if split {
            assert_eq!(report.devices[1].free_idle_mib, 24_210);
        } else {
            assert_eq!(report.conditions.gpu_free_bytes, Some(48_000 * MIB));
        }
    }
}

#[tokio::test]
async fn a_brief_budget_overrun_during_warmup_or_recall_requires_a_smaller_load() {
    let context = 262_144;
    for (split, asks) in [(false, 1), (true, 1), (true, 0)] {
        let (_root, state) = state();
        let target = linux_target();
        let (mut script, limit) = capped_script(split, context);
        script.worker_readings_mib = vec![(asks, limit + 1)];
        let mut probe = linux_probe(script);
        let run = probe_run(
            &state,
            Production::default(),
            request("linux-budget", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        let receipt = applied_receipt(&state, &target, 1);
        assert!(receipt.context_tokens < context);
        if asks == 1 {
            assert_eq!(receipt.context_tokens, context - 4_096);
        }
        let report = read_report(&state, "llama", "qwen4-abliterated")
            .unwrap()
            .unwrap();
        let rejected = &report.steps[asks];
        assert_eq!(rejected.context_tokens, Some(context));
        assert_eq!(rejected.outcome, ProbeStepOutcome::ReserveShort);
        let usage = rejected
            .linux_usage
            .as_ref()
            .unwrap()
            .devices
            .last()
            .unwrap();
        assert_eq!(usage.peak_owned_mib, Some(limit + 1));
        assert!(usage.min_free_mib.unwrap() > 1_024);
        let detail = rejected.detail.as_deref().unwrap();
        assert!(detail.contains(if split { SPLIT_LABELS[1] } else { "the GPU" }));
        assert!(detail.contains("MiB limit"));
        let world = lock(&probe.world);
        assert_eq!(world.asks.len(), asks + 1);
        assert!(world.running.is_none());
    }
}

#[tokio::test]
async fn exceeding_the_gpu_limit_on_both_recall_attempts_preserves_the_receipt() {
    let (_root, state) = state();
    let target = linux_target();
    let previous = previous_receipt(&state, &target);
    let (mut script, limit) = capped_script(true, 262_144);
    script.worker_readings_mib = vec![(1, limit + 1), (2, limit + 1)];
    let mut probe = linux_probe(script);
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-budget-failed", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    let detail = run.outcome.detail.unwrap();
    assert!(detail.contains(SPLIT_LABELS[1]), "{detail}");
    assert!(detail.contains("MiB limit"), "{detail}");
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    let world = lock(&probe.world);
    assert_eq!(world.asks.len(), 2);
    assert!(world.running.is_none());
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
}

#[tokio::test]
async fn a_gpu_edit_during_a_probe_discards_the_trial_and_stops_its_router() {
    for after_recall in [false, true] {
        let (_root, state) = state();
        let target = linux_target();
        let mut probe = linux_probe(LinuxScript {
            truth_percent: if after_recall { 100 } else { 90 },
            change_after_recall: Some(after_recall),
            ..LinuxScript::default()
        });
        let run = probe_run(
            &state,
            Production::default(),
            request("linux-changed", target),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
        assert!(run.outcome.detail.unwrap().contains("GPU selection"));
        assert_eq!(loads(&probe.world).len(), 1);
        assert_eq!(lock(&probe.world).asks.len(), usize::from(after_recall));
        assert!(lock(&probe.world).running.is_none());
        assert!(
            read_report(&state, "llama", "qwen4-abliterated")
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn cancellation_during_probe_admission_prevents_spawn() {
    let (_root, state) = state();
    let mut probe = linux_probe(LinuxScript::default());
    let attempt = request("linux-cancel-before-spawn", linux_target());
    {
        let mut world = lock(&probe.world);
        world.cancel = attempt.cancel.clone();
        world.cancel_before_spawn = true;
    }
    let run = probe_run(
        &state,
        Production::default(),
        attempt,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Cancelled);
    assert_eq!(lock(&probe.world).starts, 0);
    assert!(read_probe_run(&state).unwrap().unwrap().engine.is_none());
}

/// Refuse a single write while measuring. Later writes would succeed.
struct FailingJournal {
    starts: usize,
    fail_at: usize,
    clearing: bool,
    failed: bool,
}

impl MeasureRecorder for FailingJournal {
    fn engine(&mut self, engine: Option<ProbeEngine>) -> std::io::Result<()> {
        if engine.is_some() {
            self.starts += 1;
        }
        if !self.failed && self.starts == self.fail_at && engine.is_none() == self.clearing {
            self.failed = true;
            return Err(std::io::Error::other("cannot update the probe journal"));
        }
        Ok(())
    }

    fn measurements(&mut self, _: ProbeMeasurements) -> std::io::Result<()> {
        Ok(())
    }

    fn progress(&mut self, _: StepProgress) {}
}

async fn fail_journal(
    measurement: &mut impl Measurement,
    target: CapacityTarget,
    fail_at: usize,
    clearing: bool,
) {
    let mut journal = FailingJournal {
        starts: 0,
        fail_at,
        clearing,
        failed: false,
    };
    let result = measurement
        .measure(&mut MeasureContext {
            kv_cache: crate::capacity::elastic::KvCache::F16,
            run_id: "failed-write",
            trigger: ProbeTrigger::Explicit,
            profile: &target.profile,
            full_context: false,
            cancel: ProbeCancel::new(),
            reusable: None,
            recorder: &mut journal,
        })
        .await;
    assert!(journal.failed);
    assert_eq!(journal.starts, fail_at);
    assert!(!measurement.shutdown_pending());
    assert!(matches!(
        result,
        Measured::Failed(detail) if detail.contains("cannot update the probe journal")
    ));
}

#[tokio::test]
async fn a_failed_probe_journal_clear_blocks_the_next_launch_and_result() {
    // A search step, the transition to optional offload, and both writes
    // for the optional router itself.
    for (optional, fail_at, clearing) in [
        (false, 1, true),
        (true, 1, true),
        (true, 2, false),
        (true, 2, true),
    ] {
        let mut probe = linux_probe(LinuxScript {
            truth_percent: if optional { 100 } else { 95 },
            partial_offload: optional,
            ..LinuxScript::default()
        });
        fail_journal(&mut probe.measurement, linux_target(), fail_at, clearing).await;
        let world = lock(&probe.world);
        assert_eq!(world.starts, fail_at);
        assert!(world.running.is_none());
    }

    // Spawn succeeded but the optional session could not be built. Its
    // identity write must not be lost behind a successful cleanup.
    let mut probe = linux_probe(LinuxScript {
        partial_offload: true,
        ..LinuxScript::default()
    });
    lock(&probe.world).fail_after_optional_spawn = true;
    fail_journal(&mut probe.measurement, linux_target(), 2, false).await;
    let world = lock(&probe.world);
    assert_eq!(world.starts, 2);
    assert!(world.running.is_none());
}

#[tokio::test]
async fn a_failed_probe_journal_write_during_mac_offload_fails_the_run() {
    let instances = InstancePolicy::Automatic { max: 1 };
    for (fail_at, clearing) in [(1, true), (2, false), (2, true)] {
        let mut probe = mac_probe(MacScript::default(), instances, true);
        fail_journal(
            &mut probe.measurement,
            mac_target(instances, None),
            fail_at,
            clearing,
        )
        .await;
        let world = lock(&probe.world);
        assert_eq!(world.starts.len(), fail_at);
        if fail_at == 2 {
            assert!(world.starts[1].ple_ssd_offload);
        }
        assert!(world.running.is_none());
    }
}

#[tokio::test]
async fn a_failed_or_cancelled_mac_start_stops_the_child_before_restoration() {
    use MacStartFault::{CancelReadiness, NoSession, NotReady};
    for (fault, phase) in [
        (NoSession, ProbePhase::Failed),
        (NotReady, ProbePhase::Failed),
        (CancelReadiness, ProbePhase::Cancelled),
    ] {
        let (_root, state) = state();
        let target = mac_target(InstancePolicy::Pinned(1), None);
        let mut probe = mac_probe(MacScript::default(), target.instances, false);
        lock(&probe.world).start_fault = Some((1, fault));
        let cancel = lock(&probe.world).cancel.clone();
        let run = probe_run(
            &state,
            Production::default(),
            request("mac-start", target),
            &mut probe.measurement,
            Some(cancel),
        )
        .await;
        assert_eq!(run.outcome.phase, phase, "{:?}", run.outcome);
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
        assert!(read_probe_run(&state).unwrap().unwrap().engine.is_none());
        assert!(!probe.measurement.shutdown_pending());
        let world = lock(&probe.world);
        assert_eq!(world.loads, 0);
        assert!(world.running.is_none() && world.first_stop.is_some());
    }
}

#[tokio::test]
async fn an_unconfirmed_mac_stop_retains_the_exact_engine_until_explicit_recovery() {
    use MacStartFault::{CancelReadiness, NoSession, NotReady};
    // Fail the ordinary stop, the transition to fixed rows or the stop
    // of a second child that failed during startup.
    for (fixed, engine, fault) in [
        (false, 1, None),
        (true, 1, None),
        (true, 2, Some(NoSession)),
        (true, 2, Some(NotReady)),
        (true, 2, Some(CancelReadiness)),
    ] {
        let (_root, state) = state();
        let target = mac_target(InstancePolicy::Pinned(1), None);
        let previous = previous_receipt(&state, &target);
        let mut probe = mac_probe(MacScript::default(), target.instances, false);
        let cancel = {
            let mut world = lock(&probe.world);
            world.rows = fixed.then_some((2, 32_768));
            world.start_fault = fault.map(|fault| (engine, fault));
            world.refuse_stop_at = Some(engine);
            world.cancel.clone()
        };
        let run = probe_run(
            &state,
            Production::default(),
            request("mac-stop", target.clone()),
            &mut probe.measurement,
            Some(cancel),
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
        assert_eq!(run.production.events, ["drained", "stop", "reopen"]);
        assert!(run.outcome.report.is_none() && run.outcome.receipt.is_none());
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        let mut record = read_probe_run(&state).unwrap().unwrap();
        assert_eq!(record.phase, ProbePhase::Measuring);
        let plan = recovery_plan(&record, None).unwrap();
        let expected = ProbeEngine {
            start_time: engine as u64,
            ..identity(MAC_PID)
        };
        assert_eq!(plan.stop_engine, Some(expected));
        assert!(probe.measurement.shutdown_pending());

        // The next stop would succeed. A new measurement cannot retry it.
        let result = probe
            .measurement
            .measure(&mut MeasureContext {
                kv_cache: crate::capacity::elastic::KvCache::F16,
                run_id: "mac-retry",
                trigger: ProbeTrigger::Explicit,
                profile: &target.profile,
                full_context: false,
                cancel: ProbeCancel::new(),
                reusable: None,
                recorder: &mut FailingJournal {
                    starts: 0,
                    fail_at: 1,
                    clearing: false,
                    failed: false,
                },
            })
            .await;
        assert!(matches!(result, Measured::Failed(_)));
        {
            let world = lock(&probe.world);
            assert_eq!(world.starts.len(), engine);
            assert_eq!(world.loads, 1);
            assert_eq!(world.refuse_stop_at, None);
            assert_eq!(world.identity(), plan.stop_engine);
            assert_eq!(world.running.unwrap().mac_rows, (engine == 2).then_some(2));
        }
        assert!(probe.measurement.engines_mut().checked_stop().await);
        recover(&state, &mut record, &plan).unwrap();
        assert_eq!(record.phase, ProbePhase::Interrupted);
        assert!(record.engine.is_none());
    }
}

#[tokio::test]
async fn cancellation_during_router_stop_prevents_a_second_launch() {
    let (_root, state) = state();
    let mut probe = linux_probe(LinuxScript {
        truth_percent: 95,
        ..LinuxScript::default()
    });
    let attempt = request("linux-cancel-on-stop", linux_target());
    {
        let mut world = lock(&probe.world);
        world.cancel = attempt.cancel.clone();
        world.cancel_on_stop = true;
    }
    let run = probe_run(
        &state,
        Production::default(),
        attempt,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Cancelled);
    assert_eq!(lock(&probe.world).starts, 1);
    assert!(read_probe_run(&state).unwrap().unwrap().engine.is_none());
}

async fn refuse_router_stop(
    state: &Path,
    script: LinuxScript,
    mode: ProbeMode,
    router: usize,
) -> LinuxProbe {
    let target = linux_target();
    let receipt = current_receipt(state, &target.profile);
    let report = read_report(state, "llama", "qwen4-abliterated").unwrap();
    let mut probe = linux_probe(script);
    lock(&probe.world).refuse_stop_at = Some(router);
    let mut attempt = request("linux-stop", target.clone());
    attempt.mode = mode;
    let run = probe_run(
        state,
        Production::default(),
        attempt,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    assert!(run.outcome.detail.is_some_and(|text| !text.is_empty()));
    assert!(run.outcome.receipt.is_none());
    assert!(run.outcome.report.is_none());
    assert!(run.outcome.candidate.is_none());
    assert_eq!(run.production.events, ["drained", "stop", "reopen"]);
    assert_eq!(current_receipt(state, &target.profile), receipt);
    assert_eq!(
        read_report(state, "llama", "qwen4-abliterated").unwrap(),
        report
    );
    assert!(
        crate::capacity::read_candidate(state, "linux-stop")
            .unwrap()
            .is_none()
    );
    let record = read_probe_run(state).unwrap().unwrap();
    assert_eq!(record.phase, ProbePhase::Measuring);
    assert_eq!(record.engine, Some(identity(ROUTER_PID)));
    assert_eq!(record.previous_receipt, receipt);
    assert!(record.candidate.is_none());
    {
        let world = lock(&probe.world);
        assert_eq!(world.starts, router);
        assert_eq!(world.refuse_stop_at, None);
        assert_eq!(world.running, Some(world.loads.last().unwrap().0));
    }
    probe
}

#[tokio::test]
async fn an_unconfirmed_router_stop_preserves_the_last_report_until_recovery() {
    let (_root, state) = state();
    let mut prior = linux_probe(LinuxScript::default());
    let applied = probe_run(
        &state,
        Production::default(),
        request("linux-before-stop", linux_target()),
        &mut prior.measurement,
        None,
    )
    .await;
    assert_eq!(applied.outcome.phase, ProbePhase::Applied);
    let path = applied.outcome.report.unwrap();
    let previous = std::fs::read(&path).unwrap();
    let mut probe = refuse_router_stop(&state, LinuxScript::default(), ProbeMode::Apply, 1).await;
    assert_eq!(loads(&probe.world), [(184_320, true)]);
    assert_eq!(
        lock(&probe.world).asks,
        [184_320 - VALIDATION_MARGIN_TOKENS]
    );

    let mut controller = ProbeController::new(&state, Production::default());
    let error = controller
        .run(request("next", linux_target()), &mut probe.measurement)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        crate::capacity::probe::ProbeStartError::AlreadyRunning(id) if id == "linux-stop"
    ));
    assert!(controller.host().events.is_empty());

    let mut record = read_probe_run(&state).unwrap().unwrap();
    let plan = recovery_plan(&record, None).unwrap();
    assert_eq!(plan.stop_engine, Some(identity(ROUTER_PID)));
    assert!(Routers(Arc::clone(&probe.world)).checked_stop().await);
    assert_eq!(lock(&probe.world).running, None);
    recover(&state, &mut record, &plan).unwrap();
    let recovered = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(recovered.phase, ProbePhase::Interrupted);
    assert_eq!(recovered.engine, None);
    assert_eq!(std::fs::read(path).unwrap(), previous);
    assert_eq!(
        current_receipt(&state, &linux_target().profile),
        applied.outcome.receipt
    );
}

#[tokio::test]
async fn an_unconfirmed_router_stop_blocks_the_next_load() {
    let (_root, state) = state();
    // Normally the search steps up to 229,376 before recall.
    let script = LinuxScript {
        truth_percent: 95,
        ..LinuxScript::default()
    };
    let probe = refuse_router_stop(&state, script, ProbeMode::Apply, 1).await;
    assert_eq!(loads(&probe.world), [(184_320, true)]);
    assert!(lock(&probe.world).asks.is_empty());
}

#[tokio::test]
async fn an_unconfirmed_router_stop_is_fatal_even_for_optional_offload() {
    // Fail either at the transition to the optional trial or at its own stop.
    for router in [1, 2] {
        let (_root, state) = state();
        previous_receipt(&state, &linux_target());
        let script = LinuxScript {
            partial_offload: true,
            ..LinuxScript::default()
        };
        let probe = refuse_router_stop(&state, script, ProbeMode::DryRun, router).await;
        let expected = [(184_320, true), (262_144, false)];
        assert_eq!(loads(&probe.world), expected[..router]);
        assert_eq!(lock(&probe.world).asks.len(), router);
    }
}

#[tokio::test]
async fn a_linux_probe_on_the_qualification_coefficients_loads_once_at_184_320() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript::default());
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-1", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(loads(&probe.world), [(184_320, true)]);
    assert!(
        !loads(&probe.world)
            .iter()
            .any(|(context, _)| *context == 188_416)
    );
    assert_eq!(
        lock(&probe.world).asks,
        [184_320 - VALIDATION_MARGIN_TOKENS]
    );
    let receipt = applied_receipt(&state, &target, 1);
    assert_eq!(receipt.context_tokens, 184_320);
    assert!(
        receipt
            .method
            .starts_with("quip-probe v1 llama Q3_K_M k=1: validated 184320")
    );

    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    // One GPU's report has none of a split's fields.
    let json = serde_json::to_value(&report).unwrap();
    assert!(
        ["devices", "tensor_split", "pipeline"]
            .iter()
            .all(|key| json.get(key).is_none())
    );
    assert!(json["steps"].as_array().unwrap().iter().all(|step| {
        ["device_memory", "host_compute", "pipeline_fell_back"]
            .iter()
            .all(|key| step.get(key).is_none())
    }));
    let decision = &report.decision;
    assert_eq!((decision.instances, decision.parallel), (1, 1));
    assert_eq!(decision.output_tokens, 23_040);
    assert_eq!(decision.quantization.as_deref(), Some("Q3_K_M"));
    // The Linux bound and its reasons.
    assert!(decision.reasons[0].contains("One model copy uses one GPU"));
    assert!(
        decision
            .reasons
            .iter()
            .any(|reason| reason.contains("--parallel 1"))
    );
    assert!(
        report
            .alternatives
            .iter()
            .any(|alternative| { alternative.instances == Some(2) && !alternative.available })
    );
    assert_eq!(report.conditions.gpu_free_bytes, Some(24_066 * MIB));
    let fit = report.vram_model.unwrap();
    assert_eq!(fit.overhead_points.len(), 1);
    assert!(
        decision
            .limited_by
            .starts_with("GPU memory: 1,122 MiB free at 184,320 tokens")
    );
    let load = &report.steps[0];
    assert_eq!(load.load.as_ref().unwrap().cold, None);
    assert_eq!(load.decode_tokens_per_second, Some(120));
}

/// A probe on a host that lists two GPUs records the receipt it applies as
/// an earlier measurement, and the receipt it replaced, measured before the
/// second GPU arrived, so a later choice of GPUs can restore either.
#[tokio::test]
async fn a_probe_records_the_receipt_it_applies_and_the_one_it_replaces() {
    use crate::capacity::{
        host::{
            GpuFacts, GpuSetFacts,
            gpu::tests::{FIRST, SECOND},
            inventory::set_token,
        },
        validations::{Stored, read_validations, tests::report},
        write_report,
    };
    let listing = |uuids: &[&str]| {
        let mut listed = facts("linux");
        for (index, uuid) in uuids.iter().enumerate() {
            listed.push(HostFact::new(
                format!("gpu.{index}.model"),
                "NVIDIA GeForce RTX 4090",
            ));
            listed.push(HostFact::new(format!("gpu.{index}.uuid"), *uuid));
        }
        listed.push(HostFact::new("driver", "595.91.07"));
        listed
    };
    let (one, two) = (listing(&[FIRST]), listing(&[FIRST, SECOND]));
    let (_root, state) = state();
    let mut before = linux_target();
    before.profile.host = fingerprint(&one);
    let replaced = previous_receipt(&state, &before);
    write_report(&state, &report(&replaced, &one)).unwrap();

    let used = vec![FIRST.to_owned(), SECOND.to_owned()];
    let mut target = linux_target();
    target.profile.host = fingerprint(&two);
    target.profile.backend_revision =
        format!("{} {}", target.profile.backend_revision, set_token(&used));
    target.gpus = GpuFacts::Known(GpuSetFacts {
        limits: None,
        listed: 2,
        legacy: Some(FIRST.into()),
        used: used.clone(),
        memory_total_mib: vec![Some(24_564); 2],
    });
    let mut request = request("linux-gpus", target.clone());
    request.host_facts = two.clone();
    let mut probe = linux_probe(two_gpus([1_000, 1_000]));
    let run = probe_run(
        &state,
        Production::default(),
        request,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let applied = applied_receipt(&state, &target, 1);
    let Stored::Read(entries) = read_validations(&state, "llama", "qwen4-abliterated") else {
        panic!("no validations");
    };
    let recorded: Vec<_> = entries
        .iter()
        .map(|entry| {
            (
                entry.receipt(),
                entry.host_facts.clone(),
                entry.used_gpus.clone(),
            )
        })
        .collect();
    assert_eq!(
        recorded,
        [(applied, two, used), (replaced, one, Vec::new())]
    );
}

#[tokio::test]
async fn a_linux_probe_on_an_unqualified_gpu_says_so_in_the_receipt() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe_on(LinuxScript::default(), false);
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-unqualified", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let receipt = applied_receipt(&state, &target, 1);
    assert_eq!(receipt.context_tokens, 184_320);
    assert!(
        receipt
            .method
            .starts_with("quip-probe v1 llama Q3_K_M on an unqualified GPU k=1: validated 184320"),
        "{}",
        receipt.method
    );
}

#[tokio::test]
async fn optimistic_coefficients_fail_a_load_then_refit_within_four_loads() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript {
        truth_percent: 105,
        ..LinuxScript::default()
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-optimistic", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let loads = loads(&probe.world);
    assert_eq!(loads[0], (184_320, false));
    assert!(loads.len() <= 4, "{loads:?}");
    assert!(loads.iter().any(|(context, _)| *context == 65_536));
    let context = applied_receipt(&state, &target, 1).context_tokens;
    assert_eq!(loads.last(), Some(&(context, true)));
    // The real ceiling: 5% more VRAM per token leaves 143,360.
    assert_eq!(context, 143_360);
    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let outcomes: Vec<ProbeStepOutcome> = report
        .steps
        .iter()
        .filter(|step| step.kind == ProbeStepKind::Load)
        .map(|step| step.outcome)
        .collect();
    assert_eq!(outcomes[0], ProbeStepOutcome::LoadFailed);
    assert!(outcomes.contains(&ProbeStepOutcome::ReserveShort));
    // The fitted slope is the real one.
    let slope = report.vram_model.unwrap().bytes_per_token;
    let real = QWEN4_B13085_OVERHEAD.bytes_per_token * 105 / 100;
    assert!(slope.abs_diff(real) < 200, "{slope} {real}");
}

#[tokio::test]
async fn pessimistic_coefficients_step_up_exactly_once() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript {
        truth_percent: 95,
        ..LinuxScript::default()
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-pessimistic", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(loads(&probe.world), [(184_320, true), (229_376, true)]);
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 229_376);
}

#[tokio::test]
async fn a_cold_page_cache_shows_in_the_plan_and_an_automatic_probe_refuses_it() {
    let cold = LinuxScript {
        prediction: LoadPrediction {
            file_bytes: 18_500_000_000,
            resident_bytes: Some(0),
            unknown: None,
        },
        ..LinuxScript::default()
    };
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(cold.clone());
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-cold", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let notice = run
        .progress
        .iter()
        .find_map(|progress| progress.step.notice.clone())
        .unwrap();
    assert!(notice.starts_with("Load at 184,320 tokens"), "{notice}");
    assert!(
        notice.contains("read up to 18.5 GB from disk (about 90 s)"),
        "{notice}"
    );
    // The first load is planned at the cold estimate.
    let first_load = run
        .progress
        .iter()
        .find(|progress| progress.step.detail.starts_with("Loading at"))
        .unwrap();
    assert_eq!(first_load.step.eta, Some(Duration::from_secs(90)));
    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(
        report.steps[0].load.as_ref().unwrap().predicted,
        Some(crate::capacity::PredictedLoad::Cold)
    );

    // An automatic probe never loads cold.
    let (_root, state) = self::state();
    let previous = previous_receipt(&state, &target);
    let mut probe = linux_probe(cold);
    let mut automatic = request("linux-automatic", target.clone());
    automatic.trigger = ProbeTrigger::Automatic;
    let run = probe_run(
        &state,
        Production::default(),
        automatic,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Deferred);
    assert_eq!(run.outcome.deferred, Some(DeferReason::ColdWeights));
    assert_eq!(lock(&probe.world).starts, 0);
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
}

#[test]
fn validation_failure_names_recall_and_memory_without_copying_raw_errors() {
    let mut load = ProbeStep::new(ProbeStepKind::Load, ProbeStepOutcome::ReserveShort);
    load.context_tokens = Some(933_888);
    let mut error = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Error);
    error.context_tokens = Some(929_792);
    error.detail = Some("private backend response".into());
    let detail = linux::validation_failure("validation failed".into(), &[load, error]);
    assert!(detail.contains("933,888 tokens during load"));
    assert!(detail.contains("reserve"));
    assert!(detail.contains("worker"));
    assert!(!detail.contains("private"));

    let good = answer(928_768, true, 7_000.0, 70.0);
    assert_eq!(good.recall_failure(), None);
    for (failed, reason) in [
        (
            Answer {
                recalled: false,
                ..good.clone()
            },
            "all four markers",
        ),
        (
            Answer {
                complete: false,
                ..good.clone()
            },
            "incomplete",
        ),
        (
            Answer {
                prompt_tokens: None,
                ..good.clone()
            },
            "prompt token count",
        ),
        (
            Answer {
                prompt_tokens: Some(3),
                ..good
            },
            "prompt token count",
        ),
    ] {
        let mut step = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::RecallFailed);
        step.context_tokens = Some(929_792);
        step.detail = failed.recall_failure().map(str::to_owned);
        let detail = linux::validation_failure("validation failed".into(), &[step]);
        assert!(detail.contains(reason), "{detail}");
        assert_eq!(detail.contains("markers"), !failed.recalled);
    }
}

#[tokio::test]
async fn deep_decode_must_keep_three_quarters_of_shallow_decode() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript {
        deep_percent: 62,
        ..LinuxScript::default()
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-slow-decode", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    assert!(
        run.outcome
            .detail
            .as_deref()
            .unwrap()
            .starts_with("validation failed at 184,320")
    );
    let detail = run.outcome.detail.as_deref().unwrap();
    for tokens in ["184,320", "180,224"] {
        assert!(
            detail.contains(&format!("At {tokens} tokens, decode at depth")),
            "{detail}"
        );
    }
    for input in ["183,296", "179,200"] {
        assert!(
            detail.contains(&format!("74.40 tokens/s (255 in 3427419355 ns at {input} input tokens), under 75% of 120.00 near the start (255 in 2125000000 ns")),
            "{detail}"
        );
    }
    // The second validation reloaded 4,096 tokens lower.
    assert_eq!(loads(&probe.world), [(184_320, true), (180_224, true)]);
    assert_eq!(current_receipt(&state, &target.profile), None);
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );

    let (_root, state) = self::state();
    let mut probe = linux_probe(LinuxScript {
        deep_percent: 84,
        ..LinuxScript::default()
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-decode", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 184_320);
    let report = read_report(&state, &target.profile.backend, &target.profile.model)
        .unwrap()
        .unwrap();
    let validation = report
        .steps
        .iter()
        .find(|step| step.kind == ProbeStepKind::Validate)
        .unwrap();
    let detail = validation.detail.as_deref().unwrap();
    assert!(
        detail.contains(
            "100.80 tokens/s (255 in 2529761905 ns at 183,296 input tokens), at least 75% of 120.00"
        ),
        "{detail}"
    );
}

/// Only a load verified entirely on the GPU counts. A spilled load, one
/// whose placement is unknown or unreported, and one the oracle refused
/// as spilled all fail, and the search goes on below them.
#[tokio::test]
async fn a_linux_load_not_verified_entirely_on_the_gpu_fails() {
    let target = linux_target();
    for placed in [
        Placed::Reported(PlacementVerdict::Spilled),
        Placed::Reported(PlacementVerdict::Unknown),
        Placed::Missing,
        Placed::Refused,
    ] {
        let (_root, state) = state();
        let mut probe = linux_probe(LinuxScript {
            placements: vec![(0, placed)],
            ..LinuxScript::default()
        });
        let run = probe_run(
            &state,
            Production::default(),
            request("linux-placement", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(
            run.outcome.phase,
            ProbePhase::Applied,
            "{placed:?} {:?}",
            run.outcome
        );
        let loads = loads(&probe.world);
        assert_eq!(loads[0], (184_320, true), "{placed:?}");
        assert!(loads.len() > 1, "{placed:?} {loads:?}");
        // No validation ran on the load that failed.
        assert!(
            !lock(&probe.world)
                .asks
                .contains(&(184_320 - VALIDATION_MARGIN_TOKENS)),
            "{placed:?}"
        );
        let context = applied_receipt(&state, &target, 1).context_tokens;
        assert!(context < 184_320, "{placed:?} {context}");
        let report = read_report(&state, "llama", "qwen4-abliterated")
            .unwrap()
            .unwrap();
        let first = &report.steps[0];
        assert_eq!(first.outcome, ProbeStepOutcome::Spilled, "{placed:?}");
        if matches!(
            placed,
            Placed::Reported(PlacementVerdict::Unknown) | Placed::Missing
        ) {
            assert_eq!(
                first.detail.as_deref(),
                Some("Quip could not confirm that the model loaded entirely on the GPU")
            );
        }
        let facts = first.placement.as_ref().unwrap();
        assert_eq!(
            facts.verdict,
            match placed {
                Placed::Reported(verdict) => verdict,
                Placed::Missing => PlacementVerdict::Unknown,
                Placed::Refused => PlacementVerdict::Spilled,
                Placed::FellBack => unreachable!("not scripted here"),
            }
        );
        assert_eq!(facts.expected_vram_bytes, Some(q3().predict(184_320)));
        if placed != Placed::Refused {
            // The worker's VRAM and free memory of the failed load are kept.
            assert_eq!(
                facts.worker_vram_bytes,
                Some(q3().predict(184_320).div_ceil(MIB) * MIB)
            );
            assert!(facts.gpu_free_bytes.is_some());
        }
        // Every later load was full.
        assert!(
            report.steps[1..]
                .iter()
                .filter(|step| step.kind == ProbeStepKind::Load)
                .all(|step| step.placement.as_ref().unwrap().verdict == PlacementVerdict::Full)
        );
        assert_eq!(lock(&probe.world).running, None);
    }
}

/// A split load that no signal confirms entirely on the GPUs fails as on
/// one GPU, and its step says the GPUs.
#[tokio::test]
async fn an_unconfirmed_split_load_fails_naming_the_gpus() {
    let target = linux_target();
    let (_root, state) = state();
    let mut probe = linux_probe(LinuxScript {
        placements: vec![(0, Placed::Reported(PlacementVerdict::Unknown))],
        ..two_gpus([1_000, 1_000])
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-split-unconfirmed", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let loads = loads(&probe.world);
    assert_eq!(loads[0], (933_888, true));
    assert!(applied_receipt(&state, &target, 1).context_tokens < 933_888);
    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let first = &report.steps[0];
    assert_eq!(first.outcome, ProbeStepOutcome::Spilled);
    assert_eq!(
        first.detail.as_deref(),
        Some("Quip could not confirm that the model loaded entirely on the GPUs")
    );
}

/// A split load that fit only after llama.cpp turned pipeline parallelism
/// off failed like a load out of memory: the search goes on below it and
/// never validates it.
#[tokio::test]
async fn a_linux_load_whose_pipeline_fell_back_fails() {
    let target = linux_target();
    let (_root, state) = state();
    let mut probe = linux_probe(LinuxScript {
        placements: vec![(0, Placed::FellBack)],
        ..LinuxScript::default()
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-fell-back", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let loads = loads(&probe.world);
    assert_eq!(loads[0], (184_320, true));
    assert!(loads.len() > 1, "{loads:?}");
    assert!(
        !lock(&probe.world)
            .asks
            .contains(&(184_320 - VALIDATION_MARGIN_TOKENS))
    );
    assert!(applied_receipt(&state, &target, 1).context_tokens < 184_320);
    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let first = &report.steps[0];
    assert_eq!(first.outcome, ProbeStepOutcome::LoadFailed);
    assert_eq!(first.placement, None);
    assert_eq!(
        first.detail.as_deref(),
        Some(
            "llama.cpp turned pipeline parallelism off for the load because its compute \
             buffers did not fit with it on"
        )
    );
    assert_eq!(lock(&probe.world).running, None);
}

/// `--allow-partial-offload` measures the ceiling entirely on the GPU,
/// then loads a third more, 262,144 tokens, with llama.cpp's fit and
/// validates it. The receipt keeps the full-offload ceiling; the spilled
/// context is an alternative with its recall and decode at depth, which
/// writes no candidate. Another GPU job during that step only says it was
/// not measured.
#[tokio::test]
async fn partial_offload_measures_a_spilled_context_beside_the_full_offload_ceiling() {
    assert_eq!(
        crate::capacity::probe::measure::partial_offload_context(184_320, MODEL_LIMIT),
        Some(262_144)
    );
    assert_eq!(
        crate::capacity::probe::measure::partial_offload_context(MODEL_LIMIT, MODEL_LIMIT),
        None
    );
    let target = linux_target();
    let (_root, state) = state();
    let mut probe = linux_probe(LinuxScript {
        partial_offload: true,
        ..LinuxScript::default()
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-spill", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(loads(&probe.world), [(184_320, true), (262_144, false)]);
    assert_eq!(
        lock(&probe.world).asks,
        [
            184_320 - VALIDATION_MARGIN_TOKENS,
            262_144 - VALIDATION_MARGIN_TOKENS
        ]
    );
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 184_320);
    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let spill: Vec<_> = report
        .alternatives
        .iter()
        .filter(|alternative| alternative.is_partial_offload())
        .collect();
    let [spill] = spill.as_slice() else {
        panic!("one partial offload alternative: {:?}", report.alternatives);
    };
    assert_eq!(spill.context_tokens, Some(262_144));
    assert!(!spill.is_validated());
    // 108 tokens/s at depth entirely on the GPU, 65 with part on the CPU.
    assert_eq!(
        spill.reason.as_deref(),
        Some("with CPU spill: 262,144 passed, recall exact, decode 65 tokens/s at depth (−40%)")
    );
    let load = report
        .steps
        .iter()
        .find(|step| step.kind == ProbeStepKind::Load && step.context_tokens == Some(262_144))
        .unwrap();
    assert_eq!(load.outcome, ProbeStepOutcome::Passed);
    assert_eq!(
        load.placement.as_ref().unwrap().verdict,
        PlacementVerdict::Spilled
    );
    // Only the run's own profile is a candidate; the spill is none.
    assert!(
        crate::capacity::read_candidate(&state, "linux-spill")
            .unwrap()
            .is_none()
    );
    assert_eq!(lock(&probe.world).running, None);

    let (_busy_root, busy) = crate::capacity::tests::state();
    let state = busy;
    let mut probe = linux_probe(LinuxScript {
        partial_offload: true,
        foreign_at_load: Some(1),
        ..LinuxScript::default()
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-spill-busy", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 184_320);
    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let spill = report
        .alternatives
        .iter()
        .find(|alternative| alternative.is_partial_offload())
        .unwrap();
    assert!(
        spill
            .reason
            .as_deref()
            .unwrap()
            .starts_with("with CPU spill: not measured: Stopped the capacity probe"),
        "{spill:?}"
    );
    assert_eq!(lock(&probe.world).running, None);
}

/// A partial-offload load that llama.cpp's fit kept entirely on the GPU
/// says so in its alternative, naming the GPU, or on a split the GPUs: on
/// one GPU whose worker needs 60% of the prediction, the search's ceiling
/// of 532,480 tokens leaves room at 720,896; on a split whose full-offload
/// load at the model limit spilled, the ceiling stays at 933,888 and the
/// fit's load at the limit does not spill.
#[tokio::test]
async fn a_partial_offload_load_that_still_fit_names_the_gpu_or_the_gpus() {
    let target = linux_target();
    let cases = [
        (
            LinuxScript {
                partial_offload: true,
                truth_percent: 60,
                ..LinuxScript::default()
            },
            532_480,
            720_896,
            "with CPU spill: 720,896 passed, recall exact, decode 108 tokens/s at depth (+0%); \
             the load still fit entirely on the GPU",
        ),
        (
            LinuxScript {
                partial_offload: true,
                placements: vec![(1, Placed::Reported(PlacementVerdict::Spilled))],
                ..two_gpus([900, 900])
            },
            933_888,
            1_048_576,
            "with CPU spill: 1,048,576 passed, recall exact, decode 108 tokens/s at depth \
             (+0%); the load still fit entirely on the GPUs",
        ),
    ];
    for (script, ceiling, context, reason) in cases {
        let (_root, state) = state();
        let mut probe = linux_probe(script);
        let run = probe_run(
            &state,
            Production::default(),
            request("linux-spill-fit", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        assert_eq!(loads(&probe.world).last(), Some(&(context, true)));
        let report = read_report(&state, "llama", "qwen4-abliterated")
            .unwrap()
            .unwrap();
        let spill = report
            .alternatives
            .iter()
            .find(|alternative| alternative.is_partial_offload())
            .unwrap();
        assert_eq!(spill.context_tokens, Some(context));
        assert_eq!(spill.reason.as_deref(), Some(reason));
        assert_eq!(applied_receipt(&state, &target, 1).context_tokens, ceiling);
    }
}

#[tokio::test]
async fn another_gpu_job_stops_the_probe_engine_and_defers() {
    let (_root, state) = state();
    let target = linux_target();
    let previous = previous_receipt(&state, &target);
    let mut probe = linux_probe(LinuxScript {
        foreign_at_load: Some(0),
        ..LinuxScript::default()
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-foreign", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Deferred);
    assert_eq!(run.outcome.deferred, Some(DeferReason::GpuBusy));
    let detail = run.outcome.detail.unwrap();
    assert!(
        detail.starts_with("Stopped the capacity probe: process 48213 (python3)"),
        "{detail}"
    );
    assert_eq!(lock(&probe.world).running, None);
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
}

// A probe split across two GPUs.

fn two_gpus(truth_per_mille: [u64; 2]) -> LinuxScript {
    LinuxScript {
        split: Some(TwoGpus {
            idle_free_mib: [24_066, 24_210],
            truth_per_mille,
        }),
        ..LinuxScript::default()
    }
}

pub(super) fn split_speed_target() -> CapacityTarget {
    use crate::{
        capacity::{
            LlamaSet,
            host::{GpuFacts, GpuSetFacts},
        },
        engine::llama_weights::GgufTier,
    };
    let mut target = linux_target();
    let entry = &MODEL_CATALOG[0];
    let candidate = entry.linux_candidate;
    let artifact = candidate.model_artifact;
    target.profile.backend = candidate.backend.into();
    let gpus = GpuFacts::Known(GpuSetFacts {
        limits: None,
        listed: 2,
        legacy: None,
        used: two_gpu_split()
            .devices
            .into_iter()
            .map(|gpu| gpu.uuid)
            .collect(),
        memory_total_mib: vec![Some(24_564); 2],
    });
    target.profile.backend_revision = LlamaSet::plan(entry, GgufTier::setup(entry), &gpus)
        .unwrap()
        .backend_revision;
    target.gpus = gpus;
    target.profile.weights = format!("{}@{}:Q3_K_M", artifact.repository, artifact.revision);
    target
}

#[tokio::test]
async fn split_decode_is_only_for_the_current_ordinary_load() {
    let (_root, state) = state();
    let target = split_speed_target();
    // Leave room for a fitted load, with both placement signals, after
    // the failed step up and successful ordinary reload at the ceiling.
    let mut probe = linux_probe(LinuxScript {
        deep_percent: 62,
        partial_offload: true,
        placements: vec![(1, Placed::Reported(PlacementVerdict::Spilled))],
        ..two_gpus([900, 900])
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-split-speed-fit", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let receipt = applied_receipt(&state, &target, 1);
    assert_eq!(receipt.context_tokens, 933_888);
    assert!(receipt.method.contains("split decode v1"));
    let report = read_report(&state, &target.profile.backend, &target.profile.model)
        .unwrap()
        .unwrap();
    let validations: Vec<_> = report
        .steps
        .iter()
        .filter(|step| step.kind == ProbeStepKind::Validate)
        .collect();
    assert_eq!(validations.len(), 2);
    let (full, fitted) = (validations[0], validations[1]);
    assert_eq!(full.outcome, ProbeStepOutcome::Passed);
    assert_eq!(full.context_tokens, Some(receipt.context_tokens));
    let detail = full.detail.as_deref().unwrap();
    for expected in [
        "74.40 tokens/s (255 in 3427419355 ns at 932,864 input tokens)",
        "met split floor 58.3172 (margin +16.082771)",
        "120.00 near the start (255 in 2125000000 ns at 11,264 input tokens)",
    ] {
        assert!(detail.contains(expected), "{detail}");
    }
    assert_eq!(fitted.context_tokens, Some(MODEL_LIMIT));
    assert_eq!(fitted.outcome, ProbeStepOutcome::DecodeSlow);
    assert!(fitted.detail.as_deref().unwrap().contains("under 75%"));
    let load = report
        .steps
        .iter()
        .rev()
        .find(|step| step.kind == ProbeStepKind::Load)
        .unwrap();
    let placement = load.placement.as_ref().unwrap();
    assert_eq!(placement.verdict, PlacementVerdict::Full);
    assert_eq!(placement.signals.len(), 2);
    let alternative = report
        .alternatives
        .iter()
        .find(|a| a.is_partial_offload())
        .unwrap();
    assert!(alternative.reason.as_deref().unwrap().contains("under 75%"));
}

#[tokio::test]
async fn split_decode_replaces_only_the_missed_sample_on_the_same_worker() {
    let (_root, state) = state();
    let target = split_speed_target();
    let mut probe = linux_probe(LinuxScript {
        split_warmup: Some(answer(6_101, false, 4_000.0, 240.0)),
        replies: vec![
            answer(6_112, true, 4_000.0, 120.0),
            answer(932_860, false, 4_200.0, 100.0),
            answer(932_852, true, 4_200.0, 65.0),
        ],
        ..two_gpus([1_000, 1_000])
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("split-retry", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let receipt = applied_receipt(&state, &target, 1);
    assert!(
        receipt.method.contains("decode 65 of 120 tokens/s"),
        "{}",
        receipt.method
    );
    let world = lock(&probe.world);
    assert_eq!(world.starts, 1);
    assert_eq!(world.asks, [0, 932_864, 932_864]);
    let report = read_report(&state, &target.profile.backend, &target.profile.model)
        .unwrap()
        .unwrap();
    let [load, missed, retry, failed, passed] = report.steps.as_slice() else {
        panic!("unexpected steps: {:?}", report.steps);
    };
    assert_eq!(load.prompt_tokens, Some(6_101));
    assert_eq!(load.decode_tokens_per_second, Some(240));
    assert_eq!(missed.outcome, ProbeStepOutcome::RecallFailed);
    assert_eq!(missed.duration_ms, None);
    assert!(
        missed
            .detail
            .as_deref()
            .unwrap()
            .ends_with("(255 in 1062500000 ns at 6,101 input tokens)")
    );
    assert_eq!(retry.kind, ProbeStepKind::Calibrate);
    assert_eq!(retry.outcome, ProbeStepOutcome::Passed);
    assert_eq!(retry.prompt_tokens, Some(6_112));
    assert_eq!(retry.decode_tokens_per_second, Some(120));
    assert!(retry.duration_ms.unwrap() >= 3_653);
    assert_eq!(
        retry.detail.as_deref(),
        Some("short retry passed (255 in 2125000000 ns at 6,112 input tokens)")
    );
    assert_eq!(failed.outcome, ProbeStepOutcome::RecallFailed);
    assert!(
        failed
            .detail
            .as_deref()
            .unwrap()
            .ends_with("(255 in 2550000000 ns at 932,860 input tokens)")
    );
    assert_eq!(passed.outcome, ProbeStepOutcome::Passed);
    assert!(
        passed
            .detail
            .as_deref()
            .unwrap()
            .contains("120.00 near the start (255 in 2125000000 ns at 6,112 input tokens)")
    );
    let progress = |prefix: &str| {
        &run.progress
            .iter()
            .find(|p| p.step.detail.starts_with(prefix))
            .unwrap()
            .step
    };
    let validating = progress("Validating");
    assert_eq!(progress("Retrying short").step, validating.step);
    assert_eq!(progress("Retrying recall").step, validating.step);
    assert_eq!(validating.eta.unwrap().as_secs(), 232);
}

#[tokio::test]
async fn split_decode_stops_after_one_failed_short_retry_per_load() {
    let target = split_speed_target();
    let miss = answer(6_144, false, 4_000.0, 120.0);
    for (retry, reason) in [
        (miss.clone(), "all four markers"),
        (
            Answer {
                recalled: true,
                output_tokens: Some(255),
                ..miss.clone()
            },
            "expected 256",
        ),
        (
            Answer {
                recalled: true,
                prompt_tokens: None,
                ..miss.clone()
            },
            "prompt token count",
        ),
    ] {
        let (_root, state) = state();
        let mut probe = linux_probe(LinuxScript {
            split_warmup: Some(miss.clone()),
            replies: vec![retry; 2],
            ..two_gpus([1_000, 1_000])
        });
        let run = probe_run(
            &state,
            Production::default(),
            request("failed-retry", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed);
        let detail = read_probe_run(&state).unwrap().unwrap().detail.unwrap();
        assert_eq!(detail.matches("short retry failed").count(), 2, "{detail}");
        assert!(detail.contains(reason), "{detail}");
        assert_eq!(lock(&probe.world).asks, [0, 0]);
        assert_eq!(current_receipt(&state, &target.profile), None);
    }
}

#[tokio::test]
async fn split_decode_retry_respects_cancellation_and_the_existing_deadline() {
    let target = split_speed_target();
    for (cancel, phase) in [(true, ProbePhase::Cancelled), (false, ProbePhase::Failed)] {
        let (_root, state) = state();
        let previous = previous_receipt(&state, &target);
        let mut probe = linux_probe(LinuxScript {
            split_warmup: Some(answer(6_101, false, 4_000.0, 120.0)),
            ask_twists: vec![(
                0,
                Twist {
                    cancel,
                    slow: Some(Duration::from_secs(if cancel { 5 } else { 2700 })),
                },
            )],
            ..two_gpus([1_000, 1_000])
        });
        let token = lock(&probe.world).cancel.clone();
        let run = probe_run(
            &state,
            Production::default(),
            request("interrupt-retry", target.clone()),
            &mut probe.measurement,
            Some(token),
        )
        .await;
        assert_eq!(run.outcome.phase, phase, "{:?}", run.outcome);
        assert_eq!(lock(&probe.world).asks, [0]);
        assert_eq!(lock(&probe.world).running, None);
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    }
}

#[tokio::test]
async fn split_decode_never_retries_a_speed_miss_or_an_unqualified_warmup() {
    let target = split_speed_target();
    let miss = answer(6_101, false, 4_000.0, 60.0);
    let valid = answer(6_101, true, 4_000.0, 140.0);
    for qualified in [true, false] {
        let (_root, state) = state();
        let mut probe = linux_probe_on(
            LinuxScript {
                split_warmup: Some(miss.clone()),
                replies: if qualified {
                    vec![
                        valid.clone(),
                        answer(932_864, true, 4_200.0, 60.0),
                        valid.clone(),
                        answer(928_768, true, 4_200.0, 60.0),
                    ]
                } else {
                    Vec::new()
                },
                ..two_gpus([1_000, 1_000])
            },
            qualified,
        );
        let run = probe_run(
            &state,
            Production::default(),
            request("retry-floor", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        if qualified {
            assert_eq!(run.outcome.phase, ProbePhase::Failed);
            assert_eq!(lock(&probe.world).asks, [0, 932_864, 0, 928_768]);
            let detail = read_probe_run(&state).unwrap().unwrap().detail.unwrap();
            assert_eq!(detail.matches("missed split floor").count(), 2, "{detail}");
            assert_eq!(
                detail.matches("140.00 near the start").count(),
                2,
                "{detail}"
            );
        } else {
            assert_eq!(run.outcome.phase, ProbePhase::Applied);
            assert_eq!(lock(&probe.world).asks, [932_864]);
        }
    }
}

#[tokio::test]
async fn split_decode_rejects_unusable_warmups_without_a_deep_request() {
    let target = split_speed_target();
    let good = answer(11_264, true, 7_000.0, 120.0);
    let miss = Answer {
        recalled: false,
        ..good.clone()
    };
    for (warmup, reason) in [
        (
            Answer {
                complete: false,
                ..miss.clone()
            },
            "incomplete",
        ),
        (
            Answer {
                prompt_tokens: None,
                ..miss.clone()
            },
            "prompt token count",
        ),
        (
            Answer {
                output_tokens: Some(255),
                ..miss.clone()
            },
            "expected 256",
        ),
        (
            Answer {
                first_token: None,
                ..miss.clone()
            },
            "invalid timing",
        ),
        (
            Answer {
                first_token: Some(good.elapsed),
                ..good.clone()
            },
            "invalid timing",
        ),
        (
            answer(959, false, 7_000.0, 120.0),
            "unexpected short input size",
        ),
        (
            answer(32_769, false, 7_000.0, 120.0),
            "unexpected short input size",
        ),
    ] {
        let (_root, state) = state();
        let mut probe = linux_probe(LinuxScript {
            split_warmup: Some(warmup),
            ..two_gpus([1_000, 1_000])
        });
        let run = probe_run(
            &state,
            Production::default(),
            request("linux-split-warmup", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
        let detail = read_probe_run(&state).unwrap().unwrap().detail.unwrap();
        assert_eq!(
            detail
                .matches("short request failed before deep validation")
                .count(),
            2,
            "{detail}"
        );
        assert_eq!(detail.matches(reason).count(), 2, "{detail}");
        assert!(lock(&probe.world).asks.is_empty());
        assert_eq!(current_receipt(&state, &target.profile), None);
    }
}

#[tokio::test]
async fn split_decode_preserves_failed_timings_and_other_profiles() {
    let target = split_speed_target();
    let slow = LinuxScript {
        deep_percent: 62,
        ..two_gpus([1_000, 1_000])
    };
    let mut wrong_set = target.clone();
    let mut ids: Vec<_> = two_gpu_split()
        .devices
        .into_iter()
        .map(|gpu| gpu.uuid)
        .collect();
    ids.reverse();
    let set = crate::capacity::host::inventory::set_token(&ids);
    let (backend, _) = target.profile.backend_revision.rsplit_once(' ').unwrap();
    wrong_set.profile.backend_revision = format!("{backend} {set}");
    let mut fitted = target.clone();
    fitted.profile.backend_revision.push_str(" fit:12345678");
    let mut other = target.clone();
    other.profile.model = "qwen4-standard".into();
    for (script, qualified, target, expected) in [
        (
            LinuxScript {
                deep_percent: 35,
                ..slow.clone()
            },
            true,
            &target,
            "42.00 tokens/s (255 in 6071428571 ns at 932,864 input tokens), missed split floor 58.3172",
        ),
        (slow.clone(), false, &target, "under 75%"),
        (slow.clone(), true, &wrong_set, "under 75%"),
        (slow.clone(), true, &fitted, "under 75%"),
        (slow, true, &other, "under 75%"),
        (
            LinuxScript {
                deep_percent: 62,
                truth_percent: 60,
                ..LinuxScript::default()
            },
            true,
            &target,
            "under 75%",
        ),
    ] {
        let (_root, state) = state();
        let mut probe = linux_probe_on(script, qualified);
        let run = probe_run(
            &state,
            Production::default(),
            request("linux-split-speed-reject", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
        let saved = read_probe_run(&state).unwrap().unwrap();
        let detail = saved.detail.as_deref().unwrap();
        assert!(detail.contains(expected), "{detail}");
        assert_eq!(
            detail
                .matches("255 in 2125000000 ns at 11,264 input tokens")
                .count(),
            2,
            "{detail}"
        );
        assert_eq!(lock(&probe.world).asks.len(), 2);
        assert_eq!(current_receipt(&state, &target.profile), None);
    }
}

/// Two RTX 4090s with 24,066 and 24,210 MiB free hold 933,888 tokens on
/// one load, limited by GPU 0, and the report keeps each GPU, the counts,
/// the pipeline mode and each GPU's memory after the load.
#[tokio::test]
async fn a_linux_probe_split_across_two_gpus_loads_once_at_933_888() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(two_gpus([1_000, 1_000]));
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-split", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(loads(&probe.world), [(933_888, true)]);
    assert_eq!(
        lock(&probe.world).asks,
        [933_888 - VALIDATION_MARGIN_TOKENS]
    );
    let receipt = applied_receipt(&state, &target, 1);
    assert_eq!(receipt.context_tokens, 933_888);
    assert!(
        receipt.method.starts_with(
            "quip-probe v1 llama Q3_K_M on 2 GPUs k=1: validated 933888 (recall 4/4, \
             worker 22,964 and 21,962 MiB, 1,102 and 2,248 MiB free, decode 108 of 120 tokens/s)"
        ),
        "{}",
        receipt.method
    );

    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(
        report.decision.limited_by,
        "GPU memory: GPU 0 (GPU-e97ced9a…) has 1,102 MiB free at 933,888 tokens, and 4,096 \
         more tokens need about 55 MiB on it beyond the 1,056 MiB reserve"
    );
    assert_eq!(
        report.decision.reasons[0],
        "One model copy is split by layers across 2 GPUs."
    );
    assert_eq!(
        report
            .devices
            .iter()
            .map(|device| (
                device.cuda_index,
                device.label.as_str(),
                device.free_idle_mib,
                device.layers,
                device.projector,
                device.output,
            ))
            .collect::<Vec<_>>(),
        [
            (0, SPLIT_LABELS[0], 24_066, [0, 19], true, false),
            (1, SPLIT_LABELS[1], 24_210, [20, 39], false, true),
        ]
    );
    assert_eq!(report.tensor_split, [20, 22]);
    assert_eq!(
        report.pipeline,
        Some(crate::capacity::plan::split::PipelineMode::Off)
    );
    // Each GPU's free memory is in its device, not the one-GPU condition.
    assert_eq!(report.conditions.gpu_free_bytes, None);
    let load = report
        .steps
        .iter()
        .find(|step| step.kind == ProbeStepKind::Load)
        .unwrap();
    assert_eq!(
        load.device_memory
            .iter()
            .map(|row| (row.cuda_index, row.worker_mib, row.free_mib))
            .collect::<Vec<_>>(),
        [
            (0, Some(22_964), Some(1_102)),
            (1, Some(21_962), Some(2_248)),
        ]
    );
    assert!(load.device_memory.iter().all(|row| row.model.is_some()));
    assert_eq!(
        report.schema_version,
        crate::capacity::CAPACITY_REPORT_SCHEMA_VERSION
    );
    let usage = load.linux_usage.as_ref().unwrap();
    assert_eq!(usage.devices.len(), 2);
    assert_eq!(usage.devices[0].peak_temperature_c, Some(54));
    assert_eq!(usage.devices[1].peak_temperature_c, Some(67));
    assert!(usage.samples >= 2);
    assert!(
        report
            .steps
            .iter()
            .any(|s| s.kind != ProbeStepKind::Load && s.linux_usage.is_some())
    );
    assert_eq!(load.host_compute, Some(410 * MIB));
    assert!(!load.pipeline_fell_back);
}

/// A GPU whose share needs 6% more than planned leaves less than the
/// reserve free on it: the search refits that GPU and steps down on it.
#[tokio::test]
async fn a_split_probe_steps_down_on_the_gpu_that_holds_less_than_planned() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(two_gpus([1_000, 1_060]));
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-split-optimistic", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    // The first load misses by more than 3%, so a second point refits it.
    assert_eq!(
        loads(&probe.world),
        [(933_888, true), (65_536, true), (921_600, true)]
    );
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 921_600);
    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert!(
        report
            .decision
            .limited_by
            .starts_with("GPU memory: GPU 1 (GPU-f3a81c52…) has 1,113 MiB free at 921,600 tokens"),
        "{}",
        report.decision.limited_by
    );
}

/// A split load that fit only after llama.cpp turned pipeline parallelism
/// off, which only a split with it on can do, failed, and its step says
/// so.
#[tokio::test]
async fn a_split_load_whose_pipeline_fell_back_fails_and_says_so() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript {
        placements: vec![(0, Placed::FellBack)],
        ..two_gpus([1_000, 1_000])
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-split-fell-back", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(
        loads(&probe.world),
        [(933_888, true), (888_832, true), (929_792, true)]
    );
    assert!(
        !lock(&probe.world)
            .asks
            .contains(&(933_888 - VALIDATION_MARGIN_TOKENS))
    );
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 929_792);
    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let first = &report.steps[0];
    assert_eq!(
        (
            first.outcome,
            first.context_tokens,
            first.pipeline_fell_back
        ),
        (ProbeStepOutcome::LoadFailed, Some(933_888), true)
    );
    assert!(first.device_memory.is_empty());
    assert!(!report.steps[1].pipeline_fell_back);
}

/// Another job on GPU 1 stops the probe, which names the GPU.
#[tokio::test]
async fn another_job_on_either_gpu_of_a_split_stops_the_probe() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript {
        foreign_at_load: Some(0),
        ..two_gpus([1_000, 1_000])
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-split-foreign", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Deferred);
    assert_eq!(run.outcome.deferred, Some(DeferReason::GpuBusy));
    assert_eq!(
        run.outcome.detail.as_deref(),
        Some(
            "Stopped the capacity probe: process 48213 (python3) started using GPU 1 \
             (GPU-f3a81c52…) (9,216 MiB). Quip does not compete with other GPU jobs. The \
             previous limits stay in place. Retry this check when the GPUs are idle."
        )
    );
    assert_eq!(lock(&probe.world).running, None);
}

/// Only the first reading with the worker PID sees the problem.
#[tokio::test]
async fn worker_discovery_rechecks_the_load_before_accepting_its_cost() {
    use WorkerFault::*;
    for (fault, phase, reason) in [
        (ForeignJob, ProbePhase::Deferred, Some(DeferReason::GpuBusy)),
        (
            LowMemory,
            ProbePhase::Deferred,
            Some(DeferReason::MemoryPressure),
        ),
        (Cancel, ProbePhase::Cancelled, None),
        (Timeout, ProbePhase::Failed, None),
    ] {
        let (_root, state) = state();
        let target = linux_target();
        let previous = previous_receipt(&state, &target);
        let mut probe = linux_probe(two_gpus([1_000, 1_000]));
        let cancel = {
            let mut world = lock(&probe.world);
            world.first_worker_fault = Some(fault);
            world.cancel.clone()
        };
        let run = probe_run(
            &state,
            Production::default(),
            request("linux-worker-sample", target.clone()),
            &mut probe.measurement,
            Some(cancel),
        )
        .await;
        assert_eq!(
            (run.outcome.phase, run.outcome.deferred),
            (phase, reason),
            "{fault:?}: {:?}",
            run.outcome
        );
        if matches!(fault, Timeout) {
            assert_eq!(run.outcome.detail.as_deref(), Some(OUT_OF_TIME));
        }
        let world = lock(&probe.world);
        assert!(world.first_worker_fault.is_none());
        assert_eq!((world.starts, world.loads.len()), (1, 1));
        assert!(world.asks.is_empty());
        assert_eq!(world.running, None);
        drop(world);
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
    }
}

/// The router's admission refuses a split's start on the GPUs or the
/// system memory the start gate did not check: 16 GiB plus the pinned
/// graph inputs at the load's context, and each GPU's lower bound. Those
/// refusals, at the first start or a later one, defer the probe as the
/// start gate would and restore production with the previous receipt; a
/// reading that cannot be read fails it.
#[tokio::test]
async fn a_split_router_start_refused_by_its_admission_defers_the_probe() {
    let host = GpuRefusal::HostMemory {
        available_mib: 17_920,
        need_kib: 19 * 1024 * 1024,
    };
    let vram = GpuRefusal::InsufficientVram {
        free_mib: 9_000,
        need_mib: 9_777,
        gpu: Some(SPLIT_LABELS[1].into()),
    };
    let foreign = GpuRefusal::ForeignCompute {
        pid: 791_733,
        used_mib: Some(386),
        processes: 1,
        gpu: Some(SPLIT_LABELS[1].into()),
    };
    let cases = [
        (
            0,
            host.clone(),
            ProbePhase::Deferred,
            Some(DeferReason::MemoryPressure),
            "the probe router did not start: 17,920 MiB of system memory is available; \
             llama.cpp needs 19 GiB",
        ),
        (
            0,
            vram,
            ProbePhase::Deferred,
            Some(DeferReason::GpuBusy),
            "the probe router did not start: GPU 1 (GPU-f3a81c52…) has 9,000 MiB free; its \
             share of the model needs at least 9,777 MiB before its context",
        ),
        (
            0,
            foreign,
            ProbePhase::Deferred,
            Some(DeferReason::GpuBusy),
            "Stopped the capacity probe: process 791733 is using GPU 1 (GPU-f3a81c52…) (386 \
             MiB). Quip does not compete with other GPU jobs. The previous limits stay in \
             place. Retry this check when the GPUs are idle.",
        ),
        // The refit's second router, after a load that measured.
        (
            1,
            host,
            ProbePhase::Deferred,
            Some(DeferReason::MemoryPressure),
            "the probe router did not start: 17,920 MiB of system memory is available; \
             llama.cpp needs 19 GiB",
        ),
        (
            0,
            GpuRefusal::Unreadable,
            ProbePhase::Failed,
            None,
            "the probe router did not start: Quip could not read the GPU's memory and compute \
             processes",
        ),
    ];
    for (start, refusal, phase, deferred, detail) in cases {
        let (_root, state) = state();
        let target = linux_target();
        let previous = previous_receipt(&state, &target);
        let mut probe = linux_probe(LinuxScript {
            start_refusals: vec![(start, refusal.clone())],
            ..two_gpus([1_000, 1_060])
        });
        let run = probe_run(
            &state,
            Production::default(),
            request("linux-split-refused", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(
            (run.outcome.phase, run.outcome.deferred),
            (phase, deferred),
            "{refusal:?}: {:?}",
            run.outcome
        );
        assert_eq!(run.outcome.detail.as_deref(), Some(detail), "{refusal:?}");
        let world = lock(&probe.world);
        assert_eq!((world.starts, world.loads.len()), (start + 1, start));
        assert_eq!(world.running, None);
        drop(world);
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
    }
}

/// A split's first load at 25 minutes would spend one GPU's hard budget,
/// but a split has 40 minutes: it validates and applies. At 45 minutes
/// nothing validated in time, so nothing applies.
#[tokio::test]
async fn a_split_probe_runs_under_its_longer_budgets() {
    let slow = |minutes: u64| Twist {
        cancel: false,
        slow: Some(Duration::from_secs(minutes * 60)),
    };
    let target = linux_target();
    let (_root, state) = state();
    let mut probe = linux_probe(LinuxScript {
        load_twists: vec![(0, slow(25))],
        ..two_gpus([1_000, 1_000])
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-split-slow", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 933_888);

    let (_root, state) = self::state();
    let mut probe = linux_probe(LinuxScript {
        load_twists: vec![(0, slow(45))],
        ..two_gpus([1_000, 1_000])
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-split-spent", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    assert_eq!(current_receipt(&state, &target.profile), None);
}

// Decisions.

#[test]
fn a_receipt_method_stays_short_and_free_of_control_characters() {
    let method = receipt_method("omlx resident", 1, "validated 589824 (recall 4/4)", "run-1");
    assert!(method.starts_with("quip-probe v1 omlx resident k=1: validated 589824"));
    assert!(
        method.contains(concat!("; quip ", env!("CARGO_PKG_VERSION"), " (")),
        "{method}"
    );
    assert!(!method.contains("quip quip"), "{method}");
    assert!(method.ends_with("); run run-1"), "{method}");
    let two = receipt_method("omlx resident", 2, "validated 573440", "run-2");
    assert!(two.contains("k=2: validated 573440, concurrent peaks modeled"));
    let long = receipt_method(
        "omlx\nresident\u{7}",
        3,
        &"é\tsummary\r".repeat(400),
        &"r".repeat(64),
    );
    assert!(long.len() <= MAX_METHOD_BYTES);
    assert!(long.len() > MAX_METHOD_BYTES - 4);
    assert!(!long.chars().any(char::is_control));
    // A receipt with that method is valid.
    let receipt = CapacityReceipt::new(linux_target().profile, 184_320, 1, long);
    let (_root, state) = state();
    write_receipt(&state, &receipt).unwrap();
}

// Cancellation and the time budget.

#[tokio::test]
async fn step_boundaries_reject_unsafe_baselines_before_polling() {
    use crate::capacity::probe::{LinuxContract, MacContract};
    let probe = linux_probe(two_gpus([1000, 1000]));
    let clock = lock(&probe.world).clock.clone();
    let stepper = Stepper::new(
        Arc::new(Mutex::new(LinuxSampler(probe.world))),
        ProbeCancel::new(),
        TimeBudget::linux_on(clock, 2),
    );
    let mut sample = stepper.sample().await;
    sample.gpus.as_mut().unwrap()[1].free_mib = Some(1023);
    let mut watch = LinuxWatch::new(LinuxContract::V1, sample.clone());
    let never = || async { panic!("unsafe request started") };
    assert!(matches!(
        stepper.step(&mut watch, never()).await,
        Stepped::Aborted {
            abort: Abort::GpuReserve { .. },
            stop_engine: false
        }
    ));
    sample.gpus.as_mut().unwrap()[1].foreign.push(GpuProcess {
        pid: 20_123,
        name: None,
        used_mib: Some(1024),
        gpu: None,
    });
    let mut watch = LinuxWatch::new(LinuxContract::V1, sample);
    assert!(matches!(
        stepper.step(&mut watch, never()).await,
        Stepped::Aborted {
            abort: Abort::ForeignCompute(_),
            stop_engine: true
        }
    ));

    let probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let clock = lock(&probe.world).clock.clone();
    let stepper = Stepper::new(
        Arc::new(Mutex::new(MacSampler(probe.world))),
        ProbeCancel::new(),
        TimeBudget::mac(clock),
    );
    let mut sample = stepper.sample().await;
    sample.free_percent = Some(1);
    let mut watch = MacWatch::new(
        MacContract {
            budget_bytes: 64 * GIB,
        },
        sample,
    );
    assert!(matches!(
        stepper.step(&mut watch, never()).await,
        Stepped::Aborted {
            abort: Abort::FreeMemory { .. },
            ..
        }
    ));
}

#[tokio::test]
async fn step_boundaries_check_even_an_immediate_answer_and_its_last_sample() {
    use crate::capacity::probe::LinuxContract;
    for (advance, cancel) in [(5, false), (4, false), (0, true), (3, false)] {
        let probe = linux_probe(two_gpus([1000, 1000]));
        let clock = lock(&probe.world).clock.clone();
        let token = ProbeCancel::new();
        let stepper = Stepper::new(
            Arc::new(Mutex::new(LinuxSampler(probe.world))),
            token.clone(),
            TimeBudget::new(clock.clone(), Duration::ZERO, Duration::from_secs(6)),
        );
        // The sampler advances one second at baseline and one at completion.
        let mut watch = LinuxWatch::new(LinuxContract::V1, stepper.sample().await);
        let result = stepper
            .step(&mut watch, async {
                clock.advance(Duration::from_secs(advance));
                if cancel {
                    token.cancel();
                }
            })
            .await;
        if cancel {
            assert!(matches!(result, Stepped::Cancelled));
        } else if advance >= 4 {
            assert!(matches!(result, Stepped::OutOfTime));
        } else {
            assert!(matches!(result, Stepped::Done(())));
        }
    }
}

#[tokio::test]
async fn a_cancel_in_any_phase_ends_cancelled_with_the_previous_limits() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    // While waiting for work to drain: production never stopped.
    let (_root, state) = state();
    let previous = previous_receipt(&state, &target);
    let cancel = ProbeCancel::new();
    let production = Production {
        cancel_in_drain: Some(cancel.clone()),
        ..Production::default()
    };
    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let run = probe_run(
        &state,
        production,
        request("cancel-pending", target.clone()),
        &mut probe.measurement,
        Some(cancel),
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Cancelled);
    assert_eq!(run.production.events, ["drained", "reopen"]);
    assert_eq!(
        current_receipt(&state, &target.profile),
        Some(previous.clone())
    );

    // While production stops.
    let (_root, state) = self::state();
    write_receipt(&state, &previous).unwrap();
    let cancel = ProbeCancel::new();
    let production = Production {
        cancel_in_stop: Some(cancel.clone()),
        ..Production::default()
    };
    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let run = probe_run(
        &state,
        production,
        request("cancel-stopping", target.clone()),
        &mut probe.measurement,
        Some(cancel),
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Cancelled);
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
    assert!(lock(&probe.world).starts.is_empty());
    assert_eq!(
        current_receipt(&state, &target.profile),
        Some(previous.clone())
    );

    // While measuring: during the load, a calibration and a validation.
    for (load_twists, ask_twists) in [
        (
            vec![(
                0,
                Twist {
                    cancel: true,
                    slow: Some(Duration::from_secs(5)),
                },
            )],
            vec![],
        ),
        (
            vec![],
            vec![(
                1,
                Twist {
                    cancel: true,
                    slow: Some(Duration::from_secs(5)),
                },
            )],
        ),
        (
            vec![],
            vec![(
                2,
                Twist {
                    cancel: true,
                    slow: Some(Duration::from_secs(5)),
                },
            )],
        ),
    ] {
        let (_root, state) = self::state();
        write_receipt(&state, &previous).unwrap();
        let cancel = ProbeCancel::new();
        let mut probe = mac_probe(
            MacScript {
                load_twists,
                ask_twists,
                ..MacScript::default()
            },
            InstancePolicy::Automatic { max: 1 },
            false,
        );
        lock(&probe.world).cancel = cancel.clone();
        let run = probe_run(
            &state,
            Production::default(),
            request("cancel-measuring", target.clone()),
            &mut probe.measurement,
            Some(cancel),
        )
        .await;
        assert_eq!(
            run.outcome.phase,
            ProbePhase::Cancelled,
            "{:?}",
            run.outcome
        );
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
        assert_eq!(lock(&probe.world).running, None);
        assert_eq!(
            current_receipt(&state, &target.profile),
            Some(previous.clone())
        );
        assert_eq!(read_probe_run(&state).unwrap().unwrap().engine, None);
        assert!(run.outcome.report.is_none());
    }

    // While deciding and while applying, before production launches.
    for phase in [ProbePhase::Deciding, ProbePhase::Applying] {
        let (_root, state) = self::state();
        write_receipt(&state, &previous).unwrap();
        let mut controller = ProbeController::new(&state, Production::default());
        let late = request("cancel-late", target.clone());
        let cancel = late.cancel.clone();
        let mut updates = controller.progress();
        let watcher = tokio::spawn(async move {
            while updates.changed().await.is_ok() {
                if updates.borrow_and_update().phase == Some(phase) {
                    cancel.cancel();
                }
            }
        });
        let mut probe = mac_probe(
            MacScript::default(),
            InstancePolicy::Automatic { max: 1 },
            false,
        );
        let outcome = controller.run(late, &mut probe.measurement).await.unwrap();
        watcher.abort();
        assert_eq!(
            outcome.phase,
            ProbePhase::Cancelled,
            "{phase:?} {outcome:?}"
        );
        assert_eq!(
            controller.host().events,
            ["drained", "stop", "launch", "reopen"]
        );
        assert_eq!(
            current_receipt(&state, &target.profile),
            Some(previous.clone())
        );
    }
}

/// Each run has its own cancel, so a cancelled run leaves the next one on
/// the same controller cancellable, and a cancel from an earlier run never
/// reaches it.
#[tokio::test]
async fn every_run_on_a_controller_is_cancelled_through_its_own_request() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let first = request("first", target.clone());
    let mut controller = ProbeController::new(
        &state,
        Production {
            cancel_in_drain: Some(first.cancel.clone()),
            ..Production::default()
        },
    );
    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let outcome = controller.run(first, &mut probe.measurement).await.unwrap();
    assert_eq!(outcome.phase, ProbePhase::Cancelled);
    assert_eq!(controller.host().events, ["drained", "reopen"]);

    // The drain hangs until the second run's own cancel arrives.
    controller.host_mut().cancel_in_drain = None;
    controller.host_mut().hang_drain = true;
    let mut second = request("second", target.clone());
    second.wait = Duration::from_secs(30);
    let cancel = second.cancel.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let started = std::time::Instant::now();
    let outcome = controller
        .run(second, &mut probe.measurement)
        .await
        .unwrap();
    canceller.await.unwrap();
    assert_eq!(outcome.phase, ProbePhase::Cancelled, "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!controller.host().closed);

    // A third run is not cancelled by the second run's cancel.
    controller.host_mut().hang_drain = false;
    let outcome = controller
        .run(request("third", target.clone()), &mut probe.measurement)
        .await
        .unwrap();
    assert_eq!(outcome.phase, ProbePhase::Applied, "{outcome:?}");
}

#[tokio::test]
async fn a_memory_abort_at_the_deadline_cannot_apply_a_calibration() {
    let (_root, state) = state();
    let policy = InstancePolicy::Automatic { max: 1 };
    let target = mac_target(policy, None);
    let previous = previous_receipt(&state, &target);
    // Calibrations pass. Every validation exceeds the footprint limit,
    // and the last one also takes the clock past the hard deadline.
    let mut probe = mac_probe(
        MacScript {
            abort_above: Some(131_072),
            prefill: 600.0,
            ..MacScript::default()
        },
        policy,
        false,
    );
    let run = probe_run(
        &state,
        Production::default(),
        request("expired-abort", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    assert_eq!(run.outcome.detail.as_deref(), Some(OUT_OF_TIME));
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
    assert_eq!(lock(&probe.world).running, None);
}

#[tokio::test]
async fn optional_offload_expiry_preserves_a_prior_receipt_when_only_calibration_passed() {
    let policy = InstancePolicy::Automatic { max: 1 };
    let target = mac_target(policy, None);
    for include_offload in [false, true] {
        let (_root, state) = state();
        let previous = previous_receipt(&state, &target);
        let mut probe = mac_probe(
            MacScript {
                abort_above: Some(131_072),
                prefill: 8_000.0,
                // After two calibrations the resident search tests
                // down to the first step above calibration.
                ask_twists: vec![(
                    11,
                    Twist {
                        cancel: false,
                        slow: Some(Duration::from_secs(50 * 60)),
                    },
                )],
                ..MacScript::default()
            },
            policy,
            include_offload,
        );
        let run = probe_run(
            &state,
            Production::default(),
            request("offload-expiry", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        let world = lock(&probe.world);
        assert_eq!(world.running, None);
        if include_offload {
            assert_eq!(world.asks.len(), 12);
            assert!(world.starts.last().unwrap().ple_ssd_offload);
            assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
            assert_eq!(run.outcome.detail.as_deref(), Some(OUT_OF_TIME));
            assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        } else {
            assert_eq!(world.asks.len(), 11);
            assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
            assert_eq!(run.outcome.receipt.unwrap().context_tokens, 131_072);
        }
    }
}

#[tokio::test]
async fn a_mac_instance_change_never_restarts_after_expiry_or_cancellation_during_shutdown() {
    for cancel in [false, true] {
        let (_root, state) = state();
        let policy = InstancePolicy::Automatic { max: 2 };
        let target = mac_target(policy, None);
        let previous = previous_receipt(&state, &target);
        // The prior fits one instance. The measured slope would start two.
        let mut probe = mac_probe(
            MacScript {
                memory_bytes: 184 * GIB,
                calibration_bytes_per_token: 32 * 1024,
                stop_twist: Twist {
                    cancel,
                    slow: Some(Duration::from_secs(15 * 60)),
                },
                ..MacScript::default()
            },
            policy,
            false,
        );
        let trial = request("expired-while-stopping", target.clone());
        lock(&probe.world).cancel = trial.cancel.clone();
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        if cancel {
            assert_eq!(run.outcome.phase, ProbePhase::Cancelled);
        } else {
            assert_eq!(run.outcome.phase, ProbePhase::Failed);
            assert_eq!(run.outcome.detail.as_deref(), Some(OUT_OF_TIME));
        }
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        assert!(validations(&probe.world).is_empty());
        let world = lock(&probe.world);
        assert_eq!(world.running, None);
        assert_eq!((world.starts.len(), world.loads), (1, 1));
    }
}

#[tokio::test]
async fn a_spent_time_budget_applies_only_a_validated_result() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let slow = |minutes: u64| Twist {
        cancel: false,
        slow: Some(Duration::from_secs(minutes * 60)),
    };
    // Spent in the load, a calibration or the first validation: nothing
    // validated, so the previous limits stay.
    for (load_twists, ask_twists) in [
        (vec![(0, slow(50))], vec![]),
        (vec![], vec![(0, slow(50))]),
        (vec![], vec![(2, slow(50))]),
    ] {
        let (_root, state) = state();
        let previous = previous_receipt(&state, &target);
        let mut probe = mac_probe(
            MacScript {
                load_twists,
                ask_twists,
                ..MacScript::default()
            },
            InstancePolicy::Automatic { max: 1 },
            false,
        );
        let run = probe_run(
            &state,
            Production::default(),
            request("budget-spent", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
        assert_eq!(run.outcome.detail.as_deref(), Some(OUT_OF_TIME));
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        assert_eq!(lock(&probe.world).running, None);
    }

    // Spent in the step up: the validated ceiling below it applies.
    let (_root, state) = state();
    let mut probe = mac_probe(
        MacScript {
            validation_bytes_per_token: 32 * 1024,
            ask_twists: vec![(3, slow(40))],
            ..MacScript::default()
        },
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let run = probe_run(
        &state,
        Production::default(),
        request("budget-step-up", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 581_632);
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert!(
        report
            .decision
            .limited_by
            .starts_with("the probe's hard time budget")
    );

    // On Linux, spent in the first load.
    let (_root, state) = self::state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript {
        load_twists: vec![(0, slow(25))],
        ..LinuxScript::default()
    });
    let run = probe_run(
        &state,
        Production::default(),
        request("linux-budget", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    assert_eq!(current_receipt(&state, &target.profile), None);
}

#[tokio::test]
async fn busy_work_or_a_refused_stop_defers_and_a_failed_launch_restores() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let (_root, state) = state();
    let previous = previous_receipt(&state, &target);
    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let mut busy = request("busy", target.clone());
    busy.wait = Duration::from_millis(20);
    let run = probe_run(
        &state,
        Production {
            hang_drain: true,
            ..Production::default()
        },
        busy,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Deferred);
    assert_eq!(run.outcome.deferred, Some(DeferReason::Busy));
    assert_eq!(run.production.events, ["drained", "reopen"]);

    let run = probe_run(
        &state,
        Production {
            stop_error: Some(ProductionError::Busy("a shell started".into())),
            ..Production::default()
        },
        request("refused", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Deferred);
    assert_eq!(run.production.events, ["drained", "stop", "reopen"]);

    // A stop that failed may have got part of the way: production is
    // launched again.
    let run = probe_run(
        &state,
        Production {
            stop_error: Some(ProductionError::Failed("the engine did not exit".into())),
            ..Production::default()
        },
        request("stop-fails", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert_eq!(
        run.outcome.detail.as_deref(),
        Some("production did not stop: the engine did not exit")
    );
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
    let record = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(record.phase, ProbePhase::Failed);
    assert_eq!(
        current_receipt(&state, &target.profile),
        Some(previous.clone())
    );

    // The new receipt does not launch: the previous one is restored and
    // production relaunched with it.
    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let run = probe_run(
        &state,
        Production {
            failed_launches: 1,
            ..Production::default()
        },
        request("launch-fails", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert!(
        run.outcome
            .detail
            .unwrap()
            .contains("the previous limits are restored")
    );
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "launch", "reopen"]
    );
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
}

/// A measurement that ends as scripted, without engines.
struct Scripted(Measured);

impl Measurement for Scripted {
    async fn measure(&mut self, _: &mut MeasureContext<'_>) -> Measured {
        self.0.clone()
    }
}

/// A validated result whose step, reason, alternative and limit all carry
/// `detail`.
fn result_with(detail: &str) -> ProbeResult {
    let mut step = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Error);
    step.detail = Some(detail.into());
    ProbeResult {
        context_tokens: 131_072,
        output_tokens: 32_768,
        instances: 1,
        recommended_instances: 1,
        ple_ssd_offload: false,
        quantization: None,
        validated: true,
        limited_by: format!("the memory budget B\n{detail}"),
        reasons: vec![detail.into()],
        alternatives: vec![ProbeAlternative {
            instances: None,
            ple_ssd_offload: Some(true),
            quantization: None,
            available: false,
            measured: true,
            context_tokens: None,
            reason: Some(format!("not measured: {detail}")),
            resident_bytes: None,
        }],
        quantizations: Vec::new(),
        steps: vec![step],
        conditions: ProbeConditions::default(),
        memory_model: None,
        vram_model: None,
        method_label: "omlx resident".into(),
        method_summary: "validated 131072 (recall 4/4)".into(),
        split: None,
    }
}

/// Records refuse control characters and text past 4 KiB, so a detail with
/// a backend's newline or tab, or one past that size, is cleaned and cut
/// before it is written: the run still ends, and the next one starts.
#[tokio::test]
async fn a_detail_with_control_characters_or_past_4_kib_still_ends_the_run() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let traceback = "a 589,824-token request failed: Internal Server Error\n  File \"server.py\", \
                     line 1,\tin handle";
    let long = format!(
        "a 589,824-token request failed: {}",
        "\u{e9}".repeat(5 * 1024 / 2)
    );
    let clean = |text: &str, max: usize| {
        assert!(!text.chars().any(char::is_control), "{text:?}");
        assert!(text.len() <= max, "{}", text.len());
    };
    for detail in [traceback.to_string(), long.clone()] {
        let (_root, state) = state();
        let previous = previous_receipt(&state, &target);
        let run = probe_run(
            &state,
            Production::default(),
            request("failed-detail", target.clone()),
            &mut Scripted(Measured::Failed(detail.clone())),
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed);
        let text = run.outcome.detail.unwrap();
        clean(&text, MAX_RUN_DETAIL_BYTES);
        assert!(
            text.starts_with("a 589,824-token request failed: "),
            "{text}"
        );
        let record = read_probe_run(&state).unwrap().unwrap();
        assert_eq!(record.phase, ProbePhase::Failed);
        assert_eq!(record.detail, Some(text));
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        let next = probe_run(
            &state,
            Production::default(),
            request("next", target.clone()),
            &mut Scripted(Measured::Cancelled),
            None,
        )
        .await;
        assert_eq!(next.outcome.phase, ProbePhase::Cancelled);

        // A relaunch that fails after it is still told, however long the
        // detail before it.
        let run = probe_run(
            &state,
            Production {
                failed_launches: 1,
                ..Production::default()
            },
            request("relaunch-fails", target.clone()),
            &mut Scripted(Measured::Failed(detail.clone())),
            None,
        )
        .await;
        let text = run.outcome.detail.unwrap();
        clean(&text, MAX_RUN_DETAIL_BYTES);
        assert!(
            text.ends_with(
                "; production did not relaunch: the fake engine refused to launch. Run `quip \
                 engine start` to retry"
            ),
            "{text}"
        );
        assert_eq!(read_probe_run(&state).unwrap().unwrap().detail, Some(text));
    }

    // In a step, an alternative, a reason or the limit, the report is
    // still written and the receipt applies.
    for detail in [traceback, long.as_str()] {
        let (_root, state) = state();
        let run = probe_run(
            &state,
            Production::default(),
            request("step-detail", target.clone()),
            &mut Scripted(Measured::Result(Box::new(result_with(detail)))),
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        let report = read_report(&state, "omlx", "qwen4-abliterated")
            .unwrap()
            .unwrap();
        clean(report.steps[0].detail.as_deref().unwrap(), MAX_DETAIL_BYTES);
        clean(&report.decision.limited_by, MAX_DETAIL_BYTES);
        clean(&report.decision.reasons[0], MAX_DETAIL_BYTES);
        clean(
            report.alternatives[0].reason.as_deref().unwrap(),
            MAX_DETAIL_BYTES,
        );
        assert_eq!(applied_receipt(&state, &target, 1).context_tokens, 131_072);
    }
}

#[tokio::test]
async fn a_dry_run_writes_a_candidate_and_relaunches_production_unchanged() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let previous = previous_receipt(&state, &target);
    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let mut dry = request("dry-run", target.clone());
    dry.mode = ProbeMode::DryRun;
    let run = probe_run(
        &state,
        Production::default(),
        dry,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Proposed);
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    let candidate = crate::capacity::read_candidate(&state, "dry-run")
        .unwrap()
        .unwrap();
    assert_eq!(candidate.receipt.context_tokens, 581_632);
    assert_eq!(Some(candidate.receipt), run.outcome.receipt);
}

/// `quip probe --apply`: a dry run's candidate is applied by a run that
/// drains, stops production, writes the receipt and relaunches with it,
/// without measuring; a failed launch restores the previous receipt.
#[tokio::test]
async fn a_host_without_a_prepared_plan_cannot_claim_a_successful_switch() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let base = previous_receipt(&state, &target);
    let mut change = request("unprepared", target.clone());
    change.mode = ProbeMode::ApplyPlan(Box::new(base.clone()));
    let mut unused = Scripted(Measured::Failed("measured".into()));
    let run = probe_run(&state, Production::default(), change, &mut unused, None).await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert!(run.outcome.receipt.is_none());
    assert_eq!(run.production.events, ["drained", "reopen"]);
    assert_eq!(current_receipt(&state, &target.profile), Some(base));
}

#[tokio::test]
async fn an_installed_candidate_applies_without_measuring_and_rolls_back_a_failed_launch() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let previous = previous_receipt(&state, &target);
    let candidate = CapacityReceipt::new(
        target.profile.clone(),
        524_288,
        previous.measured_at_ms + 1,
        "quip-probe v1 omlx k=1: candidate",
    );
    let install = |run_id: &str| {
        let mut install = request(run_id, target.clone());
        install.mode = ProbeMode::Install(Box::new(candidate.clone()));
        install
    };
    // The measurement fails if it is asked for anything.
    let mut unused = Scripted(Measured::Failed("measured".into()));

    let run = probe_run(
        &state,
        Production {
            failed_launches: 1,
            ..Production::default()
        },
        install("install-fails"),
        &mut unused,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert!(
        run.outcome
            .detail
            .as_deref()
            .unwrap()
            .contains("the previous limits are restored"),
        "{:?}",
        run.outcome.detail
    );
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "launch", "reopen"]
    );
    assert_eq!(
        current_receipt(&state, &target.profile),
        Some(previous.clone())
    );

    let run = probe_run(
        &state,
        Production::default(),
        install("install"),
        &mut unused,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    assert_eq!(
        run.outcome.detail.as_deref(),
        Some("applied the candidate 524,288 tokens with 1 instance")
    );
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
    assert_eq!(run.outcome.receipt.as_ref(), Some(&candidate));
    assert_eq!(
        current_receipt(&state, &target.profile),
        Some(candidate.clone())
    );
    let phases: Vec<_> = run.progress.iter().filter_map(|p| p.phase).collect();
    assert!(!phases.contains(&ProbePhase::Measuring), "{phases:?}");
    let record = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(
        (record.phase, record.candidate, record.previous_receipt),
        (ProbePhase::Applied, Some(candidate), Some(previous))
    );
}

#[tokio::test]
async fn a_second_run_is_refused_while_one_is_unfinished() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let active = ProbeRun {
        schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
        run_id: "first".into(),
        phase: ProbePhase::Measuring,
        backend: "omlx".into(),
        model: "qwen4-abliterated".into(),
        started_at_ms: 1,
        updated_at_ms: 1,
        engine: None,
        previous_receipt: None,
        candidate: None,
        detail: None,
        measurements: None,
    };
    write_probe_run(&state, &active).unwrap();
    let mut controller = ProbeController::new(&state, Production::default());
    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let error = controller
        .run(request("second", target), &mut probe.measurement)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "a probe is already running (run first)");
    assert!(controller.host().events.is_empty());
}

// Resume and crash recovery.

#[tokio::test]
async fn a_rerun_continues_from_the_calibrations_in_the_run_record() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let cancel = ProbeCancel::new();
    let mut probe = mac_probe(
        MacScript {
            ask_twists: vec![(
                2,
                Twist {
                    cancel: true,
                    slow: None,
                },
            )],
            ..MacScript::default()
        },
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    lock(&probe.world).cancel = cancel.clone();
    let first = probe_run(
        &state,
        Production::default(),
        request("first", target.clone()),
        &mut probe.measurement,
        Some(cancel),
    )
    .await;
    assert_eq!(first.outcome.phase, ProbePhase::Cancelled);
    let measurements = read_probe_run(&state)
        .unwrap()
        .unwrap()
        .measurements
        .unwrap();
    assert_eq!(measurements.calibrations.len(), 2);

    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let second = probe_run(
        &state,
        Production::default(),
        request("second", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(
        second.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        second.outcome
    );
    // No calibration: straight to the prediction.
    assert_eq!(
        lock(&probe.world).asks,
        [581_632 - VALIDATION_MARGIN_TOKENS]
    );
    let record = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(record.run_id, "second");
    assert_eq!(record.measurements, Some(measurements.clone()));
    assert!(steps(&second.outcome, &state, ProbeStepKind::Calibrate).is_empty());

    // Another profile measures afresh.
    let other = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let other = CapacityTarget {
        profile: CapacityProfile {
            weights: "fixture/qwen4@4567".into(),
            ..other.profile
        },
        ..other
    };
    let mut probe = mac_probe(
        MacScript::default(),
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    let third = probe_run(
        &state,
        Production::default(),
        request("third", other),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(third.outcome.phase, ProbePhase::Applied);
    assert_eq!(lock(&probe.world).asks.len(), 3);
}

/// A validation is never reused across runs: with calibrations from an
/// earlier run and every validation failing, the fallback stands only on a
/// calibration size this run asked again.
#[tokio::test]
async fn reused_calibrations_stand_after_failed_validations_only_once_asked_again() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    for (abort_above, expected) in [(Some(32_768), Some(32_768)), (Some(16_384), None)] {
        let (_root, state) = state();
        let previous = previous_receipt(&state, &target);
        let cancel = ProbeCancel::new();
        let mut probe = mac_probe(
            MacScript {
                ask_twists: vec![(
                    2,
                    Twist {
                        cancel: true,
                        slow: None,
                    },
                )],
                ..MacScript::default()
            },
            InstancePolicy::Automatic { max: 1 },
            false,
        );
        lock(&probe.world).cancel = cancel.clone();
        let first = probe_run(
            &state,
            Production::default(),
            request("first", target.clone()),
            &mut probe.measurement,
            Some(cancel),
        )
        .await;
        assert_eq!(first.outcome.phase, ProbePhase::Cancelled);

        // The host is busier now: every request above `abort_above` breaks
        // the memory contract.
        let mut probe = mac_probe(
            MacScript {
                abort_above,
                ..MacScript::default()
            },
            InstancePolicy::Automatic { max: 1 },
            false,
        );
        let second = probe_run(
            &state,
            Production::default(),
            request("second", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        let asks = lock(&probe.world).asks.clone();
        let failed = [
            581_632,
            step_down(581_632),
            442_368,
            286_720,
            208_896,
            167_936,
            147_456,
            139_264,
            135_168,
        ]
        .map(|context| context - VALIDATION_MARGIN_TOKENS);
        assert_eq!(asks[..failed.len()], failed, "{asks:?}");
        // The calibration sizes again, largest first, until one passes.
        match expected {
            Some(context) => {
                assert_eq!(asks[failed.len()..], [131_072, 32_768]);
                assert_eq!(
                    second.outcome.phase,
                    ProbePhase::Applied,
                    "{:?}",
                    second.outcome
                );
                let receipt = applied_receipt(&state, &target, 1);
                assert_eq!(receipt.context_tokens, context);
                assert!(
                    receipt
                        .method
                        .contains("calibrated 32768 after failed validations"),
                    "{}",
                    receipt.method
                );
                let report = read_report(&state, "omlx", "qwen4-abliterated")
                    .unwrap()
                    .unwrap();
                assert!(
                    report
                        .decision
                        .limited_by
                        .contains("the 32,768-token calibration stands"),
                    "{}",
                    report.decision.limited_by
                );
                assert_eq!(
                    steps(&second.outcome, &state, ProbeStepKind::Calibrate)
                        .last()
                        .map(|(_, outcome)| *outcome),
                    Some(ProbeStepOutcome::Passed)
                );
            }
            None => {
                assert_eq!(asks[failed.len()..], [131_072, 32_768]);
                assert_eq!(second.outcome.phase, ProbePhase::Failed);
                let detail = second.outcome.detail.unwrap();
                assert!(detail.contains("no validation passed"), "{detail}");
                assert_eq!(current_receipt(&state, &target.profile), Some(previous));
            }
        }
    }
}

/// A measurement used for a second run starts afresh: no steps, progress,
/// footprint or load count of the first one carries over.
#[tokio::test]
async fn a_reused_measurement_starts_each_run_afresh() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let cancel = ProbeCancel::new();
    let mut probe = mac_probe(
        MacScript {
            guard: Some((80 * 1024, 96 * GIB)),
            ask_twists: vec![(
                3,
                Twist {
                    cancel: true,
                    slow: Some(Duration::from_secs(5)),
                },
            )],
            ..MacScript::default()
        },
        InstancePolicy::Automatic { max: 1 },
        false,
    );
    lock(&probe.world).cancel = cancel.clone();
    let (_root, state) = state();
    let first = probe_run(
        &state,
        Production::default(),
        request("first", target.clone()),
        &mut probe.measurement,
        Some(cancel),
    )
    .await;
    assert_eq!(first.outcome.phase, ProbePhase::Cancelled);

    // Another profile on a host without the guard's refusal.
    {
        let mut world = lock(&probe.world);
        world.script.guard = None;
        world.script.ask_twists.clear();
    }
    let mut other = target.clone();
    other.profile.weights = "fixture/qwen4@4567".into();
    let (_root, state) = self::state();
    let second = probe_run(
        &state,
        Production::default(),
        request("second", other.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(
        second.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        second.outcome
    );
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let kinds: Vec<ProbeStepKind> = report.steps.iter().map(|step| step.kind).collect();
    assert_eq!(
        kinds,
        [
            ProbeStepKind::Load,
            ProbeStepKind::Calibrate,
            ProbeStepKind::Calibrate,
            ProbeStepKind::Validate
        ]
    );
    assert_eq!(report.memory_model.unwrap().guard_bytes_per_token, None);
    let first_step = second
        .progress
        .iter()
        .find(|progress| progress.step.steps > 0)
        .unwrap();
    assert_eq!(first_step.step.step, 1);

    // On Linux, the first load of the second run is predicted as cold as
    // the page cache says, not warm from the first run's load.
    let cold = LinuxScript {
        prediction: LoadPrediction {
            file_bytes: 18_500_000_000,
            resident_bytes: Some(0),
            unknown: None,
        },
        ask_twists: vec![(
            0,
            Twist {
                cancel: true,
                slow: Some(Duration::from_secs(5)),
            },
        )],
        ..LinuxScript::default()
    };
    let cancel = ProbeCancel::new();
    let mut probe = linux_probe(cold);
    lock(&probe.world).cancel = cancel.clone();
    let target = linux_target();
    let (_root, state) = self::state();
    let first = probe_run(
        &state,
        Production::default(),
        request("first", target.clone()),
        &mut probe.measurement,
        Some(cancel),
    )
    .await;
    assert_eq!(first.outcome.phase, ProbePhase::Cancelled);
    lock(&probe.world).script.ask_twists.clear();
    let (_root, state) = self::state();
    let second = probe_run(
        &state,
        Production::default(),
        request("second", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(
        second.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        second.outcome
    );
    let load = second
        .progress
        .iter()
        .find(|progress| progress.step.detail.starts_with("Loading at"))
        .unwrap();
    assert_eq!(load.step.step, 2);
    assert_eq!(load.step.eta, Some(Duration::from_secs(90)));
    let report = read_report(&state, "llama", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(
        report
            .steps
            .iter()
            .filter(|step| step.kind == ProbeStepKind::Load)
            .count(),
        1
    );
}

fn recorded_run(
    phase: ProbePhase,
    previous: Option<CapacityReceipt>,
    candidate: Option<CapacityReceipt>,
) -> ProbeRun {
    ProbeRun {
        schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
        run_id: "crashed".into(),
        phase,
        backend: "omlx".into(),
        model: "qwen4-abliterated".into(),
        started_at_ms: 1_796_774_400_000,
        updated_at_ms: 1_796_774_500_000,
        engine: Some(identity(MAC_PID)),
        previous_receipt: previous,
        candidate,
        detail: None,
        measurements: None,
    }
}

#[test]
fn crash_recovery_marks_pending_and_measuring_runs_interrupted() {
    let pending = recorded_run(ProbePhase::Pending, None, None);
    let plan = recovery_plan(&pending, None).unwrap();
    assert_eq!(plan.mark, ProbePhase::Interrupted);
    assert_eq!(plan.stop_engine, None);
    assert_eq!(plan.restore_receipt, None);

    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let (_root, state) = state();
    let previous = previous_receipt(&state, &target);
    let mut measuring = recorded_run(ProbePhase::Measuring, Some(previous.clone()), None);
    write_probe_run(&state, &measuring).unwrap();
    let plan = recovery_plan(&measuring, None).unwrap();
    assert_eq!(plan.stop_engine, Some(identity(MAC_PID)));
    assert_eq!(plan.restore_receipt, None);
    assert_eq!(plan.mark, ProbePhase::Interrupted);
    recover(&state, &mut measuring, &plan).unwrap();
    let recovered = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(recovered.phase, ProbePhase::Interrupted);
    assert_eq!(recovered.engine, None);
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));

    // A finished run needs nothing.
    assert_eq!(recovery_plan(&recovered, None), None);
}

#[test]
fn an_interrupted_plan_change_never_rolls_back_a_measurement() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let (_root, state) = state();
    let base = previous_receipt(&state, &target);
    let mut run = recorded_run(ProbePhase::Applying, Some(base.clone()), None);
    run.engine = None;
    write_probe_run(&state, &run).unwrap();
    let plan = recovery_plan(&run, None).unwrap();
    assert_eq!(plan.restore_receipt, None);
    assert_eq!(plan.mark, ProbePhase::Interrupted);
    let _held = crate::capacity::ReceiptGuard::acquire(&state).unwrap();
    recover(&state, &mut run, &plan).unwrap();
    assert_eq!(
        read_probe_run(&state).unwrap().unwrap().phase,
        ProbePhase::Interrupted
    );
    assert_eq!(current_receipt(&state, &target.profile), Some(base));
}

#[test]
fn crash_recovery_preserves_a_superseding_receipt() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    for had_previous in [true, false] {
        let (_root, state) = state();
        let previous = had_previous.then(|| previous_receipt(&state, &target));
        let candidate = CapacityReceipt::new(
            target.profile.clone(),
            524_288,
            1_796_774_450_000,
            "candidate",
        );
        write_receipt(&state, &candidate).unwrap();
        let mut run = recorded_run(ProbePhase::Applying, previous, Some(candidate.clone()));
        write_probe_run(&state, &run).unwrap();
        let plan = recovery_plan(&run, None).unwrap();
        // A busy receipt leaves the journal intact so recovery can retry.
        let guard = crate::capacity::ReceiptGuard::acquire(&state).unwrap();
        assert_eq!(
            recover(&state, &mut run, &plan).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(run.phase, ProbePhase::Applying);
        assert_eq!(read_probe_run(&state).unwrap().unwrap(), run);
        drop(guard);
        // A different measurement can have the same profile and token limit.
        let mut newer = candidate;
        newer.measured_at_ms = run.updated_at_ms + 1;
        write_receipt(&state, &newer).unwrap();
        recover(&state, &mut run, &plan).unwrap();
        assert_eq!(current_receipt(&state, &target.profile), Some(newer));
        let saved = read_probe_run(&state).unwrap().unwrap();
        assert_eq!(saved.phase, ProbePhase::Interrupted);
        assert_eq!(saved.engine, None);
    }
}

#[tokio::test]
async fn a_failed_launch_waits_for_the_receipt_writer_before_restarting_production() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let previous = previous_receipt(&state, &target);
    let candidate = CapacityReceipt::new(
        target.profile.clone(),
        524_288,
        previous.measured_at_ms + 1,
        "candidate",
    );
    let mut install = request("install-contended", target.clone());
    install.mode = ProbeMode::Install(Box::new(candidate.clone()));
    let (held, locked) = tokio::sync::oneshot::channel();
    let writer = async {
        let guard = locked.await.unwrap();
        assert_eq!(
            read_probe_run(&state).unwrap().unwrap().phase,
            ProbePhase::Applying
        );
        assert_eq!(current_receipt(&state, &target.profile), Some(candidate));
        drop(guard);
    };
    let mut measurement = Scripted(Measured::Failed("unexpected measurement".into()));
    let running = probe_run(
        &state,
        Production {
            failed_launches: 1,
            hold_on_failure: Some((state.clone(), held)),
            expect_on_restore: Some((state.clone(), previous.clone())),
            ..Production::default()
        },
        install,
        &mut measurement,
        None,
    );
    let (run, ()) = tokio::join!(biased;running,writer);
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert!(run.production.expect_on_restore.is_none());
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "launch", "reopen"]
    );
}

#[tokio::test]
async fn applying_a_probe_never_overwrites_a_measurement_saved_since_the_drain_started() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let previous = previous_receipt(&state, &target);
    let candidate = CapacityReceipt::new(
        target.profile.clone(),
        524_288,
        previous.measured_at_ms + 1,
        "candidate",
    );
    let mut newer = previous;
    newer.measured_at_ms += 2;
    let mut install = request("install-conflict", target.clone());
    install.mode = ProbeMode::Install(Box::new(candidate));
    let run = probe_run(
        &state,
        Production {
            replace_on_stop: Some((state.clone(), newer.clone())),
            expect_on_restore: Some((state.clone(), newer.clone())),
            ..Production::default()
        },
        install,
        &mut Scripted(Measured::Failed("unexpected measurement".into())),
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert!(run.production.expect_on_restore.is_none());
    assert_eq!(current_receipt(&state, &target.profile), Some(newer));
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
}

#[tokio::test]
async fn failed_launch_preserves_a_superseding_receipt() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let previous = previous_receipt(&state, &target);
    let candidate = CapacityReceipt::new(
        target.profile.clone(),
        524_288,
        previous.measured_at_ms + 1,
        "candidate",
    );
    let mut newer = candidate.clone();
    newer.measured_at_ms += 1;
    let mut install = request("install-superseded", target.clone());
    install.mode = ProbeMode::Install(Box::new(candidate));
    let run = probe_run(
        &state,
        Production {
            failed_launches: 1,
            replace_on_failure: Some((state.clone(), newer.clone())),
            ..Production::default()
        },
        install,
        &mut Scripted(Measured::Failed("unexpected measurement".into())),
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert_eq!(current_receipt(&state, &target.profile), Some(newer));
    assert!(
        !run.outcome
            .detail
            .unwrap()
            .contains("previous limits are restored")
    );
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "launch", "reopen"]
    );
}

#[test]
fn crash_recovery_of_an_applying_run_keeps_a_launched_candidate_or_restores() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let (_root, state) = state();
    let previous = previous_receipt(&state, &target);
    let candidate = CapacityReceipt::new(
        target.profile.clone(),
        581_632,
        1_796_774_450_000,
        "quip-probe v1 omlx resident k=1: validated 581632",
    );
    write_receipt(&state, &candidate).unwrap();
    let mut applying = recorded_run(
        ProbePhase::Applying,
        Some(previous.clone()),
        Some(candidate.clone()),
    );
    write_probe_run(&state, &applying).unwrap();
    let launched = |digest: Option<String>, at: u64| AppliedCapacity {
        schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
        applied_at_ms: at,
        backend: "omlx".into(),
        model: "qwen4-abliterated".into(),
        receipt_digest: digest,
        worker: None,
        context_tokens: 581_632,
        instances: 1,
        automatic: true,
        reason: "measured".into(),
        gpus: Vec::new(),
        models: Vec::new(),
    };

    // Production launched with the candidate after the run's last record.
    let applied = launched(Some(candidate.digest()), applying.updated_at_ms + 10);
    write_applied(&state, &applied).unwrap();
    let plan = recovery_plan(&applying, Some(&applied)).unwrap();
    assert_eq!(plan.mark, ProbePhase::Applied);
    assert_eq!(plan.restore_receipt, None);

    // The plan launches with a shorter window and a distinct receipt.
    // A crash after that launch must keep the successful measurement.
    {
        use crate::capacity::{
            ReceiptLookup,
            elastic::rows_check::{Rows, save_fixture},
            probe::recovery::stored_plan,
        };
        let mut ordinary = candidate.clone();
        ordinary.context_tokens = 729_088;
        write_receipt(&state, &ordinary).unwrap();
        save_fixture(&state, &ordinary);
        let rows = Rows::new(4, 131_072)
            .unwrap()
            .resolve(&state, &ReceiptLookup::Matched(ordinary.clone()), false)
            .unwrap();
        let mut serving = launched(Some(rows.receipt.digest()), applying.updated_at_ms + 1);
        serving.context_tokens = rows.receipt.context_tokens;
        let original = applying.candidate.replace(ordinary);
        let plan = stored_plan(&state, &applying, Some(&serving)).unwrap();
        assert_eq!(plan.mark, ProbePhase::Applied);
        assert_eq!(plan.restore_receipt, None);
        serving.applied_at_ms = applying.updated_at_ms - 1;
        assert_eq!(
            stored_plan(&state, &applying, Some(&serving)).unwrap().mark,
            ProbePhase::Interrupted
        );
        serving.applied_at_ms = applying.updated_at_ms + 1;
        // A different base can lead to a similar derived window.
        applying.candidate = original;
        assert_eq!(
            stored_plan(&state, &applying, Some(&serving)).unwrap().mark,
            ProbePhase::Interrupted
        );
        write_receipt(&state, &candidate).unwrap();
    }

    // A launch before the run, or with another receipt, is not the
    // candidate's: the previous receipt comes back.
    for applied in [
        launched(Some(candidate.digest()), applying.updated_at_ms - 10),
        launched(Some(previous.digest()), applying.updated_at_ms + 10),
        launched(None, applying.updated_at_ms + 10),
    ] {
        let plan = recovery_plan(&applying, Some(&applied)).unwrap();
        assert_eq!(plan.mark, ProbePhase::Interrupted);
        assert_eq!(plan.restore_receipt, Some(Some(previous.clone())));
    }
    let plan = recovery_plan(&applying, None).unwrap();
    assert_eq!(plan.stop_engine, Some(identity(MAC_PID)));
    recover(&state, &mut applying, &plan).unwrap();
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    assert_eq!(
        read_probe_run(&state).unwrap().unwrap().phase,
        ProbePhase::Interrupted
    );

    // With no previous receipt, the candidate is removed.
    let mut applying = recorded_run(ProbePhase::Applying, None, Some(candidate.clone()));
    write_receipt(&state, &candidate).unwrap();
    let plan = recovery_plan(&applying, None).unwrap();
    assert_eq!(plan.restore_receipt, Some(None));
    recover(&state, &mut applying, &plan).unwrap();
    assert_eq!(current_receipt(&state, &target.profile), None);
}

#[test]
fn full_window_needs_measured_backend_usage_within_both_bounds() {
    let original = answer(quip_types::FULL_CONTEXT_MAX_INPUT, true, 1_500., 40.);
    assert!(full_context_usage(&original).is_ok());
    for input in [None, Some(0), Some(32_768), Some(1_015_809)] {
        assert!(
            full_context_usage(&Answer {
                prompt_tokens: input,
                ..original.clone()
            })
            .is_err()
        );
    }
    for output in [None, Some(0), Some(32_769)] {
        assert!(
            full_context_usage(&Answer {
                output_tokens: output,
                ..original.clone()
            })
            .is_err()
        );
    }
}

#[tokio::test]
async fn a_temporary_gpu_reserve_shortfall_during_warmup_stops_the_full_context_trial() {
    let (_root, state) = state();
    let mut probe = linux_probe(LinuxScript {
        available_gib: 60,
        warmup_free_mib: Some(1_023),
        ..Default::default()
    });
    let mut trial = request("worker-reserve", linux_target());
    trial.mode = ProbeMode::FullContext;
    let run = probe_run(
        &state,
        Production::default(),
        trial,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    assert!(run.outcome.detail.unwrap().contains("1,024 MiB reserve"));
    assert!(lock(&probe.world).asks.is_empty());
    assert!(run.outcome.report.is_none());
}

#[test]
fn full_context_budget_covers_pipeline_copies_for_a_split_fit() {
    use crate::capacity::plan::split::PipelineMode;
    let single = full_window_host_bytes(12, 34, false, false).unwrap();
    let split = full_window_host_bytes(12, 34, true, false).unwrap();
    assert!(split > single);
    assert_eq!(
        split - single,
        PipelineMode::On.host_bytes(MODEL_LIMIT) - PipelineMode::Off.host_bytes(MODEL_LIMIT)
    );
    assert!(full_window_host_bytes(u64::MAX, 1, true, false).is_err());
}

#[tokio::test]
async fn full_context_reports_the_weakest_gpu_and_rejects_one_short_reserve() {
    for free in [1_023, 1_024] {
        let (_root, state) = state();
        let mut target = linux_target();
        let devices: Vec<_> = two_gpu_split()
            .devices
            .into_iter()
            .map(|gpu| gpu.uuid)
            .collect();
        let token = crate::capacity::host::inventory::set_token(&devices);
        target
            .profile
            .backend_revision
            .push_str(&format!(" {token}"));
        let mut probe = linux_probe(LinuxScript {
            available_gib: 64,
            warmup_free_mib: Some(free),
            ..two_gpus([850, 850])
        });
        let mut trial = request("split-full-context", target);
        trial.mode = ProbeMode::FullContext;
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        if free < 1_024 {
            assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
            assert!(run.outcome.detail.unwrap().contains("1,024 MiB reserve"));
            assert!(lock(&probe.world).asks.is_empty());
        } else {
            assert_eq!(run.outcome.phase, ProbePhase::Proposed, "{:?}", run.outcome);
            let report =
                crate::capacity::read_full_context_report(&state, "llama", "qwen4-abliterated")
                    .unwrap()
                    .unwrap();
            assert!(report.full_context_passed());
            assert!(report.devices.is_empty());
            assert!(report.tensor_split.is_empty());
            assert_eq!(report.pipeline, None);
            assert_eq!(report.conditions.gpu_free_bytes, None);
            let load = report
                .steps
                .iter()
                .find(|step| step.kind == ProbeStepKind::Load)
                .unwrap();
            assert_eq!(load.min_gpu_free_bytes, Some(1_024 * MIB));
            assert_eq!(load.device_memory.len(), 2);
            assert_eq!(
                report.schema_version,
                crate::capacity::CAPACITY_RECORD_SCHEMA_VERSION
            );
            assert!(report.steps.iter().all(|step| step.linux_usage.is_none()));
            let saved =
                crate::capacity::records::read_full_context_profile(&state, &report.profile)
                    .unwrap()
                    .unwrap();
            assert_eq!(saved, report);
        }
    }
}

#[tokio::test]
async fn the_full_context_trial_requires_the_running_workers_entire_window_before_recall() {
    // Even 1,020,000 tokens would fit this prompt and the short marker
    // reply, while leaving too little room for the promised output.
    for full_window in [None, Some(1_020_000), Some(MODEL_LIMIT + 1)] {
        let (_root, state) = state();
        let target = linux_target();
        let mut probe = linux_probe(LinuxScript {
            available_gib: 60,
            full_window,
            ..Default::default()
        });
        let mut trial = request("worker-window", target.clone());
        trial.mode = ProbeMode::FullContext;
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
        assert!(run.outcome.detail.unwrap().contains("llama.cpp worker"));
        let world = lock(&probe.world);
        assert_eq!(world.loads, [(MODEL_LIMIT, false)]);
        assert!(world.asks.is_empty());
        assert!(world.running.is_none());
        assert!(target.full_window(&state).is_none());
    }
}

#[tokio::test]
async fn cancelling_a_full_context_decision_does_not_publish_the_report() {
    let (_root, state) = state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript {
        available_gib: 60,
        ..Default::default()
    });
    let mut trial = request("full-cancel", target.clone());
    trial.mode = ProbeMode::FullContext;
    let cancel = trial.cancel.clone();
    let mut controller = ProbeController::new(&state, Production::default());
    let mut updates = controller.progress();
    let watcher = tokio::spawn(async move {
        while updates.changed().await.is_ok() {
            if updates.borrow_and_update().phase == Some(ProbePhase::Deciding) {
                cancel.cancel();
                break;
            }
        }
    });
    let outcome = controller.run(trial, &mut probe.measurement).await.unwrap();
    watcher.abort();
    assert_eq!(outcome.phase, ProbePhase::Cancelled, "{outcome:?}");
    assert!(outcome.report.is_none());
    assert!(target.full_window(&state).is_none());
    assert_eq!(
        controller.host().events,
        ["drained", "stop", "launch", "reopen"]
    );
}

#[tokio::test]
async fn full_context_keeps_recall_evidence_but_reports_a_failed_production_restart() {
    let (_root, state) = state();
    let target = linux_target();
    let previous = previous_receipt(&state, &target);
    let mut probe = linux_probe(LinuxScript {
        available_gib: 60,
        ..Default::default()
    });
    let mut trial = request("full-relaunch-fails", target.clone());
    trial.mode = ProbeMode::FullContext;
    let run = probe_run(
        &state,
        Production {
            failed_launches: 1,
            ..Production::default()
        },
        trial,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    let record = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(record.phase, ProbePhase::Failed);
    assert_eq!(record.detail, run.outcome.detail);
    let detail = run.outcome.detail.unwrap();
    assert!(detail.contains("1M recall trial passed"));
    assert!(detail.contains("production did not relaunch"));
    assert!(detail.contains("quip engine start"));
    assert!(run.outcome.report.is_some());
    assert_eq!(target.full_window(&state).unwrap().limit, MODEL_LIMIT);
    assert_eq!(applied_receipt(&state, &target, 1), previous);
}

#[tokio::test]
async fn pinned_full_trial_calibrates_q8_only_with_the_original_host_reserve() {
    use crate::capacity::{
        elastic::KvCache,
        host::{GpuFacts, GpuSetFacts},
        records,
    };

    let mut target = linux_target();
    let entry = quip_models::catalog::catalog_entry(&target.profile.model).unwrap();
    let candidate = entry.linux_candidate;
    let artifact = candidate.model_artifact;
    target.profile.backend = candidate.backend.into();
    target.profile.weights = format!("{}@{}:Q3_K_M", artifact.repository, artifact.revision);
    let uuid = "GPU-00000000-0000-0000-0000-000000000001";
    let gpus = GpuSetFacts {
        limits: None,
        listed: 1,
        legacy: Some(uuid.into()),
        used: vec![uuid.into()],
        memory_total_mib: vec![Some(24_564)],
    };
    // Resolve the preset on the exact pinned engine, as setup does.
    target.profile.backend_revision = format!(
        "{} bin:01234567 cuda:89abcdef preset:01234567",
        candidate.backend_source_revision
    );
    target.profile.backend_revision = target.llama_set(&gpus).unwrap().backend_revision;
    target.gpus = GpuFacts::Known(gpus);
    let files = quip_models::catalog::linux_model_files(entry);
    let file_bytes = files.weights_bytes.size + files.projector_bytes.size;
    for (available_gib, mode, qualified) in [
        (60, ProbeMode::FullContext, true),
        (69, ProbeMode::FullContext, true),
        (80, ProbeMode::FullContext, false),
        (80, ProbeMode::FullContext, true),
        (80, ProbeMode::Apply, true),
    ] {
        let (_root, dir) = state();
        let mut probe = linux_probe_on(
            LinuxScript {
                available_gib,
                prediction: LoadPrediction {
                    file_bytes,
                    resident_bytes: Some(file_bytes),
                    unknown: None,
                },
                ..Default::default()
            },
            qualified,
        );
        let mut trial = request("calibration", target.clone());
        let full = mode == ProbeMode::FullContext;
        trial.mode = mode;
        let run = probe_run(
            &dir,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        let world = lock(&probe.world);
        if !full {
            assert!(!world.caches.is_empty());
            assert!(world.caches.iter().all(|cache| *cache == KvCache::F16));
            assert!(target.full_window(&dir).is_none());
        } else if available_gib < 70 || !qualified {
            assert_eq!(run.outcome.phase, ProbePhase::Failed);
            assert!(world.caches.is_empty());
            assert!(target.full_window(&dir).is_none());
        } else {
            assert_eq!(run.outcome.phase, ProbePhase::Proposed, "{:?}", run.outcome);
            assert_eq!(world.caches, [KvCache::Q8]);
            assert_eq!(target.full_window(&dir).unwrap().limit, MODEL_LIMIT);
            for previous in ["fit:c64c7129", "fit:5310081f", "fit:83097ed8"] {
                let mut old = target.full_context_profile();
                assert!(old.backend_revision.contains(" fit:31298933 "));
                old.backend_revision = old.backend_revision.replace("fit:31298933", previous);
                assert!(
                    records::read_full_context_profile(&dir, &old)
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
}

#[tokio::test]
async fn a_single_gpu_full_trial_can_run_past_twenty_minutes_but_still_stops() {
    // The fake adds 145 seconds at completion for the full prompt.
    // With 38 minutes of extra delay the answer itself crosses the
    // deadline. At 41 minutes the sampler sees it while still waiting.
    for (minutes, cancel, expected) in [
        (25, false, ProbePhase::Proposed),
        (38, false, ProbePhase::Failed),
        (41, false, ProbePhase::Failed),
        (25, true, ProbePhase::Cancelled),
    ] {
        let (_root, state) = state();
        let target = linux_target();
        let previous = previous_receipt(&state, &target);
        let delay = Twist {
            cancel,
            slow: Some(Duration::from_secs(minutes * 60)),
        };
        let mut probe = linux_probe(LinuxScript {
            // This warmup would predict nearly 100 minutes for a
            // validation whose entire trial stops after 40 minutes.
            spilled_prefill: 170.0,
            available_gib: 60,
            ask_twists: vec![(0, delay)],
            ..Default::default()
        });
        let mut trial = request("single-long-recall", target.clone());
        trial.mode = ProbeMode::FullContext;
        lock(&probe.world).cancel = trial.cancel.clone();
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        let validation = run
            .progress
            .iter()
            .find(|progress| progress.step.detail.starts_with("Validating"))
            .unwrap();
        assert_eq!(validation.step.eta, None);
        assert_eq!(run.outcome.phase, expected, "{:?}", run.outcome);
        if expected == ProbePhase::Failed {
            assert_eq!(run.outcome.detail.as_deref(), Some(OUT_OF_TIME));
        }
        assert_eq!(
            target.full_window(&state).is_some(),
            expected == ProbePhase::Proposed
        );
        assert_eq!(applied_receipt(&state, &target, 1), previous);
        assert_eq!(
            lock(&probe.world).asks,
            [quip_types::FULL_CONTEXT_MAX_INPUT]
        );
        assert_eq!(lock(&probe.world).running, None);
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
    }
}

#[tokio::test]
async fn a_full_context_recall_miss_retries_once_and_reports_the_reason() {
    let (_root, state) = state();
    let target = linux_target();
    let previous = previous_receipt(&state, &target);
    let mut probe = linux_probe(LinuxScript {
        available_gib: 60,
        miss_markers: true,
        ..Default::default()
    });
    let mut trial = request("missed-markers", target.clone());
    trial.mode = ProbeMode::FullContext;
    let run = probe_run(
        &state,
        Production::default(),
        trial,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    let detail = run.outcome.detail.as_deref().unwrap();
    assert!(
        detail.contains("the reply did not match all four markers"),
        "{detail}"
    );
    assert_eq!(
        lock(&probe.world).asks,
        [quip_types::FULL_CONTEXT_MAX_INPUT; 2]
    );
    assert!(run.outcome.report.is_none() && run.outcome.candidate.is_none());
    assert!(target.full_window(&state).is_none());
    assert_eq!(applied_receipt(&state, &target, 1), previous);
}

#[tokio::test]
async fn a_legacy_memory_limit_stops_the_full_trial_before_router_start() {
    let (_root, dir) = state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript {
        available_gib: 80,
        ..Default::default()
    });
    let pid = std::process::id();
    let membership = probe.cgroups.path().join(format!("proc/{pid}/cgroup"));
    std::fs::write(membership, "5:memory:/jobs\n0::/\n").unwrap();
    let mut trial = request("legacy-cap", target.clone());
    trial.mode = ProbeMode::FullContext;
    let run = probe_run(
        &dir,
        Production::default(),
        trial,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    assert!(run.outcome.detail.unwrap().contains("cgroup v1"));
    assert_eq!(lock(&probe.world).starts, 0);
    assert!(target.full_window(&dir).is_none());
}

#[tokio::test]
async fn the_full_context_trial_checks_the_container_before_starting_a_router() {
    let (_root, dir) = state();
    let target = linux_target();
    let mut probe = linux_probe(LinuxScript {
        available_gib: 80,
        ..Default::default()
    });
    let root = probe.cgroups.path().join("sys/fs/cgroup");
    std::fs::write(root.join("memory.max"), "max").unwrap();
    std::fs::write(root.join("memory.high"), (70 * GIB).to_string()).unwrap();
    std::fs::write(root.join("memory.current"), (30 * GIB).to_string()).unwrap();
    let mut trial = request("cgroup-cap", target.clone());
    trial.mode = ProbeMode::FullContext;
    let run = probe_run(
        &dir,
        Production::default(),
        trial,
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
    assert!(run.outcome.detail.unwrap().contains("cgroup"));
    assert_eq!(lock(&probe.world).starts, 0);
    assert!(target.full_window(&dir).is_none());
}

#[tokio::test]
async fn the_full_context_trial_checks_host_memory_and_keeps_the_normal_receipt_separate() {
    for (available_gib, fits, short_spill) in
        [(48, false, false), (60, true, false), (60, true, true)]
    {
        let (_root, state) = state();
        let target = linux_target();
        let previous = previous_receipt(&state, &target);
        let mut probe = linux_probe(LinuxScript {
            available_gib,
            short_spill,
            // A short, exact 1M reply can be slower than the ordinary
            // benchmark. Keep the speed in the report for comparison.
            deep_percent: 50,
            ..Default::default()
        });
        let mut trial = request("one-card-trial", target.clone());
        trial.mode = ProbeMode::FullContext;
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(applied_receipt(&state, &target, 1), previous);
        assert!(
            read_report(&state, "llama", "qwen4-abliterated")
                .unwrap()
                .is_none()
        );
        assert!(
            crate::capacity::read_candidate(&state, "one-card-trial")
                .unwrap()
                .is_none()
        );
        let report =
            crate::capacity::read_full_context_report(&state, "llama", "qwen4-abliterated")
                .unwrap();
        if short_spill {
            assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
            assert!(
                run.outcome
                    .detail
                    .as_deref()
                    .unwrap()
                    .contains("32768 prompt tokens")
            );
            assert!(report.is_none());
        } else if fits {
            assert_eq!(run.outcome.phase, ProbePhase::Proposed, "{:?}", run.outcome);
            assert_eq!(loads(&probe.world), [(1_048_576, false)]);
            assert_eq!(
                lock(&probe.world).asks,
                [quip_types::FULL_CONTEXT_MAX_INPUT]
            );
            let mut report = report.unwrap();
            assert!(report.full_context_passed());
            for step in &report.steps {
                assert_eq!(step.min_gpu_free_bytes, Some(GIB));
                assert_eq!(step.min_host_available_bytes, Some(60 * GIB));
            }
            assert_eq!(report.steps[0].prefill_tokens_per_second, Some(1_600));
            let validation = run
                .progress
                .iter()
                .find(|progress| progress.step.detail.starts_with("Validating"))
                .unwrap();
            assert_eq!(validation.step.eta.unwrap().as_secs(), 644);
            assert_eq!(report.steps[0].decode_tokens_per_second, Some(72));
            assert_eq!(report.steps[1].decode_tokens_per_second, Some(36));
            assert_eq!(report.steps[0].effective_context_tokens, Some(MODEL_LIMIT));
            report.steps[0].effective_context_tokens = None;
            assert!(!report.full_context_passed());
            report.steps[0].effective_context_tokens = Some(1_020_000);
            assert!(!report.full_context_passed());
            assert_eq!(target.full_window(&state).unwrap().limit, MODEL_LIMIT);
            let mut changed = target.clone();
            changed.profile.host = fingerprint(&facts("other"));
            assert!(changed.full_window(&state).is_none());
            let mut changed = target.clone();
            changed.profile.weights = "Q4_K_M".into();
            assert!(changed.full_window(&state).is_none());
            let mut changed = target.clone();
            changed.profile.backend_revision.push_str(" updated");
            assert!(changed.full_window(&state).is_none());
            let mut changed = target.clone();
            changed.gpus = crate::capacity::host::GpuFacts::Unknown;
            assert!(changed.full_window(&state).is_none());
            let mut changed = target.clone();
            changed.model_limit = Some(131_072);
            assert!(changed.full_window(&state).is_none());
        } else {
            assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
            assert!(
                run.outcome
                    .detail
                    .as_deref()
                    .unwrap()
                    .contains("available host memory")
            );
            assert!(loads(&probe.world).is_empty());
            assert!(report.is_none());
        }
    }
}

#[tokio::test]
async fn mac_cascade_measures_and_qualifies_only_the_resident_model() {
    use quip_models::catalog::CASCADE_ID;

    let (_root, state) = state();
    let mut target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    target.profile.model = CASCADE_ID.into();
    target.profile.weights = "fixture/cascade@0123".into();
    assert!(target.full_window(&state).is_none());
    for full in [false, true] {
        let script = MacScript {
            resident: 32 * GIB,
            prior: crate::capacity::plan::InstanceCost::mac_estimate(CASCADE_ID),
            calibration_bytes_per_token: 16 * 1024,
            validation_bytes_per_token: 16 * 1024,
            ..MacScript::default()
        };
        let mut probe = mac_probe(script, target.instances, !full);
        let mut trial = request(
            if full { "cascade-full" } else { "cascade" },
            target.clone(),
        );
        if full {
            trial.mode = ProbeMode::FullContext;
        }
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        let starts = lock(&probe.world).starts.clone();
        assert_eq!(starts.len(), 1);
        assert!(!starts[0].ple_ssd_offload);
        if full {
            assert_eq!(run.outcome.phase, ProbePhase::Proposed, "{:?}", run.outcome);
            let capacity = target.full_window(&state).unwrap();
            assert_eq!((capacity.limit, capacity.instances), (MODEL_LIMIT, 1));
            let mut report = crate::capacity::read_full_context_report(&state, "omlx", CASCADE_ID)
                .unwrap()
                .unwrap();
            assert!(report.full_context_passed());
            report.profile.ple_ssd_offload = true;
            report.decision.ple_ssd_offload = true;
            assert!(!report.full_context_passed());
        } else {
            assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
            let report = read_report(&state, "omlx", CASCADE_ID).unwrap().unwrap();
            assert!(
                report
                    .alternatives
                    .iter()
                    .all(|a| a.ple_ssd_offload.is_none())
            );
            assert!(target.full_window(&state).is_none());
        }
    }
}

#[tokio::test]
async fn mac_full_window_uses_one_ssd_engine_without_the_regular_search_or_an_installable_candidate()
 {
    for refuse in [false, true] {
        let (_root, state) = state();
        let target = mac_target(InstancePolicy::Pinned(2), Some(262_144));
        let previous = previous_receipt(&state, &target);
        let script = MacScript {
            guard: refuse.then_some((64 * 1024, 75 * GIB)),
            // Below the ordinary benchmark floor. A short exact answer
            // still establishes that one on-demand window works.
            decode: 4.0,
            ..Default::default()
        };
        let mut probe = mac_probe(script, target.instances, false);
        let mut trial = request("mac-full", target.clone());
        trial.mode = ProbeMode::FullContext;
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(applied_receipt(&state, &target, 2), previous);
        assert!(
            read_report(&state, "omlx", "qwen4-abliterated")
                .unwrap()
                .is_none()
        );
        assert!(
            crate::capacity::read_candidate(&state, "mac-full")
                .unwrap()
                .is_none()
        );
        let report =
            crate::capacity::read_full_context_report(&state, "omlx", "qwen4-abliterated").unwrap();
        assert_eq!(
            lock(&probe.world).starts,
            [EngineSpec {
                mac_rows: None,
                instances: 1,
                context_tokens: MODEL_LIMIT,
                ple_ssd_offload: true,
                partial_offload: false,
                kv_cache: crate::capacity::elastic::KvCache::F16,
            }]
        );
        assert_eq!(
            lock(&probe.world).asks,
            [quip_types::FULL_CONTEXT_MAX_INPUT]
        );
        if refuse {
            assert_eq!(run.outcome.phase, ProbePhase::Failed, "{:?}", run.outcome);
            assert!(
                run.outcome
                    .detail
                    .as_deref()
                    .unwrap()
                    .contains("memory guard")
            );
            assert!(report.is_none());
        } else {
            assert_eq!(run.outcome.phase, ProbePhase::Proposed, "{:?}", run.outcome);
            let report = report.unwrap();
            assert!(report.full_context_passed());
            assert!(report.profile.ple_ssd_offload);
            assert_eq!(
                report.steps.last().unwrap().decode_tokens_per_second,
                Some(4)
            );
            let capacity = target.full_window(&state).unwrap();
            assert_eq!((capacity.limit, capacity.instances), (MODEL_LIMIT, 1));
            assert!(run.outcome.candidate.is_none());
            assert!(run.outcome.proposal.is_none());
        }
    }
}

#[tokio::test]
async fn cancelling_a_full_window_reopens_dispatch_without_publishing_a_candidate() {
    for mac in [true, false] {
        let (_root, state) = state();
        let target = if mac {
            mac_target(InstancePolicy::Pinned(1), None)
        } else {
            linux_target()
        };
        let previous = previous_receipt(&state, &target);
        let mut trial = request("cancel-full", target.clone());
        trial.mode = ProbeMode::FullContext;
        let ask_twists = vec![(
            0,
            Twist {
                cancel: true,
                ..Default::default()
            },
        )];
        let run = if mac {
            let mut probe = mac_probe(
                MacScript {
                    ask_twists,
                    ..Default::default()
                },
                target.instances,
                false,
            );
            lock(&probe.world).cancel = trial.cancel.clone();
            let run = probe_run(
                &state,
                Production::default(),
                trial,
                &mut probe.measurement,
                None,
            )
            .await;
            assert!(lock(&probe.world).running.is_none());
            run
        } else {
            let mut probe = linux_probe(LinuxScript {
                ask_twists,
                available_gib: 60,
                ..Default::default()
            });
            lock(&probe.world).cancel = trial.cancel.clone();
            let run = probe_run(
                &state,
                Production::default(),
                trial,
                &mut probe.measurement,
                None,
            )
            .await;
            assert!(lock(&probe.world).running.is_none());
            run
        };
        assert_eq!(
            run.outcome.phase,
            ProbePhase::Cancelled,
            "{:?}",
            run.outcome
        );
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
        assert_eq!(applied_receipt(&state, &target, 1), previous);
        assert!(run.outcome.report.is_none() && run.outcome.candidate.is_none());
        let record = read_probe_run(&state).unwrap().unwrap();
        assert!(record.engine.is_none() && record.candidate.is_none());
    }
}

#[tokio::test]
async fn a_first_mac_probe_tests_a_timed_size_instead_of_the_optimistic_prediction() {
    let (_root, state) = state();
    let instances = InstancePolicy::Automatic { max: 1 };
    let mut target = mac_target(instances, None);
    target.fallback = 262_144;
    // The 128 GiB calibration slope predicts the model limit, but
    // actually asking for that much requires two expensive step-downs.
    let mut probe = mac_probe(
        MacScript {
            calibration_bytes_per_token: 36 * 1024,
            validation_bytes_per_token: 36 * 1024,
            abort_above: Some(800_000),
            prefill: 1_774.0,
            ..MacScript::default()
        },
        instances,
        false,
    );
    let run = probe_run(
        &state,
        Production::default(),
        request("mac-timed", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
    let measured = applied_receipt(&state, &target, 1).context_tokens;
    assert_eq!(validations(&probe.world), [measured]);
    assert!((400_000..=450_000).contains(&measured), "{measured}");
    assert_eq!(measured % 4_096, 0);
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert!(
        report.decision.limited_by.contains("time target"),
        "{:?}",
        report.decision
    );
    assert_eq!(
        lock(&probe.world).asks,
        [32_768, 131_072, measured - VALIDATION_MARGIN_TOKENS]
    );
}

#[tokio::test]
async fn a_time_target_honors_pins_and_existing_limits_only_on_the_matching_load() {
    let instances = InstancePolicy::Automatic { max: 1 };
    for (pin, old, expected) in [
        (Some(500_000), None, Some(503_808)),
        (Some(900_000), None, Some(581_632)),
        (None, Some("current"), Some(524_288)),
        (None, Some("changed weights"), None),
        (None, Some("changed instances"), None),
        (None, Some("changed offload"), None),
    ] {
        let (_root, state) = state();
        let mut target = mac_target(instances, pin);
        target.fallback = pin.unwrap_or(262_144);
        if let Some(change) = old {
            let mut profile = target.profile.clone();
            match change {
                "changed weights" => profile.weights.push('a'),
                "changed instances" => profile.instances = 2,
                "changed offload" => profile.ple_ssd_offload = true,
                "current" => {}
                _ => unreachable!(),
            }
            let receipt = CapacityReceipt::new(
                profile,
                524_288,
                crate::now_ms(),
                "quip-probe v1 earlier run",
            );
            write_receipt(&state, &receipt).unwrap();
        }
        let mut probe = mac_probe(
            MacScript {
                prefill: 1_500.0,
                ..MacScript::default()
            },
            instances,
            false,
        );
        let run = probe_run(
            &state,
            Production::default(),
            request("mac-floor", target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied, "{:?}", run.outcome);
        let measured = applied_receipt(&state, &target, 1).context_tokens;
        assert_eq!(validations(&probe.world), [measured]);
        if let Some(expected) = expected {
            assert_eq!(measured, expected, "{pin:?} {old:?}");
        } else {
            assert!(
                (310_000..=370_000).contains(&measured),
                "{old:?} {measured}"
            );
        }
    }
}

#[tokio::test]
async fn ordinary_mac_deadlines_keep_the_receipt_and_leave_extended_trials_alone() {
    let instances = InstancePolicy::Pinned(1);
    for (mode, compare) in [
        (ProbeMode::FullContext, false),
        (ProbeMode::DryRun, true),
        (ProbeMode::DryRun, false),
        (ProbeMode::Apply, false),
    ] {
        let (_root, state) = state();
        let mut target = mac_target(instances, None);
        target.fallback = 262_144;
        let previous = previous_receipt(&state, &target);
        let extended = mode == ProbeMode::FullContext || compare;
        let mut probe = mac_probe(
            MacScript {
                prefill: 20_000.0,
                ask_twists: vec![(
                    if mode == ProbeMode::FullContext { 0 } else { 2 },
                    Twist {
                        cancel: false,
                        slow: Some(Duration::from_secs(16 * 60)),
                    },
                )],
                ..MacScript::default()
            },
            instances,
            compare,
        );
        let mut trial = request("mac-deadline", target.clone());
        trial.mode = mode;
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut probe.measurement,
            None,
        )
        .await;
        if extended {
            assert_eq!(run.outcome.phase, ProbePhase::Proposed, "{:?}", run.outcome);
            if compare {
                assert_eq!(validations(&probe.world), [581_632, MODEL_LIMIT]);
                let report = read_report(&state, "omlx", "qwen4-abliterated")
                    .unwrap()
                    .unwrap();
                assert!(
                    report
                        .alternatives
                        .iter()
                        .any(|a| a.ple_ssd_offload == Some(true) && a.measured)
                );
            } else {
                assert!(target.full_window(&state).is_some());
            }
            assert!(run.outcome.report.is_some());
        } else {
            assert_eq!(run.outcome.phase, ProbePhase::Failed);
            assert_eq!(run.outcome.detail.as_deref(), Some(OUT_OF_TIME));
        }
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
    }
}
#[tokio::test]
async fn a_probe_write_error_after_rename_rolls_back_before_production_restarts() {
    use quip_types::fault::{Action, Errno, FaultPlan};
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let previous = previous_receipt(&state, &target);
    let candidate = CapacityReceipt::new(
        target.profile.clone(),
        524_288,
        previous.measured_at_ms + 1,
        "candidate",
    );
    let name = crate::capacity::receipt_name(&target.profile);
    let failure = FaultPlan::new()
        .at(
            &format!("settings.write.after_rename/{name}"),
            Action::Error(Errno::Eio),
        )
        .on_hit(1)
        .scoped(state.join("capacity"))
        .install();
    let mut install = request("install-rename", target.clone());
    install.mode = ProbeMode::Install(Box::new(candidate));
    let run = probe_run(
        &state,
        Production {
            expect_on_restore: Some((state.clone(), previous.clone())),
            ..Production::default()
        },
        install,
        &mut Scripted(Measured::Failed("unexpected measurement".into())),
        None,
    )
    .await;
    assert!(failure.hits("settings.write.after_rename") > 0);
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert!(run.production.expect_on_restore.is_none());
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
}

#[tokio::test]
async fn a_failed_rollback_stays_recoverable_and_startup_waits_for_the_writer() {
    use quip_types::fault::{Action, Errno, FaultPlan};
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let previous = previous_receipt(&state, &target);
    let candidate = CapacityReceipt::new(
        target.profile.clone(),
        524_288,
        previous.measured_at_ms + 1,
        "candidate",
    );
    let name = crate::capacity::receipt_name(&target.profile);
    let failure = FaultPlan::new()
        .at(
            &format!("settings.write.before_rename/{name}"),
            Action::Error(Errno::Eio),
        )
        .on_hit(2)
        .scoped(state.join("capacity"))
        .install();
    let mut install = request("install-io", target.clone());
    install.mode = ProbeMode::Install(Box::new(candidate.clone()));
    let run = probe_run(
        &state,
        Production {
            failed_launches: 1,
            ..Production::default()
        },
        install,
        &mut Scripted(Measured::Failed("unexpected measurement".into())),
        None,
    )
    .await;
    assert_eq!(failure.hits("settings.write.before_rename"), 2);
    drop(failure);
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert_eq!(
        run.production.events,
        ["drained", "stop", "launch", "reopen"]
    );
    assert_eq!(current_receipt(&state, &target.profile), Some(candidate));
    let mut saved = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(saved.phase, ProbePhase::Applying);
    let plan = recovery_plan(&saved, None).unwrap();
    let guard = crate::capacity::ReceiptGuard::acquire(&state).unwrap();
    let mut attempts = 0;
    let startup = crate::capacity::probe::recovery::wait_for_writer(|| {
        attempts += 1;
        recover(&state, &mut saved, &plan)
    });
    let writer = async {
        assert_eq!(
            read_probe_run(&state).unwrap().unwrap().phase,
            ProbePhase::Applying
        );
        drop(guard);
    };
    let (finished, ()) = tokio::join!(biased;startup,writer);
    finished.unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    assert_eq!(
        read_probe_run(&state).unwrap().unwrap().phase,
        ProbePhase::Interrupted
    );
}
