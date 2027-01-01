//! Keep standing instructions, unfinished requests and scoped decisions
//! through summary rewrites. Handoff entries confer no permissions.

use super::{CompactionError, byte_tokens, bytes_within};
use std::collections::HashSet;

const RULES: &str = "## Standing user instructions";
const PENDING: &str = "## Pending work";
const FACTS: &str = "## Project facts";
const MAX_BYTES: usize = 2_048;
const MAX_ITEMS: usize = 10;
const MAX_ENTRY_BYTES: usize = 320;
const MAX_OPEN_BYTES: usize = 1_024;
// A running list can span many requests. Its overall size still cannot
// exceed the summary budget. Bound the work of resolving duplicate keys.
const MAX_TASKS: usize = 64;
const REMINDER: &str = "Check read_history.";

// These markers rank details and local search terms only. An unmarked
// entry from an earlier checkpoint remains an ordinary open request.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Active,
    Open,
    Blocked,
}

fn status(value: &str) -> Status {
    match value.split_whitespace().next() {
        Some("ACTIVE" | "ACTIVE:") => Status::Active,
        Some("BLOCKED" | "BLOCKED:") => Status::Blocked,
        _ => Status::Open,
    }
}

fn reminder(value: &str) -> &'static str {
    match status(value) {
        Status::Active => "ACTIVE Check read_history.",
        Status::Open => REMINDER,
        Status::Blocked => "BLOCKED Check read_history.",
    }
}

// Keep the oldest keys, reserving one place for work in progress even
// when it occurs after the list limit. Never accept a closure on overflow.
fn insert_pending<'a>(entries: &mut Vec<Entry<'a>>, task: Entry<'a>) -> bool {
    if entries.len() < MAX_TASKS {
        entries.push(task);
        return true;
    }
    if status(task.1) == Status::Active && !entries.iter().any(|(_, v)| status(v) == Status::Active)
    {
        entries[MAX_TASKS - 1] = task;
    }
    false
}

fn closure(value: &str) -> bool {
    matches!(
        value.split_whitespace().next(),
        Some("DONE" | "CANCEL" | "RETIRED")
    )
}

// Keep an indented example indented. Trimming the first heading before
// parsing would silently turn quoted Markdown into a task update.
pub(super) fn trim_summary(text: &str) -> &str {
    let first = text.trim_start_matches(['\n', '\r']);
    if first.trim_start().starts_with(PENDING) {
        first.trim_end()
    } else {
        text.trim()
    }
}

type Entry<'a> = (&'a str, &'a str);

#[derive(Default)]
struct Handoff<'a> {
    rules: Vec<Entry<'a>>,
    pending: Vec<Entry<'a>>,
    facts: Vec<Entry<'a>>,
    incomplete: bool,
    rest: &'a str,
}

impl<'a> Handoff<'a> {
    /// Only the leading sections in an accepted handoff participate.
    /// Never interpret arbitrary headings deep in the transcript or in
    /// quoted evidence as a decision to keep or forget something.
    fn parse(mut text: &'a str) -> Option<Self> {
        let mut result = Self::default();
        while let Some((heading, body)) = text.split_once('\n') {
            let heading = heading.trim_end();
            let entries = match heading {
                RULES => &mut result.rules,
                PENDING => &mut result.pending,
                FACTS => &mut result.facts,
                _ => break,
            };
            text = body;
            let mut blank = false;
            for line in body.split_inclusive('\n') {
                let trimmed = line.trim();
                // render() writes adjacent entries. A blank line ends the
                // stored list even when the narrative starts with a checklist.
                if blank && !trimmed.is_empty() {
                    break;
                }
                text = &text[line.len()..];
                blank = trimmed.is_empty();
            }
            // A malformed pending list must not invalidate adjacent rules.
            // The separator before another section is outside the list's
            // byte allowance, just as it is when reading a draft.
            let block = body[..body.len() - text.len()].trim_end_matches(['\r', '\n']);
            if heading == PENDING {
                if entries.is_empty() {
                    *entries = Self::list(block, true, &mut result.incomplete).unwrap_or_default();
                }
            } else {
                // A legacy final section could contain one extra byte.
                let limit = MAX_BYTES + usize::from(text.is_empty());
                if !entries.is_empty() || block.len() > limit {
                    return None;
                }
                *entries = Self::list(block, false, &mut result.incomplete)?;
            }
        }
        result.rest = text;
        Some(result)
    }

