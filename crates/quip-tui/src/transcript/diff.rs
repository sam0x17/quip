//! An edit's patch drawn as Pi 1.8 draws an edit's diff: its
//! `generateDiffString` lines (`-12 old`, `+12 new`, ` 13 same`, and `...`
//! where lines are skipped) with `renderDiff`'s colors and word highlights.
//! The daemon's patch is a unified diff with Pi's four lines of context, so
//! its hunks become Pi's lines one for one.

use super::word_diff::{self, is_space};
use std::ops::Range;

/// Lines of context around each change, in Quip's patch and Pi's diff.
const CONTEXT: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiffRole {
    Added,
    Removed,
    Context,
}

/// One line of the diff, with the byte ranges Pi shows in inverse video.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiffLine {
    pub(crate) role: DiffRole,
    pub(crate) text: String,
    pub(crate) inverse: Vec<Range<usize>>,
}

/// A patch converted for display once, when it arrives.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DiffView {
    pub(crate) lines: Vec<DiffLine>,
    /// The end line Pi has no counterpart for: the edit displayed only the
    /// head of its patch.
    pub(crate) truncated: Option<String>,
}

impl DiffView {
    /// `patch` is the head of the whole patch when `truncated`; `blob` names
    /// the artifact that holds all of it.
    pub(crate) fn new(patch: &str, truncated: bool, blob: Option<&str>) -> Self {
        Self {
            lines: display_lines(patch),
            truncated: truncated.then(|| match blob {
                Some(sha) => format!(
                    "... (diff truncated; the full patch is saved as blob {})",
                    sha.get(..12).unwrap_or(sha)
                ),
                None => "... (diff truncated)".to_owned(),
            }),
        }
    }

