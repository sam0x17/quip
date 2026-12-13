use super::{ProvisionError, check_cancelled};
use quip_models::download::DownloadCancellation;
use rustix::{
    io::Errno,
    process::{Pid, Signal, kill_process_group},
};
use std::{io, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

const PROCESS_LIMIT: Duration = Duration::from_secs(300);
const OUTPUT_LIMIT: usize = 128 * 1024;

pub(super) async fn run(
    mut command: Command,
    step: &'static str,
    cancellation: &DownloadCancellation,
) -> Result<Vec<u8>, ProvisionError> {
    check_cancelled(cancellation)?;
    let mut child = quip_types::spawning::exclusive(|| {
        command
            .process_group(0)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    })?;
    let mut group = ProcessGroup(child.id().and_then(|pid| Pid::from_raw(pid as i32)));
    let stdout = child.stdout.take().expect("piped installer stdout");
    let stderr = child.stderr.take().expect("piped installer stderr");
    let operation = tokio::time::timeout(PROCESS_LIMIT, async {
        let (stdout, stderr) = tokio::try_join!(read(stdout, step), read(stderr, step))?;
        // Keep the leader unreaped while collecting output. On cancellation we
        // can send a signal to the owned group without racing PID reuse.
        Ok::<_, ProvisionError>((child.wait().await?, stdout, stderr))
    });
    let result = tokio::select! {
        biased;
        result = operation => result.unwrap_or(Err(ProvisionError::Timeout(step))),
        _ = cancellation.cancelled() => Err(ProvisionError::Cancelled),
    };
    if result.is_err() {
        group.kill()?;
        child.wait().await?;
    }
    group.0 = None;
    let (status, stdout, stderr) = result?;
    if !status.success() {
        let diagnostic = String::from_utf8_lossy(&stderr)
            .trim()
            .chars()
            .filter(|character| !character.is_control() || *character == '\n')
            .take(2048)
            .collect();
        return Err(ProvisionError::Installer {
            step,
            status,
            diagnostic,
        });
    }
    Ok(stdout)
}

async fn read(
    mut stream: impl AsyncRead + Unpin,
    step: &'static str,
) -> Result<Vec<u8>, ProvisionError> {
    let mut bytes = Vec::new();
    (&mut stream)
        .take(OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > OUTPUT_LIMIT {
        return Err(ProvisionError::OutputLimit(step));
    }
    Ok(bytes)
}

struct ProcessGroup(Option<Pid>);

impl ProcessGroup {
    fn kill(&self) -> io::Result<()> {
        if let Some(pid) = self.0
            && let Err(error) = kill_process_group(pid, Signal::KILL)
            && error != Errno::SRCH
        {
            return Err(io::Error::from(error));
        }
        Ok(())
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}
