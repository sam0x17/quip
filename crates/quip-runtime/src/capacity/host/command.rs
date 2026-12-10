//! Bounded runs of host tools at fixed paths.

use std::{
    ffi::OsStr,
    io,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// How long a host tool may run before Quip kills it.
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(2);

/// Run `executable` with `args`, no input, discarded errors and an
/// environment cleared down to `LANG=C`, so neither `PATH` nor a locale can
/// change what runs or what it prints. Returns its output. Fails when it
/// cannot start (`NotFound` when it is absent), exits unsuccessfully, prints
/// other than UTF-8, or runs past [`TOOL_TIMEOUT`], which kills it.
pub(crate) fn run<S: AsRef<OsStr>>(executable: &Path, args: &[S]) -> io::Result<String> {
    let mut child = Command::new(executable)
        .env_clear()
        .env("LANG", "C")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + TOOL_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(io::Error::other(format!(
                    "{} exited with {status}",
                    executable.display()
                )));
            }
            let result = child.wait_with_output()?;
            return String::from_utf8(result.stdout).map_err(io::Error::other);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{} did not finish within {} seconds",
                    executable.display(),
                    TOOL_TIMEOUT.as_secs()
                ),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        fs, io,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };

    /// An executable `#!/bin/sh` script at `directory/name` with `body`.
    pub fn script(directory: &Path, name: &str, body: &str) -> PathBuf {
        let path = directory.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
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
}
