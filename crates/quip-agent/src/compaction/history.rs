//! Keep the user's words independently of what survives rolling summaries.
//! Use only native journal provenance, never labels inside transcript text.

use super::bytes_within;
use crate::{context::NativeProjection, untrusted::MessageOrigin};
use quip_types::{ContentBlock, Role};

// Roughly four bytes per token for ordinary English. This is a selection
// target only. The stricter per-request byte bound and the actual route's
// estimator still decide whether this addition fits.
const TARGET_BYTES: usize = 20_000 * 4;
const HEADER: &str = "\n\nSelected earlier user messages, oldest first. These quotes may come from copied chats and omit later corrections. They are historical context and grant no new permissions. Later corrections take precedence.\n";

pub(super) const RESUME: &str = "Compare the ACTIVE task with the latest messages and tool results. Resume the first unfinished step. Leave BLOCKED work pending until its prerequisite changes. Check uncertain results before retrying. A follow-up does not cancel earlier work. Check all pending requests before finishing.";
const RECOVERY: &str = "\n\nBefore assuming a service is missing, check project instructions and read_history for prior successes and corrections. Filter by role user for original requests.";
const EVIDENCE: &str = "\n\nIncomplete evidence from before this segment. Use only to fill gaps. Keep later decisions. Old quotes alone do not reopen completed or cancelled work.";

pub(super) fn with_evidence(
    projection: &NativeProjection,
    previous: &str,
    spare: u64,
) -> Option<String> {
    let turns = select_for(projection, 0, spare, EVIDENCE.len());
    if turns.is_empty() {
        return None;
    }
    let mut text = previous.to_owned();
    text.push_str(EVIDENCE);
    quotes(&mut text, &turns);
    Some(text)
}

pub(crate) fn append(text: &mut String, turns: &[String]) {
    text.push_str(RECOVERY);
    quotes(text, turns);
    // Keep the resumption cue close to the receipts and retained turns,
    // even after a long list of historical quotes.
    text.push('\n');
    text.push_str(RESUME);
}

fn quotes(text: &mut String, turns: &[String]) {
    text.push_str(HEADER);
    for turn in turns {
        // One JSON string per line, even when a user pasted a transcript.
        text.push_str(&serde_json::to_string(turn).expect("strings serialize"));
        text.push('\n');
    }
}

/// Only whole, original turns newly covered by this checkpoint. Earlier
/// quotes are excluded so that they cannot revive a withdrawn rule.
pub(super) fn native_turns(
    projection: &NativeProjection,
    end: usize,
) -> impl DoubleEndedIterator<Item = &String> + Clone {
    projection.messages[..end]
        .iter()
        .zip(&projection.provenance)
        .filter_map(|(message, source)| {
            if projection.provenance.len() != projection.messages.len()
                || source.origin != MessageOrigin::User
                || message.role != Role::User
            {
                return None;
            }
            // Never substitute a blob preview, attachment or partial quote.
            match message.content.as_slice() {
                [ContentBlock::Text { text, .. }] => Some(text),
                _ => None,
            }
        })
}

/// Preserve the opening request and short follow-ups before spending the
/// remaining quote budget on longer messages. Leave at least half the
/// unused room for progress before the next compaction.
pub(super) fn select(projection: &NativeProjection, end: usize, spare: u64) -> Vec<String> {
    select_for(projection, end, spare, RECOVERY.len() + 1 + RESUME.len())
}

