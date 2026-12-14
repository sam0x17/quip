//! Literal, case-insensitive matching over rendered transcript rows.
//!
//! This follows the upstream 1.8.0 `alt-screen-search.js`: every run of whitespace,
//! including the break between rows, becomes one space in the searched text,
//! so a phrase still matches after the transcript wraps it. Each match keeps
//! the terminal cells it covers on every row.

use ratatui::text::Line;
use regex::{Regex, RegexBuilder};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Cells `start..end` of one rendered row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Segment {
    pub row: usize,
    pub start: usize,
    pub end: usize,
}

/// The upstream `row:startCol:row:endCol` key, which survives unrelated re-renders.
pub(crate) type Key = (usize, usize, usize, usize);

/// One occurrence of the query. It always has at least one segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Match {
    segments: Vec<Segment>,
}

impl Match {
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    pub fn first(&self) -> Segment {
        self.segments[0]
    }

    pub fn last(&self) -> Segment {
        self.segments[self.segments.len() - 1]
    }

    pub fn key(&self) -> Key {
        let (first, last) = (self.first(), self.last());
        (first.row, first.start, last.row, last.end)
    }
}

/// A searchable run of text and the cells that display it. Printable ASCII
/// rows map bytes to cells one to one; other rows use whole graphemes.
struct Span {
    text: Range<usize>,
    row: usize,
    columns: Range<usize>,
    linear: bool,
}

/// Caches the searchable text while the rendered rows stay the same.
#[derive(Default)]
pub(crate) struct Index {
    rows: Option<Vec<String>>,
    pub(super) generation: Option<u64>,
    text: String,
    spans: Vec<Span>,
    query: Option<(String, Option<Regex>)>,
    matches: Vec<Match>,
}

