use super::{Executor, Future, NativeProjection, Pin, ToolContext, ToolError, ToolResult};
use quip_tools::{
    extension::TOOL_PREFIX as EXTENSION_TOOL_PREFIX,
    native::{Cancellation, browser::LIGHTPANDA_TOOL_PREFIX},
};
use quip_types::{AgentPermissions, SystemPatch, ToolDefinition};
use serde_json::Value;

pub type ExternalToolFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Daemon-owned external tools and their current dispatch policy for one chat.
pub trait ExternalTools: Send + Sync {
    fn definitions<'a>(
        &'a self,
        cancellation: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Vec<ToolDefinition>>;

    /// Return an error result for a known refusal before dispatch. Return
    /// `ToolError::Uncertain` when an admitted operation lost its response.
    fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: &'a Value,
        context: &'a ToolContext,
        cancellation: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Result<ToolResult, ToolError>>;
}

pub(super) fn is_browser_tool(name: &str) -> bool {
    name.starts_with(LIGHTPANDA_TOOL_PREFIX)
}

pub(super) fn is_mcp_tool(name: &str) -> bool {
    name.starts_with("mcp__") && !is_browser_tool(name)
}

pub(super) fn is_extension_tool(name: &str) -> bool {
    name.starts_with(EXTENSION_TOOL_PREFIX)
}

pub(super) fn is_external_tool(name: &str) -> bool {
    is_browser_tool(name) || is_mcp_tool(name) || is_extension_tool(name)
}

impl Executor {
    pub(super) async fn external_tools_patch(
        &self,
        projection: &NativeProjection,
        cancellation: &Cancellation,
        permissions: Option<AgentPermissions>,
    ) -> Option<SystemPatch> {
        let mut definitions = Vec::new();
        if let Some(browser) = &self.browser
            && self.tool_permitted(LIGHTPANDA_TOOL_PREFIX, permissions)
        {
            definitions.extend(browser.definitions(cancellation).await);
        }
        if let Some(mcp) = &self.mcp
            && self.tool_permitted("mcp__", permissions)
        {
            definitions.extend(mcp.definitions(cancellation).await);
        }
        if let Some(extensions) = &self.extensions
            && self.tool_permitted(EXTENSION_TOOL_PREFIX, permissions)
        {
            definitions.extend(extensions.definitions(cancellation).await);
        }
        let existing = &projection.system.tools;
        let tools_removed: Vec<_> = existing
            .iter()
            .filter(|tool| {
                is_external_tool(&tool.name)
                    && !definitions.iter().any(|current| current.name == tool.name)
            })
            .map(|tool| tool.name.clone())
            .collect();
        let tools_added: Vec<_> = definitions
            .into_iter()
            .filter(|tool| !existing.contains(tool))
            .collect();
        if tools_removed.is_empty() && tools_added.is_empty() {
            return None;
        }
        Some(SystemPatch {
            tools_removed,
            tools_added,
            ..SystemPatch::default()
        })
    }

    pub(super) async fn external_tool_call(
        &self,
        name: &str,
        arguments: &Value,
        context: &ToolContext,
        cancellation: &Cancellation,
    ) -> Result<ToolResult, ToolError> {
        let (tools, unavailable) = if is_browser_tool(name) {
            (&self.browser, "Lightpanda is unavailable for this chat.")
        } else if is_extension_tool(name) {
            (
                &self.extensions,
                "Extension tools are unavailable for this chat.",
            )
        } else {
            (&self.mcp, "MCP tools are unavailable for this chat.")
        };
        if let Some(tools) = tools {
            return tools.call(name, arguments, context, cancellation).await;
        }
        let mut refusal = ToolResult::text(unavailable);
        refusal.is_error = true;
        Ok(refusal)
    }
}
