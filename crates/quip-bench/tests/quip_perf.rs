//! The `quip-perf` binary: help, the report flow from a raw run to a
//! checked publication, baselines and fixture builds, each in a temporary
//! home with no inherited Quip variables.

use quip_bench::report::{INDEX_END, INDEX_START, Report, Status, baseline::Baseline};
use quip_test_support::pty::{Predicate, Spawn, Terminal};
use rustix::process::{Pid, getsid};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};

struct Sandbox {
    _root: tempfile::TempDir,
    base: PathBuf,
    home: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let home = base.join("home");
        fs::create_dir(&home).unwrap();
        Self {
            _root: root,
            base,
            home,
        }
    }

    fn quip_perf(&self, args: &[&str]) -> Output {
        self.quip_perf_as(args, &[])
    }

    /// `quip-perf` with `variables` set as well, such as `USER`.
    fn quip_perf_as(&self, args: &[&str], variables: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip-perf"));
        command
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("TMPDIR", &self.base)
            .envs(variables.iter().copied())
            .current_dir(&self.base);
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command.output().unwrap()
    }

    /// A raw run directory holding the sample report.
    fn run(&self, name: &str, edit: impl FnOnce(&mut Report)) -> PathBuf {
        let run = self.base.join(".local/perf").join(name);
        fs::create_dir_all(&run).unwrap();
        let mut report = Report::load(&data("report.json")).unwrap();
        edit(&mut report);
        report.write_run(&run).unwrap();
        run
    }

    /// `docs/performance` with a README that has the index markers.
    fn docs(&self) -> PathBuf {
        let docs = self.base.join("docs/performance");
        fs::create_dir_all(docs.join("baselines")).unwrap();
        fs::write(
            docs.join("README.md"),
            format!("# Performance\n\n{INDEX_START}\nNo reports yet.\n{INDEX_END}\n"),
        )
        .unwrap();
        docs
    }
}

/// Set (to anything) to fail, rather than skip, the tests that need the
/// workspace's `quip` binary when it is not built.
const REQUIRE_QUIP: &str = "QUIP_PERF_REQUIRE_QUIP";

fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// One criterion benchmark's `new/` directory.
fn criterion_run(root: &Path, id: &str, median: f64) {
    let run = root.join(id).join("new");
    fs::create_dir_all(&run).unwrap();
    let estimate = |point: f64| {
        json!({
            "confidence_interval": {"confidence_level": 0.95, "lower_bound": point * 0.9,
                                    "upper_bound": point * 1.1},
            "point_estimate": point,
            "standard_error": 1.0,
        })
    };
    fs::write(
        run.join("benchmark.json"),
        json!({"group_id": "stream", "function_id": null, "value_str": null,
               "throughput": {"Bytes": 65_536}, "full_id": id, "directory_name": id,
               "title": id})
        .to_string(),
    )
    .unwrap();
    fs::write(
        run.join("estimates.json"),
        json!({"mean": estimate(median), "median": estimate(median),
               "median_abs_dev": estimate(median / 100.0), "slope": null,
               "std_dev": estimate(median / 50.0)})
        .to_string(),
    )
    .unwrap();
}

