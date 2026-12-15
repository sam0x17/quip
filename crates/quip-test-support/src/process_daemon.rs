//! A foreground daemon launched by the actual CLI in a private home.
//! No service manager, inherited settings, or dependency on the daemon crate.
use crate::{
    bounded::{DEFAULT, bounded},
    dirs::RuntimeDirs,
    fault::FaultPlan,
    process::{self, ChildGuard},
};
use quip_types::{
    ClientAction, ClientRequest, CommandId, PROTOCOL_VERSION, ServerResponse, ServerResult,
};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::ErrorKind,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::sleep,
};

/// Keeps the private root alive through shutdown. Logs from each boot have
/// distinct paths so the next start cannot erase the crash evidence.
pub struct ProcessDaemon<'a> {
    dirs: &'a RuntimeDirs,
    child: ChildGuard,
    logs: [PathBuf; 2],
}

impl<'a> ProcessDaemon<'a> {
    /// Starts a new instance in the supplied directories. Use the same
    /// directories after a crash to restart with a fresh environment.
    pub fn spawn(
        exe: &Path,
        dirs: &'a RuntimeDirs,
        ambient: &[(OsString, OsString)],
        args: &[&str],
        faults: Option<&FaultPlan>,
    ) -> Self {
        Self::spawn_with_logs(exe, dirs, dirs, ambient, args, faults)
    }

    /// Put this boot's diagnostics in a separate private home so they
    /// survive filling the filesystem that holds the daemon's journal.
    pub fn spawn_with_logs(
        exe: &Path,
        dirs: &'a RuntimeDirs,
        diagnostics: &'a RuntimeDirs,
        ambient: &[(OsString, OsString)],
        args: &[&str],
        faults: Option<&FaultPlan>,
    ) -> Self {
        let mut command = private_command(exe, dirs);
        command
            .envs(ambient.iter().cloned())
            .args(["daemon", "run"])
            .args(args);
        if let Some(plan) = faults {
            let version = private_command(exe, dirs)
                .arg("--version")
                .output()
                .unwrap();
            assert!(
                version.status.success() && version.stdout.ends_with(b" (fault-injection)\n"),
                "daemon fault plan requires a test build"
            );
            command.envs(plan.to_env());
        }
        let id = CommandId::new();
        let logs =
            ["stdout", "stderr"].map(|kind| diagnostics.path().join(format!("daemon-{id}.{kind}")));
        let child = ChildGuard::spawn(
            command
                .stdout(File::create_new(&logs[0]).unwrap())
                .stderr(File::create_new(&logs[1]).unwrap()),
        )
        .unwrap();
        Self { dirs, child, logs }
    }

    /// Return the PID that must answer the readiness handshake.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Return the logs of this boot in stdout, stderr order.
    pub fn logs(&self) -> &[PathBuf; 2] {
        &self.logs
    }

    /// Report whether the launched process has exited.
    pub fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().unwrap()
    }

    /// Require the daemon on the socket to be this process, including
    /// when the preceding owner left a stale socket behind.
    pub async fn ready(&mut self) {
        if let Err(exit) = self.ready_or_exit().await {
            panic!(
                "daemon exited ({exit}) before readiness: {}",
                fs::read_to_string(&self.logs[1]).unwrap()
            );
        }
    }

    /// Run the same identity check as [Self::ready], allowing a test to
    /// inspect a startup failure without treating a timeout as an exit.
    pub async fn ready_or_exit(&mut self) -> Result<(), ExitStatus> {
        bounded(async {
            let socket = self.dirs.state.join("daemon.sock");
            let mut stream = loop {
                if let Some(exit) = self.try_wait() {
                    return Err(exit);
                }
                match UnixStream::connect(&socket).await {
                    Ok(stream) => break BufReader::new(stream),
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) =>
                    {
                        sleep(Duration::from_millis(10)).await
                    }
                    Err(error) => panic!("daemon socket: {error}"),
                }
            };
            let request = ClientRequest {
                version: PROTOCOL_VERSION,
                request_id: CommandId::new(),
                action: ClientAction::Status,
            };
            let mut frame = serde_json::to_vec(&request).unwrap();
            frame.push(b'\n');
            stream.get_mut().write_all(&frame).await.unwrap();
            frame.clear();
            stream.read_until(b'\n', &mut frame).await.unwrap();
            let reply: ServerResponse = serde_json::from_slice(&frame).unwrap();
            assert_eq!(reply.version, PROTOCOL_VERSION);
            assert_eq!(reply.request_id, request.request_id);
            let ServerResult::Status { daemon_pid, .. } = reply.result.unwrap() else {
                panic!("expected status")
            };
            assert_eq!(daemon_pid, self.id());
            Ok(())
        })
        .await
    }

    /// Kill only the daemon, leaving child survival to the real daemon's
    /// supervision mechanisms. An already-dead daemon is a test failure.
    pub fn sigkill(&mut self) {
        assert!(self.try_wait().is_none());
        process::sigkill(self.id());
        assert_eq!(self.child.wait_within(DEFAULT).signal(), Some(9));
        assert!(
            !fs::read_to_string(&self.logs[1])
                .unwrap()
                .contains("panicked at")
        );
    }
}

/// A CLI command rooted in private directories with no inherited environment.
pub fn private_command(exe: &Path, dirs: &RuntimeDirs) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env_clear()
        .env("HOME", dirs.path())
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", "/bin/sh")
        .current_dir(&dirs.cwd)
        .arg("--state-dir")
        .arg(&dirs.state)
        .arg("--config-dir")
        .arg(&dirs.config)
        .stdin(Stdio::null());
    cmd
}
