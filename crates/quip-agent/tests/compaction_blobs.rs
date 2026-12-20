use quip_agent::{
    compaction::*,
    context::{LocalEstimator, NativeProjection, project_native},
};
use quip_store::BlobStore;
use quip_types::*;
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

struct Fixture {
    root: tempfile::TempDir,
    blobs: BlobStore,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let blobs = BlobStore::open(root.path().join("blobs")).unwrap();
        Self { root, blobs }
    }
    fn put(&self, bytes: &[u8], media_type: &str) -> BlobRef {
        self.blobs
            .put(bytes, media_type, bytes.len() as u64)
            .unwrap()
    }
    fn path(&self, reference: &BlobRef) -> PathBuf {
        self.root.path().join("blobs").join(&reference.sha256)
    }
}

fn projection(contents: Vec<Vec<ContentBlock>>) -> NativeProjection {
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let mut parent = None;
    let messages = contents
        .into_iter()
        .enumerate()
        .flat_map(|(index, content)| {
            let mut messages = Vec::new();
            let call_id = content
                .iter()
                .any(|block| matches!(block, ContentBlock::Skill { .. }))
                .then(|| format!("load-skill-{index}"));
            if let Some(id) = &call_id {
                messages.push(Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolCall {
                        call_id: id.clone(),
                        name: "load_skill".into(),
                        arguments: serde_json::json!({}),
                        item: None,
                    }],
                    tool_call_id: None,
                    model: None,
                    usage: None,
                });
            }
            messages.push(Message {
                role: if call_id.is_some() {
                    Role::Tool
                } else {
                    Role::Assistant
                },
                content,
                tool_call_id: call_id,
                model: None,
                usage: None,
            });
            messages
        });
    let nodes = messages
        .map(|message| {
            let node = ConversationNode {
                step_ms: None,
                id: NodeId::new(),
                session_id,
                branch_id,
                parent,
                created_at: 1,
                payload: NodePayload::Message(message),
            };
            parent = Some(node.id);
            node
        })
        .collect::<Vec<_>>();
    project_native(&nodes).unwrap()
}

fn text_blob(source: BlobRef, kind: TextBlobKind) -> ContentBlock {
    ContentBlock::TextBlob {
        source,
        kind,
        preview: "Display-only preview must not enter the summary".into(),
        seal: None,
        item: None,
    }
}

fn plan<'a>(history: &'a NativeProjection, policy: CompactionPolicy) -> CompactionPlan<'a> {
    plan_compaction(
        history,
        71,
        policy,
        FixedContextCosts::default(),
        LocalEstimator::for_policy(policy),
        CompactionReason::CapacityRecovery,
    )
    .unwrap()
    .unwrap()
}

fn collect(mut cursor: TranscriptCursor<'_>, limit: usize) -> Result<String, CompactionError> {
    let mut result = String::new();
    while let Some((chunk, next)) = cursor.preview(limit)? {
        assert!(!chunk.is_empty() && chunk.len() <= limit.min(MAX_CHUNK_BYTES));
        result.push_str(&chunk);
        cursor = next;
    }
    Ok(result)
}

#[derive(Default)]
struct Recording {
    accepted: String,
    calls: usize,
    capacity: Option<usize>,
    corrupt_after_first: Option<PathBuf>,
}

impl SummaryProvider for Recording {
    async fn summarize(
        &mut self,
        request: SummaryRequest<'_>,
    ) -> Result<SummaryResponse, SummaryFailure> {
        self.calls += 1;
        assert!(
            request.estimated_input_tokens.tokens + request.max_output_tokens
                <= request.context_window
        );
        assert!(request.transcript_segment.len() <= MAX_CHUNK_BYTES);
        if self
            .capacity
            .is_some_and(|capacity| request.transcript_segment.len() > capacity)
        {
            return Err(SummaryFailure::Capacity("fixture chunk admission".into()));
        }
        self.accepted.push_str(request.transcript_segment);
        if let Some(path) = self.corrupt_after_first.take() {
            let mut bytes = fs::read(&path).unwrap();
            bytes[0] ^= 1;
            fs::write(path, bytes).unwrap();
        }
        Ok(SummaryResponse::text(
            "Retain the objective and exact identifiers.",
        ))
    }
}

