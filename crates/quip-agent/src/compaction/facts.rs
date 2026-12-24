//! Keep scoped decisions and explicit standing instructions through summary
//! rewrites. Both stay in the ordinary handoff and confer no permissions.

use super::bytes_within;

const RULES: &str = "## Standing user instructions";
const FACTS: &str = "## Project facts";
const MAX_BYTES: usize = 2_048;
const MAX_ITEMS: usize = 10;
type Entry<'a> = (&'a str, &'a str);

#[derive(Default)]
struct Handoff<'a> {
    rules: Vec<Entry<'a>>,
    facts: Vec<Entry<'a>>,
    rest: &'a str,
}

impl<'a> Handoff<'a> {
    /// Only the leading sections in an accepted handoff participate.
    /// Never interpret arbitrary headings deep in the transcript or in
    /// quoted evidence as a decision to keep or forget something.
    fn parse(mut text: &'a str) -> Option<Self> {
        let mut result = Self::default();
        while let Some((heading, body)) = text.split_once('\n') {
            let entries = match heading.trim_end() {
                RULES => &mut result.rules,
                FACTS => &mut result.facts,
                _ => break,
            };
            if !entries.is_empty() {
                return None;
            }
            text = body;
            let mut blank = false;
            for line in body.split_inclusive('\n') {
                let trimmed = line.trim();
                if blank && !trimmed.is_empty() && !trimmed.starts_with("- [") {
                    break;
                }
                text = &text[line.len()..];
                if body.len() - text.len() > MAX_BYTES + 1 {
                    return None;
                }
                // Accept loose Markdown lists, including a blank line
                // between two bullets that update different keys.
                blank = trimmed.is_empty();
                if blank {
                    continue;
                }
                let (key, value) = trimmed.strip_prefix("- [")?.split_once("] ")?;
                if entries.len() == MAX_ITEMS
                    || !(1..=48).contains(&key.len())
                    || !key
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    || value.is_empty()
                    || value.len() > 320
                    || value.chars().any(char::is_control)
                    || entries.iter().any(|(k, _)| *k == key)
                {
                    return None;
                }
                entries.push((key, value));
            }
            if entries.is_empty() {
                return None;
            }
        }
        result.rest = text;
        Some(result)
    }

    // Validate each leading block separately. A malformed facts section
    // must never cause unchecked instructions to pass through verbatim.
    fn draft(mut text: &'a str) -> Self {
        let mut result = Self::default();
        while let Some((heading, body)) = text.split_once('\n') {
            let heading = heading.trim();
            if !matches!(heading, RULES | FACTS) {
                break;
            }
            let mut rest = body;
            let mut blank = false;
            for line in body.split_inclusive('\n') {
                let trimmed = line.trim();
                if trimmed.starts_with('#')
                    || (blank && !trimmed.is_empty() && !trimmed.starts_with("- "))
                {
                    break;
                }
                rest = &rest[line.len()..];
                blank = trimmed.is_empty();
            }
            let block = text[..text.len() - rest.len()].trim();
            if let Some(parsed) = Self::parse(block) {
                if result.rules.is_empty() {
                    result.rules = parsed.rules;
                }
                if result.facts.is_empty() {
                    result.facts = parsed.facts;
                }
            }
            text = rest;
        }
        result.rest = text;
        result
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for (heading, entries) in [(RULES, &self.rules), (FACTS, &self.facts)] {
            if entries.iter().all(|(_, v)| *v == "RETIRED") {
                continue;
            }
            out.push_str(heading);
            for (key, value) in entries {
                if *value == "RETIRED" {
                    continue;
                }
                out.push_str(&format!("\n- [{key}] {value}"));
            }
            out.push_str("\n\n");
        }
        out.push_str(self.rest);
        out.truncate(out.trim_end().len());
        out
    }
}

fn carry<'a>(heading: &str, prior: Vec<Entry<'a>>, entries: &mut Vec<Entry<'a>>, room: &mut usize) {
    // Withdrawals block the old key but consume no space in the new list.
    let mut retired = Vec::new();
    entries.retain(|(key, value)| {
        if *value == "RETIRED" {
            retired.push(*key);
            false
        } else {
            true
        }
    });
    let cost = |(k, v): &Entry<'_>| k.len() + v.len() + 6;
    let mut free = MAX_BYTES.saturating_sub(entries.iter().map(cost).sum::<usize>());
    for entry @ (key, value) in prior {
        if value == "RETIRED" || retired.contains(&key) || entries.iter().any(|(k, _)| *k == key) {
            continue;
        }
        let bytes = cost(&entry);
        let total = bytes
            + if entries.is_empty() {
                heading.len() + 2
            } else {
                0
            };
        if entries.len() < MAX_ITEMS && bytes <= free && total <= *room {
            entries.push(entry);
            free -= bytes;
            *room -= total;
        }
    }
}

/// New standing rules, replacements and withdrawals need an exact line
/// from the native user in the newly covered messages. Historical quotes
/// cannot bring back a forgotten rule. Project facts may be synthesized.
pub(super) fn merge(previous: &str, complete: String, limit: u64, user_turns: &[&str]) -> String {
    merge_checked(previous, complete, limit, user_turns, &[])
}

