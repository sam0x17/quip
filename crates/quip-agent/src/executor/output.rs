use super::*;

/// Recovery chosen for this discarded output. The next request can still
/// fail, so this describes only the decision at the time of the attempt.
pub(super) enum PartialRecovery {
    Output,
    Capacity,
}

// A completed stream can still be rejected or retried as an empty reply.
// Keep its counters and route, but only accepted replies contribute timing.
fn interrupted_usage(usage: &TokenUsage) -> TokenUsage {
    let mut usage = usage.clone();
    if let Some(sample) = &mut usage.generation {
        sample.first_output_ms = None;
        sample.decode_us = None;
        sample.thinking_finished_at = None;
    }
    usage
}

impl Executor {
    pub(super) fn bound_content(
        &self,
        blocks: Vec<ContentBlock>,
    ) -> Result<Vec<ContentBlock>, ExecutorError> {
        Ok(bound_content(&self.blobs, blocks)?)
    }

    // A normal shell preview can be larger than the journal's inline
    // limit. If storage is unavailable, keep a UTF-8 tail after filtering
    // secrets, including when the first failure is this preview itself.
    pub(super) fn bound_shell_preview(
        &self,
        outcome: &mut ToolOutcome,
    ) -> Result<(), ExecutorError> {
        let details = &mut outcome.structured_content;
        if let Some(ContentBlock::Text { text, .. }) = outcome.content.first_mut()
            && text.len() > MAX_TEXT_BLOB_PREVIEW_BYTES
        {
            if details["output_store_failed"] != true {
                if let Ok(content) = self.bound_content(outcome.content.clone()) {
                    outcome.content = content;
                    return Ok(());
                }
                outcome.is_error = true;
                details["output_complete"] = false.into();
                details["output_store_failed"] = true.into();
                outcome.content.push(ContentBlock::text(
                    "Quip could not save the full preview. Check the command's effects before retrying and continue with the remaining work.",
                ));
            }
            let ContentBlock::Text { text, .. } = &mut outcome.content[0] else {
                unreachable!()
            };
            let mut start = text.len() - MAX_TEXT_BLOB_PREVIEW_BYTES;
            while !text.is_char_boundary(start) {
                start += 1;
            }
            text.drain(..start);
            details["display_truncated"] = true.into();
            details["display_bytes"] = text.len().into();
            details["display_lines"] = text.lines().count().into();
            details["display_complete_lines"] =
                text.bytes().filter(|&byte| byte == b'\n').count().into();
        }
        outcome.content = self.bound_content(std::mem::take(&mut outcome.content))?;
        Ok(())
    }

    pub(super) fn bound_message(&self, message: &mut Message) -> Result<(), MessageError> {
        bound_message(&self.blobs, message)
    }

