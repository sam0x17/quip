use super::*;
use quip_models::ModelEvent;
use std::{
    io::Write,
    time::{Duration, Instant},
};

pub const PREVIEW_TEXT_BYTES: usize = 16 * 1024;
pub const PREVIEW_THINKING_BYTES: usize = 16 * 1024;
pub const PREVIEW_ARGUMENT_BYTES: usize = 2 * 1024;
pub const MAX_PREVIEW_TOOLS: usize = 8;
const PUBLISH_INTERVAL: Duration = Duration::from_millis(100);

/// Observers receive complete, bounded, ephemeral snapshots. Implementations
/// must return immediately: no I/O, waiting, or blocking locks. A runtime may
/// drop a snapshot on lock contention; the next one replaces it completely.
/// Durable journal/run state remains authoritative, including terminal state.
pub trait TurnObserver: Send + Sync {
    fn observe(&self, preview: &TurnPreview);
}

pub(super) struct Progress {
    state: Option<Live>,
}

struct Live {
    observer: Arc<dyn TurnObserver>,
    preview: TurnPreview,
    published: Option<Instant>,
    dirty: bool,
    /// What in `settings.toml` the last read could not, which the preview
    /// names whenever the turn is not held.
    unread: Option<String>,
}

impl Progress {
    pub(super) fn new(lease: RunLease, observer: Option<Arc<dyn TurnObserver>>) -> Self {
        Self {
            state: observer.map(|observer| Live {
                observer,
                preview: TurnPreview {
                    lease,
                    stream_id: NodeId::new().to_string(),
                    revision: 0,
                    phase: TurnPhase::WaitingForModel,
                    text: String::new(),
                    thinking: String::new(),
                    tools: Vec::new(),
                    usage: TokenUsage::default(),
                    truncated: false,
                    settings_keys: None,
                },
                published: None,
                dirty: false,
                unread: None,
            }),
        }
    }

    pub(super) fn generation(&mut self) {
        self.clear_stream();
        self.phase(TurnPhase::Generating);
    }

    /// Drop the last stream's output under a new stream id. A failed attempt
    /// is durable history once persisted, so it must not stay in the preview.
    /// The next publish carries the cleared stream.
    pub(super) fn clear_stream(&mut self) {
        let Some(state) = &mut self.state else {
            return;
        };
        state.preview.stream_id = NodeId::new().to_string();
        state.preview.text.clear();
        state.preview.thinking.clear();
        state.preview.tools.clear();
        state.preview.usage = TokenUsage::default();
        state.preview.truncated = false;
    }

    pub(super) fn phase(&mut self, phase: TurnPhase) {
        let Some(state) = &mut self.state else {
            return;
        };
        // The hold's keys go with it, back to what the last read could not.
        if phase != TurnPhase::WaitingForSettings {
            state.preview.settings_keys.clone_from(&state.unread);
        }
        state.preview.phase = phase;
        self.publish(true);
    }

    /// What in `settings.toml` the last read could not, so a widening there
    /// waits, or `None`. The preview names it while the turn is not held.
    /// Publishes only a change.
    pub(super) fn settings_unread(&mut self, unread: Option<&str>) {
        let Some(state) = &mut self.state else {
            return;
        };
        if state.unread.as_deref() == unread {
            return;
        }
        state.unread = unread.map(str::to_owned);
        if state.preview.phase != TurnPhase::WaitingForSettings {
            state.preview.settings_keys.clone_from(&state.unread);
            self.publish(true);
        }
    }

    /// The turn waits until `settings.toml` reads again; `keys` names what
    /// cannot be read. Publishes only a change.
    pub(super) fn waiting_for_settings(&mut self, keys: &str) {
        let Some(state) = &mut self.state else {
            return;
        };
        if state.preview.phase == TurnPhase::WaitingForSettings
            && state.preview.settings_keys.as_deref() == Some(keys)
        {
            return;
        }
        state.preview.settings_keys = Some(keys.to_owned());
        self.phase(TurnPhase::WaitingForSettings);
    }

