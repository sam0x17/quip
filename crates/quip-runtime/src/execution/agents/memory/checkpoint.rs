//! The child proposes text. The supervisor alone chooses the target, retains
//! newer messages and commits a revision-fenced checkpoint. A normal result
//! message, a note on disk or an imported conversation cannot request one.
use super::*;
use crate::execution::chat_models::ReviewContext;
use quip_agent::{
    compaction::{self, plan_checkpoint, prepare_review_checkpoint},
    executor::{ImageSizes, ReviewPages, blocked_image_costs, context_costs, load_context},
};

enum Outcome {
    Waiting,
    CheckingProvider,
    Incomplete,
    Applied,
}

struct Source {
    request: CompactionRequest,
    target: Branch,
    run: RunId,
    notes: String,
    chronological: bool,
}

impl Supervisor {
    pub(in crate::execution) async fn restore_memory_reviews(&mut self) {
        let memory = self.coordination.memory.clone();
        if let Ok(pending) = tokio::task::spawn_blocking(move || memory.pending_reviews()).await {
            self.review_parents.extend(pending);
        }
    }

    // Run at a normal scheduling boundary, without creating a parent turn.
    // Only pending approvals are tracked. Recheck them after idle transitions.
    pub(in crate::execution) async fn finish_memory_reviews(&mut self) {
        for (parent, child) in self.review_parents.clone() {
            if self
                .active
                .values()
                .any(|r| r.session_id == parent || r.session_id == child)
                || self.branch_summaries.owns_session(parent)
            {
                continue;
            }
            let Ok(decision) = self.coordination.decision(parent).await else {
                continue;
            };
            let Some(Migration::Review {
                child: granted,
                branch,
                head,
                checkpoint,
            }) = decision
            else {
                self.review_parents.remove(&parent);
                continue;
            };
            if granted != child {
                self.review_parents.remove(&parent);
                continue;
            }
            let next = match Box::pin(self.install_review(parent, child, branch, head, checkpoint))
                .await
            {
                Ok(Outcome::Applied) => Migration::Applied { checkpoint },
                Ok(Outcome::Incomplete) => Migration::Incomplete,
                Ok(Outcome::CheckingProvider) => {
                    // Provider discovery fills a cache without waking the
                    // scheduler. A quiet parent may have no other deadline.
                    let retry = crate::now_ms().saturating_add(1_000);
                    self.agent_wake_at = Some(self.agent_wake_at.map_or(retry, |at| at.min(retry)));
                    continue;
                }
                Ok(Outcome::Waiting) | Err(_) => continue,
            };
            if self
                .coordination
                .record_decision(parent, decision, Some(next))
                .await
                .is_ok()
            {
                self.review_parents.remove(&parent);
            }
        }
    }

