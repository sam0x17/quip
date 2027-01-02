use super::*;
use quip_models::{
    ModelEvent, ProviderProtocol,
    wire::anthropic::model::{Thinking, budget_tokens},
};

/// Use only fixed labels and the actual request settings. A provider's
/// endpoint, command, environment and free-form configuration stay private.
pub(super) fn generation_sample(
    provider: &ModelProvider,
    request: &CompletionRequest,
    context_tokens: u64,
) -> GenerationSample {
    let (backend, effort) = match provider {
        ModelProvider::OpenAiChat(local) => {
            let profile = local.profile();
            let backend = match profile.protocol {
                ProviderProtocol::LlamaCpp => "llama.cpp",
                ProviderProtocol::OpenAi if local.supports_prompt_progress() => "oMLX",
                ProviderProtocol::OpenAi if profile.qwen_reasoning => "Qwen",
                ProviderProtocol::OpenAi => "OpenAI",
            };
            let effort = profile
                .supports_reasoning()
                .then(|| request.reasoning.unwrap_or_default().as_str().to_owned());
            (backend, effort)
        }
        ModelProvider::Anthropic(p) => {
            let settings = p.settings();
            (
                "Claude",
                claude_effort(
                    settings
                        .traits
                        .thinking(settings.effort.as_deref(), settings.effort_knob.as_ref()),
                ),
            )
        }
        ModelProvider::ClaudeSession(p) => {
            let settings = p.settings();
            (
                "Claude",
                claude_effort(
                    settings
                        .traits
                        .thinking(settings.effort.as_deref(), settings.effort_knob.as_ref()),
                ),
            )
        }
        ModelProvider::Responses(p) => ("Codex", p.settings().effort.clone()),
        ModelProvider::CodexPipe(p) => ("Codex", p.settings().effort.clone()),
    };
    let effort = effort.filter(|name| {
        matches!(name.as_str(), "none" | "auto") || ThinkingLevel::parse(name).is_some()
    });
    GenerationSample {
        backend: backend.into(),
        effort,
        context_tokens,
        ..Default::default()
    }
}

fn claude_effort(thinking: Thinking) -> Option<String> {
    match thinking {
        Thinking::Off => Some("off".into()),
        Thinking::Adaptive { effort } => Some(effort.unwrap_or_else(|| "auto".into())),
        Thinking::Budget {
            budget_tokens: budget,
        } => ["low", "medium", "high"]
            .into_iter()
            .find(|level| budget_tokens(level) == Some(budget))
            .map(str::to_owned),
    }
}

/// Wait only while a managed engine can still send prompt counters.
/// Closing the observer cannot close the model stream.
async fn prompt_advance(
    counters: &mut Option<tokio::sync::watch::Receiver<Option<quip_models::PromptProgress>>>,
) -> quip_models::PromptProgress {
    if let Some(receive) = counters
        && receive.changed().await.is_ok()
        && let Some(counts) = *receive.borrow_and_update()
    {
        return counts;
    }
    std::future::pending().await
}

impl Generation {
    pub(super) fn scrub(&mut self, secrets: &crate::redact::SecretRedactor) {
        match self {
            Self::Interrupted { error, partial } => {
                bridge::active::partial(secrets, partial);
                bridge::active::error(secrets, error);
            }
            Self::Complete(response) => {
                if let Err(message) = bridge::active::response(secrets, response) {
                    *self = Self::Interrupted {
                        partial: PartialResponse::default(),
                        error: ModelError::new(ErrorKind::Refused, message),
                    };
                }
            }
        }
    }
}

impl Executor {
    /// Keep polling the same generation if a stale request arrives or a
    /// competing editor took the input. Only a successful journal append
    /// discards the provisional stream, including any unfinished tool calls.
    pub(super) async fn generate_until_steered(
        &self,
        mut generated: impl Future<Output = Generation> + Unpin,
        steering: &mut Option<tokio::sync::mpsc::Receiver<SteeringRequest>>,
        stream: Option<String>,
        lease: RunLease,
        policy: CompactionPolicy,
    ) -> Result<Option<Generation>, ExecutorError> {
        let (Some(signals), Some(stream)) = (steering.as_mut(), stream) else {
            return Ok(Some(generated.await));
        };
        loop {
            let request = tokio::select! {
                biased;
                response = &mut generated => return Ok(Some(response)),
                request = signals.recv() => match request {
                    Some(request) => request,
                    None => return Ok(Some(generated.await)),
                },
            };
            if request.lease == lease
                && request.stream_id == stream
                && matches!(
                    perf::timed(perf::Kind::Commit, || {
                        self.journal.advance_input_with(
                            lease,
                            InputBoundary::Steering(request.input_id),
                            self.queue_delivery(Some(policy)),
                        )
                    })
                    .await?,
                    InputAdvance::Appended
                )
            {
                return Ok(None);
            }
        }
    }

