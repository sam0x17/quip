//! Tool selection: `--tools`, `--exclude-tools`, `--no-tools`,
//! `--no-builtin-tools` and `--no-mcp` intent for one chat, the global
//! `[tools]` settings table, and the filter that combines them for a chat and
//! its ancestors.
//!
//! An entry without `*` matches only that exact name. An entry with `*` is
//! anchored at both ends and each `*` matches any run of characters. Matching
//! is case-sensitive, and an unknown name matches nothing.
//!
//! Quip's seven built-in tools are all enabled by default. Agent, Git, MCP,
//! Lightpanda and native extension tools are extension-class: like upstream
//! extension tools, they stay enabled unless an allowlist or an exclusion
//! filters them.

use crate::Revision;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Quip's built-in tools. Upstream enables only the first four by default; Quip
/// enables all seven.
pub const BUILTIN_TOOL_NAMES: [&str; 7] = ["read", "bash", "edit", "write", "grep", "find", "ls"];
/// Enabled with `read` or `bash`, unless excluded or selected explicitly.
pub const LOAD_SKILL_TOOL: &str = "load_skill";
/// Never disabled for a child chat, so a child can always reach its parent.
/// A chat that may spawn keeps them too, so it can answer its children.
pub const CHANNEL_TOOLS: &[&str] = &[
    "agent_send",
    "agent_wait",
    "agent_list",
    "agent_result",
    "agent_mail_read",
];
/// The most entries one tool list may hold.
pub const MAX_TOOL_ENTRIES: usize = 256;
/// The longest tool list entry, in bytes.
pub const MAX_TOOL_ENTRY_BYTES: usize = 256;

const AGENT_SPAWN_TOOL: &str = "agent_spawn";
const DEFAULT_NAMES_BUILT_IN: &str = concat!(
    "tools.default names built-in tools (read, bash, edit, write, grep, find, ls); ",
    "use tools.exclude for other tools"
);

/// A chat's tool flags, stored as given: validated, with each entry trimmed and
/// empty entries dropped. Validation refuses an empty or untrimmed entry.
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
    /// The upstream `defaultTools` over [`BUILTIN_TOOL_NAMES`]. Plain names replace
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

/// Tool families whose definitions come from servers or processes the daemon
/// starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolFamily {
    /// Configured MCP servers: `mcp__` names other than Lightpanda's.
    Mcp,
    /// Lightpanda's browser tools: `mcp__lightpanda__`.
    Browser,
    /// Native extensions: `ext__`.
    Extension,
}

impl ToolFamily {
    pub const ALL: [Self; 3] = [Self::Mcp, Self::Browser, Self::Extension];

    /// The prefix every name in the family starts with. A Lightpanda name
    /// also starts with the MCP prefix but belongs only to [`Self::Browser`].
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Mcp => "mcp__",
            Self::Browser => "mcp__lightpanda__",
            Self::Extension => "ext__",
        }
    }

    pub fn of(name: &str) -> Option<Self> {
        if name.starts_with(Self::Browser.prefix()) {
            Some(Self::Browser)
        } else if name.starts_with(Self::Mcp.prefix()) {
            Some(Self::Mcp)
        } else if name.starts_with(Self::Extension.prefix()) {
            Some(Self::Extension)
        } else {
            None
        }
    }
}

/// The tool name matcher: exact names, and anchored patterns in which `*`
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

    /// Whether some entry matches every name in the family. Only patterns
    /// ending in `*` that match the family prefix itself are recognized.
    fn covers(&self, family: ToolFamily) -> bool {
        self.patterns
            .iter()
            .any(|pattern| pattern.ends_with('*') && pattern_matches(pattern, family.prefix()))
    }

    /// Whether some entry could match a name in the family. A pattern can when
    /// its literal head before the first `*` and the family prefix are
    /// prefixes of one another.
    fn may_match(&self, family: ToolFamily) -> bool {
        self.names
            .iter()
            .any(|name| ToolFamily::of(name) == Some(family))
            || self.patterns.iter().any(|pattern| {
                let head = pattern.split('*').next().unwrap_or_default();
                family.prefix().starts_with(head) || head.starts_with(family.prefix())
            })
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

/// The upstream `applyToolModifiers`: `+name` appends a missing name and `-name`
/// removes the first occurrence of a present one. Other entries are ignored.
fn apply_modifiers(mut tools: Vec<String>, entries: &[String]) -> Vec<String> {
    for entry in entries {
        let Some(name) = entry.strip_prefix('+') else {
            if let Some(name) = entry.strip_prefix('-')
                && let Some(index) = tools.iter().position(|tool| tool == name)
            {
                tools.remove(index);
            }
            continue;
        };
        if !name.is_empty() && !tools.iter().any(|tool| tool == name) {
            tools.push(name.to_owned());
        }
    }
    tools
}

/// JavaScript's `String.prototype.trim` whitespace, which upstream trims tool list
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
/// drop empty entries.
pub fn parse_tool_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|entry| entry.trim_matches(is_js_whitespace))
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The upstream `getToolListError` for a `--tools` list: either an allowlist of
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

/// What makes a tool list invalid, whatever its field.
#[derive(Clone, Copy)]
enum EntryProblem {
    TooMany,
    Malformed,
    Padded,
}

// The settings texts in `ToolSettings::validate` spell these limits out.
const _: () = assert!(MAX_TOOL_ENTRIES == 256 && MAX_TOOL_ENTRY_BYTES == 256);

fn entry_problem(entries: &[String]) -> Option<EntryProblem> {
    if entries.len() > MAX_TOOL_ENTRIES {
        return Some(EntryProblem::TooMany);
    }
    if entries.iter().any(|entry| {
        entry.is_empty()
            || entry.len() > MAX_TOOL_ENTRY_BYTES
            || entry.chars().any(char::is_control)
    }) {
        return Some(EntryProblem::Malformed);
    }
    // A padded name matches nothing, so a padded exclusion would leave its
    // tool enabled. Command-line lists are already trimmed by
    // `parse_tool_list`.
    if entries
        .iter()
        .any(|entry| entry.trim_matches(is_js_whitespace) != entry)
    {
        return Some(EntryProblem::Padded);
    }
    None
}

