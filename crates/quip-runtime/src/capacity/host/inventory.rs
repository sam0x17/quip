//! The GPUs a managed llama.cpp launch uses, as a capacity receipt names
//! them, and the inventory cache that lets a caller name them without
//! running `nvidia-smi`.
//!
//! A receipt's profile carries the set in its backend revision as
//! ` gpus:<count>-<8 hex>` exactly when the launch does not use the single
//! GPU [`GpuRequirements::legacy_pick`] names, so a host that uses that GPU
//! keeps the receipts it measured before the setting existed.
//!
//! [`GpuSetFacts::detect`] reads the inventory with `nvidia-smi` and, on a
//! host that lists more than one GPU, writes `<state>/capacity/gpus.json`.
//! [`GpuSetFacts::cached`] reads only `/proc` facts and that file, so the
//! terminal and every other synchronous receipt lookup can key a receipt
//! without waiting for `nvidia-smi`.
//!
//! [`GpuRequirements::legacy_pick`]: super::GpuRequirements::legacy_pick

use super::{
    EligibilityOptions, GpuChoice, GpuInventory, GpuSelection, HostFacts, LLAMA_GPU,
    choice::lowercase_uuid,
    gpu::{ComputeMode, GpuDetails, GpuDevice, valid_uuid},
};
use crate::{
    capacity::{
        plan::split::SplitDevice,
        records::{read_record, write_record},
    },
    settings::{ExecutionSettings, Settings},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fmt::Write as _, io, path::Path};

/// The inventory cache's format version.
pub const GPU_INVENTORY_SCHEMA_VERSION: u32 = 1;
/// The inventory cache is never larger than this.
pub const MAX_GPU_INVENTORY_BYTES: usize = 16 * 1024;
const GPU_INVENTORY_DIRECTORY: &str = "capacity";
const GPU_INVENTORY_FILE: &str = "gpus.json";
/// The domain of the GPU-set digest.
const GPU_SET_DIGEST: &str = "quip-gpu-set-v1\n";
/// The backend revision word that names the GPU set.
const GPU_TOKEN_PREFIX: &str = "gpus:";

/// The GPUs one launch uses, by UUID, and the GPU the one-GPU rule names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuSetFacts {
    /// How many GPUs the driver lists.
    pub listed: usize,
    /// The UUID of [`GpuRequirements::legacy_pick`]'s GPU.
    ///
    /// [`GpuRequirements::legacy_pick`]: super::GpuRequirements::legacy_pick
    pub legacy: Option<String>,
    /// The GPUs the launch uses, in CUDA order.
    pub used: Vec<String>,
    /// `memory.total` of each used GPU, in the same order, which a split
    /// across them is planned from; `None` where `nvidia-smi` does not
    /// report it.
    pub memory_total_mib: Vec<Option<u64>>,
}

impl GpuSetFacts {
    /// The GPUs `selection` launches on.
    pub fn of(selection: &GpuSelection) -> Self {
        Self {
            listed: selection.listed,
            legacy: selection.legacy.clone(),
            used: selection
                .launched()
                .iter()
                .map(|gpu| gpu.device.uuid.clone())
                .collect(),
            memory_total_mib: selection
                .launched()
                .iter()
                .map(|gpu| gpu.device.memory_total_mib)
                .collect(),
        }
    }

    /// The used GPUs as the split planner reads them, or `None` when
    /// `nvidia-smi` does not report a total.
    pub fn split_devices(&self) -> Option<Vec<SplitDevice>> {
        self.used
            .iter()
            .zip(&self.memory_total_mib)
            .map(|(uuid, total)| {
                Some(SplitDevice {
                    uuid: uuid.clone(),
                    memory_total_mib: (*total)?,
                })
            })
            .collect()
    }

