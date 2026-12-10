use super::{Arc, Executor, Future, NativeProjection, Pin, ToolContext, ToolError, ToolResult};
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

    /// What [`ExternalTools::definitions`] would return now, read from
    /// settings without discovery: `None` when it would return no tools,
    /// otherwise a digest that changes when the tools may change, such as when
    /// a server is enabled or edited. A request that waited for its inference
    /// permit gives the permit up and discovers again when this changed. The
    /// default always has tools and never changes.
    fn revision(&self) -> Option<u64> {
        Some(0)
    }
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
    /// This chat's external tool adapters, each with a name prefix that
    /// [`Executor::tool_permitted`] checks for its whole family.
    fn external_families(&self) -> impl Iterator<Item = (&Arc<dyn ExternalTools>, &'static str)> {
        [
            (&self.browser, LIGHTPANDA_TOOL_PREFIX),
            (&self.mcp, "mcp__"),
            (&self.extensions, EXTENSION_TOOL_PREFIX),
        ]
        .into_iter()
        .filter_map(|(tools, prefix)| tools.as_ref().map(|tools| (tools, prefix)))
    }

    /// The revision of each external family, in [`Executor::external_families`]
    /// order, read before its tools are discovered.
    pub(super) fn external_revisions(&self) -> Vec<Option<u64>> {
        self.external_families()
            .map(|(tools, _)| tools.revision())
            .collect()
    }

    /// Whether the external tools `latest` allows may differ from those
    /// discovered under `previous`, when the families had the revisions
    /// `seen`: a family with tools is newly permitted, or a permitted family's
    /// revision changed. Discovering them can start the family's processes.
    pub(super) fn external_tools_changed(
        &self,
        previous: Option<AgentPermissions>,
        latest: Option<AgentPermissions>,
        seen: &[Option<u64>],
    ) -> bool {
        self.external_families()
            .zip(seen)
            .any(|((tools, prefix), seen)| {
                if !self.tool_permitted(prefix, latest) {
                    return false;
                }
                let revision = tools.revision();
                if self.tool_permitted(prefix, previous) {
                    revision != *seen
                } else {
                    revision.is_some()
                }
            })
    }

    pub(super) async fn external_tools_patch(
        &self,
        projection: &NativeProjection,
        cancellation: &Cancellation,
        permissions: Option<AgentPermissions>,
    ) -> Option<SystemPatch> {
        let mut definitions = Vec::new();
        for (tools, prefix) in self.external_families() {
            if self.tool_permitted(prefix, permissions) {
                definitions.extend(tools.definitions(cancellation).await);
            }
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
