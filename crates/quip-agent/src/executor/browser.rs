use super::{Arc, Executor, Future, NativeProjection, Pin, ToolContext, ToolError, ToolResult};
use quip_tools::{
    extension::TOOL_PREFIX as EXTENSION_TOOL_PREFIX,
    native::{Cancellation, browser::LIGHTPANDA_TOOL_PREFIX},
};
use quip_types::{
    AgentPermissions, SessionId, SystemPatch, ToolDefinition, ToolFamily, ToolFilter,
};
use serde_json::Value;

pub type ExternalToolFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(super) const MCP_TOOL_PREFIX: &str = "mcp__";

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

    /// What the servers whose tools the last [`ExternalTools::definitions`]
    /// returned said about using them, as server name and text in name
    /// order. Only servers the user configured give any; the executor puts
    /// them in the system prompt's MCP instructions section. The default
    /// has none.
    fn instructions(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

pub(super) fn is_browser_tool(name: &str) -> bool {
    name.starts_with(LIGHTPANDA_TOOL_PREFIX)
}

pub(super) fn is_mcp_tool(name: &str) -> bool {
    name.starts_with(MCP_TOOL_PREFIX) && !is_browser_tool(name)
}

pub(super) fn is_extension_tool(name: &str) -> bool {
    name.starts_with(EXTENSION_TOOL_PREFIX)
}

pub(super) fn is_external_tool(name: &str) -> bool {
    is_browser_tool(name) || is_mcp_tool(name) || is_extension_tool(name)
}

/// The prefix [`Executor::external_families`] gives an external tool's
/// family.
fn family(name: &str) -> Option<&'static str> {
    if is_browser_tool(name) {
        Some(LIGHTPANDA_TOOL_PREFIX)
    } else if is_mcp_tool(name) {
        Some(MCP_TOOL_PREFIX)
    } else if is_extension_tool(name) {
        Some(EXTENSION_TOOL_PREFIX)
    } else {
        None
    }
}

impl Executor {
    /// This chat's external tool adapters, each with a name prefix that
    /// [`Executor::tool_permitted`] checks for its whole family, and the
    /// family a tool selection names.
    fn external_families(
        &self,
    ) -> impl Iterator<Item = (&Arc<dyn ExternalTools>, &'static str, ToolFamily)> {
        [
            (&self.browser, LIGHTPANDA_TOOL_PREFIX, ToolFamily::Browser),
            (&self.mcp, MCP_TOOL_PREFIX, ToolFamily::Mcp),
            (
                &self.extensions,
                EXTENSION_TOOL_PREFIX,
                ToolFamily::Extension,
            ),
        ]
        .into_iter()
        .filter_map(|(tools, prefix, family)| tools.as_ref().map(|tools| (tools, prefix, family)))
    }

    /// Whether `permissions` allow a family and `filter` may select some of
    /// its tools, so its tools are worth discovering.
    fn family_enabled(
        &self,
        (prefix, family): (&str, ToolFamily),
        permissions: Option<AgentPermissions>,
        filter: &ToolFilter,
    ) -> bool {
        self.tool_permitted(prefix, permissions) && filter.may_enable_family(family)
    }

    /// The revision of each external family, in [`Executor::external_families`]
    /// order, read before its tools are discovered.
    pub(super) fn external_revisions(&self) -> Vec<Option<u64>> {
        self.external_families()
            .map(|(tools, _, _)| tools.revision())
            .collect()
    }

    /// Whether the external tools `latest` and the session's current tool
    /// selection allow may include some not discovered under `previous`,
    /// when the families had the revisions `seen`: a family with tools is
    /// newly permitted or selected, or an enabled family that still has
    /// tools changed its revision. Discovering them can start the family's
    /// processes. A family switched off has nothing to discover;
    /// [`Executor::switched_off_patch`] removes its tools. A selection that
    /// cannot be read counts as a change, so the loop top reads it again and
    /// stops the run there.
    pub(super) async fn external_tools_changed(
        &self,
        session: SessionId,
        (previous, previous_filter): (Option<AgentPermissions>, &ToolFilter),
        latest: Option<AgentPermissions>,
        seen: &[Option<u64>],
    ) -> bool {
        if self.external_families().next().is_none() {
            return false;
        }
        let Ok(filter) = self.current_tool_filter(session).await else {
            return true;
        };
        self.external_families()
            .zip(seen)
            .any(|((tools, prefix, family), seen)| {
                if !self.family_enabled((prefix, family), latest, &filter) {
                    return false;
                }
                let revision = tools.revision();
                revision.is_some()
                    && (revision != *seen
                        || !self.family_enabled((prefix, family), previous, previous_filter))
            })
    }

    /// Removes the tools of each family `latest` allows that has none now,
    /// such as Lightpanda or the only MCP server or extension switched off
    /// while the request waited. It reads settings and starts nothing, so it
    /// may run under a permit. A family `latest` does not allow is left to
    /// the permission re-check.
    pub(super) fn switched_off_patch(
        &self,
        projection: &NativeProjection,
        latest: Option<AgentPermissions>,
    ) -> Option<SystemPatch> {
        let existing = &projection.system.tools;
        let off: Vec<_> = self
            .external_families()
            .filter(|(tools, prefix, _)| {
                self.tool_permitted(prefix, latest)
                    && existing
                        .iter()
                        .any(|tool| family(&tool.name) == Some(*prefix))
                    && tools.revision().is_none()
            })
            .map(|(_, prefix, _)| prefix)
            .collect();
        let tools_removed: Vec<_> = existing
            .iter()
            .filter(|tool| family(&tool.name).is_some_and(|prefix| off.contains(&prefix)))
            .map(|tool| tool.name.clone())
            .collect();
        let mut patch = SystemPatch {
            tools_removed,
            ..SystemPatch::default()
        };
        if off.contains(&MCP_TOOL_PREFIX) {
            self.remove_mcp_instructions(projection, &mut patch);
        }
        (patch != SystemPatch::default()).then_some(patch)
    }

    /// Discovers the tools of each family `permissions` allow and `filter`
    /// may select, keeping those both enable, and patches the context's
    /// external tools to match. A family neither can enable is not asked, so
    /// its servers or processes do not start.
    pub(super) async fn external_tools_patch(
        &self,
        projection: &NativeProjection,
        cancellation: &Cancellation,
        permissions: Option<AgentPermissions>,
        filter: &ToolFilter,
    ) -> Option<SystemPatch> {
        let mut definitions = Vec::new();
        for (tools, prefix, family) in self.external_families() {
            if self.family_enabled((prefix, family), permissions, filter) {
                definitions.extend(
                    tools
                        .definitions(cancellation)
                        .await
                        .into_iter()
                        .filter(|tool| self.tool_enabled(&tool.name, permissions, filter)),
                );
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
        let mut patch = SystemPatch {
            tools_removed,
            tools_added,
            ..SystemPatch::default()
        };
        // The servers that just offered tools give their instructions with
        // them; a chat without any keeps its prompt as it was.
        self.mcp_instructions_patch(projection, &mut patch, permissions);
        (patch != SystemPatch::default()).then_some(patch)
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
