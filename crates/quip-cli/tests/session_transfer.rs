use serde_json::Value;
use std::{
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const SECRET: &str = "sk-live-QUIP-CLI-TRANSFER-SECRET-0987";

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
            .prefix("quip-cli-transfer-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(root.path().join("work")).unwrap();
        Self { root }
    }

    fn work(&self) -> PathBuf {
        std::fs::canonicalize(self.root.path().join("work")).unwrap()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .arg("--state-dir")
            .arg(self.root.path().join("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.work())
            .env_remove("SHELL");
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
                .stdin(Stdio::null())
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
}

fn find_session_id(value: &Value) -> String {
    value["data"]["result"]["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no session ID in {value}"))
        .to_owned()
}

#[test]
fn session_export_and_import_round_trip_without_environment_values() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let work = fixture.work();
    // The snapshot captured for this chat holds a credential-like variable.
    let created = fixture
        .command()
        .env("QUIP_TRANSFER_TEST_TOKEN", SECRET)
        .args(["session", "new", "--name", "CLI transfer"])
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");
    let id = find_session_id(&serde_json::from_slice(&created.stdout).unwrap());
    fixture.json(&["session", "append", &id, "Hello <b>bold</b> & more"]);

    let exported = fixture.json(&["session", "export", &id, "chat.jsonl"]);
    assert_eq!(exported["format"], "jsonl");
    let jsonl = PathBuf::from(exported["path"].as_str().unwrap());
    assert_eq!(jsonl, work.join("chat.jsonl"));
    let html = fixture.json(&["session", "export", &id]);
    assert_eq!(html["format"], "html");
    let page = PathBuf::from(html["path"].as_str().unwrap());
    assert_eq!(page, work.join(format!("quip-session-{id}.html")));
    let forced = fixture.json(&["session", "export", &id, "plain.txt", "--format", "jsonl"]);
    assert_eq!(forced["format"], "jsonl");
    for path in [&jsonl, &page, &work.join("plain.txt")] {
        let text = std::fs::read_to_string(path).unwrap();
        assert!(!text.contains(SECRET), "{}", path.display());
        assert!(!text.contains("QUIP_TRANSFER_TEST_TOKEN"));
    }
    let text = std::fs::read_to_string(&page).unwrap();
    assert!(text.contains("Hello &lt;b&gt;bold&lt;/b&gt; &amp; more"));

    let target = work.join("target dir");
    std::fs::create_dir(&target).unwrap();
    let imported = fixture.json(&[
        "session",
        "import",
        "chat.jsonl",
        "--cwd",
        target.to_str().unwrap(),
    ]);
    assert_eq!(imported["applied"], true);
    assert_eq!(imported["format"], "quip");
    assert_ne!(imported["session"]["id"], id.as_str());
    assert_eq!(imported["session"]["cwd"], target.to_str().unwrap());
    assert_eq!(imported["session"]["name"], "CLI transfer");
    let again = fixture.json(&["session", "import", "chat.jsonl"]);
    assert_eq!(again["applied"], false);
    assert_eq!(again["session"]["id"], imported["session"]["id"]);

    let missing = fixture.run(&["session", "import", "missing.jsonl"]);
    assert!(!missing.status.success());
    let stderr = String::from_utf8(missing.stderr).unwrap();
    assert!(
        stderr.contains(&format!(
            "File not found: {}",
            work.join("missing.jsonl").display()
        )),
        "{stderr}"
    );
}

#[test]
fn top_level_export_renders_session_files_like_pi() {
    let fixture = Fixture::new();
    let work = fixture.work();
    let pi = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/legacy-sessions/branches-v3.input.jsonl");
    std::fs::copy(&pi, work.join("branches.jsonl")).unwrap();
    // Pi prints the destination as given; the default is relative.
    let output = fixture.run(&["--export", "branches.jsonl"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Exported to: quip-session-branches.html\n"
    );
    let page = std::fs::read_to_string(work.join("quip-session-branches.html")).unwrap();
    assert!(page.contains("FIXTURE-RECEIPT-17"));
    assert!(page.contains("<h1>Session: fixture-branches-v3</h1>"));
    let output = fixture.run(&["--export", "branches.jsonl", "named.html"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Exported to: named.html\n"
    );
    assert!(work.join("named.html").exists());

    // `~/` and `file://` expand as in Pi, against a private home directory.
    let home = fixture.root.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let input = format!(
        "file://{}",
        work.join("branches.jsonl")
            .display()
            .to_string()
            .replace(' ', "%20")
    );
    let output = fixture
        .command()
        .env("HOME", &home)
        .args(["--export", &input, "~/expanded.html"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("Exported to: {}\n", home.join("expanded.html").display())
    );
    assert!(
        std::fs::read_to_string(home.join("expanded.html"))
            .unwrap()
            .contains("FIXTURE-RECEIPT-17")
    );
    // No daemon or state directory is needed.
    assert!(!fixture.root.path().join("state").exists());

    let failed = fixture.run(&["--export", "missing.jsonl"]);
    assert_eq!(failed.status.code(), Some(1));
    assert!(failed.stdout.is_empty());
    let stderr = String::from_utf8(failed.stderr).unwrap();
    assert!(stderr.starts_with("Error: "), "{stderr}");

    // Text from the file system or a file's contents cannot drive the terminal.
    let hostile = "evil\u{1b}]0;PWNED\u{7}\u{1b}[2J.jsonl";
    let failed = fixture.run(&["--export", hostile]);
    assert_eq!(failed.status.code(), Some(1));
    let stderr = String::from_utf8(failed.stderr).unwrap();
    assert!(
        !stderr.contains('\u{1b}') && !stderr.contains('\u{7}'),
        "{stderr:?}"
    );
    assert!(stderr.contains("\\u{1b}]0;PWNED"), "{stderr:?}");
}
