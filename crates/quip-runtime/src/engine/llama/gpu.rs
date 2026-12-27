use super::LlamaError;
#[cfg(test)]
use crate::capacity::host::{EligibilityOptions, LLAMA_GPU};
use crate::capacity::{
    HostFact, grouped,
    host::{
        DetectedGpus, GpuChoice, GpuSelection,
        eligibility::and_list,
        gpu::{GpuComputeApp, GpuFreeMemory, GpuInventory, NvidiaSmi},
        linux::MemInfo,
    },
};
use rustix::process::Pid;
use std::{collections::BTreeSet, fs, sync::Arc};

pub(super) const MINIMUM_AVAILABLE_RAM_KIB: u64 = 16 * 1024 * 1024;

/// One GPU of a launch, as the engine reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WatchedGpu {
    uuid: String,
    /// The index `nvidia-smi` shows, when the detail query read it.
    index: Option<u32>,
    total_mib: Option<u64>,
    limit_mib: Option<u64>,
}

/// Every GPU full offload uses, in CUDA order, read through a
/// [`GpuInventory`].
pub(super) struct NvidiaGpu {
    gpus: Vec<WatchedGpu>,
    driver: String,
    /// The first GPU is a qualified model, rather than one the
    /// [`EligibilityOptions::allow_unqualified_gpu`](crate::capacity::host::EligibilityOptions::allow_unqualified_gpu)
    /// setting accepts. A launch reads it from the selection.
    #[cfg(test)]
    qualified: bool,
    inventory: Arc<dyn GpuInventory>,
}

/// One compute process on a GPU of the launch.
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
    /// Every GPU of the launch, in CUDA order: one, or each GPU the model is
    /// split across.
    pub devices: Vec<DeviceState>,
}

/// One GPU of a launch in a [`GpuState`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DeviceState {
    pub uuid: String,
    /// The index `nvidia-smi` shows, when known.
    pub index: Option<u32>,
    /// The driver no longer lists the GPU, as after it fell off the bus;
    /// nothing else about it was read. Only a split reads this: on one GPU
    /// the whole reading fails.
    pub unlisted: bool,
    pub free_mib: u64,
    /// The GPU's total memory, when the driver reports it.
    pub total_mib: Option<u64>,
    /// The worker budget on this card. Free memory is always physical.
    pub limit_mib: Option<u64>,
    /// Compute processes in the router's process group: its worker.
    pub owned: Vec<ComputeApp>,
    /// Every other compute process on the GPU.
    pub foreign: Vec<ComputeApp>,
}

impl DeviceState {
    /// Such as `GPU 1 (GPU-f3a81c52…)`, how a message first names the GPU.
    pub fn label(&self) -> String {
        HostFact::gpu_label(self.index, &self.uuid)
    }

    /// Such as `GPU 1`, how a message names the GPU after its label.
    pub fn short_label(&self) -> String {
        HostFact::gpu_short_label(self.index, &self.uuid)
    }

    fn held_mib(&self) -> Result<u64, String> {
        self.owned
            .iter()
            .try_fold(0_u64, |total, app| total.checked_add(app.used_mib?))
            .ok_or_else(|| {
                format!(
                    "Could not verify Quip's GPU memory use on {}.",
                    self.label()
                )
            })
    }

    fn check_fit(&self, required: u64, limit: u64) -> Result<(), String> {
        if required > limit {
            return Err(format!(
                "{} needs {} MiB for Quip. Its limit is {} MiB. Raise the limit in /settings or choose a smaller model.",
                self.label(),
                grouped(required),
                grouped(limit)
            ));
        }
        Ok(())
    }

    /// The VRAM of the router's worker with this PID on this GPU, in MiB.
    pub fn worker_mib(&self, pid: u32) -> Option<u64> {
        let mut rows = self.owned.iter().filter(|app| app.pid == pid);
        let used = rows.next()?.used_mib?;
        if self.limit_mib.is_some() && (used == 0 || rows.next().is_some()) {
            return None;
        }
        Some(used)
    }
}

impl GpuState {
    pub(super) fn limited(&self) -> bool {
        self.devices.iter().any(|gpu| gpu.limit_mib.is_some())
    }

    /// A forecast includes the physical reserve, which is not charged
    /// against Quip's limit. A forecast that only fits after the previous
    /// worker exits can wait. Check every card for a permanent refusal
    /// before reporting any such wait.
    pub(super) fn load_limit_wait(
        &self,
        load: &[u64],
        reserve: u64,
    ) -> Result<Option<String>, String> {
        let unknown = || "Could not verify the worker against the GPU memory limits.".to_owned();
        if load.len() != self.devices.len() {
            return Err(unknown());
        }
        let mut wait = None;
        for (gpu, need) in self.devices.iter().zip(load) {
            if gpu.unlisted {
                continue;
            }
            if let Some(total) = gpu.total_mib
                && *need > total
            {
                return Err(format!(
                    "{} needs {} MiB including the reserve, but has only {} MiB in total. Choose a smaller context or another GPU.",
                    gpu.label(),
                    grouped(*need),
                    grouped(total)
                ));
            }
            let Some(limit) = gpu.limit_mib else { continue };
            let required = need.checked_sub(reserve).ok_or_else(unknown)?;
            gpu.check_fit(required, limit)?;
            let held = gpu.held_mib()?;
            if held.checked_add(required).ok_or_else(unknown)? > limit && wait.is_none() {
                wait = Some(format!(
                    "Waiting for Quip to release GPU memory on {}. It still holds {} MiB and the new worker needs {} MiB within a {} MiB limit.",
                    gpu.label(),
                    grouped(held),
                    grouped(required),
                    grouped(limit)
                ));
            }
        }
        Ok(wait)
    }

    /// A positive total for the process group alone does not identify
    /// the loaded worker. Require its own measurement on each capped GPU
    /// and keep the physical reserve on every GPU in the layout.
    pub(super) fn check_resident_limits(&self, pid: u32, reserve: u64) -> Result<(), String> {
        for gpu in &self.devices {
            if gpu.unlisted {
                return Err(format!("{} is no longer listed.", gpu.label()));
            }
            if let Some(limit) = gpu.limit_mib {
                gpu.check_fit(gpu.held_mib()?, limit)?;
                if gpu.worker_mib(pid).is_none() {
                    return Err(format!(
                        "Could not verify the worker's GPU memory use on {}.",
                        gpu.label()
                    ));
                }
            }
            if gpu.free_mib < reserve {
                return Err(format!(
                    "The worker needs {} MiB free on each GPU after loading. Only {} MiB remain on {}.",
                    grouped(reserve),
                    grouped(gpu.free_mib),
                    gpu.label()
                ));
            }
        }
        Ok(())
    }

    /// The VRAM of the router's worker with this PID on each GPU, in MiB
    /// and CUDA order, when the driver reports it on every one.
    pub fn worker_mib(&self, pid: u32) -> Option<Vec<u64>> {
        self.devices
            .iter()
            .map(|device| device.worker_mib(pid))
            .collect()
    }

    /// The other compute processes on every GPU, by CUDA index and PID.
    pub fn foreign(&self) -> BTreeSet<(usize, u32)> {
        self.devices
            .iter()
            .enumerate()
            .flat_map(|(index, device)| device.foreign.iter().map(move |app| (index, app.pid)))
            .collect()
    }

