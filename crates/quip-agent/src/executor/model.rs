use super::*;
use std::time::Instant;

impl Executor {
    pub(super) async fn generate(
        &self,
        provider: &OpenAiProvider,
        request: CompletionRequest,
        cancellation: &Cancellation,
        revoked: Option<&Cancellation>,
        progress: &mut Progress,
    ) -> Generation {
        progress.generation();
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return interrupted_cancel(PartialResponse::default()),
            _ = wait_for_engine_revoke(revoked) => return interrupted_cancel(PartialResponse::default()),
            result = provider.stream(request) => result,
        };
        let mut stream = match result {
            Ok(stream) => stream,
            Err(error) => {
                return Generation::Interrupted {
                    partial: PartialResponse::default(),
                    error,
                };
            }
        };
        loop {
            let event = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return interrupted_cancel(stream.partial().clone()),
                _ = wait_for_engine_revoke(revoked) => return interrupted_cancel(stream.partial().clone()),
                _ = progress.wait_for_flush() => { progress.flush(); continue; }
                event = stream.next_event() => event,
            };
            match event {
                Ok(Some(event)) => progress.event(&event),
                Ok(None) => break,
                Err(error) => {
                    return Generation::Interrupted {
                        partial: stream.partial().clone(),
                        error,
                    };
                }
            }
        }
        let partial = stream.partial().clone();
        progress.flush();
        match stream.into_result() {
            Ok(response) => Generation::Complete(response),
            Err(error) => Generation::Interrupted { partial, error },
        }
    }

    pub(super) async fn compact(
        &self,
        (lease, provider): (RunLease, &OpenAiProvider),
        loaded: &LoadedContext,
        policy: CompactionPolicy,
        costs: &ContextCosts,
        reason: CompactionReason,
        (cancellation, revoked): (&Cancellation, Option<&Cancellation>),
    ) -> Result<Compacted, ExecutorError> {
        // Say why when no summary can fit beside the system prompt.
        policy
            .check_fixed_fit(costs)
            .map_err(|error| ExecutorError::Context(error.to_string()))?;
        let plan = compaction::plan_compaction(
            &loaded.projection,
            loaded.branch.context_revision,
            policy,
            costs.clone(),
            reason,
        )
        .map_err(|error| match error {
            CompactionError::NewestMessageTooLarge { .. } => {
                ExecutorError::Context(error.to_string())
            }
            error => ExecutorError::Invariant(error.to_string()),
        })?;
        let Some(plan) = plan else {
            return Ok(Compacted::Skipped);
        };
        let plan = plan.with_blob_store(&self.blobs);
        let summary_cancellation = compaction::Cancellation::default();
        let mut summarizer = InTurnSummarizer::new(provider);
        let prepared = {
            let preparation =
                compaction::prepare_checkpoint(plan, &mut summarizer, &summary_cancellation);
            tokio::pin!(preparation);
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => { summary_cancellation.cancel(); preparation.await }
                _ = wait_for_engine_revoke(revoked) => return Err(ExecutorError::EngineDisabled),
                result = &mut preparation => result,
            }
        };
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                let failure = ExecutorError::Invariant(error.to_string());
                // The old projection and raw journal stay intact; the retried
                // request plans compaction again from a stable revision.
                if matches!(error, CompactionError::Provider(_))
                    && !cancellation.is_cancelled()
                    && let Some(error) = summarizer.transient.take()
                {
                    return Ok(Compacted::Transient(ModelFailure {
                        error,
                        reason: failure.to_string(),
                    }));
                }
                return Err(failure);
            }
        };
        if cancellation.is_cancelled() {
            return Err(ExecutorError::Invariant("compaction cancelled".into()));
        }
        if revoked.is_some_and(Cancellation::is_cancelled) {
            return Err(ExecutorError::EngineDisabled);
        }
        self.append(lease, &loaded.branch, prepared.into_payload())
            .await?;
        Ok(Compacted::Committed)
    }

    /// Whether the compaction a request limit starts would bring the request
    /// within its limits. It summarizes everything before the newest message
    /// or tool group, so a limit that group exceeds on its own remains.
    pub(super) fn compaction_clears_limit(
        &self,
        loaded: &LoadedContext,
        policy: CompactionPolicy,
        costs: &ContextCosts,
        options: &RequestOptions,
    ) -> bool {
        let projection = &loaded.projection;
        let Ok(Some(plan)) = compaction::plan_compaction(
            projection,
            loaded.branch.context_revision,
            policy,
            costs.clone(),
            CompactionReason::RequestLimit,
        ) else {
            return false;
        };
        let kept = plan
            .first_kept
            .and_then(|kept| projection.message_source_ids().position(|id| id == kept))
            .unwrap_or(projection.messages.len());
        bridge::prepare_request_from(projection, kept, &self.blobs, options).is_ok()
    }

    /// Whether the next model request blocks images.
    pub(super) fn images_blocked(&self) -> bool {
        match &self.image_policy {
            Some(blocked) => blocked(),
            None => self.request_options.block_images,
        }
    }

    pub(super) async fn compaction_failure(
        &self,
        lease: RunLease,
        error: ExecutorError,
        cancellation: &Cancellation,
    ) -> Result<TurnOutcome, ExecutorError> {
        if matches!(error, ExecutorError::Journal(_)) {
            return Err(error);
        }
        if cancellation.is_cancelled() {
            self.pause(lease, "compaction cancelled").await
        } else if matches!(error, ExecutorError::EngineDisabled) {
            self.block(lease, ENGINE_DISABLED_RUN_REASON).await
        } else {
            self.block(lease, error.to_string()).await
        }
    }
}

