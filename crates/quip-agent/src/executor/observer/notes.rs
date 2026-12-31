//! An editorial proposal is data, never a tool call. Only a single existing
//! line can change. The storage layer compares the entire snapshot again.
use super::*;
use crate::redact::SecretRedactor;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    old: String,
    new: String,
    evidence: String,
}

// Keep only fingerprints between calls. A short review window still
// sees an edit near the start of a long file, including index changes.
const PAGE: usize = 512;

pub(super) struct Snapshot(Vec<[u8; 32]>);

impl Snapshot {
    pub(super) fn new(text: &str) -> Self {
        Self(
            text.as_bytes()
                .chunks(PAGE)
                .map(|block| Sha256::digest(block).into())
                .collect(),
        )
    }

    pub(super) fn change(&self, previous: &Self) -> Option<usize> {
        let first = self.0.iter().zip(&previous.0).position(|(a, b)| a != b);
        first
            .or_else(|| {
                (self.0.len() != previous.0.len()).then_some(self.0.len().min(previous.0.len()))
            })
            .map(|block| block * PAGE)
    }
}

pub(super) fn excerpt(text: &str, bytes: usize, changed: usize) -> &str {
    if text.len() <= bytes {
        return text;
    }
    let start = changed.saturating_sub(bytes / 4).min(text.len() - bytes);
    let end = start + bytes;
    let slice = &text.as_bytes()[start..end];
    let first = if start == 0 || text.as_bytes()[start - 1] == b'\n' {
        0
    } else {
        slice
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes, |i| i + 1)
    };
    let last = if end == text.len() {
        bytes
    } else {
        slice.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1)
    };
    text.get(start + first..start + last).unwrap_or_default()
}

fn protected(text: &str) -> bool {
    let line = text.trim_start_matches([' ', '#', '*', '-']).to_lowercase();
    line.starts_with(['[', '>', '<'])
        || line.split(|c: char| !c.is_alphanumeric()).any(|word| {
            matches!(
                word,
                "instruction"
                    | "instructions"
                    | "rule"
                    | "rules"
                    | "standing"
                    | "pending"
                    | "todo"
                    | "open"
                    | "unfinished"
                    | "preference"
                    | "preferences"
                    | "never"
                    | "must"
                    | "always"
                    | "permission"
                    | "permissions"
                    | "approval"
                    | "required"
                    | "remember"
                    | "user"
                    | "requested"
                    | "constraint"
                    | "constraints"
                    | "not"
                    | "no"
                    | "forbidden"
                    | "cannot"
                    | "only"
                    | "without"
                    | "approved"
                    | "forbid"
                    | "unless"
                    | "except"
                    | "denied"
                    | "avoid"
                    | "don"
                    | "can"
                    | "won"
                    | "if"
                    | "when"
                    | "while"
                    | "until"
                    | "before"
                    | "after"
                    | "may"
                    | "might"
                    | "should"
                    | "unverified"
                    | "conditional"
                    | "requires"
                    | "blocked"
                    | "rollback"
                    | "revert"
                    | "reverted"
                    | "example"
                    | "examples"
                    | "otherwise"
                    | "provided"
                    | "excepting"
                    | "unapproved"
                    | "cancelled"
                    | "canceled"
            )
        })
}

// Restrict edits to plain top-level notes. Keeping the list marker and
// spacing in the comparison prevents a changed heading, path or list level.
fn editable(line: &str) -> bool {
    let body = line.strip_prefix("- ").unwrap_or(line);
    line.len() <= 768
        && line.trim() == line
        && body.starts_with(char::is_alphanumeric)
        && !line.chars().any(char::is_control)
        && !line.contains(['`', '~', '|', '<', '>', '[', ']', '\u{2028}', '\u{2029}'])
        && !protected(line)
        && compaction::validate_review_summary(line).is_ok()
}

// A subsequence can remove a critical word. Delete exactly one copy of
// an adjacent repeated phrase and preserve all other bytes, including spaces.
fn repeated(old: &str, new: &str) -> bool {
    let before: Vec<_> = old.split(' ').collect();
    let after: Vec<_> = new.split(' ').collect();
    let count = before.len().saturating_sub(after.len());
    if count == 0 || count > 8 || count > after.len() {
        return false;
    }
    (0..=after.len() - count).any(|start| {
        let part = &before[start..start + count];
        part == &before[start + count..start + 2 * count]
            && before[..start] == after[..start]
            && before[start + count..] == after[start..]
            && part
                .iter()
                .all(|word| !word.is_empty() && word.chars().all(char::is_lowercase))
    })
}

