//! Choose the quantization tier to install before anything is downloaded.

use super::{
    GRANULARITY, MINIMUM_CONTEXT, QUALITY_FLOOR, largest_context, mib_ceil, mib_floor, mib_round,
    split::{
        LayerLayout, PipelineMode, SPLIT_DRIVER_ALLOWANCE_BYTES, SplitDevice, SplitPlan, plan_split,
    },
    vram::{
        DeviceLoad, GPU_CREEP_BYTES, GPU_RESERVE_BYTES, OverheadEstimate, ProjectorPlacement,
        VramModel, available_vram, free_for_limit, required_free_bytes,
    },
};
use crate::capacity::{QuantizationCandidate, grouped};
use quip_models::catalog::{QuantTier, TierFileRole, sort_ladder};
use std::fmt;

/// One GPU the plan may put the model on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceFree {
    pub uuid: String,
    /// Such as `GPU 1 (GPU-f3a81c52…)`, for texts that name the GPU.
    pub label: String,
    /// `memory.total`, which a split across several GPUs is planned from;
    /// `None` when `nvidia-smi` does not report it, which leaves no split to
    /// plan. On one GPU it distinguishes a permanently unfit tier from a
    /// temporary shortage of free memory.
    pub memory_total_mib: Option<u64>,
    /// `memory.free` with no Quip worker on it.
    pub free_bytes: u64,
}

/// What the quantization plan needs besides the ladder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuantizationInputs {
    /// The GPUs the model would use, in CUDA order. With more than one the
    /// model is split by layers across them.
    pub devices: Vec<DeviceFree>,
    /// The model's own context limit, the catalog's, never a context pin:
    /// a split's counts depend on it ([`plan_split`]).
    pub model_limit: u64,
    pub projector: ProjectorPlacement,
    pub overhead: OverheadEstimate,
    /// The pipeline mode of a split across several GPUs.
    pub pipeline: PipelineMode,
}

/// The tier the plan installs and its predicted ceiling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierChoice {
    pub tier: String,
    pub context_tokens: u64,
    /// Predicted worker VRAM at that context; across several GPUs, the sum
    /// of their shares.
    pub predicted_bytes: u64,
    pub model: VramModel,
    /// How the tier splits across several GPUs; `None` on one.
    pub split: Option<TierSplit>,
}

/// A chosen tier's layer split across several GPUs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierSplit {
    /// The static split, planned from the GPUs' total memory.
    pub plan: SplitPlan,
    /// Each GPU's memory at the chosen context, in CUDA order.
    pub devices: Vec<DevicePrediction>,
    /// The CUDA index of the GPU whose memory stops the context from
    /// growing by another 4,096 tokens; `None` when the model limit does.
    pub limited_by: Option<usize>,
    /// The tier's layer layout the split divides.
    pub layout: &'static LayerLayout,
}

impl TierSplit {
    /// Each GPU's predicted share at `context` tokens with `model`, the
    /// tier's model, in CUDA order: at the chosen context, or a context
    /// pin below it.
    pub fn predict_at(&self, model: &VramModel, context: u64) -> Vec<u64> {
        self.plan
            .devices
            .iter()
            .map(|share| model.predict_device(self.layout, &share.load, context))
            .collect()
    }
}

/// One GPU's memory at a split's chosen context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevicePrediction {
    pub uuid: String,
    pub label: String,
    pub free_bytes: u64,
    /// The free memory less the reserve and the creep allowance.
    pub available_bytes: u64,
    /// The GPU's predicted share.
    pub predicted_bytes: u64,
}

/// Every tier's verdict and the choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuantizationPlan {
    /// The GPUs' free memory, summed over them.
    pub free_bytes: u64,
    /// The VRAM a worker may use: free memory less the 1,024 MiB reserve
    /// and the 32 MiB creep allowance, summed over the GPUs.
    pub available_bytes: u64,
    /// Best quality first.
    pub candidates: Vec<QuantizationCandidate>,
    /// The chosen pinned tier, or the exact requirement no pinned tier
    /// meets, which setup prints before any download.
    pub chosen: Result<TierChoice, NoTier>,
}

