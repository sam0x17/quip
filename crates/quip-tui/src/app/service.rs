//! Upstream commands for hosted services that Quip replaces with local workflows.

use super::App;

pub(super) const SHARE: &str = "Quip does not provide hosted sharing. Use /export to save this chat as a self-contained HTML page you can send, or /export chat.jsonl for a file another Quip can /import.";
pub(super) const BUG: &str = "To report a bug, run quip doctor and include its output in an issue at https://github.com/sam0x17/quip/issues.";
pub(super) const LOGIN: &str = "Quip uses local inference, so there is no provider login. Endpoint credentials come from [execution.auth] in ~/.quip/settings.toml: kind = \"environment\" with a variable name, or kind = \"file\" with a private file path.";
pub(super) const LOGOUT: &str = "Quip uses local inference, so there is no provider login to remove. To stop sending endpoint credentials, remove [execution.auth] from ~/.quip/settings.toml and restart the daemon.";
const CHANGES: &str = "https://github.com/sam0x17/quip/commits/main";

impl App {
    /// Answer a command with a transcript notice instead of a status line.
    pub(super) fn explain(&mut self, message: &str) {
        self.status.clear();
        self.scroll.scroll_to_end();
        self.notice(message.to_owned());
    }

    /// Show the installed version and, for a tracked Cargo Git install, the
    /// source revision it was built from.
    pub(super) fn show_changelog(&mut self) {
        let revision = self
            .settings_source
            .as_deref()
            .zip(self.paths.as_ref())
            .and_then(|(source, paths)| source.source_revision(paths));
        self.explain(&changelog(revision.as_deref()));
    }
}

fn changelog(revision: Option<&str>) -> String {
    let revision = revision.unwrap_or("unavailable (not a tracked Cargo Git install)");
    format!(
        "Quip {}\nSource revision: {revision}\nRecent changes: {CHANGES}",
        env!("CARGO_PKG_VERSION")
    )
}

#[cfg(test)]
mod tests;
