//! Helpers shared by the crate's unit tests.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

/// Writes an executable script through a child `sh`, so this process never
/// holds it open for writing. A descriptor opened here would be copied into
/// any process another test thread is starting at that moment, and Linux
/// refuses to execute a file that is open for writing anywhere ("Text file
/// busy").
pub(crate) fn write_executable(path: &Path, script: &str) {
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());
}
