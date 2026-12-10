use super::{coordinated::ModelTool, *};

/// The most messages one mail node stages.
const MAIL_BATCH_ITEMS: u32 = 64;
/// The most bytes one mail node stages, half the journal record limit. A
/// smaller context window lowers it to 20% of the window, by the same
/// conservative estimate that decides when the context is compacted.
const MAIL_BATCH_BYTES: usize = 512 * 1024;
const _: () = assert!(MAIL_BATCH_BYTES <= quip_store::MAX_RECORD_BYTES / 2);
/// Update-only continuations a run makes before updates stop continuing it.
const UPDATE_ONLY_CONTINUATIONS: u8 = 4;

/// Tracks the continuations unread mail gives a run at its final boundary,
/// so two agents that only acknowledge each other cannot keep it going.
#[derive(Default)]
pub(super) struct Continuations {
    /// Consecutive update-only continuations that have ended.
    streak: u8,
    /// Whether the continuation in progress is still update-only: it staged
    /// only `update` mail, and the model sent nothing but `update` mail.
    current: Option<bool>,
}

impl Continuations {
    /// The final boundary the run reaches now.
    pub(super) fn boundary(&mut self) -> InputBoundary {
        match self.current.take() {
            Some(true) => self.streak = self.streak.saturating_add(1),
            Some(false) => self.streak = 0,
            None => {}
        }
        InputBoundary::Final {
            updates_continue: self.streak < UPDATE_ONLY_CONTINUATIONS,
        }
    }

    /// Unread mail continued the run.
    pub(super) fn continued(&mut self) {
        self.current = Some(true);
    }

    /// Queued user input continued the run.
    pub(super) fn steered(&mut self) {
        self.streak = 0;
    }

    fn staged(&mut self, items: &[AgentInboxItem]) {
        if items
            .iter()
            .any(|item| item.item.mail.kind != MailKind::Update)
        {
            self.interrupt();
        }
    }

    /// The model's response, before its tools run.
    pub(super) fn responded(&mut self, message: &Message) {
        let chatter = message.content.iter().all(|block| match block {
            ContentBlock::ToolCall {
                name, arguments, ..
            } => {
                matches!(ModelTool::named(name), Some(ModelTool::Send))
                    && arguments["kind"] == "update"
            }
            _ => true,
        });
        if !chatter {
            self.interrupt();
        }
    }

    fn interrupt(&mut self) {
        if let Some(current) = &mut self.current {
            *current = false;
        }
    }
}

impl Executor {
    /// Stage a contiguous prefix of the session's unread mail in one node,
    /// within the batch limits for a context window of `window` tokens. The
    /// first message is always staged; the rest wait for a later request.
    pub(super) async fn stage_pending_mail(
        &self,
        lease: RunLease,
        branch: &Branch,
        window: u64,
        continuations: &mut Continuations,
    ) -> Result<bool, ExecutorError> {
        let (cursor, pending) = self
            .journal
            .pending_agent_context(branch.session_id, MAIL_BATCH_ITEMS)
            .await?;
        let mut items = Vec::new();
        // Leave space for the node, command and event envelopes.
        let record = MAIL_BATCH_BYTES - 1024;
        let budget = usize::try_from(crate::compaction::bytes_within(window / 5))
            .unwrap_or(usize::MAX)
            .min(record);
        let mut used = 0;
        let mut through = cursor.consumed;
        for item in pending {
            let limit = if items.is_empty() { record } else { budget };
            let Some(bytes) = serialized_size(&item, limit.saturating_sub(used + 1)) else {
                break;
            };
            used += bytes + 1;
            if through.checked_add(1) != Some(item.item.sequence) {
                return Err(ExecutorError::Invariant(
                    "pending agent mail contains a sequence gap".into(),
                ));
            }
            through = item.item.sequence;
            items.push(item);
        }
        if items.is_empty() {
            if cursor.accepted > cursor.consumed {
                return Err(ExecutorError::Invariant(
                    "the next pending agent message cannot be loaded within the journal limit"
                        .into(),
                ));
            }
            return Ok(false);
        }
        if through > cursor.delivered {
            self.command(Command::MarkMailDelivered {
                session_id: branch.session_id,
                through,
            })
            .await?;
        }
        continuations.staged(&items);
        // Append and consume in one transaction. A failed append leaves the
        // delivered prefix unread. After a successful append, retries rebuild
        // this exact input from the branch instead of adding the batch again.
        self.append_with_mail(
            lease,
            branch,
            NodePayload::AgentMail { items },
            Some(MailConsumption {
                expected_consumed: cursor.consumed,
                through,
            }),
        )
        .await?;
        Ok(true)
    }
}