/// Collapse whitespace runs and trim, as upstream does before matching.
pub(crate) fn normalize_query(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Index {
    pub fn matches(&self) -> &[Match] {
        &self.matches
    }

    /// Drop the matches and query so the next search reports a change.
    pub fn forget(&mut self) {
        self.query = None;
        self.matches.clear();
    }

    /// Search `lines` for the literal query. Returns whether the rows or the
    /// normalized query changed since the previous call.
    #[cfg(any(test, feature = "bench"))]
    pub fn search(&mut self, lines: &[Line<'_>], query: &str) -> bool {
        let changed = self.rows.as_ref().is_none_or(|rows| {
            rows.len() != lines.len()
                || !rows.iter().zip(lines).all(|(old, new)| same_text(old, new))
        });
        self.generation = None;
        self.search_rows(lines.iter(), changed, query)
    }

    pub(super) fn search_document(
        &mut self,
        document: &super::super::render::DocumentView,
        generation: u64,
        query: &str,
    ) -> bool {
        let changed = self.generation.replace(generation) != Some(generation);
        self.search_rows(document.iter(), changed, query)
    }

    fn search_rows<'a, 'b: 'a>(
        &mut self,
        lines: impl Iterator<Item = &'a Line<'b>>,
        source_changed: bool,
        query: &str,
    ) -> bool {
        if source_changed {
            self.rows = Some(
                lines
                    .map(|line| {
                        line.spans
                            .iter()
                            .map(|span| span.content.as_ref())
                            .collect()
                    })
                    .collect(),
            );
            self.build();
        }
        let normalized = normalize_query(query);
        let query_changed = self
            .query
            .as_ref()
            .is_none_or(|(previous, _)| *previous != normalized);
        if query_changed {
            // An escaped literal cannot fail to parse; an enormous query may
            // still exceed the compiled-size limit and then matches nothing.
            let pattern = (!normalized.is_empty())
                .then(|| {
                    RegexBuilder::new(&regex::escape(&normalized))
                        .case_insensitive(true)
                        .build()
                        .ok()
                })
                .flatten();
            self.query = Some((normalized, pattern));
        }
        let changed = source_changed || query_changed;
        if changed {
            self.find();
        }
        changed
    }

    fn build(&mut self) {
        self.text.clear();
        self.spans.clear();
        let mut pending_space = false;
        for (row, line) in self.rows.iter().flatten().enumerate() {
            let mut column = 0;
            if line.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
                // Transcripts are mostly ASCII: index whole runs between spaces.
                let bytes = line.as_bytes();
                let mut index = 0;
                while index < bytes.len() {
                    if bytes[index] == b' ' {
                        pending_space |= !self.text.is_empty();
                        column += 1;
                        index += 1;
                        continue;
                    }
                    let end = bytes[index..]
                        .iter()
                        .position(|&byte| byte == b' ')
                        .map_or(bytes.len(), |offset| index + offset);
                    let width = end - index;
                    push_span(
                        &mut self.text,
                        &mut self.spans,
                        &mut pending_space,
                        &line[index..end],
                        row,
                        column..column + width,
                        true,
                    );
                    column += width;
                    index = end;
                }
            } else {
                for grapheme in line.graphemes(true) {
                    let width = grapheme.width();
                    if grapheme.chars().all(char::is_whitespace) {
                        pending_space |= !self.text.is_empty();
                    } else {
                        push_span(
                            &mut self.text,
                            &mut self.spans,
                            &mut pending_space,
                            grapheme,
                            row,
                            column..column + width,
                            false,
                        );
                    }
                    column += width;
                }
            }
            pending_space |= !self.text.is_empty();
        }
    }

    fn find(&mut self) {
        self.matches.clear();
        let Some((_, Some(pattern))) = &self.query else {
            return;
        };
        let spans = &self.spans;
        let mut next = 0;
        for found in pattern.find_iter(&self.text) {
            let (start, end) = (found.start(), found.end());
            while next < spans.len() && spans[next].text.end <= start {
                next += 1;
            }
            let mut segments: Vec<Segment> = Vec::new();
            for span in &spans[next..] {
                if span.text.start >= end {
                    break;
                }
                let (first, last) = if span.linear {
                    (
                        span.columns.start + start.max(span.text.start) - span.text.start,
                        span.columns.start + end.min(span.text.end) - span.text.start,
                    )
                } else {
                    (span.columns.start, span.columns.end)
                };
                match segments.last_mut() {
                    Some(previous) if previous.row == span.row && first <= previous.end => {
                        previous.end = previous.end.max(last);
                    }
                    _ => segments.push(Segment {
                        row: span.row,
                        start: first,
                        end: last,
                    }),
                }
            }
            while next < spans.len() && spans[next].text.end <= end {
                next += 1;
            }
            if !segments.is_empty() {
                self.matches.push(Match { segments });
            }
        }
    }
}

fn push_span(
    text: &mut String,
    spans: &mut Vec<Span>,
    pending_space: &mut bool,
    token: &str,
    row: usize,
    columns: Range<usize>,
    linear: bool,
) {
    if std::mem::take(pending_space) {
        text.push(' ');
    }
    let start = text.len();
    text.push_str(token);
    spans.push(Span {
        text: start..text.len(),
        row,
        columns,
        linear,
    });
}

