mod support;

use quip_external_session::scan::{HEAD_BYTES, ScanLimits, TAIL_BYTES, open_regular, scan_file};
use std::fs;
use support::temp;

#[test]
fn small_files_are_read_whole() {
    let (_dir, root) = temp();
    let path = root.join("small.jsonl");
    fs::write(&path, "{\"a\":1}\n\n{\"b\":2}\n{\"partial\"").unwrap();
    let scanned = scan_file(&path, ScanLimits::default()).unwrap();
    assert!(scanned.stats.complete);
    assert!(scanned.stats.partial_tail);
    assert_eq!(scanned.stats.truncated, 0);
    assert_eq!(scanned.head, [b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]);
    assert!(scanned.tail.is_empty());
}

#[test]
fn large_files_keep_only_complete_lines_in_each_window() {
    let (_dir, root) = temp();
    let path = root.join("large.jsonl");
    let mut text = String::new();
    text.push_str("first\n");
    // This line crosses the end of the head window.
    text.push_str(&"h".repeat(HEAD_BYTES));
    text.push('\n');
    text.push_str(&"m".repeat(3 * HEAD_BYTES));
    text.push('\n');
    // This line crosses the start of the tail window.
    text.push_str(&"t".repeat(TAIL_BYTES));
    text.push('\n');
    text.push_str("last\n");
    text.push_str("{\"being\":\"written");
    fs::write(&path, &text).unwrap();
    let scanned = scan_file(&path, ScanLimits::default()).unwrap();
    assert_eq!(scanned.size, text.len() as u64);
    assert!(!scanned.stats.complete);
    assert_eq!(scanned.head, [b"first".to_vec()]);
    assert_eq!(scanned.tail, [b"last".to_vec()]);
    assert_eq!(scanned.stats.truncated, 2);
    assert!(scanned.stats.partial_tail);
}

#[test]
fn a_first_line_longer_than_the_head_window_is_finished_up_to_the_limit() {
    let (_dir, root) = temp();
    let path = root.join("long-first.jsonl");
    let first = "f".repeat(HEAD_BYTES * 2);
    let text = format!("{first}\nsecond\n{}\nend\n", "x".repeat(TAIL_BYTES * 2));
    fs::write(&path, &text).unwrap();
    let default = scan_file(&path, ScanLimits::default()).unwrap();
    assert!(default.head.is_empty());
    let extended = scan_file(
        &path,
        ScanLimits {
            first_line: HEAD_BYTES * 4,
            ..ScanLimits::default()
        },
    )
    .unwrap();
    assert_eq!(extended.head, [first.into_bytes()]);
    assert_eq!(extended.tail, [b"end".to_vec()]);
}

#[test]
fn symlinks_and_fifos_are_refused() {
    let (_dir, root) = temp();
    let target = root.join("target.jsonl");
    fs::write(&target, "{}\n").unwrap();
    let link = root.join("link.jsonl");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(open_regular(&target).is_ok());
    assert!(open_regular(&link).is_err());
    assert!(open_regular(&root).is_err());
    let fifo = root.join("fifo.jsonl");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(open_regular(&fifo).is_err());
}