fn validate_entries(field: &str, entries: &[String]) -> Result<(), String> {
    match entry_problem(entries) {
        None => Ok(()),
        Some(EntryProblem::TooMany) => Err(format!(
            "{field} holds more than {MAX_TOOL_ENTRIES} entries"
        )),
        Some(EntryProblem::Malformed) => Err(format!(
            "{field} entries must be nonempty single lines of at most {MAX_TOOL_ENTRY_BYTES} bytes"
        )),
        Some(EntryProblem::Padded) => Err(format!(
            "{field} entries must not start or end with whitespace"
        )),
    }
}

impl ToolFlags {
    pub fn validate(&self) -> Result<(), String> {
        self.validate_as("tools", "exclude")
    }

    /// [`Self::validate`] with each problem named by the command-line flag
    /// that gave the list, as the user typed it: `tools_flag` is `--tools`
    /// or `-t`, and `exclude_flag` is `--exclude-tools` or `-xt`. A `--tools`
    /// problem starts with the flag as typed, so `-t read,+grep` is refused
    /// as `-t: tool names cannot be mixed with +name or -name entries`; a
    /// malformed `--exclude-tools` list is refused as, for example,
    /// `--exclude-tools holds more than 256 entries`.
    pub fn validate_flags(&self, tools_flag: &str, exclude_flag: &str) -> Result<(), String> {
        self.validate_as(tools_flag, exclude_flag)
    }

    fn validate_as(&self, tools_name: &str, exclude_name: &str) -> Result<(), String> {
        if let Some(tools) = &self.tools {
            validate_entries(tools_name, tools)?;
            if let Some(error) = tool_list_error(tools) {
                return Err(format!("{tools_name}: {error}"));
            }
        }
        validate_entries(exclude_name, &self.exclude)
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
    /// Checks the table as the settings file holds it. The text names keys,
    /// never a value.
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Some(default) = &self.default {
            if let Some(problem) = entry_problem(default) {
                return Err(match problem {
                    EntryProblem::TooMany => "tools.default holds more than 256 entries",
                    EntryProblem::Malformed => {
                        "tools.default entries must be nonempty single lines of at most 256 bytes"
                    }
                    EntryProblem::Padded => {
                        "tools.default entries must not start or end with whitespace"
                    }
                });
            }
            let built_in = |entry: &String| {
                let name = entry
                    .strip_prefix('+')
                    .or_else(|| entry.strip_prefix('-'))
                    .unwrap_or(entry);
                BUILTIN_TOOL_NAMES.contains(&name)
            };
            if !default.iter().all(built_in) {
                return Err(DEFAULT_NAMES_BUILT_IN);
            }
        }
        match entry_problem(&self.exclude) {
            None => Ok(()),
            Some(EntryProblem::TooMany) => Err("tools.exclude holds more than 256 entries"),
            Some(EntryProblem::Malformed) => {
                Err("tools.exclude entries must be nonempty single lines of at most 256 bytes")
            }
            Some(EntryProblem::Padded) => {
                Err("tools.exclude entries must not start or end with whitespace")
            }
        }
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The built-in tools a root chat's selection starts from, in order:
    /// every built-in tool without `default`; otherwise its plain names, or
    /// every built-in tool when it has only `+name`/`-name` entries, with
    /// those entries then applied in order. Names outside the built-in tools
    /// are kept as they come, so a list that settings validation would
    /// refuse resolves as the command line's `--tools` defaults do.
    pub fn default_tools(&self) -> Vec<String> {
        let built_in = || BUILTIN_TOOL_NAMES.map(str::to_owned).to_vec();
        let Some(entries) = &self.default else {
            return built_in();
        };
        let plain: Vec<String> = entries
            .iter()
            .filter(|entry| !is_modifier(entry))
            .cloned()
            .collect();
        let start = if !plain.is_empty() || entries.is_empty() {
            plain
        } else {
            built_in()
        };
        apply_modifiers(start, entries)
    }
}

/// What one level of a chat's ancestry enables.
#[derive(Clone, Debug)]
enum Selection {
    /// Only names the allowlist matches, which may be none.
    Allow(ToolNameMatcher),
    /// Built-in tools in this list, and every extension-class tool.
    Builtins(Vec<String>),
}

#[derive(Clone, Debug)]
struct Level {
    selection: Selection,
    exclude: ToolNameMatcher,
    no_mcp: bool,
}

impl Level {
    /// The resolution of `--tools`, `--no-tools` and `--no-builtin-tools`
    /// over `base`, the built-in tools enabled without flags.
    fn new(flags: &ToolFlags, base: Vec<String>) -> Self {
        let defaults = if flags.no_tools.is_some() {
            Vec::new()
        } else {
            base
        };
        let all_off = flags.no_tools == Some(NoTools::All);
        let selection = match &flags.tools {
            Some(tools) if !tools.is_empty() && tools.iter().all(|entry| is_modifier(entry)) => {
                let selected = apply_modifiers(defaults, tools);
                if all_off {
                    Selection::Allow(ToolNameMatcher::new(&selected))
                } else {
                    Selection::Builtins(selected)
                }
            }
            Some(tools) => Selection::Allow(ToolNameMatcher::new(tools)),
            None if all_off => Selection::Allow(ToolNameMatcher::default()),
            None => Selection::Builtins(defaults),
        };
        Self {
            selection,
            exclude: ToolNameMatcher::new(&flags.exclude),
            no_mcp: flags.no_mcp,
        }
    }

    fn excludes(&self, name: &str) -> bool {
        self.exclude.matches(name) || (self.no_mcp && ToolFamily::of(name) == Some(ToolFamily::Mcp))
    }

    /// Whether the level's allowlist matches the tool or its `+name` entries
    /// add it.
    fn selects(&self, name: &str) -> bool {
        match &self.selection {
            Selection::Allow(allow) => allow.matches(name),
            Selection::Builtins(active) => active.iter().any(|tool| tool == name),
        }
    }

    fn enables(&self, name: &str) -> bool {
        if self.excludes(name) {
            return false;
        }
        if name == LOAD_SKILL_TOOL {
            return self.selects(name) || self.enables("read") || self.enables("bash");
        }
        match &self.selection {
            Selection::Allow(allow) => allow.matches(name),
            Selection::Builtins(active) => {
                !BUILTIN_TOOL_NAMES.contains(&name) || active.iter().any(|tool| tool == name)
            }
        }
    }

