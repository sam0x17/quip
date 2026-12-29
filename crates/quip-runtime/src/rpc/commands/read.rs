//! The read commands: chat state, messages, entries, the tree, models,
//! statistics, commands, the queue and stored blobs. Each runs on a general
//! connection, so cancelling one closes that connection and nothing else.

use super::{Data, Outcome, fields};
use crate::rpc::{
    Shared,
    hydrate::{blob_bodies, chat, chat_models},
    pool::Lease,
    shape::{self, Bodies, Shaper},
    unexpected,
};
use quip_types::{
    BlobRef, BranchId, ChatModel, ClientAction, ContentBlock, ContextMessage, ConversationNode,
    MAX_BLOB_CHUNK_BYTES, Message, NodeId, NodePayload, Role, RunState, ServerResult, SessionId,
    TextBlobKind, ThinkingLevel, TokenUsage, TurnPhase,
    rpc::{MAX_RPC_OUTPUT_RECORD_BYTES, RpcBlobRef, RpcError, RpcErrorCode},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{collections::HashMap, fmt::Write, path::Path, sync::Arc};

/// Records read per daemon page.
const PAGE: u32 = 256;
/// Attempts at reading a context that keeps changing between its pages.
const CONTEXT_ATTEMPTS: usize = 3;

const PAGING_HINT: &str = "read it in pages with limit and offset, or with blobs \"ref\"";

/// How a result shows stored text and images.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Blobs {
    /// Inline, as upstream shows everything.
    #[default]
    Inline,
    /// As references `read_blob` reads.
    Ref,
}

fn too_large(what: &str, hint: &str) -> RpcError {
    RpcError::new(
        RpcErrorCode::TooLarge,
        format!(
            "{what} are larger than the {} MiB record limit; {hint}",
            MAX_RPC_OUTPUT_RECORD_BYTES / (1024 * 1024)
        ),
    )
}

async fn catalog(lease: &mut Lease) -> Result<Vec<ChatModel>, RpcError> {
    match lease.request(ClientAction::ListChatModels).await? {
        ServerResult::ChatModelCatalog(catalog) => Ok(catalog.models),
        _ => Err(unexpected("model catalog")),
    }
}