#[tokio::test]
async fn large_skill_and_text_blob_use_full_bytes_through_capacity_retries() {
    let fixture = Fixture::new();
    let skill = "Skill rule 🦊\n".repeat(90_000);
    assert!(skill.len() > 1024 * 1024 && skill.len() <= MAX_SKILL_BODY_BYTES);
    let text = "α🦊line\n".repeat(210_000);
    assert!(text.len() > 2 * 1024 * 1024);
    let skill_source = fixture.put(skill.as_bytes(), "text/markdown");
    let text_source = fixture.put(text.as_bytes(), "text/plain");
    let history = projection(vec![vec![
        ContentBlock::Skill {
            name: "fixture-skill".into(),
            source_path: "/skills/fixture/SKILL.md".into(),
            source: skill_source.clone(),
        },
        text_blob(text_source, TextBlobKind::Text),
    ]]);
    let call = "\n[Assistant]\ntool_call_id: \n[ToolCall]\nid: load-skill-0\nname: load_skill\narguments: {}\n";
    let result = format!(
        "\n[Tool]\ntool_call_id: load-skill-0\n[Skill]\nname: fixture-skill\nsource: /skills/fixture/SKILL.md\nsha256: {}\n[Body]\n{skill}\n[Text]\n{text}\n",
        skill_source.sha256
    );
    let expected = format!("{call}{result}");
    assert_eq!(
        estimate_messages(&history.messages).tokens,
        estimate_text(call).tokens + estimate_text(&result).tokens
    );
    assert_eq!(
        collect(
            TranscriptCursor::with_blobs(&history.messages, &fixture.blobs),
            65_537
        )
        .unwrap(),
        expected
    );
    let mut policy = CompactionPolicy::mac_qwen();
    policy.chunk_bytes = 65_537;
    policy.minimum_chunk_bytes = 512;
    let original = history.clone();
    let mut provider = Recording {
        capacity: Some(16_385),
        ..Recording::default()
    };
    let prepared = prepare_checkpoint(
        plan(&history, policy).with_blob_store(&fixture.blobs),
        &mut provider,
        &Cancellation::default(),
    )
    .await
    .unwrap();
    assert_eq!(provider.accepted, expected);
    assert_eq!(prepared.summarized_bytes, expected.len() as u64);
    assert!(provider.calls > prepared.chunks);
    assert_eq!(prepared.source_revision, 71);
    assert_eq!(history, original);
}

#[test]
fn cursor_clones_keep_independent_offsets_across_multibyte_boundaries() {
    let fixture = Fixture::new();
    let body = format!(
        "{}🦊α{}",
        "a".repeat(MAX_CHUNK_BYTES - 1),
        "λ🙂".repeat(2_000)
    );
    let source = fixture.put(body.as_bytes(), "text/plain");
    let history = projection(vec![vec![text_blob(source, TextBlobKind::Thinking)]]);
    let expected = format!("\n[Assistant]\ntool_call_id: \n[Thinking]\n{body}\n");
    for limit in [4, 31, 4_097, MAX_CHUNK_BYTES] {
        let cursor = TranscriptCursor::with_blobs(&history.messages, &fixture.blobs);
        let (first, advanced) = cursor.preview(limit).unwrap().unwrap();
        let (retried, independently_advanced) = cursor.preview(limit).unwrap().unwrap();
        assert_eq!(first, retried);
        assert_eq!(
            collect(advanced, limit).unwrap(),
            collect(independently_advanced, limit).unwrap()
        );
        assert_eq!(collect(cursor, limit).unwrap(), expected);
    }
}

#[tokio::test]
async fn deferred_content_without_storage_fails_explicitly() {
    let fixture = Fixture::new();
    let source = fixture.put(b"Full original text", "text/plain");
    let history = projection(vec![vec![text_blob(source, TextBlobKind::Text)]]);
    let mut provider = Recording::default();
    assert_eq!(
        prepare_checkpoint(
            plan(&history, CompactionPolicy::mac_qwen()),
            &mut provider,
            &Cancellation::default()
        )
        .await
        .unwrap_err(),
        CompactionError::MissingBlobStore
    );
    assert_eq!(provider.calls, 0);
}

