//! The Markdown form of a report: a deterministic function of the JSON, so
//! `quip-perf report --check` can compare a published page with its
//! sidecar.

use super::{
    Hardware, IdleFootprint, Live, Measurement, ProcessMemory, Report, Status, Throughput,
};
use crate::stats::MetricClass;
use std::fmt::Write as _;

/// The version of this rendering, named on a page's first line. A published
/// page is compared with its sidecar only by a `quip-perf` that renders the
/// same version, so bump it whenever the rendering changes.
pub const MARKDOWN_VERSION: u32 = 2;

/// The first line of a page: an HTML comment, which Markdown does not show.
const MARKER_PREFIX: &str = "<!-- quip-perf-markdown/";
const MARKER_SUFFIX: &str = " -->";

/// The rendering version a page names on its first line, if it is a
/// `quip-perf` page.
pub fn version(page: &str) -> Option<u32> {
    page.lines()
        .next()?
        .strip_prefix(MARKER_PREFIX)?
        .strip_suffix(MARKER_SUFFIX)?
        .parse()
        .ok()
}

/// Renders `report` as Markdown.
pub fn render(report: &Report) -> String {
    let mut out = String::new();
    line(
        &mut out,
        &format!("{MARKER_PREFIX}{MARKDOWN_VERSION}{MARKER_SUFFIX}"),
    );
    line(&mut out, &format!("# Performance report {}", report.id));
    blank(&mut out);
    summary(&mut out, report);
    hardware(&mut out, &report.hardware);
    environment(&mut out, report);
    results(&mut out, report);
    micro(&mut out, report);
    regressions(&mut out, report);
    ipc(&mut out, report);
    resources(&mut out, report);
    timings(&mut out, report);
    live(&mut out, report);
    if !report.notes.trim().is_empty() {
        line(&mut out, "## Notes");
        blank(&mut out);
        line(&mut out, report.notes.trim());
        blank(&mut out);
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

fn line(out: &mut String, text: &str) {
    out.push_str(text);
    out.push('\n');
}

fn blank(out: &mut String) {
    out.push('\n');
}

/// A table cell: pipes escaped, line breaks flattened.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\n', '\r'], " ")
}

fn code(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let fence = if text.contains('`') { "``" } else { "`" };
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{}{pad}{fence}", cell(text))
}

fn table(out: &mut String, header: &[&str], align: &str, rows: &[Vec<String>]) {
    line(out, &format!("| {} |", header.join(" | ")));
    let separators: Vec<&str> = align
        .chars()
        .map(|c| if c == 'r' { "---:" } else { "---" })
        .collect();
    line(out, &format!("| {} |", separators.join(" | ")));
    for row in rows {
        line(out, &format!("| {} |", row.join(" | ")));
    }
    blank(out);
}

fn fields(out: &mut String, rows: Vec<(&str, String)>) {
    let rows: Vec<Vec<String>> = rows
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| vec![name.to_owned(), value])
        .collect();
    if !rows.is_empty() {
        table(out, &["Field", "Value"], "ll", &rows);
    }
}

fn or_empty<T>(value: &Option<T>, show: impl Fn(&T) -> String) -> String {
    value.as_ref().map(show).unwrap_or_default()
}

fn yes_no(value: bool) -> String {
    if value { "yes" } else { "no" }.into()
}

/// Digits grouped by thousands.
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / 1_073_741_824.0)
}

