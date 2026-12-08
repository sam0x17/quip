//! A bounded queue to the daemon's sole database owner.

use quip_agent::executor::{Journal, JournalFuture};
use quip_store::{CommandExecution, InputAdvance, Store, StoreError};
use quip_types::*;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub(crate) type Job = Box<dyn FnOnce(&mut Store) + Send>;

#[derive(Clone)]
pub(crate) struct JournalHandle(pub(crate) mpsc::Sender<Job>);

impl JournalHandle {
    pub(crate) async fn call<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Store) -> quip_store::Result<T> + Send + 'static,
    ) -> quip_store::Result<T> {
        let (reply, receive) = oneshot::channel();
        self.0
            .send(Box::new(move |store| {
                let _ = reply.send(action(store));
            }))
            .await
            .map_err(|_| stopped())?;
        receive.await.map_err(|_| stopped())?
    }

    pub(crate) fn shared(&self) -> Arc<dyn Journal> {
        Arc::new(self.clone())
    }
}

fn stopped() -> StoreError {
    StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "daemon journal worker stopped",
    ))
}

impl Journal for JournalHandle {
    fn execute_with_disposition(
        &self,
        request: CommandRequest,
    ) -> JournalFuture<'_, CommandExecution> {
        Box::pin(self.call(move |store| store.execute_with_disposition(&request, crate::now_ms())))
    }

    fn advance_input(
        &self,
        lease: RunLease,
        final_response: bool,
    ) -> JournalFuture<'_, InputAdvance> {
        Box::pin(
            self.call(move |store| store.advance_input(lease, final_response, crate::now_ms())),
        )
    }

    fn get_session(&self, id: SessionId) -> JournalFuture<'_, Session> {
        Box::pin(self.call(move |store| store.get_session(id)))
    }

    fn get_branch(&self, id: BranchId) -> JournalFuture<'_, Branch> {
        Box::pin(self.call(move |store| store.get_branch(id)))
    }

    fn get_run(&self, id: RunId) -> JournalFuture<'_, Run> {
        Box::pin(self.call(move |store| store.get_run(id)))
    }

    fn get_tool(&self, id: ToolInvocationId) -> JournalFuture<'_, ToolInvocation> {
        Box::pin(self.call(move |store| store.get_tool(id)))
    }

    fn read_branch(
        &self,
        id: BranchId,
        before: Option<NodeId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ConversationNode>> {
        Box::pin(self.call(move |store| store.read_branch(id, before, limit)))
    }

    fn list_run_tools(
        &self,
        id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ToolInvocation>> {
        Box::pin(self.call(move |store| store.list_run_tools(id, after, limit)))
    }

    fn pending_agent_context(
        &self,
        id: SessionId,
        limit: u32,
    ) -> JournalFuture<'_, (MailboxCursor, Vec<AgentInboxItem>)> {
        Box::pin(self.call(move |store| store.pending_agent_context(id, limit)))
    }
}
