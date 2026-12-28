//! The branch must keep a tool group and its results together. Until then
//! keep the conversation on its original queue rows, outside the branch.

use super::*;
use serde::Deserialize;

/// A hidden controller message that follows replies made during a tool call.
pub const TOOL_DIALOGUE_CONTINUE: &str = "quip.tool_dialogue_continue";

const MAX_REPLY_BYTES: usize = 8192;

/// Prior exchanges in conversation order, then the next batch of steering.
#[derive(Clone, Debug)]
pub struct ToolDialogue {
    pub exchanges: Vec<Message>,
    /// Compare the exact submitted text, expansions and attachments at commit.
    pub inputs: Vec<QueuedInput>,
    pub pending: Vec<(NodeId, Message)>,
}

/// Every input in a delivered batch has a marker. Only the last has text.
#[derive(Default, Serialize, Deserialize)]
struct Reply {
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usage: Option<TokenUsage>,
}

impl Reply {
    fn from_message(message: &Message) -> Result<Self> {
        if message.role == Role::Assistant
            && message.tool_call_id.is_none()
            && let [ContentBlock::Text { text, item: None }] = message.content.as_slice()
            && text.len() <= MAX_REPLY_BYTES
            && !text.trim().is_empty()
            && !text.contains('\0')
        {
            return Ok(Self {
                text: text.clone(),
                model: message.model.clone(),
                usage: message.usage.clone(),
            });
        }
        Err(StoreError::Invalid(
            "A reply during a tool call must be a short assistant text message.".into(),
        ))
    }

    fn into_message(self) -> Option<Message> {
        if self.text.is_empty() {
            return None;
        }
        Some(Message {
            model: self.model,
            usage: self.usage,
            ..Message::text(Role::Assistant, self.text)
        })
    }
}

#[derive(Deserialize)]
struct Answered {
    #[serde(flatten)]
    input: QueuedInput,
    reply_during_tool: Reply,
}

impl Store {
    /// Read the active invocation and its chat together. Reading a draft
    /// never prevents an edit or consumes an input.
    pub fn tool_dialogue(
        &self,
        lease: RunLease,
        tool: ToolInvocationId,
        delivery: QueueDelivery,
    ) -> Result<Option<ToolDialogue>> {
        let tx = self.connection.unchecked_transaction()?;
        let Some(run) = active(&tx, lease, tool)? else {
            return Ok(None);
        };
        let inputs = batch(&tx, &run, false, delivery)?;
        if inputs.is_empty() {
            return Ok(None);
        }
        let exchanges = exchanges(&tx, run.branch_id)?
            .into_iter()
            .map(|(_, message)| message)
            .collect();
        let pending = inputs
            .iter()
            .cloned()
            .map(|input| {
                Ok((
                    input.id,
                    bodies::message(input, self.queue_blobs.as_deref())?,
                ))
            })
            .collect::<Result<_>>()?;
        Ok(Some(ToolDialogue {
            exchanges,
            inputs,
            pending,
        }))
    }

    /// Save one answer only if it still belongs to the current batch.
    /// Completion, pause, edits and another answer can all win the race.
    pub fn answer_during_tool(
        &mut self,
        lease: RunLease,
        tool: ToolInvocationId,
        delivery: QueueDelivery,
        expected: &[QueuedInput],
        reply: &Message,
        now: TimestampMs,
    ) -> Result<bool> {
        let Some(last) = expected.last() else {
            return Ok(false);
        };
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(run) = active(&tx, lease, tool)? else {
            return Ok(false);
        };
        let inputs = batch(&tx, &run, false, delivery)?;
        // Extra messages queued while the model was thinking belong to
        // its next request. An edit or withdrawal invalidates this reply.
        if !inputs.starts_with(expected) {
            return Ok(false);
        }
        let answer = json(&Reply::from_message(reply)?)?;
        let marker = json(&Reply::default())?;
        let branch = run.branch_id.to_string();
        for input in expected {
            let id = input.id;
            let record = if id == last.id { &answer } else { &marker };
            if tx.execute(
                "UPDATE queued_inputs SET record = json_set(record, '$.reply_during_tool', json(?3))
                 WHERE branch_id = ?1 AND id = ?2 AND priority = 0
                   AND json_type(record, '$.reply_during_tool') IS NULL",
                params![branch, id.to_string(), record],
            )? != 1 {
                return Err(StoreError::Corrupt("queued message ID mismatch".into()));
            }
        }
        // Count the actual encoded rows, including escaping and metadata.
        // On overflow roll back the entire batch for normal delivery.
        let bytes: i64 = tx.query_row(
            "SELECT SUM(length(CAST(record AS BLOB))) FROM queued_inputs WHERE branch_id = ?1",
            [branch],
            |row| row.get(0),
        )?;
        if bytes > QUEUE_RECORD_BUDGET as i64 {
            return Ok(false);
        }
        changed(&tx, run.session_id, run.branch_id, now)?;
        crate::txn::commit(tx, "input.answer_during_tool", self.path.as_deref())?;
        Ok(true)
    }
}

