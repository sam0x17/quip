use quip_runtime::{
    ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore,
    settings::ManagedLlamaSettings,
};
use serde_json::Value;
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::{Command, Output},
};

/// Run quip with its state and configuration in `root` only.
fn quip(root: &Path, args: &[&str]) -> Output {
    command(root, args).output().unwrap()
}

/// The command [`quip`] runs.
fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
    command
        .args(args)
        .env("QUIP_HOME", root.join("state"))
        .env("QUIP_CONFIG_HOME", root.join("config"))
        .env("HOME", root)
        .env_remove("STRAPON_HOME")
        .env_remove("STRAPON_CONFIG_HOME")
        .env_remove("SHELL");
    command
}

fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

#[test]
fn probe_plan_reports_this_host_without_a_daemon_or_engine() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let output = quip(root.path(), &["probe", "--plan"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    for section in [
        "Capacity plan (no daemon or engine was started)\n",
        "\nHost\n  operating system: ",
        "\nEligibility\n",
        "\nCapacity receipt\n  No capacity measurement for this host and profile.\n",
        "\nPins\n  Context: automatic\n",
        "\nPredicted decision\n",
        "\nFallback without a matching receipt: ",
        "\nDuration: ",
    ] {
        assert!(text.contains(section), "{section:?} missing from:\n{text}");
    }

    let output = quip(root.path(), &["probe", "--plan", "--json"]);
    assert!(output.status.success(), "{output:?}");
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        keys(&plan),
        [
            "backend",
            "duration",
            "eligibility",
            "fallback",
            "host",
            "model",
            "notes",
            "pins",
            "prediction",
            "profile",
            "receipt",
            "schema"
        ]
    );
    assert_eq!(plan["schema"], "quip-probe-plan-v1");
    assert_eq!(plan["host"]["os"], std::env::consts::OS);
    assert_eq!(plan["host"]["arch"], std::env::consts::ARCH);
    // Only the first 8 digits of the fingerprint, and facts as people read
    // them.
    let fingerprint = plan["host"]["fingerprint"].as_str().unwrap();
    assert!(
        fingerprint.starts_with("sha256:") && fingerprint.ends_with('…'),
        "{fingerprint}"
    );
    assert_eq!(fingerprint.chars().count(), "sha256:".len() + 8 + 1);
    let facts = plan["host"]["facts"].as_array().unwrap();
    assert!(facts.len() >= 2);
    assert_eq!(facts[0]["label"], "operating system");
    assert_eq!(facts[0]["value"], std::env::consts::OS);
    assert_eq!(
        keys(&plan["eligibility"]),
        ["eligible", "gpu", "notices", "unmet"]
    );
    assert_eq!(plan["receipt"]["state"], "missing");
    assert!(plan["prediction"]["instances"].as_u64().is_some());
    assert!(plan["prediction"]["quantizations"].is_array());
    assert!(plan["duration"]["disruption"].as_str().is_some());
    let backend = if cfg!(target_os = "macos") {
        "omlx"
    } else {
        "llama.cpp"
    };
    assert_eq!(plan["backend"], backend);
    assert_eq!(plan["profile"], "setup");
    if cfg!(target_os = "linux") {
        // Without an eligible GPU the plan says so instead of predicting. An
        // eligible GPU that other work is using gives the exact requirement
        // instead, so this test passes whatever the GPU runs; the unit tests
        // cover both with a fake inventory.
        let eligible = plan["eligibility"]["eligible"].as_bool().unwrap();
        let error = plan["prediction"]["error"].as_str();
        if eligible {
            assert!(
                error.is_none_or(|error| error.starts_with("needs ")
                    || error == "the GPU's free memory is unknown"),
                "{plan}"
            );
        } else {
            assert!(error.is_some(), "{plan}");
        }
    }

    // Planning creates no state, settings or daemon files.
    assert_eq!(root.path().read_dir().unwrap().count(), 0);

    // A measurement needs the daemon, and says how to start it.
    for args in [&["probe"][..], &["probe", "--json"], &["probe", "--status"]] {
        let output = quip(root.path(), args);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("the daemon is not running; start it with `quip start`"),
            "{output:?}"
        );
    }
    // Conflicting flags are a usage error.
    let output = quip(root.path(), &["probe", "--plan", "--dry-run"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(root.path().read_dir().unwrap().count(), 0);
}

/// Managed llama.cpp runs one instance with one slot, so `--instances-only`
/// reports the bound and measures nothing, without a daemon.
#[test]
fn instances_only_reports_the_linux_bound_and_exits_0() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    SettingsStore::open(root.path().join("config"))
        .unwrap()
        .initialize(Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
            ..Settings::default()
        })
        .unwrap();
    let output = quip(root.path(), &["probe", "--instances-only"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("Instances: 1. "), "{text}");
    let output = quip(root.path(), &["probe", "--instances-only", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["instances"], 1);
    assert_eq!(report["recommended_instances"], 1);
    assert!(!root.path().join("state").exists());
}

/// Without a terminal, `quip probe --unpin` names the pins and the command
/// and changes nothing; with `--yes` and no daemon it saves the file.
#[test]
fn unpin_needs_yes_without_a_terminal() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    store
        .initialize(Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
                context_tokens: Some(32_768),
                ..ManagedLlamaSettings::default()
            }),
            ..Settings::default()
        })
        .unwrap();
    let pin = |store: &SettingsStore| match store.load().unwrap().settings.execution {
        ExecutionSettings::ManagedLlamaCpp(managed) => managed.context_tokens,
        _ => panic!("llama.cpp"),
    };
    let output = command(root.path(), &["probe", "--unpin"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Removes from settings.toml:\n  context_tokens = 32768 (an earlier setup's default)\n\
         Nothing changed. Run `quip probe --unpin --yes` to remove them without a terminal.\n"
    );
    assert_eq!(pin(&store), Some(32_768));

    let output = command(root.path(), &["probe", "--unpin", "--yes", "--wait", "30s"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .ends_with("Removed. The settings apply when the daemon starts.\n")
    );
    assert_eq!(pin(&store), None);
}

/// `quip doctor --probe` runs the probe first, prints the whole report
/// whatever the probe did, and exits with the probe's status. With `--json`,
/// standard output holds the report alone.
#[test]
fn doctor_probe_runs_the_probe_first_and_keeps_the_json_report_on_stdout() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let output = quip(root.path(), &["doctor", "--probe", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("quip: probe: the daemon is not running; start it with `quip start`"),
        "{output:?}"
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let names: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| check["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.first(), Some(&"version"), "{names:?}");
    assert!(names.contains(&"daemon"), "{names:?}");

    // Both streams in one file show the order: the probe's line comes
    // before the report.
    let mut combined = tempfile::tempfile().unwrap();
    let status = command(root.path(), &["doctor", "--probe", "--json"])
        .stdout(combined.try_clone().unwrap())
        .stderr(combined.try_clone().unwrap())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
    let mut text = String::new();
    combined.seek(SeekFrom::Start(0)).unwrap();
    combined.read_to_string(&mut text).unwrap();
    let probe = text.find("quip: probe: the daemon is not running").unwrap();
    let report = text.find("\"checks\"").unwrap();
    assert!(probe < report, "{text}");

    let output = quip(root.path(), &["doctor", "--probe"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("daemon"), "{stdout}");
}

#[test]
fn probe_plan_reports_a_saved_external_endpoint_as_configured() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    SettingsStore::open(root.path().join("config"))
        .unwrap()
        .initialize(Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                context_tokens: 65_536,
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        })
        .unwrap();
    let output = quip(root.path(), &["probe", "--plan", "--json"]);
    assert!(output.status.success(), "{output:?}");
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan["profile"], "saved");
    assert_eq!(plan["backend"], "external");
    assert_eq!(plan["prediction"]["context_tokens"], 65_536);
    assert_eq!(
        plan["prediction"]["limited_by"],
        "the configured endpoint limit"
    );
    assert_eq!(plan["fallback"]["planned"], 65_536);
    assert!(!root.path().join("state").exists());
}