#[test]
fn help_version_and_usage_errors() {
    let sandbox = Sandbox::new();
    let help = sandbox.quip_perf(&["--help"]);
    assert!(help.status.success(), "{}", text(&help));
    for command in ["smoke", "run", "live", "report", "baseline", "fixtures"] {
        assert!(stdout(&help).contains(command), "{}", text(&help));
        let help = sandbox.quip_perf(&["help", command]);
        assert!(help.status.success(), "{}", text(&help));
        assert!(
            stdout(&help).starts_with(&format!("Usage: quip-perf {command}")),
            "{}",
            text(&help)
        );
        let help = sandbox.quip_perf(&[command, "--help"]);
        assert!(stdout(&help).starts_with(&format!("Usage: quip-perf {command}")));
    }
    let version = sandbox.quip_perf(&["--version"]);
    assert_eq!(
        stdout(&version),
        format!("quip-perf {}\n", env!("CARGO_PKG_VERSION"))
    );
    let help = sandbox.quip_perf(&["help", "__pty-exec"]);
    assert!(stdout(&help).starts_with("Usage: quip-perf __pty-exec"));
    for args in [
        &["smoke"][..],
        &["smoke", "--quip-bin", "/no/such/quip"],
        &["smoke", "--quip-bin", "/bin/sh", "--only", "attach.nothing"],
        &[
            "smoke",
            "--quip-bin",
            "/bin/sh",
            "--terminal-replies",
            "purple",
        ],
        &["smoke", "--quip-bin", "/bin/sh", "--mode", "full"],
        &["smoke", "--quip-bin", "/bin/sh", "extra"],
        &["run", "--quip-bin", "/bin/sh"],
        &["run", "--mode", "fast", "--quip-bin", "/bin/sh"],
        &["run", "--mode", "live", "--quip-bin", "/bin/sh"],
        &[
            "run",
            "--mode",
            "full",
            "--quip-bin",
            "/bin/sh",
            "--samples",
            "0",
        ],
        &[
            "run",
            "--mode",
            "full",
            "--quip-bin",
            "/bin/sh",
            "--profile-id",
            "Bad ID",
        ],
        &["live"],
        &["live", "--quip-bin", "/bin/sh"],
        &["live", "--quip-bin", "/no/such/quip", "--fake-engine"],
        &[
            "live",
            "--quip-bin",
            "/bin/sh",
            "--upstream",
            "http://192.0.2.7:8000/v1/chat/completions",
        ],
        &[
            "live",
            "--quip-bin",
            "/bin/sh",
            "--upstream",
            "https://127.0.0.1:8000/v1/chat/completions",
        ],
        &[
            "live",
            "--quip-bin",
            "/bin/sh",
            "--upstream",
            "http://127.0.0.1#.example.invalid:80/v1/chat/completions",
        ],
        &[
            "live",
            "--quip-bin",
            "/bin/sh",
            "--upstream",
            "http://127.0.0.1:8000/v1/chat/completions",
            "--upstream-tokenizer",
            "http://example.com/v1/tokenize",
        ],
        &[
            "live",
            "--quip-bin",
            "/bin/sh",
            "--fake-engine",
            "--upstream",
            "http://127.0.0.1:8000/v1/chat/completions",
        ],
        &[
            "live",
            "--quip-bin",
            "/bin/sh",
            "--fake-engine",
            "--auth-env",
            "QUIP_PERF_NO_SUCH_VARIABLE",
        ],
        &[
            "live",
            "--quip-bin",
            "/bin/sh",
            "--fake-engine",
            "--auth-env",
            "HOME",
            "--auth-file",
            "key",
        ],
        &[
            "live",
            "--quip-bin",
            "/bin/sh",
            "--fake-engine",
            "--turns",
            "0",
        ],
        &[
            "live",
            "--quip-bin",
            "/bin/sh",
            "--fake-engine",
            "--context-tokens",
            "x",
        ],
        &["live", "--quip-bin", "/bin/sh", "--fake-engine", "extra"],
        &["report", "--bogus"],
        &["report"],
        &["report", "--publish", "only-one"],
        &["report", "--replace", "run"],
        &["report", "--keep-verdicts", "--baselines", "x", "run"],
        &["report", "--check", "--keep-verdicts", "x"],
        &["report", "--check", "--baselines", "x", "y"],
        &["baseline", "run"],
        &["baseline", "--accept"],
        &["fixtures", "--seed", "x"],
        &["fixtures", "--context-tokens", "x"],
        &["fixtures", "no-such-profile"],
        &["__daemon"],
        &["__daemon", "--state-dir", "state"],
        &["__daemon", "--state-dir", "s", "--config-dir", "c", "extra"],
        &["__alloc-probe"],
        &["__alloc-probe", "render", "--state-dir", "s"],
        &["__alloc-probe", "attach", "--state-dir", "s"],
        &["__alloc-probe", "attach", "load_context"],
        &[
            "__alloc-probe",
            "attach",
            "--state-dir",
            "s",
            "--config-dir",
            "c",
            "--session",
            "not-an-id",
        ],
        &[
            "__alloc-probe",
            "attach",
            "--state-dir",
            "s",
            "--config-dir",
            "c",
            "--session",
            "019a0000-0000-7000-8000-000000000000",
            "--size",
            "120",
        ],
        &[
            "__alloc-probe",
            "attach",
            "--state-dir",
            "s",
            "--config-dir",
            "c",
            "--session",
            "019a0000-0000-7000-8000-000000000000",
            "--input",
            "chat.jsonl",
        ],
    ] {
        let output = sandbox.quip_perf(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}\n{}", text(&output));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Usage: quip-perf"),
            "{args:?}\n{}",
            text(&output)
        );
    }
}