/// `get_state`: the upstream keys, then Quip's.
pub(super) async fn get_state(shared: &Arc<Shared>) -> Outcome {
    let pool = shared.pool();
    let binding = &pool.binding;
    let session_id = binding.session_id;
    let mut lease = pool.general().await?;
    let (session, branch) = chat(&mut lease, session_id).await?;
    let ServerResult::ActiveRun(run) = lease
        .request(ClientAction::GetActiveRun { session_id })
        .await?
    else {
        return Err(unexpected("run"));
    };
    let ServerResult::QueuedInputs(queued) = lease
        .request(ClientAction::GetQueuedInputs {
            session_id,
            branch_id: branch.id,
        })
        .await?
    else {
        return Err(unexpected("queue"));
    };
    let models = chat_models(&mut lease, session_id).await?;
    let working = run
        .as_ref()
        .filter(|run| matches!(run.state, RunState::Running | RunState::Waiting));
    // The phase alone: the preview's one-time notices stay due for the
    // event stream, which shows them.
    let compacting = match working {
        Some(run) => matches!(
            lease
                .request(ClientAction::GetTurnPhase { run_id: run.id })
                .await?,
            ServerResult::TurnPhase(Some(TurnPhase::Compacting))
        ),
        None => false,
    };
    let ServerResult::GoalCard(goal) = lease
        .request(ClientAction::GetGoalCard { session_id })
        .await?
    else {
        return Err(unexpected("goal"));
    };
    let message_count = shared
        .hydrator
        .message_count(&mut lease, session_id, &branch)
        .await?;
    drop(lease);
    let display = &models.display;
    let mut state = Map::new();
    if let Some(model) = models.models.iter().find(|model| model.id == display.model) {
        state.insert("model".into(), shape::model(model));
    }
    let thinking = ThinkingLevel::parse(&display.thinking).unwrap_or(ThinkingLevel::Off);
    state.insert("thinkingLevel".into(), thinking.as_str().into());
    state.insert("isStreaming".into(), working.is_some().into());
    let compacting = compacting || shared.jobs.compacting(session_id);
    state.insert("isCompacting".into(), compacting.into());
    if let Some(preferences) = models.turn_preferences {
        state.insert("steeringMode".into(), json!(preferences.steering));
        state.insert("followUpMode".into(), json!(preferences.follow_up));
        state.insert("autoRetryEnabled".into(), preferences.auto_retry.into());
    } else {
        // Compatibility with daemons that predate the live values.
        let defaults = quip_types::QueueModes::default();
        state.insert("steeringMode".into(), json!(defaults.steering));
        state.insert("followUpMode".into(), json!(defaults.follow_up));
    }
    state.insert("sessionFile".into(), Value::Null);
    state.insert("sessionId".into(), session.id.to_string().into());
    if !session.name.is_empty() {
        state.insert("sessionName".into(), session.name.clone().into());
    }
    state.insert(
        "autoCompactionEnabled".into(),
        display.automatic_compaction.into(),
    );
    state.insert("messageCount".into(), message_count.into());
    state.insert(
        "pendingMessageCount".into(),
        queued
            .iter()
            .filter(|item| item.reply_during_tool.is_none())
            .count()
            .into(),
    );
    state.insert("cwd".into(), session.cwd.into());
    state.insert("branchId".into(), branch.id.to_string().into());
    state.insert("ephemeral".into(), binding.ephemeral_chat().into());
    state.insert("archived".into(), session.archived.into());
    state.insert(
        "runState".into(),
        run.as_ref().map_or(Value::Null, |run| {
            serde_json::to_value(run.state).expect("states serialize")
        }),
    );
    state.insert(
        "runId".into(),
        run.as_ref()
            .map_or(Value::Null, |run| run.id.to_string().into()),
    );
    state.insert(
        "goal".into(),
        goal.map_or(
            Value::Null,
            |goal| json!({"objective": goal.objective, "status": goal.status}),
        ),
    );
    state.insert("contextTokens".into(), display.context_tokens.into());
    state.insert("eventCursor".into(), binding.cursor().into());
    // The revisions `expectedRevision` names: the chat's, for renames and
    // deletion, and its model settings', for model changes.
    state.insert("sessionRevision".into(), session.metadata_revision.into());
    state.insert("modelRevision".into(), models.preferences.revision.into());
    Ok(Data::Value(state.into()))
}

/// `get_available_models`, which needs no chat.
pub(super) async fn get_available_models(shared: &Arc<Shared>) -> Outcome {
    let mut lease = shared.pool().general_without_chat().await?;
    let models: Vec<_> = catalog(&mut lease)
        .await?
        .iter()
        .map(shape::model)
        .collect();
    Ok(Data::Value(json!({ "models": models })))
}

pub(super) async fn get_available_thinking_levels(shared: &Arc<Shared>) -> Outcome {
    let pool = shared.pool();
    let mut lease = pool.general().await?;
    let state = chat_models(&mut lease, pool.binding.session_id).await?;
    let model = state
        .models
        .iter()
        .find(|model| model.id == state.display.model);
    Ok(Data::Value(
        json!({ "levels": shape::thinking_levels(model) }),
    ))
}

/// A page of the active path, newest first, before `before`.
async fn path_page(
    lease: &mut Lease,
    branch_id: BranchId,
    before: Option<NodeId>,
) -> Result<Vec<ConversationNode>, RpcError> {
    match lease
        .request(ClientAction::ReadBranch {
            branch_id,
            before,
            limit: PAGE,
            compact: false,
        })
        .await?
    {
        ServerResult::Nodes(nodes) => Ok(nodes),
        _ => Err(unexpected("history")),
    }
}

/// Where the next older page of the active path starts, or `None` at its
/// root.
fn older(page: &[ConversationNode]) -> Option<NodeId> {
    page.last()
        .filter(|node| node.parent.is_some())
        .map(|node| node.id)
}

