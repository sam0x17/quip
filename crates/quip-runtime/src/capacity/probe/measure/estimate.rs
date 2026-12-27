//! Whole-probe timing for the progress display. This never changes the
//! search, the time budget, or how much work the engine accepts.

use crate::capacity::probe::search::MAX_MAC_REFINED_VALIDATIONS;
use quip_types::CapacityProbeEta;
use std::time::Duration;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Work {
    tokens: u64,
    seconds: u64,
}

impl Work {
    pub(super) fn add(&mut self, tokens: u64, seconds: u64) {
        self.tokens = self.tokens.saturating_add(tokens);
        self.seconds = self.seconds.saturating_add(seconds);
    }

    fn cost(self, rate: u64) -> Option<u64> {
        if self.tokens == 0 {
            return Some(self.seconds);
        }
        if rate == 0 {
            return None;
        }
        self.tokens.div_ceil(rate).checked_add(self.seconds)
    }
}

// The first Mac validation is already priced. Allow the remaining
// validations and one recheck of the largest calibration.
const MAX_RETRIES: usize = MAX_MAC_REFINED_VALIDATIONS as usize;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Retries {
    attempts: [Work; MAX_RETRIES],
}

impl Retries {
    /// Linux prices a single alternative with several related costs.
    pub(super) fn add(&mut self, tokens: u64, seconds: u64) {
        self.attempts[0].add(tokens, seconds);
    }

    /// Each smaller Mac prompt can end the search on a pass.
    pub(super) fn push(&mut self, tokens: u64, seconds: u64) {
        for attempt in &mut self.attempts {
            if *attempt == Work::default() {
                *attempt = Work { tokens, seconds };
                break;
            }
        }
    }
}

/// A forecast at the start of a step. The ordinary path assumes the
/// current validation passes. Also price successive fallback attempts
/// while they fit. Both estimates include loads and reply time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeEstimate {
    pub(super) prompt: u64,
    load_seconds: u64,
    comparison: Option<Comparison>,
    pub(super) rate: u64,
    pub(super) remaining: Work,
    pub(super) retries: Retries,
    pub(in crate::capacity::probe) budget: Duration,
}

/// Each possible pass has its own SSD prompt size and soft limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Comparison {
    prompt: u64,
    overhead: u64,
    latest_start: Duration,
    retry_latest_start: [Duration; MAX_RETRIES],
}

impl ProbeEstimate {
    pub(super) fn new(prompt: u64, rate: u64, budget: Duration) -> Self {
        Self {
            prompt,
            load_seconds: 0,
            comparison: None,
            rate,
            remaining: Work::default(),
            retries: Retries::default(),
            budget,
        }
    }

    pub(super) fn loading(mut self, seconds: u64) -> Self {
        self.remaining.add(self.prompt, 0);
        self.prompt = 0;
        self.load_seconds = seconds;
        self
    }

    pub(super) fn compare_ssd(
        &mut self,
        prompt: u64,
        overhead: u64,
        soft: Duration,
        allowance: impl Fn(u64) -> Duration,
    ) {
        // Only the calibrated rate decides whether the planner will
        // admit the comparison. Live counters price the work itself.
        self.comparison = Some(Comparison {
            prompt,
            overhead,
            latest_start: soft.saturating_sub(allowance(prompt)),
            retry_latest_start: self
                .retries
                .attempts
                .map(|work| soft.saturating_sub(allowance(work.tokens))),
        });
    }

