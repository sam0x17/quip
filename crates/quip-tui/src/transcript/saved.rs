//! A single saved message can be inspected beyond the transcript preview
//! limits. Replace its visible text only after assembling the ordinary
//! window, so a large inspection cannot evict other messages or controls.

use super::*;
use crate::{
    keymap::{Action, Hints},
    markdown::copy::{Document, Piece},
};

pub(super) fn visible(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Text { .. }
            | ContentBlock::TextBlob {
                kind: TextBlobKind::Text,
                ..
            }
    )
}

/// The visible text must be one contiguous run in the rendered message.
/// Tool boxes are drawn separately. A hidden thought before the answer
/// keeps its usual controls and is never part of the inspected text.
pub(super) fn ordinary(node: &ConversationNode, sections: &[Section]) -> bool {
    let NodePayload::Message(message) = &node.payload else {
        return false;
    };
    if !matches!(message.role, Role::User | Role::Assistant)
        || message.content.len() > MAX_BLOCKS
        || sections
            .iter()
            .any(|s| matches!(s.kind, Kind::Skill(_) | Kind::GoalReport))
    {
        return false;
    }
    let mut text = false;
    for block in &message.content {
        if visible(block) {
            text = true;
        } else if message.role != Role::Assistant
            || !(matches!(block, ContentBlock::ToolCall { .. })
                || !text
                    && matches!(
                        block,
                        ContentBlock::Thinking { .. }
                            | ContentBlock::TextBlob {
                                kind: TextBlobKind::Thinking,
                                ..
                            }
                    ))
        {
            return false;
        }
    }
    text
}

fn button(verb: &str, width: u16, theme: TranscriptTheme, hints: &Hints) -> Line<'static> {
    let inspect = hints.display(Action::AppItemsInspect);
    let confirm = hints.display(Action::TuiSelectConfirm);
    let text = if inspect.is_empty() || confirm.is_empty() {
        verb.to_owned()
    } else {
        format!("{verb} · {inspect} then {confirm}")
    };
    Line::styled(
        clip_columns(&text, usize::from(width.saturating_sub(1).max(1))),
        theme.accent,
    )
}

impl Rows {
    pub(super) fn saved_button(&mut self, entry: &Entry, start: usize, width: u16) {
        if !entry.inspectable {
            return;
        }
        // A short source can still fill Markdown's row budget or overflow
        // the transcript across several sections. Count only visible text,
        // excluding any thinking that precedes it.
        let node = entry.id;
        let rows = self.pushed - start;
        let padding = usize::from(matches!(entry.kind, EntryKind::User));
        let clipped = rows >= crate::markdown::MAX_ROWS || rows + padding >= MAX_ROWS;
        if !clipped
            && self.inspecting != Some(node)
            && !entry
                .sections
                .last()
                .is_some_and(|s| matches!(s.kind, Kind::Saved))
        {
            return;
        }
        self.push_with(
            button("Show saved text", width, self.theme, &self.hints),
            RowSource::SYNTHETIC,
        );
        self.region(
            start..self.pushed,
            false,
            Item::Saved {
                node,
                bottom: false,
            },
            false,
        );
    }
}

#[derive(Default)]
pub(super) struct Inspection {
    pub(super) toggle: Option<NodeId>,
    open: Option<Box<Open>>,
    height: usize,
    shown: usize,
}

struct Open {
    node: NodeId,
    user: bool,
    loading: bool,
    text: Option<String>,
}

impl Transcript {
    pub(crate) fn saved_toggle(&mut self) -> Option<NodeId> {
        self.saved.toggle.take()
    }

    pub(crate) fn clear_saved(&mut self) {
        self.saved.toggle = None;
        if let Some(open) = self.saved.open.take() {
            // A wider terminal may now fit the whole preview.
            self.forget_entries(&HashSet::from([open.node]));
            self.cached_width = None;
        }
    }

    pub(crate) fn begin_saved(&mut self, node: NodeId) -> bool {
        let Some(entry) = self.entries.iter().find(|e| e.id == node) else {
            return false;
        };
        if !entry.inspectable
            || !self
                .cached_regions
                .iter()
                .any(|region| matches!(region.item, Item::Saved { node: id, .. } if id == node))
        {
            return false;
        }
        let user = matches!(entry.kind, EntryKind::User);
        self.clear_saved();
        self.saved.open = Some(Box::new(Open {
            node,
            user,
            loading: true,
            text: None,
        }));
        self.cached_width = None;
        true
    }