/// `get_session_stats`. Only a reply with a measured prompt can report the
/// size of the context after a checkpoint. Totals cover the entire chat.
pub(super) async fn get_session_stats(shared: &Arc<Shared>) -> Outcome {
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    let (session, branch) = chat(&mut lease, session_id).await?;
    let ServerResult::SessionStats(stats) = lease
        .request(ClientAction::GetSessionStats {
            session_id,
            aggregate_only: false,
        })
        .await?
    else {
        return Err(unexpected("statistics"));
    };
    let models = chat_models(&mut lease, session_id).await?;
    let mut before = None;
    let used = 'path: loop {
        let page = path_page(&mut lease, branch.id, before).await?;
        for node in &page {
            match &node.payload {
                NodePayload::Compaction { .. } => break 'path None,
                NodePayload::Message(Message {
                    role: Role::Assistant,
                    usage: Some(usage),
                    model,
                    ..
                }) => {
                    let prompt = usage.prompt(TokenUsage::cache_apart_for(model.as_deref()));
                    if prompt > 0 {
                        break 'path Some(prompt.saturating_add(usage.output));
                    }
                }
                _ => {}
            }
        }
        match older(&page) {
            Some(next) => before = Some(next),
            // Keep the initial zero reading for a chat without a checkpoint.
            None => break Some(0),
        }
    };
    drop(lease);
    let mut data = json!({
        "sessionFile": null,
        "sessionId": session.id.to_string(),
        "userMessages": stats.user_messages,
        "assistantMessages": stats.assistant_messages,
        "toolCalls": stats.tool_calls,
        "toolResults": stats.tool_results,
        "totalMessages": stats.total_messages,
        "tokens": shape::tokens(&stats.usage),
        "cost": stats.cost_usd,
    });
    let window = models.display.context_tokens;
    if window > 0 {
        data["contextUsage"] = json!({
            "tokens": used,
            "contextWindow": window,
            "percent": used.map(|tokens| tokens as f64 / window as f64 * 100.0),
        });
    }
    Ok(Data::Value(data))
}

/// The text blocks of messages, stored text included, which
/// [`text_of`] joins.
fn text_blocks<'a>(
    contents: impl IntoIterator<Item = &'a [ContentBlock]>,
) -> impl Iterator<Item = &'a ContentBlock> {
    contents.into_iter().flatten().filter(|block| {
        matches!(
            block,
            ContentBlock::Text { .. }
                | ContentBlock::TextBlob {
                    kind: TextBlobKind::Text,
                    ..
                }
        )
    })
}

/// Reads the stored text of messages whole, failing with `too_large` before
/// reading anything when their text together exceeds the record limit.
pub(super) async fn stored_text(
    lease: &mut Lease,
    contents: &[&[ContentBlock]],
    what: &str,
    hint: &str,
) -> Result<HashMap<String, Vec<u8>>, RpcError> {
    let bytes = text_blocks(contents.iter().copied()).fold(0_u64, |bytes, block| {
        bytes.saturating_add(match block {
            ContentBlock::Text { text, .. } => text.len() as u64,
            ContentBlock::TextBlob { source, .. } => source.byte_length,
            _ => 0,
        })
    });
    if bytes > MAX_RPC_OUTPUT_RECORD_BYTES as u64 {
        return Err(too_large(what, hint));
    }
    let sources: Vec<&BlobRef> = text_blocks(contents.iter().copied())
        .filter_map(|block| match block {
            ContentBlock::TextBlob { source, .. } => Some(source),
            _ => None,
        })
        .collect();
    blob_bodies(lease, sources, [], MAX_RPC_OUTPUT_RECORD_BYTES as u64, hint).await
}

/// A message's text blocks joined without a separator, as the upstream
/// `contentText(content, "")`, with stored text from `bodies`.
pub(super) fn text_of(content: &[ContentBlock], bodies: &HashMap<String, Vec<u8>>) -> String {
    let mut text = String::new();
    for block in text_blocks([content]) {
        match block {
            ContentBlock::Text { text: part, .. } => text.push_str(part),
            ContentBlock::TextBlob { source, .. } => {
                if let Some(body) = bodies.get(&source.sha256) {
                    text.push_str(&String::from_utf8_lossy(body));
                }
            }
            _ => {}
        }
    }
    text
}

