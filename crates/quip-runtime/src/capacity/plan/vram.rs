//! Worker VRAM at full offload: `V(ctx) = weights + projector + overhead(ctx)`.

use super::{MIB, largest_context};
use crate::capacity::{OverheadPoint, VramFit};
use quip_models::catalog::{
    LLAMA_CPP_CANDIDATE_REVISION, QWEN4_GGUF_ARCHITECTURE, QuantEngine, QuantTier, TierFileRole,
};

/// GPU memory left free beside the worker: llama.cpp's fit target and the
/// qualification's rule.
pub const GPU_RESERVE_BYTES: u64 = 1_024 * MIB;
/// The one-time growth of worker VRAM after the first request of a new
/// shape, measured at 18 to 20 MiB.
pub const GPU_CREEP_BYTES: u64 = 32 * MIB;

/// The Qwen4 GGUF files' multi-token prediction block, `blk.40`, which the
/// pinned build does not allocate with speculative decoding off.
const QWEN4_MTP_BYTES: u64 = 486_792_192;
const QWEN4_LINEAR_BASE_BYTES: u64 = 433_900_339 + QWEN4_MTP_BYTES;
const QWEN4_BYTES_PER_TOKEN: u64 = 27_567;

/// The context overhead of one architecture on one backend build: KV cache,
/// compute buffers and the CUDA context, everything the worker allocates
/// beyond the weights and projector.
///
/// These are planning estimates, fitted to one qualification run. They
/// choose what to download and where a probe starts, and never set a limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverheadEstimate {
    /// The `general.architecture` the estimate applies to.
    pub architecture: &'static str,
    /// The llama.cpp revision it was measured on.
    pub backend_revision: &'static str,
    /// Measured `(context tokens, bytes)`, ascending. Between points the
    /// overhead is linear; below the first it is the first point.
    pub points: &'static [(u64, u64)],
    /// From the last point up: `base_bytes + bytes_per_token × context`.
    pub base_bytes: u64,
    pub bytes_per_token: u64,
    /// Where the coefficients come from, for reports.
    pub source: &'static str,
}

/// Qwen4 on llama.cpp b13085, from the RTX 4090 qualification of
/// 2026-12-09: 672, 895 and 1,340 MiB at 8,192, 16,384 and 32,768 tokens,
/// and from 65,536 up 413.8 MiB plus 0.02629 MiB per token. The
/// qualification subtracted the GPU-resident bytes including the 464.2 MiB
/// prediction block, which b13085 does not allocate, so the block's bytes
/// are added back here: the weights term is what the engine allocates, and
/// the total is the qualification's.
pub const QWEN4_B13085_OVERHEAD: OverheadEstimate = OverheadEstimate {
    architecture: QWEN4_GGUF_ARCHITECTURE,
    backend_revision: LLAMA_CPP_CANDIDATE_REVISION,
    points: &[
        (8_192, 672 * MIB + QWEN4_MTP_BYTES),
        (16_384, 895 * MIB + QWEN4_MTP_BYTES),
        (32_768, 1_340 * MIB + QWEN4_MTP_BYTES),
        (
            65_536,
            QWEN4_LINEAR_BASE_BYTES + 65_536 * QWEN4_BYTES_PER_TOKEN,
        ),
    ],
    base_bytes: QWEN4_LINEAR_BASE_BYTES,
    bytes_per_token: QWEN4_BYTES_PER_TOKEN,
    source: "planning estimate from the RTX 4090 qualification of 2026-12-09",
};

/// Every overhead estimate Quip has, by architecture and backend revision.
pub const OVERHEAD_ESTIMATES: [OverheadEstimate; 1] = [QWEN4_B13085_OVERHEAD];

impl OverheadEstimate {
    /// The estimate for `architecture` on `backend_revision`.
    pub fn find(architecture: &str, backend_revision: &str) -> Option<Self> {
        OVERHEAD_ESTIMATES.into_iter().find(|estimate| {
            estimate.architecture == architecture && estimate.backend_revision == backend_revision
        })
    }

