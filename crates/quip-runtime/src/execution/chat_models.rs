use super::*;
use crate::capacity::{CapacityTarget, host::HostFacts};
use crate::engine::EngineRoutes;
use crate::settings::{ExternalQwenSettings, ManagedLlamaSettings};
use quip_agent::{
    compaction::{self, FixedContextCosts},
    context::SystemState,
    executor::{InferenceFuture, InferenceRoute, InferenceRouter, coordinated_tool_definitions},
};
use quip_models::catalog::{CatalogEntry, QWEN_REASONING_LEVELS, catalog_entry};
use std::collections::HashSet;
use std::path::Path;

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
        ..ChatModel::default()
    }
}

/// `model` with the effective ceiling, the request output limit and the image
/// admission that a daemon's compaction policy and provider profile imply.
fn with_limits(
    model: ChatModel,
    policy: &CompactionPolicy,
    profile: &ProviderProfile,
) -> ChatModel {
    ChatModel {
        context_tokens: policy.context_window,
        output_tokens: u32::try_from(policy.output_tokens).unwrap_or(u32::MAX),
        images: profile.supports_images,
        ..model
    }
}

/// The models one inference backend serves and the limits its settings give
/// them, fixed before an engine starts or a credential is resolved. The
/// daemon configures its execution from this, and a client that finds no
/// daemon lists the same catalog from it.
pub(crate) struct BackendModels {
    pub(super) provider: &'static str,
    pub(super) models: Vec<String>,
    pub(super) profile: ProviderProfile,
    pub(super) context_tokens: u64,
    pub(super) output_tokens: u32,
    /// The profile whose capacity receipt lowers the ceiling of an endpoint
    /// Quip does not manage when the daemon starts.
    pub(super) capacity_target: Option<CapacityTarget>,
    /// The profile a managed engine resolves when it next launches. Its
    /// configuration stays at the model's limit, so only the catalog of a
    /// client that finds no daemon reads this.
    pub(super) launch_target: Option<CapacityTarget>,
}

impl BackendModels {
    /// An endpoint Quip does not manage, with the settings' models, on a
    /// host with the facts `host`.
    pub(crate) fn external(external: &ExternalQwenSettings, host: &HostFacts) -> Self {
        Self {
            provider: "OpenAI-compatible",
            models: external.models().map(str::to_owned).collect(),
            profile: ExecutionConfig::external_profile(&external.model),
            context_tokens: external.context_tokens,
            output_tokens: external.output_tokens,
            capacity_target: Some(CapacityTarget::external(external, host)),
            launch_target: None,
        }
    }

    /// The managed oMLX server, with the Mac profile of `entry`: the
    /// model's limit, the backend's maximum. Each launch resolves its
    /// generation's ceiling.
    pub(crate) fn omlx(entry: &CatalogEntry) -> Self {
        let profile = entry.mac_profile;
        Self {
            provider: "oMLX",
            models: vec![entry.id.to_owned()],
            profile: ProviderProfile::qwen_omlx(profile.model_alias),
            context_tokens: u64::from(profile.context_tokens),
            output_tokens: profile.max_output_tokens,
            capacity_target: None,
            launch_target: None,
        }
    }

    /// The managed llama.cpp server: the model's limit and the largest
    /// output a launch can stage, the backend's maximum. Each launch
    /// resolves its generation's ceiling and `predict`.
    pub(crate) fn llama(managed: &ManagedLlamaSettings, entry: &CatalogEntry) -> Self {
        Self {
            provider: "llama.cpp",
            models: vec![entry.id.to_owned()],
            profile: ProviderProfile::qwen_llama_cpp(entry.id),
            context_tokens: u64::from(entry.mac_profile.context_tokens),
            output_tokens: managed
                .output_tokens
                .unwrap_or(ManagedLlamaSettings::MAX_DERIVED_OUTPUT_TOKENS),
            capacity_target: None,
            launch_target: None,
        }
    }

    /// These managed models, listed as the launch with `target` would
    /// serve them.
    pub(crate) fn launching(mut self, target: Option<CapacityTarget>) -> Self {
        self.launch_target = target;
        self
    }