/// Image sizes read from stored headers, keyed by content hash. Blobs are
/// immutable, so each distinct image is opened and verified once per run
/// instead of before every model request.
#[derive(Debug, Default)]
pub struct ImageSizes(HashMap<String, Option<ImageDimensions>>);

impl ImageSizes {
    fn get(&mut self, blobs: &BlobStore, source: &BlobRef) -> Option<ImageDimensions> {
        *self
            .0
            .entry(source.sha256.clone())
            .or_insert_with(|| bridge::stored_image_dimensions(blobs, source))
    }
}

/// Prompt costs outside the serialized conversation text. The system prompt
/// and tool schemas are fixed. Each image in a user message, tool result, or
/// delivered queued input is charged to its message as its Qwen4 vision
/// expansion for the provider's preprocessing, using the size in the stored
/// header, so compaction frees it with the message. An unreadable header is
/// charged that backend's largest image, never the blob's byte length.
pub fn context_costs(
    projection: &NativeProjection,
    blobs: &BlobStore,
    images: ImageTokenProfile,
    sizes: &mut ImageSizes,
) -> ContextCosts {
    let message_images = projection
        .messages
        .iter()
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Image { source } => {
                        Some(images.image_tokens(sizes.get(blobs, source)))
                    }
                    _ => None,
                })
                .fold(0_u64, u64::saturating_add)
        })
        .collect();
    ContextCosts {
        fixed: FixedContextCosts::from_system(&projection.system, 0, 0),
        message_images,
        system_counted: false,
    }
}

/// [`context_costs`] for a request that blocks images. Each message is
/// charged the [`bridge::BLOCKED_IMAGE_TEXT`] placeholders the request sends
/// in place of its images, instead of their vision tokens, and no image is
/// read.
pub fn blocked_image_costs(projection: &NativeProjection) -> ContextCosts {
    let placeholder = compaction::estimate_text(bridge::BLOCKED_IMAGE_TEXT).tokens;
    ContextCosts {
        fixed: FixedContextCosts::from_system(&projection.system, 0, 0),
        message_images: projection
            .messages
            .iter()
            .map(|message| {
                placeholder.saturating_mul(bridge::blocked_image_placeholders(message) as u64)
            })
            .collect(),
        system_counted: false,
    }
}

