//! Session-owned Lightpanda browser tools over MCP stdio.

mod rpc;

use super::{Cancellation, DisplayMode, OutputCapture, ToolContext, shell::OwnedProcess};
use crate::{ToolError, ToolResult};
use quip_types::ToolDefinition;
use rpc::StdioRpc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    future::Future,
    io,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::BufReader,
    process::{ChildStdin, ChildStdout},
    time::{Instant, sleep_until},
};

pub const LIGHTPANDA_TOOL_PREFIX: &str = "mcp__lightpanda__";
pub const LIGHTPANDA_TOOLS: &[&str] = &[
    "search",
    "goto",
    "markdown",
    "links",
    "tree",
    "extract",
    "evaluate",
    "click",
    "fill",
    "press",
    "scroll",
    "waitForSelector",
    "waitForState",
];

const PROTOCOL_VERSION: &str = "2024-11-05";
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const MAX_DISCOVERY_BYTES: usize = 128 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum BrowserError {
    #[error("Lightpanda requires an absolute executable path")]
    InvalidExecutable,
    #[error("unknown Lightpanda tool or invalid argument object")]
    InvalidCall,
    #[error("Lightpanda is disabled in global settings")]
    Disabled,
    #[error("Lightpanda request exceeds the 1 MiB limit")]
    RequestLimit,
    #[error("Lightpanda response exceeds its byte limit")]
    ResponseLimit,
    #[error("invalid Lightpanda MCP response: {0}")]
    Protocol(&'static str),
    #[error("Lightpanda reported JSON-RPC error {0}")]
    Remote(i64),
    #[error("Lightpanda request timed out")]
    Timeout,
    #[error("Lightpanda request was cancelled")]
    Cancelled,
    #[error("Lightpanda process or IO failed: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Output(#[from] ToolError),
}

/// A chat owns this handle across turns and client detach. The child starts
/// on first use and preserves in-memory browsing state until explicitly closed.
/// After a failed transport, cancellation, or idle close, the next call starts
/// a fresh browser. A failed call is never replayed.
pub struct LightpandaSession {
    executable: PathBuf,
    connection: Option<Connection>,
    last_activity: Instant,
    timeout: Duration,
}

impl LightpandaSession {
    /// Use a staged executable already verified by the installer.
    pub fn new(executable: &Path) -> Result<Self, BrowserError> {
        if !executable.is_absolute() {
            return Err(BrowserError::InvalidExecutable);
        }
        let executable = executable.canonicalize()?;
        let metadata = executable.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(BrowserError::InvalidExecutable);
        }
        Ok(Self {
            executable,
            connection: None,
            last_activity: Instant::now(),
            timeout: CALL_TIMEOUT,
        })
    }

    /// Query the allowed tool schemas. The installed browser supplies all
    /// schema fields, including descriptions and argument constraints.
    pub async fn definitions(
        &mut self,
        cancellation: &Cancellation,
    ) -> Result<&[ToolDefinition], BrowserError> {
        self.prepare(Instant::now() + self.timeout, cancellation)
            .await?;
        Ok(&self.connection.as_ref().expect("prepared").definitions)
    }

    pub async fn call(
        &mut self,
        name: &str,
        arguments: &Value,
        context: &ToolContext,
        cancellation: &Cancellation,
    ) -> Result<ToolResult, BrowserError> {
        self.call_if(name, arguments, context, cancellation, || true)
            .await
    }

    /// Check the caller's current policy after startup and just before MCP
    /// dispatch. A refusal never sends a tool request to the child.
    pub async fn call_if(
        &mut self,
        name: &str,
        arguments: &Value,
        context: &ToolContext,
        cancellation: &Cancellation,
        dispatch: impl FnOnce() -> bool,
    ) -> Result<ToolResult, BrowserError> {
        let Some(name) = name
            .strip_prefix(LIGHTPANDA_TOOL_PREFIX)
            .filter(|name| LIGHTPANDA_TOOLS.contains(name))
        else {
            return Err(BrowserError::InvalidCall);
        };
        if !arguments.is_object() {
            return Err(BrowserError::InvalidCall);
        }
        context.limits.validate()?;
        let deadline = Instant::now() + self.timeout;
        self.prepare(deadline, cancellation).await?;
        // A caller may drop this future before the response arrives. Owning
        // the connection here ensures that path also stops the child.
        let mut connection = self.connection.take().expect("prepared");
        let result: Result<CallResult, _> = within(
            deadline,
            cancellation,
            connection.rpc.request_if(
                "tools/call",
                CallParams { name, arguments },
                MAX_RESPONSE_BYTES,
                dispatch,
            ),
        )
        .await;
        self.last_activity = Instant::now();
        if matches!(
            result,
            Ok(_) | Err(BrowserError::Remote(_) | BrowserError::RequestLimit)
        ) {
            self.connection = Some(connection);
        }
        call_output(result?, context)
    }

    /// Close the browser if it has been unused for at least this interval.
    pub fn close_if_idle(&mut self, idle_after: Duration) -> bool {
        self.idle_for() >= idle_after && self.close()
    }

    /// Time since the session started or the most recent call returned.
    pub fn idle_for(&self) -> Duration {
        self.last_activity.elapsed()
    }

    /// Dispose of an open browser and its private temporary profile.
    pub fn close(&mut self) -> bool {
        self.connection.take().is_some()
    }

    async fn prepare(
        &mut self,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<(), BrowserError> {
        if cancellation.is_cancelled() {
            return Err(BrowserError::Cancelled);
        }
        if self.connection.is_none() {
            self.connection =
                Some(within(deadline, cancellation, Connection::start(&self.executable)).await?);
            self.last_activity = Instant::now();
        }
        Ok(())
    }
}

async fn within<T>(
    deadline: Instant,
    cancellation: &Cancellation,
    work: impl Future<Output = Result<T, BrowserError>>,
) -> Result<T, BrowserError> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(BrowserError::Cancelled),
        _ = sleep_until(deadline) => Err(BrowserError::Timeout),
        output = work => output,
    }
}

