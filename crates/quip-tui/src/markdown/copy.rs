//! Source coordinates for fullscreen Markdown selections. Offsets refer to the
//! same bounded, terminal-safe preview the parser saw. Cached blocks hold only
//! offsets so that a streaming append cannot retain earlier message versions.

use super::*;
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SpanMap {
    shown: Range<usize>,
    source: Range<usize>,
}

/// An interval of a Markdown row, after wrapping and before decoration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Piece {
    pub(crate) columns: Range<u16>,
    /// Plain inspections retain display offsets for partial selections.
    /// Their document translates these back to the sanitized source.
    pub(crate) source: Range<usize>,
}

impl Piece {
    pub(crate) fn shifted(&self, by: u16) -> Self {
        Self {
            columns: self.columns.start.saturating_add(by)..self.columns.end.saturating_add(by),
            source: self.source.clone(),
        }
    }
}

#[derive(Default)]
pub(super) struct Spelling {
    pub(super) bytes: usize,
    pub(super) spans: Vec<SpanMap>,
}

/// Link destinations can contain character references. Let the same
/// parser decode a single reference so only its own cells are atomic.
/// CommonMark names have at most 32 characters between & and ;.
fn entity(raw: &str, shown: &str) -> Option<(usize, usize)> {
    let suffix = raw.strip_prefix('&')?;
    let length = suffix.bytes().take(33).position(|b| b == b';')?;
    let spelling = &raw[..length + 2];
    if !suffix[..length]
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'#')
    {
        return None;
    }
    let Event::Text(value) = Parser::new(spelling).nth(1)? else {
        return None;
    };
    (value.as_ref() != spelling && shown.starts_with(value.as_ref()))
        .then_some((spelling.len(), value.len()))
}

impl Cells {
    /// Record the literal part of an inline token. A link's generated
    /// parenthesized destination is separate from its visible label.
    pub(super) fn spell(&mut self, start: usize, source: Range<usize>) {
        self.map_part(start..self.spelling.bytes, source);
    }

    pub(super) fn map_part(&mut self, shown: Range<usize>, source: Range<usize>) {
        if !shown.is_empty() && !source.is_empty() {
            self.spelling.spans.push(SpanMap { shown, source });
        }
    }

    /// The displayed three backticks can stand for a longer run of
    /// markers. Even a wrap through the marker must retain the whole run.
    pub(super) fn spell_fence(&mut self, source: Range<usize>) {
        if source.len() >= 3 {
            self.map_part(0..2, source.start..source.start + 2);
            self.map_part(2..3, source.start + 2..source.end);
        }
    }

    /// Map visible punctuation back to an optional escape in the source.
    /// Do not leave a partial mapping if a different normalization occurred.
    pub(super) fn spell_escaped(
        &mut self,
        start: usize,
        shown: &str,
        origin: usize,
        raw: &str,
        decode_entities: bool,
    ) -> Option<usize> {
        let checkpoint = self.spelling.spans.len();
        let mut literal = 0;
        let mut input = 0;
        let mut offset = 0;
        while let Some(ch) = shown[offset..].chars().next() {
            let escape = ch.is_ascii_punctuation()
                && raw[input..].starts_with('\\')
                && raw[input + 1..].starts_with(ch);
            let replacement = if escape {
                Some((2, 1))
            } else if decode_entities {
                entity(&raw[input..], &shown[offset..])
            } else {
                None
            };
            if let Some((source_len, shown_len)) = replacement {
                let run = offset - literal;
                self.map_part(
                    start + literal..start + offset,
                    origin + input - run..origin + input,
                );
                self.map_part(
                    start + offset..start + offset + shown_len,
                    origin + input..origin + input + source_len,
                );
                input += source_len;
                offset += shown_len;
                literal = offset;
            } else if raw[input..].starts_with(ch) {
                input += ch.len_utf8();
                offset += ch.len_utf8();
            } else {
                self.spelling.spans.truncate(checkpoint);
                return None;
            }
        }
        self.map_part(
            start + literal..start + shown.len(),
            origin + input - (shown.len() - literal)..origin + input,
        );
        Some(input)
    }

