//! A chat's tool selection: the tool flags it and its ancestors saved, under
//! the global `[tools]` settings.
//!
//! The selection is read again before each model request and each tool
//! dispatch, so a change applies at the next check. It caps the tools the
//! agent permissions allow; it never widens them.

use super::{Executor, ExecutorError, LoadedContext};
use quip_store::StoreError;
use quip_types::{AgentPermissions, SessionId, ToolFilter, ToolFlags};

/// What a model request's tools are computed for: the agent permissions and
/// the tool selection.
pub(super) type Scope = (Option<AgentPermissions>, ToolFilter);

impl Executor {
    /// The saved tool flags of `session` and of each of its ancestors, the
    /// session first. An ancestry the journal cannot walk, deeper than it
    /// allows or with a missing chat, or a saved selection it cannot
    /// decode, is an invariant error that blocks the run with its reason:
    /// reading again would fail the same way, for this chat and for every
    /// chat below the one at fault. Any other error is the journal's.
    pub(super) async fn tool_flag_chain(
        &self,
        session: SessionId,
    ) -> Result<Vec<Option<ToolFlags>>, ExecutorError> {
        self.journal
            .tool_flag_chain(session)
            .await
            .map_err(|error| match error {
                StoreError::Corrupt(_)
                | StoreError::NotFound { .. }
                | StoreError::Serialization(_) => ExecutorError::Invariant(format!(
                    "cannot read this chat's tool selection: {error}"
                )),
                error => ExecutorError::Journal(error),
            })
    }

    /// The selection of `chain` under the `[tools]` settings sampled now.
    pub(super) fn tool_filter(&self, chain: &[Option<ToolFlags>]) -> ToolFilter {
        let settings = self
            .tool_settings
            .as_ref()
            .map(|current| current())
            .unwrap_or_default();
        ToolFilter::resolve(&settings, chain)
    }

    /// The selection of `session` as its flags and the settings are now.
    pub(super) async fn current_tool_filter(
        &self,
        session: SessionId,
    ) -> Result<ToolFilter, ExecutorError> {
        Ok(self.tool_filter(&self.tool_flag_chain(session).await?))
    }

    /// Whether the chat may offer `name`: `permissions` allow it and
    /// `filter` selects it.
    pub(super) fn tool_enabled(
        &self,
        name: &str,
        permissions: Option<AgentPermissions>,
        filter: &ToolFilter,
    ) -> bool {
        self.tool_permitted(name, permissions) && filter.enables(name)
    }

    /// Whether the original permissions, tool filter and image policy
    /// still apply, and no external family with tools in the request's
    /// context was switched off while it was prepared or counted. A
    /// selection that cannot be read is a change; the next check reads it
    /// again and stops the run there.
    pub(super) async fn still_prepared(
        &self,
        loaded: &LoadedContext,
        permissions: Option<AgentPermissions>,
        filter: &ToolFilter,
        block_images: bool,
    ) -> bool {
        // Sample live policies after the journal read, which can wait.
        self.current_tool_filter(loaded.branch.session_id)
            .await
            .is_ok_and(|latest| latest == *filter)
            && self.current_permissions() == Ok(permissions)
            && !self.secret_catalog_changed(&loaded.projection, permissions, filter)
            && self
                .switched_off_patch(&loaded.projection, permissions)
                .is_none()
            && self.images_blocked() == block_images
    }
}
