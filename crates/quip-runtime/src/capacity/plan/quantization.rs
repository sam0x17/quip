//! Choose the quantization tier to install before anything is downloaded.

use super::{
    MINIMUM_CONTEXT, QUALITY_FLOOR, mib_ceil, mib_floor, mib_round,
    vram::{
        GPU_CREEP_BYTES, GPU_RESERVE_BYTES, OverheadEstimate, ProjectorPlacement, VramModel,
        available_vram, required_free_bytes,
    },
};
use crate::capacity::{QuantizationCandidate, grouped};
use quip_models::catalog::{QuantTier, sort_ladder};

/// What the quantization plan needs besides the ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuantizationInputs {
    /// `memory.free` of the selected GPU with no Quip worker on it.
    pub free_bytes: u64,
    /// The model's own context limit.
    pub model_limit: u64,
    pub projector: ProjectorPlacement,
    pub overhead: OverheadEstimate,
}

/// The tier the plan installs and its predicted ceiling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierChoice {
    pub tier: String,
    pub context_tokens: u64,
    /// Predicted worker VRAM at that context.
    pub predicted_bytes: u64,
    pub model: VramModel,
}

/// Every tier's verdict and the choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuantizationPlan {
    pub free_bytes: u64,
    /// The VRAM a worker may use: free memory less the 1,024 MiB reserve
    /// and the 32 MiB creep allowance.
    pub available_bytes: u64,
    /// Best quality first.
    pub candidates: Vec<QuantizationCandidate>,
    /// The chosen pinned tier, or the exact requirement no pinned tier
    /// meets, which setup prints before any download.
    pub chosen: Result<TierChoice, String>,
}

struct Evaluated<'a> {
    tier: &'a QuantTier,
    model: Option<VramModel>,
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

/// Walk `ladder` from the best quality down and choose the tier to install.
///
/// For each tier the predicted ceiling is the largest 4,096-token multiple,
/// capped at the model limit, whose predicted VRAM fits. A tier is eligible
/// when it fits 32,768 tokens. The plan chooses the best pinned eligible
/// tier that keeps 131,072 tokens and half the ceiling of the smallest
/// eligible tier after a 10% margin; when none does, the pinned eligible
/// tier with the largest ceiling. A tier that would win but has no download
/// pins is reported, never chosen.
pub fn plan_quantization(ladder: &[QuantTier], inputs: &QuantizationInputs) -> QuantizationPlan {
    let mut tiers = ladder.to_vec();
    sort_ladder(&mut tiers);
    let available = available_vram(inputs.free_bytes);
    let evaluated: Vec<Evaluated<'_>> = tiers
        .iter()
        .map(|tier| {
            let model = VramModel::for_tier(tier, inputs.projector, inputs.overhead);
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
            Evaluated {
                tier,
                model,
                ceiling,
                margin_ceiling,
            }
        })
        .collect();

    let eligible = |pinned_only: bool| -> Vec<usize> {
        (0..evaluated.len())
            .filter(|&index| {
                evaluated[index].eligible()
                    && (!pinned_only || evaluated[index].tier.downloadable())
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
            reason: reason(&evaluated, index, pinned, open, inputs.free_bytes),
        })
        .collect();

    let chosen = match pinned {
        Some(selection) => {
            let tier = &evaluated[selection.index];
            let model = tier.model.expect("an eligible tier has a model");
            let context_tokens = tier.ceiling.expect("an eligible tier has a ceiling");
            Ok(TierChoice {
                tier: tier.tier.id.into(),
                context_tokens,
                predicted_bytes: model.predict(context_tokens),
                model,
            })
        }
        None => Err(no_pinned_tier(&evaluated, inputs.free_bytes)),
    };
    QuantizationPlan {
        free_bytes: inputs.free_bytes,
        available_bytes: available,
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
    evaluated: &[Evaluated<'_>],
    index: usize,
    pinned: Option<Selection>,
    open: Option<Selection>,
    free_bytes: u64,
) -> Option<String> {
    let tier = &evaluated[index];
    let Some(model) = tier.model else {
        return Some(format!(
            "{} is not a llama.cpp tier with GPU-resident byte facts",
            tier.tier.id
        ));
    };
    let Some(ceiling) = tier.ceiling else {
        return Some(requirement(tier.tier, &model, free_bytes));
    };
    if !tier.tier.downloadable() {
        let verb = if open.is_some_and(|open| open.index == index) {
            "would fit"
        } else {
            "fits"
        };
        return Some(format!(
            "{} {verb} {} tokens but is not available for download in this release",
            tier.tier.id,
            grouped(ceiling)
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
            "{} fits {} tokens; {} has {better}",
            tier.tier.id,
            grouped(ceiling),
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
        "{} fits {} tokens, {} after a 10% margin, {floor}",
        tier.tier.id,
        grouped(ceiling),
        grouped(margin)
    ))
}

/// The exact requirement of a tier at the minimum context, such as `needs
/// 20,081 MiB of free GPU memory for a 32,768-token context with Q3_K_M
/// (weights 16,363 + projector 858 + context 1,804 + reserve 1,056); this
/// GPU has 14,950 MiB free`. The weights are the bytes the engine allocates
/// and the context includes the KV cache, compute buffers and CUDA context.
pub fn requirement(tier: &QuantTier, model: &VramModel, free_bytes: u64) -> String {
    format!(
        "needs {} MiB of free GPU memory for a {}-token context with {} (weights {} + \
         projector {} + context {} + reserve {}); this GPU has {} MiB free",
        grouped(mib_ceil(required_free_bytes(model, MINIMUM_CONTEXT))),
        grouped(MINIMUM_CONTEXT),
        tier.id,
        grouped(mib_round(model.weights_bytes)),
        grouped(mib_round(model.projector_bytes)),
        grouped(mib_round(model.overhead.bytes(MINIMUM_CONTEXT))),
        grouped(mib_round(GPU_RESERVE_BYTES + GPU_CREEP_BYTES)),
        grouped(mib_floor(free_bytes)),
    )
}

/// Why nothing can be installed: the requirement of the pinned tier with
/// the smallest footprint, the one most likely to fit.
fn no_pinned_tier(evaluated: &[Evaluated<'_>], free_bytes: u64) -> String {
    evaluated
        .iter()
        .filter(|tier| tier.tier.downloadable())
        .filter_map(|tier| tier.model.map(|model| (tier.tier, model)))
        .min_by_key(|(_, model)| model.resident_bytes())
        .map_or_else(
            || "no quantization tier of this model has download pins for llama.cpp".into(),
            |(tier, model)| requirement(tier, &model, free_bytes),
        )
}