    pub(super) async fn persist_rejected_message(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        message: &Message,
        reason: &str,
        retrying: bool,
    ) -> Result<(), ExecutorError> {
        let mut content = Vec::new();
        let mut calls = Vec::new();
        for block in &message.content {
            if let ContentBlock::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } = block
            {
                let bytes = serde_json::to_vec(arguments)
                    .map_err(|error| ExecutorError::Invariant(error.to_string()))?;
                let source =
                    self.blobs
                        .put(bytes.as_slice(), "application/json", bytes.len() as u64)?;
                calls.push(serde_json::json!({"id":call_id,"name":name,"arguments_blob":source}));
            } else {
                // A rejected response is never sent again, so its seals
                // would only take room its record may not have.
                let mut block = block.clone();
                take_seal(&mut block);
                content.push(block);
            }
        }
        let mut details = serde_json::json!({"tool_calls":calls});
        if retrying {
            details["output_recovery"] = true.into();
        }
        *branch = self
            .append(
                lease,
                branch,
                NodePayload::InterruptedAssistant {
                    run_id: lease.run_id,
                    content,
                    model: message.model.clone(),
                    usage: message.usage.as_ref().map(interrupted_usage),
                    reason: reason.into(),
                    partial_response: details,
                    failure: None,
                },
            )
            .await?;
        Ok(())
    }

    /// Keep a failed or cancelled attempt as non-executable history, named
    /// with `model`, the model its route requested. Partial tool arguments
    /// stay in blobs and are never projected. `failure` classifies a model
    /// failure; a cancellation or engine stop has none.
    pub(super) async fn persist_partial(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        (partial, model, step_ms): (&PartialResponse, &str, Option<u64>),
        reason: &str,
        failure: Option<AttemptFailure>,
        recovery: Option<PartialRecovery>,
    ) -> Result<(), ExecutorError> {
        let mut content = Vec::new();
        if !partial.thinking.is_empty() {
            content.push(ContentBlock::thinking(partial.thinking.clone()));
        }
        if !partial.text.is_empty() {
            content.push(ContentBlock::text(&partial.text));
        }
        let mut calls = Vec::new();
        for call in &partial.tool_calls {
            let source = self.blobs.put(
                call.arguments.as_bytes(),
                "text/plain",
                call.arguments.len() as u64,
            )?;
            calls.push(serde_json::json!({"index":call.index,"id":call.id,"name":call.name,"arguments_blob":source}));
        }
        let mut details = serde_json::json!({"tool_calls":calls,"finish_reason":format!("{:?}",partial.finish_reason)});
        match recovery {
            Some(PartialRecovery::Output) => details["output_recovery"] = true.into(),
            Some(PartialRecovery::Capacity) => details["capacity_recovery"] = true.into(),
            None => {}
        }
        let payload = NodePayload::InterruptedAssistant {
            run_id: lease.run_id,
            content: self.bound_content(content)?,
            model: Some(model.to_owned()),
            usage: Some(interrupted_usage(&partial.usage)),
            reason: reason.to_owned(),
            partial_response: details,
            failure,
        };
        *branch = self.append_timed(lease, branch, payload, step_ms).await?;
        Ok(())
    }
}

/// Largest serialized assistant message, so that its node fits a journal
/// record.
const MAX_MESSAGE_BYTES: usize = quip_store::MAX_RECORD_BYTES / 2;

/// Only an otherwise valid message that exceeded the inline limit can
/// be corrected by the model. A storage failure stops the attempt.
#[derive(Debug, thiserror::Error)]
pub(super) enum MessageError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{TOOL_ARGUMENTS_TOO_LARGE}")]
    TooLarge,
}

/// Bound an assistant message for the journal. Long text and thinking move
/// into blobs. When the message is still too large, its item tags' replay
/// records are dropped, largest first, then its seals, largest first,
/// until it fits: each block keeps its readable text and its parsed call,
/// losing only the Codex pipe's copy of the item as received, which Quip
/// then replays in its own form, and the opaque reasoning, so the response
/// is kept and the turn continues. Only content without either, in
/// practice tool arguments, can make the message too large to keep.
fn bound_message(blobs: &BlobStore, message: &mut Message) -> Result<(), MessageError> {
    message.content = bound_content(blobs, std::mem::take(&mut message.content))?;
    shed_replays_and_seals(message, MAX_MESSAGE_BYTES);
    if serialized_size(&message, MAX_MESSAGE_BYTES).is_none() {
        return Err(MessageError::TooLarge);
    }
    Ok(())
}

/// Drop replay records, then seals, each largest first, until `message`
/// serializes in at most `limit` bytes or has neither left.
fn shed_replays_and_seals(message: &mut Message, limit: usize) {
    if serialized_size(&message, limit).is_some() {
        return;
    }
    let Some(mut excess) =
        serialized_size(&message, usize::MAX).map(|length| length.saturating_sub(limit))
    else {
        return;
    };
    let replays = message
        .content
        .iter()
        .enumerate()
        .filter_map(|(index, block)| Some((replay_bytes(block.item()?)?, index)))
        .collect::<Vec<_>>();
    let seals = message
        .content
        .iter()
        .enumerate()
        .filter_map(|(index, block)| Some((sealed_bytes(block.seal()?), index)))
        .collect::<Vec<_>>();
    for (mut found, take) in [
        (replays, take_replay as fn(&mut ContentBlock)),
        (seals, take_seal),
    ] {
        // Stable, so equal sizes go in block order.
        found.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
        for (bytes, index) in found {
            if excess == 0 {
                return;
            }
            take(&mut message.content[index]);
            excess = excess.saturating_sub(bytes);
        }
    }
}

