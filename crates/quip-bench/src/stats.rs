//! Sample statistics and the regression comparator (performance design 3 and
//! 4.12).
//!
//! A sample that never completed (a predicate timeout) counts as `+inf`, so a
//! metric with more than 5% timeouts has an infinite p95 and fails its
//! budget. `NaN` is treated the same way.
//!
//! - p50 is the median: the middle sample, or the mean of the two middle
//!   samples when the count is even.
//! - p95 and p99 use the nearest-rank method: the `ceil(p/100 * n)`-th
//!   smallest sample, so they are always a measured value.
//! - MAD is the median absolute deviation from the median, unscaled (criterion
//!   multiplies its own by 1.4826).
//! - The standard deviation divides by `n - 1`, and `ci95` is the 95%
//!   confidence interval of the mean from Student's t distribution.

use serde::{Deserialize, Serialize};

/// The summary of one metric's samples.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub n: usize,
    /// Samples that never completed (`+inf` or `NaN`).
    pub timeouts: usize,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
    pub mean: f64,
    /// `None` for a single sample.
    pub stddev: Option<f64>,
    /// `None` below two samples or when a sample timed out.
    pub ci95: Option<[f64; 2]>,
    pub mad: f64,
}

/// Summarizes `samples`, or `None` when there are none.
pub fn summarize(samples: &[f64]) -> Option<Summary> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<f64> = samples
        .iter()
        .map(|&sample| {
            if sample.is_nan() {
                f64::INFINITY
            } else {
                sample
            }
        })
        .collect();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let timeouts = sorted.iter().filter(|sample| !sample.is_finite()).count();
    let mean = sorted.iter().sum::<f64>() / n as f64;
    let stddev = (n > 1).then(|| {
        if timeouts > 0 {
            f64::INFINITY
        } else {
            let squares: f64 = sorted.iter().map(|x| (x - mean).powi(2)).sum();
            (squares / (n - 1) as f64).sqrt()
        }
    });
    let ci95 = match stddev {
        Some(stddev) if timeouts == 0 => {
            let half = t_975(n - 1) * stddev / (n as f64).sqrt();
            Some([mean - half, mean + half])
        }
        _ => None,
    };
    Some(Summary {
        n,
        timeouts,
        p50: median(&sorted),
        p95: percentile(&sorted, 95.0),
        p99: percentile(&sorted, 99.0),
        max: sorted[n - 1],
        mean,
        stddev,
        ci95,
        mad: mad(&sorted),
    })
}

/// The median of ascending `sorted` samples; `NaN` when empty.
pub fn median(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    match n {
        0 => f64::NAN,
        _ if n % 2 == 1 => sorted[n / 2],
        _ => {
            let (low, high) = (sorted[n / 2 - 1], sorted[n / 2]);
            if low == high { low } else { (low + high) / 2.0 }
        }
    }
}

/// The nearest-rank `p`th percentile (0 < p <= 100) of ascending `sorted`
/// samples; `NaN` when empty.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = (p / 100.0 * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// The unscaled median absolute deviation from the median.
pub fn mad(samples: &[f64]) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let center = median(&sorted);
    let mut deviations: Vec<f64> = sorted.iter().map(|x| (x - center).abs()).collect();
    deviations.sort_by(f64::total_cmp);
    median(&deviations)
}

/// Two-sided 95% critical values of Student's t for 1 to 30 degrees of
/// freedom.
const T_975: [f64; 30] = [
    12.7062, 4.3027, 3.1824, 2.7764, 2.5706, 2.4469, 2.3646, 2.3060, 2.2622, 2.2281, 2.2010,
    2.1788, 2.1604, 2.1448, 2.1314, 2.1199, 2.1098, 2.1009, 2.0930, 2.0860, 2.0796, 2.0739, 2.0687,
    2.0639, 2.0595, 2.0555, 2.0518, 2.0484, 2.0452, 2.0423,
];

