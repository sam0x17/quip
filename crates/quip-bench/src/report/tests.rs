use super::*;
use crate::stats::RegressionStatus;

/// Set to rewrite `tests/data/report.{json,md}` from [`sample`] after an
/// intended change to the schema or the rendering.
const BLESS: &str = "QUIP_PERF_BLESS";

fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn at() -> time::OffsetDateTime {
    time::OffsetDateTime::from_unix_timestamp(1_797_357_731).unwrap()
}

/// A report with every section filled, as a full run would write it.
pub(crate) fn sample() -> Report {
    let build = Build {
        git_commit: Some("b34ec43d5e8f1a2b3c4d5e6f708192a3b4c5d6e7".into()),
        git_dirty: Some(false),
        cargo_lock_sha256: Some(
            "6f1ed002ab5595859014ebf0951522d9b34ec43d5e8f1a2b3c4d5e6f708192a3".into(),
        ),
        rustc: Some("rustc 1.100.0 (5e1f2a3b4 2026-11-20)".into()),
        target: Some("aarch64-apple-darwin".into()),
        cargo_profile: Some("release".into()),
        profile_settings: Some(ProfileSettings {
            lto: "thin".into(),
            codegen_units: 1.into(),
            strip: true.into(),
            opt_level: 3.into(),
            debug: false.into(),
        }),
        rustflags: String::new(),
        profile_hash: Some(
            "sha256:0c2bd0f3e5bb40dd1ed5aa6ee2a59a2b6ba9b5b8a3e3d0c1f2e3d4c5b6a79881".into(),
        ),
        quip_binary_sha256: Some(
            "3b7a1c0d2e4f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9".into(),
        ),
        quip_features_digest: Some(
            "sha256:9a8b7c6d5e4f30211203f4e5d6c7b8a99a8b7c6d5e4f30211203f4e5d6c7b8a9".into(),
        ),
        quip_build_identity: None,
        harness_binary_sha256: Some(
            "77aa66bb55cc44dd33ee22ff1100998877aa66bb55cc44dd33ee22ff11009988".into(),
        ),
    };
    let hardware = Hardware {
        profile_id: "mac-m5max-128g".into(),
        host_fingerprint: "sha256:5d41402abc4b2a76b9719d911017c592ae2ab5bb3a6c3d4e6f7081920a1b2c3d"
            .into(),
        os: Some("macOS 27.2".into()),
        kernel: Some("Darwin 27.2.0".into()),
        cpu: Some("Apple M5 Max".into()),
        cores_physical: Some(18),
        cores_performance: Some(6),
        memory_bytes: Some(137_438_953_472),
        storage: Some("APFS internal SSD".into()),
        power: Some("ac".into()),
        thermal: Some("nominal".into()),
        low_power_mode: Some(false),
        virtualized: Some(false),
        gpu: None,
        gpu_driver: None,
        cpu_governor: None,
        cpuset: None,
    };
    let mut report = Report::new(
        Mode::Full,
        at(),
        vec![
            "quip-perf".into(),
            "run".into(),
            "--mode".into(),
            "full".into(),
            "--profile-id".into(),
            "mac-m5max-128g".into(),
            "--out".into(),
            "~/workspace/quip/.local/perf".into(),
        ],
        build,
        hardware,
    );
    report.environment = Environment {
        pty: Some(Pty {
            cols: 120,
            rows: 40,
            term: "xterm-256color".into(),
            terminal_replies: "dark".into(),
            keys: [("search_toggle".to_owned(), "csi-u".to_owned())].into(),
        }),
        tui_mode: Some("fullscreen".into()),
        daemon: Some("foreground-isolated".into()),
        backend: Some(Backend {
            kind: "fake-sse".into(),
            rate_tok_s: Some(100),
            ttft_ms: Some(200),
            context_tokens: Some(1_048_576),
        }),
        fixtures: vec![FixtureRef {
            profile: "long".into(),
            seed: 1,
            synth_version: 3,
            digest: "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90".into(),
            nominal_tokens: 1_000_000,
            nodes: 2_412,
        }],
        neighbors: Neighbors {
            engines: vec![ProcessFootprint {
                command: "omlx".into(),
                footprint: 3_221_225_472,
            }],
            other_cpu_cores: Some(0.1),
            memory_pressure: Some("normal".into()),
        },
    };
    let attach: Vec<f64> = (0..30)
        .map(|index| 120.0 + f64::from(index) * 1.5)
        .collect();
    let mut resume = Measurement::from_samples("attach.resume_direct", "ms", &attach, Some(500.0));
    resume.breakdown.insert("first_frame_ms".into(), Some(61.5));
    resume.breakdown.insert("settled_ms".into(), Some(190.25));
    let mut keys: Vec<f64> = (0..500)
        .map(|index| 8.0 + f64::from(index % 50) * 0.5)
        .collect();
    keys[499] = f64::INFINITY;
    let footprint: Vec<f64> = (0..30).map(|index| 61.0 + f64::from(index % 3)).collect();
    let mut micro = Measurement::from_samples(
        "micro.projection/load_context/medium",
        "ns",
        &[3_100_000.0, 3_200_000.0, 3_150_000.0],
        None,
    );
    micro.throughput = Some(Throughput {
        unit: "bytes".into(),
        per_iteration: 4_194_304,
    });
    report.results = vec![
        resume,
        Measurement::from_samples("keystroke.idle_full_window", "ms", &keys, Some(50.0)),
        Measurement::from_samples("rss.idle_fresh", "MiB", &footprint, Some(150.0)),
        Measurement::from_samples("cpu.idle", "pct", &[1.25, 1.5, 1.0], None),
        Measurement::from_samples(
            "alloc.attach_client_peak",
            "bytes",
            &[3_407_872.0],
            Some(3_276_800.0 + 1_048_576.0),
        ),
        Measurement::from_samples("ipc.attach_requests", "requests", &[9.0], Some(16.0)),
        Measurement::from_samples("stream.delta_to_screen", "ms", &[180.0, 220.0, 260.0], None),
        micro,
    ];
    report.settle();
    report.ipc.insert(
        "attach".into(),
        IpcWindow {
            requests_before_attach_done: 9,
            bytes: 1_310_720,
            actions: [
                (
                    "ReadBranch".to_owned(),
                    IpcAction {
                        requests: 1,
                        max_response_bytes: 1_250_000,
                        record_bytes: Some(1_240_000),
                    },
                ),
                (
                    "GetSession".to_owned(),
                    IpcAction {
                        requests: 2,
                        max_response_bytes: 2_048,
                        record_bytes: None,
                    },
                ),
            ]
            .into(),
        },
    );
    report.resources = Resources {
        idle_fresh: Some(IdleFootprint {
            daemon: ProcessMemory {
                footprint: Some(41_943_040),
                rss: Some(52_428_800),
                pss: None,
                anon: None,
                file: None,
            },
            tui: ProcessMemory {
                footprint: Some(22_020_096),
                rss: Some(31_457_280),
                ..ProcessMemory::default()
            },
            gated_total_mib: Some(61.0),
            excluded: vec![ProcessFootprint {
                command: "lightpanda".into(),
                footprint: 104_857_600,
            }],
        }),
        idle_after_activity: None,
        attach_peak: Some(39_845_888),
        idle_cpu_pct: Some(CpuShare {
            daemon: Some(1.25),
            tui: Some(0.5),
        }),
    };
    report.timings = vec![Timing {
        scenario: "turn.long-active".into(),
        wall_ms: Some(2_540.0),
        harness_ms: [
            ("load_context".to_owned(), Some(84.5)),
            ("prepare_request".to_owned(), Some(12.0)),
        ]
        .into(),
        backend_ms: [("generate".to_owned(), Some(2_400.0))].into(),
        stream_cpu_ms: Some(18.25),
        queue_ms: [("admission".to_owned(), Some(0.5))].into(),
        retry_ms: BTreeMap::new(),
        tool_ms: [("tool_execute".to_owned(), Some(35.0))].into(),
        residual_pct: Some(1.5),
    }];
    report.regressions = vec![
        Regression {
            id: "attach.resume_direct".into(),
            baseline: 160.0,
            value: report.results[0].p95,
            tolerance_pct: Some(10.0),
            status: RegressionStatus::Ok,
        },
        Regression {
            id: "keystroke.idle_full_window".into(),
            baseline: 25.0,
            value: report.results[1].p95,
            tolerance_pct: Some(12.5),
            status: RegressionStatus::Warn,
        },
    ];
    report.notes = "Synthetic sample for the report format tests.".into();
    report
}

