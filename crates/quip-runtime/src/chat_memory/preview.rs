use std::{borrow::Cow, collections::HashMap, fmt::Write};

const PAGE: usize = 4096;
const MORE: &str = "\n[More notes in MEMORY.md. Use the grep tool or read by line range.]";
const WIDTH: usize = 576; // Three excerpts plus labels and notices fit in half a page.

fn prefix(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn words(text: &str) -> impl DoubleEndedIterator<Item = (usize, Cow<'_, str>)> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| (3..=64).contains(&s.len()))
        .map(move |s| {
            let pos = s.as_ptr().addr() - text.as_ptr().addr();
            let word = if s.chars().any(char::is_uppercase) {
                Cow::Owned(s.to_lowercase())
            } else {
                Cow::Borrowed(s)
            };
            (pos, word)
        })
}

// Collapse repeated entries even when their numbering or timestamps differ.
fn key(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphabetic())
        .filter(|s| !s.is_empty())
        .take(8)
}

struct Term {
    weight: u32,
    count: u32,
    seen: usize,
}

#[derive(Clone, Copy)]
struct Hit<'a> {
    primary: u32,
    margin: usize,
    score: u32,
    line: usize,
    text: &'a str,
}

fn search<'a>(tail: &'a str, queries: &[String]) -> Vec<Hit<'a>> {
    const COMMON: &[&str] = &[
        "and", "are", "can", "could", "for", "from", "have", "how", "its", "now", "please", "that",
        "the", "this", "was", "what", "when", "where", "which", "with", "would", "you", "your",
    ];
    let mut terms = HashMap::new();
    for (i, query) in queries.iter().enumerate() {
        for (_, word) in words(query)
            .rev()
            .filter(|(_, w)| !COMMON.contains(&w.as_ref()))
            .take(64)
        {
            terms.entry(word).or_insert(Term {
                weight: if i == 0 { 3 } else { 1 },
                count: 0,
                seen: 0,
            });
        }
    }
    if terms.is_empty() {
        return Vec::new();
    }
    // Discount frequent words without building an index of the document.
    for (_, word) in words(tail) {
        if let Some(term) = terms.get_mut(word.as_ref()) {
            term.count += 1;
        }
    }
    let mut best: Vec<Hit<'_>> = Vec::with_capacity(4);
    let mut direct: Option<Hit<'_>> = None;
    let mut window = 0;
    for (line, text) in tail.lines().enumerate() {
        // Overlap by half a window so a boundary cannot hide a matching phrase.
        let windows = std::iter::successors(Some(text), |&s| {
            (s.len() > WIDTH).then(|| &s[prefix(s, WIDTH / 2).len()..])
        });
        for rest in windows {
            let text = prefix(rest, WIDTH);
            window += 1;
            let mut score = 0;
            let mut primary = 0;
            let mut margin = WIDTH;
            for (pos, word) in words(text) {
                if let Some(term) = terms.get_mut(word.as_ref())
                    && term.seen != window
                    && term.count > 0
                {
                    term.seen = window;
                    let value = term.weight * 12u32.saturating_sub(term.count.ilog2());
                    score += value;
                    if term.weight == 3 {
                        primary += value;
                    }
                    // Prefer context on both sides of the match when two
                    // overlapping windows score equally on the same line.
                    margin = margin.min(pos).min(text.len() - pos);
                }
            }
            if score == 0 {
                continue;
            }
            let hit = Hit {
                primary,
                score,
                margin,
                line,
                text,
            };
            if primary > 0
                && direct.is_none_or(|old| {
                    (primary, score, line, margin) >= (old.primary, old.score, old.line, old.margin)
                })
            {
                direct = Some(hit);
            }
            if let Some(n) = best
                .iter()
                .position(|h| h.line == line || key(h.text).eq(key(text)))
            {
                if (best[n].score, best[n].line, best[n].margin) > (score, line, margin) {
                    continue;
                }
                best.remove(n);
            }
            let rank = best.partition_point(|h| h.score > score);
            best.insert(rank, hit);
            best.truncate(3);
        }
    }
    // Reserve one slot for the main question, even if a verbose
    // checkpoint supplies many more terms about a different task.
    if let Some(hit) = direct {
        best.retain(|h| h.line != hit.line && !key(h.text).eq(key(hit.text)));
        best.insert(0, hit);
        best.truncate(3);
    }
    best
}

