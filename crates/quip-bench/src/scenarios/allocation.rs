//! The allocation pass of a full run (performance design 4.8): every
//! allocation scenario on fixtures whose histories grow but end with the
//! same byte-identical tail (`medium`, `long` and `xl`), so that B4, B4a
//! and B4t are results in the report and not only gates of the tests.
//!
//! Each scenario runs once per fixture in a `quip-perf __alloc-probe`
//! process against a `quip-perf __daemon` of its own on a fresh copy
//! ([`alloc::measure`]), so only the client is counted. A window's peak is
//! deterministic for a given build, so one probe is one sample. The first
//! fixture is the short history `S` that each later one, `L`, is compared
//! with:
//!
//! - `alloc.attach_client_peak.<fixture>` (B4) and
//!   `alloc.render_scaling.<append|resize|preview>.<fixture>` (B4a): `L`'s
//!   peak has a budget of `S`'s peak plus [`SCALING_ALLOWANCE`], and its
//!   client may receive no more history than `S`'s ([`alloc::check_history`],
//!   counted in `check.alloc`);
//! - `alloc.attach_client_total.<fixture>` and, for `L`,
//!   `alloc.attach_client_total_ratio.<fixture>` (B4t): `L`'s total over
//!   `S`'s, at most [`TOTAL_RATIO_BUDGET`];
//! - `alloc.<scenario>_peak.<fixture>` for `tree_open`, `picker_open` and
//!   `load_context`, and `export_html` on one fixture: reported with no
//!   budget and compared only with the baseline, because a load or an
//!   export grows with the chat by design.
//!
//! A probe that fails or whose window its setup masked counts in
//! `check.alloc` and leaves its results out.

use super::{Measured, Recorder, bench, check_measurement, file_label};
use crate::{
    Error,
    alloc::{self, SCALING_ALLOWANCE, Scenario},
    fixtures::FixtureCache,
    report::{self, Measurement, Report},
    synth::Profile,
};
use serde_json::json;
use std::{collections::HashMap, path::Path};

/// The name `--only` selects the allocation pass by.
pub const ALLOCATION: &str = "alloc";

/// B4t in full mode: a longer history's attach may allocate at most this
/// multiple of the shortest one's total.
pub const TOTAL_RATIO_BUDGET: f64 = 1.10;

/// What the allocation pass measures.
#[derive(Clone, Debug, PartialEq)]
pub struct Allocation {
    /// Fixtures that end with the same tail, the shortest history first:
    /// each later one is compared with the first.
    pub profiles: Vec<Profile>,
    pub scenarios: Vec<Scenario>,
    /// The one fixture `export_html` runs on: rendering a whole chat's
    /// export grows with the chat, so it is not compared across fixtures.
    pub export: Profile,
}

impl Allocation {
    /// Full mode's: every scenario on `medium`, `long` and `xl`, and
    /// `export_html` on `long`.
    pub fn full() -> Self {
        Self {
            profiles: vec![Profile::Medium, Profile::Long, Profile::Xl],
            scenarios: Scenario::ALL.to_vec(),
            export: Profile::Long,
        }
    }

    /// The probes the pass runs, fixture by fixture.
    pub fn probes(&self) -> Vec<(Profile, Scenario)> {
        self.profiles
            .iter()
            .flat_map(|&profile| {
                self.scenarios
                    .iter()
                    .filter(move |&&scenario| {
                        scenario != Scenario::ExportHtml || profile == self.export
                    })
                    .map(move |&scenario| (profile, scenario))
            })
            .collect()
    }
}

/// Whether `scenario`'s peak is compared across fixtures (B4, B4a).
fn scales(scenario: Scenario) -> bool {
    matches!(
        scenario,
        Scenario::Attach
            | Scenario::RenderAppend
            | Scenario::RenderResize
            | Scenario::RenderPreview
    )
}

/// The ID of `scenario`'s peak on the fixture labelled `fixture`.
pub fn peak_id(scenario: Scenario, fixture: &str) -> String {
    match scenario {
        Scenario::Attach => format!("alloc.attach_client_peak.{fixture}"),
        Scenario::RenderAppend => format!("alloc.render_scaling.append.{fixture}"),
        Scenario::RenderResize => format!("alloc.render_scaling.resize.{fixture}"),
        Scenario::RenderPreview => format!("alloc.render_scaling.preview.{fixture}"),
        other => format!("alloc.{}_peak.{fixture}", other.name()),
    }
}

