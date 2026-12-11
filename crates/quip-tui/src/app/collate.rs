//! JavaScript's `localeCompare`, which the reference agent 1.8.0 uses to sort
//! server names, resource names and paths.

use std::cmp::Ordering;

/// ICU's root collation for the text the reference agent sorts. Characters
/// compare first without case: tab, line feed, vertical tab, form feed and
/// carriage return, then the next-line and line and paragraph separators, then
/// spaces, then ASCII punctuation in ICU's order (`_` and `-` before `.`, `.`
/// before `/`), then digits, then letters. Only when that ties does lowercase
/// come before uppercase, from the first difference. Other control characters
/// are ignored, as ICU ignores them. Other characters sort after the ASCII
/// letters by code point, where ICU would place accented letters beside their
/// base letter.
pub(super) fn locale_compare(left: &str, right: &str) -> Ordering {
    /// The whitespace ICU sorts before the space, in its order.
    const BREAKS: [char; 8] = [
        '\t', '\n', '\u{b}', '\u{c}', '\r', '\u{85}', '\u{2028}', '\u{2029}',
    ];
    const PUNCTUATION: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    fn primary(character: char) -> Option<u32> {
        if let Some(index) = BREAKS.iter().position(|&other| other == character) {
            return Some(1 + index as u32);
        }
        if character.is_control() {
            return None;
        }
        if let Some(index) = PUNCTUATION.find(character) {
            return Some(10 + index as u32);
        }
        Some(match character {
            '0'..='9' => 100 + (character as u32 - '0' as u32),
            'a'..='z' => 200 + (character as u32 - 'a' as u32),
            'A'..='Z' => 200 + (character as u32 - 'A' as u32),
            other => 1000 + other as u32,
        })
    }
    fn uppercase(text: &str) -> impl Iterator<Item = bool> + '_ {
        text.chars()
            .filter(|&character| primary(character).is_some())
            .map(|character| character.is_ascii_uppercase())
    }
    left.chars()
        .filter_map(primary)
        .cmp(right.chars().filter_map(primary))
        .then_with(|| uppercase(left).cmp(uppercase(right)))
}

#[cfg(test)]
mod tests {
    use super::locale_compare;
    use std::cmp::Ordering;

    /// Each expected order is Node 26's `localeCompare` sort of the same strings.
    fn sorted(mut items: Vec<&str>) -> Vec<&str> {
        items.sort_by(|left, right| locale_compare(left, right));
        items
    }

    #[test]
    fn names_sort_like_javascript_locale_compare() {
        assert_eq!(
            sorted(vec![
                "zed-2", "Zed_1", "b", "B", "a10", "a9", "a-b", "ab", "a_b"
            ]),
            ["a_b", "a-b", "a10", "a9", "ab", "b", "B", "Zed_1", "zed-2"]
        );
        assert_eq!(
            sorted(vec![
                "/review", "/fix", "/Review", "/fix-all", "/fix_all", "/fix2"
            ]),
            [
                "/fix", "/fix_all", "/fix-all", "/fix2", "/review", "/Review"
            ]
        );
    }

    #[test]
    fn every_ascii_character_sorts_as_in_javascript() {
        // Node 26's `localeCompare` order of each ASCII character on its own,
        // with the next-line and line and paragraph separators. The ignored
        // controls compare equal to each other, and before the rest.
        const IGNORED: &str = "\u{0}\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\u{7}\u{8}\u{e}\u{f}\u{10}\
                               \u{11}\u{12}\u{13}\u{14}\u{15}\u{16}\u{17}\u{18}\u{19}\u{1a}\
                               \u{1b}\u{1c}\u{1d}\u{1e}\u{1f}\u{7f}";
        const ORDER: &str = "\t\n\u{b}\u{c}\r\u{85}\u{2028}\u{2029} _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$\
                             0123456789aAbBcCdDeEfFgGhHiIjJkKlLmMnNoOpPqQrRsStTuUvVwWxXyYzZ";
        let characters: Vec<(usize, String)> = IGNORED
            .chars()
            .map(|character| (0, character))
            .chain(
                ORDER
                    .chars()
                    .enumerate()
                    .map(|(index, character)| (index + 1, character)),
            )
            .map(|(group, character)| (group, character.to_string()))
            .collect();
        assert_eq!(characters.len(), 131);
        for (left_group, left) in &characters {
            for (right_group, right) in &characters {
                assert_eq!(
                    locale_compare(left, right),
                    left_group.cmp(right_group),
                    "{left:?} {right:?}"
                );
            }
        }
        // Ignored controls compare equal to nothing at all, and whitespace
        // controls are not ignored.
        for (left, right, order) in [
            ("a\tb", "ab", Ordering::Less),
            (".", "\t.", Ordering::Greater),
            ("a\nb", "a b", Ordering::Less),
            ("\u{1}a", "a", Ordering::Equal),
            ("a\u{7f}B", "ab", Ordering::Greater),
            ("\u{1}", "", Ordering::Equal),
            ("\t", "", Ordering::Greater),
        ] {
            assert_eq!(locale_compare(left, right), order, "{left:?} {right:?}");
        }
    }

    #[test]
    fn paths_sort_punctuation_before_digits_and_letters() {
        assert_eq!(
            sorted(vec![
                "/home/u/.quip/skills/zeta/SKILL.md",
                "/opt/skills/beta/SKILL.md",
                "/home/u/proj/a b/x.md",
                "/home/u/proj/a~b/x.md",
                "/home/u/proj/a$b/x.md",
                "/home/u/proj/a#b/x.md",
                "/home/u/proj/A/x.md",
                "/home/u/proj/a/x.md",
                "/home/u/proj/a.b/x.md",
            ]),
            [
                "/home/u/.quip/skills/zeta/SKILL.md",
                "/home/u/proj/a b/x.md",
                "/home/u/proj/a.b/x.md",
                "/home/u/proj/a/x.md",
                "/home/u/proj/A/x.md",
                "/home/u/proj/a#b/x.md",
                "/home/u/proj/a~b/x.md",
                "/home/u/proj/a$b/x.md",
                "/opt/skills/beta/SKILL.md",
            ]
        );
    }
}