#[test]
fn a_run_is_ingested_compared_published_and_checked() {
    let sandbox = Sandbox::new();
    let docs = sandbox.docs();
    let baselines = docs.join("baselines");
    // A path under another home is redacted by `report` and again by the
    // publication, and must come out the same.
    let run = sandbox.run("2026-12-15T18-02-11Z-mac-m5max-128g-b34ec43", |report| {
        report.notes = format!(
            "Measured under {}. Binary at /home/runner/work/quip/target/release/quip.",
            sandbox.home.join("x").display()
        );
    });
    let criterion = sandbox.base.join("target/perf/criterion");
    criterion_run(&criterion, "stream/sse_decode", 2_000.0);
    criterion_run(&criterion, "store/append_node", 50_000.0);

    // No baseline yet: rendered, redacted and published, not compared.
    // Even the program name is private when it matches the login.
    let output = sandbox.quip_perf_as(
        &[
            "report",
            "--ingest-criterion",
            criterion.to_str().unwrap(),
            "--baselines",
            baselines.to_str().unwrap(),
            "--publish",
            run.to_str().unwrap(),
            docs.join("reports").to_str().unwrap(),
        ],
        &[("USER", "quip"), ("LOGNAME", "quip")],
    );
    assert!(output.status.success(), "{}", text(&output));
    let printed = stdout(&output);
    assert!(printed.contains("ingested 2 benchmarks"), "{printed}");
    assert!(printed.contains("not compared: no baseline"), "{printed}");
    assert!(
        printed.contains("9 results (5 pass, 0 fail, 0 unqualified, 4 info)"),
        "{printed}"
    );
    let report = Report::load(&run.join("report.json")).unwrap();
    assert_eq!(
        report.notes,
        "Measured under ~/x. Binary at /home/<user>/work/<user>/target/release/<user>."
    );
    let micro: Vec<&str> = report
        .results
        .iter()
        .filter(|result| result.id.starts_with("micro."))
        .map(|result| result.id.as_str())
        .collect();
    assert_eq!(
        micro,
        ["micro.store/append_node", "micro.stream/sse_decode"]
    );
    assert!(
        fs::read_to_string(run.join("report.md"))
            .unwrap()
            .contains("## Microbenchmarks")
    );
    let stem = "2026-12-15-mac-m5max-128g-b34ec43";
    let sidecar = docs.join("reports").join(format!("{stem}.json"));
    assert_eq!(Report::load(&sidecar).unwrap(), report);
    let readme = fs::read_to_string(docs.join("README.md")).unwrap();
    assert!(
        readme.contains(&format!(
            "- [{stem}](reports/{stem}.md): full, qualified, 5 pass, 0 fail"
        )),
        "{readme}"
    );

    let check = sandbox.quip_perf(&["report", "--check", docs.to_str().unwrap()]);
    assert!(check.status.success(), "{}", text(&check));
    assert!(
        stdout(&check).contains("checked 1 files, 0 problems"),
        "{}",
        text(&check)
    );

    // Accept it, then a slower run regresses against it.
    let accept = sandbox.quip_perf(&[
        "baseline",
        "--accept",
        run.to_str().unwrap(),
        "--baselines",
        baselines.to_str().unwrap(),
    ]);
    assert!(accept.status.success(), "{}", text(&accept));
    assert!(
        stdout(&accept).contains("accepted 8 metrics"),
        "{}",
        text(&accept)
    );
    let baseline = Baseline::load(&baselines.join("mac-m5max-128g.json")).unwrap();
    assert_eq!(baseline.metrics["micro.stream/sse_decode"].value, 2_000.0);

    let slower = sandbox.base.join("target/perf/slower");
    criterion_run(&slower, "stream/sse_decode", 2_500.0);
    criterion_run(&slower, "store/append_node", 50_000.0);
    let output = sandbox.quip_perf(&[
        "report",
        "--ingest-criterion",
        slower.to_str().unwrap(),
        "--baselines",
        baselines.to_str().unwrap(),
        run.join("report.json").to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        stdout(&output).contains("8 compared (0 warn, 1 fail)"),
        "{}",
        text(&output)
    );
    assert!(
        stdout(&output).contains("micro.stream/sse_decode: regressed from its baseline"),
        "{}",
        text(&output)
    );

    // Publishing the changed run over the first needs --replace.
    let republish = |replace: bool| {
        let mut args = vec!["report", "--baselines", baselines.to_str().unwrap()];
        if replace {
            args.push("--replace");
        }
        args.extend(["--publish", run.to_str().unwrap()]);
        let destination = docs.join("reports");
        let destination = destination.to_str().unwrap().to_owned();
        let mut args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        args.push(destination);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        sandbox.quip_perf(&args)
    };
    let refused = republish(false);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--replace"));
    assert!(republish(true).status.success());

    let check = sandbox.quip_perf(&["report", "--check", docs.to_str().unwrap()]);
    assert!(check.status.success(), "{}", text(&check));
    assert!(
        stdout(&check).contains("checked 2 files, 0 problems"),
        "{}",
        text(&check)
    );

    // An edited page and a stale index are found, then a stray sidecar.
    let markdown = docs.join("reports").join(format!("{stem}.md"));
    let page = fs::read_to_string(&markdown).unwrap();
    fs::write(&markdown, page.replace("pass", "PASS")).unwrap();
    fs::write(
        docs.join("README.md"),
        format!("# Performance\n\n{INDEX_START}\nNo reports yet.\n{INDEX_END}\n"),
    )
    .unwrap();
    let check = sandbox.quip_perf(&["report", "--check", docs.to_str().unwrap()]);
    assert_eq!(check.status.code(), Some(1), "{}", text(&check));
    let problems = String::from_utf8_lossy(&check.stderr);
    assert!(
        problems.contains("does not match its sidecar"),
        "{problems}"
    );
    assert!(problems.contains("--keep-verdicts"), "{problems}");
    assert!(problems.contains("index does not list"), "{problems}");
    assert!(stdout(&check).contains("checked 2 files, 2 problems"));

    // --keep-verdicts rewrites the page as recorded: it neither settles the
    // statuses again nor compares with the baseline, which is gone.
    let recorded = Report::load(&sidecar).unwrap();
    assert_eq!(recorded.regressions.len(), 8);
    fs::remove_file(baselines.join("mac-m5max-128g.json")).unwrap();
    let rewrite = sandbox.quip_perf(&["report", "--keep-verdicts", sidecar.to_str().unwrap()]);
    assert!(rewrite.status.success(), "{}", text(&rewrite));
    assert!(
        !stdout(&rewrite).contains("not compared"),
        "{}",
        text(&rewrite)
    );
    assert_eq!(Report::load(&sidecar).unwrap(), recorded);
    assert_eq!(fs::read_to_string(&markdown).unwrap(), page);
    let check = sandbox.quip_perf(&["report", "--check", docs.to_str().unwrap()]);
    let problems = String::from_utf8_lossy(&check.stderr);
    assert!(!problems.contains("does not match"), "{problems}");
    assert!(stdout(&check).contains("checked 1 files, 1 problems"));

    fs::write(docs.join("reports/stray.json"), "{\"schema\": \"x\"}").unwrap();
    let check = sandbox.quip_perf(&["report", "--check", docs.to_str().unwrap()]);
    assert_eq!(check.status.code(), Some(1), "{}", text(&check));
    let problems = String::from_utf8_lossy(&check.stderr);
    assert!(
        problems.contains("stray.json: neither a report nor a baseline"),
        "{problems}"
    );
}

#[test]
fn republishing_a_sidecar_checks_for_conflicts_before_writing() {
    let sandbox = Sandbox::new();
    let docs = sandbox.docs();
    let reports = docs.join("reports");
    let run = sandbox.run("source", |_| {});
    fs::create_dir_all(&reports).unwrap();
    let alias = sandbox.base.join("alias");
    std::os::unix::fs::symlink(&reports, &alias).unwrap();
    let first = sandbox.quip_perf(&[
        "report",
        "--keep-verdicts",
        "--publish",
        run.to_str().unwrap(),
        alias.to_str().unwrap(),
    ]);
    assert!(first.status.success(), "{}", text(&first));
    let name = "2026-12-15-mac-m5max-128g-b34ec43.json";
    let sidecar = reports.join(name);
    let snapshot = || {
        [
            fs::read(&sidecar).unwrap(),
            fs::read(sidecar.with_extension("md")).unwrap(),
            fs::read(docs.join("README.md")).unwrap(),
        ]
    };
    let original = snapshot();
    assert!(
        String::from_utf8_lossy(&original[2])
            .contains("reports/2026-12-15-mac-m5max-128g-b34ec43.md")
    );
    let link = sandbox.base.join("report.json");
    std::os::unix::fs::symlink(&sidecar, &link).unwrap();
    criterion_run(
        &sandbox.base.join("criterion"),
        "stream/sse_decode",
        2_000.0,
    );
    let republish = |input: &Path, replace: bool| {
        let mut args = vec![
            "report",
            "--ingest-criterion",
            "criterion",
            "--baselines",
            "docs/performance/baselines",
            "--publish",
            input.to_str().unwrap(),
            reports.to_str().unwrap(),
        ];
        if replace {
            args.push("--replace");
        }
        sandbox.quip_perf(&args)
    };
    for input in [&sidecar, &alias.join(name), &link] {
        let refused = republish(input, false);
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        assert!(String::from_utf8_lossy(&refused.stderr).contains("--replace"));
        assert_eq!(snapshot(), original);
    }
    assert!(link.is_symlink());
    assert!(!link.with_extension("md").exists());

    // The reverse alias also matters. A symlink in the destination
    // must not let a raw rewrite change files before the conflict check.
    for extension in ["json", "md"] {
        let out = sidecar.with_extension(extension);
        fs::remove_file(&out).unwrap();
        std::os::unix::fs::symlink(run.join(format!("report.{extension}")), &out).unwrap();
        let refused = republish(&run, false);
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        assert!(String::from_utf8_lossy(&refused.stderr).contains("--replace"));
        assert_eq!(snapshot(), original);
        assert!(out.is_symlink());
    }

    let replaced = republish(&alias.join(name), true);
    assert!(replaced.status.success(), "{}", text(&replaced));
    assert_ne!(snapshot()[0], original[0]);
    let check = sandbox.quip_perf(&["report", "--check", docs.to_str().unwrap()]);
    assert!(check.status.success(), "{}", text(&check));
}

#[test]
fn a_user_named_like_a_field_leaves_the_report_intact() {
    let sandbox = Sandbox::new();
    let docs = sandbox.docs();
    let baselines = docs.join("baselines");
    let run = sandbox.run("max", |report| {
        report.notes = "Run by max.".into();
    });
    let user = [("USER", "max"), ("LOGNAME", "max")];
    let output = sandbox.quip_perf_as(
        &[
            "report",
            "--baselines",
            baselines.to_str().unwrap(),
            "--publish",
            run.to_str().unwrap(),
            docs.join("reports").to_str().unwrap(),
        ],
        &user,
    );
    assert!(output.status.success(), "{}", text(&output));
    assert!(stdout(&output).contains("0 fail"), "{}", text(&output));
    let report = Report::load(&run.join("report.json")).unwrap();
    assert_eq!(report.notes, "Run by <user>.");
    assert_eq!(report.hardware.cpu.as_deref(), Some("Apple M5 Max"));
    let sample = Report::load(&data("report.json")).unwrap();
    for (redacted, original) in report.results.iter().zip(&sample.results) {
        assert_eq!(redacted.max, original.max, "{}", original.id);
    }
    let check = sandbox.quip_perf_as(&["report", "--check", docs.to_str().unwrap()], &user);
    assert!(check.status.success(), "{}", text(&check));
    let accept = sandbox.quip_perf_as(
        &[
            "baseline",
            "--accept",
            run.to_str().unwrap(),
            "--baselines",
            baselines.to_str().unwrap(),
        ],
        &user,
    );
    assert!(accept.status.success(), "{}", text(&accept));
}

#[test]
fn baselines_need_a_qualified_full_run() {
    let sandbox = Sandbox::new();
    let baselines = sandbox.base.join("baselines");
    let unqualified = sandbox.run("unqualified", |report| {
        report.disqualify("power: battery (AC power required)");
        report.settle();
    });
    let accept = |run: &Path, force: bool| {
        let mut args = vec![
            "baseline",
            "--accept",
            run.to_str().unwrap(),
            "--baselines",
            baselines.to_str().unwrap(),
        ];
        if force {
            args.push("--force");
        }
        sandbox.quip_perf(&args)
    };
    let refused = accept(&unqualified, false);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("power: battery"),
        "{}",
        text(&refused)
    );
    assert!(!baselines.exists());
    assert!(accept(&unqualified, true).status.success());

    let smoke = sandbox.run("smoke", |report| {
        report.mode = quip_bench::report::Mode::Smoke;
    });
    let refused = accept(&smoke, true);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("only a full run"));

    // An unqualified run is reported, not gated.
    let output = sandbox.quip_perf(&[
        "report",
        "--baselines",
        baselines.to_str().unwrap(),
        unqualified.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        stdout(&output).contains("not compared: an unqualified run"),
        "{}",
        text(&output)
    );
    let report = Report::load(&unqualified.join("report.json")).unwrap();
    assert!(
        report
            .results
            .iter()
            .filter(|result| result.id.starts_with("attach."))
            .all(|result| result.status == Status::Unqualified)
    );
}

