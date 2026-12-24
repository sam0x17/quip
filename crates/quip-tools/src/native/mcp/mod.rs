//! User-configured MCP tool sessions over stdio and Streamable HTTP.

mod connection;
mod output;

use super::{
    CONFIG_DIR_VARIABLE, Cancellation, MCP_CHAT_SCOPE, MCP_SCOPE_VARIABLE, SESSION_ID_VARIABLE,
    STATE_DIR_VARIABLE, ToolContext,
    launch_check::{LaunchCheckError, LaunchFile},
};
use crate::{ToolError, ToolResult};
use connection::{Connection, ServerTarget, map_service_error};
use quip_types::ToolDefinition;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock as McpContent,
    PaginatedRequestParams, Tool,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    future::Future,
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::time::{Instant, sleep_until};

/// The `clientInfo.name` Quip sends in every MCP `initialize`, with its
/// package version as `clientInfo.version`. Servers may rely on it to tell
/// Quip from other hosts, so it does not change.
pub const CLIENT_NAME: &str = "quip";

/// The most bytes of a server's `initialize` instructions a session keeps.
/// Longer instructions are cut at a character boundary and end with
/// [`INSTRUCTIONS_CUT`].
pub const MAX_INSTRUCTIONS_BYTES: usize = 16 * 1024;
/// The line that ends instructions cut at [`MAX_INSTRUCTIONS_BYTES`].
pub const INSTRUCTIONS_CUT: &str = "[Instructions cut at 16 KiB.]";

const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_ARGUMENT_BYTES: usize = 512 * 1024;
const MAX_CONTROL_TEXT_BYTES: usize = 64 * 1024;
const MAX_DISCOVERY_BYTES: usize = 128 * 1024;
const MAX_PAGES: usize = 16;
const MAX_TOOLS: usize = 256;
const MAX_PROVIDER_NAME_BYTES: usize = 64;

/// Runtime-supplied endpoint for an explicitly enabled server. Environment and
/// credential values are kept out of Debug output and settings serialization.
#[derive(Clone, PartialEq, Eq)]
pub enum McpEndpoint {
    Stdio {
        executable: PathBuf,
        args: Vec<OsString>,
        cwd: PathBuf,
        environment: Vec<(OsString, OsString)>,
        /// Files checked with [`launch_check::verify`](super::launch_check::verify)
        /// before each spawn: empty, or `executable` followed by files the
        /// arguments name, each as the argument joined to `cwd`. A mismatch
        /// refuses the spawn.
        verify: Vec<LaunchFile>,
    },
    Http {
        url: String,
        bearer_token: Option<String>,
    },
}

/// The variables that name the chat and the daemon to a stdio MCP server,
/// which Quip always sets from the chat's own snapshot.
const IDENTITY_VARIABLES: [&str; 3] =
    [SESSION_ID_VARIABLE, STATE_DIR_VARIABLE, CONFIG_DIR_VARIABLE];

