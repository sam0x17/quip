//! Styled, bounded Markdown previews for the interactive transcript.

pub(crate) mod copy;

use crate::{
    links::{self, RowLinks},
    palette::role,
    row_source::{RowSource, TableCell},
    transcript::safe_text,
};
use pulldown_cmark::{
    Alignment, CodeBlockKind, CowStr, Event, HeadingLevel, LinkType, Options, Parser, Tag,
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{borrow::Cow, cell::Cell, collections::VecDeque, ops::Range, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MAX_DEPTH: usize = 32;
// The parser pads sparse tables with empty cells. Bound the whole tree
// before copying any of it into the streaming cache.
const MAX_PREVIEW_NODES: usize = 16 * 1024;
pub(crate) const MAX_ROWS: usize = 4096;
const MAX_TABLE_CELLS: usize = 256 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MarkdownOptions {
    preserve_source_markers: bool,
    /// Chat uses open tables and colored emphasis. Command help keeps its boxed grid.
    chat: bool,
    text: Style,
    /// The terminal draws OSC 8 links, so a link's text carries its target instead of the
    /// target following it in parentheses.
    hyperlinks: bool,
}

impl MarkdownOptions {
    pub(crate) fn chat() -> Self {
        Self {
            chat: true,
            ..Self::default()
        }
    }

    pub(crate) fn user() -> Self {
        Self {
            preserve_source_markers: true,
            ..Self::chat()
        }
    }

    /// The upstream default text style: `text` is drawn over plain text only. Headings, quotes and code
    /// keep their own styles, as in the upstream `Markdown` with a default text color.
    pub(crate) fn text(self, text: Style) -> Self {
        Self { text, ..self }
    }

    /// Whether the terminal draws OSC 8 links. With them, a link's rows record its text's
    /// columns and target; without them, a link's target follows its text in parentheses unless
    /// the text already shows it, as the upstream `Markdown` draws links where its terminal has
    /// none.
    pub(crate) fn hyperlinks(self, hyperlinks: bool) -> Self {
        Self { hyperlinks, ..self }
    }
}

#[cfg(test)]
pub(crate) fn render_markdown(
    text: &str,
    width: u16,
    style: Style,
    options: MarkdownOptions,
) -> Vec<Line<'static>> {
    render_markdown_sourced(text, width, style, options).0
}

/// Rendered Markdown with source coordinates for selections. Generated borders and
/// padding have no source. Real fences, rules and table delimiters are preserved.
#[cfg(test)]
pub(crate) fn render_markdown_sourced(
    text: &str,
    width: u16,
    style: Style,
    options: MarkdownOptions,
) -> (Vec<Line<'static>>, Vec<RowSource>) {
    render_cached(text, width, style, options, None)
}

/// Cache only the last preview, at one width and one palette. Parse
/// again so a later setext underline, closing fence or link definition
/// can change an earlier block. Styling and wrapping are reusable only
/// when both the block's source and its parsed meaning are unchanged.
#[derive(Default)]
pub(crate) struct BlockCache {
    key: Option<(usize, Style, MarkdownOptions, u64)>,
    blocks: Vec<CachedBlock>,
    #[cfg(test)]
    rendered: usize,
}

struct CachedBlock {
    source: String,
    nodes: Vec<Node<'static>>,
    rows: Rows,
}

pub(crate) fn render_cached(
    text: &str,
    width: u16,
    style: Style,
    options: MarkdownOptions,
    cache: Option<&mut BlockCache>,
) -> (Vec<Line<'static>>, Vec<RowSource>) {
    let source = safe_text(text);
    if source.trim().is_empty() {
        return (Vec::new(), Vec::new());
    }
    let width = usize::from(width.max(1));
    let renderer = Renderer {
        source: &source,
        options,
        text: Cell::new(options.text),
        escapes: if options.preserve_source_markers {
            escape_offsets(&source)
        } else {
            Vec::new()
        },
    };
    let mut lines = match parse(&source) {
        Some(nodes) => {
            let mut lines = renderer.render_blocks(&nodes, width, style, true, cache);
            copy::Document::attach(text, &source, &nodes, &mut lines);
            lines
        }
        None => {
            if let Some(cache) = cache {
                cache.blocks.clear();
            }
            // A parser limit displays the sanitized source literally.
            // There is no hidden syntax, but a row limit can still hide
            // the tail, so only map a complete rendering.
            let mut cells = Cells::plain(Span::styled(source.clone(), style.patch(options.text)));
            cells.spell(0, 0..source.len());
            let mut lines = wrap(cells, width);
            if !lines.unmapped && lines.len() < MAX_ROWS {
                copy::Document::attach(text, &source, &[], &mut lines);
            }
            lines
        }
    };
    if lines.is_empty() {
        lines.push(Line::default());
    }
    (lines.lines, lines.sources)
}

#[derive(Clone, PartialEq)]
struct Node<'a> {
    event: Event<'a>,
    range: Range<usize>,
    children: Vec<Node<'a>>,
}

impl Node<'_> {
    fn owned(&self) -> Node<'static> {
        Node {
            event: self.event.clone().into_static(),
            range: self.range.clone(),
            children: self.children.iter().map(Node::owned).collect(),
        }
    }

    /// The source in `range` drawn as text: what a bare URL leaves of a node it runs into. Text
    /// is drawn from its source range, so the event holds none.
    fn raw(range: Range<usize>) -> Self {
        Self {
            event: Event::Text(CowStr::Borrowed("")),
            range,
            children: Vec::new(),
        }
    }
}

fn parse(source: &str) -> Option<Vec<Node<'_>>> {
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut stack: Vec<Node<'_>> = Vec::new();
    let mut nodes = Vec::new();
    let mut remaining = MAX_PREVIEW_NODES;
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        if !matches!(event, Event::End(_)) {
            remaining = remaining.checked_sub(1)?;
        }
        let node = match event {
            Event::Start(_) => {
                if stack.len() == MAX_DEPTH {
                    return None;
                }
                stack.push(Node {
                    event,
                    range,
                    children: Vec::new(),
                });
                continue;
            }
            Event::End(_) => stack.pop()?,
            _ => Node {
                event,
                range,
                children: Vec::new(),
            },
        };
        match stack.last_mut() {
            Some(parent) => parent.children.push(node),
            None => nodes.push(node),
        }
    }
    Some(nodes)
}

struct Renderer<'a> {
    source: &'a str,
    options: MarkdownOptions,
    /// The default text style where it applies: none inside headings and quotes.
    text: Cell<Style>,
    escapes: Vec<usize>,
}

/// Inline text being laid out: its styled spans and, beside each, the target of the link its
/// text belongs to.
#[derive(Default)]
struct Cells {
    spelling: copy::Spelling,
    spans: Vec<Span<'static>>,
    links: Vec<Option<Arc<str>>>,
}

impl Cells {
    /// One span of text outside any link.
    fn plain(span: Span<'static>) -> Self {
        Self {
            spelling: copy::Spelling {
                bytes: span.content.len(),
                ..Default::default()
            },
            spans: vec![span],
            links: vec![None],
        }
    }

    fn push(&mut self, text: &str, style: Style) {
        self.push_linked(text, style, None);
    }

    /// Add `text`, joining the last span when it has the same style and link.
    fn push_linked(&mut self, text: &str, style: Style, link: Option<&Arc<str>>) {
        if text.is_empty() {
            return;
        }
        if let (Some(last), Some(last_link)) = (self.spans.last_mut(), self.links.last())
            && last.style == style
            && last_link.as_ref() == link
        {
            self.spelling.bytes += text.len();
            last.content.to_mut().push_str(text);
            return;
        }
        self.push_span(text, style, link);
    }

    fn push_span(&mut self, text: &str, style: Style, link: Option<&Arc<str>>) {
        self.spelling.bytes += text.len();
        self.spans.push(Span::styled(text.to_owned(), style));
        self.links.push(link.cloned());
    }

    /// The row these cells make, with the columns of its links.
    fn into_row(self) -> (Line<'static>, RowLinks) {
        let links = links::row_links(
            self.spans
                .iter()
                .map(Span::width)
                .zip(self.links.iter().map(Option::as_ref)),
        );
        (Line::from(self.spans), links)
    }
}

/// Where inline text stands with respect to links.
#[derive(Clone, Copy)]
enum Within<'a> {
    /// Outside links, where bare URLs and e-mail addresses become links.
    Text,
    /// In a link's text, which carries the link's target while the terminal draws links.
    Link(Option<&'a Arc<str>>),
}

impl<'a> Within<'a> {
    fn target(self) -> Option<&'a Arc<str>> {
        match self {
            Self::Text => None,
            Self::Link(target) => target,
        }
    }
}

/// Rendered rows and where each one's text comes from.
#[derive(Clone, Default)]
struct Rows {
    lines: Vec<Line<'static>>,
    sources: Vec<RowSource>,
    /// A source span could not be matched to the drawn cells.
    unmapped: bool,
    /// Top-level blocks whose end or byte offsets are uncertain.
    /// Keep their visible spelling without discarding adjacent Markdown.
    plain_blocks: Vec<PlainBlock>,
}

#[derive(Clone)]
struct PlainBlock {
    rows: Range<usize>,
    source: Range<usize>,
}