pub(super) fn requested_rules(draft: &str) -> Vec<Entry<'_>> {
    Handoff::draft(draft).rules
}

pub(super) fn accepted_rules(summary: &str) -> Vec<Entry<'_>> {
    Handoff::parse(summary).unwrap_or_default().rules
}

/// A full review can additionally supply missing key/value pairs verified
/// against original messages. Never reuse them for withdrawals, even if a
/// second entry happens to quote the same line.
pub(super) fn merge_checked(
    previous: &str,
    complete: String,
    limit: u64,
    user_turns: &[&str],
    recovered: &[Entry<'_>],
) -> String {
    let mut next = Handoff::draft(&complete);
    let old = Handoff::parse(previous).unwrap_or_default();
    if next.rest == complete
        && next.rules.is_empty()
        && next.facts.is_empty()
        && ((old.rules.is_empty() && old.facts.is_empty())
            || complete.contains(FACTS)
            || complete.contains(RULES))
    {
        return complete;
    }
    next.rules.retain_mut(|entry| {
        if old.rules.contains(entry) {
            return true;
        }
        let withdrawal = entry.1.strip_prefix("RETIRED ");
        if withdrawal.is_none() && recovered.contains(entry) {
            return true;
        }
        let line = withdrawal.unwrap_or(entry.1);
        if !user_turns
            .iter()
            .any(|turn| turn.lines().any(|s| s.trim() == line))
        {
            return false;
        }
        if withdrawal.is_some() {
            entry.1 = "RETIRED";
        }
        true
    });
    let mut room = (bytes_within(limit) as usize).saturating_sub(next.render().len());
    carry(RULES, old.rules, &mut next.rules, &mut room);
    carry(FACTS, old.facts, &mut next.facts, &mut room);
    let out = next.render();
    if out.is_empty() {
        // A reply consisting solely of removed entries has no narrative.
        return "No other details.".into();
    }
    if out.len() as u64 <= bytes_within(limit) {
        out
    } else {
        // Canonical spacing can cost an extra newline. Fall back to
        // the narrative, never to an unchecked copy of the original.
        if next.rest.is_empty() {
            "No other details.".into()
        } else {
            next.rest.to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tight_space_preserves_the_new_answer_and_never_splits_old_facts() {
        let old = "## Project facts\n- [archive] Recorded the first read.\n- [live] Live data uses the local feed.\n\nDone.";
        for limit in 10..230 {
            let text = merge(old, "Status.".into(), limit, &[]);
            assert!(text.ends_with("Status."));
            assert!(super::super::estimate_text(&text).tokens <= limit);
            if text != "Status." {
                assert!(Handoff::parse(&text).is_some());
            }
        }
    }

    #[test]
    fn loose_markdown_lists_apply_corrections_and_reuse_retired_slots() {
        let prior = "## Project facts\n- [local] live\n- [remote] old\n- [other] retired";
        let mut changed =
            "## Project facts\r\n\r\n- [remote] new\r\n\r\n- [other] RETIRED\r\n".to_owned();
        for i in 0..8 {
            changed.push_str(&format!("- [test-{i}] verified\n"));
        }
        changed.push_str("\nNext step.");
        let result = merge(prior, changed, 8192, &[]);
        let facts = Handoff::parse(&result).unwrap();
        assert_eq!(facts.rest, "Next step.");
        assert_eq!(facts.facts.len(), MAX_ITEMS);
        assert!(facts.facts.contains(&("local", "live")));
        assert!(facts.facts.contains(&("remote", "new")));
        assert!(!result.contains("other"));
        assert!(!result.contains("old"));
    }

    #[test]
    fn malformed_sections_never_bypass_standing_rule_evidence() {
        let old = "## Standing user instructions\n- [old] Keep this rule.";
        for facts in ["- [source] Verified.", "- [bad key] Incomplete."] {
            for gap in ["\n", "\n\n"] {
                let draft = format!(
                    "{RULES}\n- [new] User rule.\n- [unchecked] Invented.{gap}{FACTS}\n{facts}\n\nNext step."
                );
                let checked = merge(old, draft, 4096, &["User rule."]);
                assert!(checked.contains("Keep this rule."));
                assert!(checked.contains("User rule."));
                assert!(!checked.contains("Invented."));
                assert!(checked.ends_with("Next step."));
            }
        }
        let bad = format!("{RULES}\n- [bad key] Invented.\n\nNext step.");
        assert_eq!(merge(old, bad, 4096, &[]), format!("{old}\n\nNext step."));
    }

    #[test]
    fn unrecognized_fact_layouts_are_never_mined_for_carryover() {
        for old in [
            "A quotation\n## Project facts\n- [key] stale",
            "## Project facts\n- [key] stale\n- [key] RETIRED",
            "## Project facts\n- [bad key] stale",
            "## Project facts\n- [key] ok\nmore",
        ] {
            assert_eq!(merge(old, "Now.".into(), 8192, &[]), "Now.");
        }
    }
}