/// Why the plan chooses no tier: what the pinned tier with the smallest
/// footprint, the one most likely to fit, lacks. Its text is the
/// requirement, which `quip probe --plan` prints after `Cannot run:`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoTier {
    /// The tier fits once enough GPU memory is free. `requirement` starts
    /// with `needs` and names the tier, such as `needs 20,081 MiB of free
    /// GPU memory for a 32,768-token context with Q3_K_M (…); this GPU has
    /// 14,950 MiB free`.
    Busy { tier: String, requirement: String },
    /// The same for a split: one GPU, `gpu` (such as `GPU 1
    /// (GPU-f3a81c52…)`), needs `need_mib` of free memory for its share of
    /// the minimum context. `requirement` reads `needs 10,393 MiB of free
    /// memory on GPU 1 (…) for its share of a 32,768-token context with
    /// Q3_K_M; it has 9,872 MiB free`.
    BusyShare {
        tier: String,
        gpu: String,
        need_mib: u64,
        requirement: String,
    },
    /// No free memory would let these GPUs hold the tier: a GPU's share is
    /// larger than its total memory, a GPU's total memory is unknown, or
    /// the tier has no per-layer sizes for a split. `requirement` has the
    /// same shape, such as `needs 12,279 MiB of memory on GPU 0 (…) for its
    /// share of a 32,768-token context with Q3_K_M, more than its 8,192 MiB
    /// in total`.
    Unfit { tier: String, requirement: String },
    /// No tier of the ladder has download pins for llama.cpp.
    Unpinned,
}

impl fmt::Display for NoTier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy { requirement, .. }
            | Self::BusyShare { requirement, .. }
            | Self::Unfit { requirement, .. } => formatter.write_str(requirement),
            Self::Unpinned => formatter
                .write_str("no quantization tier of this model has download pins for llama.cpp"),
        }
    }
}

/// A tier's split across several GPUs, once its layout and every GPU's
/// total memory are known.
struct Split {
    layout: &'static LayerLayout,
    /// The GPUs with their total memory, in CUDA order.
    devices: Vec<SplitDevice>,
    plan: SplitPlan,
}

struct Evaluated<'a> {
    tier: &'a QuantTier,
    model: Option<VramModel>,
    /// Across several GPUs: the tier's split, `None` without a layer
    /// layout or a GPU's total memory.
    split: Option<Split>,
    /// Predicted ceiling, when the tier fits its minimum context.
    ceiling: Option<u64>,
    /// The ceiling after a 10% margin on the bytes left for context.
    margin_ceiling: u64,
}

impl Evaluated<'_> {
    fn eligible(&self) -> bool {
        self.ceiling.is_some()
    }
}

/// The GPUs of one plan and the memory each leaves a worker.
struct Gpus<'a> {
    inputs: &'a QuantizationInputs,
    limits_mib: &'a [Option<u64>],
    available: Vec<u64>,
}

