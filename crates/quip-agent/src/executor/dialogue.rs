//! A running tool keeps its original owner and journal lease. A question
//! can use the idle model without splitting a tool group in saved history.
use super::*;
use crate::context::{NodeContribution, Unanswered};
use crate::untrusted::{MessageOrigin, Provenance};
use quip_store::ToolDialogue;

const GUIDANCE: &str = "[Quip] A tool is still running. Reply directly to the user now. Answer each new question with what you know and acknowledge any changes. Say what still needs checking. The tool has no result yet. You cannot start actions in this reply. The original turn will continue with the actual result and these messages.";

const REPLY_FIRST: &str = "\n[Quip] The user spoke while you were working. Before any tool call or progress update, reply briefly to them in the chat. Answer their questions and acknowledge changes. If unsure, say what you still need to check, check it first and report back promptly. Then continue unfinished work unless cancelled or replaced.";

/// Only a live queue delivery can arm this reminder. Inspect its tail
/// before mail or a notice can follow it, then keep it through retries.
pub(super) enum QueuedReply {
    None,
    /// No new input needs a reply. After a wait we can recheck the
    /// queue without splitting a batch or bypassing one-at-a-time.
    CheckedEmpty,
    Delivered,
    Due,
}

enum Delivery {
    Settled,
    Unanswered,
    Other,
}

// Look through consecutive checkpoints and diagnostics to the last real
// delivery. A checkpoint follows its retained messages in the journal,
// even though the parent sees those messages after the summary.
async fn last_delivery(
    journal: &dyn Journal,
    loaded: &LoadedContext,
    checkpoint: Option<NodeId>,
) -> quip_store::Result<Delivery> {
    // A single read usually suffices. For a longer chain, follow verified
    // parents in small pages instead of walking from the head each time.
    let mut covered = checkpoint.is_some();
    let mut prior = journal.read_branch(loaded.branch.id, checkpoint, 1).await?;
    while let Some(last) = prior.last() {
        for node in &prior {
            match &node.payload {
                NodePayload::Message(message) if covered => {
                    return Ok(match message.role {
                        Role::Tool | Role::Assistant => Delivery::Settled,
                        Role::User => Delivery::Unanswered,
                        Role::System => Delivery::Other,
                    });
                }
                NodePayload::CustomMessage {
                    kind,
                    display: false,
                    ..
                } if kind == quip_store::TOOL_DIALOGUE_CONTINUE
                    && (covered
                        || Some(node.id) == loaded.projection.message_source_ids().last()) =>
                {
                    return Ok(Delivery::Settled);
                }
                // After compaction there may be no retained tool result
                // to edit. A standalone permission note changes the tools
                // on offer, never who is owed the next reply.
                NodePayload::CustomMessage {
                    kind,
                    display: false,
                    ..
                } if kind == PERMISSIONS_NOTE => covered = true,
                // Mail has a synthetic call and result, neither a parent reply.
                NodePayload::AgentMail { .. } if covered => {}
                NodePayload::Compaction { first_kept, .. } if covered || first_kept.is_some() => {}
                // A permission change can append a replacement tool result.
                // Replacing content leaves its original role and delivery intact.
                NodePayload::ContextEdit {
                    replacement: Some(_),
                    ..
                }
                | NodePayload::InterruptedAssistant { .. }
                | NodePayload::SystemPatch(_) => {}
                _ => return Ok(Delivery::Other),
            }
        }
        let Some(parent) = last.parent else {
            break;
        };
        prior = journal
            .history_page(&loaded.branch, Some(last.id), parent, 8)
            .await?;
    }
    Ok(Delivery::Other)
}