    /// The catalog a daemon serving these models lists, after it applies a
    /// capacity receipt in `state_dir` as it does at startup or, for a
    /// managed engine, at its next launch.
    pub(crate) fn catalog(&self, state_dir: &Path) -> Result<ChatModelCatalog> {
        let mut policy =
            CompactionPolicy::for_capacity(self.context_tokens, u64::from(self.output_tokens))
                .map_err(|error| RuntimeError::State(error.to_string()))?;
        if let Some(target) = self
            .capacity_target
            .as_ref()
            .or(self.launch_target.as_ref())
        {
            policy = receipt_policy(policy, target, state_dir).0;
        }
        let models: Vec<ChatModel> = self
            .models
            .iter()
            .map(|id| {
                let model = chat_model(id, self.provider, self.profile.qwen_reasoning);
                with_limits(model, &policy, &self.profile)
            })
            .collect();
        Ok(ChatModelCatalog {
            default_model: models.first().map(|model| model.id.clone()),
            models,
        })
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
        self.refresh_chat_model_limits();
    }

    /// Every model of one daemon shares its context policy and provider
    /// profile, so each gets the effective ceiling, the request output limit
    /// and the image admission they imply. Called again when a capacity
    /// receipt lowers the ceiling.
    pub(crate) fn refresh_chat_model_limits(&mut self) {
        let models = self
            .chat_models
            .iter()
            .map(|model| with_limits(model.clone(), &self.policy, self.provider.profile()))
            .collect();
        self.chat_models = models;
    }

    /// The catalog `ListChatModels` returns. The first model is the one a
    /// chat without a saved model uses. A managed engine's models carry the
    /// limits of its current generation.
    pub(crate) fn chat_model_catalog(&self) -> ChatModelCatalog {
        let models = self.engine_routes.as_ref().map_or_else(
            || self.chat_models.clone(),
            |routes| routes.capacity().models.clone(),
        );
        ChatModelCatalog {
            default_model: models.first().map(|model| model.id.clone()),
            models: models.to_vec(),
        }
    }

