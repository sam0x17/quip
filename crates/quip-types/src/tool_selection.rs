//! Tool selection: Pi's `--tools`, `--exclude-tools`, `--no-tools`,
//! `--no-builtin-tools` and `--no-mcp` intent for one chat, and the global
//! `[tools]` settings table.
//!
//! An entry without `*` matches only that exact name. An entry with `*` is
//! anchored at both ends and each `*` matches any run of characters. Matching
//! is case-sensitive, and an unknown name matches nothing.

use crate::Revision;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Quip's built-in tools. Pi enables only the first four by default; Quip
/// enables all seven.
pub const BUILTIN_TOOL_NAMES: [&str; 7] = ["read", "bash", "edit", "write", "grep", "find", "ls"];
/// The most entries one tool list may hold.
pub const MAX_TOOL_ENTRIES: usize = 256;
/// The longest tool list entry, in bytes.
pub const MAX_TOOL_ENTRY_BYTES: usize = 256;

const DEFAULT_NAMES_BUILT_IN: &str = concat!(
    "tools.default names built-in tools (read, bash, edit, write, grep, find, ls); ",
    "use tools.exclude for other tools"
);

/// A chat's tool flags, stored as given: validated, with each entry trimmed and
/// empty entries dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolFlags {
    /// `--tools`/`-t`: an allowlist, or only `+name`/`-name` entries that
    /// change the default built-in tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// `--no-tools` is [`NoTools::All`]; `--no-builtin-tools` is
    /// [`NoTools::Builtin`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_tools: Option<NoTools>,
    /// `--exclude-tools`/`-xt`: names or patterns disabled after selection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// `--no-mcp`: no configured MCP server tools. Lightpanda is not affected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_mcp: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoTools {
    /// No tool is enabled unless `--tools` names it.
    All,
    /// No built-in tool is enabled by default; extension-class tools stay.
    Builtin,
}

/// The global settings `[tools]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolSettings {
    /// Pi's `defaultTools` over [`BUILTIN_TOOL_NAMES`]. Plain names replace
    /// the built-in set, an empty list means none, and `+name`/`-name` entries
    /// then apply in order. `None` keeps every built-in tool. Only a root
    /// chat's selection starts from it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Vec<String>>,
    /// Names or patterns disabled for every chat and child.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

/// A chat's saved tool flags with their revision.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFlagRecord {
    pub revision: Revision,
    pub flags: ToolFlags,
}

/// Pi's tool name matcher: exact names, and anchored patterns in which `*`
/// matches any run of characters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolNameMatcher {
    names: BTreeSet<String>,
    patterns: Vec<String>,
}

impl ToolNameMatcher {
    pub fn new<I>(entries: I) -> Self
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let mut matcher = Self::default();
        for entry in entries {
            let entry = entry.as_ref();
            if entry.contains('*') {
                matcher.patterns.push(entry.to_owned());
            } else {
                matcher.names.insert(entry.to_owned());
            }
        }
        matcher
    }

    pub fn matches(&self, name: &str) -> bool {
        self.names.contains(name)
            || self
                .patterns
                .iter()
                .any(|pattern| pattern_matches(pattern, name))
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.patterns.is_empty()
    }
}

