//! Interactive Antigravity handoff against a scripted ACP peer. The only
//! executable on PATH is the fixture. No daemon, account or network needed.

#[path = "support/pty.rs"]
mod pty;

use rustix::process::{Pid, Signal, kill_process};
use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
use serde_json::{Value, json};
use std::{
    fs,
    os::fd::OwnedFd,
    path::PathBuf,
    process::{Child, Command},
    time::{Duration, Instant},
};

const START: &str = "Start session? [y/N] ";
const PROMPT: &str = "Prompt> ";
const SEND: &str = "Send prompt? [y/N] ";
const PERMISSION: &str = "Permission> ";

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir_in("/tmp").unwrap());
        fs::create_dir(fixture.path("project")).unwrap();
        fs::create_dir(fixture.path("bin")).unwrap();
        // Write in a separate process so no concurrent test inherits a
        // writable descriptor for the executable during fork.
        assert!(
            Command::new("/bin/sh")
                .env_clear()
                .args(["-c", r#"umask 077; printf '%s' "$1" > "$2""#, "sh"])
                .arg(include_str!("antigravity_chat/agy"))
                .arg(fixture.path("bin/agy"))
                .status()
                .unwrap()
                .success()
        );
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(fixture.path("bin/agy"), fs::Permissions::from_mode(0o700)).unwrap();
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().canonicalize().unwrap().join(name)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_clear()
            .env("HOME", self.path(""))
            .env("PATH", self.path("bin"))
            .env("TEST_TOKEN", "synthetic-private-value")
            .current_dir(self.path(""))
            .arg("--state-dir")
            .arg(self.path("state"))
            .arg("--config-dir")
            .arg(self.path("config"))
            .args(["session", "external", "antigravity", "--cwd", "project"]);
        command
    }

    fn requests(&self) -> Vec<Value> {
        fs::read_to_string(self.path("requests"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn open(&self) -> Dialog {
        let (controller, terminal) = pty::terminal();
        // Cooked input, but suppress terminal echo so it cannot satisfy
        // assertions about the prompt shown for review.
        let mut modes = tcgetattr(&terminal).unwrap();
        modes
            .local_modes
            .insert(LocalModes::ICANON | LocalModes::ISIG);
        modes.local_modes.remove(LocalModes::ECHO);
        tcsetattr(&terminal, OptionalActions::Now, &modes).unwrap();
        let child = self
            .command()
            .stdin(terminal.try_clone().unwrap())
            .stdout(terminal.try_clone().unwrap())
            .stderr(terminal.try_clone().unwrap())
            .spawn()
            .unwrap();
        let mut dialog = Dialog {
            child,
            controller,
            _terminal: terminal,
            output: Vec::new(),
        };
        assert!(dialog.until(START).contains("project"));
        assert!(!self.path("cwd").exists());
        dialog
    }
}

struct Dialog {
    child: Child,
    controller: OwnedFd,
    // Keep the slave open until the last drain on macOS.
    _terminal: OwnedFd,
    output: Vec<u8>,
}

impl Drop for Dialog {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Dialog {
    fn line(&self, answer: &str) {
        let line = format!("{answer}\n");
        assert_eq!(
            rustix::io::write(&self.controller, line.as_bytes()).unwrap(),
            line.len()
        );
    }

    fn until(&mut self, marker: &str) -> String {
        let start = self.output.len();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            self.output.extend(pty::drain(&self.controller));
            let text = String::from_utf8_lossy(&self.output[start..]);
            if text.contains(marker) {
                return text.into_owned();
            }
            assert!(
                self.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "missing {marker:?} in {text:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish(mut self, expected: i32) -> String {
        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            self.output.extend(pty::drain(&self.controller));
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "terminal did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        self.output.extend(pty::drain(&self.controller));
        let text = String::from_utf8_lossy(&self.output);
        assert_eq!(status.code(), Some(expected), "{text}");
        for hidden in ["wire-session", "hidden-", "synthetic-", "private-value"] {
            assert!(!text.contains(hidden), "exposed {hidden}");
        }
        text.into_owned()
    }
}

#[test]
fn piped_input_and_default_no_never_launch_the_client() {
    let fixture = Fixture::new();
    assert_eq!(fixture.command().output().unwrap().status.code(), Some(6));
    let dialog = fixture.open();
    dialog.line("");
    dialog.finish(0);
    assert!(!fixture.path("cwd").exists());
    assert!(!fixture.path("config/antigravity-sessions").exists());
}

#[test]
fn one_reviewed_prompt_uses_the_selected_model_and_permission() {
    let fixture = Fixture::new();
    let mut dialog = fixture.open();
    dialog.line("yes");
    dialog.until(PROMPT);
    let project = fixture.path("project");
    assert_eq!(
        fs::read_to_string(fixture.path("cwd")).unwrap().trim_end(),
        project.to_str().unwrap()
    );
    assert!(!fixture.path("state").exists());
    let entries = fs::read_dir(fixture.path("config/antigravity-sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(entries.len(), 1);
    let receipt: Value = serde_json::from_slice(&fs::read(&entries[0]).unwrap()).unwrap();
    assert_eq!(receipt["session_id"], "wire-session");
    assert_eq!(receipt["workspace"], json!(project));

    dialog.line("/settings");
    let menu = dialog.until("Choice> ");
    assert!(menu.contains("Standard") && menu.contains("Deluxe"));
    dialog.line("2");
    dialog.until(PROMPT);
    dialog.line("Discard me");
    dialog.until(SEND);
    dialog.line("n");
    dialog.until(PROMPT);
    dialog.line("Review files");
    let review = dialog.until(SEND);
    assert!(review.contains("Deluxe") && review.contains("Review files"));
    dialog.line("y");
    let approval = dialog.until(PERMISSION);
    assert!(
        approval.contains("Starting review.")
            && approval.contains("Inspect files")
            && approval.contains("Allow once")
            && approval.contains("Reject once")
            && approval.contains("Proceed")
            && approval.contains("Skip")
    );
    dialog.line("2");
    let response = dialog.until(PROMPT);
    assert!(response.contains("Reviewed.") && response.contains("redacted"));
    dialog.line("/quit");
    assert_eq!(dialog.finish(0).matches("Starting review.").count(), 1);
    assert!(fixture.path("closed").exists());

    let calls = fixture.requests();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[0]["method"], "initialize");
    assert_eq!(calls[0]["params"]["clientCapabilities"], json!({}));
    assert_eq!(calls[1]["method"], "session/new");
    assert_eq!(calls[1]["params"], json!({"cwd":project,"mcpServers":[]}));
    assert_eq!(calls[2]["method"], "session/set_config_option");
    assert_eq!(
        calls[2]["params"],
        json!({"sessionId":"wire-session","configId":"backend","value":"two"})
    );
    assert_eq!(calls[3]["method"], "session/prompt");
    assert_eq!(
        calls[3]["params"],
        json!({"sessionId":"wire-session","prompt":[{"type":"text","text":"Review files"}]})
    );
    assert_eq!(
        calls[4],
        json!({"jsonrpc":"2.0","id":"review","result":{"outcome":{"outcome":"selected","optionId":"deny"}}})
    );
}

#[test]
fn interrupt_during_permission_cancels_without_another_keystroke() {
    let fixture = Fixture::new();
    let mut dialog = fixture.open();
    dialog.line("y");
    dialog.until(PROMPT);
    dialog.line("A pending turn");
    dialog.until(SEND);
    dialog.line("yes");
    dialog.until(PERMISSION);
    kill_process(
        Pid::from_raw(dialog.child.id() as i32).unwrap(),
        Signal::INT,
    )
    .unwrap();
    dialog.finish(130);
    let calls = fixture.requests();
    assert_eq!(calls.len(), 5);
    assert_eq!(
        calls[3],
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"wire-session"}})
    );
    assert_eq!(
        calls[4],
        json!({"jsonrpc":"2.0","id":"review","result":{"outcome":{"outcome":"cancelled"}}})
    );
}

#[test]
fn a_paste_cannot_confirm_its_own_prompt_or_grant_permission() {
    let fixture = Fixture::new();
    let mut dialog = fixture.open();
    dialog.line("yes");
    dialog.until(PROMPT);
    dialog.line("Check files\nyes\n1");
    dialog.until(SEND);
    dialog.line("n");
    dialog.until(PROMPT);
    dialog.line("/quit");
    dialog.finish(0);
    assert_eq!(fixture.requests().len(), 2);
}

#[test]
fn an_unwritable_receipt_prevents_the_first_prompt() {
    let fixture = Fixture::new();
    let dialog = fixture.open();
    fs::write(fixture.path("config"), "unchanged").unwrap();
    dialog.line("yes");
    let text = dialog.finish(3);
    assert!(text.contains("No prompt sent"));
    assert!(!text.contains(PROMPT));
    assert_eq!(fixture.requests().len(), 2);
    assert_eq!(
        fs::read_to_string(fixture.path("config")).unwrap(),
        "unchanged"
    );
}

#[test]
fn end_of_input_preserves_the_actual_turn_outcome_even_after_cancel() {
    for (marker, expected) in [
        ("completed", "finished before cancellation"),
        ("lost", "did not confirm"),
    ] {
        let fixture = Fixture::new();
        fs::write(fixture.path(marker), "").unwrap();
        let mut dialog = fixture.open();
        dialog.line("yes");
        dialog.until(PROMPT);
        dialog.line("Check files");
        dialog.until(SEND);
        dialog.line("yes");
        dialog.until(PERMISSION);
        let eof = tcgetattr(&dialog._terminal).unwrap().special_codes
            [rustix::termios::SpecialCodeIndex::VEOF];
        assert_eq!(rustix::io::write(&dialog.controller, &[eof]).unwrap(), 1);
        let text = dialog.finish(1);
        assert!(text.contains(expected), "{text}");
        assert_eq!(fixture.requests().len(), 5);
    }
}

#[test]
fn sign_in_failure_suggests_the_native_command_and_hides_diagnostics() {
    let fixture = Fixture::new();
    fs::write(fixture.path("login-needed"), "").unwrap();
    let dialog = fixture.open();
    dialog.line("y");
    assert!(dialog.finish(3).contains("agy login"));
    assert_eq!(fixture.requests().len(), 2);
}
