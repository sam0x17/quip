use super::LlamaError;
#[cfg(test)]
use crate::capacity::host::{EligibilityOptions, LLAMA_GPU};
use crate::capacity::{
    grouped,
    host::{
        DetectedGpus, GpuChoice, GpuSelection,
        gpu::{GpuFreeMemory, GpuInventory, NvidiaSmi},
        linux::MemInfo,
    },
};
use rustix::process::{Pid, getpgid};
use std::{fs, sync::Arc};

pub(super) const MINIMUM_AVAILABLE_RAM_KIB: u64 = 16 * 1024 * 1024;

/// The first GPU full offload uses, the one the GPU reader watches, read
/// through a [`GpuInventory`].
pub(super) struct NvidiaGpu {
    uuid: String,
    driver: String,
    total_mib: Option<u64>,
    /// A qualified model, rather than one the
    /// [`EligibilityOptions::allow_unqualified_gpu`](crate::capacity::host::EligibilityOptions::allow_unqualified_gpu)
    /// setting accepts. A launch reads it from the selection.
    #[cfg(test)]
    qualified: bool,
    inventory: Arc<dyn GpuInventory>,
}

/// One compute process on the selected GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ComputeApp {
    pub pid: u32,
    /// The process's command name, when it is visible to Quip.
    pub name: Option<String>,
    /// Its GPU memory in MiB, when the driver reports it.
    pub used_mib: Option<u64>,
}

/// Host and GPU facts for one dispatch decision, read without creating a CUDA
/// context.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GpuState {
    pub available_ram_kib: u64,
    /// Free memory on the selected GPU.
    pub free_mib: u64,
    /// The selected GPU's total memory, when the driver reports it.
    pub total_mib: Option<u64>,
    /// Compute processes in the router's process group: its worker.
    pub owned: Vec<ComputeApp>,
    /// Every other compute process on the selected GPU.
    pub foreign: Vec<ComputeApp>,
}

impl GpuState {
    /// The VRAM of the router's worker with this PID, in MiB.
    pub fn worker_mib(&self, pid: u32) -> Option<u64> {
        self.owned
            .iter()
            .find(|app| app.pid == pid)
            .and_then(|app| app.used_mib)
    }
}

impl NvidiaGpu {
    /// The first GPU the engine launches on from `reading`, the inventory a
    /// launch read for its saved choice: the first used GPU of
    /// [`GpuRequirements::select_all`](crate::capacity::host::GpuRequirements::select_all),
    /// which is the GPU eligibility checks. The router loads on every used
    /// GPU of the reading, which the launch's capacity receipt was keyed
    /// by. Later readings of this GPU's state use the system's
    /// `nvidia-smi`.
    pub(super) fn launched_on(reading: &DetectedGpus) -> Result<Self, LlamaError> {
        Self::launched_from(
            Arc::new(NvidiaSmi::system()),
            &reading.selection,
            &reading.choice,
        )
    }

    /// The first GPU the engine launches on in `inventory` with `options`
    /// and `choice`, read now. The selection reads the best-effort details,
    /// so a GPU in MIG mode or a Prohibited compute mode is never chosen;
    /// when they cannot be read it ignores them, as the check does with its
    /// notice that says so, and the first used GPU is then the legacy pick
    /// whenever `choice` includes it.
    #[cfg(test)]
    pub(super) fn select_from(
        inventory: Arc<dyn GpuInventory>,
        options: EligibilityOptions,
        choice: &GpuChoice,
    ) -> Result<Self, LlamaError> {
        let devices = inventory
            .devices()
            .map_err(|_| LlamaError::GpuUnavailable)?;
        let details = inventory.details().ok();
        let selection = LLAMA_GPU.select_all(&devices, details.as_deref(), options, choice);
        Self::launched_from(inventory, &selection, choice)
    }

    /// The first used GPU of `selection`, sorted for `choice`, whose state
    /// later readings take from `inventory`.
    fn launched_from(
        inventory: Arc<dyn GpuInventory>,
        selection: &GpuSelection,
        choice: &GpuChoice,
    ) -> Result<Self, LlamaError> {
        let Some(first) = selection.launched().first() else {
            return Err(selection.unusable_choice(choice).map_or(
                LlamaError::GpuUnavailable,
                LlamaError::ChosenGpusUnavailable,
            ));
        };
        let device = &first.device;
        Ok(Self {
            uuid: device.uuid.clone(),
            driver: device.driver.clone().ok_or(LlamaError::GpuUnavailable)?,
            total_mib: device.memory_total_mib,
            #[cfg(test)]
            qualified: !first.unqualified,
            inventory,
        })
    }

