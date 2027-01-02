//! Hints after exact matching has already failed. Never return source text
//! or a replacement range to the caller.

use super::{EditMatch, first_two, normalize_lines};
use std::path::Path;

const MAX_FILE: usize = 1024 * 1024;
const MAX_BLOCK: usize = 64 * 1024;
const SEARCH: &str = "Check the target path. Search that file with rg or the grep tool for a distinctive nearby line. For an insertion, match an existing anchor and keep it in newText";

const SEARCH_PATCH: &str = "Read the patch and check the leading +, - or space on each hunk line. The source context may be absent. If so, insert a new hunk at a unique anchor in the patch";

// The reader counts LF. Unlike CRLF, a lone CR creates a line in the
// normalized edit buffer that the reader cannot address.
fn can_locate(original: &str) -> bool {
    original.len() <= MAX_FILE
        && original
            .match_indices('\r')
            .all(|(i, _)| original.as_bytes().get(i + 1) == Some(&b'\n'))
}

fn line(file: &str, start: usize) -> usize {
    file[..start].matches('\n').count() + 1
}

fn read_near(line: usize) -> String {
    format!(
        "Try read with offset={} limit=9",
        line.saturating_sub(4).max(1)
    )
}

pub(super) fn ambiguous(original: &str, file: &str, first: usize, second: usize) -> String {
    let advice = "Include more surrounding text to select one occurrence";
    if !can_locate(original) {
        return advice.into();
    }
    let (a, b) = (line(file, first), line(file, second));
    let location = if a == b {
        format!("The first two matches both start on line {a}")
    } else {
        format!("The first two matches start on lines {a} and {b}")
    };
    format!("{location}. {advice}")
}

pub(super) fn missing(
    path: &Path,
    original: &str,
    file: &str,
    old: &str,
    new: &str,
    earlier: &[EditMatch],
) -> String {
    let patch = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("patch") || ext.eq_ignore_ascii_case("diff"));
    let search = if patch { SEARCH_PATCH } else { SEARCH };
    if old.len() > MAX_BLOCK || !can_locate(original) {
        return search.into();
    }
    if earlier
        .iter()
        .map(|entry| entry.replacement.len())
        .sum::<usize>()
        <= MAX_FILE
    {
        let exact = earlier.iter().find(|entry| entry.replacement == old);
        let generated = exact.or_else(|| {
            if !distinctive(old) {
                return None;
            }
            earlier.iter().find(|entry| {
                entry.replacement.len() >= old.len() && entry.replacement.contains(old)
            })
        });
        if let Some(entry) = generated {
            let relation = if exact.is_some() {
                "equals"
            } else {
                "occurs in"
            };
            return format!(
                "This oldText {relation} edits[{}].newText. Combine dependent changes into one replacement. {}",
                entry.index,
                read_near(line(file, entry.start))
            );
        }
    }
    if patch && let Some(at) = patch_source_line(file, old) {
        return format!(
            "Possible match at patch line {at} after removing hunk prefixes. Copy the leading +, - or space on each line before indentation. {}",
            read_near(at)
        );
    }
    let candidate = block_start(file, old, false);
    // An occurrence elsewhere must not displace matching oldText context.
    if new.len() <= MAX_BLOCK
        && distinctive(new)
        && let Some((start, None)) = first_two(file, &normalize_lines(new))
        && candidate.is_none_or(|index| line(file, start) == index + 1)
    {
        let at = line(file, start);
        return format!(
            "newText already occurs once at line {at}. Check whether this change is still needed. {}",
            read_near(at)
        );
    }
    candidate
        .and_then(|start| mismatch(file, old, start))
        .unwrap_or_else(|| search.into())
}