    fn may_enable_family(&self, family: ToolFamily) -> bool {
        !(self.exclude.covers(family)
            || (self.no_mcp && family == ToolFamily::Mcp)
            || matches!(&self.selection, Selection::Allow(allow) if !allow.may_match(family)))
    }
}

/// The tools a chat may use under the settings and its own and its
/// ancestors' flags. Each ancestor's selection is a ceiling for its
/// descendants.
///
/// Two filters are equal when they were resolved from equal settings and
/// chains.
#[derive(Clone, Debug)]
pub struct ToolFilter {
    settings: ToolSettings,
    chain: Vec<Option<ToolFlags>>,
    exclude: ToolNameMatcher,
    levels: Vec<Level>,
    unrestricted: bool,
}

impl PartialEq for ToolFilter {
    fn eq(&self, other: &Self) -> bool {
        self.settings == other.settings && self.chain == other.chain
    }
}

impl Eq for ToolFilter {}

impl Default for ToolFilter {
    fn default() -> Self {
        Self::resolve(&ToolSettings::default(), &[])
    }
}

impl ToolFilter {
    /// `chain` is the chat itself, then its parent, and so on to the root
    /// chat; `None` means that level has no saved flags. An empty chain is a
    /// root chat without flags.
    ///
    /// The root's selection starts from the settings' `default`; any other
    /// level with flags starts from every built-in tool, and a level without
    /// flags adds no limit of its own.
    pub fn resolve(settings: &ToolSettings, chain: &[Option<ToolFlags>]) -> Self {
        let root_flags = chain.last().cloned().flatten().unwrap_or_default();
        let mut levels: Vec<Level> = chain
            .iter()
            .take(chain.len().saturating_sub(1))
            .flatten()
            .map(|flags| Level::new(flags, BUILTIN_TOOL_NAMES.map(str::to_owned).to_vec()))
            .collect();
        let root_base = settings.default_tools();
        let unrestricted = settings.exclude.is_empty()
            && BUILTIN_TOOL_NAMES
                .iter()
                .all(|name| root_base.iter().any(|tool| tool == name))
            && chain.iter().flatten().all(ToolFlags::is_default);
        levels.push(Level::new(&root_flags, root_base));
        Self {
            settings: settings.clone(),
            chain: chain.to_vec(),
            exclude: ToolNameMatcher::new(&settings.exclude),
            levels,
            unrestricted,
        }
    }

    pub fn enables(&self, name: &str) -> bool {
        if CHANNEL_TOOLS.contains(&name) && (self.is_child() || self.enables(AGENT_SPAWN_TOOL)) {
            return true;
        }
        // A restricted tool selection must not acquire a new MCP server.
        if name == "media_setup" && (self.is_child() || !self.unrestricted) {
            return false;
        }
        // Listing jobs can reveal command text. Keep the same shell
        // restrictions even when a tool list explicitly names this reader.
        if self.exclude.matches(name) || (name == "background_jobs" && !self.enables("bash")) {
            return false;
        }
        let levels = self.levels.iter().all(|level| level.enables(name));
        if name == LOAD_SKILL_TOOL {
            return levels && self.keeps_load_skill();
        }
        levels
    }

    /// Each level derives `load_skill` from its own `read` and `bash`. Across
    /// levels and the settings, one of them must also remain, unless a level
    /// names `load_skill` itself. That holds for the chat and for each of its
    /// ancestors, whose filter covers the levels from it to the root, so a
    /// chat that names `load_skill` cannot restore it below an ancestor that
    /// lost it.
    fn keeps_load_skill(&self) -> bool {
        let mut named = false;
        let mut read = !self.exclude.matches("read");
        let mut bash = !self.exclude.matches("bash");
        self.levels.iter().rev().all(|level| {
            named |= level.selects(LOAD_SKILL_TOOL);
            read &= level.enables("read");
            bash &= level.enables("bash");
            named || read || bash
        })
    }

    /// False only when no name in the family can be enabled, so its servers
    /// or processes need not start. True when unsure.
    pub fn may_enable_family(&self, family: ToolFamily) -> bool {
        !self.exclude.covers(family)
            && self
                .levels
                .iter()
                .all(|level| level.may_enable_family(family))
    }

    /// True when every tool is enabled: default settings and no restricting
    /// flags at any level.
    pub fn is_unrestricted(&self) -> bool {
        self.unrestricted
    }

    /// Whether the chat has a parent.
    pub fn is_child(&self) -> bool {
        self.chain.len() > 1
    }

    pub fn settings(&self) -> &ToolSettings {
        &self.settings
    }

    /// The chain the filter was resolved from, the chat first.
    pub fn chain(&self) -> &[Option<ToolFlags>] {
        &self.chain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every kind of tool name the filter distinguishes.
    const UNIVERSE: &[&str] = &[
        "read",
        "bash",
        "edit",
        "write",
        "grep",
        "find",
        "ls",
        "load_skill",
        "agent_spawn",
        "agent_list",
        "agent_send",
        "agent_wait",
        "agent_interrupt",
        "agent_follow_up",
        "agent_result",
        "agent_mail_read",
        "git_integrate",
        "git_worktree",
        "propose_plan",
        "mcp__github__issues",
        "mcp__lightpanda__goto",
        "ext__hello__greet",
    ];
    const BUILT_IN: &[&str] = &["read", "bash", "edit", "write", "grep", "find", "ls"];
    const CHANNEL: &[&str] = &[
        "agent_list",
        "agent_send",
        "agent_wait",
        "agent_result",
        "agent_mail_read",
    ];
    const EXTENSION_CLASS: &[&str] = &[
        "agent_spawn",
        "agent_list",
        "agent_send",
        "agent_wait",
        "agent_interrupt",
        "agent_follow_up",
        "agent_result",
        "agent_mail_read",
        "git_integrate",
        "git_worktree",
        "propose_plan",
        "mcp__github__issues",
        "mcp__lightpanda__goto",
        "ext__hello__greet",
    ];

    fn strings(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| (*entry).to_owned()).collect()
    }

    /// Tool flags as the argument parser reads them, with the last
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