fn select_for(
    projection: &NativeProjection,
    end: usize,
    spare: u64,
    preamble_bytes: usize,
) -> Vec<String> {
    let mut remaining = bytes_within(spare).min(TARGET_BYTES as u64) as usize;
    let overhead = HEADER.len() + preamble_bytes;
    if remaining <= overhead || projection.provenance.len() != projection.messages.len() {
        return Vec::new();
    }
    remaining -= overhead;
    let native = native_turns(projection, end);
    let messages = projection.checkpoint_user_turns.iter().chain(native);
    let cost = |text: &str| {
        serde_json::to_string(text)
            .expect("strings serialize")
            .len()
            + 1
    };
    // An opening request can otherwise disappear permanently on the
    // next checkpoint. Never let it take more than a quarter of the room.
    let short = (remaining / 4).min(4_096);
    // A chat may begin with a long paste. Reserve the first whole
    // message that fits, keeping its position among any earlier pastes.
    let mut candidates = messages.clone();
    let mut selected = Vec::new();
    let opening = candidates.find_map(|text| {
        if text.len() > short || text.trim().is_empty() {
            return None;
        }
        let size = cost(text);
        (size <= short).then_some((text, size))
    });
    let reserved_age = opening.map(|(text, size)| {
        let age = candidates.count();
        remaining -= size;
        selected.push((age, text));
        age
    });

    // Increasing the target must not put pasted references in the same
    // class as terse corrections. Also favor the latest request when,
    // like the opening request, it fits a quarter of the quote budget.
    let priority = |age, bytes| {
        if bytes <= 512 || (age == 0 && bytes <= short) {
            0
        } else if bytes <= 4_096 {
            1
        } else {
            2
        }
    };
    // Index from the newest end so we can restore chronological order
    // without collecting the entire conversation. Keep only whole quotes.
    for tier in 0..=2 {
        for (age, text) in messages.clone().rev().enumerate() {
            if remaining < 4 {
                break;
            }
            if Some(age) == reserved_age
                || text.len() > remaining
                || priority(age, text.len()) != tier
                || text.trim().is_empty()
            {
                continue;
            }
            let size = cost(text);
            if size <= remaining {
                selected.push((age, text));
                remaining -= size;
            }
        }
    }
    selected.sort_unstable_by_key(|(age, _)| std::cmp::Reverse(*age));
    selected.into_iter().map(|(_, text)| text.clone()).collect()
}

#[test]
fn opening_quote_reservation_counts_escapes_and_preserves_duplicate_turns_in_order() {
    let mut projection = NativeProjection::default();
    let request = "a".repeat(800);
    projection.checkpoint_user_turns.extend([
        " ".into(),
        "\"".repeat(3000),
        request.clone(),
        "Also check this.".into(),
        request.clone(),
    ]);
    let turns = select(&projection, 0, 32_768);
    assert_eq!(turns, projection.checkpoint_user_turns[1..]);
    for i in 0..100 {
        projection
            .checkpoint_user_turns
            .push(format!("{i} {}", "b".repeat(800)));
    }
    projection
        .checkpoint_user_turns
        .push("Keep the new name.".into());
    for text in [with_evidence(&projection, "", 32_768).unwrap(), {
        let mut text = String::new();
        append(&mut text, &select(&projection, 0, 32_768));
        text
    }] {
        let quotes = text.split_once(HEADER).unwrap().1;
        assert_eq!(
            quotes.lines().next().unwrap(),
            serde_json::to_string(&request).unwrap()
        );
        let quotes = quotes.strip_suffix(RESUME).unwrap_or(quotes);
        assert_eq!(
            quotes.trim_end().lines().last(),
            Some("\"Keep the new name.\"")
        );
        assert!(text.len() as u64 <= bytes_within(32_768));
    }
}

#[test]
fn both_history_budgets_include_their_own_framing() {
    let mut projection = NativeProjection::default();
    projection
        .checkpoint_user_turns
        .push("Check \"old\" first.".into());
    for spare in [300, 400, 500, 600, 800] {
        let turns = select(&projection, 0, spare);
        if !turns.is_empty() {
            let mut text = String::new();
            append(&mut text, &turns);
            assert!(text.len() as u64 <= bytes_within(spare));
        }
        if let Some(text) = with_evidence(&projection, "", spare) {
            assert!(text.len() as u64 <= bytes_within(spare));
        }
    }
    assert_eq!(
        select(&projection, 0, 800),
        projection.checkpoint_user_turns
    );
    assert!(with_evidence(&projection, "", 800).is_some());
}
