//! `quip trust`: saving and removing project trust decisions with and
//! without a daemon, the environment that resolves a folder's bare commands,
//! and the refusal in a process a chat's tool started. The daemons here keep
//! the journal or talk to an in-test fake chat-completions endpoint.

#[allow(dead_code)]
#[path = "support/pty.rs"]
mod pty;

use quip_types::{DefaultProjectTrust, SessionId};
use serde_json::{Value, json};
use std::{
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const SHELL_PATH: &str = "/usr/bin:/bin";

/// The notes server a project's `.quip/mcp.json` starts as `/bin/sh
/// server.sh`. It answers the MCP handshake and offers one tool.
const PROJECT_SERVER: &str = r#"while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}\n' "$id";;
    esac
done
"#;

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-cli-trust-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["work", "home", "projects/app"] {
            std::fs::create_dir_all(root.path().join(name)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    fn text(&self, name: &str) -> String {
        self.path(name).to_str().unwrap().to_owned()
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .arg("--state-dir")
            .arg(self.state())
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.path("work"))
            .env("HOME", self.path("home"))
            .env("PATH", SHELL_PATH)
            .env("SHELL", "/bin/sh")
            .env_remove("QUIP_TOOL_PROCESS")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command().args(arguments).output().unwrap()
    }

    /// Runs a command that must succeed and returns its JSON and stderr.
    fn json_and_stderr(&self, command: &mut Command) -> (Value, String) {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{command:?}: {output:?}");
        (
            serde_json::from_slice(&output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }

    fn json(&self, arguments: &[&str]) -> Value {
        self.json_and_stderr(self.command().args(arguments)).0
    }

    /// Runs a command that must fail with `code` and print nothing on
    /// stdout; returns its stderr.
    fn fails(&self, arguments: &[&str], code: i32) -> String {
        let output = self.run(arguments);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{arguments:?}: {output:?}"
        );
        assert!(output.stdout.is_empty(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    fn daemon(&self, options: &[&str]) -> Daemon {
        let mut daemon = Daemon(
            self.command()
                .args(["daemon", "run"])
                .args(options)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = self.state().join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "the daemon exited before binding"
            );
            assert!(Instant::now() < deadline, "the daemon did not start");
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    /// A chat created in `cwd` by a CLI whose environment has `path` as
    /// `PATH`, which the chat captures.
    fn chat(&self, cwd: &Path, path: &str) -> String {
        let (created, _) = self.json_and_stderr(
            self.command()
                .env("PATH", path)
                .args(["session", "new", "--cwd"])
                .arg(cwd),
        );
        created["data"]["result"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

/// Writes a project that defines the `notes` server in `folder`.
fn write_project(folder: &Path) {
    std::fs::create_dir_all(folder.join(".quip")).unwrap();
    std::fs::write(
        folder.join(".quip/mcp.json"),
        r#"{"mcpServers":{"notes":{"command":"/bin/sh","args":["server.sh"]}}}"#,
    )
    .unwrap();
    std::fs::write(folder.join("server.sh"), PROJECT_SERVER).unwrap();
}

fn executable(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn quip_trust_saves_reviewed_resources_and_removes_folder_decisions() {
    let fixture = Fixture::new();
    write_project(&fixture.path("work"));
    let root = fixture.text("work");

    // Without a daemon, status scans the current folder with this shell's
    // environment; the server's command names its path.
    let (status, stderr) = fixture.json_and_stderr(fixture.command().args(["trust", "status"]));
    assert_eq!(stderr, "");
    assert_eq!(status["session_id"], Value::Null);
    assert_eq!(status["root"], root);
    assert_eq!(status["parent"], fixture.text(""));
    assert_eq!(status["saved"], Value::Null);
    assert_eq!(
        status["folder"],
        json!({"trusted": false, "source": {"type": "undecided"}})
    );
    assert_eq!(status["effective_trusted"], false);
    assert_eq!(status["policy"], "ask");
    assert_eq!(status["prompt"], "first_seen");
    let resources = status["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 1, "{status}");
    assert_eq!(resources[0]["id"], "mcp/notes");
    assert_eq!(resources[0]["kind"], "mcp_stdio");
    assert_eq!(resources[0]["source"], ".quip/mcp.json");
    assert_eq!(resources[0]["state"], json!({"state": "new"}));
    assert_eq!(resources[0]["admitted"], false);
    let digest = status["manifest_digest"].as_str().unwrap().to_owned();
    assert!(digest.starts_with("sha256:"), "{digest}");

    // Without a terminal, allow needs the reviewed digest or --yes, and a
    // digest from before a change is refused.
    let needed = fixture.fails(&["trust", "allow"], 6);
    assert!(needed.contains("--digest SHA256"), "{needed}");
    assert_eq!(
        fixture.fails(&["trust", "allow", "--digest", "sha256:00"], 1),
        "quip: project resources changed; review them again\n"
    );
    assert_eq!(fixture.json(&["trust", "list"])["records"], json!([]));

    let allowed = fixture.json(&["trust", "allow", "--digest", &digest]);
    assert_eq!(allowed["manifest_digest"], digest);
    assert_eq!(allowed["derived_records_stopped"], 0);
    let saved = &allowed["saved"][0];
    assert_eq!(saved["path"], root);
    assert_eq!(saved["trusted"], true);
    assert_eq!(saved["decided_by"], "cli");
    assert_eq!(saved["approved_resources"], 1);

    let status = fixture.json(&["trust", "status", &root]);
    assert_eq!(status["effective_trusted"], true);
    assert_eq!(
        status["saved"],
        json!({"path": root, "trusted": true, "inherited": false})
    );
    assert_eq!(
        status["resources"][0]["state"],
        json!({"state": "approved"})
    );
    assert_eq!(status["resources"][0]["admitted"], true);
    assert_eq!(status["prompt"], Value::Null);

    let list = fixture.json(&["trust", "list"]);
    assert_eq!(
        list["store"],
        fixture.path("state/trust/projects.json").to_str().unwrap()
    );
    assert_eq!(list["grants"], json!([]));
    let records = list["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{list}");
    assert_eq!(records[0]["path"], root);
    assert_eq!(records[0]["trusted"], true);
    assert_eq!(records[0]["decided_by"], "cli");
    assert_eq!(records[0]["approved_resources"], 1);
    assert_eq!(records[0]["applies"], true);
    assert!(records[0]["decided_at_ms"].as_u64().unwrap() > 0);

    let denied = fixture.json(&["trust", "deny"]);
    assert_eq!(denied["saved"][0]["path"], root);
    assert_eq!(denied["saved"][0]["trusted"], false);
    assert_eq!(denied["saved"][0]["approved_resources"], 0);
    let status = fixture.json(&["trust", "status"]);
    assert_eq!(
        status["resources"][0]["state"],
        json!({"state": "disabled"})
    );

    let revoked = fixture.json(&["trust", "revoke", "."]);
    assert_eq!(revoked["removed"]["path"], root);
    assert_eq!(revoked["removed"]["trusted"], false);
    assert_eq!(
        fixture.fails(&["trust", "revoke"], 7),
        format!("quip: no trust decision is saved for {root}\n")
    );
    assert_eq!(fixture.json(&["trust", "list"])["records"], json!([]));
    assert!(
        fixture
            .fails(
                &[
                    "trust",
                    "revoke",
                    "--session",
                    "00000000-0000-7000-8000-000000000000"
                ],
                7
            )
            .starts_with("quip: no trust decision is saved for chat ")
    );
    let missing = fixture.fails(&["trust", "status", "missing"], 7);
    assert!(
        missing.starts_with("quip: cannot open the folder "),
        "{missing}"
    );
}

#[test]
fn quip_trust_asks_on_a_terminal_before_it_saves() {
    let fixture = Fixture::new();
    write_project(&fixture.path("work"));
    let root = fixture.text("work");
    let ask = |answer: &[u8]| {
        let (controller, terminal) = pty::terminal();
        rustix::io::write(&controller, answer).unwrap();
        let output = fixture
            .command()
            .args(["trust", "allow"])
            .stdin(Stdio::from(terminal.try_clone().unwrap()))
            .stderr(Stdio::from(terminal.try_clone().unwrap()))
            .output()
            .unwrap();
        let shown = String::from_utf8_lossy(&pty::drain(&controller)).into_owned();
        drop(terminal);
        (output, shown)
    };

    let (output, shown) = ask(b"n\n");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(shown.contains("Project resources:\r\n"), "{shown}");
    assert!(
        shown.contains("new      MCP server notes: /bin/sh server.sh"),
        "{shown}"
    );
    assert!(
        shown.contains(&format!("Trust these project resources for {root}? [y/N] ")),
        "{shown}"
    );
    assert!(shown.contains("quip: nothing was saved"), "{shown}");
    assert_eq!(fixture.json(&["trust", "list"])["records"], json!([]));

    let (output, _) = ask(b"y\n");
    assert!(output.status.success(), "{output:?}");
    let allowed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(allowed["saved"][0]["path"], root);
    assert_eq!(allowed["saved"][0]["approved_resources"], 1);
}

/// Runs `quip trust allow` with `arguments` on a pseudo-terminal, calls
/// `meanwhile` once it asks, then answers yes. Returns its output and what
/// it showed on the terminal.
fn allow_on_terminal(
    fixture: &Fixture,
    arguments: &[&str],
    meanwhile: impl FnOnce(),
) -> (Output, String) {
    use rustix::fs::{OFlags, fcntl_setfl};
    let (controller, terminal) = pty::terminal();
    fcntl_setfl(&controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
    let mut child = fixture
        .command()
        .args(["trust", "allow"])
        .args(arguments)
        .stdin(Stdio::from(terminal.try_clone().unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::from(terminal.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let mut shown = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !String::from_utf8_lossy(&shown).contains("[y/N] ") {
        assert!(
            child.try_wait().unwrap().is_none(),
            "it exited before asking: {}",
            String::from_utf8_lossy(&shown)
        );
        assert!(Instant::now() < deadline, "it did not ask");
        let mut buffer = [0; 4096];
        match rustix::io::read(&controller, &mut buffer) {
            Ok(count) => shown.extend_from_slice(&buffer[..count]),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
    meanwhile();
    rustix::io::write(&controller, b"y\n").unwrap();
    let output = child.wait_with_output().unwrap();
    shown.extend(pty::drain(&controller));
    drop(terminal);
    (output, String::from_utf8_lossy(&shown).into_owned())
}

#[test]
fn quip_trust_allow_on_a_terminal_saves_only_the_folder_and_resources_it_showed() {
    let fixture = Fixture::new();
    let changed = "quip: project resources changed; review them again";

    // Resources edited while it asks are not saved.
    write_project(&fixture.path("work"));
    let (output, shown) = allow_on_terminal(&fixture, &[], || {
        std::fs::write(
            fixture.path("work").join("server.sh"),
            format!("{PROJECT_SERVER}# edited\n"),
        )
        .unwrap();
    });
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(shown.contains(changed), "{shown}");
    assert_eq!(fixture.json(&["trust", "list"])["records"], json!([]));

    // Two folders with the same resources have the same digest. A link
    // given as the folder and pointed at the other one while it asks
    // changes nothing: the folder it showed, and its parent, are saved.
    for name in ["a/proj1", "b/proj2", "c/proj3"] {
        std::fs::create_dir_all(fixture.root.path().join(name)).unwrap();
        write_project(&fixture.path(name));
    }
    let link = fixture.root.path().join("link");
    std::os::unix::fs::symlink(fixture.path("a/proj1"), &link).unwrap();
    let (output, shown) =
        allow_on_terminal(&fixture, &[link.to_str().unwrap(), "--parent"], || {
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(fixture.path("b/proj2"), &link).unwrap();
        });
    assert!(output.status.success(), "{output:?}: {shown}");
    assert!(
        shown.contains(&format!(
            "The parent folder {} will be trusted as well.",
            fixture.text("a")
        )),
        "{shown}"
    );
    assert!(
        shown.contains(&format!(
            "Trust these project resources for {}? [y/N] ",
            fixture.text("a/proj1")
        )),
        "{shown}"
    );
    let allowed: Value = serde_json::from_slice(&output.stdout).unwrap();
    let saved: Vec<&str> = allowed["saved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["path"].as_str().unwrap())
        .collect();
    assert_eq!(saved, [fixture.text("a"), fixture.text("a/proj1")]);

    // When the folder it showed is replaced by a link to another folder,
    // nothing is saved.
    let records = fixture.json(&["trust", "list"])["records"].clone();
    let shown_folder = fixture.text("c/proj3");
    let (output, shown) = allow_on_terminal(&fixture, &[&shown_folder, "--parent"], || {
        std::fs::rename(&shown_folder, fixture.root.path().join("c/old")).unwrap();
        std::os::unix::fs::symlink(fixture.path("b/proj2"), &shown_folder).unwrap();
    });
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(shown.contains(changed), "{shown}");
    assert_eq!(fixture.json(&["trust", "list"])["records"], records);
}

#[test]
fn quip_trust_allow_with_root_saves_only_the_folder_status_printed() {
    let fixture = Fixture::new();
    for name in ["a/proj1", "b/proj2"] {
        std::fs::create_dir_all(fixture.root.path().join(name)).unwrap();
        write_project(&fixture.path(name));
    }
    let link = fixture.root.path().join("link");
    let link_text = link.to_str().unwrap();
    std::os::unix::fs::symlink(fixture.path("a/proj1"), &link).unwrap();
    let status = fixture.json(&["trust", "status", link_text]);
    let root = status["root"].as_str().unwrap().to_owned();
    let digest = status["manifest_digest"].as_str().unwrap().to_owned();
    assert_eq!(root, fixture.text("a/proj1"));

    // The link now names another folder with the same resources, so the
    // digest still matches, but the root does not.
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(fixture.path("b/proj2"), &link).unwrap();
    let other = fixture.text("b/proj2");
    assert_eq!(
        fixture.json(&["trust", "status", link_text])["manifest_digest"],
        digest
    );
    assert_eq!(
        fixture.fails(
            &[
                "trust", "allow", link_text, "--digest", &digest, "--root", &root
            ],
            1
        ),
        format!("quip: the folder resolves to {other}, not {root}; nothing was saved\n")
    );
    assert_eq!(
        fixture.fails(&["trust", "allow", link_text, "--yes", "--root", &root], 1),
        format!("quip: the folder resolves to {other}, not {root}; nothing was saved\n")
    );
    assert_eq!(fixture.json(&["trust", "list"])["records"], json!([]));

    // Pointed back, the folder it names is saved; a trailing slash names
    // the same root.
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(fixture.path("a/proj1"), &link).unwrap();
    let allowed = fixture.json(&[
        "trust",
        "allow",
        link_text,
        "--digest",
        &digest,
        "--root",
        &format!("{root}/"),
    ]);
    assert_eq!(allowed["saved"][0]["path"], root);
    assert_eq!(allowed["manifest_digest"], digest);
    let records = fixture.json(&["trust", "list"])["records"].clone();
    assert_eq!(records.as_array().unwrap().len(), 1, "{records}");
}

#[test]
fn quip_trust_parent_decisions_report_the_folders_that_stop_following_them() {
    let fixture = Fixture::new();
    write_project(&fixture.path("projects/app"));
    let app = fixture.text("projects/app");
    let projects = fixture.text("projects");

    let allowed = fixture.json(&["trust", "allow", &app, "--parent", "--yes"]);
    let saved = allowed["saved"].as_array().unwrap();
    assert_eq!(saved.len(), 2, "{allowed}");
    assert_eq!(saved[0]["path"], projects);
    assert_eq!(saved[0]["decided_by"], "cli");
    assert_eq!(saved[0]["approved_resources"], 0);
    assert_eq!(saved[1]["path"], app);
    assert_eq!(saved[1]["decided_by"], json!({"parent": projects}));
    assert_eq!(saved[1]["approved_resources"], 1);
    let status = fixture.json(&["trust", "status", &app]);
    assert_eq!(status["effective_trusted"], true);
    assert_eq!(
        status["resources"][0]["state"],
        json!({"state": "approved"})
    );

    let revoked = fixture.json(&["trust", "revoke", &app, "--parent"]);
    assert_eq!(revoked["removed"]["path"], projects);
    assert_eq!(revoked["derived_records_stopped"], 1);
    assert_eq!(
        fixture.json(&["trust", "status", &app])["effective_trusted"],
        false
    );

    fixture.json(&["trust", "allow", &app, "--parent", "--yes"]);
    let denied = fixture.json(&["trust", "deny", &app, "--parent"]);
    assert_eq!(denied["saved"][0]["path"], projects);
    assert_eq!(denied["saved"][0]["trusted"], false);
    assert_eq!(denied["derived_records_stopped"], 1);
    let list = fixture.json(&["trust", "list"]);
    let records = list["records"].as_array().unwrap();
    let app_record = records.iter().find(|record| record["path"] == app).unwrap();
    assert_eq!(app_record["applies"], false, "{list}");

    let revoked = fixture.json(&["trust", "revoke", &app, "--parent"]);
    assert_eq!(revoked["removed"]["path"], projects);
    assert_eq!(revoked["derived_records_stopped"], 0);
    assert_eq!(
        fixture.fails(&["trust", "revoke", &app, "--parent"], 7),
        format!("quip: no trust decision is saved for a folder above {app}\n")
    );
    assert!(
        fixture
            .fails(&["trust", "deny", "/", "--parent"], 1)
            .contains("has no parent folder")
    );
}

#[test]
fn quip_trust_revoke_removes_the_decisions_of_folders_that_are_gone() {
    let fixture = Fixture::new();
    // The folders as the test names them, which on macOS lead through the
    // /tmp link, and as the decisions save them.
    let given = |name: &str| fixture.root.path().join(name).to_str().unwrap().to_owned();
    let mut saved = Vec::new();
    for name in ["first", "second", "projects/app"] {
        std::fs::create_dir_all(fixture.root.path().join(name)).unwrap();
        write_project(&fixture.path(name));
        saved.push(fixture.text(name));
    }
    fixture.json(&["trust", "allow", &given("first"), "--yes"]);
    fixture.json(&["trust", "allow", &given("second"), "--yes"]);
    fixture.json(&[
        "trust",
        "allow",
        &given("projects/app"),
        "--parent",
        "--yes",
    ]);
    let projects = fixture.text("projects");
    for name in ["first", "second", "projects"] {
        std::fs::remove_dir_all(fixture.root.path().join(name)).unwrap();
    }

    // By the path given, by the path the list printed, and by a relative
    // path with `..`.
    let revoked = fixture.json(&["trust", "revoke", &given("first")]);
    assert_eq!(revoked["removed"]["path"], saved[0]);
    let revoked = fixture.json(&["trust", "revoke", "../second"]);
    assert_eq!(revoked["removed"]["path"], saved[1]);
    assert_eq!(
        fixture.fails(&["trust", "revoke", &saved[1]], 7),
        format!("quip: no trust decision is saved for {}\n", saved[1])
    );

    // With --parent, the nearest decision above the path given.
    let revoked = fixture.json(&["trust", "revoke", &given("projects/app"), "--parent"]);
    assert_eq!(revoked["removed"]["path"], projects);
    assert_eq!(revoked["derived_records_stopped"], 1);
    let list = fixture.json(&["trust", "list"]);
    let records: Vec<&str> = list["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["path"].as_str().unwrap())
        .collect();
    assert_eq!(records, [saved[2].as_str()]);
    let revoked = fixture.json(&["trust", "revoke", &saved[2]]);
    assert_eq!(revoked["removed"]["path"], saved[2]);

    // Deciding needs the folder.
    let missing = fixture.fails(&["trust", "deny", &given("first")], 7);
    assert!(
        missing.starts_with("quip: cannot open the folder "),
        "{missing}"
    );
}

#[test]
fn quip_trust_resolves_bare_commands_with_the_folders_latest_chat() {
    let fixture = Fixture::new();
    let bare = fixture.root.path().join("bare");
    std::fs::create_dir_all(bare.join(".quip")).unwrap();
    std::fs::write(
        bare.join(".quip/mcp.json"),
        r#"{"mcpServers":{"tool":{"command":"notes-tool"}}}"#,
    )
    .unwrap();
    executable(
        &fixture.root.path().join("chat-bin/notes-tool"),
        "#!/bin/sh\necho chat\n",
    );
    executable(
        &fixture.root.path().join("shell-bin/notes-tool"),
        "#!/bin/sh\necho shell\n",
    );
    let bare = fixture.text("bare");
    let chat_path = format!("{}:{SHELL_PATH}", fixture.text("chat-bin"));
    let shell_path = format!("{}:{SHELL_PATH}", fixture.text("shell-bin"));
    let shell = |arguments: &[&str]| {
        fixture.json_and_stderr(fixture.command().env("PATH", &shell_path).args(arguments))
    };

    let daemon = fixture.daemon(&[]);
    let chat = fixture.chat(Path::new(&bare), &chat_path);
    let evaluated = format!("Evaluated with the environment of chat {chat}.\n");

    // The folder's latest chat resolves `notes-tool` with its own PATH.
    let (status, stderr) = shell(&["trust", "status", &bare]);
    assert_eq!(stderr, evaluated);
    assert_eq!(status["session_id"], chat);
    assert_eq!(status["resources"][0]["state"], json!({"state": "new"}));
    let (allowed, stderr) = shell(&["trust", "allow", &bare, "--yes"]);
    assert_eq!(stderr, evaluated);
    assert_eq!(allowed["saved"][0]["approved_resources"], 1);
    let (status, _) = shell(&["trust", "status", &bare]);
    assert_eq!(
        status["resources"][0]["state"],
        json!({"state": "approved"})
    );

    // This shell's PATH finds another file, which the decision did not
    // approve.
    let warning = format!(
        "mcp/tool: notes-tool is {}/notes-tool, resolved with this shell's PATH; a chat with a different PATH will show it as changed\n",
        fixture.text("shell-bin")
    );
    let (status, stderr) = shell(&["trust", "status", &bare, "--shell-env"]);
    assert_eq!(stderr, warning);
    assert_eq!(status["session_id"], Value::Null);
    assert_eq!(
        status["resources"][0]["state"],
        json!({"state": "changed", "parts": ["executable"]})
    );

    // A named chat is evaluated in its own folder.
    let (status, stderr) = shell(&["trust", "status", "--session", &chat]);
    assert_eq!(stderr, evaluated);
    assert_eq!(status["root"], bare);
    assert_eq!(
        status["resources"][0]["state"],
        json!({"state": "approved"})
    );

    // Without a daemon the shell's environment is the only one.
    drop(daemon);
    let (status, stderr) = shell(&["trust", "status", &bare]);
    assert_eq!(stderr, warning);
    assert_eq!(status["resources"][0]["state"]["state"], "changed");
    let output = fixture
        .command()
        .args(["trust", "status", "--session", &chat])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
}

#[test]
fn quip_trust_refuses_to_change_decisions_from_a_tools_process() {
    let fixture = Fixture::new();
    write_project(&fixture.path("work"));
    let refused = |arguments: &[&str]| {
        let output = fixture
            .command()
            .env("QUIP_TOOL_PROCESS", "1")
            .args(arguments)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{arguments:?}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "quip: project trust is the user's decision; run quip trust from your own terminal\n"
        );
    };
    refused(&["trust", "allow", "--yes"]);
    refused(&["trust", "deny"]);
    refused(&["trust", "revoke"]);
    // Reading is allowed.
    let output = fixture
        .command()
        .env("QUIP_TOOL_PROCESS", "1")
        .args(["trust", "status"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.json(&["trust", "list"])["records"], json!([]));
}

/// Sends `actions` through `quip rpc` and returns the daemon's or the
/// proxy's answers.
fn rpc(
    fixture: &Fixture,
    tool_process: bool,
    actions: Vec<quip_types::ClientAction>,
) -> Vec<quip_types::ServerResponse> {
    use std::io::Write;
    let mut input = Vec::new();
    for action in actions {
        let request = quip_types::ClientRequest {
            version: quip_types::PROTOCOL_VERSION,
            request_id: quip_types::CommandId::new(),
            action,
        };
        input.extend(serde_json::to_vec(&request).unwrap());
        input.push(b'\n');
    }
    let mut command = fixture.command();
    if tool_process {
        command.env("QUIP_TOOL_PROCESS", "1");
    }
    let mut child = command
        .args(["rpc", "--raw-ipc"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

#[test]
fn quip_rpc_from_a_tools_process_refuses_trust_choices_but_reads_trust() {
    use quip_types::{
        ClientAction, ErrorCode, ProjectTrustChoice, ProjectTrustUpdate, ServerResult, SessionId,
    };
    let fixture = Fixture::new();
    write_project(&fixture.path("work"));
    let _daemon = fixture.daemon(&[]);
    let chat: SessionId = fixture
        .chat(&fixture.path("work"), SHELL_PATH)
        .parse()
        .unwrap();
    let status = fixture.json(&["trust", "status"]);
    let choose = || {
        ClientAction::SetProjectTrust(Box::new(ProjectTrustUpdate {
            session_id: chat,
            choice: ProjectTrustChoice::TrustSession,
            root: status["root"].as_str().unwrap().into(),
            expected_manifest_digest: status["manifest_digest"].as_str().unwrap().into(),
        }))
    };
    let read = || ClientAction::GetProjectTrust { session_id: chat };
    let grant = |response: &quip_types::ServerResponse| match &response.result {
        Ok(ServerResult::ProjectTrust(view)) => view.session_grant,
        other => panic!("not a trust view: {other:?}"),
    };

    let answers = rpc(&fixture, true, vec![choose(), read()]);
    assert_eq!(answers.len(), 2);
    let refused = answers[0].result.as_ref().unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert_eq!(
        refused.message,
        "project trust is the user's decision; run quip trust from your own terminal"
    );
    assert_eq!(grant(&answers[1]), None);
    assert_eq!(fixture.json(&["trust", "list"])["grants"], json!([]));

    let answers = rpc(&fixture, false, vec![choose(), read()]);
    assert_eq!(grant(&answers[0]), Some(true));
    assert_eq!(grant(&answers[1]), Some(true));
}

/// A chat-completions endpoint that answers every request with `Noted.`
/// and sends each request's body to the returned receiver.
fn model() -> (String, std::sync::mpsc::Receiver<Value>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            if reader.read_exact(&mut body).is_err() {
                continue;
            }
            if let Ok(body) = serde_json::from_slice(&body)
                && sender.send(body).is_err()
            {
                return;
            }
            let events = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices": [{"index": 0, "delta": {"content": "Noted."}, "finish_reason": "stop"}]})
            );
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
                events.len()
            );
        }
    });
    (url, receiver)
}

/// The tool names a model request offered.
fn offered(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn print_mode_starts_project_resources_with_approve_and_says_why_it_does_not_without_it() {
    const NOTE_TOOL: &str = "mcp__notes__write_note";
    let fixture = Fixture::new();
    write_project(&fixture.path("work"));
    let (endpoint, requests) = model();
    let _daemon = fixture.daemon(&["--endpoint", &endpoint]);
    let print = |flags: &[&str]| {
        let output = fixture
            .command()
            .args(flags)
            .args(["-p", "Take a note."])
            .output()
            .unwrap();
        assert!(output.status.success(), "{flags:?}: {output:?}");
        let request = requests.recv_timeout(Duration::from_secs(30)).unwrap();
        (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
            offered(&request),
        )
    };
    let grants = || fixture.json(&["trust", "list"])["grants"].clone();

    // Nothing decides the folder: its server does not start, stderr says
    // why, and stdout is the answer alone.
    let (stdout, stderr, tools) = print(&[]);
    assert_eq!(stdout, "Noted.\n");
    assert_eq!(
        stderr,
        "Project MCP servers and extensions are ignored because this project is not trusted. Use --approve or quip trust allow.\n"
    );
    assert!(!tools.iter().any(|tool| tool == NOTE_TOOL), "{tools:?}");
    assert_eq!(grants(), json!([]));

    // --approve starts it for this chat alone.
    let (stdout, stderr, tools) = print(&["-a"]);
    assert_eq!((stdout.as_str(), stderr.as_str()), ("Noted.\n", ""));
    assert!(tools.iter().any(|tool| tool == NOTE_TOOL), "{tools:?}");
    let saved = grants();
    assert_eq!(saved.as_array().unwrap().len(), 1, "{saved}");
    assert_eq!(saved[0]["root"], fixture.text("work"));
    assert_eq!(saved[0]["trusted"], true);
    assert_eq!(saved[0]["approved_resources"], 1);
    assert_eq!(saved[0]["archived"], false);
    assert_eq!(fixture.json(&["trust", "list"])["records"], json!([]));
    let approved = saved[0]["session_id"].as_str().unwrap().to_owned();

    // The chat's server shows in the status of every server of its name.
    let status = fixture.json(&["mcp", "status", "notes"]);
    let rows = status.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{status}");
    assert_eq!(rows[0]["source"], "project");
    assert_eq!(rows[0]["project_root"], fixture.text("work"));

    // `-na` is --no-approve, which decides without a notice.
    let (stdout, stderr, tools) = print(&["-na"]);
    assert_eq!((stdout.as_str(), stderr.as_str()), ("Noted.\n", ""));
    assert!(!tools.iter().any(|tool| tool == NOTE_TOOL), "{tools:?}");
    let saved = grants();
    let refused: Vec<_> = saved
        .as_array()
        .unwrap()
        .iter()
        .filter(|grant| grant["trusted"] == false)
        .collect();
    assert_eq!(refused.len(), 1, "{saved}");
    assert_eq!(refused[0]["approved_resources"], 0);

    // A trusted folder whose server changed says so.
    fixture.json(&["trust", "allow", "--yes"]);
    std::fs::write(
        fixture.path("work").join("server.sh"),
        format!("{PROJECT_SERVER}# edited\n"),
    )
    .unwrap();
    let (stdout, stderr, tools) = print(&[]);
    assert_eq!(stdout, "Noted.\n");
    assert_eq!(
        stderr,
        "Project resources changed since they were trusted; new or changed MCP servers and extensions are ignored. Run quip trust status.\n"
    );
    assert!(!tools.iter().any(|tool| tool == NOTE_TOOL), "{tools:?}");

    // A chat's own decision can be removed.
    let removed = fixture.json(&["trust", "revoke", "--session", &approved]);
    assert_eq!(removed["removed"]["session_id"], approved);
    assert_eq!(grants().as_array().unwrap().len(), 1);
}

#[test]
fn print_mode_saves_no_chat_decision_that_would_change_nothing() {
    let fixture = Fixture::new();
    let (endpoint, requests) = model();
    let _daemon = fixture.daemon(&["--endpoint", &endpoint]);
    let print = |flags: &[&str]| {
        let output = fixture
            .command()
            .args(flags)
            .args(["-p", "Take a note."])
            .output()
            .unwrap();
        assert!(output.status.success(), "{flags:?}: {output:?}");
        assert_eq!(output.stdout, b"Noted.\n", "{flags:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{flags:?}: {output:?}");
        requests.recv_timeout(Duration::from_secs(30)).unwrap();
    };
    let store = fixture.state().join("trust/projects.json");

    // A folder without project resources: each run opens a chat, and no
    // flag saves a decision for it, however often it runs.
    for flags in [&["-na"][..], &["--no-approve"], &["-a"], &["-na"]] {
        print(flags);
    }
    assert!(!store.exists());
    assert_eq!(fixture.json(&["trust", "list"])["grants"], json!([]));

    // A folder saved as not trusted: --no-approve adds nothing to it.
    write_project(&fixture.path("work"));
    fixture.json(&["trust", "deny"]);
    let saved = std::fs::read(&store).unwrap();
    print(&["-na"]);
    print(&["-na"]);
    assert_eq!(std::fs::read(&store).unwrap(), saved);
}

#[test]
fn an_unusable_store_stops_list_and_every_save_with_the_advice_to_move_it_aside() {
    let fixture = Fixture::new();
    write_project(&fixture.path("work"));
    fixture.json(&["trust", "deny"]);
    let store = fixture.path("state/trust/projects.json");
    std::fs::write(&store, "not a store").unwrap();
    let advice = format!(
        "quip: trust store is invalid; move it aside: {}",
        store.display()
    );
    for arguments in [
        &["trust", "list"][..],
        &["trust", "allow", "--yes"],
        &["trust", "deny"],
        &["trust", "revoke"],
    ] {
        let stderr = fixture.fails(arguments, 3);
        assert!(stderr.starts_with(&advice), "{arguments:?}: {stderr}");
    }
    // Status still scans, and names the problem.
    let status = fixture.json(&["trust", "status"]);
    assert!(
        status["store_problem"]
            .as_str()
            .unwrap()
            .starts_with(&store.display().to_string()),
        "{status}"
    );
}

/// Plants a trust store in `state` that is `slack` bytes short of its
/// budget: untrusted decisions of the chats `grants`, the first the oldest,
/// for a folder with no decision, and explicit decisions for folders under
/// `/filler`.
fn plant_full_store(state: &Path, grants: &[SessionId], slack: usize) {
    use quip_runtime::trust::{
        ApprovedEntry, ApprovedManifest, DecidedBy, Grant, MAX_STORE_BYTES, Record, ResourceKind,
        STORE_VERSION, StoreFile,
    };
    let budget = MAX_STORE_BYTES - slack;
    // A revision with as many digits as the current time in microseconds,
    // which the next write takes.
    let revision = 1_700_000_000_000_000;
    let mut file = StoreFile {
        version: STORE_VERSION,
        revision,
        ..StoreFile::default()
    };
    for (index, id) in grants.iter().enumerate() {
        let grant = Grant {
            root: "/elsewhere".into(),
            trusted: false,
            revision,
            decided_at_ms: 1,
            last_used_ms: 1 + index as u64,
            approved: None,
        };
        file.sessions.insert(*id, grant);
    }
    let digest = |seed: usize| format!("sha256:{seed:064x}");
    let large = Record {
        trusted: true,
        revision,
        decided_at_ms: 1,
        decided_by: DecidedBy::Cli,
        approved: Some(ApprovedManifest {
            manifest_digest: digest(0),
            entries: (0..64)
                .map(|index| {
                    let entry = ApprovedEntry {
                        entry_digest: digest(index),
                        definition: digest(index),
                        executable: Some(digest(index)),
                        referenced: digest(index),
                        kind: ResourceKind::McpStdio,
                        summary: "s".repeat(128),
                    };
                    (format!("mcp/server-{index:02}"), entry)
                })
                .collect(),
        }),
    };
    let small = Record {
        trusted: false,
        approved: None,
        ..large.clone()
    };
    let size = |file: &StoreFile| serde_json::to_vec(file).unwrap().len();
    // Large records, then small ones, each counted a byte above what the
    // file spends on it, then one whose path takes the rest.
    for (name, record, room) in [("large", &large, 64 * 1024), ("small", &small, 2048)] {
        let each = serde_json::to_vec(&(format!("/filler/{name}-0000"), record))
            .unwrap()
            .len();
        let count = budget.saturating_sub(size(&file) + room) / each;
        for index in 0..count {
            file.records
                .insert(format!("/filler/{name}-{index:04}"), record.clone());
        }
    }
    let pad = |length: usize| format!("/filler/pad-{}", "x".repeat(length));
    file.records.insert(pad(1), small.clone());
    let short = budget - size(&file);
    file.records.remove(&pad(1));
    file.records.insert(pad(1 + short), small);
    let bytes = serde_json::to_vec(&file).unwrap();
    assert_eq!(bytes.len(), budget);
    let directory = state.join("trust");
    std::fs::create_dir_all(&directory).unwrap();
    for private in [state, &directory] {
        std::fs::set_permissions(private, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = directory.join("projects.json");
    std::fs::write(&path, &bytes).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn quip_trust_keeps_chat_decisions_in_a_full_store_while_default_project_trust_is_always() {
    use quip_runtime::{Settings, SettingsStore};
    let fixture = Fixture::new();
    write_project(&fixture.path("work"));
    let grants: Vec<SessionId> = (0..8).map(|_| SessionId::new()).collect();
    plant_full_store(&fixture.state(), &grants, 64);
    let store = fixture.state().join("trust/projects.json");
    let planted = std::fs::read(&store).unwrap();
    let config = fixture.root.path().join("config");
    SettingsStore::open(&config)
        .unwrap()
        .initialize(Settings {
            default_project_trust: DefaultProjectTrust::Always,
            ..Settings::default()
        })
        .unwrap();
    let saves = [&["trust", "deny"][..], &["trust", "allow", "--yes"]];
    let full = "quip: trust store is full; remove decisions with quip trust revoke (see quip trust list)\n";

    // Each decision needs room that only the chats' decisions could give,
    // and under "always" a chat that lost its decision would start the
    // resources it refused.
    for arguments in saves {
        let stderr = fixture.fails(arguments, 3);
        assert!(stderr.ends_with(full), "{arguments:?}: {stderr}");
    }
    // So too while the settings file cannot be read, since a daemon may
    // still apply the "always" it last read.
    let settings = config.join("settings.toml");
    std::fs::write(&settings, "[unclosed").unwrap();
    for arguments in saves {
        let stderr = fixture.fails(arguments, 3);
        assert!(stderr.ends_with(full), "{arguments:?}: {stderr}");
    }
    assert_eq!(std::fs::read(&store).unwrap(), planted);

    // Without a settings file the policy is "ask", and the oldest chat
    // decisions make room.
    std::fs::remove_file(&settings).unwrap();
    let chats = || {
        fixture.json(&["trust", "list"])["grants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|grant| grant["session_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let denied = fixture.json(&["trust", "deny"]);
    assert_eq!(denied["saved"][0]["trusted"], false);
    let left = chats();
    assert!(!left.contains(&grants[0].to_string()), "{left:?}");
    assert!(left.contains(&grants[7].to_string()), "{left:?}");
    let allowed = fixture.json(&["trust", "allow", "--yes"]);
    assert_eq!(allowed["saved"][0]["trusted"], true);
    let after = chats();
    assert!(after.len() < left.len(), "{after:?}");
    assert!(after.contains(&grants[7].to_string()), "{after:?}");
}
