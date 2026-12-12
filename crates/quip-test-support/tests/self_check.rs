//! Self-tests for quip-test-support. Building this target also makes Cargo
//! build the package's binaries.

#[path = "self_check/bounded.rs"]
mod bounded;
#[path = "self_check/canary.rs"]
mod canary;
#[path = "self_check/dirs.rs"]
mod dirs;
#[path = "self_check/extension.rs"]
mod extension;
#[path = "self_check/fault.rs"]
mod fault;
#[path = "self_check/http.rs"]
mod http;
#[path = "self_check/manifest.rs"]
mod manifest;
#[path = "self_check/mcp.rs"]
mod mcp;
#[path = "self_check/oracle.rs"]
mod oracle;
#[path = "self_check/process.rs"]
mod process;
#[path = "self_check/provider.rs"]
mod provider;
#[cfg(feature = "pty")]
#[path = "self_check/pty.rs"]
mod pty;

use quip_test_support::process::ChildGuard;
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    time::Duration,
};

/// The POSIX shells on this system that a generated fake must work with:
/// `/bin/sh`, and `/bin/dash` (Linux's `/bin/sh`) where it exists.
fn shells() -> Vec<&'static str> {
    let mut shells = vec!["/bin/sh"];
    if Path::new("/bin/dash").exists()
        && std::fs::canonicalize("/bin/sh").ok() != std::fs::canonicalize("/bin/dash").ok()
    {
        shells.push("/bin/dash");
    }
    shells
}

/// A generated fake on pipes, its output read line by line on a thread.
struct Peer {
    guard: ChildGuard,
    stdin: Option<ChildStdin>,
    lines: Receiver<Vec<u8>>,
}

impl Peer {
    /// Runs `command`'s arguments with `shell`, in `cwd`, with only
    /// `environment`.
    fn spawn(
        shell: &str,
        command: (PathBuf, Vec<String>),
        cwd: &Path,
        environment: &[(&str, &str)],
    ) -> Self {
        let (executable, args) = command;
        assert_eq!(executable, Path::new(quip_test_support::script::SHELL));
        let mut process = Command::new(shell);
        process
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(environment.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut guard = ChildGuard::spawn(&mut process).expect("start the fake");
        let stdin = guard.stdin();
        let stdout = guard.stdout().expect("the fake's output");
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if sender.send(line).is_err() => break,
                    Ok(_) => {}
                }
            }
        });
        Self {
            guard,
            stdin,
            lines,
        }
    }

    fn pid(&self) -> u32 {
        self.guard.id()
    }

    /// Writes one line.
    fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("input is open");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    /// The next output line, with its terminator if it had one.
    fn line(&self) -> Vec<u8> {
        self.lines
            .recv_timeout(Duration::from_secs(5))
            .expect("a line from the fake")
    }

    /// The next output line as JSON.
    fn json(&self) -> serde_json::Value {
        let line = self.line();
        assert_eq!(line.last(), Some(&b'\n'), "an unterminated line");
        serde_json::from_slice(&line).unwrap_or_else(|error| {
            panic!(
                "the fake wrote invalid JSON ({error}): {}",
                String::from_utf8_lossy(&line)
            )
        })
    }

    /// Whether the fake wrote nothing for `period`.
    fn quiet_for(&self, period: Duration) -> bool {
        matches!(
            self.lines.recv_timeout(period),
            Err(RecvTimeoutError::Timeout)
        )
    }

    /// Whether the fake's output ended without another line.
    fn ended(&self) -> bool {
        matches!(
            self.lines.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        )
    }

    /// Whether the fake is still running.
    fn running(&mut self) -> bool {
        self.guard.try_wait().unwrap().is_none()
    }

    /// Waits for the fake to exit by itself.
    fn wait(&mut self) -> ExitStatus {
        self.guard.wait_within(Duration::from_secs(5))
    }

    /// Closes the fake's input and waits for it to exit.
    fn close(mut self) -> ExitStatus {
        drop(self.stdin.take());
        self.wait()
    }
}

/// The panic message of a task that panicked.
fn panic_message(error: tokio::task::JoinError) -> String {
    let payload = error.into_panic();
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
        })
        .unwrap_or_default()
}