#[tokio::test]
async fn invalid_missing_corrupt_and_oversized_deferred_bodies_never_create_checkpoints() {
    for case in ["missing", "corrupt", "utf8", "skill_limit", "media"] {
        let fixture = Fixture::new();
        let bytes = if case == "utf8" {
            b"invalid\xfftail".as_slice()
        } else {
            b"Full original content".as_slice()
        };
        let mut source = fixture.put(
            bytes,
            if case == "skill_limit" {
                "text/markdown"
            } else {
                "text/plain"
            },
        );
        match case {
            "missing" => fs::remove_file(fixture.path(&source)).unwrap(),
            "corrupt" => fs::write(fixture.path(&source), b"corrupted body").unwrap(),
            "skill_limit" => source.byte_length = MAX_SKILL_BODY_BYTES as u64 + 1,
            "media" => source.media_type = "application/octet-stream".into(),
            _ => {}
        }
        let block = if case == "skill_limit" {
            ContentBlock::Skill {
                name: "too-large".into(),
                source_path: "/SKILL.md".into(),
                source,
            }
        } else {
            text_blob(source, TextBlobKind::Text)
        };
        let history = projection(vec![vec![block]]);
        let original = history.clone();
        let mut provider = Recording::default();
        if case == "skill_limit" || case == "media" {
            assert!(matches!(
                plan_compaction(
                    &history,
                    71,
                    CompactionPolicy::mac_qwen(),
                    FixedContextCosts::default(),
                    &LocalEstimator::REPLAY,
                    CompactionReason::CapacityRecovery
                ),
                Err(CompactionError::InvalidProjection(_))
            ));
            assert!(matches!(
                collect(
                    TranscriptCursor::with_blobs(&history.messages, &fixture.blobs),
                    MAX_CHUNK_BYTES
                ),
                Err(CompactionError::InvalidBlobContent(_))
            ));
            continue;
        }
        let result = prepare_checkpoint(
            plan(&history, CompactionPolicy::mac_qwen()).with_blob_store(&fixture.blobs),
            &mut provider,
            &Cancellation::default(),
        )
        .await;
        assert!(
            matches!(
                result,
                Err(CompactionError::Blob(_) | CompactionError::InvalidBlobContent(_))
            ),
            "{case}: {result:?}"
        );
        assert_eq!(provider.calls, 0, "{case}");
        assert_eq!(history, original);
    }
}

#[tokio::test]
async fn later_blob_is_verified_only_when_reached_and_failure_preserves_history() {
    let fixture = Fixture::new();
    let source = fixture.put(b"Later original text", "text/plain");
    let history = projection(vec![
        vec![ContentBlock::text("Earlier history\n".repeat(1_000))],
        vec![text_blob(source.clone(), TextBlobKind::Text)],
    ]);
    let original = history.clone();
    let mut policy = CompactionPolicy::mac_qwen();
    policy.chunk_bytes = 512;
    policy.minimum_chunk_bytes = 128;
    let mut provider = Recording {
        corrupt_after_first: Some(fixture.path(&source)),
        ..Recording::default()
    };
    let result = prepare_checkpoint(
        plan(&history, policy).with_blob_store(&fixture.blobs),
        &mut provider,
        &Cancellation::default(),
    )
    .await;
    assert!(matches!(result, Err(CompactionError::Blob(_))));
    assert!(
        provider.calls > 0,
        "later content must not be hydrated before earlier chunks succeed"
    );
    assert!(!provider.accepted.contains("Later original text"));
    assert_eq!(history, original);
}