    fn list(body: &'a str, pending: bool, incomplete: &mut bool) -> Option<Vec<Entry<'a>>> {
        let mut entries: Vec<Entry<'a>> = Vec::new();
        let mut malformed = false;
        // A list may be uniformly indented by up to three spaces. A
        // deeper bullet belongs to the preceding task, even if its label
        // looks like the key of a different, still open request.
        let lines = body.lines().filter(|line| !line.trim().is_empty());
        let indent = lines
            .clone()
            .filter(|line| Self::entry(line.trim()).is_some())
            .map(|line| line.len() - line.trim_start().len())
            .min()
            .unwrap_or(0)
            .min(3);
        let prefix = &"   "[..indent];
        for line in lines {
            // A continuation can qualify an apparent completion. Reject
            // closures but keep reading later tasks. Never treat an
            // indented example as a separate status update.
            if pending && line.strip_prefix(prefix) != Some(line.trim_start()) {
                malformed = true;
                continue;
            }
            let Some((key, mut value)) = Self::entry(line.trim()) else {
                malformed = true;
                continue;
            };
            // Allow more context for open work only. Keep the stricter
            // limits on withdrawals, completion claims, facts and rules.
            if value.len() > MAX_ENTRY_BYTES && (!pending || closure(value)) {
                malformed = true;
                continue;
            }
            if value.len() > MAX_OPEN_BYTES {
                malformed = true;
                // A long status can replace an outdated instruction. Keep
                // its key and status and reject withdrawals from this list.
                value = reminder(value);
            }
            if let Some((_, prior)) = entries.iter_mut().find(|(k, _)| *k == key) {
                malformed = true;
                if pending && !closure(value) && (closure(prior) || *prior == reminder(prior)) {
                    *prior = value;
                }
            } else if pending {
                malformed |= !insert_pending(&mut entries, (key, value));
            } else if entries.len() < MAX_ITEMS {
                entries.push((key, value));
            } else {
                malformed = true;
                break;
            }
        }
        if malformed {
            if !pending {
                return None;
            }
            // Keep well-formed open requests, but never apply an ambiguous withdrawal.
            *incomplete = true;
            entries.retain(|(_, value)| !closure(value));
        }
        (!entries.is_empty()).then_some(entries)
    }

    fn entry(line: &'a str) -> Option<Entry<'a>> {
        let (key, value) = line.strip_prefix("- [")?.split_once("] ")?;
        if !(1..=48).contains(&key.len())
            || !key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || value.is_empty()
            || value.chars().any(char::is_control)
        {
            return None;
        }
        Some((key, value))
    }

    // Model drafts may leave gaps between entries. Keep malformed keys in
    // the same list so they still invalidate ambiguous withdrawals. A link
    // or an unchecked box after a gap starts the following narrative.
    fn draft_bullet(line: &str) -> bool {
        let Some(rest) = line.strip_prefix("- [") else {
            return false;
        };
        rest.split_once(']')
            .is_none_or(|(key, tail)| key != " " && !tail.starts_with('('))
    }

    // Validate each leading block separately. A malformed work or facts section
    // must never cause unchecked instructions to pass through verbatim.
    fn draft(mut text: &'a str) -> Self {
        let mut result = Self::default();
        let mut pending_seen = false;
        while let Some((heading, body)) = text.split_once('\n') {
            if heading.trim() == PENDING && heading.trim_end() != PENDING {
                break;
            }
            let heading = heading.trim();
            if !matches!(heading, RULES | PENDING | FACTS) {
                break;
            }
            let mut rest = body;
            let mut blank = false;
            for line in body.split_inclusive('\n') {
                let trimmed = line.trim();
                // A checked item alone can be a legitimate task named x.
                // A mixed checklist belongs to the narrative. Keep a
                // cancellation candidate in the list for verification
                // against the user's own words in merge_checked.
                if heading == PENDING
                    && let Some((key, value)) = Self::entry(trimmed)
                    && ((blank && key == "x") || value.starts_with("CANCEL "))
                    && rest[line.len()..].trim_start().starts_with("- [ ] ")
                {
                    if value.starts_with("CANCEL ") {
                        rest = &rest[line.len()..];
                    }
                    break;
                }
                if trimmed.starts_with('#')
                    || (blank && !trimmed.is_empty() && !Self::draft_bullet(trimmed))
                {
                    break;
                }
                rest = &rest[line.len()..];
                blank = trimmed.is_empty();
            }
            let block = &body[..body.len() - rest.len()];
            let block = if heading == PENDING {
                block
            } else {
                block.trim()
            };
            if heading == PENDING && pending_seen {
                // Conflicting blocks cannot retire a previously open task.
                result.incomplete = true;
                result.pending.retain(|(_, value)| !closure(value));
                // A repeated heading still introduces work. Share one key
                // limit across blocks and ignore all ambiguous closures.
                if let Some(more) = Self::list(block, true, &mut result.incomplete) {
                    for (key, value) in more {
                        if closure(value) {
                            continue;
                        }
                        if let Some((_, prior)) = result.pending.iter_mut().find(|(k, _)| *k == key)
                        {
                            if *prior == reminder(prior) {
                                *prior = value;
                            }
                        } else {
                            insert_pending(&mut result.pending, (key, value));
                        }
                    }
                }
            } else {
                let entries = match heading {
                    RULES => &mut result.rules,
                    PENDING => &mut result.pending,
                    _ => &mut result.facts,
                };
                if entries.is_empty() && (heading == PENDING || block.len() <= MAX_BYTES) {
                    *entries = Self::list(block, heading == PENDING, &mut result.incomplete)
                        .unwrap_or_default();
                }
            }
            pending_seen |= heading == PENDING;
            text = rest;
        }
        result.rest = text;
        result
    }

    fn render(&self, active: Option<&str>) -> String {
        let active = active.filter(|key| self.pending.iter().any(|task| task.0 == *key));
        let mut out = String::new();
        for (heading, entries) in [
            (RULES, &self.rules),
            (PENDING, &self.pending),
            (FACTS, &self.facts),
        ] {
            if entries.iter().all(|(_, v)| *v == "RETIRED") {
                continue;
            }
            out.push_str(heading);
            for (key, value) in entries {
                if *value == "RETIRED" {
                    continue;
                }
                out.push_str(&format!("\n- [{key}] "));
                if heading == PENDING
                    && active.is_some_and(|current| current != *key)
                    && status(value) == Status::Active
                {
                    // A new focus supersedes a carried marker. Preserve the
                    // task and never expose a leading DONE or CANCEL as a
                    // closure on the next pass.
                    out.push_str("OPEN");
                    out.push_str(&value.trim_start()["ACTIVE".len()..]);
                } else {
                    out.push_str(value);
                }
            }
            out.push_str("\n\n");
        }
        out.push_str(self.rest);
        out.truncate(out.trim_end().len());
        out
    }
}

fn pending_bytes((key, value): Entry<'_>) -> usize {
    key.len() + 6 + value.len().min(reminder(value).len())
}

// Check the current key first when reserving space. Other keys compete in
// their original order. Carry the indexes so we can restore that order.
fn key_order<'a>(
    tasks: &[Entry<'a>],
    active: Option<&str>,
) -> impl Iterator<Item = (usize, Entry<'a>)> {
    let preferred = active.and_then(|key| tasks.iter().position(|task| task.0 == key));
    preferred.into_iter().map(|i| (i, tasks[i])).chain(
        tasks
            .iter()
            .copied()
            .enumerate()
            .filter(move |(i, _)| Some(*i) != preferred),
    )
}

// Reserve space for the open keys before spending it on status details.
// A longer update may correct an earlier instruction, so never substitute
// the old text for an update that did not fit.
fn carry_pending<'a>(
    tasks: Vec<Entry<'a>>,
    pending: &mut Vec<Entry<'a>>,
    room: &mut usize,
    active: Option<&str>,
) -> bool {
    let mut incomplete = false;
    let mut selected = Vec::new();
    for (index, task) in key_order(&tasks, active) {
        let count = pending.len() + selected.len();
        let heading = if count == 0 { PENDING.len() + 2 } else { 0 };
        let cost = heading + pending_bytes(task);
        if count == MAX_TASKS || cost > *room {
            incomplete = true;
            continue;
        }
        *room -= cost;
        selected.push((index, task));
    }
    // Give the current task first claim on detail, then other open work
    // before blockers. Render the selected keys in their original order.
    selected.sort_by_key(|(_, (key, value))| (active.is_some_and(|k| k != *key), status(value)));
    for (_, (_, value)) in &mut selected {
        let short = reminder(value);
        let extra = value.len().saturating_sub(short.len());
        if extra <= *room {
            *room -= extra;
        } else {
            *value = short;
            incomplete = true;
        }
    }
    selected.sort_unstable_by_key(|(index, _)| *index);
    pending.extend(selected.into_iter().map(|(_, task)| task));
    incomplete
}

// A long recap can displace a standing instruction or reduce the next
// step to a bare task name. Try a shorter recap if it would save more
// of the section. Use the real selection order and count only entries
// still in force after corrections and withdrawals. When the window
// shrinks, reserve at most half the remaining budget for each section.
// A short recap can leave more space and never needs a retry.
fn reserve_section<T>(
    room: &mut usize,
    prose: usize,
    limit: u64,
    fill: impl FnOnce(&mut usize) -> T,
) -> Result<T, CompactionError> {
    let available = (*room).max((*room + prose) / 2);
    let mut free = available;
    let result = fill(&mut free);
    let needed = available - free;
    if needed > *room {
        return Err(CompactionError::SummaryTooLarge {
            tokens: byte_tokens(bytes_within(limit) + (needed - *room) as u64),
            limit,
        });
    }
    *room -= needed;
    Ok(result)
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
    // cost includes a newline for every item. Only the separators
    // between items count towards the section body.
    let mut free = (MAX_BYTES + 1).saturating_sub(entries.iter().map(cost).sum::<usize>());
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

pub(super) fn has_pending(summary: &str) -> bool {
    Handoff::parse(summary).is_some_and(|handoff| !handoff.pending.is_empty())
}

/// Prefer active work, then the oldest other open request. A blocker can
/// still guide recall when nothing else is pending.
pub(crate) fn pending_topic(summary: &str) -> Option<String> {
    let handoff = Handoff::parse(summary)?;
    let (key, value) = handoff
        .pending
        .into_iter()
        .filter(|(_, value)| !closure(value))
        .min_by_key(|(_, value)| status(value))?;
    Some(if value == reminder(value) {
        key.to_owned()
    } else if value.len() > MAX_ENTRY_BYTES {
        // Local search keeps the last 64 terms of a long query.
        format!("{value} {key}")
    } else {
        format!("{key} {value}")
    })
}

pub(super) fn requested_rules(draft: &str) -> Vec<Entry<'_>> {
    Handoff::draft(draft).rules
}

pub(super) fn accepted_rules(summary: &str) -> Vec<Entry<'_>> {
    Handoff::parse(summary).unwrap_or_default().rules
}

