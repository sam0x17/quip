//! Pi commands for hosted services that Quip replaces with local workflows.

use super::App;
use quip_types::{ChatModelState, ExternalProviderId, ProviderState};

pub(super) const SHARE: &str = "Quip does not provide hosted sharing. Use /export to save this chat as a self-contained HTML page you can send, or /export chat.jsonl for a file another Quip can /import.";
pub(super) const BUG: &str = "To report a bug, run quip doctor and include its output in an issue at https://github.com/sam0x17/quip/issues.";
/// `/login`'s closing line (EP §6.5).
const LOGIN_CLOSING: &str = "Quip doesn't sign in to providers. It uses what Claude Code and Codex are configured with; see `quip provider show`.";
pub(super) const LOGOUT: &str = "Quip doesn't hold provider logins. Sign out in Claude Code (`claude auth logout`) or Codex (`codex logout`).";
const CHANGES: &str = "https://github.com/sam0x17/quip/commits/main";

/// `/login` in slice 1 (EP §6.5): a line for each provider as this chat
/// resolved it, in labels only, then where Quip's provider credentials come
/// from.
pub(super) fn login(state: Option<&ChatModelState>) -> String {
    let status = state.and_then(|state| {
        state
            .providers
            .iter()
            .find(|status| status.provider_id == ExternalProviderId::Claude)
    });
    let claude = match (state, status) {
        (None, _) => "Claude: open a chat to see its status".to_owned(),
        (Some(_), None) => "Claude: not enabled".to_owned(),
        (Some(_), Some(status)) => match status.state {
            ProviderState::Ready => {
                let slots = status
                    .credentials
                    .iter()
                    .map(|slot| format!("{} from {}, {}", slot.kind(), slot.source, slot.layer))
                    .collect::<Vec<_>>()
                    .join(" and ");
                format!("Claude: ready ({slots}) via {}", status.endpoint)
            }
            ProviderState::Unavailable => format!("Claude: unavailable. {}", status.guidance),
            ProviderState::Disabled => "Claude: not enabled".to_owned(),
            ProviderState::Unknown => "Claude: status unknown to this version of Quip".to_owned(),
        },
    };
    format!("{claude}\nCodex: not enabled\n{LOGIN_CLOSING}")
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