    /// The backend revision word for this set, such as `gpus:1-3f9a1c0e`:
    /// the count and the first 8 hexadecimal digits of SHA-256 over
    /// `quip-gpu-set-v1\n` and `uuid\n` for each used GPU in CUDA order.
    /// `None` when the launch uses the legacy GPU alone, or nothing.
    pub fn token(&self) -> Option<String> {
        let legacy_alone = matches!(
            self.used.as_slice(),
            [only] if self.legacy.as_deref().is_some_and(|legacy| legacy.eq_ignore_ascii_case(only))
        );
        if self.used.is_empty() || legacy_alone {
            return None;
        }
        Some(set_token(&self.used))
    }

    /// Read the inventory with `nvidia-smi` through `inventory`, sort the
    /// GPUs for `options` and `choice`, and, on a host that lists more than
    /// one GPU, record what was read for [`GpuSetFacts::cached`]. A cache
    /// that cannot be written is left as it was: it is only a shortcut.
    pub fn detect(
        state_dir: &Path,
        host: &HostFacts,
        inventory: &dyn GpuInventory,
        options: EligibilityOptions,
        choice: &GpuChoice,
    ) -> io::Result<DetectedGpus> {
        let devices = inventory.devices()?;
        let details = inventory.details().ok();
        let selection = LLAMA_GPU.select_all(&devices, details.as_deref(), options, choice);
        if devices.len() > 1 {
            let record = InventoryRecord::new(host, &devices, details.as_deref());
            let _ = write_record(
                &state_dir.join(GPU_INVENTORY_DIRECTORY),
                GPU_INVENTORY_FILE,
                &record,
                MAX_GPU_INVENTORY_BYTES,
                InventoryRecord::validate,
            );
        }
        Ok(DetectedGpus {
            devices,
            details,
            selection,
            choice: choice.clone(),
        })
    }

    /// The set a launch on this host would use, from `host`'s `/proc` facts
    /// and the inventory cache, without running `nvidia-smi`. A host that
    /// lists at most one GPU reads nothing more and uses no set token. On
    /// one that lists several, the cache must name exactly the GPUs `/proc`
    /// lists and the same driver; otherwise the set is
    /// [`GpuFacts::Unknown`] until [`GpuSetFacts::detect`] runs.
    pub fn cached(
        state_dir: &Path,
        host: &HostFacts,
        options: EligibilityOptions,
        choice: &GpuChoice,
    ) -> GpuFacts {
        let linux = match (GpuFacts::unread(host), host.linux()) {
            (GpuFacts::Unknown, Some(linux)) => linux,
            (unread, _) => return unread,
        };
        let Some(listed) = linux
            .gpus
            .iter()
            .map(|gpu| gpu.uuid.as_deref().map(lowercase_uuid))
            .collect::<Option<BTreeSet<String>>>()
        else {
            return GpuFacts::Unknown;
        };
        let record = match read_record::<InventoryRecord>(
            &state_dir.join(GPU_INVENTORY_DIRECTORY),
            GPU_INVENTORY_FILE,
            MAX_GPU_INVENTORY_BYTES,
            InventoryRecord::validate,
        ) {
            Ok(Some(record)) => record,
            Ok(None) | Err(_) => return GpuFacts::Unknown,
        };
        let cached: BTreeSet<String> = record
            .devices
            .iter()
            .map(|device| lowercase_uuid(&device.uuid))
            .collect();
        if cached != listed || record.driver != linux.driver {
            return GpuFacts::Unknown;
        }
        let (devices, details) = record.facts();
        let selection = LLAMA_GPU.select_all(&devices, details.as_deref(), options, choice);
        GpuFacts::Known(Self::of(&selection))
    }
}

/// What a receipt lookup knows about the GPUs a launch uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuFacts {
    /// The set is known. Hosts without NVIDIA GPUs, and hosts that list
    /// one, know it without reading anything.
    Known(GpuSetFacts),
    /// The host lists several GPUs and the set is not known: the
    /// inventory cache is missing or outdated, or `nvidia-smi` could not be
    /// read. A profile then carries no set token, and
    /// [`CapacityTarget::lookup`](crate::capacity::CapacityTarget::lookup)
    /// finds no receipt for it, since the legacy GPU's could have been
    /// measured on other GPUs than the launch uses.
    Unknown,
}

