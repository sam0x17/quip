//! A small seeded generator that draws the same sequence on every target.

/// SplitMix64 (Steele, Lea and Flood, 2014). Only wrapping integer arithmetic,
/// so every platform and compiler draws the same values for a seed.
#[derive(Clone, Debug)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    /// A value in `0..bound`. The modulo bias is below 2^-40 for every bound
    /// the generator uses.
    pub fn below(&mut self, bound: u64) -> u64 {
        assert!(bound > 0, "empty range");
        self.next_u64() % bound
    }

    /// A value in `low..=high`.
    pub fn range(&mut self, low: u64, high: u64) -> u64 {
        assert!(low <= high, "inverted range {low}..={high}");
        match (high - low).checked_add(1) {
            Some(span) => low + self.below(span),
            None => self.next_u64(),
        }
    }

    /// A `usize` in `low..=high`.
    pub fn range_usize(&mut self, low: usize, high: usize) -> usize {
        self.range(low as u64, high as u64) as usize
    }

    /// True with probability `per_mille / 1000`.
    pub fn chance(&mut self, per_mille: u32) -> bool {
        self.below(1000) < u64::from(per_mille)
    }

    /// A value in `low..=high` whose binary order of magnitude is uniform, so
    /// small sizes are as common as large ones. Integer arithmetic only.
    pub fn log_range(&mut self, low: u64, high: u64) -> u64 {
        assert!(0 < low && low <= high, "invalid range {low}..={high}");
        let octaves = (high / low).ilog2();
        let octave = self.range(0, u64::from(octaves));
        let start = low << octave;
        let end = start.saturating_mul(2).saturating_sub(1).min(high);
        self.range(start, end)
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }

    /// Picks an index with probability proportional to its weight.
    pub fn weighted(&mut self, weights: &[u32]) -> usize {
        let total: u64 = weights.iter().map(|&weight| u64::from(weight)).sum();
        let mut point = self.below(total);
        for (index, &weight) in weights.iter().enumerate() {
            if point < u64::from(weight) {
                return index;
            }
            point -= u64::from(weight);
        }
        unreachable!("the point lies below the total weight")
    }

    pub fn fill(&mut self, bytes: &mut [u8]) {
        for chunk in bytes.chunks_mut(8) {
            let value = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&value[..chunk.len()]);
        }
    }

    /// An independent stream for one purpose, so adding draws to one part of
    /// the generator does not shift another part's values.
    pub fn derive(&self, salt: u64) -> Self {
        let mut mixer = Self::new(self.state ^ salt.wrapping_mul(0xd1b5_4a32_d192_ed03));
        Self::new(mixer.next_u64())
    }

    /// Lower-case hexadecimal of `bytes` random bytes.
    pub fn hex(&mut self, bytes: usize) -> String {
        let mut raw = vec![0; bytes];
        self.fill(&mut raw);
        raw.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_reference_sequence() {
        // The first outputs of the reference implementation for seed 1234567.
        let mut rng = SplitMix64::new(1_234_567);
        let expected = [
            6_457_827_717_110_365_317,
            3_203_168_211_198_807_973,
            9_817_491_932_198_370_423,
            4_593_380_528_125_082_431,
            16_408_922_859_458_223_821,
        ];
        for value in expected {
            assert_eq!(rng.next_u64(), value);
        }
    }

    #[test]
    fn ranges_stay_inside_their_bounds() {
        let mut rng = SplitMix64::new(7);
        for _ in 0..10_000 {
            let value = rng.range(30, 600);
            assert!((30..=600).contains(&value));
            let value = rng.log_range(100, 65_536);
            assert!((100..=65_536).contains(&value));
        }
        assert_eq!(rng.range(5, 5), 5);
        let mut seen = [0_u32; 3];
        for _ in 0..3_000 {
            seen[rng.weighted(&[1, 0, 2])] += 1;
        }
        assert_eq!(seen[1], 0);
        assert!(seen[2] > seen[0]);
    }

    #[test]
    fn log_range_reaches_every_octave() {
        let mut rng = SplitMix64::new(11);
        let mut small = false;
        let mut large = false;
        for _ in 0..2_000 {
            let value = rng.log_range(100, 65_536);
            small |= value < 200;
            large |= value > 32_768;
        }
        assert!(small && large);
    }

    #[test]
    fn derived_streams_differ_and_repeat() {
        let base = SplitMix64::new(42);
        let mut first = base.derive(1);
        let mut again = base.derive(1);
        let mut other = base.derive(2);
        let value = first.next_u64();
        assert_eq!(value, again.next_u64());
        assert_ne!(value, other.next_u64());
    }
}