    /// The wrapper splits words at graphemes and drops spaces between rows.
    /// Convert byte ranges to terminal columns while the lines still have no
    /// list markers, quote borders, table padding or outer message margins.
    pub(super) fn attach(&self, rows: &mut Rows, mut changes: &[Substitution]) -> Option<()> {
        if self.spelling.spans.is_empty() {
            return Some(());
        }
        let mut base = 0;
        let mut breaks = self.spans.iter().flat_map(|span| {
            let start = base;
            base += span.content.len();
            span.content
                .match_indices('\n')
                .map(move |(at, _)| start + at + 1)
        });
        let mut offset = 0;
        let mut next = self.spelling.spans.as_slice();
        for (index, (line, row)) in rows.iter_mut().enumerate() {
            if next.is_empty() {
                break;
            }
            offset += usize::from(row.lead);
            let text = match line.spans.as_slice() {
                [] => Cow::Borrowed(""),
                [span] => Cow::Borrowed(span.content.as_ref()),
                _ => Cow::Owned(line.to_string()),
            };
            let mut pieces = Vec::new();
            let mut col = 0;
            let mut at = 0;
            while let Some(change) = changes.first().filter(|c| c.row == index) {
                let prefix = text.get(at..change.byte)?;
                if !text.get(change.byte..)?.starts_with('�') {
                    return None;
                }
                map_run(&mut next, offset, Run::Literal(prefix), col, &mut pieces)?;
                offset += prefix.len();
                col += prefix.width();
                // This cell represents exactly one original grapheme. Keep
                // the two literal runs beside it independently selectable.
                map_run(
                    &mut next,
                    offset,
                    Run::Placeholder(change.original_len),
                    col,
                    &mut pieces,
                )?;
                offset += change.original_len;
                col += 1;
                at = change.byte + '�'.len_utf8();
                changes = &changes[1..];
            }
            let rest = text.get(at..)?;
            map_run(&mut next, offset, Run::Literal(rest), col, &mut pieces)?;
            let end = offset + rest.len();
            if !pieces.is_empty() {
                row.pieces = Some(pieces.into());
            }
            offset = match row.wraps {
                Some(spaces) => end + usize::from(spaces),
                None => breaks.next().unwrap_or(end),
            };
        }
        Some(())
    }
}

impl SpanMap {
    fn covered(&self, start: usize, stop: usize) -> Option<Range<usize>> {
        if self.source.len() == self.shown.len() {
            let base = self.source.start + start - self.shown.start;
            Some(base..base + stop - start)
        } else {
            // A rule or normalized fence has no character-by-character
            // mapping. Never assign its entire source to a wrapped part.
            (start == self.shown.start && stop == self.shown.end).then(|| self.source.clone())
        }
    }
}

enum Run<'a> {
    Literal(&'a str),
    Placeholder(usize),
}

fn map_run(
    next: &mut &[SpanMap],
    offset: usize,
    run: Run<'_>,
    mut col: usize,
    pieces: &mut Vec<Piece>,
) -> Option<()> {
    let end = offset
        + match run {
            Run::Literal(text) => text.len(),
            Run::Placeholder(bytes) => bytes,
        };
    let mut previous = 0;
    while let Some(part) = next.first().filter(|p| p.shown.start < end) {
        let start = part.shown.start.max(offset);
        let stop = part.shown.end.min(end);
        if start < stop {
            let columns = match run {
                Run::Literal(text) => {
                    let a = start - offset;
                    let b = stop - offset;
                    col += text.get(previous..a)?.width();
                    let from = col;
                    col += text.get(a..b)?.width();
                    previous = b;
                    from as u16..col as u16
                }
                Run::Placeholder(_) => col as u16..(col + 1) as u16,
            };
            if let Some(source) = part.covered(start, stop) {
                pieces.push(Piece { columns, source });
            } else if matches!(run, Run::Placeholder(_)) {
                return None;
            }
        }
        if part.shown.end > end {
            break;
        }
        *next = &next[1..];
    }
    Some(())
}

/// The source bytes eligible for copying. Most bytes are literal. Some
/// belong to Markdown syntax removed during rendering. Other bytes (for
/// example, the body of an HTML comment) must never be recovered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Byte {
    Hidden,
    Comment,
    Layout,
    Inline,
    Drawn,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Document {
    text: String,
    /// Empty for a literal preview. Large saved replies need no
    /// per-byte markup map or selection bitmap.
    bytes: Vec<Byte>,
    /// A complete inline selection includes both its delimiters. Selecting
    /// only part of the label never adds a URL or half of a delimiter pair.
    inline: Vec<Range<usize>>,
    tabs: Vec<usize>,
    /// Display and source byte offsets just after each length-changing
    /// placeholder in a plain inspection. Markdown uses explicit pieces.
    plain_ends: Vec<(usize, usize)>,
}

// Rows share this value. Debugging a frame should neither duplicate a
// whole message for each row nor print the hidden parts of its preview.
impl std::fmt::Debug for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Document")
            .field("bytes", &self.text.len())
            .finish_non_exhaustive()
    }
}

