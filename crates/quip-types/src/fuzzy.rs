//! The upstream 1.8 fuzzy matcher, ported from its `dist/fuzzy.js`.
//!
//! A query matches when its characters appear in the text in order. Lower
//! scores are better. Text is compared in lowercase UTF-16 code units and
//! scored in `f64` with the upstream operation order, so scores and orderings are the
//! same as upstream, ties included.

/// The outcome of [`fuzzy_match`]. `score` is meaningful only when `matches`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FuzzyMatch {
    pub matches: bool,
    pub score: f64,
}

/// Matches one query against one text, as the upstream `fuzzyMatch`.
///
/// A query of letters then digits, or digits then letters, that does not
/// match is retried with the two parts swapped, at a five-point penalty, so
/// `gpt4` finds `4gpt`.
pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    let query = query.to_lowercase();
    let text: Vec<u16> = text.to_lowercase().encode_utf16().collect();
    let units: Vec<u16> = query.encode_utf16().collect();
    let primary = match_query(&units, &text);
    if primary.matches {
        return primary;
    }
    let Some(swapped) = swapped_query(&query) else {
        return primary;
    };
    let units: Vec<u16> = swapped.encode_utf16().collect();
    let swapped = match_query(&units, &text);
    if !swapped.matches {
        return primary;
    }
    FuzzyMatch {
        matches: true,
        score: swapped.score + 5.0,
    }
}

/// Keeps the items whose text matches every token of `query`, best first, as
/// the upstream `fuzzyFilter`.
///
/// Tokens are separated by whitespace or `/`. A blank query keeps every item
/// in its order, and items with equal scores keep their relative order.
pub fn fuzzy_filter<T, S: AsRef<str>>(
    items: Vec<T>,
    query: &str,
    text: impl Fn(&T) -> S,
) -> Vec<T> {
    let query = query.trim_matches(is_js_whitespace);
    let tokens: Vec<&str> = query
        .split(|c: char| is_js_whitespace(c) || c == '/')
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return items;
    }
    let mut results: Vec<(T, f64)> = items
        .into_iter()
        .filter_map(|item| {
            let text = text(&item);
            let mut total = 0.0;
            for token in &tokens {
                let found = fuzzy_match(token, text.as_ref());
                if !found.matches {
                    return None;
                }
                total += found.score;
            }
            Some((item, total))
        })
        .collect();
    // Stable, as JavaScript's sort is.
    results.sort_by(|a, b| a.1.total_cmp(&b.1));
    results.into_iter().map(|(item, _)| item).collect()
}

fn match_query(query: &[u16], text: &[u16]) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch {
            matches: true,
            score: 0.0,
        };
    }
    let unmatched = FuzzyMatch {
        matches: false,
        score: 0.0,
    };
    if query.len() > text.len() {
        return unmatched;
    }
    // Greedy alignment: each query unit at its first occurrence after the previous one.
    let mut positions = Vec::with_capacity(query.len());
    let mut from = 0;
    for unit in query {
        let Some(offset) = text[from..].iter().position(|candidate| candidate == unit) else {
            return unmatched;
        };
        positions.push(from + offset);
        from += offset + 1;
    }
    let mut score = score_positions(text, &positions);
    // The greedy alignment can scatter the query over an earlier, unrelated
    // part of the text, so every contiguous occurrence is scored as well.
    let mut start = 0;
    while let Some(offset) = find(&text[start..], query) {
        let at = start + offset;
        for (k, position) in positions.iter_mut().enumerate() {
            *position = at + k;
        }
        score = score.min(score_positions(text, &positions));
        start = at + 1;
    }
    if query == text {
        score -= 100.0;
    }
    FuzzyMatch {
        matches: true,
        score,
    }
}

fn score_positions(text: &[u16], positions: &[usize]) -> f64 {
    let mut score = 0.0;
    // Upstream starts at -1, so a match at index 0 counts as consecutive.
    let mut last: i64 = -1;
    let mut consecutive: i64 = 0;
    for &position in positions {
        let i = position as i64;
        if last == i - 1 {
            consecutive += 1;
            score -= (consecutive * 5) as f64;
        } else {
            consecutive = 0;
            if last >= 0 {
                score += ((i - last - 1) * 2) as f64;
            }
        }
        if position == 0 || is_boundary(text[position - 1]) {
            score -= 10.0;
        }
        score += i as f64 * 0.1;
        last = i;
    }
    score
}

fn find(text: &[u16], query: &[u16]) -> Option<usize> {
    text.windows(query.len()).position(|window| window == query)
}

/// `/[\s\-_./:]/` applied to one UTF-16 code unit.
fn is_boundary(unit: u16) -> bool {
    matches!(unit, 0x2d | 0x5f | 0x2e | 0x2f | 0x3a)
        || char::from_u32(u32::from(unit)).is_some_and(is_js_whitespace)
}

/// JavaScript's `\s`, which `String.prototype.trim` also uses. It differs
/// from Unicode `White_Space`: it includes U+FEFF and excludes U+0085.
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `^[a-z]+[0-9]+$` becomes digits then letters, and `^[0-9]+[a-z]+$`
/// becomes letters then digits.
fn swapped_query(query: &str) -> Option<String> {
    let letters = query.bytes().take_while(u8::is_ascii_lowercase).count();
    let digits = query.bytes().take_while(u8::is_ascii_digit).count();
    let (head, tail) = query.split_at(letters.max(digits));
    let tail_is =
        |predicate: fn(&u8) -> bool| !tail.is_empty() && tail.bytes().all(|b| predicate(&b));
    if (letters > 0 && tail_is(u8::is_ascii_digit))
        || (digits > 0 && tail_is(u8::is_ascii_lowercase))
    {
        Some(format!("{tail}{head}"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ECMAScript's WhiteSpace (tab, vertical tab, form feed, U+FEFF and the
    // space separators) and LineTerminator code points, which `\s` and
    // `trim` use.
    #[test]
    fn javascript_whitespace_is_ecmascript_whitespace_and_line_terminators() {
        let ecmascript = [
            '\t', '\n', '\u{b}', '\u{c}', '\r', ' ', '\u{a0}', '\u{1680}', '\u{2000}', '\u{2001}',
            '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}',
            '\u{2009}', '\u{200a}', '\u{2028}', '\u{2029}', '\u{202f}', '\u{205f}', '\u{3000}',
            '\u{feff}',
        ];
        for c in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            assert_eq!(is_js_whitespace(c), ecmascript.contains(&c), "{c:?}");
        }
    }

    #[test]
    fn swapped_queries_need_one_letter_run_and_one_digit_run() {
        assert_eq!(swapped_query("gpt4").as_deref(), Some("4gpt"));
        assert_eq!(swapped_query("4o").as_deref(), Some("o4"));
        assert_eq!(swapped_query("mini4o"), None);
        assert_eq!(swapped_query("gpt"), None);
        assert_eq!(swapped_query("42"), None);
        assert_eq!(swapped_query("gpt-4"), None);
        assert_eq!(swapped_query(""), None);
    }

    #[test]
    fn a_blank_query_keeps_every_item_in_order() {
        let items = vec!["b", "a"];
        assert_eq!(
            fuzzy_filter(items.clone(), " \u{feff}", |item| *item),
            items
        );
        assert_eq!(fuzzy_filter(items.clone(), "//", |item| *item), items);
    }
}