impl Default for GpuFacts {
    /// A host whose launch needs no set token.
    fn default() -> Self {
        Self::Known(GpuSetFacts::default())
    }
}

impl GpuFacts {
    /// The set on `host` without reading the inventory: known on a host
    /// without NVIDIA GPUs or with one listed, whose launch needs no set
    /// token, and [`GpuFacts::Unknown`] on one that lists several.
    pub fn unread(host: &HostFacts) -> Self {
        match host.linux() {
            None => Self::default(),
            Some(linux) if linux.gpus.len() <= 1 => Self::Known(GpuSetFacts {
                listed: linux.gpus.len(),
                ..GpuSetFacts::default()
            }),
            Some(_) => Self::Unknown,
        }
    }

    /// The cached set for `settings` on `host`: managed llama.cpp reads it
    /// with [`GpuSetFacts::cached`], and every other backend uses none.
    pub fn cached_for(settings: &Settings, state_dir: &Path, host: &HostFacts) -> Self {
        match &settings.execution {
            ExecutionSettings::ManagedLlamaCpp(managed) => GpuSetFacts::cached(
                state_dir,
                host,
                managed.gpu_options(),
                &settings.capacity.gpus,
            ),
            _ => Self::default(),
        }
    }

    /// The backend revision word for the set, if it needs one.
    pub fn token(&self) -> Option<String> {
        match self {
            Self::Known(set) => set.token(),
            Self::Unknown => None,
        }
    }

    /// The set, when it is known.
    pub fn known(&self) -> Option<&GpuSetFacts> {
        match self {
            Self::Known(set) => Some(set),
            Self::Unknown => None,
        }
    }
}

/// What [`GpuSetFacts::detect`] read: the device rows, the best-effort
/// details when they could be read, and every GPU sorted for the options
/// and `choice`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedGpus {
    pub devices: Vec<GpuDevice>,
    pub details: Option<Vec<GpuDetails>>,
    pub selection: GpuSelection,
    /// The choice the selection was sorted for.
    pub choice: GpuChoice,
}

impl DetectedGpus {
    /// The set the selection launches on.
    pub fn facts(&self) -> GpuSetFacts {
        GpuSetFacts::of(&self.selection)
    }
}

/// The backend revision word that names the GPUs `used`, in CUDA order,
/// whether or not a launch on them needs one: the count and the first 8
/// hexadecimal digits of SHA-256 over `quip-gpu-set-v1\n` and `uuid\n` for
/// each GPU, its UUID in lowercase.
pub(crate) fn set_token(used: &[String]) -> String {
    let mut digest = Sha256::new();
    digest.update(GPU_SET_DIGEST.as_bytes());
    for uuid in used {
        digest.update(lowercase_uuid(uuid).as_bytes());
        digest.update(b"\n");
    }
    let mut hex = String::with_capacity(8);
    for byte in &digest.finalize()[..4] {
        let _ = write!(hex, "{byte:02x}");
    }
    format!("{GPU_TOKEN_PREFIX}{}-{hex}", used.len())
}

/// `backend_revision` without its ` gpus:` word, and that word. Words are
/// read by prefix, so their order does not matter.
pub(crate) fn split_gpu_token(revision: &str) -> (String, Option<&str>) {
    let mut token = None;
    let rest: Vec<&str> = revision
        .split(' ')
        .filter(|word| {
            let is_token = word.starts_with(GPU_TOKEN_PREFIX);
            if is_token {
                token = Some(*word);
            }
            !is_token
        })
        .collect();
    (rest.join(" "), token)
}

