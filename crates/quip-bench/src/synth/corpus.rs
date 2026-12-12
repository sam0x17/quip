//! Embedded word lists and templates for synthetic content.
//!
//! Nothing here comes from a real conversation. Every builder appends pieces
//! until it reaches the requested size and then cuts at a character boundary,
//! so a size is an exact upper bound and is reached within one character.

use super::rng::SplitMix64;
use std::fmt::Write as _;

const WORDS: &[&str] = &[
    "the",
    "a",
    "parser",
    "buffer",
    "request",
    "stream",
    "token",
    "window",
    "render",
    "frame",
    "journal",
    "branch",
    "session",
    "daemon",
    "client",
    "socket",
    "terminal",
    "cursor",
    "line",
    "width",
    "column",
    "index",
    "cache",
    "entry",
    "node",
    "history",
    "context",
    "budget",
    "limit",
    "error",
    "result",
    "value",
    "field",
    "struct",
    "trait",
    "module",
    "crate",
    "test",
    "fixture",
    "build",
    "release",
    "commit",
    "change",
    "update",
    "check",
    "path",
    "file",
    "directory",
    "config",
    "setting",
    "option",
    "flag",
    "default",
    "timeout",
    "retry",
    "queue",
    "worker",
    "thread",
    "lock",
    "channel",
    "message",
    "reply",
    "event",
    "state",
    "transition",
    "handler",
    "callback",
    "future",
    "task",
    "runtime",
    "allocation",
    "memory",
    "page",
    "record",
    "schema",
    "migration",
    "version",
    "format",
    "encoding",
    "byte",
    "slice",
    "string",
    "vector",
    "map",
    "set",
    "key",
    "lookup",
    "search",
    "match",
    "pattern",
    "filter",
    "sort",
    "order",
    "first",
    "last",
    "next",
    "previous",
    "small",
    "large",
    "empty",
    "full",
    "stale",
    "fresh",
    "slow",
    "fast",
    "safe",
    "exact",
    "partial",
    "complete",
    "missing",
    "extra",
    "nested",
    "shared",
    "private",
    "public",
    "local",
    "remote",
    "is",
    "was",
    "should",
    "must",
    "can",
    "will",
    "when",
    "after",
    "before",
    "because",
    "while",
    "and",
    "or",
    "but",
    "with",
    "without",
    "into",
    "from",
    "for",
    "of",
    "on",
    "in",
    "returns",
    "keeps",
    "drops",
    "reads",
    "writes",
    "checks",
    "moves",
    "splits",
    "joins",
    "wraps",
    "counts",
];

const IDENTIFIERS: &[&str] = &[
    "parse_line",
    "render_frame",
    "next_token",
    "flush",
    "apply_patch",
    "read_page",
    "window_rows",
    "budget",
    "cursor",
    "spans",
    "entries",
    "decode",
    "encode",
    "settle",
    "retry",
    "load_context",
    "visible_rows",
    "wrap_width",
    "on_key",
    "commit",
];

/// Files of the fixture project (see `fixtures`), which tool calls refer to.
pub const PROJECT_FILES: &[&str] = &[
    "src/lib.rs",
    "src/main.rs",
    "src/parser.rs",
    "src/render.rs",
    "tests/integration.rs",
    "README.md",
    "Cargo.toml",
    "scratch/notes.md",
    "scratch/todo.txt",
];

const CJK: &[&str] = &[
    "多线程渲染的帧预算",
    "日本語の折り返しテスト",
    "한국어 줄바꿈 확인",
    "全角文字と半角文字",
];
const EMOJI: &[&str] = &[
    "👩\u{200d}💻",
    "👨\u{200d}👩\u{200d}👧\u{200d}👦",
    "🏳\u{fe0f}\u{200d}🌈",
    "🧑\u{1f3fd}\u{200d}🔧",
];
const COMBINING: &[&str] = &["e\u{301}", "a\u{308}\u{332}", "n\u{303}", "o\u{302}\u{323}"];