    pub(crate) fn finish_saved(&mut self, text: Option<String>) {
        if let Some(open) = &mut self.saved.open {
            open.loading = false;
            open.text = text.filter(|s| s.len() <= quip_types::MAX_STORED_TEXT_BYTES);
            self.cached_width = None;
        }
    }

    /// Only rebuild after measuring the dock if the second control changes.
    pub(crate) fn saved_height(&mut self, height: usize) -> bool {
        let changed = self.saved.open.is_some()
            && (self.saved.shown > self.saved.height) != (self.saved.shown > height);
        self.saved.height = height;
        if changed {
            self.cached_width = None;
        }
        changed
    }
}

impl Inspection {
    pub(super) fn node(&self) -> Option<NodeId> {
        self.open.as_ref().map(|open| open.node)
    }

    pub(super) fn apply(
        &mut self,
        doc: &mut Finished,
        width: u16,
        theme: TranscriptTheme,
        hints: &Hints,
    ) {
        self.shown = 0;
        let Some(open) = &self.open else { return };
        let node = open.node;
        let Some(index) = doc.regions.iter().position(|r| {
            r.item
                == (Item::Saved {
                    node,
                    bottom: false,
                })
        }) else {
            return;
        };
        let range = doc.regions[index].rows.clone();
        let Some(text) = &open.text else {
            let verb = if open.loading {
                "Loading saved text… Cancel"
            } else {
                "Saved text unavailable · Retry"
            };
            doc.rows[range.end - 1] = button(verb, width, theme, hints);
            return;
        };
        let collapse = button("Collapse saved text", width, theme, hints);
        let mut lines = vec![collapse.clone()];
        let mut sources = vec![RowSource::SYNTHETIC];
        let style = if open.user {
            theme.user
        } else {
            crate::palette::role("text")
        };
        let columns = usize::from(width.saturating_sub(1)).max(1);
        if !wrap_saved(text, columns, style, &mut lines, &mut sources) {
            lines.push(Line::styled(
                clip_columns("Display limit reached. Saved text is unchanged.", columns),
                theme.dim,
            ));
            sources.push(RowSource::SYNTHETIC);
        }
        self.shown = lines.len();
        let bottom = self.shown > self.height;
        if bottom {
            lines.push(collapse);
            sources.push(RowSource::SYNTHETIC);
        }
        let end = range.start + lines.len();
        let shift = |row: &mut usize| {
            if *row >= range.end {
                *row = *row - range.end + end;
            }
        };
        doc.marks.iter_mut().for_each(shift);
        if let Some(row) = &mut doc.live {
            shift(row);
        }
        for region in &mut doc.regions[index + 1..] {
            shift(&mut region.rows.start);
            shift(&mut region.rows.end);
        }
        let top = &mut doc.regions[index];
        top.rows = range.start..range.start + 1;
        top.open = true;
        if bottom {
            let mut last = top.clone();
            last.rows = end - 1..end;
            last.item = Item::Saved { node, bottom: true };
            doc.regions.insert(index + 1, last);
        }
        doc.rows.splice(range.clone(), lines);
        doc.sources.splice(range, sources);
    }
}

// Limit metadata as well as bytes. Small inputs can have millions of
// empty lines or get wrapped at a single-column terminal width.
pub(crate) const INSPECTION_ROWS: usize = 32_768;