// Match an explicit replacement of the old value under the same subject.
// The cited value must be a complete suffix, never part of an identifier.
fn replacement(evidence: &str) -> Option<(&str, &str)> {
    const MARKERS: [&str; 3] = [" replaces ", " supersedes ", " instead of "];
    let mut matches = MARKERS
        .into_iter()
        .flat_map(|marker| evidence.match_indices(marker));
    let (start, marker) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let current = &evidence[..start];
    let current = current.strip_suffix(" now").unwrap_or(current);
    let stale = &evidence[start + marker.len()..];
    if !editable(current) || !editable(stale) || current.ends_with(&format!(" {stale}")) {
        return None;
    }
    Some((current, stale))
}

fn supported(old: &str, new: &str, evidence: &str) -> bool {
    if !new.is_empty() {
        return editable(new)
            && repeated(old, new)
            && (new == evidence
                || replacement(evidence).is_some_and(|(current, _)| current == new));
    }
    if old == evidence {
        return true;
    }
    let Some((current, stale)) = replacement(evidence) else {
        return false;
    };
    let Some(prefix) = old.strip_suffix(stale) else {
        return false;
    };
    let Some(value) = current.strip_prefix(prefix) else {
        return false;
    };
    prefix.ends_with(' ')
        && prefix
            .strip_prefix("- ")
            .unwrap_or(prefix)
            .split_whitespace()
            .count()
            >= 2
        && editable(value)
        && value.split_whitespace().count() <= stale.split_whitespace().count()
        && !value.starts_with(&format!("{stale} "))
        && [value, stale].into_iter().all(|text| {
            text.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
        })
}

// Check both rows against Markdown source ranges. A hash in prose, a
// heading inside a list or quotation, or a code example cannot close a
// protected section. An underlined title may span several source lines.
fn same_section(text: &str, old: std::ops::Range<usize>, evidence: std::ops::Range<usize>) -> bool {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

    let mut events = Parser::new_ext(text, Options::ENABLE_TABLES).into_offset_iter();
    let mut depth = 0usize;
    let mut preserve = None;
    let mut found = false;
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(Tag::Heading { level, .. }) if depth == 0 => {
                if found {
                    return false;
                }
                let mut title = String::new();
                for (part, _) in events.by_ref() {
                    match part {
                        Event::End(TagEnd::Heading(_)) => break,
                        Event::Text(s) | Event::Code(s) => title.push_str(&s),
                        Event::SoftBreak | Event::HardBreak => title.push(' '),
                        _ => {}
                    }
                }
                if preserve.is_none_or(|parent| level <= parent) {
                    if protected(&title) || protected(&text[range]) {
                        preserve = Some(level);
                    } else if title.chars().any(char::is_alphanumeric) {
                        preserve = None;
                    }
                }
            }
            Event::Start(tag) => {
                let plain = matches!((depth, tag), (0, Tag::Paragraph) | (1, Tag::Item));
                depth += 1;
                if !plain
                    || preserve.is_some()
                    || (range.start != old.start && range.start != evidence.start)
                {
                    continue;
                }
                let end = range.start + text[range.clone()].trim_end_matches('\n').len();
                if range.start == old.start {
                    // Adjacent plain copies also form a single paragraph.
                    if end == evidence.end && old.end + 1 == evidence.start {
                        return true;
                    }
                    found = end == old.end;
                } else {
                    return found && end == evidence.end;
                }
            }
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
    false
}