/// The longest prefix of `text` that is at most `bytes` long and ends on a
/// character boundary.
pub fn fit(mut text: String, bytes: usize) -> String {
    if text.len() > bytes {
        let mut end = bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

fn fill_with(bytes: usize, mut piece: impl FnMut(&mut String)) -> String {
    let mut text = String::with_capacity(bytes + 64);
    while text.len() < bytes {
        piece(&mut text);
    }
    fit(text, bytes)
}

pub fn sentence(rng: &mut SplitMix64) -> String {
    let count = rng.range_usize(5, 16);
    let mut text = String::new();
    for index in 0..count {
        let word = *rng.pick(WORDS);
        if index == 0 {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                text.extend(first.to_uppercase());
                text.push_str(chars.as_str());
            }
        } else {
            text.push(' ');
            text.push_str(word);
        }
    }
    text.push_str(if rng.chance(150) { "?" } else { "." });
    text
}

/// Plain prose, as reasoning text uses.
pub fn prose(rng: &mut SplitMix64, bytes: usize) -> String {
    fill_with(bytes, |text| {
        if !text.is_empty() {
            text.push_str(if rng.chance(120) { "\n\n" } else { " " });
        }
        text.push_str(&sentence(rng));
    })
}

/// Rare characters a user prompt may carry.
#[derive(Clone, Copy, Debug, Default)]
pub struct Extras {
    pub cjk: bool,
    pub emoji: bool,
    pub combining: bool,
    /// One 10,000-character line without spaces.
    pub long_line: bool,
}

/// A Markdown-ish user prompt of at most `bytes` bytes (and at least the
/// rare pieces it was asked to carry).
pub fn prompt(rng: &mut SplitMix64, bytes: usize, extras: Extras) -> String {
    let mut text = prose(rng, bytes);
    if rng.chance(300) {
        let _ = write!(
            text,
            "\n\n- check `{}` in `{}`\n- keep the `{}` path",
            rng.pick(IDENTIFIERS),
            rng.pick(PROJECT_FILES),
            rng.pick(IDENTIFIERS)
        );
    }
    if extras.cjk {
        let _ = write!(text, "\n\n{} {}", rng.pick(CJK), rng.pick(CJK));
    }
    if extras.emoji {
        let _ = write!(text, "\n\n{} {} done", rng.pick(EMOJI), rng.pick(EMOJI));
    }
    if extras.combining {
        let _ = write!(
            text,
            "\n\nnaïve {} {} cafe\u{301}",
            rng.pick(COMBINING),
            rng.pick(COMBINING)
        );
    }
    if extras.long_line {
        text.push_str("\n\n");
        let mut line = String::with_capacity(10_000);
        while line.len() < 10_000 {
            line.push_str(rng.pick::<&str>(WORDS));
            line.push('_');
        }
        text.push_str(&fit(line, 10_000));
    }
    text
}

/// An assistant answer of `lines` lines with headings, lists, tables and code
/// fences.
pub fn answer(rng: &mut SplitMix64, lines: usize) -> String {
    let mut text = String::new();
    let mut written = 0;
    while written < lines {
        match rng.weighted(&[3, 4, 2, 2, 5]) {
            0 => {
                let _ = writeln!(text, "## {}", sentence(rng).trim_end_matches(['.', '?']));
                written += 1;
            }
            1 => {
                for _ in 0..rng.range_usize(2, 5) {
                    let _ = writeln!(text, "- {}", sentence(rng));
                    written += 1;
                }
            }
            2 => {
                let _ = writeln!(text, "| Item | State | Bytes |");
                let _ = writeln!(text, "| --- | --- | ---: |");
                for _ in 0..rng.range_usize(2, 6) {
                    let _ = writeln!(
                        text,
                        "| `{}` | {} | {} |",
                        rng.pick(IDENTIFIERS),
                        rng.pick(WORDS),
                        rng.range(1, 99_999)
                    );
                    written += 1;
                }
                written += 2;
            }
            3 => {
                let bytes = rng.range_usize(120, 900);
                let body = code(rng, bytes);
                let _ = writeln!(text, "```rust\n{body}\n```");
                written += body.lines().count() + 2;
            }
            _ => {
                let _ = writeln!(text, "{}", sentence(rng));
                written += 1;
            }
        }
        text.push('\n');
        written += 1;
    }
    text
}

/// Source code in one of four languages.
pub fn code(rng: &mut SplitMix64, bytes: usize) -> String {
    let language = rng.below(4);
    fill_with(bytes, |text| {
        let name = *rng.pick(IDENTIFIERS);
        let other = *rng.pick(IDENTIFIERS);
        let number = rng.range(1, 4_096);
        let _ = match language {
            0 => writeln!(
                text,
                "pub fn {name}(input: &[u8], limit: usize) -> Result<usize, Error> {{\n    \
                 let used = input.len().min(limit);\n    if used > {number} {{\n        \
                 return Err(Error::Limit(\"{other}\"));\n    }}\n    Ok(used)\n}}\n"
            ),
            1 => writeln!(
                text,
                "export function {name}(rows: string[], width = {number}): string[] {{\n  \
                 return rows.map((row) => {other}(row, width));\n}}\n"
            ),
            2 => writeln!(
                text,
                "def {name}(items, limit={number}):\n    \"\"\"Return the {other} items.\"\"\"\n    \
                 return [item for item in items[:limit] if item]\n"
            ),
            _ => writeln!(
                text,
                "if [ -f \"{}\" ]; then\n  grep -n '{name}' \"{}\" | head -n {number}\nfi",
                rng.pick(PROJECT_FILES),
                rng.pick(PROJECT_FILES)
            ),
        };
    })
}

/// A unified diff.
pub fn diff(rng: &mut SplitMix64, bytes: usize) -> String {
    let file = *rng.pick(PROJECT_FILES);
    let mut text = format!("--- a/{file}\n+++ b/{file}\n");
    let body = fill_with(bytes.saturating_sub(text.len()), |text| {
        let line = rng.range(1, 900);
        let _ = writeln!(text, "@@ -{line},3 +{line},4 @@");
        let _ = writeln!(text, " {}", sentence(rng));
        let _ = writeln!(text, "-    let value = {}(input);", rng.pick(IDENTIFIERS));
        let _ = writeln!(text, "+    let value = {}(input)?;", rng.pick(IDENTIFIERS));
        let _ = writeln!(text, "+    // {}", sentence(rng));
    });
    text.push_str(&body);
    fit(text, bytes)
}

/// Cargo output with the colour escapes a terminal build prints.
pub fn cargo_log(rng: &mut SplitMix64, bytes: usize) -> String {
    fill_with(bytes, |text| match rng.weighted(&[5, 2, 2, 1]) {
        0 => {
            let _ = writeln!(
                text,
                "\u{1b}[1m\u{1b}[32m   Compiling\u{1b}[0m {}-{} v0.{}.{}",
                rng.pick(IDENTIFIERS),
                rng.pick(WORDS),
                rng.below(20),
                rng.below(10)
            );
        }
        1 => {
            let _ = writeln!(
                text,
                "\u{1b}[1m\u{1b}[33mwarning\u{1b}[0m\u{1b}[1m: unused variable: `{}`\u{1b}[0m\n  \
                     \u{1b}[1m\u{1b}[34m-->\u{1b}[0m {}:{}:{}",
                rng.pick(IDENTIFIERS),
                rng.pick(PROJECT_FILES),
                rng.range(1, 900),
                rng.range(1, 80)
            );
        }
        2 => {
            let _ = writeln!(
                text,
                "test {}::{} ... \u{1b}[32mok\u{1b}[0m",
                rng.pick(IDENTIFIERS),
                rng.pick(IDENTIFIERS)
            );
        }
        _ => {
            let _ = writeln!(
                text,
                "\u{1b}[1m\u{1b}[32m    Finished\u{1b}[0m `test` profile [unoptimized + debuginfo] \
                     target(s) in {}.{:02}s",
                rng.below(90),
                rng.below(100)
            );
        }
    })
}

/// `path:line: text` search results.
pub fn grep_lines(rng: &mut SplitMix64, bytes: usize) -> String {
    fill_with(bytes, |text| {
        let _ = writeln!(
            text,
            "{}:{}: {}",
            rng.pick(PROJECT_FILES),
            rng.range(1, 2_000),
            sentence(rng)
        );
    })
}

/// A directory listing or file search result.
pub fn listing(rng: &mut SplitMix64, bytes: usize) -> String {
    fill_with(bytes, |text| {
        let _ = writeln!(
            text,
            "src/{}/{}_{}.rs",
            rng.pick(WORDS),
            rng.pick(IDENTIFIERS),
            rng.below(100)
        );
    })
}

/// A compaction summary.
pub fn summary(rng: &mut SplitMix64, bytes: usize) -> String {
    let mut text = String::from("## Goal\n");
    text.push_str(&sentence(rng));
    text.push_str("\n\n## Progress\n");
    let body = fill_with(bytes.saturating_sub(text.len()), |text| {
        let _ = writeln!(text, "- {}", sentence(rng));
    });
    text.push_str(&body);
    fit(text, bytes)
}

pub fn identifier(rng: &mut SplitMix64) -> &'static str {
    rng.pick::<&str>(IDENTIFIERS)
}