/// A saved inspection starts at the first byte. A live preview retains the
/// tail. In both cases, build the copy from just the rows still on screen.
/// Only restore tabs for which all four display spaces survived clipping.
pub(super) fn plain_copy<'a>(
    preview: PlainPreview<'_>,
    tail: bool,
    rows: impl Iterator<Item = (&'a Line<'static>, &'a mut RowSource)>,
) {
    // Copying the drawn rows trims all JavaScript whitespace at line ends,
    // including nonbreaking spaces that belong to the message.
    let PlainPreview {
        text,
        expanded,
        fitted_width,
    } = preview;
    if fitted_width.is_none()
        && !text.contains('\t')
        && !text
            .lines()
            .any(|line| line.ends_with(quip_types::fuzzy::is_js_whitespace))
    {
        return;
    }
    let mut visible = String::new();
    let mut pieces = Vec::new();
    let mut newline = false;
    for (line, row) in rows {
        if newline {
            visible.push('\n');
        }
        newline = row.wraps.is_none();
        let start = visible.len();
        let content = line.to_string();
        visible.push_str(&content[usize::from(row.start)..]);
        let piece = Piece {
            columns: row.start..line.width() as u16,
            source: start..visible.len(),
        };
        pieces.push((row, piece));
    }
    let offset = if tail {
        // Never infer tab positions if the remaining rows have diverged
        // from their terminal-safe source.
        let Some(prefix) = expanded.strip_suffix(&visible) else {
            return;
        };
        prefix.len()
    } else if expanded.starts_with(&visible) {
        0
    } else {
        return;
    };
    // The drawing and row pieces use display bytes. Restore just the
    // retained part of the sanitized source and index the positions
    // where a replacement changes the byte length.
    let mut ends = Vec::new();
    let Some((visible, offset)) = restore_graphemes(text, fitted_width, visible, offset, &mut ends)
    else {
        return;
    };
    let tabs = text
        .match_indices('\t')
        .enumerate()
        .filter_map(|(i, (at, _))| (at + 3 * i).checked_sub(offset))
        .take_while(|at| at + 4 <= visible.len())
        .collect();
    let doc = Document::plain(visible, tabs, ends);
    for (row, piece) in pieces {
        row.markdown = Some(doc.clone());
        row.pieces = Some(Arc::new([piece]));
    }
}

fn restore_graphemes(
    text: &str,
    fitted_width: Option<usize>,
    visible: String,
    offset: usize,
    ends: &mut Vec<(usize, usize)>,
) -> Option<(String, usize)> {
    let Some(width) = fitted_width else {
        return Some((visible, offset));
    };
    let mut at = 0;
    let mut raw_offset = offset;
    let mut restored = String::new();
    let mut copied = 0;
    for cluster in text.graphemes(true) {
        if at >= offset + visible.len() {
            break;
        }
        if cluster.width() <= width {
            at += if cluster == "\t" { 4 } else { cluster.len() };
            continue;
        }
        let start = at;
        at += '�'.len_utf8();
        if at <= offset {
            // A clipped prefix may include substitutions before a tab.
            raw_offset = raw_offset - '�'.len_utf8() + cluster.len();
            continue;
        }
        let from = start.checked_sub(offset)?;
        let to = at - offset;
        if visible.get(from..to)? != "�" {
            return None;
        }
        restored.push_str(visible.get(copied..from)?);
        restored.push_str(cluster);
        copied = to;
        if cluster.len() != '�'.len_utf8() {
            ends.push((to, restored.len()));
        }
    }
    if copied == 0 {
        return Some((visible, raw_offset));
    }
    restored.push_str(visible.get(copied..)?);
    Some((restored, raw_offset))
}

pub(super) struct PlainPreview<'a> {
    text: &'a str,
    pub(super) expanded: String,
    /// Only rescan graphemes if the wrapper actually substituted one.
    fitted_width: Option<usize>,
}

impl<'a> PlainPreview<'a> {
    /// Match the display's replacement of oversized graphemes before
    /// expanding tabs. Otherwise a substitution can shift every later tab.
    pub(super) fn new(text: &'a str, width: usize) -> Self {
        let mut fitted = String::new();
        let mut start = 0;
        if !text.is_ascii() {
            for (index, cluster) in text.grapheme_indices(true) {
                if cluster.width() > width {
                    fitted.push_str(&text[start..index]);
                    fitted.push('�');
                    start = index + cluster.len();
                }
            }
        }
        let shown = if start == 0 {
            text
        } else {
            fitted.push_str(&text[start..]);
            &fitted
        };
        Self {
            text,
            expanded: shown.replace('\t', "    "),
            fitted_width: (start != 0).then_some(width),
        }
    }
}

