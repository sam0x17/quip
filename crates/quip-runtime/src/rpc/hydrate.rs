//! The daemon reads behind the records and answers the RPC builds, kept out
//! of the pure shaping and translation code.
//!
//! The chat's model context is counted by one projection, so the count is
//! kept for the branch and context revision it was read at and read again
//! only when either moves: polling `get_state` costs no projection.
//!
//! The event stream reads what a journal event leaves out before it
//! translates the event: stored text up to 4 MiB for the messages and tool
//! results it shows, image bytes when a client asked for them inline, the
//! queue after it changes and the chat's models after they change.

use super::{pool::Lease, unexpected};
use quip_types::{
    BlobRef, Branch, BranchId, ChatModelState, ClientAction, ContentBlock, Event, GoalCard,
    JournalEvent, MAX_BLOB_CHUNK_BYTES, MAX_STORED_TEXT_BYTES, NodePayload, QueuedInputPreview,
    Revision, Run, ServerResult, Session, SessionId, ToolState,
    rpc::{RpcError, RpcErrorCode},
};
use std::{collections::HashMap, future::Future, sync::Mutex};

/// A daemon connection reads go through: a general connection's lease, or
/// the event stream's own connection.
pub(crate) trait Daemon: Send {
    fn request(
        &mut self,
        action: ClientAction,
    ) -> impl Future<Output = Result<ServerResult, RpcError>> + Send;
}

impl Daemon for Lease {
    fn request(
        &mut self,
        action: ClientAction,
    ) -> impl Future<Output = Result<ServerResult, RpcError>> + Send {
        Lease::request(self, action)
    }
}

#[derive(Default)]
pub(crate) struct Hydrator {
    messages: Mutex<Option<(BranchId, Revision, u32)>>,
}

impl Hydrator {
    /// The number of messages in the chat's model context.
    pub async fn message_count(
        &self,
        lease: &mut impl Daemon,
        session_id: SessionId,
        branch: &Branch,
    ) -> Result<u32, RpcError> {
        if let Some((branch_id, revision, total)) = *self.messages.lock().expect("count lock")
            && branch_id == branch.id
            && revision == branch.context_revision
        {
            return Ok(total);
        }
        let ServerResult::Context(page) = lease
            .request(ClientAction::ReadContext {
                session_id,
                offset: 0,
                limit: 0,
            })
            .await?
        else {
            return Err(unexpected("context count"));
        };
        self.remember(page.branch_id, page.context_revision, page.total);
        Ok(page.total)
    }

    /// Keeps a count read with a page of messages.
    pub fn remember(&self, branch_id: BranchId, revision: Revision, total: u32) {
        *self.messages.lock().expect("count lock") = Some((branch_id, revision, total));
    }
}

/// The chat and its active branch.
pub(crate) async fn chat(
    lease: &mut impl Daemon,
    session_id: SessionId,
) -> Result<(Session, Branch), RpcError> {
    let ServerResult::Session(session) = lease
        .request(ClientAction::GetSession { session_id })
        .await?
    else {
        return Err(unexpected("chat"));
    };
    let ServerResult::Branch(branch) = lease
        .request(ClientAction::GetBranch {
            branch_id: session.active_branch,
        })
        .await?
    else {
        return Err(unexpected("branch"));
    };
    Ok((session, branch))
}

/// Reads stored blobs whole, each once, failing with `too_large` before
/// reading when together they exceed `budget` bytes.
pub(crate) async fn blob_bodies<'a>(
    lease: &mut impl Daemon,
    sources: impl IntoIterator<Item = &'a BlobRef>,
    budget: u64,
    hint: &str,
) -> Result<HashMap<String, Vec<u8>>, RpcError> {
    let mut wanted: HashMap<&str, &BlobRef> = HashMap::new();
    for source in sources {
        wanted.entry(&source.sha256).or_insert(source);
    }
    let total = wanted.values().fold(0_u64, |total, source| {
        total.saturating_add(source.byte_length)
    });
    if total > budget {
        return Err(RpcError::new(
            RpcErrorCode::TooLarge,
            format!(
                "The stored text and images are larger than {} MiB; {hint}",
                budget / (1024 * 1024)
            ),
        ));
    }
    let mut bodies = HashMap::with_capacity(wanted.len());
    for source in wanted.into_values() {
        bodies.insert(source.sha256.clone(), read_blob(lease, source).await?);
    }
    Ok(bodies)
}

/// Reads one stored blob whole, checking every chunk against its reference.
pub(crate) async fn read_blob(
    lease: &mut impl Daemon,
    source: &BlobRef,
) -> Result<Vec<u8>, RpcError> {
    let mut body = Vec::with_capacity(usize::try_from(source.byte_length).unwrap_or(0));
    while (body.len() as u64) < source.byte_length {
        let offset = body.len() as u64;
        let ServerResult::BlobChunk {
            reference,
            offset: read,
            bytes,
        } = lease
            .request(ClientAction::ReadBlob {
                reference: source.clone(),
                offset,
                length: MAX_BLOB_CHUNK_BYTES,
            })
            .await?
        else {
            return Err(unexpected("blob"));
        };
        if &reference != source
            || read != offset
            || bytes.is_empty()
            || bytes.len() as u64 > source.byte_length - offset
        {
            return Err(RpcError::new(
                RpcErrorCode::Internal,
                "the daemon returned an invalid blob chunk",
            ));
        }
        body.extend_from_slice(&bytes);
    }
    Ok(body)
}

