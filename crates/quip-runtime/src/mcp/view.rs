//! Per-chat MCP views for the `/mcp` manager.

use crate::{RuntimePaths, execution::store_error, journal::JournalHandle};
use quip_types::{McpSessionView, ProtocolError, ServerResult, SessionId};

/// Why a daemon started without an inference endpoint lists no servers.
pub(crate) const NO_ENDPOINT: &str =
    "This daemon has no inference endpoint, so it runs no MCP servers.";

/// The global settings file as views name it.
pub(crate) fn settings_path(paths: &RuntimePaths) -> String {
    paths.config.join("settings.toml").display().to_string()
}

/// A journal-only daemon has no executor, so no chat has MCP connections.
/// Unknown chats are still refused, as by a daemon that runs servers.
pub(crate) async fn journal_only(
    journal: &JournalHandle,
    paths: &RuntimePaths,
    session_id: SessionId,
) -> Result<ServerResult, ProtocolError> {
    journal
        .call(move |store| store.get_session(session_id))
        .await
        .map_err(store_error)?;
    Ok(ServerResult::McpSession(Box::new(McpSessionView {
        session_id,
        settings_path: settings_path(paths),
        notices: Vec::new(),
        restriction: Some(NO_ENDPOINT.into()),
        servers: Vec::new(),
    })))
}
