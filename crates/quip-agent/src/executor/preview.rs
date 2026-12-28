use super::*;
use crate::bridge::active::Protection;
use quip_models::{BlockKind, ModelEvent};
use std::{
    io::Write,
    time::{Duration, Instant},
};

mod inspection;
use inspection::Capture;
pub use inspection::PreviewInspection;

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

    /// Completed, non-private requests only. The finish instant is local
    /// to this process and is never saved with the conversation.
    fn observe_decode(&self, _model: &str, _usage: &TokenUsage, _finished: Option<Instant>) {}

    /// Include the current request's model and context window with the
    /// same revision as its phase. These facts are local to the observer.
    fn observe_request(
        &self,
        preview: &TurnPreview,
        inspection: Option<PreviewInspection>,
        _context: Option<(Arc<str>, u64)>,
    ) {
        if let Some(inspection) = inspection {
            self.observe_truncated(preview, inspection);
        } else {
            self.observe(preview);
        }
    }

    /// A truncated generation also carries a cheap handle to a wider
    /// snapshot. Only expand it on request, outside the observer.
    fn observe_truncated(&self, preview: &TurnPreview, _inspection: PreviewInspection) {
        self.observe(preview);
    }
}

#[derive(Default)]
struct ThinkingTime {
    start: Option<Instant>,
    elapsed: Option<Duration>,
    finished_at: Option<u64>,
    multiple: bool,
}

impl ThinkingTime {
    fn finish(&mut self) {
        if let Some(start) = self.start.take() {
            self.elapsed = Some(start.elapsed());
            self.finished_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|time| time.as_millis().try_into().ok());
        }
    }

    fn observe(&mut self, event: &ModelEvent) {
        match event {
            ModelEvent::Thinking(text) if !text.is_empty() => {
                self.multiple |= self.elapsed.is_some();
                self.start.get_or_insert_with(Instant::now);
            }
            ModelEvent::Text(_)
            | ModelEvent::ToolCallFragment { .. }
            | ModelEvent::Boundary(BlockKind::Text | BlockKind::ToolCall)
            | ModelEvent::Finish(_) => {
                self.finish();
            }
            _ => {}
        }
    }
}

pub(super) struct Progress {
    thinking: ThinkingTime,
    protection: Option<Arc<Protection>>,
    state: Option<Live>,
}

struct Live {
    observer: Arc<dyn TurnObserver>,
    preview: TurnPreview,
    context: Option<(Arc<str>, u64)>,
    capture: Option<Capture>,
    published: Option<Instant>,
    dirty: bool,
    prompt_timer: quip_models::PromptTimer,
    /// What in `settings.toml` the last read could not, which the preview
    /// names whenever the turn is not held.
    unread: Option<String>,
}

impl Live {
    // An observer can already hold an expansion handle. Dropping capture
    // invalidates it. The next publication also replaces any queued tail.
    fn hide_output(&mut self) -> bool {
        let preview = &mut self.preview;
        let dirty = self.capture.take().is_some()
            || !preview.text.is_empty()
            || !preview.thinking.is_empty()
            || !preview.tools.is_empty()
            || !preview.notices.is_empty();
        preview.text.clear();
        preview.thinking.clear();
        preview.tools.clear();
        preview.notices.clear();
        preview.text_offset = 0;
        preview.thinking_offset = 0;
        preview.truncated = false;
        dirty
    }
}

impl Progress {
    pub(super) fn new(lease: RunLease, observer: Option<Arc<dyn TurnObserver>>) -> Self {
        Self {
            thinking: ThinkingTime::default(),
            protection: None,
            state: observer.map(|observer| Live {
                observer,
                preview: TurnPreview {
                    steerable: false,
                    settled_tools: Some(0),
                    cache_apart: None,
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
                    text_offset: 0,
                    thinking_offset: 0,
                    settings_keys: None,
                    summarized_bytes: None,
                    prefill: None,
                    wait: None,
                },
                context: None,
                published: None,
                capture: None,
                dirty: false,
                prompt_timer: Default::default(),
                unread: None,
            }),
        }
    }

