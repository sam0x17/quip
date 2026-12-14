//! Whole-probe timing for the progress display. This never changes the
//! search, the time budget, or how much work the engine accepts.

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

/// A forecast at the start of a step. The ordinary path assumes the
/// current validation passes. The second path also prices the search's
/// remaining fallback attempts. Both include loads and reply time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeEstimate {
    pub(super) prompt: u64,
    load_seconds: u64,
    comparison: Option<Comparison>,
    pub(super) rate: u64,
    pub(super) remaining: Work,
    pub(super) retries: Work,
    pub(in crate::capacity::probe) budget: Duration,
}

/// Optional SSD work is subject to the soft limit. The two paths
/// can reach the decision with different amounts of time left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Comparison {
    prompt: u64,
    retry_prompt: u64,
    overhead: u64,
    latest_start: Duration,
    retry_latest_start: Duration,
}

impl ProbeEstimate {
    pub(super) fn new(prompt: u64, rate: u64, budget: Duration) -> Self {
        Self {
            prompt,
            load_seconds: 0,
            comparison: None,
            rate,
            remaining: Work::default(),
            retries: Work::default(),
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
        retry_prompt: u64,
        overhead: u64,
        soft: Duration,
        allowance: impl Fn(u64) -> Duration,
    ) {
        // Only the calibrated rate decides whether the planner will
        // admit the comparison. Live counters price the work itself.
        self.comparison = Some(Comparison {
            prompt,
            retry_prompt,
            overhead,
            latest_start: soft.saturating_sub(allowance(prompt)),
            retry_latest_start: soft.saturating_sub(allowance(retry_prompt)),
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
        let including_ssd = |before: u64, retry: bool| -> Option<u64> {
            let Some(comparison) = self.comparison else {
                return Some(before);
            };
            let (prompt, latest) = if retry {
                (comparison.retry_prompt, comparison.retry_latest_start)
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
        let seconds = including_ssd(passed, false)?;
        let budget = self.budget.saturating_sub(elapsed).as_secs();
        if seconds == 0 || seconds > budget {
            return None;
        }
        // A deadline cannot tell us how long an attempt will take.
        let with_retries_seconds = self
            .retries
            .cost(rate)
            .and_then(|extra| passed.checked_add(extra))
            .and_then(|total| including_ssd(total, true))
            .filter(|total| *total > seconds && *total <= budget)
            .unwrap_or(seconds);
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
    fn a_deadline_is_never_a_prediction() {
        let mut estimate = ProbeEstimate::new(40_000, 1_000, Duration::from_secs(100));
        estimate.retries.add(70_000, 0);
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
