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

#[test]
fn a_measurement_without_a_daemon_explains_how_to_start_it() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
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
    // An unqualified retry can change capacity. Keep the original options.
    for option in ["--overlap", "--dry-run", "--full-context"] {
        let output = quip(root.path(), &["probe", option]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(message.contains("then retry the same command"), "{message}");
        assert!(!message.contains("run `quip probe`"), "{message}");
    }
    // Conflicting flags are a usage error.
    let output = quip(root.path(), &["probe", "--plan", "--dry-run"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(root.path().read_dir().unwrap().count(), 0);
}

/// Report model copies separately from chat concurrency without starting a daemon.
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
    assert!(
        text.starts_with(
            "Instances: 1. On qualified GPUs with full offload, chats can share this model copy."
        ),
        "{text}"
    );
    assert!(text.contains("GPU Allocation"), "{text}");
    assert!(!text.contains("one inference slot"), "{text}");
    let output = quip(root.path(), &["probe", "--instances-only", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["instances"], 1);
    assert_eq!(report["recommended_instances"], 1);
    assert_eq!(report["detail"], text.trim());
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
    let output = quip(root.path(), &["probe", "--plan"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("Capacity plan (no daemon or engine was started)")
    );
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