    /// Bytes held, for the patch cache's bound.
    pub(crate) fn bytes(&self) -> usize {
        let line = std::mem::size_of::<DiffLine>();
        let range = std::mem::size_of::<Range<usize>>();
        std::mem::size_of::<Self>()
            + self.truncated.as_ref().map_or(0, String::len)
            + self
                .lines
                .iter()
                .map(|diff| line + diff.text.len() + diff.inverse.len() * range)
                .sum::<usize>()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Context,
    Removed,
    Added,
    Skip,
}

/// A unified diff as Pi's display lines. Lines Pi has no form for (file
/// headers, `\ No newline at end of file`) are dropped, and a hunk header
/// that cannot be read ends the diff.
pub(crate) fn display_lines(patch: &str) -> Vec<DiffLine> {
    let mut numbered: Vec<(Mark, usize, String)> = Vec::new();
    let (mut old, mut new) = (0, 0);
    let mut in_hunk = false;
    let mut trailing_context = 0;
    let mut ends_at_file_end = false;
    // Pi pads numbers to the longer file's line count, which the patch does
    // not carry. The last line a hunk covers is the nearest known bound.
    let mut largest = 0;
    for line in patch.split('\n') {
        if let Some(header) = line.strip_prefix("@@ ") {
            let Some(((old_start, old_last), (new_start, new_last))) = hunk_header(header) else {
                break;
            };
            largest = largest.max(old_last).max(new_last);
            if in_hunk || old_start > 1 {
                numbered.push((Mark::Skip, 0, String::new()));
            }
            (old, new) = (old_start, new_start);
            in_hunk = true;
            trailing_context = 0;
            ends_at_file_end = false;
            continue;
        }
        if !in_hunk {
            continue;
        }
        let mut characters = line.chars();
        let mark = match characters.next() {
            Some(' ') => Mark::Context,
            Some('-') => Mark::Removed,
            Some('+') => Mark::Added,
            Some('\\') => {
                ends_at_file_end = true;
                continue;
            }
            _ => continue,
        };
        let text = clean(characters.as_str());
        match mark {
            Mark::Context => {
                numbered.push((mark, old, text));
                old += 1;
                new += 1;
                trailing_context += 1;
            }
            Mark::Removed => {
                numbered.push((mark, old, text));
                old += 1;
                trailing_context = 0;
            }
            _ => {
                numbered.push((mark, new, text));
                new += 1;
                trailing_context = 0;
            }
        }
    }
    // A hunk ends with fewer than four lines of context only at the end of
    // the file. With all four, Pi shows `...` unless the file ends there,
    // which the patch does not say.
    if in_hunk && trailing_context >= CONTEXT && !ends_at_file_end {
        numbered.push((Mark::Skip, 0, String::new()));
    }
    let width = numbered
        .iter()
        .map(|(_, number, _)| *number)
        .fold(largest, usize::max)
        .to_string()
        .len();
    let mut lines = Vec::with_capacity(numbered.len());
    let mut index = 0;
    while index < numbered.len() {
        let (mark, ..) = numbered[index];
        if mark != Mark::Removed {
            lines.push(plain(&numbered[index], width));
            index += 1;
            continue;
        }
        let removed_end = run_end(&numbered, index, Mark::Removed);
        let added_end = run_end(&numbered, removed_end, Mark::Added);
        let pair = (removed_end - index == 1 && added_end - removed_end == 1)
            .then(|| paired(&numbered[index], &numbered[removed_end], width))
            .flatten();
        match pair {
            Some((removed, added)) => lines.extend([removed, added]),
            None => lines.extend(
                numbered[index..added_end]
                    .iter()
                    .map(|line| plain(line, width)),
            ),
        }
        index = added_end;
    }
    lines
}

/// The old and new ranges of `-12,3 +12,4 @@` as (start, last line). A
/// count left out is 1.
fn hunk_header(header: &str) -> Option<((usize, usize), (usize, usize))> {
    let mut ranges = header.split(' ');
    let range = |range: Option<&str>, sign: char| -> Option<(usize, usize)> {
        let mut parts = range?.strip_prefix(sign)?.split(',');
        let start: usize = parts.next()?.parse().ok()?;
        let count: usize = parts.next().map_or(Some(1), |count| count.parse().ok())?;
        Some((start, (start + count).saturating_sub(1)))
    };
    let old = range(ranges.next(), '-')?;
    let new = range(ranges.next(), '+')?;
    (ranges.next() == Some("@@")).then_some((old, new))
}

fn run_end(lines: &[(Mark, usize, String)], start: usize, mark: Mark) -> usize {
    start
        + lines[start..]
            .iter()
            .take_while(|(line, ..)| *line == mark)
            .count()
}

fn prefix(mark: Mark, number: usize, width: usize) -> String {
    let sign = match mark {
        Mark::Removed => '-',
        Mark::Added => '+',
        Mark::Context | Mark::Skip => ' ',
    };
    format!("{sign}{number:>width$} ")
}

fn role(mark: Mark) -> DiffRole {
    match mark {
        Mark::Removed => DiffRole::Removed,
        Mark::Added => DiffRole::Added,
        Mark::Context | Mark::Skip => DiffRole::Context,
    }
}

fn plain((mark, number, text): &(Mark, usize, String), width: usize) -> DiffLine {
    let text = if *mark == Mark::Skip {
        format!(" {:width$} ...", "")
    } else {
        prefix(*mark, *number, width) + text
    };
    DiffLine {
        role: role(*mark),
        text,
        inverse: Vec::new(),
    }
}

/// Pi's `renderIntraLineDiff`: the indentation both lines share is kept out
/// of the word diff, and each side's first change keeps its leading
/// whitespace uninverted.
fn paired(
    removed: &(Mark, usize, String),
    added: &(Mark, usize, String),
    width: usize,
) -> Option<(DiffLine, DiffLine)> {
    let (old, new) = (removed.2.as_str(), added.2.as_str());
    let indent = old
        .char_indices()
        .zip(new.chars())
        .find(|((_, left), right)| left != right || !is_space(*left))
        .map_or_else(|| old.len().min(new.len()), |((index, _), _)| index);
    let changes = word_diff::diff_words(&old[indent..], &new[indent..])?;
    let mut lines = [removed, added].map(|(mark, number, _)| {
        let text = prefix(*mark, *number, width) + &old[..indent];
        DiffLine {
            role: role(*mark),
            text,
            inverse: Vec::new(),
        }
    });
    let mut first = [true, true];
    for change in &changes {
        let sides: &[usize] = match (change.removed, change.added) {
            (true, _) => &[0],
            (_, true) => &[1],
            _ => {
                for line in &mut lines {
                    line.text.push_str(&change.value);
                }
                continue;
            }
        };
        for &side in sides {
            let line = &mut lines[side];
            let mut value = change.value.as_str();
            if std::mem::take(&mut first[side]) {
                let rest = value.trim_start_matches(is_space);
                line.text.push_str(&value[..value.len() - rest.len()]);
                value = rest;
            }
            if !value.is_empty() {
                let start = line.text.len();
                line.text.push_str(value);
                line.inverse.push(start..line.text.len());
            }
        }
    }
    let [removed, added] = lines;
    Some((removed, added))
}

/// Tabs become three spaces, as in Pi. Terminal controls and escape
/// sequences from the file are removed.
fn clean(text: &str) -> String {
    let text = text.replace('\t', "   ");
    let mut budget = text.len();
    let (clean, _) = super::sanitize(&text, text.len(), &mut budget);
    clean.replace('\n', "")
}

#[cfg(test)]
#[path = "diff_tests.rs"]
mod tests;