#[tokio::test]
async fn retained_deferred_body_is_counted_without_opening_it() {
    let fixture = Fixture::new();
    let source = fixture.put(b"Retained latest text", "text/plain");
    fs::remove_file(fixture.path(&source)).unwrap();
    let history = projection(vec![
        vec![ContentBlock::text("old history ".repeat(10_000))],
        vec![text_blob(source, TextBlobKind::Text)],
    ]);
    let selected = plan_compaction(
        &history,
        71,
        CompactionPolicy::mac_qwen(),
        FixedContextCosts::default(),
        &LocalEstimator::REPLAY,
        CompactionReason::Manual,
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.messages_to_summarize().len(), 1);
    assert!(selected.first_kept.is_some());
    let mut provider = Recording::default();
    let prepared = prepare_checkpoint(
        selected.with_blob_store(&fixture.blobs),
        &mut provider,
        &Cancellation::default(),
    )
    .await
    .unwrap();
    assert!(prepared.first_kept.is_some());
    assert!(!provider.accepted.contains("Retained latest text"));
}

#[tokio::test]
async fn excluded_reasoning_is_neither_opened_counted_nor_summarized() {
    let fixture = Fixture::new();
    let source = fixture.put(b"Hidden thinking body", "text/plain");
    fs::remove_file(fixture.path(&source)).unwrap();
    let history = projection(vec![vec![
        ContentBlock::thinking("Hidden inline thinking"),
        text_blob(source, TextBlobKind::Thinking),
        ContentBlock::text("Visible text"),
    ]]);
    let visible = projection(vec![vec![ContentBlock::text("Visible text")]]);
    assert_eq!(
        estimate_messages_for_context(&history.messages, false),
        estimate_messages(&visible.messages)
    );
    assert!(
        estimate_messages(&history.messages).tokens
            > estimate_messages_for_context(&history.messages, false).tokens
    );
    let mut policy = CompactionPolicy::mac_qwen();
    policy.replay_thinking = false;
    let mut provider = Recording::default();
    prepare_checkpoint(
        plan(&history, policy),
        &mut provider,
        &Cancellation::default(),
    )
    .await
    .unwrap();
    assert!(provider.accepted.contains("Visible text"));
    assert!(!provider.accepted.contains("Hidden"));
    assert!(!provider.accepted.contains("[Thinking]"));
}

#[test]
fn retrying_first_blob_chunk_reuses_the_verified_reader() {
    let fixture = Fixture::new();
    let body = "verified 🦊 text\n".repeat(2_000);
    let source = fixture.put(body.as_bytes(), "text/plain");
    let history = projection(vec![vec![text_blob(source.clone(), TextBlobKind::Text)]]);
    let cursor = TranscriptCursor::with_blobs(&history.messages, &fixture.blobs);
    let (first, _) = cursor.preview(4_096).unwrap().unwrap();
    // The pinned verified inode remains readable. A retry must neither reopen
    // this path nor rescan the full body from the blob directory.
    fs::remove_file(fixture.path(&source)).unwrap();
    let (retry, _) = cursor.preview(4_096).unwrap().unwrap();
    assert_eq!(retry, first);
    assert!(collect(cursor, 4_096).unwrap().contains(&body));
}

#[test]
fn a_shorter_retry_reuses_all_verified_readers_in_a_batch() {
    let fixture = Fixture::new();
    let first_body = "First complete body 🦊";
    let second_body = "Second body α".repeat(2_000);
    let first = fixture.put(first_body.as_bytes(), "text/plain");
    let second = fixture.put(second_body.as_bytes(), "text/plain");
    let history = projection(vec![vec![
        text_blob(first.clone(), TextBlobKind::Text),
        text_blob(second.clone(), TextBlobKind::Text),
    ]]);
    let cursor = TranscriptCursor::with_blobs(&history.messages, &fixture.blobs);
    let (initial, _) = cursor.preview(MAX_CHUNK_BYTES).unwrap().unwrap();
    let inline = projection(vec![vec![
        ContentBlock::text(first_body),
        ContentBlock::text(second_body),
    ]]);
    let expected = collect(TranscriptCursor::new(&inline.messages), MAX_CHUNK_BYTES).unwrap();
    assert_eq!(initial, expected);
    fs::remove_file(fixture.path(&first)).unwrap();
    fs::remove_file(fixture.path(&second)).unwrap();
    let (retry, next) = cursor.preview(128).unwrap().unwrap();
    assert!(retry.contains("Second body α"));
    let whole = format!("{retry}{}", collect(next, 4_096).unwrap());
    assert_eq!(whole, expected);
}

