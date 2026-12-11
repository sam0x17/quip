use quip_runtime::migration::AGENT_DIR;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

#[test]
fn inventory_uses_only_the_source_and_reports_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("existing runtime");
    let config = temp.path().join("existing config");
    let destination = temp.path().join("future quip state");
    let sessions = runtime.join(AGENT_DIR).join("sessions/project");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir(&config).unwrap();
    let original = format!(
        "{}\n{}\n",
        json!({
            "type": "session", "version": 3, "id": "fixture",
            "timestamp": "2026-03-06T12:00:00Z", "cwd": temp.path(),
        }),
        json!({
            "type": "message", "id": "m1", "parentId": null,
            "timestamp": "2026-03-06T12:00:00Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "synthetic private transcript"}]},
        }),
    );
    let session = sessions.join("fixture.jsonl");
    fs::write(&session, &original).unwrap();
    let settings = config.join("settings.toml");
    fs::write(
        &settings,
        "system_prompt = \"synthetic private settings\"\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_quip"))
        .env_remove("HOME")
        .arg("--state-dir")
        .arg(&destination)
        .args(["migration", "inventory", "--source-runtime"])
        .arg(&runtime)
        .arg("--source-config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["sessions"][0]["path"], "project/fixture.jsonl");
    assert_eq!(report["sessions"][0]["entries"], 1);
    assert_eq!(report["settings"].as_array().unwrap().len(), 1);
    assert!(!stdout.contains("synthetic private"));
    // Paths in the earlier install show by label, never as they are on disk.
    assert_eq!(report["runtime"], "earlier install runtime");
    assert_eq!(
        report["settings"][0]["path"],
        "earlier install configuration/settings.toml"
    );
    assert_no_location(&stdout, temp.path());
    assert!(!destination.exists());
    assert_eq!(fs::read_to_string(session).unwrap(), original);
    assert_eq!(
        fs::read_to_string(settings).unwrap(),
        "system_prompt = \"synthetic private settings\"\n"
    );
}

#[test]
fn setup_preview_reads_previous_settings_without_a_runtime_or_destination() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("no previous runtime");
    let config = temp.path().join("previous config");
    let state = temp.path().join("quip state");
    let quip_config = temp.path().join("quip config");
    fs::create_dir(&config).unwrap();
    let original = b"system_prompt = 'local private prompt'\nfuture = 'local secret'\n";
    let preferences = config.join("settings.toml");
    fs::write(&preferences, original).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_quip"))
        .env_remove("HOME")
        .arg("--state-dir")
        .arg(&state)
        .arg("--config-dir")
        .arg(&quip_config)
        .args([
            "setup",
            "--import-legacy",
            "--review-import",
            "--source-runtime",
        ])
        .arg(&runtime)
        .arg("--source-config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let review: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(review["mapped_fields"], json!(["launcher.system_prompt"]));
    assert_eq!(review["unmapped_fields"], json!(["launcher.future"]));
    assert_eq!(
        review["inventory"]["settings"][0]["snapshot"]["Ok"]["bytes"],
        original.len()
    );
    assert_eq!(review["inventory"]["sessions"], json!([]));
    assert_eq!(
        review["inventory"]["settings"][0]["path"],
        "earlier install configuration/settings.toml"
    );
    assert_no_location(&stdout, temp.path());
    assert!(!stdout.contains("local private prompt"));
    assert!(!stdout.contains("local secret"));
    assert_eq!(fs::read(preferences).unwrap(), original);
    for path in [&state, &quip_config, &runtime] {
        assert!(!path.exists());
    }
}

#[test]
fn setup_preview_names_mapped_agent_preferences_and_the_values_quip_cannot_take() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("previous runtime");
    let config = temp.path().join("previous config");
    let state = temp.path().join("quip state");
    let quip_config = temp.path().join("quip config");
    fs::create_dir_all(runtime.join(AGENT_DIR)).unwrap();
    let original = json!({
        "externalEditor": "local private editor",
        "defaultThinkingLevel": "xhigh",
        "modelThinkingLevels": { "omlx/local-qwen4": "low" },
        "compaction": { "enabled": true, "reserveTokens": 65536, "keepRecentTokens": 0 },
        "editorPaddingX": 9,
        "theme": "local private theme",
    })
    .to_string();
    let agent = runtime.join(AGENT_DIR).join("settings.json");
    fs::write(&agent, &original).unwrap();
    let review_import = || {
        Command::new(env!("CARGO_BIN_EXE_quip"))
            .env_remove("HOME")
            .arg("--state-dir")
            .arg(&state)
            .arg("--config-dir")
            .arg(&quip_config)
            .args([
                "setup",
                "--import-legacy",
                "--review-import",
                "--source-runtime",
            ])
            .arg(&runtime)
            .arg("--source-config")
            .arg(&config)
            .output()
            .unwrap()
    };
    let output = review_import();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let review: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        review["mapped_fields"],
        json!([
            "agent.compaction.enabled",
            "agent.defaultThinkingLevel",
            "agent.externalEditor",
        ])
    );
    assert_eq!(
        review["unmapped_fields"],
        json!([
            "agent.compaction.keepRecentTokens (out of range)",
            "agent.compaction.reserveTokens (previous setup's default)",
            "agent.editorPaddingX (out of range)",
            "agent.modelThinkingLevels.omlx/local-qwen4 (not a Quip model)",
            "agent.theme",
        ])
    );
    assert!(!stdout.contains("local private"));
    assert_eq!(
        review["inventory"]["settings"][0]["path"],
        "earlier install/settings.json"
    );
    assert_no_location(&stdout, temp.path());
    assert_eq!(fs::read_to_string(&agent).unwrap(), original);
    for path in [&state, &quip_config, &config] {
        assert!(!path.exists());
    }

    // A value of the wrong type stops the review and names its key.
    let mut wrong: Value = serde_json::from_str(&original).unwrap();
    wrong["tuiMode"] = json!(1);
    fs::write(&agent, wrong.to_string()).unwrap();
    let output = review_import();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("quip: settings.json: agent.tuiMode has the wrong JSON type"),
        "{stderr}"
    );
    assert!(!stderr.contains("local private"));
    for path in [&state, &quip_config, &config] {
        assert!(!path.exists());
    }
}