    pub(super) fn with_secrets(
        mut self,
        secrets: Option<&Arc<crate::redact::SecretRedactor>>,
    ) -> Self {
        self.protection = secrets.map(Protection::new);
        self
    }

    fn private(&self) -> bool {
        self.protection.as_ref().is_some_and(|p| p.private())
    }

    pub(super) fn lost_filter(&self) -> bool {
        self.protection.as_ref().is_some_and(|p| p.lost())
    }

    pub(super) fn enable_steering(&mut self) {
        if let Some(state) = &mut self.state {
            state.preview.steerable = true;
        }
    }

    pub(super) fn stream_id(&self) -> Option<String> {
        self.state
            .as_ref()
            .map(|state| state.preview.stream_id.clone())
    }

    /// Keep the request's window through its tools. Routing the next
    /// request discards it, including on resize and retry.
    pub(super) fn routed_context(&mut self, route: Option<&InferenceRoute>) {
        if let Some(state) = &mut self.state {
            state.context = route.and_then(|route| {
                let model = route.model.as_deref()?;
                let tokens = route
                    .policy
                    .map(|p| p.context_window)
                    .or(route.context_tokens)?;
                // Match the model label bound in the mailbox query.
                let label: String = model.chars().take(128).collect();
                Some((Arc::from(label), tokens))
            });
        }
    }

    pub(super) fn effective_window(&mut self, tokens: u64) {
        if let Some((_, window)) = self.state.as_mut().and_then(|state| state.context.as_mut()) {
            *window = tokens;
        }
    }

    pub(super) fn generation(&mut self, model: &str) {
        self.clear_stream();
        if let Some(state) = &mut self.state {
            state.preview.cache_apart = Some(TokenUsage::cache_apart_for(Some(model)));
        }
        self.phase(TurnPhase::Generating);
    }