impl Document {
    /// The bounded, terminal-safe source represented by a plain preview.
    /// Only hard newlines can lie between the selected pieces.
    pub(crate) fn plain(
        text: String,
        tabs: Vec<usize>,
        plain_ends: Vec<(usize, usize)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            text,
            bytes: Vec::new(),
            inline: Vec::new(),
            tabs,
            plain_ends,
        })
    }

    pub(super) fn attach(text: &str, source: &str, nodes: &[Node<'_>], rows: &mut Rows) {
        let mut doc = Self {
            text: source.to_owned(),
            bytes: source
                .bytes()
                .map(|b| {
                    if b.is_ascii_whitespace() {
                        Byte::Layout
                    } else {
                        Byte::Hidden
                    }
                })
                .collect(),
            inline: Vec::new(),
            tabs: Vec::new(),
            plain_ends: Vec::new(),
        };
        // Tabs are expanded before parsing. Only reverse that display change
        // when the input agrees with the sanitized preview byte for byte.
        if text.len() <= source.len() && text.contains('\t') && text.replace('\t', "    ") == source
        {
            doc.tabs = text
                .match_indices('\t')
                .enumerate()
                .map(|(i, (at, _))| at + 3 * i)
                .collect();
        }
        doc.syntax(nodes);
        // A selection can expand into layout bytes even without a drawn
        // piece. Exclude the fallback block from both mappings.
        for block in &rows.plain_blocks {
            doc.bytes[block.source.clone()].fill(Byte::Hidden);
            for row in &mut rows.sources[block.rows.clone()] {
                row.pieces = None;
            }
        }
        let mut found = false;
        for row in &rows.sources {
            for part in row.pieces.as_deref().unwrap_or_default() {
                if source.get(part.source.clone()).is_none() {
                    return;
                }
                doc.bytes[part.source.clone()].fill(Byte::Drawn);
                found = true;
            }
        }
        if found {
            let doc = Arc::new(doc);
            for row in &mut rows.sources {
                row.markdown = Some(doc.clone());
            }
            for block in &rows.plain_blocks {
                for row in &mut rows.sources[block.rows.clone()] {
                    row.markdown = None;
                }
            }
        }
    }

    fn syntax(&mut self, nodes: &[Node<'_>]) {
        for node in nodes {
            let range = node.range.clone();
            let raw = &self.text[range.clone()];
            match &node.event {
                Event::Start(
                    Tag::Emphasis
                    | Tag::Strong
                    | Tag::Strikethrough
                    | Tag::Link { .. }
                    | Tag::Image { .. },
                ) => {
                    if let (Some(first), Some(last)) = (node.children.first(), node.children.last())
                    {
                        self.inline.push(range.clone());
                        self.bytes[range.start..first.range.start].fill(Byte::Inline);
                        self.bytes[last.range.end..range.end].fill(Byte::Inline);
                    }
                }
                Event::Code(_) => {
                    self.inline.push(range.clone());
                    // Keep spaces dropped at a soft wrap as layout. A
                    // partial drag across the wrap needs those spaces too.
                    for kind in &mut self.bytes[range] {
                        if *kind != Byte::Layout {
                            *kind = Byte::Inline;
                        }
                    }
                }
                Event::Start(Tag::HtmlBlock) => {
                    for comment in comments(raw) {
                        self.bytes[range.start + comment.start..range.start + comment.end]
                            .fill(Byte::Hidden);
                    }
                }
                Event::Start(Tag::Heading { .. } | Tag::BlockQuote(_) | Tag::Table(_)) => {
                    for (byte, value) in raw.bytes().zip(&mut self.bytes[range]) {
                        if matches!(byte, b'#' | b'>' | b'=' | b'-' | b'|' | b':') {
                            *value = Byte::Layout;
                        }
                    }
                }
                Event::Start(Tag::Item) => {
                    if let Some(marker) = source_list_marker(
                        raw,
                        raw.trim_start().starts_with(|ch: char| ch.is_ascii_digit()),
                    ) {
                        let end = range.start + raw.len() - raw.trim_start().len() + marker.len();
                        self.bytes[range.start..end].fill(Byte::Layout);
                    }
                }
                Event::TaskListMarker(_) => self.bytes[range].fill(Byte::Layout),
                Event::HardBreak => self.bytes[range].fill(Byte::Layout),
                Event::Text(_)
                    if range.start > 0 && self.text.as_bytes()[range.start - 1] == b'\\' =>
                {
                    self.bytes[range.start - 1] = Byte::Layout;
                }
                Event::InlineHtml(_) if raw.starts_with("<!--") => {
                    // A comment can sit between a visible cell and its
                    // outer pipe. Skip it when finding the line boundary.
                    self.bytes[range].fill(Byte::Comment);
                }
                Event::Html(_) if raw.starts_with("<!--") => {
                    self.bytes[range].fill(Byte::Hidden);
                }
                _ => {}
            }
            self.syntax(&node.children);
        }
    }

    /// Row selection slices the displayed text at grapheme boundaries.
    /// Reject an endpoint inside a placeholder even if the same byte
    /// offset happens to be a character boundary in the original.
    fn plain_offset(&self, at: usize) -> Option<usize> {
        let count = self.plain_ends.partition_point(|&(end, _)| end <= at);
        if self
            .plain_ends
            .get(count)
            .is_some_and(|&(end, _)| end - at < '�'.len_utf8())
        {
            return None;
        }
        let (displayed, original) = self.plain_ends[..count].last().copied().unwrap_or_default();
        original.checked_add(at - displayed)
    }

    /// A drag over unformatted rows is contiguous, apart from their
    /// hard line breaks. Work only on selected text, even when the
    /// expanded inspection is many times larger than the viewport.
    fn selected_plain(&self, ranges: &[Range<usize>]) -> Option<String> {
        let mut first = self.plain_offset(ranges.first()?.start)?;
        let mut end = first;
        for range in ranges {
            let from = self.plain_offset(range.start)?;
            let to = self.plain_offset(range.end)?;
            if !self.text.get(end..from)?.bytes().all(|b| b == b'\n') {
                return None;
            }
            self.text.get(from..to)?;
            end = to;
        }
        if self.text.get(first..end)?.trim().is_empty() {
            return None;
        }
        let mut result = String::with_capacity(end - first);
        let index = self.tabs.partition_point(|&at| at < first);
        for &tab in &self.tabs[index..] {
            if tab + 4 > end {
                break;
            }
            result.push_str(self.text.get(first..tab)?);
            result.push('\t');
            first = tab + 4;
        }
        result.push_str(self.text.get(first..end)?);
        Some(result)
    }

    pub(crate) fn selected(&self, ranges: Vec<Range<usize>>) -> Option<String> {
        if self.bytes.is_empty() {
            return self.selected_plain(&ranges);
        }
        if ranges.is_empty() {
            return None;
        }
        let mut chosen = vec![false; self.text.len()];
        for range in ranges {
            self.text.get(range.clone())?;
            chosen[range].fill(true);
        }
        // A cell in a wrapped table can continue on the next screen row
        // after a different cell. Work in source order and never fill in
        // skipped portions of those cells.
        let mut start = chosen.iter().position(|&on| on)?;
        let mut end = chosen.iter().rposition(|&on| on)? + 1;
        for range in &self.inline {
            if range.start < end
                && range.end > start
                && chosen[range.clone()].iter().any(|&on| on)
                && self.bytes[range.clone()]
                    .iter()
                    .zip(&chosen[range.clone()])
                    .all(|(kind, on)| *kind != Byte::Drawn || *on)
            {
                for (kind, chosen) in self.bytes[range.clone()]
                    .iter()
                    .zip(&mut chosen[range.clone()])
                {
                    *chosen |= *kind == Byte::Inline;
                }
                start = start.min(range.start);
                end = end.max(range.end);
            }
        }
        let left = self.text[..start].rfind('\n').map_or(0, |at| at + 1);
        let right = self.text[end..]
            .find('\n')
            .map_or(self.text.len(), |at| end + at);
        let layout = |a, b| self.bytes[a..b].iter().all(|kind| *kind == Byte::Layout);
        let edge = |a, b| {
            self.bytes[a..b]
                .iter()
                .all(|kind| matches!(kind, Byte::Layout | Byte::Comment))
        };
        let whole = edge(left, start) && edge(end, right);
        let several = self.text[start..end].contains('\n');
        if (whole || several) && edge(left, start) {
            start = left;
            if layout(0, left) {
                start = 0;
            }
        }
        if (whole || several) && edge(end, right) {
            end = right;
            if layout(right, self.text.len()) {
                end = self.text.len();
            }
        }
        let mut output = String::new();
        let mut skip = 0;
        for (offset, ch) in self.text[start..end].char_indices() {
            let at = start + offset;
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if self.bytes[at] == Byte::Layout || chosen[at] {
                if ch == ' '
                    && at + 4 <= end
                    && self.tabs.binary_search(&at).is_ok()
                    && (at..at + 4).all(|i| self.bytes[i] == Byte::Layout || chosen[i])
                {
                    output.push('\t');
                    skip = 3;
                } else {
                    output.push(ch);
                }
            }
        }
        (!output.trim().is_empty()).then_some(output)
    }
}