#[test]
fn cli_imports_binds_and_exports_a_reviewed_session() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("previous-runtime");
    let config = temp.path().join("previous-config");
    let state = temp.path().join("quip-state");
    let destination_config = temp.path().join("quip-config");
    let sessions = runtime.join(AGENT_DIR).join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let original = format!(
        "{}\r\n{}\r\n",
        json!({
            "type": "session", "version": 3, "id": "fixture",
            "timestamp": "2026-03-06T12:00:00Z"
        }),
        json!({
            "type": "message", "id": "m1", "parentId": null,
            "timestamp": "2026-03-06T12:00:00Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "fixture"}]},
        }),
    );
    let source_path = sessions.join("fixture.jsonl");
    fs::write(&source_path, &original).unwrap();
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_remove("HOME")
            .arg("--state-dir")
            .arg(&state)
            .arg("--config-dir")
            .arg(&destination_config)
            .arg("migration");
        command
    };
    let source_args = |command: &mut Command| {
        command
            .arg("--source-runtime")
            .arg(&runtime)
            .arg("--source-config")
            .arg(&config);
    };
    let mut inventory = cli();
    inventory.arg("inventory");
    source_args(&mut inventory);
    let report: Value = serde_json::from_slice(&checked(&mut inventory)).unwrap();
    let expected = report["sessions"][0]["sha256"].as_str().unwrap();
    // The inventory shows the source identity with Quip's prefix, not the
    // stored one.
    let listed = report["sessions"][0]["source_identity"].as_str().unwrap();
    assert!(listed.starts_with("legacy:"), "{listed}");

    let mut import = cli();
    import.args(["import-session", "fixture.jsonl", "--sha256", expected]);
    source_args(&mut import);
    let receipt: Value = serde_json::from_slice(&checked(&mut import)).unwrap();
    assert_eq!(receipt["applied"], true);
    assert_eq!(receipt["revision"]["source"]["sha256"], expected);
    assert_eq!(receipt["revision"]["revision"], 1);
    let imported = &receipt["revision"];
    let session = imported["session_id"].as_str().unwrap();
    let identity = imported["source_identity"].as_str().unwrap();
    assert_eq!(identity, listed);

    let private = "test-only-env-value-6d88b981";
    let binding = checked(
        cli()
            .env("QUIP_MIGRATION_TEST_SECRET", private)
            .args(["bind-session", session, "--expected-revision", "0", "--cwd"])
            .arg(temp.path()),
    );
    let session: Value = serde_json::from_slice(&binding).unwrap();
    assert_eq!(session["metadata_revision"], 1);
    assert_eq!(
        Path::new(session["cwd"].as_str().unwrap()),
        temp.path().canonicalize().unwrap()
    );
    assert!(!String::from_utf8(binding).unwrap().contains(private));
    let environment = session["environment"].as_str().unwrap().parse().unwrap();
    let captured = quip_runtime::EnvironmentStore::open(&state)
        .unwrap()
        .load(environment)
        .unwrap();
    assert!(
        captured
            .iter()
            .any(|(key, value)| key == "QUIP_MIGRATION_TEST_SECRET" && value == private)
    );

    // Both commands take the identity as shown and as journals keep it.
    let stored = quip_runtime::migration::stored_source_identity(identity);
    assert_ne!(stored, identity);
    for identity in [identity, stored.as_str()] {
        let branches: Value =
            serde_json::from_slice(&checked(cli().args(["branches", identity, "1"]))).unwrap();
        assert_eq!(branches[0]["branch_id"], imported["reopened_branch"]);
        assert_eq!(
            checked(cli().args(["export-original", identity, "1"])),
            original.as_bytes()
        );
    }
    assert_eq!(fs::read(source_path).unwrap(), original.as_bytes());
}

/// `text` names no path under `root`, as given or with links resolved.
fn assert_no_location(text: &str, root: &Path) {
    for location in [root.to_owned(), root.canonicalize().unwrap()] {
        assert!(!text.contains(location.to_str().unwrap()), "{text}");
    }
}

fn checked(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}