/// `get_fork_messages`: the user messages with text on every branch of the
/// chat, in the order they were appended, as upstream lists its session's entries.
pub(super) async fn get_fork_messages(shared: &Arc<Shared>) -> Outcome {
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    let hint = "read them with get_entries in pages with since and limit, or with blobs \"ref\"";
    let mut prompts = Vec::new();
    let mut bytes = 0_u64;
    let mut after = None;
    loop {
        let ServerResult::SessionNodes(page) = lease
            .request(ClientAction::ReadSessionNodes {
                session_id,
                after,
                limit: PAGE,
            })
            .await?
        else {
            return Err(unexpected("nodes"));
        };
        let Some(last) = page.last() else { break };
        after = Some(last.id);
        for node in page {
            if let NodePayload::Message(Message {
                role: Role::User,
                content,
                ..
            }) = node.payload
            {
                // Bounded as the page is read, so a long chat's prompts are
                // never all held before the limit is checked.
                bytes = bytes.saturating_add(
                    serde_json::to_vec(&content).map_or(0, |json| json.len() as u64),
                );
                if bytes > MAX_RPC_OUTPUT_RECORD_BYTES as u64 {
                    return Err(too_large("The chat's prompts", hint));
                }
                prompts.push((node.id, content));
            }
        }
    }
    let contents: Vec<&[ContentBlock]> = prompts
        .iter()
        .map(|(_, content)| content.as_slice())
        .collect();
    let bodies = stored_text(&mut lease, &contents, "The chat's prompts", hint).await?;
    drop(lease);
    let messages: Vec<Value> = prompts
        .iter()
        .filter_map(|(id, content)| {
            let text = text_of(content, &bodies);
            (!text.is_empty()).then(|| json!({"entryId": id.to_string(), "text": text}))
        })
        .collect();
    Ok(Data::Value(json!({ "messages": messages })))
}

/// Whether the upstream `getLastAssistantText` sees text in a reply: a text block
/// that is not blank. Stored text counts unless its preview, which holds all
/// of a short text, is blank.
fn has_text(content: &[ContentBlock]) -> bool {
    content.iter().any(|block| match block {
        ContentBlock::Text { text, .. } => !text.trim().is_empty(),
        ContentBlock::TextBlob {
            source,
            preview,
            kind: TextBlobKind::Text,
            ..
        } => !preview.trim().is_empty() || source.byte_length > preview.len() as u64,
        _ => false,
    })
}

/// The content of a node `get_last_assistant_text` stops at: a reply that
/// ended normally, the upstream `stopReason` `stop`, even without text, or any other
/// reply with text. As in upstream, a reply that only calls tools, and one stopped
/// or failed before it wrote text, are passed over.
fn last_reply(payload: &NodePayload) -> Option<&[ContentBlock]> {
    let (content, stopped) = match payload {
        NodePayload::Message(message) if message.role == Role::Assistant => (
            &message.content,
            !message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. })),
        ),
        NodePayload::InterruptedAssistant { content, .. } => (content, false),
        _ => return None,
    };
    (stopped || has_text(content)).then_some(content.as_slice())
}

/// `get_last_assistant_text`: the text of the newest reply on the active
/// path that [`last_reply`] accepts, trimmed, or null when it has none.
pub(super) async fn get_last_assistant_text(shared: &Arc<Shared>) -> Outcome {
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    let (_, branch) = chat(&mut lease, session_id).await?;
    let mut before = None;
    let reply = 'path: loop {
        let page = path_page(&mut lease, branch.id, before).await?;
        for node in &page {
            if let Some(content) = last_reply(&node.payload) {
                break 'path Some(content.to_vec());
            }
        }
        match older(&page) {
            Some(next) => before = Some(next),
            None => break None,
        }
    };
    let text = match reply {
        Some(content) => {
            let bodies = stored_text(
                &mut lease,
                &[content.as_slice()],
                "The reply's text",
                "read it with get_entries and blobs \"ref\", then read_blob",
            )
            .await?;
            text_of(&content, &bodies)
        }
        None => String::new(),
    };
    let text = text.trim();
    Ok(Data::Value(json!({
        "text": if text.is_empty() { Value::Null } else { text.into() }
    })))
}