/// What counting a request's system prompt needs.
#[derive(Clone, Copy)]
pub struct SystemCount<'a> {
    pub cache: &'a SystemTokenCache,
    pub provider: &'a OpenAiProvider,
    /// The chat model of the request, which keys the count.
    pub model: &'a str,
    /// The request's options, so the count uses its reasoning level and
    /// output limit.
    pub options: &'a RequestOptions,
}

/// Replace the estimated system prompt and tool schemas in `costs` with
/// their count by the backend's tokenizer, when the estimate is above
/// [`compaction::MEASURED_SYSTEM_TOKENS`] and the provider counts tokens.
/// The count comes from the cache, or from counting a request that carries
/// the projection's system prompt and tools without its messages, which is
/// then cached. When the backend refuses that request, as a chat template
/// that requires a user query does, the prompt is counted with the one user
/// message [`compaction::SYSTEM_COUNT_USER_MESSAGE`]. Smaller prompts keep
/// the estimate, so their requests are unchanged. A failed count keeps the
/// estimate too, and is not sent again for
/// [`compaction::SYSTEM_COUNT_RETRY_AFTER`]; the request's own count
/// reports a failure that stops it.
pub async fn measure_system_costs(
    costs: &mut ContextCosts,
    projection: &NativeProjection,
    blobs: &BlobStore,
    count: SystemCount<'_>,
) {
    if costs.fixed.system() <= compaction::MEASURED_SYSTEM_TOKENS
        || !count.provider.supports_token_counting()
    {
        return;
    }
    let key = compaction::SystemKey::new(count.model, &projection.system);
    let tokens = match count.cache.get(&key) {
        Some(tokens) => tokens,
        None => {
            if count.cache.failed_recently(&key, Instant::now()) {
                return;
            }
            let Some(tokens) = count_system(projection, blobs, count).await else {
                count.cache.insert_failure(key, Instant::now());
                return;
            };
            let configured = compaction::ConfiguredPrompt::of(&projection.system);
            count.cache.insert(key, configured, tokens);
            tokens
        }
    };
    costs.fixed = costs.fixed.with_measured_system(tokens);
    costs.system_counted = true;
}

/// The backend's count of a request that carries the projection's system
/// prompt and tools without its messages. A chat template that requires a
/// user query, raising "No user query found in messages." without one,
/// refuses such a request; when it is refused rather than failing in
/// transit, a request with the one user message
/// [`compaction::SYSTEM_COUNT_USER_MESSAGE`] is counted instead. That
/// message's few tokens are charged with the prompt, so the count never
/// falls short of the prompt's.
async fn count_system(
    projection: &NativeProjection,
    blobs: &BlobStore,
    count: SystemCount<'_>,
) -> Option<u64> {
    let mut request =
        bridge::prepare_request_from(projection, projection.messages.len(), blobs, count.options)
            .ok()?;
    match count.provider.count_tokens(&request).await {
        Ok(counted) => return Some(counted.input_tokens),
        Err(error) if error.is_transient() => return None,
        Err(_) => {}
    }
    request.messages.push(quip_models::RequestMessage::user(
        compaction::SYSTEM_COUNT_USER_MESSAGE,
    ));
    let counted = count.provider.count_tokens(&request).await.ok()?;
    Some(counted.input_tokens)
}

/// The result of an in-turn compaction.
pub(super) enum Compacted {
    /// A checkpoint was appended; reload the context.
    Committed,
    /// Nothing could be removed.
    Skipped,
    /// A summary request failed transiently. Nothing was appended.
    Transient(ModelFailure),
}

pub(super) fn is_capacity(error: &ModelError) -> bool {
    matches!(
        error.kind,
        ErrorKind::ContextOverflow | ErrorKind::MemoryAdmission
    )
}
pub(super) fn has_partial(partial: &PartialResponse) -> bool {
    !partial.text.is_empty() || !partial.thinking.is_empty() || !partial.tool_calls.is_empty()
}
pub(super) fn interrupted_cancel(partial: PartialResponse) -> Generation {
    Generation::Interrupted {
        partial,
        error: ModelError::new(ErrorKind::Cancelled, "model response cancelled"),
    }
}
