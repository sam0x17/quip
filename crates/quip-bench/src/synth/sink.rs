//! What the generator produces, and two in-memory consumers of it.

use crate::Error;
use quip_types::{
    AgentMail, BlobRef, BranchId, ContentBlock, ConversationNode, Message, NodeId, NodePayload,
    Role, SessionId, TimestampMs, TokenUsage,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

/// Where a session's working directory is. The fixture builder resolves it,
/// so generated content never depends on where a cache lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "index", rename_all = "snake_case")]
pub enum CwdRef {
    /// The fixture's project directory, which holds a Git checkout.
    Fixture,
    /// One of many other directories, which need not exist.
    Elsewhere(u32),
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SessionSpec {
    pub id: SessionId,
    pub branch_id: BranchId,
    pub parent_id: Option<SessionId>,
    pub cwd: CwdRef,
    pub name: String,
    /// Sessions that run turns get an environment snapshot.
    pub environment: bool,
    #[serde(skip)]
    pub at: TimestampMs,
}

/// Bytes a later node refers to. Emitted before the first such node.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BlobSpec {
    pub reference: BlobRef,
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

/// One node appended to a branch.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NodeSpec {
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub payload: NodePayload,
    #[serde(skip)]
    pub at: TimestampMs,
}

impl NodeSpec {
    pub fn to_node(&self) -> ConversationNode {
        ConversationNode {
            step_ms: None,
            id: self.id,
            session_id: self.session_id,
            branch_id: self.branch_id,
            parent: self.parent,
            payload: self.payload.clone(),
            created_at: self.at,
        }
    }
}

/// A new branch that starts after `from`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ForkSpec {
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub from: NodeId,
    #[serde(skip)]
    pub at: TimestampMs,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MailSpec {
    pub mail: AgentMail,
    #[serde(skip)]
    pub at: TimestampMs,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ArchiveSpec {
    pub session_id: SessionId,
    #[serde(skip)]
    pub at: TimestampMs,
}

/// One generated step, in the order a sink receives it. The digest hashes
/// each event's JSON, without timestamps. A node is boxed, because its
/// payload is several times the size of every other event.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum Event {
    Session(SessionSpec),
    Blob(BlobSpec),
    Node(Box<NodeSpec>),
    Fork(ForkSpec),
    Mail(MailSpec),
    Archive(ArchiveSpec),
}

impl Event {
    /// When the event happens, for events that carry a time.
    pub fn at(&self) -> Option<TimestampMs> {
        match self {
            Event::Session(session) => Some(session.at),
            Event::Blob(_) => None,
            Event::Node(node) => Some(node.at),
            Event::Fork(fork) => Some(fork.at),
            Event::Mail(mail) => Some(mail.at),
            Event::Archive(archive) => Some(archive.at),
        }
    }
}

/// A consumer of generated history.
pub trait Sink {
    fn session(&mut self, session: &SessionSpec) -> Result<(), Error>;
    fn blob(&mut self, blob: &BlobSpec) -> Result<(), Error>;
    fn node(&mut self, node: &NodeSpec) -> Result<(), Error>;
    fn fork(&mut self, fork: &ForkSpec) -> Result<(), Error>;
    fn mail(&mut self, mail: &MailSpec) -> Result<(), Error>;
    fn archive(&mut self, archive: &ArchiveSpec) -> Result<(), Error>;
}

pub(crate) fn deliver(sink: &mut dyn Sink, event: &Event) -> Result<(), Error> {
    match event {
        Event::Session(session) => sink.session(session),
        Event::Blob(blob) => sink.blob(blob),
        Event::Node(node) => sink.node(node),
        Event::Fork(fork) => sink.fork(fork),
        Event::Mail(mail) => sink.mail(mail),
        Event::Archive(archive) => sink.archive(archive),
    }
}

/// Discards everything; for computing a digest.
#[derive(Debug, Default)]
pub struct NullSink;

impl Sink for NullSink {
    fn session(&mut self, _: &SessionSpec) -> Result<(), Error> {
        Ok(())
    }
    fn blob(&mut self, _: &BlobSpec) -> Result<(), Error> {
        Ok(())
    }
    fn node(&mut self, _: &NodeSpec) -> Result<(), Error> {
        Ok(())
    }
    fn fork(&mut self, _: &ForkSpec) -> Result<(), Error> {
        Ok(())
    }
    fn mail(&mut self, _: &MailSpec) -> Result<(), Error> {
        Ok(())
    }
    fn archive(&mut self, _: &ArchiveSpec) -> Result<(), Error> {
        Ok(())
    }
}

/// Keeps the generated history as [`ConversationNode`]s, for TUI and
/// projection benchmarks and for tests.
#[derive(Debug, Default)]
pub struct MemorySink {
    pub sessions: Vec<SessionSpec>,
    pub nodes: Vec<ConversationNode>,
    pub blobs: BTreeMap<String, BlobSpec>,
    pub forks: Vec<ForkSpec>,
    pub mail: Vec<MailSpec>,
    pub archived: Vec<SessionId>,
    heads: HashMap<BranchId, usize>,
    index: HashMap<NodeId, usize>,
}

impl MemorySink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn session_spec(&self, id: SessionId) -> Option<&SessionSpec> {
        self.sessions.iter().find(|session| session.id == id)
    }

    /// The nodes of a session's original branch, oldest first.
    pub fn path(&self, session: SessionId) -> Vec<&ConversationNode> {
        let Some(spec) = self.session_spec(session) else {
            return Vec::new();
        };
        let mut path = Vec::new();
        let mut next = self.heads.get(&spec.branch_id).copied();
        while let Some(index) = next {
            let node = &self.nodes[index];
            path.push(node);
            next = node
                .parent
                .and_then(|parent| self.index.get(&parent).copied());
        }
        path.reverse();
        path
    }

    pub fn blob_bytes(&self, reference: &BlobRef) -> Option<&[u8]> {
        self.blobs
            .get(&reference.sha256)
            .map(|blob| blob.bytes.as_slice())
    }
}