fn active(c: &Connection, lease: RunLease, tool: ToolInvocationId) -> Result<Option<Run>> {
    let run = match commands::executing_run(c, lease, false) {
        Ok(run) => run,
        Err(StoreError::Conflict(_) | StoreError::NotFound { .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    if run.pause_requested
        || session(c, run.session_id)?.archived
        || agents::answer_record(c, run.id)?.is_some()
        || workspace::waiting(c, run.branch_id)?
        || !c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tools WHERE id = ?1 AND run_id = ?2 AND state = 'started')",
            params![tool.to_string(), run.id.to_string()],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(None);
    }
    Ok(Some(run))
}

pub(crate) fn has_answers(c: &Connection, branch: BranchId) -> Result<bool> {
    Ok(enabled(c)?
        && c.query_row(
            "SELECT EXISTS(SELECT 1 FROM queued_inputs WHERE branch_id = ?1
               AND priority = 0 AND json_type(record, '$.reply_during_tool') IS NOT NULL)",
            [branch.to_string()],
            |row| row.get(0),
        )?)
}

fn exchanges(c: &Connection, branch: BranchId) -> Result<Vec<(Option<NodeId>, Message)>> {
    let answered: Vec<Answered> = records(
        c,
        "SELECT record FROM queued_inputs WHERE branch_id = ?1 AND priority = 0
           AND json_type(record, '$.reply_during_tool') IS NOT NULL ORDER BY ordinal",
        [branch.to_string()],
    )?;
    let mut messages = Vec::new();
    for item in answered {
        // The input and attachments were verified when preparing the reply.
        // Keep those references even if an attachment later disappears.
        let id = item.input.id;
        let user = item
            .input
            .into_message()
            .ok_or_else(|| StoreError::Corrupt("invalid delivered input".into()))?;
        messages.push((Some(id), user));
        if let Some(reply) = item.reply_during_tool.into_message() {
            messages.push((None, reply));
        }
    }
    if messages
        .last()
        .is_some_and(|(_, message)| message.role != Role::Assistant)
    {
        return Err(StoreError::Corrupt(
            "missing reply to delivered input".into(),
        ));
    }
    Ok(messages)
}

/// The caller owns the branch and emits one queue change for the delivery.
/// These replies did not finish the turn or answer the run's staged mail.
/// Append the validated history directly to avoid both transitions.
pub(super) fn append(c: &Connection, run: &Run, now: TimestampMs) -> Result<bool> {
    if !has_answers(c, run.branch_id)? {
        return Ok(false);
    }
    let mut chat = commands::writable_session(c, run.session_id)?;
    let mut branch = commands::own_branch(c, run.session_id, run.branch_id)?;
    legacy_import::require_editable(c, &branch)?;
    if commands::has_unsettled(c, run.id)?
        || !user_shell::open_tool_calls(c, branch.head)?.is_empty()
    {
        return Err(StoreError::Conflict("The tool group is still open.".into()));
    }
    for (source, message) in exchanges(c, run.branch_id)? {
        if let Some(id) = source {
            remove_input(c, run.branch_id, id)?;
        }
        let id = source.unwrap_or_default();
        user_shell::require_unreserved(c, id)?;
        let node = ConversationNode {
            id,
            session_id: chat.id,
            branch_id: branch.id,
            parent: branch.head,
            payload: NodePayload::Message(message),
            created_at: now,
            step_ms: None,
        };
        commands::validate_content(&node.payload)?;
        commands::append_node(c, &mut chat, &mut branch, &node)?;
    }
    commands::apply(
        c,
        &Command::AppendNode {
            session_id: chat.id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            id: NodeId::new(),
            payload: NodePayload::CustomMessage {
                kind: TOOL_DIALOGUE_CONTINUE.into(),
                content: vec![ContentBlock::text(
                    "You already replied to the preceding messages while a tool was running. Continue the task using those messages and the actual tool results.",
                )],
                display: false,
            },
            lease: Some(run.lease()),
            consume_mail: None,
        },
        now,
    )?;
    Ok(true)
}