/// One probe's outcome.
pub type Probed = Result<alloc::Measurement, String>;

/// The results of the probes in `probed`, in the order of
/// [`Allocation::probes`], and the problems that count in `check.alloc`.
pub fn results(
    allocation: &Allocation,
    probed: &HashMap<(Profile, Scenario), Probed>,
) -> (Vec<Measurement>, Vec<String>) {
    let mut results = Vec::new();
    let mut problems = Vec::new();
    let first = allocation.profiles.first().copied();
    for (profile, scenario) in allocation.probes() {
        let label = file_label(profile);
        let measured = match probed.get(&(profile, scenario)) {
            None => continue,
            Some(Err(problem)) => {
                problems.push(format!("{scenario} on {label}: {problem}"));
                continue;
            }
            Some(Ok(measured)) => measured,
        };
        let Some(peak) = measured.peak else {
            problems.push(format!(
                "{scenario} on {label}: the window was masked by its setup"
            ));
            continue;
        };
        // The short history this one is compared with, when both measured.
        let short = first
            .filter(|&first| first != profile && scales(scenario))
            .and_then(|first| match probed.get(&(first, scenario)) {
                Some(Ok(short)) if short.peak.is_some() => Some(short),
                _ => None,
            });
        if let Some(short) = short
            && let Err(problem) = alloc::check_history(short, measured)
        {
            problems.push(format!("{problem} ({label})"));
        }
        let budget = short
            .and_then(|short| short.peak)
            .map(|short| (short + SCALING_ALLOWANCE) as f64);
        let mut result =
            Measurement::from_samples(peak_id(scenario, &label), "bytes", &[peak as f64], budget);
        let breakdown = [
            ("total_bytes", measured.total as f64),
            ("retained_bytes", measured.window.retained() as f64),
            ("frames", measured.frames as f64),
            ("nodes", measured.nodes as f64),
            ("node_bytes", measured.node_bytes as f64),
            ("window_ms", measured.elapsed_us as f64 / 1000.0),
        ];
        for (name, value) in breakdown {
            result
                .breakdown
                .insert(name.into(), Some(report::tidy(value)));
        }
        results.push(result);
        if scenario == Scenario::Attach {
            results.push(Measurement::from_samples(
                format!("alloc.attach_client_total.{label}"),
                "bytes",
                &[measured.total as f64],
                None,
            ));
            if let Some(short) = short.filter(|short| short.total > 0) {
                results.push(Measurement::from_samples(
                    format!("alloc.attach_client_total_ratio.{label}"),
                    "ratio",
                    &[report::tidy(measured.total as f64 / short.total as f64)],
                    Some(TOTAL_RATIO_BUDGET),
                ));
            }
        }
    }
    (results, problems)
}