/// Bytes a tag's replay record adds to its block's JSON, when it has one:
/// the tag's own bytes less those of the tag without it, or, when nothing
/// else is left in the tag, which then goes too, `,"item":` and the tag.
fn replay_bytes(tag: &ItemTag) -> Option<usize> {
    tag.replay.as_ref()?;
    let size = |tag: &ItemTag| serialized_size(tag, usize::MAX).unwrap_or(usize::MAX);
    let without = ItemTag {
        replay: None,
        ..tag.clone()
    };
    Some(if without.clone().boxed().is_none() {
        size(tag).saturating_add(8)
    } else {
        size(tag).saturating_sub(size(&without))
    })
}

fn take_replay(block: &mut ContentBlock) {
    if let ContentBlock::Text { item, .. }
    | ContentBlock::TextBlob { item, .. }
    | ContentBlock::ToolCall { item, .. } = block
        && let Some(tag) = item.take()
    {
        *item = ItemTag {
            replay: None,
            ..*tag
        }
        .boxed();
    }
}

/// Bytes a seal adds to its block's JSON: `,"seal":` and the seal.
fn sealed_bytes(seal: &ReasoningSeal) -> usize {
    serialized_size(seal, usize::MAX).map_or(usize::MAX, |length| length + 8)
}

fn take_seal(block: &mut ContentBlock) {
    if let ContentBlock::Thinking { seal, .. } | ContentBlock::TextBlob { seal, .. } = block {
        *seal = None;
    }
}

/// Move long text and thinking into blobs, keeping a short preview. A
/// thinking block's seal and a text block's item tag move with their text,
/// and a seal over [`MAX_SEAL_PAYLOAD_BYTES`] is dropped while its text is
/// kept.
fn bound_content(
    blobs: &BlobStore,
    blocks: Vec<ContentBlock>,
) -> Result<Vec<ContentBlock>, StoreError> {
    let mut result = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text, item } if text.len() > MAX_TEXT_BLOB_PREVIEW_BYTES => {
                result.push(text_blob(blobs, text, TextBlobKind::Text, None, item)?);
            }
            ContentBlock::Thinking { text, seal } => {
                let seal = seal.filter(|seal| seal.byte_length() <= MAX_SEAL_PAYLOAD_BYTES);
                result.push(if text.len() > MAX_TEXT_BLOB_PREVIEW_BYTES {
                    text_blob(blobs, text, TextBlobKind::Thinking, seal, None)?
                } else {
                    ContentBlock::Thinking { text, seal }
                });
            }
            block => result.push(block),
        }
    }
    Ok(result)
}

