//! Client requests for one chat's MCP view and connections. Each answer is
//! the chat's view after the request, built without waiting for a server.
//! Also the MCP adapter of a child chat's turn, and closing a child's own
//! connections once its agent has ended.

use super::{Control, Supervisor};
use crate::{
    RuntimeError,
    ephemeral::EphemeralChat,
    mcp::{Access, view},
};
use quip_agent::executor::{ExternalTools, Journal};
use quip_store::StoreError;
use quip_types::*;
use std::{ffi::OsString, sync::Arc};

impl Supervisor {
    /// Handles per-chat MCP requests and returns any other control unchanged.
    pub(super) async fn mcp_control(&mut self, control: Control) -> Option<Control> {
        let ClientAction::Mcp(request) = control.action else {
            return Some(control);
        };
        let McpSessionRequest { session_id, action } = *request;
        let result = self
            .mcp_session(
                session_id,
                &action,
                control.ephemeral,
                control.launch,
                control.mcp_review.as_deref(),
            )
            .await;
        let _ = control
            .reply
            .send(result.map(|view| ServerResult::McpSession(Box::new(view))));
        None
    }

    async fn mcp_session(
        &mut self,
        session_id: SessionId,
        action: &McpSessionAction,
        ephemeral: Option<Arc<EphemeralChat>>,
        launch: Arc<LaunchResources>,
        review: Option<&crate::trust::McpReview>,
    ) -> Result<McpSessionView, ProtocolError> {
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        // Unknown and deleted chats get the journal-only daemon's refusals.
        let session = view::chat(journal, session_id, ephemeral.is_some()).await?;
        let review = review.filter(|review| {
            session.parent_id.is_none()
                && review.context.session_id == session.id
                && review.context.cwd == std::path::Path::new(session.effective_cwd())
                && review.environment_revision == session.environment_revision()
        });
        // A failed or stale project scan must not send the supervisor back
        // into the same directory for execution preparation. Busy keeps
        // the terminal's attach-time connect pending for the next poll.
        if session.parent_id.is_none() && review.is_none() {
            return Err(super::protocol(
                ErrorCode::Busy,
                "Could not check this project's MCP servers. Retry /mcp.",
            ));
        }
        // A child's own permissions, which its turns run under: full when
        // it has no agent record.
        let cap = match session.parent_id {
            Some(_) if ephemeral.is_none() => self
                .agent_record(session_id)
                .await
                .map_err(|error| {
                    crate::execution::protocol(ErrorCode::Internal, error.to_string())
                })?
                .map_or(AgentPermissions::FULL, |agent| child_cap(&agent)),
            _ => AgentPermissions::FULL,
        };
        let tool_session = ephemeral.as_ref().map_or(session_id, |chat| chat.lifetime);
        // The terminal also requests connections on attach, before any
        // turn checks the chat's saved tool selection.
        let chain = journal
            .tool_flag_chain(session_id)
            .await
            .map_err(crate::execution::store_error)?;
        let selected = ToolFilter::resolve(&self.coordination.tools(), &chain)
            .may_enable_family(ToolFamily::Mcp);
        let access = self.mcp_access(session, ephemeral, cap, launch, selected);
        let mut view = self.mcp.control(
            tool_session,
            action,
            &access,
            self.browsers.as_mut(),
            review,
        );
        // The connection table uses the private lifetime key. Clients
        // match the reply against the chat named in the request.
        view.session_id = session_id;
        Ok(view)
    }

    /// Unrestricted root chats use MCP servers, and unrestricted child
    /// chats those with one connection per chat (`cap` is the child's own
    /// permissions). Agent permissions are read live, so widening them shows
    /// the servers at the next view.
    fn mcp_access(
        &self,
        session: Session,
        ephemeral: Option<Arc<EphemeralChat>>,
        cap: AgentPermissions,
        launch: Arc<LaunchResources>,
        selected: bool,
    ) -> Access {
        let child = session.parent_id.is_some();
        if child && !self.mcp.has_chat_scoped() {
            return Access::Restricted(view::CHILD.into());
        }
        if child && cap != AgentPermissions::FULL {
            return Access::Restricted(view::CHILD_RESTRICTED.into());
        }
        if self.coordination.settings().permissions != AgentPermissions::FULL {
            return Access::Restricted(view::RESTRICTED.into());
        }
        match self.prepare_scoped_execution(session, ephemeral, launch) {
            Ok(prepared) => Access::Full {
                selected,
                ephemeral: prepared.ephemeral.is_some(),
                environment: prepared.tool_context.environment,
                child,
            },
            Err(error) => Access::Restricted(format!(
                "MCP servers are unavailable in this chat: {}",
                error.message
            )),
        }
    }
}

impl Supervisor {
    /// The MCP adapter of a child chat's turn: the servers configured with
    /// one connection per chat, through the child's own connections, which
    /// a turn of an ephemeral chat never has.
    pub(super) fn child_mcp(
        &self,
        session: SessionId,
        lease: RunLease,
        environment: &[(OsString, OsString)],
        ephemeral: bool,
    ) -> Option<Arc<dyn ExternalTools>> {
        (!ephemeral).then(|| self.mcp.for_child_turn(session, lease, environment))
    }

    /// Closes a child chat's own MCP connections once its agent has
    /// finished, failed or been cancelled, or its chat was deleted, so no
    /// server process outlives the agent that used it. A turn that holds
    /// the chat keeps them; the idle timeout closes them otherwise.
    pub(super) async fn close_ended_child_mcp(
        &mut self,
        session_id: SessionId,
    ) -> crate::Result<()> {
        if !self.mcp.tracks(session_id) {
            return Ok(());
        }
        let session = self
            .journal
            .get_session(session_id)
            .await
            .map_err(runtime_error)?;
        if session.parent_id.is_none() {
            return Ok(());
        }
        let ended = session.archived
            || self
                .agent_record(session_id)
                .await
                .map_err(runtime_error)?
                .is_some_and(|agent| agent.state.is_terminal());
        if ended {
            self.mcp.close_chat(session_id);
        }
        Ok(())
    }

    async fn agent_record(&self, id: SessionId) -> quip_store::Result<Option<AgentRecord>> {
        self.journal
            .call(move |store| match store.get_agent(id) {
                Ok(agent) => Ok(Some(agent)),
                Err(StoreError::NotFound { .. }) => Ok(None),
                Err(error) => Err(error),
            })
            .await
    }
}

/// The permissions a child's turns run under: its cap, within a research
/// workspace's limits.
fn child_cap(agent: &AgentRecord) -> AgentPermissions {
    if agent.workspace == AgentWorkspace::Research {
        agent.permissions.intersect(AgentPermissions::RESEARCH)
    } else {
        agent.permissions
    }
}

fn runtime_error(error: StoreError) -> RuntimeError {
    RuntimeError::State(error.to_string())
}
