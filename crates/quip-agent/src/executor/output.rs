use super::*;

impl Executor {
    pub(super) fn bound_content(
        &self,
        blocks: Vec<ContentBlock>,
    ) -> Result<Vec<ContentBlock>, ExecutorError> {
        Ok(bound_content(&self.blobs, blocks)?)
    }

    pub(super) fn bound_message(&self, message: &mut Message) -> Result<(), ExecutorError> {
        message.content = self.bound_content(std::mem::take(&mut message.content))?;
        if serialized_size(&message, quip_store::MAX_RECORD_BYTES / 2).is_none() {
            return Err(ExecutorError::Invariant(
                "assistant tool arguments exceed journal record capacity; no calls executed".into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn persist_rejected_message(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        message: &Message,
        reason: &str,
    ) -> Result<(), ExecutorError> {
        let mut content = Vec::new();
        let mut calls = Vec::new();
        for block in &message.content {
            if let ContentBlock::ToolCall {
                call_id,
                name,
                arguments,
            } = block
            {
                let bytes = serde_json::to_vec(arguments)
                    .map_err(|error| ExecutorError::Invariant(error.to_string()))?;
                let source =
                    self.blobs
                        .put(bytes.as_slice(), "application/json", bytes.len() as u64)?;
                calls.push(serde_json::json!({"id":call_id,"name":name,"arguments_blob":source}));
            } else {
                content.push(block.clone());
            }
        }
        *branch = self
            .append(
                lease,
                branch,
                NodePayload::InterruptedAssistant {
                    run_id: lease.run_id,
                    content,
                    model: message.model.clone(),
                    usage: message.usage.clone(),
                    reason: reason.into(),
                    partial_response: serde_json::json!({"tool_calls":calls}),
                    failure: None,
                },
            )
            .await?;
        Ok(())
    }

    /// Keep a failed or cancelled attempt as non-executable history. Partial
    /// tool arguments stay in blobs and are never projected. `failure`
    /// classifies a model failure; a cancellation or engine stop has none.
    pub(super) async fn persist_partial(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        partial: &PartialResponse,
        reason: &str,
        failure: Option<AttemptFailure>,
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
        let payload = NodePayload::InterruptedAssistant {
            run_id: lease.run_id,
            content: self.bound_content(content)?,
            model: Some(self.provider.profile().model.clone()),
            usage: Some(partial.usage.clone()),
            reason: reason.to_owned(),
            partial_response: serde_json::json!({"tool_calls":calls,"finish_reason":format!("{:?}",partial.finish_reason)}),
            failure,
        };
        *branch = self.append(lease, branch, payload).await?;
        Ok(())
    }
}

/// Move long text and thinking into blobs, keeping a short preview. A
/// thinking block's seal moves with its text, and a seal over
/// [`MAX_SEAL_PAYLOAD_BYTES`] is dropped while its text is kept.
fn bound_content(
    blobs: &BlobStore,
    blocks: Vec<ContentBlock>,
) -> Result<Vec<ContentBlock>, StoreError> {
    let mut result = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } if text.len() > MAX_TEXT_BLOB_PREVIEW_BYTES => {
                result.push(text_blob(blobs, text, TextBlobKind::Text, None)?);
            }
            ContentBlock::Thinking { text, seal } => {
                let seal = seal.filter(|seal| seal.byte_length() <= MAX_SEAL_PAYLOAD_BYTES);
                result.push(if text.len() > MAX_TEXT_BLOB_PREVIEW_BYTES {
                    text_blob(blobs, text, TextBlobKind::Thinking, seal)?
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // A seal at the limit, model and endpoint included, is kept.
        let mut fits = seal(String::new());
        fits.payload = "x".repeat(MAX_SEAL_PAYLOAD_BYTES - fits.byte_length());
        let bounded = bound_content(
            &blobs,
            vec![ContentBlock::Thinking {
                text: "short".into(),
                seal: Some(fits.clone()),
            }],
        )
        .unwrap();
        assert_eq!(bounded[0].seal(), Some(&*fits));
    }
}
