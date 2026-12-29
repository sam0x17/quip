//! Worker VRAM at full offload: `V(ctx) = weights + projector + overhead(ctx)`,
//! and each GPU's share when the model is split by layers.

use super::{MIB, MINIMUM_CONTEXT, SplitEstimate, largest_context, split::PipelineMode};
use crate::capacity::{OverheadPoint, VramFit};
use quip_models::catalog::{
    CASCADE_GGUF_ARCHITECTURE, LLAMA_CPP_B13805_REVISION, LLAMA_CPP_CANDIDATE_REVISION,
    LayerLayout, MUSE_GGUF_ARCHITECTURE, NANO_GGUF_ARCHITECTURE, QWEN4_GGUF_ARCHITECTURE,
    QuantEngine, QuantTier, TierFileRole,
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
/// These are planning estimates, measured or derived from the architecture. They
/// choose what to download and where a probe starts, and never set a limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverheadEstimate {
    /// The `general.architecture` the estimate applies to.
    pub architecture: &'static str,
    /// The llama.cpp revision the estimate applies to.
    pub backend_revision: &'static str,
    /// Measured `(context tokens, bytes)`, ascending. Between points the
    /// overhead is linear; below the first it is the first point.
    pub points: &'static [(u64, u64)],
    /// From the last point up: `base_bytes + bytes_per_token × context`.
    pub base_bytes: u64,
    pub bytes_per_token: u64,
    /// The KV cache of one attention block per context token, part of the
    /// overhead. A layer split puts each attention block's KV cache on that
    /// block's GPU and replicates the rest of the overhead on every GPU.
    pub kv_bytes_per_attention_block: u64,
    /// What the first GPU of a split holds less than the replicated
    /// overhead ([`Self::split_bytes`]).
    pub split_first_less_bytes: u64,
    /// What every later GPU of a split holds less than it.
    pub split_other_less_bytes: u64,
    /// Where the coefficients come from, for reports.
    pub source: &'static str,
}

/// Qwen4 on llama.cpp b13085, from the RTX 4090 qualification of
/// 2026-12-09: 672, 895 and 1,340 MiB at 8,192, 16,384 and 32,768 tokens,
/// and from 65,536 up 413.8 MiB plus 0.02629 MiB per token. The
/// qualification subtracted the GPU-resident bytes including the 464.2 MiB
/// prediction block, which b13085 does not allocate, so the block's bytes
/// are added back here: the weights term is what the engine allocates, and
/// the total is the qualification's. Of the overhead, the KV cache takes
/// 25,600 bytes per token, measured, over Qwen4's 10 attention blocks: the
/// attention and indexer keys of each, 2,560 bytes, which the two-GPU
/// qualification of 2026-12-12 confirmed per GPU (2,559.7 and 2,560.3 bytes
/// per token per attention block over seven loads).
///
/// Split across two RTX 4090s, each GPU held less than the overhead without
/// its KV cache that a split replicates: the first 45.3 MiB less, and the
/// second 308.9 MiB less. Each GPU holds the recurrent state of its own
/// blocks, about half of the 63 MiB, and only the first holds the
/// projector's compute buffer, which the one-GPU overhead counts. Both
/// fits also fall by about 15 bytes per token, at most 15 MiB at the model
/// limit, which the estimate leaves out so a share still grows with the
/// context. With these, each GPU of the seven split loads with and without
/// pipeline parallelism, from 262,144 to 831,488 tokens, held at most 27
/// MiB less than its prediction and never more.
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
    kv_bytes_per_attention_block: 2_560,
    split_first_less_bytes: 47_500_492,
    split_other_less_bytes: 323_905_126,
    source: "planning estimate from the RTX 4090 qualification of 2026-12-09",
};

/// Cascade 3 has six attention blocks. Each token in each block keeps
/// two heads of 128 F16 values for each of K and V. Budget an additional
/// 2 KiB per token for compute, plus 2 GiB per GPU for CUDA, the Mamba
/// state and fixed buffers until a probe measures this architecture.
pub(crate) const CASCADE_OVERHEAD: OverheadEstimate = OverheadEstimate {
    architecture: CASCADE_GGUF_ARCHITECTURE,
    backend_revision: LLAMA_CPP_CANDIDATE_REVISION,
    points: &[],
    base_bytes: 2 * super::GIB,
    bytes_per_token: 8 * 1024,
    kv_bytes_per_attention_block: 1024,
    split_first_less_bytes: 0,
    split_other_less_bytes: 0,
    source: "Cascade 3 planning estimate from the F16 KV layout and allowances for CUDA, recurrent state and compute",
};

