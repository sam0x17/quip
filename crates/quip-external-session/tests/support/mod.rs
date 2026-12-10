//! Synthetic store builders. Every fixture here is made up.

#![allow(dead_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub const ID_A: &str = "11111111-1111-4111-8111-111111111111";
pub const ID_B: &str = "22222222-2222-4222-8222-222222222222";
pub const ID_C: &str = "33333333-3333-4333-8333-333333333333";
pub const ID_D: &str = "44444444-4444-4444-8444-444444444444";
pub const THREAD_A: &str = "01938a40-7c1d-7e2a-b1f0-3c5d9e8f7a61";
pub const THREAD_B: &str = "01938a40-7c1d-7e2a-b1f0-3c5d9e8f7a62";
pub const THREAD_C: &str = "01938a40-7c1d-7e2a-b1f0-3c5d9e8f7a63";
pub const THREAD_D: &str = "01938a40-7c1d-7e2a-b1f0-3c5d9e8f7a64";

/// A canonical temporary directory.
pub fn temp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(dir.path()).unwrap();
    (dir, path)
}

/// Writes JSON lines, each followed by a newline.
pub fn write_lines(path: &Path, lines: &[serde_json::Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut text = String::new();
    for line in lines {
        text.push_str(&line.to_string());
        text.push('\n');
    }
    fs::write(path, text).unwrap();
}

/// Sets a file's modification time to `seconds` after the epoch.
pub fn set_mtime(path: &Path, seconds: u64) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}