/// The 97.5th percentile of Student's t with `df` degrees of freedom: a
/// table to 30, then the Cornish-Fisher expansion, which agrees with the
/// table at 30 to four decimals.
pub fn t_975(df: usize) -> f64 {
    if df == 0 {
        return f64::INFINITY;
    }
    if df <= T_975.len() {
        return T_975[df - 1];
    }
    let z: f64 = 1.959_963_984_540_054;
    let v = df as f64;
    z + (z.powi(3) + z) / (4.0 * v)
        + (5.0 * z.powi(5) + 16.0 * z.powi(3) + 3.0 * z) / (96.0 * v.powi(2))
        + (3.0 * z.powi(7) + 19.0 * z.powi(5) + 17.0 * z.powi(3) - 15.0 * z) / (384.0 * v.powi(3))
        + (79.0 * z.powi(9) + 776.0 * z.powi(7) + 1482.0 * z.powi(5)
            - 1920.0 * z.powi(3)
            - 945.0 * z)
            / (92_160.0 * v.powi(4))
}

/// How a metric is gated and compared with its baseline (the regression
/// policy of design 4.12). Every gated metric is better when lower.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricClass {
    /// Attach, keystroke, frame and footprint budgets (B1-B3, B2f): strictly
    /// below the budget, and fail when over the baseline by more than
    /// max(10%, 3 x MAD).
    Budget,
    /// Criterion medians: fail over max(10%, criterion's noise threshold).
    Micro,
    /// Allocation peaks and full-mode totals (B4, B4a, B4t): at most the
    /// budget, and fail more than 5% over the baseline.
    Allocation,
    /// Deterministic counts and sizes (B4i) and the scenarios' `check.*`
    /// failure counts: at most the budget, and fail on any increase over the
    /// baseline.
    Deterministic,
    /// Idle CPU (B3c): fail over max(25%, 3 x MAD).
    IdleCpu,
    /// Checks of the measurement itself, such as the timing breakdown's
    /// residual (design 4.10): strictly below the budget in a qualified full
    /// run, and never compared with a baseline.
    Validation,
    /// Reported only (B2s and anything not listed).
    Informational,
}

impl MetricClass {
    /// The class of a result ID, from its first segment.
    pub fn of(id: &str) -> Self {
        match id.split('.').next().unwrap_or_default() {
            "attach" | "keystroke" | "frame" | "rss" => MetricClass::Budget,
            "cpu" => MetricClass::IdleCpu,
            "alloc" => MetricClass::Allocation,
            "ipc" | "check" => MetricClass::Deterministic,
            "micro" => MetricClass::Micro,
            "timing" => MetricClass::Validation,
            _ => MetricClass::Informational,
        }
    }

    /// Whether the metric is a timing or resource measurement that only a
    /// qualified run on a quiet host can gate. Allocation and deterministic
    /// gates hold everywhere, including CI smoke runs.
    pub fn needs_qualification(self) -> bool {
        matches!(
            self,
            MetricClass::Budget
                | MetricClass::Micro
                | MetricClass::IdleCpu
                | MetricClass::Validation
        )
    }

    /// Whether `value` meets `budget`: strictly below it for timings and
    /// footprints ("under 500 ms"), at most it for allocation and
    /// deterministic bounds ("L <= S + 1 MiB").
    pub fn within_budget(self, value: f64, budget: f64) -> bool {
        match self {
            MetricClass::Allocation | MetricClass::Deterministic => value <= budget,
            _ => value < budget,
        }
    }

    /// `<` or `≤`, as [`within_budget`](Self::within_budget) compares.
    pub fn budget_relation(self) -> &'static str {
        match self {
            MetricClass::Allocation | MetricClass::Deterministic => "≤",
            _ => "<",
        }
    }
}