    pub(crate) fn at(
        self,
        elapsed: Duration,
        reading: Option<(quip_models::PromptProgress, u64, u64)>,
    ) -> Option<CapacityProbeEta> {
        // The backend timer includes only the fresh prefix. Price the
        // remaining attempts using that work and the prompt timer's
        // slowdown correction. A cache hit is not a throughput sample.
        let (active, rate) = match reading {
            Some((counts, at_update, left)) => {
                if self.prompt == 0 {
                    return None;
                }
                let fresh = counts.total.checked_sub(counts.cache)?;
                // Keep future work at the same price between updates. Only
                // the active prompt counts down while the client polls.
                let total = counts.time_ms.div_ceil(1000).checked_add(at_update)?;
                let rate = fresh.checked_div(total)?;
                (left, rate)
            }
            None => {
                let prompt = Work {
                    tokens: self.prompt,
                    seconds: self.load_seconds,
                }
                .cost(self.rate)?;
                // If a load or prompt overruns, wait for fresh evidence.
                // Never subtract the overrun from the next validation.
                let left = prompt.checked_sub(elapsed.as_secs())?;
                if left == 0 {
                    return None;
                }
                (left, self.rate)
            }
        };
        let passed = active.checked_add(self.remaining.cost(rate)?)?;
        let including_ssd = |before: u64, retry: Option<usize>| -> Option<u64> {
            let Some(comparison) = self.comparison else {
                return Some(before);
            };
            let (prompt, latest) = if let Some(index) = retry {
                (
                    self.retries.attempts[index].tokens,
                    comparison.retry_latest_start[index],
                )
            } else {
                (comparison.prompt, comparison.latest_start)
            };
            if before > latest.saturating_sub(elapsed).as_secs() {
                return Some(before);
            }
            if rate == 0 {
                return None;
            }
            before
                .checked_add(prompt.div_ceil(rate))?
                .checked_add(comparison.overhead)
        };
        let seconds = including_ssd(passed, None)?;
        let budget = self.budget.saturating_sub(elapsed).as_secs();
        if seconds == 0 || seconds > budget {
            return None;
        }
        // Price every prefix at the current rate. A later pass can
        // miss the SSD cutoff even if an earlier one would compare.
        let mut with_retries_seconds = seconds;
        let mut prefix = Work::default();
        for (index, attempt) in self.retries.attempts.into_iter().enumerate() {
            if attempt == Work::default() {
                break;
            }
            prefix.add(attempt.tokens, attempt.seconds);
            if let Some(total) = prefix
                .cost(rate)
                .and_then(|extra| passed.checked_add(extra))
                .and_then(|total| including_ssd(total, Some(index)))
                && total > seconds
                && total <= budget
            {
                with_retries_seconds = total;
            }
        }
        Some(CapacityProbeEta {
            seconds,
            with_retries_seconds,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::probe::{ProbeProgress, PromptUpdate, StepProgress};
    use quip_models::{PromptProgress, PromptTimer};
    use std::time::Instant;

    #[test]
    fn future_attempts_use_fresh_tokens_and_age_only_once() {
        let mut estimate = ProbeEstimate::new(100_000, 0, Duration::from_secs(900));
        estimate.remaining.add(0, 10);
        estimate.retries.add(100_000, 20);
        let mut progress = ProbeProgress {
            step: StepProgress {
                estimate: Some(estimate),
                ..Default::default()
            },
            step_started: Some(Instant::now()),
            ..Default::default()
        };
        assert!(progress.probe_eta(Instant::now()).is_none());
        let mut timer = PromptTimer::default();
        progress.observe_prompt(
            PromptUpdate::Reading(PromptProgress {
                total: 100_000,
                cache: 80_000,
                processed: 85_000,
                time_ms: 10_000,
            }),
            &mut timer,
        );
        let start = progress.prefill.unwrap().1;
        // The cached prefix is free only this time. The next 100k takes
        // 200 seconds at the actual 500 fresh tokens per second.
        let eta = CapacityProbeEta {
            seconds: 40,
            with_retries_seconds: 260,
        };
        for age in [0, 3, 14] {
            assert_eq!(
                progress.probe_eta(start + Duration::from_secs(age)),
                eta.remaining(age)
            );
        }
        assert!(
            progress
                .probe_eta(start + Duration::from_secs(15))
                .is_none()
        );
        progress.observe_prompt(PromptUpdate::Reply, &mut timer);
        assert!(progress.probe_eta(Instant::now()).is_none());
    }

    #[test]
    fn a_mac_retry_can_fit_without_the_whole_search() {
        let mut estimate = ProbeEstimate::new(523_264, 1_500, Duration::from_secs(750));
        estimate.remaining.add(0, 10);
        estimate.retries.push(457_728, 31);
        estimate.retries.push(400_384, 31);
        assert_eq!(
            estimate.at(Duration::ZERO, None),
            Some(CapacityProbeEta {
                seconds: 359,
                with_retries_seconds: 696,
            })
        );

        // A reused calibration can require one final recheck.
        estimate.retries.push(131_072, 31);
        for (budget, expected) in [(695, 359), (993, 696), (994, 994), (1_200, 1_112)] {
            estimate.budget = Duration::from_secs(budget);
            let eta = estimate.at(Duration::ZERO, None).unwrap();
            assert_eq!(eta.seconds, 359);
            assert_eq!(eta.with_retries_seconds, expected);
        }
    }

    #[test]
    fn live_speed_and_elapsed_time_change_how_many_retries_fit() {
        let mut estimate = ProbeEstimate::new(120_000, 1_000, Duration::from_secs(325));
        estimate.remaining.add(0, 10);
        estimate.retries.push(80_000, 10);
        estimate.retries.push(50_000, 10);
        let forecast = |speed: u64, elapsed: u64, age: u64| {
            let counts = PromptProgress {
                total: 120_000,
                cache: 20_000,
                processed: 120_000 - speed * 20,
                time_ms: (100_000 / speed - 20) * 1_000,
            };
            let reading = Some((counts, 20, 20 - age));
            let eta = estimate.at(Duration::from_secs(elapsed), reading).unwrap();
            (eta.seconds, eta.with_retries_seconds)
        };
        // With 145 seconds left, zero, one or both retries fit.
        assert_eq!(forecast(500, 180, 0), (30, 30));
        assert_eq!(forecast(1_000, 180, 0), (30, 120));
        assert_eq!(forecast(2_000, 180, 0), (30, 115));
        // A poll ages only the active prompt. A later reading at the
        // same speed with less time left can rule out another attempt.
        assert_eq!(forecast(1_000, 190, 10), (20, 110));
        assert_eq!(forecast(1_000, 206, 0), (30, 30));
    }

    #[test]
    fn each_retry_uses_its_own_ssd_allowance_and_prompt() {
        let mut estimate = ProbeEstimate::new(100_000, 1_000, Duration::from_secs(1_400));
        estimate.remaining.add(0, 10);
        estimate.retries.push(80_000, 10);
        estimate.retries.push(50_000, 10);
        let reading = PromptProgress {
            total: 100_000,
            cache: 0,
            processed: 2_000,
            time_ms: 10_000,
        };
        // Calibrated at 1,000 tokens/s, now running at 200. Without
        // SSD, each pass completes at 500, 910 or 1,170 seconds.
        let forecast = |mut estimate: ProbeEstimate, soft| {
            estimate.compare_ssd(100_000, 5, Duration::from_secs(soft), |tokens| {
                Duration::from_secs(90 + tokens / 1_000)
            });
            let eta = estimate
                .at(Duration::from_secs(10), Some((reading, 490, 490)))
                .unwrap();
            (eta.seconds, eta.with_retries_seconds)
        };
        // Both retries would compare. The last would exceed the hard
        // limit, so use the first retry and its 80k SSD prompt.
        assert_eq!(forecast(estimate, 1_320), (1_005, 1_315));
        // Only the first retry would compare. Its SSD work now runs
        // past the hard limit, while both retries alone still fit.
        estimate.budget = Duration::from_secs(1_200);
        assert_eq!(forecast(estimate, 1_090), (1_005, 1_170));
    }

    #[test]
    fn a_deadline_is_never_a_prediction() {
        let mut estimate = ProbeEstimate::new(40_000, 1_000, Duration::from_secs(100));
        // Linux's alternative needs both parts, even if one would fit.
        estimate.retries.add(40_000, 0);
        estimate.retries.add(30_000, 0);
        let ordinary = estimate.at(Duration::ZERO, None).unwrap();
        assert_eq!(
            ordinary,
            CapacityProbeEta {
                seconds: 40,
                with_retries_seconds: 40
            }
        );
        assert_eq!(estimate.at(Duration::from_secs(40), None), None);
        estimate.remaining.add(70_000, 0);
        assert_eq!(estimate.at(Duration::ZERO, None), None);
        estimate.remaining.add(u64::MAX, u64::MAX);
        assert_eq!(estimate.at(Duration::ZERO, None), None);
    }
}