fn bless_or_compare(name: &str, actual: &str) {
    let path = data(name);
    if std::env::var_os(BLESS).is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}; set {BLESS}=1", path.display()));
    assert!(
        actual == expected,
        "{name} changed; set {BLESS}=1 to accept, and if the Markdown rendering \
         changed, bump MARKDOWN_VERSION:\n{actual}"
    );
}

#[test]
fn ids_name_the_time_profile_and_commit() {
    let at = at();
    assert_eq!(
        report_id(at, "mac-m5max-128g", Some("b34ec43d5e8f")),
        "2026-12-15T18-02-11Z-mac-m5max-128g-b34ec43"
    );
    assert_eq!(
        report_id(at, "linux-x86_64-ryzen-9-7950x-125g", None),
        "2026-12-15T18-02-11Z-linux-x86_64-ryzen-9-7950x-125g-nogit"
    );
    assert_eq!(
        report_id(at, "p", Some("b34")),
        "2026-12-15T18-02-11Z-p-nogit"
    );
    let report = sample();
    assert_eq!(report.id, "2026-12-15T18-02-11Z-mac-m5max-128g-b34ec43");
    assert_eq!(
        report.published_stem().unwrap(),
        "2026-12-15-mac-m5max-128g-b34ec43"
    );
    for valid in ["mac-m5max-128g", "linux-x86_64-ryzen-9-7950x-125g", "a"] {
        assert!(valid_profile_id(valid), "{valid}");
    }
    for invalid in [
        "",
        "-mac",
        "Mac",
        "mac m5",
        "../x",
        "mac/x",
        &"a".repeat(65),
    ] {
        assert!(!valid_profile_id(invalid), "{invalid}");
    }
    let mut bad = report.clone();
    bad.hardware.profile_id = "../escape".into();
    assert!(bad.published_stem().is_err());
}