    /// Another compute process uses a GPU of the launch.
    pub fn busy(&self) -> bool {
        self.devices.iter().any(|device| !device.foreign.is_empty())
    }
}

impl NvidiaGpu {
    /// The GPUs the engine launches on from `reading`, the inventory a
    /// launch read for its saved choice: every used GPU of
    /// [`GpuRequirements::select_all`](crate::capacity::host::GpuRequirements::select_all),
    /// in CUDA order, the first of which is the GPU eligibility checks. The
    /// launch's capacity receipt was keyed by them. Later readings of their
    /// state use the system's `nvidia-smi`.
    pub(super) fn launched_on(reading: &DetectedGpus) -> Result<Self, LlamaError> {
        Self::launched_from(
            Arc::new(NvidiaSmi::system()),
            &reading.selection,
            &reading.choice,
        )
    }

    /// The GPUs the engine launches on in `inventory` with `options` and
    /// `choice`, read now. The selection reads the best-effort details, so
    /// a GPU in MIG mode or a Prohibited compute mode is never chosen; when
    /// they cannot be read it ignores them, as the check does with its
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

    /// The used GPUs of `selection`, sorted for `choice`, whose state later
    /// readings take from `inventory`.
    fn launched_from(
        inventory: Arc<dyn GpuInventory>,
        selection: &GpuSelection,
        choice: &GpuChoice,
    ) -> Result<Self, LlamaError> {
        let used = selection.launched();
        let Some(first) = used.first() else {
            return Err(selection.unusable_choice(choice).map_or(
                LlamaError::GpuUnavailable,
                LlamaError::ChosenGpusUnavailable,
            ));
        };
        Ok(Self {
            gpus: used
                .iter()
                .map(|gpu| WatchedGpu {
                    uuid: gpu.device.uuid.clone(),
                    index: gpu.details.as_ref().and_then(|details| details.index),
                    total_mib: gpu.device.memory_total_mib,
                    // Skipping a capped peer must keep reserve checks
                    // on the remaining GPU, including after rollback.
                    // This is a live admission bound only. Receipts still
                    // describe the actual single-GPU placement.
                    limit_mib: if used.len() == 1 && selection.skipped_budget(choice) {
                        Some(gpu.device.memory_total_mib.unwrap_or(0))
                    } else {
                        choice.limit_mib(&gpu.device.uuid, gpu.device.memory_total_mib)
                    },
                })
                .collect(),
            driver: first
                .device
                .driver
                .clone()
                .ok_or(LlamaError::GpuUnavailable)?,
            #[cfg(test)]
            qualified: !first.unqualified,
            inventory,
        })
    }

    #[cfg(test)]
    pub(super) fn qualified(&self) -> bool {
        self.qualified
    }

    /// The first GPU's UUID.
    #[cfg(test)]
    pub(super) fn uuid(&self) -> &str {
        &self.gpus[0].uuid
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

    /// Available system memory, and the free memory and compute processes
    /// of every GPU of the launch, split by whether they belong to the
    /// router's process group: one free-memory query and one compute-process
    /// query, whatever the number of GPUs. Any unreadable fact fails the
    /// whole reading, and so does a launch's only GPU that the driver no
    /// longer lists; a GPU of a split the driver no longer lists is
    /// [`DeviceState::unlisted`].
    pub(super) fn state(&self, router_pid: u32) -> Result<GpuState, String> {
        let query_failed = || String::from("could not verify NVIDIA GPU admission");
        let memory = fs::read_to_string("/proc/meminfo").map_err(|_| query_failed())?;
        let available_ram_kib = available_ram_kib(&memory).ok_or_else(query_failed)?;
        let free = self.inventory.free_memory().map_err(|_| query_failed())?;
        let applications = self.inventory.compute_apps().map_err(|_| query_failed())?;
        let group = i32::try_from(router_pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(query_failed)?;
        // An unobservable pid is conservatively treated as a foreign job.
        let ours = |pid: u32| {
            i32::try_from(pid)
                .ok()
                .and_then(Pid::from_raw)
                .is_some_and(|pid| super::probe::process_group(pid).ok().flatten() == Some(group))
        };
        let devices = devices(&self.gpus, &free, applications, ours).ok_or_else(query_failed)?;
        Ok(GpuState {
            available_ram_kib,
            devices,
        })
    }
}

/// Each GPU of `gpus` as the free-memory rows `free` and the compute
/// processes `apps` show it, with the processes `ours` says belong to the
/// router's group as owned. Launch UUIDs must be unique, ignoring case.
/// Each listed GPU needs one readable free-memory row within its physical
/// total when known. A missing GPU fails a single-GPU reading and marks
/// that member of a split as unlisted.
fn devices(
    gpus: &[WatchedGpu],
    free: &[GpuFreeMemory],
    apps: Vec<GpuComputeApp>,
    ours: impl Fn(u32) -> bool,
) -> Option<Vec<DeviceState>> {
    let mut devices = Vec::with_capacity(gpus.len());
    for (index, gpu) in gpus.iter().enumerate() {
        if gpus[..index]
            .iter()
            .any(|other| other.uuid.eq_ignore_ascii_case(&gpu.uuid))
        {
            return None;
        }
        let mut device = DeviceState {
            uuid: gpu.uuid.clone(),
            index: gpu.index,
            total_mib: gpu.total_mib,
            limit_mib: gpu.limit_mib,
            ..DeviceState::default()
        };
        let mut rows = free
            .iter()
            .filter(|row| row.uuid.eq_ignore_ascii_case(&gpu.uuid));
        match rows.next() {
            Some(row) => {
                let mib = row.free_mib?;
                if rows.next().is_some() || gpu.total_mib.is_some_and(|total| mib > total) {
                    return None;
                }
                device.free_mib = mib;
            }
            None if gpus.len() == 1 => return None,
            None => device.unlisted = true,
        }
        devices.push(device);
    }
    for app in apps {
        let Some(device) = devices
            .iter_mut()
            .find(|device| !device.unlisted && device.uuid.eq_ignore_ascii_case(&app.gpu_uuid))
        else {
            continue;
        };
        let (pid, used_mib) = (app.pid, app.used_mib);
        if ours(pid) {
            device.owned.push(ComputeApp {
                pid,
                name: None,
                used_mib,
            });
        } else {
            device.foreign.push(ComputeApp {
                pid,
                name: process_name(pid),
                used_mib,
            });
        }
    }
    Some(devices)
}

/// What the host allows a dispatch to do now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Admission {
    Admit,
    /// Wait and look again; the message says what Quip waits for.
    Wait(String),
    /// A condition Quip does not wait out before the dispatch first waits,
    /// and waits out after.
    Refuse(Refusal),
    /// A condition no wait can change.
    Block(String),
}

/// What [`Admission::Refuse`] refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Less available system memory than llama.cpp needs.
    HostMemory(String),
    /// The driver no longer lists this GPU the model is split across,
    /// named by its label. A waiting dispatch keeps waiting with
    /// [`gone_while_waiting`]. Both texts name the restart that continues
    /// on the remaining GPUs; Quip never restarts the engine itself, since a
    /// GPU that left the bus usually needs a reboot the owner should see.
    GpuGone { label: String },
}

