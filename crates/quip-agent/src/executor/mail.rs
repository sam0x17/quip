use super::*;

const MAX_MAIL_BATCH: u32 = 8;
const MAX_MAIL_BATCH_BYTES: usize = quip_store::MAX_RECORD_BYTES / 2;

impl Executor {
    pub(super) async fn stage_pending_mail(
        &self,
        lease: RunLease,
        branch: &Branch,
    ) -> Result<bool, ExecutorError> {
        let (cursor, pending) = self
            .journal
            .pending_agent_context(branch.session_id, MAX_MAIL_BATCH)
            .await?;
        let mut items = Vec::new();
        // Leave space for the node, command and event envelopes.
        let mut remaining = MAX_MAIL_BATCH_BYTES - 1024;
        let mut through = cursor.consumed;
        for item in pending {
            let Some(bytes) = serialized_size(&item, remaining.saturating_sub(1)) else {
                break;
            };
            remaining -= bytes + 1;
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
