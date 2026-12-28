//! One name for the thing a tool call acts on, shared by the daemon and its
//! clients so every view names a call the same way.

use serde_json::Value;

/// The longest target [`tool_target`] returns, in characters.
pub const MAX_TOOL_TARGET_CHARS: usize = 120;
/// The longest argument list [`tool_target`] returns for a tool it does not know.
pub const MAX_TOOL_ARGUMENTS_CHARS: usize = 60;

/// The thing a tool call acts on, for one-line rows: a path with its line
/// range, a command, a search and where it looks, a URL, a query, or a
/// skill or agent name. A tool this function does not know is named by its
/// scalar arguments as `key=value`, at most [`MAX_TOOL_ARGUMENTS_CHARS`]
/// characters. Whitespace becomes single spaces, control and format
/// characters are removed, and the result is cut with `…` to at most
/// [`MAX_TOOL_TARGET_CHARS`] characters. Verbs are the caller's.
///
/// ```
/// # use quip_types::tool_target;
/// # use serde_json::json;
/// let read = json!({"path": "src/lib.rs", "offset": 10, "limit": 31});
/// assert_eq!(tool_target("read", &read).as_deref(), Some("src/lib.rs:10-40"));
/// let grep = json!({"pattern": "fn main", "path": "src"});
/// assert_eq!(tool_target("grep", &grep).as_deref(), Some("/fn main/ in src"));
/// let other = json!({"number": 42, "body": {"nested": true}});
/// assert_eq!(tool_target("mcp__github__get_issue", &other).as_deref(), Some("number=42"));
/// ```
pub fn tool_target(name: &str, arguments: &Value) -> Option<String> {
    let text = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
    };
    let path = || text("file_path").or_else(|| text("path"));
    let target = match name {
        "read" => {
            let source = match path() {
                Some(path) => path.to_owned(),
                None => {
                    let digest = arguments.get("blob")?.get("sha256")?.as_str()?;
                    format!("blob {}", digest.chars().take(12).collect::<String>())
                }
            };
            let number = |key: &str| {
                let value = arguments.get(key)?;
                value.as_u64().or_else(|| value.as_str()?.parse().ok())
            };
            let range = match (number("offset"), number("limit")) {
                (None, None) => String::new(),
                (Some(start), None) => format!(":{start}"),
                (start, Some(count)) => {
                    let start = start.unwrap_or(1);
                    format!(":{start}-{}", start.saturating_add(count.saturating_sub(1)))
                }
            };
            source + &range
        }
        "write" | "edit" => path()?.to_owned(),
        "bash" | "shell" => text("command")?.to_owned(),
        "grep" => format!("/{}/ in {}", text("pattern")?, path().unwrap_or(".")),
        "find" => format!("{} in {}", text("pattern")?, path().unwrap_or(".")),
        "ls" => path().unwrap_or(".").to_owned(),
        "web_search" => text("query")?.to_owned(),
        "web_fetch" => text("url")?.to_owned(),
        "load_skill" | "agent_spawn" => text("name")?.to_owned(),
        // Agents are named by ID here; the caller knows their names.
        "agent_list" | "agent_send" | "agent_wait" | "agent_interrupt" | "agent_follow_up"
        | "agent_result" => return None,
        _ => return scalar_arguments(arguments),
    };
    let target = clean(&target, MAX_TOOL_TARGET_CHARS);
    (!target.is_empty()).then_some(target)
}

fn scalar_arguments(arguments: &Value) -> Option<String> {
    let mut listed = String::new();
    for (key, value) in arguments.as_object()? {
        let value = match value {
            Value::String(text) => clean(text, MAX_TOOL_ARGUMENTS_CHARS),
            Value::Number(_) | Value::Bool(_) => value.to_string(),
            _ => continue,
        };
        if !listed.is_empty() {
            listed.push(' ');
        }
        listed.push_str(&clean(key, MAX_TOOL_ARGUMENTS_CHARS));
        listed.push('=');
        listed.push_str(&value);
        if listed.chars().count() > MAX_TOOL_ARGUMENTS_CHARS {
            break;
        }
    }
    let listed = clean(&listed, MAX_TOOL_ARGUMENTS_CHARS);
    (!listed.is_empty()).then_some(listed)
}

/// A single-line preview of a recorded shell command or monitor label.
/// Filter sensitive values before calling this, even beyond the visible cutoff.
pub fn job_command_preview(command: &str) -> String {
    clean(command, MAX_TOOL_TARGET_CHARS)
}