impl Gpus<'_> {
    fn split(&self) -> bool {
        self.inputs.devices.len() > 1
    }

    /// The one GPU's free memory, or nothing without one.
    fn single_free(&self) -> u64 {
        self.inputs
            .devices
            .first()
            .map_or(0, |device| device.free_bytes)
    }

    /// `{n} tokens`, with the GPU count across several.
    fn tokens(&self, tokens: u64) -> String {
        if self.split() {
            format!(
                "{} tokens on {} GPUs",
                grouped(tokens),
                self.inputs.devices.len()
            )
        } else {
            format!("{} tokens", grouped(tokens))
        }
    }

    fn evaluate<'t>(&self, tier: &'t QuantTier) -> Evaluated<'t> {
        let inputs = self.inputs;
        let model = VramModel::for_tier(tier, inputs.projector, inputs.overhead);
        if !self.split() {
            let available = self.available.first().copied().unwrap_or(0);
            let fits = |model: &VramModel| {
                inputs.model_limit >= MINIMUM_CONTEXT && model.predict(MINIMUM_CONTEXT) <= available
            };
            let ceiling = model
                .filter(fits)
                .and_then(|model| model.ceiling(available, inputs.model_limit));
            let margin_ceiling = model
                .filter(|_| ceiling.is_some())
                .and_then(|model| model.ceiling_with_margin(available, inputs.model_limit))
                .unwrap_or(0);
            return Evaluated {
                tier,
                model,
                split: None,
                ceiling,
                margin_ceiling,
            };
        }
        let split = model.and_then(|model| {
            let layout = layer_layout(tier)?;
            let devices = inputs
                .devices
                .iter()
                .zip(self.limits_mib)
                .map(|(device, &limit)| {
                    Some(
                        SplitDevice {
                            uuid: device.uuid.clone(),
                            memory_total_mib: device.memory_total_mib?,
                        }
                        .with_limit(limit),
                    )
                })
                .collect::<Option<Vec<_>>>()?;
            let plan = plan_split(
                &devices,
                layout,
                model.projector_bytes,
                &inputs.overhead,
                inputs.pipeline,
                inputs.model_limit,
            );
            Some(Split {
                layout,
                devices,
                plan,
            })
        });
        let ceiling = model.zip(split.as_ref()).and_then(|(model, split)| {
            split.plan.static_ceiling?;
            largest_context(inputs.model_limit, |context| {
                self.headroom(&model, split, context)
                    .all(|slack| slack >= 0)
            })
            .filter(|context| *context >= MINIMUM_CONTEXT)
        });
        let margin_ceiling = model
            .zip(split.as_ref())
            .filter(|_| ceiling.is_some())
            .and_then(|(model, split)| self.margin_ceiling(&model, split))
            .unwrap_or(0);
        Evaluated {
            tier,
            model,
            split,
            ceiling,
            margin_ceiling,
        }
    }

    /// Each GPU's available memory less its predicted share at `context`.
    fn headroom(
        &self,
        model: &VramModel,
        split: &Split,
        context: u64,
    ) -> impl Iterator<Item = i128> {
        split
            .plan
            .devices
            .iter()
            .zip(&self.available)
            .map(move |(share, &available)| {
                i128::from(available)
                    - i128::from(model.predict_device(split.layout, &share.load, context))
            })
    }

    /// The split's ceiling with a 10% margin on the bytes each GPU has left
    /// for context after its weights and projector.
    fn margin_ceiling(&self, model: &VramModel, split: &Split) -> Option<u64> {
        let budgets = split
            .plan
            .devices
            .iter()
            .zip(&self.available)
            .map(|(share, &available)| {
                let fixed = fixed_bytes(model, split.layout, &share.load);
                let room = available.checked_sub(fixed)?;
                Some((share.load, fixed, room - room / 10))
            })
            .collect::<Option<Vec<_>>>()?;
        largest_context(self.inputs.model_limit, |context| {
            budgets.iter().all(|(load, fixed, budget)| {
                model.predict_device(split.layout, load, context) - fixed <= *budget
            })
        })
    }

    fn choice(&self, tier: &Evaluated<'_>) -> TierChoice {
        let model = tier.model.expect("an eligible tier has a model");
        let context_tokens = tier.ceiling.expect("an eligible tier has a ceiling");
        let split = tier.split.as_ref().map(|split| {
            let devices: Vec<DevicePrediction> = split
                .plan
                .devices
                .iter()
                .zip(&self.inputs.devices)
                .zip(&self.available)
                .map(|((share, device), &available)| DevicePrediction {
                    uuid: device.uuid.clone(),
                    label: device.label.clone(),
                    free_bytes: device.free_bytes,
                    available_bytes: available,
                    predicted_bytes: model.predict_device(
                        split.layout,
                        &share.load,
                        context_tokens,
                    ),
                })
                .collect();
            let next = context_tokens + GRANULARITY;
            let limited_by = (next <= self.inputs.model_limit)
                .then(|| {
                    self.headroom(&model, split, next)
                        .enumerate()
                        .filter(|(_, slack)| *slack < 0)
                        .min_by_key(|(_, slack)| *slack)
                        .map(|(index, _)| index)
                })
                .flatten();
            TierSplit {
                plan: split.plan.clone(),
                devices,
                limited_by,
                layout: split.layout,
            }
        });
        TierChoice {
            tier: tier.tier.id.into(),
            context_tokens,
            predicted_bytes: split.as_ref().map_or_else(
                || model.predict(context_tokens),
                |split| {
                    split
                        .devices
                        .iter()
                        .map(|device| device.predicted_bytes)
                        .sum()
                },
            ),
            model,
            split,
        }
    }

    /// The ladder's reason for a tier that does not fit the minimum
    /// context: its exact requirement, or that it has no per-layer sizes
    /// for a split.
    fn requirement(&self, tier: &Evaluated<'_>, model: &VramModel) -> String {
        match &tier.split {
            None if self.split() && layer_layout(tier.tier).is_none() => no_layout(tier.tier),
            _ => self.refusal(tier, model).to_string(),
        }
    }

    /// Why a tier that does not fit the minimum context cannot be chosen.
    fn refusal(&self, tier: &Evaluated<'_>, model: &VramModel) -> NoTier {
        let id = tier.tier.id.to_owned();
        match &tier.split {
            None if self.split() => NoTier::Unfit {
                tier: id,
                requirement: self.unsplit(tier.tier),
            },
            None => {
                let need = model.predict(MINIMUM_CONTEXT) + GPU_CREEP_BYTES;
                if let Some(limit) = self.limits_mib.first().copied().flatten()
                    && need > limit.saturating_mul(super::MIB)
                {
                    return NoTier::Unfit {
                        tier: id,
                        requirement: format!(
                            "needs {} MiB within the GPU allocation for a {}-token context with {}. The limit is {} MiB",
                            grouped(mib_ceil(need)),
                            grouped(MINIMUM_CONTEXT),
                            tier.tier.id,
                            grouped(limit)
                        ),
                    };
                }
                let requirement = requirement(tier.tier, model, self.single_free());
                if let Some(total) = self
                    .inputs
                    .devices
                    .first()
                    .and_then(|gpu| gpu.memory_total_mib)
                    && required_free_bytes(model, MINIMUM_CONTEXT)
                        > total.saturating_mul(super::MIB)
                {
                    return NoTier::Unfit {
                        tier: id,
                        requirement: format!(
                            "{requirement} and only {} MiB in total",
                            grouped(total)
                        ),
                    };
                }
                NoTier::Busy {
                    tier: id,
                    requirement,
                }
            }
            Some(split) => {
                let (requirement, gpu, need) = self.split_requirement(tier.tier, model, split);
                if split.plan.static_ceiling.is_some() {
                    NoTier::BusyShare {
                        tier: id,
                        gpu,
                        need_mib: mib_ceil(need),
                        requirement,
                    }
                } else {
                    NoTier::Unfit {
                        tier: id,
                        requirement,
                    }
                }
            }
        }
    }

    /// Why `tier` has no split across the GPUs: it has no per-layer sizes,
    /// or `nvidia-smi` does not report a GPU's total memory, which a split
    /// is planned from.
    fn unsplit(&self, tier: &QuantTier) -> String {
        let gpus = self.inputs.devices.len();
        let unknown = self
            .inputs
            .devices
            .iter()
            .find(|device| device.memory_total_mib.is_none());
        match unknown {
            Some(device) if layer_layout(tier).is_some() => format!(
                "needs the total memory of {} to plan a split across {gpus} GPUs with {}, which \
                 nvidia-smi does not report",
                device.label, tier.id
            ),
            _ => format!(
                "needs per-layer sizes for a split across {gpus} GPUs with {}, which this \
                 release does not have",
                tier.id
            ),
        }
    }

    /// Why a split does not hold the minimum context: the share of the GPU
    /// that misses it by the most, against its total memory when no split
    /// fits the GPUs' sizes, and against its free memory otherwise.
    /// The text comes with the GPU's label and the bytes it needs.
    fn split_requirement(
        &self,
        tier: &QuantTier,
        model: &VramModel,
        split: &Split,
    ) -> (String, String, u64) {
        for ((share, device), &limit) in split
            .plan
            .devices
            .iter()
            .zip(&self.inputs.devices)
            .zip(self.limits_mib)
        {
            let need =
                model.predict_device(split.layout, &share.load, MINIMUM_CONTEXT) + GPU_CREEP_BYTES;
            if let Some(limit) = limit
                && need > limit.saturating_mul(super::MIB)
            {
                return (
                    format!(
                        "needs {} MiB within the allocation on {} for its share of a {}-token context with {}. The limit is {} MiB",
                        grouped(mib_ceil(need)),
                        device.label,
                        grouped(MINIMUM_CONTEXT),
                        tier.id,
                        grouped(limit)
                    ),
                    device.label.clone(),
                    need,
                );
            }
        }
        let fits_sizes = split.plan.static_ceiling.is_some();
        let (device, need, have) = split
            .plan
            .devices
            .iter()
            .zip(&split.devices)
            .zip(&self.inputs.devices)
            .map(|((share, sized), device)| {
                let share = model.predict_device(split.layout, &share.load, MINIMUM_CONTEXT);
                if fits_sizes {
                    (
                        device,
                        share + GPU_RESERVE_BYTES + GPU_CREEP_BYTES,
                        device.free_bytes,
                    )
                } else {
                    (
                        device,
                        share + SPLIT_DRIVER_ALLOWANCE_BYTES + GPU_RESERVE_BYTES + GPU_CREEP_BYTES,
                        sized.memory_total_mib.saturating_mul(super::MIB),
                    )
                }
            })
            .reduce(|worst, next| {
                if i128::from(next.1) - i128::from(next.2)
                    > i128::from(worst.1) - i128::from(worst.2)
                {
                    next
                } else {
                    worst
                }
            })
            .expect("a split has GPUs");
        let text = if fits_sizes {
            format!(
                "needs {} MiB of free memory on {} for its share of a {}-token context with {}; \
                 it has {} MiB free",
                grouped(mib_ceil(need)),
                device.label,
                grouped(MINIMUM_CONTEXT),
                tier.id,
                grouped(mib_floor(have)),
            )
        } else {
            format!(
                "needs {} MiB of memory on {} for its share of a {}-token context with {}, more \
                 than its {} MiB in total",
                grouped(mib_ceil(need)),
                device.label,
                grouped(MINIMUM_CONTEXT),
                tier.id,
                grouped(mib_floor(have)),
            )
        };
        (text, device.label.clone(), need)
    }
}