/// The statistic of a metric that its budget and baseline judge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Statistic {
    P95,
    /// Footprints (gated on the median of the 1 Hz samples), idle CPU and
    /// criterion medians.
    Median,
    /// Allocation peaks and deterministic counts.
    Max,
}

impl Statistic {
    pub fn of(id: &str) -> Self {
        match id.split('.').next().unwrap_or_default() {
            "rss" | "cpu" | "micro" => Statistic::Median,
            "alloc" | "ipc" | "check" | "timing" => Statistic::Max,
            _ => Statistic::P95,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Statistic::P95 => "p95",
            Statistic::Median => "p50",
            Statistic::Max => "max",
        }
    }
}

/// Regression tolerances in percent of the baseline value, and the MAD
/// factors. A baseline file records the values it was accepted with.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tolerances {
    pub budget_fail_pct: f64,
    pub budget_warn_pct: f64,
    pub budget_mad_factor: f64,
    pub micro_fail_pct: f64,
    pub micro_warn_pct: f64,
    /// Criterion's noise threshold (its default is 1%).
    pub micro_noise_pct: f64,
    pub allocation_fail_pct: f64,
    pub allocation_warn_pct: f64,
    pub idle_cpu_fail_pct: f64,
    pub idle_cpu_warn_pct: f64,
    pub idle_cpu_mad_factor: f64,
}

