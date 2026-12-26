//! The shape of one Linux worker. Static split planning and evaluation
//! of measured costs share the same limits and alignment rules.

use super::{GRANULARITY, MIB, MINIMUM_CONTEXT, largest_context};
use crate::capacity::{
    digest,
    elastic::{KvCache, Layout},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxLayout {
    sequences: u8,
    shared_pool: Option<u32>,
    pub layout: Layout,
    pub kv_cache: KvCache,
}

impl Default for LinuxLayout {
    fn default() -> Self {
        Self {
            sequences: 1,
            shared_pool: None,
            layout: Layout::Shared,
            kv_cache: KvCache::F16,
        }
    }
}

impl LinuxLayout {
    pub fn new(sequences: u8, layout: Layout, kv_cache: KvCache) -> Result<Self, String> {
        if !(1..=16).contains(&sequences) {
            return Err("a Linux copy needs 1 to 16 sequences".into());
        }
        Ok(Self {
            sequences,
            shared_pool: None,
            layout,
            kv_cache,
        })
    }

    /// Bind a unified worker to its physical pool before launch. The
    /// context advertised to any individual chat remains separate.
    pub fn shared(sequences: u8, cache: KvCache, pool_tokens: u32) -> Result<Self, String> {
        let mut layout = Self::new(sequences, Layout::Shared, cache)?;
        let pool = u64::from(pool_tokens);
        if sequences < 2
            || !pool.is_multiple_of(GRANULARITY)
            || pool > quip_types::FULL_CONTEXT_TOKENS
            || pool < MINIMUM_CONTEXT * u64::from(sequences) + layout.margin()
        {
            return Err("invalid unified KV pool".into());
        }
        layout.shared_pool = Some(pool_tokens);
        Ok(layout)
    }

    pub fn shared_pool(self) -> Option<u32> {
        self.shared_pool
    }

    pub(crate) fn usable_pool(self) -> Option<u64> {
        u64::from(self.shared_pool?).checked_sub(self.margin())
    }

    pub fn sequences(self) -> u8 {
        self.sequences
    }

    /// Shape only. The enclosing profile identifies the weights, binary
    /// and GPU set. Hashing the profile here would make it self-referential
    /// and prevent comparing a subset of the GPUs.
    pub fn load_digest(self) -> String {
        let fields = (self.sequences, self.layout, self.kv_cache);
        let shape = serde_json::to_string(&fields).expect("layout serializes");
        match self.shared_pool {
            Some(tokens) => digest(&["llama-unified-load-v1", &shape, &tokens.to_string()]),
            None => digest(&["llama-worker-load-v1", &shape]),
        }
    }

    pub(crate) fn reserve(self) -> u64 {
        if self.sequences > 1 {
            1088 * MIB
        } else {
            super::GPU_RESERVE_BYTES
        }
    }

    pub(crate) fn margin(self) -> u64 {
        if self.layout == Layout::Shared && self.sequences > 1 {
            1024 + 256 * u64::from(self.sequences)
        } else {
            0
        }
    }

    /// The compute buffer sees the entire unified pool or one fixed
    /// slot. Round intermediate search points up, never down.
    pub(crate) fn compute_window(self, tokens: u64) -> u64 {
        match self.layout {
            Layout::Shared => tokens,
            Layout::Fixed => tokens.div_ceil(u64::from(self.sequences)),
        }
    }

    pub(crate) fn largest_pool(
        self,
        model_limit: u64,
        pin: Option<u64>,
        fits: impl Fn(u64) -> bool,
    ) -> Option<u64> {
        let n = u64::from(self.sequences);
        let ceiling = match self.layout {
            Layout::Shared => model_limit,
            Layout::Fixed => model_limit.saturating_mul(n),
        };
        let mut tokens = largest_context(ceiling.min(pin.unwrap_or(u64::MAX)), fits)?;
        if self.layout == Layout::Fixed {
            while !tokens.is_multiple_of(256 * n) {
                tokens -= GRANULARITY;
            }
        }
        (tokens.saturating_sub(self.margin()) / n >= MINIMUM_CONTEXT).then_some(tokens)
    }
}

/// Maximize the number of full ordinary windows first. For an automatic
/// launch, spend the remaining budget on one larger explicit window or a
/// mixture of smaller ones. Prices for a fixed slot count must be monotone
/// and use one snapshot of the host and GPU limits.
pub(crate) fn fit_shared<T>(
    window: u64,
    maximum: u64,
    grow: bool,
    mut price: impl FnMut(LinuxLayout) -> Option<T>,
) -> Option<(LinuxLayout, T)> {
    let unit = window.min(crate::capacity::elastic::ROOT_WINDOW);
    if unit < MINIMUM_CONTEXT {
        return None;
    }
    let limit = maximum.min(quip_types::FULL_CONTEXT_TOKENS);
    for count in (2..=16u8).rev() {
        let mut tokens = u64::from(count) * unit;
        if tokens < window {
            break;
        }
        // A small card may have space for Auto and a smaller sibling,
        // even when two complete windows would not fit.
        if grow && count == 2 {
            tokens = tokens.min(window + MINIMUM_CONTEXT);
        }
        let shape = LinuxLayout::new(count, Layout::Shared, KvCache::F16).ok()?;
        let floor = (tokens + shape.margin()).next_multiple_of(GRANULARITY);
        if floor > limit {
            continue;
        }
        let layout =
            |size: u64| LinuxLayout::shared(count, KvCache::F16, u32::try_from(size).ok()?).ok();
        let Some(base) = layout(floor) else { continue };
        let Some(key) = price(base) else { continue };
        if grow {
            // Probe the aligned excess, never an invalid undersized pool.
            let extra = largest_context(limit - floor, |more| {
                layout(floor + more).and_then(&mut price).is_some()
            });
            if let Some(extra) = extra {
                let best = layout(floor + extra)?;
                return Some((best, price(best)?));
            }
        }
        return Some((base, key));
    }
    None
}

/// Extra costs above the one-sequence f16 estimate, in bytes per GPU.
/// No production fit exists for the other layouts. Callers supplying
/// estimates are forecasting a pool, never validating a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitEstimate {
    pub(super) shape: LinuxLayout,
    pub(super) extra_sequence: u64,
    pub(super) extra_compute_per_token: u64,
    pub(super) extra_creep: u64,
    pub(super) q8: Option<Q8Estimate>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Q8Estimate {
    pub kv_per_block_token: u64,
    pub conversion_per_token: u64,
}

impl SplitEstimate {
    /// The existing one-slot fit. No multi-sequence or Q8 coefficients
    /// are inferred from it.
    pub fn single() -> Self {
        Self {
            shape: LinuxLayout::default(),
            extra_sequence: 0,
            extra_compute_per_token: 0,
            extra_creep: 0,
            q8: None,
        }
    }

    /// `extra_sequence` and `extra_compute_per_token` apply once per
    /// additional sequence. `extra_creep` is a one-time charge above the
    /// base allowance and the per-device mixed-workload reserve.
    pub fn new(
        shape: LinuxLayout,
        extra_sequence: u64,
        extra_compute_per_token: u64,
        extra_creep: u64,
        q8: Option<Q8Estimate>,
    ) -> Result<Self, String> {
        if shape.sequences > 1 && (extra_sequence == 0 || extra_compute_per_token == 0) {
            return Err("a split needs per-sequence memory and compute costs".into());
        }
        if (shape.kv_cache == KvCache::Q8) != q8.is_some()
            || q8.is_some_and(|fit| fit.kv_per_block_token == 0 || fit.conversion_per_token == 0)
        {
            return Err("the selected KV cache needs matching memory costs".into());
        }
        Ok(Self {
            shape,
            extra_sequence,
            extra_compute_per_token,
            extra_creep,
            q8,
        })
    }
}

#[cfg(test)]
mod shared_tests {
    use super::*;

    #[test]
    fn use_the_last_aligned_step_without_losing_a_full_slot() {
        let fit = |limit, grow| {
            fit_shared(262_144, 1_048_576, grow, |shape| {
                let pool = shape.shared_pool()?;
                (pool <= limit).then_some(pool)
            })
        };
        let (shape, charged) = fit(724_993, true).unwrap();
        assert_eq!(shape.sequences(), 5);
        assert_eq!(charged, 724_992);
        assert_eq!(shape.usable_pool(), Some(722_688));
        assert_eq!(fit(724_991, true).unwrap().1, 720_896);
        assert_eq!(fit(724_993, false).unwrap().1, 659_456);
        assert_eq!(fit(1_100_000, true).unwrap().1, 1_048_576);
        assert!(fit(266_239, true).is_none());
    }

    #[test]
    fn a_small_pool_can_fit_one_ordinary_chat_and_a_smaller_sibling() {
        let fit = |limit, grow| fit_shared(131_072, limit, grow, |_| Some(()));
        assert!(fit(167_935, true).is_none());
        let (shape, _) = fit(167_936, true).unwrap();
        assert_eq!(shape.sequences(), 2);
        assert_eq!(shape.usable_pool(), Some(166_400));
        assert!(fit(167_936, false).is_none());
    }
}