impl QueuedReply {
    /// Sample the live modes once and only at an eligible delivery point.
    pub(super) async fn boundary(
        &mut self,
        journal: &dyn Journal,
        loaded: &LoadedContext,
        first_attempt: bool,
        retry_output: bool,
        delivery: impl FnOnce() -> QueueDelivery,
    ) -> quip_store::Result<Option<(InputBoundary, QueueDelivery)>> {
        let projection = &loaded.projection;
        let origin = projection.provenance.last().map(|source| source.origin);
        // Output recovery already tried this prompt. An observer note
        // projects as user-role data but does not need a turn of its own.
        if retry_output
            || projection
                .messages
                .last()
                .is_some_and(|m| m.role != Role::User)
            || origin == Some(MessageOrigin::Observer)
        {
            let delivery = delivery();
            // A review can reopen this boundary before dispatch. On restart
            // a question behind advice or mail may already be summarized.
            // A direct /observer question already has its own responder.
            if !retry_output
                && delivery.steering == QueueMode::OneAtATime
                && matches!(origin, Some(MessageOrigin::Mail | MessageOrigin::Observer))
            {
                for item in projection.unanswered_tail() {
                    match item {
                        Unanswered::User(index) if projection.asks_observer_at(index) => {}
                        Unanswered::User(_) => return Ok(None),
                        Unanswered::Checkpoint(id) => {
                            if matches!(
                                last_delivery(journal, loaded, Some(id)).await?,
                                Delivery::Unanswered
                            ) {
                                return Ok(None);
                            }
                        }
                    }
                }
            }
            return Ok(Some((InputBoundary::Request, delivery)));
        }
        // A checkpoint can hide either a settled tool group or a single
        // unanswered delivery. Resume the former without advancing past
        // the latter, even in one-at-a-time mode.
        let checkpoint = origin == Some(MessageOrigin::Checkpoint);
        if checkpoint || (!first_attempt && origin == Some(MessageOrigin::QuipNotice)) {
            let id = projection
                .message_source_ids()
                .last()
                .filter(|_| checkpoint);
            return Ok(
                matches!(last_delivery(journal, loaded, id).await?, Delivery::Settled)
                    .then(|| (InputBoundary::Recheck, delivery())),
            );
        }
        // On resume even an empty queue may follow an unanswered delivery.
        // Only a fresh prompt can safely take later arrivals during recovery.
        if first_attempt
            && matches!(self, Self::None)
            && origin == Some(MessageOrigin::User)
            && !observer::State::addressed(projection)
            && journal.steering_queue_empty(loaded.branch.id).await?
        {
            *self = Self::CheckedEmpty;
        }
        Ok(None)
    }

