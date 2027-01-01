//! A bounded queue to the daemon's sole database owner.

use quip_agent::executor::{Journal, JournalFuture};
use quip_store::{CommandExecution, InputAdvance, InputBoundary, Store, StoreError};
use quip_types::*;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, watch};

mod commits;

pub(crate) use commits::{CommitBus, run_jobs};

pub(crate) type Job = Box<dyn FnOnce(&mut Store) + Send>;

#[derive(Clone)]
pub(crate) struct JournalHandle(
    pub(crate) mpsc::Sender<Job>,
    /// An ephemeral chat's durable journal, which records its tool effects.
    pub(crate) Option<Box<JournalHandle>>,
    /// The commits this journal's worker publishes after every job.
    pub(crate) Arc<CommitBus>,
    /// A private journal drops its prompts with the chat.
    pub(crate) crate::prompt_inspection::History,
);

impl JournalHandle {
    /// A durable journal's handle, with a commit bus of its own for the
    /// journal's worker to drive through [`run_jobs`].
    pub(crate) fn new(jobs: mpsc::Sender<Job>) -> Self {
        Self(jobs, None, Default::default(), Default::default())
    }

    pub(crate) async fn call<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Store) -> quip_store::Result<T> + Send + 'static,
    ) -> quip_store::Result<T> {
        let (reply, receive) = oneshot::channel();
        let job = crate::perf_trace::daemon::Job::begin();
        self.0
            .send(Box::new(move |store| {
                let result = crate::perf_trace::daemon::Job::run(job, || action(store));
                let _ = reply.send(result);
            }))
            .await
            .map_err(|_| stopped())?;
        receive.await.map_err(|_| stopped())?
    }

    pub(crate) fn shared(&self) -> Arc<dyn Journal> {
        Arc::new(self.clone())
    }

    /// See [`CommitBus::watch`].
    pub(crate) fn watch_commits(&self, session: SessionId) -> watch::Receiver<EventSequence> {
        self.2.watch(session)
    }
}

enum EffectUpdate {
    Start,
    Settled {
        is_error: bool,
        /// A refusal recorded as decided before the call started.
        not_started: bool,
    },
    Unknown,
}

fn stopped() -> StoreError {
    StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "daemon journal worker stopped",
    ))
}