#[test]
fn json_round_trips_and_matches_the_fixture() {
    let report = sample();
    let json = report.to_json().unwrap();
    let parsed: Report = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, report);
    assert_eq!(parsed.to_json().unwrap(), json);
    bless_or_compare("report.json", &json);
    // A sparse report from an older writer still reads, with defaults.
    let sparse: Report = serde_json::from_str(
        r#"{"schema":"quip-perf-report/1","id":"x","mode":"smoke","qualified":false,
            "results":[{"id":"attach.resume_direct","unit":"ms","n":0,"status":"info"}]}"#,
    )
    .unwrap();
    assert_eq!(sparse.budgets, Budgets::default());
    assert_eq!(sparse.results[0].p95, None);
    assert!(sparse.live.is_none());
}

#[test]
fn values_that_are_not_finite_read_back_as_null() {
    let mut report = sample();
    report.results[0]
        .breakdown
        .insert("settled_ms".into(), Some(f64::INFINITY));
    report.timings[0]
        .harness_ms
        .insert("load_context".into(), Some(f64::NAN));
    let resources = &mut report.resources;
    resources.idle_fresh.as_mut().unwrap().gated_total_mib = Some(f64::INFINITY);
    resources.idle_cpu_pct.as_mut().unwrap().daemon = Some(f64::NEG_INFINITY);
    report.budgets.frame_p95_ms = 16;

    let run = tempfile::tempdir().unwrap();
    report.write_run(run.path()).unwrap();
    let loaded = Report::load(&run.path().join("report.json")).unwrap();
    assert_eq!(loaded.results[0].breakdown["settled_ms"], None);
    assert_eq!(loaded.results[0].breakdown["first_frame_ms"], Some(61.5));
    assert_eq!(loaded.timings[0].harness_ms["load_context"], None);
    let resources = &loaded.resources;
    assert_eq!(resources.idle_fresh.as_ref().unwrap().gated_total_mib, None);
    assert_eq!(resources.idle_cpu_pct.as_ref().unwrap().daemon, None);
    assert_eq!(loaded.to_json().unwrap(), report.to_json().unwrap());
    let markdown = render_markdown(&loaded);
    assert!(markdown.contains("settled_ms —"), "{markdown}");
    assert!(markdown.contains("Idle CPU: daemon —%"), "{markdown}");

    // A published report like it reads back for the index.
    let root = tempfile::tempdir().unwrap();
    readme(root.path());
    let reports = root.path().join("reports");
    let published = publish(&report, &redactor(), &reports, false).unwrap();
    assert!(published.index.is_some());
    assert!(check_published(&published.sidecar, &redactor()).is_empty());
}

#[test]
fn markdown_matches_the_snapshot() {
    let markdown = render_markdown(&sample());
    assert_eq!(markdown_version(&markdown), Some(MARKDOWN_VERSION));
    assert!(markdown.ends_with(".\n"), "{markdown}");
    assert!(!markdown.contains("\n\n\n"));
    bless_or_compare("report.md", &markdown);
}

#[test]
fn markdown_of_a_bare_report_has_only_its_header_and_hardware() {
    let report = Report::new(
        Mode::Smoke,
        at(),
        vec![],
        Build::default(),
        Hardware {
            profile_id: "ci-linux".into(),
            ..Hardware::default()
        },
    );
    assert_eq!(
        render_markdown(&report),
        "<!-- quip-perf-markdown/2 -->\n\
         # Performance report 2026-12-15T18-02-11Z-ci-linux-nogit\n\n\
         | Field | Value |\n| --- | --- |\n| Mode | smoke |\n| Qualified | yes |\n\n\
         ## Hardware\n\n| Field | Value |\n| --- | --- |\n| Profile | `ci-linux` |\n"
    );
}

