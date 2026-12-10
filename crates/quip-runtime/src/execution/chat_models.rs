use super::*;
use crate::engine::EngineRoutes;
use quip_agent::{
    compaction::{self, FixedContextCosts},
    context::SystemState,
    executor::{InferenceFuture, InferenceRoute, InferenceRouter, coordinated_tool_definitions},
};
use quip_models::catalog::{QWEN_REASONING_LEVELS, catalog_entry};
use std::collections::HashSet;

/// Smaller ceilings cannot hold Quip's system prompt, tool schemas and output
/// reserve with room left for a conversation.
pub(crate) const MINIMUM_CONTEXT_CHOICE: u64 = compaction::MINIMUM_CONTEXT_CEILING;

pub(super) fn chat_model(id: &str, provider: &str, reasoning: bool) -> ChatModel {
    ChatModel {
        id: id.into(),
        name: if provider == "oMLX" {
            catalog_entry(id).map_or(id, |entry| entry.name).into()
        } else {
            id.into()
        },
        provider: provider.into(),
        thinking_levels: if reasoning {
            QWEN_REASONING_LEVELS.to_vec()
        } else {
            Vec::new()
        },
    }
}

impl ExecutionConfig {
    pub(crate) fn configure_chat_models<'a>(
        &mut self,
        provider: &str,
        models: impl IntoIterator<Item = &'a str>,
    ) {
        self.chat_models = models
            .into_iter()
            .map(|id| chat_model(id, provider, self.provider.profile().qwen_reasoning))
            .collect();
    }

    /// The production request shape a capacity probe's prompts take: the
    /// base and custom prompts and the native and coordinated-agent tool
    /// schemas, with the filler `seed` and `image`.
    pub(crate) fn probe_recall_spec(
        &self,
        seed: u64,
        image: Option<crate::capacity::probe::ProbeImage>,
    ) -> crate::capacity::probe::RecallSpec {
        let mut tools = NativeTools::new().definitions();
        tools.extend(coordinated_tool_definitions());
        let mut system = self.base_system_prompt.clone();
        if !self.custom_system_prompt.is_empty() {
            system.push_str("\n\n");
            system.push_str(&self.custom_system_prompt);
        }
        crate::capacity::probe::RecallSpec {
            system,
            tools,
            seed,
            image,
        }
    }

    /// A lower bound on the tokens every persistent chat's requests spend
    /// before conversation history: the base and custom prompts, the native
    /// tool schemas and the coordinated-agent tool schemas. Project
    /// instructions, skill indexes, browser and MCP tools add to this per
    /// chat; a turn whose ceiling cannot hold them stops with a message
    /// naming a size that can.
    fn fixed_context_estimate(&self, tools: &NativeTools) -> u64 {
        let mut definitions = tools.definitions();
        definitions.extend(coordinated_tool_definitions());
        let system = SystemState {
            content: self.base_system_prompt.clone(),
            sections: vec![("custom".into(), self.custom_system_prompt.clone())],
            tools: definitions,
        };
        FixedContextCosts::from_system(&system, 0, 0).total()
    }

    /// What `GetDisplayProfile` reports for this configuration's capacity.
    pub(crate) fn display_profile(&self) -> DisplayProfile {
        DisplayProfile {
            model: self.provider.profile().model.clone(),
            thinking: self
                .request_options
                .reasoning
                .map_or("off", ReasoningLevel::as_str)
                .into(),
            context_tokens: self.capacity.limit,
            automatic_compaction: true,
        }
    }
}

/// Per-chat ceilings offered for one backend generation. The last entry is
/// the generation's effective ceiling and stands for automatic sizing.
#[derive(Clone)]
pub(crate) struct ContextChoices {
    limit: u64,
    choices: Arc<[u64]>,
    reason: Arc<str>,
    hint: &'static str,
    /// The limit is the conservative fallback of an unmeasured host.
    conservative: bool,
}

