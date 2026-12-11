//! Client requests for one chat's MCP view and connections. Each answer is
//! the chat's view after the request, built without waiting for a server.

use super::{Control, Supervisor};
use crate::{
    ephemeral::EphemeralChat,
    mcp::{Access, view},
};
use quip_types::*;
use std::sync::Arc;

impl Supervisor {
    /// Handles per-chat MCP requests and returns any other control unchanged.
    pub(super) async fn mcp_control(&mut self, control: Control) -> Option<Control> {
        let Control {
            action,
            reply,
            ephemeral,
            _activity,
            caller,
        } = control;
        let ClientAction::Mcp(request) = action else {
            return Some(Control {
                action,
                reply,
                ephemeral,
                _activity,
                caller,
            });
        };
        let McpSessionRequest { session_id, action } = *request;
        let result = self.mcp_session(session_id, &action, ephemeral).await;
        let _ = reply.send(result.map(|view| ServerResult::McpSession(Box::new(view))));
        None
    }

    async fn mcp_session(
        &mut self,
        session_id: SessionId,
        action: &McpSessionAction,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> Result<McpSessionView, ProtocolError> {
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        // Unknown and deleted chats get the journal-only daemon's refusals.
        let session = view::chat(journal, session_id, ephemeral.is_some()).await?;
        let access = self.mcp_access(session, ephemeral);
        Ok(self
            .mcp
            .control(session_id, action, &access, self.browsers.as_mut()))
    }

    /// Only unrestricted root chats use MCP servers. Agent permissions are
    /// read live, so widening them shows the servers at the next view.
    fn mcp_access(&self, session: Session, ephemeral: Option<Arc<EphemeralChat>>) -> Access {
        if session.parent_id.is_some() {
            return Access::Restricted(view::CHILD.into());
        }
        if self.coordination.settings().permissions != AgentPermissions::FULL {
            return Access::Restricted(view::RESTRICTED.into());
        }
        match self.prepare_scoped_execution(session, ephemeral) {
            Ok(prepared) => Access::Full {
                ephemeral: prepared.ephemeral.is_some(),
                environment: prepared.tool_context.environment,
            },
            Err(error) => Access::Restricted(format!(
                "MCP servers are unavailable in this chat: {}",
                error.message
            )),
        }
    }
}
