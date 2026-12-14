use crate::PromptProgress;

/// Estimates the time left in one prompt. Long inputs can get slower as the
/// model attends to more tokens. Store at most nine samples per request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptTimer {
    samples: Vec<PromptProgress>,
}

impl PromptTimer {
    /// Observe advancing counters from one stream. Use a fresh timer on retry.
    pub fn observe(&mut self, now: PromptProgress) -> Option<u64> {
        let estimate = now.remaining_seconds()?;
        let work = now.total - now.cache;
        if work < 131_072 {
            return Some(estimate);
        }
        if self.samples.last().is_some_and(|last| {
            now.total != last.total
                || now.cache != last.cache
                || now.processed < last.processed
                || now.time_ms < last.time_ms
        }) {
            self.samples.clear();
        }
        if self
            .samples
            .last()
            .is_none_or(|last| now.processed - last.processed >= work.div_ceil(8))
        {
            self.samples.push(now);
        }
        self.remaining_seconds(now)
    }

    /// Read an estimate without advancing the request clock.
    pub fn remaining_seconds(&self, now: PromptProgress) -> Option<u64> {
        let base = now.remaining_seconds()?;
        Some(
            self.at_depth(now)
                .unwrap_or(base)
                .clamp(base, base.saturating_add(base / 2)),
        )
    }

    fn at_depth(&self, now: PromptProgress) -> Option<u64> {
        let first = self.samples.first()?;
        let span = now.processed.checked_sub(first.processed)?;
        if now.total != first.total
            || now.cache != first.cache
            || span < (now.total - now.cache).div_ceil(5)
            || now.time_ms.checked_sub(first.time_ms)? < 30_000
        {
            return None;
        }
        // Use two broad intervals so that one late update cannot dominate.
        let mid = self
            .samples
            .iter()
            .skip(1)
            .min_by_key(|m| m.processed.abs_diff(first.processed + span / 2))?;
        let before = mid.processed - first.processed;
        let after = now.processed.checked_sub(mid.processed)?;
        if before.min(after) < 32_768 || before.min(after) < span / 4 {
            return None;
        }
        let early = (mid.time_ms - first.time_ms) as f64 / before as f64;
        let late = now.time_ms.checked_sub(mid.time_ms)? as f64 / after as f64;
        if early <= 0.0 || late <= early {
            return None;
        }
        // With a linearly increasing cost per token each interval's mean
        // cost is its midpoint cost. Project the slope to the midpoint of
        // the remaining interval. Cached tokens cancel from both distances.
        let projected = late + (late - early) * (now.total - mid.processed) as f64 / span as f64;
        Some((projected * (now.total - now.processed) as f64 / 1000.0).ceil() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(processed: u64, time_ms: u64) -> PromptProgress {
        PromptProgress {
            total: 800_000,
            cache: 0,
            processed,
            time_ms,
        }
    }

    #[test]
    fn growing_cost_projects_the_remaining_work_even_with_a_cached_prefix() {
        for cache in [0, 1_000_000] {
            let mut timer = PromptTimer::default();
            // Elapsed seconds at x lots of 100k tokens = 30x + x².
            for x in 1..8 {
                let mut p = counts(100_000 * x, (30 * x + x * x) * 1000);
                p.total += cache;
                p.cache = cache;
                p.processed += cache;
                let eta = timer.observe(p).unwrap();
                if x < 3 {
                    assert_eq!(Some(eta), p.remaining_seconds());
                } else {
                    assert!(eta.abs_diff(304 - (30 * x + x * x)) <= 1);
                }
            }
        }
    }

    #[test]
    fn brief_or_sparse_measurements_keep_the_measured_average() {
        let mut timer = PromptTimer::default();
        for p in [
            counts(1, 1),
            counts(101_000, 5_000),
            counts(201_000, 13_000),
        ] {
            assert_eq!(timer.observe(p), p.remaining_seconds());
        }
        let mut timer = PromptTimer::default();
        for p in [
            counts(1, 1),
            counts(101_000, 10_000),
            counts(780_000, 110_000),
        ] {
            assert_eq!(timer.observe(p), p.remaining_seconds());
        }
    }

    #[test]
    fn a_stall_cannot_extrapolate_an_unbounded_delay_or_leak_into_the_next_attempt() {
        let mut timer = PromptTimer::default();
        timer.observe(counts(100_000, 10_000));
        timer.observe(counts(200_000, 20_000));
        let stalled = counts(300_000, 150_000);
        assert_eq!(timer.observe(stalled), Some(375));
        let retry = counts(110_000, 40_000);
        assert_eq!(timer.observe(retry), retry.remaining_seconds());
        assert_eq!(timer.samples.len(), 1);
        assert_eq!(timer.observe(counts(800_000, 1_000_000)), None);
    }

    #[test]
    fn dense_updates_stay_bounded_and_do_not_inflate_a_constant_rate() {
        let mut timer = PromptTimer::default();
        for i in 1..=10_000 {
            let p = counts(80 * i, 10 * i);
            assert_eq!(timer.observe(p), p.remaining_seconds());
        }
        assert!(timer.samples.len() <= 9);
        assert_eq!(timer.observe(counts(80, 0)), None);
    }
}
