//! Versioned stdio protocol and SDK for native Quip extensions.
//!
//! An extension is an ordinary executable. The Quip daemon starts one
//! long-lived process per chat and extension the first time that chat needs
//! it, then keeps it for later tool calls and commands. The daemon shuts the
//! process down when the chat stays idle, when the extension's settings change,
//! or when the daemon stops. A later use starts a fresh process, so extension
//! state is a cache, not durable storage.
//!
//! The process runs in the chat's working directory with a cleared environment
//! plus the chat's captured environment snapshot. Its standard error is
//! discarded. There is no stable Rust dynamic-library ABI; the process boundary
//! and this message set are the compatibility contract.
//!
//! # Wire format
//!
//! Each message is one line of UTF-8 JSON terminated by `\n`, at most
//! [`MAX_FRAME_BYTES`] including the newline. The host writes [`Request`]s to
//! the extension's standard input and reads [`Response`]s from its standard
//! output. Writing anything else to standard output is a protocol violation.
//!
//! 1. The host sends [`Request::Hello`] with its protocol range and the
//!    [`Capability`] values it offers.
//! 2. The extension answers [`Response::Hello`] with the protocol it selected
//!    and the subset of capabilities it uses.
//! 3. The host sends [`Request::Describe`]; the extension answers
//!    [`Response::Manifest`]. Tools, commands, and panels require the
//!    matching negotiated capability.
//! 4. The host sends one [`Request::InvokeTool`] or [`Request::RunCommand`] at a
//!    time and waits for the response with the same [`RequestId`]. With the
//!    `cancellation` capability, the host may send [`Request::Cancel`] while a
//!    request is outstanding; the extension still answers the original request.
//! 5. [`Request::Shutdown`] or end of input asks the extension to exit.
//!
//! Tool output is plain text for the model. Command output is plain text for
//! the user and may include one [`PanelOutput`] for a panel the manifest
//! declares. Hosts sanitize text at render time; the protocol accepts any
//! bounded UTF-8, including newlines and tabs.
//!
//! Most extensions implement [`Extension`] and call [`serve`]. Hosts and tests
//! can use [`write_request`] and [`read_response`] directly.

mod codec;
mod serve;

#[cfg(feature = "native")]
pub(crate) use codec::finish_frame;
pub use codec::{
    decode_request, decode_response, encode_request, encode_response, read_frame, read_request,
    read_response, write_request, write_response,
};
pub use serve::{
    CancellationFlag, CommandCall, CommandOutput, Extension, ExtensionError, ToolCall, ToolOutput,
    serve, serve_io,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// The only protocol revision this SDK speaks.
pub const PROTOCOL_VERSION: u32 = 1;
/// One JSON message, including its terminating newline.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Tool and command output text.
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// Serialized tool arguments.
pub const MAX_ARGUMENT_BYTES: usize = 256 * 1024;
/// Raw command arguments after the command name.
pub const MAX_COMMAND_ARGUMENT_BYTES: usize = 16 * 1024;
/// Tool, command, and panel names.
pub const MAX_NAME_BYTES: usize = 48;
/// Configured extension names, which also appear in tool names.
pub const MAX_EXTENSION_NAME_BYTES: usize = 32;
/// Descriptions, titles, hints, versions, and error messages.
pub const MAX_TEXT_BYTES: usize = 4096;
/// Serialized JSON schema for one tool's parameters.
pub const MAX_SCHEMA_BYTES: usize = 64 * 1024;
/// Each of tools, commands, and panels.
pub const MAX_MANIFEST_ITEMS: usize = 64;
pub const MAX_PANEL_LINES: usize = 200;
pub const MAX_PANEL_LINE_BYTES: usize = 1024;
/// Model-visible extension tools are named `ext__<extension>__<tool>`.
pub const TOOL_PREFIX: &str = "ext__";
/// Function names accepted by OpenAI-compatible providers.
pub const MAX_TOOL_NAME_BYTES: usize = 64;

/// Correlates one response with its request. The host chooses unique values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestId(pub u64);

/// Optional protocol features. Unknown values from newer peers are ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Model-callable tools.
    Tools,
    /// User-invoked slash commands.
    Commands,
    /// Declarative panels returned by commands.
    Panels,
    /// `cancel` messages for an outstanding request.
    Cancellation,
    #[serde(other)]
    Unknown,
}

