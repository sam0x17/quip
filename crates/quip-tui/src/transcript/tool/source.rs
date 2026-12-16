//! Color the sanitized source without formatting it or making its links active.
use super::{Rows, Span, Style};
use crate::palette::role;
use pulldown_cmark::{Event, Parser, Tag};
use std::{ops::Range, path::Path};
use unicode_segmentation::UnicodeSegmentation;

// Live writes may redraw on every frame. Keep parser work and span counts
// below the transcript's larger preview limits. Larger bodies still wrap.
const MAX_BYTES: usize = 4096;
const MAX_MARKS: usize = 256;
type Mark = (Range<usize>, Style);

fn marks(path: &str, text: &str) -> Option<Vec<Mark>> {
    if text.len() > MAX_BYTES {
        return None;
    }
    let extension = Path::new(path).extension()?.to_str()?;
    let mut marks = Vec::new();
    if extension.eq_ignore_ascii_case("toml") {
        let document = toml_edit::Document::parse(text).ok()?;
        let mut tables = vec![document.as_table()];
        while let Some(table) = tables.pop() {
            for (name, item) in table.iter() {
                let (key, _) = table.get_key_value(name)?;
                marks.push((key.span()?, role("syntaxVariable")));
                if let Some(child) = item.as_table() {
                    tables.push(child);
                } else if let Some(value) = item.as_value() {
                    use toml_edit::Value;
                    let token = match value {
                        Value::String(_) => Some("syntaxString"),
                        Value::Integer(_) | Value::Float(_) => Some("syntaxNumber"),
                        Value::Boolean(_) => Some("syntaxKeyword"),
                        Value::Datetime(_) => Some("syntaxType"),
                        Value::Array(_) | Value::InlineTable(_) => None,
                    };
                    if let Some(token) = token {
                        marks.push((value.span()?, role(token)));
                    }
                }
                if marks.len() > MAX_MARKS {
                    return None;
                }
            }
        }
        // Dotted keys can return to a previous table.
        marks.sort_unstable_by_key(|(range, _)| range.start);
    } else if extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown") {
        let mut end = 0;
        for (event, range) in Parser::new(text).into_offset_iter() {
            // Keep the outer style on nested markup, including delimiters.
            if range.start < end {
                continue;
            }
            let style = match event {
                Event::Start(Tag::Heading { .. }) => role("syntaxType"),
                Event::Start(Tag::CodeBlock(_)) | Event::Code(_) => role("syntaxString"),
                Event::Start(Tag::Link { .. } | Tag::Image { .. }) => role("syntaxVariable"),
                _ => continue,
            };
            end = range.end;
            marks.push((range, style));
            if marks.len() > MAX_MARKS {
                return None;
            }
        }
    }
    (!marks.is_empty()).then_some(marks)
}

pub(super) fn draw(
    rows: &mut Rows,
    width: u16,
    text: &str,
    limit: usize,
    base: Style,
    path: Option<&str>,
) {
    let plain = rows.theme.tool_output;
    let lines = text.split('\n').take(limit);
    let Some(marks) = path.and_then(|path| marks(path, text)) else {
        for line in lines {
            rows.padded(line, width, plain, base, true);
        }
        return;
    };
    let mut rest = marks.as_slice();
    let mut offset = 0;
    for line in lines {
        // A syntax boundary can fall inside a combining sequence. Choose
        // the style of its first byte and never split a displayed grapheme.
        let mut spans = Vec::new();
        let mut start = 0;
        let mut style = plain;
        for (index, _) in line.grapheme_indices(true) {
            let at = offset + index;
            while rest.first().is_some_and(|(range, _)| range.end <= at) {
                rest = &rest[1..];
            }
            let next = rest
                .first()
                .filter(|(range, _)| range.contains(&at))
                .map_or(plain, |(_, style)| *style);
            if next != style {
                if index > start {
                    spans.push(Span::styled(&line[start..index], style));
                }
                start = index;
                style = next;
            }
        }
        spans.push(Span::styled(&line[start..], style));
        rows.styled(&spans, width, base, true);
        offset += line.len() + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_color_respects_the_preview_budget_and_path() {
        assert!(marks("unknown.txt", "count = 4").is_none());
        assert!(marks("bad.toml", "count = [").is_none());
        let dense = (0..=MAX_MARKS)
            .map(|n| format!("x{n}=[]\n"))
            .collect::<String>();
        assert!(dense.len() < MAX_BYTES);
        assert!(marks("dense.toml", &dense).is_none());
        let large = format!("# {}", "a".repeat(MAX_BYTES));
        assert!(marks("large.md", &large).is_none());
    }

    #[test]
    fn source_colors_leave_text_wrapping_and_copy_boundaries_intact() {
        let body = "# Header\n\n[界](link)   `a`\u{301}   👩‍💻\n\n```\na   b\n```";
        for width in [1, 3, 4, 9, 32, 80, 120] {
            let mut colored = Rows::default();
            let mut plain = Rows::default();
            let base = plain.theme.tool_success;
            plain.padded(body, width, plain.theme.tool_output, base, true);
            draw(
                &mut colored,
                width,
                body,
                usize::MAX,
                base,
                Some("readme.MD"),
            );
            assert_eq!(colored.sources, plain.sources);
            let cells = |rows: &Rows| {
                rows.rows
                    .iter()
                    .map(|line| (line.to_string(), line.width(), line.style))
                    .collect::<Vec<_>>()
            };
            assert_eq!(cells(&colored), cells(&plain), "width {width}");
            assert_ne!(colored.rows, plain.rows);
            for line in &colored.rows {
                assert!(
                    !line
                        .spans
                        .iter()
                        .any(|span| span.content.starts_with('\u{301}'))
                );
            }
        }
    }
}
