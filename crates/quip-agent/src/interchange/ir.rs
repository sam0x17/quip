//! The intermediate representation both directions of a transfer plan over:
//! a conversation as turns, each opened by a genuine user request.
//!
//! It is derived from Quip nodes on one path. For an import these are the
//! prepared nodes; for an export, the branch from its latest checkpoint. A
//! genuine prompt is a `Message{User}` node; notices, goal auto-continues,
//! branch summaries, synthetic results and mail are not.

use crate::context::notices::{IMPORT_BOUNDARY_KIND, split_import_notices};
use quip_types::*;
use serde_json::Value;
use std::ops::Range;

/// A source's own latest summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorSummaryIr {
    pub text: String,
    pub at: Option<TimestampMs>,
    /// `Claude Code`, `Codex` or `Quip`.
    pub author: String,
}

/// A turn listed in the summary index instead of shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedTurn {
    pub at: Option<TimestampMs>,
    pub prompt: String,
    pub tool_calls: u32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Conversation {
    pub prior_summary: Option<PriorSummaryIr>,
    pub goals: Vec<String>,
    /// Turns before the materialization window or the source's compaction.
    pub unmaterialized: Vec<IndexedTurn>,
    /// `turns[0]` may be a preamble without a prompt.
    pub turns: Vec<Turn>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Turn {
    pub at: Option<TimestampMs>,
    pub prompt: Option<Prompt>,
    pub items: Vec<Item>,
    /// Indexes of the nodes this turn covers in the path it was built from.
    pub nodes: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub images: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Assistant {
        text: String,
    },
    /// Quip destinations only; never exported.
    Thinking {
        text: String,
    },
    Tool {
        call: ToolCallIr,
        result: Option<ToolResultIr>,
    },
    Note {
        text: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallIr {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolResultIr {
    pub text: String,
    pub is_error: bool,
}

impl Conversation {
    /// Builds turns from one chronological path of nodes. A checkpoint in
    /// the path becomes the prior summary (without its kept notices), and
    /// only nodes after it, or from its `first_kept`, open turns.
    pub fn from_nodes(nodes: &[ConversationNode]) -> Self {
        let mut conversation = Self::default();
        let mut start = 0;
        if let Some(index) = nodes
            .iter()
            .rposition(|node| matches!(node.payload, NodePayload::Compaction { .. }))
            && let NodePayload::Compaction {
                summary,
                first_kept,
                ..
            } = &nodes[index].payload
        {
            let (_, rest) = split_import_notices(summary);
            conversation.prior_summary = Some(PriorSummaryIr {
                text: rest.trim().to_owned(),
                at: Some(nodes[index].created_at),
                author: "Quip".into(),
            });
            start = first_kept
                .and_then(|id| nodes.iter().position(|node| node.id == id))
                .unwrap_or(index + 1);
        }
        for (index, node) in nodes.iter().enumerate().skip(start) {
            if matches!(node.payload, NodePayload::Compaction { .. }) {
                continue;
            }
            // A start notice before any turn opens no preamble.
            if conversation.turns.is_empty()
                && matches!(&node.payload, NodePayload::CustomMessage { kind, .. } if kind == IMPORT_BOUNDARY_KIND)
            {
                continue;
            }
            let opens = matches!(
                &node.payload,
                NodePayload::Message(Message {
                    role: Role::User,
                    ..
                })
            );
            if opens || conversation.turns.is_empty() {
                conversation.turns.push(Turn {
                    at: Some(node.created_at),
                    nodes: index..index,
                    ..Turn::default()
                });
            }
            let Some(turn) = conversation.turns.last_mut() else {
                continue;
            };
            turn.nodes.end = index + 1;
            match &node.payload {
                NodePayload::Message(message) => match message.role {
                    Role::User => {
                        turn.prompt = Some(Prompt {
                            text: text_of(&message.content),
                            images: message
                                .content
                                .iter()
                                .filter(|block| matches!(block, ContentBlock::Image { .. }))
                                .count() as u32,
                        })
                    }
                    Role::Assistant => {
                        for block in &message.content {
                            match block {
                                ContentBlock::Thinking { text } => {
                                    turn.items.push(Item::Thinking { text: text.clone() })
                                }
                                ContentBlock::ToolCall {
                                    call_id,
                                    name,
                                    arguments,
                                } => turn.items.push(Item::Tool {
                                    call: ToolCallIr {
                                        id: call_id.clone(),
                                        name: name.clone(),
                                        arguments: arguments.clone(),
                                    },
                                    result: None,
                                }),
                                other => {
                                    let text = text_of(std::slice::from_ref(other));
                                    if !text.is_empty() {
                                        push_assistant(&mut turn.items, text);
                                    }
                                }
                            }
                        }
                    }
                    Role::Tool => {
                        let text = text_of(&message.content);
                        let is_error = text.starts_with("Tool reported an error:");
                        let id = message.tool_call_id.as_deref();
                        if let Some(Item::Tool { result, .. }) = turn.items.iter_mut().find(
                            |item| matches!(item, Item::Tool { call, result: None } if Some(call.id.as_str()) == id),
                        ) {
                            *result = Some(ToolResultIr { text, is_error });
                        }
                    }
                    Role::System => {}
                },
                NodePayload::CustomMessage { kind, content, .. }
                    if kind != IMPORT_BOUNDARY_KIND =>
                {
                    turn.items.push(Item::Note {
                        text: text_of(content),
                    })
                }
                NodePayload::BranchSummary { summary, .. } => turn.items.push(Item::Note {
                    text: summary.clone(),
                }),
                _ => {}
            }
        }
        conversation
    }

    /// The newest turn with a prompt is the anchor; turns are never split.
    pub fn anchor(&self) -> Option<usize> {
        self.turns.len().checked_sub(1)
    }
}

impl Turn {
    /// The last assistant text in the turn.
    pub fn final_text(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|item| match item {
            Item::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCallIr> {
        self.items.iter().filter_map(|item| match item {
            Item::Tool { call, .. } => Some(call),
            _ => None,
        })
    }
}

fn push_assistant(items: &mut Vec<Item>, text: String) {
    if let Some(Item::Assistant { text: previous }) = items.last_mut() {
        previous.push('\n');
        previous.push_str(&text);
    } else {
        items.push(Item::Assistant { text });
    }
}

/// The text a model would read from content blocks; blobs show their
/// preview or description.
pub fn text_of(content: &[ContentBlock]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for block in content {
        match block {
            ContentBlock::Text { text } => parts.push(text),
            ContentBlock::TextBlob { preview, .. } => parts.push(preview),
            ContentBlock::Resource { description, .. } => parts.push(description),
            _ => {}
        }
    }
    parts.join("\n")
}
