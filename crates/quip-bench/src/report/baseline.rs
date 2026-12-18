//! Accepted baselines (`docs/performance/baselines/<profile-id>.json`,
//! schema `quip-perf-baseline/1`), the only source a report is compared
//! with (design 4.12).
//!
//! A baseline holds, for every gated result of one qualified full run, the
//! statistic its budget judges and the run's MAD, with the tolerances it was
//! accepted under. It changes only through `quip-perf baseline --accept`, in
//! a reviewed commit. A report is compared only when it is a qualified full
//! run on the same hardware profile and host fingerprint.

use super::{Mode, Regression, Report, valid_profile_id, write_file};
use crate::{
    Error,
    stats::{self, MetricClass, Statistic, Tolerances},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub const BASELINE_SCHEMA: &str = "quip-perf-baseline/1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    pub schema: String,
    pub profile_id: String,
    pub host_fingerprint: String,
    /// The ID of the report it was accepted from.
    pub accepted_from: String,
    pub git_commit: Option<String>,
    #[serde(default)]
    pub tolerances: Tolerances,
    pub metrics: BTreeMap<String, BaselineMetric>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BaselineMetric {
    pub unit: String,
    pub statistic: Statistic,
    pub value: f64,
    #[serde(default)]
    pub mad: Option<f64>,
}

impl Baseline {
    /// A baseline from `report`. Only a full run qualifies; `force` accepts
    /// an unqualified one and leaves out results with no finite value.
    pub fn accept(report: &Report, force: bool) -> Result<Self, Error> {
        if report.mode != Mode::Full {
            return Err(Error::Report(format!(
                "only a full run can be a baseline; {} is a {} run",
                report.id,
                report.mode.as_str()
            )));
        }
        if !report.qualified && !force {
            return Err(Error::Report(format!(
                "{} is unqualified ({}); pass --force to accept it anyway",
                report.id,
                report.unqualified_reasons.join("; ")
            )));
        }
        let profile_id = &report.hardware.profile_id;
        if !valid_profile_id(profile_id) {
            return Err(Error::Report(format!(
                "invalid hardware profile ID {profile_id:?}"
            )));
        }
        if report.hardware.host_fingerprint.is_empty() {
            return Err(Error::Report(format!(
                "{} has no host fingerprint",
                report.id
            )));
        }
        let mut metrics = BTreeMap::new();
        let mut missing = Vec::new();
        for result in &report.results {
            if matches!(
                result.class(),
                MetricClass::Informational | MetricClass::Validation
            ) {
                continue;
            }
            match result.value() {
                Some(value) => {
                    metrics.insert(
                        result.id.clone(),
                        BaselineMetric {
                            unit: result.unit.clone(),
                            statistic: result.statistic(),
                            value,
                            mad: result.mad,
                        },
                    );
                }
                None => missing.push(result.id.clone()),
            }
        }
        if !missing.is_empty() && !force {
            return Err(Error::Report(format!(
                "no finite value for {}; pass --force to leave them out",
                missing.join(", ")
            )));
        }
        if metrics.is_empty() {
            return Err(Error::Report(format!("{} has no gated results", report.id)));
        }
        Ok(Self {
            schema: BASELINE_SCHEMA.into(),
            profile_id: profile_id.clone(),
            host_fingerprint: report.hardware.host_fingerprint.clone(),
            accepted_from: report.id.clone(),
            git_commit: report.build.git_commit.clone(),
            tolerances: Tolerances::default(),
            metrics,
        })
    }

    /// `<directory>/<profile_id>.json`.
    pub fn path(directory: &Path, profile_id: &str) -> PathBuf {
        directory.join(format!("{profile_id}.json"))
    }

    pub fn load(path: &Path) -> Result<Self, Error> {
        let baseline: Baseline = serde_json::from_slice(&fs::read(path)?)
            .map_err(|error| Error::Report(format!("{}: {error}", path.display())))?;
        if baseline.schema != BASELINE_SCHEMA {
            return Err(Error::Report(format!(
                "{}: schema {:?}, expected {BASELINE_SCHEMA:?}",
                path.display(),
                baseline.schema
            )));
        }
        Ok(baseline)
    }

    pub fn to_json(&self) -> Result<String, Error> {
        Ok(serde_json::to_string_pretty(self)? + "\n")
    }

    /// Writes the baseline into `directory`. An existing baseline for
    /// another host fingerprint is replaced only with `force`.
    pub fn save(&self, directory: &Path, force: bool) -> Result<PathBuf, Error> {
        let path = Self::path(directory, &self.profile_id);
        fs::create_dir_all(directory)?;
        let _lock = super::lock_parent(&path)?;
        if !force && path.try_exists()? {
            let existing = Self::load(&path)?;
            if existing.host_fingerprint != self.host_fingerprint {
                return Err(Error::Report(format!(
                    "{} belongs to another host ({}); pass --force to replace it",
                    path.display(),
                    existing.host_fingerprint
                )));
            }
        }
        write_file(&path, &self.to_json()?)?;
        Ok(path)
    }

    /// Problems with a baseline file: its schema, name and values. Only its
    /// values count, not how it is formatted, so a baseline written by an
    /// older or newer `quip-perf` stays valid.
    pub fn check(path: &Path) -> Vec<String> {
        let name = path.display();
        let baseline = match Self::load(path) {
            Ok(baseline) => baseline,
            Err(error) => return vec![error.to_string()],
        };
        let mut problems = Vec::new();
        if !valid_profile_id(&baseline.profile_id)
            || path
                .file_stem()
                .is_none_or(|stem| stem != baseline.profile_id.as_str())
        {
            problems.push(format!(
                "{name}: should be named {}.json",
                baseline.profile_id
            ));
        }
        for (id, metric) in &baseline.metrics {
            if !metric.value.is_finite() || metric.value < 0.0 {
                problems.push(format!("{name}: {id} has no finite, non-negative value"));
            }
            if metric.statistic != Statistic::of(id) {
                problems.push(format!(
                    "{name}: {id} records {}, but its budget judges {}",
                    metric.statistic.label(),
                    Statistic::of(id).label()
                ));
            }
        }
        problems
    }
}

/// Compares `report` with `baseline`, or says why it cannot be.
pub fn compare(report: &Report, baseline: &Baseline) -> Result<Vec<Regression>, String> {
    if report.mode != Mode::Full {
        return Err(format!(
            "a {} run is not compared with baselines",
            report.mode.as_str()
        ));
    }
    if !report.qualified {
        return Err("an unqualified run is not compared with its baseline".into());
    }
    if report.hardware.profile_id != baseline.profile_id {
        return Err(format!(
            "the baseline is for {}, not {}",
            baseline.profile_id, report.hardware.profile_id
        ));
    }
    if report.hardware.host_fingerprint != baseline.host_fingerprint {
        return Err(format!(
            "the {} baseline was measured on other hardware",
            baseline.profile_id
        ));
    }
    let mut regressions = Vec::new();
    for result in &report.results {
        let Some(metric) = baseline.metrics.get(&result.id) else {
            continue;
        };
        if metric.unit != result.unit || metric.statistic != result.statistic() {
            continue;
        }
        let value = result.value();
        let Some(verdict) = stats::compare(
            result.class(),
            &baseline.tolerances,
            metric.value,
            metric.mad,
            value.unwrap_or(f64::INFINITY),
            result.budget,
        ) else {
            continue;
        };
        regressions.push(Regression {
            id: result.id.clone(),
            baseline: metric.value,
            value,
            tolerance_pct: verdict.tolerance_pct.map(super::tidy),
            status: verdict.status,
        });
    }
    Ok(regressions)
}

/// Sets `report.regressions` from the baseline for its profile in
/// `directory`, if there is one. Returns why no comparison was made.
pub fn apply(report: &mut Report, directory: &Path) -> Result<Option<String>, Error> {
    report.regressions.clear();
    let path = Baseline::path(directory, &report.hardware.profile_id);
    if !valid_profile_id(&report.hardware.profile_id) || !path.is_file() {
        return Ok(Some(format!(
            "no baseline for hardware profile {:?}",
            report.hardware.profile_id
        )));
    }
    let baseline = Baseline::load(&path)?;
    match compare(report, &baseline) {
        Ok(regressions) => {
            report.regressions = regressions;
            Ok(None)
        }
        Err(reason) => Ok(Some(reason)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{report::tests::sample, stats::RegressionStatus};

    #[test]
    fn accepting_records_each_gated_statistic() {
        let report = sample();
        let baseline = Baseline::accept(&report, false).unwrap();
        assert_eq!(baseline.profile_id, "mac-m5max-128g");
        assert_eq!(baseline.accepted_from, report.id);
        assert_eq!(baseline.tolerances, Tolerances::default());
        let ids: Vec<&str> = baseline.metrics.keys().map(String::as_str).collect();
        // Informational results are left out.
        assert_eq!(
            ids,
            [
                "alloc.attach_client_peak",
                "attach.resume_direct",
                "cpu.idle",
                "ipc.attach_requests",
                "keystroke.idle_full_window",
                "micro.projection/load_context/medium",
                "rss.idle_fresh",
            ]
        );
        let attach = &baseline.metrics["attach.resume_direct"];
        assert_eq!(attach.statistic, Statistic::P95);
        assert_eq!(attach.value, 162.0);
        assert_eq!(attach.mad, Some(11.25));
        assert_eq!(
            baseline.metrics["rss.idle_fresh"].statistic,
            Statistic::Median
        );
        assert_eq!(baseline.metrics["rss.idle_fresh"].value, 62.0);
        assert_eq!(
            baseline.metrics["alloc.attach_client_peak"].statistic,
            Statistic::Max
        );
    }

    #[test]
    fn only_qualified_full_runs_with_values_are_accepted() {
        let mut smoke = sample();
        smoke.mode = Mode::Smoke;
        let error = Baseline::accept(&smoke, true).unwrap_err().to_string();
        assert!(error.contains("only a full run"), "{error}");

        let mut unqualified = sample();
        unqualified.disqualify("power: battery (AC power required)");
        let error = Baseline::accept(&unqualified, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("power: battery"), "{error}");
        assert!(Baseline::accept(&unqualified, true).is_ok());

        let mut timeouts = sample();
        timeouts.results[0].p95 = None;
        let error = Baseline::accept(&timeouts, false).unwrap_err().to_string();
        assert!(error.contains("attach.resume_direct"), "{error}");
        let forced = Baseline::accept(&timeouts, true).unwrap();
        assert!(!forced.metrics.contains_key("attach.resume_direct"));

        let mut anonymous = sample();
        anonymous.hardware.host_fingerprint.clear();
        assert!(Baseline::accept(&anonymous, true).is_err());
    }

    #[test]
    fn baselines_save_load_and_check() {
        let directory = tempfile::tempdir().unwrap();
        let baseline = Baseline::accept(&sample(), false).unwrap();
        let path = baseline.save(directory.path(), false).unwrap();
        assert_eq!(path, directory.path().join("mac-m5max-128g.json"));
        assert_eq!(Baseline::load(&path).unwrap(), baseline);
        assert!(
            Baseline::check(&path).is_empty(),
            "{:?}",
            Baseline::check(&path)
        );

        let mut other = baseline.clone();
        other.host_fingerprint = "sha256:other".into();
        let error = other.save(directory.path(), false).unwrap_err().to_string();
        assert!(error.contains("another host"), "{error}");
        other.save(directory.path(), true).unwrap();

        let renamed = directory.path().join("linux.json");
        fs::copy(&path, &renamed).unwrap();
        let problems = Baseline::check(&renamed);
        assert!(problems[0].contains("should be named"), "{problems:?}");

        let mut wrong = baseline.clone();
        wrong
            .metrics
            .get_mut("attach.resume_direct")
            .unwrap()
            .statistic = Statistic::Median;
        fs::write(&path, wrong.to_json().unwrap()).unwrap();
        let problems = Baseline::check(&path);
        assert!(problems[0].contains("budget judges p95"), "{problems:?}");
    }

    #[test]
    fn concurrent_accepts_keep_one_host_per_profile() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("baselines");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let mut jobs = Vec::new();
            for i in 0..8 {
                let mut baseline = Baseline::accept(&sample(), false).unwrap();
                baseline.host_fingerprint = format!("sha256:host-{i}");
                let directory = &directory;
                let start = &start;
                jobs.push(scope.spawn(move || {
                    start.wait();
                    (baseline.save(directory, false), baseline)
                }));
            }
            let mut winners = 0;
            for job in jobs {
                let (result, baseline) = job.join().unwrap();
                match result {
                    Ok(path) => {
                        winners += 1;
                        assert_eq!(Baseline::load(&path).unwrap(), baseline);
                    }
                    Err(error) => assert!(error.to_string().contains("--force"), "{error}"),
                }
            }
            assert_eq!(winners, 1);
        });
    }

    #[test]
    fn reports_compare_with_their_own_baseline() {
        let directory = tempfile::tempdir().unwrap();
        let mut report = sample();
        let reason = apply(&mut report, directory.path()).unwrap();
        assert!(reason.unwrap().contains("no baseline"));
        assert!(report.regressions.is_empty());

        Baseline::accept(&sample(), false)
            .unwrap()
            .save(directory.path(), false)
            .unwrap();
        assert_eq!(apply(&mut report, directory.path()).unwrap(), None);
        assert_eq!(report.regressions.len(), 7);
        assert!(
            report
                .regressions
                .iter()
                .all(|regression| regression.status == RegressionStatus::Ok)
        );

        // 25% slower attach is past both 10% and 3 x MAD and fails; 7%
        // slower keystrokes warn.
        report.results[0].p95 = Some(162.0 * 1.25);
        report.results[1].p95 = Some(31.5 * 1.07);
        apply(&mut report, directory.path()).unwrap();
        fn status(report: &Report, id: &str) -> RegressionStatus {
            report
                .regressions
                .iter()
                .find(|regression| regression.id == id)
                .unwrap()
                .status
        }
        assert_eq!(
            status(&report, "attach.resume_direct"),
            RegressionStatus::Fail
        );
        assert_eq!(
            status(&report, "keystroke.idle_full_window"),
            RegressionStatus::Warn
        );
        assert_eq!(
            report.failures(),
            ["attach.resume_direct: regressed from its baseline"]
        );

        // Timeouts fail the comparison.
        report.results[0].p95 = None;
        apply(&mut report, directory.path()).unwrap();
        assert_eq!(
            status(&report, "attach.resume_direct"),
            RegressionStatus::Fail
        );
        assert_eq!(report.regressions[0].value, None);

        let mut other = sample();
        other.hardware.host_fingerprint = "sha256:other".into();
        let reason = apply(&mut other, directory.path()).unwrap().unwrap();
        assert!(reason.contains("other hardware"), "{reason}");
        assert!(other.regressions.is_empty());

        let mut unqualified = sample();
        unqualified.disqualify("thermal state: throttled");
        assert!(apply(&mut unqualified, directory.path()).unwrap().is_some());
        assert!(unqualified.regressions.is_empty());
    }
}