/// Runs the pass and adds its results, `check.alloc` and
/// `samples/alloc.jsonl` to `report`; returns why it stopped early when the
/// measured binary changed. The probes run `quip_perf` alone, but the pass
/// keeps the run's rule of stopping at the first fixture that finds the
/// measured binary changed.
pub(super) fn run(
    allocation: &Allocation,
    cache: &FixtureCache,
    seed: u64,
    quip_perf: &Path,
    recorder: &Recorder,
    report: &mut Report,
    measured: &mut Measured,
) -> Result<Option<String>, Error> {
    eprintln!(
        "quip-perf: allocation pass ({} probes)",
        allocation.probes().len()
    );
    let mut probed = HashMap::new();
    let mut rows = Vec::new();
    let mut refused = None;
    let mut problems = Vec::new();
    for &profile in &allocation.profiles {
        if let Some(change) = measured.changed() {
            refused = Some(change);
            break;
        }
        let label = file_label(profile);
        let fixture = match bench::fixture(cache, profile, seed) {
            Ok(fixture) => fixture,
            Err(error) => {
                problems.push(format!("{label}: the fixture was not built: {error}"));
                continue;
            }
        };
        let entry = (&fixture.manifest).into();
        if !report.environment.fixtures.contains(&entry) {
            report.environment.fixtures.push(entry);
        }
        for (_, scenario) in allocation
            .probes()
            .into_iter()
            .filter(|(of, _)| *of == profile)
        {
            eprintln!("quip-perf:   alloc {scenario} on {label}");
            let outcome = alloc::measure(quip_perf, &fixture, scenario)
                .map_err(|error| recorder.redactor.text(&error.to_string()));
            match &outcome {
                Ok(measurement) => rows.push(json!({
                    "fixture": label,
                    "measurement": measurement,
                })),
                Err(problem) => eprintln!("quip-perf:     {problem}"),
            }
            probed.insert((profile, scenario), outcome);
        }
    }
    let (results, found) = results(allocation, &probed);
    problems.extend(found);
    report.results.extend(results);
    report
        .results
        .push(check_measurement("check.alloc", problems.len()));
    rows.extend(
        problems
            .iter()
            .map(|problem| json!({"problem": recorder.redactor.text(problem)})),
    );
    recorder.rows(ALLOCATION, &rows)?;
    Ok(refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        alloc::{Reading, Window},
        report::{Mode, Status},
    };

    const MIB: u64 = 1024 * 1024;

    /// A probe whose window peaked at `peak` (or was masked) after
    /// allocating `total` bytes and receiving `nodes` history nodes.
    fn probe(scenario: Scenario, peak: Option<u64>, total: u64, nodes: u64) -> Probed {
        let window = Window {
            start: Reading {
                allocated: MIB,
                max_allocated: 2 * MIB,
                total_allocated: 10 * MIB,
            },
            end: Reading {
                allocated: MIB + 4096,
                max_allocated: peak.unwrap_or(2 * MIB),
                total_allocated: 10 * MIB + total,
            },
        };
        Ok(alloc::Measurement {
            scenario,
            window,
            peak: window.peak(),
            total: window.total(),
            masked: window.peak().is_none(),
            frames: 2,
            nodes,
            node_bytes: nodes * 100,
            elapsed_us: 12_500,
        })
    }

    fn find<'a>(results: &'a [Measurement], id: &str) -> &'a Measurement {
        results
            .iter()
            .find(|result| result.id == id)
            .unwrap_or_else(|| panic!("no {id} in {:?}", ids(results)))
    }

    fn ids(results: &[Measurement]) -> Vec<&str> {
        results.iter().map(|result| result.id.as_str()).collect()
    }

    #[test]
    fn full_mode_probes_every_scenario_on_each_fixture_and_exports_one() {
        let full = Allocation::full();
        let probes = full.probes();
        assert_eq!(probes.len(), 3 * 7 + 1);
        assert_eq!(probes[0], (Profile::Medium, Scenario::Attach));
        let exports: Vec<_> = probes
            .iter()
            .filter(|(_, scenario)| *scenario == Scenario::ExportHtml)
            .collect();
        assert_eq!(exports, [&(Profile::Long, Scenario::ExportHtml)]);
        for profile in [Profile::Medium, Profile::Long, Profile::Xl] {
            for scenario in [Scenario::Attach, Scenario::LoadContext] {
                assert!(probes.contains(&(profile, scenario)));
            }
        }
    }

    #[test]
    fn a_longer_history_is_judged_against_the_shortest() {
        let allocation = Allocation {
            profiles: vec![Profile::Medium, Profile::Long, Profile::Xl],
            scenarios: vec![
                Scenario::Attach,
                Scenario::RenderAppend,
                Scenario::TreeOpen,
                Scenario::ExportHtml,
            ],
            export: Profile::Long,
        };
        let mut probed = HashMap::new();
        let base = 3 * MIB;
        for (profile, extra, total, nodes) in [
            (Profile::Medium, 0, 8 * MIB, 100),
            (Profile::Long, MIB, 8 * MIB + MIB / 2, 100),
            // Over the allowance, with 25% more allocated and more history.
            (Profile::Xl, MIB + 1, 10 * MIB, 101),
        ] {
            probed.insert(
                (profile, Scenario::Attach),
                probe(Scenario::Attach, Some(base + extra), total, nodes),
            );
            probed.insert(
                (profile, Scenario::RenderAppend),
                probe(Scenario::RenderAppend, Some(base + extra), total, nodes),
            );
            probed.insert(
                (profile, Scenario::TreeOpen),
                probe(Scenario::TreeOpen, Some(base + 7 * extra), total, 0),
            );
        }
        probed.insert(
            (Profile::Long, Scenario::ExportHtml),
            probe(Scenario::ExportHtml, Some(40 * MIB), 90 * MIB, 0),
        );
        let (results, problems) = results(&allocation, &probed);
        assert_eq!(
            ids(&results),
            [
                "alloc.attach_client_peak.medium",
                "alloc.attach_client_total.medium",
                "alloc.render_scaling.append.medium",
                "alloc.tree_open_peak.medium",
                "alloc.attach_client_peak.long",
                "alloc.attach_client_total.long",
                "alloc.attach_client_total_ratio.long",
                "alloc.render_scaling.append.long",
                "alloc.tree_open_peak.long",
                "alloc.export_html_peak.long",
                "alloc.attach_client_peak.xl",
                "alloc.attach_client_total.xl",
                "alloc.attach_client_total_ratio.xl",
                "alloc.render_scaling.append.xl",
                "alloc.tree_open_peak.xl",
            ]
        );
        let mut report = Report::new(
            Mode::Full,
            time::OffsetDateTime::UNIX_EPOCH,
            Vec::new(),
            report::Build::default(),
            report::Hardware::default(),
        );
        report.results = results;
        report.settle();
        let status = |id: &str| find(&report.results, id).status;
        // The shortest history is the reference: no budget.
        let medium = find(&report.results, "alloc.attach_client_peak.medium");
        assert_eq!((medium.budget, medium.max), (None, Some(base as f64)));
        assert_eq!(medium.breakdown["total_bytes"], Some((8 * MIB) as f64));
        assert_eq!(medium.breakdown["nodes"], Some(100.0));
        assert_eq!(medium.breakdown["retained_bytes"], Some(4096.0));
        assert_eq!(medium.breakdown["window_ms"], Some(12.5));
        // Exactly 1 MiB more passes; a byte more fails. The gates hold in
        // an unqualified run.
        let long = find(&report.results, "alloc.attach_client_peak.long");
        assert_eq!(long.budget, Some((base + MIB) as f64));
        assert_eq!(status("alloc.attach_client_peak.long"), Status::Pass);
        assert_eq!(status("alloc.render_scaling.append.long"), Status::Pass);
        assert_eq!(status("alloc.attach_client_peak.xl"), Status::Fail);
        assert_eq!(status("alloc.render_scaling.append.xl"), Status::Fail);
        // B4t: 1.0625 passes, 1.25 fails.
        let ratio = find(&report.results, "alloc.attach_client_total_ratio.long");
        assert_eq!((ratio.unit.as_str(), ratio.max), ("ratio", Some(1.0625)));
        assert_eq!(ratio.budget, Some(TOTAL_RATIO_BUDGET));
        assert_eq!(status("alloc.attach_client_total_ratio.long"), Status::Pass);
        assert_eq!(status("alloc.attach_client_total_ratio.xl"), Status::Fail);
        // Totals and the scenarios that grow by design are only reported.
        for id in [
            "alloc.attach_client_total.xl",
            "alloc.tree_open_peak.xl",
            "alloc.export_html_peak.long",
        ] {
            assert_eq!(find(&report.results, id).budget, None, "{id}");
            assert_eq!(status(id), Status::Info, "{id}");
        }
        // The extra node counts against check.alloc, once per scenario.
        assert_eq!(problems.len(), 2, "{problems:#?}");
        assert!(
            problems
                .iter()
                .all(|problem| problem.contains("received 101 nodes") && problem.ends_with("(xl)")),
            "{problems:#?}"
        );
    }

    #[test]
    fn a_failed_or_masked_probe_counts_as_a_problem_and_reports_nothing() {
        let allocation = Allocation {
            profiles: vec![Profile::Tail, Profile::Small],
            scenarios: vec![Scenario::Attach, Scenario::RenderResize],
            export: Profile::Small,
        };
        let mut probed = HashMap::new();
        probed.insert(
            (Profile::Tail, Scenario::Attach),
            probe(Scenario::Attach, None, MIB, 100),
        );
        probed.insert(
            (Profile::Small, Scenario::Attach),
            probe(Scenario::Attach, Some(3 * MIB), MIB, 100),
        );
        probed.insert(
            (Profile::Tail, Scenario::RenderResize),
            Err("quip-perf __daemon did not accept clients within 30 s".into()),
        );
        // Small's resize never ran: the run stopped.
        let (results, problems) = results(&allocation, &probed);
        // Without its reference, small's peak has no budget and no ratio.
        assert_eq!(
            ids(&results),
            [
                "alloc.attach_client_peak.small",
                "alloc.attach_client_total.small"
            ]
        );
        assert_eq!(results[0].budget, None);
        assert_eq!(
            problems,
            [
                "attach on tail: the window was masked by its setup",
                "render_resize on tail: quip-perf __daemon did not accept clients within 30 s",
            ]
        );
    }
}