#[test]
fn statuses_follow_class_mode_and_qualification() {
    let mut report = sample();
    let status = |report: &Report, id: &str| {
        report
            .results
            .iter()
            .find(|result| result.id == id)
            .unwrap()
            .status
    };
    assert_eq!(status(&report, "attach.resume_direct"), Status::Pass);
    // 1 timeout in 500 keeps p95 finite and under 50 ms.
    assert_eq!(status(&report, "keystroke.idle_full_window"), Status::Pass);
    assert_eq!(report.results[1].timeouts, 1);
    assert_eq!(report.results[1].max, None);
    assert_eq!(status(&report, "rss.idle_fresh"), Status::Pass);
    // No budget: reported only.
    assert_eq!(status(&report, "cpu.idle"), Status::Info);
    assert_eq!(status(&report, "alloc.attach_client_peak"), Status::Pass);
    assert_eq!(status(&report, "stream.delta_to_screen"), Status::Info);
    assert!(report.failures().is_empty());

    report.results[0].p95 = Some(500.0);
    report.results[4].max = Some(4_325_377.0);
    report.settle();
    assert_eq!(status(&report, "attach.resume_direct"), Status::Fail);
    assert_eq!(status(&report, "alloc.attach_client_peak"), Status::Fail);
    assert_eq!(report.failures().len(), 2, "{:?}", report.failures());

    // An unqualified run gates no timing, but still gates allocations.
    report.disqualify("power: battery");
    report.settle();
    assert_eq!(status(&report, "attach.resume_direct"), Status::Unqualified);
    assert_eq!(status(&report, "rss.idle_fresh"), Status::Unqualified);
    assert_eq!(status(&report, "alloc.attach_client_peak"), Status::Fail);
    assert_eq!(report.unqualified_reasons, ["power: battery"]);

    // Smoke runs report timings and gate deterministic results.
    report.mode = Mode::Smoke;
    report.settle();
    assert_eq!(status(&report, "attach.resume_direct"), Status::Info);
    assert_eq!(status(&report, "ipc.attach_requests"), Status::Pass);
    assert_eq!(status(&report, "alloc.attach_client_peak"), Status::Fail);

    // A metric with no samples fails its budget.
    let empty = Measurement::from_samples("ipc.attach_requests", "requests", &[], Some(16.0));
    assert_eq!(empty.judge(Mode::Smoke, true), Status::Fail);

    // Live runs are reported only, over budget or not.
    let slow = Measurement::from_samples("attach.resume_direct", "ms", &[600.0; 30], Some(500.0));
    assert_eq!(slow.judge(Mode::Full, true), Status::Fail);
    assert_eq!(slow.judge(Mode::Live, true), Status::Info);
    assert_eq!(empty.judge(Mode::Live, true), Status::Info);
    report.mode = Mode::Live;
    report.settle();
    assert!(
        report
            .results
            .iter()
            .all(|result| result.status == Status::Info)
    );
    assert!(report.failures().is_empty());
}

#[test]
fn micro_results_are_replaced_as_a_group() {
    let mut report = sample();
    let before = report.results.len();
    report.replace_micro(vec![
        Measurement::from_samples("micro.stream/sse_decode/text", "ns", &[1.0], None),
        Measurement::from_samples("micro.store/append_node", "ns", &[2.0], None),
    ]);
    assert_eq!(report.results.len(), before + 1);
    assert!(
        !report
            .results
            .iter()
            .any(|result| result.id == "micro.projection/load_context/medium")
    );
}

fn redactor() -> redact::Redactor {
    redact::Redactor::new(
        Some(Path::new("/Users/sam")),
        ["Sams-MacBook-Pro.local"],
        ["sam"],
    )
}