    pub(super) fn event(&mut self, event: &ModelEvent) {
        let Some(state) = &mut self.state else {
            return;
        };
        let preview = &mut state.preview;
        match event {
            ModelEvent::Text(text) => {
                preview.truncated |= append_tail(&mut preview.text, text, PREVIEW_TEXT_BYTES)
            }
            ModelEvent::Thinking(text) => {
                preview.truncated |=
                    append_tail(&mut preview.thinking, text, PREVIEW_THINKING_BYTES)
            }
            ModelEvent::ToolCallFragment {
                index,
                id,
                name,
                arguments,
            } => {
                if !preview.tools.iter().any(|tool| tool.index == *index) {
                    if preview.tools.len() == MAX_PREVIEW_TOOLS {
                        preview.truncated = true;
                        self.publish(false);
                        return;
                    }
                    preview.tools.push(PreviewToolCall {
                        index: *index,
                        call_id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    });
                }
                let tool = preview
                    .tools
                    .iter_mut()
                    .find(|tool| tool.index == *index)
                    .expect("tool preview inserted above");
                if let Some(id) = id {
                    preview.truncated |= append_tail(&mut tool.call_id, id, 256);
                }
                if let Some(name) = name {
                    preview.truncated |= append_tail(&mut tool.name, name, 64);
                }
                preview.truncated |=
                    append_tail(&mut tool.arguments, arguments, PREVIEW_ARGUMENT_BYTES);
            }
            ModelEvent::Usage(usage) => preview.usage = usage.clone(),
            // A finish delta alone grants neither execution nor completion.
            ModelEvent::Finish(_) => {}
        }
        self.publish(false);
    }

    pub(super) fn tool(&mut self, id: &str, name: &str, arguments: &serde_json::Value) {
        let Some(state) = &mut self.state else {
            return;
        };
        let mut buffer = PrefixWriter {
            bytes: Vec::new(),
            limit: PREVIEW_ARGUMENT_BYTES,
        };
        let truncated = serde_json::to_writer(&mut buffer, arguments).is_err();
        let valid = match std::str::from_utf8(&buffer.bytes) {
            Ok(text) => text.len(),
            Err(error) => error.valid_up_to(),
        };
        let arguments =
            String::from_utf8(buffer.bytes[..valid].to_vec()).expect("verified UTF-8 prefix");
        let mut tool = PreviewToolCall {
            index: 0,
            call_id: String::new(),
            name: String::new(),
            arguments,
        };
        state.preview.truncated |= truncated
            | append_tail(&mut tool.call_id, id, 256)
            | append_tail(&mut tool.name, name, 64);
        state.preview.tools = vec![tool];
        self.phase(TurnPhase::ExecutingTool);
    }

    pub(super) fn flush(&mut self) {
        self.publish(true);
    }

    /// A final delta may precede a long backend pause. Flush that dirty state
    /// on the producer's clock without waiting for another model event.
    pub(super) async fn wait_for_flush(&self) {
        if let Some(state) = &self.state
            && state.dirty
            && let Some(last) = state.published
        {
            tokio::time::sleep_until((last + PUBLISH_INTERVAL).into()).await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    pub(super) fn finish(&mut self, outcome: &Result<TurnOutcome, ExecutorError>) {
        let phase = match outcome {
            Ok(TurnOutcome::Completed) => TurnPhase::Completed,
            Ok(TurnOutcome::Paused { .. }) => TurnPhase::Paused,
            Ok(TurnOutcome::Blocked { .. }) => TurnPhase::Blocked,
            Err(_) => {
                self.flush();
                return;
            }
        };
        self.phase(phase);
    }

    fn publish(&mut self, force: bool) {
        let Some(state) = &mut self.state else {
            return;
        };
        state.preview.revision = state.preview.revision.saturating_add(1);
        state.dirty = true;
        let now = Instant::now();
        if !force
            && state
                .published
                .is_some_and(|last| now.duration_since(last) < PUBLISH_INTERVAL)
        {
            return;
        }
        state.published = Some(now);
        state.dirty = false;
        // A failed preview consumer must not interrupt model/tool ownership.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.observer.observe(&state.preview)
        }))
        .is_err()
        {
            self.state = None;
        }
    }
}

fn append_tail(target: &mut String, text: &str, limit: usize) -> bool {
    if target.len().saturating_add(text.len()) <= limit {
        target.push_str(text);
        return false;
    }
    if text.len() >= limit {
        let mut start = text.len() - limit;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        target.clear();
        target.push_str(&text[start..]);
    } else {
        let mut remove = target.len() + text.len() - limit;
        while !target.is_char_boundary(remove) {
            remove += 1;
        }
        target.drain(..remove);
        target.push_str(text);
    }
    true
}

struct PrefixWriter {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for PrefixWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let remaining = self.limit - self.bytes.len();
        let take = remaining.min(bytes.len());
        self.bytes.extend_from_slice(&bytes[..take]);
        if take != bytes.len() {
            return Err(std::io::Error::other("preview limit"));
        }
        Ok(take)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