impl Rows {
    fn len(&self) -> usize {
        self.lines.len()
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// A row of source text from its first column.
    fn push(&mut self, line: Line<'static>) {
        self.push_with(line, RowSource::default());
    }

    fn push_with(&mut self, line: Line<'static>, source: RowSource) {
        self.lines.push(line);
        self.sources.push(source);
    }

    /// A clipped plain paragraph has no delimiters to reconstruct. Keep
    /// its source only if the rows cover a contiguous prefix, apart from
    /// whitespace dropped on a wrap. Stop at the last drawn character.
    fn visible_prefix(&self, source: &str, node: &Node<'_>) -> Option<usize> {
        if self.unmapped
            || !matches!(node.event, Event::Start(Tag::Paragraph))
            || !node
                .children
                .iter()
                .all(|n| matches!(n.event, Event::Text(_) | Event::SoftBreak))
        {
            return None;
        }
        let mut end = node.range.start;
        for piece in self
            .sources
            .iter()
            .flat_map(|row| row.pieces.as_deref().unwrap_or_default())
        {
            if !source
                .get(end..piece.source.start)?
                .bytes()
                .all(|b| b.is_ascii_whitespace())
            {
                return None;
            }
            end = piece.source.end;
        }
        (end > node.range.start && end <= node.range.end).then_some(end)
    }

    fn truncate(&mut self, rows: usize) {
        self.lines.truncate(rows);
        self.sources.truncate(rows);
    }

    fn append(&mut self, other: &mut Self) {
        self.unmapped |= other.unmapped;
        self.lines.append(&mut other.lines);
        self.sources.append(&mut other.sources);
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = (&mut Line<'static>, &mut RowSource)> {
        self.lines.iter_mut().zip(&mut self.sources)
    }

    /// Every row as one without source text.
    fn synthetic(mut self) -> Self {
        self.sources.fill(RowSource::SYNTHETIC);
        self
    }
}

impl Renderer<'_> {
    fn blocks(&self, nodes: &[Node<'_>], width: usize, style: Style, outer: bool) -> Rows {
        self.render_blocks(nodes, width, style, outer, None)
    }

    fn render_blocks(
        &self,
        nodes: &[Node<'_>],
        width: usize,
        style: Style,
        outer: bool,
        mut cache: Option<&mut BlockCache>,
    ) -> Rows {
        if let Some(cache) = cache.as_deref_mut() {
            let key = (width, style, self.options, crate::palette::generation());
            if cache.key.replace(key) != Some(key) {
                cache.blocks.clear();
            }
        }
        let mut used = 0;
        let mut lines = Rows::default();
        let mut previous = None;
        let mut trailing_comment = false;
        let mut leading_comment = false;
        let mut index = 0;
        while index < nodes.len() && lines.len() < MAX_ROWS {
            let first = &nodes[index];
            let block = is_block(first);
            let start = index;
            index += 1;
            while !block && index < nodes.len() && !is_block(&nodes[index]) {
                index += 1;
            }
            let group = &nodes[start..index];
            let render = || {
                if block {
                    self.block(first, width, style)
                } else {
                    wrap(self.inline(group, style), width)
                }
            };
            let mut next = if let Some(cache) = cache.as_deref_mut() {
                let source = &self.source[first.range.start..nodes[index - 1].range.end];
                if !cache
                    .blocks
                    .get(used)
                    .is_some_and(|entry| entry.source == source && entry.nodes == group)
                {
                    // An append usually changes just the last block. On
                    // replacement forget the mismatched suffix.
                    cache.blocks.truncate(used);
                    cache.blocks.push(CachedBlock {
                        source: source.to_owned(),
                        nodes: group.iter().map(Node::owned).collect(),
                        rows: render(),
                    });
                    #[cfg(test)]
                    {
                        cache.rendered += 1;
                    }
                }
                used += 1;
                cache.blocks[used - 1].rows.clone()
            } else {
                render()
            };
            if next.is_empty() {
                leading_comment |= previous.is_none();
                trailing_comment = true;
                continue;
            }
            trailing_comment = false;
            let previous_end = lines.len();
            if let Some(prev) = previous {
                let prev: &Node<'_> = prev;
                let blank = self.blank_between(prev.range.end, first.range.start);
                let paragraph_before_list = matches!(prev.event, Event::Start(Tag::Paragraph))
                    && matches!(first.event, Event::Start(Tag::List(_)));
                let spaced = wants_spacing(prev) && !paragraph_before_list;
                if blank || spaced {
                    lines.push(Line::default());
                }
            } else if outer && !leading_comment && self.source[..first.range.start].contains('\n') {
                lines.push(Line::default());
            }
            next.truncate(MAX_ROWS - lines.len());
            if outer {
                // Keep the blank line between different copy modes with
                // the plain rows. The source mapping skips that block.
                if let Some(last) = lines.plain_blocks.last_mut()
                    && last.rows.end == previous_end
                {
                    last.rows.end = lines.sources.len();
                }
                let end = lines.len() + next.len();
                if end == MAX_ROWS
                    && let Some(stop) = next.visible_prefix(self.source, first)
                {
                    // Suppress the hidden suffix, which has no screen rows.
                    lines.plain_blocks.push(PlainBlock {
                        rows: end..end,
                        source: stop..self.source.len(),
                    });
                } else if next.unmapped || end == MAX_ROWS {
                    // At the row limit, later blocks have no rows at all.
                    // A failed mapping affects only the current block.
                    let source_end = if end == MAX_ROWS {
                        self.source.len()
                    } else {
                        nodes[index - 1].range.end
                    };
                    lines.plain_blocks.push(PlainBlock {
                        rows: previous_end..end,
                        source: first.range.start..source_end,
                    });
                }
            }
            lines.append(&mut next);
            previous = Some(&nodes[index - 1]);
        }
        if let Some(cache) = cache {
            cache.blocks.truncate(used);
        }
        if outer
            && lines.len() < MAX_ROWS
            && !trailing_comment
            && previous.is_some_and(|last| self.blank_between(last.range.end, self.source.len()))
        {
            lines.push(Line::default());
        }
        lines
    }

    fn blank_between(&self, from: usize, to: usize) -> bool {
        let Some(gap) = self.source.get(from..to) else {
            return false;
        };
        // Block offsets can include one or more terminating newlines.
        let trailing = self.source.as_bytes()[..from]
            .iter()
            .rev()
            .take_while(|&&byte| matches!(byte, b' ' | b'\t' | b'\n'))
            .filter(|&&byte| byte == b'\n')
            .take(2)
            .count();
        gap.bytes().filter(|&byte| byte == b'\n').take(2).count() + trailing >= 2
    }

    fn block(&self, node: &Node<'_>, width: usize, style: Style) -> Rows {
        match &node.event {
            Event::Start(Tag::Paragraph) => wrap(self.inline(&node.children, style), width),
            Event::Start(Tag::Heading { level, .. }) => {
                let heading_style = style.patch(role("mdHeading")).add_modifier(Modifier::BOLD);
                let heading_style = if *level == HeadingLevel::H1 {
                    heading_style.add_modifier(Modifier::UNDERLINED)
                } else {
                    heading_style
                };
                let mut cells = Cells::default();
                if *level as usize >= 3 {
                    cells.push(&format!("{} ", "#".repeat(*level as usize)), heading_style);
                }
                self.without_text(|| {
                    self.append_inline(
                        &node.children,
                        heading_style,
                        &mut cells,
                        &mut false,
                        Within::Text,
                    );
                });
                wrap(cells, width)
            }
            Event::Start(Tag::CodeBlock(kind)) => self.code(node, kind, width, style),
            Event::Start(Tag::BlockQuote(_)) => {
                let quote = style.patch(role("mdQuote")).add_modifier(Modifier::ITALIC);
                if width < 3 {
                    let mut lines =
                        self.without_text(|| self.blocks(&node.children, width, quote, false));
                    for (_, source) in lines.iter_mut() {
                        source.quote = source.quote.saturating_add(1);
                    }
                    return lines;
                }
                let mut lines =
                    self.without_text(|| self.blocks(&node.children, width - 2, quote, false));
                for (line, source) in lines.iter_mut() {
                    let border = if line.spans.is_empty() { "│" } else { "│ " };
                    line.spans
                        .insert(0, Span::styled(border, style.patch(role("mdQuoteBorder"))));
                    // The border is the quote's, which a copy over several lines spells `> `.
                    let mut shifted = std::mem::take(source).shifted(border.width() as u16);
                    shifted.quote = shifted.quote.saturating_add(1);
                    *source = shifted;
                }
                lines
            }
            Event::Start(Tag::List(_)) => self.list(node, width, style, 0, 0),
            Event::Start(Tag::Table(columns)) => self.table(node, columns, width, style),
            Event::Start(Tag::HtmlBlock) => {
                let raw = &self.source[node.range.clone()];
                let mut cells = Cells::default();
                let mut rest = 0;
                for skip in comments(raw).chain(std::iter::once(raw.len()..raw.len())) {
                    let text = &raw[rest..skip.start];
                    let visible = if cells.spelling.bytes == 0 {
                        text.trim_start()
                    } else {
                        text
                    };
                    let start = node.range.start + skip.start - visible.len();
                    let visible = if skip.start == raw.len() {
                        visible.trim_end()
                    } else {
                        visible
                    };
                    let before = cells.spelling.bytes;
                    cells.push(visible, self.text_style(style));
                    cells.spell(before, start..start + visible.len());
                    rest = skip.end;
                }
                if cells.spelling.bytes == 0 {
                    Rows::default()
                } else {
                    wrap(cells, width)
                }
            }
            Event::Rule => {
                let mut rule = Cells::plain(Span::styled(
                    "─".repeat(width.min(80)),
                    style.patch(role("mdCodeBlockBorder")),
                ));
                rule.spell(0, node.range.clone());
                wrap(rule, width)
            }
            _ => wrap(self.inline(std::slice::from_ref(node), style), width),
        }
    }

    /// Render without the default text style, as upstream does inside headings and quotes.
    fn without_text<R>(&self, render: impl FnOnce() -> R) -> R {
        let text = self.text.replace(Style::default());
        let rendered = render();
        self.text.set(text);
        rendered
    }

    /// The style of plain text drawn in `style`.
    fn text_style(&self, style: Style) -> Style {
        style.patch(self.text.get())
    }

    fn inline(&self, nodes: &[Node<'_>], style: Style) -> Cells {
        let mut cells = Cells::default();
        self.append_inline(nodes, style, &mut cells, &mut false, Within::Text);
        cells
    }

    fn append_inline(
        &self,
        nodes: &[Node<'_>],
        style: Style,
        cells: &mut Cells,
        drop_space: &mut bool,
        within: Within<'_>,
    ) {
        let text_style = self.text_style(style);
        let link = within.target();
        // Where this inline content's source ends: a bare URL in it stops there.
        let limit = nodes.last().map_or(0, |node| node.range.end);
        // The nodes still to draw: the parser's own, until a bare URL runs on into some of them
        // and leaves what is left of them.
        let mut queue: VecDeque<Cow<'_, Node<'_>>> = nodes.iter().map(Cow::Borrowed).collect();
        while let Some(node) = queue.pop_front() {
            let raw = &self.source[node.range.clone()];
            let before = cells.spelling.bytes;
            let mut origin = node.range.clone();
            match &node.event {
                Event::Start(Tag::Link {
                    link_type,
                    dest_url,
                    ..
                }) => {
                    self.link(&node, *link_type, dest_url, style, cells, drop_space);
                    continue;
                }
                Event::Start(tag) => {
                    let nested = match tag {
                        Tag::Emphasis => style.add_modifier(Modifier::ITALIC),
                        Tag::Strong if self.options.chat && matches!(within, Within::Text) => {
                            style.patch(role("mdHeading")).add_modifier(Modifier::BOLD)
                        }
                        Tag::Strong => style.add_modifier(Modifier::BOLD),
                        Tag::Strikethrough if raw.starts_with("~~") => {
                            style.add_modifier(Modifier::CROSSED_OUT)
                        }
                        Tag::Strikethrough => {
                            cells.push_linked(raw, text_style, link);
                            cells.spell(before, origin);
                            continue;
                        }
                        _ => style,
                    };
                    self.append_inline(&node.children, nested, cells, drop_space, within);
                    continue;
                }
                Event::Text(_) => {
                    // Text that the parser split, at an escape or a delimiter that opened
                    // nothing, is one run of source again, where a bare link can cross the split.
                    let mut text = String::new();
                    let mut last = node.range.clone();
                    self.push_source(&mut text, &last, drop_space);
                    while let Some(next) = queue.front()
                        && matches!(next.event, Event::Text(_))
                        && self.continues(&last, &next.range)
                    {
                        last = next.range.clone();
                        queue.pop_front();
                        self.push_source(&mut text, &last, drop_space);
                    }
                    origin = last.end - text.len()..last.end;
                    match within {
                        Within::Text => {
                            let url_end =
                                self.push_autolinked(cells, &text, style, last.end, limit);
                            if let Some(covered) = url_end {
                                skip_covered(&mut queue, covered);
                            }
                            continue;
                        }
                        Within::Link(target) => cells.push_linked(&text, text_style, target),
                    }
                }
                Event::Code(text) => {
                    cells.push_linked(text, style.patch(role("mdCode")), link);
                    let fence = raw.bytes().take_while(|&b| b == b'`').count();
                    let inside = raw
                        .get(fence..raw.len().saturating_sub(fence))
                        .unwrap_or("");
                    origin.start += fence + usize::from(inside.len() > text.len());
                    origin.end = origin.start + text.len();
                }
                Event::InlineHtml(_) | Event::Html(_) if raw.starts_with("<!--") => {
                    *drop_space = cells
                        .spans
                        .last()
                        .is_none_or(|span| span.content.ends_with([' ', '\t']));
                }
                Event::InlineHtml(_) | Event::Html(_) => cells.push_linked(raw, text_style, link),
                Event::SoftBreak | Event::HardBreak => cells.push_linked("\n", text_style, link),
                Event::TaskListMarker(_) => {}
                _ => cells.push_linked(raw, text_style, link),
            }
            cells.spell(before, origin);
        }
    }

    /// Add the source of a text node in `range` to `text`.
    fn push_source(&self, text: &mut String, range: &Range<usize>, drop_space: &mut bool) {
        // Offset events skip the backslash in escaped punctuation and keep an entity's raw range.
        if self.escapes.binary_search(&range.start).is_ok() {
            text.push('\\');
        }
        let raw = &self.source[range.clone()];
        text.push_str(if std::mem::take(drop_space) {
            raw.trim_start_matches([' ', '\t'])
        } else {
            raw
        });
    }

    /// Whether a text node in source range `next` takes up the source where one in `previous`
    /// ends, after an escape's backslash or not.
    fn continues(&self, previous: &Range<usize>, next: &Range<usize>) -> bool {
        next.start == previous.end
            || (next.start == previous.end + 1 && self.escapes.binary_search(&next.start).is_ok())
    }

    /// The upstream `link` token: its text in `mdLink`, underlined. While the terminal draws
    /// links, a valid target goes with the text. Otherwise the target follows in `mdLinkUrl`,
    /// in parentheses, unless the link's source text is the target, or its address after
    /// `mailto:`.
    fn link(
        &self,
        node: &Node<'_>,
        link_type: LinkType,
        destination: &str,
        style: Style,
        cells: &mut Cells,
        drop_space: &mut bool,
    ) {
        let target = if link_type == LinkType::Email && !destination.starts_with("mailto:") {
            format!("mailto:{destination}")
        } else {
            destination.to_owned()
        };
        let linked = (self.options.hyperlinks && links::valid_target(&target))
            .then(|| Arc::<str>::from(target.as_str()));
        let link_style = style
            .patch(role("mdLink"))
            .add_modifier(Modifier::UNDERLINED);
        self.append_inline(
            &node.children,
            link_style,
            cells,
            drop_space,
            Within::Link(linked.as_ref()),
        );
        if linked.is_none() {
            let text = match (node.children.first(), node.children.last()) {
                (Some(first), Some(last)) => &self.source[first.range.start..last.range.end],
                _ => "",
            };
            let before = cells.spelling.bytes;
            self.link_suffix(cells, text, &target, style);
            // On terminals without hyperlinks an inline URL occupies real
            // cells of its own. Include only the selected portion of it.
            if cells.spelling.bytes > before
                && let Some(last) = node.children.last()
                && let Some(rest) = self.source.get(last.range.end..node.range.end)
                && let Some(url) = rest.strip_prefix("](").and_then(|s| s.strip_suffix(')'))
            {
                // Map the parentheses separately. Even if the parser
                // normalized the URL, its visible suffix must be selected
                // before a whole-link copy can add the destination.
                let open = last.range.end + 1;
                let close = node.range.end - 1;
                let start = before + 2;
                let end = start + target.len();
                cells.map_part(start - 1..start, open..open + 1);
                let raw = url.trim_start();
                let raw = raw.strip_prefix('<').unwrap_or(raw);
                let at = open + 1 + url.len() - raw.len();
                if let Some(len) = cells.spell_escaped(start, &target, at, raw, true) {
                    debug_assert!(at + len <= close);
                } else {
                    // For other normalizations require a complete selection
                    // before restoring the original destination.
                    let raw = raw
                        .split_ascii_whitespace()
                        .next()
                        .unwrap_or_default()
                        .trim_end_matches('>');
                    cells.map_part(start..end, at..at + raw.len());
                }
                cells.map_part(end..end + 1, close..close + 1);
            }
        }
    }

    /// Text outside links, where bare URLs and e-mail addresses are drawn as the upstream
    /// GFM autolinks are: as links, whose target follows a `www.` address in parentheses
    /// while the terminal draws no links.
    ///
    /// `text` is the source that ends at byte `end`, in inline content that ends at byte
    /// `limit`. The upstream parser takes a URL before the emphasis, strikethrough, code or
    /// escape inside it, so a URL that runs on past `end` is drawn whole from the source, and
    /// the byte where it ends is returned.
    fn push_autolinked(
        &self,
        cells: &mut Cells,
        text: &str,
        style: Style,
        end: usize,
        limit: usize,
    ) -> Option<usize> {
        let text_style = self.text_style(style);
        let link_style = self.text_style(
            style
                .patch(role("mdLink"))
                .add_modifier(Modifier::UNDERLINED),
        );
        let base = end - text.len();
        let draw = |cells: &mut Cells, shown: &str, target: &str, raw: Range<usize>| {
            let before = cells.spelling.bytes;
            let linked = (self.options.hyperlinks && links::valid_target(target))
                .then(|| Arc::<str>::from(target));
            cells.push_linked(shown, link_style, linked.as_ref());
            cells.spell(before, raw);
            if linked.is_none() {
                self.link_suffix(cells, shown, target, style);
            }
        };
        let mut found = links::autolinks(text);
        let mut beyond = None;
        if let Some(last) = found.last_mut()
            && let Some(url) = self.url_through(text, last, end, limit)
        {
            if url.range.end > end {
                beyond = found.pop().map(|last| (last.range.start, url));
            } else {
                last.range.end = text.len() - (end - url.range.end);
                last.target = url.target;
            }
        }
        let mut from = 0;
        for found in found {
            let before = cells.spelling.bytes;
            cells.push(&text[from..found.range.start], text_style);
            cells.spell(before, base + from..base + found.range.start);
            draw(
                cells,
                &text[found.range.clone()],
                &found.target,
                base + found.range.start..base + found.range.end,
            );
            from = found.range.end;
        }
        let before = cells.spelling.bytes;
        let Some((start, url)) = beyond else {
            cells.push(&text[from..], text_style);
            cells.spell(before, base + from..end);
            return None;
        };
        cells.push(&text[from..start], text_style);
        cells.spell(before, base + from..base + start);
        draw(
            cells,
            &self.source[url.range.clone()],
            &url.target,
            url.range.clone(),
        );
        Some(url.range.end)
    }

    /// The URL that `last`, the last bare link found in `text`, starts in the source, when its
    /// text runs to `end`, where `text` ends, and the source goes on before `limit` with
    /// neither a space nor `<`, either of which would end it there.
    fn url_through(
        &self,
        text: &str,
        last: &links::Autolink,
        end: usize,
        limit: usize,
    ) -> Option<links::Autolink> {
        if last.target.starts_with("mailto:") {
            return None;
        }
        let tail = &text[last.range.start..];
        let start = end.checked_sub(tail.len())?;
        let next = self.source.get(end..limit)?.chars().next()?;
        if tail.contains(links::ends_url)
            || links::ends_url(next)
            || self.source.get(start..end) != Some(tail)
        {
            return None;
        }
        links::url_at(&self.source[..limit], start)
    }

    /// ` (target)` after a link drawn without its target, unless `text` already shows it.
    fn link_suffix(&self, cells: &mut Cells, text: &str, target: &str, style: Style) {
        let address = target.strip_prefix("mailto:").unwrap_or(target);
        if text != target && text != address {
            cells.push(&format!(" ({target})"), style.patch(role("mdLinkUrl")));
        }
    }

    fn code(&self, node: &Node<'_>, kind: &CodeBlockKind<'_>, width: usize, style: Style) -> Rows {
        let mut content = String::new();
        for child in &node.children {
            if let Event::Text(text) = &child.event {
                content.push_str(text);
            }
        }
        let language = match kind {
            CodeBlockKind::Fenced(_) => {
                let raw = self.source[node.range.clone()]
                    .lines()
                    .next()
                    .unwrap_or_default();
                let opening = raw.trim_start();
                let marker = opening.bytes().next().unwrap_or(b'`');
                let marker_len = opening.bytes().take_while(|&byte| byte == marker).count();
                // Only suppress an unfinished marker at the end of the
                // body. Once the outer fence closes, a shorter run on the
                // preceding line belongs to the example itself.
                if node.range.end == self.source.len()
                    && node
                        .children
                        .last()
                        .is_some_and(|last| last.range.end == node.range.end)
                    && !self.source.ends_with('\n')
                    && let Some(tail) = content.trim_end_matches('\n').rsplit('\n').next()
                    && !tail.is_empty()
                    && tail.len() < marker_len
                    && tail.bytes().all(|byte| byte == marker)
                {
                    content.truncate(content.trim_end_matches('\n').len() - tail.len());
                }
                unescape_punctuation(opening[marker_len..].trim())
            }
            CodeBlockKind::Indented => String::new(),
        };
        let border = style.patch(role("mdCodeBlockBorder"));
        let mut offset = node.range.start;
        let mut physical = self.source[node.range.clone()]
            .split_inclusive('\n')
            .map(|line| {
                let start = offset;
                offset += line.len();
                start..start + line.trim_end_matches('\n').len()
            });
        let mut opening = Cells::plain(Span::styled(format!("```{language}"), border));
        let fenced = matches!(kind, CodeBlockKind::Fenced(_));
        if fenced && let Some(range) = physical.next() {
            let raw = &self.source[range.clone()];
            let info = raw.trim_start().trim_start_matches(['~', '`']).trim_start();
            let start = range.end - info.len();
            opening.spell_fence(range.start..start);
            opening.spell_escaped(3, &language, start, info, false);
        }
        let mut lines = wrap(opening, width);
        if !fenced {
            lines = lines.synthetic();
        }
        let has_body = !content.is_empty();
        let content = content.strip_suffix('\n').unwrap_or(&content);
        for line in crate::transcript::fenced_lines(&language, content) {
            if lines.len() == MAX_ROWS {
                break;
            }
            let mut cells = Cells::plain(Span::styled("  ", style.patch(role("mdCodeBlock"))));
            for span in line {
                cells.push(&span.content, style.patch(span.style));
            }
            if has_body && let Some(range) = physical.next() {
                let len = cells.spelling.bytes - 2;
                if range.len() >= len {
                    cells.spell(2, range.end - len..range.end);
                }
            }
            let mut next = wrap(cells, width);
            // The first row's two-column indent is the block's, not the code's. When the
            // code's first word did not fit beside the indent, the wrap dropped the indent
            // from the screen, the code's own with it, and a copy puts the code's back.
            if let Some(first) = next.sources.first_mut() {
                if first.lead >= 2 {
                    first.lead -= 2;
                } else {
                    first.start = 2.min(width as u16);
                }
            }
            next.truncate(MAX_ROWS - lines.len());
            lines.append(&mut next);
        }
        if lines.len() < MAX_ROWS {
            let mut closing = Cells::plain(Span::styled("```", border));
            let range = physical.next().filter(|raw| {
                let closing = self.source[raw.clone()].trim();
                fenced && (closing.ends_with("```") || closing.ends_with("~~~"))
            });
            if let Some(range) = range.clone() {
                closing.spell_fence(range);
            }
            let mut closing = wrap(closing, width);
            if range.is_none() {
                closing = closing.synthetic();
            }
            closing.truncate(MAX_ROWS - lines.len());
            lines.append(&mut closing);
        }
        lines
    }

    /// A list `depth` lists deep, whose items the source nests under `nest` columns of the
    /// markers of the items around it.
    fn list(&self, node: &Node<'_>, width: usize, style: Style, depth: usize, nest: u16) -> Rows {
        let Event::Start(Tag::List(start)) = node.event else {
            return Rows::default();
        };
        let loose = node
            .children
            .windows(2)
            .any(|items| self.blank_between(items[0].range.end, items[1].range.start))
            || node.children.iter().any(|item| {
                item.children
                    .windows(2)
                    .any(|parts| self.blank_between(parts[0].range.end, parts[1].range.start))
            });
        let mut lines = Rows::default();
        for (index, item) in node.children.iter().enumerate() {
            if lines.len() == MAX_ROWS {
                break;
            }
            if loose && index > 0 {
                lines.push(Line::default());
            }
            let raw = &self.source[item.range.clone()];
            let marker = if self.options.preserve_source_markers {
                source_list_marker(raw, start.is_some())
            } else {
                None
            };
            let mut marker = marker.map_or_else(
                || start.map_or_else(|| "-".to_owned(), |n| format!("{}.", n + index as u64)),
                str::to_owned,
            );
            marker.push(' ');
            // A list in this item is nested under its marker, as its source indents it.
            let inner_nest = nest.saturating_add(marker.width() as u16);
            if let Some(checked) = task_marker(&item.children) {
                marker.push_str(if checked { "[x] " } else { "[ ] " });
            }
            let indent = (depth * 4).min(width.saturating_sub(1));
            let prefix = format!("{}{marker}", " ".repeat(indent));
            let prefix_width = prefix.len().min(width.saturating_sub(1));
            let item_width = width - prefix_width;
            let mut pending = true;
            let mut from = 0;
            while from < item.children.len() && lines.len() < MAX_ROWS {
                let next_list = item.children[from..]
                    .iter()
                    .position(|child| matches!(child.event, Event::Start(Tag::List(_))))
                    .map_or(item.children.len(), |offset| from + offset);
                let mut next = if from == next_list {
                    from += 1;
                    pending = false;
                    self.list(
                        &item.children[next_list],
                        width,
                        style,
                        depth + 1,
                        inner_nest,
                    )
                } else {
                    let mut body =
                        self.blocks(&item.children[from..next_list], item_width, style, false);
                    from = next_list;
                    for (line, source) in body.iter_mut() {
                        // The item's marker is part of its text, while its indent, and that of
                        // its later rows, is not. A copy indents the item as its source nests
                        // it instead.
                        let inner = std::mem::take(source);
                        let lead = if pending {
                            let decoration = inner.start;
                            *source = RowSource {
                                start: indent as u16,
                                hole: if decoration > 0 {
                                    let marker = prefix_width as u16;
                                    (marker, marker.saturating_add(decoration))
                                } else {
                                    (0, 0)
                                },
                                nest: Some(nest),
                                ..inner.shifted(prefix_width as u16)
                            };
                            Span::styled(
                                prefix[..prefix_width].to_owned(),
                                style.patch(role("mdListBullet")),
                            )
                        } else {
                            *source = inner.shifted(prefix_width as u16);
                            Span::styled(" ".repeat(prefix_width), style)
                        };
                        line.spans.insert(0, lead);
                        pending = false;
                    }
                    body
                };
                next.truncate(MAX_ROWS - lines.len());
                lines.append(&mut next);
            }
            if pending && lines.len() < MAX_ROWS {
                lines.push_with(
                    Line::styled(
                        prefix.trim_end()[..prefix.trim_end().len().min(width)].to_owned(),
                        style.patch(role("mdCode")),
                    ),
                    RowSource {
                        nest: Some(nest),
                        ..RowSource::from(indent as u16)
                    },
                );
            }
        }
        lines
    }
}

/// Drop from the front of `queue` the source that a bare URL drawn up to byte `covered` took:
/// the nodes it took whole, and the start of the node it ends in. As the upstream parser took
/// the URL first, what is left of that node is drawn as the parser finds it after the URL: a
/// leaf's rest as source text, and a container's opening rest, its children and its closing
/// delimiter each in turn, the delimiters as source text.
fn skip_covered<'n, 'e>(queue: &mut VecDeque<Cow<'n, Node<'e>>>, covered: usize) {
    while let Some(node) = queue.pop_front() {
        if node.range.end <= covered {
            continue;
        }
        if node.range.start >= covered {
            queue.push_front(node);
            return;
        }
        let Cow::Borrowed(container) = node else {
            queue.push_front(Cow::Owned(Node::raw(covered..node.range.end)));
            return;
        };
        let (Some(first), Some(last)) = (container.children.first(), container.children.last())
        else {
            queue.push_front(Cow::Owned(Node::raw(covered..container.range.end)));
            return;
        };
        let close = last.range.end.max(covered)..container.range.end;
        if !close.is_empty() {
            queue.push_front(Cow::Owned(Node::raw(close)));
        }
        for child in container.children.iter().rev() {
            queue.push_front(Cow::Borrowed(child));
        }
        if covered < first.range.start {
            queue.push_front(Cow::Owned(Node::raw(covered..first.range.start)));
        }
    }
}

fn is_block(node: &Node<'_>) -> bool {
    matches!(
        node.event,
        Event::Rule
            | Event::Start(
                Tag::Paragraph
                    | Tag::Heading { .. }
                    | Tag::BlockQuote(_)
                    | Tag::CodeBlock(_)
                    | Tag::HtmlBlock
                    | Tag::List(_)
                    | Tag::Table(_)
            )
    )
}

fn wants_spacing(node: &Node<'_>) -> bool {
    is_block(node) && !matches!(node.event, Event::Start(Tag::List(_) | Tag::HtmlBlock))
}

fn escape_offsets(source: &str) -> Vec<usize> {
    let mut chars = source.char_indices();
    let mut offsets = Vec::new();
    while let Some((_, ch)) = chars.next() {
        if ch == '\\'
            && let Some((offset, next)) = chars.clone().next()
            && next.is_ascii_punctuation()
        {
            offsets.push(offset);
            chars.next();
        }
    }
    offsets
}

fn unescape_punctuation(source: &str) -> String {
    let mut chars = source.chars().peekable();
    let mut text = String::new();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek().is_some_and(char::is_ascii_punctuation) {
            text.extend(chars.next());
        } else {
            text.push(ch);
        }
    }
    text
}

/// Byte ranges suppressed by the HTML block renderer, including any
/// whitespace in a comment and the rest of an unterminated comment.
fn comments(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let start = offset + text[offset..].find("<!--")?;
        let after = start + 4;
        offset = text[after..]
            .find("-->")
            .map_or(text.len(), |at| after + at + 3);
        Some(start..offset)
    })
}

fn source_list_marker(raw: &str, ordered: bool) -> Option<&str> {
    let raw = raw.trim_start_matches(' ');
    if ordered {
        let digits = raw.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0 && matches!(raw.as_bytes().get(digits), Some(b'.' | b')')))
            .then(|| &raw[..=digits])
    } else {
        raw.starts_with(['-', '+', '*']).then(|| &raw[..1])
    }
}

fn task_marker(nodes: &[Node<'_>]) -> Option<bool> {
    let first = nodes.first()?;
    match first.event {
        Event::TaskListMarker(checked) => Some(checked),
        Event::Start(Tag::Paragraph) => task_marker(&first.children),
        _ => None,
    }
}

impl Renderer<'_> {
    fn table(&self, node: &Node<'_>, alignments: &[Alignment], width: usize, style: Style) -> Rows {
        let columns = alignments.len();
        if columns == 0 {
            return self.raw_table(node, width, style);
        }
        let chat = self.options.chat;
        // Each rule extends one cell beyond the text. Leave two cells
        // between rules, reducing the gap first on narrow terminals.
        let (left, gap, right) = if !chat {
            ("│ ", " │ ", " │")
        } else if width >= columns * 5 - 2 {
            (" ", "    ", " ")
        } else {
            (" ", "   ", " ")
        };
        let gap_width = gap.width();
        let frame = left.width() + gap_width * (columns - 1) + right.width();
        if width < frame + columns {
            return self.raw_table(node, width, style);
        }
        let mut natural = vec![1; columns];
        let mut minimum = vec![1; columns];
        let mut floors = vec![1; columns];
        let cells: Vec<_> = node
            .children
            .iter()
            .map(|row| {
                let cell_style = if matches!(row.event, Event::Start(Tag::TableHead)) {
                    let header = if chat {
                        style.patch(role("mdHeading"))
                    } else {
                        style
                    };
                    header.add_modifier(Modifier::BOLD)
                } else {
                    style
                };
                row.children
                    .iter()
                    .take(columns)
                    .enumerate()
                    .map(|(i, cell)| {
                        let content = self.inline(&cell.children, cell_style);
                        let plain: String = content
                            .spans
                            .iter()
                            .map(|span| span.content.as_ref())
                            .collect();
                        let longest = plain
                            .split_whitespace()
                            .map(UnicodeWidthStr::width)
                            .max()
                            .unwrap_or(1);
                        // Wrapping may split a word, but each grapheme still
                        // needs to fit intact, including in the last column.
                        for span in &content.spans {
                            if !span.content.is_ascii() {
                                for glyph in span.content.graphemes(true) {
                                    floors[i] = floors[i].max(glyph.width());
                                }
                            }
                        }
                        minimum[i] = minimum[i].max(longest.min(30)).max(floors[i]);
                        natural[i] = natural[i].max(plain.width()).max(minimum[i]);
                        content
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let available = width - frame;
        let Some(widths) = table_widths(natural, minimum, &floors, available) else {
            return self.raw_table(node, width, style);
        };
        let table_width = widths.iter().sum::<usize>() + frame;
        // Delimiters can be the only source on a row. Record their
        // position so a selection ending here stops before the next block.
        let layout = |start: usize, line: &str| {
            (!line.is_empty() && line.bytes().all(|b| matches!(b, b'|' | b'-' | b':' | b' ')))
                .then_some(copy::Piece {
                    columns: 0..table_width as u16,
                    source: start..start + line.len(),
                })
        };
        let mut rows = Rows::default();
        if !chat {
            rows.push_with(
                table_border(&widths, ['┌', '┬', '┐'], style),
                RowSource::SYNTHETIC,
            );
        }
        let separator = |heading| {
            if !chat {
                return table_border(&widths, ['├', '┼', '┤'], style);
            }
            let mut rule = String::new();
            for (i, &width) in widths.iter().enumerate() {
                if i > 0 {
                    rule.extend(std::iter::repeat_n(' ', gap_width - 2));
                }
                rule.extend(std::iter::repeat_n(
                    if heading { '━' } else { '─' },
                    width + 2,
                ));
            }
            Line::styled(rule, style.patch(role("mdHr")).add_modifier(Modifier::DIM))
        };
        let body_rule = separator(false);
        for (row_index, row) in cells.into_iter().enumerate() {
            if row_index != 0 {
                rows.push_with(
                    if row_index == 1 {
                        separator(true)
                    } else {
                        body_rule.clone()
                    },
                    RowSource::SYNTHETIC,
                );
            }
            let mut wrapped: Vec<_> = row
                .into_iter()
                .zip(&widths)
                .map(|(cell, &width)| {
                    let cell = wrap(cell, width);
                    rows.unmapped |= cell.unmapped;
                    cell.lines.into_iter().zip(cell.sources)
                })
                .collect();
            let height = wrapped
                .iter()
                .map(ExactSizeIterator::len)
                .max()
                .unwrap_or(1);
            if rows.len() + height + 1 > MAX_ROWS
                || (rows.len() + height + 1) * table_width > MAX_TABLE_CELLS
            {
                return self.raw_table(node, width, style);
            }
            for line_index in 0..height {
                let mut output = vec![Span::styled(left, style)];
                // Each cell's columns, which a copy takes without the borders.
                let mut sourced = Vec::with_capacity(widths.len());
                let mut links = Vec::new();
                let mut pieces = Vec::new();
                let mut column = left.width();
                for (index, &width) in widths.iter().enumerate() {
                    let mut padding = width;
                    let mut wraps = None;
                    if let Some((line, source)) = wrapped.get_mut(index).and_then(Iterator::next) {
                        padding -= line.width();
                        let indent = match alignments[index] {
                            Alignment::Right if chat => padding,
                            Alignment::Center if chat => padding / 2,
                            _ => 0,
                        };
                        let start = (column + indent) as u16;
                        padding -= indent;
                        push(&mut output, &" ".repeat(indent), style);
                        output.extend(line.spans);
                        wraps = source.wraps;
                        if let Some(parts) = source.pieces {
                            pieces.extend(parts.iter().map(|piece| piece.shifted(start)));
                        }
                        links.extend(
                            source
                                .links
                                .iter()
                                .flat_map(|cell| cell.iter())
                                .map(|link| link.shifted(start)),
                        );
                    }
                    sourced.push(TableCell {
                        columns: (column as u16, (column + width) as u16),
                        wraps,
                    });
                    column += width + gap_width;
                    let pad_style = if row_index == 0 {
                        style.add_modifier(Modifier::BOLD)
                    } else {
                        style
                    };
                    push(&mut output, &" ".repeat(padding), pad_style);
                    push(
                        &mut output,
                        if index + 1 == columns { right } else { gap },
                        style,
                    );
                }
                if pieces.is_empty() && height == 1 {
                    let range = node.children[row_index].range.clone();
                    let raw = self.source[range.clone()].trim_end_matches('\n');
                    pieces.extend(layout(range.start, raw));
                }
                rows.push_with(
                    Line::from(output),
                    RowSource {
                        // The rows of one table row make one line of a copy.
                        wraps: (line_index + 1 < height).then_some(0),
                        cells: Some(sourced.into()),
                        pieces: (!pieces.is_empty()).then(|| pieces.into()),
                        links: (!links.is_empty()).then(|| links.into()),
                        ..RowSource::default()
                    },
                );
            }
        }
        // A table with only a header still has a real alignment row.
        // The usual gap between two data rows has no Markdown source.
        if node.children.len() == 1 {
            let mut rule = RowSource::SYNTHETIC;
            let raw = &self.source[node.range.clone()];
            if let Some((_, rest)) = raw.split_once('\n')
                && let Some(line) = rest.lines().next()
                && let Some(piece) = layout(node.range.end - rest.len(), line)
            {
                rule.pieces = Some(Arc::from([piece]));
            }
            rows.push_with(separator(true), rule);
        }
        if !chat {
            rows.push_with(
                table_border(&widths, ['└', '┴', '┘'], style),
                RowSource::SYNTHETIC,
            );
        }
        rows
    }

    fn raw_table(&self, node: &Node<'_>, width: usize, style: Style) -> Rows {
        // Fallback rows keep their source spelling. Skip only parsed
        // comments so examples inside inline code stay visible.
        let mut cells = Cells::default();
        let mut start = node.range.start;
        let end = start + self.source[node.range.clone()].trim_end_matches('\n').len();
        let mut pending = vec![node];
        let mut append = |range: Range<usize>| {
            let before = cells.spelling.bytes;
            cells.push(&self.source[range.clone()], self.text_style(style));
            cells.spell(before, range);
        };
        while let Some(child) = pending.pop() {
            if matches!(child.event, Event::InlineHtml(_) | Event::Html(_))
                && self.source[child.range.clone()].starts_with("<!--")
            {
                append(start..child.range.start);
                start = child.range.end;
            }
            pending.extend(child.children.iter().rev());
        }
        append(start..end);
        wrap(cells, width)
    }
}

fn table_widths(
    natural: Vec<usize>,
    mut minimum: Vec<usize>,
    floors: &[usize],
    available: usize,
) -> Option<Vec<usize>> {
    let min_total = minimum.iter().sum::<usize>();
    if min_total > available {
        let required = floors.iter().sum::<usize>();
        let remaining = available.checked_sub(required)?;
        let weight_total = min_total - required;
        for (min, &floor) in minimum.iter_mut().zip(floors) {
            *min = floor + (*min - floor) * remaining / weight_total;
        }
        let leftover = available - minimum.iter().sum::<usize>();
        for min in minimum.iter_mut().take(leftover) {
            *min += 1;
        }
        return Some(minimum);
    }
    let total = natural.iter().sum::<usize>();
    if total <= available {
        return Some(natural);
    }
    let extra = available - min_total;
    for (min, natural) in minimum.iter_mut().zip(&natural) {
        *min += (*natural - *min) * extra / (total - min_total);
    }
    let mut remaining = available - minimum.iter().sum::<usize>();
    for (min, natural) in minimum.iter_mut().zip(natural) {
        if remaining == 0 {
            break;
        }
        if *min < natural {
            *min += 1;
            remaining -= 1;
        }
    }
    Some(minimum)
}

fn table_border(widths: &[usize], edges: [char; 3], style: Style) -> Line<'static> {
    let mut text = String::new();
    text.push(edges[0]);
    for (index, width) in widths.iter().enumerate() {
        text.extend(std::iter::repeat_n('─', width + 2));
        text.push(if index + 1 == widths.len() {
            edges[2]
        } else {
            edges[1]
        });
    }
    Line::styled(text, style)
}

fn push(cells: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = cells.last_mut().filter(|span| span.style == style) {
        last.content.to_mut().push_str(text);
    } else {
        cells.push(Span::styled(text.to_owned(), style));
    }
}

#[derive(Default)]
struct Segment {
    cells: Cells,
    width: usize,
    /// The last span can accept another ASCII token. Remember this here
    /// so each new word only scans its own bytes.
    join_ascii: bool,
}

impl Segment {
    fn push(&mut self, text: &str, style: Style, link: Option<&Arc<str>>) {
        self.cells.push_linked(text, style, link);
        self.width += text.width();
        // Preserve the boundary after a word split into graphemes.
        self.join_ascii = false;
    }
}

fn wrap(cells: Cells, width: usize) -> Rows {
    let mut substitutions = Vec::new();
    let mut rows = wrap_cells(&cells, width, &mut substitutions);
    if cells.attach(&mut rows, &substitutions).is_none() {
        rows.unmapped = true;
    }
    rows
}

/// A word, a run of spaces, or a single CJK grapheme. The source may
/// change style or link in the middle of a word. Only the final rows own
/// their text. The endpoints are span indices and UTF-8 byte offsets.
struct Token {
    start: (usize, usize),
    end: (usize, usize),
    width: usize,
    spaces: bool,
}

impl Token {
    fn parts<'a>(
        &self,
        cells: &'a Cells,
    ) -> impl Iterator<Item = (&'a str, Style, Option<&'a Arc<str>>)> {
        let (first, start) = self.start;
        let (last, end) = self.end;
        (first..=last).map(move |index| {
            let span = &cells.spans[index];
            let from = if index == first { start } else { 0 };
            let to = if index == last {
                end
            } else {
                span.content.len()
            };
            (
                &span.content[from..to],
                span.style,
                cells.links[index].as_ref(),
            )
        })
    }

    fn write(&self, cells: &Cells, line: &mut Segment) {
        for (text, style, link) in self.parts(cells) {
            // Ratatui positions the next span by its predecessor's width,
            // which can differ from the sum of its rendered grapheme widths.
            let ascii = text.is_ascii();
            if ascii && line.join_ascii {
                line.cells.push_linked(text, style, link);
            } else {
                line.cells.push_span(text, style, link);
            }
            line.join_ascii = ascii;
        }
        line.width += self.width;
    }
}

/// A newline ends the current line even when it is empty.
fn tokens(cells: &Cells) -> impl Iterator<Item = Option<Token>> + '_ {
    let mut chars = cells
        .spans
        .iter()
        .enumerate()
        .flat_map(|(index, span)| {
            span.content
                .grapheme_indices(true)
                .map(move |(offset, text)| (index, offset, text))
        })
        .peekable();
    std::iter::from_fn(move || {
        let (index, offset, text) = chars.next()?;
        if text == "\n" {
            return Some(None);
        }
        let mut word = Token {
            start: (index, offset),
            end: (index, offset + text.len()),
            width: text.width(),
            spaces: text == " ",
        };
        if !text.chars().any(is_cjk) {
            while let Some((index, offset, next)) = chars.next_if(|&(_, _, next)| {
                next != "\n" && (next == " ") == word.spaces && !next.chars().any(is_cjk)
            }) {
                word.end = (index, offset + next.len());
                word.width += next.width();
            }
        }
        Some(Some(word))
    })
}

/// A row of wrapped text, with the links on it.
fn sourced_row(line: Segment, source: RowSource) -> (Line<'static>, RowSource) {
    let (line, links) = line.cells.into_row();
    (line, RowSource { links, ..source })
}

/// Only replacements made by the wrapper have provenance. A literal
/// replacement character is ordinary text, even on the same row.
struct Substitution {
    row: usize,
    byte: usize,
    original_len: usize,
}

fn wrap_cells(cells: &Cells, width: usize, substitutions: &mut Vec<Substitution>) -> Rows {
    let mut rows = Rows::default();
    let mut first_row = 0;
    let mut dropped = 0;
    let mut line = Segment::default();
    let mut pending: Option<Token> = None;
    for token in tokens(cells).chain(std::iter::once(None)) {
        let Some(token) = token else {
            // Keep trailing spaces only when the entire logical line fits.
            if let Some(space) = pending.take()
                && rows.len() == first_row
                && dropped == 0
                && line.width + space.width <= width
            {
                space.write(cells, &mut line);
            }
            let (row, source) = sourced_row(std::mem::take(&mut line), RowSource::default());
            rows.push_with(row, source);
            if rows.len() == MAX_ROWS {
                break;
            }
            rows.sources[first_row].lead = dropped as u16;
            first_row = rows.len();
            dropped = 0;
            continue;
        };
        if token.spaces {
            pending = Some(token);
            continue;
        }
        let spaces = pending.take();
        let gap = spaces.as_ref().map_or(0, |s| s.width);
        if line.width + gap + token.width > width && line.width > 0 {
            let (row, source) = sourced_row(
                std::mem::take(&mut line),
                RowSource {
                    wraps: Some(gap as u16),
                    ..RowSource::default()
                },
            );
            rows.push_with(row, source);
            if rows.len() == MAX_ROWS {
                break;
            }
        } else if gap + token.width <= width {
            if let Some(space) = spaces {
                space.write(cells, &mut line);
            }
        } else if line.width == 0 && rows.len() == first_row {
            dropped += gap;
        }
        if token.width <= width {
            token.write(cells, &mut line);
        } else {
            split_word(&mut rows, &mut line, cells, &token, width, substitutions);
            if rows.len() == MAX_ROWS {
                break;
            }
        }
    }
    // Hitting the row cap can end a logical line before the newline,
    // including in the middle of a word. Copy still needs its indent.
    if rows.len() == MAX_ROWS {
        rows.sources[first_row].lead = dropped as u16;
    }
    rows
}

fn split_word(
    rows: &mut Rows,
    line: &mut Segment,
    cells: &Cells,
    token: &Token,
    width: usize,
    substitutions: &mut Vec<Substitution>,
) {
    for (text, style, link) in token.parts(cells) {
        for grapheme in text.graphemes(true) {
            let oversized = grapheme.width() > width;
            let symbol = if oversized { "�" } else { grapheme };
            if line.width + symbol.width() > width {
                let (row, source) = sourced_row(
                    std::mem::take(line),
                    RowSource {
                        wraps: Some(0),
                        ..RowSource::default()
                    },
                );
                rows.push_with(row, source);
            }
            if rows.len() == MAX_ROWS {
                return;
            }
            if oversized {
                substitutions.push(Substitution {
                    row: rows.len(),
                    byte: line.cells.spelling.bytes,
                    original_len: grapheme.len(),
                });
            }
            line.push(symbol, style, link);
        }
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(ch,
        '\u{1100}'..='\u{11ff}' | '\u{2e80}'..='\u{2fdf}' | '\u{3000}'..='\u{303f}'
        | '\u{3040}'..='\u{312f}' | '\u{31a0}'..='\u{31ff}' | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}' | '\u{a960}'..='\u{a97f}' | '\u{ac00}'..='\u{d7ff}'
        | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9f}' | '\u{1b000}'..='\u{1b16f}'
        | '\u{20000}'..='\u{323af}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_streamed_prefix_matches_a_fresh_render_including_sources_and_links() {
        let source = "Heading\n=======\n\nA [linked][id] answer with *emphasis* and 中文.\n\n\
            > nested `code`\n> and more\n\n- [ ] task\n- next\n\n\
            a | b\n--|--\n1 | 2\n\n<!--hidden-->\n\n\
            ```rust\nfn main() {}\n```\n\n[id]: https://example.com/one\n";
        let mut cache = BlockCache::default();
        for links in [false, true] {
            let options = MarkdownOptions::chat().hyperlinks(links);
            for width in [4, 20, 80] {
                for end in source
                    .char_indices()
                    .map(|(at, _)| at)
                    .chain([source.len()])
                {
                    let text = &source[..end];
                    let style = Style::default();
                    assert_eq!(
                        render_cached(text, width, style, options, Some(&mut cache)),
                        render_markdown_sourced(text, width, style, options),
                        "offset {end}, width {width}, links {links}",
                    );
                }
            }
        }
    }

    #[test]
    fn sparse_tables_cannot_fill_the_preview_cache_with_missing_cells() {
        let mut cache = BlockCache::default();
        let style = Style::default();
        let options = MarkdownOptions::default();
        render_cached("first", 80, style, options, Some(&mut cache));
        assert!(!cache.blocks.is_empty());
        let source = format!(
            "{}\n{}\n{}",
            "h|".repeat(128),
            "---|".repeat(128),
            "x|\n".repeat(140)
        );
        assert!(parse(&source).is_none());
        let streamed = render_cached(&source, 80, style, options, Some(&mut cache));
        assert!(cache.blocks.is_empty());
        assert_eq!(
            streamed,
            render_markdown_sourced(&source, 80, style, options)
        );
        assert!(streamed.0[0].to_string().starts_with("h|h|"));
    }

    #[test]
    fn the_last_block_alone_restyles_until_a_layout_or_content_change() {
        let mut cache = BlockCache::default();
        fn render(cache: &mut BlockCache, source: &str, width: u16, links: bool) -> usize {
            let style = Style::default();
            let options = MarkdownOptions::default().hyperlinks(links);
            let before = cache.rendered;
            assert_eq!(
                render_cached(source, width, style, options, Some(cache)),
                render_markdown_sourced(source, width, style, options),
            );
            cache.rendered - before
        }
        let text = "# Title\n\nOne paragraph.\n\nTwo";
        let added = "# Title\n\nOne paragraph.\n\nTwo more words.";
        assert_eq!(render(&mut cache, text, 80, false), 3);
        assert_eq!(render(&mut cache, text, 80, false), 0);
        assert_eq!(render(&mut cache, added, 80, false), 1);
        assert_eq!(render(&mut cache, text, 80, false), 1);
        assert_eq!(render(&mut cache, text, 20, false), 3);
        assert_eq!(render(&mut cache, text, 20, true), 3);
        let _theme = crate::palette::TestPalette::Dark.install();
        assert_eq!(render(&mut cache, text, 20, true), 3);
        let reference = "[name][id]\n\n[id]: https://example.com/a\n";
        assert_eq!(render(&mut cache, reference, 20, true), 1);
        assert_eq!(
            render(&mut cache, &reference.replace("/a", "/b"), 20, true),
            1
        );
    }

    #[test]
    fn chat_tables_use_natural_columns_and_respect_markdown_alignment() {
        let source = "| Step | Owner | Count |\n| :--- | :---: | ---: |\n| **Build** | Kai | 3 |\n| Test | 界 | 42 |";
        for options in [MarkdownOptions::chat(), MarkdownOptions::user()] {
            assert_eq!(
                plain(source, 180, options),
                [
                    " Step     Owner    Count",
                    "━━━━━━━  ━━━━━━━  ━━━━━━━",
                    " Build     Kai         3",
                    "───────  ───────  ───────",
                    " Test      界         42",
                ]
            );
            let rows = render_markdown(source, 80, Style::default(), options);
            let header = rows[0].spans.iter().find(|s| s.content == "Step").unwrap();
            assert!(header.style.add_modifier.contains(Modifier::BOLD));
            assert_eq!(header.style.fg, role("mdHeading").fg);
            assert!(rows[1].style.add_modifier.contains(Modifier::DIM));
            for width in 1..40 {
                let rows = render_markdown(source, width, Style::default(), options);
                assert!(rows.iter().all(|line| line.width() <= width as usize));
            }
        }
    }

    #[test]
    fn aligned_table_links_cover_the_label_after_padding() {
        let options = MarkdownOptions::chat().hyperlinks(true);
        let source = "| Step | Count |\n|---|---:|\n| 界 | [go](https://example.org) |";
        assert_eq!(
            linked(source, 80, options)[2],
            (
                " 界         go".to_owned(),
                vec![link("go", "https://example.org")]
            )
        );
    }

    #[test]
    fn chat_markdown_uses_violet_and_magenta_and_respects_theme_files() {
        use crate::palette::{ActiveStyles, fixtures, with_styles};
        use ratatui::style::Color;
        let verify = || {
            for options in [MarkdownOptions::chat(), MarkdownOptions::user()] {
                let source = "## Title\n\n**Important** and [**web**](https://example.org) with `code`\n\n| Stage | Cost |\n|---|---|\n| Test | 4 |";
                let rows = render_markdown(source, 80, Style::default(), options.hyperlinks(true));
                let style = |text: &str| {
                    rows.iter()
                        .flat_map(|r| &r.spans)
                        .find(|s| s.content.trim() == text)
                        .unwrap()
                        .style
                };
                for word in ["Title", "Stage", "Important"] {
                    assert_eq!(style(word).fg, role("mdHeading").fg);
                    assert!(style(word).add_modifier.contains(Modifier::BOLD));
                }
                assert_eq!(style("web").fg, role("mdLink").fg);
                assert!(
                    style("web")
                        .add_modifier
                        .contains(Modifier::BOLD | Modifier::UNDERLINED)
                );
                assert_eq!(style("code").fg, role("mdCode").fg);
                assert_eq!(style("Test").fg, None);
            }
        };
        assert_eq!(role("mdHeading").fg, Some(Color::Indexed(5)));
        assert_eq!(role("mdLink").fg, Some(Color::Indexed(13)));
        verify();
        for reports in [fixtures::dark(), fixtures::light()] {
            with_styles(ActiveStyles::system(&reports, true), || {
                for name in ["mdHeading", "mdLink", "mdCode"] {
                    let Some(Color::Rgb(r, g, b)) = role(name).fg else {
                        panic!("expected RGB")
                    };
                    assert!(r > g && b > g, "{name} {r} {g} {b}");
                }
                verify();
            });
        }
        with_styles(fixtures::distinct(), verify);
    }

    fn plain(text: &str, width: u16, options: MarkdownOptions) -> Vec<String> {
        render_markdown(text, width, Style::default(), options)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .map(|text: String| text.trim_end().to_owned())
            .collect()
    }

    #[test]
    fn upstream_blocks_and_inline_syntax() {
        let text = "# Title\n\n## Subtitle\n### Heading 3\n\nFirst **bold** _italic_ ~~strike~~ `code` and [site](https://example.invalid).\nSecond physical line.\n\n- alpha\n- beta\n  - nested\n\n> a quote\n>\n> another line\n\n---";
        assert_eq!(
            plain(text, 70, MarkdownOptions::default()),
            [
                "Title",
                "",
                "Subtitle",
                "",
                "### Heading 3",
                "",
                // Where the terminal shows no links, the target follows the text.
                "First bold italic strike code and site (https://example.invalid).",
                "Second physical line.",
                "",
                "- alpha",
                "- beta",
                "    - nested",
                "",
                "│ a quote",
                "│",
                "│ another line",
                "",
                &"─".repeat(70)
            ]
        );
        let rendered = render_markdown(
            "# Heading\n\n**bold** *italic* ~~strike~~ `code` [link](https://example.invalid)",
            70,
            Style::default(),
            MarkdownOptions::default(),
        );
        assert_eq!(
            rendered[0].spans[0].style,
            Style::default()
                .patch(role("mdHeading"))
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        );
        let body = &rendered[2].spans;
        for (label, modifier) in [
            ("bold", Modifier::BOLD),
            ("italic", Modifier::ITALIC),
            ("strike", Modifier::CROSSED_OUT),
            ("link", Modifier::UNDERLINED),
        ] {
            assert!(body.iter().any(|span| span.content == label && span.style.add_modifier.contains(modifier)));
        }
        assert!(
            body.iter()
                .any(|span| span.content == "code" && span.style.fg == role("mdCode").fg)
        );
    }

    #[test]
    fn a_default_text_style_colors_text_but_not_headings_quotes_or_code() {
        use ratatui::style::Color;
        // The upstream Markdown draws its default text color over plain text only. Headings and quotes
        // have their own style, and code never takes it.
        let base = Style::new().bg(Color::Indexed(100));
        let text = Style::new()
            .fg(Color::Indexed(200))
            .add_modifier(Modifier::DIM);
        let rendered = render_markdown(
            "# Head\n\nBody **Strong** `Code` [Link](https://example.invalid)\n\n> Quote\n\n- Item\n\n```\nBlock\n```",
            70,
            base,
            MarkdownOptions::default().text(text),
        );
        let style = |word: &str| {
            rendered
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains(word))
                .map(|span| span.style)
                .unwrap_or_else(|| panic!("{word:?} was not drawn"))
        };
        assert_eq!(
            style("Head"),
            base.patch(role("mdHeading"))
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        );
        assert_eq!(style("Body"), base.patch(text));
        assert_eq!(
            style("Strong"),
            base.patch(text).add_modifier(Modifier::BOLD)
        );
        assert_eq!(style("Code"), base.patch(role("mdCode")));
        // A link's text keeps the default text color inside the link's underline, as the upstream
        // nested escapes draw it.
        assert_eq!(
            style("Link"),
            base.patch(role("mdLink"))
                .add_modifier(Modifier::UNDERLINED)
                .patch(text)
        );
        assert_eq!(
            style("Quote"),
            base.patch(role("mdQuote")).add_modifier(Modifier::ITALIC)
        );
        assert_eq!(style("Item"), base.patch(text));
        assert_eq!(style("Block"), base.patch(role("mdCodeBlock")));
        // Without a default text style, text takes the base style.
        let plain = render_markdown("Body", 70, base, MarkdownOptions::default());
        assert_eq!(plain[0].spans[0].style, base);
    }