#[test]
fn fixtures_build_once_then_come_from_the_cache() {
    let sandbox = Sandbox::new();
    let cache = sandbox.base.join("fixture cache");
    let build = |extra: &[&str]| {
        let mut args = vec!["fixtures", "--fixture-cache", cache.to_str().unwrap()];
        args.extend_from_slice(extra);
        args.push("tail");
        sandbox.quip_perf(&args)
    };
    let first = build(&[]);
    assert!(first.status.success(), "{}", text(&first));
    let printed = stdout(&first);
    assert!(printed.starts_with("tail: tail-s1-d"), "{printed}");
    assert!(printed.contains(" built in "), "{printed}");
    let second = build(&[]);
    assert!(stdout(&second).contains(" cached in "), "{}", text(&second));
    let rebuilt = build(&["--rebuild", "--seed", "1"]);
    assert!(
        stdout(&rebuilt).contains(" built in "),
        "{}",
        text(&rebuilt)
    );
    assert!(
        printed.contains(", admitted at 1048576 tokens, "),
        "{printed}"
    );
    // Another window is another fixture; profiles no turn scenario runs on
    // are not admitted, so the window leaves them alone.
    let mut args = vec!["fixtures", "--fixture-cache", cache.to_str().unwrap()];
    args.extend(["--context-tokens", "65536", "tail", "tiny"]);
    let windowed = sandbox.quip_perf(&args);
    assert!(windowed.status.success(), "{}", text(&windowed));
    let printed = stdout(&windowed);
    let tail = printed.lines().next().unwrap();
    assert!(tail.contains(" built in "), "{printed}");
    assert!(tail.contains(", admitted at 65536 tokens, "), "{printed}");
    assert!(printed.contains("tiny: tiny-s1-d"), "{printed}");
    assert!(!printed.contains("tiny tokens, admitted"), "{printed}");
    // active@N needs the window its live chat runs at.
    let mut args = vec!["fixtures", "--fixture-cache", cache.to_str().unwrap()];
    args.push("active@32000");
    let unnamed = sandbox.quip_perf(&args);
    assert_eq!(unnamed.status.code(), Some(1), "{}", text(&unnamed));
    assert!(String::from_utf8_lossy(&unnamed.stderr).contains("--context-tokens"));

    // The guard keeps the cache out of the sandbox's live directories.
    let live = sandbox.home.join(".local/share/quip/fixtures");
    let refused = sandbox.quip_perf(&[
        "fixtures",
        "--fixture-cache",
        live.to_str().unwrap(),
        "tail",
    ]);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("refused"));
    assert!(!live.exists());
}

