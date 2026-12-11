//! `quip session export CHAT --to claude|codex` against temporary homes, a
//! private daemon and the fake CLIs on `PATH`. The daemon's endpoint is
//! unreachable; exports never call a model.

use serde_json::{Value, json};
use std::{
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const FAKE_CLAUDE: &str = include_str!("../../../fixtures/fake-cli/claude");
const FAKE_CODEX: &str = include_str!("../../../fixtures/fake-cli/codex");
const SESSION: &str = "5b0e8c1e-0000-4000-8000-000000000000";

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
            .prefix("quip-cli-export-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["work", "home", "claude", "codex", "bin", "tmp"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        for (name, script) in [("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX)] {
            let path = root.path().join("bin").join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .arg("--state-dir")
            .arg(self.root.path().join("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.path("work"))
            .env("HOME", self.path("home"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CODEX_HOME", self.path("codex"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("TMPDIR", self.path("tmp"))
            .env("FAKE_CLI_LOG", self.root.path().join("cli.log"))
            .env_remove("SHELL")
            .env_remove("ANTHROPIC_MODEL")
            .env_remove("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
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

    /// A chat imported from a synthetic Claude session recorded here.
    fn chat(&self) -> String {
        let work = self.path("work");
        let slug: String = work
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
                "cwd": work,
                "timestamp": format!("2026-12-01T10:0{index}:00.000Z"),
                "message": message,
            });
            text.push_str(&line.to_string());
            text.push('\n');
        }
        std::fs::write(directory.join(format!("{SESSION}.jsonl")), text).unwrap();
        let imported = self.json(&[
            "session",
            "import",
            "--from",
            "claude",
            "--session-id",
            SESSION,
            "--yes",
            "--json",
        ]);
        imported["chat_id"].as_str().unwrap().to_owned()
    }

    /// Arguments of every fake CLI run.
    fn invocations(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.path().join("cli.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                format!("{} {}", fields[0], fields[2])
            })
            .collect()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn chats_export_to_claude_and_codex_with_a_dry_run_first() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let chat = fixture.chat();
    let work = fixture.path("work");

    let preview = fixture.json(&[
        "session",
        "export",
        &chat,
        "--to",
        "claude",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(preview["type"], "export_result");
    assert_eq!(preview["target"], "claude");
    assert_eq!(preview["dry_run"], true);
    assert!(preview.get("path").is_none());
    assert_eq!(preview["fit"]["budget_tokens"], 160_500);
    let session_dir = fixture.path("claude").join("projects");
    let before = std::fs::read_dir(
        session_dir
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path(),
    )
    .unwrap()
    .count();

    let exported = fixture.json(&[
        "session", "export", &chat, "--to", "claude", "--yes", "--json",
    ]);
    assert_eq!(exported["written"], true);
    let path = PathBuf::from(exported["path"].as_str().unwrap());
    assert!(path.starts_with(&session_dir));
    let id = exported["external_session_id"].as_str().unwrap();
    assert_eq!(exported["resume"], json!(["claude", "--resume", id]));
    assert_eq!(exported["resume_cwd"], work.to_str().unwrap());
    assert_eq!(exported["fit"], preview["fit"]);
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        before + 1
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("Rename the module.")
    );

    std::fs::write(
        fixture.path("codex").join("config.toml"),
        "model_provider = \"lb\"\n[model_providers.lb]\nname = \"Local\"\n",
    )
    .unwrap();
    let output = fixture.run(&["session", "export", &chat, "--to", "codex", "--yes"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Exported to "), "{stdout}");
    assert!(stdout.contains("&& codex resume "), "{stdout}");
    let written: Vec<_> = walk(&fixture.path("codex").join("sessions"));
    assert_eq!(written.len(), 1, "{written:?}");
    let rollout = std::fs::read_to_string(&written[0]).unwrap();
    assert!(rollout.contains("\"model_provider\":\"lb\""));

    // Only the allowlisted version and catalog queries ran.
    let runs = fixture.invocations();
    assert!(!runs.is_empty());
    for run in &runs {
        assert!(
            matches!(
                run.as_str(),
                "claude --version" | "codex --version" | "codex debug models --bundled"
            ),
            "{runs:?}"
        );
    }
    assert_eq!(
        std::fs::read_dir(fixture.path("tmp")).unwrap().count(),
        0,
        "every temporary home is removed"
    );
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[test]
fn exports_have_their_exit_codes() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon();
    let chat = fixture.chat();

    // No TTY and no --yes: a choice is needed.
    let output = fixture.run(&["session", "export", &chat, "--to", "claude"]);
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    assert!(stderr(&output).contains("--yes"));

    // Codex selects a provider it has no configuration for.
    std::fs::write(
        fixture.path("codex").join("config.toml"),
        "model_provider = \"ghost\"\n",
    )
    .unwrap();
    let output = fixture.run(&["session", "export", &chat, "--to", "codex", "--yes"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(stderr(&output).contains("\"ghost\""));

    // A legacy profile key blocks Codex itself.
    std::fs::write(
        fixture.path("codex").join("config.toml"),
        "profile = \"work\"\n",
    )
    .unwrap();
    let output = fixture.run(&["session", "export", &chat, "--to", "codex", "--dry-run"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");

    // A window too small to hold anything.
    let output = fixture
        .command()
        .args(["session", "export", &chat, "--to", "claude", "--dry-run"])
        .env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "85000")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(stderr(&output).contains("too small"));

    // No Claude Code data.
    let output = fixture
        .command()
        .args(["session", "export", &chat, "--to", "claude", "--dry-run"])
        .env("CLAUDE_CONFIG_DIR", fixture.root.path().join("missing"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");

    // An unknown chat.
    let output = fixture.run(&[
        "session",
        "export",
        "0193a000-0000-7000-8000-000000000000",
        "--to",
        "claude",
        "--dry-run",
    ]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");

    // Usage errors.
    for arguments in [
        vec!["--to", "claude", "--codex-provider", "lb", "--dry-run"],
        vec!["--to", "claude", "--fill", "0.99", "--dry-run"],
    ] {
        let mut argv = vec!["session", "export", chat.as_str()];
        argv.extend(arguments.iter().copied());
        let output = fixture.run(&argv);
        assert_eq!(output.status.code(), Some(2), "{argv:?}: {output:?}");
    }

    // With no daemon listening, exports and imports exit 8.
    drop(daemon);
    for arguments in [
        &[
            "session",
            "export",
            chat.as_str(),
            "--to",
            "claude",
            "--dry-run",
        ][..],
        &[
            "session",
            "import",
            "--from",
            "claude",
            "--session-id",
            SESSION,
            "--dry-run",
        ][..],
    ] {
        let output = fixture.run(arguments);
        assert_eq!(output.status.code(), Some(8), "{arguments:?}: {output:?}");
        assert!(
            stderr(&output).contains("quip daemon is unavailable"),
            "{output:?}"
        );
    }
}
