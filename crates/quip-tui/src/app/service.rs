//! Pi commands for hosted services that Quip replaces with local workflows.

use super::App;
use quip_types::{ChatModelState, ExternalProviderId, ProviderState};

pub(super) const SHARE: &str = "Quip does not provide hosted sharing. Use /export to save this chat as a self-contained HTML page you can send, or /export chat.jsonl for a file another Quip can /import.";
pub(super) const BUG: &str = "To report a bug, run quip doctor and include its output in an issue at https://github.com/sam0x17/quip/issues.";
/// `/login`'s closing line (EP §6.5).
const LOGIN_CLOSING: &str = "Quip doesn't sign in to providers. It uses what Claude Code and Codex are configured with; see `quip provider show`.";
pub(super) const LOGOUT: &str = "Quip doesn't hold provider logins. Sign out in Claude Code (`claude auth logout`) or Codex (`codex logout`).";
const CHANGES: &str = "https://github.com/sam0x17/quip/commits/main";

/// `/login` in slices 1 and 2 (EP §6.5): a line for each provider as this
/// chat resolved it, in labels only, then where Quip's provider credentials
/// come from.
pub(super) fn login(state: Option<&ChatModelState>) -> String {
    let claude = provider_line(state, ExternalProviderId::Claude);
    let codex = provider_line(state, ExternalProviderId::Codex);
    format!("{claude}\n{codex}\n{LOGIN_CLOSING}")
}

/// One provider's `/login` line.
fn provider_line(state: Option<&ChatModelState>, provider: ExternalProviderId) -> String {
    let name = provider.label();
    let Some(state) = state else {
        return format!("{name}: open a chat to see its status");
    };
    let Some(status) = state
        .providers
        .iter()
        .find(|status| status.provider_id == provider)
    else {
        return format!("{name}: not enabled");
    };
    match status.state {
        ProviderState::Ready => {
            let slots = status
                .credentials
                .iter()
                .map(|slot| format!("{} from {}, {}", slot.kind(), slot.source, slot.layer))
                .collect::<Vec<_>>()
                .join(" and ");
            let slots = if slots.is_empty() {
                "no credential".to_owned()
            } else {
                slots
            };
            format!("{name}: ready ({slots}) via {}", status.endpoint)
        }
        ProviderState::Unavailable => format!("{name}: unavailable. {}", status.guidance),
        ProviderState::Disabled => format!("{name}: not enabled"),
        ProviderState::Unknown => format!("{name}: status unknown to this version of Quip"),
    }
}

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