impl ContextChoices {
    pub(super) fn new(config: &ExecutionConfig, tools: &NativeTools) -> Self {
        let limit = config.capacity.limit;
        Self {
            limit,
            choices: context_choices(
                limit,
                config.fixed_context_estimate(tools),
                config.policy.provider_max_output_tokens,
            )
            .into(),
            reason: config.capacity.reason().into(),
            hint: config.capacity.raise_hint(),
            conservative: config.capacity.conservative(),
        }
    }

    /// A stored request above a later, smaller ceiling is clamped rather than
    /// discarded, so it applies again if the ceiling returns.
    pub(crate) fn effective(&self, requested: Option<u64>) -> u64 {
        requested.map_or(self.limit, |tokens| tokens.min(self.limit))
    }
}

/// One engine generation's context capacity as chats see it: the limits the
/// launch resolved, the per-chat ceilings `/model` offers, and the display
/// profile. A managed engine builds one at every launch; an endpoint Quip
/// does not manage has one for the daemon's lifetime.
pub(crate) struct GenerationCapacity {
    pub(crate) capacity: crate::capacity::ContextCapacity,
    pub(crate) choices: ContextChoices,
    pub(crate) display: DisplayProfile,
}

impl GenerationCapacity {
    /// The capacity of `config`, whose `capacity` the launch resolved.
    pub(crate) fn new(config: &ExecutionConfig) -> Self {
        Self {
            capacity: config.capacity.clone(),
            choices: ContextChoices::new(config, &NativeTools::new()),
            display: config.display_profile(),
        }
    }
}

/// Powers of two from the smallest usable ceiling below `limit`, then `limit`.
/// A ceiling is usable when the fixed request cost and the compaction policy's
/// output reserve fit inside it.
pub(crate) fn context_choices(limit: u64, fixed_tokens: u64, max_output_tokens: u64) -> Vec<u64> {
    let mut choices: Vec<u64> =
        std::iter::successors(Some(MINIMUM_CONTEXT_CHOICE), |tokens| tokens.checked_mul(2))
            .take_while(|tokens| *tokens < limit)
            .filter(|tokens| {
                CompactionPolicy::for_capacity(*tokens, max_output_tokens)
                    .is_ok_and(|policy| policy.trigger_tokens() >= fixed_tokens)
            })
            .collect();
    choices.push(limit);
    choices
}

#[derive(Clone)]
pub(super) struct ChatInference {
    journal: JournalHandle,
    models: Arc<[ChatModel]>,
    default_reasoning: Option<ReasoningLevel>,
    /// The daemon's ceilings for an endpoint Quip does not manage. A managed
    /// engine's come from its current generation.
    context: ContextChoices,
    provider: OpenAiProvider,
    admission: Arc<Semaphore>,
    managed: Option<Arc<EngineRoutes>>,
}

impl ChatInference {
    /// The ceilings of the current engine generation, which stay those of
    /// the last generation while the engine is stopped.
    fn context(&self) -> ContextChoices {
        self.managed.as_ref().map_or_else(
            || self.context.clone(),
            |routes| routes.capacity().choices.clone(),
        )
    }

