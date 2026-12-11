use super::*;
use quip_models::{BlockKind, ModelEvent};
use std::{
    io::Write,
    time::{Duration, Instant},
};

pub const PREVIEW_TEXT_BYTES: usize = 16 * 1024;
pub const PREVIEW_THINKING_BYTES: usize = 16 * 1024;
pub const PREVIEW_ARGUMENT_BYTES: usize = 2 * 1024;
pub const MAX_PREVIEW_TOOLS: usize = 8;
/// The most notices an attempt's preview keeps, and the bytes of each.
pub const MAX_PREVIEW_NOTICES: usize = 8;
pub const PREVIEW_NOTICE_BYTES: usize = 8 * 1024;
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
                    notices: Vec::new(),
                },
                published: None,
                dirty: false,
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

    /// Adds one-time notices for the user, kept across streams for the
    /// whole attempt: a notice already there is not added again, and past
    /// [`MAX_PREVIEW_NOTICES`] the rest are dropped.
    pub(super) fn notices<'a>(&mut self, notices: impl IntoIterator<Item = &'a str>) {
        let Some(state) = &mut self.state else {
            return;
        };
        let mut added = false;
        for notice in notices {
            let notice = truncate_notice(notice);
            let preview = &mut state.preview;
            if notice.is_empty()
                || preview.notices.len() >= MAX_PREVIEW_NOTICES
                || preview.notices.contains(&notice)
            {
                continue;
            }
            preview.notices.push(notice);
            added = true;
        }
        if added {
            self.publish(true);
        }
    }

    pub(super) fn phase(&mut self, phase: TurnPhase) {
        let Some(state) = &mut self.state else {
            return;
        };
        state.preview.phase = phase;
        self.publish(true);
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
            // A later block of the same kind starts on a new paragraph.
            ModelEvent::Boundary(BlockKind::Text) if !preview.text.is_empty() => {
                preview.truncated |= append_tail(&mut preview.text, "\n\n", PREVIEW_TEXT_BYTES)
            }
            ModelEvent::Boundary(BlockKind::Thinking) if !preview.thinking.is_empty() => {
                preview.truncated |=
                    append_tail(&mut preview.thinking, "\n\n", PREVIEW_THINKING_BYTES)
            }
            ModelEvent::Notice(notice) => {
                self.notices([notice.as_str()]);
                return;
            }
            // Tool fragments carry their own index, and a seal is never shown.
            ModelEvent::Boundary(_) | ModelEvent::Seal(_) => return,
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

/// A notice cut to [`PREVIEW_NOTICE_BYTES`] at a character boundary.
fn truncate_notice(notice: &str) -> String {
    let mut end = notice.len().min(PREVIEW_NOTICE_BYTES);
    while !notice.is_char_boundary(end) {
        end -= 1;
    }
    notice[..end].to_owned()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<TurnPreview>>);

    impl TurnObserver for Recorder {
        fn observe(&self, preview: &TurnPreview) {
            self.0.lock().unwrap().push(preview.clone());
        }
    }

    #[test]
    fn block_boundaries_separate_paragraphs_and_seals_are_never_shown() {
        let recorder = Arc::new(Recorder::default());
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let mut progress = Progress::new(lease, Some(recorder.clone()));
        progress.generation();
        let seal = ReasoningSeal {
            family: SealFamily::Anthropic,
            model: "claude-opus-5-5".into(),
            endpoint: "3f9c0a61d2b84e07".into(),
            kind: SealKind::Signature,
            payload: "SIG-NEVER-PREVIEWED".into(),
            item_id: None,
            summary: Vec::new(),
        };
        for event in [
            ModelEvent::Boundary(BlockKind::Thinking),
            ModelEvent::Thinking("first".into()),
            ModelEvent::Seal(Box::new(seal.clone())),
            ModelEvent::Boundary(BlockKind::Text),
            ModelEvent::Text("Reading.".into()),
            ModelEvent::Boundary(BlockKind::ToolCall),
            ModelEvent::Boundary(BlockKind::Thinking),
            ModelEvent::Thinking("second".into()),
            ModelEvent::Seal(Box::new(seal)),
            ModelEvent::Boundary(BlockKind::Text),
            ModelEvent::Text("Done.".into()),
        ] {
            progress.event(&event);
        }
        progress.flush();
        let published = recorder.0.lock().unwrap();
        let last = published.last().unwrap();
        assert_eq!(last.thinking, "first\n\nsecond");
        assert_eq!(last.text, "Reading.\n\nDone.");
        assert!(!last.truncated);
        for preview in published.iter() {
            let encoded = serde_json::to_string(preview).unwrap();
            assert!(!encoded.contains("SIG-NEVER-PREVIEWED"));
        }
    }

    #[test]
    fn notices_are_kept_once_bounded_and_across_streams_and_publish_at_once() {
        let recorder = Arc::new(Recorder::default());
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let mut progress = Progress::new(lease, Some(recorder.clone()));
        progress.notices(["Quip is using the Codex pipe.", ""]);
        let first = recorder.0.lock().unwrap().last().unwrap().notices.clone();
        assert_eq!(first, ["Quip is using the Codex pipe."]);

        progress.generation();
        progress.event(&ModelEvent::Text("partial".into()));
        // A stream's notice publishes at once, past the publish interval.
        progress.event(&ModelEvent::Notice("Codex 0.176.0 is untested.".into()));
        assert_eq!(
            recorder.0.lock().unwrap().last().unwrap().notices,
            [
                "Quip is using the Codex pipe.",
                "Codex 0.176.0 is untested."
            ]
        );
        // A retried stream keeps them, and a repeat isn't added again.
        progress.clear_stream();
        progress.event(&ModelEvent::Notice("Codex 0.176.0 is untested.".into()));
        let long = "é".repeat(PREVIEW_NOTICE_BYTES);
        let many: Vec<String> = (0..MAX_PREVIEW_NOTICES).map(|n| format!("n{n}")).collect();
        progress.notices(std::iter::once(long.as_str()).chain(many.iter().map(String::as_str)));
        progress.flush();
        let last = recorder.0.lock().unwrap().last().unwrap().clone();
        assert_eq!(last.text, "");
        assert_eq!(last.notices.len(), MAX_PREVIEW_NOTICES);
        assert_eq!(
            last.notices[..2],
            [
                "Quip is using the Codex pipe.",
                "Codex 0.176.0 is untested."
            ]
        );
        assert_eq!(last.notices[2].len(), PREVIEW_NOTICE_BYTES);
        assert!(last.notices[2].chars().all(|c| c == 'é'));
        assert_eq!(last.notices[3..], many[..MAX_PREVIEW_NOTICES - 3]);
    }
}