#[test]
fn the_daemon_refuses_live_state_directories() {
    let sandbox = Sandbox::new();
    let live = sandbox.home.join(".quip");
    let config = sandbox.base.join("config");
    let refused = sandbox.quip_perf(&[
        "__daemon",
        "--state-dir",
        live.to_str().unwrap(),
        "--config-dir",
        config.to_str().unwrap(),
    ]);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("refused"));
    assert!(!live.exists() && !config.exists());
    let help = sandbox.quip_perf(&["help", "__daemon"]);
    assert!(stdout(&help).starts_with("Usage: quip-perf __daemon"));
}

#[test]
fn the_allocation_probe_refuses_live_state_directories() {
    let sandbox = Sandbox::new();
    let live = sandbox.home.join(".quip");
    let config = sandbox.base.join("config");
    for scenario in ["attach", "load_context"] {
        let refused = sandbox.quip_perf(&[
            "__alloc-probe",
            scenario,
            "--state-dir",
            live.to_str().unwrap(),
            "--config-dir",
            config.to_str().unwrap(),
            "--session",
            "019a0000-0000-7000-8000-000000000000",
        ]);
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        assert!(String::from_utf8_lossy(&refused.stderr).contains("refused"));
        assert!(refused.stdout.is_empty());
    }
    assert!(!live.exists() && !config.exists());
    let help = sandbox.quip_perf(&["help", "__alloc-probe"]);
    assert!(stdout(&help).starts_with("Usage: quip-perf __alloc-probe"));
}

#[test]
fn directories_a_parent_harness_protects_are_refused() {
    let sandbox = Sandbox::new();
    // A relocated installation that the parent's QUIP_HOME named; the
    // parent passes it on because the child starts without QUIP_HOME.
    let relocated = sandbox.base.join("relocated");
    let state = relocated.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("quip-perf-state"), "").unwrap();
    fs::write(state.join("binding.json"), "{}").unwrap();
    let config = sandbox.base.join("config");
    let protect = [("QUIP_PERF_PROTECT_0", relocated.to_str().unwrap())];
    for scenario in ["attach", "load_context"] {
        let refused = sandbox.quip_perf_as(
            &[
                "__alloc-probe",
                scenario,
                "--state-dir",
                state.to_str().unwrap(),
                "--config-dir",
                config.to_str().unwrap(),
                "--session",
                "019a0000-0000-7000-8000-000000000000",
            ],
            &protect,
        );
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("overlaps"),
            "{}",
            text(&refused)
        );
    }
    let refused = sandbox.quip_perf_as(
        &[
            "__daemon",
            "--state-dir",
            state.to_str().unwrap(),
            "--config-dir",
            config.to_str().unwrap(),
        ],
        &protect,
    );
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("overlaps"));
    assert!(!config.exists());
}