    pub(super) fn current_reasoning(&self) -> ReasoningSettings {
        self.reasoning_policy
            .as_ref()
            .map(|read| read())
            .unwrap_or_default()
    }

    pub(super) async fn generate(
        &self,
        provider: &ModelProvider,
        (request, sample, finished): (
            CompletionRequest,
            Option<&mut GenerationSample>,
            &mut Option<std::time::Instant>,
        ),
        cancellation: &Cancellation,
        revoked: Option<&Cancellation>,
        progress: &mut Progress,
        current: impl FnOnce(Option<ReasoningSettings>) -> bool + Send,
    ) -> Generation {
        let mut span = perf::span(perf::Kind::Generate);
        let mut counters = None;
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return interrupted_cancel(PartialResponse::default()),
            _ = wait_for_engine_revoke(revoked) => return interrupted_cancel(PartialResponse::default()),
            result = span.send(|| async {
                if let ModelProvider::CodexPipe(pipe) = provider {
                    return pipe.stream_with_version_wait(request, |checking| {
                        if checking {
                            progress.phase(TurnPhase::WaitingForModel);
                            progress.wait(Some(TurnWait::CodexCalibration));
                        } else {
                            progress.phase(TurnPhase::Generating);
                        }
                    }).await.map(Into::into);
                }
                if let ModelProvider::OpenAiChat(local) = provider {
                    // The latest count replaces the previous one. A slow terminal
                    // must never buffer a queue of obsolete progress updates.
                    let report = local.supports_prompt_progress().then(|| {
                        let (send, receive) = tokio::sync::watch::channel(None);
                        counters = Some(receive);
                        Box::new(move |counts| {
                            send.send_replace(Some(counts));
                        }) as _
                    });
                    let settings = (report.is_some() && local.manages_qwen_reasoning())
                        .then(|| self.current_reasoning());
                    return local.stream_with_reasoning(
                        request, report, || current(settings), settings.unwrap_or_default(),
                    ).await;
                }
                provider.stream(request).await
            }) => result,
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
        span.opened();
        loop {
            let event = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return interrupted_cancel(stream.partial().clone()),
                _ = wait_for_engine_revoke(revoked) => return interrupted_cancel(stream.partial().clone()),
                _ = progress.wait_for_flush() => { span.preview(|| progress.flush()); continue; }
                counts = prompt_advance(&mut counters) => { progress.reading(counts); continue; }
                event = span.poll(|| stream.next_event()) => event,
            };
            match event {
                Ok(Some(event)) => {
                    if !matches!(event, ModelEvent::Usage(_)) {
                        counters = None;
                    }
                    span.event(event_bytes(&event));
                    span.preview(|| progress.event(&event));
                }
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
        span.preview(|| progress.flush());
        if let Some(sample) = sample {
            (sample.first_output_ms, sample.decode_us) = stream.generation_times();
            *finished = stream.generation_finished_at();
        }
        match stream.into_result() {
            Ok(response) => {
                span.finish();
                Generation::Complete(response)
            }
            Err(error) => Generation::Interrupted { partial, error },
        }
    }

    /// Summarize older context into a checkpoint. `fixed` is the fixed
    /// prompt of the request that needs the room; where the engine counts
    /// tokens, the plan uses its count instead of the estimate in `costs`.
    pub(super) async fn compact(
        &self,
        (lease, provider, estimator, fixed, pool, answer): (
            RunLease,
            &ModelProvider,
            &dyn ContextEstimator,
            &FixedPrompt,
            Option<&dyn PoolAdmission>,
            Option<AnswerTools>,
        ),
        loaded: &LoadedContext,
        policy: CompactionPolicy,
        costs: &ContextCosts,
        reason: CompactionReason,
        ((cancellation, revoked), wait): ((&Cancellation, Option<&Cancellation>), SummaryWait<'_>),
    ) -> Result<Compacted, ExecutorError> {
        let started = std::time::Instant::now();
        let span = perf::span(perf::Kind::Compaction);
        // A parent can pause a child without cancelling its tools. Stop
        // summary work even after admission, including on a fixed route.
        let stop = wait.stop;
        let changes = wait.context_changes;
        let resized = || changes.is_some_and(|updates| updates.has_changed().unwrap_or(false));
        let mut costs = costs.clone();
        if !costs.system_counted {
            let count = tokio::select! {
                biased;
                _ = stop.cancelled() => FixedCount::Cancelled,
                count = self.count_fixed(provider, fixed, pool, (cancellation, revoked)) => count,
            };
            match count {
                FixedCount::Counted(tokens) => costs.count_system(tokens),
                FixedCount::Unavailable => {}
                FixedCount::Refused | FixedCount::Cancelled => {
                    return Err(ExecutorError::Context("compaction cancelled".into()));
                }
                FixedCount::Revoked => return Err(ExecutorError::EngineDisabled),
            }
        }
        // The notes follow the summary in every later request, so the plan
        // makes room for them as it does for the system prompt.
        let notes = self
            .journal
            .controller_notes(loaded.branch.session_id)
            .await?
            .unwrap_or_default();
        if resized() {
            return Ok(Compacted::Refresh);
        }
        costs.fixed.other = costs
            .fixed
            .other
            .saturating_add(compaction::notes_tokens(&notes));
        // As `/compact` does, fit the policy again to the costs with the
        // count and the notes: a configured reserve that now crowds them out
        // gives way to the automatic one.
        let policy = policy.with_fixed_costs(costs.fixed);
        // Say why when no summary can fit beside the system prompt and the
        // notes.
        policy
            .check_fixed_fit(&costs)
            .map_err(|error| ExecutorError::Context(error.to_string()))?;
        let plan = compaction::plan_checkpoint(
            &loaded.projection,
            loaded.branch.context_revision,
            policy,
            costs,
            estimator,
            compaction::CheckpointSource::Model(reason),
            notes,
        )
        .map_err(|error| ExecutorError::Context(error.to_string()))?;
        let Some(plan) = plan else {
            span.finish();
            return Ok(Compacted::Skipped);
        };
        // The summarizer's input is marked like an agent request, so data
        // cannot forge its turns or pass as the user's request.
        let security = || self.current_security();
        // This guard runs before each chunk. A resize never interrupts a
        // summary already streaming, even if the new window is smaller.
        let cancelled = || cancellation.is_cancelled() || stop.is_cancelled() || resized();
        let mut summarizer = LiveSummarizer::new(provider, pool, &security, &cancelled)
            .with_secrets(self.secrets.as_deref())
            .with_wait(wait);
        let maximum = plan.maximum_summary_tokens;
        let settings = if answer.is_none() {
            self.parent_observer(loaded.branch.session_id).await
        } else {
            ObserverSettings::default()
        };
        let plan = plan
            .with_observer(settings)
            .with_observer_journal(self.journal.as_ref(), loaded.branch.session_id)
            .with_blob_store(&self.blobs)
            .with_memory_review(self.memory_migration())
            .with_data_marking(summarizer.marks());
        let session = loaded.branch.session_id;
        let memory = || -> compaction::MemoryRead<'_> {
            Box::pin(async {
                let secrets = self.secrets.as_deref();
                let privacy = crate::redact::ActiveRevision::read(secrets)?;
                if privacy.entries != 0 || !self.notes_access(session, false).await {
                    return None;
                }
                let queries = memory::recall_queries(&loaded.projection);
                let mut preview = self
                    .coordinated
                    .as_ref()?
                    .recalled_memory_for(queries)
                    .await?;
                if !self.notes_access(session, false).await
                    || crate::redact::ActiveRevision::read(secrets) != Some(privacy)
                {
                    return None;
                }
                if let Some(secrets) = secrets {
                    secrets.redact_string(&mut preview);
                }
                Some(preview)
            })
        };
        let allowed = || -> compaction::SummaryConsent<'_> {
            Box::pin(async {
                self.notes_access(session, false).await
                    && crate::redact::ActiveRevision::read(self.secrets.as_deref())
                        .is_some_and(|r| r.entries == 0)
            })
        };
        let plan = if answer.is_none()
            && self.supports_memory()
            && !self.memory_migration()
            && !self.research_workspace
        {
            plan.with_memory_preview(self.review_path(), &memory, &allowed)
        } else {
            plan
        };
        let summary_cancellation = compaction::Cancellation::default();
        let prepared = {
            let preparation =
                compaction::prepare_checkpoint(plan, &mut summarizer, &summary_cancellation);
            tokio::pin!(preparation);
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => { summary_cancellation.cancel(); preparation.await }
                _ = stop.cancelled() => { summary_cancellation.cancel(); preparation.await }
                _ = wait_for_engine_revoke(revoked) => return Err(ExecutorError::EngineDisabled),
                result = &mut preparation => result,
            }
        };
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(CompactionError::Cancelled) if summarizer.marking_changed() || resized() => {
                return Ok(Compacted::Refresh);
            }
            Err(error) => {
                // A model that refuses even the smallest chunk blocks the
                // turn with its own refusal, which says why.
                let failure = ExecutorError::Context(error.to_string());
                // The old projection and raw journal stay intact; the retried
                // request plans compaction again from a stable revision.
                if matches!(error, CompactionError::Provider(_))
                    && !cancellation.is_cancelled()
                    && !stop.is_cancelled()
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
        let access = match (
            self.secrets.as_deref(),
            self.current_tool_filter(loaded.branch.session_id).await,
            self.current_permissions(),
        ) {
            (Some(secrets), Ok(filter), Ok(Some(permissions)))
                if !self.research_workspace
                    && compaction::Observation::permitted(permissions, &filter, answer) =>
            {
                Some(compaction::Observation {
                    journal: self.journal.as_ref(),
                    cwd: &self.tool_context.cwd,
                    environment: &self.tool_context.environment,
                    secrets,
                })
            }
            _ => None,
        };
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(ExecutorError::Context("compaction cancelled".into())),
            _ = stop.cancelled() => return Err(ExecutorError::Context(BOUNDARY_PAUSE.into())),
            _ = wait_for_engine_revoke(revoked) => return Err(ExecutorError::EngineDisabled),
            _ = prepared.observe(maximum, loaded, access) => {}
        }
        if cancellation.is_cancelled() || stop.is_cancelled() {
            return Err(ExecutorError::Context("compaction cancelled".into()));
        }
        if revoked.is_some_and(Cancellation::is_cancelled) {
            return Err(ExecutorError::EngineDisabled);
        }
        if let Some(secrets) = self.secrets.as_deref() {
            prepared.scrub_active(secrets);
        }
        if summarizer.lost_filter() {
            return Err(ExecutorError::Context(
                "Private entry ended during compaction. Quip withheld the summary.".into(),
            ));
        }
        self.append_timed(
            lease,
            &loaded.branch,
            prepared
                .into_checked_payload(estimator)
                .map_err(|error| ExecutorError::Context(error.to_string()))?,
            Some(started.elapsed().as_millis() as u64),
        )
        .await?;
        quip_types::fault_point!("compaction.after_checkpoint");
        span.finish();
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
        (estimator, options): (&dyn ContextEstimator, &RequestOptions),
        stamp: &str,
    ) -> bool {
        let projection = &loaded.projection;
        let Ok(Some(plan)) = compaction::plan_compaction(
            projection,
            loaded.branch.context_revision,
            policy,
            costs.clone(),
            estimator,
            CompactionReason::RequestLimit,
        ) else {
            return false;
        };
        let kept = plan
            .first_kept
            .and_then(|kept| projection.message_source_ids().position(|id| id == kept))
            .unwrap_or(projection.messages.len());
        bridge::prepare_turn_request(projection, kept, &self.blobs, options, None, Some(stamp))
            .is_ok()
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
        (cancellation, stop): (&Cancellation, &Cancellation),
    ) -> Result<TurnOutcome, ExecutorError> {
        if matches!(error, ExecutorError::Journal(_)) {
            return Err(error);
        }
        if cancellation.is_cancelled() {
            self.pause(lease, "compaction cancelled").await
        } else if stop.is_cancelled() {
            self.pause(lease, BOUNDARY_PAUSE).await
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
/// and tool schemas are fixed, sized by the route's estimator. Each image in
/// a user message, tool result, or delivered queued input is charged to its
/// message as its Qwen4 vision expansion for the provider's preprocessing,
/// using the size in the stored header, so compaction frees it with the
/// message. An unreadable header is charged that backend's largest image,
/// never the blob's byte length.
pub fn context_costs(
    projection: &NativeProjection,
    blobs: &BlobStore,
    images: ImageTokenProfile,
    estimator: &dyn ContextEstimator,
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
        fixed: estimator.fixed_costs(&projection.system),
        message_images,
        system_counted: false,
    }
}

/// [`context_costs`] for a request that blocks images. Each message is
/// charged the [`bridge::BLOCKED_IMAGE_TEXT`] placeholders the request sends
/// in place of its images, instead of their vision tokens, and no image is
/// read.
pub fn blocked_image_costs(
    projection: &NativeProjection,
    estimator: &dyn ContextEstimator,
) -> ContextCosts {
    let placeholder = compaction::estimate_text(bridge::BLOCKED_IMAGE_TEXT).tokens;
    ContextCosts {
        fixed: estimator.fixed_costs(&projection.system),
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

/// The result of an in-turn compaction.
pub(super) enum Compacted {
    /// A checkpoint was appended; reload the context.
    Committed,
    /// The marking policy changed before dispatch. Rebuild from the journal.
    Refresh,
    /// Nothing could be removed.
    Skipped,
    /// A summary request failed transiently. Nothing was appended.
    Transient(ModelFailure),
}

/// The text, reasoning or argument bytes of a model event. A block boundary,
/// a thinking block's opaque seal and a provider's notice carry none.
fn event_bytes(event: &ModelEvent) -> usize {
    match event {
        ModelEvent::Text(text) | ModelEvent::Thinking(text) => text.len(),
        ModelEvent::ToolCallFragment { arguments, .. } => arguments.len(),
        ModelEvent::Usage(_)
        | ModelEvent::Finish(_)
        | ModelEvent::Boundary(_)
        | ModelEvent::Seal(_)
        | ModelEvent::Notice(_) => 0,
    }
}

/// Whether `error` says the request is too large for the model's context or
/// for the memory its prompt needs, which compaction answers. A model that
/// does not fit in the memory free now, a [`TransientCause::Memory`]
/// refusal, is not: the turn waits and sends the request again, as for any
/// transient failure, and it never lowers the engine's context cap.
pub(super) fn is_capacity(error: &ModelError) -> bool {
    matches!(
        error.kind,
        ErrorKind::ContextOverflow | ErrorKind::MemoryAdmission
    ) && error.transient != Some(TransientCause::Memory)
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

#[cfg(test)]
mod tests {
    use super::*;
    use quip_models::{EndpointConfig, OpenAiProvider, ProviderProfile};

    #[test]
    fn sample_uses_the_request_effort_and_a_fixed_backend_label() {
        let request = CompletionRequest {
            reasoning: Some(ReasoningLevel::Low),
            ..Default::default()
        };
        for (profile, managed, expected) in [
            (ProviderProfile::qwen_llama_cpp("worker"), true, "llama.cpp"),
            (ProviderProfile::qwen_omlx("worker"), true, "oMLX"),
            (ProviderProfile::qwen_omlx("worker"), false, "Qwen"),
        ] {
            let provider = OpenAiProvider::new(
                EndpointConfig::new("http://127.0.0.1:1/fixture").unwrap(),
                profile,
                Default::default(),
            )
            .unwrap();
            let provider = if managed {
                provider.with_prompt_progress()
            } else {
                provider
            };
            let sample = generation_sample(&provider.into(), &request, 262_144);
            assert_eq!(sample.backend, expected);
            assert_eq!(sample.effort.as_deref(), Some("low"));
            assert_eq!(sample.context_tokens, 262_144);
            assert_eq!(sample.decode_us, None);
        }
    }
}