    async fn install_review(
        &self,
        parent: SessionId,
        child: SessionId,
        branch: BranchId,
        head: NodeId,
        checkpoint: NodeId,
    ) -> quip_store::Result<Outcome> {
        let source = self
            .journal
            .call(move |store| {
                // A crash after commit but before updating migration.json must
                // never install a second checkpoint, even after a branch switch.
                match store.session_node_times(parent, &[checkpoint]) {
                    Ok(_) => return Ok(Err(Outcome::Applied)),
                    Err(StoreError::NotFound { .. }) => {}
                    Err(error) => return Err(error),
                }
                let reviewer = match store.get_agent(child) {
                    Ok(agent) => agent,
                    Err(StoreError::NotFound { .. }) => return Ok(Err(Outcome::Incomplete)),
                    Err(error) => return Err(error),
                };
                if !reviewer.state.is_terminal() {
                    return Ok(Err(Outcome::Waiting));
                }
                let chat = store.get_session(parent)?;
                let Some(prompt) = checkpoint_prompt(&reviewer.objective, branch) else {
                    return Ok(Err(Outcome::Incomplete));
                };
                if reviewer.parent_id != parent
                    || reviewer.state != AgentState::Complete
                    || chat.active_branch != branch
                    || chat.parent_id.is_some()
                    || chat.archived
                {
                    return Ok(Err(Outcome::Incomplete));
                }
                let runs = store.list_runs(Some(child), None, 2)?;
                let [run] = runs.as_slice() else {
                    return Ok(Err(Outcome::Incomplete));
                };
                if run.state != RunState::Completed
                    || store.agent_turn(run.id)?.is_none_or(|turn| {
                        turn.trigger != AgentTurnTrigger::Initial || turn.answer.is_some()
                    })
                {
                    return Ok(Err(Outcome::Incomplete));
                }
                if store.active_run(parent)?.is_some()
                    || store.session_has_unknown_tool_effects(parent)?
                    || store.active_goal(parent)?.is_some()
                    || !store.queued_inputs(parent, branch)?.is_empty()
                {
                    return Ok(Err(Outcome::Waiting));
                }
                let target = store.get_branch(branch)?;
                let request = CompactionRequest {
                    id: CommandId::new(),
                    session_id: parent,
                    summary_node_id: checkpoint,
                    expected_revision: chat.metadata_revision,
                    expected_context_revision: target.context_revision,
                    instructions: None,
                };
                let notes = store.checkpoint_notes(parent)?.unwrap_or_default();
                Ok(Ok(Source {
                    request,
                    target,
                    run: run.id,
                    notes,
                    chronological: prompt == REVIEW,
                }))
            })
            .await?;
        let Source {
            request,
            target,
            run,
            notes,
            chronological,
        } = match source {
            Ok(source) => source,
            Err(outcome) => return Ok(outcome),
        };
        if self.coordination.may_review(parent, true).await.is_err() {
            return Ok(Outcome::Incomplete);
        }
        let approved = Branch {
            head: Some(head),
            ..target.clone()
        };
        let mut pages = ReviewPages::new(chronological);
        let mut after = None;
        loop {
            let page = self
                .journal
                .list_run_tools(run, after, MAX_QUERY_ITEMS)
                .await?;
            if page.is_empty() {
                break;
            }
            after = page.last().map(|tool| tool.id);
            for tool in page {
                if tool.session_id != child || tool.run_id != run {
                    return Ok(Outcome::Incomplete);
                }
                pages.observe(&approved, &tool);
            }
        }
        let Some(summary) = pages.handoff() else {
            return Ok(Outcome::Incomplete);
        };

        // Never restore text that the user removed while the review was
        // running. A newer checkpoint also supersedes this review.
        let mut later = std::collections::HashSet::new();
        let mut cursor = None;
        let mut next = target.head;
        while next != Some(head) {
            let Some(first) = next else {
                return Ok(Outcome::Incomplete);
            };
            let page = self
                .journal
                .history_page(&target, cursor, first, MAX_QUERY_ITEMS)
                .await?;
            if page.is_empty() {
                return Ok(Outcome::Incomplete);
            }
            for node in page {
                if next == Some(head) {
                    break;
                }
                if node.session_id != parent
                    || Some(node.id) != next
                    || matches!(
                        node.payload,
                        NodePayload::ContextEdit { .. } | NodePayload::Compaction { .. }
                    )
                {
                    return Ok(Outcome::Incomplete);
                }
                later.insert(node.id);
                cursor = Some(node.id);
                next = node.parent;
            }
        }
        let options = &self.config.request_options;
        let Ok(mut loaded) = load_context(&self.journal, branch, options).await else {
            return Ok(Outcome::Incomplete);
        };
        if loaded.branch != target {
            return Ok(Outcome::Waiting);
        }
        if !loaded.projection.issues.is_empty()
            || loaded.projection.system.resolve(&self.blobs, None).is_err()
        {
            return Ok(Outcome::Incomplete);
        }
        let preserve = loaded
            .projection
            .message_source_ids()
            .find(|id| later.contains(id));
        let turn = self.turn_settings();
        let external = self.external_chat(&self.journal, parent, None).await;
        let inference = self
            .chat_inference_for(&self.journal, &turn)
            .with_external(external);
        let (policy, estimator, images) = match inference
            .review_context(parent, options.replay_thinking)
            .await?
        {
            ReviewContext::Checking => return Ok(Outcome::CheckingProvider),
            ReviewContext::Unavailable => return Ok(Outcome::Incomplete),
            ReviewContext::Ready {
                policy,
                estimator,
                images,
            } => (policy, estimator, images),
        };
        let estimator = estimator.as_ref();
        let mut costs = if let Some(profile) = images.filter(|_| !self.images_blocked()) {
            context_costs(
                &loaded.projection,
                &self.blobs,
                profile,
                estimator,
                &mut ImageSizes::default(),
            )
        } else {
            blocked_image_costs(&loaded.projection, estimator)
        };
        costs.fixed.other = costs
            .fixed
            .other
            .saturating_add(compaction::notes_tokens(&notes));
        costs.reserve_request_clock();
        let policy = policy.with_fixed_costs(costs.fixed);
        let Ok(Some(plan)) = plan_checkpoint(
            &loaded.projection,
            target.context_revision,
            policy,
            costs,
            estimator,
            compaction::CheckpointSource::Review(preserve),
            notes,
        ) else {
            return Ok(Outcome::Incomplete);
        };
        let maximum = plan.maximum_summary_tokens;
        let Ok(mut prepared) =
            prepare_review_checkpoint(plan, summary, &self.journal, &approved).await
        else {
            return Ok(Outcome::Incomplete);
        };
        prepared.observe(maximum, &loaded, None).await;
        let Ok(payload) = prepared.into_checked_payload(estimator) else {
            return Ok(Outcome::Incomplete);
        };
        let expected = Migration::Review {
            child,
            branch,
            head,
            checkpoint,
        };
        if self.coordination.decision(parent).await.ok().flatten() != Some(expected)
            || self.coordination.may_review(parent, true).await.is_err()
        {
            return Ok(Outcome::Incomplete);
        }
        self.journal
            .call(move |store| {
                if store.get_agent(child)?.state != AgentState::Complete {
                    return Ok(Outcome::Incomplete);
                }
                match store.commit_review_checkpoint(&request, head, payload, crate::now_ms()) {
                    Ok(CompactionStatus::Completed(_)) => Ok(Outcome::Applied),
                    Err(StoreError::Conflict(_)) => Ok(Outcome::Waiting),
                    Ok(_) | Err(StoreError::Invalid(_)) => Ok(Outcome::Incomplete),
                    Err(error) => Err(error),
                }
            })
            .await
    }
}