// The pinned Muse snapshots use 13 global layers, with two 128-wide KV
// heads in F16. The other 39 layers use a fixed 2048-token sliding window.
// In addition to that window, allow 2 GiB per GPU for CUDA and buffers,
// and 2 KiB per token for compute until a local probe replaces this estimate.
const MUSE_OVERHEAD: OverheadEstimate = OverheadEstimate {
    architecture: MUSE_GGUF_ARCHITECTURE,
    backend_revision: LLAMA_CPP_B13805_REVISION,
    points: &[],
    base_bytes: 2 * super::GIB + 39 * 2048 * 1024,
    bytes_per_token: (13 + 2) * 1024,
    kv_bytes_per_attention_block: 1024,
    split_first_less_bytes: 0,
    split_other_less_bytes: 0,
    source: "Muse planning estimate from the F16 global and sliding KV caches plus CUDA and compute allowances",
};

// Nano has eight global layers. Each stores a 256-wide F16 key and
// value and a 128-wide indexer key. The remaining layers are recurrent.
const NANO_OVERHEAD: OverheadEstimate = OverheadEstimate {
    architecture: NANO_GGUF_ARCHITECTURE,
    backend_revision: LLAMA_CPP_B13805_REVISION,
    points: &[],
    base_bytes: 2 * super::GIB,
    bytes_per_token: 8 * 1280 + 2048,
    kv_bytes_per_attention_block: 1280,
    split_first_less_bytes: 0,
    split_other_less_bytes: 0,
    source: "Nano planning estimate from the F16 KV and indexer caches plus CUDA, recurrent and compute allowances",
};

