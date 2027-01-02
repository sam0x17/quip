use super::*;

/// The most messages one mail node stages.
const MAIL_BATCH_ITEMS: u32 = 64;
/// The most bytes one mail node stages, half the journal record limit. A
/// smaller context window lowers it to 20% of the window, by the same
/// conservative estimate that decides when the context is compacted.
const MAIL_BATCH_BYTES: usize = 512 * 1024;
const _: () = assert!(MAIL_BATCH_BYTES <= quip_store::MAX_RECORD_BYTES / 2);
/// What the text of a format 2 or 3 node adds to each message beyond its
/// record: the header and the line that says how to reply.
const MAIL_ITEM_TEXT_BYTES: usize = 256;
/// What the text of a format 2 or 3 node adds once: the count, the
/// obligations and the authority line.
const MAIL_ENVELOPE_TEXT_BYTES: usize = 1024;
#[derive(PartialEq, Eq)]
pub(super) enum Staged {
    Empty,
    Messages,
    Redirect,
}

impl Executor {
    /// Stage one ordinary batch plus any quiet observations ahead of it.
    /// A long watch must not spend the request on old samples while its
    /// actual alert or completion notice is still waiting in the mailbox.
    pub(super) async fn stage_pending_mail(
        &self,
        lease: RunLease,
        branch: &Branch,
        window: u64,
        mut framing: Option<String>,
        staging: MailStaging,
    ) -> Result<Staged, ExecutorError> {
        let mut branch = branch.clone();
        let mut snapshot = None;
        // Leave space for the node, command and event envelopes.
        let record = MAIL_BATCH_BYTES - 1024;
        let budget = usize::try_from(crate::compaction::bytes_within(window / 5))
            .unwrap_or(usize::MAX)
            .min(record);
        let mut notice_budget = budget;
        loop {
            let (cursor, pending) = self
                .journal
                .pending_agent_context(branch.session_id, MAIL_BATCH_ITEMS)
                .await?;
            // Only drain what was already waiting when we took the permit.
            // A producer that keeps writing cannot delay dispatch indefinitely.
            let end = *snapshot.get_or_insert(cursor.accepted);
            let missing = pending.is_empty();
            let observations = pending
                .first()
                .is_some_and(|i| i.quiet_monitor_job().is_some());
            let mut items: Vec<AgentInboxItem> = Vec::new();
            let mut before_readings = false;
            let mut used = MAIL_ENVELOPE_TEXT_BYTES;
            let mut through = cursor.consumed;
            for item in pending {
                if item.item.sequence > end || (observations && item.quiet_monitor_job().is_none())
                {
                    break;
                }
                // Keep copies and reconciliation notes out of the sample
                // node so the model sees only the latest reading per job.
                // Scheduled wakes also arrive quietly, but carry a task.
                if !observations
                    && item.quiet_monitor_job().is_some()
                    && items
                        .iter()
                        .all(|i| i.quiet_status().is_some_and(MailEvent::quiet))
                {
                    before_readings = true;
                    break;
                }
                // A quiet-only node keeps all readings in history, but its
                // provider projection only needs the latest sample per job.
                let limit = if items.is_empty() || observations {
                    record
                } else {
                    budget
                };
                let Some(bytes) =
                    serialized_size(&item, limit.saturating_sub(used + 1 + MAIL_ITEM_TEXT_BYTES))
                else {
                    break;
                };
                used += bytes + 1 + MAIL_ITEM_TEXT_BYTES;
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
                    let sequence = cursor.consumed.saturating_add(1);
                    let issue = if missing {
                        "is missing"
                    } else {
                        "exceeds the journal size limit"
                    };
                    return Err(ExecutorError::Context(format!(
                        "Pending agent message {sequence} {issue}. Delivery stopped before that message. Check the mailbox before resuming."
                    )));
                }
                return Ok(Staged::Empty);
            }
            let redirected = items.iter().any(|i| i.item.mail.kind == MailKind::Redirect);
            if through > cursor.delivered {
                self.command(Command::MarkMailDelivered {
                    session_id: branch.session_id,
                    through,
                })
                .await?;
            }
            let envelope = self
                .journal
                .mail_envelope(branch.session_id, items.clone())
                .await?
                .map(|mut envelope| {
                    crate::clock::date_mail(&mut envelope.accepted);
                    envelope.staging = Some(staging);
                    Box::new(envelope)
                });
            // Append and consume in one transaction. A failed append leaves the
            // delivered prefix unread. After a successful append, retries rebuild
            // this exact input from the branch instead of adding the batch again.
            branch = self
                .append_with_mail(
                    lease,
                    &branch,
                    NodePayload::AgentMail {
                        items,
                        framing: framing.take(),
                        envelope,
                    },
                    Some(MailConsumption {
                        expected_consumed: cursor.consumed,
                        through,
                    }),
                )
                .await?;
            // Share one allowance across all passive prefixes. Alternating
            // large notices and samples cannot earn a fresh budget each time.
            if before_readings && used <= notice_budget {
                notice_budget -= used;
                continue;
            }
            if observations && through < end {
                continue;
            }
            return Ok(if redirected {
                Staged::Redirect
            } else {
                Staged::Messages
            });
        }
    }

    /// Before the first model request of a full turn: asks the model for
    /// each reply the chat owes to external mail that a one-turn answer run
    /// read but could not send, in a hidden note of its own. The note's ID
    /// derives from the chat and the mail, and its existence ends the
    /// obligation, so each reply is asked for once, also across restarts.
    /// The turn keeps the chat's permissions, tools and saved tool
    /// selection: the note grants nothing. The note ends the obligation also
    /// when this turn lacks the delivering service's tools, for good or only
    /// for now: Quip cannot tell which server delivered the mail, and a chat
    /// restricted from MCP would otherwise owe it forever. Returns whether it
    /// appended a note.
    pub(super) async fn restate_owed_replies(
        &self,
        lease: RunLease,
        branch: &Branch,
    ) -> Result<bool, ExecutorError> {
        let owed = self
            .journal
            .owed_external_replies(branch.session_id)
            .await?;
        let mut branch = branch.clone();
        for (mail, external) in &owed {
            let payload = NodePayload::CustomMessage {
                kind: EXTERNAL_REPLY.into(),
                content: vec![ContentBlock::text(crate::context::owed_reply_notice(
                    *mail, external,
                ))],
                display: false,
            };
            let id = quip_store::external_reply_node_id(branch.session_id, *mail);
            branch = self
                .append_node(lease, &branch, id, payload, None, None)
                .await?;
        }
        Ok(!owed.is_empty())
    }
}