impl Refusal {
    /// The text that ends a dispatch that has not waited. Its run ends with
    /// it, so an ordinary restart then goes ahead.
    pub fn into_message(self) -> String {
        match self {
            Self::HostMemory(message) => message,
            Self::GpuGone { label } => format!(
                "{label} is no longer listed by the NVIDIA driver, so the model cannot load on \
                 it. Run quip engine restart to continue on the remaining GPUs."
            ),
        }
    }
}

/// The wait text of a dispatch that already waits when the driver stops
/// listing the GPU `label` of its split. An ordinary restart is refused
/// while a turn waits, so the text names the forced one, which ends the
/// turn, as the other waits of a split do.
pub(super) fn gone_while_waiting(label: &str) -> String {
    format!(
        "{label} is no longer listed by the NVIDIA driver, so the model cannot load on it. To \
         continue on the remaining GPUs, run quip engine restart --force, which ends this turn."
    )
}

/// The free GPU memory a load needs on each GPU: the worker's expected VRAM
/// there plus the reserve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LoadNeed {
    pub context_tokens: u32,
    /// In MiB, one for each GPU of the launch in CUDA order.
    pub mib: Vec<u64>,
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

/// At most this many foreign compute processes are named for a GPU.
const LISTED_PROCESSES: usize = 4;

/// Decide a dispatch from one reading. `need` is set only when the dispatch
/// must load the model first, and the host must have `minimum_ram_kib` of
/// system memory available. Quip never competes with another compute job,
/// and never starts a load the free memory of a GPU cannot hold.
///
/// On one GPU the messages read as they always have. Across several, each
/// GPU is judged on its own: a load blocks when the estimate for any GPU
/// exceeds its total memory, and waits while any GPU has another compute
/// job or less free memory than its share needs. The message names each
/// GPU that holds the dispatch and how to run without it; Quip never falls
/// back to fewer GPUs by itself, since the receipt belongs to the set.
pub(super) fn admission(
    state: &GpuState,
    need: Option<&LoadNeed>,
    minimum_ram_kib: u64,
) -> Admission {
    if let Some(gone) = state.devices.iter().find(|device| device.unlisted) {
        return Admission::Refuse(Refusal::GpuGone {
            label: gone.label(),
        });
    }
    if state.available_ram_kib < minimum_ram_kib {
        return Admission::Refuse(Refusal::HostMemory(format!(
            "llama.cpp needs {} of available system memory",
            crate::capacity::ram_gib(minimum_ram_kib)
        )));
    }
    match state.devices.as_slice() {
        [device] => one_gpu(
            device,
            need.and_then(|need| Some((need, *need.mib.first()?))),
        ),
        devices => split(devices, need),
    }
}