    /// Drop the last stream's output under a new stream id. A failed attempt
    /// is durable history once persisted, so it must not stay in the preview.
    /// The next publish carries the cleared stream.
    pub(super) fn clear_stream(&mut self) {
        self.thinking = ThinkingTime::default();
        self.protection = self.protection.as_ref().map(|p| p.restart());
        let Some(state) = &mut self.state else {
            return;
        };
        state.preview.stream_id = NodeId::new().to_string();
        state.capture = None;
        state.preview.text.clear();
        state.preview.thinking.clear();
        state.preview.tools.clear();
        state.preview.usage = TokenUsage::default();
        state.preview.cache_apart = None;
        state.preview.truncated = false;
        state.preview.summarized_bytes = None;
        state.preview.prefill = None;
        state.prompt_timer = Default::default();
        // Offsets count from the start of each stream.
        state.preview.text_offset = 0;
        state.preview.thinking_offset = 0;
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

    pub(super) fn summarized(&mut self, bytes: u64) {
        if let Some(state) = &mut self.state {
            state.preview.summarized_bytes = Some(bytes);
            self.publish(true);
        }
    }

    pub(super) fn phase(&mut self, phase: TurnPhase) {
        let Some(state) = &mut self.state else {
            return;
        };
        if phase != TurnPhase::Generating {
            state.capture = None;
        }
        // The hold's keys go with it, back to what the last read could not.
        if phase != TurnPhase::WaitingForSettings {
            state.preview.settings_keys.clone_from(&state.unread);
        }
        // A wait is named only while the turn waits for its model request.
        state.preview.wait = None;
        state.preview.prefill = None;
        state.prompt_timer = Default::default();
        if !matches!(phase, TurnPhase::Compacting | TurnPhase::WaitingForModel) {
            state.preview.summarized_bytes = None;
        }
        state.preview.phase = phase;
        self.publish(true);
    }

    /// What the turn waits for before its model request goes out, or
    /// `None`. Publishes only a change.
    pub(super) fn wait(&mut self, wait: Option<TurnWait>) {
        let Some(state) = &mut self.state else {
            return;
        };
        if state.preview.wait == wait {
            return;
        }
        state.preview.wait = wait;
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

    pub(super) fn reading(&mut self, counts: quip_models::PromptProgress) {
        let Some(state) = &mut self.state else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        state.preview.prefill = Some(quip_types::PreviewPrefill {
            processed: counts.processed,
            total: counts.total,
            updated_at: now.as_millis().try_into().unwrap_or(u64::MAX),
            eta_seconds: state.prompt_timer.observe(counts),
        });
        self.publish(false);
    }

    /// A failed stream can end without sending Finish. Stop its clock
    /// before retry scheduling and journal writes.
    pub(super) fn end_generation(&mut self) {
        self.thinking.finish();
    }

    pub(super) fn thinking_finished_at(&self) -> Option<u64> {
        self.thinking
            .finished_at
            .filter(|_| !self.thinking.multiple)
    }

    pub(super) fn thinking_ms(&self) -> Option<u64> {
        if self.thinking.multiple {
            return None;
        }
        self.thinking
            .elapsed
            .or_else(|| self.thinking.start.map(|start| start.elapsed()))
            .map(|duration| duration.as_millis() as u64)
    }

    // Text, thinking, notices and JSON can arrive split at any byte. Never
    // feed a protected stream into either preview or its inspection cache.
    // Timing and token usage remain live. The complete response is filtered
    // as a unit before it enters the journal.
    pub(super) fn event(&mut self, event: &ModelEvent) {
        self.thinking.observe(event);
        let private = self.private();
        let Some(state) = &mut self.state else {
            return;
        };
        if private {
            let dirty = state.hide_output();
            if let ModelEvent::Usage(usage) = event {
                state.preview.usage = usage.clone();
                self.publish(dirty);
            } else if state.preview.prefill.take().is_some() || dirty {
                state.prompt_timer = Default::default();
                self.publish(dirty);
            }
            return;
        }
        let preview = &mut state.preview;
        if preview.phase == TurnPhase::Generating {
            state.capture.get_or_insert_default().record(event);
        }
        if !matches!(event, ModelEvent::Usage(_)) && preview.prefill.take().is_some() {
            state.prompt_timer = Default::default();
        }
        match event {
            ModelEvent::Text(text) => {
                let dropped = append_tail(&mut preview.text, text, PREVIEW_TEXT_BYTES);
                preview.text_offset = preview.text_offset.saturating_add(dropped);
                preview.truncated |= dropped != 0;
            }
            ModelEvent::Thinking(text) => {
                let dropped = append_tail(&mut preview.thinking, text, PREVIEW_THINKING_BYTES);
                preview.thinking_offset = preview.thinking_offset.saturating_add(dropped);
                preview.truncated |= dropped != 0;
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
                        arguments_offset: 0,
                    });
                }
                let tool = preview
                    .tools
                    .iter_mut()
                    .find(|tool| tool.index == *index)
                    .expect("tool preview inserted above");
                if let Some(id) = id {
                    preview.truncated |= append_tail(&mut tool.call_id, id, 256) != 0;
                }
                if let Some(name) = name {
                    preview.truncated |= append_tail(&mut tool.name, name, 64) != 0;
                }
                let dropped = append_tail(&mut tool.arguments, arguments, PREVIEW_ARGUMENT_BYTES);
                tool.arguments_offset = tool.arguments_offset.saturating_add(dropped);
                preview.truncated |= dropped != 0;
            }
            ModelEvent::Usage(usage) => preview.usage = usage.clone(),
            // A finish delta alone grants neither execution nor completion.
            ModelEvent::Finish(_) => {}
            // A later block of the same kind starts on a new paragraph.
            // The separator counts toward the tail's offset like any text.
            ModelEvent::Boundary(BlockKind::Text) if !preview.text.is_empty() => {
                let dropped = append_tail(&mut preview.text, "\n\n", PREVIEW_TEXT_BYTES);
                preview.text_offset = preview.text_offset.saturating_add(dropped);
                preview.truncated |= dropped != 0;
            }
            ModelEvent::Boundary(BlockKind::Thinking) if !preview.thinking.is_empty() => {
                let dropped = append_tail(&mut preview.thinking, "\n\n", PREVIEW_THINKING_BYTES);
                preview.thinking_offset = preview.thinking_offset.saturating_add(dropped);
                preview.truncated |= dropped != 0;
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
        if self.private() {
            self.phase(TurnPhase::ExecutingTool);
            return;
        }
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
        // A prefix of the parsed arguments, re-encoded: it continues no
        // streamed tail, so it starts at offset 0.
        let mut tool = PreviewToolCall {
            index: 0,
            call_id: String::new(),
            name: String::new(),
            arguments,
            arguments_offset: 0,
        };
        state.preview.truncated |= truncated
            | (append_tail(&mut tool.call_id, id, 256) != 0)
            | (append_tail(&mut tool.name, name, 64) != 0);
        state.preview.tools = vec![tool];
        self.phase(TurnPhase::ExecutingTool);
    }

    /// Advance only after the result node is durable. Keep this across
    /// stream resets so a client can miss the entire executing-tool phase.
    pub(super) fn tool_settled(&mut self) {
        if let Some(state) = &mut self.state {
            let count = state.preview.settled_tools.get_or_insert(0);
            *count = count.saturating_add(1);
            self.publish(true);
        }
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
        // A delayed flush or a phase change can be the first event after
        // entry. Check here too, including publications with no new text.
        let private = self.private();
        let Some(state) = &mut self.state else {
            return;
        };
        let force = (private && state.hide_output()) || force;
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
            let inspection = state
                .capture
                .as_ref()
                .filter(|_| state.preview.truncated)
                .map(|capture| capture.snapshot(&state.preview, self.protection.as_ref()));
            state
                .observer
                .observe_request(&state.preview, inspection, state.context.clone());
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

/// Appends `text`, keeping at most `limit` bytes from the end and cutting on
/// a character boundary. Returns how many bytes it dropped from the front.
fn append_tail(target: &mut String, text: &str, limit: usize) -> u64 {
    if target.len().saturating_add(text.len()) <= limit {
        target.push_str(text);
        return 0;
    }
    let dropped = if text.len() >= limit {
        let mut start = text.len() - limit;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        let dropped = target.len() + start;
        target.clear();
        target.push_str(&text[start..]);
        dropped
    } else {
        let mut remove = target.len() + text.len() - limit;
        while !target.is_char_boundary(remove) {
            remove += 1;
        }
        target.drain(..remove);
        target.push_str(text);
        remove
    };
    dropped as u64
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
    struct Snapshots(Mutex<Vec<TurnPreview>>);

    impl TurnObserver for Snapshots {
        fn observe(&self, preview: &TurnPreview) {
            self.0.lock().unwrap().push(preview.clone());
        }
    }

    impl Snapshots {
        fn last(&self) -> TurnPreview {
            self.0.lock().unwrap().last().cloned().unwrap()
        }
    }

    /// Appends each piece to a tail of `limit` bytes and checks after every
    /// append that the offset and the tail together give the whole text.
    fn tail_of(pieces: &[&str], limit: usize) -> (String, u64) {
        let (mut tail, mut offset, mut whole) = (String::new(), 0, String::new());
        for piece in pieces {
            whole.push_str(piece);
            offset += append_tail(&mut tail, piece, limit);
            assert!(tail.len() <= limit);
            assert_eq!(offset as usize + tail.len(), whole.len());
            assert_eq!(&whole[offset as usize..], tail);
        }
        (tail, offset)
    }

    #[test]
    fn thinking_time_excludes_the_answer_and_resets_even_without_a_preview() {
        let mut progress = Progress::new(
            RunLease {
                run_id: quip_types::RunId::new(),
                epoch: 1,
            },
            None,
        );
        progress.generation("local-qwen4");
        assert_eq!(progress.thinking_ms(), None);
        progress.event(&ModelEvent::Thinking("plan".into()));
        progress.thinking.start = Some(Instant::now() - Duration::from_secs(2));
        progress.event(&ModelEvent::Text("done".into()));
        let duration = progress.thinking_ms().unwrap();
        assert!(duration >= 2000);
        let finished_at = progress.thinking_finished_at().unwrap();
        progress.event(&ModelEvent::Text("!".into()));
        assert_eq!(progress.thinking_ms(), Some(duration));
        assert_eq!(progress.thinking_finished_at(), Some(finished_at));
        progress.event(&ModelEvent::Thinking("again".into()));
        assert_eq!(progress.thinking_finished_at(), None);
        assert_eq!(progress.thinking_ms(), None);
        progress.generation("local-qwen4");
        assert_eq!(progress.thinking_ms(), None);
        progress.event(&ModelEvent::Thinking("new".into()));
        progress.end_generation();
        assert!(progress.thinking.start.is_none());
        assert!(progress.thinking_ms().is_some());
    }

    #[test]
    fn a_tail_counts_the_bytes_it_drops_and_cuts_on_character_boundaries() {
        assert_eq!(tail_of(&["abc", "def"], 6), ("abcdef".into(), 0));
        // Dropping from the kept tail, never splitting "λ".
        assert_eq!(tail_of(&["abλ", "cd"], 5), ("bλcd".into(), 1));
        assert_eq!(tail_of(&["abλ", "cd"], 4), ("λcd".into(), 2));
        assert_eq!(tail_of(&["aλ", "bc"], 3), ("bc".into(), 3));
        // One piece at least as long as the limit replaces the tail.
        assert_eq!(tail_of(&["xyz", "🦊🦊"], 4), ("🦊".into(), 7));
        assert_eq!(tail_of(&["xyz", "🦊🦊"], 6), ("🦊".into(), 7));
        assert_eq!(tail_of(&["", "abcd"], 4), ("abcd".into(), 0));
        let pieces = ["思🙂", "λx", "🦊", "yz", "思思思", "a"];
        for limit in 1..16 {
            tail_of(&pieces.repeat(5), limit);
        }
    }

    #[test]
    fn secret_late_registration_discards_queued_tails_before_a_timer_flush() {
        let vault = crate::secrets::active::Vault::default();
        let secrets =
            Arc::new(crate::redact::SecretRedactor::default().with_active(vault.filter()));
        let snapshots = Arc::new(Snapshots::default());
        let mut progress = Progress::new(
            RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
            Some(snapshots.clone()),
        )
        .with_secrets(Some(&secrets));
        progress.generation("local");
        progress.event(&ModelEvent::Text("fixture-key".into()));
        assert!(progress.state.as_ref().unwrap().capture.is_some());
        vault
            .insert_bytes(
                secret_use::Reference::new(CommandId::new(), std::num::NonZeroU64::MIN),
                b"fixture-key",
            )
            .unwrap();
        progress.flush();
        assert!(snapshots.last().text.is_empty());
        assert!(progress.state.as_ref().unwrap().capture.is_none());
        progress.tool("call", "read", &serde_json::json!({"path":"fixture-key"}));
        assert!(snapshots.last().tools.is_empty());
        drop(vault);
        progress.flush();
        assert!(progress.lost_filter());
    }

    #[test]
    fn secret_stream_keeps_usage_without_raw_tails_or_expandable_fragments() {
        let snapshots = Arc::new(Snapshots::default());
        let mut progress = Progress::new(
            RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
            Some(snapshots.clone()),
        );
        let vault = crate::secrets::active::Vault::default();
        let secrets =
            Arc::new(crate::redact::SecretRedactor::default().with_active(vault.filter()));
        progress = progress.with_secrets(Some(&secrets));
        let reference = secret_use::Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        vault
            .insert_bytes(reference.clone(), b"fixture-key")
            .unwrap();
        progress.generation("local");
        for event in [
            ModelEvent::Thinking("fixture-".into()),
            ModelEvent::Thinking("key".into()),
            ModelEvent::Text("fixture-".into()),
            ModelEvent::Text("key".into()),
            ModelEvent::ToolCallFragment {
                index: 0,
                id: None,
                name: None,
                arguments: "fixture-key".into(),
            },
            ModelEvent::Notice("fixture-key".into()),
        ] {
            progress.event(&event);
            assert!(progress.state.as_ref().unwrap().capture.is_none());
        }
        progress.event(&ModelEvent::Usage(TokenUsage {
            output: 12,
            ..Default::default()
        }));
        progress.flush();
        let private = snapshots.last();
        assert!(private.text.is_empty() && private.thinking.is_empty());
        assert!(private.tools.is_empty() && private.notices.is_empty());
        assert_eq!(private.usage.output, 12);
        assert!(progress.thinking_ms().is_some());
        assert!(vault.clear(&reference));
        progress.event(&ModelEvent::Text("fixture-key".into()));
        progress.flush();
        assert!(snapshots.last().text.is_empty());
        assert!(progress.lost_filter());
        progress.generation("local");
        progress.event(&ModelEvent::Text("ordinary".into()));
        progress.flush();
        assert_eq!(snapshots.last().text, "ordinary");
    }

    #[test]
    fn reading_a_prompt_does_not_start_the_reply_or_survive_a_retry() {
        let snapshots = Arc::new(Snapshots::default());
        let mut progress = Progress::new(
            RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
            Some(snapshots.clone()),
        );
        let counts = quip_models::PromptProgress {
            total: 12_000,
            cache: 2_000,
            processed: 4_000,
            time_ms: 1_000,
        };
        progress.generation("local-qwen4");
        progress.reading(counts);
        progress.flush();
        let read = snapshots.last();
        assert_eq!(read.prefill.unwrap().eta_seconds, Some(4));
        assert_eq!(read.usage, TokenUsage::default());
        assert!(read.text.is_empty() && read.thinking.is_empty() && read.tools.is_empty());
        progress.event(&ModelEvent::Text("reply".into()));
        progress.flush();
        assert!(snapshots.last().prefill.is_none());
        assert_eq!(snapshots.last().cache_apart, Some(false));
        progress.generation("local-qwen4");
        progress.reading(counts);
        progress.generation("codex/gpt-5.5");
        assert_eq!(snapshots.last().cache_apart, Some(true));
        assert!(snapshots.last().prefill.is_none());
        progress.reading(counts);
        progress.phase(TurnPhase::Paused);
        assert!(snapshots.last().prefill.is_none());
    }

    #[test]
    fn the_chat_estimate_tracks_slowdown_until_a_retry_pause_or_reply() {
        let snapshots = Arc::new(Snapshots::default());
        let mut progress = Progress::new(
            RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
            Some(snapshots.clone()),
        );
        let counts = |x: u64| quip_models::PromptProgress {
            total: 800_000,
            cache: 0,
            processed: x * 100_000,
            time_ms: (30 * x + x * x) * 1000,
        };
        for reset in 0..3 {
            progress.generation("local-qwen4");
            for x in 1..=4 {
                progress.reading(counts(x));
            }
            progress.flush();
            assert!(
                snapshots
                    .last()
                    .prefill
                    .unwrap()
                    .eta_seconds
                    .unwrap()
                    .abs_diff(168)
                    <= 1
            );
            match reset {
                0 => progress.generation("local-qwen4"),
                1 => progress.phase(TurnPhase::Paused),
                _ => progress.event(&ModelEvent::Text("reply".into())),
            }
            progress.flush();
            assert!(snapshots.last().prefill.is_none());
            progress.reading(counts(5));
            progress.flush();
            assert_eq!(snapshots.last().prefill.unwrap().eta_seconds, Some(105));
        }
    }

    #[test]
    fn preview_offsets_follow_each_tail_and_restart_with_each_stream() {
        let snapshots = Arc::new(Snapshots::default());
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let mut progress = Progress::new(lease, Some(snapshots.clone()));
        progress.generation("local-qwen4");
        let text = "🦊λ".repeat(PREVIEW_TEXT_BYTES / 4);
        let thinking = "思".repeat(PREVIEW_THINKING_BYTES / 2);
        let arguments = "\"λ\"".repeat(PREVIEW_ARGUMENT_BYTES);
        for _ in 0..2 {
            progress.event(&ModelEvent::Text(text.clone()));
            progress.event(&ModelEvent::Thinking(thinking.clone()));
            progress.event(&ModelEvent::ToolCallFragment {
                index: 3,
                id: Some("call".into()),
                name: Some("write".into()),
                arguments: arguments.clone(),
            });
        }
        progress.flush();
        let first = snapshots.last();
        assert!(first.truncated);
        let (whole_text, whole_thinking, whole_arguments) =
            (text.repeat(2), thinking.repeat(2), arguments.repeat(2));
        assert_eq!(&whole_text[first.text_offset as usize..], first.text);
        assert_eq!(
            &whole_thinking[first.thinking_offset as usize..],
            first.thinking
        );
        let tool = &first.tools[0];
        assert_eq!(
            &whole_arguments[tool.arguments_offset as usize..],
            tool.arguments
        );
        assert!(first.text_offset > 0 && first.thinking_offset > 0 && tool.arguments_offset > 0);

        // A running tool replaces the streamed tails with a prefix of its
        // parsed arguments, re-encoded, in the same stream. It continues
        // none of them, so its offset is 0.
        let parsed = serde_json::json!({"content": whole_arguments});
        progress.tool("call", "write", &parsed);
        let executing = snapshots.last();
        assert_eq!(executing.phase, TurnPhase::ExecutingTool);
        assert_eq!(executing.stream_id, first.stream_id);
        let [running] = executing.tools.as_slice() else {
            panic!("only the running call: {:?}", executing.tools);
        };
        assert_eq!((running.index, running.arguments_offset), (0, 0));
        assert!(parsed.to_string().starts_with(&running.arguments));
        assert_eq!(executing.text_offset, first.text_offset);

        progress.generation("local-qwen4");
        progress.event(&ModelEvent::Text("next".into()));
        progress.flush();
        let second = snapshots.last();
        assert_ne!(second.stream_id, first.stream_id);
        assert_eq!((second.text.as_str(), second.text_offset), ("next", 0));
        assert_eq!(second.thinking_offset, 0);
        assert!(second.tools.is_empty());

        // Clearing a stream starts every offset again under a new id. It
        // publishes nothing and keeps the phase.
        progress.event(&ModelEvent::Text(text.clone()));
        progress.event(&ModelEvent::Thinking(thinking.clone()));
        progress.phase(TurnPhase::WaitingForModel);
        let waiting = snapshots.last();
        assert!(waiting.text_offset > 0 && waiting.thinking_offset > 0);
        let published = snapshots.0.lock().unwrap().len();
        progress.clear_stream();
        assert_eq!(snapshots.0.lock().unwrap().len(), published);
        progress.flush();
        let cleared = snapshots.last();
        assert_ne!(cleared.stream_id, waiting.stream_id);
        assert_eq!(cleared.phase, TurnPhase::WaitingForModel);
        assert_eq!(
            (
                cleared.text.as_str(),
                cleared.text_offset,
                cleared.thinking_offset
            ),
            ("", 0, 0)
        );
    }

    #[test]
    fn block_boundaries_separate_paragraphs_and_seals_are_never_shown() {
        let recorder = Arc::new(Snapshots::default());
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let mut progress = Progress::new(lease, Some(recorder.clone()));
        progress.generation("local-qwen4");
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
        let recorder = Arc::new(Snapshots::default());
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let mut progress = Progress::new(lease, Some(recorder.clone()));
        progress.notices(["Quip is using the Codex pipe.", ""]);
        let first = recorder.0.lock().unwrap().last().unwrap().notices.clone();
        assert_eq!(first, ["Quip is using the Codex pipe."]);

        progress.generation("local-qwen4");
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
