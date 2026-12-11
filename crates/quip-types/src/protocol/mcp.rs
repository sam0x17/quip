//! A chat's MCP servers as the `/mcp` manager shows them, and the controls it
//! sends. [`McpServerStatus`](super::McpServerStatus) stays the daemon-wide
//! summary behind `quip mcp status`.

use super::McpTransport;
use crate::SessionId;
use serde::{Deserialize, Serialize};

/// A view's serialized size limit. Tool descriptions are cut first, then
/// tools, which `tools_omitted` counts.
pub const MAX_MCP_VIEW_BYTES: usize = 2 * 1024 * 1024;
/// Tools listed for one server.
pub const MAX_MCP_VIEW_TOOLS: usize = 512;
/// A tool description is its first line, cut to this many bytes.
pub const MAX_MCP_TOOL_DESCRIPTION_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "name", rename_all = "snake_case")]
pub enum McpServerRef {
    /// A server under `[mcp.servers]` in settings.
    Configured(String),
    Lightpanda,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSessionRequest {
    pub session_id: SessionId,
    pub action: McpSessionAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum McpSessionAction {
    /// Read the view. `connect` starts attempts for enabled servers that have
    /// no session, no running attempt and no recorded failure. `keepalive`
    /// marks this chat's open sessions as used.
    View { connect: bool, keepalive: bool },
    /// Close and connect again now. A retried request whose
    /// `expected_attempt` is no longer current does nothing.
    Reconnect {
        server: McpServerRef,
        expected_attempt: Option<u64>,
    },
    /// Apply the saved enabled flag now: connect if enabled, close if disabled.
    Sync { server: McpServerRef },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum McpConnectionState {
    Disabled,
    /// Enabled, with no attempt in this chat yet.
    Starting,
    Connecting,
    Connected,
    /// The session closed or its transport is gone; the next use reconnects.
    Disconnected,
    Failed {
        error: String,
    },
    /// Quip only: a child chat, a restricted root, or Lightpanda not started.
    Unavailable {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerScope {
    Global,
    Project,
    GlobalWithProjectOverride,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolView {
    /// The server's own tool name, without Quip's prefix.
    pub name: String,
    /// First line, at most [`MAX_MCP_TOOL_DESCRIPTION_BYTES`].
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerView {
    pub server: McpServerRef,
    pub name: String,
    pub scope: McpServerScope,
    /// The settings file, or the project file that defines the server.
    pub source: String,
    pub override_source: Option<String>,
    /// `None` for Lightpanda.
    pub transport: Option<McpTransport>,
    /// The command line, or the URL without userinfo and with query values
    /// replaced by `…`.
    pub target: String,
    pub enabled: bool,
    pub state: McpConnectionState,
    /// Increases with each connect attempt in this chat.
    pub attempt: u64,
    /// From the last successful discovery, at most [`MAX_MCP_VIEW_TOOLS`].
    pub tools: Vec<McpToolView>,
    pub tools_omitted: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSessionView {
    pub session_id: SessionId,
    pub settings_path: String,
    /// `config: <error>` lines.
    pub notices: Vec<String>,
    /// Why every row is unavailable, or why there are none.
    pub restriction: Option<String>,
    pub servers: Vec<McpServerView>,
}
