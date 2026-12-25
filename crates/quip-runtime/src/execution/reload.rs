//! The daemon's half of `/reload`. The supervisor restarts the chat's MCP
//! connections without waiting for a server, and the connection task then
//! reads the chat's inventory on a resource worker, so a slow skill tree
//! holds up neither the supervisor nor the chat's other connections.

use super::{Control, Supervisor, protocol};
use crate::{
    Result, RuntimeError,
    ephemeral::EphemeralChat,
    journal::JournalHandle,
    lifecycle::Admission,
    mcp::{ChatReload, view},
    resources::SessionResources,
};
use quip_types::*;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

/// Why a reload left a chat's MCP connections open.
const TURN_RUNNING: &str = "MCP servers were not restarted because a turn is running. Run /reload again after it finishes.";

impl Supervisor {
    /// Restarts a root chat's MCP connections for `/reload`, unless a turn
    /// holds them. Unknown and deleted chats are refused as the chat's MCP
    /// view refuses them. The inventory is left empty for the connection
    /// task to fill.
    pub(super) async fn reload_resources(
        &mut self,
        session_id: SessionId,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        let session = view::chat(journal, session_id, ephemeral.is_some()).await?;
        // Only root chats run MCP servers.
        let mcp = if session.parent_id.is_some() {
            McpReload::Unavailable
        } else {
            match self
                .mcp
                .reload_chat(ephemeral.as_ref().map_or(session_id, |chat| chat.lifetime))
            {
                ChatReload::Restarted => McpReload::Restarted,
                ChatReload::TurnRunning => McpReload::NotRestarted {
                    reason: TURN_RUNNING.into(),
                },
            }
        };
        Ok(ServerResult::ResourcesReloaded(Box::new(ResourceReload {
            inventory: ResourceInventory::default(),
            mcp,
            settings: None,
        })))
    }
}

/// Answers `ReloadSessionResources` on a client connection: the supervisor,
/// if the daemon has one, restarts the chat's MCP connections, and then the
/// chat's inventory is read. A daemon without inference runs no MCP servers,
/// so it only reads the inventory. Both refuse the request once the daemon
/// stops admitting work.
pub(crate) async fn reload(
    control: Option<&mpsc::Sender<Control>>,
    admission: &Admission,
    resources: &SessionResources,
    journal: &JournalHandle,
    bound: Option<&Arc<EphemeralChat>>,
    session_id: SessionId,
) -> Result<std::result::Result<ServerResult, ProtocolError>> {
    let mcp = match control {
        Some(control) => restart(control, bound, session_id).await?,
        None if !admission.is_open() => Err(protocol(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED)),
        None => view::chat(journal, session_id, bound.is_some())
            .await
            .map(|_| McpReload::Unavailable),
    };
    Ok(match mcp {
        Ok(mcp) => resources.reload(journal, bound, session_id, mcp).await,
        Err(error) => Err(error),
    })
}

/// Sends the restart to the supervisor, which refuses it while the daemon
/// stops, and returns what it did.
async fn restart(
    control: &mpsc::Sender<Control>,
    bound: Option<&Arc<EphemeralChat>>,
    session_id: SessionId,
) -> Result<std::result::Result<McpReload, ProtocolError>> {
    let (reply, response) = oneshot::channel();
    let sent = control.try_send(Control {
        review_start: None,
        action: ClientAction::ReloadSessionResources { session_id },
        launch: Arc::default(),
        reply,
        ephemeral: bound.cloned(),
        _activity: None,
        first: None,
        mcp_review: None,
        gent_submission: None,
        caller: crate::perf_trace::daemon::Caller::current(),
    });
    if let Err(error) = sent {
        return Ok(Err(protocol(
            ErrorCode::Busy,
            match error {
                mpsc::error::TrySendError::Full(_) => "execution queue is full; retry shortly",
                mpsc::error::TrySendError::Closed(_) => "daemon is shutting down",
            },
        )));
    }
    Ok(
        match response.await.map_err(|_| RuntimeError::WorkerStopped)? {
            Ok(ServerResult::ResourcesReloaded(reload)) => Ok(reload.mcp),
            Ok(_) => Err(protocol(
                ErrorCode::Internal,
                "the supervisor answered a reload with another result",
            )),
            Err(error) => Err(error),
        },
    )
}

#[cfg(test)]
mod tests;
