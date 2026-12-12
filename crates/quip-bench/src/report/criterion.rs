//! Reads criterion's output into report results (`micro.<benchmark>`).
//!
//! Criterion writes each benchmark's latest run to
//! `<criterion dir>/<group>/<function>/<value>/new/`: `benchmark.json` names
//! it (`full_id`, `throughput`), `estimates.json` holds the mean, median,
//! standard deviation and MAD in nanoseconds per iteration with bootstrap
//! confidence intervals, and `sample.json` the measured iteration counts and
//! times. Its saved baselines live beside `new/` and are ignored: the only
//! comparison source is `docs/performance/baselines/<profile>.json`.

use super::{Measurement, Throughput, tidy};
use crate::{Error, stats};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

/// The result ID prefix of microbenchmarks.
pub const PREFIX: &str = "micro.";
/// Criterion scales its MAD by this to estimate a normal standard deviation.
const CRITERION_MAD_SCALE: f64 = 1.4826;

#[derive(Deserialize)]
struct BenchmarkFile {
    full_id: String,
    #[serde(default)]
    throughput: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Interval {
    confidence_level: f64,
    lower_bound: f64,
    upper_bound: f64,
}

#[derive(Deserialize)]
struct Estimate {
    confidence_interval: Interval,
    point_estimate: f64,
}

#[derive(Deserialize)]
struct Estimates {
    mean: Estimate,
    median: Estimate,
    median_abs_dev: Estimate,
    std_dev: Estimate,
}

#[derive(Deserialize)]
struct SampleFile {
    iters: Vec<f64>,
    times: Vec<f64>,
}

/// Every benchmark under `directory`, sorted by ID.
pub fn ingest(directory: &Path) -> Result<Vec<Measurement>, Error> {
    if !directory.is_dir() {
        return Err(Error::Report(format!(
            "{} is not a criterion output directory",
            directory.display()
        )));
    }
    let mut runs = Vec::new();
    find_runs(directory, &mut runs)?;
    let mut results = Vec::new();
    let mut seen = BTreeSet::new();
    for run in runs {
        let result = read_run(&run)?;
        if !seen.insert(result.id.clone()) {
            return Err(Error::Report(format!(
                "criterion output names {} twice",
                result.id
            )));
        }
        results.push(result);
    }
    results.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(results)
}

/// `new/` directories holding a `benchmark.json`. Symbolic links are not
/// followed.
fn find_runs(directory: &Path, runs: &mut Vec<PathBuf>) -> Result<(), Error> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        if entry.file_name() == "new" && path.join("benchmark.json").is_file() {
            runs.push(path);
        } else {
            find_runs(&path, runs)?;
        }
    }
    Ok(())
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Error> {
    serde_json::from_slice(&fs::read(path)?)
        .map_err(|error| Error::Report(format!("{}: {error}", path.display())))
}

fn read_run(run: &Path) -> Result<Measurement, Error> {
    let benchmark: BenchmarkFile = read(&run.join("benchmark.json"))?;
    let estimates: Estimates = read(&run.join("estimates.json"))?;
    let sample_path = run.join("sample.json");
    let samples = if sample_path.is_file() {
        let sample: SampleFile = read(&sample_path)?;
        if sample.iters.len() != sample.times.len() {
            return Err(Error::Report(format!(
                "{}: {} iteration counts for {} times",
                sample_path.display(),
                sample.iters.len(),
                sample.times.len()
            )));
        }
        sample
            .iters
            .iter()
            .zip(&sample.times)
            .map(|(iters, time)| time / iters)
            .collect()
    } else {
        Vec::new()
    };
    let summary = stats::summarize(&samples);
    let tail = |pick: fn(&stats::Summary) -> f64| {
        summary
            .as_ref()
            .map(pick)
            .filter(|value| value.is_finite())
            .map(tidy)
    };
    let finite = |value: f64| value.is_finite().then(|| tidy(value));
    let interval = &estimates.mean.confidence_interval;
    let ci95 = ((interval.confidence_level - 0.95).abs() < 1e-9
        && interval.lower_bound.is_finite()
        && interval.upper_bound.is_finite())
    .then(|| [tidy(interval.lower_bound), tidy(interval.upper_bound)]);
    Ok(Measurement {
        id: format!("{PREFIX}{}", benchmark.full_id),
        unit: "ns".into(),
        n: samples.len() as u64,
        timeouts: 0,
        p50: finite(estimates.median.point_estimate),
        p95: tail(|summary| summary.p95),
        p99: tail(|summary| summary.p99),
        max: tail(|summary| summary.max),
        mean: finite(estimates.mean.point_estimate),
        stddev: finite(estimates.std_dev.point_estimate),
        ci95,
        mad: finite(estimates.median_abs_dev.point_estimate / CRITERION_MAD_SCALE),
        budget: None,
        status: super::Status::Info,
        breakdown: Default::default(),
        throughput: benchmark.throughput.as_ref().and_then(throughput),
    })
}

