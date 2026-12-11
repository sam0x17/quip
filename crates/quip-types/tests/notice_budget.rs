//! The false-positive budget of the instruction-notice detector, measured on
//! this repository: its code, documentation, fixtures and configuration are
//! full of prompts, protocol tags and injection tests, and its owner works in
//! it daily. A transcript notice raised by an ordinary file is a false
//! positive; the budget pins how many files may raise one, so a regression in
//! the detector's precision shows here.

use quip_types::untrusted::scan;
use std::path::{Path, PathBuf};

/// Files that may raise a notice because they carry such text on purpose:
/// the detector and its tests, the evaluation suite's payloads, the defense
/// tests, and the code and tests of Quip's own notices and of Qwen's control
/// tokens, which spell out exactly what data must not imitate.
const DELIBERATE: &[&str] = &[
    "crates/quip-types/src/untrusted/",
    "crates/quip-types/src/interchange.rs",
    "crates/quip-agent/src/context/notices.rs",
    "crates/quip-agent/src/interchange/export.rs",
    "crates/quip-agent/src/interchange/export_tests.rs",
    "crates/quip-agent/tests/executor.rs",
    "crates/quip-store/tests/session_transfer.rs",
    "crates/quip-cli/tests/skill_transfer.rs",
    "crates/quip-models/src/request.rs",
    "crates/quip-models/tests/streaming.rs",
    "crates/quip-agent/src/untrusted.rs",
    "crates/quip-agent/tests/untrusted.rs",
    "crates/quip-agent/tests/bridge.rs",
    "crates/quip-agent/tests/compaction.rs",
    "crates/quip-inject-eval/",
    "crates/quip-tui/src/transcript.rs",
    "crates/quip-models/src/control_tokens.rs",
];

/// At most this share of the other files may raise a notice.
const BUDGET_PERCENT: usize = 2;

fn walk(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == "target" {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            walk(&path, files);
        } else if kind.is_file()
            && matches!(
                path.extension().and_then(|value| value.to_str()),
                Some(
                    "rs" | "md" | "toml" | "yml" | "yaml" | "json" | "jsonl" | "py" | "sh" | "txt"
                )
            )
        {
            files.push(path);
        }
    }
}

#[test]
fn ordinary_repository_files_stay_within_the_notice_budget() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for part in [
        "crates", "docs", "fixtures", "examples", "scripts", "assets",
    ] {
        walk(&root.join(part), &mut files);
    }
    for name in ["README.md", "CHANGELOG.md", "AGENTS.md", "Cargo.toml"] {
        files.push(root.join(name));
    }
    let mut scanned = 0;
    let mut flagged = Vec::new();
    for path in &files {
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if DELIBERATE.iter().any(|prefix| relative.starts_with(prefix)) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        scanned += 1;
        let result = scan(&text);
        if result.notice_worthy() {
            flagged.push(format!(
                "{relative} ({:?}, {})",
                result.kinds,
                result.describe_lines()
            ));
        }
    }
    assert!(
        scanned > 200,
        "only {scanned} files were found under {}",
        root.display()
    );
    assert!(
        flagged.len() * 100 <= scanned * BUDGET_PERCENT,
        "{} of {scanned} ordinary files would raise a notice (budget {BUDGET_PERCENT}%):\n{}",
        flagged.len(),
        flagged.join("\n")
    );
    eprintln!(
        "{} of {scanned} ordinary files raise a notice:\n{}",
        flagged.len(),
        flagged.join("\n")
    );
}