    #[cfg(test)]
    pub(super) fn qualified(&self) -> bool {
        self.qualified
    }

    #[cfg(test)]
    pub(super) fn uuid(&self) -> &str {
        &self.uuid
    }

    pub(super) fn driver(&self) -> &str {
        &self.driver
    }

    /// The UUIDs of every GPU the driver lists now, from the same query as
    /// the free memory [`Self::state`] reads.
    pub(super) fn listed(&self) -> Result<Vec<String>, String> {
        let rows = self
            .inventory
            .free_memory()
            .map_err(|_| String::from("could not list the NVIDIA GPUs"))?;
        Ok(rows.into_iter().map(|row| row.uuid).collect())
    }

    /// Available system memory, free GPU memory and the compute processes on
    /// the selected GPU, split by whether they belong to the router's process
    /// group. Any unreadable fact fails the whole reading.
    pub(super) fn state(&self, router_pid: u32) -> Result<GpuState, String> {
        let query_failed = || String::from("could not verify NVIDIA GPU admission");
        let memory = fs::read_to_string("/proc/meminfo").map_err(|_| query_failed())?;
        let available_ram_kib = available_ram_kib(&memory).ok_or_else(query_failed)?;
        let free_mib = free_mib(
            &self.inventory.free_memory().map_err(|_| query_failed())?,
            &self.uuid,
        )
        .ok_or_else(query_failed)?;
        let applications = self.inventory.compute_apps().map_err(|_| query_failed())?;
        let group = i32::try_from(router_pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(query_failed)?;
        let (mut owned, mut foreign) = (Vec::new(), Vec::new());
        for app in applications
            .into_iter()
            .filter(|app| app.gpu_uuid == self.uuid)
        {
            let (pid, used_mib) = (app.pid, app.used_mib);
            // An unobservable pid is conservatively treated as a foreign job.
            let ours = i32::try_from(pid)
                .ok()
                .and_then(Pid::from_raw)
                .is_some_and(|pid| getpgid(Some(pid)).ok() == Some(group));
            if ours {
                owned.push(ComputeApp {
                    pid,
                    name: None,
                    used_mib,
                });
            } else {
                foreign.push(ComputeApp {
                    pid,
                    name: process_name(pid),
                    used_mib,
                });
            }
        }
        Ok(GpuState {
            available_ram_kib,
            free_mib,
            total_mib: self.total_mib,
            owned,
            foreign,
        })
    }
}

/// What the host allows a dispatch to do now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Admission {
    Admit,
    /// Wait and look again; the message says what Quip waits for.
    Wait(String),
    /// A condition Quip does not wait out before the dispatch first waits,
    /// and waits out after.
    Refuse(String),
    /// A condition no wait can change.
    Block(String),
}

/// The free GPU memory a load needs: the worker's expected VRAM plus the
/// reserve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LoadNeed {
    pub context_tokens: u32,
    pub mib: u64,
    pub source: NeedSource,
}

/// Where a load's need comes from, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NeedSource {
    /// The worker VRAM of the last full load of this preset and context.
    Measured,
    /// The planning estimate of the worker's VRAM at full offload for this
    /// model and backend build, with the reserve and the creep allowance.
    Estimated,
    /// Only the weights, the projector, a fixed overhead and the reserve: a
    /// lower bound that leaves out the KV cache, for a build without an
    /// estimate.
    LowerBound,
}

/// At most this many foreign compute processes are named in a message.
const LISTED_PROCESSES: usize = 4;