/// `get_commands`: extension commands, prompt templates and skills.
/// Keep extension commands for the check of a `/` message.
pub(super) async fn get_commands(shared: &Arc<Shared>) -> Outcome {
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    let (session, _) = chat(&mut lease, session_id).await?;
    let ServerResult::SessionResources(resources) = lease
        .request(ClientAction::GetSessionResources { session_id })
        .await?
    else {
        return Err(unexpected("resources"));
    };
    let ServerResult::ExtensionCommands(extensions) = lease
        .request(ClientAction::ListExtensionCommands {
            session_id,
            reload: false,
        })
        .await?
    else {
        return Err(unexpected("extension commands"));
    };
    // A `/` message is checked against this list.
    shared
        .command_list
        .keep(pool.binding.generation, &extensions);
    let mut commands = Vec::new();
    for command in extensions.commands {
        commands.push(json!({
            "name": command.name,
            "description": command.description,
            "source": "extension",
            "sourceInfo": {
                "source": "extension",
                "scope": "user",
                "origin": "top-level",
                "extension": command.extension,
            },
        }));
    }
    let cwd = Path::new(&session.cwd);
    for template in resources.templates {
        let scope = match template.scope {
            Some(quip_types::ResourceScope::Path) => "temporary",
            Some(quip_types::ResourceScope::Project) => "project",
            Some(quip_types::ResourceScope::User) => "user",
            None if Path::new(&template.path).starts_with(cwd) => "project",
            None => "user",
        };
        commands.push(json!({
            "name": template.name,
            "description": template.description,
            "source": "prompt",
            "sourceInfo": {
                "path": template.path,
                "source": "local",
                "scope": scope,
                "origin": "top-level",
            },
        }));
    }
    for skill in resources.skills {
        let scope = match skill.scope {
            quip_types::ResourceScope::Project => "project",
            quip_types::ResourceScope::User => "user",
            quip_types::ResourceScope::Path => "temporary",
        };
        commands.push(json!({
            "name": format!("skill:{}", skill.name),
            "description": skill.description,
            "source": "skill",
            "sourceInfo": {
                "path": skill.path,
                "source": skill.package.as_deref().unwrap_or("local"),
                "scope": scope,
                "origin": "top-level",
            }
        }));
    }
    Ok(Data::Value(json!({ "commands": commands })))
}