    /// The overhead at `context` tokens.
    pub fn bytes(&self, context: u64) -> u64 {
        let Some((&(first_context, first_bytes), _)) = self.points.split_first() else {
            return self.linear(context);
        };
        if context <= first_context {
            return first_bytes;
        }
        for pair in self.points.windows(2) {
            let ((low_context, low_bytes), (high_context, high_bytes)) = (pair[0], pair[1]);
            if context <= high_context {
                let span = u128::from(high_context - low_context);
                let rise = u128::from(high_bytes.saturating_sub(low_bytes));
                let step = rise * u128::from(context - low_context) / span;
                return low_bytes + step as u64;
            }
        }
        self.linear(context)
    }

    fn linear(&self, context: u64) -> u64 {
        self.base_bytes
            .saturating_add(self.bytes_per_token.saturating_mul(context))
    }

    /// The points and slope as a report records them.
    pub fn points(&self) -> Vec<OverheadPoint> {
        self.points
            .iter()
            .map(|&(context_tokens, bytes)| OverheadPoint {
                context_tokens,
                bytes,
            })
            .collect()
    }
}

/// Where the vision projector's tensors go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectorPlacement {
    /// The tier's own projector file, on the GPU, as Quip launches it.
    Pinned,
    /// A projector of this many GPU-resident bytes, such as a Q8 one.
    Gpu(u64),
    /// On the CPU: no GPU bytes, and slow image encoding.
    Cpu,
}

/// The VRAM a worker needs at full offload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VramModel {
    /// GPU-resident weight bytes the engine allocates: the tier's
    /// `gpu_resident_bytes` without the multi-token prediction block.
    pub weights_bytes: u64,
    pub projector_bytes: u64,
    pub overhead: OverheadEstimate,
}

impl VramModel {
    /// The model of a llama.cpp tier whose files record GPU-resident bytes;
    /// `None` for another engine's tier or one without those facts.
    pub fn for_tier(
        tier: &QuantTier,
        projector: ProjectorPlacement,
        overhead: OverheadEstimate,
    ) -> Option<Self> {
        if tier.format.engine() != QuantEngine::LlamaCpp {
            return None;
        }
        let weights = tier.file(TierFileRole::Weights)?;
        let projector_bytes = match projector {
            ProjectorPlacement::Pinned => tier.file(TierFileRole::Projector)?.gpu_resident_bytes?,
            ProjectorPlacement::Gpu(bytes) => bytes,
            ProjectorPlacement::Cpu => 0,
        };
        Some(Self {
            weights_bytes: weights.gpu_resident_bytes?.checked_sub(weights.mtp_bytes)?,
            projector_bytes,
            overhead,
        })
    }

    /// Weights and projector: what a second resident copy would need before
    /// any context.
    pub fn resident_bytes(&self) -> u64 {
        self.weights_bytes + self.projector_bytes
    }

    /// Predicted worker VRAM at `context` tokens.
    pub fn predict(&self, context: u64) -> u64 {
        self.resident_bytes() + self.overhead.bytes(context)
    }

    /// The largest context, a multiple of 4,096 tokens and at most `limit`,
    /// whose prediction fits in `available` bytes.
    pub fn ceiling(&self, available: u64, limit: u64) -> Option<u64> {
        largest_context(limit, |context| self.predict(context) <= available)
    }

    /// [`Self::ceiling`] with a 10% margin on the bytes left for context
    /// after the weights and projector.
    pub fn ceiling_with_margin(&self, available: u64, limit: u64) -> Option<u64> {
        let room = available.checked_sub(self.resident_bytes())?;
        let budget = room - room / 10;
        largest_context(limit, |context| self.overhead.bytes(context) <= budget)
    }

    /// The model as a report records it.
    pub fn fit(&self) -> VramFit {
        VramFit {
            weights_gpu_bytes: self.weights_bytes,
            projector_bytes: self.projector_bytes,
            overhead_points: self.overhead.points(),
            bytes_per_token: self.overhead.bytes_per_token,
        }
    }
}

/// The VRAM a worker may use on a GPU with `free_bytes` free and no Quip
/// worker: the free memory less the reserve and the creep allowance.
pub fn available_vram(free_bytes: u64) -> u64 {
    free_bytes.saturating_sub(GPU_RESERVE_BYTES + GPU_CREEP_BYTES)
}

/// The free memory a context needs: the prediction plus the reserve and
/// the creep allowance.
pub fn required_free_bytes(model: &VramModel, context: u64) -> u64 {
    model.predict(context) + GPU_RESERVE_BYTES + GPU_CREEP_BYTES
}