#[test]
fn the_pty_trampoline_leads_a_session_on_a_120x40_terminal() {
    const WAIT: Duration = Duration::from_secs(10);
    let quip_perf = env!("CARGO_BIN_EXE_quip-perf");
    // /dev/tty opens only on a controlling terminal, which must be the new
    // one; `stty size` prints rows, then columns.
    let mut terminal = Terminal::spawn(
        Spawn::new(quip_perf, "/bin/sh")
            .exec_args(["__pty-exec"])
            .args([
                "-c",
                "printf 'size=%s\\n' \"$(stty size </dev/tty)\"; read reply; echo \"got=$reply\"",
            ])
            .env("PATH", "/usr/bin:/bin"),
    )
    .unwrap();
    terminal
        .wait_for(Predicate::row("size=40 120"), WAIT)
        .unwrap();
    let pid = Pid::from_raw(terminal.pid() as i32).unwrap();
    assert_eq!(
        getsid(Some(pid)).unwrap(),
        pid,
        "the program leads its session"
    );
    terminal.write(b"done\r").unwrap();
    terminal.wait_for(Predicate::row("got=done"), WAIT).unwrap();
    let finish = terminal.finish(WAIT).unwrap();
    assert!(finish.status.unwrap().success(), "{finish:?}");
    assert!(finish.terminal_restored(), "{finish:?}");

    let sandbox = Sandbox::new();
    let output = sandbox.quip_perf(&["__pty-exec"]);
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "usage: quip-perf __pty-exec PROGRAM [ARGS...]\n"
    );
    // Standard input that is not a terminal cannot become one.
    let output = sandbox.quip_perf(&["__pty-exec", "/usr/bin/true"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("controlling terminal"),
        "{}",
        text(&output)
    );
}

#[test]
fn a_quip_binary_that_changes_during_a_run_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    // A `quip` that changes each time it runs, as a rebuild during the run
    // would; as a daemon it exits at once.
    let quip = sandbox.base.join("quip");
    fs::write(&quip, "#!/bin/sh\necho \"# ran $$\" >> \"$0\"\nexit 1\n").unwrap();
    fs::set_permissions(&quip, fs::Permissions::from_mode(0o755)).unwrap();
    let out = sandbox.base.join("out");
    let cache = sandbox.base.join("fixture cache");
    // Without --check: a refusal is not a result to gate.
    let output = sandbox.quip_perf(&[
        "smoke",
        "--quip-bin",
        quip.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--fixture-cache",
        cache.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("refused the quip binary"),
        "{}",
        text(&output)
    );
    let runs: Vec<PathBuf> = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [run] = runs.as_slice() else {
        panic!("{runs:?}");
    };
    let report = Report::load(&run.join("report.json")).unwrap();
    assert!(!report.qualified);
    assert!(
        report
            .unqualified_reasons
            .iter()
            .any(|reason| reason.contains("changed during the run")),
        "{:?}",
        report.unqualified_reasons
    );
    let check = report
        .results
        .iter()
        .find(|result| result.id == "check.quip_binary")
        .expect("check.quip_binary");
    assert_eq!(check.status, Status::Fail);
    // `tail` ran (its daemon exited at once); the change stopped the run
    // before the next fixture.
    assert!(
        report.notes.contains("2 cases did not run"),
        "{}",
        report.notes
    );
    let ran = |id: &str| report.results.iter().any(|result| result.id == id);
    assert!(ran("check.attach.resume_direct"));
    assert!(!ran("check.attach.continue") && !ran("check.attach.picker_open"));
    assert!(ran("pty.exec_calibration"));
}

/// The workspace's `quip` beside `quip-perf`, or `None` after saying the
/// test is skipped. With `QUIP_PERF_REQUIRE_QUIP` set a missing `quip`
/// fails the test instead.
fn workspace_quip() -> Option<PathBuf> {
    let quip = Path::new(env!("CARGO_BIN_EXE_quip-perf")).with_file_name("quip");
    if quip.is_file() {
        return Some(quip);
    }
    assert!(
        std::env::var_os(REQUIRE_QUIP).is_none(),
        "{} is not built and {REQUIRE_QUIP} requires the live run; build quip-cli first",
        quip.display()
    );
    eprintln!(
        "skipped: {} is not built; run the workspace's tests",
        quip.display()
    );
    None
}

