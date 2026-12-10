//! Which tool-result sidecars a Claude Code session mentions.
//!
//! Claude Code saves oversized tool output at
//! `<transcript dir>/<sessionId>/tool-results/<id>.txt`. A transcript names
//! those files by absolute path, but a crafted transcript could name any file,
//! so only ids are taken from it: each `tool_result`'s `tool_use_id`, and the
//! basename of any `tool-results/<id>.txt` in its text. Both must be plain ids
//! ([`crate::bundle::is_sidecar_id`]); callers build the path from the
//! session's own layout.

use crate::{bundle::is_sidecar_id, lines};
use serde_json::Value;

/// The sidecar ids `bytes` mentions, newest mention first, each once.
pub fn referenced(bytes: &[u8]) -> Vec<String> {
    let mut seen: Vec<(String, usize)> = Vec::new();
    let mut position = 0_usize;
    for line in lines::split(bytes) {
        if line.bytes.len() > lines::MAX_LINE_BYTES || !contains(line.bytes, b"tool_result") {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line.bytes) else {
            continue;
        };
        let Some(content) = value
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let id = block.get("tool_use_id").and_then(Value::as_str);
            for candidate in result_ids(id, &result_text(block)) {
                position += 1;
                match seen.iter_mut().find(|(known, _)| *known == candidate) {
                    Some(entry) => entry.1 = position,
                    None => seen.push((candidate, position)),
                }
            }
        }
    }
    seen.sort_by_key(|(_, position)| std::cmp::Reverse(*position));
    seen.into_iter().map(|(id, _)| id).collect()
}

/// The sidecar ids one result may have: its `tool_use_id`, then the basename
/// of each `tool-results/<id>.txt` in its text. Ids that are not plain are
/// left out.
pub fn result_ids(tool_use_id: Option<&str>, text: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    if let Some(id) = tool_use_id.filter(|id| is_sidecar_id(id)) {
        ids.push(id.to_owned());
    }
    let mut rest = text;
    while let Some(start) = rest.find("tool-results/") {
        rest = &rest[start + "tool-results/".len()..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(rest.len());
        let (id, after) = rest.split_at(end);
        if after.starts_with(".txt") && is_sidecar_id(id) && !ids.iter().any(|known| known == id) {
            ids.push(id.to_owned());
        }
    }
    ids
}

/// The text of a `tool_result` block: a string, or its text parts joined.
pub fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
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
    use serde_json::json;

    fn result(id: &str, text: &str) -> String {
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":id,"content":text}]}})
        .to_string()
    }

    #[test]
    fn ids_come_from_results_never_paths() {
        let lines = [
            result("toolu_old", "short"),
            result(
                "toolu_02",
                "Output saved to /home/u/.claude/projects/p/s/tool-results/toolu_02.txt",
            ),
            result(
                "../../etc/passwd",
                "see /tmp/x/tool-results/../../secret.txt",
            ),
            result(
                "toolu_03",
                "copy at tool-results/b_c-1.txt and tool-results/a/b.txt",
            ),
            result("toolu_old", "again"),
        ]
        .join("\n");
        assert_eq!(
            referenced(lines.as_bytes()),
            ["toolu_old", "b_c-1", "toolu_03", "toolu_02"]
        );
    }

    #[test]
    fn array_content_is_searched() {
        let block = json!({"type":"tool_result","tool_use_id":"t",
            "content":[{"type":"text","text":"tool-results/x.txt"}]});
        assert_eq!(result_ids(Some("t"), &result_text(&block)), ["t", "x"]);
        assert!(result_ids(Some("a/b"), "").is_empty());
    }
}
