//! Bounded runs of host tools at fixed paths.

use std::{
    ffi::OsStr,
    io::{self, Read},
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// How long a host tool may run before Quip kills it.
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(2);
/// The most output Quip accepts from a host tool. An `nvidia-smi` row of a
/// compute process takes about 60 bytes, so this holds over 15,000 of them.
pub const TOOL_OUTPUT_LIMIT: usize = 1 << 20;
/// How long a tool that exited before the deadline gets to close its output.
const OUTPUT_GRACE: Duration = Duration::from_millis(100);

/// Run `executable` with `args`, no input, discarded errors and an
/// environment cleared down to `LANG=C`, so neither `PATH` nor a locale can
/// change what runs or what it prints. Returns its output, which is read
/// while the tool runs, so output larger than a pipe holds never stalls it.
/// Fails when it cannot start (`NotFound` when it is absent), exits
/// unsuccessfully, prints more than [`TOOL_OUTPUT_LIMIT`] bytes
/// (`InvalidData`) or other than UTF-8, or has not exited and closed its
/// output within [`TOOL_TIMEOUT`] (`TimedOut`), which kills it.
pub(crate) fn run<S: AsRef<OsStr>>(executable: &Path, args: &[S]) -> io::Result<String> {
    run_within(executable, args, TOOL_TIMEOUT)
}

/// [`run`] with `limit` in place of [`TOOL_TIMEOUT`].
pub(crate) fn run_within<S: AsRef<OsStr>>(
    executable: &Path,
    args: &[S],
    limit: Duration,
) -> io::Result<String> {
    let mut child = quip_types::spawning::exclusive(|| {
        Command::new(executable)
            .env_clear()
            .env("LANG", "C")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
    })?;
    let deadline = Instant::now() + limit;
    let timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "{} did not finish within {} seconds",
                executable.display(),
                limit.as_secs()
            ),
        )
    };
    let (sender, receiver) = mpsc::channel();
    let reader = child.stdout.take().map(|stdout| {
        thread::Builder::new()
            .name("quip-tool-output".into())
            .spawn(move || {
                let _ = sender.send(read_limited(stdout));
            })
    });
    if let Some(Err(error)) = reader {
        stop(&mut child);
        return Err(error);
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                stop(&mut child);
                return Err(timed_out());
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                stop(&mut child);
                return Err(error);
            }
        }
    };
    if !status.success() {
        return Err(io::Error::other(format!(
            "{} exited with {status}",
            executable.display()
        )));
    }
    // A process the tool started can still hold its output open.
    let wait = deadline
        .saturating_duration_since(Instant::now())
        .max(OUTPUT_GRACE);
    let output = receiver.recv_timeout(wait).map_err(|_| timed_out())??;
    let output = output.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} printed more than {} MiB",
                executable.display(),
                TOOL_OUTPUT_LIMIT >> 20
            ),
        )
    })?;
    String::from_utf8(output).map_err(io::Error::other)
}

/// The tool's output, or `None` when it printed more than
/// [`TOOL_OUTPUT_LIMIT`] bytes. The rest is still read and discarded so the
/// tool can finish.
fn read_limited(mut stdout: ChildStdout) -> io::Result<Option<Vec<u8>>> {
    let mut output = Vec::new();
    let limit = u64::try_from(TOOL_OUTPUT_LIMIT).unwrap_or(u64::MAX);
    (&mut stdout)
        .take(limit.saturating_add(1))
        .read_to_end(&mut output)?;
    if output.len() > TOOL_OUTPUT_LIMIT {
        io::copy(&mut stdout, &mut io::sink())?;
        return Ok(None);
    }
    Ok(Some(output))
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{TOOL_OUTPUT_LIMIT, TOOL_TIMEOUT, run};
    use std::{
        io,
        path::{Path, PathBuf},
        time::Instant,
    };

    /// An executable `#!/bin/sh` script at `directory/name` with `body`.
    pub fn script(directory: &Path, name: &str, body: &str) -> PathBuf {
        let path = directory.join(name);
        crate::test_support::write_executable(&path, &format!("#!/bin/sh\n{body}"));
        path
    }

    /// Run `query` again while another test's fork still holds the freshly
    /// written script open for writing.
    pub fn retry_busy<T>(mut query: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        let mut attempts = 0;
        loop {
            match query() {
                Err(error)
                    if error.kind() == io::ErrorKind::ExecutableFileBusy && attempts < 50 =>
                {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => return result,
            }
        }
    }

    /// A script body that prints `rows` lines of 1,000 bytes with shell
    /// builtins, because the tool runs without `PATH`.
    fn rows_of_1000_bytes(rows: usize) -> String {
        format!("i=0\nwhile [ $i -lt {rows} ]; do printf '%0999d\\n' 0; i=$((i+1)); done\n")
    }

    fn run_script(path: &Path) -> io::Result<String> {
        retry_busy(|| run::<&str>(path, &[]))
    }

    #[test]
    fn output_larger_than_a_pipe_holds_is_read_while_the_tool_runs() {
        let root = tempfile::tempdir().unwrap();
        // 100,000 bytes, beyond the 64 KiB a Linux pipe holds.
        let busy = script(root.path(), "busy", &rows_of_1000_bytes(100));
        let started = Instant::now();
        let output = run_script(&busy).unwrap();
        assert!(started.elapsed() < TOOL_TIMEOUT, "{:?}", started.elapsed());
        assert_eq!(output.len(), 100_000);
        assert!(output.lines().all(|line| line.len() == 999));
    }

    #[test]
    fn output_beyond_the_limit_is_refused_without_waiting_for_the_timeout() {
        let root = tempfile::tempdir().unwrap();
        let rows = TOOL_OUTPUT_LIMIT / 1000 + 1;
        let flood = script(root.path(), "flood", &rows_of_1000_bytes(rows));
        let started = Instant::now();
        let error = run_script(&flood).unwrap_err();
        assert!(started.elapsed() < TOOL_TIMEOUT, "{:?}", started.elapsed());
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().ends_with("printed more than 1 MiB"),
            "{error}"
        );
    }

    #[test]
    fn output_held_open_past_the_deadline_by_another_process_times_out() {
        let root = tempfile::tempdir().unwrap();
        // The tool exits at once, but the process it leaves behind keeps its
        // output open for 5 seconds.
        let lingering = script(root.path(), "lingering", "echo ok\n/bin/sleep 5 &\n");
        let started = Instant::now();
        let error = run_script(&lingering).unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert!(
            elapsed >= TOOL_TIMEOUT && elapsed < TOOL_TIMEOUT * 2,
            "{elapsed:?}"
        );
    }
}