#[test]
fn reports_are_redacted_throughout() {
    let mut report = sample();
    report.command = vec![
        "quip-perf".into(),
        "live".into(),
        "--quip-bin".into(),
        "/Users/sam/workspace/quip/target/release/quip".into(),
        "--upstream".into(),
        "http://gpu-box.lan:8000/v1/chat/completions".into(),
        "--upstream-tokenizer".into(),
        "http://127.0.0.1:8000/v1/tokenize".into(),
    ];
    report.notes = "Run by sam on Sams-MacBook-Pro.local via 10.0.0.12 (a4:83:e7:01:02:03)".into();
    report.hardware.storage = Some("APFS internal SSD at /Users/sam".into());
    report
        .ipc
        .insert("/Users/sam/window".into(), IpcWindow::default());
    let redacted = redactor().report(&report);
    assert_eq!(
        redacted.command[3..],
        [
            "~/workspace/quip/target/release/quip",
            "--upstream",
            "http://<remote>/v1/chat/completions",
            "--upstream-tokenizer",
            "http://127.0.0.1:8000/v1/tokenize",
        ]
    );
    assert_eq!(redacted.notes, "Run by <user> on <host> via <ip> (<mac>)");
    assert_eq!(
        redacted.hardware.storage.as_deref(),
        Some("APFS internal SSD at ~")
    );
    assert!(redacted.ipc.contains_key("~/window"));
    let json = redacted.to_json().unwrap();
    for leak in [
        "/Users/sam",
        "Sams-MacBook",
        "gpu-box",
        "10.0.0.12",
        "a4:83",
    ] {
        assert!(!json.contains(leak), "{leak} in {json}");
    }
    // Numbers and fingerprints are untouched, and redaction is a fixed
    // point.
    assert_eq!(redacted.results, report.results);
    assert_eq!(
        redacted.hardware.host_fingerprint,
        report.hardware.host_fingerprint
    );
    assert_eq!(redactor().report(&redacted), redacted);
}

#[test]
fn names_that_spell_fields_and_values_leave_them_alone() {
    // A host called `build`, `live` or `mac` and a user called `max` or
    // `full` must not rename a field, an enum value or an ID.
    let redactor = redact::Redactor::new(
        Some(Path::new("/Users/max")),
        ["build", "live", "mac", "pass"],
        ["max", "full", "p95", "ms"],
    );
    let mut report = sample();
    report.live = Some(Live {
        engines: vec![EngineVersion {
            name: "omlx".into(),
            version: "0.3.1 serving /Users/max/models/q.gguf on build".into(),
        }],
        context_limit: Some(32_768),
        context_reason: Some("the live receipt raised it for max".into()),
        receipt: Some("live".into()),
        capacity_plan: Some(serde_json::json!({"host": "build", "slots": 2})),
        cold_samples: 1,
        count_source: Some("tokenizer".into()),
        nominal_tokens: Some(40_000),
        counted_tokens: Some(43_000),
        count_ratio: Some(1.075),
    });
    report.notes = "Run by max on build, a mac.".into();
    let redacted = redactor.report(&report);
    assert_eq!(redacted.schema, report.schema);
    assert_eq!(redacted.id, report.id);
    assert_eq!(redacted.mode, Mode::Full);
    assert_eq!(redacted.build, report.build);
    assert_eq!(redacted.hardware, report.hardware);
    assert_eq!(redacted.hardware.cpu.as_deref(), Some("Apple M5 Max"));
    assert_eq!(redacted.budgets, report.budgets);
    assert_eq!(redacted.results, report.results);
    assert_eq!(redacted.regressions, report.regressions);
    assert_eq!(redacted.timings, report.timings);
    assert_eq!(redacted.notes, "Run by <user> on <host>, a <host>.");
    let live = redacted.live.as_ref().unwrap();
    assert_eq!(
        live.engines[0].version,
        "0.3.1 serving ~/models/q.gguf on <host>"
    );
    assert_eq!(
        live.context_reason.as_deref(),
        Some("the <host> receipt raised it for <user>")
    );
    assert_eq!(live.receipt.as_deref(), Some("<host>"));
    assert_eq!(
        live.capacity_plan,
        Some(serde_json::json!({"host": "<host>", "slots": 2}))
    );
    assert_eq!(live.count_source.as_deref(), Some("tokenizer"));
    assert_eq!(
        (live.nominal_tokens, live.counted_tokens, live.count_ratio),
        (Some(40_000), Some(43_000), Some(1.075))
    );
    let page = render_markdown(&redacted);
    assert!(
        page.contains("Context count | 43,000 by the tokenizer for 40,000 nominal (ratio 1.075)"),
        "{page}"
    );
    // The command is free text.
    assert!(redacted.command.contains(&"<user>".to_owned()));
    assert_eq!(redactor.report(&redacted), redacted);

    // It still reads back, publishes and becomes a baseline.
    let json = redacted.to_json().unwrap();
    assert_eq!(serde_json::from_str::<Report>(&json).unwrap(), redacted);
    assert!(redacted.published_stem().is_ok());
    let baseline = baseline::Baseline::accept(&redacted, false).unwrap();
    assert_eq!(baseline.metrics.len(), 7);
    let root = tempfile::tempdir().unwrap();
    let published = publish(&report, &redactor, &root.path().join("reports"), false).unwrap();
    let problems = check_published(&published.sidecar, &redactor);
    assert!(problems.is_empty(), "{problems:?}");
}