/// Keep the canonical leading sections and any generated reminders or
/// outcome reports outside the observer's editable text.
pub(super) fn narrative(summary: &str) -> Option<&str> {
    let rest = Handoff::parse(summary)?.rest;
    let end = rest
        .split_inclusive('\n')
        .take_while(|line| {
            !line.starts_with("Reported change for [")
                && !line.starts_with("Pending list incomplete.")
        })
        .map(str::len)
        .sum::<usize>();
    Some(&rest[..end])
}

// Keep comparisons against the original indentation. A tab after up to
// three spaces still indents a Markdown code block.
fn plain_line(line: &str) -> bool {
    let text = line.trim_start_matches(' ');
    line.len() - text.len() < 4 && !text.starts_with(['\t', '>', '`', '~'])
}

// A summary can copy the surrounding lines of a transcript as new
// tasks. None of those entries can corroborate a cancellation.
fn standalone(turn: &str) -> Option<&str> {
    let mut lines = turn.lines().filter(|line| !line.trim().is_empty());
    let line = lines.next()?;
    (plain_line(line) && lines.next().is_none()).then(|| line.trim())
}

// A rule can be followed by an unrelated task that the summary
// paraphrases. Match only the initial group of verbatim rules, without
// searching inside the rest of the message. A withdrawal is stricter.
// It must lead a whole message of rules, since a trailing explanation
// could disavow a quoted withdrawal.
pub(super) fn direct_rules<'a>(
    turn: &'a str,
    cited: &HashSet<&str>,
) -> (HashSet<&'a str>, Option<&'a str>) {
    let mut direct = HashSet::new();
    let mut first = None;
    for line in turn.lines().filter(|line| !line.trim().is_empty()) {
        if !plain_line(line) || !cited.contains(line.trim()) {
            return (direct, None);
        }
        let text = line.trim();
        first.get_or_insert(text);
        direct.insert(text);
    }
    (direct, first)
}