// A pasted source block can omit one marker per hunk line. Only give a
// location when a unique anchor agrees with every unprefixed line.
fn patch_source_line(file: &str, old: &str) -> Option<usize> {
    let start = block_start(file, old, true)?;
    let mut lines = file.split_inclusive('\n');
    let mut in_hunk = false;
    for text in lines.by_ref().take(start) {
        in_hunk = (text.starts_with("@@ -") && text.contains(" @@"))
            || (in_hunk && text.starts_with(['+', '-', ' ', '\\']));
    }
    if !in_hunk {
        return None;
    }
    for wanted in old.split_inclusive('\n') {
        let payload = lines.next()?.strip_prefix(['+', '-', ' '])?;
        if payload != wanted && payload.strip_suffix('\n') != Some(wanted) {
            return None;
        }
    }
    Some(start + 1)
}

fn distinctive(text: &str) -> bool {
    text.chars().filter(|c| c.is_alphanumeric()).take(8).count() == 8
}

fn compact(line: &str) -> impl Iterator<Item = u8> + '_ {
    line.bytes().filter(|&b| !matches!(b, b' ' | b'\t'))
}

/// Look for a unique line in the requested block, ignoring horizontal
/// spacing. Check up to three substantial lines, so even a long block
/// needs only a fixed number of scans. Conflicting locations are unsafe.
fn block_start(file: &str, old: &str, strip_prefix: bool) -> Option<usize> {
    if file.match_indices('\n').nth(32_768).is_some() {
        return None;
    }
    let mut anchors = Vec::new();
    for (index, text) in old.lines().enumerate() {
        if index >= 256 {
            return None;
        }
        if distinctive(text) {
            anchors.push((index, compact(text).collect::<Vec<_>>()));
        }
    }
    anchors.sort_unstable_by_key(|(_, text)| std::cmp::Reverse(text.len()));
    let mut start = None;
    for (index, anchor) in anchors.into_iter().take(3) {
        let mut hits = file.lines().enumerate().filter(|&(_, text)| {
            let payload = if strip_prefix {
                text.strip_prefix(['+', '-', ' ']).unwrap_or(text)
            } else {
                text
            };
            compact(payload).eq(anchor.iter().copied())
        });
        if let Some((at, _)) = hits.next()
            && hits.next().is_none()
        {
            let candidate = at.checked_sub(index)?;
            if start.is_some_and(|prior| prior != candidate) {
                return None;
            }
            start = Some(candidate);
        }
    }
    start
}

fn mismatch(file: &str, old: &str, start: usize) -> Option<String> {
    let mut actual = file.split_inclusive('\n').skip(start);
    let mut first = None;
    let mut changed = false;
    for (index, wanted) in old.split_inclusive('\n').enumerate() {
        let found = actual.next()?;
        // The outer lines may be partial because edit matches substrings.
        if found == wanted
            || (index == 0 && found.ends_with(wanted))
            || (!wanted.ends_with('\n') && found.starts_with(wanted))
        {
            continue;
        }
        let reason = if wanted.strip_suffix('\n') == Some(found) {
            "missing final newline"
        } else if wanted.trim_start_matches([' ', '\t']) == found.trim_start_matches([' ', '\t']) {
            "indentation differs"
        } else if compact(wanted).eq(compact(found)) {
            "spaces or tabs differ"
        } else {
            // One changed line can be located by its unchanged neighbors.
            // With more disagreement the alignment is too uncertain.
            if changed {
                return None;
            }
            changed = true;
            "text differs"
        };
        first.get_or_insert((index, reason, found, wanted));
    }
    let (index, reason, found, wanted) = first?;
    let at = start + index + 1;
    // Count Unicode scalar values, including tabs, not bytes or screen cells.
    let column = 1 + found
        .chars()
        .zip(wanted.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let detail = match (
        found.chars().nth(column - 1),
        wanted.chars().nth(column - 1),
    ) {
        (Some('\t'), Some(' ')) => " (file has a tab, oldText a space)",
        (Some(' '), Some('\t')) => " (file has a space, oldText a tab)",
        (Some('\n'), Some(_)) => " (file line ends earlier)",
        (Some(_), Some('\n')) => " (oldText line ends earlier)",
        _ => "",
    };
    Some(format!(
        "Possible match starting on line {}. First difference at file line {at}, oldText line {}, character {column} ({reason}){detail}. {}",
        start + 1,
        index + 1,
        read_near(at)
    ))
}
