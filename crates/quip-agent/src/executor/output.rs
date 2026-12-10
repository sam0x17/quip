use super::*;

impl Executor {
    pub(super) fn bound_content(
        &self,
        blocks: Vec<ContentBlock>,
    ) -> Result<Vec<ContentBlock>, ExecutorError> {
        let mut result = Vec::new();
        for block in blocks {
            let thinking = matches!(&block, ContentBlock::Thinking { .. });
            match block {
                ContentBlock::Text { text } | ContentBlock::Thinking { text }
                    if text.len() > MAX_TEXT_BLOB_PREVIEW_BYTES =>
                {
                    let source =
                        self.blobs
                            .put(text.as_bytes(), "text/plain", text.len() as u64)?;
                    let mut end = MAX_TEXT_BLOB_PREVIEW_BYTES;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    result.push(ContentBlock::TextBlob {
                        source,
                        preview: text[..end].to_owned(),
                        kind: if thinking {
                            TextBlobKind::Thinking
                        } else {
                            TextBlobKind::Text
                        },
                    });
                }
                block => result.push(block),
            }
        }
        Ok(result)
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
            content.push(ContentBlock::Thinking {
                text: partial.thinking.clone(),
            });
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