/// Every file under `directory`, recursively.
fn files_under(directory: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

/// `quip-perf live --fake-engine` runs the whole live path, the probe
/// daemon, the `active@N` sized from its ceiling, the proxy, the traced
/// daemon and its turns, with the fake backend standing in for the engine.
/// It needs the workspace's `quip` beside `quip-perf`, which
/// `cargo test --workspace` builds (see [`workspace_quip`]).
#[test]
fn a_live_run_against_the_fake_engine_divides_each_turn() {
    let Some(quip) = workspace_quip() else {
        return;
    };
    let sandbox = Sandbox::new();
    let out = sandbox.base.join("out");
    let cache = sandbox.base.join("fixture cache");
    // Even the program name is private when it matches the login.
    let output = sandbox.quip_perf_as(
        &[
            "live",
            "--quip-bin",
            quip.to_str().unwrap(),
            "--fake-engine",
            "--context-tokens",
            "65536",
            "--turns",
            "2",
            // A timeout the clock cannot express waits without a deadline.
            "--turn-timeout",
            "18446744073709551615",
            "--allow-shared-host",
            "--out",
            out.to_str().unwrap(),
            "--fixture-cache",
            cache.to_str().unwrap(),
            "--check",
        ],
        &[("USER", "quip"), ("LOGNAME", "quip")],
    );
    assert!(output.status.success(), "{}", text(&output));
    let runs: Vec<PathBuf> = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [run] = runs.as_slice() else {
        panic!("{runs:?}");
    };
    let report = Report::load(&run.join("report.json")).unwrap();
    assert_eq!(report.mode, quip_bench::report::Mode::Live);
    let live = report.live.as_ref().expect("a live section");
    assert_eq!(live.context_limit, Some(65_536));
    assert_eq!(live.engines.len(), 1, "{:?}", live.engines);
    assert_eq!(live.engines[0].name, "<user>-perf fake backend");
    assert_eq!(live.cold_samples, 0);
    // 90% of 65,536 is above the trigger's limit (49,152 less 2%), so the
    // limit, less the fixed costs and 1%, sizes the fixture.
    let [fixture] = report.environment.fixtures.as_slice() else {
        panic!("{:?}", report.environment.fixtures);
    };
    let tokens: u64 = fixture
        .profile
        .strip_prefix("active@")
        .and_then(|tokens| tokens.parse().ok())
        .unwrap_or_else(|| panic!("{}", fixture.profile));
    assert!((32_000..48_169).contains(&tokens), "{tokens}");
    let result = |id: &str| {
        report
            .results
            .iter()
            .find(|result| result.id == id)
            .unwrap_or_else(|| panic!("{id} in {:?}", report.results))
    };
    for id in ["check.live", "check.trace", "check.trace.timing"] {
        assert_eq!(result(id).max, Some(0.0), "{id}: {}", report.notes);
    }
    assert_eq!(result("live.turn").n, 2);
    assert_eq!(result("live.warmup_turn").n, 1);
    // The fake backend waits 200 ms before its first token.
    let ttfd = result("live.time_to_first_delta");
    assert_eq!(ttfd.n, 2);
    assert!(ttfd.p50.unwrap() >= 200.0, "{ttfd:?}");
    assert!(result("live.request").n >= 2);
    assert!(result("live.harness").p50.unwrap() > 0.0);
    assert!(result("timing.generate_agreement").n >= 2);
    // Live results are reported, never gated.
    assert!(
        report
            .results
            .iter()
            .all(|result| result.status == Status::Info),
        "{:?}",
        report.results
    );
    let [timing] = report.timings.as_slice() else {
        panic!("{:?}", report.timings);
    };
    assert_eq!(timing.scenario, format!("turn.active-{tokens}"));
    assert!(timing.backend_ms.contains_key("generate"), "{timing:?}");
    let rows = fs::read_to_string(run.join("samples/live.jsonl")).unwrap();
    let turns: Vec<serde_json::Value> = rows
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|row: &serde_json::Value| row.get("turn").is_some())
        .collect();
    assert_eq!(turns.len(), 3, "{rows}");
    assert_eq!(turns[0]["warmup"], json!(true));
    assert!(turns.iter().all(|turn| turn["state"] == json!("Completed")));
    let markdown = fs::read_to_string(run.join("report.md")).unwrap();
    assert!(markdown.contains("## Live"), "{markdown}");
}

