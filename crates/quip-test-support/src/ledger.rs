//! A file that records each external effect a fixture performs, so a test
//! can prove an effect happened once and was never repeated.

use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::PathBuf,
};

/// An append-only list of effect labels, one per line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectLedger {
    /// The ledger file; it need not exist yet.
    pub path: PathBuf,
}

impl EffectLedger {
    /// A ledger at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// A POSIX shell command that appends `label` to the ledger, for a tool
    /// call or hook to run.
    pub fn shell_append(&self, label: &str) -> String {
        check(label);
        format!(
            "printf '%s\\n' {} >> {}",
            shell_quote(label),
            shell_quote(&self.path.to_string_lossy())
        )
    }

    /// Appends `label` from the test process, for in-process fakes.
    pub fn record(&self, label: &str) {
        check(label);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .unwrap_or_else(|error| panic!("cannot open ledger {:?}: {error}", self.path));
        writeln!(file, "{label}").expect("append to the ledger");
    }

    /// Every recorded label in order; empty if nothing was recorded.
    pub fn entries(&self) -> Vec<String> {
        match fs::read_to_string(&self.path) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("cannot read ledger {:?}: {error}", self.path),
        }
    }

    /// How many times `label` was recorded.
    pub fn count(&self, label: &str) -> usize {
        self.entries()
            .iter()
            .filter(|entry| *entry == label)
            .count()
    }
}

fn check(label: &str) {
    assert!(
        !label.is_empty() && !label.contains(['\n', '\0']),
        "ledger labels are single non-empty lines: {label:?}"
    );
}

/// Quotes `text` as one POSIX shell word.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}