    #[test]
    fn upstream_list_markers_and_backslash_escapes() {
        let list = "Top\n\n+ alpha\n+ beta\n\n7) one\n8) two\n10) three\n\n- [x] done\n- [ ] todo";
        assert_eq!(
            plain(list, 50, MarkdownOptions::default()),
            [
                "Top",
                "",
                "- alpha",
                "- beta",
                "",
                "7. one",
                "8. two",
                "9. three",
                "",
                "- [x] done",
                "- [ ] todo"
            ]
        );
        assert_eq!(
            plain(list, 50, MarkdownOptions::user()),
            [
                "Top",
                "",
                "+ alpha",
                "+ beta",
                "",
                "7) one",
                "8) two",
                "10) three",
                "",
                "- [x] done",
                "- [ ] todo"
            ]
        );
        let escapes = "\\*literal\\* and \\#literal and foo\\.\n";
        assert_eq!(
            plain(escapes, 40, MarkdownOptions::default()),
            ["*literal* and #literal and foo."]
        );
        assert_eq!(
            plain(escapes, 40, MarkdownOptions::user()),
            ["\\*literal\\* and \\#literal and foo\\."]
        );
    }

    #[test]
    fn upstream_code_and_partial_fences() {
        let text = "Text\n\n```rust\nfn main() {\n    let x = 42;\n}\n```\n\n    indented\n\nlast";
        assert_eq!(
            plain(text, 40, MarkdownOptions::default()),
            [
                "Text",
                "",
                "```rust",
                "  fn main() {",
                "      let x = 42;",
                "  }",
                "```",
                "",
                "```",
                "  indented",
                "```",
                "",
                "last"
            ]
        );
        let literal_language = "A\n\n```&#27;\nokay\n```";
        assert_eq!(
            plain(literal_language, 40, MarkdownOptions::default()),
            ["A", "", "```&#27;", "  okay", "```"]
        );
        let longer_fence = "````rust\nfn a() {}\n```";
        assert_eq!(
            plain(longer_fence, 40, MarkdownOptions::default()),
            ["```rust", "  fn a() {}", "```"]
        );
        let terminated_short_line = "```rust\nfn a() {}\n``\n";
        assert_eq!(
            plain(terminated_short_line, 40, MarkdownOptions::default()),
            ["```rust", "  fn a() {}", "  ``", "```"]
        );
        let nested_fence = "> ```rust\n> fn a() {}\n> ``";
        assert_eq!(
            plain(nested_fence, 40, MarkdownOptions::default()),
            ["│ ```rust", "│   fn a() {}", "│ ```"]
        );
        let partial = "Here\n\n```rust\nfn main() {}\n``";
        assert_eq!(
            plain(partial, 40, MarkdownOptions::default()),
            ["Here", "", "```rust", "  fn main() {}", "```"]
        );
    }