/// What the event stream reads for one journal event.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Wants {
    /// Stored text of the messages and tool results the event shows.
    pub text: bool,
    /// Image bytes too, for `subscribe {images: "inline"}`.
    pub images: bool,
    /// The queue, after an `InputQueueChanged` no later event of the page
    /// repeats.
    pub queue: bool,
    /// The chat's models, after a `ChatModelsChanged` no later event of the
    /// page repeats.
    pub models: bool,
}

/// What a journal event leaves out, read for the translator.
#[derive(Debug, Default)]
pub(crate) struct Hydrated {
    /// Blob bodies by SHA-256: stored text up to 4 MiB each, and images
    /// when asked for.
    pub bodies: HashMap<String, Vec<u8>>,
    /// The queue's previews, oldest first.
    pub queue: Option<Vec<QueuedInputPreview>>,
    pub models: Option<ChatModelState>,
}

/// The content blocks a journal event shows as a message or tool result.
fn event_blocks(event: &Event) -> &[ContentBlock] {
    match event {
        Event::NodeAppended { node, .. } => match &node.payload {
            NodePayload::Message(message) => &message.content,
            NodePayload::InterruptedAssistant { content, .. } => content,
            _ => &[],
        },
        Event::ToolChanged(tool) if tool.state == ToolState::Settled => tool
            .outcome
            .as_ref()
            .map_or(&[], |outcome| outcome.content.as_slice()),
        _ => &[],
    }
}

/// Reads what `wants` asks for about `event` on `daemon`.
pub(crate) async fn event(
    daemon: &mut impl Daemon,
    event: &JournalEvent,
    wants: Wants,
) -> Result<Hydrated, RpcError> {
    let mut hydrated = Hydrated::default();
    if wants.text || wants.images {
        let sources = event_blocks(&event.event)
            .iter()
            .filter_map(|block| match block {
                ContentBlock::TextBlob { source, .. }
                    if wants.text && source.byte_length <= MAX_STORED_TEXT_BYTES as u64 =>
                {
                    Some(source)
                }
                ContentBlock::Image { source } if wants.images => Some(source),
                _ => None,
            });
        for source in sources {
            if !hydrated.bodies.contains_key(&source.sha256) {
                let body = read_blob(daemon, source).await?;
                hydrated.bodies.insert(source.sha256.clone(), body);
            }
        }
    }
    match &event.event {
        Event::InputQueueChanged { branch_id } if wants.queue => {
            let ServerResult::QueuedInputs(queue) = daemon
                .request(ClientAction::GetQueuedInputs {
                    session_id: event.session_id,
                    branch_id: *branch_id,
                })
                .await?
            else {
                return Err(unexpected("queue"));
            };
            hydrated.queue = Some(queue);
        }
        Event::ChatModelsChanged { .. } if wants.models => {
            hydrated.models = Some(chat_models(daemon, event.session_id).await?);
        }
        _ => {}
    }
    Ok(hydrated)
}

/// The chat's models and the model and thinking level it shows.
pub(crate) async fn chat_models(
    daemon: &mut impl Daemon,
    session_id: SessionId,
) -> Result<ChatModelState, RpcError> {
    match daemon
        .request(ClientAction::GetChatModels { session_id })
        .await?
    {
        ServerResult::ChatModels(state) => Ok(state),
        _ => Err(unexpected("chat model")),
    }
}

/// The state the event stream starts from when it binds a chat.
#[derive(Debug)]
pub(crate) struct Binding {
    pub session: Session,
    /// The chat's run that is not completed or cancelled, if any.
    pub run: Option<Run>,
    pub goal: Option<GoalCard>,
    pub models: ChatModelState,
}

/// Reads the state the event stream starts from.
pub(crate) async fn binding(
    daemon: &mut impl Daemon,
    session_id: SessionId,
) -> Result<Binding, RpcError> {
    let ServerResult::Session(session) = daemon
        .request(ClientAction::GetSession { session_id })
        .await?
    else {
        return Err(unexpected("chat"));
    };
    let ServerResult::ActiveRun(run) = daemon
        .request(ClientAction::GetActiveRun { session_id })
        .await?
    else {
        return Err(unexpected("run"));
    };
    let ServerResult::GoalCard(goal) = daemon
        .request(ClientAction::GetGoalCard { session_id })
        .await?
    else {
        return Err(unexpected("goal"));
    };
    let models = chat_models(daemon, session_id).await?;
    Ok(Binding {
        session,
        run,
        goal,
        models,
    })
}