impl Sink for MemorySink {
    fn session(&mut self, session: &SessionSpec) -> Result<(), Error> {
        self.sessions.push(session.clone());
        Ok(())
    }

    fn blob(&mut self, blob: &BlobSpec) -> Result<(), Error> {
        self.blobs
            .entry(blob.reference.sha256.clone())
            .or_insert_with(|| blob.clone());
        Ok(())
    }

    fn node(&mut self, node: &NodeSpec) -> Result<(), Error> {
        let index = self.nodes.len();
        self.nodes.push(node.to_node());
        self.heads.insert(node.branch_id, index);
        self.index.insert(node.id, index);
        Ok(())
    }

    fn fork(&mut self, fork: &ForkSpec) -> Result<(), Error> {
        self.forks.push(fork.clone());
        if let Some(&index) = self.index.get(&fork.from) {
            self.heads.insert(fork.branch_id, index);
        }
        Ok(())
    }

    fn mail(&mut self, mail: &MailSpec) -> Result<(), Error> {
        self.mail.push(mail.clone());
        Ok(())
    }

    fn archive(&mut self, archive: &ArchiveSpec) -> Result<(), Error> {
        self.archived.push(archive.session_id);
        Ok(())
    }
}

/// One tool call streamed in argument fragments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptedCall {
    pub id: String,
    pub name: String,
    pub fragments: Vec<String>,
}

/// One assistant response as the token deltas a backend would stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistantScript {
    pub session_id: SessionId,
    pub node_id: NodeId,
    pub reasoning: Vec<String>,
    pub text: Vec<String>,
    pub calls: Vec<ScriptedCall>,
    pub usage: TokenUsage,
}

impl AssistantScript {
    /// OpenAI chat-completions server-sent events: reasoning tokens, text
    /// tokens, tool-call fragments, the finish reason, usage and `[DONE]`.
    pub fn events(&self) -> Vec<String> {
        use quip_test_support::sse;
        let mut events = self.delta_events();
        events.push(sse::finish(if self.calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        }));
        events.push(sse::usage(self.usage.input, self.usage.output));
        events.push(sse::done());
        events
    }

    /// The events of [`Self::events`] that carry a delta: reasoning tokens,
    /// text tokens and tool-call fragments, one token each.
    pub fn delta_events(&self) -> Vec<String> {
        use quip_test_support::sse;
        let mut events = Vec::new();
        events.extend(self.reasoning.iter().map(|token| sse::thinking(token)));
        events.extend(self.text.iter().map(|token| sse::text(token)));
        for (index, call) in self.calls.iter().enumerate() {
            for (part, fragment) in call.fragments.iter().enumerate() {
                let function = if part == 0 {
                    json!({"name": call.name, "arguments": fragment})
                } else {
                    json!({"arguments": fragment})
                };
                let mut entry = json!({"index": index, "function": function});
                if part == 0 {
                    entry["id"] = json!(call.id);
                    entry["type"] = json!("function");
                }
                events.push(sse::delta(json!({"tool_calls": [entry]}), Value::Null));
            }
        }
        events
    }
}