/// Collapse whitespace, remove control and format characters, and cut to
/// `limit` characters with a final `…`.
fn clean(text: &str, limit: usize) -> String {
    let mut output = String::new();
    let mut count = 0;
    let mut space = false;
    for character in text.chars() {
        if character.is_whitespace() {
            space = count > 0;
            continue;
        }
        if character.is_control() || is_format(character) {
            continue;
        }
        if space {
            output.push(' ');
            count += 1;
            space = false;
        }
        output.push(character);
        count += 1;
        if count > limit {
            break;
        }
    }
    if count <= limit {
        return output;
    }
    let end = output
        .char_indices()
        .nth(limit.saturating_sub(1))
        .map_or(output.len(), |(index, _)| index);
    output.truncate(end);
    output.truncate(output.trim_end().len());
    output.push('…');
    output
}

/// Unicode general category Cf (format), which includes bidirectional
/// overrides and zero-width characters.
pub(crate) fn is_format(character: char) -> bool {
    matches!(
        character,
        '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn targets_name_paths_ranges_commands_searches_and_names() {
        let cases = [
            ("read", json!({"path": "src/lib.rs"}), Some("src/lib.rs")),
            ("read", json!({"path": "a.rs", "offset": 5}), Some("a.rs:5")),
            (
                "read",
                json!({"path": "a.rs", "limit": "3"}),
                Some("a.rs:1-3"),
            ),
            (
                "read",
                json!({"blob": {"sha256": "0123456789abcdef0123", "byte_length": 3}}),
                Some("blob 0123456789ab"),
            ),
            ("write", json!({"file_path": "NOTES.md"}), Some("NOTES.md")),
            ("edit", json!({"path": "src/calc.py"}), Some("src/calc.py")),
            ("edit", json!({"edits": []}), None),
            (
                "bash",
                json!({"command": "cargo test\n  -p quip"}),
                Some("cargo test -p quip"),
            ),
            ("shell", json!({"command": "ls"}), Some("ls")),
            ("grep", json!({"pattern": "TODO"}), Some("/TODO/ in .")),
            (
                "find",
                json!({"pattern": "*.rs", "path": "src"}),
                Some("*.rs in src"),
            ),
            ("ls", json!({}), Some(".")),
            ("ls", json!({"path": "crates"}), Some("crates")),
            (
                "web_search",
                json!({"query": "rust msrv"}),
                Some("rust msrv"),
            ),
            (
                "web_fetch",
                json!({"url": "https://example.com"}),
                Some("https://example.com"),
            ),
            ("load_skill", json!({"name": "review"}), Some("review")),
            (
                "agent_spawn",
                json!({"name": "Reviewer", "objective": "x"}),
                Some("Reviewer"),
            ),
            ("agent_spawn", json!({"objective": "x"}), None),
            (
                "agent_send",
                json!({"recipient": "id", "body": "secret"}),
                None,
            ),
            (
                "mcp__github__get_issue",
                json!({"owner": "sam0x17", "number": 42, "draft": false, "labels": ["a"]}),
                Some("owner=sam0x17 number=42 draft=false"),
            ),
            ("custom", json!({"nested": {"a": 1}}), None),
            ("custom", json!("not an object"), None),
        ];
        for (name, arguments, expected) in cases {
            assert_eq!(
                tool_target(name, &arguments).as_deref(),
                expected,
                "{name} {arguments}"
            );
        }
    }

    #[test]
    fn targets_are_sanitized_and_cut_to_their_limits() {
        let hostile = json!({"command": "echo \u{1b}[31mred\u{202e}txt\u{200b}\r\n\tdone\u{7}"});
        assert_eq!(
            tool_target("bash", &hostile).as_deref(),
            Some("echo [31mredtxt done")
        );
        let long = json!({"command": "x".repeat(500)});
        let target = tool_target("bash", &long).unwrap();
        assert_eq!(target.chars().count(), MAX_TOOL_TARGET_CHARS);
        assert!(target.ends_with('…'));
        let spaced = json!({"command": format!("{} tail", "word ".repeat(30))});
        let target = tool_target("bash", &spaced).unwrap();
        assert!(target.chars().count() <= MAX_TOOL_TARGET_CHARS);
        assert!(target.ends_with("word…"), "{target}");
        let wide = json!({"path": "λ".repeat(200)});
        assert_eq!(
            tool_target("write", &wide).unwrap().chars().count(),
            MAX_TOOL_TARGET_CHARS
        );
        let arguments = json!({"first": "a".repeat(40), "second": "b".repeat(40)});
        let listed = tool_target("browser_click", &arguments).unwrap();
        assert_eq!(listed.chars().count(), MAX_TOOL_ARGUMENTS_CHARS);
        assert!(listed.starts_with(&format!("first={} second=b", "a".repeat(40))));
        assert_eq!(tool_target("bash", &json!({"command": "\u{200b}\n"})), None);
    }
}