impl Capability {
    /// Every capability this SDK and the Quip host implement.
    pub const ALL: [Capability; 4] = [
        Capability::Tools,
        Capability::Commands,
        Capability::Panels,
        Capability::Cancellation,
    ];
}

/// Name and version of a host or extension, for diagnostics only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub name: String,
    pub version: String,
}

/// Host-to-extension messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello {
        min_protocol: u32,
        max_protocol: u32,
        host: Identity,
        capabilities: Vec<Capability>,
    },
    Describe {
        id: RequestId,
    },
    InvokeTool {
        id: RequestId,
        tool: String,
        arguments: Map<String, Value>,
    },
    RunCommand {
        id: RequestId,
        command: String,
        #[serde(default)]
        arguments: String,
    },
    Cancel {
        id: RequestId,
    },
    Shutdown,
}

/// Extension-to-host messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello {
        protocol: u32,
        extension: Identity,
        capabilities: Vec<Capability>,
    },
    Manifest {
        id: RequestId,
        manifest: Manifest,
    },
    ToolResult {
        id: RequestId,
        output: String,
        #[serde(default)]
        is_error: bool,
    },
    CommandResult {
        id: RequestId,
        #[serde(default)]
        output: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        panel: Option<PanelOutput>,
    },
    Error {
        id: RequestId,
        code: ErrorCode,
        message: String,
    },
}

/// Why an extension could not produce a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArguments,
    UnknownTool,
    UnknownCommand,
    /// The request stopped after a `cancel` message. Effects may be partial.
    Cancelled,
    Failed,
    #[serde(other)]
    Other,
}

/// Everything an extension offers. Hosts advertise only these entries.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<CommandSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panels: Vec<PanelSpec>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// A JSON schema object describing the tool's arguments.
    pub parameters: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelSpec {
    pub name: String,
    pub title: String,
}

/// Plain text lines for a declared panel. Hosts render them without markup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelOutput {
    pub panel: String,
    pub lines: Vec<String>,
}

/// Typed protocol failures. A host treats every variant as fatal to the
/// connection: after a malformed or oversized frame the stream cannot be
/// resynchronized.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("extension stream I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("extension frame exceeds {MAX_FRAME_BYTES} bytes")]
    FrameTooLarge,
    #[error("extension stream ended inside a frame")]
    Truncated,
    #[error("malformed extension message: {0}")]
    Malformed(String),
    #[error("invalid extension message: {0}")]
    Invalid(String),
    #[error(
        "extension protocol {offered} is outside the supported range {min}..={max}; update the extension or Quip"
    )]
    UnsupportedVersion { offered: u32, min: u32, max: u32 },
    #[error("unexpected extension message: {0}")]
    Unexpected(&'static str),
}

pub type Result<T> = std::result::Result<T, ProtocolError>;

fn invalid(message: impl Into<String>) -> ProtocolError {
    ProtocolError::Invalid(message.into())
}

impl Manifest {
    /// Capabilities needed to advertise every entry.
    pub fn required_capabilities(&self) -> BTreeSet<Capability> {
        let mut required = BTreeSet::new();
        if !self.tools.is_empty() {
            required.insert(Capability::Tools);
        }
        if !self.commands.is_empty() {
            required.insert(Capability::Commands);
        }
        if !self.panels.is_empty() {
            required.insert(Capability::Panels);
        }
        required
    }

    /// Drops entries that need a capability the host did not grant.
    pub fn restricted_to(mut self, granted: &BTreeSet<Capability>) -> Self {
        if !granted.contains(&Capability::Tools) {
            self.tools.clear();
        }
        if !granted.contains(&Capability::Commands) {
            self.commands.clear();
        }
        if !granted.contains(&Capability::Panels) {
            self.panels.clear();
        }
        self
    }