/// `get_queue`: the queued steering and follow-up messages, as previews of
/// up to 256 characters.
pub(super) async fn get_queue(shared: &Arc<Shared>) -> Outcome {
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    let (_, branch) = chat(&mut lease, session_id).await?;
    let ServerResult::QueuedInputs(queued) = lease
        .request(ClientAction::GetQueuedInputs {
            session_id,
            branch_id: branch.id,
        })
        .await?
    else {
        return Err(unexpected("queue"));
    };
    Ok(Data::Value(shape::queue(queued)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessagePage {
    #[serde(default)]
    offset: u32,
    limit: Option<u32>,
    #[serde(default)]
    blobs: Blobs,
}

/// The context's messages `offset..offset + limit`, from one context
/// revision, read again from the start when it moves between pages.
async fn context_messages(
    shared: &Shared,
    lease: &mut Lease,
    session_id: SessionId,
    offset: u32,
    limit: u32,
) -> Result<Vec<ContextMessage>, RpcError> {
    let end = offset.saturating_add(limit);
    'attempt: for _ in 0..CONTEXT_ATTEMPTS {
        let mut messages = Vec::new();
        let mut key = None;
        let mut at = offset;
        loop {
            let ServerResult::Context(page) = lease
                .request(ClientAction::ReadContext {
                    session_id,
                    offset: at,
                    limit: PAGE.min(end - at),
                })
                .await?
            else {
                return Err(unexpected("context page"));
            };
            let this = (page.branch_id, page.context_revision);
            if key.is_some_and(|key| key != this) {
                continue 'attempt;
            }
            key = Some(this);
            shared
                .hydrator
                .remember(page.branch_id, page.context_revision, page.total);
            at = at.saturating_add(page.messages.len() as u32);
            let done = page.messages.is_empty() || at >= end || at >= page.total;
            messages.extend(page.messages);
            if done {
                return Ok(messages);
            }
        }
    }
    Err(RpcError::new(
        RpcErrorCode::Conflict,
        "The chat kept changing while its messages were read; send get_messages again",
    ))
}

/// `get_messages`: the model's context, as the upstream `AgentMessage` values,
/// oldest first. `offset` and `limit` page it; `blobs: "ref"` leaves stored
/// text and images as references.
pub(super) async fn get_messages(shared: &Arc<Shared>, record: Value) -> Outcome {
    let page: MessagePage = fields("get_messages", record)?;
    let pool = shared.pool();
    let mut lease = pool.general().await?;
    let limit = page.limit.unwrap_or(u32::MAX);
    let messages = if limit == 0 {
        Vec::new()
    } else {
        context_messages(
            shared,
            &mut lease,
            pool.binding.session_id,
            page.offset,
            limit,
        )
        .await?
    };
    let models = catalog(&mut lease).await?;
    let bodies = match page.blobs {
        Blobs::Ref => Bodies::references(),
        Blobs::Inline => Bodies::inline(
            blob_bodies(
                &mut lease,
                messages
                    .iter()
                    .flat_map(|message| &message.message.content)
                    .filter_map(shape::inline_blobs),
                [],
                MAX_RPC_OUTPUT_RECORD_BYTES as u64,
                PAGING_HINT,
            )
            .await?,
        ),
    };
    drop(lease);
    let mut shaper = Shaper::new(&models, &bodies);
    let messages: Vec<Value> = messages
        .iter()
        .map(|message| shaper.message(&message.message, message.created_at))
        .collect();
    Ok(Data::Value(json!({ "messages": messages })))
}

/// The chat's nodes after `after` in the order they were appended, at most
/// `limit` of them, stopping with `too_large` before holding more than a
/// record could carry. `None` when `after` is not one of the chat's nodes.
async fn session_nodes(
    lease: &mut Lease,
    session_id: SessionId,
    mut after: Option<NodeId>,
    limit: u32,
    hint: &str,
) -> Result<Option<Vec<ConversationNode>>, RpcError> {
    let mut nodes = Vec::new();
    let mut bytes = 0_usize;
    while (nodes.len() as u32) < limit {
        let page = match lease
            .request(ClientAction::ReadSessionNodes {
                session_id,
                after,
                limit: PAGE.min(limit - nodes.len() as u32),
            })
            .await
        {
            Ok(ServerResult::SessionNodes(page)) => page,
            Ok(_) => return Err(unexpected("nodes")),
            Err(error) if error.code == RpcErrorCode::NotFound && nodes.is_empty() => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let Some(last) = page.last() else { break };
        after = Some(last.id);
        for node in &page {
            bytes = bytes
                .saturating_add(serde_json::to_vec(&node.payload).map_or(0, |json| json.len()));
        }
        if bytes > MAX_RPC_OUTPUT_RECORD_BYTES {
            return Err(too_large("The chat's entries", hint));
        }
        nodes.extend(page);
    }
    Ok(Some(nodes))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntryPage {
    since: Option<String>,
    limit: Option<u32>,
    #[serde(default)]
    blobs: Blobs,
}

async fn entry_bodies(
    lease: &mut Lease,
    nodes: &[ConversationNode],
    blobs: Blobs,
    hint: &str,
) -> Result<Bodies, RpcError> {
    Ok(match blobs {
        Blobs::Ref => Bodies::references(),
        Blobs::Inline => Bodies::inline(
            blob_bodies(
                lease,
                nodes
                    .iter()
                    .flat_map(|node| shape::node_blocks(&node.payload))
                    .filter_map(shape::inline_blobs),
                nodes
                    .iter()
                    .flat_map(|node| shape::section_blobs(&node.payload)),
                MAX_RPC_OUTPUT_RECORD_BYTES as u64,
                hint,
            )
            .await?,
        ),
    })
}

/// `get_entries`: every node of the chat, on every branch, as the upstream session
/// entries in the order they were appended. `since` names the last entry the
/// client has; `limit` bounds the page.
pub(super) async fn get_entries(shared: &Arc<Shared>, record: Value) -> Outcome {
    let page: EntryPage = fields("get_entries", record)?;
    let not_found =
        |since: &str| RpcError::new(RpcErrorCode::NotFound, format!("Entry not found: {since}"));
    let after = match &page.since {
        None => None,
        Some(since) => Some(since.parse::<NodeId>().map_err(|_| not_found(since))?),
    };
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    let hint = "read them in pages with since and limit, or with blobs \"ref\"";
    let Some(nodes) = session_nodes(
        &mut lease,
        session_id,
        after,
        page.limit.unwrap_or(u32::MAX),
        hint,
    )
    .await?
    else {
        return Err(not_found(page.since.as_deref().unwrap_or_default()));
    };
    let (_, branch) = chat(&mut lease, session_id).await?;
    let models = catalog(&mut lease).await?;
    let bodies = entry_bodies(&mut lease, &nodes, page.blobs, hint).await?;
    drop(lease);
    let mut shaper = Shaper::new(&models, &bodies);
    let entries: Vec<Value> = nodes.iter().map(|node| shaper.entry(node)).collect();
    Ok(Data::Value(json!({
        "entries": entries,
        "leafId": branch.head.map(|head| head.to_string()),
    })))
}

#[derive(Deserialize)]
struct TreeOptions {
    #[serde(default)]
    blobs: Blobs,
}

/// `get_tree`: the chat's nodes as the upstream tree of `{entry, children, label?,
/// labelTimestamp?}`, children oldest first. A long chat nests deeply, so the
/// result is written as text without recursion.
pub(super) async fn get_tree(shared: &Arc<Shared>, record: Value) -> Outcome {
    let TreeOptions { blobs } = fields("get_tree", record)?;
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    let hint = "use get_entries with since and limit, or blobs \"ref\"";
    let nodes = session_nodes(&mut lease, session_id, None, u32::MAX, hint)
        .await?
        .unwrap_or_default();
    let mut labels = HashMap::new();
    let mut after = None;
    let leaf = loop {
        let ServerResult::SessionTree(page) = lease
            .request(ClientAction::ReadSessionTree {
                session_id,
                after,
                limit: PAGE,
            })
            .await?
        else {
            return Err(unexpected("tree"));
        };
        for entry in &page.entries {
            if let Some(label) = &entry.label {
                labels.insert(entry.id, (label.clone(), entry.label_timestamp));
            }
        }
        match page.next {
            Some(next) => after = Some(next),
            None => break page.branch.head,
        }
    };
    let models = catalog(&mut lease).await?;
    let bodies = entry_bodies(&mut lease, &nodes, blobs, hint).await?;
    drop(lease);
    let mut shaper = Shaper::new(&models, &bodies);
    let index: HashMap<NodeId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(at, node)| (node.id, at))
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    let mut roots = Vec::new();
    for (at, node) in nodes.iter().enumerate() {
        match node.parent.and_then(|parent| index.get(&parent)) {
            Some(&parent) if parent != at => children[parent].push(at),
            _ => roots.push(at),
        }
    }
    for list in &mut children {
        list.sort_by_key(|&at| nodes[at].created_at);
    }
    let mut text = String::from("{\"tree\":[");
    // Each frame lists the nodes of one `children` array, or the roots.
    let mut stack: Vec<(Vec<usize>, usize)> = vec![(roots, 0)];
    while let Some((list, next)) = stack.last_mut() {
        let Some(&at) = list.get(*next) else {
            stack.pop();
            text.push_str(if stack.is_empty() { "]" } else { "]}" });
            continue;
        };
        if *next > 0 {
            text.push(',');
        }
        *next += 1;
        let node = &nodes[at];
        text.push_str("{\"entry\":");
        text.push_str(&shaper.entry(node).to_string());
        if let Some((label, time)) = labels.get(&node.id) {
            let _ = write!(text, ",\"label\":{}", Value::from(label.as_str()));
            if let Some(time) = time {
                let _ = write!(text, ",\"labelTimestamp\":\"{}\"", shape::iso_time(*time));
            }
        }
        text.push_str(",\"children\":[");
        if text.len() > MAX_RPC_OUTPUT_RECORD_BYTES {
            return Err(too_large("The chat's entries", hint));
        }
        stack.push((std::mem::take(&mut children[at]), 0));
    }
    let leaf = leaf.map_or(Value::Null, |leaf| leaf.to_string().into());
    let _ = write!(text, ",\"leafId\":{leaf}}}");
    Ok(Data::Raw(text))
}

#[derive(Deserialize)]
struct ReadBlob {
    blob: RpcBlobRef,
    #[serde(default)]
    offset: u64,
    length: Option<u32>,
}

/// `read_blob`: up to 64 KiB of a stored blob from `offset`, as base64.
pub(super) async fn read_blob(shared: &Arc<Shared>, record: Value) -> Outcome {
    let ReadBlob {
        blob,
        offset,
        length,
    } = fields("read_blob", record)?;
    let length = length.unwrap_or(MAX_BLOB_CHUNK_BYTES);
    if length == 0 || length > MAX_BLOB_CHUNK_BYTES {
        return Err(RpcError::invalid_request(format!(
            "read_blob reads between 1 and {MAX_BLOB_CHUNK_BYTES} bytes at a time"
        )));
    }
    if offset > blob.bytes {
        return Err(RpcError::invalid_request(format!(
            "offset {offset} is past the blob's {} bytes",
            blob.bytes
        )));
    }
    let remaining = blob.bytes - offset;
    if remaining == 0 {
        return Ok(Data::Value(json!({"base64": "", "offset": offset})));
    }
    let mut lease = shared.pool().general().await?;
    let reference = blob.into();
    let ServerResult::BlobChunk { bytes, .. } = lease
        .request(ClientAction::ReadBlob {
            reference,
            offset,
            length: u32::try_from(remaining).map_or(length, |remaining| remaining.min(length)),
        })
        .await?
    else {
        return Err(unexpected("blob"));
    };
    Ok(Data::Value(json!({
        "base64": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes),
        "offset": offset,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{AttemptFailure, BlobRef, RunId};

    fn reply(content: Vec<ContentBlock>) -> NodePayload {
        NodePayload::Message(Message {
            role: Role::Assistant,
            content,
            tool_call_id: None,
            model: None,
            usage: None,
        })
    }

    fn interrupted(content: Vec<ContentBlock>, failed: bool) -> NodePayload {
        NodePayload::InterruptedAssistant {
            run_id: RunId::new(),
            content,
            model: None,
            usage: None,
            reason: "paused by the user".into(),
            partial_response: Value::Null,
            failure: failed.then(|| AttemptFailure {
                message: "HTTP 500".into(),
                ..AttemptFailure::default()
            }),
        }
    }

    fn call() -> ContentBlock {
        ContentBlock::ToolCall {
            call_id: "call-1".into(),
            name: "bash".into(),
            arguments: json!({"command": "ls"}),
            item: None,
        }
    }

    fn thinking() -> ContentBlock {
        ContentBlock::Thinking {
            text: "plan".into(),
            seal: None,
        }
    }

    fn stored(preview: &str, bytes: u64) -> ContentBlock {
        ContentBlock::TextBlob {
            source: BlobRef {
                sha256: "0".repeat(64),
                media_type: "text/plain".into(),
                byte_length: bytes,
            },
            preview: preview.into(),
            kind: TextBlobKind::Text,
            seal: None,
            item: None,
        }
    }

    #[test]
    fn the_last_reply_is_one_that_ended_normally_or_has_text_as_upstream() {
        // A reply that ended normally counts even without text.
        assert!(last_reply(&reply(vec![ContentBlock::text("Here is X")])).is_some());
        assert!(last_reply(&reply(vec![thinking()])).is_some());
        assert!(last_reply(&reply(Vec::new())).is_some());
        // One that calls tools counts only with text.
        assert!(last_reply(&reply(vec![call()])).is_none());
        assert!(last_reply(&reply(vec![thinking(), ContentBlock::text(" \n"), call()])).is_none());
        assert!(last_reply(&reply(vec![ContentBlock::text("Checking."), call()])).is_some());
        // So does one stopped or failed part way, whatever the failure.
        for failed in [false, true] {
            assert!(last_reply(&interrupted(Vec::new(), failed)).is_none());
            assert!(last_reply(&interrupted(vec![thinking()], failed)).is_none());
            assert!(last_reply(&interrupted(vec![ContentBlock::text("Part")], failed)).is_some());
        }
        // Stored text counts by its preview, or by the text past it.
        assert!(last_reply(&reply(vec![stored("Long", 4), call()])).is_some());
        assert!(last_reply(&reply(vec![stored("  ", 2), call()])).is_none());
        assert!(last_reply(&reply(vec![stored("  ", 40_000), call()])).is_some());
        // Other records are not replies.
        assert!(last_reply(&NodePayload::Message(Message::text(Role::User, "Hi"))).is_none());
    }
}