/// Up to three decimals, trailing zeros dropped.
fn decimal(value: f64) -> String {
    let text = format!("{value:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" {
        "0".into()
    } else {
        text.into()
    }
}

/// [`decimal`], or `—` for a value that is absent or not finite.
fn maybe_decimal(value: Option<f64>) -> String {
    value
        .filter(|value| value.is_finite())
        .map_or_else(|| "—".into(), decimal)
}

/// A nanosecond duration in the largest unit that keeps it at least 1.
fn duration_ns(value: f64) -> String {
    if value < 1e3 {
        format!("{value:.1} ns")
    } else if value < 1e6 {
        format!("{:.2} µs", value / 1e3)
    } else if value < 1e9 {
        format!("{:.2} ms", value / 1e6)
    } else {
        format!("{:.2} s", value / 1e9)
    }
}

/// A value in its unit's usual precision.
fn value(value: Option<f64>, unit: &str) -> String {
    let Some(value) = value else {
        return "—".into();
    };
    match unit {
        "ms" | "MiB" | "pct" | "%" => format!("{value:.1}"),
        "ns" => duration_ns(value),
        "bytes" | "count" | "requests" | "frames" => grouped(value.round().max(0.0) as u64),
        _ => decimal(value),
    }
}

fn summary(out: &mut String, report: &Report) {
    let qualified = if report.qualified {
        "yes".to_owned()
    } else if report.unqualified_reasons.is_empty() {
        "no".to_owned()
    } else {
        format!("no: {}", report.unqualified_reasons.join("; "))
    };
    let build = &report.build;
    let commit = or_empty(&build.git_commit, |commit| {
        let dirty = match build.git_dirty {
            Some(true) => " (dirty)",
            Some(false) => " (clean)",
            None => "",
        };
        format!("{}{dirty}", code(commit))
    });
    let profile = or_empty(&build.cargo_profile, |profile| {
        let settings = or_empty(&build.profile_settings, |settings| {
            format!(
                " (lto {}, codegen-units {}, strip {}, opt-level {}, debug {})",
                setting(&settings.lto),
                setting(&settings.codegen_units),
                setting(&settings.strip),
                setting(&settings.opt_level),
                setting(&settings.debug)
            )
        });
        format!("{profile}{settings}")
    });
    fields(
        out,
        vec![
            ("Mode", report.mode.as_str().into()),
            ("Qualified", cell(&qualified)),
            ("Command", code(&shell_words(&report.command))),
            ("Commit", commit),
            (
                "Cargo.lock",
                or_empty(&build.cargo_lock_sha256, |hash| code(hash)),
            ),
            ("Compiler", or_empty(&build.rustc, |rustc| cell(rustc))),
            ("Target", or_empty(&build.target, |target| code(target))),
            ("Cargo profile", profile),
            ("Rust flags", code(&build.rustflags)),
            (
                "Profile hash",
                or_empty(&build.profile_hash, |hash| code(hash)),
            ),
            (
                "Quip binary",
                or_empty(&build.quip_binary_sha256, |hash| code(hash)),
            ),
            (
                "Quip features",
                or_empty(&build.quip_features_digest, |hash| code(hash)),
            ),
            (
                "Quip build",
                or_empty(&build.quip_build_identity, |identity| code(identity)),
            ),
            (
                "Harness binary",
                or_empty(&build.harness_binary_sha256, |hash| code(hash)),
            ),
        ],
    );
}

/// A Cargo setting as written in a manifest, without JSON quotes.
fn setting(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => cell(text),
        serde_json::Value::Null => "unset".into(),
        value => cell(&value.to_string()),
    }
}

