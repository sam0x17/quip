use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct Reader(Mutex<Option<(TurnPreview, PreviewInspection)>>);

impl TurnObserver for Reader {
    fn observe(&self, _: &TurnPreview) {}

    fn observe_truncated(&self, preview: &TurnPreview, inspection: PreviewInspection) {
        self.0
            .lock()
            .unwrap()
            .replace((preview.clone(), inspection));
    }
}

impl Reader {
    fn start(self: &Arc<Self>) -> Progress {
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let mut progress = Progress::new(lease, Some(self.clone()));
        progress.generation("local-qwen4");
        progress
    }

    fn snapshot(&self) -> (TurnPreview, PreviewInspection) {
        self.0.lock().unwrap().take().unwrap()
    }
}

#[test]
fn inspection_tracks_the_whole_generation_even_when_publications_are_missed() {
    let reader = Arc::new(Reader::default());
    let mut progress = reader.start();
    progress.notices(["once"]);
    progress.settings_unread(Some("settings"));
    let text = "🦊λ".repeat(PREVIEW_TEXT_BYTES);
    let thinking = "思".repeat(PREVIEW_THINKING_BYTES);
    let arguments = "λ".repeat(PREVIEW_ARGUMENT_BYTES);
    for kind in [BlockKind::Text, BlockKind::Thinking] {
        progress.event(&ModelEvent::Boundary(kind));
    }
    progress.event(&ModelEvent::Text(text.clone()));
    progress.event(&ModelEvent::Thinking(thinking.clone()));
    for index in 0..=MAX_PREVIEW_TOOLS as u32 {
        for fragment in ["start", "end"] {
            progress.event(&ModelEvent::ToolCallFragment {
                index,
                id: Some(fragment.into()),
                name: Some("x".repeat(48)),
                arguments: arguments.clone(),
            });
        }
    }
    progress.flush();
    let (tail, snapshot) = reader.snapshot();
    assert!(tail.truncated);
    assert_eq!(tail.tools.len(), MAX_PREVIEW_TOOLS);
    assert!(tail.tools[0].arguments_offset > 0);
    assert!(tail.text_offset > 0 && tail.thinking_offset > 0);
    assert_eq!(tail.notices, ["once"]);
    progress.event(&ModelEvent::Boundary(BlockKind::Text));
    progress.event(&ModelEvent::Text("more".into()));
    progress.event(&ModelEvent::Boundary(BlockKind::Thinking));
    progress.event(&ModelEvent::Thinking("later".into()));
    progress.flush();
    let (new_tail, newer) = reader.snapshot();
    assert!(snapshot.expand(new_tail.clone()).is_none());
    let first = snapshot.expand(tail.clone()).unwrap();
    assert_eq!(first.text, text);
    assert_eq!(first.thinking, thinking);
    assert!(!first.truncated && first.notices.is_empty() && first.settings_keys.is_none());
    assert_eq!((first.text_offset, first.thinking_offset), (0, 0));
    assert_eq!(first.tools.len(), MAX_PREVIEW_TOOLS + 1);
    for call in &first.tools {
        assert_eq!(call.call_id, "startend");
        assert_eq!(call.name.len(), 96);
        assert_eq!(call.arguments, arguments.repeat(2));
        assert_eq!(call.arguments_offset, 0);
    }
    let next = newer.expand(new_tail.clone()).unwrap();
    assert_eq!(next.text, format!("{text}\n\nmore"));
    assert_eq!(next.thinking, format!("{thinking}\n\nlater"));

    // Even without publishing the phase change, the old handle expires.
    progress.clear_stream();
    assert!(snapshot.expand(tail).is_none());
    assert!(newer.expand(new_tail).is_none());
    progress.generation("local-qwen4");
    progress.event(&ModelEvent::Text(text));
    progress.flush();
    let (tail, snapshot) = reader.snapshot();
    let next = snapshot.expand(tail.clone()).unwrap();
    assert!(next.tools.is_empty() && next.thinking.is_empty());
    progress.phase(TurnPhase::ExecutingTool);
    assert!(snapshot.expand(tail).is_none());
}

#[test]
fn oversized_inspection_retains_valid_suffixes_with_offsets_and_fits_the_frame() {
    let reader = Arc::new(Reader::default());
    let mut progress = reader.start();
    let text = "思".repeat(MAX_BYTES / 2);
    progress.event(&ModelEvent::Text("before".into()));
    progress.event(&ModelEvent::Text(text.clone()));
    progress.flush();
    let (tail, snapshot) = reader.snapshot();
    let expanded = snapshot.expand(tail.clone()).unwrap();
    assert!(expanded.text.len() <= MAX_BYTES && expanded.truncated);
    assert_eq!(expanded.text, text[expanded.text_offset as usize - 6..]);
    assert!(expanded.text.ends_with(&tail.text));

    let escaped = "\0".repeat(MAX_BYTES);
    progress.event(&ModelEvent::Thinking(escaped.clone()));
    for index in 0..=MAX_TOOLS as u32 {
        progress.event(&ModelEvent::ToolCallFragment {
            index,
            id: Some("\0".repeat(MAX_METADATA)),
            name: Some("\0".repeat(MAX_METADATA)),
            arguments: "\0".repeat(PREVIEW_ARGUMENT_BYTES * 5),
        });
    }
    progress.flush();
    let (tail, snapshot) = reader.snapshot();
    let expanded = snapshot.expand(tail.clone()).unwrap();
    assert!(expanded.truncated);
    assert!(expanded.text.ends_with(&tail.text));
    assert!(expanded.thinking.ends_with(&tail.thinking));
    assert_eq!(
        expanded.thinking,
        escaped[expanded.thinking_offset as usize..]
    );
    assert_eq!(expanded.tools.len(), MAX_TOOLS);
    let mut retained = expanded.text.len() + expanded.thinking.len();
    for call in &expanded.tools {
        retained += call.arguments.len();
        assert!(call.arguments.len() >= PREVIEW_ARGUMENT_BYTES);
        assert_eq!(
            call.arguments.len() + call.arguments_offset as usize,
            PREVIEW_ARGUMENT_BYTES * 5
        );
    }
    assert!(retained <= MAX_BYTES);
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        result: Ok(ServerResult::TurnPreview(Some(expanded))),
    };
    assert!(serde_json::to_vec(&response).unwrap().len() < MAX_FRAME_BYTES - 1024 * 1024);
}

#[test]
fn secret_registration_invalidates_a_previous_inspection_before_another_delta() {
    let vault = crate::secrets::active::Vault::default();
    let redactor = Arc::new(crate::redact::SecretRedactor::default().with_active(vault.filter()));
    let reader = Arc::new(Reader::default());
    let mut progress = reader.start().with_secrets(Some(&redactor));
    progress.event(&ModelEvent::Text("x".repeat(PREVIEW_TEXT_BYTES + 1)));
    progress.flush();
    let (tail, snapshot) = reader.snapshot();
    assert!(snapshot.expand(tail.clone()).is_some());
    let key = secret_use::Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    vault.insert_bytes(key.clone(), b"x").unwrap();
    assert!(snapshot.expand(tail.clone()).is_none());
    assert!(vault.clear(&key));
    assert!(snapshot.expand(tail).is_none());
    progress.flush();
    assert!(progress.lost_filter());
    let live = progress.state.as_ref().unwrap();
    assert!(live.preview.text.is_empty());
    assert!(live.capture.is_none());
}
