//! Client requests for one chat's MCP view and connections.

use super::{Control, Supervisor, protocol};
use crate::mcp::view;
use quip_types::*;

impl Supervisor {
    /// Handles per-chat MCP requests and returns any other control unchanged.
    pub(super) async fn mcp_control(&mut self, control: Control) -> Option<Control> {
        let ClientAction::Mcp(request) = &control.action else {
            return Some(control);
        };
        let journal = control
            .ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        // Unknown and deleted chats get the journal-only daemon's refusals.
        let chat = view::chat(journal, request.session_id, control.ephemeral.is_some()).await;
        let _ = control.reply.send(chat.and_then(|_| {
            Err(protocol(
                ErrorCode::InvalidRequest,
                "MCP controls are not available yet",
            ))
        }));
        None
    }
}