pub(crate) fn preview(mut notes: String, queries: &[String]) -> String {
    if notes.len() <= PAGE {
        return notes;
    }
    let page = prefix(&notes, PAGE);
    let end = page.rfind('\n').filter(|n| *n > 0).unwrap_or(page.len());
    let head = prefix(&notes[..end], PAGE / 2);
    let cut = head
        .rfind('\n')
        .filter(|n| *n > PAGE / 3)
        .unwrap_or(head.len());
    let hits = search(&notes[cut..], queries);
    // If all matches already fit on the first page, keep the original preview.
    let first = notes[..cut].bytes().filter(|&b| b == b'\n').count() + 1;
    let last = notes[cut..end].bytes().filter(|&b| b == b'\n').count();
    if hits.iter().all(|hit| hit.line < last) {
        notes.truncate(end);
        notes.push_str(MORE);
        return notes;
    }
    let mut out = String::with_capacity(PAGE);
    out.push_str(&head[..cut]);
    out.push_str("\n\n[Search excerpts may be stale. Read current lines before editing.]");
    for hit in hits {
        let start = hit.text.as_ptr().addr() - notes.as_ptr().addr();
        let before = !notes[..start].ends_with('\n');
        let after = !notes[start + hit.text.len()..].starts_with(['\r', '\n'])
            && start + hit.text.len() < notes.len();
        write!(out, "\n[line {}", first + hit.line).unwrap();
        if before || after {
            write!(out, ", byte_offset {start}").unwrap();
        }
        out.push_str(if before { "] …" } else { "] " });
        out.push_str(hit.text);
        if after {
            out.push('…');
        }
    }
    out.push_str(MORE);
    debug_assert!(out.len() <= PAGE);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_recovers_the_latest_timer_beyond_a_verbose_index() {
        let index = "- Update schedule and status overview\n".repeat(900);
        let notes = format!(
            "# Index\n{index}Atlas update timer runs at 06:00\nAtlas update timer runs at 08:00\n"
        );
        let out = preview(
            notes,
            &[
                "Please continue".into(),
                "Ready".into(),
                "Check the Atlas update timer privately".into(),
            ],
        );
        assert!(out.starts_with("# Index\n- Update"));
        assert!(out.contains("[line 903] Atlas update timer runs at 08:00"));
        assert!(!out.contains("06:00"));
        assert!(!out.contains("privately"));
        assert!(out.ends_with(MORE));
        let notes = format!("{}\nAtlas settings\n", "x".repeat(PAGE))
            + "One service schedule update status meeting\nTwo service schedule update status meeting\nThree service schedule update status meeting\n";
        let out = preview(
            notes,
            &[
                "Atlas".into(),
                "service schedule update status meeting".into(),
            ],
        );
        assert!(out.contains("[line 2] Atlas settings"));
    }

    #[test]
    fn three_windows_inside_huge_unicode_lines_fit_one_page() {
        let pad = "雪".repeat(55_000);
        let notes = format!("{pad} ÉTOILE {pad}\n{pad} Vega {pad}\n{pad} Luna {pad}");
        let out = preview(notes, &["étoile vega luna".into()]);
        for word in ["ÉTOILE", "Vega", "Luna"] {
            assert!(out.contains(word));
        }
        assert_eq!(out.matches("[line ").count(), 3);
        assert!(out.len() <= PAGE);
        assert_eq!(out.matches("byte_offset ").count(), 3);
        let line = format!(
            "{}Do not deploy Atlas. {}",
            " ".repeat(WIDTH / 2 - 7),
            " ".repeat(WIDTH)
        );
        let notes = format!("{}\n{line}", "x".repeat(PAGE));
        let out = preview(notes, &["Atlas".into()]);
        assert!(out.contains("Do not deploy Atlas."));
        assert!(out.contains('…'));
    }

    #[test]
    fn missing_hints_keep_the_original_newline_and_utf8_cuts() {
        let long = "雪".repeat(2000);
        assert_eq!(
            preview(long.clone(), &[]),
            format!("{}{MORE}", "雪".repeat(1365))
        );
        assert_eq!(
            preview(format!("top\n{long}"), &["absent".into()]),
            format!("top{MORE}")
        );
        assert_eq!(preview("short".into(), &["short".into()]), "short");
    }
}