/// The command line, with arguments that need it single-quoted.
fn shell_words(words: &[String]) -> String {
    words
        .iter()
        .map(|word| {
            if !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,~<>".contains(c))
            {
                word.clone()
            } else {
                format!("'{}'", word.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn hardware(out: &mut String, hardware: &Hardware) {
    line(out, "## Hardware");
    blank(out);
    let flag = |value: &Option<bool>| or_empty(value, |value| yes_no(*value));
    fields(
        out,
        vec![
            ("Profile", code(&hardware.profile_id)),
            ("Host fingerprint", code(&hardware.host_fingerprint)),
            ("OS", or_empty(&hardware.os, |os| cell(os))),
            ("Kernel", or_empty(&hardware.kernel, |kernel| cell(kernel))),
            ("CPU", or_empty(&hardware.cpu, |cpu| cell(cpu))),
            (
                "Physical cores",
                or_empty(&hardware.cores_physical, u32::to_string),
            ),
            (
                "Performance cores",
                or_empty(&hardware.cores_performance, u32::to_string),
            ),
            (
                "Memory",
                or_empty(&hardware.memory_bytes, |bytes| gib(*bytes)),
            ),
            (
                "Storage",
                or_empty(&hardware.storage, |storage| cell(storage)),
            ),
            ("Power", or_empty(&hardware.power, |power| cell(power))),
            (
                "Thermal",
                or_empty(&hardware.thermal, |thermal| cell(thermal)),
            ),
            ("Low Power Mode", flag(&hardware.low_power_mode)),
            ("Virtualized", flag(&hardware.virtualized)),
            ("GPU", or_empty(&hardware.gpu, |gpu| cell(gpu))),
            (
                "GPU driver",
                or_empty(&hardware.gpu_driver, |driver| cell(driver)),
            ),
            (
                "CPU governor",
                or_empty(&hardware.cpu_governor, |governor| cell(governor)),
            ),
            ("CPU set", or_empty(&hardware.cpuset, |cpuset| cell(cpuset))),
        ],
    );
}

fn environment(out: &mut String, report: &Report) {
    let environment = &report.environment;
    let mut rows = vec![];
    if let Some(pty) = &environment.pty {
        let keys: Vec<String> = pty
            .keys
            .iter()
            .map(|(key, encoding)| format!("{key} {encoding}"))
            .collect();
        let keys = if keys.is_empty() {
            String::new()
        } else {
            format!(", keys: {}", keys.join(", "))
        };
        rows.push((
            "Terminal",
            cell(&format!(
                "{}x{} {}, replies {}{keys}",
                pty.cols, pty.rows, pty.term, pty.terminal_replies
            )),
        ));
    }
    rows.push((
        "TUI mode",
        or_empty(&environment.tui_mode, |mode| cell(mode)),
    ));
    rows.push((
        "Daemon",
        or_empty(&environment.daemon, |daemon| cell(daemon)),
    ));
    if let Some(backend) = &environment.backend {
        let rate = or_empty(&backend.rate_tok_s, |rate| format!("{rate} tok/s"));
        let rate = if rate.is_empty() {
            "unthrottled".into()
        } else {
            rate
        };
        let ttft = or_empty(&backend.ttft_ms, |ttft| format!(", first token {ttft} ms"));
        let context = or_empty(&backend.context_tokens, |tokens| {
            format!(", context {}", grouped(*tokens))
        });
        rows.push((
            "Backend",
            cell(&format!("{}, {rate}{ttft}{context}", backend.kind)),
        ));
    }
    let neighbors = &environment.neighbors;
    let engines: Vec<String> = neighbors
        .engines
        .iter()
        .map(|engine| format!("{} {}", engine.command, mib(engine.footprint)))
        .collect();
    rows.push(("Engines", cell(&engines.join(", "))));
    rows.push((
        "Other CPU",
        or_empty(&neighbors.other_cpu_cores, |cores| {
            format!("{} cores", decimal(*cores))
        }),
    ));
    rows.push((
        "Memory pressure",
        or_empty(&neighbors.memory_pressure, |pressure| cell(pressure)),
    ));
    let mut section = String::new();
    fields(&mut section, rows);
    if !environment.fixtures.is_empty() {
        let rows: Vec<Vec<String>> = environment
            .fixtures
            .iter()
            .map(|fixture| {
                vec![
                    code(&fixture.profile),
                    fixture.seed.to_string(),
                    fixture.synth_version.to_string(),
                    code(fixture.digest.get(..12).unwrap_or(&fixture.digest)),
                    grouped(fixture.nominal_tokens),
                    grouped(fixture.nodes),
                ]
            })
            .collect();
        table(
            &mut section,
            &["Fixture", "Seed", "Synth", "Digest", "Tokens", "Nodes"],
            "lrrlrr",
            &rows,
        );
    }
    if !section.is_empty() {
        line(out, "## Environment");
        blank(out);
        out.push_str(&section);
    }
}

fn budget(result: &Measurement) -> String {
    or_empty(&result.budget, |budget| {
        format!(
            "{} {}",
            result.class().budget_relation(),
            value(Some(*budget), &result.unit)
        )
    })
}

fn results(out: &mut String, report: &Report) {
    let rows: Vec<Vec<String>> = report
        .results
        .iter()
        .filter(|result| result.class() != MetricClass::Micro)
        .map(|result| {
            let mut id = code(&result.id);
            for (name, extra) in &result.breakdown {
                let _ = write!(id, "<br>{} {}", cell(name), maybe_decimal(*extra));
            }
            vec![
                id,
                cell(&result.unit),
                result.n.to_string(),
                result.timeouts.to_string(),
                value(result.p50, &result.unit),
                value(result.p95, &result.unit),
                value(result.p99, &result.unit),
                value(result.max, &result.unit),
                budget(result),
                status(result.status),
            ]
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    line(out, "## Results");
    blank(out);
    let budgets = &report.budgets;
    line(
        out,
        &format!(
            "Plan budgets: warm attach p95 under {} ms, keystroke p95 under {} ms, frame p95 under {} ms, idle footprint under {} MiB.",
            budgets.attach_warm_p95_ms,
            budgets.keystroke_p95_ms,
            budgets.frame_p95_ms,
            budgets.idle_footprint_mib
        ),
    );
    blank(out);
    table(
        out,
        &[
            "Metric", "Unit", "n", "Timeouts", "p50", "p95", "p99", "Max", "Budget", "Status",
        ],
        "llrrrrrrrl",
        &rows,
    );
}

fn status(status: Status) -> String {
    match status {
        Status::Fail => "**fail**".into(),
        status => status.as_str().into(),
    }
}

fn throughput(throughput: &Option<Throughput>, median_ns: Option<f64>) -> String {
    let (Some(throughput), Some(median)) = (throughput, median_ns) else {
        return String::new();
    };
    if median <= 0.0 {
        return String::new();
    }
    let per_second = throughput.per_iteration as f64 / (median / 1e9);
    match throughput.unit.as_str() {
        "bytes" => format!("{:.1} MiB/s", per_second / 1_048_576.0),
        unit => format!("{} {unit}/s", grouped(per_second.round() as u64)),
    }
}

fn micro(out: &mut String, report: &Report) {
    let rows: Vec<Vec<String>> = report
        .results
        .iter()
        .filter(|result| result.class() == MetricClass::Micro)
        .map(|result| {
            let ci = or_empty(&result.ci95, |[low, high]| {
                format!("{} – {}", duration_ns(*low), duration_ns(*high))
            });
            vec![
                code(result.id.strip_prefix("micro.").unwrap_or(&result.id)),
                result.n.to_string(),
                value(result.p50, "ns"),
                value(result.mean, "ns"),
                ci,
                value(result.mad, "ns"),
                throughput(&result.throughput, result.p50),
            ]
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    line(out, "## Microbenchmarks");
    blank(out);
    table(
        out,
        &[
            "Benchmark",
            "Samples",
            "Median",
            "Mean",
            "Mean 95% CI",
            "MAD",
            "Throughput",
        ],
        "lrrrlrr",
        &rows,
    );
}

fn regressions(out: &mut String, report: &Report) {
    if report.regressions.is_empty() {
        return;
    }
    let unit = |id: &str| {
        report
            .results
            .iter()
            .find(|result| result.id == id)
            .map_or("", |result| result.unit.as_str())
    };
    let rows: Vec<Vec<String>> = report
        .regressions
        .iter()
        .map(|regression| {
            let unit = unit(&regression.id);
            let status = serde_json::to_value(regression.status)
                .ok()
                .and_then(|status| status.as_str().map(str::to_owned))
                .unwrap_or_default();
            vec![
                code(&regression.id),
                value(Some(regression.baseline), unit),
                value(regression.value, unit),
                or_empty(&regression.tolerance_pct, |pct| {
                    format!("{}%", decimal(*pct))
                }),
                if status == "fail" {
                    "**fail**".into()
                } else {
                    status
                },
            ]
        })
        .collect();
    line(out, "## Regressions");
    blank(out);
    table(
        out,
        &["Metric", "Baseline", "Value", "Fail over", "Status"],
        "lrrrl",
        &rows,
    );
}

fn ipc(out: &mut String, report: &Report) {
    if report.ipc.is_empty() {
        return;
    }
    line(out, "## IPC");
    blank(out);
    for (window, ipc) in &report.ipc {
        line(
            out,
            &format!(
                "`{}`: {} requests before `attach_done`, {} response bytes.",
                cell(window),
                ipc.requests_before_attach_done,
                grouped(ipc.bytes)
            ),
        );
        blank(out);
        let rows: Vec<Vec<String>> = ipc
            .actions
            .iter()
            .map(|(action, counts)| {
                vec![
                    code(action),
                    grouped(counts.requests),
                    grouped(counts.max_response_bytes),
                    or_empty(&counts.record_bytes, |bytes| grouped(*bytes)),
                ]
            })
            .collect();
        if !rows.is_empty() {
            table(
                out,
                &["Action", "Requests", "Largest response", "Record bytes"],
                "lrrr",
                &rows,
            );
        }
    }
}

fn memory(memory: &ProcessMemory) -> String {
    let parts: Vec<String> = [
        ("footprint", memory.footprint),
        ("PSS", memory.pss),
        ("RSS", memory.rss),
        ("anon", memory.anon),
        ("file", memory.file),
    ]
    .into_iter()
    .filter_map(|(name, bytes)| bytes.map(|bytes| format!("{name} {}", mib(bytes))))
    .collect();
    parts.join(", ")
}

fn footprint_rows(name: &str, footprint: &IdleFootprint) -> Vec<Vec<String>> {
    let excluded: Vec<String> = footprint
        .excluded
        .iter()
        .map(|process| format!("{} {}", process.command, mib(process.footprint)))
        .collect();
    vec![vec![
        name.to_owned(),
        footprint
            .gated_total_mib
            .filter(|total| total.is_finite())
            .map_or_else(|| "—".into(), |total| format!("{total:.1} MiB")),
        cell(&memory(&footprint.daemon)),
        cell(&memory(&footprint.tui)),
        cell(&excluded.join(", ")),
    ]]
}

fn resources(out: &mut String, report: &Report) {
    let resources = &report.resources;
    let mut rows = Vec::new();
    if let Some(footprint) = &resources.idle_fresh {
        rows.extend(footprint_rows("idle, fresh", footprint));
    }
    if let Some(footprint) = &resources.idle_after_activity {
        rows.extend(footprint_rows("idle, after activity", footprint));
    }
    let mut extra = Vec::new();
    if let Some(peak) = resources.attach_peak {
        extra.push(format!("Terminal peak during attach: {}.", mib(peak)));
    }
    if let Some(cpu) = &resources.idle_cpu_pct {
        extra.push(format!(
            "Idle CPU: daemon {}%, terminal {}%.",
            maybe_decimal(cpu.daemon),
            maybe_decimal(cpu.tui)
        ));
    }
    if rows.is_empty() && extra.is_empty() {
        return;
    }
    line(out, "## Resources");
    blank(out);
    if !rows.is_empty() {
        table(
            out,
            &["Window", "Gated total", "Daemon", "Terminal", "Excluded"],
            "lrlll",
            &rows,
        );
    }
    for text in extra {
        line(out, &text);
    }
    if !out.ends_with("\n\n") {
        blank(out);
    }
}

fn spans(spans: &std::collections::BTreeMap<String, Option<f64>>) -> String {
    spans
        .iter()
        .map(|(name, ms)| format!("{} {}", cell(name), maybe_decimal(*ms)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn timings(out: &mut String, report: &Report) {
    if report.timings.is_empty() {
        return;
    }
    let rows: Vec<Vec<String>> = report
        .timings
        .iter()
        .map(|timing| {
            vec![
                code(&timing.scenario),
                maybe_decimal(timing.wall_ms),
                spans(&timing.harness_ms),
                spans(&timing.backend_ms),
                maybe_decimal(timing.stream_cpu_ms),
                spans(&timing.queue_ms),
                spans(&timing.retry_ms),
                spans(&timing.tool_ms),
                or_empty(&timing.residual_pct, |pct| format!("{}%", decimal(*pct))),
            ]
        })
        .collect();
    line(out, "## Timings (ms)");
    blank(out);
    table(
        out,
        &[
            "Scenario",
            "Wall",
            "Harness",
            "Backend",
            "Stream CPU",
            "Queue",
            "Retry",
            "Tool",
            "Residual",
        ],
        "lrllrlllr",
        &rows,
    );
}

fn live(out: &mut String, report: &Report) {
    let Some(live) = &report.live else {
        return;
    };
    line(out, "## Live");
    blank(out);
    let engines: Vec<String> = live
        .engines
        .iter()
        .map(|engine| format!("{} {}", engine.name, engine.version))
        .collect();
    fields(
        out,
        vec![
            ("Engines", cell(&engines.join(", "))),
            (
                "Context ceiling",
                or_empty(&live.context_limit, |tokens| grouped(*tokens)),
            ),
            (
                "Ceiling reason",
                or_empty(&live.context_reason, |reason| cell(reason)),
            ),
            (
                "Capacity receipt",
                or_empty(&live.receipt, |receipt| cell(receipt)),
            ),
            (
                "Capacity plan",
                or_empty(&live.capacity_plan, |plan| code(&plan.to_string())),
            ),
            ("Context count", context_count(live)),
            ("Cold samples excluded", live.cold_samples.to_string()),
        ],
    );
}

/// The daemon's count of the measured context before the warm-up, as
/// "N by the tokenizer for M nominal (ratio x)"; empty without a count.
fn context_count(live: &Live) -> String {
    let Some(counted) = live.counted_tokens else {
        return String::new();
    };
    let source = live
        .count_source
        .as_deref()
        .map_or_else(|| "daemon".to_owned(), cell);
    let mut text = format!("{} by the {source}", grouped(counted));
    if let Some(nominal) = live.nominal_tokens {
        let _ = write!(text, " for {} nominal", grouped(nominal));
    }
    if let Some(ratio) = live.count_ratio {
        let _ = write!(text, " (ratio {})", maybe_decimal(Some(ratio)));
    }
    text
}
