//! Codex rollouts: `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<local time>-<thread id>.jsonl[.zst]`.

pub mod discover;
pub mod filename;
pub mod index;
pub mod read;
pub mod summary;
pub mod write;

pub use write::rollout_path;

use std::path::{Path, PathBuf};

/// User messages starting with these are harness context, not prompts.
pub const INJECTED_PREFIXES: [&str; 13] = [
    "<environment_context>",
    "<recommended_plugins>",
    "<permissions",
    "<skills_instructions>",
    "<app_context>",
    "<user_instructions>",
    "<collaboration_mode",
    "<multi_agent",
    "<model_switch>",
    "<image_resize_notice>",
    "# AGENTS.md instructions",
    "<turn_aborted>",
    "<model_instructions>",
];

/// A goal auto-continue message: a note, not a prompt.
pub const GOAL_PREFIX: &str = "<codex_internal_context source=\"goal\">";

/// IDE requests carry context before this marker; titles show what follows.
pub const IDE_REQUEST_MARKER: &str = "\n## My request:\n";

/// `$CODEX_HOME/sessions`.
pub fn sessions_root(home: &Path) -> PathBuf {
    home.join("sessions")
}

/// `$CODEX_HOME/archived_sessions`.
pub fn archived_root(home: &Path) -> PathBuf {
    home.join("archived_sessions")
}

/// `$CODEX_HOME/session_index.jsonl`, where thread names are kept.
pub fn session_index_path(home: &Path) -> PathBuf {
    home.join("session_index.jsonl")
}

/// Contextual fragments Codex 0.175 wraps in a start and an end marker,
/// both matched without regard to ASCII case.
const MARKED_FRAGMENTS: [(&str, &str); 8] = [
    ("# AGENTS.md instructions", "</INSTRUCTIONS>"),
    ("<environment_context>", "</environment_context>"),
    (
        "<agent_message_board_notification>",
        "</agent_message_board_notification>",
    ),
    ("<skill>", "</skill>"),
    ("<user_shell_command>", "</user_shell_command>"),
    ("<turn_aborted>", "</turn_aborted>"),
    ("<subagent_notification>", "</subagent_notification>"),
    ("<recommended_plugins>", "</recommended_plugins>"),
];

/// Starts of the warnings older Codex versions recorded as user messages.
const LEGACY_WARNINGS: [&str; 2] = [
    "Warning: The maximum number of unified exec processes you can keep open is",
    "Warning: Your account was flagged for potentially high-risk cyber activity",
];

/// Whether a user message is harness context or a goal auto-continue rather
/// than something the user typed: it starts with one of
/// [`INJECTED_PREFIXES`] or [`GOAL_PREFIX`], or is a contextual fragment
/// ([`is_contextual_fragment`]).
pub fn is_injected(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with(GOAL_PREFIX)
        || INJECTED_PREFIXES
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
        || is_contextual_fragment(text)
}

/// Whether one text item of a user message is what Codex 0.175 calls a
/// contextual fragment: harness context that neither counts as a user turn
/// nor shows as a prompt. A message with any such item is contextual.
///
/// The fragments: AGENTS.md instructions, environment context, `<external_*>`
/// context, agent message board and subagent notifications, skills, user
/// shell commands, aborted-turn notes, internal model context (with a
/// `source` attribute, or the older `<goal_context>`), recommended plugins,
/// hook prompts and three warnings older versions recorded as user messages.
pub fn is_contextual_fragment(text: &str) -> bool {
    let trimmed = text.trim();
    let marked = |start: &str, end: &str| {
        trimmed
            .get(..start.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(start))
            && trimmed
                .get(trimmed.len().saturating_sub(end.len())..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(end))
    };
    MARKED_FRAGMENTS
        .iter()
        .any(|(start, end)| marked(start, end))
        || is_external_context(trimmed)
        || is_internal_context(trimmed)
        || is_hook_prompt(trimmed)
        || LEGACY_WARNINGS
            .iter()
            .any(|warning| trimmed.starts_with(warning))
        || (trimmed.starts_with("Warning: apply_patch was requested via ")
            && trimmed.ends_with("Use the apply_patch tool instead of exec_command."))
}

/// `<external_KEY>…</external_KEY>`.
fn is_external_context(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("<external_")
        .and_then(|rest| rest.split_once('>'))
        .is_some_and(|(key, rest)| rest.ends_with(&format!("</external_{key}>")))
}

/// `<codex_internal_context source="name">…</codex_internal_context>`, where
/// the name is a lowercase letter then lowercase letters, digits or `_`; or
/// the older `<goal_context>…</goal_context>`.
fn is_internal_context(trimmed: &str) -> bool {
    if trimmed.starts_with("<goal_context>") && trimmed.ends_with("</goal_context>") {
        return true;
    }
    let Some((source, rest)) = trimmed
        .strip_prefix("<codex_internal_context source=\"")
        .and_then(|rest| rest.split_once("\">"))
    else {
        return false;
    };
    let mut chars = source.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
        && rest.ends_with("</codex_internal_context>")
}

/// `<hook_prompt hook_run_id="…">…</hook_prompt>` with a run id that is not
/// blank.
fn is_hook_prompt(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("<hook_prompt") else {
        return false;
    };
    let Some((attributes, _)) = rest.split_once('>') else {
        return false;
    };
    let run_id = attributes
        .split_once("hook_run_id=\"")
        .and_then(|(_, value)| value.split_once('"'))
        .map(|(value, _)| value);
    trimmed.ends_with("</hook_prompt>") && run_id.is_some_and(|id| !id.trim().is_empty())
}

/// The part of a prompt a title shows: after the IDE marker when present.
pub fn request_text(text: &str) -> &str {
    text.split_once(IDE_REQUEST_MARKER)
        .map_or(text, |(_, request)| request)
}