    #[test]
    fn code_colors_preserve_graphemes_wraps_and_literal_links() {
        let body = "  let x = \"界\"\u{301}   + 42;\n\n    /* 👩‍💻\nhttps://example.org */";
        let options = MarkdownOptions::user().hyperlinks(true);
        for width in [1, 3, 5, 9, 16, 80] {
            let rows = |language| {
                let opening = format!("```{language}");
                let text = format!("{opening}\n{body}\n```");
                let (lines, sources) =
                    render_markdown_sourced(&text, width, Style::default(), options);
                lines
                    .iter()
                    .zip(sources)
                    .skip(opening.len().div_ceil(usize::from(width)))
                    .map(|(line, source)| {
                        assert!(source.links.is_none());
                        assert!(
                            !line
                                .spans
                                .iter()
                                .any(|span| span.content.starts_with('\u{301}'))
                        );
                        (line.to_string(), source.start, source.wraps, source.lead)
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(rows("rust"), rows("text"), "width {width}");
        }
    }

    #[test]
    fn wrapping_prose_owns_one_span_per_row_and_keeps_whitespace_for_copy() {
        let raw = "ab cd  ef gh  \n  two   \n\nxyz\n";
        let mut cells = Cells::default();
        cells.push(raw, Style::default());
        cells.spell(0, 0..raw.len());
        let rows = wrap(cells, 6);
        let shown: Vec<_> = rows.lines.iter().map(ToString::to_string).collect();
        assert_eq!(shown, ["ab cd", "ef gh", "  two", "", "xyz", ""]);
        assert!(rows.lines.iter().all(|line| line.spans.len() <= 1));
        assert_eq!(rows.sources[0].wraps, Some(2));
        assert_eq!(rows.sources[1].wraps, None);
        for (row, source) in rows.lines.iter().zip(rows.sources.iter()) {
            if !row.spans.is_empty() {
                let pieces = source.pieces.as_deref().unwrap();
                assert_eq!(pieces.len(), 1);
                assert_eq!(&raw[pieces[0].source.clone()], row.to_string());
            }
        }
        let short = wrap(Cells::plain(Span::raw("hi  \n   \n  word")), 4);
        assert_eq!(short.lines[0].to_string(), "hi  ");
        assert_eq!(short.lines[1].to_string(), "   ");
        assert_eq!(short.lines[2].to_string(), "word");
        assert_eq!(short.sources[2].lead, 2);
        // Dropping the indent can make a trailing space appear to fit.
        let indented = wrap(Cells::plain(Span::raw("  abc ")), 4);
        assert_eq!(indented.lines[0].to_string(), "abc");
        assert_eq!(indented.sources[0].lead, 2);
    }

    #[test]
    fn a_truncated_logical_line_keeps_the_indent_for_copy() {
        for word in ["ab ", "ab"] {
            let raw = format!("  {}", word.repeat(MAX_ROWS + 1));
            let mut cells = Cells::plain(Span::raw(raw.clone()));
            cells.spell(0, 0..raw.len());
            let rows = wrap(cells, 2);
            assert_eq!(rows.len(), MAX_ROWS);
            assert_eq!(rows.sources[0].lead, 2);
            let pieces = rows.sources[0].pieces.as_deref().unwrap();
            assert_eq!(&raw[pieces[0].source.clone()], "ab");
        }
    }

    #[test]
    fn unicode_link_labels_keep_their_last_cell_before_punctuation() {
        use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};

        let area = Rect::new(0, 0, 20, 1);
        for (label, last) in [
            ("لا x", "x"),
            ("ｶﾞ x", "x"),
            ("ﾊﾟ x", "x"),
            ("a \u{200b}x", "\u{200b}x"),
        ] {
            let (lines, sources) = render_markdown_sourced(
                &format!("[{label}](https://example.org)!"),
                area.width,
                Style::default(),
                MarkdownOptions::chat().hyperlinks(true),
            );
            let link = &sources[0].links.as_deref().unwrap()[0];
            assert_eq!((link.start, link.end), (0, label.width() as u16));
            let mut buffer = Buffer::empty(area);
            (&lines[0]).render(area, &mut buffer);
            assert_eq!(buffer[(link.end - 1, 0)].symbol(), last, "{label:?}");
            assert_eq!(buffer[(link.end, 0)].symbol(), "!", "{label:?}");
        }
    }

    #[test]
    fn a_word_can_cross_styles_and_destinations_even_when_it_splits() {
        let style = Style::default();
        let bold = style.add_modifier(Modifier::BOLD);
        let a = Arc::from("https://first.example");
        let b = Arc::from("https://second.example");
        let mut cells = Cells::default();
        cells.push("a ", style);
        cells.push_linked("b", style, Some(&a));
        cells.push_linked("e\u{301}", bold, Some(&a));
        cells.push_linked("ta", bold, Some(&b));
        cells.push(" 界", style);
        let rows = wrap(cells, 3);
        let shown: Vec<_> = rows.lines.iter().map(ToString::to_string).collect();
        assert_eq!(shown, ["a", "be\u{301}t", "a", "界"]);
        assert_eq!(rows.sources[0].wraps, Some(1));
        assert_eq!(rows.sources[1].wraps, Some(0));
        assert_eq!(rows.sources[2].wraps, Some(1));
        let links = rows.sources[1].links.as_deref().unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!((links[0].start, links[0].end, &links[0].target), (0, 2, &a));
        assert_eq!((links[1].start, links[1].end, &links[1].target), (2, 3, &b));
        assert_eq!(rows.lines[1].spans[1].style, bold);
        assert_eq!(rows.sources[2].links.as_deref().unwrap()[0].target, b);
    }

    #[test]
    fn upstream_tables_and_unicode_wrapping() {
        let table = "Overview\n\n| City | Score |\n| --- | ---: |\n| New York | 13 |\n| Québec | 99 |\n\nDone.";
        assert_eq!(
            plain(table, 45, MarkdownOptions::default()),
            [
                "Overview",
                "",
                "┌──────────┬───────┐",
                "│ City     │ Score │",
                "├──────────┼───────┤",
                "│ New York │ 13    │",
                "├──────────┼───────┤",
                "│ Québec   │ 99    │",
                "└──────────┴───────┘",
                "",
                "Done."
            ]
        );
        let text = "One short word joins 界面 😊 and abcd.\n\n- abc def ghi jkl mno pqr stu\n\n> Hello there wide world.";
        assert_eq!(
            plain(text, 17, MarkdownOptions::default()),
            [
                "One short word",
                "joins 界面 😊 and",
                "abcd.",
                "",
                "- abc def ghi jkl",
                "  mno pqr stu",
                "",
                "│ Hello there",
                "│ wide world."
            ]
        );
        for width in 1..30 {
            assert!(
                render_markdown(table, width, Style::default(), MarkdownOptions::default())
                    .iter()
                    .all(|line| line.width() <= usize::from(width))
            );
        }
    }

    #[test]
    fn upstream_blank_lines_html_and_terminal_safety() {
        let options = MarkdownOptions::default();
        let text = "a <!-- comment --> b\n\n<!-- block comment -->\n\n<script>alert(1)</script>\n\n![caption](https://example.invalid/hidden.png)\n\nA &amp; B";
        assert_eq!(
            plain(text, 85, options),
            [
                "a b",
                "",
                "<script>alert(1)</script>",
                "",
                "caption",
                "",
                "A &amp; B"
            ]
        );
        assert_eq!(plain("<!-- hi -->\n\nA", 25, options), ["A"]);
        assert_eq!(plain("A\n\n<!-- hi -->", 25, options), ["A"]);
        assert!(plain("   ", 25, options).is_empty());
        let html = "Hello <b>literal</b> and <span>example</span>\n\n<https://example.invalid>\n\n<script>\nhere\n</script>";
        assert_eq!(
            plain(html, 80, options),
            [
                "Hello <b>literal</b> and <span>example</span>",
                "",
                "https://example.invalid",
                "",
                "<script>",
                "here",
                "</script>"
            ]
        );
        assert_eq!(
            plain("\n\nhello\n\n\nworld\n\n", 25, options),
            ["", "hello", "", "world", ""]
        );
        assert_eq!(
            plain("**\x1b]0;hidden\x07visible** \x1b[31mred", 25, options),
            ["visible red"]
        );
        assert!(
            render_markdown(&"x".repeat(200_000), 1, Style::default(), options).len() <= MAX_ROWS
        );
    }

    /// Each row's text and its links as `(text, target)`.
    fn linked(
        text: &str,
        width: u16,
        options: MarkdownOptions,
    ) -> Vec<(String, Vec<(String, String)>)> {
        let (lines, sources) = render_markdown_sourced(text, width, Style::default(), options);
        lines
            .iter()
            .zip(&sources)
            .map(|(line, source)| {
                let row: String = line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                let columns: Vec<String> = row.graphemes(true).map(str::to_owned).collect();
                let mut widths = Vec::new();
                for grapheme in &columns {
                    widths.push(grapheme.clone());
                    for _ in 1..grapheme.width() {
                        widths.push(String::new());
                    }
                }
                let links = source
                    .links
                    .iter()
                    .flat_map(|links| links.iter())
                    .map(|link| {
                        let text: String = widths
                            [usize::from(link.start)..usize::from(link.end).min(widths.len())]
                            .concat();
                        (text, link.target.to_string())
                    })
                    .collect();
                (row.trim_end().to_owned(), links)
            })
            .collect()
    }

    fn link(text: &str, target: &str) -> (String, String) {
        (text.to_owned(), target.to_owned())
    }

    #[test]
    fn links_show_their_targets_where_the_terminal_draws_no_links() {
        let text = "[site](https://example.invalid), [https://x.example](https://x.example), \
                    <https://y.example>, [mail](mailto:a@b.example), <a@b.example>, \
                    see https://z.example. or www.w.example or c@d.example";
        assert_eq!(
            plain(text, 200, MarkdownOptions::default()),
            [
                "site (https://example.invalid), https://x.example, https://y.example, \
                 mail (mailto:a@b.example), a@b.example, see https://z.example. or \
                 www.w.example (http://www.w.example) or c@d.example"
            ]
        );
        // Nothing records a link, and no escape reaches the text.
        let (lines, sources) =
            render_markdown_sourced(text, 200, Style::default(), MarkdownOptions::default());
        assert!(sources.iter().all(|source| source.links.is_none()));
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| !span.content.contains('\x1b'))
        );
        // A link's text is `mdLink`, underlined, and the target after it `mdLinkUrl`.
        let line = &render_markdown(
            "[site](https://e.example)",
            80,
            Style::default(),
            MarkdownOptions::default(),
        )[0];
        assert_eq!(line.spans[0].content, "site");
        assert_eq!(
            line.spans[0].style,
            role("mdLink").add_modifier(Modifier::UNDERLINED)
        );
        let after: String = line.spans[1..]
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(after, " (https://e.example)");
        assert!(
            line.spans[1..]
                .iter()
                .all(|span| span.style == role("mdLinkUrl"))
        );
        // A bare URL is drawn as a link too.
        let line = &render_markdown(
            "go https://e.example",
            80,
            Style::default(),
            MarkdownOptions::default(),
        )[0];
        let url = line
            .spans
            .iter()
            .find(|span| span.content.starts_with("https"))
            .unwrap();
        assert_eq!(url.content, "https://e.example");
        assert_eq!(url.style, role("mdLink").add_modifier(Modifier::UNDERLINED));
    }

