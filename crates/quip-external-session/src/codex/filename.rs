//! Rollout file names: `rollout-YYYY-MM-DDTHH-MM-SS-<thread id>[_<rollout id>].jsonl[.zst]`.
//!
//! The time in the name is the writer's local time, while timestamps inside
//! the file are UTC.

use crate::LocalDateTime;
use std::path::PathBuf;

const PREFIX: &str = "rollout-";
const STAMP_LEN: usize = "YYYY-MM-DDTHH-MM-SS".len();

/// What a rollout's file name says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolloutName {
    /// Local time when the thread's file was created.
    pub local: LocalDateTime,
    /// The thread id, a hyphenated UUID (v7 in current Codex).
    pub thread_id: String,
    /// The suffix on reverted or rewritten threads.
    pub rollout_id: Option<String>,
    /// `.jsonl.zst` rather than `.jsonl`.
    pub compressed: bool,
}

/// Parses a rollout file name, or `None` for anything else (including
/// `.tmp` files from an interrupted writer).
pub fn parse_rollout_file_name(name: &str) -> Option<RolloutName> {
    let (stem, compressed) = match name.strip_suffix(".jsonl.zst") {
        Some(stem) => (stem, true),
        None => (name.strip_suffix(".jsonl")?, false),
    };
    let rest = stem.strip_prefix(PREFIX)?;
    let stamp = rest.get(..STAMP_LEN)?;
    let local = parse_stamp(stamp)?;
    let ids = rest.get(STAMP_LEN..)?.strip_prefix('-')?;
    let (thread_id, rollout_id) = match ids.split_once('_') {
        Some((thread_id, rollout_id)) => (thread_id, Some(rollout_id)),
        None => (ids, None),
    };
    if thread_id.len() != 36 || uuid::Uuid::try_parse(thread_id).is_err() {
        return None;
    }
    if let Some(rollout_id) = rollout_id
        && (rollout_id.is_empty()
            || rollout_id.len() > 64
            || !rollout_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
    {
        return None;
    }
    Some(RolloutName {
        local,
        thread_id: thread_id.to_owned(),
        rollout_id: rollout_id.map(str::to_owned),
        compressed,
    })
}

fn parse_stamp(stamp: &str) -> Option<LocalDateTime> {
    let bytes = stamp.as_bytes();
    let separators = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b'-'), (16, b'-')];
    if separators.iter().any(|(at, byte)| bytes[*at] != *byte) {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        let digits = stamp.get(range)?;
        digits
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| digits.parse().ok())?
    };
    let time = LocalDateTime {
        year: i32::try_from(number(0..4)?).ok()?,
        month: u8::try_from(number(5..7)?).ok()?,
        day: u8::try_from(number(8..10)?).ok()?,
        hour: u8::try_from(number(11..13)?).ok()?,
        minute: u8::try_from(number(14..16)?).ok()?,
        second: u8::try_from(number(17..19)?).ok()?,
    };
    time.is_valid().then_some(time)
}

/// The file name Codex would give a thread created at `utc_ms` by a writer
/// whose local offset from UTC is `offset_seconds`.
pub fn rollout_file_name(utc_ms: i64, offset_seconds: i32, thread_id: &str) -> String {
    let local = LocalDateTime::from_unix_ms(utc_ms, offset_seconds);
    format!(
        "{PREFIX}{:04}-{:02}-{:02}T{:02}-{:02}-{:02}-{thread_id}.jsonl",
        local.year, local.month, local.day, local.hour, local.minute, local.second
    )
}

/// The `YYYY/MM/DD` directories below `sessions/` for that local time.
pub fn date_dir(local: &LocalDateTime) -> PathBuf {
    PathBuf::from(format!("{:04}", local.year))
        .join(format!("{:02}", local.month))
        .join(format!("{:02}", local.day))
}

/// Of the files one thread has (a `_<rollout id>` rewrite adds another), the
/// one an import reads: the newest by name time, then a rewrite over the
/// original, then the larger rollout id. Returns its index in `names`.
pub fn newest_rewrite(names: &[RolloutName]) -> Option<usize> {
    names
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| {
            (a.local, a.rollout_id.is_some(), &a.rollout_id).cmp(&(
                b.local,
                b.rollout_id.is_some(),
                &b.rollout_id,
            ))
        })
        .map(|(index, _)| index)
}

#[cfg(test)]
mod rewrite_tests {
    use super::*;

    #[test]
    fn the_newest_rewrite_is_chosen() {
        let thread = "0199a0b1-7c2d-7e3f-8a4b-5c6d7e8f9a0b";
        let names: Vec<RolloutName> = [
            format!("rollout-2026-12-01T10-00-00-{thread}.jsonl"),
            format!("rollout-2026-12-02T10-00-00-{thread}_ab12.jsonl"),
            format!("rollout-2026-12-02T10-00-00-{thread}.jsonl.zst"),
            format!("rollout-2026-11-30T10-00-00-{thread}_ff.jsonl"),
        ]
        .iter()
        .map(|name| parse_rollout_file_name(name).unwrap())
        .collect();
        assert_eq!(newest_rewrite(&names), Some(1));
        assert_eq!(newest_rewrite(&[]), None);
    }
}