    fn selection<'a>(
        &'a self,
        preferences: &ChatModelPreferences,
    ) -> (&'a ChatModel, Option<ReasoningLevel>) {
        let model = preferences
            .model
            .as_ref()
            .and_then(|id| self.models.iter().find(|model| model.id == *id))
            .unwrap_or(&self.models[0]);
        let reasoning = preferences
            .thinking
            .filter(|level| model.thinking_levels.contains(level))
            .or_else(|| {
                self.default_reasoning
                    .filter(|level| model.thinking_levels.contains(level))
            })
            .or_else(|| model.thinking_levels.first().copied());
        (model, reasoning)
    }

    fn state(&self, session_id: SessionId, preferences: ChatModelPreferences) -> ChatModelState {
        let (model, reasoning) = self.selection(&preferences);
        let context = self.context();
        let display = DisplayProfile {
            model: model.id.clone(),
            thinking: reasoning.map_or("off", ReasoningLevel::as_str).into(),
            context_tokens: context.effective(preferences.context_tokens),
            automatic_compaction: true,
        };
        ChatModelState {
            session_id,
            preferences,
            models: self.models.to_vec(),
            display,
            context_limit: context.limit,
            context_choices: context.choices.to_vec(),
            context_reason: context.reason.to_string(),
            context_hint: context.hint.into(),
            context_conservative: context.conservative,
            default_thinking: self.default_reasoning,
        }
    }

    async fn preferences(&self, id: SessionId) -> quip_store::Result<ChatModelPreferences> {
        self.journal
            .call(move |store| store.chat_model_preferences(id))
            .await
    }

    /// The ceilings a summary in this chat must respect, as a route carries
    /// them: the current generation's limit and the chat's effective
    /// ceiling under it.
    pub(super) async fn context_ceilings(&self, id: SessionId) -> quip_store::Result<(u64, u64)> {
        let preferences = self.preferences(id).await?;
        let context = self.context();
        Ok((context.limit, context.effective(preferences.context_tokens)))
    }

    fn apply(
        &self,
        preferences: &mut ChatModelPreferences,
        change: ChatModelChange,
        nested: bool,
    ) -> std::result::Result<(), ProtocolError> {
        match change {
            ChatModelChange::Model(id) => {
                if !self.models.iter().any(|model| model.id == id) {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "model is unavailable on this inference backend",
                    ));
                }
                preferences.model = Some(id);
            }
            ChatModelChange::Thinking(level) => {
                let (selected, _) = self.selection(preferences);
                if !selected.thinking_levels.contains(&level) {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "thinking level is unavailable for the current model",
                    ));
                }
                preferences.thinking = Some(level);
            }
            ChatModelChange::Context(None) => preferences.context_tokens = None,
            ChatModelChange::Context(Some(tokens)) => {
                let context = self.context();
                if !context.choices.contains(&tokens) {
                    let choices = context
                        .choices
                        .iter()
                        .map(u64::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        format!(
                            "context ceiling {tokens} is unavailable; choose one of {choices} tokens"
                        ),
                    ));
                }
                // The effective ceiling itself means automatic sizing, so a
                // later measurement can raise or lower it.
                preferences.context_tokens = (tokens != context.limit).then_some(tokens);
            }
            ChatModelChange::Scope(scope) => {
                let ids: HashSet<_> = scope.iter().collect();
                if ids.len() != scope.len()
                    || ids.len() > self.models.len()
                    || !ids.iter().all(|id| {
                        self.models
                            .iter()
                            .any(|model| model.id.as_str() == id.as_str())
                    })
                {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "model scope contains duplicate or unavailable models",
                    ));
                }
                preferences.scoped_models = scope;
            }
            ChatModelChange::Batch(changes) => {
                if nested || changes.is_empty() || changes.len() > MAX_CHAT_MODEL_BATCH {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "a chat model batch needs one to eight non-batch changes",
                    ));
                }
                for change in changes {
                    self.apply(preferences, change, true)?;
                }
            }
        }
        Ok(())
    }
}

impl InferenceRouter for ChatInference {
    fn route(&self, session: SessionId, run: Option<RunId>, private: bool) -> InferenceFuture<'_> {
        Box::pin(async move {
            let preferences = self.preferences(session).await?;
            let (model, reasoning) = self.selection(&preferences);
            // Every route carries the chat's ceiling. A managed route takes
            // it from the generation it routes to.
            let mut route = match &self.managed {
                Some(managed) => {
                    let Some(route) = managed
                        .route_model(session, run, private, &model.id, preferences.context_tokens)
                        .await
                    else {
                        return Ok(None);
                    };
                    route
                }
                None => {
                    let provider = self.provider.clone().for_model(&model.id);
                    InferenceRoute {
                        provider: if private {
                            provider.without_cache_store()
                        } else {
                            provider
                        },
                        permit: self.admission.clone(),
                        gate: None,
                        reasoning,
                        context_tokens: Some(self.context.effective(preferences.context_tokens)),
                        context_limit: Some(self.context.limit),
                        revoked: Cancellation::new(),
                        assignment: Box::new(()),
                    }
                }
            };
            route.reasoning = reasoning;
            Ok(Some(route))
        })
    }
}

