//! Per-chat MCP views for the `/mcp` manager.

use crate::{
    RuntimePaths,
    execution::{protocol, store_error},
    journal::JournalHandle,
};
use quip_types::{ErrorCode, McpSessionView, ProtocolError, ServerResult, Session, SessionId};

/// Why a daemon started without an inference endpoint lists no servers.
pub(crate) const NO_ENDPOINT: &str =
    "This daemon has no inference endpoint, so it runs no MCP servers.";

/// The global settings file as views name it.
pub(crate) fn settings_path(paths: &RuntimePaths) -> String {
    paths.config.join("settings.toml").display().to_string()
}

/// Loads the chat a request names from the journal that holds it: the bound
/// ephemeral chat's own journal, or the persistent one. An unknown chat is
/// `NotFound`, and a deleted one is refused with the text binding it shows,
/// so no daemon lists or connects servers for it until it is restored.
pub(crate) async fn chat(
    journal: &JournalHandle,
    session_id: SessionId,
    ephemeral: bool,
) -> Result<Session, ProtocolError> {
    let session = journal
        .call(move |store| store.get_session(session_id))
        .await
        .map_err(store_error)?;
    if session.archived {
        return Err(protocol(
            ErrorCode::NotFound,
            // An ephemeral chat cannot be restored.
            if ephemeral {
                "This chat was deleted.".to_owned()
            } else {
                format!(
                    "This chat was deleted. Restore it with quip session unarchive {}.",
                    session.id
                )
            },
        ));
    }
    Ok(session)
}

/// A journal-only daemon has no executor, so no chat has MCP connections.
/// Unknown and deleted chats are still refused, as by a daemon that runs
/// servers.
pub(crate) async fn journal_only(
    journal: &JournalHandle,
    ephemeral: bool,
    paths: &RuntimePaths,
    session_id: SessionId,
) -> Result<ServerResult, ProtocolError> {
    chat(journal, session_id, ephemeral).await?;
    Ok(ServerResult::McpSession(Box::new(McpSessionView {
        session_id,
        settings_path: settings_path(paths),
        notices: Vec::new(),
        restriction: Some(NO_ENDPOINT.into()),
        servers: Vec::new(),
    })))
}
