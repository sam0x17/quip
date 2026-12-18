//! The project part of a chat's MCP manager. A review can show the
//! connection and tools a turn obtained, but cannot create either.

use super::{Chat, McpServers, ProjectKey, ServerSettings, same_endpoint, view};
use crate::trust::{McpReview, ProjectLaunch};
use quip_tools::native::mcp::{McpEndpoint, McpSession};
use quip_types::{
    MAX_MCP_VIEW_TOOLS, McpConnectionState, McpServerRef, McpServerScope, McpServerView,
    McpSessionAction, McpToolView, McpTransport, ProjectResourceKind, ResourceTrustState,
    SessionId,
};
use std::time::Instant;

/// A stale global action must not start a shadowed server. A stale project
/// action must not reach the global fallback after a revocation, either.
pub(super) fn read_only(action: &McpSessionAction, projects: &[McpServerView]) -> bool {
    match action {
        McpSessionAction::Reconnect {
            server: McpServerRef::Configured(name),
            ..
        }
        | McpSessionAction::Sync {
            server: McpServerRef::Configured(name),
        } => name.starts_with("mcp/") || projects.iter().any(|row| &row.name == name),
        _ => false,
    }
}

impl McpServers {
    /// Remove only admitted names from the global view and connection
    /// targets. A pending definition leaves its global namesake effective.
    pub(super) fn project_rows(
        &self,
        session: SessionId,
        review: Option<&McpReview>,
        action: &McpSessionAction,
        unavailable: Option<&str>,
        globals: &mut ServerSettings,
        notices: &mut Vec<String>,
    ) -> Vec<McpServerView> {
        let (Some(trust), Some(review)) = (&self.trust, review) else {
            return Vec::new();
        };
        let evaluation = trust.evaluate_scan(&review.context, &review.scan);
        let chat = self.chats().get(&session).cloned();
        let keepalive = matches!(
            action,
            McpSessionAction::View {
                keepalive: true,
                ..
            }
        )
        .then(|| self.clock.now());
        let mut rows = Vec::new();
        for entry in evaluation.entries {
            let info = entry.info;
            let transport = match info.kind {
                ProjectResourceKind::McpStdio => McpTransport::Stdio,
                ProjectResourceKind::McpHttp => McpTransport::StreamableHttp,
                ProjectResourceKind::Extension | ProjectResourceKind::Hook => continue,
            };
            if info.name == "gent" && review.context.ephemeral.is_some() {
                continue;
            }
            if McpSession::check_name(&info.name).is_err() {
                notices.push(format!(
                    "{}: invalid MCP server name. See /trust.",
                    info.source
                ));
                continue;
            }
            let reason = match info.state {
                ResourceTrustState::Invalid { .. } => "Invalid project server. See /trust.",
                ResourceTrustState::Changed { .. } => "Project server changed. Review with /trust.",
                _ => "Project server ignored until trusted. See /trust.",
            };
            let shadow = globals.contains_key(&info.name);
            if shadow && !info.admitted {
                notices.push(format!(
                    "{}: {reason} Using the global definition.",
                    info.name
                ));
                continue;
            }
            let resolved = review
                .scan
                .entry(&info.id)
                .and_then(|found| found.resolved());
            let endpoint = resolved.and_then(|found| match &found.launch {
                ProjectLaunch::Mcp(endpoint) => Some(endpoint),
                ProjectLaunch::Extension(_) => None,
            });
            // Arguments and expanded environment variables can hold secrets.
            // The trust scanner already removed URL userinfo and query values.
            let target = match endpoint {
                Some(McpEndpoint::Stdio { executable, .. }) => {
                    crate::trust::display_text(&executable.to_string_lossy(), view::MAX_TEXT_BYTES)
                }
                Some(McpEndpoint::Http { .. }) => info.summary,
                None => info.source.clone(),
            };
            let (state, mut tools) =
                if let Some(reason) = unavailable.or((!info.admitted).then_some(reason)) {
                    (
                        McpConnectionState::Unavailable {
                            reason: reason.into(),
                        },
                        Vec::new(),
                    )
                } else if let (Some(chat), Some(endpoint), Some(entry_digest)) =
                    (chat.as_ref(), endpoint, entry.entry_digest)
                {
                    let key = ProjectKey {
                        root: evaluation.root.clone(),
                        id: info.id.clone(),
                        entry_digest,
                    };
                    chat.project_state(&info.name, &key, endpoint, keepalive)
                } else {
                    (McpConnectionState::Starting, Vec::new())
                };
            let omitted = tools.len().saturating_sub(MAX_MCP_VIEW_TOOLS);
            tools.truncate(MAX_MCP_VIEW_TOOLS);
            let (scope, source, override_source) = if shadow {
                globals.remove(&info.name);
                (
                    McpServerScope::GlobalWithProjectOverride,
                    self.settings_path.clone(),
                    Some(info.source),
                )
            } else {
                (McpServerScope::Project, info.source, None)
            };
            rows.push(McpServerView {
                // The resource id is mcp/<name>. A slash cannot occur in a
                // global key, even for a client unaware of project controls.
                server: McpServerRef::Configured(info.id),
                name: info.name,
                scope,
                source,
                override_source,
                transport: Some(transport),
                target,
                enabled: info.admitted,
                state,
                attempt: 0,
                tools,
                tools_omitted: u32::try_from(omitted).unwrap_or(u32::MAX),
            });
        }
        rows
    }
}

impl Chat {
    /// Observe an existing slot without waiting for a call, creating a
    /// session or reusing the health of a previous definition.
    fn project_state(
        &self,
        name: &str,
        key: &ProjectKey,
        endpoint: &McpEndpoint,
        keepalive: Option<Instant>,
    ) -> (McpConnectionState, Vec<McpToolView>) {
        let slot = self.existing_project_slot(name);
        let mut health = self.project_health.lock().expect("MCP health lock");
        let status = health.get_mut(name).filter(|status| &status.config == key);
        let failed = status
            .as_ref()
            .is_some_and(|status| status.failure.is_some());
        let known = status.as_ref().map(|status| status.connected);
        if let (Some(status), Some(now)) = (status, keepalive) {
            status.observed = now;
        }
        let connected = match &slot {
            None => known.map(|_| false),
            Some(slot) => match slot.open.try_lock() {
                Ok(mut open) => match open
                    .as_mut()
                    .filter(|live| &live.config == key && same_endpoint(&live.endpoint, endpoint))
                {
                    Some(live) => {
                        if let Some(now) = keepalive {
                            live.last_used = now;
                        }
                        Some(live.session.is_connected())
                    }
                    None => known.map(|_| false),
                },
                // A busy turn holds the slot. Its cached tools are valid
                // only if the turn scanned the same endpoint.
                Err(_) => known.filter(|_| {
                    self.scanned()
                        .is_some_and(|scan| scan.matches(key, endpoint))
                }),
            },
        };
        let state = view::derive_state(&view::Observed {
            enabled: true,
            connected,
            // A project's transport diagnostics may contain credentials.
            failure: failed.then_some("Project MCP server discovery failed."),
            ..Default::default()
        });
        let tools = match (&state, slot) {
            (McpConnectionState::Connected, Some(slot)) => slot.shared().tools.clone(),
            _ => Vec::new(),
        };
        (state, tools)
    }
}