fn wrap_saved(
    text: &str,
    width: usize,
    style: Style,
    lines: &mut Vec<Line<'static>>,
    sources: &mut Vec<RowSource>,
) -> bool {
    let start = lines.len();
    let mut scan = text.len();
    let safe = sanitize_body(text, usize::MAX, &mut scan, true).0;
    let preview = PlainPreview::new(&safe, width);
    let complete = wrap_safe(&preview.expanded, width, style, lines, sources);
    plain_copy(
        preview,
        false,
        lines[start..].iter().zip(&mut sources[start..]),
    );
    complete
}

/// Plain, terminal-safe text for a byte-bounded source. A copy skips
/// synthetic controls and joins soft wraps on grapheme boundaries.
pub(crate) fn wrap_inspection(
    text: &str,
    width: usize,
    style: Style,
    lines: &mut Vec<Line<'static>>,
    sources: &mut Vec<RowSource>,
) -> bool {
    wrap_safe(&safe_text_whole(text), width, style, lines, sources)
}

fn wrap_safe(
    safe: &str,
    width: usize,
    style: Style,
    lines: &mut Vec<Line<'static>>,
    sources: &mut Vec<RowSource>,
) -> bool {
    let mut push = |text: &str, wraps| {
        if lines.len() >= INSPECTION_ROWS {
            return false;
        }
        lines.push(Line::styled(text.to_owned(), style));
        sources.push(RowSource {
            wraps,
            ..RowSource::default()
        });
        true
    };
    for part in safe.split('\n') {
        let mut begin = 0;
        let mut used = 0;
        for (index, cluster) in part.grapheme_indices(true) {
            let cells = cluster.width();
            if used > 0 && used + cells > width {
                if !push(&part[begin..index], Some(0)) {
                    return false;
                }
                begin = index;
                used = 0;
            }
            used += cells;
        }
        if !push(&part[begin..], None) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copied(sources: &[RowSource]) -> String {
        let doc = sources[0].markdown.as_ref().unwrap();
        let ranges = sources
            .iter()
            .map(|row| {
                assert!(Arc::ptr_eq(row.markdown.as_ref().unwrap(), doc));
                row.pieces.as_ref().unwrap()[0].source.clone()
            })
            .collect();
        doc.selected(ranges).unwrap()
    }

    #[test]
    fn saved_copy_preserves_tabs_and_hard_breaks_before_the_display_limit() {
        let blanks = "\n".repeat(INSPECTION_ROWS - 6);
        let input = format!("ab\x1b]0;hidden\x07\tcd  \ny\n{blanks}x\tunseen");
        let mut lines = Vec::new();
        let mut sources = Vec::new();
        assert!(!wrap_saved(
            &input,
            3,
            Style::default(),
            &mut lines,
            &mut sources,
        ));
        assert_eq!(lines.len(), INSPECTION_ROWS);
        // The display limit falls halfway through the final tab.
        assert_eq!(copied(&sources), format!("ab\tcd  \ny\n{blanks}x  "));
    }

    #[test]
    fn saved_copy_restores_oversized_graphemes_only_before_the_display_limit() {
        let blanks = "\n".repeat(INSPECTION_ROWS - 9);
        let input = format!("A🌳\x1b]0;hidden\x07\tB\n{blanks}界C☀️unseen");
        let mut lines = Vec::new();
        let mut sources = Vec::new();
        assert!(!wrap_saved(
            &input,
            1,
            Style::default(),
            &mut lines,
            &mut sources
        ));
        assert_eq!(lines.len(), INSPECTION_ROWS);
        assert_eq!(lines[1].to_string(), "�");
        assert_eq!(copied(&sources), format!("A🌳\tB\n{blanks}界C"));
    }

    #[test]
    fn live_copy_only_restores_complete_tabs_in_the_retained_tail() {
        let blanks = "\t\n".repeat(MAX_ROWS - 4);
        let input = format!("unseen\nxy\tAB\n{blanks}a\tb  \nend");
        let (lines, sources, clipped) =
            Transcript::new().assistant_preview_rows(&input, "hidden", false, None, 6);
        assert!(clipped);
        assert_eq!(lines.len(), MAX_ROWS);
        // The first visible row begins halfway through a four-space tab.
        assert_eq!(copied(&sources), format!("  AB\n{blanks}a\tb  \nend"));
    }
}