    fn enabled(filter: &ToolFilter) -> Vec<&'static str> {
        UNIVERSE
            .iter()
            .copied()
            .filter(|name| filter.enables(name))
            .collect()
    }

    fn universe_except(names: &[&str]) -> Vec<&'static str> {
        UNIVERSE
            .iter()
            .copied()
            .filter(|name| !names.contains(name))
            .collect()
    }

    fn only(names: &[&str]) -> Vec<&'static str> {
        UNIVERSE
            .iter()
            .copied()
            .filter(|name| names.contains(name))
            .collect()
    }

    fn root(args: &[&str]) -> ToolFilter {
        ToolFilter::resolve(&ToolSettings::default(), &[Some(cli(args))])
    }

    #[test]
    fn tool_list_errors_use_the_upstream_text() {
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
    fn families_follow_the_tool_prefixes() {
        assert_eq!(ToolFamily::of("mcp__github__issues"), Some(ToolFamily::Mcp));
        assert_eq!(ToolFamily::of("mcp__lightpanda"), Some(ToolFamily::Mcp));
        assert_eq!(
            ToolFamily::of("mcp__lightpanda__goto"),
            Some(ToolFamily::Browser)
        );
        assert_eq!(
            ToolFamily::of("ext__hello__greet"),
            Some(ToolFamily::Extension)
        );
        for name in ["read", "load_skill", "agent_spawn", "git_worktree", "ext_x"] {
            assert_eq!(ToolFamily::of(name), None, "{name}");
        }
    }

    #[test]
    fn default_selection_enables_every_tool() {
        for filter in [
            ToolFilter::default(),
            ToolFilter::resolve(&ToolSettings::default(), &[None]),
            root(&[]),
            ToolFilter::resolve(
                &settings(Some(BUILT_IN), &[]),
                &[Some(ToolFlags::default()), None],
            ),
        ] {
            assert_eq!(enabled(&filter), UNIVERSE);
            assert!(filter.is_unrestricted());
            for family in ToolFamily::ALL {
                assert!(filter.may_enable_family(family));
            }
        }
        assert!(!ToolFilter::default().is_child());
        assert!(ToolFilter::resolve(&ToolSettings::default(), &[None, None]).is_child());
    }

    #[test]
    fn root_flags_select_tools() {
        assert!(root(&[]).enables("background_jobs"));
        assert!(root(&["--tools", "bash,background_jobs"]).enables("background_jobs"));
        for flags in [
            &["--tools", "background_jobs"][..],
            &["--tools", "bash"],
            &["--exclude-tools", "bash"],
            &["--exclude-tools", "background_jobs"],
            &["-nbt"],
        ] {
            assert!(!root(flags).enables("background_jobs"), "{flags:?}");
        }
        let cases: &[(&[&str], Vec<&str>)] = &[
            // Built-ins and load_skill off; extension-class tools stay.
            (&["-nbt"], only(EXTENSION_CLASS)),
            // An empty allowlist: nothing, and a root that cannot spawn
            // has no channel tools.
            (&["-nt"], vec![]),
            (&["--tools", ""], vec![]),
            (&["--tools", " , "], vec![]),
            // A plain allowlist hides unmatched MCP tools (D4).
            (
                &["--tools", "read,grep"],
                only(&["read", "grep", "load_skill"]),
            ),
            (
                &["--tools", "mcp__github__*,read"],
                only(&["read", "load_skill", "mcp__github__issues"]),
            ),
            (&["--tools", "*"], UNIVERSE.to_vec()),
            (&["--tools", "nosuch"], vec![]),
            // Modifiers change the defaults.
            (&["--tools", "-bash"], universe_except(&["bash"])),
            (&["--tools", "+grep"], UNIVERSE.to_vec()),
            (&["--tools", "+nosuch,-nosuch"], UNIVERSE.to_vec()),
            // A -name outside the defaults has no effect.
            (&["--tools", "-agent_spawn"], UNIVERSE.to_vec()),
            (&["--tools", "-mcp__github__issues"], UNIVERSE.to_vec()),
            // Modifiers with --no-tools make an allowlist of what they add.
            (&["-nt", "--tools", "+read"], only(&["read", "load_skill"])),
            (
                &["-nt", "--tools", "+bash,+agent_spawn,-bash"],
                only(&[
                    "agent_spawn",
                    "agent_list",
                    "agent_send",
                    "agent_wait",
                    "agent_result",
                    "agent_mail_read",
                ]),
            ),
            // With --no-builtin-tools they add built-ins back.
            (
                &["-nbt", "--tools", "+read"],
                [&["read", "load_skill"][..], EXTENSION_CLASS].concat(),
            ),
            // --no-tools wins over --no-builtin-tools in either order.
            (&["-nt", "-nbt"], vec![]),
            (&["-nbt", "-nt"], vec![]),
            // A plain allowlist ignores --no-builtin-tools.
            (&["-nbt", "--tools", "edit"], only(&["edit"])),
        ];
        for (args, expected) in cases {
            let expected: Vec<&str> = UNIVERSE
                .iter()
                .copied()
                .filter(|name| expected.contains(name))
                .collect();
            let filter = root(args);
            assert_eq!(enabled(&filter), expected, "{args:?}");
            assert!(!filter.is_unrestricted(), "{args:?}");
        }
    }

    #[test]
    fn exclusions_apply_after_selection() {
        let cases: &[(&[&str], Vec<&str>)] = &[
            (&["-xt", "bash"], universe_except(&["bash"])),
            (
                &["--tools", "read,bash", "-xt", "bash"],
                only(&["read", "load_skill"]),
            ),
            (
                &["--tools", "+grep", "-xt", "grep,edit"],
                universe_except(&["grep", "edit"]),
            ),
            (
                &["-xt", "mcp__*"],
                universe_except(&["mcp__github__issues", "mcp__lightpanda__goto"]),
            ),
            (&["-xt", "*"], vec![]),
            (&["--tools", "*", "-xt", "*"], vec![]),
            (
                &["-xt", "agent_*"],
                universe_except(&[
                    "agent_spawn",
                    "agent_list",
                    "agent_send",
                    "agent_wait",
                    "agent_interrupt",
                    "agent_follow_up",
                    "agent_result",
                    "agent_mail_read",
                ]),
            ),
            // Excluding spawn alone leaves the channel tools selected.
            (&["-xt", "agent_spawn"], universe_except(&["agent_spawn"])),
            // --no-mcp removes configured MCP tools but keeps Lightpanda.
            (&["--no-mcp"], universe_except(&["mcp__github__issues"])),
            (
                &["--tools", "mcp__*", "--no-mcp"],
                only(&["mcp__lightpanda__goto"]),
            ),
            (&["-xt", ""], UNIVERSE.to_vec()),
        ];
        for (args, expected) in cases {
            assert_eq!(enabled(&root(args)), *expected, "{args:?}");
        }
    }

    #[test]
    fn load_skill_follows_read_and_bash_unless_excluded_or_selected() {
        let on = |filter: &ToolFilter| filter.enables(LOAD_SKILL_TOOL);
        // One level.
        let cases: &[(&[&str], bool)] = &[
            (&[], true),
            (&["-xt", "read"], true),
            (&["-xt", "bash"], true),
            (&["-xt", "read,bash"], false),
            (&["-xt", "load_skill"], false),
            (&["-xt", "load_*"], false),
            (&["--tools", "read"], true),
            (&["--tools", "bash"], true),
            (&["--tools", "grep"], false),
            (&["--tools", "load_skill"], true),
            (&["--tools", "load_*"], true),
            (&["--tools", "read", "-xt", "load_skill"], false),
            (&["--tools", "load_skill", "-xt", "load_skill"], false),
            (&["--tools", "-read"], true),
            (&["--tools", "-read,-bash"], false),
            (&["--tools", "-load_skill"], true),
            (&["-nbt"], false),
            (&["-nbt", "--tools", "+bash"], true),
            (&["-nbt", "--tools", "+load_skill"], true),
            (&["-nt"], false),
            (&["-nt", "--tools", "+load_skill"], true),
            (&["-nt", "--tools", "+read"], true),
        ];
        for (args, expected) in cases {
            assert_eq!(on(&root(args)), *expected, "{args:?}");
        }

        let none = ToolSettings::default();
        // The settings' exclusions remove read and bash for every level.
        let excluded = settings(None, &["read", "bash"]);
        assert!(!on(&ToolFilter::resolve(&excluded, &[])));
        assert!(!on(&ToolFilter::resolve(&excluded, &[None, None])));
        assert!(on(&ToolFilter::resolve(
            &excluded,
            &[Some(cli(&["--tools", "load_skill,read"]))]
        )));
        assert!(!on(&ToolFilter::resolve(
            &settings(None, &["load_skill"]),
            &[Some(cli(&["--tools", "load_skill"]))]
        )));
        // A root default without read or bash.
        assert!(!on(&ToolFilter::resolve(
            &settings(Some(&["grep"]), &[]),
            &[]
        )));
        assert!(on(&ToolFilter::resolve(
            &settings(Some(&["-read"]), &[]),
            &[]
        )));
        // Read and bash each removed by a different level.
        let split = [Some(cli(&["-xt", "read"])), Some(cli(&["--tools", "read"]))];
        assert!(!ToolFilter::resolve(&none, &split).enables("read"));
        assert!(!on(&ToolFilter::resolve(&none, &split)));
        // A level that names load_skill keeps it while another level only
        // derives it.
        let named = [
            Some(cli(&["-xt", "read"])),
            Some(cli(&["--tools", "load_skill"])),
        ];
        assert!(on(&ToolFilter::resolve(&none, &named)));
        // Any level turning it off wins.
        let child_off = [Some(cli(&["-nbt"])), Some(cli(&["--tools", "load_skill"]))];
        assert!(!on(&ToolFilter::resolve(&none, &child_off)));
        let parent_off = [None, Some(cli(&["-xt", "load_skill"])), None];
        assert!(!on(&ToolFilter::resolve(&none, &parent_off)));
        // Naming it cannot restore it below an ancestor that lost it, because
        // read and bash went at different levels or in the settings.
        let restored = [
            Some(cli(&["--tools", "+load_skill"])),
            Some(cli(&["-xt", "read"])),
            Some(cli(&["--tools", "read"])),
        ];
        assert!(!on(&ToolFilter::resolve(&none, &restored[1..])));
        assert!(!on(&ToolFilter::resolve(&none, &restored)));
        for flags in [
            cli(&["--tools", "load_skill"]),
            cli(&["--tools", "+load_skill"]),
        ] {
            assert!(!on(&ToolFilter::resolve(&excluded, &[Some(flags), None])));
        }
        // A root that names it keeps it under the same settings.
        assert!(on(&ToolFilter::resolve(
            &excluded,
            &[Some(cli(&["--tools", "+load_skill"]))]
        )));
    }

    #[test]
    fn settings_exclude_applies_to_every_chat() {
        let settings = settings(None, &["bash", "mcp__*"]);
        let expected = universe_except(&["bash", "mcp__github__issues", "mcp__lightpanda__goto"]);
        assert_eq!(enabled(&ToolFilter::resolve(&settings, &[])), expected);
        assert_eq!(
            enabled(&ToolFilter::resolve(
                &settings,
                &[Some(cli(&["--tools", "*"]))]
            )),
            expected
        );
        let child = ToolFilter::resolve(&settings, &[None, None]);
        assert_eq!(enabled(&child), expected);
        assert!(!child.is_unrestricted());
        assert!(!child.may_enable_family(ToolFamily::Mcp));
        assert!(!child.may_enable_family(ToolFamily::Browser));
        assert!(child.may_enable_family(ToolFamily::Extension));
    }

    #[test]
    fn settings_default_starts_only_the_root_selection() {
        // The upstream defaultTools: plain names replace, modifiers apply in order,
        // and duplicates follow its list operations.
        let cases: &[(&[&str], &[&str])] = &[
            (&["read", "+grep", "-read"], &["grep"]),
            (&[], &[]),
            (&["+grep"], BUILT_IN),
            (
                &["-bash", "-ls"],
                &["read", "edit", "write", "grep", "find"],
            ),
            (&["read", "read", "-read"], &["read"]),
            (&["-read", "edit", "+read"], &["edit", "read"]),
            (BUILT_IN, BUILT_IN),
        ];
        for (default, built_in) in cases {
            let settings = settings(Some(default), &[]);
            let filter = ToolFilter::resolve(&settings, &[None]);
            let expected: Vec<&str> = UNIVERSE
                .iter()
                .copied()
                .filter(|name| {
                    built_in.contains(name)
                        || EXTENSION_CLASS.contains(name)
                        || (*name == "load_skill"
                            && (built_in.contains(&"read") || built_in.contains(&"bash")))
                })
                .collect();
            assert_eq!(enabled(&filter), expected, "{default:?}");
            assert_eq!(
                filter.is_unrestricted(),
                *built_in == BUILT_IN,
                "{default:?}"
            );
        }

        // The design's example: a root started with --tools read,edit may use
        // edit under tools.default = ["read", "bash"], and so may its child.
        let settings = settings(Some(&["read", "bash"]), &[]);
        let root_flags = Some(cli(&["--tools", "read,edit"]));
        for chain in [vec![root_flags.clone()], vec![None, root_flags.clone()]] {
            let filter = ToolFilter::resolve(&settings, &chain);
            assert!(filter.enables("edit"), "{chain:?}");
            assert!(!filter.enables("bash"), "{chain:?}");
        }
        // A child's own flags start from every built-in tool, not the default.
        let child = ToolFilter::resolve(
            &settings,
            &[Some(cli(&["-xt", "read"])), root_flags.clone()],
        );
        assert!(child.enables("edit"));
        assert!(!child.enables("read"));
        // A root without flags keeps the settings' default for its children.
        let plain = ToolFilter::resolve(&settings, &[Some(ToolFlags::default()), None]);
        assert!(!plain.enables("edit"));
        assert!(plain.enables("bash"));
    }

    #[test]
    fn every_ancestor_is_a_ceiling() {
        let chain = [
            Some(cli(&["--tools", "read,grep,edit"])),
            Some(cli(&["-xt", "grep"])),
            Some(cli(&["--tools", "read,grep,bash"])),
        ];
        let filter = ToolFilter::resolve(&ToolSettings::default(), &chain);
        assert_eq!(
            enabled(&filter),
            only(&[
                "read",
                "load_skill",
                "agent_list",
                "agent_send",
                "agent_wait",
                "agent_result",
                "agent_mail_read"
            ])
        );
        assert_eq!(filter.chain(), chain.as_slice());

        // A level without flags adds no limit, wherever it is.
        let sparse = [None, Some(cli(&["-xt", "write"])), None, None];
        assert_eq!(
            enabled(&ToolFilter::resolve(&ToolSettings::default(), &sparse)),
            universe_except(&["write"])
        );
        let rooted = [None, None, Some(cli(&["-nbt"]))];
        assert_eq!(
            enabled(&ToolFilter::resolve(&ToolSettings::default(), &rooted)),
            only(EXTENSION_CLASS)
        );
    }

    /// No chat enables a tool its parent lacks, other than the channel tools
    /// that keep a child in reach of its parent.
    #[test]
    fn children_never_widen_their_parents_selection() {
        const FLAGS: &[&[&str]] = &[
            &[],
            &["--tools", "read"],
            &["--tools", "bash"],
            &["--tools", "grep"],
            &["--tools", "load_skill"],
            &["--tools", "load_*"],
            &["--tools", "read,load_skill"],
            &["--tools", "mcp__*,read"],
            &["--tools", "agent_spawn"],
            &["--tools", "+load_skill"],
            &["--tools", "-read"],
            &["--tools", "-bash"],
            &["--tools", "-read,-bash"],
            &["--tools", "-load_skill"],
            &["-xt", "read"],
            &["-xt", "bash"],
            &["-xt", "load_skill"],
            &["-xt", "mcp__*"],
            &["-nbt"],
            &["-nbt", "--tools", "+bash"],
            &["-nt"],
            &["-nt", "--tools", "+load_skill"],
            &["--no-mcp"],
        ];
        let levels: Vec<Option<ToolFlags>> = std::iter::once(None)
            .chain(FLAGS.iter().map(|args| Some(cli(args))))
            .collect();
        let all_settings = [
            ToolSettings::default(),
            settings(None, &["read", "bash"]),
            settings(None, &["read"]),
            settings(None, &["load_skill"]),
            settings(Some(&["grep"]), &[]),
            settings(Some(&["-read", "-bash"]), &[]),
            settings(Some(&["read", "bash"]), &[]),
        ];
        let check = |child: &ToolFilter, parent: &ToolFilter| {
            for name in UNIVERSE.iter().filter(|name| !CHANNEL.contains(name)) {
                assert!(
                    !child.enables(name) || parent.enables(name),
                    "{name} enabled by {:?} but not by its parent under {:?}",
                    child.chain(),
                    child.settings()
                );
            }
        };
        for settings in &all_settings {
            for root in &levels {
                let root_filter = ToolFilter::resolve(settings, std::slice::from_ref(root));
                for parent in &levels {
                    let parent_chain = [parent.clone(), root.clone()];
                    let parent_filter = ToolFilter::resolve(settings, &parent_chain);
                    check(&parent_filter, &root_filter);
                    for child in &levels {
                        let chain = [child.clone(), parent.clone(), root.clone()];
                        check(&ToolFilter::resolve(settings, &chain), &parent_filter);
                    }
                }
            }
        }
    }

    #[test]
    fn children_keep_their_channel_tools() {
        let none = ToolSettings::default();
        // A child under a root's --no-tools.
        let child = ToolFilter::resolve(&none, &[None, Some(cli(&["-nt"]))]);
        assert_eq!(enabled(&child), only(CHANNEL));
        let child = ToolFilter::resolve(&none, &[Some(cli(&["-nt"])), Some(cli(&["-nt"]))]);
        assert_eq!(enabled(&child), only(CHANNEL));
        // A root keeps them only while it may spawn.
        assert_eq!(
            enabled(&root(&["--tools", "read"])),
            only(&["read", "load_skill"])
        );
        assert_eq!(
            enabled(&root(&["--tools", "read,agent_spawn"])),
            only(&[
                "read",
                "load_skill",
                "agent_spawn",
                "agent_list",
                "agent_send",
                "agent_wait",
                "agent_result",
                "agent_mail_read"
            ])
        );
        // Settings exclusions cannot cut a child off from its parent.
        let agents_off = settings(None, &["agent_*"]);
        let root = ToolFilter::resolve(&agents_off, &[None]);
        let child = ToolFilter::resolve(&agents_off, &[None, None]);
        let non_agent: Vec<&str> = UNIVERSE
            .iter()
            .copied()
            .filter(|name| !name.starts_with("agent_"))
            .collect();
        assert_eq!(enabled(&root), non_agent);
        let mut with_channel = non_agent.clone();
        with_channel.extend_from_slice(CHANNEL);
        assert_eq!(enabled(&child), only(&with_channel));
        assert!(!child.enables("agent_spawn"));
        assert!(!child.enables("agent_interrupt"));
    }

    #[test]
    fn family_gates_follow_exclusions_allowlists_and_no_mcp() {
        let none = ToolSettings::default();
        let gates =
            |filter: &ToolFilter| ToolFamily::ALL.map(|family| filter.may_enable_family(family));
        let cases: &[(&[&str], [bool; 3])] = &[
            (&[], [true, true, true]),
            (&["-nbt"], [true, true, true]),
            (&["-nt"], [false, false, false]),
            (&["--tools", "read"], [false, false, false]),
            (&["--tools", "*"], [true, true, true]),
            (&["--tools", "mcp__github__*"], [true, false, false]),
            (&["--tools", "mcp__lightpanda__goto"], [false, true, false]),
            (&["--tools", "m*"], [true, true, false]),
            (&["--tools", "ext__hello__greet"], [false, false, true]),
            (
                &["-nt", "--tools", "+ext__hello__greet"],
                [false, false, true],
            ),
            (&["--no-mcp"], [false, true, true]),
            (&["-xt", "mcp__*"], [false, false, true]),
            (&["-xt", "mcp__lightpanda__*"], [true, false, true]),
            (&["-xt", "ext__*"], [true, true, false]),
            (&["-xt", "*"], [false, false, false]),
            (&["-xt", "m*c*"], [false, false, true]),
            // Every family name contains `__`.
            (&["-xt", "*__*"], [false, false, false]),
            // Exact names, and patterns that need more than the prefix, leave
            // the gate open.
            (
                &["-xt", "mcp__github__issues,*__x*,mcp__*x"],
                [true, true, true],
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(gates(&root(args)), *expected, "{args:?}");
        }
        assert_eq!(
            gates(&ToolFilter::resolve(&settings(None, &["ext__*"]), &[])),
            [true, true, false]
        );
        assert_eq!(
            gates(&ToolFilter::resolve(
                &none,
                &[None, Some(cli(&["--tools", "read"]))]
            )),
            [false, false, false]
        );
    }

    /// Whenever a family gate is closed, no name of the family is enabled.
    #[test]
    fn closed_family_gates_never_hide_an_enabled_tool() {
        const ENTRIES: &[&str] = &[
            "read",
            "*",
            "**",
            "mcp__*",
            "mcp_*",
            "m*",
            "m*p*",
            "mcp__github__*",
            "mcp__lightpanda__*",
            "mcp__lightpanda__goto",
            "mcp__lightpanda*",
            "mcp__github__issues",
            "ext__*",
            "e*",
            "ext__hello__greet",
            "*__*",
            "*goto",
            "x*",
            "+read",
            "-bash",
            "+mcp__github__issues",
            "+ext__hello__greet",
        ];
        const NAMES: &[&str] = &[
            "mcp__github__issues",
            "mcp__",
            "mcp__x",
            "mcp__lightpanda",
            "mcp__lightpandax__goto",
            "mcp__lightpanda__goto",
            "mcp__lightpanda__",
            "ext__hello__greet",
            "ext__",
            "ext__goto",
        ];
        let mut lists: Vec<Vec<String>> = vec![Vec::new()];
        for (index, first) in ENTRIES.iter().enumerate() {
            lists.push(strings(&[first]));
            for second in &ENTRIES[index + 1..] {
                lists.push(strings(&[first, second]));
            }
        }
        let tools = std::iter::once(None).chain(lists.iter().cloned().map(Some));
        let mut flags = Vec::new();
        for tools in tools {
            for exclude in lists.iter().filter(|list| list.len() < 2) {
                for no_tools in [None, Some(NoTools::All), Some(NoTools::Builtin)] {
                    for no_mcp in [false, true] {
                        flags.push(ToolFlags {
                            tools: tools.clone(),
                            no_tools,
                            exclude: exclude.clone(),
                            no_mcp,
                        });
                    }
                }
            }
        }
        let check = |filter: &ToolFilter| {
            for family in ToolFamily::ALL {
                if filter.may_enable_family(family) {
                    continue;
                }
                for name in NAMES
                    .iter()
                    .filter(|name| ToolFamily::of(name) == Some(family))
                {
                    assert!(
                        !filter.enables(name),
                        "{family:?} closed but {name} enabled by {:?} under {:?}",
                        filter.chain(),
                        filter.settings()
                    );
                }
            }
        };
        let none = ToolSettings::default();
        for flags in &flags {
            check(&ToolFilter::resolve(&none, &[Some(flags.clone())]));
        }
        for exclude in &lists {
            let settings = ToolSettings {
                default: None,
                exclude: exclude.clone(),
            };
            check(&ToolFilter::resolve(&settings, &[]));
        }
        // Two levels, over a smaller sample of flags.
        for child in flags.iter().step_by(97) {
            for root in flags.iter().step_by(89) {
                check(&ToolFilter::resolve(
                    &none,
                    &[Some(child.clone()), Some(root.clone())],
                ));
            }
        }
    }

    #[test]
    fn flags_validate_entries_and_the_upstream_list_rules() {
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
        // Entries are stored trimmed, as parse_tool_list leaves them.
        for entry in [" bash", "bash ", "\u{a0}read", "read\u{feff}", " "] {
            assert_eq!(
                invalid(ToolFlags {
                    exclude: vec![entry.into()],
                    ..ToolFlags::default()
                }),
                "exclude entries must not start or end with whitespace",
                "{entry:?}"
            );
            assert_eq!(
                invalid(ToolFlags {
                    tools: Some(vec![entry.into()]),
                    ..ToolFlags::default()
                }),
                "tools entries must not start or end with whitespace",
                "{entry:?}"
            );
        }
        let parsed = ToolFlags {
            tools: Some(parse_tool_list(
                "\u{feff} read\u{a0}, a b ,\u{3000}grep\u{2028}",
            )),
            exclude: parse_tool_list(" bash ,\tmcp__* "),
            ..ToolFlags::default()
        };
        assert_eq!(parsed.validate(), Ok(()));
        let largest = ToolFlags {
            tools: Some(vec!["x".repeat(256); 256]),
            exclude: vec!["*".into(); 256],
            ..ToolFlags::default()
        };
        assert_eq!(largest.validate(), Ok(()));
        // Unknown names and an empty allowlist are accepted.
        assert_eq!(
            cli(&["--tools", "nosuch", "-xt", "nosuch*"]).validate(),
            Ok(())
        );
        assert_eq!(cli(&["--tools", ""]).validate(), Ok(()));
        assert!(ToolFlags::default().is_default());
        assert!(!cli(&["--tools", ""]).is_default());
        assert!(!cli(&["--no-mcp"]).is_default());
    }

    /// The command line names each problem by the flag that gave the list,
    /// as typed.
    #[test]
    fn flag_problems_name_the_flag_as_typed() {
        let problem = |flags: ToolFlags| {
            assert!(flags.validate().is_err());
            let short = flags.validate_flags("-t", "-xt").unwrap_err();
            let long = flags
                .validate_flags("--tools", "--exclude-tools")
                .unwrap_err();
            assert_eq!(
                short,
                long.replace("--tools", "-t")
                    .replace("--exclude-tools", "-xt")
            );
            long
        };
        assert_eq!(
            ToolFlags {
                tools: Some(strings(&["+gr*p"])),
                ..ToolFlags::default()
            }
            .validate_flags("-t", "-xt"),
            Err("-t: +name and -name entries take exact tool names, not patterns: +gr*p".into())
        );
        assert_eq!(
            problem(ToolFlags {
                tools: Some(strings(&["read", "-bash"])),
                ..ToolFlags::default()
            }),
            "--tools: tool names cannot be mixed with +name or -name entries"
        );
        assert_eq!(
            problem(ToolFlags {
                tools: Some(strings(&["-ba*"])),
                ..ToolFlags::default()
            }),
            "--tools: +name and -name entries take exact tool names, not patterns: -ba*"
        );
        assert_eq!(
            problem(ToolFlags {
                tools: Some(vec!["a\u{7}".into()]),
                ..ToolFlags::default()
            }),
            "--tools entries must be nonempty single lines of at most 256 bytes"
        );
        assert_eq!(
            problem(ToolFlags {
                exclude: vec!["x".into(); 257],
                ..ToolFlags::default()
            }),
            "--exclude-tools holds more than 256 entries"
        );
        assert_eq!(
            problem(ToolFlags {
                exclude: vec!["x".repeat(257)],
                ..ToolFlags::default()
            }),
            "--exclude-tools entries must be nonempty single lines of at most 256 bytes"
        );
        assert_eq!(
            cli(&["-t", "+grep", "-xt", "mcp__*", "-nt", "--no-mcp"]).validate_flags("-t", "-xt"),
            Ok(())
        );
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
        // A padded exclusion would match nothing and leave the tool on.
        let settings = ToolSettings {
            default: None,
            exclude: strings(&["bash ", "\u{a0}read"]),
        };
        assert_eq!(
            settings.validate().unwrap_err(),
            "tools.exclude entries must not start or end with whitespace"
        );
        let settings = ToolSettings {
            default: Some(strings(&[" read"])),
            exclude: Vec::new(),
        };
        assert_eq!(
            settings.validate().unwrap_err(),
            "tools.default entries must not start or end with whitespace"
        );
    }

    /// The settings table's fixed texts say what the command line's texts
    /// say for the same lists, under the settings key.
    #[test]
    fn settings_texts_match_the_list_texts_for_each_key() {
        let lists: [Vec<String>; 4] = [
            vec!["read".into(); 257],
            vec![String::new()],
            vec!["\u{1b}[2J".into()],
            strings(&["read", " bash"]),
        ];
        for list in lists {
            let default = ToolSettings {
                default: Some(list.clone()),
                exclude: Vec::new(),
            };
            assert_eq!(
                default.validate().unwrap_err(),
                validate_entries("tools.default", &list).unwrap_err()
            );
            let exclude = ToolSettings {
                default: None,
                exclude: list.clone(),
            };
            assert_eq!(
                exclude.validate().unwrap_err(),
                validate_entries("tools.exclude", &list).unwrap_err()
            );
        }
    }

    #[test]
    fn default_tools_resolve_the_settings_list() {
        let resolved = |default: Option<&[&str]>| {
            ToolSettings {
                default: default.map(strings),
                exclude: Vec::new(),
            }
            .default_tools()
        };
        assert_eq!(resolved(None), BUILTIN_TOOL_NAMES);
        assert_eq!(resolved(Some(&[])), Vec::<String>::new());
        assert_eq!(resolved(Some(&["grep", "read"])), ["grep", "read"]);
        assert_eq!(resolved(Some(&["read", "+grep", "-read"])), ["grep"]);
        assert_eq!(
            resolved(Some(&["-bash", "+bash"])),
            ["read", "edit", "write", "grep", "find", "ls", "bash"]
        );
        // A plain name outside the built-in tools still replaces them.
        assert_eq!(resolved(Some(&["mcp__x", "+read"])), ["mcp__x", "read"]);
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

    #[test]
    fn filters_compare_by_what_they_were_resolved_from() {
        let none = ToolSettings::default();
        let chain = [Some(cli(&["-xt", "bash"]))];
        assert_eq!(
            ToolFilter::resolve(&none, &chain),
            ToolFilter::resolve(&none, &chain)
        );
        assert_ne!(
            ToolFilter::resolve(&none, &chain),
            ToolFilter::resolve(&settings(None, &["bash"]), &chain)
        );
        assert_ne!(
            ToolFilter::resolve(&none, &chain),
            ToolFilter::resolve(&none, &[Some(cli(&["-xt", "edit"]))])
        );
        assert_ne!(
            ToolFilter::resolve(&none, &[None]),
            ToolFilter::resolve(&none, &[None, None])
        );
        assert_eq!(ToolFilter::resolve(&none, &[]).settings(), &none);
    }
}