pub fn word(rng: &mut SplitMix64) -> &'static str {
    rng.pick::<&str>(WORDS)
}

pub fn project_file(rng: &mut SplitMix64) -> &'static str {
    rng.pick::<&str>(PROJECT_FILES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builders_respect_their_sizes() {
        let mut rng = SplitMix64::new(5);
        for bytes in [0, 1, 37, 4_096, 70_000] {
            for text in [
                prose(&mut rng, bytes),
                code(&mut rng, bytes),
                diff(&mut rng, bytes),
                cargo_log(&mut rng, bytes),
                grep_lines(&mut rng, bytes),
                listing(&mut rng, bytes),
                summary(&mut rng, bytes),
            ] {
                assert!(text.len() <= bytes, "{} > {bytes}", text.len());
                assert!(
                    text.len() + 4 > bytes,
                    "{} is far below {bytes}",
                    text.len()
                );
            }
        }
    }

    #[test]
    fn fit_never_splits_a_character() {
        let text = String::from("aé👩\u{200d}💻");
        for bytes in 0..=text.len() {
            let cut = fit(text.clone(), bytes);
            assert!(cut.len() <= bytes);
            assert!(text.starts_with(&cut));
        }
    }

    #[test]
    fn prompts_carry_the_requested_rare_text() {
        let mut rng = SplitMix64::new(6);
        let text = prompt(
            &mut rng,
            200,
            Extras {
                cjk: true,
                emoji: true,
                combining: true,
                long_line: true,
            },
        );
        assert!(text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)
            || ('\u{3040}'..='\u{30ff}').contains(&c)
            || ('\u{ac00}'..='\u{d7af}').contains(&c)));
        assert!(text.contains('\u{200d}'));
        assert!(text.contains('\u{301}'));
        assert!(
            text.lines()
                .any(|line| line.len() == 10_000 && !line.contains(' '))
        );
    }
}