/// Sets the variables Quip owns in a stdio MCP server's `environment`, over
/// whatever the server inherits or configures. `QUIP_SESSION_ID`,
/// `QUIP_HOME` and `QUIP_CONFIG_HOME` take their values from `chat`, the
/// chat's environment snapshot as its turns stamp it, and
/// [`MCP_SCOPE_VARIABLE`] is set to [`MCP_CHAT_SCOPE`] only when the
/// connection serves that one chat (`chat_scoped`). Any other value of the
/// four is removed first, so neither a captured environment, an
/// `inherit_environment` list that leaves them out, nor a configured `env`
/// can drop or forge them. A variable `chat` lacks stays unset.
pub fn set_identity_environment(
    environment: &mut Vec<(OsString, OsString)>,
    chat: &[(OsString, OsString)],
    chat_scoped: bool,
) {
    environment.retain(|(key, _)| {
        key != MCP_SCOPE_VARIABLE && !IDENTITY_VARIABLES.iter().any(|name| key == name)
    });
    for name in IDENTITY_VARIABLES {
        if let Some((_, value)) = chat.iter().rev().find(|(key, _)| key == name) {
            environment.push((name.into(), value.clone()));
        }
    }
    if chat_scoped {
        environment.push((MCP_SCOPE_VARIABLE.into(), MCP_CHAT_SCOPE.into()));
    }
}

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("invalid MCP configuration: {0}")]
    Configuration(&'static str),
    #[error("MCP server is disabled")]
    Disabled,
    #[error("unknown MCP tool or invalid argument object")]
    InvalidCall,
    #[error("MCP tool capabilities changed since discovery")]
    StaleDiscovery,
    #[error("MCP request exceeds its byte limit")]
    RequestLimit,
    #[error("MCP response exceeds its byte or item limit")]
    ResponseLimit,
    #[error("invalid MCP response: {0}")]
    Protocol(&'static str),
    #[error("MCP server rejected its credentials or permissions")]
    Authentication,
    #[error("MCP server returned HTTP {0}")]
    Http(u16),
    #[error("MCP stdio process could not start ({0})")]
    Spawn(io::ErrorKind),
    #[error("MCP stdio process was not started: {0}")]
    LaunchCheck(#[from] LaunchCheckError),
    #[error("MCP session expired")]
    Expired,
    #[error("MCP connection ended")]
    Disconnected,
    #[error("MCP request timed out")]
    Timeout,
    #[error("MCP request was cancelled")]
    Cancelled,
    #[error("MCP server returned JSON-RPC error {0}")]
    Remote(i64),
    #[error("MCP tool effect requires reconciliation: {0}")]
    Uncertain(Box<McpError>),
    #[error(transparent)]
    Output(#[from] ToolError),
}

impl McpError {
    /// Whether the tool request may have changed state before failing.
    pub fn effect_uncertain(&self) -> bool {
        matches!(self, Self::Uncertain(_))
    }
}

/// One configured server connection owned by a chat. Discovery and calls
/// connect lazily. Neither transport retries a tool call after a lost response.
pub struct McpSession {
    prefix: String,
    target: ServerTarget,
    connection: Option<Connection>,
    tools: BTreeMap<String, String>,
    /// What the connected server's `initialize` said about using it, cut
    /// to [`MAX_INSTRUCTIONS_BYTES`].
    instructions: Option<String>,
    timeout: Duration,
}

impl McpSession {
    /// Checks a server name as [`McpSession::new`] does: 1 to 32 ASCII
    /// letters, digits, `_` or `-`, without `__` or a trailing `_`, and not
    /// Lightpanda's reserved name in any case.
    pub fn check_name(server: &str) -> Result<(), McpError> {
        if server.is_empty()
            || server.len() > 32
            || !server.bytes().all(valid_provider_character)
            || server.contains("__")
            || server.ends_with('_')
            || server.eq_ignore_ascii_case("lightpanda")
        {
            return Err(McpError::Configuration("invalid or reserved server name"));
        }
        Ok(())
    }

    pub fn new(server: String, endpoint: McpEndpoint) -> Result<Self, McpError> {
        Self::check_name(&server)?;
        Ok(Self {
            prefix: format!("mcp__{server}__"),
            target: ServerTarget::new(endpoint)?,
            connection: None,
            tools: BTreeMap::new(),
            instructions: None,
            timeout: CALL_TIMEOUT,
        })
    }

    pub fn tool_prefix(&self) -> &str {
        &self.prefix
    }

    pub fn is_connected(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(Connection::is_connected)
    }

    pub fn needs_discovery(&self) -> bool {
        !self.is_connected()
            || self
                .connection
                .as_ref()
                .is_some_and(Connection::list_changed)
    }

    /// The tools the last successful discovery offered, as each tool's name
    /// for the model (prefixed, or shortened with a hash when the tool's name
    /// is too long or contains a dot) and the name the server gave it, in
    /// model-name order. Empty before discovery, after a failed one, and
    /// after `close`.
    pub fn offered_tools(&self) -> impl Iterator<Item = (&str, &str)> {
        self.tools
            .iter()
            .map(|(prefixed, raw)| (prefixed.as_str(), raw.as_str()))
    }

    /// The instructions the connected server's `initialize` gave, if any,
    /// at most [`MAX_INSTRUCTIONS_BYTES`] and [`INSTRUCTIONS_CUT`]. `None`
    /// before a connection and after `close`.
    pub fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    pub fn close(&mut self) -> bool {
        self.tools.clear();
        self.instructions = None;
        self.connection.take().is_some()
    }

    pub async fn definitions(
        &mut self,
        cancellation: &Cancellation,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        let deadline = Instant::now() + self.timeout;
        self.discover(deadline, cancellation).await
    }

    /// Recheck current policy before connection startup and before queueing the
    /// request. The runtime remains responsible for journaling the tool claim.
    pub async fn call_if(
        &mut self,
        name: &str,
        arguments: &Value,
        context: &ToolContext,
        cancellation: &Cancellation,
        dispatch: impl Fn() -> bool,
    ) -> Result<ToolResult, McpError> {
        let result = self
            .call(name, arguments, context, cancellation, dispatch, true)
            .await?;
        output::convert(result, context).map_err(|error| McpError::Uncertain(Box::new(error)))
    }

    /// Dispatch only from a currently connected and unchanged discovery session.
    pub async fn call_advertised_if(
        &mut self,
        name: &str,
        arguments: &Value,
        context: &ToolContext,
        cancellation: &Cancellation,
        dispatch: impl Fn() -> bool,
    ) -> Result<ToolResult, McpError> {
        let result = self
            .call(name, arguments, context, cancellation, dispatch, false)
            .await?;
        output::convert(result, context).map_err(|error| McpError::Uncertain(Box::new(error)))
    }

    /// Read the first text block of a bounded, text-only control reply
    /// on the existing advertised connection. Discard any trailing reminders.
    /// Bypass output capture entirely so an invalid reply cannot create
    /// artifacts. The caller must validate the text before exposing any fields.
    pub async fn call_advertised_text_if(
        &mut self,
        name: &str,
        arguments: &Value,
        context: &ToolContext,
        cancellation: &Cancellation,
        dispatch: impl Fn() -> bool,
    ) -> Result<String, McpError> {
        let result = self
            .call(name, arguments, context, cancellation, dispatch, false)
            .await?;
        control_text(result, context).map_err(|error| McpError::Uncertain(Box::new(error)))
    }

    async fn call(
        &mut self,
        name: &str,
        arguments: &Value,
        context: &ToolContext,
        cancellation: &Cancellation,
        dispatch: impl Fn() -> bool,
        allow_rediscovery: bool,
    ) -> Result<CallToolResult, McpError> {
        if !dispatch() {
            return Err(McpError::Disabled);
        }
        if cancellation.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let arguments = arguments
            .as_object()
            .filter(|_| name.starts_with(&self.prefix))
            .ok_or(McpError::InvalidCall)?;
        serialized_size(arguments, MAX_ARGUMENT_BYTES).ok_or(McpError::RequestLimit)?;
        context.limits.validate()?;

        let deadline = Instant::now() + self.timeout.min(context.limits.max_execution_time);
        if self.needs_discovery() {
            if !allow_rediscovery {
                return Err(McpError::StaleDiscovery);
            }
            self.discover(deadline, cancellation).await?;
        }
        let raw_name = self.tools.get(name).cloned().ok_or(McpError::InvalidCall)?;
        let request = CallToolRequestParams::new(raw_name).with_arguments(arguments.clone());
        if !dispatch() {
            return Err(McpError::Disabled);
        }
        if cancellation.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(McpError::Timeout);
        }
        if !allow_rediscovery && self.needs_discovery() {
            return Err(McpError::StaleDiscovery);
        }

        let connection = self
            .connection
            .as_ref()
            .expect("discovery connected to the server");
        let result = within(deadline, cancellation, async {
            let response = connection
                .client
                .peer()
                .call_tool_once(request)
                .await
                .map_err(map_service_error)?;
            match response {
                CallToolResponse::Complete(result) => Ok(result),
                CallToolResponse::InputRequired(_) => Err(McpError::Protocol(
                    "server requested another tool input round",
                )),
                CallToolResponse::Task(_) => Err(McpError::Protocol(
                    "server returned an asynchronous tool task",
                )),
                _ => Err(McpError::Protocol("unsupported tool response")),
            }
        })
        .await;
        match result {
            Ok(result) => Ok(result),
            Err(error) => {
                if matches!(
                    error,
                    McpError::Expired | McpError::Disconnected | McpError::Authentication
                ) {
                    self.close();
                }
                // JSON-RPC method/parameter rejections and authentication refusals
                // report that the tool request was rejected before execution.
                Err(match error {
                    McpError::Remote(-32601 | -32602) | McpError::Authentication => error,
                    _ => McpError::Uncertain(Box::new(error)),
                })
            }
        }
    }

    async fn discover(
        &mut self,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        if !self.is_connected() {
            self.close();
            let connection = within(deadline, cancellation, self.target.connect()).await?;
            self.instructions = connection
                .client
                .peer_info()
                .and_then(|info| info.instructions.clone())
                .filter(|text| !text.trim().is_empty())
                .map(|text| cut_instructions(&text));
            self.connection = Some(connection);
        }
        let connection = self.connection.as_ref().expect("connected");
        connection.clear_list_change();
        self.tools.clear();
        let result = within(deadline, cancellation, list_tools(connection, &self.prefix)).await;
        match result {
            Ok((tools, definitions)) => {
                self.tools = tools;
                Ok(definitions)
            }
            Err(error) => {
                self.close();
                Err(error)
            }
        }
    }
}

fn control_text(result: CallToolResult, context: &ToolContext) -> Result<String, McpError> {
    const INVALID: &str = "expected a successful plain text reply";
    if result.is_error == Some(true) || result.meta.is_some() || result.structured_content.is_some()
    {
        return Err(McpError::Protocol(INVALID));
    }
    if result.content.len() > 64 {
        return Err(McpError::ResponseLimit);
    }
    // Gent may append Inbox reminders as separate blocks. Only the first
    // block carries the reply. Charge all blocks against the same limits.
    let mut first = None;
    let mut bytes = MAX_CONTROL_TEXT_BYTES.min(context.limits.max_inline_bytes);
    let mut lines = context.limits.max_inline_lines;
    for item in result.content {
        let McpContent::Text(block) = item else {
            return Err(McpError::Protocol(INVALID));
        };
        if block.meta.is_some() || block.annotations.is_some() {
            return Err(McpError::Protocol(INVALID));
        }
        bytes = bytes
            .checked_sub(block.text.len())
            .ok_or(McpError::ResponseLimit)?;
        lines = lines
            .checked_sub(block.text.lines().count())
            .ok_or(McpError::ResponseLimit)?;
        first.get_or_insert(block.text);
    }
    first.ok_or(McpError::Protocol(INVALID))
}

type DiscoveredTools = (BTreeMap<String, String>, Vec<ToolDefinition>);

async fn list_tools(connection: &Connection, prefix: &str) -> Result<DiscoveredTools, McpError> {
    if connection
        .client
        .peer_info()
        .is_none_or(|info| info.capabilities.tools.is_none())
    {
        return Err(McpError::Protocol(
            "server did not advertise a tool capability",
        ));
    }
    let mut tools = BTreeMap::new();
    let mut definitions = Vec::new();
    let mut seen_cursors = HashSet::new();
    let mut cursor = None;
    let mut remaining = MAX_DISCOVERY_BYTES;
    for _ in 0..MAX_PAGES {
        let page = connection
            .client
            .list_tools(Some(PaginatedRequestParams::default().with_cursor(cursor)))
            .await
            .map_err(map_service_error)?;
        if tools.len() + page.tools.len() > MAX_TOOLS {
            return Err(McpError::ResponseLimit);
        }
        for tool in page.tools {
            let (raw, definition) = definition(prefix, tool)?;
            let bytes = serialized_size(&definition, remaining).ok_or(McpError::ResponseLimit)?;
            remaining -= bytes;
            if tools.insert(definition.name.clone(), raw).is_some() {
                return Err(McpError::Protocol("duplicate or colliding tool name"));
            }
            definitions.push(definition);
        }
        match page.next_cursor {
            None => return Ok((tools, definitions)),
            Some(next)
                if next.len() <= 4096 && !next.is_empty() && seen_cursors.insert(next.clone()) =>
            {
                cursor = Some(next);
            }
            Some(_) => return Err(McpError::Protocol("invalid tool list cursor")),
        }
    }
    Err(McpError::ResponseLimit)
}

fn definition(prefix: &str, tool: Tool) -> Result<(String, ToolDefinition), McpError> {
    let raw = tool.name.into_owned();
    if !matches!(raw.len(), 1..=128)
        || !raw
            .bytes()
            .all(|byte| valid_provider_character(byte) || byte == b'.')
        || tool.input_schema.get("type").and_then(Value::as_str) != Some("object")
    {
        return Err(McpError::Protocol("invalid tool name or input schema"));
    }
    let name = if prefix.len() + raw.len() <= MAX_PROVIDER_NAME_BYTES
        && raw.bytes().all(valid_provider_character)
    {
        format!("{prefix}{raw}")
    } else {
        let hash = Sha256::digest(raw.as_bytes());
        let digest = u64::from_be_bytes(hash[..8].try_into().expect("eight digest bytes"));
        let stem_size = MAX_PROVIDER_NAME_BYTES - prefix.len() - 17;
        let stem = raw[..raw.len().min(stem_size)].replace('.', "_");
        format!("{prefix}{stem}_{digest:016x}")
    };
    let definition = ToolDefinition {
        name,
        description: tool
            .description
            .map_or_else(|| raw.clone(), |value| value.into_owned()),
        parameters: Value::Object((*tool.input_schema).clone()),
    };
    Ok((raw, definition))
}

/// `text` within [`MAX_INSTRUCTIONS_BYTES`]: whole, or cut at a character
/// boundary and followed by [`INSTRUCTIONS_CUT`] on its own line.
fn cut_instructions(text: &str) -> String {
    if text.len() <= MAX_INSTRUCTIONS_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_INSTRUCTIONS_BYTES - INSTRUCTIONS_CUT.len() - 1;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n{INSTRUCTIONS_CUT}", &text[..end])
}

fn valid_provider_character(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"_-".contains(&byte)
}

async fn within<T>(
    deadline: Instant,
    cancellation: &Cancellation,
    work: impl Future<Output = Result<T, McpError>>,
) -> Result<T, McpError> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(McpError::Cancelled),
        _ = sleep_until(deadline) => Err(McpError::Timeout),
        result = work => result,
    }
}

fn serialized_size(value: &impl Serialize, limit: usize) -> Option<usize> {
    struct Budget(usize);
    impl Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| io::Error::other("JSON budget exceeded"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut budget = Budget(limit);
    serde_json::to_writer(&mut budget, value).ok()?;
    Some(limit - budget.0)
}

#[cfg(test)]
mod tests;