/// Anchored match of a pattern containing `*` against a name.
fn pattern_matches(pattern: &str, name: &str) -> bool {
    let Some((head, tail)) = pattern.split_once('*') else {
        return pattern == name;
    };
    let Some(mut rest) = name.strip_prefix(head) else {
        return false;
    };
    let (middle, last) = tail.rsplit_once('*').unwrap_or(("", tail));
    for segment in middle.split('*') {
        match rest.find(segment) {
            Some(index) => rest = &rest[index + segment.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

fn is_modifier(entry: &str) -> bool {
    entry.starts_with('+') || entry.starts_with('-')
}

/// JavaScript's `String.prototype.trim` whitespace, which Pi trims tool list
/// entries with.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// Split a `--tools` or `--exclude-tools` value on commas, trim each entry and
/// drop empty entries, as Pi does.
pub fn parse_tool_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|entry| entry.trim_matches(is_js_whitespace))
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Pi's `getToolListError` for a `--tools` list: either an allowlist of
/// names and patterns, or only `+name`/`-name` entries with exact names.
pub fn tool_list_error(entries: &[String]) -> Option<String> {
    let modifiers = entries.iter().filter(|entry| is_modifier(entry)).count();
    if modifiers == 0 {
        return None;
    }
    if modifiers < entries.len() {
        return Some("tool names cannot be mixed with +name or -name entries".into());
    }
    entries
        .iter()
        .find(|entry| entry.contains('*'))
        .map(|entry| {
            format!("+name and -name entries take exact tool names, not patterns: {entry}")
        })
}

fn validate_entries(field: &str, entries: &[String]) -> Result<(), String> {
    if entries.len() > MAX_TOOL_ENTRIES {
        return Err(format!(
            "{field} holds more than {MAX_TOOL_ENTRIES} entries"
        ));
    }
    if entries.iter().any(|entry| {
        entry.is_empty()
            || entry.len() > MAX_TOOL_ENTRY_BYTES
            || entry.chars().any(char::is_control)
    }) {
        return Err(format!(
            "{field} entries must be nonempty single lines of at most {MAX_TOOL_ENTRY_BYTES} bytes"
        ));
    }
    Ok(())
}

impl ToolFlags {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(tools) = &self.tools {
            validate_entries("tools", tools)?;
            if let Some(error) = tool_list_error(tools) {
                return Err(format!("tools: {error}"));
            }
        }
        validate_entries("exclude", &self.exclude)
    }

    /// Default flags leave every tool to the settings and the ancestors.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The flags in command-line form for warnings, such as
    /// `--tools read,grep --exclude-tools bash`, or `no tool flags`. Values
    /// other than plain names are single-quoted for a POSIX shell.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        match self.no_tools {
            Some(NoTools::All) => parts.push("--no-tools".to_owned()),
            Some(NoTools::Builtin) => parts.push("--no-builtin-tools".to_owned()),
            None => {}
        }
        if let Some(tools) = &self.tools {
            parts.push(format!("--tools {}", shell_word(&tools.join(","))));
        }
        if !self.exclude.is_empty() {
            parts.push(format!(
                "--exclude-tools {}",
                shell_word(&self.exclude.join(","))
            ));
        }
        if self.no_mcp {
            parts.push("--no-mcp".to_owned());
        }
        if parts.is_empty() {
            "no tool flags".to_owned()
        } else {
            parts.join(" ")
        }
    }
}

/// A word a POSIX shell reads back as `value`. Control characters, which
/// validation refuses, are escaped so the text stays on one line.
fn shell_word(value: &str) -> String {
    let plain = !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '+' | '.' | ',' | '/' | ':' | '@' | '=' | '%')
        });
    if plain {
        return value.to_owned();
    }
    let mut word = String::from("'");
    for c in value.chars() {
        match c {
            '\'' => word.push_str("'\\''"),
            c if c.is_control() => word.extend(c.escape_default()),
            c => word.push(c),
        }
    }
    word.push('\'');
    word
}

