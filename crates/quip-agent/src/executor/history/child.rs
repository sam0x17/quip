//! A parent's view of a direct child. Never follow tool output into
//! another chat, a mailbox, a review grant or a private working file.
use super::*;

// Bound each receipt lookup, including on long keyword searches.
pub(super) const PAGE: u32 = 64;

pub(super) fn denied() -> ToolError {
    ToolError::Refused("Only a direct child's history is available. Check agent_list.".into())
}

pub(super) fn target(args: &mut Value) -> Result<Option<AgentId>, ToolError> {
    // An explicit null or malformed target must never select this chat.
    args.as_object_mut()
        .and_then(|args| args.remove("agent_id"))
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|_| ToolError::Invalid("Use a child agent_id from agent_list.".into()))
        })
        .transpose()
}

impl Scan {
    pub(super) async fn load_activity(
        &mut self,
        executor: &Executor,
        page: &[ConversationNode],
        cancellation: &Cancellation,
    ) -> Result<(), ToolError> {
        self.activity.clear();
        if !self.args.matches_role(HistoryRole::Tool) || self.tools_seen == Some(RECENT_TOOLS) {
            return Ok(());
        }
        // Keep visiting earlier pages for edits, but do not fetch
        // receipts for rows that precede a pagination cursor.
        let page = if let Some(cursor) = &self.args.before {
            let Some(index) = page.iter().position(|node| node.id == cursor.id) else {
                return Ok(());
            };
            &page[index + 1..]
        } else {
            page
        };
        let calls: Vec<_> = page
            .iter()
            .filter_map(|node| match &node.payload {
                NodePayload::Message(message)
                    if message.role == Role::Tool
                        && self.args.id.as_ref().is_none_or(|id| node.id == id.node) =>
                {
                    message.tool_call_id.clone()
                }
                _ => None,
            })
            .collect();
        if calls.is_empty() {
            return Ok(());
        }
        // Only this session's receipts. Never load inherited tool details
        // or use the stored result body as a fallback for a missing receipt.
        let receipts = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(ToolError::Cancelled),
            result = executor.journal.checkpoint_tools(self.session, calls) => {
                result.map_err(|_| unavailable())?
            }
        };
        for receipt in receipts {
            let status = if receipt.uncertain {
                "outcome unknown"
            } else if receipt.job.is_some() {
                "moved to background"
            } else {
                match receipt.is_error {
                    Some(true) => "error",
                    Some(false) => "finished",
                    None => "outcome unavailable",
                }
            };
            let mut line = format!("{} · {status}", receipt.name);
            if let Some(code) = receipt.exit_code {
                line.push_str(&format!(" · exit {code}"));
            }
            self.activity.insert(receipt.call_id, line);
        }
        Ok(())
    }

    pub(super) fn add_activity(
        &mut self,
        id: NodeId,
        created_at: TimestampMs,
        message: Message,
        edit: Option<Vec<u8>>,
        secrets: Option<&SecretRedactor>,
    ) -> Result<(), ToolError> {
        // Never resurrect a deleted or replaced result. A controller
        // note appended to the original leaves the receipt valid.
        if let Some(bytes) = edit {
            let replacement: Option<Vec<ContentBlock>> =
                serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
            if !replacement.is_some_and(|body| appends_note(&message.content, &body)) {
                return Ok(());
            }
        }
        let mut line = message
            .tool_call_id
            .as_ref()
            .and_then(|call| self.activity.get(call))
            .cloned()
            .unwrap_or_else(|| "[Tool activity unavailable]".into());
        if let Some(secrets) = secrets {
            secrets.redact_string(&mut line);
        }
        if let Some(count) = &mut self.tools_seen {
            *count += 1;
        }
        self.scanned_bytes += line.len();
        self.add(id, created_at, HistoryRole::Tool, &line, json!({}))
    }
}
