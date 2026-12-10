//! Codex rollouts: `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<local time>-<thread id>.jsonl[.zst]`.

pub mod discover;
pub mod filename;
pub mod index;
pub mod read;
pub mod summary;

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

/// Whether a user message is harness context or a goal auto-continue rather
/// than something the user typed.
pub fn is_injected(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with(GOAL_PREFIX)
        || INJECTED_PREFIXES
            .iter()
            .any(|prefix| text.starts_with(prefix))
}

/// The part of a prompt a title shows: after the IDE marker when present.
pub fn request_text(text: &str) -> &str {
    text.split_once(IDE_REQUEST_MARKER)
        .map_or(text, |(_, request)| request)
}