/// Decide a dispatch from one reading. `need` is set only when the dispatch
/// must load the model first. Quip never competes with another compute job,
/// and never starts a load the free GPU memory cannot hold.
pub(super) fn admission(state: &GpuState, need: Option<LoadNeed>) -> Admission {
    if state.available_ram_kib < MINIMUM_AVAILABLE_RAM_KIB {
        return Admission::Refuse("llama.cpp needs 16 GiB of available system memory".into());
    }
    let short = need.filter(|need| state.free_mib < need.mib);
    // An estimate above the GPU's total memory never fits, so waiting would
    // never end. A measured need fit before.
    if let Some((need, total)) = short
        .filter(|need| need.source == NeedSource::Estimated)
        .zip(state.total_mib)
        .filter(|(need, total)| need.mib > *total)
    {
        return Admission::Block(format!(
            "the {}-token context needs an estimated {} MiB of free GPU memory, more than the \
             GPU's {} MiB in total; lower context_tokens",
            grouped(u64::from(need.context_tokens)),
            grouped(need.mib),
            grouped(total)
        ));
    }
    if state.foreign.is_empty() && short.is_none() {
        return Admission::Admit;
    }
    let mut message = match short {
        Some(need) if need.source == NeedSource::LowerBound => format!(
            "GPU has {} MiB free; the weights and projector need at least {} MiB before the \
             {}-token context.",
            grouped(state.free_mib),
            grouped(need.mib),
            grouped(u64::from(need.context_tokens))
        ),
        Some(need) => format!(
            "GPU has {} MiB free; the {}-token context needs {}{} MiB.",
            grouped(state.free_mib),
            grouped(u64::from(need.context_tokens)),
            if need.source == NeedSource::Estimated {
                "an estimated "
            } else {
                ""
            },
            grouped(need.mib)
        ),
        None => String::from("Another compute job is using the GPU."),
    };
    if state.foreign.is_empty() {
        let releasing: u64 = state.owned.iter().filter_map(|app| app.used_mib).sum();
        if state.owned.is_empty() && short.is_some_and(|need| need.source == NeedSource::Estimated)
        {
            // Nothing Quip can see holds the memory: a display may release
            // it, or the estimate does not fit this GPU at all.
            message.push_str(
                " No compute process uses the GPU. Unless a display or other non-compute use \
                 releases memory, the context does not fit this GPU; lower context_tokens.",
            );
        } else if state.owned.is_empty() {
            message.push_str(
                " No compute process accounts for the memory in use: it is non-compute GPU \
                 memory use (display or graphics).",
            );
        } else {
            message.push_str(&format!(
                " The previous llama.cpp worker still holds {} MiB.",
                grouped(releasing)
            ));
        }
    }
    for app in state.foreign.iter().take(LISTED_PROCESSES) {
        message.push_str(&format!(" Process {}", app.pid));
        if let Some(name) = &app.name {
            message.push_str(&format!(" ({name})"));
        }
        match app.used_mib {
            Some(used) => message.push_str(&format!(" uses {} MiB.", grouped(used))),
            None => message.push_str(" is using the GPU."),
        }
    }
    if state.foreign.len() > LISTED_PROCESSES {
        message.push_str(&format!(
            " {} more compute processes are using the GPU.",
            state.foreign.len() - LISTED_PROCESSES
        ));
    }
    Admission::Wait(message)
}