// Find exactly one eligible pair in order, including when both rows have
// identical bytes. The line after a list item can belong to that same item.
fn target(original: &str, old: &str, evidence: &str) -> Option<usize> {
    let mut offset = None;
    let mut citation = None;
    let mut index = 0;
    let subject = old
        .strip_prefix("- ")
        .unwrap_or(old)
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let stale = replacement(evidence).map(|(_, value)| value.to_lowercase());
    for row in original.split_inclusive('\n') {
        let start = index;
        index += row.len();
        let line = row.trim_end_matches('\n');
        let trimmed = line.trim_start();
        // Leave raw HTML alone. Unspaced or overlong heading markers
        // (e.g. ##TODO) can still introduce instructions in informal notes.
        let title = trimmed.trim_start_matches('#');
        if trimmed.starts_with('<')
            || (title.len() < trimmed.len()
                && (trimmed.len() - title.len() > 6 || !title.starts_with([' ', '\t']))
                && protected(trimmed))
        {
            return None;
        }
        if line == old || line == evidence {
            // A separate block directly below a note can qualify it, even
            // when the parser correctly treats the two as separate blocks.
            let next = original[index..].lines().next().unwrap_or_default();
            if !next.is_empty()
                && !next.starts_with("- ")
                && !next.starts_with('#')
                && (line.starts_with("- ") || next != evidence)
            {
                return None;
            }
            if original[index..]
                .trim_start_matches('\n')
                .starts_with(char::is_whitespace)
            {
                return None;
            }
            if offset.is_none() && line == old {
                offset = Some(start);
            } else if offset.is_some() && citation.is_none() && line == evidence {
                citation = Some(start);
            } else {
                return None;
            }
        } else if offset.is_some() && !trimmed.is_empty() {
            // Another version of the same statement, or a subsequent
            // rollback, makes the apparent supersession ambiguous.
            let other = trimmed.to_lowercase();
            if other.contains(&subject)
                || stale.as_deref().is_some_and(|value| other.contains(value))
                || [
                    "rollback",
                    "roll back",
                    "rolled back",
                    "revert",
                    "restore",
                    "withdraw",
                    "back to",
                    "again",
                    "supersedes",
                    "replaces",
                    "instead of",
                ]
                .iter()
                .any(|word| other.contains(word))
            {
                return None;
            }
        }
    }
    let start = offset?;
    let proof = citation?;
    same_section(
        original,
        start..start + old.len(),
        proof..proof + evidence.len(),
    )
    .then_some(start)
}