#[test]
fn cached_bodies_keep_the_same_chunk_boundaries_on_retry() {
    let fixture = Fixture::new();
    let source = fixture.put(b"repeated reasoning", "text/plain");
    let history = projection(vec![vec![
        text_blob(source.clone(), TextBlobKind::Thinking);
        9
    ]]);
    let cursor = TranscriptCursor::with_blobs(&history.messages, &fixture.blobs);
    let (first, _) = cursor.preview(MAX_CHUNK_BYTES).unwrap().unwrap();
    assert_eq!(first.matches("repeated reasoning").count(), 8);
    fs::remove_file(fixture.path(&source)).unwrap();
    let (retry, next) = cursor.preview(MAX_CHUNK_BYTES).unwrap().unwrap();
    assert_eq!(retry, first);
    assert_eq!(
        collect(next, MAX_CHUNK_BYTES)
            .unwrap()
            .matches("repeated reasoning")
            .count(),
        1
    );
}

#[tokio::test]
async fn checkpoints_batch_deferred_reasoning_in_order_and_open_later_batches_lazily() {
    let fixture = Fixture::new();
    // The last case hits the byte limit before the reader limit.
    for (count, length, calls) in [
        (5, 36_000, 1),
        (8, 18_000, 1),
        (15, 18_000, 2),
        (15, 64_000, 5),
    ] {
        let mut deferred = Vec::new();
        let mut inline = Vec::new();
        let mut ninth = None;
        for index in 0..count {
            let body = format!("Reasoning step {index} 🦊{}", "x".repeat(length));
            let source = fixture.put(body.as_bytes(), "text/plain");
            if index == 8 && calls == 2 {
                ninth = Some(fixture.path(&source));
            }
            deferred.push(vec![text_blob(source, TextBlobKind::Thinking)]);
            inline.push(vec![ContentBlock::thinking(body)]);
        }
        let history = projection(deferred);
        let inline = projection(inline);
        let expected = collect(TranscriptCursor::new(&inline.messages), MAX_CHUNK_BYTES).unwrap();
        let mut provider = Recording::default();
        let prepared = prepare_checkpoint(
            plan(
                &history,
                CompactionPolicy::for_capacity(262_144, 32_768).unwrap(),
            )
            .with_blob_store(&fixture.blobs),
            &mut provider,
            &Cancellation::default(),
        )
        .await
        .unwrap();
        assert_eq!(provider.calls, calls);
        assert_eq!(prepared.chunks, calls);
        assert_eq!(provider.accepted, expected);

        if let Some(path) = ninth {
            fs::remove_file(path).unwrap();
            let cursor = TranscriptCursor::with_blobs(&history.messages, &fixture.blobs);
            let (first, next) = cursor.preview(MAX_CHUNK_BYTES).unwrap().unwrap();
            assert!(first.contains("Reasoning step 7 🦊"));
            assert!(matches!(
                next.preview(MAX_CHUNK_BYTES),
                Err(CompactionError::Blob(_))
            ));
        }
    }
}

#[tokio::test]
async fn invalid_utf8_in_a_later_blob_page_cannot_commit_a_partial_summary() {
    let fixture = Fixture::new();
    let mut bytes = "valid data λ\n".repeat(30_000).into_bytes();
    assert!(bytes.len() > MAX_CHUNK_BYTES);
    bytes.push(0xff);
    let source = fixture.put(&bytes, "text/plain");
    let history = projection(vec![vec![text_blob(source, TextBlobKind::Text)]]);
    let original = history.clone();
    let mut policy = CompactionPolicy::mac_qwen();
    policy.chunk_bytes = 16_384;
    let mut provider = Recording::default();
    let result = prepare_checkpoint(
        plan(&history, policy).with_blob_store(&fixture.blobs),
        &mut provider,
        &Cancellation::default(),
    )
    .await;
    assert!(matches!(
        result,
        Err(CompactionError::InvalidBlobContent(_))
    ));
    assert!(provider.calls > 0);
    assert!(provider.accepted.contains("valid data λ"));
    assert_eq!(history, original);
}