/// Criterion's `Throughput` enum as serde writes it: `{"Bytes": 1024}`,
/// `{"ElementsAndBytes": {"elements": 8, "bytes": 1024}}`.
fn throughput(value: &serde_json::Value) -> Option<Throughput> {
    let (kind, amount) = value.as_object()?.iter().next()?;
    let (unit, per_iteration) = match kind.as_str() {
        "Bytes" | "BytesDecimal" => ("bytes", amount.as_u64()?),
        "Bits" => ("bits", amount.as_u64()?),
        "Elements" => ("elements", amount.as_u64()?),
        "ElementsAndBytes" => ("elements", amount.get("elements")?.as_u64()?),
        _ => return None,
    };
    Some(Throughput {
        unit: unit.into(),
        per_iteration,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn estimate(point: f64, low: f64, high: f64) -> serde_json::Value {
        json!({
            "confidence_interval": {
                "confidence_level": 0.95,
                "lower_bound": low,
                "upper_bound": high,
            },
            "point_estimate": point,
            "standard_error": 1.0,
        })
    }

    /// One benchmark's `new/` directory, as criterion 0.8 writes it.
    fn write_run(
        root: &Path,
        directory: &str,
        id: &str,
        throughput: serde_json::Value,
        samples: Option<(Vec<f64>, Vec<f64>)>,
    ) {
        let run = root.join(directory).join("new");
        fs::create_dir_all(&run).unwrap();
        let parts: Vec<&str> = id.split('/').collect();
        fs::write(
            run.join("benchmark.json"),
            json!({
                "group_id": parts[0],
                "function_id": parts.get(1),
                "value_str": parts.get(2),
                "throughput": throughput,
                "full_id": id,
                "directory_name": directory,
                "title": id,
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            run.join("estimates.json"),
            json!({
                "mean": estimate(1_050.0, 1_000.0, 1_100.0),
                "median": estimate(1_000.0, 990.0, 1_010.0),
                "median_abs_dev": estimate(29.652, 20.0, 40.0),
                "slope": null,
                "std_dev": estimate(80.0, 70.0, 90.0),
            })
            .to_string(),
        )
        .unwrap();
        if let Some((iters, times)) = samples {
            fs::write(
                run.join("sample.json"),
                json!({"sampling_mode": "Linear", "iters": iters, "times": times}).to_string(),
            )
            .unwrap();
        }
        // A saved baseline beside it is ignored.
        let base = root.join(directory).join("base");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("benchmark.json"), "not read").unwrap();
    }

    #[test]
    fn reads_estimates_samples_and_throughput() {
        let root = tempfile::tempdir().unwrap();
        write_run(
            root.path(),
            "stream/sse_decode/text_64 B",
            "stream/sse_decode/text_64 B",
            json!({"Bytes": 1_048_576}),
            Some((
                vec![1.0, 2.0, 3.0, 4.0],
                vec![1_000.0, 2_200.0, 2_970.0, 4_400.0],
            )),
        );
        write_run(
            root.path(),
            "store/append_node",
            "store/append_node",
            serde_json::Value::Null,
            None,
        );
        write_run(
            root.path(),
            "mail/store_send/1kib",
            "mail/store_send/1kib",
            json!({"ElementsAndBytes": {"elements": 8, "bytes": 8_192}}),
            None,
        );
        fs::write(root.path().join("report.html"), "ignored").unwrap();
        let results = ingest(root.path()).unwrap();
        let ids: Vec<&str> = results.iter().map(|result| result.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "micro.mail/store_send/1kib",
                "micro.store/append_node",
                "micro.stream/sse_decode/text_64 B",
            ]
        );
        let decode = &results[2];
        assert_eq!(decode.unit, "ns");
        assert_eq!(decode.n, 4);
        assert_eq!(decode.p50, Some(1_000.0));
        assert_eq!(decode.mean, Some(1_050.0));
        assert_eq!(decode.stddev, Some(80.0));
        assert_eq!(decode.ci95, Some([1_000.0, 1_100.0]));
        // Criterion's MAD of 29.652 is 20 unscaled.
        assert_eq!(decode.mad, Some(20.0));
        // Per-iteration times 1000, 1100, 990, 1100.
        assert_eq!(decode.p95, Some(1_100.0));
        assert_eq!(decode.max, Some(1_100.0));
        assert_eq!(
            decode.throughput,
            Some(Throughput {
                unit: "bytes".into(),
                per_iteration: 1_048_576,
            })
        );
        let append = &results[1];
        assert_eq!(
            (append.n, append.p95, append.throughput.clone()),
            (0, None, None)
        );
        assert_eq!(
            results[0].throughput,
            Some(Throughput {
                unit: "elements".into(),
                per_iteration: 8,
            })
        );
        assert!(results.iter().all(|result| result.value() == Some(1_000.0)));
    }

    #[test]
    fn refuses_broken_and_missing_output() {
        let root = tempfile::tempdir().unwrap();
        assert!(ingest(&root.path().join("absent")).is_err());
        assert!(ingest(root.path()).unwrap().is_empty());
        write_run(
            root.path(),
            "a",
            "a/b",
            serde_json::Value::Null,
            Some((vec![1.0], vec![1.0, 2.0])),
        );
        let error = ingest(root.path()).unwrap_err().to_string();
        assert!(error.contains("iteration counts"), "{error}");
        fs::remove_file(root.path().join("a/new/sample.json")).unwrap();
        write_run(root.path(), "b", "a/b", serde_json::Value::Null, None);
        let error = ingest(root.path()).unwrap_err().to_string();
        assert!(error.contains("twice"), "{error}");
        fs::write(root.path().join("b/new/estimates.json"), "{}").unwrap();
        let error = ingest(root.path()).unwrap_err().to_string();
        assert!(error.contains("estimates.json"), "{error}");
    }
}
