use super::*;
use quip_agent::{bridge::OpenAiSummarizer, compaction};
use std::collections::VecDeque;

const MAX_SUMMARY_RESULTS: usize = 64;
const MAX_INLINE_HISTORY_BYTES: usize = 32 * 1024 * 1024;
const MAX_SOURCE_NODES: usize = 100_000;

pub(crate) type SummaryHistory =
    std::sync::Mutex<VecDeque<(BranchSummaryRequest, BranchSummaryStatus)>>;

#[derive(Default)]
pub(super) struct BranchSummaries {
    active: HashMap<CommandId, ActiveSummary>,
    finished: SummaryHistory,
    pub(super) tasks: JoinSet<SummaryResult>,
}

pub(super) type SummaryResult = std::result::Result<Option<String>, ProtocolError>;
pub(crate) type SummaryCompletion = std::result::Result<(Id, SummaryResult), JoinError>;

struct ActiveSummary {
    ephemeral: Option<Arc<EphemeralChat>>,
    request: BranchSummaryRequest,
    cancel: Cancellation,
    task: Id,
}

impl BranchSummaries {
    pub(super) fn len(&self) -> usize {
        self.active.len()
    }

    pub(super) fn cancel_all(&self) {
        for active in self.active.values() {
            active.cancel.cancel();
        }
    }

    pub(super) fn owns_session(&self, id: SessionId) -> bool {
        self.active
            .values()
            .any(|active| active.request.session_id == id)
    }
}

impl Supervisor {
    pub(super) async fn finish_branch_summary(&mut self, result: SummaryCompletion) {
        let (task_id, summary) = match result {
            Ok((task_id, result)) => (task_id, result),
            Err(error) => (
                error.id(),
                Err(protocol(
                    ErrorCode::Internal,
                    "branch summary worker stopped",
                )),
            ),
        };
        let id = self
            .branch_summaries
            .active
            .iter()
            .find_map(|(id, active)| (active.task == task_id).then_some(*id));
        let Some(active) = id.and_then(|id| self.branch_summaries.active.remove(&id)) else {
            return;
        };
        // The supervisor serializes cancel and commit. The task never mutates
        // the journal, so its completed text can still be discarded here.
        let status = if active.cancel.is_cancelled() {
            BranchSummaryStatus::Cancelled
        } else {
            match summary {
                Err(error) => BranchSummaryStatus::Failed(error.message),
                Ok(summary) => {
                    let request = active.request.clone();
                    let journal = active
                        .ephemeral
                        .as_ref()
                        .map_or(&self.journal, |chat| &chat.journal);
                    match journal
                        .call(move |store| {
                            store.commit_branch_summary(
                                &request,
                                summary.as_deref(),
                                crate::now_ms(),
                            )
                        })
                        .await
                    {
                        Ok(session) => BranchSummaryStatus::Completed(Box::new(session)),
                        Err(error) => BranchSummaryStatus::Failed(error.to_string()),
                    }
                }
            }
        };
        if let Some(chat) = &active.ephemeral {
            chat.set_active(false);
        }
        let history = active
            .ephemeral
            .as_ref()
            .map_or(&self.branch_summaries.finished, |chat| &chat.summaries);
        let mut history = history.lock().expect("branch summary history");
        if history.len() == MAX_SUMMARY_RESULTS {
            history.pop_front();
        }
        history.push_back((active.request, status));
    }

