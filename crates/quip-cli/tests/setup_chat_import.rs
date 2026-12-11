use quip_runtime::migration::AGENT_DIR;
use serde_json::{Value, json};
use std::{ffi::OsString, fs, os::unix::ffi::OsStringExt, path::PathBuf, process::Command};

struct Sources {
    _directory: tempfile::TempDir,
    runtime: PathBuf,
    config: PathBuf,
    destination_state: PathBuf,
    destination_config: PathBuf,
}

impl Sources {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let runtime = root.join("previous runtime");
        fs::create_dir_all(runtime.join(AGENT_DIR).join("sessions/project")).unwrap();
        Self {
            config: root.join("previous config"),
            destination_state: root.join("quip state"),
            destination_config: root.join("quip config"),
            runtime,
            _directory: directory,
        }
    }

    fn quip(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_remove("HOME")
            .arg("--state-dir")
            .arg(&self.destination_state)
            .arg("--config-dir")
            .arg(&self.destination_config);
        command
    }

    fn preview(&self) -> Command {
        let mut command = self.quip();
        command
            .args([
                "setup",
                "--import-legacy",
                "--review-import",
                "--source-runtime",
            ])
            .arg(&self.runtime)
            .arg("--source-config")
            .arg(&self.config);
        command
    }

    fn session(&self, path: &str, id: &str) -> PathBuf {
        let source = self.runtime.join(AGENT_DIR).join("sessions").join(path);
        let original = format!(
            "{}\n{}\n",
            json!({
                "type": "session", "version": 3, "id": id,
                "timestamp": "2026-03-06T12:00:00Z"
            }),
            json!({
                "type": "message", "id": "m1", "parentId": null,
                "timestamp": "2026-03-06T12:00:00Z",
                "message": {"role": "user", "content": [{"type": "text", "text": "private chat body"}]}
            }),
        );
        fs::write(&source, original).unwrap();
        source
    }

    fn assert_no_destination(&self) {
        assert!(!self.destination_state.exists());
        assert!(!self.destination_config.exists());
    }
}

fn checked_preview(command: &mut Command) -> Value {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private chat body"));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn preview_preserves_selection_order_and_uses_the_last_equals_as_separator() {
    let sources = Sources::new();
    let newest_path = "project/new = reviewed.jsonl";
    let oldest_path = "project/older.jsonl";
    let newest = sources.session(newest_path, "newest");
    let oldest = sources.session(oldest_path, "oldest");
    let original = [fs::read(&newest).unwrap(), fs::read(&oldest).unwrap()];
    let inventory = checked_preview(&mut sources.preview());
    let digest = |path| {
        inventory["inventory"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == path)
            .unwrap()["sha256"]
            .as_str()
            .unwrap()
    };
    let newest_digest = digest(newest_path);
    let oldest_digest = digest(oldest_path);
    let report = checked_preview(sources.preview().args([
        "--import-chat",
        &format!("{oldest_path}={oldest_digest}"),
        "--import-chat",
        &format!("{newest_path}={newest_digest}:2"),
    ]));
    assert_eq!(
        report["selected_chats"],
        json!([
            {"path": oldest_path, "sha256": oldest_digest, "expected_revision": null},
            {"path": newest_path, "sha256": newest_digest, "expected_revision": 2}
        ])
    );
    assert_eq!(fs::read(newest).unwrap(), original[0]);
    assert_eq!(fs::read(oldest).unwrap(), original[1]);
    sources.assert_no_destination();
}

#[test]
fn preview_rejects_an_unreviewed_digest_before_creating_the_destination() {
    let sources = Sources::new();
    let path = "project/reviewed.jsonl";
    sources.session(path, "fixture");
    let selection = format!("{path}={}", "0".repeat(64));
    let output = sources
        .preview()
        .args(["--import-chat", &selection])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(
        message.contains(path) && message.contains("reviewed session from your previous setup"),
        "{message}"
    );
    sources.assert_no_destination();
}

#[test]
fn cutover_preview_reports_the_requested_handover_without_installing() {
    let sources = Sources::new();
    assert_eq!(
        checked_preview(sources.preview().arg("--cutover"))["cutover"],
        true
    );
    sources.assert_no_destination();

    let output = sources
        .quip()
        .args(["setup", "--cutover"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--import-legacy"));
    sources.assert_no_destination();
}

#[test]
fn setup_rejects_invalid_chat_arguments_at_parsing() {
    let sources = Sources::new();
    let path = "project/session.jsonl";
    let digest = "0".repeat(64);
    let check = |selection: OsString, message: &str| {
        let output = sources
            .preview()
            .arg("--import-chat")
            .arg(selection)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{stderr}");
    };
    check(path.into(), "PATH=SHA256[:EXPECTED_REVISION]");
    check(
        format!("{path}={}", "A".repeat(64)).into(),
        "lowercase SHA-256",
    );
    check(format!("{path}={digest}:-1").into(), "nonnegative integer");
    check(format!("{path}={digest}:").into(), "nonnegative integer");
    check(
        format!("{path}={digest}:18446744073709551616").into(),
        "expected revision is out of range",
    );
    let mut invalid_path = b"project/\xff.jsonl=".to_vec();
    invalid_path.extend(digest.as_bytes());
    check(
        OsString::from_vec(invalid_path),
        "chat selection must be UTF-8",
    );

    let output = sources
        .quip()
        .args(["setup", "--import-chat", &format!("{path}={digest}")])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--import-legacy"));
    sources.assert_no_destination();
}