    /// Checks names, limits, and uniqueness, and that every entry is covered by
    /// a negotiated capability.
    pub fn validate(&self, negotiated: &BTreeSet<Capability>) -> Result<()> {
        if !self.required_capabilities().is_subset(negotiated) {
            return Err(invalid(
                "manifest uses a capability that was not negotiated",
            ));
        }
        if self.tools.len() > MAX_MANIFEST_ITEMS
            || self.commands.len() > MAX_MANIFEST_ITEMS
            || self.panels.len() > MAX_MANIFEST_ITEMS
        {
            return Err(invalid("manifest declares too many entries"));
        }
        let mut names = BTreeSet::new();
        for tool in &self.tools {
            validate_tool_name(&tool.name)?;
            if !names.insert(tool.name.as_str()) {
                return Err(invalid(format!("duplicate tool {}", tool.name)));
            }
            validate_text(&tool.description, MAX_TEXT_BYTES, "tool description")?;
            if !tool.parameters.is_object()
                || serialized_len(&tool.parameters).is_none_or(|len| len > MAX_SCHEMA_BYTES)
            {
                return Err(invalid(format!(
                    "tool {} parameters must be a bounded JSON schema object",
                    tool.name
                )));
            }
        }
        names.clear();
        for command in &self.commands {
            validate_command_name(&command.name)?;
            if !names.insert(command.name.as_str()) {
                return Err(invalid(format!("duplicate command {}", command.name)));
            }
            validate_text(&command.description, MAX_TEXT_BYTES, "command description")?;
            if let Some(hint) = &command.argument_hint {
                validate_text(hint, MAX_TEXT_BYTES, "command argument hint")?;
            }
        }
        names.clear();
        for panel in &self.panels {
            validate_panel_name(&panel.name)?;
            if !names.insert(panel.name.as_str()) {
                return Err(invalid(format!("duplicate panel {}", panel.name)));
            }
            validate_text(&panel.title, MAX_TEXT_BYTES, "panel title")?;
        }
        Ok(())
    }

    pub fn tool(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.iter().find(|tool| tool.name == name)
    }

    pub fn command(&self, name: &str) -> Option<&CommandSpec> {
        self.commands.iter().find(|command| command.name == name)
    }

    pub fn panel(&self, name: &str) -> Option<&PanelSpec> {
        self.panels.iter().find(|panel| panel.name == name)
    }
}

impl PanelOutput {
    pub fn new(
        panel: impl Into<String>,
        lines: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            panel: panel.into(),
            lines: lines.into_iter().map(Into::into).collect(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        validate_panel_name(&self.panel)?;
        if self.lines.len() > MAX_PANEL_LINES {
            return Err(invalid("panel has too many lines"));
        }
        for line in &self.lines {
            if line.len() > MAX_PANEL_LINE_BYTES || line.contains(['\n', '\r']) {
                return Err(invalid(
                    "panel lines must be bounded and contain no line breaks",
                ));
            }
        }
        Ok(())
    }
}

impl Request {
    pub fn id(&self) -> Option<RequestId> {
        match self {
            Self::Describe { id }
            | Self::InvokeTool { id, .. }
            | Self::RunCommand { id, .. }
            | Self::Cancel { id } => Some(*id),
            Self::Hello { .. } | Self::Shutdown => None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Hello {
                min_protocol,
                max_protocol,
                host,
                capabilities,
            } => {
                if min_protocol > max_protocol || *min_protocol == 0 {
                    return Err(invalid("hello has an empty protocol range"));
                }
                validate_identity(host)?;
                if capabilities.len() > 64 {
                    return Err(invalid("hello lists too many capabilities"));
                }
            }
            Self::InvokeTool {
                tool, arguments, ..
            } => {
                validate_tool_name(tool)?;
                let arguments = Value::Object(arguments.clone());
                if serialized_len(&arguments).is_none_or(|len| len > MAX_ARGUMENT_BYTES) {
                    return Err(invalid("tool arguments exceed their limit"));
                }
            }
            Self::RunCommand {
                command, arguments, ..
            } => {
                validate_command_name(command)?;
                if arguments.len() > MAX_COMMAND_ARGUMENT_BYTES {
                    return Err(invalid("command arguments exceed their limit"));
                }
            }
            Self::Describe { .. } | Self::Cancel { .. } | Self::Shutdown => {}
        }
        Ok(())
    }
}

impl Response {
    pub fn id(&self) -> Option<RequestId> {
        match self {
            Self::Manifest { id, .. }
            | Self::ToolResult { id, .. }
            | Self::CommandResult { id, .. }
            | Self::Error { id, .. } => Some(*id),
            Self::Hello { .. } => None,
        }
    }