fn readme(directory: &Path) -> PathBuf {
    let readme = directory.join("README.md");
    fs::write(
        &readme,
        format!("# Performance\n\n## Reports\n\n{INDEX_START}\nstale\n{INDEX_END}\n\nAfter.\n"),
    )
    .unwrap();
    readme
}

#[test]
fn publishing_writes_named_files_and_refreshes_the_index() {
    let root = tempfile::tempdir().unwrap();
    let readme = readme(root.path());
    let reports = root.path().join("reports");
    let mut report = sample();
    report.notes = "Measured in /Users/sam/workspace/quip.".into();
    let published = publish(&report, &redactor(), &reports, false).unwrap();
    assert_eq!(
        published.sidecar,
        reports.join("2026-12-15-mac-m5max-128g-b34ec43.json")
    );
    assert_eq!(published.markdown, published.sidecar.with_extension("md"));
    assert_eq!(published.index, Some(readme.canonicalize().unwrap()));
    let sidecar = fs::read_to_string(&published.sidecar).unwrap();
    assert!(sidecar.contains("Measured in ~/workspace/quip."));
    assert!(!sidecar.contains("/Users/sam"));
    assert_eq!(
        fs::read_to_string(&readme).unwrap(),
        format!(
            "# Performance\n\n## Reports\n\n{INDEX_START}\n\
             - [2026-12-15-mac-m5max-128g-b34ec43](reports/2026-12-15-mac-m5max-128g-b34ec43.md): \
             full, qualified, 5 pass, 0 fail\n{INDEX_END}\n\nAfter.\n"
        )
    );
    assert!(check_published(&published.sidecar, &redactor()).is_empty());

    // The same report publishes again; another one needs --replace.
    publish(&report, &redactor(), &reports, false).unwrap();
    report.notes = "Changed.".into();
    let error = publish(&report, &redactor(), &reports, false).unwrap_err();
    assert!(error.to_string().contains("--replace"), "{error}");
    publish(&report, &redactor(), &reports, true).unwrap();

    // Without markers the README is left alone.
    let bare = tempfile::tempdir().unwrap();
    fs::write(bare.path().join("README.md"), "# Notes\n").unwrap();
    let published = publish(&report, &redactor(), &bare.path().join("reports"), false).unwrap();
    assert_eq!(published.index, None);
    assert_eq!(
        fs::read_to_string(bare.path().join("README.md")).unwrap(),
        "# Notes\n"
    );
}

#[test]
fn same_day_full_and_live_reports_publish_in_either_order() {
    let full = sample();
    let live = Report::new(
        Mode::Live,
        at(),
        vec!["quip-perf".into(), "live".into()],
        full.build.clone(),
        full.hardware.clone(),
    );
    let stem = "2026-12-15-mac-m5max-128g-b34ec43";
    let redactor = redactor();
    for order in [[&full, &live], [&live, &full]] {
        let root = tempfile::tempdir().unwrap();
        let readme = readme(root.path());
        let reports = root.path().join("reports");
        for report in order {
            publish(report, &redactor, &reports, false).unwrap();
        }

        let index = fs::read_to_string(&readme).unwrap();
        assert_eq!(index, refresh_index(&readme, &reports).unwrap());
        for (report, suffix) in [(&full, ""), (&live, "-live")] {
            let sidecar = reports.join(format!("{stem}{suffix}.json"));
            assert_eq!(Report::load(&sidecar).unwrap(), redactor.report(report));
            let problems = check_published(&sidecar, &redactor);
            assert!(problems.is_empty(), "{problems:?}");
            let link = format!("](reports/{stem}{suffix}.md): {},", report.mode.as_str());
            assert_eq!(index.matches(&link).count(), 1, "{index}");
        }
    }
}

#[test]
fn publication_checks_require_the_live_suffix_only_for_live_runs() {
    let root = tempfile::tempdir().unwrap();
    let mut report = sample();
    let stem = "2026-12-15-mac-m5max-128g-b34ec43";
    for (mode, wrong, expected) in [
        (Mode::Live, "", "-live"),
        (Mode::Full, "-live", ""),
        (Mode::Smoke, "-live", ""),
    ] {
        report.mode = mode;
        let path = root.path().join(format!("{stem}{wrong}.json"));
        report.write_files(&path).unwrap();
        let problems = check_published(&path, &redactor());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains(&format!("should be named {stem}{expected}.json")),
            "{problems:?}"
        );
    }
}