    #[test]
    fn links_record_their_columns_where_the_terminal_draws_them() {
        let on = MarkdownOptions::default().hyperlinks(true);
        assert_eq!(
            linked(
                "See [the docs](https://e.example/docs), <a@b.example> or www.w.example.",
                80,
                on
            ),
            [(
                "See the docs, a@b.example or www.w.example.".to_owned(),
                vec![
                    link("the docs", "https://e.example/docs"),
                    link("a@b.example", "mailto:a@b.example"),
                    link("www.w.example", "http://www.w.example"),
                ]
            )]
        );
        // A link that wraps links each of its rows.
        assert_eq!(
            linked("[a long link text](https://x.example) after", 10, on),
            [
                (
                    "a long".to_owned(),
                    vec![link("a long", "https://x.example")]
                ),
                (
                    "link text".to_owned(),
                    vec![link("link text", "https://x.example")]
                ),
                ("after".to_owned(), vec![]),
            ]
        );
        // Code and emphasis inside a link are part of it.
        assert_eq!(
            linked("[`code` **bold**](https://x.example)", 40, on),
            [(
                "code bold".to_owned(),
                vec![link("code bold", "https://x.example")]
            )]
        );
        // Links keep their columns inside lists, quotes, tables and headings.
        assert_eq!(
            linked(
                "- [x](https://x.example)\n  - nested https://y.example",
                40,
                on
            ),
            [
                ("- x".to_owned(), vec![link("x", "https://x.example")]),
                (
                    "    - nested https://y.example".to_owned(),
                    vec![link("https://y.example", "https://y.example")]
                ),
            ]
        );
        assert_eq!(
            linked("> [x](https://x.example)", 40, on),
            [("│ x".to_owned(), vec![link("x", "https://x.example")])]
        );
        assert_eq!(
            linked(
                "| a | b |\n|---|---|\n| [x](https://x.example) | y |",
                40,
                on
            )[3],
            ("│ x │ y │".to_owned(), vec![link("x", "https://x.example")])
        );
        assert_eq!(
            linked("# Head https://h.example", 40, on),
            [(
                "Head https://h.example".to_owned(),
                vec![link("https://h.example", "https://h.example")]
            )]
        );
        // A target that is not a valid link target is drawn after its text instead.
        assert_eq!(
            linked("[rel](./file.md) and [bad](https://a\u{a0}b)", 80, on),
            [(
                "rel (./file.md) and bad (https://a\u{a0}b)".to_owned(),
                vec![]
            )]
        );
    }