/// Every overhead estimate Quip has, by architecture and backend revision.
pub const OVERHEAD_ESTIMATES: [OverheadEstimate; 4] = [
    QWEN4_B13085_OVERHEAD,
    CASCADE_OVERHEAD,
    MUSE_OVERHEAD,
    NANO_OVERHEAD,
];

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

    /// The overhead at `context` tokens without the KV cache of `layout`'s
    /// attention blocks: the CUDA context, compute buffers, recurrent state
    /// and the measured margin.
    fn without_kv(&self, layout: &LayerLayout, context: u64) -> u64 {
        let kv = self
            .kv_bytes_per_attention_block
            .saturating_mul(layout.attention_blocks.len() as u64)
            .saturating_mul(context);
        self.bytes(context).saturating_sub(kv)
    }

    /// The overhead without its KV cache that a layer split replicates on
    /// every GPU at `context` tokens, before [`Self::split_bytes`] takes
    /// off what each GPU measured less.
    ///
    /// The plain difference does not always grow with the context: below
    /// the first measured point the overhead is flat while the KV cache
    /// grows, and Qwen4's measured overhead grows by 25,495 bytes per token
    /// from 32,768 to 65,536 tokens, less than its 25,600 of KV cache. A
    /// split's searches assume that each GPU's share grows with the
    /// context, so from the first measured point up this is the largest
    /// difference at any context from that point to `context`, at most
    /// 3.3 MiB above it, up to about 67,300 tokens for Qwen4. The
    /// difference is linear between points, so that largest value is at
    /// `context` or at a measured point. Below the first point, under the
    /// 32,768-token minimum of every plan, it is the plain difference.
    pub fn replicated_bytes(&self, layout: &LayerLayout, context: u64) -> u64 {
        self.points
            .iter()
            .map(|&(point, _)| point)
            .take_while(|point| *point <= context)
            .map(|point| self.without_kv(layout, point))
            .fold(self.without_kv(layout, context), u64::max)
    }

    /// The overhead without its KV cache on a GPU of a layer split at
    /// `context` tokens, the first GPU when `first`: what
    /// [`Self::replicated_bytes`] gives every GPU, less what that GPU held
    /// less on two RTX 4090s. A GPU between the first and the last is
    /// taken as the last: neither holds the projector's compute buffer, and
    /// with more GPUs each holds less of the recurrent state, so the
    /// prediction stays above what it holds. The difference is fixed, so
    /// the share still grows with the context.
    pub fn split_bytes(&self, layout: &LayerLayout, first: bool, context: u64) -> u64 {
        let less = if first {
            self.split_first_less_bytes
        } else {
            self.split_other_less_bytes
        };
        self.replicated_bytes(layout, context).saturating_sub(less)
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

/// What one GPU holds of a model split by layers, for
/// [`VramModel::predict_device`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceLoad {
    /// GPU-resident bytes of the allocated blocks on the GPU.
    pub block_bytes: u64,
    /// How many of those blocks hold KV cache.
    pub attention_blocks: u32,
    /// The first GPU holds the vision projector.
    pub projector: bool,
    /// The last GPU holds the output layer.
    pub output: bool,
    /// The pipeline mode of a split across several GPUs; `None` when one
    /// GPU holds the whole model. The first GPU of a split is the one that
    /// holds the projector.
    pub split: Option<PipelineMode>,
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
            ProjectorPlacement::Pinned => tier.linux_files()?.projector_bytes.gpu_resident,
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

    /// One GPU's predicted share of a worker split by layers at `context`
    /// tokens, where `layout` is the weights' layer layout:
    ///
    /// ```text
    /// P(C) = blocks + [first]·projector + [last]·output + A(C) + [split]·E(C) + k·C
    /// ```
    ///
    /// `A(C)` is the overhead without its KV cache
    /// ([`OverheadEstimate::split_bytes`] for each GPU of a split, which
    /// grows with the context from the first measured point up), `E(C)` the
    /// pipeline's copies of split inputs ([`PipelineMode::device_bytes`])
    /// and `k` the KV cache per token of the GPU's attention blocks. When
    /// one GPU holds everything, `A(C)` is the plain difference and this is
    /// [`Self::predict`] exactly, which grows with the context as the
    /// overhead does. A planning estimate, like the overhead it builds on.
    pub fn predict_device(&self, layout: &LayerLayout, load: &DeviceLoad, context: u64) -> u64 {
        self.predict_device_for(layout, load, context, SplitEstimate::single())
    }

    /// Forecast with explicit costs for the requested shape. KV and Q8
    /// conversion cover the pool. Compute covers the per-sequence window.
    /// The base estimate already includes one sequence of recurrent state
    /// and compute. Keep its conservative envelope and pipeline charges.
    pub fn predict_device_for(
        &self,
        layout: &LayerLayout,
        load: &DeviceLoad,
        context: u64,
        estimate: SplitEstimate,
    ) -> u64 {
        let n = u64::from(estimate.shape.sequences());
        let mut window = estimate.shape.compute_window(context);
        if estimate.shape != super::LinuxLayout::default() {
            // Search points below the minimum window must stay monotone
            // even where the base estimate has no short-context fit.
            window = window.max(MINIMUM_CONTEXT);
        }
        let (kv_block, conversion) = estimate
            .q8
            .map_or((self.overhead.kv_bytes_per_attention_block, 0), |q8| {
                (q8.kv_per_block_token, q8.conversion_per_token)
            });
        let kv = kv_block
            .saturating_mul(u64::from(load.attention_blocks))
            .saturating_add(conversion)
            .saturating_mul(context);
        let extra = estimate
            .extra_compute_per_token
            .saturating_mul(window)
            .saturating_add(estimate.extra_sequence)
            .saturating_mul(n - 1);
        let pipeline = load
            .split
            .map_or(0, |mode| mode.device_bytes(load.projector, context));
        let replicated = match load.split {
            Some(_) => self.overhead.split_bytes(layout, load.projector, window),
            None if estimate.shape == super::LinuxLayout::default() => {
                self.overhead.without_kv(layout, window)
            }
            None => self.overhead.replicated_bytes(layout, window),
        };
        load.block_bytes
            .saturating_add(if load.projector {
                self.projector_bytes
            } else {
                0
            })
            .saturating_add(if load.output { layout.output_bytes } else { 0 })
            .saturating_add(replicated)
            .saturating_add(pipeline)
            .saturating_add(extra)
            .saturating_add(kv)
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

/// Planning input for a worker with no other Quip allocation. The physical
/// reserve stays outside the allocation, and creep must fit inside it.
/// Keep sensor readings unchanged for the measurement and its report.
pub(crate) fn free_for_limit(free_bytes: u64, limit_mib: Option<u64>) -> u64 {
    limit_mib.map_or(free_bytes, |limit| {
        free_bytes.min(
            limit
                .saturating_mul(super::MIB)
                .saturating_add(GPU_RESERVE_BYTES),
        )
    })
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
