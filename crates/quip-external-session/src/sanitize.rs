//! The copy of a transcript Quip keeps: the consumed bytes with account
//! identifiers removed.
//!
//! Claude `session-owner` lines are dropped. Codex `session_meta` lines lose
//! their `account_scoped` and `creator_*` keys. Every other byte is kept as
//! it was, so an unchanged source stores the same blob again.

use crate::lines;
use serde_json::{Map, Value};
use std::borrow::Cow;

/// Claude Code: drops `session-owner` lines.
pub fn claude(bytes: &[u8]) -> Cow<'_, [u8]> {
    rewrite(bytes, b"session-owner", |object| {
        (object.get("type").and_then(Value::as_str) == Some("session-owner")).then_some(None)
    })
}

/// Codex: removes `account_scoped` and `creator_*` from `session_meta`
/// payloads.
pub fn codex(bytes: &[u8]) -> Cow<'_, [u8]> {
    rewrite(bytes, b"session_meta", |object| {
        if object.get("type").and_then(Value::as_str) != Some("session_meta") {
            return None;
        }
        let payload = object.get_mut("payload")?.as_object_mut()?;
        let before = payload.len();
        payload.retain(|key, _| key != "account_scoped" && !key.starts_with("creator_"));
        (payload.len() != before).then(|| Some(serde_json::to_vec(object).unwrap_or_default()))
    })
}

/// Rewrites lines that mention `marker` and that `change` alters: `None`
/// keeps a line, `Some(None)` drops it and `Some(Some(bytes))` replaces it.
fn rewrite<'a>(
    bytes: &'a [u8],
    marker: &[u8],
    mut change: impl FnMut(&mut Map<String, Value>) -> Option<Option<Vec<u8>>>,
) -> Cow<'a, [u8]> {
    let mut output: Option<Vec<u8>> = None;
    let mut copied = 0;
    for line in lines::split(bytes) {
        if line.bytes.len() > lines::MAX_LINE_BYTES || !contains(line.bytes, marker) {
            continue;
        }
        let Ok(Value::Object(mut object)) = serde_json::from_slice::<Value>(line.bytes) else {
            continue;
        };
        let Some(replacement) = change(&mut object) else {
            continue;
        };
        let out = output.get_or_insert_with(|| Vec::with_capacity(bytes.len()));
        out.extend_from_slice(&bytes[copied..line.offset]);
        let end = line.offset
            + line.bytes.len()
            + usize::from(bytes.get(line.offset + line.bytes.len()) == Some(&b'\r'))
            + usize::from(line.terminated);
        if let Some(replacement) = replacement {
            out.extend_from_slice(&replacement);
            out.extend_from_slice(&bytes[line.offset + line.bytes.len()..end]);
        }
        copied = end;
    }
    match output {
        Some(mut out) => {
            out.extend_from_slice(&bytes[copied..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(bytes),
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_owner_lines_are_dropped_and_the_rest_kept() {
        let input = b"{\"type\":\"user\",\"uuid\":\"a\"}\n{\"type\":\"session-owner\",\"ownerAccountId\":\"SENTINEL\"}\r\n{\"type\":\"assistant\",\"text\":\"session-owner\"}\n";
        let output = claude(input);
        assert_eq!(
            output.as_ref(),
            b"{\"type\":\"user\",\"uuid\":\"a\"}\n{\"type\":\"assistant\",\"text\":\"session-owner\"}\n"
        );
        let clean = b"{\"type\":\"user\"}\n";
        assert!(matches!(claude(clean), Cow::Borrowed(_)));
    }

    #[test]
    fn codex_creator_keys_are_removed_in_order() {
        let input = b"{\"timestamp\":\"t\",\"type\":\"session_meta\",\"payload\":{\"id\":\"x\",\"creator_account_id\":\"SENTINEL\",\"account_scoped\":true,\"cwd\":\"/w\"}}\n{\"type\":\"response_item\"}";
        let output = codex(input);
        assert_eq!(
            output.as_ref(),
            b"{\"timestamp\":\"t\",\"type\":\"session_meta\",\"payload\":{\"id\":\"x\",\"cwd\":\"/w\"}}\n{\"type\":\"response_item\"}"
        );
        let clean = b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"x\"}}\n";
        assert!(matches!(codex(clean), Cow::Borrowed(_)));
    }
}
