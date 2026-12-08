use super::{Executor, Future, NativeProjection, Pin, ToolContext, ToolError, ToolResult};
use quip_tools::native::{Cancellation, browser::LIGHTPANDA_TOOL_PREFIX};
use quip_types::{SystemPatch, ToolDefinition};
use serde_json::Value;

pub type BrowserFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Daemon-owned browser tools and the current dispatch policy for one chat.
pub trait BrowserTools: Send + Sync {
    fn definitions<'a>(
        &'a self,
        cancellation: &'a Cancellation,
    ) -> BrowserFuture<'a, Vec<ToolDefinition>>;

    /// Return an error result for a known refusal before dispatch. Return
    /// `ToolError::Uncertain` when an admitted operation lost its response.
    fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: &'a Value,
        context: &'a ToolContext,
        cancellation: &'a Cancellation,
    ) -> BrowserFuture<'a, Result<ToolResult, ToolError>>;
}

pub(super) fn is_browser_tool(name: &str) -> bool {
    name.starts_with(LIGHTPANDA_TOOL_PREFIX)
}

impl Executor {
    pub(super) async fn browser_tools_patch(
        &self,
        projection: &NativeProjection,
        cancellation: &Cancellation,
    ) -> Option<SystemPatch> {
        let definitions = match self
            .browser
            .as_ref()
            .filter(|_| self.tool_permitted(LIGHTPANDA_TOOL_PREFIX))
        {
            Some(browser) => browser.definitions(cancellation).await,
            None => Vec::new(),
        };
        let existing = &projection.system.tools;
        let tools_removed: Vec<_> = existing
            .iter()
            .filter(|tool| {
                is_browser_tool(&tool.name)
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

    pub(super) async fn browser_call(
        &self,
        name: &str,
        arguments: &Value,
        context: &ToolContext,
        cancellation: &Cancellation,
    ) -> Result<ToolResult, ToolError> {
        if let Some(browser) = &self.browser {
            return browser.call(name, arguments, context, cancellation).await;
        }
        let mut refusal = ToolResult::text("Lightpanda is unavailable for this chat.");
        refusal.is_error = true;
        Ok(refusal)
    }
}
