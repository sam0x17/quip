//! Inference backend and MCP details, and switches for global extensions.

use super::{ListPage, Modal, checkbox, context};
use crate::{app::models::grouped, settings::BackendMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Page {
    Backend,
    McpServers,
    Extensions,
}

impl Page {
    /// The main page's row.
    pub(super) fn row(self, modal: &Modal) -> String {
        let overview = &modal.overview;
        match self {
            Self::Backend if modal.journal_override().is_some() => {
                "Inference backend: Runtime override".into()
            }
            Self::Backend => format!("Inference backend: {}", overview.backend.mode.label()),
            Self::McpServers => format!(
                "MCP servers: {}",
                enabled(overview.mcp_servers.iter().map(|server| server.enabled))
            ),
            Self::Extensions => format!(
                "Extensions: {}",
                enabled(modal.draft.extensions.values().copied())
            ),
        }
    }
}

fn enabled(flags: impl ExactSizeIterator<Item = bool>) -> String {
    let total = flags.len();
    let on = flags.filter(|&enabled| enabled).count();
    format!("{on} of {total} enabled")
}

impl Modal {
    /// The entries before the Back row. Extension switches use the draft's
    /// name order for both display and activation.
    pub(super) fn info_entries(&self, page: Page) -> Vec<String> {
        match page {
            Page::Backend => Vec::new(),
            Page::Extensions => self
                .draft
                .extensions
                .iter()
                .map(|(name, &enabled)| checkbox(name, enabled))
                .collect(),
            Page::McpServers => self
                .overview
                .mcp_servers
                .iter()
                .map(|entry| {
                    let state = if entry.enabled { "enabled" } else { "disabled" };
                    match entry.transport {
                        Some(transport) => format!("{} ({transport}) {state}", entry.name),
                        None => format!("{} {state}", entry.name),
                    }
                })
                .collect(),
        }
    }

    pub(super) fn info_page(&self, page: Page) -> ListPage {
        let mut options = self.info_entries(page);
        options.push("Back to settings".into());
        let (title, context, note) = match page {
            Page::Backend => ("Inference backend", self.backend_details(), None),
            Page::McpServers => (
                "MCP servers",
                if self.overview.mcp_servers.is_empty() {
                    vec!["No MCP servers are configured.".into()]
                } else {
                    Vec::new()
                },
                Some("Change servers in [mcp.servers] (quip settings edit)."),
            ),
            Page::Extensions if self.draft.extensions.is_empty() => (
                "Extensions",
                vec!["No extensions are configured.".into()],
                Some("Change extensions in [extensions] (quip settings edit)."),
            ),
            Page::Extensions => (
                "Extensions",
                vec!["Global extensions. Saved changes apply on next use.".into()],
                Some("Project trust and launch restrictions still apply."),
            ),
        };
        ListPage {
            title: title.into(),
            context,
            options,
            note: note.map(Into::into),
        }
    }

    // A foreground server can supply an endpoint without changing the saved mode.
    fn journal_override(&self) -> Option<&str> {
        self.running_model()
            .filter(|_| self.overview.backend.mode == BackendMode::JournalOnly)
    }

    /// The mode, the model and where it runs, the configured window, the
    /// ceiling the daemon uses and why, and the fixed cost of a request.
    fn backend_details(&self) -> Vec<String> {
        let backend = &self.overview.backend;
        let mut lines = if let Some(running) = self.journal_override() {
            vec![
                format!("Saved mode: {}", backend.mode.label()),
                format!("Running model: {running}"),
            ]
        } else {
            let mut lines = vec![format!("Mode: {}", backend.mode.label())];
            if backend.mode == BackendMode::JournalOnly {
                lines.push("This mode records chats without running a model.".into());
            }
            lines
        };
        if let Some(model) = &backend.model {
            let name = self
                .models
                .iter()
                .find(|entry| entry.id == model)
                .map_or(model.as_str(), |entry| entry.name);
            lines.push(format!("Model: {name}"));
        }
        if let Some(endpoint) = &backend.endpoint {
            lines.push(format!("Endpoint: {endpoint}"));
        }
        if let Some(context) = backend.context_tokens {
            let output = backend.output_tokens.map_or_else(String::new, |output| {
                format!(", output {} tokens", grouped(output))
            });
            lines.push(format!(
                "Configured context: {} tokens{output}",
                grouped(context)
            ));
        }
        let profile = self.live.profile.as_ref();
        match (&self.live.ceiling, profile) {
            (Some((tokens, reason, hint)), _) => {
                let reason = if reason.is_empty() {
                    String::new()
                } else {
                    format!(" ({reason})")
                };
                lines.push(format!(
                    "Effective ceiling: {} tokens{reason}",
                    grouped(*tokens)
                ));
                if !hint.is_empty() {
                    lines.push(hint.clone());
                }
            }
            (None, Some(profile)) => lines.push(format!(
                "Effective ceiling: {} tokens",
                grouped(profile.context_tokens)
            )),
            (None, None) => {}
        }
        lines.extend(
            profile
                .and_then(|profile| profile.context_policy.as_ref())
                .and_then(context::fixed_line),
        );
        lines.push("Change the backend with quip setup.".into());
        lines
    }
}