/// A process's command name from `/proc`, with anything but printable ASCII
/// replaced. Processes in other PID namespaces have none.
fn process_name(pid: u32) -> Option<String> {
    let name = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name: String = name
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

/// The selected GPU's free memory, when the driver reports it.
fn free_mib(rows: &[GpuFreeMemory], uuid: &str) -> Option<u64> {
    rows.iter()
        .find_map(|row| (row.uuid == uuid).then_some(row.free_mib).flatten())
}

/// `MemAvailable` in KiB.
fn available_ram_kib(meminfo: &str) -> Option<u64> {
    MemInfo::parse(meminfo).available_kib
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::host::gpu::{
        self as inventory,
        tests::{FakeGpus, device},
    };

    const SELECTED: &str = "GPU-00000001-2345-6789-abcd-ef0123456789";
    const OTHER: &str = "GPU-00000002-2345-6789-abcd-ef0123456789";

    // The row-level views the tests below were written against, composed
    // from the inventory parsers and the filters `select` and `state` use.

    fn compute_apps(rows: &str, selected: &str) -> Option<Vec<(u32, Option<u64>)>> {
        let apps = inventory::parse_compute_apps(rows)?;
        Some(
            apps.into_iter()
                .filter(|app| app.gpu_uuid == selected)
                .map(|app| (app.pid, app.used_mib))
                .collect(),
        )
    }

    fn qualified_device(row: &str) -> Option<(&str, &str)> {
        let device = inventory::parse_device_row(row)?;
        let fields: Vec<&str> = row.split(',').map(str::trim).collect();
        LLAMA_GPU.qualifies(&device).then(|| (fields[0], fields[4]))
    }

    fn free_memory_mib(rows: &str, uuid: &str) -> Option<u64> {
        free_mib(&inventory::parse_free_memory(rows), uuid)
    }

    #[test]
    fn select_takes_the_lowest_qualified_gpu_from_the_inventory() {
        let gpus = FakeGpus {
            devices: vec![
                device(OTHER, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07"),
                device(
                    "GPU-00000000-2345-6789-abcd-ef0123456789",
                    "NVIDIA GeForce RTX 3080",
                    "8.6",
                    10_240,
                    "560.35.03",
                ),
                device(
                    SELECTED,
                    "NVIDIA GeForce RTX 4090",
                    "8.9",
                    24_564,
                    "580.95.05",
                ),
            ],
            ..FakeGpus::default()
        };
        let gpu = NvidiaGpu::select_from(
            Arc::new(gpus),
            EligibilityOptions::default(),
            &GpuChoice::All,
        )
        .unwrap();
        assert_eq!((gpu.uuid(), gpu.driver()), (SELECTED, "580.95.05"));
        assert!(gpu.qualified());
        let ada = FakeGpus {
            devices: vec![device(
                OTHER,
                "NVIDIA RTX 6000 Ada Generation",
                "8.9",
                49_140,
                "595.91.07",
            )],
            ..FakeGpus::default()
        };
        let ada = Arc::new(ada);
        assert!(matches!(
            NvidiaGpu::select_from(ada.clone(), EligibilityOptions::default(), &GpuChoice::All),
            Err(LlamaError::GpuUnavailable)
        ));
        let allowed = EligibilityOptions {
            allow_unqualified_gpu: true,
        };
        let gpu = NvidiaGpu::select_from(ada, allowed, &GpuChoice::All).unwrap();
        assert_eq!(gpu.uuid(), OTHER);
        assert!(!gpu.qualified());
        let none = FakeGpus {
            devices: vec![device(
                OTHER,
                "NVIDIA GeForce RTX 3080",
                "8.6",
                10_240,
                "560.35.03",
            )],
            ..FakeGpus::default()
        };
        assert!(matches!(
            NvidiaGpu::select_from(
                Arc::new(none),
                EligibilityOptions::default(),
                &GpuChoice::All
            ),
            Err(LlamaError::GpuUnavailable)
        ));
        let failing = FakeGpus {
            devices_error: Some(std::io::ErrorKind::TimedOut),
            ..FakeGpus::default()
        };
        assert!(matches!(
            NvidiaGpu::select_from(
                Arc::new(failing),
                EligibilityOptions::default(),
                &GpuChoice::All
            ),
            Err(LlamaError::GpuUnavailable)
        ));
    }

    #[test]
    fn eligibility_checks_the_gpu_the_engine_selects_with_either_option() {
        use crate::capacity::host::{Eligibility, HostFacts, LinuxFacts, PlatformFacts};
        const RTX_4090: &str = "NVIDIA GeForce RTX 4090";
        const ADA: &str = "NVIDIA RTX 6000 Ada Generation";
        let host = HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(LinuxFacts {
                memory_total_kib: Some(65_520_244),
                ..LinuxFacts::default()
            }),
        };
        let ada = |uuid| device(uuid, ADA, "8.9", 49_140, "595.91.07");
        let rtx_4090 = |uuid, driver| device(uuid, RTX_4090, "8.9", 24_564, driver);
        // Each inventory with the GPU selected without and with unqualified
        // GPUs allowed.
        let cases = [
            // An unqualified GPU that meets every required field.
            (vec![ada(SELECTED)], [None, Some(SELECTED)]),
            // A qualified GPU wins over an unqualified one with a lower UUID.
            (
                vec![ada(SELECTED), rtx_4090(OTHER, "595.91.07")],
                [Some(OTHER), Some(OTHER)],
            ),
            // A qualified model with too old a driver is never selected.
            (
                vec![rtx_4090(SELECTED, "560.35.03"), ada(OTHER)],
                [None, Some(OTHER)],
            ),
            (
                vec![
                    rtx_4090(OTHER, "595.91.07"),
                    rtx_4090(SELECTED, "595.91.07"),
                ],
                [Some(SELECTED), Some(SELECTED)],
            ),
            (
                vec![device(
                    SELECTED,
                    "NVIDIA GeForce RTX 3080",
                    "8.6",
                    10_240,
                    "560.35.03",
                )],
                [None, None],
            ),
        ];
        for (devices, expected) in cases {
            for (allow_unqualified_gpu, expected) in [false, true].into_iter().zip(expected) {
                let options = EligibilityOptions {
                    allow_unqualified_gpu,
                };
                let inventory = || FakeGpus {
                    devices: devices.clone(),
                    details: Some(Vec::new()),
                    ..FakeGpus::default()
                };
                let checked = Eligibility::llama(&host, &inventory(), options, &GpuChoice::All)
                    .gpu
                    .map(|gpu| gpu.device.uuid);
                let launched =
                    NvidiaGpu::select_from(Arc::new(inventory()), options, &GpuChoice::All)
                        .ok()
                        .map(|gpu| gpu.uuid);
                assert_eq!(checked, launched, "{devices:?} {options:?}");
                assert_eq!(launched.as_deref(), expected, "{devices:?} {options:?}");
            }
        }
    }

    #[test]
    fn the_engine_and_the_check_agree_on_the_first_used_gpu_when_the_legacy_one_runs_mig() {
        use crate::capacity::host::{
            Eligibility, GpuChoice, HostFacts, LinuxFacts, PlatformFacts, gpu::tests::details,
        };
        use inventory::ComputeMode;
        let rtx_4090 = |uuid| device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
        // The legacy pick is in MIG mode, which only the best-effort details
        // show. The engine reads them, as the check does, so both use the
        // other GPU, the first used one.
        let inventory = || FakeGpus {
            devices: vec![rtx_4090(OTHER), rtx_4090(SELECTED)],
            details: Some(vec![
                details(SELECTED, ComputeMode::Default, Some(true), false),
                details(OTHER, ComputeMode::Default, None, false),
            ]),
            ..FakeGpus::default()
        };
        let options = EligibilityOptions::default();
        let gpu = NvidiaGpu::select_from(Arc::new(inventory()), options, &GpuChoice::All).unwrap();
        assert_eq!(gpu.uuid(), OTHER);
        let host = HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(LinuxFacts {
                memory_total_kib: Some(65_520_244),
                ..LinuxFacts::default()
            }),
        };
        let checked = Eligibility::llama(&host, &inventory(), options, &GpuChoice::All);
        assert_eq!(checked.gpu.as_ref().unwrap().device.uuid, OTHER);
        let selection = checked.gpus.unwrap();
        assert_eq!(selection.legacy.as_deref(), Some(SELECTED));
        assert_eq!(selection.used[0].device.uuid, OTHER);
        assert_eq!(selection.launched()[0].device.uuid, gpu.uuid());
        // Without the details the engine falls back to today's pick.
        let unread = || FakeGpus {
            details: None,
            ..inventory()
        };
        let gpu = NvidiaGpu::select_from(Arc::new(unread()), options, &GpuChoice::All).unwrap();
        assert_eq!(gpu.uuid(), SELECTED);
    }

    /// The engine's first GPU, which its GPU reader watches, is the first
    /// used GPU of the reading its launch took, without reading the
    /// inventory again, so it loads where the launch's receipt was keyed; a
    /// choice none of whose GPUs it can use is refused with the reason for
    /// each.
    #[test]
    fn the_engine_launches_on_a_chosen_gpu_and_refuses_a_choice_it_cannot_use() {
        use crate::capacity::host::{
            GpuChoice,
            gpu::{GpuDetails, tests::indexed},
        };
        const GONE: &str = "GPU-ffffffff-0000-0000-0000-000000000000";
        let rtx_4090 = |uuid| device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
        let options = EligibilityOptions::default();
        let read = |inventory: &FakeGpus, choice: &GpuChoice| {
            let devices = inventory.devices().unwrap();
            let details = inventory.details().ok();
            DetectedGpus {
                selection: LLAMA_GPU.select_all(&devices, details.as_deref(), options, choice),
                devices,
                details,
                choice: choice.clone(),
            }
        };
        let inventory = FakeGpus {
            devices: vec![rtx_4090(OTHER), rtx_4090(SELECTED)],
            details: Some(vec![indexed(SELECTED, 0), indexed(OTHER, 1)]),
            ..FakeGpus::default()
        };
        let all = NvidiaGpu::launched_on(&read(&inventory, &GpuChoice::All)).unwrap();
        assert_eq!(all.uuid(), SELECTED);
        // A choice without the legacy pick launches on the GPU it names.
        let other = GpuChoice::listed([OTHER.to_owned()]);
        let gpu = NvidiaGpu::launched_on(&read(&inventory, &other)).unwrap();
        assert_eq!(gpu.uuid(), OTHER);
        // Reading the same inventory now selects the same GPU.
        let now = NvidiaGpu::select_from(Arc::new(inventory), options, &other).unwrap();
        assert_eq!(now.uuid(), OTHER);

        // A chosen GPU in MIG mode and one the driver no longer lists are
        // refused by name.
        let mig = FakeGpus {
            devices: vec![rtx_4090(OTHER), rtx_4090(SELECTED)],
            details: Some(vec![
                indexed(SELECTED, 0),
                GpuDetails {
                    mig_enabled: Some(true),
                    ..indexed(OTHER, 1)
                },
            ]),
            ..FakeGpus::default()
        };
        let gone = GpuChoice::listed([OTHER.to_owned(), GONE.to_owned()]);
        match NvidiaGpu::launched_on(&read(&mig, &gone)) {
            Err(error @ LlamaError::ChosenGpusUnavailable(_)) => assert_eq!(
                error.to_string(),
                "none of the GPUs in capacity.gpus can run managed llama.cpp: GPU 1 \
                 (GPU-00000002…): MIG enabled; GPU-ffffffff… is not listed by the NVIDIA driver"
            ),
            other => panic!("unexpected {:?}", other.map(|gpu| gpu.uuid)),
        }
        // Every GPU of a host none of whose GPUs can run is today's error.
        let none = FakeGpus {
            devices: vec![device(
                OTHER,
                "NVIDIA GeForce RTX 3080",
                "8.6",
                10_240,
                "560.35.03",
            )],
            ..FakeGpus::default()
        };
        assert!(matches!(
            NvidiaGpu::launched_on(&read(&none, &GpuChoice::All)),
            Err(LlamaError::GpuUnavailable)
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn state_splits_the_selected_gpus_processes_by_the_router_group() {
        use inventory::GpuComputeApp;
        let group = u32::try_from(
            rustix::process::getpgid(None)
                .unwrap()
                .as_raw_nonzero()
                .get(),
        )
        .unwrap();
        let ours = std::process::id();
        let gpus = FakeGpus {
            devices: vec![device(
                SELECTED,
                "NVIDIA GeForce RTX 4090",
                "8.9",
                24_564,
                "595.91.07",
            )],
            free: vec![
                GpuFreeMemory {
                    uuid: OTHER.into(),
                    free_mib: Some(20_000),
                },
                GpuFreeMemory {
                    uuid: SELECTED.into(),
                    free_mib: Some(1_104),
                },
            ],
            apps: vec![
                GpuComputeApp {
                    gpu_uuid: SELECTED.into(),
                    pid: ours,
                    used_mib: Some(22_944),
                },
                GpuComputeApp {
                    gpu_uuid: SELECTED.into(),
                    pid: u32::MAX,
                    used_mib: None,
                },
                GpuComputeApp {
                    gpu_uuid: OTHER.into(),
                    pid: 1,
                    used_mib: Some(900),
                },
            ],
            ..FakeGpus::default()
        };
        let gpu = NvidiaGpu::select_from(
            Arc::new(gpus),
            EligibilityOptions::default(),
            &GpuChoice::All,
        )
        .unwrap();
        let state = gpu.state(group).unwrap();
        assert_eq!(state.free_mib, 1_104);
        assert_eq!(state.worker_mib(ours), Some(22_944));
        assert_eq!(
            state.foreign,
            [ComputeApp {
                pid: u32::MAX,
                name: None,
                used_mib: None,
            }]
        );
        // Unreported free memory fails the whole reading.
        let unreported = FakeGpus {
            devices: vec![device(
                SELECTED,
                "NVIDIA GeForce RTX 4090",
                "8.9",
                24_564,
                "595.91.07",
            )],
            free: vec![GpuFreeMemory {
                uuid: SELECTED.into(),
                free_mib: None,
            }],
            ..FakeGpus::default()
        };
        let gpu = NvidiaGpu::select_from(
            Arc::new(unreported),
            EligibilityOptions::default(),
            &GpuChoice::All,
        )
        .unwrap();
        assert_eq!(
            gpu.state(group).unwrap_err(),
            "could not verify NVIDIA GPU admission"
        );
    }

    #[test]
    fn compute_processes_are_read_for_the_selected_device_with_their_memory() {
        let rows = format!("{OTHER}, 222, 900\n{SELECTED}, 333, 22944\n{SELECTED}, 444, [N/A]\n");
        assert_eq!(
            compute_apps(&rows, SELECTED),
            Some(vec![(333, Some(22_944)), (444, None)])
        );
        assert_eq!(compute_apps("", SELECTED), Some(Vec::new()));
    }

    #[test]
    fn unparseable_gpu_process_status_fails_closed() {
        for row in [
            "Failed to query",
            "N/A, 123, 5",
            "GPU-, 123, 5",
            &format!("{SELECTED}, -1, 5"),
            &format!("{SELECTED}, 0, 5"),
            &format!("{SELECTED}, 123"),
            &format!("{SELECTED}, 123, 5, 6"),
            &format!("{SELECTED}, 123, lots"),
        ] {
            assert_eq!(compute_apps(row, SELECTED), None, "{row}");
        }
    }

    #[test]
    fn selects_only_the_supported_cuda_profile() {
        let valid = format!("{SELECTED}, NVIDIA GeForce RTX 4090, 8.9, 24564, 595.91.07");
        assert_eq!(qualified_device(&valid), Some((SELECTED, "595.91.07")));
        for invalid in [
            valid.replace("RTX 4090", "RTX 4090 Laptop GPU"),
            valid.replace("24564", "23999"),
            valid.replace("8.9", "9.0"),
            valid.replace("595.91.07", "570.124.05"),
            valid.replace("595.91.07", "N/A"),
        ] {
            assert_eq!(qualified_device(&invalid), None, "{invalid}");
        }
    }

    #[test]
    fn free_memory_is_read_for_the_selected_device_only() {
        let rows = "GPU-other, 20000\nGPU-selected, 1162\n";
        assert_eq!(free_memory_mib(rows, "GPU-selected"), Some(1162));
        assert_eq!(free_memory_mib(rows, "GPU-missing"), None);
        assert_eq!(free_memory_mib("GPU-selected, [N/A]", "GPU-selected"), None);
    }

    fn app(pid: u32, name: Option<&str>, used_mib: Option<u64>) -> ComputeApp {
        ComputeApp {
            pid,
            name: name.map(str::to_owned),
            used_mib,
        }
    }

    fn reading(free_mib: u64, foreign: Vec<ComputeApp>) -> GpuState {
        GpuState {
            available_ram_kib: MINIMUM_AVAILABLE_RAM_KIB,
            free_mib,
            total_mib: Some(24_564),
            owned: Vec::new(),
            foreign,
        }
    }

    const NEED: LoadNeed = LoadNeed {
        context_tokens: 184_320,
        mib: 23_968,
        source: NeedSource::Measured,
    };

    #[test]
    fn a_load_waits_for_the_free_memory_it_needs() {
        assert_eq!(
            admission(&reading(23_968, vec![]), Some(NEED)),
            Admission::Admit
        );
        // A loaded model needs no free memory.
        assert_eq!(admission(&reading(1_122, vec![]), None), Admission::Admit);
        assert_eq!(
            admission(&reading(21_300, vec![]), Some(NEED)),
            Admission::Wait(
                "GPU has 21,300 MiB free; the 184,320-token context needs 23,968 MiB. No compute \
                 process accounts for the memory in use: it is non-compute GPU memory use \
                 (display or graphics)."
                    .into()
            )
        );
        // Without a measured load the planning estimate sizes the need.
        let estimated = LoadNeed {
            mib: 24_000,
            source: NeedSource::Estimated,
            ..NEED
        };
        assert_eq!(
            admission(&reading(24_000, vec![]), Some(estimated)),
            Admission::Admit
        );
        assert_eq!(
            admission(&reading(21_300, vec![]), Some(estimated)),
            Admission::Wait(
                "GPU has 21,300 MiB free; the 184,320-token context needs an estimated 24,000 \
                 MiB. No compute process uses the GPU. Unless a display or other non-compute \
                 use releases memory, the context does not fit this GPU; lower context_tokens."
                    .into()
            )
        );
        // An estimate above the GPU's total memory never fits.
        let oversized = LoadNeed {
            context_tokens: 262_144,
            mib: 25_765,
            ..estimated
        };
        let blocked = Admission::Block(
            "the 262,144-token context needs an estimated 25,765 MiB of free GPU memory, more \
             than the GPU's 24,564 MiB in total; lower context_tokens"
                .into(),
        );
        assert_eq!(
            admission(&reading(24_066, vec![]), Some(oversized)),
            blocked
        );
        let python = app(48_213, Some("python3"), Some(2_600));
        assert_eq!(
            admission(&reading(21_466, vec![python]), Some(oversized)),
            blocked
        );
        // A measured need fit before, and an unknown total blocks nothing.
        let unknown = GpuState {
            total_mib: None,
            ..reading(24_066, vec![])
        };
        assert!(matches!(
            admission(&unknown, Some(oversized)),
            Admission::Wait(_)
        ));
        assert!(matches!(
            admission(
                &reading(24_066, vec![]),
                Some(LoadNeed {
                    source: NeedSource::Measured,
                    ..oversized
                })
            ),
            Admission::Wait(_)
        ));
        // A build without an estimate needs only a lower bound.
        let weights = LoadNeed {
            mib: 18_757,
            source: NeedSource::LowerBound,
            ..NEED
        };
        assert_eq!(
            admission(&reading(18_756, vec![]), Some(weights)),
            Admission::Wait(
                "GPU has 18,756 MiB free; the weights and projector need at least 18,757 MiB \
                 before the 184,320-token context. No compute process accounts for the memory \
                 in use: it is non-compute GPU memory use (display or graphics)."
                    .into()
            )
        );
        let mut exiting = reading(1_200, vec![]);
        exiting.owned = vec![app(7, None, Some(22_900))];
        assert_eq!(
            admission(&exiting, Some(NEED)),
            Admission::Wait(
                "GPU has 1,200 MiB free; the 184,320-token context needs 23,968 MiB. The previous \
                 llama.cpp worker still holds 22,900 MiB."
                    .into()
            )
        );
    }

    #[test]
    fn another_compute_job_is_waited_out_and_named() {
        let python = app(48_213, Some("python3"), Some(2_600));
        assert_eq!(
            admission(&reading(21_300, vec![python.clone()]), Some(NEED)),
            Admission::Wait(
                "GPU has 21,300 MiB free; the 184,320-token context needs 23,968 MiB. Process \
                 48213 (python3) uses 2,600 MiB."
                    .into()
            )
        );
        // Even a loaded model does not compete with it.
        assert_eq!(
            admission(&reading(20_000, vec![python, app(51, None, None)]), None),
            Admission::Wait(
                "Another compute job is using the GPU. Process 48213 (python3) uses 2,600 MiB. \
                 Process 51 is using the GPU."
                    .into()
            )
        );
        let many = (1..=6).map(|pid| app(pid, None, Some(10))).collect();
        let Admission::Wait(message) = admission(&reading(20_000, many), None) else {
            panic!("six compute jobs must wait");
        };
        assert!(message.contains("Process 4 uses 10 MiB."), "{message}");
        assert!(!message.contains("Process 5"), "{message}");
        assert!(
            message.ends_with(" 2 more compute processes are using the GPU."),
            "{message}"
        );
    }

    #[test]
    fn low_system_memory_is_refused_rather_than_waited_out() {
        let mut low = reading(24_000, vec![]);
        low.available_ram_kib = MINIMUM_AVAILABLE_RAM_KIB - 1;
        let refused = Admission::Refuse("llama.cpp needs 16 GiB of available system memory".into());
        assert_eq!(admission(&low, Some(NEED)), refused);
        assert_eq!(admission(&low, None), refused);
    }

    #[test]
    fn admission_reads_available_memory_in_kibibytes() {
        assert_eq!(
            available_ram_kib("MemTotal: 2561234 kB\nMemAvailable:   2097152 kB\n"),
            Some(2_097_152)
        );
        assert_eq!(available_ram_kib("MemAvailable: 3 GB"), None);
        assert_eq!(available_ram_kib("MemFree: 2 kB"), None);
    }
}