/// How many GPUs a ` gpus:` word names: 1 without one.
pub(crate) fn token_gpu_count(token: Option<&str>) -> Option<u32> {
    match token {
        None => Some(1),
        Some(token) => token
            .strip_prefix(GPU_TOKEN_PREFIX)?
            .split_once('-')?
            .0
            .parse()
            .ok(),
    }
}

/// `<state>/capacity/gpus.json`: the GPU rows `nvidia-smi` printed at the
/// last [`GpuSetFacts::detect`], with the `/proc` driver version that
/// read them.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryRecord {
    schema_version: u32,
    read_at_ms: u64,
    /// `/proc/driver/nvidia/version`'s version when the rows were read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    driver: Option<String>,
    devices: Vec<CachedDevice>,
    /// Absent when the best-effort query failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    details: Option<Vec<CachedDetails>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CachedDevice {
    uuid: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compute_cap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_total_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    driver: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CachedDetails {
    uuid: String,
    /// The name `nvidia-smi` prints, such as `Exclusive_Process`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compute_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mig_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pci_bus_id: Option<String>,
}

impl InventoryRecord {
    fn new(host: &HostFacts, devices: &[GpuDevice], details: Option<&[GpuDetails]>) -> Self {
        Self {
            schema_version: GPU_INVENTORY_SCHEMA_VERSION,
            read_at_ms: crate::now_ms(),
            driver: host.linux().and_then(|linux| linux.driver.clone()),
            devices: devices
                .iter()
                .map(|device| CachedDevice {
                    uuid: device.uuid.clone(),
                    name: device.name.clone(),
                    compute_cap: device.compute_capability.clone(),
                    memory_total_mib: device.memory_total_mib,
                    driver: device.driver.clone(),
                })
                .collect(),
            details: details.map(|details| {
                details
                    .iter()
                    .map(|row| CachedDetails {
                        uuid: row.uuid.clone(),
                        compute_mode: row.compute_mode.map(|mode| mode.name().to_owned()),
                        mig_enabled: row.mig_enabled,
                        display_active: row.display_active,
                        index: row.index,
                        pci_bus_id: row.pci_bus_id.clone(),
                    })
                    .collect()
            }),
        }
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != GPU_INVENTORY_SCHEMA_VERSION {
            return Err("unsupported GPU inventory schema");
        }
        let uuids = self
            .devices
            .iter()
            .map(|device| &device.uuid)
            .chain(self.details.iter().flatten().map(|details| &details.uuid));
        if self.devices.is_empty() || !uuids.into_iter().all(|uuid| valid_uuid(uuid)) {
            return Err("GPU inventory names a malformed GPU");
        }
        Ok(())
    }

    /// The rows as the inventory returned them.
    fn facts(&self) -> (Vec<GpuDevice>, Option<Vec<GpuDetails>>) {
        let devices = self
            .devices
            .iter()
            .map(|device| GpuDevice {
                uuid: device.uuid.clone(),
                name: device.name.clone(),
                compute_capability: device.compute_cap.clone(),
                memory_total_mib: device.memory_total_mib,
                driver: device.driver.clone(),
            })
            .collect();
        let details = self.details.as_ref().map(|details| {
            details
                .iter()
                .map(|row| GpuDetails {
                    uuid: row.uuid.clone(),
                    compute_mode: row.compute_mode.as_deref().and_then(compute_mode),
                    mig_enabled: row.mig_enabled,
                    display_active: row.display_active,
                    index: row.index,
                    pci_bus_id: row.pci_bus_id.clone(),
                })
                .collect()
        });
        (devices, details)
    }
}

/// The compute mode `nvidia-smi` prints as `name`.
fn compute_mode(name: &str) -> Option<ComputeMode> {
    [
        ComputeMode::Default,
        ComputeMode::ExclusiveThread,
        ComputeMode::ExclusiveProcess,
        ComputeMode::Prohibited,
    ]
    .into_iter()
    .find(|mode| mode.name() == name)
}

#[cfg(test)]
mod tests;