/// `sample` with as many results as the full catalog (performance design
/// 4.6 and 4.9) and a little more, every one compared with a baseline.
fn full_catalog() -> Report {
    let mut report = sample();
    let samples: Vec<f64> = (0..30).map(|index| 100.0 + f64::from(index)).collect();
    for index in 0..64 {
        let mut micro = Measurement::from_samples(
            format!("micro.projection/load_context_with_images/long-active-{index}"),
            "ns",
            &samples,
            None,
        );
        micro.throughput = Some(Throughput {
            unit: "bytes".into(),
            per_iteration: 4_194_304,
        });
        report.results.push(micro);
        let mut scenario = Measurement::from_samples(
            format!("keystroke.streaming_tools_with_preview_40x12-{index}"),
            "ms",
            &samples,
            Some(50.0),
        );
        scenario
            .breakdown
            .insert("first_frame_ms".into(), Some(61.5));
        scenario.breakdown.insert("settled_ms".into(), Some(190.25));
        report.results.push(scenario);
    }
    report.settle();
    report.regressions = report
        .results
        .iter()
        .map(|result| Regression {
            id: result.id.clone(),
            baseline: 123.456789,
            value: result.value(),
            tolerance_pct: Some(10.0),
            status: RegressionStatus::Ok,
        })
        .collect();
    report
}

#[test]
fn a_full_catalog_report_publishes_with_room_to_spare() {
    let report = full_catalog();
    assert!(report.results.len() >= 128, "{}", report.results.len());
    let size = report.to_json().unwrap().len() as u64;
    assert!(
        size <= MAX_SIDECAR_BYTES / 2,
        "{size} bytes for {} results",
        report.results.len()
    );
    let root = tempfile::tempdir().unwrap();
    let published = publish(&report, &redactor(), &root.path().join("reports"), false).unwrap();
    let problems = check_published(&published.sidecar, &redactor());
    assert!(problems.is_empty(), "{problems:?}");
}

#[cfg(unix)]
#[test]
fn written_files_keep_their_mode_or_get_the_usual_one() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    let directory = tempfile::tempdir().unwrap();
    let usual = directory.path().join("usual");
    fs::File::create(&usual).unwrap();
    let new = directory.path().join("new.md");
    write_file(&new, "new\n").unwrap();
    assert_eq!(mode(&new), mode(&usual));
    assert_eq!(fs::read_to_string(&new).unwrap(), "new\n");

    let existing = directory.path().join("README.md");
    for kept in [0o644, 0o664, 0o640] {
        fs::write(&existing, "old\n").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(kept)).unwrap();
        write_file(&existing, "new\n").unwrap();
        assert_eq!(mode(&existing), kept, "{kept:o}");
    }

    // A publication leaves the README and its own files readable as before.
    let readme = readme(directory.path());
    fs::set_permissions(&readme, fs::Permissions::from_mode(0o644)).unwrap();
    let published = publish(
        &sample(),
        &redactor(),
        &directory.path().join("reports"),
        false,
    )
    .unwrap();
    assert_eq!(mode(&readme), 0o644);
    assert_eq!(mode(&published.sidecar), mode(&usual));
    assert_eq!(mode(&published.markdown), mode(&usual));
}

#[test]
fn publications_are_checked_by_value_and_by_their_renderer() {
    let root = tempfile::tempdir().unwrap();
    let reports = root.path().join("reports");
    let published = publish(&sample(), &redactor(), &reports, false).unwrap();
    let sidecar = fs::read_to_string(&published.sidecar).unwrap();
    let page = fs::read_to_string(&published.markdown).unwrap();
    let check = |sidecar_text: &str, page_text: &str| {
        fs::write(&published.sidecar, sidecar_text).unwrap();
        fs::write(&published.markdown, page_text).unwrap();
        check_published(&published.sidecar, &redactor())
    };
    assert!(check(&sidecar, &page).is_empty());

    // An older writer that had no `quip_build_identity`, a newer one with a
    // field this build does not know, and other spellings of a number.
    let older = sidecar.replace("    \"quip_build_identity\": null,\n", "");
    assert_ne!(older, sidecar);
    assert!(
        check(&older, &page).is_empty(),
        "{:?}",
        check(&older, &page)
    );
    let newer = sidecar.replace(
        "  \"notes\":",
        "  \"future\": {\"anything\": [1, 2]},\n  \"notes\":",
    );
    assert_ne!(newer, sidecar);
    assert!(
        check(&newer, &page).is_empty(),
        "{:?}",
        check(&newer, &page)
    );
    let compact =
        serde_json::to_string(&serde_json::from_str::<serde_json::Value>(&sidecar).unwrap())
            .unwrap()
            .replace("\"p95\":162.0", "\"p95\":162")
            .replace("\"p95\":31.5", "\"p95\":3.15e1");
    assert!(compact.contains("\"p95\":162,"), "{compact}");
    assert!(
        check(&compact, &page).is_empty(),
        "{:?}",
        check(&compact, &page)
    );

    // A value past report precision is not as quip-perf writes it.
    let edited = sidecar.replace("\"p95\": 162.0", "\"p95\": 162.0000001");
    assert_ne!(edited, sidecar);
    let problems = check(&edited, &page);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("--keep-verdicts"), "{problems:?}");

    // A page from another renderer version is not compared; one without the
    // marker is not a quip-perf page.
    for version in [0, MARKDOWN_VERSION + 1] {
        let other = page.replacen(
            &format!("quip-perf-markdown/{MARKDOWN_VERSION} "),
            &format!("quip-perf-markdown/{version} "),
            1,
        ) + "\nRendered differently.\n";
        assert_eq!(markdown_version(&other), Some(version));
        assert!(check(&sidecar, &other).is_empty());
    }
    let unmarked = page.lines().skip(1).collect::<Vec<_>>().join("\n") + "\n";
    assert_eq!(markdown_version(&unmarked), None);
    let problems = check(&sidecar, &unmarked);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("not a quip-perf rendering"),
        "{problems:?}"
    );
}

