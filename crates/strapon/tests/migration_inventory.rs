use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn inventory_uses_only_the_source_and_reports_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("existing runtime");
    let config = temp.path().join("existing config");
    let destination = temp.path().join("future strapon state");
    let sessions = runtime.join("pi/sessions/project");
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

    let output = Command::new(env!("CARGO_BIN_EXE_strapon"))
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
    assert!(!destination.exists());
    assert_eq!(fs::read_to_string(session).unwrap(), original);
    assert_eq!(
        fs::read_to_string(settings).unwrap(),
        "system_prompt = \"synthetic private settings\"\n"
    );
}