struct Connection {
    rpc: StdioRpc<ChildStdin, BufReader<ChildStdout>>,
    definitions: Vec<ToolDefinition>,
    _process: OwnedProcess,
    _profile: TempDir,
}

impl Connection {
    async fn start(executable: &Path) -> Result<Self, BrowserError> {
        let profile = tempfile::Builder::new()
            .prefix("quip-lightpanda-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let child = super::spawning::exclusive(|| {
            Command::new(executable)
                .args([
                    "mcp",
                    "--tools",
                    &LIGHTPANDA_TOOLS.join(","),
                    "--v8-max-heap-mb",
                    "512",
                    "--http-max-response-size",
                    "33554432",
                ])
                .current_dir(profile.path())
                .env_clear()
                .env("HOME", profile.path())
                .env("TMPDIR", profile.path())
                .env("LIGHTPANDA_DISABLE_TELEMETRY", "true")
                .env("LIGHTPANDA_DISABLE_CORE_DUMP", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
        })?;
        let mut process = OwnedProcess::new(child)?;
        let (stdin, stdout) = process.take_pipes()?;
        let mut rpc = StdioRpc::new(stdin, BufReader::new(stdout));
        let hello: InitializeResult = rpc
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "quip", "version": env!("CARGO_PKG_VERSION")}
                }),
                MAX_DISCOVERY_BYTES,
            )
            .await?;
        if hello.protocol_version != PROTOCOL_VERSION
            || hello.server_info.name != "lightpanda"
            || hello.capabilities.get("tools").is_none()
        {
            return Err(BrowserError::Protocol(
                "unexpected server identity or capabilities",
            ));
        }
        rpc.notify("notifications/initialized").await?;
        let tools: ListedTools = rpc
            .request("tools/list", json!({}), MAX_DISCOVERY_BYTES)
            .await?;
        Ok(Self {
            definitions: tools.definitions()?,
            rpc,
            _process: process,
            _profile: profile,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeResult {
    protocol_version: String,
    server_info: ServerInfo,
    capabilities: Value,
}

#[derive(Deserialize)]
struct ServerInfo {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedTools {
    tools: Vec<ListedTool>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedTool {
    name: String,
    description: String,
    input_schema: Value,
}

impl ListedTools {
    fn definitions(self) -> Result<Vec<ToolDefinition>, BrowserError> {
        if self.next_cursor.is_some() || self.tools.len() != LIGHTPANDA_TOOLS.len() {
            return Err(BrowserError::Protocol(
                "unexpected tool list length or cursor",
            ));
        }
        let mut seen = HashSet::new();
        for tool in &self.tools {
            if !LIGHTPANDA_TOOLS.contains(&tool.name.as_str())
                || !seen.insert(tool.name.as_str())
                || tool.input_schema.get("type").and_then(Value::as_str) != Some("object")
            {
                return Err(BrowserError::Protocol("unexpected tool name or schema"));
            }
        }
        Ok(self
            .tools
            .into_iter()
            .map(|tool| ToolDefinition {
                name: format!("{LIGHTPANDA_TOOL_PREFIX}{}", tool.name),
                description: tool.description,
                parameters: tool.input_schema,
            })
            .collect())
    }
}

#[derive(Serialize)]
struct CallParams<'a> {
    name: &'a str,
    arguments: &'a Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallResult {
    content: Vec<CallContent>,
    #[serde(default)]
    is_error: bool,
    #[serde(rename = "_meta", default)]
    metadata: Value,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum CallContent {
    Text {
        text: String,
    },
    #[serde(other)]
    Unsupported,
}

fn call_output(result: CallResult, context: &ToolContext) -> Result<ToolResult, BrowserError> {
    let mut output = OutputCapture::new(context, DisplayMode::Head)?;
    for (index, block) in result.content.into_iter().enumerate() {
        let CallContent::Text { text } = block else {
            return Err(BrowserError::Protocol("unsupported tool result content"));
        };
        if (index != 0 && !output.push(b"\n")?) || !output.push(text.as_bytes())? {
            break;
        }
    }
    let engine = result
        .metadata
        .get("io.lightpanda/searchEngine")
        .and_then(Value::as_str)
        .filter(|value| value.len() <= 64 && value.bytes().all(|byte| byte.is_ascii_graphic()));
    let metadata = engine.map_or_else(|| json!({}), |name| json!({"searchEngine": name}));
    Ok(output.finish(metadata, result.is_error)?)
}

#[cfg(test)]
mod tests;
