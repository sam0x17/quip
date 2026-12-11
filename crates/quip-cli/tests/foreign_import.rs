//! `quip session import --from claude|codex` and FILE sniffing against
//! synthetic stores in a temporary HOME and a private daemon. The daemon's
//! endpoint is unreachable; imports never call a model.

use serde_json::{Value, json};
use std::{
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const SESSION: &str = "5b0e8c1e-0000-4000-8000-000000000000";
const THREAD: &str = "0199a0b1-7c2d-7e3f-8a4b-5c6d7e8f9a0b";

struct Fixture {
    root: tempfile::TempDir,
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-cli-foreign-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["work", "other", "home", "claude", "codex"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    fn work(&self) -> PathBuf {
        self.path("work")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .arg("--state-dir")
            .arg(self.root.path().join("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.work())
            .env("HOME", self.path("home"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CODEX_HOME", self.path("codex"))
            .env_remove("SHELL")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command().args(arguments).output().unwrap()
    }

    fn json(&self, arguments: &[&str]) -> Value {
        let output = self.run(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn daemon(&self) -> Daemon {
        let mut daemon = Daemon(
            self.command()
                .args([
                    "daemon",
                    "run",
                    "--endpoint",
                    "http://127.0.0.1:1/v1/chat/completions",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = self.root.path().join("state/daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before binding"
            );
            assert!(Instant::now() < deadline, "daemon socket did not appear");
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    /// A Claude session recorded in `recorded`, stored under `stored_for`.
    fn claude_session(&self, stored_for: &Path, recorded: &Path) -> PathBuf {
        let slug: String = stored_for
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let directory = self.path("claude").join("projects").join(slug);
        std::fs::create_dir_all(&directory).unwrap();
        let messages = [
            json!({"role": "user", "content": "Rename the module."}),
            json!({"role": "assistant", "id": "msg_1", "model": "claude-test",
                   "content": [{"type": "text", "text": "Renamed."}]}),
        ];
        let mut text = String::new();
        for (index, message) in messages.iter().enumerate() {
            let line = json!({
                "type": message["role"],
                "uuid": format!("00000000-0000-4000-8000-{:012}", index + 1),
                "parentUuid": (index > 0).then(|| format!("00000000-0000-4000-8000-{index:012}")),
                "sessionId": SESSION,
                "cwd": recorded,
                "timestamp": format!("2026-12-01T10:0{index}:00.000Z"),
                "message": message,
            });
            text.push_str(&line.to_string());
            text.push('\n');
        }
        let path = directory.join(format!("{SESSION}.jsonl"));
        std::fs::write(&path, text).unwrap();
        path
    }

    fn sessions(&self) -> usize {
        let listed = self.json(&["session", "list"]);
        listed["data"]
            .as_array()
            .or_else(|| listed.as_array())
            .map_or(0, Vec::len)
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_session_imports_by_id_with_a_dry_run_first_and_repeats_into_one_chat() {
    let fixture = Fixture::new();
    let work = fixture.work();
    fixture.claude_session(&work, &work);
    let _daemon = fixture.daemon();
    let before = fixture.sessions();

    let preview = fixture.json(&[
        "session",
        "import",
        "--from",
        "claude",
        "--session-id",
        SESSION,
        "--dry-run",
        "--json",
    ]);
    assert_eq!(preview["type"], "import_result");
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["chat_id"], Value::Null);
    assert_eq!(preview["source"]["agent"], "claude_code");
    assert_eq!(preview["source"]["session_id"], SESSION);
    assert_eq!(preview["source"]["status"], "new");
    assert_eq!(preview["cwd"]["path"], work.to_str().unwrap());
    assert_eq!(preview["cwd"]["source"], "recorded_match");
    assert_eq!(preview["cwd"]["folder_trusted"], false);
    assert!(preview["findings"]["lossy"].is_u64());
    assert_eq!(fixture.sessions(), before, "a dry run creates nothing");

    let imported = fixture.json(&[
        "session", "import", "--from", "claude", "--latest", "--yes", "--json",
    ]);
    assert_eq!(imported["applied"], true);
    let chat = imported["chat_id"].as_str().unwrap().to_owned();
    assert_eq!(imported["resume"], json!(["quip", "--session", chat]));
    assert!(imported.get("dry_run").is_none());
    assert_eq!(fixture.sessions(), before + 1);

    let again = fixture.json(&[
        "session",
        "import",
        "--from",
        "claude",
        "--session-id",
        SESSION,
        "--yes",
        "--json",
    ]);
    assert_eq!(again["applied"], false);
    assert_eq!(again["chat_id"], chat.as_str());
    assert_eq!(again["source"]["status"], "unchanged");
    assert_eq!(fixture.sessions(), before + 1);
}

#[test]
fn choices_unknown_sessions_and_refusals_have_their_exit_codes() {
    let fixture = Fixture::new();
    let work = fixture.work();
    let other = fixture.path("other");

    // No TTY and no --yes: a choice is needed, before anything is read.
    let output = fixture.run(&["session", "import", "--from", "claude", "--latest"]);
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    assert!(stderr(&output).contains("--yes"));

    // An unknown session id.
    let output = fixture.run(&[
        "session",
        "import",
        "--from",
        "codex",
        "--session-id",
        THREAD,
        "--yes",
    ]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");

    // Recorded in one folder, stored under another's slug.
    let path = fixture.claude_session(&work, &other);
    let output = fixture.run(&[
        "session",
        "import",
        path.to_str().unwrap(),
        "--use-recorded-cwd",
        "--yes",
    ]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(stderr(&output).contains("does not match where the transcript is stored"));

    // Out-of-range fill is a usage error.
    let output = fixture.run(&[
        "session",
        "import",
        "--from",
        "claude",
        "--latest",
        "--fill",
        "0.99",
        "--dry-run",
    ]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

#[test]
fn files_are_sniffed_and_quip_and_legacy_imports_are_unchanged() {
    let fixture = Fixture::new();
    let work = fixture.work();
    let _daemon = fixture.daemon();

    // A Claude session file without --from.
    let claude = fixture.claude_session(&work, &work);
    let imported = fixture.json(&[
        "session",
        "import",
        claude.to_str().unwrap(),
        "--yes",
        "--json",
    ]);
    assert_eq!(imported["source"]["agent"], "claude_code");
    assert_eq!(imported["applied"], true);

    // A compressed Codex rollout without --from.
    let template = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/interchange/codex/aborted.input.jsonl"),
    )
    .unwrap();
    let rollout = String::from_utf8(template).unwrap().replace(
        "\"/work/demo\"",
        &serde_json::to_string(work.to_str().unwrap()).unwrap(),
    );
    let compressed = ruzstd::encoding::compress_to_vec(
        rollout.as_bytes(),
        ruzstd::encoding::CompressionLevel::Fastest,
    );
    let zst = work.join(format!("rollout-2026-12-02T09-00-00-{THREAD}.jsonl.zst"));
    std::fs::write(&zst, compressed).unwrap();
    let imported = fixture.json(&[
        "session",
        "import",
        zst.to_str().unwrap(),
        "--dry-run",
        "--json",
    ]);
    assert_eq!(imported["source"]["agent"], "codex");
    assert_eq!(imported["cwd"]["source"], "client");

    // A version 3 session still goes to the legacy importer.
    let legacy = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/baseline/branches-v3.input.jsonl");
    std::fs::copy(&legacy, work.join("branches.jsonl")).unwrap();
    let imported = fixture.json(&["session", "import", "branches.jsonl"]);
    assert_eq!(
        imported["format"],
        serde_json::to_value(quip_types::SessionImportFormat::LegacyV3).unwrap()
    );
    assert_eq!(imported["applied"], true);
    // ... and refuses options that only apply to Claude Code and Codex.
    let output = fixture.run(&["session", "import", "branches.jsonl", "--dry-run"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
}