/// A GPU's bytes that do not grow with the context: its blocks, and the
/// projector or output layer it holds.
fn fixed_bytes(model: &VramModel, layout: &LayerLayout, load: &DeviceLoad) -> u64 {
    load.block_bytes
        + if load.projector {
            model.projector_bytes
        } else {
            0
        }
        + if load.output { layout.output_bytes } else { 0 }
}

fn no_layout(tier: &QuantTier) -> String {
    format!("{} has no per-layer sizes for a split", tier.id)
}

fn layer_layout(tier: &QuantTier) -> Option<&'static LayerLayout> {
    tier.file(TierFileRole::Weights)?.layer_layout
}

/// Walk `ladder` from the best quality down and choose the tier to install.
///
/// For each tier the predicted ceiling is the largest 4,096-token multiple,
/// capped at the model limit, whose predicted VRAM fits. A tier is eligible
/// when it fits 32,768 tokens. The plan chooses the best pinned eligible
/// tier that keeps 131,072 tokens and half the ceiling of the smallest
/// eligible tier after a 10% margin; when none does, the pinned eligible
/// tier with the largest ceiling. A tier that would win but has no download
/// pins is reported, never chosen.
///
/// Across several GPUs each tier is split by layers ([`plan_split`]): the
/// split comes from the GPUs' total memory, and the ceiling is the largest
/// context at which every GPU's share fits the memory it has free. A tier
/// whose split holds no 32,768-token context, or that has no layer layout,
/// is not eligible.
pub fn plan_quantization(ladder: &[QuantTier], inputs: &QuantizationInputs) -> QuantizationPlan {
    plan_quantization_with_limits(ladder, inputs, &vec![None; inputs.devices.len()], None)
}