/// Collects every committed assistant message as an [`AssistantScript`], for
/// the fake backend to replay token by token.
#[derive(Debug, Default)]
pub struct SseScriptSink {
    pub scripts: Vec<AssistantScript>,
    /// Text blobs, so a thinking blob streams its complete body.
    texts: HashMap<String, String>,
}

impl SseScriptSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_session(&self, session: SessionId) -> impl Iterator<Item = &AssistantScript> {
        self.scripts
            .iter()
            .filter(move |script| script.session_id == session)
    }
}

/// Splits text into pieces of about one nominal token (4 bytes), never inside
/// a character.
pub fn token_pieces(text: &str) -> Vec<String> {
    pieces(text, 4)
}

fn pieces(text: &str, size: usize) -> Vec<String> {
    let mut pieces = Vec::with_capacity(text.len() / size + 1);
    let mut start = 0;
    for (index, character) in text.char_indices() {
        let end = index + character.len_utf8();
        if end - start >= size {
            pieces.push(text[start..end].to_owned());
            start = end;
        }
    }
    if start < text.len() {
        pieces.push(text[start..].to_owned());
    }
    pieces
}

impl Sink for SseScriptSink {
    fn session(&mut self, _: &SessionSpec) -> Result<(), Error> {
        Ok(())
    }

    fn blob(&mut self, blob: &BlobSpec) -> Result<(), Error> {
        if blob.reference.media_type == "text/plain"
            && let Ok(text) = std::str::from_utf8(&blob.bytes)
        {
            self.texts
                .insert(blob.reference.sha256.clone(), text.to_owned());
        }
        Ok(())
    }

    fn node(&mut self, node: &NodeSpec) -> Result<(), Error> {
        let NodePayload::Message(Message {
            role: Role::Assistant,
            content,
            usage,
            ..
        }) = &node.payload
        else {
            return Ok(());
        };
        let mut script = AssistantScript {
            session_id: node.session_id,
            node_id: node.id,
            reasoning: Vec::new(),
            text: Vec::new(),
            calls: Vec::new(),
            usage: usage.clone().unwrap_or_default(),
        };
        for block in content {
            match block {
                ContentBlock::Thinking { text, .. } => script.reasoning.extend(token_pieces(text)),
                ContentBlock::TextBlob {
                    source,
                    preview,
                    kind: quip_types::TextBlobKind::Thinking,
                    ..
                } => {
                    let body = self.texts.get(&source.sha256).unwrap_or(preview);
                    script.reasoning.extend(token_pieces(body));
                }
                ContentBlock::Text { text, .. } => script.text.extend(token_pieces(text)),
                ContentBlock::ToolCall {
                    call_id,
                    name,
                    arguments,
                    ..
                } => script.calls.push(ScriptedCall {
                    id: call_id.clone(),
                    name: name.clone(),
                    fragments: pieces(&arguments.to_string(), 8),
                }),
                _ => {}
            }
        }
        self.scripts.push(script);
        Ok(())
    }

    fn fork(&mut self, _: &ForkSpec) -> Result<(), Error> {
        Ok(())
    }
    fn mail(&mut self, _: &MailSpec) -> Result<(), Error> {
        Ok(())
    }
    fn archive(&mut self, _: &ArchiveSpec) -> Result<(), Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_pieces_rejoin_and_respect_characters() {
        let text = "Résumé 👩\u{200d}💻 done.";
        let pieces = token_pieces(text);
        assert_eq!(pieces.concat(), text);
        assert!(pieces.iter().all(|piece| !piece.is_empty()));
        assert!(
            pieces[..pieces.len() - 1]
                .iter()
                .all(|piece| piece.len() >= 4)
        );
        assert!(token_pieces("").is_empty());
    }
}