pub(super) fn apply(
    original: &str,
    proposal: &str,
    secrets: Option<&SecretRedactor>,
) -> Option<String> {
    let Edit { old, new, evidence } = serde_json::from_str(proposal.strip_prefix("EDIT ")?).ok()?;
    if old.len() <= new.len()
        || original.contains('\r')
        || !editable(&old)
        || !editable(&evidence)
        || !supported(&old, &new, &evidence)
    {
        return None;
    }
    let start = target(original, &old, &evidence)?;
    // The surviving evidence follows this row, so a deletion can also
    // remove its terminating newline without changing any other bytes.
    let end = start + old.len() + usize::from(new.is_empty());
    let mut revised = original.to_owned();
    revised.replace_range(start..end, &new);
    if !revised.lines().any(|line| line == evidence)
        || KnownSecrets::default().redact_generated(&revised) != revised
        || secrets.is_some_and(|s| s.redact(&revised) != revised)
    {
        return None;
    }
    Some(revised)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "- Build using version one";
    const CURRENT: &str = "- Build using version two now replaces version one";

    fn edit(old: &str, new: &str, evidence: &str) -> String {
        format!(
            "EDIT {}",
            serde_json::json!({"old":old,"new":new,"evidence":evidence})
        )
    }

    #[test]
    fn observer_condenses_memory_only_with_surviving_evidence() {
        let text = format!("# Build\n{OLD}\n{CURRENT}\n");
        assert_eq!(
            apply(&text, &edit(OLD, "", CURRENT), None),
            Some(format!("# Build\n{CURRENT}\n"))
        );
        let shorter = "- Build using version two";
        let repeated = "- Build using version two version two";
        let duplicated = format!("{repeated}\n{CURRENT}");
        assert_eq!(
            apply(&duplicated, &edit(repeated, shorter, CURRENT), None),
            Some(format!("{shorter}\n{CURRENT}"))
        );
        for proposal in [
            edit(OLD, "", OLD),
            edit(OLD, "run now", CURRENT),
            edit(OLD, "- Build\n", CURRENT),
            edit(OLD, "", "unrelated note"),
            edit("version one", "", CURRENT),
        ] {
            assert!(apply(&text, &proposal, None).is_none());
        }
    }

    #[test]
    fn a_replacement_requires_a_later_unambiguous_fact_in_the_same_section() {
        let proposal = edit(OLD, "", CURRENT);
        for text in [
            format!("{CURRENT}\n{OLD}"),
            format!("{OLD}\n# Build\n{CURRENT}"),
            format!("# Build\n{OLD}\n# Build\n{CURRENT}"),
            format!("{OLD}\nTargets\n=======\n{CURRENT}"),
            format!("{OLD}\n{CURRENT}\n{CURRENT}"),
            format!("{OLD}\n{CURRENT}\n- Build using version one now replaces version two"),
            format!("{OLD}\n{CURRENT}\n- Rolled back to version one"),
            format!("{OLD}\n{CURRENT}\n- Version one is current"),
            format!("{OLD}\n{CURRENT}\n- Build using version three"),
            format!("{OLD}\n- Build using version zero\n{CURRENT}"),
            format!("{OLD}\n  - Test first\n{CURRENT}"),
            format!("{OLD}\n{CURRENT}\n\n   - Exception for staging"),
            format!("{OLD}\n{CURRENT}\nif the build passed"),
            format!("{OLD}\n\n  ```md\n{CURRENT}\n  ```"),
            format!("{OLD}\n\n~~~~\n~~~\n{CURRENT}\n~~~~"),
            format!("# Pending work\n## Details\n### Setup\n{OLD}\n{CURRENT}"),
            format!("Standing rules\n==============\n## Details\n{OLD}\n{CURRENT}"),
        ] {
            assert!(apply(&text, &proposal, None).is_none(), "{text}");
        }
        let text = format!("# Rules\n## Details\n# Builds\n{OLD}\n{CURRENT}");
        assert_eq!(
            apply(&text, &proposal, None),
            Some(format!("# Rules\n## Details\n# Builds\n{CURRENT}"))
        );
    }

    #[test]
    fn replacement_citations_must_match_complete_values() {
        for (old, evidence) in [
            (OLD, "- Build using version ONE"),
            (OLD, "- Build using version one with a special condition"),
            (OLD, "- Build using version one now replaces version one"),
            (
                OLD,
                "- Build using version two if verified replaces version one",
            ),
            (
                OLD,
                "- Build using version two replaces version one supersedes version one",
            ),
            (OLD, "- Build using version two now replaces rsion one"),
            (
                "- Build using release-12",
                "- Build using release-13 replaces 2",
            ),
            ("- Build using v1", "- Build using v10 replaces 1"),
            ("- Build using v1", "- Build using v2 now replaces V1"),
        ] {
            let text = format!("{old}\n{evidence}");
            assert!(
                apply(&text, &edit(old, "", evidence), None).is_none(),
                "{text}"
            );
        }
        let later = "- Build using release-13 supersedes release-12";
        let earlier = "- Build using release-12";
        let text = format!("{earlier}\n{later}\n");
        assert_eq!(
            apply(&text, &edit(earlier, "", later), None),
            Some(format!("{later}\n"))
        );
    }

    #[test]
    fn phrase_collapse_requires_one_adjacent_copy_and_an_exact_statement() {
        let line = "- Build using version two";
        let repeated = "- Build using version two version two";
        for (old, new, evidence) in [
            (repeated, line, "- Build using version twenty"),
            (repeated, line, "- Build using version two in tests"),
            (repeated, line, "- Build using version two if requested"),
            (repeated, "- Build using version", CURRENT),
            ("- Build using 2 2", "- Build using 2", "- Build using 2"),
            ("- Build using version two in staging", line, line),
            ("- Build version using version two", line, line),
            ("- Build using version two until version two", line, line),
            ("- Build  using version two version two", line, line),
            (
                "- Run if if successful",
                "- Run if successful",
                "- Run if successful",
            ),
        ] {
            let text = format!("{old}\n{evidence}");
            assert!(
                apply(&text, &edit(old, new, evidence), None).is_none(),
                "{text}"
            );
        }
        for text in [
            format!("{OLD}\n# Other\n{OLD}"),
            format!("{OLD}\n{OLD}\n{OLD}"),
            format!("{OLD}\n{OLD}\n  - A separate instruction"),
        ] {
            assert!(apply(&text, &edit(OLD, "", OLD), None).is_none());
        }
    }

    #[test]
    fn observer_finds_the_edited_part_of_long_notes_and_removes_an_exact_duplicate() {
        let early = format!("{OLD}\n{OLD}\n");
        let before = format!(
            "{}{early}{}",
            "prefix\n".repeat(80),
            "trailing\n".repeat(1200)
        );
        let after = before.replacen(OLD, CURRENT, 1);
        let offset = Snapshot::new(&after)
            .change(&Snapshot::new(&before))
            .unwrap();
        assert!(excerpt(&after, 1024, offset).contains(CURRENT));
        assert!(
            Snapshot::new(&after)
                .change(&Snapshot::new(&after))
                .is_none()
        );
        assert_eq!(
            apply(&early, &edit(OLD, "", OLD), None).unwrap(),
            format!("{OLD}\n")
        );
        let plain = "Build using version one";
        let duplicate = format!("{plain}\n{plain}");
        assert_eq!(
            apply(&duplicate, &edit(plain, "", plain), None).as_deref(),
            Some(plain)
        );
    }

    #[test]
    fn ordinary_hash_text_and_nested_headings_cannot_end_pending_work() {
        for body in [
            "#123",
            "#release",
            "#",
            "# ###",
            "\n    # Build notes",
            "\n\t# Build notes",
            "- Archives\n  # Build notes",
            "1. Archives\n   # Build notes",
            "- Archives\n  Build notes\n  ===",
            "1. Archives\n---",
            "* Archives\n---",
            "> Archives\n---",
            "Archives\n    ===",
        ] {
            let prefix = format!("## Pending work\n{body}\n");
            for evidence in [OLD, CURRENT] {
                let text = format!("{prefix}{OLD}\n{evidence}\n");
                assert!(
                    apply(&text, &edit(OLD, "", evidence), None).is_none(),
                    "{body:?}"
                );
            }
        }
    }

    #[test]
    fn only_a_clear_sibling_or_ancestor_can_reopen_memory_edits() {
        let proposal = edit(OLD, "", CURRENT);
        for title in ["## Builds", "#\tBuilds", "Builds\n======", "Builds\n------"] {
            let prefix = format!("## Rules\n### Targets\n\n{title}\n");
            let text = format!("{prefix}{OLD}\n{CURRENT}\n");
            assert_eq!(
                apply(&text, &proposal, None),
                Some(format!("{prefix}{CURRENT}\n"))
            );
        }
        for title in [
            "   ## Pending work",
            "# [ ]",
            "Pending work\nfor this project\n==============",
        ] {
            let text = format!("{title}\n{OLD}\n{CURRENT}\n");
            assert!(apply(&text, &proposal, None).is_none(), "{title:?}");
        }
    }

    #[test]
    fn a_hash_in_plain_prose_does_not_prove_independent_notes() {
        for text in [
            "#143\nBuild notes\nBuild notes",
            "Build notes\nBuild notes\n#143",
        ] {
            assert!(apply(text, &edit("Build notes", "", "Build notes"), None).is_none());
        }
    }

    #[test]
    fn observer_checks_rendered_titles_and_complete_markdown_blocks() {
        for prefix in [
            "# **Pend**ing work",
            "# Pend&#105;ng work",
            "# Unfinished work\n\n> # Builds",
            "# Rules\n\n- Details\n  # Builds",
            "# Rules\n\n~~~text\n# Builds\n~~~",
            "##TODO",
            "####### Pending work",
            "<details>\n\n# Builds",
            "## Permissions\n\n# 🔒",
        ] {
            let text = format!("{prefix}\n{OLD}\n{CURRENT}\n");
            assert!(
                apply(&text, &edit(OLD, "", CURRENT), None).is_none(),
                "{prefix}"
            );
        }
        for text in [
            format!("{OLD}\n{CURRENT}\ncontinued during testing"),
            format!("# Builds\n\n{OLD}\n{CURRENT}\n> Exception for staging"),
            format!("# Builds\n\n{OLD}\n{CURRENT}\n\n<details>"),
        ] {
            assert!(
                apply(&text, &edit(OLD, "", CURRENT), None).is_none(),
                "{text}"
            );
        }
    }

    #[test]
    fn observer_preserves_pending_work_rules_code_and_ambiguous_lines() {
        for prefix in [
            "# Pending work",
            "# Pending work\n## Details",
            "## Standing user instructions",
            "```",
            OLD,
        ] {
            let text = format!("{prefix}\n{OLD}\n{CURRENT}\n");
            assert!(apply(&text, &edit(OLD, "", CURRENT), None).is_none());
        }
        for protected in [
            "- [build] Build using version one",
            "Always build using version one",
        ] {
            let text = format!("{protected}\n{CURRENT}");
            assert!(apply(&text, &edit(protected, "", CURRENT), None).is_none());
        }
        let denied = "- Production deploy is not approved";
        let evidence = "- Production deploy uses a checklist";
        let text = format!("{denied}\n{evidence}");
        for replacement in ["", "- Production deploy is approved"] {
            assert!(apply(&text, &edit(denied, replacement, evidence), None).is_none());
        }
        for size in 0..=20 {
            assert!(excerpt("αβγ\nchoice\n", size, 4).len() <= size);
        }
    }
}