    /// The models with the limits of this configuration's capacity. A
    /// managed engine's policy is the backend's maximum, so its models are
    /// lowered to the ceiling its launch resolved.
    fn models_at_capacity(&self) -> Arc<[ChatModel]> {
        let policy = self
            .policy
            .with_ceiling(Some(self.capacity.limit))
            .unwrap_or(self.policy);
        self.chat_models
            .iter()
            .map(|model| with_limits(model.clone(), &policy, self.provider.profile()))
            .collect()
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
    fn fixed_context_estimate(&self, tools: &NativeTools, custom_system_prompt: &str) -> u64 {
        self.fixed_context_costs(tools, custom_system_prompt)
            .total()
    }

    fn fixed_context_costs(
        &self,
        tools: &NativeTools,
        custom_system_prompt: &str,
    ) -> FixedContextCosts {
        fixed_context_costs(&self.base_system_prompt, tools, custom_system_prompt)
    }

    /// What Claude Code and Codex imports are fitted to. `live` is the
    /// daemon's saved settings, as the supervisor gets them, so an import
    /// is fitted to the custom prompt its chat's next turn would use.
    pub(crate) fn import_destination(
        &self,
        live: Option<Arc<crate::settings::LiveSettings>>,
    ) -> ImportDestination {
        ImportDestination {
            policy: self.policy,
            base_system_prompt: self.base_system_prompt.clone(),
            custom_system_prompt: self.custom_system_prompt.clone(),
            image_tokens: self.provider.profile().image_tokens.unknown_image_tokens(),
            live,
            routes: self.engine_routes.clone(),
        }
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

fn fixed_context_costs(
    base_system_prompt: &str,
    tools: &NativeTools,
    custom_system_prompt: &str,
) -> FixedContextCosts {
    let mut definitions = tools.definitions();
    definitions.extend(coordinated_tool_definitions());
    let system = SystemState {
        content: base_system_prompt.to_owned(),
        sections: vec![("custom".into(), custom_system_prompt.to_owned())],
        tools: definitions,
    };
    FixedContextCosts::from_system(&system, 0, 0)
}

/// The parts of a daemon's execution settings a Claude Code or Codex import
/// is fitted to.
pub(crate) struct ImportDestination {
    policy: CompactionPolicy,
    base_system_prompt: String,
    /// The prompt the daemon started with, used without saved settings.
    custom_system_prompt: String,
    image_tokens: u64,
    live: Option<Arc<crate::settings::LiveSettings>>,
    /// A managed engine's routes, whose current generation lowers `policy`,
    /// the backend's maximum, to the ceiling it launched with.
    routes: Option<Arc<EngineRoutes>>,
}

impl ImportDestination {
    /// A new chat at the daemon's ceiling, or a managed engine's current
    /// generation's, with the fixed prompt and tool
    /// costs of a turn starting now. Saved settings are read again, as a
    /// turn reads them, so this can touch the settings file.
    pub(crate) fn target(&self) -> crate::interchange::ImportTarget {
        let hot = self.live.as_ref().map(|live| live.current());
        let custom = hot
            .as_ref()
            .map_or(self.custom_system_prompt.as_str(), |hot| {
                hot.custom_system_prompt.as_str()
            });
        let policy = self.routes.as_ref().map_or(self.policy, |routes| {
            self.policy
                .with_ceiling(Some(routes.capacity().capacity.limit))
                .unwrap_or(self.policy)
        });
        crate::interchange::ImportTarget::new(
            policy,
            fixed_context_costs(&self.base_system_prompt, &NativeTools::new(), custom),
            self.image_tokens,
        )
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
    /// The fixed request cost the choices were fitted to.
    fixed_tokens: u64,
    /// The output reserve the choices were fitted to.
    max_output_tokens: u64,
}

impl ContextChoices {
    /// The ceilings of `config`'s capacity for chats whose requests carry
    /// `tools` and `custom_system_prompt`.
    pub(super) fn new(
        config: &ExecutionConfig,
        tools: &NativeTools,
        custom_system_prompt: &str,
    ) -> Self {
        let limit = config.capacity.limit;
        let fixed_tokens = config.fixed_context_estimate(tools, custom_system_prompt);
        let max_output_tokens = config.policy.provider_max_output_tokens;
        Self {
            limit,
            choices: context_choices(limit, fixed_tokens, max_output_tokens).into(),
            reason: config.capacity.reason().into(),
            hint: config.capacity.raise_hint(),
            conservative: config.capacity.conservative(),
            fixed_tokens,
            max_output_tokens,
        }
    }

    /// These ceilings fitted to the fixed request cost of `fitted`, which
    /// can come from a later custom prompt than the one these were built
    /// with.
    fn refit(&self, fitted: &Self) -> Self {
        if self.fixed_tokens == fitted.fixed_tokens {
            return self.clone();
        }
        Self {
            choices: context_choices(self.limit, fitted.fixed_tokens, self.max_output_tokens)
                .into(),
            fixed_tokens: fitted.fixed_tokens,
            ..self.clone()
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
    /// The chat models with this generation's limits.
    pub(crate) models: Arc<[ChatModel]>,
}

impl GenerationCapacity {
    /// The capacity of `config`, whose `capacity` the launch resolved.
    pub(crate) fn new(config: &ExecutionConfig) -> Self {
        Self {
            capacity: config.capacity.clone(),
            choices: ContextChoices::new(config, &NativeTools::new(), &config.custom_system_prompt),
            display: config.display_profile(),
            models: config.models_at_capacity(),
        }
    }
}

/// Powers of two from the smallest usable ceiling below `limit`, then `limit`.
/// A ceiling is usable when it [holds](CompactionPolicy::holds_fixed) the
/// fixed request cost, as a turn requires before its request.
pub(crate) fn context_choices(limit: u64, fixed_tokens: u64, max_output_tokens: u64) -> Vec<u64> {
    let mut choices: Vec<u64> =
        std::iter::successors(Some(MINIMUM_CONTEXT_CHOICE), |tokens| tokens.checked_mul(2))
            .take_while(|tokens| *tokens < limit)
            .filter(|tokens| {
                CompactionPolicy::for_capacity(*tokens, max_output_tokens)
                    .is_ok_and(|policy| policy.holds_fixed(fixed_tokens))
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
    /// The daemon's ceilings for an endpoint Quip does not manage, fitted
    /// to the turn settings' custom prompt. A managed engine's come from its
    /// current generation, refitted to the same prompt.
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
            |routes| routes.capacity().choices.refit(&self.context),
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
            models: self.managed.as_ref().map_or_else(
                || self.models.to_vec(),
                |routes| routes.capacity().models.to_vec(),
            ),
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

    /// Applies one change, or one batch, as a single revision. Scoped
    /// thinking levels are checked against the scope that results from the
    /// whole change; without a new map, the levels of models no longer in
    /// scope are dropped. A scoped level is any of Pi's, kept as requested:
    /// whoever applies it clamps it to its model, as Pi does when cycling.
    fn apply(
        &self,
        preferences: &mut ChatModelPreferences,
        change: ChatModelChange,
    ) -> std::result::Result<(), ProtocolError> {
        let mut scoped_thinking = false;
        match change {
            ChatModelChange::Batch(changes) => {
                if changes.is_empty() || changes.len() > MAX_CHAT_MODEL_BATCH {
                    return Err(batch_error());
                }
                for change in changes {
                    self.apply_one(preferences, change, &mut scoped_thinking)?;
                }
            }
            change => self.apply_one(preferences, change, &mut scoped_thinking)?,
        }
        let ChatModelPreferences {
            scoped_models,
            scoped_thinking: levels,
            ..
        } = preferences;
        if !scoped_thinking {
            levels.retain(|id, _| scoped_models.contains(id));
        } else if !levels.keys().all(|id| scoped_models.contains(id)) {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "scoped thinking levels must name models in the chat's model scope",
            ));
        }
        Ok(())
    }

    fn apply_one(
        &self,
        preferences: &mut ChatModelPreferences,
        change: ChatModelChange,
        scoped_thinking: &mut bool,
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
            ChatModelChange::ScopedThinking(levels) => {
                // A saved scope can name a model the daemon no longer routes.
                if !levels
                    .keys()
                    .all(|id| self.models.iter().any(|model| model.id == *id))
                {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "scoped thinking levels must name models in the chat's model scope",
                    ));
                }
                preferences.scoped_thinking = levels;
                *scoped_thinking = true;
            }
            ChatModelChange::Batch(_) => return Err(batch_error()),
        }
        Ok(())
    }
}

fn batch_error() -> ProtocolError {
    protocol(
        ErrorCode::InvalidRequest,
        "a chat model batch needs one to eight non-batch changes",
    )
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
        self.chat_inference_for(journal, &self.turn_settings())
    }

    pub(super) fn chat_inference_for(
        &self,
        journal: &JournalHandle,
        turn: &TurnSettings,
    ) -> ChatInference {
        ChatInference {
            journal: journal.clone(),
            models: self.config.chat_models.clone(),
            default_reasoning: self.config.request_options.reasoning,
            context: self.context_choices(turn),
            provider: self.config.provider.clone(),
            admission: self.admission.clone(),
            managed: self.config.engine_routes.clone(),
        }
    }

    fn context_choices(&self, turn: &TurnSettings) -> ContextChoices {
        let mut cached = self
            .context_choices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*cached {
            Some((generation, choices)) if *generation == turn.generation => choices.clone(),
            _ => {
                let choices =
                    ContextChoices::new(&self.config, &self.tools, &turn.custom_system_prompt);
                *cached = Some((turn.generation, choices.clone()));
                choices
            }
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
            models.apply(&mut preferences, update.change)?;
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
    use std::collections::BTreeMap;

    #[test]
    fn context_choices_start_at_the_usable_floor_and_end_at_the_limit() {
        assert_eq!(
            context_choices(1_048_576, 8_000, 32_768),
            [16_384, 32_768, 65_536, 131_072, 262_144, 524_288, 1_048_576]
        );
        // A ceiling must hold the fixed cost beside a summary: 10,000 tokens
        // fit 16K's 12,288-token trigger alone, but not with its 4,252
        // tokens of summary room.
        assert_eq!(
            context_choices(1_048_576, 10_000, 32_768),
            [32_768, 65_536, 131_072, 262_144, 524_288, 1_048_576]
        );
        // A limit that is not a power of two is still offered, as automatic sizing.
        assert_eq!(
            context_choices(200_000, 8_000, 32_768),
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

    /// Models with different levels, which one external endpoint cannot have.
    fn inference(models: Vec<ChatModel>) -> ChatInference {
        let config = ExecutionConfig::qwen(
            "http://127.0.0.1:1/v1/chat/completions",
            "fixture",
            std::env::current_exe().unwrap(),
            262_144,
            32_768,
        )
        .unwrap();
        // `apply` never reaches the journal.
        let (sender, _) = tokio::sync::mpsc::channel(1);
        ChatInference {
            journal: JournalHandle::new(sender),
            models: models.into(),
            default_reasoning: Some(ReasoningLevel::High),
            context: ContextChoices::new(&config, &NativeTools::new(), ""),
            provider: config.provider.clone(),
            admission: Arc::new(Semaphore::new(1)),
            managed: None,
        }
    }

    #[test]
    fn every_backend_fills_the_catalog_limits_from_its_policy_and_profile() {
        let endpoint = || quip_models::EndpointConfig::new("http://127.0.0.1:1/v1").unwrap();
        let helper = std::env::current_exe().unwrap();
        let mut omlx = ExecutionConfig::omlx_with_endpoint(
            endpoint(),
            "local-qwen4",
            helper.clone(),
            1_048_576,
            32_768,
        )
        .unwrap();
        omlx.configure_chat_models("oMLX", ["qwen4-abliterated"]);
        let mut llama = ExecutionConfig::llama_with_endpoint(
            endpoint(),
            "qwen4-standard",
            helper,
            32_768,
            8_192,
        )
        .unwrap();
        llama.configure_chat_models("llama.cpp", ["qwen4-standard"]);
        let catalog = omlx.chat_model_catalog();
        assert_eq!(catalog.default_model.as_deref(), Some("qwen4-abliterated"));
        let [model] = &catalog.models[..] else {
            panic!("one model");
        };
        assert_eq!(
            (
                model.name.as_str(),
                model.context_tokens,
                model.output_tokens,
                model.images
            ),
            ("Qwen4 35B A3B Uncensored (8-bit)", 1_048_576, 32_768, true)
        );
        let [model] = &llama.chat_model_catalog().models[..] else {
            panic!("one model");
        };
        // The request output limit is an eighth of a small window, below
        // the 8,192 the backend allows.
        assert_eq!(
            (model.context_tokens, model.output_tokens, model.images),
            (32_768, 4_096, true)
        );
    }

    #[test]
    fn levels_are_checked_against_the_model_each_change_selects() {
        let inference = inference(vec![
            chat_model("qwen", "oMLX", true),
            chat_model("plain", "OpenAI-compatible", false),
            ChatModel {
                thinking_levels: vec![ReasoningLevel::Off],
                ..chat_model("off-only", "OpenAI-compatible", false)
            },
        ]);
        let apply = |preferences: &ChatModelPreferences, change| {
            let mut preferences = preferences.clone();
            inference
                .apply(&mut preferences, change)
                .map(|()| preferences)
                .map_err(|error| error.message)
        };
        let initial = ChatModelPreferences::default();
        // A level is checked against the model selected before it in a batch.
        assert_eq!(
            apply(
                &initial,
                ChatModelChange::Batch(vec![
                    ChatModelChange::Model("plain".into()),
                    ChatModelChange::Thinking(ReasoningLevel::High),
                ])
            ),
            Err("thinking level is unavailable for the current model".into())
        );
        let chosen = apply(
            &initial,
            ChatModelChange::Batch(vec![
                ChatModelChange::Thinking(ReasoningLevel::Xhigh),
                ChatModelChange::Model("plain".into()),
            ]),
        )
        .unwrap();
        assert_eq!(
            (chosen.model.as_deref(), chosen.thinking),
            (Some("plain"), Some(ReasoningLevel::Xhigh))
        );
        // A scoped level is kept as Pi's requested level, even one its model
        // lacks, because it is clamped where it applies, as in Pi.
        let requested = BTreeMap::from([
            ("off-only".into(), PiThinkingLevel::Max),
            ("plain".into(), PiThinkingLevel::Medium),
            ("qwen".into(), PiThinkingLevel::Minimal),
        ]);
        let every = apply(
            &initial,
            ChatModelChange::Batch(vec![
                ChatModelChange::Scope(vec!["qwen".into(), "off-only".into(), "plain".into()]),
                ChatModelChange::ScopedThinking(requested.clone()),
            ]),
        )
        .unwrap();
        assert_eq!(every.scoped_thinking, requested);
        let scope = ChatModelChange::Scope(vec!["qwen".into(), "off-only".into()]);
        let scoped = apply(
            &initial,
            ChatModelChange::Batch(vec![
                scope.clone(),
                ChatModelChange::ScopedThinking(BTreeMap::from([
                    ("off-only".into(), PiThinkingLevel::Off),
                    ("qwen".into(), PiThinkingLevel::Low),
                ])),
            ]),
        )
        .unwrap();
        assert_eq!(scoped.scoped_thinking.len(), 2);
        // A model the daemon does not route can have no level, even when a
        // saved scope still names it.
        let stale = ChatModelPreferences {
            scoped_models: vec!["qwen".into(), "retired".into()],
            ..initial.clone()
        };
        assert_eq!(
            apply(
                &stale,
                ChatModelChange::ScopedThinking(BTreeMap::from([(
                    "retired".into(),
                    PiThinkingLevel::High
                )]))
            ),
            Err("scoped thinking levels must name models in the chat's model scope".into())
        );
        // Changes that leave the scope alone keep the levels.
        let thought = apply(&scoped, ChatModelChange::Thinking(ReasoningLevel::Off)).unwrap();
        assert_eq!(thought.scoped_thinking, scoped.scoped_thinking);
        // An empty scope means every model, with no per-model levels.
        let everything = apply(&scoped, ChatModelChange::Scope(Vec::new())).unwrap();
        assert!(everything.scoped_thinking.is_empty());
        assert_eq!(
            apply(
                &scoped,
                ChatModelChange::Batch(vec![ChatModelChange::Batch(vec![scope])])
            ),
            Err("a chat model batch needs one to eight non-batch changes".into())
        );
    }

    /// At the shipped 32,768-token Linux context the byte estimate of the
    /// prompt and tools left 5,305 usable tokens, so `quip session import`
    /// refused every transcript. Imports are fitted with the estimate a turn
    /// uses.
    #[test]
    fn imports_fit_a_32k_chat() {
        let llama = ExecutionConfig::llama_with_endpoint(
            quip_models::EndpointConfig::new("http://127.0.0.1:1/v1").unwrap(),
            "qwen4-standard",
            std::env::current_exe().unwrap(),
            32_768,
            1_024,
        )
        .unwrap();
        let capacity = llama.import_destination(None).target().capacity;
        assert_eq!(capacity.limit_tokens, 24_576);
        assert_eq!(
            capacity.overhead_tokens,
            llama.fixed_context_estimate(&NativeTools::new(), "")
        );
        let usable = capacity.usable_tokens();
        assert!(usable >= quip_types::MIN_USABLE_TOKENS, "{usable}");
        assert!(usable > 11_000, "{usable}");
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
        let fixed = config.fixed_context_estimate(&NativeTools::new(), "");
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
        // Measured with the Qwen4 tokenizer, Quip's prompt and these tools
        // take about 3,200 tokens; the estimate charges about half again.
        assert!((4_000..6_000).contains(&fixed), "{fixed}");
        let choices = ContextChoices::new(&config, &NativeTools::new(), "");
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
            let journal = JournalHandle::new(sender);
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
                context: ContextChoices::new(&config, &NativeTools::new(), ""),
                provider: config.provider.clone(),
                admission: Arc::new(Semaphore::new(1)),
                managed: Some(routes.clone()),
            };

            // A measurement at the model's limit launches first. One chat
            // chooses half of it.
            let mut preferences = chats.preferences(pinned).await.unwrap();
            chats
                .apply(&mut preferences, ChatModelChange::Context(Some(524_288)))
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
