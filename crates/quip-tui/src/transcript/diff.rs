//! An edit's patch drawn as upstream 1.8 draws an edit's diff: its
//! `generateDiffString` lines (`-12 old`, `+12 new`, ` 13 same`, and `...`
//! where lines are skipped) with `renderDiff`'s colors and word highlights.
//! The daemon's patch is a unified diff with four lines of context, so
//! its hunks become display lines one for one. The edit's display facts say
//! what the patch does not: how many lines the file has, which sets the
//! width of the line numbers and whether lines follow the last hunk.

use super::word_diff::{self, is_space};
use quip_types::ToolDisplay;
use std::ops::Range;

/// Lines of context around each change, in Quip's patch and the drawn diff.
const CONTEXT: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiffRole {
    Added,
    Removed,
    Context,
}

/// One line of the diff, with the byte ranges shown in inverse video.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiffLine {
    pub(crate) role: DiffRole,
    pub(crate) text: String,
    pub(crate) inverse: Vec<Range<usize>>,
    /// The columns after the sign that hold the line number and the space after it, which a
    /// copy leaves out.
    pub(crate) gutter: usize,
    /// The ` ... ` row for lines the diff skips, which holds no text of the file.
    pub(crate) skip: bool,
}

/// What an edit recorded about its file, which its patch does not carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EditFile {
    /// Lines in the file after the edit, as `str::lines` counts them.
    pub(crate) lines: u64,
    /// Whether the file ends with a line break after the edit.
    pub(crate) final_newline: bool,
    /// Lines the whole patch added and removed.
    pub(crate) added: u64,
    pub(crate) removed: u64,
}

impl EditFile {
    /// The facts, when the edit recorded all of them. Older edits did not.
    pub(crate) fn from_display(display: &ToolDisplay) -> Option<Self> {
        Some(Self {
            lines: display.file_lines?,
            final_newline: display.final_newline?,
            added: display.added?.into(),
            removed: display.removed?.into(),
        })
    }
}

/// A patch converted for display once, when it arrives.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DiffView {
    pub(crate) lines: Vec<DiffLine>,
    /// The end line with no upstream counterpart: the edit displayed only the
    /// head of its patch.
    pub(crate) truncated: Option<String>,
}

impl DiffView {
    /// `patch` is the head of the whole patch when `truncated`; `blob` names
    /// the artifact that holds all of it. `file` is what the edit recorded
    /// about its file, if it did.
    pub(crate) fn new(
        patch: &str,
        truncated: bool,
        blob: Option<&str>,
        file: Option<EditFile>,
    ) -> Self {
        Self {
            lines: display_lines(patch, file),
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

/// A unified diff as display lines. Lines with no display form (file
/// headers, `\ No newline at end of file`) are dropped, and a hunk header
/// that cannot be read ends the diff. With `file`, line numbers and the
/// final `...` follow the file; without it, as for an edit recorded before the
/// file facts, they are inferred from the patch.
pub(crate) fn display_lines(patch: &str, file: Option<EditFile>) -> Vec<DiffLine> {
    let mut numbered: Vec<(Mark, usize, String)> = Vec::new();
    let (mut old, mut new) = (0, 0);
    let mut in_hunk = false;
    let mut trailing_context = 0;
    // The last line the last hunk covers in the new file.
    let mut new_end = 0;
    // `\ No newline at end of file` after a line of the old or new file.
    let mut previous = Mark::Skip;
    let (mut old_unterminated, mut new_unterminated) = (false, false);
    // Without the file facts, the last line a hunk covers is the nearest
    // known bound on the file's length.
    let mut largest = 0;
    for line in patch.split('\n') {
        if let Some(header) = line.strip_prefix("@@ ") {
            let Some(((old_start, old_last), (new_start, new_last))) = hunk_header(header) else {
                break;
            };
            largest = largest.max(old_last).max(new_last);
            new_end = new_last;
            if in_hunk || old_start > 1 {
                numbered.push((Mark::Skip, 0, String::new()));
            }
            (old, new) = (old_start, new_start);
            in_hunk = true;
            trailing_context = 0;
            previous = Mark::Skip;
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
                old_unterminated |= matches!(previous, Mark::Removed | Mark::Context);
                new_unterminated |= matches!(previous, Mark::Added | Mark::Context);
                continue;
            }
            _ => continue,
        };
        previous = mark;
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
    // A final `...` shows when lines follow the last change's context.
    let follows = match file {
        Some(file) => (new_end as u64) < file.lines,
        // A hunk ends with fewer than four lines of context, or before a
        // missing final line break, only at the end of the file. With all
        // four, the file may end there or go on.
        None => trailing_context >= CONTEXT && !old_unterminated && !new_unterminated,
    };
    if in_hunk && follows {
        numbered.push((Mark::Skip, 0, String::new()));
    }
    let width = match file {
        Some(file) => {
            // The old file ends without a break only where the patch says so;
            // a patch that does not reach the end left it as it was.
            let old_final = if old_unterminated {
                false
            } else {
                new_unterminated || file.final_newline
            };
            let old_lines = (file.lines + file.removed).saturating_sub(file.added);
            // A file's lines count as its line breaks plus one, and numbers
            // pad to the longer file's count.
            let count = |lines: u64, final_newline: bool| {
                if lines == 0 {
                    1
                } else {
                    lines + u64::from(final_newline)
                }
            };
            count(old_lines, old_final)
                .max(count(file.lines, file.final_newline))
                .to_string()
                .len()
        }
        None => numbered
            .iter()
            .map(|(_, number, _)| *number)
            .fold(largest, usize::max)
            .to_string()
            .len(),
    };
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
        gutter: width + 1,
        skip: *mark == Mark::Skip,
    }
}

/// The upstream `renderIntraLineDiff`: the indentation both lines share is kept out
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
            gutter: width + 1,
            skip: false,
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

/// Tabs become three spaces. Terminal controls and escape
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