    /// Structural limits only. The host separately checks the negotiated
    /// capabilities and that panels were declared in the manifest.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Hello {
                extension,
                capabilities,
                ..
            } => {
                validate_identity(extension)?;
                if capabilities.len() > 64 {
                    return Err(invalid("hello lists too many capabilities"));
                }
            }
            Self::Manifest { manifest, .. } => {
                // Capability coverage depends on the handshake.
                manifest.validate(&Capability::ALL.into_iter().collect())?;
            }
            Self::ToolResult { output, .. } => {
                if output.len() > MAX_OUTPUT_BYTES {
                    return Err(invalid("tool output exceeds its limit"));
                }
            }
            Self::CommandResult { output, panel, .. } => {
                if output.len() > MAX_OUTPUT_BYTES {
                    return Err(invalid("command output exceeds its limit"));
                }
                if let Some(panel) = panel {
                    panel.validate()?;
                }
            }
            Self::Error { message, .. } => {
                validate_text(message, MAX_TEXT_BYTES, "error message")?;
            }
        }
        Ok(())
    }
}

/// Configured names are lowercase ASCII letters, digits, and interior hyphens,
/// so the `ext__<extension>__<tool>` form has one unambiguous split.
pub fn validate_extension_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_EXTENSION_NAME_BYTES
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    {
        return Err(invalid(
            "extension names use 1 to 32 lowercase letters, digits, or hyphens and start with a letter or digit",
        ));
    }
    Ok(())
}

/// Tool names use ASCII letters, digits, `_`, and `-`.
pub fn validate_tool_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(invalid(format!(
            "tool names use 1 to {MAX_NAME_BYTES} ASCII letters, digits, underscores, or hyphens"
        )));
    }
    Ok(())
}

/// Command names are typed after `/`, so they use lowercase ASCII letters,
/// digits, `_`, and `-`, starting with a letter or digit.
pub fn validate_command_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_NAME_BYTES
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
    {
        return Err(invalid(format!(
            "command names use 1 to {MAX_NAME_BYTES} lowercase letters, digits, underscores, or hyphens"
        )));
    }
    Ok(())
}

pub fn validate_panel_name(name: &str) -> Result<()> {
    validate_command_name(name).map_err(|_| {
        invalid(format!(
            "panel names use 1 to {MAX_NAME_BYTES} lowercase letters, digits, underscores, or hyphens"
        ))
    })
}

/// The model-visible name for an extension tool, checked against provider limits.
pub fn qualified_tool_name(extension: &str, tool: &str) -> Result<String> {
    validate_extension_name(extension)?;
    validate_tool_name(tool)?;
    let name = format!("{TOOL_PREFIX}{extension}__{tool}");
    if name.len() > MAX_TOOL_NAME_BYTES {
        return Err(invalid(format!(
            "tool name {name} exceeds {MAX_TOOL_NAME_BYTES} bytes"
        )));
    }
    Ok(name)
}

/// Splits `ext__<extension>__<tool>` into its parts.
pub fn split_tool_name(name: &str) -> Option<(&str, &str)> {
    let (extension, tool) = name.strip_prefix(TOOL_PREFIX)?.split_once("__")?;
    (validate_extension_name(extension).is_ok() && validate_tool_name(tool).is_ok())
        .then_some((extension, tool))
}

fn validate_identity(identity: &Identity) -> Result<()> {
    if identity.name.is_empty() {
        return Err(invalid("identity name is empty"));
    }
    validate_text(&identity.name, MAX_TEXT_BYTES, "identity name")?;
    validate_text(&identity.version, MAX_TEXT_BYTES, "identity version")
}

fn validate_text(text: &str, max: usize, label: &str) -> Result<()> {
    if text.len() > max || text.contains('\0') {
        return Err(invalid(format!(
            "{label} exceeds {max} bytes or contains NUL"
        )));
    }
    Ok(())
}

fn serialized_len(value: &Value) -> Option<usize> {
    serde_json::to_vec(value).ok().map(|bytes| bytes.len())
}

#[cfg(test)]
mod tests;