impl Default for Tolerances {
    fn default() -> Self {
        Self {
            budget_fail_pct: 10.0,
            budget_warn_pct: 5.0,
            budget_mad_factor: 3.0,
            micro_fail_pct: 10.0,
            micro_warn_pct: 5.0,
            micro_noise_pct: 1.0,
            allocation_fail_pct: 5.0,
            allocation_warn_pct: 2.0,
            idle_cpu_fail_pct: 25.0,
            idle_cpu_warn_pct: 10.0,
            idle_cpu_mad_factor: 3.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegressionStatus {
    Ok,
    Warn,
    Fail,
}

/// The comparison of one value with its baseline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Verdict {
    pub status: RegressionStatus,
    /// The fail threshold in percent over the baseline; `None` when it is
    /// not a percentage (a zero baseline with a MAD allowance).
    pub tolerance_pct: Option<f64>,
}

/// Differences within one part in 10^9 of the compared values are rounding,
/// so a value exactly 10% over its baseline is not "more than 10% over".
const RELATIVE_EPSILON: f64 = 1e-9;

/// `a` exceeds `b` by more than rounding, where both derive from values of
/// magnitude `scale`.
fn exceeds(a: f64, b: f64, scale: f64) -> bool {
    a - b > RELATIVE_EPSILON * scale
}

/// `value` is more than `pct` percent over `baseline`.
fn over_pct(value: f64, baseline: f64, pct: f64) -> bool {
    let scale = value.abs().max(baseline.abs()) * (100.0 + pct.abs());
    exceeds(value * 100.0, baseline * (100.0 + pct), scale)
}

/// `value` is more than `allowance` over `baseline`.
fn over_by(value: f64, baseline: f64, allowance: f64) -> bool {
    exceeds(value - baseline, allowance, value.abs().max(baseline.abs()))
}

/// The larger of a percentage and a MAD allowance, as a percentage.
fn allowance_pct(baseline: f64, pct: f64, mad_allowance: f64) -> Option<f64> {
    if mad_allowance <= 0.0 {
        return Some(pct);
    }
    (baseline > 0.0).then(|| pct.max(mad_allowance / baseline * 100.0))
}

/// Compares `value` with its `baseline` for a metric of `class`, or `None`
/// for an informational metric. `mad` is the baseline run's MAD and
/// `budget` the metric's budget, which a value over fails regardless of the
/// baseline. A non-finite value (timeouts) fails.
pub fn compare(
    class: MetricClass,
    tolerances: &Tolerances,
    baseline: f64,
    mad: Option<f64>,
    value: f64,
    budget: Option<f64>,
) -> Option<Verdict> {
    let mad = mad.filter(|mad| mad.is_finite()).unwrap_or(0.0);
    let (fail, warn, tolerance_pct) = match class {
        MetricClass::Informational | MetricClass::Validation => return None,
        MetricClass::Budget | MetricClass::IdleCpu => {
            let (fail_pct, warn_pct, factor) = if class == MetricClass::Budget {
                (
                    tolerances.budget_fail_pct,
                    tolerances.budget_warn_pct,
                    tolerances.budget_mad_factor,
                )
            } else {
                (
                    tolerances.idle_cpu_fail_pct,
                    tolerances.idle_cpu_warn_pct,
                    tolerances.idle_cpu_mad_factor,
                )
            };
            let allowance = factor * mad;
            let fail = over_pct(value, baseline, fail_pct) && over_by(value, baseline, allowance);
            let over_budget = budget.is_some_and(|budget| !class.within_budget(value, budget));
            (
                fail || over_budget,
                over_pct(value, baseline, warn_pct),
                allowance_pct(baseline, fail_pct, allowance),
            )
        }
        MetricClass::Micro => {
            let fail_pct = tolerances.micro_fail_pct.max(tolerances.micro_noise_pct);
            (
                over_pct(value, baseline, fail_pct),
                over_pct(value, baseline, tolerances.micro_warn_pct),
                Some(fail_pct),
            )
        }
        MetricClass::Allocation => (
            over_pct(value, baseline, tolerances.allocation_fail_pct)
                || budget.is_some_and(|budget| !class.within_budget(value, budget)),
            over_pct(value, baseline, tolerances.allocation_warn_pct),
            Some(tolerances.allocation_fail_pct),
        ),
        MetricClass::Deterministic => (
            value > baseline || budget.is_some_and(|budget| !class.within_budget(value, budget)),
            false,
            Some(0.0),
        ),
    };
    let status = if fail || !value.is_finite() {
        RegressionStatus::Fail
    } else if warn {
        RegressionStatus::Warn
    } else {
        RegressionStatus::Ok
    };
    Some(Verdict {
        status,
        tolerance_pct,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 1e-4
    }

    #[test]
    fn one_to_ten() {
        let samples: Vec<f64> = (1..=10).rev().map(f64::from).collect();
        let summary = summarize(&samples).unwrap();
        assert_eq!(summary.n, 10);
        assert_eq!(summary.timeouts, 0);
        assert_eq!(summary.p50, 5.5);
        // ceil(9.5) = 10th and ceil(9.9) = 10th smallest.
        assert_eq!(summary.p95, 10.0);
        assert_eq!(summary.p99, 10.0);
        assert_eq!(summary.max, 10.0);
        assert_eq!(summary.mean, 5.5);
        // sqrt(82.5 / 9).
        assert!(close(summary.stddev.unwrap(), 3.027_650), "{summary:?}");
        // Deviations 0.5 0.5 1.5 1.5 2.5 2.5 3.5 3.5 4.5 4.5.
        assert_eq!(summary.mad, 2.5);
        // 5.5 -/+ 2.2622 * 3.02765 / sqrt(10).
        let [low, high] = summary.ci95.unwrap();
        assert!(close(low, 3.334_109), "{low}");
        assert!(close(high, 7.665_891), "{high}");
    }

    #[test]
    fn nearest_rank_percentiles() {
        let samples: Vec<f64> = (1..=20).map(f64::from).collect();
        let summary = summarize(&samples).unwrap();
        // ceil(0.95 * 20) = 19, ceil(0.99 * 20) = 20.
        assert_eq!(summary.p95, 19.0);
        assert_eq!(summary.p99, 20.0);
        assert_eq!(summary.p50, 10.5);
        // 30 samples, as B1 takes: the 29th and 30th smallest.
        let thirty: Vec<f64> = (1..=30).map(f64::from).collect();
        let summary = summarize(&thirty).unwrap();
        assert_eq!((summary.p95, summary.p99), (29.0, 30.0));
        // 500 samples, as B2 takes: the 475th and 495th.
        let keys: Vec<f64> = (1..=500).map(f64::from).collect();
        let summary = summarize(&keys).unwrap();
        assert_eq!((summary.p95, summary.p99), (475.0, 495.0));
        assert_eq!(percentile(&[4.0], 95.0), 4.0);
        assert!(percentile(&[], 95.0).is_nan());
    }

    #[test]
    fn timeouts_count_as_infinite() {
        let summary = summarize(&[3.0, 1.0, f64::INFINITY, 2.0]).unwrap();
        assert_eq!(summary.timeouts, 1);
        assert_eq!(summary.p50, 2.5);
        assert_eq!(summary.p95, f64::INFINITY);
        assert_eq!(summary.max, f64::INFINITY);
        assert_eq!(summary.mean, f64::INFINITY);
        assert_eq!(summary.ci95, None);
        // Deviations 0.5 0.5 1.5 inf.
        assert_eq!(summary.mad, 1.0);
        let summary = summarize(&[f64::NAN, 1.0]).unwrap();
        assert_eq!(summary.timeouts, 1);
        // One timeout in twenty-one keeps p95 finite: ceil(19.95) = 20th.
        let mut samples: Vec<f64> = (1..=20).map(f64::from).collect();
        samples.push(f64::INFINITY);
        let summary = summarize(&samples).unwrap();
        assert_eq!(summary.p95, 20.0);
        assert_eq!(summary.p99, f64::INFINITY);
    }

    #[test]
    fn single_and_empty_samples() {
        assert_eq!(summarize(&[]), None);
        let summary = summarize(&[7.0]).unwrap();
        assert_eq!((summary.p50, summary.p95, summary.max), (7.0, 7.0, 7.0));
        assert_eq!(summary.stddev, None);
        assert_eq!(summary.ci95, None);
        assert_eq!(summary.mad, 0.0);
        let summary = summarize(&[2.0, 4.0]).unwrap();
        assert_eq!(summary.p50, 3.0);
        assert_eq!(summary.mad, 1.0);
        assert!(close(summary.stddev.unwrap(), std::f64::consts::SQRT_2));
    }

    #[test]
    fn mad_of_skewed_samples() {
        // Median 3; deviations 2 2 1 0 1 3 6 -> sorted 0 1 1 2 2 3 6.
        assert_eq!(mad(&[1.0, 1.0, 2.0, 3.0, 4.0, 6.0, 9.0]), 2.0);
        assert_eq!(mad(&[5.0, 5.0, 5.0]), 0.0);
    }

    #[test]
    fn student_t() {
        assert_eq!(t_975(1), 12.7062);
        assert_eq!(t_975(29), 2.0452);
        assert!(t_975(0).is_infinite());
        // The expansion meets the table and the known values beyond it.
        let at = |df: usize| {
            let z: f64 = 1.959_963_984_540_054;
            let v = df as f64;
            z + (z.powi(3) + z) / (4.0 * v)
                + (5.0 * z.powi(5) + 16.0 * z.powi(3) + 3.0 * z) / (96.0 * v.powi(2))
                + (3.0 * z.powi(7) + 19.0 * z.powi(5) + 17.0 * z.powi(3) - 15.0 * z)
                    / (384.0 * v.powi(3))
                + (79.0 * z.powi(9) + 776.0 * z.powi(7) + 1482.0 * z.powi(5)
                    - 1920.0 * z.powi(3)
                    - 945.0 * z)
                    / (92_160.0 * v.powi(4))
        };
        assert!(close(at(30), 2.0423), "{}", at(30));
        assert!(close(t_975(40), 2.0211), "{}", t_975(40));
        assert!(close(t_975(60), 2.0003), "{}", t_975(60));
        assert!(close(t_975(120), 1.9799), "{}", t_975(120));
        assert!(close(t_975(1_000_000), 1.96), "{}", t_975(1_000_000));
    }

    #[test]
    fn classes_and_statistics_follow_the_id() {
        for (id, class, statistic) in [
            ("attach.resume_direct", MetricClass::Budget, Statistic::P95),
            (
                "keystroke.idle_full_window",
                MetricClass::Budget,
                Statistic::P95,
            ),
            ("frame.build", MetricClass::Budget, Statistic::P95),
            ("rss.idle_fresh", MetricClass::Budget, Statistic::Median),
            ("cpu.idle", MetricClass::IdleCpu, Statistic::Median),
            (
                "alloc.attach_client_peak",
                MetricClass::Allocation,
                Statistic::Max,
            ),
            (
                "ipc.attach_independence",
                MetricClass::Deterministic,
                Statistic::Max,
            ),
            (
                "check.attach.resume_direct",
                MetricClass::Deterministic,
                Statistic::Max,
            ),
            (
                "micro.projection/load_context/medium",
                MetricClass::Micro,
                Statistic::Median,
            ),
            (
                "timing.residual_pct",
                MetricClass::Validation,
                Statistic::Max,
            ),
            (
                "stream.delta_to_screen",
                MetricClass::Informational,
                Statistic::P95,
            ),
            ("", MetricClass::Informational, Statistic::P95),
        ] {
            assert_eq!(MetricClass::of(id), class, "{id}");
            assert_eq!(Statistic::of(id), statistic, "{id}");
        }
    }

    #[test]
    fn budgets_are_strict_for_timings_and_inclusive_for_bounds() {
        assert!(MetricClass::Budget.within_budget(499.9, 500.0));
        assert!(!MetricClass::Budget.within_budget(500.0, 500.0));
        assert!(!MetricClass::Budget.within_budget(f64::INFINITY, 500.0));
        assert!(MetricClass::Allocation.within_budget(1_048_576.0, 1_048_576.0));
        assert!(!MetricClass::Allocation.within_budget(1_048_577.0, 1_048_576.0));
        assert!(MetricClass::Deterministic.within_budget(16.0, 16.0));
        assert!(!MetricClass::Deterministic.within_budget(17.0, 16.0));
    }

    fn status(class: MetricClass, baseline: f64, mad: Option<f64>, value: f64) -> RegressionStatus {
        compare(class, &Tolerances::default(), baseline, mad, value, None)
            .unwrap()
            .status
    }

    #[test]
    fn budget_comparator_edges() {
        use RegressionStatus::*;
        let budget = MetricClass::Budget;
        assert_eq!(status(budget, 100.0, None, 100.0), Ok);
        assert_eq!(status(budget, 100.0, None, 80.0), Ok);
        assert_eq!(status(budget, 100.0, None, 105.0), Ok);
        assert_eq!(status(budget, 100.0, None, 105.01), Warn);
        // Exactly 10% over warns; anything more fails.
        assert_eq!(status(budget, 100.0, None, 110.0), Warn);
        assert_eq!(status(budget, 100.0, None, 110.01), Fail);
        assert_eq!(status(budget, 0.3, None, 0.33), Warn);
        // A noisy baseline widens the fail band to 3 x MAD.
        assert_eq!(status(budget, 100.0, Some(5.0), 115.0), Warn);
        assert_eq!(status(budget, 100.0, Some(5.0), 115.01), Fail);
        // A quiet one does not narrow it below 10%.
        assert_eq!(status(budget, 100.0, Some(1.0), 110.0), Warn);
        assert_eq!(status(budget, 100.0, None, f64::INFINITY), Fail);
        let verdict = compare(
            budget,
            &Tolerances::default(),
            100.0,
            Some(5.0),
            101.0,
            None,
        )
        .unwrap();
        assert_eq!(verdict.tolerance_pct, Some(15.0));
        // Over the budget fails even within the baseline's band.
        let verdict = compare(
            budget,
            &Tolerances::default(),
            495.0,
            None,
            500.0,
            Some(500.0),
        )
        .unwrap();
        assert_eq!(verdict.status, Fail);
    }

    #[test]
    fn micro_and_allocation_comparator_edges() {
        use RegressionStatus::*;
        let micro = MetricClass::Micro;
        assert_eq!(status(micro, 1000.0, Some(400.0), 1100.0), Warn);
        assert_eq!(status(micro, 1000.0, Some(400.0), 1100.5), Fail);
        assert_eq!(status(micro, 1000.0, None, 1050.0), Ok);
        assert_eq!(status(micro, 1000.0, None, 1050.5), Warn);
        let wide = Tolerances {
            micro_noise_pct: 20.0,
            ..Tolerances::default()
        };
        let verdict = compare(micro, &wide, 1000.0, None, 1150.0, None).unwrap();
        assert_eq!(verdict.status, Warn);
        assert_eq!(verdict.tolerance_pct, Some(20.0));

        let allocation = MetricClass::Allocation;
        assert_eq!(status(allocation, 1000.0, None, 1020.0), Ok);
        assert_eq!(status(allocation, 1000.0, None, 1021.0), Warn);
        assert_eq!(status(allocation, 1000.0, None, 1050.0), Warn);
        assert_eq!(status(allocation, 1000.0, None, 1051.0), Fail);
        let verdict = compare(
            allocation,
            &Tolerances::default(),
            1000.0,
            None,
            1001.0,
            Some(1000.0),
        )
        .unwrap();
        assert_eq!(verdict.status, Fail);
    }

    #[test]
    fn deterministic_counts_fail_on_any_increase() {
        use RegressionStatus::*;
        let counts = MetricClass::Deterministic;
        assert_eq!(status(counts, 12.0, None, 12.0), Ok);
        assert_eq!(status(counts, 12.0, None, 11.0), Ok);
        assert_eq!(status(counts, 12.0, None, 13.0), Fail);
        assert_eq!(status(counts, 0.0, None, 1.0), Fail);
        // There is no warn band.
        assert_eq!(status(counts, 1_000_000.0, None, 1_000_001.0), Fail);
        // Breaking the history-independence bound fails even at the
        // baseline.
        let verdict = compare(
            counts,
            &Tolerances::default(),
            2048.0,
            None,
            2048.0,
            Some(1024.0),
        )
        .unwrap();
        assert_eq!(verdict.status, Fail);
    }

    #[test]
    fn idle_cpu_rule() {
        use RegressionStatus::*;
        let cpu = MetricClass::IdleCpu;
        assert_eq!(status(cpu, 2.0, None, 2.2), Ok);
        assert_eq!(status(cpu, 2.0, None, 2.21), Warn);
        assert_eq!(status(cpu, 2.0, None, 2.5), Warn);
        assert_eq!(status(cpu, 2.0, None, 2.51), Fail);
        // 3 x MAD of 0.4 allows 1.2 over the baseline.
        assert_eq!(status(cpu, 2.0, Some(0.4), 3.2), Warn);
        assert_eq!(status(cpu, 2.0, Some(0.4), 3.21), Fail);
        let verdict = compare(cpu, &Tolerances::default(), 2.0, Some(0.4), 2.0, None).unwrap();
        assert!(close(verdict.tolerance_pct.unwrap(), 60.0));
        // A zero baseline with a MAD allowance has no percentage.
        let verdict = compare(cpu, &Tolerances::default(), 0.0, Some(0.1), 0.2, None).unwrap();
        assert_eq!((verdict.status, verdict.tolerance_pct), (Warn, None));
    }

    #[test]
    fn informational_metrics_are_not_compared() {
        assert_eq!(
            compare(
                MetricClass::Informational,
                &Tolerances::default(),
                1.0,
                None,
                100.0,
                None
            ),
            None
        );
    }
}