    #[test]
    fn a_bare_url_takes_the_delimiters_inside_it_as_text() {
        let on = MarkdownOptions::default().hyperlinks(true);
        let off = MarkdownOptions::default();
        // A reply, the row it shows, and the text and target of each link on the row, as the
        // upstream parser links them: a URL is taken before the emphasis, strikethrough, code or
        // escape inside it, less its trailing punctuation, and what follows it is parsed again.
        type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
        let cases: &[Case<'_>] = &[
            (
                "see https://github.com/python/cpython/blob/main/Lib/__init__.py now",
                "see https://github.com/python/cpython/blob/main/Lib/__init__.py now",
                &[(
                    "https://github.com/python/cpython/blob/main/Lib/__init__.py",
                    "https://github.com/python/cpython/blob/main/Lib/__init__.py",
                )],
            ),
            (
                "x https://x.example/__tests__/a.ts",
                "x https://x.example/__tests__/a.ts",
                &[(
                    "https://x.example/__tests__/a.ts",
                    "https://x.example/__tests__/a.ts",
                )],
            ),
            (
                "https://x.example/_foo_",
                "https://x.example/_foo_",
                &[("https://x.example/_foo", "https://x.example/_foo")],
            ),
            (
                "https://x.example/*foo*",
                "https://x.example/*foo*",
                &[("https://x.example/*foo", "https://x.example/*foo")],
            ),
            (
                "https://x.example/a~~b~~",
                "https://x.example/a~~b~~",
                &[("https://x.example/a~~b", "https://x.example/a~~b")],
            ),
            (
                "https://x.example/a`b`c",
                "https://x.example/a`b`c",
                &[("https://x.example/a`b`c", "https://x.example/a`b`c")],
            ),
            (
                "https://x.example/a**b**c",
                "https://x.example/a**b**c",
                &[("https://x.example/a**b**c", "https://x.example/a**b**c")],
            ),
            (
                "https://x.example/j\\_k",
                "https://x.example/j\\_k",
                &[("https://x.example/j\\_k", "https://x.example/j\\_k")],
            ),
            // Where the URL ends inside a span, the rest of the span is text, and its closing
            // delimiter too.
            (
                "https://x.example/**a b**c",
                "https://x.example/**a b**c",
                &[("https://x.example/**a", "https://x.example/**a")],
            ),
            (
                "https://x.example/a._b_ x",
                "https://x.example/a._b_ x",
                &[("https://x.example/a._b", "https://x.example/a._b")],
            ),
            (
                "https://x.example/[a b](c) d",
                "https://x.example/[a b](c) d",
                &[("https://x.example/[a", "https://x.example/[a")],
            ),
            (
                "https://x.example/`a b` c",
                "https://x.example/`a b` c",
                &[("https://x.example/`a", "https://x.example/`a")],
            ),
            (
                "https://x.example/**a https://y.example/b**c",
                "https://x.example/**a https://y.example/b**c",
                &[
                    ("https://x.example/**a", "https://x.example/**a"),
                    ("https://y.example/b**c", "https://y.example/b**c"),
                ],
            ),
            // A URL inside a span stops where the span does.
            (
                "*see https://x.example/a*b",
                "see https://x.example/ab",
                &[("https://x.example/a", "https://x.example/a")],
            ),
            (
                "**https://x.example/a**b",
                "https://x.example/ab",
                &[("https://x.example/a", "https://x.example/a")],
            ),
            (
                "https://x.example/a<b>c",
                "https://x.example/a<b>c",
                &[("https://x.example/a", "https://x.example/a")],
            ),
        ];
        for &(text, row, expected) in cases {
            let links: Vec<_> = expected
                .iter()
                .map(|&(text, target)| link(text, target))
                .collect();
            assert_eq!(linked(text, 200, on), [(row.to_owned(), links)], "{text}");
            assert_eq!(plain(text, 200, off), [row], "{text}");
        }
        // The rest is drawn as text, not in the span's style.
        let line = &render_markdown("https://x.example/**a b**c", 80, Style::default(), on)[0];
        assert!(
            line.spans
                .iter()
                .all(|span| !span.style.add_modifier.contains(Modifier::BOLD)),
            "{line:?}"
        );

        // Without links, a `www.` address's target follows the whole address.
        assert_eq!(
            plain("www.example.com/__main__.py", 200, off),
            ["www.example.com/__main__.py (http://www.example.com/__main__.py)"]
        );
        assert_eq!(
            plain("www.example.com/_foo_ x", 200, off),
            ["www.example.com/_foo (http://www.example.com/_foo)_ x"]
        );
        assert_eq!(
            linked("www.example.com/__main__.py", 200, on),
            [(
                "www.example.com/__main__.py".to_owned(),
                vec![link(
                    "www.example.com/__main__.py",
                    "http://www.example.com/__main__.py"
                )]
            )]
        );
    }
}