/// A live run against an engine whose tokenizer counts 10% more than the
/// nominal tokens, as a real tokenizer can on the synthetic mix. The daemon
/// compares that count with the compaction trigger, so a fixture sized from
/// nominal tokens alone would compact in the warm-up and the measured turn
/// would run on the compacted chat. The run sizes `active@N` from the
/// daemon's own count instead, records the counts, and never compacts. The
/// engine's credential comes from `--auth-file`: the status queries send
/// it, and nothing the run keeps holds it.
#[test]
fn a_live_run_sizes_active_n_from_the_daemons_count_of_its_context() {
    use quip_bench::fake_backend::{BackendConfig, FakeBackend, Response};
    use std::os::unix::fs::PermissionsExt;
    const SECRET: &str = "sk-live-canary-7f3a91";
    let Some(quip) = workspace_quip() else {
        return;
    };
    let sandbox = Sandbox::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let backend = runtime.block_on(FakeBackend::start(BackendConfig {
        context_tokens: 65_536,
        count_percent: 110,
        ..BackendConfig::default()
    }));
    // The warm-up and the measured turn, and spares that a compaction's
    // summary or a later request would take.
    backend.extend((0..4).map(|_| Response::text("Blue.")));
    let key = sandbox.base.join("engine key");
    fs::write(&key, format!("{SECRET}\n")).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let out = sandbox.base.join("out");
    let cache = sandbox.base.join("fixture cache");
    let output = sandbox.quip_perf(&[
        "live",
        "--quip-bin",
        quip.to_str().unwrap(),
        "--upstream",
        &backend.endpoint(),
        "--upstream-tokenizer",
        &backend.tokenizer_endpoint(),
        "--context-tokens",
        "65536",
        "--output-tokens",
        "1024",
        "--turns",
        "1",
        "--auth-file",
        key.to_str().unwrap(),
        "--allow-shared-host",
        "--out",
        out.to_str().unwrap(),
        "--fixture-cache",
        cache.to_str().unwrap(),
        "--check",
    ]);
    let runs: Vec<PathBuf> = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [run] = runs.as_slice() else {
        panic!("{runs:?}\n{}", text(&output));
    };
    // No daemon compacted, whatever the checks say.
    let kept = files_under(run);
    for file in &kept {
        let bytes = fs::read(file).unwrap();
        let content = String::from_utf8_lossy(&bytes);
        if file
            .extension()
            .is_some_and(|extension| extension == "jsonl")
            && file.starts_with(run.join("trace"))
        {
            assert!(
                !content.contains("\"name\":\"compaction\""),
                "{} holds a compaction\n{}",
                file.display(),
                text(&output)
            );
        }
        assert!(
            !content.contains(SECRET),
            "{} holds the credential",
            file.display()
        );
    }
    assert!(output.status.success(), "{}", text(&output));
    let report = Report::load(&run.join("report.json")).unwrap();
    let live = report.live.as_ref().expect("a live section");
    assert_eq!(live.context_limit, Some(65_536));
    assert_eq!(live.count_source.as_deref(), Some("tokenizer"));
    let (Some(counted), Some(nominal), Some(ratio)) =
        (live.counted_tokens, live.nominal_tokens, live.count_ratio)
    else {
        panic!("{live:?}");
    };
    // The tokenizer counts the request 10% more densely. The nominal side
    // is the fixture's nominal active tokens, the prompt and the admission
    // check's estimate of the system prompt and tool schemas (two tokens
    // per five bytes), which together come to less than the request's own
    // nominal tokens: the daemon's request also carries the delimiters that
    // `[security]`'s default `untrusted_content = "mark"` puts around each
    // tool result, and the `untrusted_data` system section, neither of
    // which the fixture's journal holds. So the ratio lands above 1.10
    // (1.223 at seed 1).
    assert!((1.10..=1.26).contains(&ratio), "{live:?}");
    // The trigger of a 65,536-token window is 49,152; the measured turn
    // adds at most a prompt and a 1,024-token answer.
    assert!(counted + 1_024 + 64 <= 49_152, "{live:?}");
    let [fixture] = report.environment.fixtures.as_slice() else {
        panic!("{:?}", report.environment.fixtures);
    };
    let tokens: u64 = fixture
        .profile
        .strip_prefix("active@")
        .and_then(|tokens| tokens.parse().ok())
        .unwrap_or_else(|| panic!("{}", fixture.profile));
    assert!(tokens < nominal && nominal < counted, "{tokens} {live:?}");
    let result = |id: &str| {
        report
            .results
            .iter()
            .find(|result| result.id == id)
            .unwrap_or_else(|| panic!("{id} in {:?}", report.results))
    };
    for id in ["check.live", "check.trace", "check.trace.timing"] {
        assert_eq!(result(id).max, Some(0.0), "{id}: {}", report.notes);
    }
    // Each turn's count: the warm-up's is the counted context and the
    // prompt, and the measured turn's adds the warm-up's exchange.
    let counts = result("live.input_tokens");
    assert_eq!(counts.n, 2);
    assert!(counts.max.unwrap() > counts.p50.unwrap_or(0.0) - 1.0);
    let rows = fs::read_to_string(run.join("samples/live.jsonl")).unwrap();
    let turns: Vec<serde_json::Value> = rows
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|row: &serde_json::Value| row.get("turn").is_some())
        .collect();
    assert_eq!(turns.len(), 2, "{rows}");
    let input = |turn: &serde_json::Value| turn["input_tokens"].as_u64().unwrap();
    assert_eq!(input(&turns[0]), counted, "{rows}");
    assert!(input(&turns[1]) > input(&turns[0]), "{rows}");
    assert!(
        turns
            .iter()
            .all(|turn| turn["input_source"] == json!("tokenizer"))
    );
    // Only the two turns reached the engine: the counts before the warm-up
    // refused their completions at the proxy.
    assert_eq!(backend.remaining(), 2);
    // The status queries carried the credential from the file.
    let requests = backend.http().requests();
    let status: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "GET")
        .collect();
    assert_eq!(
        status.len(),
        2,
        "{:?}",
        status.iter().map(|r| &r.target).collect::<Vec<_>>()
    );
    assert!(
        status
            .iter()
            .all(|request| request.header("authorization") == Some(&format!("Bearer {SECRET}")[..]))
    );
    let markdown = fs::read_to_string(run.join("report.md")).unwrap();
    assert!(markdown.contains("Context count"), "{markdown}");
}

/// A tokenizer the daemon cannot count with stops the run before the
/// warm-up, at once rather than at the turn timeout, and says why.
#[test]
fn a_live_run_whose_tokenizer_fails_stops_before_the_warm_up() {
    use quip_bench::fake_backend::{BackendConfig, FakeBackend, Response};
    let Some(quip) = workspace_quip() else {
        return;
    };
    let sandbox = Sandbox::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let backend = runtime.block_on(FakeBackend::start(BackendConfig {
        context_tokens: 65_536,
        ..BackendConfig::default()
    }));
    backend.extend((0..4).map(|_| Response::text("Blue.")));
    // The backend answers no tokenizer here.
    let tokenizer = backend
        .tokenizer_endpoint()
        .replace("/tokenize", "/no-tokenizer");
    assert_ne!(tokenizer, backend.tokenizer_endpoint());
    let out = sandbox.base.join("out");
    let started = std::time::Instant::now();
    let output = sandbox.quip_perf(&[
        "live",
        "--quip-bin",
        quip.to_str().unwrap(),
        "--upstream",
        &backend.endpoint(),
        "--upstream-tokenizer",
        &tokenizer,
        "--context-tokens",
        "65536",
        "--turns",
        "1",
        "--turn-timeout",
        "600",
        "--allow-shared-host",
        "--out",
        out.to_str().unwrap(),
        "--fixture-cache",
        sandbox.base.join("fixture cache").to_str().unwrap(),
    ]);
    assert!(!output.status.success(), "{}", text(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("recorded no tokenizer count of tail's context")
            && stderr.contains("without --upstream-tokenizer"),
        "{}",
        text(&output)
    );
    assert!(
        started.elapsed() < Duration::from_secs(300),
        "{:?}",
        started.elapsed()
    );
    // No turn reached the engine.
    assert_eq!(backend.remaining(), 4);
}
