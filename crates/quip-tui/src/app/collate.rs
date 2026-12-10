//! JavaScript's `localeCompare`, which Pi 1.8.0 uses to sort server names,
//! resource names and paths.

use std::cmp::Ordering;

/// ICU's root collation for the text Pi sorts. Characters compare first
/// without case: spaces, then ASCII punctuation in ICU's order (`_` and `-`
/// before `.`, `.` before `/`), then digits, then letters. Only when that
/// ties does lowercase come before uppercase, from the first difference.
/// Control characters are ignored. Other characters sort after the ASCII
/// letters by code point, where ICU would place accented letters beside
/// their base letter.
pub(super) fn locale_compare(left: &str, right: &str) -> Ordering {
    const PUNCTUATION: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    fn primary(character: char) -> Option<u32> {
        if character.is_control() {
            return None;
        }
        if let Some(index) = PUNCTUATION.find(character) {
            return Some(1 + index as u32);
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
            .filter(|character| !character.is_control())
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