impl Journal for JournalHandle {
    fn observer_settings(&self, session: SessionId) -> JournalFuture<'_, ObserverSettings> {
        Box::pin(self.call(move |store| store.observer_settings(session)))
    }

    fn observer_model_revision(&self, session: SessionId) -> JournalFuture<'_, Revision> {
        Box::pin(self.call(move |store| Ok(store.chat_model_preferences(session)?.revision)))
    }

    fn observer_input_pending(
        &self,
        session: SessionId,
        branch: BranchId,
        finishing: bool,
    ) -> JournalFuture<'_, bool> {
        Box::pin(self.call(move |store| {
            if finishing {
                Ok(!store.queued_inputs(session, branch)?.is_empty())
            } else {
                store.has_unanswered_steering(branch)
            }
        }))
    }

    fn tool_input_changes(&self, session: SessionId) -> Option<watch::Receiver<EventSequence>> {
        Some(self.watch_commits(session))
    }

    fn tool_dialogue(
        &self,
        lease: RunLease,
        tool: ToolInvocationId,
        delivery: QueueDelivery,
    ) -> JournalFuture<'_, Option<quip_store::ToolDialogue>> {
        Box::pin(self.call(move |store| store.tool_dialogue(lease, tool, delivery)))
    }

    fn answer_during_tool(
        &self,
        lease: RunLease,
        tool: ToolInvocationId,
        delivery: QueueDelivery,
        inputs: Vec<quip_types::QueuedInput>,
        reply: Message,
    ) -> JournalFuture<'_, bool> {
        Box::pin(self.call(move |store| {
            store.answer_during_tool(lease, tool, delivery, &inputs, &reply, crate::now_ms())
        }))
    }

    fn observe_prompt(
        &self,
        branch: &Branch,
        model: &str,
        provider: &quip_models::ModelProvider,
        request: &quip_models::CompletionRequest,
        skills: Option<&str>,
        revoked: Option<&quip_tools::native::Cancellation>,
    ) {
        self.3
            .record(branch, model, provider, request, skills, revoked);
    }

    fn execute_with_disposition(
        &self,
        request: CommandRequest,
    ) -> JournalFuture<'_, CommandExecution> {
        Box::pin(async move {
            let mirror = self.1.as_deref().and_then(|durable| {
                let (run, id, update) = match &request.command {
                    Command::StartTool { lease, id } => (lease.run_id, *id, EffectUpdate::Start),
                    Command::SettleTool { lease, id, outcome }
                    | Command::SettleToolAndAppend {
                        lease, id, outcome, ..
                    } => (
                        lease.run_id,
                        *id,
                        EffectUpdate::Settled {
                            is_error: outcome.is_error,
                            not_started: outcome.not_started(),
                        },
                    ),
                    Command::MarkToolUncertain { lease, id, .. } => {
                        (lease.run_id, *id, EffectUpdate::Unknown)
                    }
                    _ => return None,
                };
                Some((durable.clone(), run, id, update))
            });
            let result = self
                .call(move |store| store.execute_with_disposition(&request, crate::now_ms()))
                .await?;
            if result.disposition == quip_store::CommandDisposition::Applied
                && let Some((durable, run, id, update)) = mirror
                && self.get_tool(id).await?.effect != EffectKind::ReadOnly
            {
                // Native dispatch only proceeds once StartTool's caller receives
                // this acknowledgement. Crashes subsequently fence a started effect.
                durable
                    .call(move |store| match update {
                        EffectUpdate::Start => {
                            if store.start_ephemeral_effect(run, id)? {
                                Ok(())
                            } else {
                                Err(StoreError::Conflict(
                                    "ephemeral effect already recorded".into(),
                                ))
                            }
                        }
                        EffectUpdate::Settled {
                            is_error,
                            not_started,
                        } => match store.settle_ephemeral_effect(run, id, is_error) {
                            // A call refused before it started recorded no
                            // intent. One refused as it ran has an intent,
                            // which settles like any other.
                            Err(StoreError::NotFound { .. }) if not_started => Ok(()),
                            settled => settled,
                        },
                        EffectUpdate::Unknown => store.mark_ephemeral_effect_unknown(run, id),
                    })
                    .await?;
            }
            Ok(result)
        })
    }

    fn steering_queue_empty(&self, branch: BranchId) -> JournalFuture<'_, bool> {
        Box::pin(self.call(move |store| Ok(!store.has_queued_steering(branch)?)))
    }

    fn advance_input(
        &self,
        lease: RunLease,
        boundary: InputBoundary,
    ) -> JournalFuture<'_, InputAdvance> {
        Box::pin(self.call(move |store| store.advance_input_at(lease, boundary, crate::now_ms())))
    }

    fn advance_input_with(
        &self,
        lease: RunLease,
        boundary: InputBoundary,
        delivery: QueueDelivery,
    ) -> JournalFuture<'_, InputAdvance> {
        Box::pin(self.call(move |store| {
            store.advance_input_with(lease, boundary, delivery, crate::now_ms())
        }))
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

    fn history_page(
        &self,
        branch: &Branch,
        _before: Option<NodeId>,
        first: NodeId,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ConversationNode>> {
        // Unlike public cursors, these are the verified parents of nodes
        // already visited. Avoid rewalking to the head for every page.
        let session = branch.session_id;
        Box::pin(self.call(move |store| store.read_ancestry(session, first, limit)))
    }

    fn list_run_tools(
        &self,
        id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ToolInvocation>> {
        Box::pin(self.call(move |store| store.list_run_tools(id, after, limit)))
    }

    fn child_report_ends_turn(
        &self,
        lease: RunLease,
        invocation: ToolInvocationId,
    ) -> JournalFuture<'_, bool> {
        Box::pin(self.call(move |store| store.child_report_ends_turn(lease, invocation)))
    }

    fn child_instruction(&self, id: SessionId) -> JournalFuture<'_, Option<String>> {
        Box::pin(self.call(move |store| {
            let child = store.get_agent(id)?;
            Ok(Some(crate::execution::child_instruction(&child)))
        }))
    }

    fn pending_agent_context(
        &self,
        id: SessionId,
        limit: u32,
    ) -> JournalFuture<'_, (MailboxCursor, Vec<AgentInboxItem>)> {
        Box::pin(self.call(move |store| store.pending_agent_context(id, limit)))
    }

    fn mail_envelope(
        &self,
        id: SessionId,
        items: Vec<AgentInboxItem>,
    ) -> JournalFuture<'_, Option<MailEnvelope>> {
        Box::pin(self.call(move |store| store.mail_envelope(id, &items, crate::now_ms())))
    }

    fn checkpoint_tools(
        &self,
        id: SessionId,
        calls: Vec<String>,
    ) -> JournalFuture<'_, Vec<ToolSummary>> {
        Box::pin(self.call(move |store| store.checkpoint_tools(id, &calls)))
    }

    fn controller_notes(&self, id: SessionId) -> JournalFuture<'_, Option<String>> {
        Box::pin(self.call(move |store| store.checkpoint_notes(id)))
    }

    fn owed_external_replies(
        &self,
        id: SessionId,
    ) -> JournalFuture<'_, Vec<(MailId, ExternalMail)>> {
        Box::pin(self.call(move |store| store.owed_external_replies(id)))
    }

    /// Read from this handle's own store, so a temporary chat's flags come
    /// from the memory journal that holds the chat.
    fn tool_flag_chain(&self, id: SessionId) -> JournalFuture<'_, Vec<Option<ToolFlags>>> {
        Box::pin(self.call(move |store| store.tool_flag_chain(id)))
    }

    fn read_context_pages(
        &self,
        request: quip_store::ContextRequest,
    ) -> JournalFuture<'_, quip_store::ContextRead> {
        Box::pin(self.call(move |store| store.read_context_pages(request)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loading_context_dispatches_one_job_for_the_entire_path() {
        let mut store = Store::in_memory().unwrap();
        let branch_id = BranchId::new();
        let session_id = SessionId::new();
        let mut execute = |command| {
            store.execute(&CommandRequest::new(command), 42).unwrap();
        };
        execute(Command::CreateSession {
            id: session_id,
            branch_id,
            parent_id: None,
            cwd: "/synthetic/project".into(),
            name: "snapshot".into(),
            environment: None,
            tools: None,
        });
        for index in 0..=MAX_QUERY_ITEMS {
            execute(Command::AppendNode {
                session_id,
                branch_id,
                expected_revision: u64::from(index),
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::User, "example")),
                lease: None,
                consume_mail: None,
            });
        }

        let (sender, mut jobs) = mpsc::channel::<Job>(1);
        let (loaded, count) = tokio::join!(
            async move {
                let journal = JournalHandle::new(sender);
                quip_agent::executor::load_context(&journal, branch_id, &Default::default())
                    .await
                    .unwrap()
            },
            async {
                let mut count = 0;
                while let Some(job) = jobs.recv().await {
                    job(&mut store);
                    count += 1;
                }
                count
            }
        );
        assert_eq!(count, 1);
        assert_eq!(
            loaded.projection.messages.len(),
            MAX_QUERY_ITEMS as usize + 1
        );
    }
}