    pub(super) async fn branch_summary(
        &mut self,
        action: BranchSummaryAction,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let (request, start, cancel) = match action {
            BranchSummaryAction::Start(request) => (request, true, false),
            BranchSummaryAction::Inspect(request) => (request, false, false),
            BranchSummaryAction::Cancel(request) => (request, false, true),
        };
        if ephemeral
            .as_ref()
            .is_some_and(|chat| chat.id != request.session_id)
        {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "session binding does not match the branch summary",
            ));
        }
        if request
            .instructions
            .as_ref()
            .is_some_and(|text| text.len() > MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES)
        {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "branch summary instructions exceed their byte limit",
            ));
        }
        if let Some(active) = self.branch_summaries.active.get(&request.id) {
            if active.ephemeral.as_ref().map(|c| c.id) != ephemeral.as_ref().map(|c| c.id) {
                return Err(protocol(
                    ErrorCode::Conflict,
                    "branch summary command ID is already in use",
                ));
            }
            check_identity(&active.request, &request)?;
            if cancel {
                active.cancel.cancel();
            }
            return Ok(ServerResult::BranchSummary(BranchSummaryStatus::Running));
        }
        let history = ephemeral
            .as_ref()
            .map_or(&self.branch_summaries.finished, |chat| &chat.summaries);
        if let Some((existing, status)) = history
            .lock()
            .expect("branch summary history")
            .iter()
            .find(|(existing, _)| existing.id == request.id)
        {
            check_identity(existing, &request)?;
            return Ok(ServerResult::BranchSummary(status.clone()));
        }
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal)
            .clone();
        let lookup = request.clone();
        if let Some(session) = journal
            .call(move |store| store.replay_branch_summary(&lookup))
            .await
            .map_err(store_error)?
        {
            return Ok(ServerResult::BranchSummary(BranchSummaryStatus::Completed(
                Box::new(session),
            )));
        }
        if !start {
            return Ok(ServerResult::BranchSummary(
                BranchSummaryStatus::Interrupted,
            ));
        }
        if self.branch_summaries.owns_session(request.session_id)
            || self
                .active
                .values()
                .any(|run| run.session_id == request.session_id)
            || self.at_active_work_limit()
        {
            return Err(protocol(
                ErrorCode::Busy,
                "a branch summary or the active work limit prevents starting this summary",
            ));
        }

        let blobs = ephemeral
            .as_ref()
            .map_or(&self.blobs, |chat| &chat.blobs)
            .clone();
        let private = ephemeral.is_some();
        let policy = self.config.policy;
        let managed = self
            .config
            .managed_inference
            .as_ref()
            .map(|engine| engine.route(request.session_id));
        let external = self.config.provider.clone();
        let external_permit = self.admission.clone();
        let cancellation = Cancellation::new();
        let token = cancellation.clone();
        let candidate = request.clone();
        let task = self.branch_summaries.tasks.spawn(async move {
            let prepare = load_entries(&journal, &candidate);
            let entries = tokio::select! {
                biased;
                _ = token.cancelled() => return Ok(None),
                result = prepare => result?,
            };
            if entries.nodes.is_empty() {
                return Ok(None);
            }
            let (provider, permit, gate, _assignment) = match managed {
                Some(route) => (route.provider, route.permit, Some(route.gate), Some(route.assignment)),
                None => (external, external_permit, None, None),
            };
            let provider = if private { provider.without_cache_store() } else { provider };
            let _engine = gate.as_ref().map(|gate| gate.acquire()).transpose().map_err(|message| protocol(ErrorCode::Busy, message))?;
            let _permit = tokio::select! {
                biased;
                _ = token.cancelled() => return Ok(None),
                result = permit.acquire_owned() => result.map_err(|_| protocol(ErrorCode::Busy, "inference admission closed"))?,
            };
            if let Some(gate) = gate {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => return Ok(None),
                    result = gate.check_dispatch() => result.map_err(|message| protocol(ErrorCode::Busy, message))?,
                }
            }
            let summarization_cancel = compaction::Cancellation::default();
            let mut summarizer = OpenAiSummarizer(&provider);
            let summary = compaction::summarize_abandoned_branch(
                &entries.nodes,
                &blobs,
                policy,
                candidate.instructions.as_deref(),
                &mut summarizer,
                &summarization_cancel,
            );
            tokio::pin!(summary);
            let result = tokio::select! {
                biased;
                _ = token.cancelled() => {
                    summarization_cancel.cancel();
                    summary.await
                },
                result = &mut summary => result,
            };
            let mut result = result.map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()))?;
            if entries.omitted_older && let Some(summary) = &mut result {
                summary.push_str("\n\nEarlier entries from the abandoned branch fell outside the summary window.");
            }
            Ok(result)
        });
        if let Some(chat) = &ephemeral {
            chat.set_active(true);
        }
        self.branch_summaries.active.insert(
            request.id,
            ActiveSummary {
                ephemeral,
                request,
                cancel: cancellation,
                task: task.id(),
            },
        );
        Ok(ServerResult::BranchSummary(BranchSummaryStatus::Running))
    }
}

fn check_identity(
    existing: &BranchSummaryRequest,
    request: &BranchSummaryRequest,
) -> std::result::Result<(), ProtocolError> {
    if existing == request {
        Ok(())
    } else {
        Err(protocol(
            ErrorCode::Conflict,
            "branch summary command ID was used with different arguments",
        ))
    }
}

struct AbandonedEntries {
    nodes: Vec<ConversationNode>,
    omitted_older: bool,
}

async fn load_entries(
    journal: &JournalHandle,
    request: &BranchSummaryRequest,
) -> std::result::Result<AbandonedEntries, ProtocolError> {
    let candidate = request.clone();
    let plan = journal
        .call(move |store| store.prepare_branch_summary(&candidate))
        .await
        .map_err(store_error)?;
    let mut entries = Vec::new();
    let mut inline_bytes = 0usize;
    let mut cursor = plan.from;
    let session_id = request.session_id;
    while cursor.is_some() && cursor != plan.common_ancestor {
        let page = journal
            .call(move |store| {
                store.read_branch_summary_entries(session_id, cursor, plan.common_ancestor, 128)
            })
            .await
            .map_err(store_error)?;
        cursor = page.last().and_then(|last| last.parent);
        for node in page {
            let node_bytes = serde_json::to_vec(&node)
                .map_err(|error| protocol(ErrorCode::Internal, error.to_string()))?
                .len();
            inline_bytes = inline_bytes.saturating_add(node_bytes);
            // Pi fits the recent end of a divergent path when the entire branch
            // cannot fit. Keep bounded records here and expand verified blobs
            // incrementally inside the summarizer.
            if inline_bytes > MAX_INLINE_HISTORY_BYTES || entries.len() >= MAX_SOURCE_NODES {
                entries.reverse();
                return Ok(AbandonedEntries {
                    nodes: entries,
                    omitted_older: true,
                });
            }
            entries.push(node);
        }
    }
    entries.reverse();
    Ok(AbandonedEntries {
        nodes: entries,
        omitted_older: false,
    })
}