/// New standing rules, replacements and withdrawals need an exact line
/// from the native user in the newly covered messages. Historical quotes
/// cannot bring back a forgotten rule. Work and facts may be summarized.
/// A full review can additionally supply missing key/value pairs verified
/// against original messages. Never reuse them for withdrawals, even if a
/// second entry happens to quote the same line.
pub(super) fn merge_checked(
    previous: &str,
    complete: String,
    limit: u64,
    user_turns: &[&str],
    recovered: &[Entry<'_>],
) -> Result<String, CompactionError> {
    let mut next = Handoff::draft(&complete);
    let old = Handoff::parse(previous).unwrap_or_default();
    if next.rest == complete
        && old.rules.is_empty()
        && old.pending.is_empty()
        && old.facts.is_empty()
    {
        return Ok(complete);
    }
    let cited = next
        .rules
        .iter()
        .map(|(_, value)| value.strip_prefix("RETIRED ").unwrap_or(value))
        .chain(old.rules.iter().map(|(_, value)| *value))
        .collect::<HashSet<_>>();
    let mut direct = HashSet::new();
    let mut leading = HashSet::new();
    if !cited.is_empty() {
        for turn in user_turns {
            let (lines, first) = direct_rules(turn, &cited);
            leading.extend(first);
            direct.extend(lines);
        }
    }
    next.rules.retain_mut(|entry| {
        if old.rules.contains(entry) {
            return true;
        }
        let withdrawal = entry.1.strip_prefix("RETIRED ");
        if withdrawal.is_none() && recovered.contains(entry) {
            return true;
        }
        if let Some(line) = withdrawal {
            entry.1 = "RETIRED";
            return leading.contains(line);
        }
        entry.1 != "RETIRED" && direct.contains(entry.1)
    });
    // Save the active task and the oldest open requests after the rules.
    // A closure applies to just one known key. Preserve its basis in this
    // handoff so the next agent can check it against the underlying record.
    let mut tasks = Vec::new();
    let mut reports = Vec::new();
    let mut updates = std::mem::take(&mut next.pending);
    let active = updates
        .iter()
        .find(|(_, value)| status(value) == Status::Active)
        .map(|(key, _)| *key);
    for (key, prior) in old.pending {
        let Some(index) = updates.iter().position(|(k, _)| *k == key) else {
            tasks.push((key, prior));
            continue;
        };
        let (_, value) = updates.remove(index);
        if !closure(value) {
            tasks.push((key, value));
        } else if value
            .strip_prefix("DONE ")
            .is_some_and(|result| !result.trim().is_empty())
            || value.strip_prefix("CANCEL ").is_some_and(|quote| {
                user_turns
                    .iter()
                    .any(|turn| standalone(turn) == Some(quote))
            })
        {
            reports.push((key, prior, value));
        } else {
            tasks.push((key, prior));
        }
    }
    tasks.extend(updates.into_iter().filter(|(_, value)| !closure(value)));
    let active = active.or_else(|| {
        tasks
            .iter()
            .find(|(_, v)| status(v) == Status::Active)
            .map(|(key, _)| *key)
    });
    let cap = usize::try_from(bytes_within(limit)).unwrap_or(usize::MAX);
    // Decide which facts supersede older ones before allocating space.
    // Otherwise a new fact could crowd out a pending request or a skipped
    // correction could bring the old value back.
    let mut facts = std::mem::take(&mut next.facts);
    for fact in old.facts {
        if !facts.iter().any(|(key, _)| *key == fact.0) {
            facts.push(fact);
        }
    }
    let used = next.render(active).len();
    let mut room = cap.saturating_sub(used);
    // With only withdrawals, the first carried block needs no trailing blank line.
    if used == 0 {
        room = room.saturating_add(2);
    }
    let prose = next.rest.len();
    reserve_section(&mut room, prose, limit, |free| {
        carry(RULES, old.rules, &mut next.rules, free)
    })?;
    let mut missing = reserve_section(&mut room, prose, limit, |free| {
        carry_pending(tasks, &mut next.pending, free, active)
    })? || next.incomplete;
    // Reported outcomes are context, never tool receipts or standing rules.
    // An unverified completion can wait for review. A cancellation
    // matched to the user's own words must never reopen for lack of space.
    let mut outcomes = String::new();
    for (key, prior, value) in reports {
        let report = format!(
            "\n\nReported change for [{key}] ({prior}) — {value}\nCheck the original messages and results before relying on this."
        );
        if report.len() <= room {
            outcomes.push_str(&report);
            room -= report.len();
        } else if value.starts_with("DONE ") {
            missing |= carry_pending(vec![(key, prior)], &mut next.pending, &mut room, active);
        }
    }
    let warning = "\n\nPending list incomplete. Check read_history for earlier requests.";
    let warning = if warning.len() <= room {
        warning
    } else {
        "\n\nPending list incomplete. Check read_history."
    };
    if missing && warning.len() <= room {
        outcomes.push_str(warning);
        room -= warning.len();
    }
    carry(FACTS, facts, &mut next.facts, &mut room);
    let mut out = next.render(active);
    if out.is_empty() {
        out.push_str(outcomes.trim_start());
    } else {
        out.push_str(&outcomes);
    }
    if out.is_empty() {
        // A reply consisting solely of removed entries has no narrative.
        return Ok("No other details.".into());
    }
    Ok(if out.len() as u64 <= bytes_within(limit) {
        out
    } else {
        // Canonical spacing can cost an extra newline. Fall back to
        // the narrative, never to an unchecked copy of the original.
        if next.rest.is_empty() {
            "No other details.".into()
        } else {
            next.rest.to_owned()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(previous: &str, complete: String, limit: u64, user_turns: &[&str]) -> String {
        merge_checked(previous, complete, limit, user_turns, &[]).unwrap()
    }

    #[test]
    fn recap_reservations_respect_corrections_withdrawals_and_smaller_windows() {
        let old = format!("{RULES}\n- [share] Keep all project files private.");
        let rule = "Share the final report with Alex.";
        let new = format!("{RULES}\n- [share] {rule}");
        let limit = 512;
        let cap = bytes_within(limit) as usize;
        let draft = format!("{new}\n\n{}", "s".repeat(cap - new.len() - 2));
        assert_eq!(merge(&old, draft.clone(), limit, &[rule]), draft);
        let withdrawal = "Remove the sharing rule.";
        let cancel = format!("{RULES}\n- [share] RETIRED {withdrawal}");
        let recap = "s".repeat(cap - cancel.len() - 2);
        assert_eq!(
            merge(&old, format!("{cancel}\n\n{recap}"), limit, &[withdrawal]),
            recap
        );
        // A previous rule can be larger than the entire new window.
        assert_eq!(merge(&old, "Next.".into(), 40, &[]), "Next.");
    }

    #[test]
    fn a_smaller_window_still_reserves_space_for_the_oldest_open_requests() {
        let mut old = PENDING.to_string();
        for i in 0..MAX_TASKS {
            old.push_str(&format!("\n- [task-{i:02}] {REMINDER}"));
        }
        let limit = 2304;
        let cap = bytes_within(limit) as usize;
        assert!(old.len() > cap);
        assert!(matches!(
            merge_checked(&old, "s".repeat(cap - 1), limit, &[], &[]),
            Err(CompactionError::SummaryTooLarge { .. })
        ));
        let recap = "s".repeat(cap / 2);
        let half = merge(&old, recap.clone(), limit, &[]);
        assert!(half.starts_with("## Pending work\n- [task-00]"));
        assert!(half.ends_with(&recap));
        assert!(half.len() <= cap);
        let short = merge(&old, "Next.".into(), limit, &[]);
        let open = Handoff::parse(&short).unwrap().pending;
        assert_eq!(open.len(), MAX_TASKS - 1);
        assert_eq!(open.first().unwrap().0, "task-00");
        assert!(short.ends_with("Next."));
        assert!(short.len() <= cap);
    }

    #[test]
    fn exact_cancellation_of_x_survives_a_following_checklist() {
        let old = format!("{PENDING}\n- [x] Publish draft.");
        for gap in ["\n", "\n\n", "\r\n \r\n"] {
            let draft = format!(
                "{PENDING}\n- [dates] Compare dates.\n\n- [x] CANCEL Do not publish.{gap}- [ ] Check totals."
            );
            for (turns, cancelled) in [(&["Do not publish."][..], true), (&[][..], false)] {
                let saved = merge(&old, draft.clone(), 1024, turns);
                assert!(saved.contains("- [ ] Check totals."));
                let next = merge(&saved, "Next.".into(), 1024, &[]);
                assert!(next.contains("Compare dates."));
                assert_eq!(next.contains("Publish draft."), !cancelled, "{gap:?}");
            }
        }
    }

    #[test]
    fn a_checklist_can_immediately_follow_a_confirmed_cancellation() {
        for key in ["x", "publish"] {
            let old = format!("{PENDING}\n- [{key}] Publish draft.");
            let draft = format!("{PENDING}\n- [{key}] CANCEL Do not publish.\n- [ ] Check totals.");
            let saved = merge(&old, draft, 1024, &["Do not publish."]);
            assert!(saved.contains("Check totals."));
            assert!(!has_pending(&saved));
        }
    }

    #[test]
    fn malformed_prose_between_indented_tasks_keeps_both_entries() {
        let old = format!("{PENDING}\n- [a] Use old location.");
        for gap in ["Malformed.", "- [bad key] Invalid."] {
            let draft =
                format!("{PENDING}\n  - [a] Use new location.\n{gap}\n  - [b] Check totals.");
            let saved = merge(&old, draft, 1024, &[]);
            let next = merge(&saved, "Next.".into(), 1024, &[]);
            assert!(next.contains("Use new location."));
            assert!(next.contains("Check totals."));
        }
    }

    #[test]
    fn a_nested_bullet_cannot_finish_an_unrelated_task() {
        let old = format!("{PENDING}\n- [archive] Verify backup.");
        let draft = format!(
            "{PENDING}\n- [chart] Check the chart.\n  - [archive] DONE Example only.\n- [dates] Compare dates."
        );
        let saved = merge(&old, draft, 1024, &[]);
        let next = merge(&saved, "Next.".into(), 1024, &[]);
        assert!(next.contains("Verify backup."));
        assert!(next.contains("Compare dates."));
    }

    #[test]
    fn a_loose_task_with_key_x_cannot_hide_a_later_cancellation() {
        let old = format!("{PENDING}\n- [publish] Publish draft.");
        let draft = format!(
            "{PENDING}\n- [dates] Compare dates.\n\n- [x] Inspect labels.\n\n- [publish] CANCEL Do not publish.\n- [third] Check backups."
        );
        let saved = merge(&old, draft, 1024, &["Do not publish."]);
        let next = merge(&saved, "Next.".into(), 1024, &[]);
        assert!(!next.contains("Publish draft."));
        assert!(next.contains("Check backups."));
        assert!(next.contains("Inspect labels."));
    }

    #[test]
    fn wrapped_status_keeps_the_original_and_the_next_task() {
        let prior = format!("{PENDING}\n- [release] Deploy and verify.");
        for wrap in [
            "    Deployment still pending.",
            "\tWaiting for the service.",
            "    - [sample] DONE Example.",
        ] {
            let draft = format!(
                "{PENDING}\n- [release] DONE Build passed.\n{wrap}\n- [dates] Compare dates."
            );
            let saved = merge(&prior, draft, 1024, &[]);
            assert!(!saved.contains("Reported change"));
            assert_eq!(
                merge(&saved, "Next.".into(), 1024, &[]),
                format!("{prior}\n- [dates] Compare dates.\n\nNext.")
            );
        }
    }

    #[test]
    fn full_rule_lists_leave_pending_work_intact_on_the_next_summary() {
        for size in [MAX_BYTES - 1, MAX_BYTES, MAX_BYTES + 1] {
            let mut rules = (0..6)
                .map(|i| format!("- [{i}] {}\n", "é".repeat(160)))
                .collect::<String>();
            rules.push_str("- [z] ");
            rules.push_str(&"z".repeat(size - rules.len()));
            let evidence = format!("{}\n{}", "é".repeat(160), rules.rsplit_once(' ').unwrap().1);
            let tasks = format!("{PENDING}\n- [a] Check the build.\n- [b] Compare dates.");
            let draft = format!("{RULES}\n{rules}\n\n{tasks}");
            // Previously accepted final lists may include one more byte.
            let legacy = format!("{RULES}\n{rules}");
            assert_eq!(accepted_rules(&legacy).len(), 7);
            let first = merge("", draft, 8192, &[&evidence]);
            let count = if size <= MAX_BYTES { 7 } else { 0 };
            assert!(has_pending(&first), "{size}");
            assert_eq!(accepted_rules(&first).len(), count);
            let second = merge(
                &first,
                format!("{PENDING}\n- [b] DONE Dates match."),
                8192,
                &[],
            );
            let third = merge(&second, "Next.".into(), 8192, &[]);
            for saved in [second, third] {
                let parsed = Handoff::parse(&saved).unwrap();
                assert_eq!(parsed.pending, [("a", "Check the build.")]);
                assert_eq!(parsed.rules.len(), count);
            }
        }
    }

    #[test]
    fn indented_examples_inside_a_draft_cannot_close_real_tasks() {
        let old = format!("{PENDING}\n- [archive] Verify the backup.");
        for gap in ["\n", "\n\n", "\r\n\r\n"] {
            for indent in ["    ", "\t", "        ", "  \t"] {
                for report in ["DONE Copied.", "CANCEL Stop."] {
                    let draft =
                        format!("{PENDING}\n- [map] Check dates.{gap}{indent}- [archive] {report}");
                    let saved = merge(&old, draft, 1024, &["Stop."]);
                    assert!(!saved.contains("Reported change"));
                    assert_eq!(
                        merge(&saved, "Next.".into(), 1024, &[]),
                        format!("{old}\n- [map] Check dates.\n\nNext.")
                    );
                }
            }
        }
    }

    #[test]
    fn checked_progress_after_a_gap_does_not_replace_a_task_named_x() {
        let old = format!("{PENDING}\n- [x] Verify the backup.");
        let draft = format!(
            "{PENDING}\n- [dates] Compare dates.\n\n- [x] Wrote the chart.\n- [ ] Check totals."
        );
        let saved = merge(&old, draft, 1024, &[]);
        assert_eq!(
            saved,
            format!(
                "{old}\n- [dates] Compare dates.\n\n- [x] Wrote the chart.\n- [ ] Check totals."
            )
        );
        assert_eq!(
            merge(&saved, "Next.".into(), 1024, &[]),
            format!("{old}\n- [dates] Compare dates.\n\nNext.")
        );
    }

    #[test]
    fn a_growing_update_keeps_its_key_without_reviving_old_instructions() {
        let rule = format!("{RULES}\n- [r] Keep it local.");
        let old = format!("{rule}\n\n{PENDING}\n- [a] Replace the copy.");
        let change = format!("Keep both copies. {}", "x".repeat(66));
        let draft = format!("{PENDING}\n- [a] {change}\n- [b] Map.");
        let limit = 135;
        assert!(super::super::estimate_text(&draft).tokens <= limit);
        let saved = merge(&old, draft, limit, &[]);
        assert!(super::super::estimate_text(&saved).tokens <= limit);
        assert!(saved.starts_with(&rule));
        assert!(!saved.contains("Replace"));
        let open = [("a", "Check read_history."), ("b", "Map.")];
        assert_eq!(Handoff::parse(&saved).unwrap().pending, open);
        let again = merge(&saved, "Next.".into(), 512, &[]);
        assert_eq!(Handoff::parse(&again).unwrap().pending, open);

        let cancel = format!("{PENDING}\n- [a] CANCEL Stop checking.");
        let ignored = merge(&again, cancel.clone(), 512, &[]);
        assert_eq!(Handoff::parse(&ignored).unwrap().pending, open);
        for closed in [
            merge(&again, cancel, 512, &["Stop checking."]),
            merge(&again, format!("{PENDING}\n- [a] DONE Verified."), 512, &[]),
        ] {
            assert_eq!(Handoff::parse(&closed).unwrap().pending, [open[1]]);
            assert!(closed.contains("Reported change for [a]"));
        }
    }

    #[test]
    fn pending_keys_get_space_before_long_descriptions() {
        let a = "Résumé. ".repeat(15);
        let b = "Check the archive.";
        let draft = format!("{PENDING}\n- [a] {}", a.trim_end());
        let full = format!("{draft}\n- [b] {b}");
        let old = format!("{PENDING}\n- [a] Started.\n- [b] {b}");
        let shortened = format!("{PENDING}\n- [a] Check read_history.\n- [b] {b}");
        let first = super::super::estimate_text(&draft).tokens;
        let last = super::super::estimate_text(&full).tokens;
        assert!(super::super::estimate_text(&shortened).tokens <= first);
        for limit in first..=last {
            let saved = merge(&old, draft.clone(), limit, &[]);
            assert!(super::super::estimate_text(&saved).tokens <= limit);
            let entries = Handoff::parse(&saved).unwrap().pending;
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[1], ("b", b));
            assert_eq!(entries[0].0, "a");
            assert_eq!(
                entries[0].1,
                if limit == last {
                    a.trim_end()
                } else {
                    "Check read_history."
                }
            );
        }
    }

    #[test]
    fn repeated_pending_sections_keep_distinct_open_tasks_and_reject_closures() {
        let old = format!("{PENDING}\n- [a] Verify the archive.");
        let draft = format!(
            "{PENDING}\n- [a] DONE Verified.\n- [b] Check dates.\n\n{FACTS}\n- [x] Local.\n\n{PENDING}\n- [b] CANCEL Stop.\n- [c] Check totals.\n\n{PENDING}\n- [d] Draw.\n\nNext."
        );
        let saved = merge(&old, draft, 2048, &["Stop."]);
        assert!(!saved.contains("Reported change"));
        assert!(saved.contains("Pending list incomplete."));
        assert_eq!(
            merge(&saved, "Next.".into(), 2048, &[]),
            format!(
                "{old}\n- [b] Check dates.\n- [c] Check totals.\n- [d] Draw.\n\n{FACTS}\n- [x] Local.\n\nNext."
            )
        );
        let blocks = (0..80)
            .map(|i| format!("{PENDING}\n- [job-{i}] Check.\n\n"))
            .collect::<String>();
        let saved = merge("", blocks, 8192, &[]);
        let entries = Handoff::parse(&saved).unwrap().pending;
        assert_eq!(entries.len(), MAX_TASKS);
        assert_eq!(entries.last().unwrap().0, "job-63");
    }

    #[test]
    fn verified_cancellation_does_not_reopen_work_when_the_report_is_too_long() {
        let old = format!("{PENDING}\n- [a] Publish.");
        let draft = format!("{PENDING}\n- [a] CANCEL Stop.\n\nPaused.");
        let limit = super::super::estimate_text(&draft).tokens;
        let saved = merge(&old, draft.clone(), limit, &["Stop."]);
        assert_eq!(saved, "Paused.");
        let kept = merge(&old, draft, limit, &[]);
        assert_eq!(kept, format!("{old}\n\nPaused."));
    }

    #[test]
    fn unfinished_requests_survive_other_work_until_individually_retired() {
        let first = format!("{PENDING}\n- [a] Build running.");
        let both = merge(
            &first,
            format!("{PENDING}\n- [b] Checking dates."),
            512,
            &[],
        );
        assert_eq!(
            both,
            format!("{PENDING}\n- [a] Build running.\n- [b] Checking dates.")
        );
        let done = merge(
            &both,
            format!("{PENDING}\n- [b] DONE Dates checked.\n\nDates checked."),
            512,
            &[],
        );
        assert!(done.starts_with(&format!("{first}\n\nDates checked.")));
        assert!(done.contains("Reported change for [b] (Checking dates.)"));
        assert!(done.contains("DONE Dates checked."));
        let omitted = merge(&done, "More changes.".into(), 512, &[]);
        assert_eq!(omitted, format!("{first}\n\nMore changes."));
        let revised = format!("{PENDING}\n- [a] Build passed. Awaiting review.");
        let active = merge(&omitted, revised.clone(), 512, &[]);
        assert_eq!(active, revised);
        let requests = (0..15)
            .map(|i| format!("\n- [job-{i}] {}", "still checking. ".repeat(10)))
            .collect::<String>();
        let many = merge(&active, format!("{PENDING}{requests}"), 4096, &[]);
        assert_eq!(Handoff::parse(&many).unwrap().pending.len(), 16);
        assert!(many.contains("Build passed."));
        let overflow = (0..72)
            .map(|i| format!("\n- [job-{i}] Check {i}."))
            .collect::<String>();
        let over = merge(&active, format!("{PENDING}{overflow}"), 8192, &[]);
        assert!(over.starts_with(&active));
        assert_eq!(Handoff::parse(&over).unwrap().pending.len(), MAX_TASKS);
        assert!(over.contains("Pending list incomplete."));
        let closed = merge(
            &active,
            format!("{PENDING}\n- [a] DONE Review accepted.\n\nReviewed."),
            512,
            &[],
        );
        assert!(closed.starts_with("Reviewed."));
        assert!(closed.contains("DONE Review accepted."));
        assert!(Handoff::parse(&closed).unwrap().pending.is_empty());
        assert_eq!(merge(&closed, "Next.".into(), 512, &[]), "Next.");
    }

    #[test]
    fn tight_space_carries_rules_then_whole_requests_before_facts() {
        let rule = format!("{RULES}\n- [x] Stay local.");
        let task = format!("{PENDING}\n- [x] Check résumé.");
        let old = format!("{rule}\n\n{task}\n\n{FACTS}\n- [x] Local.");
        let both = format!("{rule}\n\n{task}\n\nNext.");
        let limit = super::super::estimate_text(&both).tokens;
        assert_eq!(merge(&old, "Next.".into(), limit, &[]), both);
        let alone = format!("{task}\n\nNext.");
        let limit = super::super::estimate_text(&alone).tokens;
        assert_eq!(
            merge(
                &task,
                format!("{FACTS}\n- [r] New fact.\n\nNext."),
                limit,
                &[]
            ),
            alone
        );
        let crowded = format!("{PENDING}\n- [a] {}\n- [b] Short.", "x".repeat(100));
        let change = format!("{PENDING}\n- [b] DONE Checked.\n\n{}", "y".repeat(65));
        let saved = merge(&crowded, change, 203, &[]);
        assert!(saved.contains("Pending list incomplete."));
        assert!(saved.contains("- [b] Short."));
        let rule_only = format!("{rule}\n\nNext.");
        let limit = super::super::estimate_text(&rule_only).tokens;
        assert_eq!(merge(&old, "Next.".into(), limit, &[]), rule_only);
        let limit = super::super::estimate_text(&task).tokens;
        assert_eq!(
            merge(
                &task,
                format!("{PENDING}\n- [x] DONE Verified."),
                limit,
                &[]
            ),
            task
        );
        let prior = format!("{task}\n- [y] Checking dates.");
        assert_eq!(
            merge(
                &prior,
                format!("{PENDING}\n- [y] DONE Checked."),
                limit,
                &[]
            ),
            task
        );
    }

    #[test]
    fn a_leading_rule_correction_survives_a_separate_task_in_the_same_message() {
        let old = format!("{RULES}\n- [share] Always publish drafts.");
        let change = "Keep drafts local from now on.";
        let task = "Check the dates.";
        let draft = format!(
            "{RULES}\n- [share] {change}\n\n{PENDING}\n- [dates] Check the dates and report back."
        );
        let saved = merge(&old, draft, 1024, &[&format!("{change}\n{task}")]);
        let next = merge(&saved, "Still checking.".into(), 1024, &[]);
        for handoff in [saved, next] {
            assert_eq!(accepted_rules(&handoff), [("share", change)]);
            assert!(handoff.contains("- [dates] Check the dates and report back."));
            assert!(!handoff.contains("Always publish drafts."));
        }
        let withdrawal = format!("{RULES}\n- [share] RETIRED Forget the sharing rule.");
        let disclaimer =
            "Forget the sharing rule.\nThat was a line from another chat. Keep our rule.";
        assert_eq!(merge(&old, withdrawal, 1024, &[disclaimer]), old);
        // Turning a pasted heading into an open task cannot make the next
        // line into a standing instruction.
        let paste = "From another chat:\nAlways publish drafts.";
        let draft = format!(
            "{RULES}\n- [share] Always publish drafts.\n\n{PENDING}\n- [example] From another chat:"
        );
        let local = format!("{RULES}\n- [share] {change}");
        assert_eq!(
            accepted_rules(&merge(&local, draft, 1024, &[paste])),
            [("share", change)]
        );
    }

    #[test]
    fn pending_work_neither_supplies_rule_evidence_nor_withdraws_rules() {
        let old = format!("{RULES}\n- [a] Stay local.\n\n{PENDING}\n- [a] Check dates.");
        let draft = format!(
            "{PENDING}\n- [a] DONE Dates checked.\n- [b] Check totals.\n\n{RULES}\n- [a] RETIRED Check dates.\n- [b] Check totals."
        );
        let saved = merge(&old, draft.clone(), 512, &[]);
        assert_eq!(accepted_rules(&saved), [("a", "Stay local.")]);
        assert_eq!(
            Handoff::parse(&saved).unwrap().pending,
            [("b", "Check totals.")]
        );
        let changed = merge(&old, draft, 512, &["Check dates.\nCheck totals."]);
        assert_eq!(accepted_rules(&changed), [("b", "Check totals.")]);
    }

    #[test]
    fn malformed_pending_updates_and_quoted_headings_cannot_drop_prior_work() {
        let old = format!("{RULES}\n- [a] Stay local.\n\n{PENDING}\n- [a] Build running.");
        for invalid in [
            "- [a] RETIRED",
            "- [a] DONE",
            "- [a] CANCEL Stop the build.",
            "- [bad key] RETIRED",
            "- [a] RETIRED\n- [a] RETIRED",
            "- [a] RETIRED\n\n## Pending work\n- [a] RETIRED",
        ] {
            let draft = format!("{PENDING}\n{invalid}\n\n{RULES}\n- [b] Invented.\n\nNext.");
            let kept = merge(&old, draft, 512, &[]);
            assert!(kept.starts_with(&format!("{old}\n\nNext.")));
            assert!(!kept.contains("Invented."));
        }
        for quoted in [
            format!("Quoted output\n{PENDING}\n- [a] RETIRED\n\n{RULES}\n- [b] Invented."),
            format!("    {PENDING}\n    - [a] DONE Done."),
        ] {
            let saved = merge(&old, quoted.clone(), 512, &[]);
            assert_eq!(saved, format!("{old}\n\n{quoted}"));
            assert_eq!(
                merge(&saved, "Next.".into(), 512, &[]),
                format!("{old}\n\nNext.")
            );
        }
    }

    #[test]
    fn conflicting_pending_entries_keep_open_work_without_relaxing_rule_validation() {
        let rule = format!("{RULES}\n- [x] Stay local.");
        let draft = format!(
            "{RULES}\n- [x] New rule.\n- [x] New rule.\n\n{PENDING}\n- [a] RETIRED\n- [a] Building.\n- [b] Checking.\n- [bad key] Invalid."
        );
        let saved = merge(&rule, draft, 512, &["New rule."]);
        assert_eq!(
            saved,
            format!(
                "{rule}\n\n{PENDING}\n- [a] Building.\n- [b] Checking.\n\nPending list incomplete. Check read_history for earlier requests."
            )
        );
        assert_eq!(
            accepted_rules(&format!("{rule}\n\n{PENDING}\n- [bad key] Invalid.")),
            [("x", "Stay local.")]
        );
    }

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
    fn a_checklist_after_a_saved_section_cannot_erase_or_add_work() {
        let open = format!("{PENDING}\n- [archive] Verify the copy.");
        let saved = format!("{open}\n\n{FACTS}\n- [cache] Local.");
        for summary in [&saved, &open] {
            for prose in [
                "- [ ] Check dates.",
                "- [x] Chart ready.",
                "- [Chart](chart.md)",
            ] {
                let first = merge(summary, prose.into(), 512, &[]);
                assert_eq!(first, format!("{summary}\n\n{prose}"));
                assert_eq!(
                    merge(&first, "Next.".into(), 512, &[]),
                    format!("{summary}\n\nNext.")
                );
            }
        }
    }

    #[test]
    fn draft_sections_keep_progress_bullets_as_narrative() {
        let tasks = format!("{PENDING}\n- [archive] Verify the copy.\n- [map] Read the map.");
        for prose in [
            "- Chart ready.\n- Check dates.",
            "- [ ] Check dates.",
            "- [Chart](chart.md)",
        ] {
            let draft = format!(
                "{PENDING}\r\n\r\n- [archive] Verify the copy.\r\n\r\n- [map] Read the map.\r\n\r\n{prose}"
            );
            let saved = merge("", draft, 512, &[]);
            assert_eq!(saved, format!("{tasks}\n\n{prose}"));
            assert_eq!(
                merge(&saved, "Next.".into(), 512, &[]),
                format!("{tasks}\n\nNext.")
            );
        }
    }

    #[test]
    fn active_work_keeps_long_details_across_checkpoints_and_guides_recall() {
        let old = format!("{PENDING}\n- [a] BLOCKED: Waiting for access.\n- [b] Check dates.");
        let progress = format!(
            "ACTIVE {}Both builds passed. Review both diffs.",
            "résumé ".repeat(80)
        );
        let update = format!("{PENDING}\n- [review] {progress}");
        let saved = merge(&old, update, 4096, &[]);
        let again = merge(&saved, "Check the results.".into(), 4096, &[]);
        for summary in [&saved, &again] {
            assert!(summary.starts_with(&format!("{old}\n- [review] {progress}")));
            assert!(!summary.contains("Pending list incomplete."));
            assert_eq!(
                pending_topic(summary).unwrap(),
                format!("{progress} review")
            );
        }
        let done = format!("{PENDING}\n- [review] DONE Both diffs reviewed.");
        let saved = merge(&again, done, 4096, &[]);
        assert_eq!(pending_topic(&saved).unwrap(), "b Check dates.");
        let done = format!("{PENDING}\n- [b] DONE Checked.");
        let saved = merge(&saved, done, 4096, &[]);
        assert_eq!(
            pending_topic(&saved).unwrap(),
            "a BLOCKED: Waiting for access."
        );
    }

    #[test]
    fn active_details_get_room_before_an_older_blocker_without_moving_keys() {
        let old = format!(
            "{PENDING}\n- [a] BLOCKED Waiting for {}.",
            "access ".repeat(30)
        );
        let task = format!("- [b] ACTIVE {}Review the draft.", "é".repeat(180));
        let expected = format!("{PENDING}\n- [a] BLOCKED {REMINDER}\n{task}");
        let limit = super::super::estimate_text(&expected).tokens;
        let saved = merge(&old, format!("{PENDING}\n{task}"), limit, &[]);
        assert_eq!(saved, expected);
        let shorter =
            format!("{PENDING}\n- [a] BLOCKED {REMINDER}\n- [b] ACTIVE {REMINDER}\n\nNext.");
        let limit = super::super::estimate_text(&shorter).tokens;
        let saved = merge(&saved, "Next.".into(), limit, &[]);
        assert_eq!(saved, shorter);
        assert_eq!(pending_topic(&saved).unwrap(), "b");
    }

    #[test]
    fn a_new_active_task_supersedes_an_omitted_marker_without_closing_the_task() {
        let old = format!("{PENDING}\n- [first] ACTIVE DONE requires both checks.");
        let update = format!("{PENDING}\n- [second] ACTIVE: Compare dates.");
        let backlog = (1..MAX_TASKS)
            .map(|index| format!("\n- [job-{index}] Keep this job."))
            .collect::<String>();
        for (prior, draft) in [
            (format!("{old}{backlog}"), update.clone()),
            (
                String::new(),
                format!(
                    "{PENDING}{backlog}\n- [extra] Waiting.\n- [second] ACTIVE: Compare dates."
                ),
            ),
        ] {
            let saved = merge(&prior, draft, 8192, &[]);
            assert_eq!(Handoff::parse(&saved).unwrap().pending.len(), MAX_TASKS);
            assert!(saved.contains("[job-1]"));
            assert_eq!(
                pending_topic(&saved).unwrap(),
                "second ACTIVE: Compare dates."
            );
            assert!(saved.contains("Pending list incomplete."));
        }
        let limit = super::super::estimate_text(&update).tokens;
        assert_eq!(merge(&old, update.clone(), limit, &[]), update);
        let saved = merge(&old, update, 4096, &[]);
        let again = merge(&saved, "Next.".into(), 4096, &[]);
        for summary in [&saved, &again] {
            assert!(summary.contains("- [first] OPEN DONE requires both checks."));
            assert_eq!(
                pending_topic(summary).unwrap(),
                "second ACTIVE: Compare dates."
            );
        }
    }

    #[test]
    fn oversized_pending_descriptions_keep_the_key_and_discard_stale_details() {
        let kept = "- [archive] Check read_history.";
        let full = "é".repeat(MAX_OPEN_BYTES / 2);
        let boundary = format!("{PENDING}\n- [archive] {full}");
        assert_eq!(merge("", boundary.clone(), 4096, &[]), boundary);
        for prior in ["", "## Pending work\n- [archive] Use the old location."] {
            for long in [format!("{full}x"), "x".repeat(MAX_OPEN_BYTES + 1)] {
                let draft = format!("{PENDING}\n- [archive] {long}\n- [chart] Check.");
                let saved = merge(prior, draft, 4096, &[]);
                assert!(saved.contains("Pending list incomplete."));
                assert!(!saved.contains("old location"));
                assert!(!saved.contains(&long));
                assert_eq!(
                    merge(&saved, "Next.".into(), 4096, &[]),
                    format!("{PENDING}\n{kept}\n- [chart] Check.\n\nNext.")
                );
            }
        }
    }

    #[test]
    fn oversized_drafts_cannot_close_other_tasks_or_supply_rules() {
        let old = format!("{PENDING}\n- [a] Verify.\n- [b] Review.");
        let long = "x".repeat(321);
        for value in [
            format!("DONE {long}"),
            format!("CANCEL {long}"),
            format!("RETIRED {long}"),
            format!("a\t{long}"),
        ] {
            let draft = format!("{PENDING}\n- [a] {value}\n- [b] DONE Reviewed.");
            let saved = merge(&old, draft, 4096, &[&long]);
            assert_eq!(
                merge(&saved, "Next.".into(), 4096, &[]),
                format!("{old}\n\nNext.")
            );
        }
        let status = "x".repeat(MAX_OPEN_BYTES + 1);
        let draft = format!(
            "{PENDING}\n- [a] {status}\n- [b] DONE Reviewed.\n\n{RULES}\n- [a] {long}\n\n{FACTS}\n- [x] {long}"
        );
        let saved = merge(&old, draft, 4096, &[&long]);
        assert!(accepted_rules(&saved).is_empty());
        assert_eq!(
            merge(&saved, "Next.".into(), 4096, &[]),
            format!("{PENDING}\n- [a] Check read_history.\n- [b] Review.\n\nNext.")
        );
    }

    #[test]
    fn a_short_open_description_can_fill_an_oversized_placeholder() {
        let old = format!("{PENDING}\n- [archive] Use the old location.");
        for gap in ["\n", "\n\n## Pending work\n"] {
            let draft = format!(
                "{PENDING}\n- [archive] {}{gap}- [archive] Use the new location.\n- [archive] DONE Finished.",
                "x".repeat(MAX_OPEN_BYTES + 1)
            );
            let saved = merge(&old, draft, 4096, &[]);
            assert!(saved.contains("Pending list incomplete."));
            assert_eq!(
                merge(&saved, "Next.".into(), 4096, &[]),
                format!("{PENDING}\n- [archive] Use the new location.\n\nNext.")
            );
        }
    }

    #[test]
    fn a_spaced_malformed_entry_cannot_validate_a_partial_update() {
        let first = format!("{PENDING}\n- [a] Verify the archive.");
        let a = "- [a] Waiting for the volume.";
        let b = "- [b] Review the chart.";
        for (bad, extra) in [
            ("- [bad key] No access.", ""),
            ("- [c_d] Waiting.", ""),
            (
                format!("- [c] {}", "x".repeat(MAX_OPEN_BYTES + 1)).as_str(),
                "- [c] Check read_history.\n",
            ),
        ] {
            for change in ["", "- [a] DONE Archive checked.\n"] {
                let draft = format!("{PENDING}\n{change}\n{bad}\n{a}\n{b}");
                let saved = merge(&first, draft, 1024, &[]);
                assert!(saved.contains("Pending list incomplete."));
                assert!(!saved.contains("DONE"));
                assert_eq!(
                    merge(&saved, "Next.".into(), 1024, &[]),
                    format!("{PENDING}\n{a}\n{extra}{b}\n\nNext.")
                );
            }
            let rule = format!("{RULES}\n- [a] Keep local.");
            let proposed = format!("{RULES}\n- [a] Upload.\n\n{bad}\n\nNext.");
            assert_eq!(
                merge(&rule, proposed, 1024, &["Upload."]),
                format!("{rule}\n\nNext.")
            );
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