fn text_blob(
    blobs: &BlobStore,
    text: String,
    kind: TextBlobKind,
    seal: Option<Box<ReasoningSeal>>,
    item: Option<Box<ItemTag>>,
) -> Result<ContentBlock, StoreError> {
    let source = blobs.put(text.as_bytes(), "text/plain", text.len() as u64)?;
    let mut end = MAX_TEXT_BLOB_PREVIEW_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Ok(ContentBlock::TextBlob {
        source,
        preview: text[..end].to_owned(),
        kind,
        seal,
        item,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_attempt_keeps_usage_but_never_a_rate() {
        let usage = TokenUsage {
            output: 100,
            generation: Some(Box::new(GenerationSample {
                backend: "oMLX".into(),
                first_output_ms: Some(25),
                decode_us: Some(2_000_000),
                ..Default::default()
            })),
            ..Default::default()
        };
        let interrupted = interrupted_usage(&usage);
        assert_eq!(interrupted.output, 100);
        let sample = interrupted.generation.unwrap();
        assert_eq!(sample.backend, "oMLX");
        assert_eq!((sample.first_output_ms, sample.decode_us), (None, None));
    }

    fn seal(payload: String) -> Box<ReasoningSeal> {
        Box::new(ReasoningSeal {
            family: SealFamily::Anthropic,
            model: "claude-opus-5-5".into(),
            endpoint: "3f9c0a61d2b84e07".into(),
            kind: SealKind::Signature,
            payload,
            item_id: None,
            summary: Vec::new(),
        })
    }

    #[test]
    fn a_seal_moves_with_long_thinking_into_its_blob_and_survives_the_store() {
        let blobs = BlobStore::in_memory();
        let long = "λ".repeat(MAX_TEXT_BLOB_PREVIEW_BYTES);
        let short = seal("SIG-SHORT".into());
        let moved = seal("SIG-LONG".into());
        let bounded = bound_content(
            &blobs,
            vec![
                ContentBlock::Thinking {
                    text: "brief".into(),
                    seal: Some(short.clone()),
                },
                ContentBlock::Thinking {
                    text: long.clone(),
                    seal: Some(moved.clone()),
                },
                ContentBlock::text(long.clone()),
            ],
        )
        .unwrap();
        assert_eq!(
            bounded[0],
            ContentBlock::Thinking {
                text: "brief".into(),
                seal: Some(short),
            }
        );
        let ContentBlock::TextBlob {
            source,
            preview,
            kind: TextBlobKind::Thinking,
            seal: Some(kept),
            ..
        } = &bounded[1]
        else {
            panic!(
                "long thinking becomes a sealed reasoning blob: {:?}",
                bounded[1]
            );
        };
        assert_eq!(kept, &moved);
        assert!(preview.len() <= MAX_TEXT_BLOB_PREVIEW_BYTES && long.starts_with(preview.as_str()));
        assert_eq!(
            blobs.read_range(source, 0, long.len()).unwrap(),
            long.as_bytes()
        );
        assert!(matches!(
            &bounded[2],
            ContentBlock::TextBlob {
                kind: TextBlobKind::Text,
                seal: None,
                ..
            }
        ));
        // The stored form keeps both seals byte for byte.
        let stored = serde_json::to_string(&bounded).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<ContentBlock>>(&stored).unwrap(),
            bounded
        );
    }

    #[test]
    fn an_item_tag_moves_with_long_text_into_its_blob() {
        let blobs = BlobStore::in_memory();
        let long = "final answer ".repeat(MAX_TEXT_BLOB_PREVIEW_BYTES / 8);
        let item = ItemTag {
            id: Some("msg_1".into()),
            phase: Some("final_answer".into()),
            replay: None,
        }
        .boxed();
        let short = ContentBlock::Text {
            text: "preamble".into(),
            item: item.clone(),
        };
        let bounded = bound_content(
            &blobs,
            vec![
                short.clone(),
                ContentBlock::Text {
                    text: long.clone(),
                    item: item.clone(),
                },
            ],
        )
        .unwrap();
        assert_eq!(bounded[0], short);
        let ContentBlock::TextBlob {
            source,
            kind: TextBlobKind::Text,
            seal: None,
            item: kept,
            ..
        } = &bounded[1]
        else {
            panic!("long text becomes a text blob: {:?}", bounded[1]);
        };
        assert_eq!(kept, &item);
        assert_eq!(
            blobs.read_range(source, 0, long.len()).unwrap(),
            long.as_bytes()
        );
    }

    #[test]
    fn an_oversized_seal_is_dropped_and_its_text_kept() {
        let blobs = BlobStore::in_memory();
        let payload = "x".repeat(MAX_SEAL_PAYLOAD_BYTES);
        for text in [
            "short".to_owned(),
            "y".repeat(MAX_TEXT_BLOB_PREVIEW_BYTES + 1),
        ] {
            let bounded = bound_content(
                &blobs,
                vec![ContentBlock::Thinking {
                    text: text.clone(),
                    seal: Some(seal(payload.clone())),
                }],
            )
            .unwrap();
            assert_eq!(bounded[0].seal(), None);
            match &bounded[0] {
                ContentBlock::Thinking { text: kept, .. } => assert_eq!(kept, &text),
                ContentBlock::TextBlob { source, .. } => {
                    assert_eq!(source.byte_length, text.len() as u64)
                }
                other => panic!("unexpected block {other:?}"),
            }
        }
    }

    fn sealed_thinking(text: &str, payload_bytes: usize) -> ContentBlock {
        ContentBlock::Thinking {
            text: text.into(),
            seal: Some(seal("x".repeat(payload_bytes))),
        }
    }

    fn assistant(content: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::Assistant,
            content,
            tool_call_id: None,
            model: Some("claude/claude-opus-5-5".into()),
            usage: None,
        }
    }

    fn kept_seals(message: &Message) -> Vec<usize> {
        message
            .content
            .iter()
            .map(|block| block.seal().map_or(0, |seal| seal.payload.len()))
            .collect()
    }

    #[test]
    fn seals_are_dropped_largest_first_until_the_message_fits_its_record() {
        let blobs = BlobStore::in_memory();
        const KIB: usize = 1024;
        // One seal larger than a message can hold, as long reasoning gives.
        let mut single = assistant(vec![
            sealed_thinking("reasoning one", 600 * KIB),
            ContentBlock::text("answer"),
        ]);
        bound_message(&blobs, &mut single).unwrap();
        assert_eq!(kept_seals(&single), [0, 0]);
        assert_eq!(
            single.content,
            [
                ContentBlock::thinking("reasoning one"),
                ContentBlock::text("answer")
            ]
        );

        // Several seals that fit alone but not together: the largest go
        // first, and only as many as needed.
        let mut several = assistant(vec![
            sealed_thinking("a", 100 * KIB),
            sealed_thinking("b", 200 * KIB),
            sealed_thinking("c", 150 * KIB),
            sealed_thinking("d", 200 * KIB),
            ContentBlock::ToolCall {
                call_id: "call_1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "src/lib.rs"}),
                item: None,
            },
        ]);
        bound_message(&blobs, &mut several).unwrap();
        assert_eq!(
            kept_seals(&several),
            [100 * KIB, 0, 150 * KIB, 200 * KIB, 0]
        );
        let ContentBlock::Thinking { text, .. } = &several.content[1] else {
            panic!("thinking expected");
        };
        assert_eq!(text, "b");
        let size = serialized_size(&several, usize::MAX).unwrap();
        assert!(size <= MAX_MESSAGE_BYTES, "{size}");

        // A seal at the per-seal limit is dropped, because no message can
        // hold it; one that leaves the message exactly at its limit is kept.
        let mut at_seal_limit =
            assistant(vec![sealed_thinking("long", 0), ContentBlock::text("ok")]);
        let ContentBlock::Thinking {
            seal: Some(seal), ..
        } = &mut at_seal_limit.content[0]
        else {
            unreachable!();
        };
        seal.payload = "x".repeat(MAX_SEAL_PAYLOAD_BYTES - seal.byte_length());
        let mut exact = at_seal_limit.clone();
        bound_message(&blobs, &mut at_seal_limit).unwrap();
        assert_eq!(kept_seals(&at_seal_limit), [0, 0]);
        let overhead = serialized_size(&exact, usize::MAX).unwrap() - MAX_MESSAGE_BYTES;
        let ContentBlock::Thinking {
            seal: Some(seal), ..
        } = &mut exact.content[0]
        else {
            unreachable!();
        };
        seal.payload.truncate(seal.payload.len() - overhead);
        let fits = exact.clone();
        bound_message(&blobs, &mut exact).unwrap();
        assert_eq!(exact, fits);
        assert_eq!(serialized_size(&exact, usize::MAX), Some(MAX_MESSAGE_BYTES));
        let ContentBlock::Thinking {
            seal: Some(seal), ..
        } = &mut exact.content[0]
        else {
            unreachable!();
        };
        seal.payload.push('x');
        bound_message(&blobs, &mut exact).unwrap();
        assert_eq!(kept_seals(&exact), [0, 0]);

        // Every message the bound keeps fits a journal record as a node.
        for message in [single, several, at_seal_limit, fits] {
            let node = serde_json::to_vec(&NodePayload::Message(message)).unwrap();
            assert!(node.len() < quip_store::MAX_RECORD_BYTES);
        }
    }

    fn replayed_call(call_id: &str, raw_bytes: usize, id: Option<&str>) -> ContentBlock {
        ContentBlock::ToolCall {
            call_id: call_id.into(),
            name: "write".into(),
            arguments: serde_json::json!({"n": 1}),
            item: ItemTag {
                id: id.map(str::to_owned),
                phase: None,
                replay: Some(Box::new(ItemReplay {
                    endpoint: "3f9c0a61d2b84e07".into(),
                    model: "gpt-6.2-sol".into(),
                    raw: format!("\"{}\"", "x".repeat(raw_bytes)),
                })),
            }
            .boxed(),
        }
    }

    fn kept_replays(message: &Message) -> Vec<bool> {
        message
            .content
            .iter()
            .map(|block| block.item().is_some_and(|tag| tag.replay.is_some()))
            .collect()
    }

    /// Replay records count toward the bound, and go before any seal,
    /// largest first, and only as many as needed: the calls keep their
    /// parsed arguments, and a tag left empty goes with its record.
    #[test]
    fn replay_records_are_dropped_before_seals_until_the_message_fits() {
        let blobs = BlobStore::in_memory();
        const KIB: usize = 60 * 1024;
        let calls = |count: usize| {
            (0..count)
                .map(|n| replayed_call(&format!("call_{n}"), KIB, (n % 2 == 0).then_some("fc_1")))
                .collect::<Vec<_>>()
        };
        // Replays alone too large: some go, the seal stays.
        let mut content = vec![sealed_thinking("plan", 64)];
        content.extend(calls(9));
        let mut message = assistant(content);
        bound_message(&blobs, &mut message).unwrap();
        let kept = kept_replays(&message);
        assert!(kept.iter().any(|kept| *kept), "{kept:?}");
        assert!(kept.iter().skip(1).any(|kept| !*kept), "{kept:?}");
        assert_eq!(kept_seals(&message)[0], 64);
        assert!(serialized_size(&message, usize::MAX).unwrap() <= MAX_MESSAGE_BYTES);
        for block in &message.content[1..] {
            let ContentBlock::ToolCall {
                arguments, item, ..
            } = block
            else {
                panic!("a call expected");
            };
            assert_eq!(arguments, &serde_json::json!({"n": 1}));
            // An id survives its record; a tag that held only the record goes.
            if let Some(tag) = item {
                assert!(tag.id.is_some() || tag.replay.is_some());
            }
        }

        // Every replay record gone and still too large: then the seals go.
        let seal = 200 * 1024;
        let mut content = vec![
            sealed_thinking("a", seal),
            sealed_thinking("b", seal),
            sealed_thinking("c", seal),
        ];
        content.extend(calls(2));
        let mut message = assistant(content);
        bound_message(&blobs, &mut message).unwrap();
        assert_eq!(kept_replays(&message), [false; 5]);
        assert_eq!(kept_seals(&message), [0, seal, seal, 0, 0]);

        // The bytes counted for a record are exactly those it adds.
        for id in [Some("fc_1"), None] {
            let block = replayed_call("call_x", 100, id);
            let before = serialized_size(&block, usize::MAX).unwrap();
            let counted = replay_bytes(block.item().unwrap()).unwrap();
            let mut taken = block.clone();
            take_replay(&mut taken);
            assert_eq!(
                serialized_size(&taken, usize::MAX).unwrap(),
                before - counted
            );
            assert_eq!(taken.item().is_some(), id.is_some());
        }
    }

    #[test]
    fn tool_arguments_too_large_for_a_record_are_refused() {
        let blobs = BlobStore::in_memory();
        let mut message = assistant(vec![
            sealed_thinking("plan", 64),
            ContentBlock::ToolCall {
                call_id: "call_1".into(),
                name: "write".into(),
                arguments: serde_json::json!({"content": "y".repeat(MAX_MESSAGE_BYTES)}),
                item: None,
            },
        ]);
        let error = bound_message(&blobs, &mut message).unwrap_err();
        assert!(matches!(error, MessageError::TooLarge));
        assert_eq!(error.to_string(), TOOL_ARGUMENTS_TOO_LARGE);
    }
}