/// Predict capacity for the exact weights installed or planned for setup.
/// Other tiers remain visible for comparison, even if only they fit.
pub fn plan_for_tier(
    ladder: &[QuantTier],
    inputs: &QuantizationInputs,
    limits_mib: &[Option<u64>],
    tier: &str,
) -> QuantizationPlan {
    plan_quantization_with_limits(ladder, inputs, limits_mib, Some(tier))
}

/// Use the same allocation ceilings for split placement and tier predictions
/// as the router. Both input lists are in CUDA order.
fn plan_quantization_with_limits(
    ladder: &[QuantTier],
    inputs: &QuantizationInputs,
    limits_mib: &[Option<u64>],
    fixed: Option<&str>,
) -> QuantizationPlan {
    assert_eq!(inputs.devices.len(), limits_mib.len());
    let mut tiers = ladder.to_vec();
    sort_ladder(&mut tiers);
    let gpus = Gpus {
        inputs,
        limits_mib,
        available: inputs
            .devices
            .iter()
            .zip(limits_mib)
            .map(|(device, &limit)| available_vram(free_for_limit(device.free_bytes, limit)))
            .collect(),
    };
    let evaluated: Vec<Evaluated<'_>> = tiers.iter().map(|tier| gpus.evaluate(tier)).collect();

    let eligible = |pinned_only: bool| -> Vec<usize> {
        (0..evaluated.len())
            .filter(|&index| {
                evaluated[index].eligible()
                    && (!pinned_only
                        || (evaluated[index].tier.downloadable()
                            && fixed.is_none_or(|id| evaluated[index].tier.id == id)))
            })
            .collect()
    };
    let pinned = select(&evaluated, &eligible(true));
    let open = select(&evaluated, &eligible(false));

    let candidates = evaluated
        .iter()
        .enumerate()
        .map(|(index, tier)| QuantizationCandidate {
            tier: tier.tier.id.into(),
            quality_rank: tier.tier.quality_rank,
            downloadable: tier.tier.downloadable(),
            eligible: tier.eligible(),
            predicted_context_tokens: tier.ceiling,
            reason: reason(&gpus, &evaluated, index, pinned, open, fixed),
        })
        .collect();

    let chosen = match pinned {
        Some(selection) => Ok(gpus.choice(&evaluated[selection.index])),
        None => Err(no_pinned_tier(&gpus, &evaluated, fixed)),
    };
    QuantizationPlan {
        free_bytes: inputs.devices.iter().map(|device| device.free_bytes).sum(),
        available_bytes: gpus.available.iter().sum(),
        candidates,
        chosen,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    index: usize,
    /// The ceiling every margin was compared with: that of the eligible
    /// tier with the smallest footprint.
    low: u64,
    /// Chosen by the floors rather than as the largest ceiling.
    by_floor: bool,
}

/// Apply the choice rule to the eligible tiers at `indices`, which are in
/// ladder order.
fn select(evaluated: &[Evaluated<'_>], indices: &[usize]) -> Option<Selection> {
    let low = indices
        .iter()
        .map(|&index| &evaluated[index])
        .min_by_key(|tier| tier.model.map_or(u64::MAX, |model| model.resident_bytes()))?
        .margin_ceiling;
    if let Some(&index) = indices.iter().find(|&&index| {
        let margin = evaluated[index].margin_ceiling;
        margin >= QUALITY_FLOOR && margin >= low / 2
    }) {
        return Some(Selection {
            index,
            low,
            by_floor: true,
        });
    }
    // The largest ceiling; on a tie, the earlier and better tier.
    let index = indices.iter().copied().reduce(|best, index| {
        if evaluated[index].ceiling > evaluated[best].ceiling {
            index
        } else {
            best
        }
    })?;
    Some(Selection {
        index,
        low,
        by_floor: false,
    })
}

fn reason(
    gpus: &Gpus<'_>,
    evaluated: &[Evaluated<'_>],
    index: usize,
    pinned: Option<Selection>,
    open: Option<Selection>,
    fixed: Option<&str>,
) -> Option<String> {
    let tier = &evaluated[index];
    let Some(model) = tier.model else {
        return Some(format!(
            "{} is not a llama.cpp tier with GPU-resident byte facts",
            tier.tier.id
        ));
    };
    let Some(ceiling) = tier.ceiling else {
        return Some(gpus.requirement(tier, &model));
    };
    if !tier.tier.downloadable() {
        let verb = if open.is_some_and(|open| open.index == index) {
            "would fit"
        } else {
            "fits"
        };
        return Some(format!(
            "{} {verb} {} but is not available for download in this release",
            tier.tier.id,
            gpus.tokens(ceiling)
        ));
    }
    if let Some(id) = fixed
        && id != tier.tier.id
    {
        return Some(format!(
            "{} fits {}. This plan uses {id}",
            tier.tier.id,
            gpus.tokens(ceiling)
        ));
    }
    let chosen = pinned.expect("a pinned eligible tier makes a selection");
    if chosen.index == index {
        return None;
    }
    if index > chosen.index || !chosen.by_floor {
        let better = if index > chosen.index {
            "higher quality and fits"
        } else {
            "the largest predicted ceiling"
        };
        return Some(format!(
            "{} fits {}; {} has {better}",
            tier.tier.id,
            gpus.tokens(ceiling),
            evaluated[chosen.index].tier.id
        ));
    }
    let margin = tier.margin_ceiling;
    let floor = if margin < QUALITY_FLOOR {
        format!("below the {}-token quality floor", grouped(QUALITY_FLOOR))
    } else {
        format!(
            "below half of the {} tokens the smallest tier keeps",
            grouped(chosen.low)
        )
    };
    Some(format!(
        "{} fits {}, {} after a 10% margin, {floor}",
        tier.tier.id,
        gpus.tokens(ceiling),
        grouped(margin)
    ))
}

/// The exact requirement of a tier at the minimum context, such as `needs
/// 20,081 MiB of free GPU memory for a 32,768-token context with Q3_K_M
/// (weights 16,363 + projector 858 + context 1,804 + reserve 1,056); this
/// GPU has 14,950 MiB free`. The weights are the bytes the engine allocates
/// and the context includes the KV cache, compute buffers and CUDA context.
pub fn requirement(tier: &QuantTier, model: &VramModel, free_bytes: u64) -> String {
    let projector = if model.projector_bytes == 0 {
        String::new()
    } else {
        format!(" + projector {}", grouped(mib_round(model.projector_bytes)))
    };
    format!(
        "needs {} MiB of free GPU memory for a {}-token context with {} (weights {}{projector} \
         + context {} + reserve {}); this GPU has {} MiB free",
        grouped(mib_ceil(required_free_bytes(model, MINIMUM_CONTEXT))),
        grouped(MINIMUM_CONTEXT),
        tier.id,
        grouped(mib_round(model.weights_bytes)),
        grouped(mib_round(model.overhead.bytes(MINIMUM_CONTEXT))),
        grouped(mib_round(GPU_RESERVE_BYTES + GPU_CREEP_BYTES)),
        grouped(mib_floor(free_bytes)),
    )
}

/// Why nothing can be installed: the requirement of the pinned tier with
/// the smallest footprint, the one most likely to fit.
fn no_pinned_tier(gpus: &Gpus<'_>, evaluated: &[Evaluated<'_>], fixed: Option<&str>) -> NoTier {
    evaluated
        .iter()
        .filter(|tier| tier.tier.downloadable() && fixed.is_none_or(|id| tier.tier.id == id))
        .filter_map(|tier| tier.model.map(|model| (tier, model)))
        .min_by_key(|(_, model)| model.resident_bytes())
        .map_or(NoTier::Unpinned, |(tier, model)| gpus.refusal(tier, &model))
}