impl ToolSettings {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(default) = &self.default {
            validate_entries("tools.default", default)?;
            let built_in = |entry: &String| {
                let name = entry
                    .strip_prefix('+')
                    .or_else(|| entry.strip_prefix('-'))
                    .unwrap_or(entry);
                BUILTIN_TOOL_NAMES.contains(&name)
            };
            if !default.iter().all(built_in) {
                return Err(DEFAULT_NAMES_BUILT_IN.to_owned());
            }
        }
        validate_entries("tools.exclude", &self.exclude)
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| (*entry).to_owned()).collect()
    }

    /// Tool flags as Pi's argument parser reads them, with the last
    /// occurrence of a value flag winning and `--no-tools` beating
    /// `--no-builtin-tools`.
    fn cli(args: &[&str]) -> ToolFlags {
        let mut flags = ToolFlags::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match *arg {
                "--tools" | "-t" => flags.tools = Some(parse_tool_list(args.next().unwrap())),
                "--exclude-tools" | "-xt" => flags.exclude = parse_tool_list(args.next().unwrap()),
                "--no-tools" | "-nt" => flags.no_tools = Some(NoTools::All),
                "--no-builtin-tools" | "-nbt" => {
                    if flags.no_tools.is_none() {
                        flags.no_tools = Some(NoTools::Builtin);
                    }
                }
                "--no-mcp" => flags.no_mcp = true,
                other => panic!("unknown test flag {other}"),
            }
        }
        flags.validate().unwrap();
        flags
    }

    fn settings(default: Option<&[&str]>, exclude: &[&str]) -> ToolSettings {
        let settings = ToolSettings {
            default: default.map(strings),
            exclude: strings(exclude),
        };
        settings.validate().unwrap();
        settings
    }

    #[test]
    fn tool_list_errors_use_pis_text() {
        let error = |entries: &[&str]| tool_list_error(&strings(entries));
        assert_eq!(error(&[]), None);
        assert_eq!(error(&["read", "mcp__github__*"]), None);
        assert_eq!(error(&["+read", "-bash"]), None);
        assert_eq!(
            error(&["read", "+grep"]).as_deref(),
            Some("tool names cannot be mixed with +name or -name entries")
        );
        assert_eq!(
            error(&["-bash", "read"]).as_deref(),
            Some("tool names cannot be mixed with +name or -name entries")
        );
        assert_eq!(
            error(&["+gr*p"]).as_deref(),
            Some("+name and -name entries take exact tool names, not patterns: +gr*p")
        );
        assert_eq!(
            error(&["+read", "-mcp__*", "+x*"]).as_deref(),
            Some("+name and -name entries take exact tool names, not patterns: -mcp__*")
        );
    }

    #[test]
    fn tool_lists_split_on_commas_and_trim_as_javascript_does() {
        assert_eq!(parse_tool_list(""), Vec::<String>::new());
        assert_eq!(parse_tool_list(" , ,"), Vec::<String>::new());
        assert_eq!(
            parse_tool_list(" read ,\tgrep,,mcp__github__* "),
            strings(&["read", "grep", "mcp__github__*"])
        );
        // JavaScript trims a byte order mark and no-break spaces but keeps NEL.
        assert_eq!(
            parse_tool_list("\u{feff}read\u{a0},\u{3000}bash\u{2028}"),
            strings(&["read", "bash"])
        );
        assert_eq!(parse_tool_list("\u{85}read"), strings(&["\u{85}read"]));
        assert_eq!(parse_tool_list("a b"), strings(&["a b"]));
    }

    #[test]
    fn matcher_anchors_patterns_and_matches_case_sensitively() {
        let cases: &[(&[&str], &str, bool)] = &[
            (&["read"], "read", true),
            (&["read"], "reader", false),
            (&["read"], "Read", false),
            (&["*"], "", true),
            (&["*"], "anything", true),
            (&["mcp__*"], "mcp__github__issues", true),
            (&["mcp__*"], "mcp__", true),
            (&["mcp__*"], "xmcp__a", false),
            (&["*_spawn"], "agent_spawn", true),
            (&["*_spawn"], "agent_spawner", false),
            (&["mcp__*__issues"], "mcp__github__issues", true),
            (&["mcp__*__issues"], "mcp__github__pulls", false),
            (&["a*b*c"], "abc", true),
            (&["a*b*c"], "aXbYc", true),
            (&["a*b*c"], "acb", false),
            (&["ab*ba"], "aba", false),
            (&["ab*ba"], "abba", true),
            (&["a**b"], "ab", true),
            (&["*a*"], "bab", true),
            (&["*a*"], "bbb", false),
            (&["read.me"], "readXme", false),
            (&["read.*"], "readXme", false),
            (&["read.*"], "read.me", true),
            (&["(x)+?*"], "(x)+?yes", true),
            (&["MCP__*"], "mcp__github__issues", false),
            (&["edit", "ls"], "ls", true),
            (&[], "read", false),
        ];
        for (entries, name, expected) in cases {
            assert_eq!(
                ToolNameMatcher::new(*entries).matches(name),
                *expected,
                "{entries:?} against {name:?}"
            );
        }
        assert!(ToolNameMatcher::new(Vec::<String>::new()).is_empty());
        assert!(!ToolNameMatcher::new(["*"]).is_empty());
    }

    #[test]
    fn flags_validate_entries_and_pis_list_rules() {
        assert_eq!(ToolFlags::default().validate(), Ok(()));
        let invalid = |flags: ToolFlags| flags.validate().unwrap_err();
        assert_eq!(
            invalid(ToolFlags {
                tools: Some(strings(&["read", "+grep"])),
                ..ToolFlags::default()
            }),
            "tools: tool names cannot be mixed with +name or -name entries"
        );
        assert_eq!(
            invalid(ToolFlags {
                tools: Some(strings(&["+gr*p"])),
                ..ToolFlags::default()
            }),
            "tools: +name and -name entries take exact tool names, not patterns: +gr*p"
        );
        let line = "tools entries must be nonempty single lines of at most 256 bytes";
        for entry in [String::new(), "a\nb".into(), "x".repeat(257)] {
            assert_eq!(
                invalid(ToolFlags {
                    tools: Some(vec![entry]),
                    ..ToolFlags::default()
                }),
                line
            );
        }
        assert_eq!(
            invalid(ToolFlags {
                exclude: vec!["\u{1b}[2J".into()],
                ..ToolFlags::default()
            }),
            "exclude entries must be nonempty single lines of at most 256 bytes"
        );
        assert_eq!(
            invalid(ToolFlags {
                exclude: vec!["x".into(); 257],
                ..ToolFlags::default()
            }),
            "exclude holds more than 256 entries"
        );
        let largest = ToolFlags {
            tools: Some(vec!["x".repeat(256); 256]),
            exclude: vec!["*".into(); 256],
            ..ToolFlags::default()
        };
        assert_eq!(largest.validate(), Ok(()));
        // Pi accepts unknown names and an empty allowlist.
        assert_eq!(
            cli(&["--tools", "nosuch", "-xt", "nosuch*"]).validate(),
            Ok(())
        );
        assert_eq!(cli(&["--tools", ""]).validate(), Ok(()));
        assert!(ToolFlags::default().is_default());
        assert!(!cli(&["--tools", ""]).is_default());
        assert!(!cli(&["--no-mcp"]).is_default());
    }

    #[test]
    fn settings_default_names_only_built_in_tools() {
        assert_eq!(ToolSettings::default().validate(), Ok(()));
        assert!(ToolSettings::default().is_default());
        let mixed = settings(
            Some(&["read", "+grep", "-read", "-bash"]),
            &["mcp__*", "agent_spawn"],
        );
        assert!(!mixed.is_default());
        let refused = "tools.default names built-in tools (read, bash, edit, write, grep, find, ls); use tools.exclude for other tools";
        for entry in [
            "agent_spawn",
            "+agent_spawn",
            "-mcp__x",
            "rea*",
            "+",
            "Read",
            "load_skill",
        ] {
            let settings = ToolSettings {
                default: Some(strings(&[entry])),
                exclude: Vec::new(),
            };
            assert_eq!(settings.validate().unwrap_err(), refused, "{entry}");
        }
        let settings = ToolSettings {
            default: Some(vec![String::new()]),
            exclude: Vec::new(),
        };
        assert_eq!(
            settings.validate().unwrap_err(),
            "tools.default entries must be nonempty single lines of at most 256 bytes"
        );
        let settings = ToolSettings {
            default: None,
            exclude: vec!["read".into(); 257],
        };
        assert_eq!(
            settings.validate().unwrap_err(),
            "tools.exclude holds more than 256 entries"
        );
    }

    #[test]
    fn describe_prints_the_flags_in_command_line_form() {
        let cases: &[(&[&str], &str)] = &[
            (&[], "no tool flags"),
            (&["-nt"], "--no-tools"),
            (&["-nbt"], "--no-builtin-tools"),
            (&["-nt", "-nbt"], "--no-tools"),
            (
                &["--tools", "read, grep", "-xt", "bash"],
                "--tools read,grep --exclude-tools bash",
            ),
            (&["--tools", ""], "--tools ''"),
            (&["--tools", "-bash,+grep"], "--tools -bash,+grep"),
            (
                &["-xt", "mcp__github__*"],
                "--exclude-tools 'mcp__github__*'",
            ),
            (&["--tools", "it's"], "--tools 'it'\\''s'"),
            (
                &["-nt", "--tools", "+read", "--no-mcp"],
                "--no-tools --tools +read --no-mcp",
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(cli(args).describe(), *expected, "{args:?}");
        }
        let unchecked = ToolFlags {
            exclude: vec!["a\u{1b}b".into()],
            ..ToolFlags::default()
        };
        assert_eq!(unchecked.describe(), "--exclude-tools 'a\\u{1b}b'");
    }

    #[test]
    fn wire_forms_omit_defaults_and_refuse_unknown_fields() {
        assert_eq!(serde_json::to_string(&ToolFlags::default()).unwrap(), "{}");
        let flags = cli(&["-nbt", "--tools", "+read", "-xt", "bash", "--no-mcp"]);
        let json = r#"{"tools":["+read"],"no_tools":"builtin","exclude":["bash"],"no_mcp":true}"#;
        assert_eq!(serde_json::to_string(&flags).unwrap(), json);
        assert_eq!(serde_json::from_str::<ToolFlags>(json).unwrap(), flags);
        assert_eq!(
            serde_json::to_string(&cli(&["-nt", "--tools", ""])).unwrap(),
            r#"{"tools":[],"no_tools":"all"}"#
        );
        assert!(serde_json::from_str::<ToolFlags>(r#"{"allow":["read"]}"#).is_err());

        let record = ToolFlagRecord {
            revision: 2,
            flags: cli(&["-xt", "bash"]),
        };
        let json = r#"{"revision":2,"flags":{"exclude":["bash"]}}"#;
        assert_eq!(serde_json::to_string(&record).unwrap(), json);
        assert_eq!(
            serde_json::from_str::<ToolFlagRecord>(json).unwrap(),
            record
        );
        assert_eq!(
            serde_json::to_string(&ToolFlagRecord::default()).unwrap(),
            r#"{"revision":0,"flags":{}}"#
        );

        assert_eq!(
            serde_json::to_string(&ToolSettings::default()).unwrap(),
            "{}"
        );
        let settings: ToolSettings =
            serde_json::from_str(r#"{"default":["read","+grep"],"exclude":["mcp__*"]}"#).unwrap();
        assert_eq!(settings.default, Some(strings(&["read", "+grep"])));
        assert_eq!(settings.exclude, strings(&["mcp__*"]));
        assert_eq!(
            serde_json::from_str::<ToolSettings>(r#"{"exclude":[]}"#).unwrap(),
            ToolSettings::default()
        );
        assert!(serde_json::from_str::<ToolSettings>(r#"{"include":["read"]}"#).is_err());
    }
}