#[cfg(any(test, feature = "bench"))]
fn same_text(stored: &str, line: &Line<'_>) -> bool {
    let mut rest = stored;
    for span in &line.spans {
        match rest.strip_prefix(span.content.as_ref()) {
            Some(remaining) => rest = remaining,
            None => return false,
        }
    }
    rest.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::text::Span as TextSpan;

    fn lines(rows: &[&'static str]) -> Vec<Line<'static>> {
        rows.iter().map(|row| Line::raw(*row)).collect()
    }

    fn find(rows: &[&'static str], query: &str) -> Vec<Vec<Segment>> {
        let mut index = Index::default();
        index.search(&lines(rows), query);
        index
            .matches()
            .iter()
            .map(|found| found.segments().to_vec())
            .collect()
    }

    fn segment(row: usize, start: usize, end: usize) -> Segment {
        Segment { row, start, end }
    }

    #[test]
    fn matches_literal_text_without_case() {
        let rows = [" row A: opal and OPAL.", " row C: oPaL."];
        assert_eq!(
            find(&rows, "Opal"),
            [
                vec![segment(0, 8, 12)],
                vec![segment(0, 17, 21)],
                vec![segment(1, 8, 12)]
            ]
        );
        assert!(find(&rows, "opals").is_empty());
    }

    #[test]
    fn treats_regex_metacharacters_literally() {
        let rows = [" row B: literal [x].", " x.y a+b (c) ^$ \\d"];
        assert_eq!(find(&rows, "[x]"), [vec![segment(0, 16, 19)]]);
        assert_eq!(find(&rows, "x.y"), [vec![segment(1, 1, 4)]]);
        assert_eq!(find(&rows, "a+b"), [vec![segment(1, 5, 8)]]);
        assert_eq!(
            find(&rows, "(c) ^$"),
            [vec![segment(1, 9, 12), segment(1, 13, 15)]]
        );
        assert_eq!(find(&rows, "\\d"), [vec![segment(1, 16, 18)]]);
        assert_eq!(find(&rows, ".").len(), 2);
    }

    #[test]
    fn phrases_cross_wrapped_rows_and_whitespace_runs() {
        let rows = [" crossrowalpha", "", "   crossrowbeta   end"];
        assert_eq!(
            find(&rows, "  crossrowalpha \t crossrowbeta "),
            [vec![segment(0, 1, 14), segment(2, 3, 15)]]
        );
        // A phrase on one row keeps the space between its words unhighlighted.
        assert_eq!(
            find(&rows, "crossrowbeta end"),
            [vec![segment(2, 3, 15), segment(2, 18, 21)]]
        );
        // Words only match across boundaries where whitespace separates them.
        assert!(find(&rows, "alphacross").is_empty());
    }

    #[test]
    fn measures_wide_graphemes_in_cells() {
        let rows = [" a map marker: 漢字 and 漢字x", " e\u{301} e"];
        assert_eq!(
            find(&rows, "漢字"),
            [vec![segment(0, 15, 19)], vec![segment(0, 24, 28)]]
        );
        assert_eq!(find(&rows, "字X"), [vec![segment(0, 26, 29)]]);
        // A combining sequence is one grapheme and one cell; a match inside it
        // highlights the whole grapheme.
        assert_eq!(find(&rows, "e\u{301}"), [vec![segment(1, 1, 2)]]);
        assert_eq!(
            find(&rows, "E"),
            [
                vec![segment(0, 11, 12)],
                vec![segment(1, 1, 2)],
                vec![segment(1, 3, 4)]
            ]
        );
    }

    #[test]
    fn styled_spans_search_their_combined_text() {
        let styled = vec![Line::from(vec![
            TextSpan::raw(" bo"),
            TextSpan::styled("ld", ratatui::style::Style::new().bold()),
            TextSpan::raw(" text"),
        ])];
        let mut index = Index::default();
        assert!(index.search(&styled, "bold"));
        assert_eq!(index.matches()[0].segments(), [segment(0, 1, 5)]);
        assert!(!index.search(&styled, " bold "));
        assert!(index.search(&styled, "BOLD"));
        assert_eq!(index.matches().len(), 1);
        assert!(!index.search(&lines(&[" bold text"]), "BOLD"));
        assert!(index.search(&lines(&[" bold texts"]), "BOLD"));
        assert!(index.search(&lines(&[" bold texts"]), "text"));
    }

    #[test]
    fn empty_and_blank_queries_match_nothing() {
        assert!(find(&[" opal"], "").is_empty());
        assert!(find(&[" opal"], " \t ").is_empty());
        let mut index = Index::default();
        index.search(&lines(&[" opal"]), "opal");
        index.forget();
        assert!(index.matches().is_empty());
        assert!(index.search(&lines(&[" opal"]), "opal"));
        assert_eq!(index.matches().len(), 1);
    }

    #[test]
    fn keys_identify_first_and_last_cells() {
        let rows = [" crossrowalpha", " crossrowbeta"];
        let mut index = Index::default();
        index.search(&lines(&rows), "alpha crossrow");
        assert_eq!(index.matches()[0].key(), (0, 9, 1, 9));
        assert_eq!(index.matches()[0].first(), segment(0, 9, 14));
        assert_eq!(index.matches()[0].last(), segment(1, 1, 9));
    }
}