impl Supervisor {
    pub(super) fn chat_inference(&self, journal: &JournalHandle) -> ChatInference {
        ChatInference {
            journal: journal.clone(),
            models: self.config.chat_models.clone(),
            default_reasoning: self.config.request_options.reasoning,
            context: self.context_choices.clone(),
            provider: self.config.provider.clone(),
            admission: self.admission.clone(),
            managed: self.config.engine_routes.clone(),
        }
    }

    pub(super) async fn chat_models(
        &self,
        session_id: SessionId,
        update: Option<ChatModelUpdate>,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        if ephemeral.as_ref().is_some_and(|chat| chat.id != session_id) {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "session binding does not match the chat",
            ));
        }
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        let models = self.chat_inference(journal);
        let mut preferences = models.preferences(session_id).await.map_err(store_error)?;
        if let Some(update) = update {
            if update.expected_revision != preferences.revision {
                return Err(protocol(ErrorCode::Conflict, "chat model settings changed"));
            }
            models.apply(&mut preferences, update.change, false)?;
            preferences = journal
                .call(move |store| {
                    store.set_chat_model_preferences(session_id, preferences, crate::now_ms())
                })
                .await
                .map_err(store_error)?;
        }
        Ok(ServerResult::ChatModels(
            models.state(session_id, preferences),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_choices_start_at_the_usable_floor_and_end_at_the_limit() {
        assert_eq!(
            context_choices(1_048_576, 10_000, 32_768),
            [16_384, 32_768, 65_536, 131_072, 262_144, 524_288, 1_048_576]
        );
        // A limit that is not a power of two is still offered, as automatic sizing.
        assert_eq!(
            context_choices(200_000, 10_000, 32_768),
            [16_384, 32_768, 65_536, 131_072, 200_000]
        );
        // 8K is never offered, even when the fixed cost would fit.
        assert_eq!(context_choices(32_768, 1_000, 4_096), [16_384, 32_768]);
        // Large prompts raise the floor past ceilings that cannot hold them.
        assert_eq!(
            context_choices(262_144, 40_000, 32_768),
            [65_536, 131_072, 262_144]
        );
        // A limit below the floor remains the only choice.
        assert_eq!(context_choices(8_192, 10_000, 1_024), [8_192]);
    }

    #[test]
    fn the_native_prompt_and_tools_fit_the_smallest_choice() {
        let config = ExecutionConfig::qwen(
            "http://127.0.0.1:1/v1/chat/completions",
            "fixture",
            std::env::current_exe().unwrap(),
            1_048_576,
            32_768,
        )
        .unwrap();
        let fixed = config.fixed_context_estimate(&NativeTools::new());
        let schemas = |tools| {
            FixedContextCosts::from_system(
                &SystemState {
                    content: String::new(),
                    sections: Vec::new(),
                    tools,
                },
                0,
                0,
            )
            .tool_schemas
        };
        let native = schemas(NativeTools::new().definitions());
        let coordinated = schemas(coordinated_tool_definitions());
        assert!(
            native > 1_000 && coordinated > 500,
            "{native} {coordinated}"
        );
        assert!(
            fixed > native + coordinated,
            "every persistent chat carries both tool sets: {fixed}"
        );
        // Quip's prompt and tools are about 10K tokens: 8K is never usable.
        assert!((8_192..12_288).contains(&fixed), "{fixed}");
        let choices = ContextChoices::new(&config, &NativeTools::new());
        assert_eq!(choices.choices.first(), Some(&MINIMUM_CONTEXT_CHOICE));
        assert_eq!(choices.choices.last(), Some(&1_048_576));
        assert_eq!(choices.effective(None), 1_048_576);
        assert_eq!(choices.effective(Some(65_536)), 65_536);
        assert_eq!(choices.effective(Some(2_097_152)), 1_048_576);
    }

    /// A managed chat sees the capacity of the engine generation that is
    /// running, or that ran last: a measurement saved between launches
    /// changes its ceilings at the next launch, without a daemon restart.
    mod generations {
        use super::*;
        use crate::{
            capacity::{
                CapacityReceipt, CapacityTarget, ReceiptLookup,
                host::{HostFacts, MacFacts, PlatformFacts},
            },
            engine::omlx::ManagedInference,
            journal::Job,
            settings::ManagedOmlxSettings,
        };
        use quip_agent::executor::InferenceGate;
        use quip_store::Store;

        // 2026-12-09T00:00:00Z
        const MEASURED_AT: TimestampMs = 1_796_774_400_000;

        struct OpenGate;

        impl InferenceGate for OpenGate {
            fn acquire(&self) -> std::result::Result<Box<dyn Send>, String> {
                Ok(Box::new(()))
            }
        }

        fn config() -> ExecutionConfig {
            let mut config = ExecutionConfig::omlx_with_endpoint(
                quip_models::EndpointConfig::new("http://127.0.0.1:9/v1/chat/completions").unwrap(),
                "qwen4-abliterated",
                std::env::current_exe().unwrap(),
                1_048_576,
                32_768,
            )
            .unwrap();
            // The single slot serves the catalog model by its id.
            config.configure_chat_models("oMLX", ["qwen4-abliterated"]);
            config
        }

        /// A generation launched with the measurement `measured`, or with
        /// none.
        fn generation(measured: Option<u64>) -> (ManagedInference, Arc<GenerationCapacity>) {
            let host = HostFacts {
                os: "macos".into(),
                arch: "aarch64".into(),
                platform: PlatformFacts::Mac(MacFacts {
                    model: Some("Mac17,6".into()),
                    chip: Some("Apple M5 Max".into()),
                    memory_bytes: Some(256 << 30),
                    os_version: Some("27.2.1".into()),
                    wired_limit_mb: Some(229_376),
                    translated: false,
                }),
            };
            let target = CapacityTarget::omlx_with_maximum(
                &ManagedOmlxSettings::new("/fixture/python".into()),
                3,
                &host,
            )
            .unwrap();
            let lookup = measured.map_or(ReceiptLookup::Missing, |tokens| {
                ReceiptLookup::Matched(CapacityReceipt::new(
                    target.profile.clone(),
                    tokens,
                    MEASURED_AT,
                    "fixture probe",
                ))
            });
            let mut config = config();
            config.capacity = target.resolve_lookup(lookup);
            let inference = ManagedInference::single(config.provider.clone(), Arc::new(OpenGate));
            (inference, Arc::new(GenerationCapacity::new(&config)))
        }

        async fn session(journal: &JournalHandle) -> SessionId {
            let id = SessionId::new();
            let command = Command::CreateSession {
                id,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: "/".into(),
                name: "generation test".into(),
                environment: None,
            };
            journal
                .call(move |store| {
                    store.execute_with_disposition(&CommandRequest::new(command), crate::now_ms())
                })
                .await
                .unwrap();
            id
        }

        /// The ceiling and limit a route for `session` carries, or `None`
        /// while no generation runs.
        async fn routed(chats: &ChatInference, session: SessionId) -> Option<(u64, u64)> {
            chats
                .route(session, None, false)
                .await
                .unwrap()
                .map(|route| (route.context_tokens.unwrap(), route.context_limit.unwrap()))
        }

        #[tokio::test]
        async fn a_stored_ceiling_is_clamped_to_a_smaller_generation_and_restored_by_a_larger_one()
        {
            let (sender, mut receiver) = mpsc::channel::<Job>(16);
            let mut store = Store::in_memory().unwrap();
            let worker = tokio::spawn(async move {
                while let Some(job) = receiver.recv().await {
                    job(&mut store);
                }
            });
            let journal = JournalHandle(sender, None);
            let (automatic, pinned) = (session(&journal).await, session(&journal).await);
            // An unmeasured 256 GiB Mac launches at its conservative
            // fallback.
            let (_, capacity) = generation(None);
            assert_eq!(capacity.capacity.limit, 262_144);
            let (inference, capacity) = generation(Some(1_048_576));
            let routes = Arc::new(EngineRoutes::launched(inference, capacity));
            let config = config();
            let chats = ChatInference {
                journal: journal.clone(),
                models: config.chat_models.clone(),
                default_reasoning: config.request_options.reasoning,
                context: ContextChoices::new(&config, &NativeTools::new()),
                provider: config.provider.clone(),
                admission: Arc::new(Semaphore::new(1)),
                managed: Some(routes.clone()),
            };

            // A measurement at the model's limit launches first. One chat
            // chooses half of it.
            let mut preferences = chats.preferences(pinned).await.unwrap();
            chats
                .apply(
                    &mut preferences,
                    ChatModelChange::Context(Some(524_288)),
                    false,
                )
                .unwrap();
            journal
                .call(move |store| store.set_chat_model_preferences(pinned, preferences, 1))
                .await
                .unwrap();
            assert_eq!(
                routed(&chats, automatic).await,
                Some((1_048_576, 1_048_576))
            );
            assert_eq!(routed(&chats, pinned).await, Some((524_288, 1_048_576)));

            // A smaller measurement launches next: both chats get its limit,
            // and the stored choice survives.
            let (inference, capacity) = generation(Some(262_144));
            routes.relaunch(inference, capacity);
            assert_eq!(routed(&chats, automatic).await, Some((262_144, 262_144)));
            assert_eq!(routed(&chats, pinned).await, Some((262_144, 262_144)));
            let state = chats.state(pinned, chats.preferences(pinned).await.unwrap());
            assert_eq!(state.preferences.context_tokens, Some(524_288));
            assert_eq!(state.display.context_tokens, 262_144);
            assert_eq!(state.context_limit, 262_144);
            assert_eq!(state.context_choices.last(), Some(&262_144));
            assert!(!state.context_choices.contains(&524_288));
            assert_eq!(
                state.context_reason,
                "measured on 2026-12-09; configured 1,048,576"
            );
            assert_eq!(
                state.context_hint,
                "Raising it requires a new capacity measurement."
            );
            assert!(!state.context_conservative);
            assert_eq!(routes.capacity().display.context_tokens, 262_144);

            // A stopped engine routes nothing and still shows its last limit.
            routes.stopped();
            assert_eq!(routed(&chats, pinned).await, None);
            let state = chats.state(pinned, chats.preferences(pinned).await.unwrap());
            assert_eq!(state.context_limit, 262_144);

            // A larger measurement restores the stored choice.
            let (inference, capacity) = generation(Some(1_048_576));
            routes.relaunch(inference, capacity);
            assert_eq!(routed(&chats, pinned).await, Some((524_288, 1_048_576)));
            assert_eq!(
                routed(&chats, automatic).await,
                Some((1_048_576, 1_048_576))
            );
            let state = chats.state(pinned, chats.preferences(pinned).await.unwrap());
            assert_eq!(state.display.context_tokens, 524_288);
            assert_eq!(state.context_choices.last(), Some(&1_048_576));

            // A generation without a measurement says that its limit is the
            // conservative fallback, which clients announce.
            let (inference, capacity) = generation(None);
            routes.relaunch(inference, capacity);
            let state = chats.state(pinned, chats.preferences(pinned).await.unwrap());
            assert_eq!(state.context_limit, 262_144);
            assert!(state.context_conservative);
            assert!(
                state
                    .context_reason
                    .starts_with("conservative automatic limit"),
                "{}",
                state.context_reason
            );
            worker.abort();
        }
    }
}