    /// Only reopen an empty boundary. A batch already awaiting its reply
    /// keeps its place even when another message arrives during a long wait.
    /// Check for new steering before sampling the live delivery settings.
    pub(super) async fn recheck(
        &mut self,
        executor: &Executor,
        run: &Run,
        policy: Option<CompactionPolicy>,
    ) -> quip_store::Result<bool> {
        if !matches!(self, Self::CheckedEmpty)
            || executor.journal.steering_queue_empty(run.branch_id).await?
        {
            return Ok(false);
        }
        let advanced = perf::timed(perf::Kind::Commit, || {
            executor.journal.advance_input_with(
                run.lease(),
                InputBoundary::Recheck,
                executor.queue_delivery(policy),
            )
        })
        .await?;
        if matches!(advanced, InputAdvance::Appended) {
            *self = Self::Delivered;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn inspect(&mut self, projection: &NativeProjection) {
        if matches!(self, Self::Delivered) {
            // Dialogue already answered during a tool ends in a continuation
            // notice. An explicit observer question has its own responder.
            *self = if projection.provenance.last() == Some(&Provenance::new(MessageOrigin::User))
                && projection
                    .messages
                    .last()
                    .is_some_and(|m| m.role == Role::User)
                && !observer::State::addressed(projection)
            {
                Self::Due
            } else if projection.provenance.last()
                == Some(&Provenance::new(MessageOrigin::QuipNotice))
            {
                // Only an already answered batch ends in a notice at
                // delivery. Any additional input would have followed it.
                Self::CheckedEmpty
            } else {
                Self::None
            };
        }
    }

    pub(super) fn instruction(&self) -> &'static str {
        match self {
            Self::Due => REPLY_FIRST,
            _ => "",
        }
    }
}

impl Executor {
    /// The caller races this listener against the original worker. Dropping
    /// the listener never drops the worker or cancels its process.
    pub(super) async fn talk_during_tool(
        &self,
        lease: RunLease,
        branch: &Branch,
        tool: ToolInvocationId,
        foreground: Option<Arc<tokio::sync::Notify>>,
        boundary_policy: Option<CompactionPolicy>,
        stop: &Cancellation,
    ) {
        let Some(mut changes) = self.journal.tool_input_changes(branch.session_id) else {
            return;
        };
        let listen = async {
            // Bash can hand the real process off and immediately restore
            // all tools. Prefer that path when a background slot is free.
            if let Some(ready) = foreground {
                ready.notified().await;
            } else {
                // Let an immediate result carry already queued steering in
                // the ordinary request. Only the listener waits. A quick
                // tool never pays this delay, and once a tool is running
                // the watch delivers each new question without a timer.
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let mut refused = None;
            loop {
                changes.borrow_and_update();
                let delivery = self.queue_delivery(boundary_policy);
                match self.journal.tool_dialogue(lease, tool, delivery).await {
                    Ok(Some(mut dialogue)) => {
                        let observer = dialogue.asks_observer();
                        let inputs = std::mem::take(&mut dialogue.inputs);
                        // An edit may have withdrawn the prompt while its reply
                        // was streaming. Wait for a different batch in that case.
                        if refused.as_ref() == Some(&inputs) {
                            if changes.changed().await.is_err() {
                                return;
                            }
                            continue;
                        }
                        let Some(reply) = self
                            .dialogue_reply(lease, branch, dialogue, observer, stop)
                            .await
                        else {
                            // Leave the input for the normal delivery boundary.
                            // Never replay a failed provider request in a loop.
                            return;
                        };
                        if stop.is_cancelled() {
                            return;
                        }
                        match self
                            .journal
                            .answer_during_tool(lease, tool, delivery, inputs.clone(), reply)
                            .await
                        {
                            Ok(true) => refused = None,
                            Ok(false) => refused = Some(inputs),
                            Err(_) => return,
                        }
                    }
                    Ok(None) => {
                        if changes.changed().await.is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        };
        tokio::select! {
            biased;
            _ = stop.cancelled() => {},
            _ = listen => {},
        }
    }

    async fn dialogue_context(
        &self,
        branch: &Branch,
        dialogue: ToolDialogue,
    ) -> Option<LoadedContext> {
        let mut loaded = self.load_context(branch.id, None).await.ok()?;
        if loaded.branch.context_revision != branch.context_revision {
            return None;
        }
        project_dialogue(&mut loaded.projection, dialogue)?;
        Some(loaded)
    }

    async fn dialogue_reply(
        &self,
        lease: RunLease,
        branch: &Branch,
        dialogue: ToolDialogue,
        observer: bool,
        stop: &Cancellation,
    ) -> Option<Message> {
        let privacy = || crate::redact::ActiveRevision::read(self.secrets.as_deref());
        let initial = privacy()?;
        if observer {
            // The observer gets its own permit and filtered snapshots. Never
            // fall back to the ordinary dialogue request for this input.
            let loaded = self.dialogue_context(branch, dialogue).await?;
            if privacy() != Some(initial) || stop.is_cancelled() {
                return None;
            }
            let note = Box::pin(self.observer_question(lease, &loaded, stop)).await?;
            return Some(Message::text(Role::User, note));
        }
        let router = self.inference_router.as_ref()?;
        let Routing::Ready(route) = router
            .route(branch.session_id, Some(lease.run_id), self.private)
            .await
            .ok()?
        else {
            return None;
        };
        let revoked = &route.revoked;
        let guard = async {
            let gate = route.gate.as_deref();
            let admission = RouteAdmission::new(&route.permit, gate);
            let pool = admission.pool();
            if let Some(pool) = pool {
                pool.prepare(branch.session_id, false);
            }
            let _active = gate.map(|g| g.acquire()).transpose().ok()?;
            let _permit = admission.acquire().await.ok()?;
            if let Some(gate) = gate {
                gate.check_dispatch().await.ok()?;
            }

            let provider = &route.provider;
            let policy = match route.policy {
                Some(policy) => policy,
                None => {
                    self.policy
                        .with_ceilings(route.context_limit, route.context_tokens)
                        .ok()?
                        .1
                }
            };
            let loaded = self.dialogue_context(branch, dialogue).await?;
            let permissions = self.current_permissions().ok()?;
            let security = self.current_security();
            let blocked = self.images_blocked();
            let unchanged = || {
                privacy() == Some(initial)
                    && self.current_security() == security
                    && self.current_permissions() == Ok(permissions)
                    && self.images_blocked() == blocked
                    && !stop.is_cancelled()
                    && !revoked.is_cancelled()
            };
            let mut options = self.request_options.clone();
            options.reasoning = route.reasoning;
            options.block_images = blocked || !provider.supports_images();
            let output = policy.output_tokens.min(2048);
            options.max_output_tokens = Some(output as u32);
            self.mark_options(&mut options, &security, provider);
            let advisory = self.workspace_advisory();
            let stamp = crate::clock::request_time() + &advisory;
            let mut request = bridge::prepare_turn_request(
                &loaded.projection,
                0,
                &self.blobs,
                &options,
                Some(GUIDANCE),
                Some(&stamp),
            )
            .ok()?;
            if let Some(secrets) = self.secrets.as_deref() {
                bridge::active::request(secrets, &mut request).ok()?;
            }
            if !unchanged() {
                return None;
            }

            // Pooled routes must reserve the size of this request, never
            // borrow the original generation's slot or its token count.
            if let Some(pool) = pool {
                pool.begin_count();
                let mut count = provider.count_tokens(&request).await;
                pool.end_count(count.as_mut().err());
                let input = count.ok()?.input_tokens;
                if input.saturating_add(output) > policy.context_window {
                    return None;
                }
                if let Some(wait) = pool.settle(input, output) {
                    wait.await.ok()?;
                }
                if !unchanged() || advisory != self.workspace_advisory() {
                    return None;
                }
                pool.begin(input, output).ok()?;
            }

            // Only a complete text reply with a committed queue receipt
            // is displayed. Keep provisional content out of the tool preview.
            let mut progress = Progress::new(lease, None).with_secrets(self.secrets.as_ref());
            let mut finished = None;
            let mut generation = self
                .generate(
                    provider,
                    (request, None, &mut finished),
                    stop,
                    Some(revoked),
                    &mut progress,
                    |reasoning| {
                        unchanged() && reasoning.is_none_or(|r| r == self.current_reasoning())
                    },
                )
                .await;
            if let Some(pool) = pool {
                settle_generation(pool, &mut generation);
            }
            if let Some(secrets) = self.secrets.as_deref() {
                generation.scrub(secrets);
            }
            let Generation::Complete(response) = generation else {
                return None;
            };
            if !unchanged()
                || progress.lost_filter()
                || !response.tool_calls.is_empty()
                || response.text.trim().is_empty()
            {
                return None;
            }
            Some(Message {
                model: Some(
                    route
                        .model
                        .clone()
                        .unwrap_or_else(|| provider.model().to_owned()),
                ),
                usage: Some(response.usage),
                ..Message::text(Role::Assistant, response.text)
            })
        };
        tokio::select! {
            biased;
            _ = revoked.cancelled() => None,
            reply = guard => reply,
        }
    }
}

/// Only the transient provider request sees these placeholders. They can
/// never become evidence of a tool result or allow an effect to run twice.
fn project_dialogue(projection: &mut NativeProjection, dialogue: ToolDialogue) -> Option<()> {
    let pending = pending_calls(projection).ok()?;
    if pending.is_empty() {
        return None;
    }
    projection.issues.clear();
    projection.system.tools.clear();
    for (index, (call, _, _)) in pending.into_iter().enumerate() {
        let mut placeholder = Message::text(
            Role::Tool,
            if index == 0 {
                "In progress. No result yet."
            } else {
                "Waiting for the current tool. Not started."
            },
        );
        placeholder.tool_call_id = Some(call);
        push(
            projection,
            NodeId::new(),
            placeholder,
            MessageOrigin::ToolResult,
        );
    }
    for (index, message) in dialogue.exchanges.into_iter().enumerate() {
        let origin = match message.role {
            Role::User if dialogue.observer_replies.contains(&index) => MessageOrigin::Observer,
            Role::User => MessageOrigin::User,
            Role::Assistant => MessageOrigin::Assistant,
            _ => return None,
        };
        push(projection, NodeId::new(), message, origin);
    }
    for (id, message) in dialogue.pending {
        push(projection, id, message, MessageOrigin::User);
    }
    Some(())
}

fn push(
    projection: &mut NativeProjection,
    node_id: NodeId,
    message: Message,
    origin: MessageOrigin,
) {
    projection.messages.push(message);
    projection.provenance.push(Provenance::new(origin));
    projection.sources.push(NodeContribution {
        node_id,
        message_count: 1,
    });
}
