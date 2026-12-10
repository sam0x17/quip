//! What Quip's managed backends require of a host.

use super::gpu::{ComputeMode, GpuDetails, GpuDevice, driver_version};

/// The GPUs the pinned llama.cpp build can use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuRequirements {
    /// How messages name the qualified GPU, with its article, such as
    /// `an RTX 4090`.
    pub label: &'static str,
    /// The models qualified with this build, as `nvidia-smi` names them.
    pub qualified_models: &'static [&'static str],
    /// The compute capabilities of the pinned binary's verified kernels.
    pub compute_capabilities: &'static [&'static str],
    pub min_memory_mib: u64,
    /// Such as `570.124.06`.
    pub min_driver: &'static str,
}

/// The pinned llama.cpp build's GPU: its CUDA kernels were verified for
/// compute 8.9, and the RTX 4090 is the qualified card.
pub const LLAMA_GPU: GpuRequirements = GpuRequirements {
    label: "an RTX 4090",
    qualified_models: &["NVIDIA GeForce RTX 4090"],
    compute_capabilities: &["8.9"],
    min_memory_mib: 24_000,
    min_driver: "570.124.06",
};

/// A requirement one GPU does not meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuShortfall {
    ComputeCapability,
    Memory,
    Driver,
    MigEnabled,
    /// Its compute mode allows no CUDA context.
    ComputeProhibited,
}

impl GpuRequirements {
    /// What `device` lacks, with its best-effort `details` when they could be
    /// read. Unknown details are never a shortfall. A model outside the
    /// qualified list is not a shortfall either; see
    /// [`GpuRequirements::is_qualified_model`].
    pub fn shortfalls(
        &self,
        device: &GpuDevice,
        details: Option<&GpuDetails>,
    ) -> Vec<GpuShortfall> {
        let mut shortfalls = Vec::new();
        if !device
            .compute_capability
            .as_deref()
            .is_some_and(|capability| self.compute_capabilities.contains(&capability))
        {
            shortfalls.push(GpuShortfall::ComputeCapability);
        }
        if !device
            .memory_total_mib
            .is_some_and(|memory| memory >= self.min_memory_mib)
        {
            shortfalls.push(GpuShortfall::Memory);
        }
        if !device
            .driver
            .as_deref()
            .and_then(driver_version)
            .zip(driver_version(self.min_driver))
            .is_some_and(|(driver, minimum)| driver >= minimum)
        {
            shortfalls.push(GpuShortfall::Driver);
        }
        if details.is_some_and(|details| details.mig_enabled == Some(true)) {
            shortfalls.push(GpuShortfall::MigEnabled);
        }
        if details.is_some_and(|details| details.compute_mode == Some(ComputeMode::Prohibited)) {
            shortfalls.push(GpuShortfall::ComputeProhibited);
        }
        shortfalls
    }

    pub fn is_qualified_model(&self, name: &str) -> bool {
        self.qualified_models.contains(&name)
    }

    /// The device meets every required field and is a qualified model.
    pub fn qualifies(&self, device: &GpuDevice) -> bool {
        self.is_qualified_model(&device.name) && self.shortfalls(device, None).is_empty()
    }
}
