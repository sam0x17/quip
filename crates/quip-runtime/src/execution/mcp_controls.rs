//! Client requests for one chat's MCP view and connections.

use super::{Control, Supervisor, protocol};
use quip_types::*;

impl Supervisor {
    /// Handles per-chat MCP requests and returns any other control unchanged.
    pub(super) fn mcp_control(&mut self, control: Control) -> Option<Control> {
        if !matches!(control.action, ClientAction::Mcp(_)) {
            return Some(control);
        }
        let _ = control.reply.send(Err(protocol(
            ErrorCode::InvalidRequest,
            "MCP controls are not available yet",
        )));
        None
    }
}
