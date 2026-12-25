//! Larger live previews for a reader that asks to see the omitted text.
//! Keep the ordinary tails and publication cadence unchanged. Snapshots
//! share immutable chunks, so publishing never copies the whole stream.

use super::*;
use std::{collections::VecDeque, sync::Weak};

// Even 6-byte JSON escapes for every byte, including tool metadata,
// leave over a MiB for keys and framing. Do not retain notices or settings.
const MAX_BYTES: usize = 1024 * 1024;
const MAX_TOOLS: usize = 128;
const MAX_METADATA: usize = 256;
const CHUNK: usize = 4096;

#[derive(Default)]
pub(super) struct Capture {
    active: Arc<()>,
    content: Arc<Content>,
}

/// An immutable view of a particular publication. It expires even when
/// a contended observer misses the next phase or stream change.
#[derive(Clone)]
pub struct PreviewInspection {
    active: Weak<()>,
    protection: Option<Weak<Protection>>,
    content: Arc<Content>,
    lease: RunLease,
    stream_id: String,
    revision: u64,
}

#[derive(Clone, Default)]
struct Content {
    text: Body,
    thinking: Body,
    tools: Vec<Call>,
    bytes: usize,
    clipped: bool,
}

#[derive(Clone, Default)]
struct Call {
    index: u32,
    id: String,
    name: String,
    arguments: Body,
}

#[derive(Clone, Default)]
struct Body {
    chunks: VecDeque<Arc<String>>,
    offset: u64,
    len: usize,
}

impl Body {
    fn append(&mut self, mut text: &str, total: &mut usize) {
        // One provider event can itself exceed the entire budget.
        if text.len() >= MAX_BYTES {
            let mut skip = text.len() - MAX_BYTES;
            while !text.is_char_boundary(skip) {
                skip += 1;
            }
            self.offset = self.offset.saturating_add((self.len + skip) as u64);
            self.chunks.clear();
            *total -= self.len;
            self.len = 0;
            text = &text[skip..];
        }
        *total += text.len();
        self.len += text.len();
        while !text.is_empty() {
            // Leave room for at least one whole UTF-8 character.
            if self
                .chunks
                .back()
                .is_none_or(|chunk| chunk.len() > CHUNK - 4)
            {
                self.chunks.push_back(Arc::new(String::new()));
            }
            let chunk = Arc::make_mut(self.chunks.back_mut().expect("appending to a chunk"));
            let mut take = text.len().min(CHUNK - chunk.len());
            while !text.is_char_boundary(take) {
                take -= 1;
            }
            chunk.push_str(&text[..take]);
            text = &text[take..];
        }
    }

    fn materialize(&self) -> String {
        let mut text = String::with_capacity(self.len);
        for chunk in &self.chunks {
            text.push_str(chunk);
        }
        text
    }
}

impl Capture {
    pub(super) fn record(&mut self, event: &ModelEvent) {
        let content = Arc::make_mut(&mut self.content);
        let Content {
            text,
            thinking,
            tools,
            bytes,
            clipped,
        } = content;
        match event {
            ModelEvent::Text(delta) => text.append(delta, bytes),
            ModelEvent::Thinking(delta) => thinking.append(delta, bytes),
            ModelEvent::Boundary(BlockKind::Text) if text.len != 0 => text.append("\n\n", bytes),
            ModelEvent::Boundary(BlockKind::Thinking) if thinking.len != 0 => {
                thinking.append("\n\n", bytes);
            }
            ModelEvent::ToolCallFragment {
                index,
                id,
                name,
                arguments,
            } => {
                let call = match tools.iter().position(|tool| tool.index == *index) {
                    Some(i) => &mut tools[i],
                    None if tools.len() < MAX_TOOLS => {
                        tools.push(Call {
                            index: *index,
                            ..Call::default()
                        });
                        tools.last_mut().expect("inserted a tool")
                    }
                    None => {
                        *clipped = true;
                        return;
                    }
                };
                if let Some(id) = id {
                    *clipped |= append_tail(&mut call.id, id, MAX_METADATA) != 0;
                }
                if let Some(name) = name {
                    *clipped |= append_tail(&mut call.name, name, MAX_METADATA) != 0;
                }
                call.arguments.append(arguments, bytes);
            }
            _ => return,
        }
        // Share the budget dynamically. One large write can use it all.
        // Trim the largest surplus first, preserving every ordinary tail.
        while *bytes > MAX_BYTES {
            let (body, _) = [
                (&mut *text, PREVIEW_TEXT_BYTES),
                (&mut *thinking, PREVIEW_THINKING_BYTES),
            ]
            .into_iter()
            .chain(
                tools
                    .iter_mut()
                    .map(|tool| (&mut tool.arguments, PREVIEW_ARGUMENT_BYTES)),
            )
            .max_by_key(|(body, keep)| body.len.saturating_sub(*keep))
            .expect("at least the text and thinking bodies");
            let removed = body.chunks.pop_front().expect("nonempty surplus").len();
            body.len -= removed;
            body.offset = body.offset.saturating_add(removed as u64);
            *bytes -= removed;
        }
    }

    pub(super) fn snapshot(
        &self,
        preview: &TurnPreview,
        protection: Option<&Arc<Protection>>,
    ) -> PreviewInspection {
        PreviewInspection {
            active: Arc::downgrade(&self.active),
            protection: protection.map(Arc::downgrade),
            content: self.content.clone(),
            lease: preview.lease,
            stream_id: preview.stream_id.clone(),
            revision: preview.revision,
        }
    }
}

impl PreviewInspection {
    fn available(&self) -> bool {
        self.active.strong_count() != 0
            && self
                .protection
                .as_ref()
                .is_none_or(|binding| binding.upgrade().is_some_and(|guard| !guard.private()))
    }

    /// Expand only the matching tail. Joining the chunks is intentionally
    /// deferred until the reader has released the preview lock.
    pub fn expand(&self, mut preview: TurnPreview) -> Option<TurnPreview> {
        if !self.available()
            || preview.phase != TurnPhase::Generating
            || (preview.lease, preview.revision) != (self.lease, self.revision)
            || preview.stream_id != self.stream_id
        {
            return None;
        }
        let content = &self.content;
        preview.notices.clear();
        preview.settings_keys = None;
        preview.text = content.text.materialize();
        preview.text_offset = content.text.offset;
        preview.thinking = content.thinking.materialize();
        preview.thinking_offset = content.thinking.offset;
        preview.tools = content
            .tools
            .iter()
            .map(|tool| PreviewToolCall {
                index: tool.index,
                call_id: tool.id.clone(),
                name: tool.name.clone(),
                arguments: tool.arguments.materialize(),
                arguments_offset: tool.arguments.offset,
            })
            .collect();
        preview.truncated = content.clipped
            || preview.text_offset != 0
            || preview.thinking_offset != 0
            || preview.tools.iter().any(|tool| tool.arguments_offset != 0);
        self.available().then_some(preview)
    }
}

#[cfg(test)]
mod tests;
