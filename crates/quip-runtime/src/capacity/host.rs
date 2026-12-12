//! What this host is and whether Quip's managed inference can run on it.
//!
//! [`HostFacts`] holds the hardware facts every process on a host reads the
//! same way: sysctl values on a Mac, and `/proc` files on Linux. The host
//! fingerprint digests them, so a daemon and a later `quip doctor` agree
//! about a receipt. Detection runs no subprocess and never creates a CUDA
//! context. It is cheap, so callers detect again instead of caching: a Mac's
//! GPU wired limit can change while the daemon runs.
//!
//! Facts that differ between processes or over time are read separately,
//! as inputs to a budget: a process's cgroup memory limits, free memory,
//! swap, pressure, I/O counters, page-cache residency and footprint, and the
//! GPU inventory from `nvidia-smi`. [`Eligibility`] checks the facts and the
//! GPU inventory against each managed backend's requirements.

pub mod choice;
mod command;
pub mod eligibility;
pub mod gpu;
pub mod inventory;
pub mod linux;
pub mod mac;

pub use command::TOOL_TIMEOUT;
pub use eligibility::{
    Eligibility, EligibilityOptions, ExcludedGpu, Exclusion, GpuChoice, GpuFound, GpuRequirements,
    GpuSelection, GpuShortfall, GpuVerdict, HostIneligible, LLAMA_GPU, LLAMA_SYSTEM_MEMORY_BYTES,
    Machine, OMLX_MACOS_MAJOR, OMLX_UNIFIED_MEMORY_BYTES, Requirement, SelectedGpu,
};
pub use gpu::{GpuInventory, NvidiaSmi};
pub use inventory::{DetectedGpus, GpuFacts, GpuSetFacts};
pub use linux::{LinuxFacts, LinuxRoot};
pub use mac::{MacFacts, MacSysctls};

use super::HostFact;

/// How a long-running process reads the host facts each time it builds a
/// capacity target: [`HostFacts::detect`] in the daemon's engine plans, and
/// facts that change between launches in tests.
pub(crate) type ReadHostFacts = std::sync::Arc<dyn Fn() -> HostFacts + Send + Sync>;

/// The hardware facts of this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostFacts {
    /// `std::env::consts::OS` of this build, such as `macos`.
    pub os: String,
    /// `std::env::consts::ARCH` of this build, such as `aarch64`.
    pub arch: String,
    pub platform: PlatformFacts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformFacts {
    Mac(MacFacts),
    Linux(LinuxFacts),
    Other,
}

impl HostFacts {
    /// Read the facts now. A Mac reads six sysctl values and Linux a few
    /// `/proc` files, so callers detect again whenever they need the facts.
    pub fn detect() -> Self {
        #[cfg(target_os = "macos")]
        let platform = PlatformFacts::Mac(MacFacts::from_sysctls(&MacSysctls::read()));
        #[cfg(target_os = "linux")]
        let platform = PlatformFacts::Linux(LinuxRoot::system().facts());
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let platform = PlatformFacts::Other;
        Self {
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            platform,
        }
    }

    pub fn mac(&self) -> Option<&MacFacts> {
        match &self.platform {
            PlatformFacts::Mac(mac) => Some(mac),
            _ => None,
        }
    }

    pub fn linux(&self) -> Option<&LinuxFacts> {
        match &self.platform {
            PlatformFacts::Linux(linux) => Some(linux),
            _ => None,
        }
    }

    /// The facts the host fingerprint digests: the platform, memory,
    /// processor, OS major version and GPU wired limit on a Mac, and the
    /// memory in whole GiB, processor, GPU models and UUIDs sorted by UUID,
    /// and NVIDIA driver on Linux. Absent facts are left out.
    pub fn fingerprint_facts(&self) -> Vec<HostFact> {
        let mut facts = vec![
            HostFact::new("os", &self.os),
            HostFact::new("arch", &self.arch),
        ];
        match &self.platform {
            PlatformFacts::Mac(mac) => {
                let text = [
                    ("hw.model", mac.model.clone()),
                    ("machdep.cpu.brand_string", mac.chip.clone()),
                    (
                        "hw.memsize",
                        mac.memory_bytes.map(|bytes| bytes.to_string()),
                    ),
                    (
                        "macos_major",
                        mac.macos_major().map(|major| major.to_string()),
                    ),
                    (
                        "iogpu.wired_limit_mb",
                        mac.wired_limit_mb.map(|limit| limit.to_string()),
                    ),
                ];
                for (name, value) in text {
                    if let Some(value) = value {
                        facts.push(HostFact::new(name, value));
                    }
                }
            }
            PlatformFacts::Linux(linux) => {
                if let Some(kib) = linux.memory_total_kib {
                    // Kernel reservations shift MemTotal slightly between boots.
                    facts.push(HostFact::new(
                        "memory_gib",
                        kib.div_ceil(1024 * 1024).to_string(),
                    ));
                }
                if let Some(cpu) = &linux.cpu {
                    facts.push(HostFact::new("cpu", cpu));
                }
                let mut gpus: Vec<(&str, &str)> = linux
                    .gpus
                    .iter()
                    .map(|gpu| (gpu.uuid.as_deref().unwrap_or_default(), gpu.model.as_str()))
                    .collect();
                gpus.sort();
                for (index, (uuid, model)) in gpus.into_iter().enumerate() {
                    facts.push(HostFact::new(format!("gpu.{index}.model"), model));
                    if !uuid.is_empty() {
                        facts.push(HostFact::new(format!("gpu.{index}.uuid"), uuid));
                    }
                }
                if let Some(driver) = &linux.driver {
                    facts.push(HostFact::new("driver", driver));
                }
            }
            PlatformFacts::Other => {}
        }
        facts
    }
}

#[cfg(test)]
mod tests;