/// [`admission`] on the launch's only GPU, which `need` asks `mib` of.
fn one_gpu(device: &DeviceState, need: Option<(&LoadNeed, u64)>) -> Admission {
    let short = need.filter(|(_, mib)| device.free_mib < *mib);
    // An estimate above the GPU's total memory never fits, so waiting would
    // never end. A measured need fit before.
    if let Some(((need, mib), total)) = short
        .filter(|(need, _)| need.source == NeedSource::Estimated)
        .zip(device.total_mib)
        .filter(|((_, mib), total)| *mib > *total)
    {
        return Admission::Block(format!(
            "the {}-token context needs an estimated {} MiB of free GPU memory, more than the \
             GPU's {} MiB in total; lower context_tokens",
            grouped(u64::from(need.context_tokens)),
            grouped(mib),
            grouped(total)
        ));
    }
    if device.foreign.is_empty() && short.is_none() {
        return Admission::Admit;
    }
    let mut message = match short {
        Some((need, mib)) if need.source == NeedSource::LowerBound => format!(
            "GPU has {} MiB free; the weights and projector need at least {} MiB before the \
             {}-token context.",
            grouped(device.free_mib),
            grouped(mib),
            grouped(u64::from(need.context_tokens))
        ),
        Some((need, mib)) => format!(
            "GPU has {} MiB free; the {}-token context needs {}{} MiB.",
            grouped(device.free_mib),
            grouped(u64::from(need.context_tokens)),
            if need.source == NeedSource::Estimated {
                "an estimated "
            } else {
                ""
            },
            grouped(mib)
        ),
        None => String::from("Another compute job is using the GPU."),
    };
    if device.foreign.is_empty() {
        let releasing: u64 = device.owned.iter().filter_map(|app| app.used_mib).sum();
        if device.owned.is_empty()
            && short.is_some_and(|(need, _)| need.source == NeedSource::Estimated)
        {
            // Nothing Quip can see holds the memory: a display may release
            // it, or the estimate does not fit this GPU at all.
            message.push_str(
                " No compute process uses the GPU. Unless a display or other non-compute use \
                 releases memory, the context does not fit this GPU; lower context_tokens.",
            );
        } else if device.owned.is_empty() {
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
    name_processes(&mut message, &device.foreign, None);
    Admission::Wait(message)
}

/// [`admission`] on the GPUs of a split, each of which `need` asks its own
/// share of.
fn split(devices: &[DeviceState], need: Option<&LoadNeed>) -> Admission {
    let mib = |index: usize| need.and_then(|need| need.mib.get(index).copied());
    if let Some(need) = need.filter(|need| need.source == NeedSource::Estimated) {
        for (device, &mib) in devices.iter().zip(&need.mib) {
            if let Some(total) = device.total_mib.filter(|total| mib > *total) {
                return Admission::Block(format!(
                    "the {}-token context needs an estimated {} MiB of free memory on {}, more \
                     than its {} MiB in total; lower context_tokens or check more GPUs",
                    grouped(u64::from(need.context_tokens)),
                    grouped(mib),
                    device.label(),
                    grouped(total)
                ));
            }
        }
    }
    let mut held = Vec::new();
    let mut sentences = Vec::new();
    for (index, device) in devices.iter().enumerate() {
        let short = need
            .zip(mib(index))
            .filter(|(_, mib)| device.free_mib < *mib);
        if short.is_none() && device.foreign.is_empty() {
            continue;
        }
        held.push(index);
        let (label, gpu) = (device.label(), device.short_label());
        let mut message = match short {
            Some((need, mib)) if need.source == NeedSource::LowerBound => format!(
                "{label} has {} MiB free; its share of the weights{} needs at least {} MiB \
                 before the {}-token context.",
                grouped(device.free_mib),
                if index == 0 { " and projector" } else { "" },
                grouped(mib),
                grouped(u64::from(need.context_tokens))
            ),
            Some((need, mib)) => format!(
                "{label} has {} MiB free; its share of the {}-token context needs {}{} MiB.",
                grouped(device.free_mib),
                grouped(u64::from(need.context_tokens)),
                if need.source == NeedSource::Estimated {
                    "an estimated "
                } else {
                    ""
                },
                grouped(mib)
            ),
            None => format!("Another compute job is using {label}."),
        };
        if device.foreign.is_empty() {
            if device.owned.is_empty()
                && short.is_some_and(|(need, _)| need.source == NeedSource::Estimated)
            {
                message.push_str(&format!(
                    " No compute process uses {gpu}. Unless a display or other non-compute use \
                     releases memory, its share of the context does not fit {gpu}; lower \
                     context_tokens."
                ));
            } else if device.owned.is_empty() {
                message.push_str(&format!(
                    " No compute process accounts for the memory in use on {gpu}: it is \
                     non-compute GPU memory use (display or graphics)."
                ));
            } else {
                let releasing: u64 = device.owned.iter().filter_map(|app| app.used_mib).sum();
                message.push_str(&format!(
                    " The previous llama.cpp worker still holds {} MiB on {gpu}.",
                    grouped(releasing)
                ));
            }
        }
        name_processes(&mut message, &device.foreign, Some(&gpu));
        sentences.push(message);
    }
    if held.is_empty() {
        return Admission::Admit;
    }
    let mut message = sentences.join(" ");
    if held.len() < devices.len() {
        let without: Vec<String> = held
            .iter()
            .map(|&index| devices[index].short_label())
            .collect();
        message.push_str(&format!(
            " To run without {}, uncheck {} in /settings → GPUs. This turn then continues on the remaining GPUs.",
            and_list(&without),
            if without.len() == 1 { "it" } else { "them" }
        ));
    }
    Admission::Wait(message)
}

/// Append each of `foreign`, the other compute processes on a GPU, to
/// `message`, up to [`LISTED_PROCESSES`], naming the GPU `on` of a split.
fn name_processes(message: &mut String, foreign: &[ComputeApp], on: Option<&str>) {
    let gpu = on.unwrap_or("the GPU");
    let there = on.map(|gpu| format!(" on {gpu}")).unwrap_or_default();
    for app in foreign.iter().take(LISTED_PROCESSES) {
        message.push_str(&format!(" Process {}", app.pid));
        if let Some(name) = &app.name {
            message.push_str(&format!(" ({name})"));
        }
        match app.used_mib {
            Some(used) => message.push_str(&format!(" uses {} MiB{there}.", grouped(used))),
            None => message.push_str(&format!(" is using {gpu}.")),
        }
    }
    if foreign.len() > LISTED_PROCESSES {
        message.push_str(&format!(
            " {} more compute processes are using {gpu}.",
            foreign.len() - LISTED_PROCESSES
        ));
    }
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
                .filter(|app| app.gpu_uuid.eq_ignore_ascii_case(selected))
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
        let gpu = WatchedGpu {
            uuid: uuid.into(),
            index: None,
            total_mib: None,
            limit_mib: None,
        };
        let devices = devices(
            &[gpu],
            &inventory::parse_free_memory(rows),
            Vec::new(),
            |_| false,
        )?;
        Some(devices[0].free_mib)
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
                        .map(|gpu| gpu.uuid().to_owned());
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

    /// The engine's first GPU is the first used GPU of the reading its
    /// launch took, without reading the inventory again, so it loads where
    /// the launch's receipt was keyed; a choice none of whose GPUs it can
    /// use is refused with the reason for each.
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
        // A skipped budget still requires the ordinary physical reserve
        // at load and dispatch, even with one uncapped UUID on the wire.
        for (kept, skipped) in [(SELECTED, OTHER), (OTHER, SELECTED)] {
            let choice = GpuChoice::budgets([(kept.into(), 100), (skipped.into(), 1)].into());
            let one = NvidiaGpu::launched_on(&read(&inventory, &choice)).unwrap();
            assert_eq!(one.uuid(), kept);
            assert_eq!(one.gpus.len(), 1);
            assert_eq!(one.gpus[0].limit_mib, Some(24_564));
            let single = GpuChoice::listed([kept]);
            assert_eq!(
                NvidiaGpu::launched_on(&read(&inventory, &single))
                    .unwrap()
                    .gpus[0]
                    .limit_mib,
                None
            );
        }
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
        // A missing or ineligible card has no budget-based omission.
        // Keeping a positive setting for it must not charge the peer.
        for id in [OTHER, GONE] {
            let choice = GpuChoice::budgets([(SELECTED.into(), 100), (id.into(), 1)].into());
            let live = NvidiaGpu::launched_on(&read(&mig, &choice)).unwrap();
            assert_eq!(live.uuid(), SELECTED);
            assert_eq!(live.gpus[0].limit_mib, None);
        }
        let gone = GpuChoice::listed([OTHER.to_owned(), GONE.to_owned()]);
        match NvidiaGpu::launched_on(&read(&mig, &gone)) {
            Err(error @ LlamaError::ChosenGpusUnavailable(_)) => assert_eq!(
                error.to_string(),
                "none of the GPUs in capacity.gpus can run managed llama.cpp: GPU 1 \
                 (GPU-00000002…): MIG enabled; GPU-ffffffff… is not listed by the NVIDIA driver"
            ),
            other => panic!("unexpected {:?}", other.map(|gpu| gpu.uuid().to_owned())),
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
        let [selected] = &state.devices[..] else {
            panic!("one GPU reads one device: {state:?}");
        };
        assert_eq!(selected.free_mib, 1_104);
        assert_eq!(state.worker_mib(ours), Some(vec![22_944]));
        assert_eq!(
            selected.foreign,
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

    /// One GPU with `free_mib` free and the `foreign` compute processes.
    fn reading(free_mib: u64, foreign: Vec<ComputeApp>) -> GpuState {
        GpuState {
            available_ram_kib: MINIMUM_AVAILABLE_RAM_KIB,
            devices: vec![DeviceState {
                uuid: SELECTED.into(),
                index: Some(0),
                free_mib,
                total_mib: Some(24_564),
                foreign,
                ..DeviceState::default()
            }],
        }
    }

    /// A load's need on one GPU.
    #[derive(Clone, Copy)]
    struct Need {
        context_tokens: u32,
        mib: u64,
        source: NeedSource,
    }

    const NEED: Need = Need {
        context_tokens: 184_320,
        mib: 23_968,
        source: NeedSource::Measured,
    };

    /// [`admission`] on one GPU with the 16 GiB floor.
    fn decide(state: &GpuState, need: Option<Need>) -> Admission {
        let need = need.map(|need| LoadNeed {
            context_tokens: need.context_tokens,
            mib: vec![need.mib],
            source: need.source,
        });
        admission(state, need.as_ref(), MINIMUM_AVAILABLE_RAM_KIB)
    }

    #[test]
    fn a_load_waits_for_the_free_memory_it_needs() {
        assert_eq!(
            decide(&reading(23_968, vec![]), Some(NEED)),
            Admission::Admit
        );
        // A loaded model needs no free memory.
        assert_eq!(decide(&reading(1_122, vec![]), None), Admission::Admit);
        assert_eq!(
            decide(&reading(21_300, vec![]), Some(NEED)),
            Admission::Wait(
                "GPU has 21,300 MiB free; the 184,320-token context needs 23,968 MiB. No compute \
                 process accounts for the memory in use: it is non-compute GPU memory use \
                 (display or graphics)."
                    .into()
            )
        );
        // Without a measured load the planning estimate sizes the need.
        let estimated = Need {
            mib: 24_000,
            source: NeedSource::Estimated,
            ..NEED
        };
        assert_eq!(
            decide(&reading(24_000, vec![]), Some(estimated)),
            Admission::Admit
        );
        assert_eq!(
            decide(&reading(21_300, vec![]), Some(estimated)),
            Admission::Wait(
                "GPU has 21,300 MiB free; the 184,320-token context needs an estimated 24,000 \
                 MiB. No compute process uses the GPU. Unless a display or other non-compute \
                 use releases memory, the context does not fit this GPU; lower context_tokens."
                    .into()
            )
        );
        // An estimate above the GPU's total memory never fits.
        let oversized = Need {
            context_tokens: 262_144,
            mib: 25_765,
            ..estimated
        };
        let blocked = Admission::Block(
            "the 262,144-token context needs an estimated 25,765 MiB of free GPU memory, more \
             than the GPU's 24,564 MiB in total; lower context_tokens"
                .into(),
        );
        assert_eq!(decide(&reading(24_066, vec![]), Some(oversized)), blocked);
        let python = app(48_213, Some("python3"), Some(2_600));
        assert_eq!(
            decide(&reading(21_466, vec![python]), Some(oversized)),
            blocked
        );
        // A measured need fit before, and an unknown total blocks nothing.
        let mut unknown = reading(24_066, vec![]);
        unknown.devices[0].total_mib = None;
        assert!(matches!(
            decide(&unknown, Some(oversized)),
            Admission::Wait(_)
        ));
        assert!(matches!(
            decide(
                &reading(24_066, vec![]),
                Some(Need {
                    source: NeedSource::Measured,
                    ..oversized
                })
            ),
            Admission::Wait(_)
        ));
        // A build without an estimate needs only a lower bound.
        let weights = Need {
            mib: 18_757,
            source: NeedSource::LowerBound,
            ..NEED
        };
        assert_eq!(
            decide(&reading(18_756, vec![]), Some(weights)),
            Admission::Wait(
                "GPU has 18,756 MiB free; the weights and projector need at least 18,757 MiB \
                 before the 184,320-token context. No compute process accounts for the memory \
                 in use: it is non-compute GPU memory use (display or graphics)."
                    .into()
            )
        );
        let mut exiting = reading(1_200, vec![]);
        exiting.devices[0].owned = vec![app(7, None, Some(22_900))];
        assert_eq!(
            decide(&exiting, Some(NEED)),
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
            decide(&reading(21_300, vec![python.clone()]), Some(NEED)),
            Admission::Wait(
                "GPU has 21,300 MiB free; the 184,320-token context needs 23,968 MiB. Process \
                 48213 (python3) uses 2,600 MiB."
                    .into()
            )
        );
        // Even a loaded model does not compete with it.
        assert_eq!(
            decide(&reading(20_000, vec![python, app(51, None, None)]), None),
            Admission::Wait(
                "Another compute job is using the GPU. Process 48213 (python3) uses 2,600 MiB. \
                 Process 51 is using the GPU."
                    .into()
            )
        );
        let many = (1..=6).map(|pid| app(pid, None, Some(10))).collect();
        let Admission::Wait(message) = decide(&reading(20_000, many), None) else {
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
    fn a_skipped_budget_only_ignores_compute_on_the_omitted_device() {
        use crate::engine::llama::load::RESERVE_MIB;

        let card = |uuid| device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
        let watcher = NvidiaGpu::select_from(
            Arc::new(FakeGpus {
                devices: vec![card(OTHER), card(SELECTED)],
                ..FakeGpus::default()
            }),
            EligibilityOptions::default(),
            &GpuChoice::budgets([(SELECTED.into(), 100), (OTHER.into(), 1)].into()),
        )
        .unwrap();
        let read = |busy: &str| {
            let free = [OTHER, SELECTED].map(|uuid| GpuFreeMemory {
                uuid: uuid.into(),
                free_mib: Some(24_000),
            });
            let apps = vec![GpuComputeApp {
                gpu_uuid: busy.into(),
                pid: u32::MAX,
                used_mib: Some(1),
            }];
            GpuState {
                available_ram_kib: MINIMUM_AVAILABLE_RAM_KIB,
                devices: devices(&watcher.gpus, &free, apps, |_| false).unwrap(),
            }
        };
        let mut retained = read(OTHER);
        assert_eq!(retained.devices.len(), 1);
        assert_eq!(retained.devices[0].uuid, SELECTED);
        assert!(retained.limited());
        let busy = read(SELECTED);
        let mut low = retained.clone();
        low.available_ram_kib -= 1;
        for need in [Some(NEED), None] {
            assert_eq!(decide(&retained, need), Admission::Admit);
            assert!(matches!(decide(&busy, need), Admission::Wait(_)));
            assert!(matches!(
                decide(&low, need),
                Admission::Refuse(Refusal::HostMemory(_))
            ));
        }

        // The companion must have its own measured worker on the same
        // device and leave the full reserve, just like the primary.
        retained.devices[0].owned.push(app(7, None, Some(22_944)));
        retained.devices[0].free_mib = RESERVE_MIB;
        retained.check_resident_limits(7, RESERVE_MIB).unwrap();
        assert!(retained.check_resident_limits(8, RESERVE_MIB).is_err());
        retained.devices[0].owned[0].pid = 8;
        retained.devices[0].free_mib -= 1;
        assert!(retained.check_resident_limits(8, RESERVE_MIB).is_err());
        retained.devices[0].free_mib += 1;
        retained.check_resident_limits(8, RESERVE_MIB).unwrap();
    }

    #[test]
    fn low_system_memory_is_refused_rather_than_waited_out() {
        let mut low = reading(24_000, vec![]);
        low.available_ram_kib = MINIMUM_AVAILABLE_RAM_KIB - 1;
        let refused = Admission::Refuse(Refusal::HostMemory(
            "llama.cpp needs 16 GiB of available system memory".into(),
        ));
        assert_eq!(decide(&low, Some(NEED)), refused);
        assert_eq!(decide(&low, None), refused);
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

    /// The GPUs of a split: each RTX 4090 of 24,564 MiB with `free` MiB
    /// free, as `nvidia-smi` lists them at index 0, 1, and so on.
    fn split_reading(free: &[u64]) -> GpuState {
        GpuState {
            available_ram_kib: MINIMUM_AVAILABLE_RAM_KIB,
            devices: free
                .iter()
                .enumerate()
                .map(|(index, &free_mib)| DeviceState {
                    uuid: format!("GPU-0000000{}-2345-6789-abcd-ef0123456789", index + 1),
                    index: Some(index as u32),
                    free_mib,
                    total_mib: Some(24_564),
                    ..DeviceState::default()
                })
                .collect(),
        }
    }

    #[test]
    fn caps_charge_each_worker_once_and_leave_the_physical_reserve_free() {
        let mut state = reading(20_000, vec![]);
        state.devices[0].limit_mib = Some(12_000);
        assert_eq!(state.load_limit_wait(&[13_024], 1_024).unwrap(), None);
        assert!(state.load_limit_wait(&[13_025], 1_024).is_err());
        assert!(state.load_limit_wait(&[], 1_024).is_err());
        assert!(state.check_resident_limits(20, 1_024).is_err());
        state.devices[0].owned.push(ComputeApp {
            pid: 20,
            name: None,
            used_mib: Some(12_000),
        });
        state.check_resident_limits(20, 1_024).unwrap();
        assert!(state.load_limit_wait(&[1_025], 1_024).unwrap().is_some());
        state.devices[0].owned[0].used_mib = Some(12_001);
        assert!(state.check_resident_limits(20, 1_024).is_err());
        state.devices[0].owned[0].used_mib = None;
        assert!(state.check_resident_limits(20, 1_024).is_err());
        assert!(state.load_limit_wait(&[1_025], 1_024).is_err());
    }

    #[test]
    fn an_impossible_physical_reserve_cannot_wait_on_either_side_of_a_split() {
        let mut state = split_reading(&[24_564, 24_564]);
        state.devices[0].limit_mib = Some(24_318);
        for gpu in &mut state.devices {
            gpu.total_mib = Some(24_564);
        }
        for needs in [[24_924, 13_024], [13_024, 24_924]] {
            assert!(
                state
                    .load_limit_wait(&needs, 1024)
                    .unwrap_err()
                    .contains("in total")
            );
        }
        assert_eq!(
            state.load_limit_wait(&[24_564, 24_564], 1024).unwrap(),
            None
        );
    }

    #[test]
    fn limits_require_the_same_worker_on_each_capped_gpu_and_count_its_siblings() {
        let mut state = split_reading(&[1_024, 1_024]);
        for gpu in &mut state.devices {
            gpu.limit_mib = Some(12_000);
            gpu.owned = vec![app(11, None, Some(100)), app(20, None, Some(11_900))];
        }
        state.check_resident_limits(20, 1_024).unwrap();
        assert!(state.check_resident_limits(22, 1_024).is_err());
        // A temporary conflict on GPU 0 must not hide an impossible
        // forecast on GPU 1.
        assert!(state.load_limit_wait(&[1_025, 13_025], 1_024).is_err());
        for used in [None, Some(0), Some(11_901), Some(u64::MAX)] {
            state.devices[1].owned[1].used_mib = used;
            assert!(state.check_resident_limits(20, 1_024).is_err());
        }
        state.devices[1].owned.pop();
        assert!(state.check_resident_limits(20, 1_024).is_err());
        state.devices[1].limit_mib = None;
        state.check_resident_limits(20, 1_024).unwrap();
        state.devices[1].free_mib = 1_023;
        assert!(state.check_resident_limits(20, 1_024).is_err());
    }

    /// A load of 933,888 tokens split across two RTX 4090s, with each GPU's
    /// need from `source`. The tests below give each GPU's need by hand: an
    /// estimate of 24,020 and 23,018 MiB is the planning model's prediction
    /// at that context plus the 1,056 MiB reserve, a measured need of 24,012
    /// and 23,010 MiB a load that held 8 MiB less, and a lower bound of
    /// 10,516 and 9,777 MiB each GPU's blocks, with the projector on the
    /// first and the output layer on the last, plus the fixed overhead and
    /// the reserve.
    fn split_need(source: NeedSource, mib: &[u64]) -> LoadNeed {
        LoadNeed {
            context_tokens: 933_888,
            mib: mib.to_vec(),
            source,
        }
    }

    fn split_wait(state: &GpuState, need: Option<&LoadNeed>) -> String {
        match admission(state, need, MINIMUM_AVAILABLE_RAM_KIB) {
            Admission::Wait(message) => message,
            other => panic!("the split must wait: {other:?}"),
        }
    }

    const REMEDY_0: &str = " To run without GPU 1, uncheck it in /settings → GPUs. This turn then continues on the remaining GPUs.";

    /// Each GPU of a split is judged on its own: its free memory against
    /// its share's need, and other compute jobs on it. The wait names the
    /// GPU, says what holds it there, and how to run without it.
    #[test]
    fn a_split_waits_for_each_gpus_share_and_names_the_gpu() {
        let estimated = split_need(NeedSource::Estimated, &[24_020, 23_018]);
        assert_eq!(
            admission(
                &split_reading(&[24_066, 24_210]),
                Some(&estimated),
                MINIMUM_AVAILABLE_RAM_KIB
            ),
            Admission::Admit
        );
        // A loaded split needs no free memory.
        assert_eq!(
            admission(
                &split_reading(&[900, 1_200]),
                None,
                MINIMUM_AVAILABLE_RAM_KIB
            ),
            Admission::Admit
        );
        // Short on the second GPU only, with nothing computing there.
        assert_eq!(
            split_wait(&split_reading(&[24_066, 9_872]), Some(&estimated)),
            format!(
                "GPU 1 (GPU-00000002…) has 9,872 MiB free; its share of the 933,888-token \
                 context needs an estimated 23,018 MiB. No compute process uses GPU 1. Unless a \
                 display or other non-compute use releases memory, its share of the context does \
                 not fit GPU 1; lower context_tokens.{REMEDY_0}"
            )
        );
        // A measured need short because of a display, and because Quip's
        // previous worker is still exiting.
        let measured = split_need(NeedSource::Measured, &[24_012, 23_010]);
        assert_eq!(
            split_wait(&split_reading(&[24_066, 21_300]), Some(&measured)),
            format!(
                "GPU 1 (GPU-00000002…) has 21,300 MiB free; its share of the 933,888-token \
                 context needs 23,010 MiB. No compute process accounts for the memory in use on \
                 GPU 1: it is non-compute GPU memory use (display or graphics).{REMEDY_0}"
            )
        );
        let mut exiting = split_reading(&[1_200, 24_210]);
        exiting.devices[0].owned = vec![app(7, None, Some(22_900))];
        assert_eq!(
            split_wait(&exiting, Some(&measured)),
            "GPU 0 (GPU-00000001…) has 1,200 MiB free; its share of the 933,888-token context \
             needs 24,012 MiB. The previous llama.cpp worker still holds 22,900 MiB on GPU 0. To \
             run without GPU 0, uncheck it in /settings → GPUs. This turn then continues on the remaining GPUs."
        );
        // A build without an estimate needs each GPU's weights, the
        // projector on the first, before the context.
        let lower = split_need(NeedSource::LowerBound, &[10_516, 9_777]);
        assert_eq!(
            split_wait(&split_reading(&[10_000, 24_210]), Some(&lower)),
            "GPU 0 (GPU-00000001…) has 10,000 MiB free; its share of the weights and projector \
             needs at least 10,516 MiB before the 933,888-token context. No compute process \
             accounts for the memory in use on GPU 0: it is non-compute GPU memory use (display \
             or graphics). To run without GPU 0, uncheck it in /settings → GPUs. This turn then continues on the remaining GPUs."
        );
        assert!(
            split_wait(&split_reading(&[24_066, 9_000]), Some(&lower)).starts_with(
                "GPU 1 (GPU-00000002…) has 9,000 MiB free; its share of the weights needs at \
                 least 9,777 MiB before the 933,888-token context."
            )
        );
        // When every GPU holds the dispatch, none can be left out.
        assert_eq!(
            split_wait(&split_reading(&[9_000, 9_000]), Some(&estimated)),
            "GPU 0 (GPU-00000001…) has 9,000 MiB free; its share of the 933,888-token context \
             needs an estimated 24,020 MiB. No compute process uses GPU 0. Unless a display or \
             other non-compute use releases memory, its share of the context does not fit GPU \
             0; lower context_tokens. GPU 1 (GPU-00000002…) has 9,000 MiB free; its share of \
             the 933,888-token context needs an estimated 23,018 MiB. No compute process uses \
             GPU 1. Unless a display or other non-compute use releases memory, its share of the \
             context does not fit GPU 1; lower context_tokens."
        );
    }

    /// Another compute job on the second GPU alone holds a split, loaded or
    /// not, and is named on it; on three GPUs the remedy keeps the other
    /// two, and without indexes it names them by UUID.
    #[test]
    fn a_compute_job_on_one_gpu_of_a_split_holds_it_and_is_named_there() {
        let python = app(812_345, Some("python3"), Some(14_210));
        let mut busy = split_reading(&[24_066, 9_872]);
        busy.devices[1].foreign = vec![python.clone()];
        assert_eq!(
            split_wait(&busy, None),
            format!(
                "Another compute job is using GPU 1 (GPU-00000002…). Process 812345 (python3) \
                 uses 14,210 MiB on GPU 1.{REMEDY_0}"
            )
        );
        let estimated = split_need(NeedSource::Estimated, &[24_020, 23_018]);
        assert_eq!(
            split_wait(&busy, Some(&estimated)),
            format!(
                "GPU 1 (GPU-00000002…) has 9,872 MiB free; its share of the 933,888-token \
                 context needs an estimated 23,018 MiB. Process 812345 (python3) uses 14,210 MiB \
                 on GPU 1.{REMEDY_0}"
            )
        );
        // Processes without memory, and more than are listed.
        let mut many = split_reading(&[24_066, 24_210]);
        many.devices[1].foreign = (1..=6).map(|pid| app(pid, None, None)).collect();
        let message = split_wait(&many, None);
        assert!(message.contains(" Process 4 is using GPU 1."), "{message}");
        assert!(!message.contains("Process 5"), "{message}");
        assert!(
            message.contains(" 2 more compute processes are using GPU 1. To run without GPU 1,"),
            "{message}"
        );

        let mut three = split_reading(&[24_066, 24_210, 24_210]);
        three.devices[1].foreign = vec![python.clone()];
        assert!(split_wait(&three, None).ends_with(
            " To run without GPU 1, uncheck it in /settings → GPUs. This turn then continues on the remaining GPUs."
        ));
        three.devices[2].foreign = vec![python.clone()];
        assert!(split_wait(&three, None).ends_with(
            " Process 812345 (python3) uses 14,210 MiB on GPU 2. To run without GPU 1 and GPU 2, uncheck them in /settings → GPUs. This turn then continues on the remaining GPUs."
        ));

        let mut unindexed = busy.clone();
        for device in &mut unindexed.devices {
            device.index = None;
        }
        assert_eq!(
            split_wait(&unindexed, None),
            "Another compute job is using GPU-00000002…. Process 812345 (python3) uses 14,210 \
             MiB on GPU-00000002…. To run without GPU-00000002…, uncheck it in /settings → GPUs. This turn then continues on the remaining GPUs."
        );
    }

    /// An estimate above one GPU's total memory never fits there, so the
    /// split is blocked naming it; a measured need fit before and waits.
    #[test]
    fn an_estimate_above_one_gpus_total_blocks_the_split() {
        let oversized = split_need(NeedSource::Estimated, &[24_020, 25_100]);
        let blocked = Admission::Block(
            "the 933,888-token context needs an estimated 25,100 MiB of free memory on GPU 1 \
             (GPU-00000002…), more than its 24,564 MiB in total; lower context_tokens or check \
             more GPUs"
                .into(),
        );
        assert_eq!(
            admission(
                &split_reading(&[24_066, 24_210]),
                Some(&oversized),
                MINIMUM_AVAILABLE_RAM_KIB
            ),
            blocked
        );
        let mut busy = split_reading(&[24_066, 24_210]);
        busy.devices[0].foreign = vec![app(1, None, Some(10))];
        assert_eq!(
            admission(&busy, Some(&oversized), MINIMUM_AVAILABLE_RAM_KIB),
            blocked
        );
        let measured = LoadNeed {
            source: NeedSource::Measured,
            ..oversized.clone()
        };
        assert!(matches!(
            admission(
                &split_reading(&[24_066, 24_210]),
                Some(&measured),
                MINIMUM_AVAILABLE_RAM_KIB
            ),
            Admission::Wait(_)
        ));
        let mut unknown = split_reading(&[24_066, 24_210]);
        unknown.devices[1].total_mib = None;
        assert!(matches!(
            admission(&unknown, Some(&oversized), MINIMUM_AVAILABLE_RAM_KIB),
            Admission::Wait(_)
        ));
    }

    /// A split's load also needs its pinned graph inputs in system memory,
    /// which the floor names in tenths of a GiB, rounded up.
    #[test]
    fn a_split_load_needs_the_host_floor_with_its_pinned_inputs() {
        use crate::capacity::plan::split::PipelineMode;
        // One copy at the 933,888 tokens two RTX 4090s hold.
        let floor = MINIMUM_AVAILABLE_RAM_KIB + PipelineMode::Off.host_bytes(933_888) / 1024;
        assert_eq!(floor, 17_044_979);
        assert_eq!(
            crate::capacity::ram_gib(MINIMUM_AVAILABLE_RAM_KIB),
            "16 GiB"
        );
        assert_eq!(crate::capacity::ram_gib(floor), "16.3 GiB");
        // Four with pipeline parallelism at 765,952 tokens.
        let on = MINIMUM_AVAILABLE_RAM_KIB + PipelineMode::On.host_bytes(765_952) / 1024;
        assert_eq!(crate::capacity::ram_gib(on), "16.9 GiB");
        assert_eq!(
            crate::capacity::ram_gib(MINIMUM_AVAILABLE_RAM_KIB + 1),
            "16.1 GiB"
        );
        let mut state = split_reading(&[24_066, 24_210]);
        state.available_ram_kib = floor - 1;
        assert_eq!(
            admission(&state, None, floor),
            Admission::Refuse(Refusal::HostMemory(
                "llama.cpp needs 16.3 GiB of available system memory".into()
            ))
        );
        state.available_ram_kib = floor;
        assert_eq!(admission(&state, None, floor), Admission::Admit);
    }

    /// A GPU of a split that the driver no longer lists refuses the
    /// dispatch, naming it and the restart that continues without it. A
    /// dispatch that already waits names the forced restart, since an
    /// ordinary one is refused while a turn waits.
    #[test]
    fn a_gpu_of_a_split_the_driver_no_longer_lists_refuses_the_dispatch() {
        let mut state = split_reading(&[24_066, 0]);
        state.devices[1].unlisted = true;
        state.available_ram_kib = 0;
        let gone = Admission::Refuse(Refusal::GpuGone {
            label: "GPU 1 (GPU-00000002…)".into(),
        });
        assert_eq!(admission(&state, None, MINIMUM_AVAILABLE_RAM_KIB), gone);
        let estimated = split_need(NeedSource::Estimated, &[24_020, 23_018]);
        assert_eq!(
            admission(&state, Some(&estimated), MINIMUM_AVAILABLE_RAM_KIB),
            gone
        );
        let Admission::Refuse(refusal) = gone else {
            unreachable!("a refusal")
        };
        assert_eq!(
            refusal.into_message(),
            "GPU 1 (GPU-00000002…) is no longer listed by the NVIDIA driver, so the model cannot \
             load on it. Run quip engine restart to continue on the remaining GPUs."
        );
        assert_eq!(
            gone_while_waiting("GPU 1 (GPU-00000002…)"),
            "GPU 1 (GPU-00000002…) is no longer listed by the NVIDIA driver, so the model cannot \
             load on it. To continue on the remaining GPUs, run quip engine restart --force, which \
             ends this turn."
        );
    }

    fn watched(uuid: &str, index: u32) -> WatchedGpu {
        WatchedGpu {
            uuid: uuid.into(),
            index: Some(index),
            total_mib: Some(24_564),
            limit_mib: None,
        }
    }

    #[test]
    fn admission_reading_requires_unique_free_memory_per_watched_gpu() {
        let gpus = [watched(SELECTED, 0), watched(OTHER, 1)];
        for (first, second) in [(23_000, 512), (512, 23_000)] {
            for uuid in [OTHER.to_owned(), OTHER.to_ascii_uppercase()] {
                let free = inventory::parse_free_memory(&format!(
                    "{SELECTED}, 24000\n{OTHER}, {first}\n{uuid}, {second}"
                ));
                assert!(devices(&gpus, &free, vec![], |_| false).is_none());
                // A duplicate outside the launch has no bearing on admission.
                assert!(devices(&gpus[..1], &free, vec![], |_| false).is_some());
            }
        }
    }

    #[test]
    fn admission_reading_checks_free_against_known_physical_memory() {
        let gpus = [watched(SELECTED, 0), watched(OTHER, 1)];
        let read = |mib| {
            let free = inventory::parse_free_memory(&format!("{SELECTED}, 24000\n{OTHER}, {mib}"));
            devices(&gpus, &free, vec![], |_| false)
        };
        assert!(read(24_565).is_none());
        assert_eq!(read(24_564).unwrap()[1].free_mib, 24_564);
    }

    #[test]
    fn admission_reading_matches_free_memory_by_uuid_regardless_of_case() {
        let upper = SELECTED.to_ascii_uppercase();
        let free = inventory::parse_free_memory(&format!("{upper}, 24000"));
        let gpus = [watched(SELECTED, 0), watched(&upper, 1)];
        let single = devices(&gpus[..1], &free, vec![], |_| false).unwrap();
        assert_eq!(single[0].free_mib, 24_000);
        assert_eq!(single[0].uuid, SELECTED);
        // A single physical GPU cannot supply two positions in a split.
        assert!(devices(&gpus, &free, vec![], |_| false).is_none());
    }

    #[test]
    fn admission_reading_counts_compute_apps_regardless_of_uuid_case() {
        let gpus = [watched(SELECTED, 0), watched(OTHER, 1)];
        let free = inventory::parse_free_memory(&format!("{SELECTED}, 24000\n{OTHER}, 23000"));
        let upper = OTHER.to_ascii_uppercase();
        let apps =
            inventory::parse_compute_apps(&format!("{upper}, 7, 512\n{upper}, {}, 800", u32::MAX))
                .unwrap();
        let state = GpuState {
            available_ram_kib: MINIMUM_AVAILABLE_RAM_KIB,
            devices: devices(&gpus, &free, apps, |pid| pid == 7).unwrap(),
        };
        assert!(matches!(
            admission(&state, None, MINIMUM_AVAILABLE_RAM_KIB),
            Admission::Wait(_)
        ));
        assert_eq!(state.devices[1].owned, [app(7, None, Some(512))]);
        assert_eq!(state.foreign(), BTreeSet::from([(1, u32::MAX)]));
    }

    /// One free-memory query and one compute-process query read every GPU
    /// of a launch: each GPU's free memory and total, and its processes,
    /// the router's group's as owned. A GPU of a split missing from the
    /// rows is unlisted; a launch's only GPU missing, or a listed GPU
    /// without free memory, fails the reading.
    #[test]
    fn one_reading_covers_every_gpu_of_the_launch() {
        use inventory::GpuComputeApp;
        let gpus = [watched(SELECTED, 0), watched(OTHER, 1)];
        let free = |rows: &[(&str, Option<u64>)]| {
            rows.iter()
                .map(|&(uuid, free_mib)| GpuFreeMemory {
                    uuid: uuid.into(),
                    free_mib,
                })
                .collect::<Vec<_>>()
        };
        let apps = vec![
            GpuComputeApp {
                gpu_uuid: SELECTED.into(),
                pid: 7,
                used_mib: Some(8_100),
            },
            GpuComputeApp {
                gpu_uuid: OTHER.into(),
                pid: 7,
                used_mib: Some(7_600),
            },
            // A PID above any `pid_max`, so no process on the test host
            // gives it a name.
            GpuComputeApp {
                gpu_uuid: OTHER.into(),
                pid: u32::MAX,
                used_mib: Some(14_210),
            },
            GpuComputeApp {
                gpu_uuid: "GPU-00000003-2345-6789-abcd-ef0123456789".into(),
                pid: 9,
                used_mib: Some(1),
            },
        ];
        let ours = |pid| pid == 7;
        let both = devices(
            &gpus,
            &free(&[(OTHER, Some(1_210)), (SELECTED, Some(15_966))]),
            apps.clone(),
            ours,
        )
        .unwrap();
        let state = GpuState {
            available_ram_kib: MINIMUM_AVAILABLE_RAM_KIB,
            devices: both.clone(),
        };
        assert_eq!(
            both.iter()
                .map(|device| device.free_mib)
                .collect::<Vec<_>>(),
            [15_966, 1_210]
        );
        assert_eq!(state.worker_mib(7), Some(vec![8_100, 7_600]));
        assert_eq!(state.worker_mib(8), None);
        assert_eq!(both[0].foreign, []);
        assert_eq!(both[1].foreign, [app(u32::MAX, None, Some(14_210))]);
        assert_eq!(state.foreign(), BTreeSet::from([(1, u32::MAX)]));
        assert!(state.busy());
        assert_eq!(both[1].label(), "GPU 1 (GPU-00000002…)");

        // The second GPU is gone from the driver's list.
        let gone = devices(
            &gpus,
            &free(&[(SELECTED, Some(15_966))]),
            apps.clone(),
            ours,
        )
        .unwrap();
        assert!(gone[1].unlisted && !gone[0].unlisted);
        assert_eq!((gone[1].owned.len(), gone[1].foreign.len()), (0, 0));
        // The only GPU gone, or a listed GPU without free memory, fails.
        assert_eq!(devices(&gpus[..1], &free(&[]), apps.clone(), ours), None);
        assert_eq!(
            devices(
                &gpus,
                &free(&[(SELECTED, Some(15_966)), (OTHER, None)]),
                apps,
                ours
            ),
            None
        );
    }
}
