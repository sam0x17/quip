use super::*;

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
        fixed: FixedContextCosts,
        reason: CompactionReason,
        (cancellation, revoked): (&Cancellation, Option<&Cancellation>),
    ) -> Result<bool, ExecutorError> {
        let plan = compaction::plan_compaction(
            &loaded.projection,
            loaded.branch.context_revision,
            policy,
            fixed,
            reason,
        )
        .map_err(|error| ExecutorError::Invariant(error.to_string()))?;
        let Some(plan) = plan else {
            return Ok(false);
        };
        let plan = plan.with_blob_store(&self.blobs);
        let summary_cancellation = compaction::Cancellation::default();
        let mut provider = OpenAiSummarizer(provider);
        let preparation =
            compaction::prepare_checkpoint(plan, &mut provider, &summary_cancellation);
        tokio::pin!(preparation);
        let prepared = tokio::select! {
            biased;
            _ = cancellation.cancelled() => { summary_cancellation.cancel(); preparation.await }
            _ = wait_for_engine_revoke(revoked) => return Err(ExecutorError::EngineDisabled),
            result = &mut preparation => result,
        }
        .map_err(|error| ExecutorError::Invariant(error.to_string()))?;
        if cancellation.is_cancelled() {
            return Err(ExecutorError::Invariant("compaction cancelled".into()));
        }
        if revoked.is_some_and(Cancellation::is_cancelled) {
            return Err(ExecutorError::EngineDisabled);
        }
        self.append(lease, &loaded.branch, prepared.into_payload())
            .await?;
        Ok(true)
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

/// Costs outside the serialized conversation text. Each image in a user
/// message, tool result, or delivered queued input is charged its Qwen4 vision
/// expansion for the provider's preprocessing, using the size in the stored
/// header. An unreadable header is charged that backend's largest image, never
/// the blob's byte length.
pub fn fixed_costs(
    projection: &NativeProjection,
    blobs: &BlobStore,
    images: ImageTokenProfile,
) -> FixedContextCosts {
    let mut sizes = HashMap::new();
    let image_tokens = projection
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Image { source } => Some(source),
            _ => None,
        })
        .map(|source| {
            // Repeated screenshots share one verified read.
            let dimensions = *sizes
                .entry(source.sha256.as_str())
                .or_insert_with(|| bridge::stored_image_dimensions(blobs, source));
            images.image_tokens(dimensions)
        })
        .fold(0_u64, u64::saturating_add);
    FixedContextCosts::from_system(&projection.system, image_tokens, 0)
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