#[test]
fn an_empty_index_says_so() {
    let root = tempfile::tempdir().unwrap();
    let readme = readme(root.path());
    let text = refresh_index(&readme, &root.path().join("reports")).unwrap();
    assert!(
        text.contains(&format!("{INDEX_START}\nNo reports yet.\n{INDEX_END}")),
        "{text}"
    );
}

#[test]
fn checks_find_renamed_edited_and_unredacted_publications() {
    let root = tempfile::tempdir().unwrap();
    let reports = root.path().join("reports");
    let published = publish(&sample(), &redactor(), &reports, false).unwrap();

    let renamed = reports.join("2026-12-14-mac-m5max-128g-b34ec43.json");
    fs::copy(&published.sidecar, &renamed).unwrap();
    fs::copy(&published.markdown, renamed.with_extension("md")).unwrap();
    let problems = check_published(&renamed, &redactor());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("should be named"), "{problems:?}");

    let markdown = fs::read_to_string(&published.markdown).unwrap();
    fs::write(&published.markdown, markdown.replace("pass", "PASS")).unwrap();
    let problems = check_published(&published.sidecar, &redactor());
    assert!(
        problems.iter().any(|problem| problem.contains("rendering")),
        "{problems:?}"
    );
    fs::write(&published.markdown, &markdown).unwrap();

    let mut leaky = Report::load(&published.sidecar).unwrap();
    leaky.notes = "From 10.1.2.3 as sam".into();
    fs::write(&published.sidecar, leaky.to_json().unwrap()).unwrap();
    fs::write(&published.markdown, render_markdown(&leaky)).unwrap();
    let problems = check_published(&published.sidecar, &redactor());
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("unredacted")),
        "{problems:?}"
    );
    // Addresses are found without knowing the host.
    let problems = check_published(&published.sidecar, &redact::Redactor::structural());
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("unredacted")),
        "{problems:?}"
    );

    fs::write(&published.sidecar, "{\"schema\":\"other/1\"}").unwrap();
    let problems = check_published(&published.sidecar, &redactor());
    assert_eq!(problems.len(), 1);
}

#[test]
fn concurrent_publications_keep_one_winner_per_name_and_index_every_winner() {
    let root = tempfile::tempdir().unwrap();
    let readme = readme(root.path());
    let reports = root.path().join("reports");
    let start = std::sync::Barrier::new(8);
    let results = std::thread::scope(|scope| {
        let mut jobs = Vec::new();
        for i in 0..8 {
            let mut report = sample();
            // One group competes for a single publication. The other
            // writers share only the README index with that group.
            if i >= 5 {
                report.build.git_commit = Some(format!("{i:07x}{}", "0".repeat(33)));
            }
            report.notes = format!("Writer {i}");
            let start = &start;
            let reports = &reports;
            jobs.push(scope.spawn(move || {
                start.wait();
                (publish(&report, &redactor(), reports, false), report.notes)
            }));
        }
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });

    let index = fs::read_to_string(&readme).unwrap();
    assert_eq!(
        results.iter().filter(|(result, _)| result.is_ok()).count(),
        4
    );
    for (i, (result, notes)) in results.into_iter().enumerate() {
        match result {
            Ok(files) => {
                assert_eq!(Report::load(&files.sidecar).unwrap().notes, notes);
                assert!(check_published(&files.sidecar, &redactor()).is_empty());
                let page = files.markdown.file_name().unwrap().to_str().unwrap();
                assert_eq!(index.matches(page).count(), 1);
            }
            Err(error) => assert!(i < 5 && error.to_string().contains("--replace"), "{error}"),
        }
    }
    assert_eq!(index, refresh_index(&readme, &reports).unwrap());
}
