//! Color the sanitized source without formatting it or making its links active.
use super::{Rows, Span, Style};
use crate::palette::role;
use pulldown_cmark::{Event, Parser, Tag};
use regex::Regex;
use std::{ops::Range, path::Path, sync::LazyLock};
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
    } else {
        return code_marks(extension, text);
    }
    (!marks.is_empty()).then_some(marks)
}

// These are lexical hints for snippets, which may start mid-file or end
// halfway through a write. Match whole strings and comments before looking
// for keywords in the same text. All expressions are fixed, never file data.
fn code_marks(extension: &str, text: &str) -> Option<Vec<Mark>> {
    const STRING: &str = r#""(?:[^"\\\n]|\\.)*""#;
    const SINGLE: &str = r"'(?:[^'\\\n]|\\.)*'";
    const COMMENTS: &str = r"//[^\n]*|(?s:/\*.*?\*/)";
    const NUMBER: &str = r"\b(?:0[xX][0-9A-Fa-f_]+|[0-9][0-9_]*(?:\.[0-9_]+)?(?:[eE][+-]?[0-9]+)?)";
    const WORD: &str = r"\b[A-Za-z_][A-Za-z0-9_]*\b";

    fn tokens(forms: &[&str]) -> Regex {
        Regex::new(&forms.join("|")).expect("source token patterns")
    }

    static RUST: LazyLock<Regex> = LazyLock::new(|| {
        // An apostrophe can introduce a lifetime instead of a character.
        tokens(&[COMMENTS, STRING, r"'(?:[^'\\\n]|\\.)'", NUMBER, WORD])
    });
    static SCRIPT: LazyLock<Regex> =
        LazyLock::new(|| tokens(&[COMMENTS, STRING, SINGLE, r"`(?:[^`\\]|\\.)*`", NUMBER, WORD]));
    static PYTHON: LazyLock<Regex> = LazyLock::new(|| {
        tokens(&[
            r"#[^\n]*",
            r#"(?s:""".*?"""|'''.*?''')"#,
            STRING,
            SINGLE,
            NUMBER,
            WORD,
        ])
    });
    static SHELL: LazyLock<Regex> = LazyLock::new(|| {
        tokens(&[
            r"#[^\n]*",
            STRING,
            r"'[^']*'",
            r"\$[A-Za-z_0-9]+",
            NUMBER,
            WORD,
        ])
    });
    static JSON: LazyLock<Regex> = LazyLock::new(|| tokens(&[STRING, NUMBER, WORD]));

    // The longest recognized suffix is jsonl. Keep even a synthetic
    // filename with a huge suffix out of the per-frame allocation.
    if extension.len() > "jsonl".len() {
        return None;
    }
    let ext = extension.to_ascii_lowercase();
    let (lexer, keywords) = match ext.as_str() {
        "rs" => (
            &RUST,
            "as async await break const continue crate dyn else enum extern false fn for \
              if impl in let loop match mod move mut pub ref return self Self static \
              struct super trait true type unsafe use where while",
        ),
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" => (
            &SCRIPT,
            "async await break case catch class const continue default delete do else \
              export extends false finally for from function if import in instanceof \
              interface let new null of return static switch this throw true try type \
              typeof undefined var while yield",
        ),
        "py" | "pyi" => (
            &PYTHON,
            "and as assert async await break class continue def del elif else except \
              False finally for from global if import in is lambda None nonlocal not or \
              pass raise return True try while with yield",
        ),
        "sh" | "bash" | "zsh" => (
            &SHELL,
            "case do done elif else esac export fi for function if in local return then \
              until while",
        ),
        "json" | "jsonl" => (&JSON, "true false null"),
        _ => return None,
    };
    let json = matches!(ext.as_str(), "json" | "jsonl");
    let mut marks = Vec::new();
    for token in lexer.find_iter(text) {
        let after = text[token.end()..].trim_start();
        let kind = match token.as_str().as_bytes()[0] {
            b'#' | b'/' => "syntaxComment",
            b'"' if json && after.starts_with(':') => "syntaxVariable",
            b'"' | b'\'' | b'`' => "syntaxString",
            b'0'..=b'9' => "syntaxNumber",
            b'$' => "syntaxVariable",
            _ if keywords
                .split_ascii_whitespace()
                .any(|word| word == token.as_str()) =>
            {
                "syntaxKeyword"
            }
            _ if !json && after.starts_with('(') => "syntaxFunction",
            _ => continue,
        };
        if marks.len() == MAX_MARKS {
            return None;
        }
        marks.push((token.range(), role(kind)));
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
        assert!(marks("notes.txt", "let count = 42").is_none());
        assert!(marks("large.sh", &large).is_none());
        assert!(marks("dense.rs", &"let ".repeat(MAX_MARKS + 1)).is_none());
        assert_eq!(
            marks("small.rs", &"let ".repeat(MAX_MARKS)).unwrap().len(),
            MAX_MARKS
        );
    }

    #[test]
    fn source_tokens_keep_comments_and_strings_whole() {
        let check = |path, text: &str, expected: &[(&str, &str)]| {
            let found = marks(path, text)
                .unwrap()
                .into_iter()
                .map(|(range, style)| (&text[range], style))
                .collect::<Vec<_>>();
            let wanted = expected
                .iter()
                .map(|&(word, token)| (word, role(token)))
                .collect::<Vec<_>>();
            assert_eq!(found, wanted, "{path}");
        };
        check(
            "main.RS",
            "fn run<'a>() { /* if\n true */ go(0x2a); }",
            &[
                ("fn", "syntaxKeyword"),
                ("/* if\n true */", "syntaxComment"),
                ("go", "syntaxFunction"),
                ("0x2a", "syntaxNumber"),
            ],
        );
        check(
            "data.json",
            r#"{"let": ["null", true, 1.5e-4]}"#,
            &[
                (r#""let""#, "syntaxVariable"),
                (r#""null""#, "syntaxString"),
                ("true", "syntaxKeyword"),
                ("1.5e-4", "syntaxNumber"),
            ],
        );
        check(
            "test.py",
            "print('if #') # 123",
            &[
                ("print", "syntaxFunction"),
                ("'if #'", "syntaxString"),
                ("# 123", "syntaxComment"),
            ],
        );
        check(
            "main.ts",
            r#"const url = "a\"//b"; // 123"#,
            &[
                ("const", "syntaxKeyword"),
                (r#""a\"//b""#, "syntaxString"),
                ("// 123", "syntaxComment"),
            ],
        );
        check(
            "run.sh",
            "if test $x = 'a#b'",
            &[
                ("if", "syntaxKeyword"),
                ("$x", "syntaxVariable"),
                ("'a#b'", "syntaxString"),
            ],
        );
    }

    #[test]
    fn source_colors_leave_text_wrapping_and_copy_boundaries_intact() {
        for (path, body) in [
            (
                "readme.MD",
                "# Header\n\n[界](link)   `a`\u{301}   👩‍💻\n\n```\na   b\n```",
            ),
            (
                "a.js",
                "let x = '界'\u{301}   +   3;\n\n    /* 👩‍💻\n  4 */ y()",
            ),
        ] {
            compare_rows(path, body);
        }
    }

    fn compare_rows(path: &str, body: &str) {
        for width in [1, 3, 4, 9, 32, 80, 120] {
            let mut colored = Rows::default();
            let mut plain = Rows::default();
            let base = plain.theme.tool_success;
            plain.padded(body, width, plain.theme.tool_output, base, true);
            draw(&mut colored, width, body, usize::MAX, base, Some(path));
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
