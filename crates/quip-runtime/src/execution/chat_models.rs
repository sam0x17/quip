pub(super) mod choice;

use super::external::{
    CLAUDE_PREFIX, ChatEnvironment, ClaudeModel, ClaudeResolution, ExternalProviders,
    codex::{CODEX_PREFIX, CodexModel, CodexResolution},
    rows::{EnabledProviders, with_provider_rows},
};
use super::*;
use crate::capacity::{CapacityTarget, ContextCapacity, health::HealthMonitor, host::HostFacts};
use crate::engine::EngineRoutes;
use crate::settings::ProvidersSettings;
use crate::settings::{ExternalQwenSettings, ManagedLlamaSettings};
use quip_agent::{
    compaction::{self, ConfiguredPrompt, ContextOverrides, FixedContextCosts, SystemTokenCache},
    context::{ContextEstimator, ExternalEstimator, LocalEstimator, SystemState},
    executor::{
        InferenceFuture, InferenceRoute, InferenceRouter, RouteTurn, Routing,
        coordinated_tool_definitions,
    },
    redact::SecretRedactor,
};
use quip_models::catalog::{CatalogEntry, QWEN_REASONING_LEVELS, catalog_entry};
use std::collections::HashSet;
use std::path::Path;

/// Smaller ceilings cannot hold Quip's system prompt, tool schemas and output
/// reserve with room left for a conversation.
pub(crate) const MINIMUM_CONTEXT_CHOICE: u64 = compaction::MINIMUM_CONTEXT_CEILING;

fn managed_entry(id: &str, provider: &str) -> Option<&'static CatalogEntry> {
    match provider {
        "oMLX" | "llama.cpp" => catalog_entry(id),
        _ => None,
    }
}

pub(super) fn chat_model(id: &str, provider: &str, reasoning: bool) -> ChatModel {
    let entry = managed_entry(id, provider);
    ChatModel {
        id: id.into(),
        name: entry
            .map_or(id, |entry| match provider {
                "llama.cpp" => crate::models::storage::linux_model_name(entry),
                _ => crate::models::storage::mac_model_name(entry),
            })
            .into(),
        provider: provider.into(),
        thinking_levels: if let Some(entry) = entry {
            entry.mac_profile.capabilities.reasoning_levels.to_vec()
        } else if reasoning {
            QWEN_REASONING_LEVELS.to_vec()
        } else {
            Vec::new()
        },
        ..ChatModel::default()
    }
}

/// What a managed engine's row says about a model with `capacity`: whether
/// a measurement sets its ceiling, and whether the engine has it loaded.
pub(crate) fn local_model_info(
    capacity: Option<&crate::capacity::ContextCapacity>,
    resident: bool,
) -> LocalModelInfo {
    LocalModelInfo {
        receipt: if capacity.is_some_and(|capacity| capacity.measured.is_some()) {
            LocalReceipt::Measured
        } else {
            LocalReceipt::Fallback
        },
        resident,
        load: None,
        pool: None,
        child_windows: None,
        request_plan: None,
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
        // A single engine can serve both vision and text-only models.
        images: managed_entry(&model.id, &model.provider)
            .map_or(profile.supports_images, |entry| {
                entry.mac_profile.capabilities.supports_images
            }),
        ..model
    }
}

/// Automatic local chats use the ordinary generation. A manual 1M setting
/// alone cannot establish that a worker can serve the full size.
/// Keep the next smaller tick, or a larger proven ordinary measurement.
fn ordinary_limit(capacity: &ContextCapacity) -> u64 {
    let measured = capacity.measured.map_or(0, |value| value.tokens);
    if capacity.limit >= FULL_CONTEXT_TOKENS && measured < FULL_CONTEXT_TOKENS {
        measured.max(FULL_CONTEXT_TOKENS / 2)
    } else {
        capacity.limit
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
    /// As `launch_target`, the profile of each model after the first that
    /// the managed engine serves, by id, or none for a model without one.
    /// The other models share the first model's target, as the models of
    /// one endpoint do.
    pub(super) other_targets: Vec<(String, Option<CapacityTarget>)>,
    /// A managed engine serves these models, so each row says where its
    /// ceiling comes from and whether it is loaded.
    pub(super) local: bool,
}

impl BackendModels {
    /// An endpoint Quip does not manage, with the settings' models, on a
    /// host with the facts `host`.
    pub(crate) fn external(external: &ExternalQwenSettings, host: &HostFacts) -> Self {
        Self {
            provider: "OpenAI-compatible",
            models: external.models().map(str::to_owned).collect(),
            profile: ExecutionConfig::external_profile_for(&external.model, external.protocol),
            context_tokens: external.context_tokens,
            output_tokens: external.output_tokens,
            capacity_target: Some(CapacityTarget::external(external, host)),
            launch_target: None,
            other_targets: Vec::new(),
            local: false,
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
            profile: ProviderProfile::managed_omlx(profile.model_alias),
            context_tokens: u64::from(profile.context_tokens),
            output_tokens: profile.max_output_tokens,
            capacity_target: None,
            launch_target: None,
            other_targets: Vec::new(),
            local: true,
        }
    }

    /// The managed llama.cpp server: the model's limit and the largest
    /// output a launch can stage, the backend's maximum. Each launch
    /// resolves its generation's ceiling and `predict`.
    pub(crate) fn llama(managed: &ManagedLlamaSettings, entry: &CatalogEntry) -> Self {
        Self {
            provider: "llama.cpp",
            models: vec![entry.id.to_owned()],
            profile: ProviderProfile::managed_llama_cpp(entry.id),
            context_tokens: u64::from(entry.mac_profile.context_tokens),
            output_tokens: managed
                .output_tokens
                .unwrap_or(ManagedLlamaSettings::MAX_DERIVED_OUTPUT_TOKENS),
            capacity_target: None,
            launch_target: None,
            other_targets: Vec::new(),
            local: true,
        }
    }

    /// These managed models, listed as the launch with `target` would
    /// serve them.
    pub(crate) fn launching(mut self, target: Option<CapacityTarget>) -> Self {
        self.launch_target = target;
        self
    }

    /// These models and, after them, the other installed models the same
    /// engine serves, each listed as the launch with its target, when it
    /// has one, would serve it.
    pub(crate) fn serving(
        mut self,
        others: impl IntoIterator<Item = (String, Option<CapacityTarget>)>,
    ) -> Self {
        for (model, target) in others {
            self.other_targets.push((model.clone(), target));
            self.models.push(model);
        }
        self
    }

    /// The catalog a daemon serving these models lists, after it applies a
    /// capacity receipt in `state_dir` as it does at startup or, for a
    /// managed engine, at its next launch.
    pub(crate) fn catalog(
        &self,
        state_dir: &Path,
        settings: &crate::settings::Settings,
        host: &HostFacts,
    ) -> Result<ChatModelCatalog> {
        let base =
            CompactionPolicy::for_capacity(self.context_tokens, u64::from(self.output_tokens))
                .map_err(|error| RuntimeError::State(error.to_string()))?;
        let mac = match (
            &settings.execution,
            host.mac().and_then(|mac| mac.memory_bytes),
        ) {
            (crate::ExecutionSettings::ManagedOmlx(managed), Some(memory)) => {
                let (fixed, _) = fixed_context_costs(
                    quip_agent::context::DEFAULT_SYSTEM_PROMPT,
                    &NativeTools::new(),
                    &settings.system_prompt,
                    None,
                );
                Some((managed, memory, fixed))
            }
            _ => None,
        };
        let first = self
            .capacity_target
            .as_ref()
            .or(self.launch_target.as_ref());
        let models: Vec<ChatModel> = self
            .models
            .iter()
            .enumerate()
            .map(|(index, id)| {
                let own = self
                    .other_targets
                    .iter()
                    .find(|(model, _)| index > 0 && model == id);
                let target = match own {
                    Some((_, target)) => target.as_ref(),
                    None => first,
                };
                let (policy, capacity) = match target {
                    Some(target) => {
                        let (policy, capacity) = receipt_policy(base, target, state_dir);
                        let policy = if self.local {
                            policy
                                .with_ceiling(Some(ordinary_limit(&capacity)))
                                .unwrap_or(policy)
                        } else {
                            policy
                        };
                        (policy, Some(capacity))
                    }
                    None => (base, None),
                };
                let mut model = chat_model(id, self.provider, self.profile.supports_reasoning());
                if self.provider == "llama.cpp"
                    && let Some(target) = target
                    && target.profile.model == *id
                    && let Some(entry) = catalog_entry(id)
                    && let Some((_, tier)) = target.profile.weights.rsplit_once(':')
                    && entry
                        .linux_candidate
                        .candidate_quantizations
                        .contains(&tier)
                {
                    model.name = crate::models::storage::linux_tier_name(entry, tier).into();
                }
                let mut row = ChatModel {
                    local: self
                        .local
                        .then(|| local_model_info(capacity.as_ref(), false)),
                    ..with_limits(model, &policy, &self.profile)
                };
                if let Some((managed, memory, fixed)) = mac
                    && let Some(capacity) = &capacity
                    && let Some(entry) = catalog_entry(id)
                {
                    let staged = managed.staged_window(entry, memory, capacity);
                    let policy = policy.with_overrides(settings.context.into());
                    let mut choices = ContextChoices::with_cost(capacity, policy, fixed, false);
                    choices.offer_staged(
                        capacity,
                        base.with_overrides(settings.context.into()),
                        staged,
                    );
                    choices.apply_window(&mut row);
                }
                row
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
            .map(|id| chat_model(id, provider, self.provider.profile().supports_reasoning()))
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

    #[cfg(test)]
    fn test_catalog(&self) -> ChatModelCatalog {
        let turn = ContextChoices::new(
            self,
            &NativeTools::new(),
            &self.custom_system_prompt,
            self.policy,
        );
        self.chat_model_catalog(None, &turn)
    }

    /// The catalog `ListChatModels` returns. Its default, the model a chat
    /// without a saved model uses, is `default` when the daemon lists it,
    /// as a managed engine's saved default model, else the first. A
    /// managed engine's models carry the limits of its current generation.
    pub(super) fn chat_model_catalog(
        &self,
        default: Option<&str>,
        turn: &ContextChoices,
    ) -> ChatModelCatalog {
        let models = self.engine_routes.as_ref().map_or_else(
            || self.chat_models.to_vec(),
            |routes| {
                let mut rows = routes.local_models().to_vec();
                for row in &mut rows {
                    let choices = turn.for_managed_model(routes, &row.id);
                    choices.apply_limits(row, routes);
                }
                rows
            },
        );
        let listed = default.filter(|id| models.iter().any(|model| model.id == *id));
        // A model installed outside the daemon since it last read them, as
        // the saved default may be, is listed from the next listing.
        if let Some(routes) = &self.engine_routes {
            routes.request_reread();
        }
        let default_model = listed
            .or_else(|| models.first().map(|model| model.id.as_str()))
            .map(str::to_owned);
        ChatModelCatalog {
            default_model,
            models,
        }
    }

    /// The models with the limits of this configuration's capacity. A
    /// managed engine's policy is the backend's maximum, so each of its
    /// models is lowered to the ceiling its launch resolved for that model,
    /// and its row says where that ceiling comes from.
    fn models_at_capacity(
        &self,
        configured: &ContextChoices,
        others: &[ServedModel],
    ) -> Arc<[ChatModel]> {
        self.chat_models
            .iter()
            .map(|model| {
                let capacity = self.capacity_of(&model.id);
                let policy = self
                    .policy
                    .with_ceiling(Some(ordinary_limit(capacity)))
                    .unwrap_or(self.policy);
                let mut row = ChatModel {
                    local: Some(local_model_info(Some(capacity), false)),
                    ..with_limits(model.clone(), &policy, self.provider.profile())
                };
                if self.staged_windows.contains_key(&model.id) {
                    let choices = others
                        .iter()
                        .find(|other| other.id == model.id)
                        .map_or(configured, |other| &other.choices);
                    choices.apply_window(&mut row);
                }
                row
            })
            .collect()
    }

    /// The capacity a managed launch resolved for `model`: its own when the
    /// generation serves it beside the configured model, else the
    /// configured model's.
    pub(crate) fn capacity_of(&self, model: &str) -> &crate::capacity::ContextCapacity {
        self.other_capacity
            .iter()
            .find(|(id, _)| id == model)
            .map_or(&self.capacity, |(_, capacity)| capacity)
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

    /// The costs every persistent chat's requests carry before conversation
    /// history, and whether the backend's tokenizer counted them; see
    /// [`fixed_context_costs`].
    fn fixed_context_costs(
        &self,
        tools: &NativeTools,
        custom_system_prompt: &str,
    ) -> (FixedContextCosts, bool) {
        fixed_context_costs(
            &self.base_system_prompt,
            tools,
            custom_system_prompt,
            self.default_counts(),
        )
    }

    /// Where the counts of the default model's system prompts are.
    fn default_counts(&self) -> Option<(&SystemTokenCache, &str)> {
        let model = self.chat_models.first()?;
        Some((&self.system_tokens, &model.id))
    }

    /// What Claude Code and Codex imports are fitted to. `live` is the
    /// daemon's saved settings, as the supervisor gets them, so an import
    /// is fitted to the custom prompt, `[context]` settings and image
    /// blocking its chat's next turn would use.
    pub(crate) fn import_destination(
        &self,
        live: Option<Arc<crate::settings::LiveSettings>>,
    ) -> ImportDestination {
        ImportDestination {
            next_turn: self.next_turn_context(live),
            supports_images: self.provider.profile().supports_images,
            image_tokens: self.provider.profile().image_tokens.unknown_image_tokens(),
        }
    }

    /// What `GetDisplayProfile` answers with. `live` is the daemon's saved
    /// settings, as the supervisor gets them.
    pub(crate) fn daemon_display(
        &self,
        live: Option<Arc<crate::settings::LiveSettings>>,
    ) -> DaemonDisplay {
        DaemonDisplay {
            default_model: self.chat_models.first().cloned(),
            backend_thinking: self.request_options.reasoning,
            profile: DisplayProfile {
                model: self.provider.profile().model.clone(),
                thinking: self
                    .request_options
                    .reasoning
                    .map_or("off", ReasoningLevel::as_str)
                    .to_owned(),
                context_tokens: self.policy.context_window,
                automatic_compaction: self.policy.automatic(),
                context_policy: None,
            },
            next_turn: self.next_turn_context(live),
        }
    }

    fn next_turn_context(
        &self,
        live: Option<Arc<crate::settings::LiveSettings>>,
    ) -> NextTurnContext {
        NextTurnContext {
            policy: self.policy,
            base_system_prompt: self.base_system_prompt.clone(),
            custom_system_prompt: self.custom_system_prompt.clone(),
            thinking: self.thinking.clone(),
            block_images: self.request_options.block_images,
            live,
            system_tokens: self.system_tokens.clone(),
            default_model: self.chat_models.first().map(|model| model.id.clone()),
            routes: self.engine_routes.clone(),
        }
    }

    /// The display profile of this configuration's capacity: a managed
    /// engine's generation shows the ceiling its launch resolved.
    pub(crate) fn display_profile(&self) -> DisplayProfile {
        DisplayProfile {
            model: self.provider.profile().model.clone(),
            thinking: self
                .request_options
                .reasoning
                .map_or("off", ReasoningLevel::as_str)
                .into(),
            context_tokens: ordinary_limit(&self.capacity),
            automatic_compaction: self.policy.automatic(),
            context_policy: None,
        }
    }
}

/// The costs every persistent chat's requests carry before conversation
/// history, and whether the backend's tokenizer counted them. An estimate
/// is a lower bound: the base and custom prompts, the native tool schemas
/// and the coordinated-agent tool schemas. Project instructions, skill
/// indexes, browser and MCP tools add to it per chat; a turn whose ceiling
/// cannot hold them stops with a message naming a size that can. When a
/// turn on `counts`' model has counted a system prompt built from these
/// base and custom prompts, the newest such count replaces the estimate:
/// it is what a real chat's prompt costs, its other sections included.
fn fixed_context_costs(
    base_system_prompt: &str,
    tools: &NativeTools,
    custom_system_prompt: &str,
    counts: Option<(&SystemTokenCache, &str)>,
) -> (FixedContextCosts, bool) {
    let mut definitions = tools.definitions();
    definitions.extend(coordinated_tool_definitions());
    let system = SystemState::new(
        base_system_prompt,
        vec![("custom".into(), custom_system_prompt.into())],
        definitions,
    );
    let estimate = FixedContextCosts::from_system(&system, 0, 0);
    let counted = counts.and_then(|(cache, model)| {
        cache.configured(
            model,
            ConfiguredPrompt::new(base_system_prompt, custom_system_prompt),
        )
    });
    match counted {
        Some(tokens) => (estimate.with_counted_prompt(tokens), true),
        None => (estimate, false),
    }
}

/// What a new chat's turn starting now gets at the daemon's ceiling: the
/// compaction policy with the saved `[context]` settings, the fixed costs of
/// the base and custom prompts and the tool schemas, and the saved
/// `[thinking]` levels.
struct NextTurnContext {
    /// The daemon's policy with the settings it started with.
    policy: CompactionPolicy,
    base_system_prompt: String,
    /// The prompt the daemon started with, used without saved settings.
    custom_system_prompt: Arc<str>,
    /// The levels the daemon started with, used without saved settings.
    thinking: ThinkingPreferences,
    /// Whether the daemon started blocking images, used without saved
    /// settings.
    block_images: bool,
    live: Option<Arc<crate::settings::LiveSettings>>,
    /// The daemon's counted system prompts.
    system_tokens: SystemTokenCache,
    /// The model whose counts apply: the one a new chat uses.
    default_model: Option<String>,
    /// A managed engine's routes, whose current generation lowers `policy`,
    /// the backend's maximum, to the ceiling it launched with.
    routes: Option<Arc<EngineRoutes>>,
}

/// The settings a turn starting now reads, from one read of the saved file.
struct TurnStart {
    /// Fitted to the fixed costs as a request fits it.
    policy: CompactionPolicy,
    fixed: FixedContextCosts,
    /// Whether the backend's tokenizer counted `fixed`'s system prompt.
    counted: bool,
    thinking: ThinkingPreferences,
    /// Requests send each image as its placeholder text.
    block_images: bool,
    /// The row of the saved default model, when the daemon reads it at
    /// each turn and the engine lists it.
    saved: Option<SavedDefault>,
}

/// The row of the saved default model, which a new chat's turn uses.
struct SavedDefault {
    row: ChatModel,
    /// It is the generation's configured model, which the startup profile
    /// and the generation's ceiling describe.
    configured: bool,
}

impl NextTurnContext {
    /// Saved settings are read again, as a turn reads them, so this can
    /// touch the settings file.
    fn current(&self) -> TurnStart {
        let hot = self.live.as_ref().map(|live| live.current());
        let default_model = hot.as_ref().and_then(|hot| hot.default_model.clone());
        let saved = default_model
            .as_deref()
            .and_then(|id| self.saved_default(id));
        // The ceiling of the model a new chat's turn uses: another model
        // saved as the default has its own.
        let policy = self.routes.as_ref().map_or(self.policy, |routes| {
            let id = saved.as_ref().map_or("", |saved| saved.row.id.as_str());
            let ceiling = routes.choices_of(id).effective(None);
            self.policy
                .with_ceiling(Some(ceiling))
                .unwrap_or(self.policy)
        });
        let (policy, custom, thinking, block_images) = match &hot {
            Some(hot) => (
                policy.with_overrides(hot.context.into()),
                &*hot.custom_system_prompt,
                &hot.thinking,
                hot.images.block_images,
            ),
            None => (
                policy,
                &*self.custom_system_prompt,
                &self.thinking,
                self.block_images,
            ),
        };
        // The counts of the model a new chat's turn uses now.
        let counts = default_model
            .as_deref()
            .or(self.default_model.as_deref())
            .map(|model| (&self.system_tokens, model));
        let (fixed, counted) = fixed_context_costs(
            &self.base_system_prompt,
            &NativeTools::new(),
            custom,
            counts,
        );
        TurnStart {
            policy: policy.with_fixed_costs(fixed),
            fixed,
            counted,
            thinking: thinking.clone(),
            block_images,
            saved,
        }
    }

    /// The row of `id`, saved as the default model, when the engine lists
    /// it. When it does not, the installed models are to be read again.
    fn saved_default(&self, id: &str) -> Option<SavedDefault> {
        let saved = self.listed_default(id);
        if saved.is_none()
            && let Some(routes) = &self.routes
        {
            routes.request_reread();
        }
        saved
    }

    fn listed_default(&self, id: &str) -> Option<SavedDefault> {
        let routes = self.routes.as_ref()?;
        let row = routes
            .local_models()
            .iter()
            .find(|model| model.id == id)
            .cloned()?;
        let current = routes.capacity();
        Some(SavedDefault {
            configured: current.serves(id) && current.is_configured(id),
            row,
        })
    }
}

/// The parts of a daemon's execution settings a Claude Code or Codex import
/// is fitted to.
pub(crate) struct ImportDestination {
    next_turn: NextTurnContext,
    supports_images: bool,
    /// Each sent image's vision tokens, at most.
    image_tokens: u64,
}

impl ImportDestination {
    /// A new chat at the daemon's ceiling, or a managed engine's current
    /// generation's, with the compaction trigger, the fixed prompt and tool
    /// costs and the image costs of a turn starting now. Saved settings are
    /// read again, as a turn reads them, so this can touch the settings
    /// file.
    pub(crate) fn target(&self) -> crate::interchange::ImportTarget {
        let TurnStart {
            policy,
            fixed,
            block_images,
            saved,
            ..
        } = self.next_turn.current();
        // A blocked image costs its placeholder text. Charging it to every
        // image, not once per run of images, can only overestimate.
        let supports_images = saved.map_or(self.supports_images, |model| model.row.images);
        let image_tokens = if block_images || !supports_images {
            compaction::estimate_text(quip_agent::bridge::BLOCKED_IMAGE_TEXT).tokens
        } else {
            self.image_tokens
        };
        crate::interchange::ImportTarget::new(policy, fixed, image_tokens)
    }
}

/// The daemon's display profile: the model a new chat's turn starting now
/// uses, with its ceiling, level and compaction. That is the model the daemon
/// started with, at a managed engine's current ceiling, until another model
/// the engine lists is saved as the default.
pub(crate) struct DaemonDisplay {
    /// The startup values, with automatic compaction as the daemon started.
    profile: DisplayProfile,
    /// The model a chat without a saved model uses, if the daemon has one.
    default_model: Option<ChatModel>,
    /// The level the backend uses without saved levels.
    backend_thinking: Option<ReasoningLevel>,
    next_turn: NextTurnContext,
}

impl DaemonDisplay {
    /// What `GetDisplayProfile` answers: nothing for a daemon without
    /// inference, else the profile with the saved `[context]` and
    /// `[thinking]` settings, read again for each answer as a turn starting
    /// now reads them. A read can take a parse, so it runs on a blocking
    /// thread.
    pub(crate) async fn answer(display: Option<&Arc<Self>>) -> Option<DisplayProfile> {
        let display = display?;
        if display.next_turn.live.is_none() {
            return Some(display.now());
        }
        let worker = Arc::clone(display);
        Some(
            tokio::task::spawn_blocking(move || worker.now())
                .await
                .unwrap_or_else(|_| display.profile.clone()),
        )
    }

    /// Fill missing activity labels from the published generation. This
    /// path must never wake the inventory watcher or prepare a turn.
    pub(crate) fn activity(&self) -> Option<(String, &'static str)> {
        let next = &self.next_turn;
        let hot = match &next.live {
            Some(live) => Some(live.observed()?),
            None => None,
        };
        let saved = hot
            .as_ref()
            .and_then(|hot| hot.default_model.as_deref())
            .and_then(|id| next.listed_default(id));
        let thinking = hot.as_ref().map_or(&next.thinking, |hot| &hot.thinking);
        let (profile, level) = self.defaults(saved, thinking);
        Some((profile.model, level.map_or("off", ReasoningLevel::as_str)))
    }

    fn defaults(
        &self,
        saved: Option<SavedDefault>,
        thinking: &ThinkingPreferences,
    ) -> (DisplayProfile, Option<ReasoningLevel>) {
        let level = saved
            .as_ref()
            .map(|saved| &saved.row)
            .or(self.default_model.as_ref())
            .map_or(self.backend_thinking, |model| {
                default_level(model, thinking, self.backend_thinking)
            });
        // A managed engine's profile follows its current generation.
        let mut profile = self.next_turn.routes.as_ref().map_or_else(
            || self.profile.clone(),
            |routes| routes.capacity().display.clone(),
        );
        // Another model saved as the default is named as a chat on it is,
        // at its own ceiling.
        if let Some(SavedDefault {
            row,
            configured: false,
        }) = saved
        {
            profile.model = row.id;
        }
        (profile, level)
    }

    fn now(&self) -> DisplayProfile {
        let TurnStart {
            policy,
            fixed,
            counted,
            thinking,
            saved,
            ..
        } = self.next_turn.current();
        let (profile, level) = self.defaults(saved, &thinking);
        DisplayProfile {
            context_tokens: policy.context_window,
            thinking: level.map_or("off", ReasoningLevel::as_str).into(),
            automatic_compaction: policy.automatic(),
            context_policy: Some(policy.view_with_fixed(fixed, counted)),
            ..profile
        }
    }
}

/// Per-chat ceilings. Automatic sizing follows the ordinary generation.
/// The last choice can be a separate, explicitly requested 1M profile.
#[derive(Clone)]
pub(crate) struct ContextChoices {
    limit: u64,
    /// A separately measured 1M profile can exceed the normal ceiling.
    normal: u64,
    /// The size used when a chat has no explicit or previously used window.
    automatic: u64,
    choices: Arc<[u64]>,
    reason: Arc<str>,
    hint: &'static str,
    /// The limit is the conservative fallback of an unmeasured host.
    conservative: bool,
    /// The turn policy at the daemon ceiling, with the `[context]` settings.
    policy: CompactionPolicy,
    /// What every persistent chat's requests carry before history.
    fixed: FixedContextCosts,
    /// Whether the backend's tokenizer counted `fixed`'s system prompt.
    counted: bool,
    /// Saved turn costs before choosing one of the managed models.
    by_model: Option<Arc<PromptCounts>>,
}

struct PromptCounts {
    estimate: FixedContextCosts,
    tokens: std::collections::BTreeMap<String, u64>,
}

impl PromptCounts {
    fn costs(&self, model: &str) -> (FixedContextCosts, bool) {
        match self.tokens.get(model) {
            Some(&tokens) => (self.estimate.with_counted_prompt(tokens), true),
            None => (self.estimate, false),
        }
    }
}

/// A saved prompt may change while the parent is waiting for approval.
/// Share the same cost calculation between turn preparation and preflight.
pub(super) struct SavedContexts {
    capacity: ContextCapacity,
    policy: CompactionPolicy,
    base: String,
    tools: Arc<NativeTools>,
    tokens: SystemTokenCache,
    model: Option<String>,
    cached: std::sync::Mutex<Option<((u64, u64), ContextChoices)>>,
}

impl SavedContexts {
    pub(super) fn new(config: &ExecutionConfig, tools: Arc<NativeTools>) -> Self {
        Self {
            capacity: config.capacity.clone(),
            policy: config.policy,
            base: config.base_system_prompt.clone(),
            tools,
            tokens: config.system_tokens.clone(),
            model: config.chat_models.first().map(|model| model.id.clone()),
            cached: Default::default(),
        }
    }

    pub(super) fn for_spawn(&self, hot: &crate::settings::HotSettings) -> ContextChoices {
        self.choices(
            hot.generation,
            &hot.custom_system_prompt,
            self.policy.with_overrides(hot.context.into()),
        )
    }

    fn choices(&self, generation: u64, custom: &str, policy: CompactionPolicy) -> ContextChoices {
        let key = (generation, self.tokens.revision());
        let mut cached = self
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((built, choices)) = &*cached
            && *built == key
        {
            return choices.clone();
        }
        let counts = self.model.as_deref().map(|model| (&self.tokens, model));
        let choices = ContextChoices::with_prompt(
            &self.capacity,
            policy,
            &self.base,
            &self.tools,
            custom,
            counts,
        );
        *cached = Some((key, choices.clone()));
        choices
    }
}

impl ContextChoices {
    /// The choices for turns that use `policy`, the daemon's policy with
    /// the turn's `[context]` settings, and `custom_system_prompt`. For an
    /// endpoint Quip does not manage, `policy` is already at the ceiling of
    /// `config`'s capacity; a managed engine's is the backend's maximum,
    /// which [`Self::refit`] lowers to each generation's ceiling.
    #[cfg(test)]
    fn new(
        config: &ExecutionConfig,
        tools: &NativeTools,
        custom_system_prompt: &str,
        policy: CompactionPolicy,
    ) -> Self {
        Self::with_prompt(
            &config.capacity,
            policy,
            &config.base_system_prompt,
            tools,
            custom_system_prompt,
            config.default_counts(),
        )
    }

    fn with_prompt(
        capacity: &ContextCapacity,
        policy: CompactionPolicy,
        base: &str,
        tools: &NativeTools,
        custom: &str,
        counts: Option<(&SystemTokenCache, &str)>,
    ) -> Self {
        let (estimate, _) = fixed_context_costs(base, tools, custom, None);
        let Some((cache, primary)) = counts else {
            return Self::with_cost(capacity, policy, estimate, false);
        };
        let tokens = cache.configured_counts(ConfiguredPrompt::new(base, custom));
        if tokens.is_empty() {
            return Self::with_cost(capacity, policy, estimate, false);
        }
        // A count from the primary model cannot replace the estimate
        // for an uncounted alias, even if both share one worker.
        let by_model = PromptCounts { estimate, tokens };
        let (fixed, counted) = by_model.costs(primary);
        let mut turn = Self::with_cost(capacity, policy, fixed, counted);
        turn.by_model = Some(Arc::new(by_model));
        turn
    }

    /// Per-model choices under the capacity resolved at launch.
    fn for_capacity(
        config: &ExecutionConfig,
        capacity: &crate::capacity::ContextCapacity,
        tools: &NativeTools,
        custom_system_prompt: &str,
        policy: CompactionPolicy,
    ) -> Self {
        let (fixed, counted) = config.fixed_context_costs(tools, custom_system_prompt);
        Self::with_cost(capacity, policy, fixed, counted)
    }

    fn with_cost(
        capacity: &crate::capacity::ContextCapacity,
        policy: CompactionPolicy,
        fixed: FixedContextCosts,
        counted: bool,
    ) -> Self {
        Self {
            limit: policy.context_window,
            normal: policy.context_window,
            automatic: policy.context_window,
            choices: context_choices(policy, fixed).into(),
            reason: capacity.reason().into(),
            hint: capacity.raise_hint(),
            conservative: capacity.conservative(),
            policy,
            fixed,
            counted,
            by_model: None,
        }
    }

    /// Price one chat against the worker's usable pool, even while other
    /// chats are sharing it. A configured ceiling still bounds the pool.
    fn offer_shared(&mut self, capacity: &ContextCapacity, policy: CompactionPolicy, usable: u64) {
        if !capacity.can_grow_shared() {
            return;
        }
        let maximum = Self::window_bound(capacity, policy, usable);
        if maximum >= FULL_CONTEXT_TOKENS || !self.offer_window(policy, maximum) {
            return;
        }
        self.reason = format!(
            "Auto uses {} tokens. The shared cache fits one chat of up to {} tokens. Larger windows may wait for other chats.",
            crate::capacity::grouped(self.automatic), crate::capacity::grouped(maximum)
        ).into();
    }

    /// A larger ordinary window is available only if the launch staged it.
    /// Keep the probe result or fallback as a selectable Auto tick.
    fn offer_staged(&mut self, capacity: &ContextCapacity, policy: CompactionPolicy, staged: u64) {
        let maximum = Self::window_bound(capacity, policy, staged);
        if !self.offer_window(policy, maximum) {
            return;
        }
        self.reason = format!(
            "Auto uses {} tokens ({}). Estimated memory allows up to {} tokens.",
            crate::capacity::grouped(self.automatic),
            capacity.cause(),
            crate::capacity::grouped(maximum),
        )
        .into();
    }

    fn window_bound(capacity: &ContextCapacity, policy: CompactionPolicy, window: u64) -> u64 {
        window
            .min(capacity.configured)
            .min(capacity.model_limit.unwrap_or(u64::MAX))
            .min(policy.context_window)
    }

    fn offer_window(&mut self, policy: CompactionPolicy, maximum: u64) -> bool {
        if maximum <= self.normal {
            return false;
        }
        let Ok(policy) = policy.with_ceiling(Some(maximum)) else {
            return false;
        };
        if !policy.holds_fixed_costs(self.fixed) {
            return false;
        }
        self.limit = maximum;
        self.normal = maximum;
        // The fallback notice and advice for raising Auto would now
        // describe the largest manual window as the compaction trigger.
        self.conservative = false;
        self.hint = "";
        self.policy = policy;
        self.choices = self.ticks(policy, self.fixed).into();
        true
    }

    /// A cap follows the configured model's current generation. It can
    /// fall between the usual slider ticks, so rebuild the output budget too.
    pub(crate) fn with_engine_limits(&self, cap: Option<u64>, backend: Option<u64>) -> Self {
        let Some(cap) = cap.filter(|&tokens| tokens < self.normal) else {
            return self.clone();
        };
        let mut capped = self.clone();
        capped.limit = cap;
        if backend == Some(cap) {
            capped.reason =
                "The model reported a smaller context limit during token counting.".into();
            capped.hint = "The context is limited by the running model.";
        } else {
            capped.reason =
                "Repeated capacity errors temporarily lowered this model's limit.".into();
            capped.hint = "The context is limited by recent memory use.";
        }
        capped.refit(self)
    }

    /// Recheck the current prompt, tool costs and health before advertising
    /// a full window, whether it is served directly or by a temporary engine.
    fn for_managed_model(&self, routes: &EngineRoutes, model: &str) -> Self {
        let mut choices = routes.choices_of(model).refit_for_model(self, model);
        if self.policy.context_window < FULL_CONTEXT_TOKENS {
            return choices;
        }
        if !self.policy.holds_fixed_costs(choices.fixed) {
            // The ordinary maximum is normally an unconditional tick.
            // No smaller size fits when even the full window is too small.
            if choices.limit == FULL_CONTEXT_TOKENS {
                choices.choices = Arc::default();
            }
        } else if choices.limit < FULL_CONTEXT_TOKENS && routes.offers_full_window(model) {
            let mut offered = choices.choices.to_vec();
            offered.push(FULL_CONTEXT_TOKENS);
            choices.choices = offered.into();
            choices.limit = FULL_CONTEXT_TOKENS;
            choices.policy = self.policy;
            choices.hint = "";
            choices.reason = format!(
                "{} A 1M request reloads the engine and queues other chats.",
                choices.reason
            )
            .into();
        }
        choices
    }

    /// Both model listings use the live limit, including a health cap or
    /// separate trial, and the matching reply budget.
    fn apply_limits(&self, row: &mut ChatModel, routes: &EngineRoutes) {
        if let Some(local) = &mut row.local {
            local.pool = routes.pool_status(&row.id);
        }
        self.apply_window(row);
    }

    fn apply_window(&self, row: &mut ChatModel) {
        row.context_tokens = self.limit;
        row.output_tokens = u32::try_from(self.policy.output_tokens).unwrap_or(u32::MAX);
        row.context = self.model_context();
    }

    pub(super) fn endpoint_grants(&self) -> quip_store::ContextGrantTable {
        self.child_grants(None, self.effective(None), false)
    }

    pub(crate) fn child_grants(
        &self,
        cap: Option<u64>,
        model_limit: u64,
        fallback: bool,
    ) -> quip_store::ContextGrantTable {
        let full = self.dispatch_limit(cap).min(model_limit);
        // The picker keeps Auto selectable even when a larger prompt
        // outgrows it. Every grant must actually fit the child's prompt.
        let mut offered = self
            .choices
            .iter()
            .copied()
            .filter(|tokens| *tokens < full && self.holds_fixed(*tokens))
            .collect::<Vec<_>>();
        // A health cap can be between two offered choices. Recheck
        // the fixed prompt and tool costs before offering that ceiling.
        if self.holds_fixed(full) {
            offered.push(full);
        } else {
            offered.clear();
        }
        quip_store::ContextGrantTable::Ready {
            fallback,
            minimum: offered.first().copied().unwrap_or_default(),
            default: self.automatic.min(full),
            full,
            offered,
            model_limit,
        }
    }

    /// The choices as a model row carries them, when there are any.
    fn model_context(&self) -> Option<ModelContext> {
        (!self.choices.is_empty()).then(|| ModelContext {
            choices: self.choices.to_vec(),
            default: self.automatic,
            reason: self.reason.to_string(),
        })
    }

    /// A generation's ceilings, `self`, for the turn policy and fixed costs
    /// of `fitted`, which can come from later settings and a later custom
    /// prompt than the ones these were built with. The turn policy is
    /// lowered to the generation's ceiling; the reason, hint and fallback
    /// flag stay the generation's.
    fn refit(&self, fitted: &Self) -> Self {
        self.refit_cost(fitted.policy, fitted.fixed, fitted.counted)
    }

    pub(crate) fn refit_for_model(&self, turn: &Self, model: &str) -> Self {
        let Some(counts) = &turn.by_model else {
            return self.refit(turn);
        };
        let (fixed, counted) = counts.costs(model);
        self.refit_cost(turn.policy, fixed, counted)
    }

    fn refit_cost(
        &self,
        policy: CompactionPolicy,
        fixed: FixedContextCosts,
        counted: bool,
    ) -> Self {
        let policy = policy.with_ceiling(Some(self.limit)).unwrap_or(policy);
        Self {
            limit: policy.context_window,
            normal: policy.context_window,
            automatic: self.automatic.min(policy.context_window),
            choices: self.ticks(policy, fixed).into(),
            policy,
            fixed,
            counted,
            by_model: None,
            ..self.clone()
        }
    }

    fn ticks(&self, policy: CompactionPolicy, fixed: FixedContextCosts) -> Vec<u64> {
        let automatic = self.automatic.min(policy.context_window);
        let mut offered = context_choices(policy, fixed);
        // Keep Auto selectable just like the ordinary ceiling on an
        // unshared worker, even if a new prompt outgrows that window.
        if let Err(at) = offered.binary_search(&automatic) {
            offered.insert(at, automatic);
        }
        offered
    }

    /// The compaction budgets a turn gets at `ceiling`, fitted to the costs
    /// every persistent chat carries as a request fits them.
    fn view(&self, ceiling: u64) -> Option<ContextPolicyView> {
        let policy = self.policy.with_ceiling(Some(ceiling)).ok()?;
        Some(policy.view_with_fixed(self.fixed, self.counted))
    }

    fn holds_fixed(&self, tokens: u64) -> bool {
        self.policy
            .with_ceiling(Some(tokens))
            .is_ok_and(|policy| policy.holds_fixed_costs(self.fixed))
    }

    /// A previous automatic size is a floor, never a ceiling on growth.
    fn target(
        &self,
        model: &str,
        preferences: &ChatModelPreferences,
        observed: Option<&(String, u64)>,
    ) -> Option<u64> {
        preferences.context_tokens.or_else(|| {
            observed
                .filter(|(id, tokens)| id == model && *tokens > self.automatic)
                .map(|(_, tokens)| *tokens)
        })
    }

    /// Display the currently available size. The managed router checks
    /// the actual assignment against the original target before dispatch.
    pub(crate) fn effective(&self, requested: Option<u64>) -> u64 {
        match requested {
            Some(FULL_CONTEXT_TOKENS) => self.limit.min(FULL_CONTEXT_TOKENS),
            Some(tokens) => tokens.min(self.normal),
            None => self.automatic,
        }
    }

    pub(crate) fn dispatch_limit(&self, cap: Option<u64>) -> u64 {
        cap.map_or(self.normal, |cap| self.normal.min(cap))
    }
}

/// One engine generation's context capacity as chats see it: the limits the
/// launch resolved, the per-chat ceilings `/model` offers, and the display
/// profile. A managed engine builds one at every launch; an endpoint Quip
/// does not manage has one for the daemon's lifetime.
pub(crate) struct GenerationCapacity {
    pub(crate) full_window: bool,
    pub(crate) capacity: crate::capacity::ContextCapacity,
    pub(crate) choices: ContextChoices,
    pub(crate) display: DisplayProfile,
    /// The chat models with this generation's limits.
    pub(crate) models: Arc<[ChatModel]>,
    /// The capacity and ceilings of each other model the generation serves
    /// beside the configured one, by id.
    others: Vec<ServedModel>,
}

struct ServedModel {
    id: String,
    capacity: ContextCapacity,
    choices: ContextChoices,
    health: Arc<HealthMonitor>,
}

impl GenerationCapacity {
    /// The capacity of `config`, whose `capacity` and `other_capacity` the
    /// launch resolved.
    pub(crate) fn new(config: &ExecutionConfig) -> Self {
        Self::with_health(config, None)
    }

    /// Only a production launch may update the served models' saved health.
    pub(crate) fn with_health(config: &ExecutionConfig, primary: Option<&HealthMonitor>) -> Self {
        let tools = NativeTools::new();
        let choices = |id: &str, capacity: &crate::capacity::ContextCapacity| {
            let ordinary = ordinary_limit(capacity);
            let mut choices = ContextChoices::for_capacity(
                config,
                capacity,
                &tools,
                &config.custom_system_prompt,
                config
                    .policy
                    .with_ceiling(Some(ordinary))
                    .unwrap_or(config.policy),
            );
            if ordinary < capacity.limit {
                choices.reason = format!(
                    "The backend is set to 1M. The ordinary chat limit is {} tokens.",
                    crate::capacity::grouped(ordinary)
                )
                .into();
                choices.hint = "Run quip probe --full-context to check a separate 1M window.";
            }
            if let Some(&window) = config.staged_windows.get(id) {
                choices.offer_staged(capacity, config.policy, window);
            }
            choices
        };
        let primary_id = config
            .chat_models
            .first()
            .map_or("", |model| model.id.as_str());
        let mut configured = choices(primary_id, &config.capacity);
        if let Some(inference) = &config.managed_inference
            && let Some(model) = config.chat_models.first()
            && let Some(usable) = inference.shared_window(&model.id)
        {
            configured.offer_shared(&config.capacity, config.policy, usable);
        }
        // Describe what this launch measured. Runtime pressure is a
        // separate, temporary reduction shown by the live pool status.
        if let Some(inference) = &config.managed_inference
            && let Some(model) = config.chat_models.first()
            && let Some(rows) = inference.checked_rows(&model.id)
            && rows.window == configured.normal
        {
            configured.reason = format!(
                "{}. This Mac was checked for {} simultaneous requests.",
                configured.reason.trim_end_matches('.'),
                rows.count
            )
            .into();
        }
        let others: Vec<_> = config
            .other_capacity
            .iter()
            .map(|(model, capacity)| ServedModel {
                id: model.clone(),
                capacity: capacity.clone(),
                choices: choices(model, capacity),
                health: config.worker_health.get(model).cloned().unwrap_or_else(|| {
                    Arc::new(HealthMonitor::for_other(
                        primary,
                        config.launched.as_ref(),
                        model,
                        capacity,
                    ))
                }),
            })
            .collect();
        Self {
            full_window: config.full_window,
            capacity: config.capacity.clone(),
            models: config.models_at_capacity(&configured, &others),
            choices: configured,
            display: config.display_profile(),
            others,
        }
    }

    /// An explicit ceiling is not evidence that a resident or fully
    /// GPU-backed worker can allocate it. A separate trial may need SSD
    /// backing or CPU placement even at the same nominal ceiling.
    pub(crate) fn requires_full_window_swap(&self, model: &str) -> bool {
        self.of(model).1.normal < FULL_CONTEXT_TOKENS
    }

    /// Whether the generation serves `model`.
    pub(crate) fn serves(&self, model: &str) -> bool {
        self.models.iter().any(|row| row.id == model)
    }

    /// Whether `model` is the generation's configured model, or one it does
    /// not serve, rather than another model it serves beside that one.
    pub(crate) fn is_configured(&self, model: &str) -> bool {
        self.other_health(model).is_none()
    }

    pub(crate) fn other_health(&self, model: &str) -> Option<&Arc<HealthMonitor>> {
        self.others
            .iter()
            .find(|other| other.id == model)
            .map(|other| &other.health)
    }

    /// The capacity and per-chat ceilings of `model`: its own when the
    /// generation serves it beside the configured model, else the
    /// configured model's.
    pub(crate) fn of(&self, model: &str) -> (&crate::capacity::ContextCapacity, &ContextChoices) {
        self.others
            .iter()
            .find(|other| other.id == model)
            .map_or((&self.capacity, &self.choices), |other| {
                (&other.capacity, &other.choices)
            })
    }
}

/// Powers of two from the smallest usable ceiling below `policy`'s window,
/// then the window. A ceiling is usable when `policy`, lowered to it with its
/// `[context]` settings, [holds](CompactionPolicy::holds_fixed_costs) the
/// fixed system prompt and tool schemas with room for a summary below its
/// compaction trigger: a turn accepts exactly these ceilings, and a chat at
/// one can compact.
pub(crate) fn context_choices(policy: CompactionPolicy, fixed: FixedContextCosts) -> Vec<u64> {
    let limit = policy.context_window;
    let mut choices: Vec<u64> =
        std::iter::successors(Some(MINIMUM_CONTEXT_CHOICE), |tokens| tokens.checked_mul(2))
            .take_while(|tokens| *tokens < limit)
            .filter(|tokens| {
                policy
                    .with_ceiling(Some(*tokens))
                    .is_ok_and(|policy| policy.holds_fixed_costs(fixed))
            })
            .collect();
    choices.push(limit);
    choices
}

/// The saved level that applies to `model`, as one is picked on a model
/// switch: its `[thinking.models]` entry when that names one of the seven thinking levels,
/// else `[thinking].default`, clamped to the levels the model offers. A
/// value that is not one of those levels, such as an external provider's
/// effort, is ignored here. `None` when neither is saved or the model offers
/// no levels.
fn saved_level(model: &ChatModel, thinking: &ThinkingPreferences) -> Option<ReasoningLevel> {
    thinking
        .models
        .get(&model.id)
        .and_then(|value| ThinkingLevel::parse(value))
        .or(thinking.default)
        .and_then(|level| level.clamp(&model.thinking_levels))
}

/// The level a chat without its own level gets on `model`: the saved level
/// for that model or the saved default, else `backend`, the backend's
/// default, clamped to the model's levels; else the
/// model's first level. `None` for a model without levels.
fn default_level(
    model: &ChatModel,
    thinking: &ThinkingPreferences,
    backend: Option<ReasoningLevel>,
) -> Option<ReasoningLevel> {
    let levels = &model.thinking_levels;
    saved_level(model, thinking)
        .or_else(|| backend.and_then(|level| ThinkingLevel::from(level).clamp(levels)))
        .or_else(|| levels.first().copied())
}

/// A newly discovered local model can replace a missing saved choice only
/// on the next turn. An explicit model switch still applies immediately.
/// Routing and removal consult the same snapshot between tool calls.
pub(super) struct TurnModels {
    initial: Arc<[ChatModel]>,
    fallback: Option<String>,
    switched: std::sync::OnceLock<quip_types::Revision>,
}

impl TurnModels {
    fn saved_available(&self, model: &str, revision: quip_types::Revision) -> bool {
        self.switched.get().is_some_and(|first| revision >= *first)
            || self.initial.iter().any(|row| row.id == model)
            || model.starts_with(CLAUDE_PREFIX)
            || model.starts_with(CODEX_PREFIX)
    }

    fn protected<'a>(&'a self, preferences: &'a ChatModelPreferences) -> Option<&'a str> {
        preferences
            .model
            .as_deref()
            .filter(|id| self.saved_available(id, preferences.revision))
            .or(self.fallback.as_deref())
    }
}

#[derive(Clone)]
pub(super) struct ChatInference {
    journal: JournalHandle,
    models: Arc<[ChatModel]>,
    /// The level the backend uses without saved levels.
    default_reasoning: Option<ReasoningLevel>,
    /// The saved levels of the turn this serves, or read now for a chat
    /// model request.
    thinking: Arc<ThinkingPreferences>,
    /// The daemon's ceilings for an endpoint Quip does not manage, fitted
    /// to the turn's `[context]` settings and custom prompt. A managed
    /// engine's come from its current generation, refitted to the same
    /// settings and prompt by [`Self::context`].
    context: ContextChoices,
    /// Only present when a launch prompt changes this root's fixed costs.
    /// Children start from the saved prompt and the same turn policy.
    saved_context: Option<Arc<ContextChoices>>,
    provider: OpenAiProvider,
    admission: Arc<Semaphore>,
    managed: Option<Arc<EngineRoutes>>,
    external: Option<ExternalChat>,
    /// The saved default model of the turn this serves, when the daemon
    /// reads it at each turn; a chat without a model of its own uses it
    /// once the engine serves it.
    default_model: Option<String>,
    turn_models: Option<Arc<TurnModels>>,
}

/// Where a chat reads `[providers]`: the daemon's live settings, read again
/// at every model request, or the fixed values of a daemon without them.
#[derive(Clone)]
pub(super) enum ProvidersSource {
    Live(Arc<crate::settings::LiveSettings>),
    Fixed(Arc<ProvidersSettings>),
}

/// A chat's view of the external providers: its snapshot and directory, and
/// where it reads `[providers]`. Every model request resolves with the
/// settings saved by then, so turning a provider off stops a running turn
/// at its next request (EP §12).
#[derive(Clone)]
pub(super) struct ExternalChat {
    pub(super) providers: Arc<ExternalProviders>,
    pub(super) environment: ChatEnvironment,
    pub(super) settings: ProvidersSource,
}

impl ExternalChat {
    /// The `[providers]` settings in force now and their generation.
    fn settings(&self) -> (Arc<ProvidersSettings>, u64) {
        match &self.settings {
            ProvidersSource::Live(live) => {
                let hot = live.current();
                (Arc::new(hot.providers.clone()), hot.generation)
            }
            ProvidersSource::Fixed(settings) => (Arc::clone(settings), 0),
        }
    }

    fn claude(&self) -> Arc<ClaudeResolution> {
        let (settings, generation) = self.settings();
        self.providers
            .claude(&self.environment, &settings, generation)
    }

    fn codex(&self) -> Arc<CodexResolution> {
        let (settings, generation) = self.settings();
        self.providers
            .codex(&self.environment, &settings, generation)
    }

    /// Before a request for one of the chat's Claude models, waits for
    /// Claude Code's answer about its login when a listing went on without
    /// it.
    fn prepare_claude(&self) {
        let (settings, generation) = self.settings();
        self.providers
            .prepare_claude(&self.environment, &settings, generation);
    }

    /// Reads what the chat's resolutions wait on before a request for one
    /// of its Codex models: the Codex login through the Codex pipe (CP
    /// §3.1).
    async fn prepare(&self) {
        let (settings, generation) = self.settings();
        self.providers
            .prepare_codex(&self.environment, &settings, generation)
            .await;
    }

    /// Every credential value the chat's Claude Code and Codex
    /// configurations hold.
    fn credentials(&self) -> Arc<quip_agent::secrets::Credentials> {
        let mut credentials = (*self.claude().credentials()).clone();
        credentials.extend(&self.codex().credentials());
        Arc::new(credentials)
    }
}

/// The redactor for a chat's tool and `!` results: its snapshot's secrets
/// and every credential its Claude Code and Codex configurations hold,
/// whether or not the provider is enabled or the credential is sent (EP
/// §10.3). It asks the chat's resolutions again at each redaction, so a
/// credential a configuration gains during a run is redacted too.
pub(super) fn secret_redactor(
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
    external: Option<&ExternalChat>,
) -> SecretRedactor {
    let pairs = environment
        .iter()
        .filter_map(|(name, value)| Some((name.to_str()?, value.to_str()?)));
    let Some(external) = external else {
        return SecretRedactor::new(pairs, &quip_agent::secrets::Credentials::default());
    };
    let redactor = SecretRedactor::new(pairs, &external.credentials());
    let external = external.clone();
    redactor.with_source(Arc::new(move || Some(external.credentials())))
}

/// One external model a chat can select.
#[derive(Clone, Copy)]
enum ExternalModel<'a> {
    Claude(&'a ClaudeModel),
    Codex(&'a CodexModel),
}

impl ExternalModel<'_> {
    fn row(&self) -> &ChatModel {
        match self {
            Self::Claude(model) => &model.row,
            Self::Codex(model) => &model.row,
        }
    }

    /// The chat's ceiling on this model (EP §6.4).
    fn ceiling(&self, preferences: &ChatModelPreferences) -> u64 {
        match self {
            Self::Claude(model) => model.ceiling(preferences),
            Self::Codex(model) => model.ceiling(preferences),
        }
    }

    /// The policy at `ceiling` under the `[context]` settings in
    /// `overrides`, as the model's route builds it.
    fn policy(&self, ceiling: u64, overrides: ContextOverrides) -> Option<CompactionPolicy> {
        match self {
            Self::Claude(model) => model.policy(ceiling),
            Self::Codex(model) => model.policy(ceiling),
        }
        .map(|policy| policy.with_overrides(overrides))
    }

    /// The effort the chat shows for this model.
    fn effort(&self, preferences: &ChatModelPreferences) -> Option<String> {
        match self {
            Self::Claude(model) => model.effort(preferences),
            Self::Codex(model) => model.effort(preferences),
        }
        .or_else(|| self.row().external.as_ref()?.default_effort.clone())
    }
}

/// The costs of a memory review checkpoint, without acquiring an inference route.
pub(super) enum ReviewContext {
    Checking,
    Unavailable,
    Ready {
        policy: CompactionPolicy,
        estimator: Box<dyn ContextEstimator>,
        images: Option<ImageTokenProfile>,
    },
}

/// The models one chat can select now: the daemon's, then the Claude and
/// Codex models its configurations list.
struct ChatView {
    models: Vec<ChatModel>,
    /// The ids of the daemon's rows among `models`: a row with one of them
    /// routes locally, even when a provider lists the same id.
    local: Vec<String>,
    claude: Option<Arc<ClaudeResolution>>,
    codex: Option<Arc<CodexResolution>>,
}

impl ChatView {
    fn is_local(&self, id: &str) -> bool {
        self.local.iter().any(|local| local == id)
    }

    fn claude_model(&self, id: &str) -> Option<&ClaudeModel> {
        if self.is_local(id) {
            return None;
        }
        self.claude.as_deref()?.model(id)
    }

    fn codex_model(&self, id: &str) -> Option<&CodexModel> {
        if self.is_local(id) {
            return None;
        }
        self.codex.as_deref()?.model(id)
    }

    fn external(&self, id: &str) -> Option<ExternalModel<'_>> {
        self.claude_model(id)
            .map(ExternalModel::Claude)
            .or_else(|| self.codex_model(id).map(ExternalModel::Codex))
    }

    fn contains(&self, id: &str) -> bool {
        self.models.iter().any(|model| model.id == id)
    }

    /// Why the chat's saved model cannot route: a Claude or Codex model
    /// this chat's configuration does not serve. Never a fallback to
    /// another model.
    fn unavailable(&self, preferences: &ChatModelPreferences) -> Option<String> {
        let id = preferences.model.as_deref()?;
        if self.contains(id) {
            return None;
        }
        let no_environment = |provider: &str, tool: &str| {
            format!(
                "provider_unavailable: {provider}.no_environment. The chat has no captured \
                 environment to resolve {tool}'s configuration from."
            )
        };
        if id.starts_with(CLAUDE_PREFIX) {
            return match &self.claude {
                Some(claude) => claude.unavailable(id),
                None => Some(no_environment("claude", "Claude Code")),
            };
        }
        if id.starts_with(CODEX_PREFIX) {
            return match &self.codex {
                Some(codex) => codex.unavailable(id),
                None => Some(no_environment("codex", "Codex")),
            };
        }
        None
    }
}

pub(super) const CONTEXT_CHANGED: &str =
    "Context capacity changed during assignment. Resume to retry the original window.";
pub(super) const NO_SMALLER_WINDOW: &str = "No smaller window can fit this chat's instructions and tools. Restore capacity before resuming.";

impl ChatInference {
    /// The ceilings of `model` in the current engine generation, which stay
    /// those of the last generation while the engine is stopped. A model the
    /// generation does not serve beside the configured one, and every model
    /// of an endpoint Quip does not manage, gets the configured model's.
    fn context_of(&self, model: &str) -> ContextChoices {
        self.managed.as_ref().map_or_else(
            || self.context.clone(),
            |routes| self.context.for_managed_model(routes, model),
        )
    }

    fn context_reduction(&self, model: &str, revision: u64, requested: u64) -> Routing {
        let context = self.context_of(model);
        if context.normal >= requested || context.choices.contains(&requested) {
            return Routing::Blocked(CONTEXT_CHANGED.into());
        }
        let Some(suggested) = context.choices.iter().copied().rev().find(|&tokens| {
            tokens < requested && tokens <= context.normal && context.holds_fixed(tokens)
        }) else {
            return Routing::Blocked(NO_SMALLER_WINDOW.into());
        };
        Routing::Blocked(
            quip_types::ContextReduction {
                model: model.into(),
                revision,
                requested,
                suggested,
            }
            .reason(),
        )
    }

    pub(super) fn with_external(mut self, external: Option<ExternalChat>) -> Self {
        self.external = external;
        self
    }

    /// Reads what the chat's Codex resolution waits on before a request
    /// for one of its Codex models: the login, through the user's Codex
    /// daemon. Listing models and routing any other model never connect
    /// to the daemon.
    async fn prepare(&self) {
        if let Some(external) = &self.external {
            external.prepare().await;
        }
    }

    /// Bind the fallback once for a running turn. A download can finish
    /// between tool calls. Discovery may wake the router but must not
    /// change the running turn's default or its protection from removal.
    pub(super) fn bind_turn_models(&mut self) -> Option<Arc<TurnModels>> {
        if let Some(routes) = &self.managed {
            let local = routes.local_models();
            if !local
                .iter()
                .any(|row| Some(&row.id) == self.default_model.as_ref())
            {
                if let Some(wanted) = &self.default_model {
                    routes.note_default(wanted);
                }
                self.default_model = local.first().map(|row| row.id.clone());
            }
            self.turn_models = Some(Arc::new(TurnModels {
                initial: local,
                fallback: self.default_model.clone(),
                switched: Default::default(),
            }));
        }
        self.turn_models.clone()
    }

    fn view(&self) -> ChatView {
        let claude = self.external.as_ref().map(ExternalChat::claude);
        let codex = self.external.as_ref().map(ExternalChat::codex);
        let claude_enabled = claude
            .as_deref()
            .is_some_and(|claude| !claude.is_disabled());
        let codex_enabled = codex.as_deref().is_some_and(|codex| !codex.is_disabled());
        // `claude/` and `codex/` are reserved while their provider is
        // enabled (EP §6.1). Local rows carry the daemon's choices for
        // their model as their own context, so a panel that highlights one
        // while another model is current shows them.
        // A managed engine's models carry its current generation's limits,
        // and the one it has loaded says so.
        let local_models = self
            .managed
            .as_ref()
            .map_or_else(|| self.models.clone(), |routes| routes.local_models());
        let resident = self.managed.as_ref().and_then(|routes| routes.resident());
        // A reserved prefix never hides every local model, and a kept local
        // row hides a provider row with its id; the CLI's model flags apply
        // the same rules (`rows`).
        let enabled = EnabledProviders {
            claude: claude_enabled,
            codex: codex_enabled,
        };
        let kept: Vec<ChatModel> = enabled
            .listed_local(&local_models)
            .map(|model| {
                let mut row = model.clone();
                if let Some(local) = &mut row.local {
                    local.resident = resident.as_deref() == Some(model.id.as_str());
                    local.load = self
                        .managed
                        .as_ref()
                        .map(|routes| routes.model_load(&model.id));
                }
                if let Some(routes) = &self.managed {
                    let choices = self.context_of(&model.id);
                    choices.apply_limits(&mut row, routes);
                } else if row.context.is_none() {
                    row.context = self.context_of(&model.id).model_context();
                }
                row
            })
            .collect();
        let local: Vec<String> = kept.iter().map(|model| model.id.clone()).collect();
        let claude_rows = claude.as_deref().map_or(&[][..], ClaudeResolution::models);
        let codex_rows = codex.as_deref().map_or(&[][..], CodexResolution::models);
        let models = with_provider_rows(
            kept,
            claude_rows
                .iter()
                .map(|model| model.row.clone())
                .chain(codex_rows.iter().map(|model| model.row.clone())),
        );
        ChatView {
            models,
            local,
            claude,
            codex,
        }
    }

    /// The chat's model and level. The chat's own level comes first, then
    /// the saved levels and the backend's default, each clamped to the
    /// levels the model offers, as an applied level is clamped.
    fn selection<'a>(
        &self,
        view: &'a ChatView,
        preferences: &ChatModelPreferences,
    ) -> (&'a ChatModel, Option<ReasoningLevel>) {
        // Without a saved choice the chat gets a local model: a Claude or
        // Codex model is only ever one the user picked, even when every
        // local row is hidden behind a reserved prefix.
        // The saved default model, when it is one of the daemon's own, comes
        // before the first of them.
        let local = |id: &str| {
            let found = view
                .models
                .iter()
                .find(|model| model.id == id && view.is_local(&model.id));
            // One installed since the engine last read its models is read.
            if found.is_none()
                && let Some(routes) = &self.managed
            {
                routes.note_default(id);
            }
            found
        };
        let model = preferences
            .model
            .as_ref()
            .filter(|id| {
                self.turn_models
                    .as_ref()
                    .is_none_or(|turn| turn.saved_available(id, preferences.revision))
            })
            .and_then(|id| view.models.iter().find(|model| model.id == *id))
            .or_else(|| self.default_model.as_deref().and_then(local))
            .or_else(|| view.models.iter().find(|model| view.is_local(&model.id)))
            .unwrap_or(&view.models[0]);
        (model, self.level_on(model, preferences.thinking))
    }

    /// The level a chat whose own level is `own` gets on `model`.
    fn level_on(&self, model: &ChatModel, own: Option<ReasoningLevel>) -> Option<ReasoningLevel> {
        own.and_then(|level| ThinkingLevel::from(level).clamp(&model.thinking_levels))
            .or_else(|| self.default_level(model))
    }

    /// The level `model` gets without the chat's own level.
    fn default_level(&self, model: &ChatModel) -> Option<ReasoningLevel> {
        default_level(model, &self.thinking, self.default_reasoning)
    }

    /// The chat's own level after a switch to `model` that sets none, as
    /// the upstream `_getThinkingLevelForModelSwitch` and `setThinkingLevel` give
    /// it. A level saved for `model`, or a saved default, replaces `own`:
    /// the chat then has none and follows the saved levels, so a later save
    /// reaches it, where upstream writes the level. Otherwise `own` is kept,
    /// clamped to the model's levels and stored clamped, so
    /// the next switch starts from the clamped level; a model without levels
    /// leaves `off`. A chat without its own level keeps following the saved
    /// levels and the backend's default. A Claude or Codex model takes an
    /// effort instead of a level, so a switch to one keeps `own` as it is
    /// for a later switch back.
    fn level_after_switch(
        &self,
        view: &ChatView,
        own: Option<ReasoningLevel>,
        model: &ChatModel,
    ) -> Option<ReasoningLevel> {
        if view.external(&model.id).is_some() {
            return own;
        }
        if saved_level(model, &self.thinking).is_some() {
            return None;
        }
        own.map(|level| {
            ThinkingLevel::from(level)
                .clamp(&model.thinking_levels)
                .unwrap_or(ReasoningLevel::Off)
        })
    }

    /// Apply the model's saved effort only when the chat has no supported
    /// effort of its own. Preview and dispatch use the same rule (EP §6.3).
    fn saved_effort_for(&self, model: &ChatModel, own: Option<&str>) -> Option<&String> {
        let external = model.external.as_ref()?;
        if own.is_some_and(|effort| external.offers_effort(effort)) {
            return None;
        }
        self.thinking
            .models
            .get(&model.id)
            .filter(|saved| external.offers_effort(saved))
    }

    fn with_saved_effort(
        &self,
        model: &ChatModel,
        mut preferences: ChatModelPreferences,
    ) -> ChatModelPreferences {
        if let Some(saved) = self.saved_effort_for(model, preferences.effort.as_deref()) {
            preferences.effort = Some(saved.clone());
        }
        preferences
    }

    /// The global default as the thinking selector marks it: the saved default as saved, else
    /// the backend's.
    fn thinking_default(&self) -> Option<String> {
        self.thinking
            .default
            .map(ThinkingLevel::as_str)
            .or_else(|| self.default_reasoning.map(ReasoningLevel::as_str))
            .map(str::to_owned)
    }

    #[cfg(test)]
    fn state(&self, session_id: SessionId, preferences: ChatModelPreferences) -> ChatModelState {
        self.state_with_window(session_id, preferences, None)
    }

    fn state_with_window(
        &self,
        session_id: SessionId,
        preferences: ChatModelPreferences,
        observed: Option<&(String, u64)>,
    ) -> ChatModelState {
        // A model change can publish a replacement during selection. Only
        // describe the plan if the same worker still accepts requests.
        let worker = self
            .managed
            .as_ref()
            .and_then(|routes| routes.child_load_snapshot());
        let view = self.view();
        let (model, reasoning) = self.selection(&view, &preferences);
        let default_thinking = self.default_level(model);
        // What a switch without a level gives, so a client can preview it.
        let switch_thinking = view
            .models
            .iter()
            .filter(|other| other.id != model.id)
            .filter_map(|other| {
                let own = self.level_after_switch(&view, preferences.thinking, other);
                Some((other.id.clone(), self.level_on(other, own)?))
            })
            .collect();
        let switch_effort = view
            .models
            .iter()
            .filter(|other| other.id != model.id)
            .filter_map(|other| {
                let saved = self.saved_effort_for(other, preferences.effort.as_deref())?;
                Some((other.id.clone(), saved.clone()))
            })
            .collect();
        let context = self.context_of(&model.id);
        let target = context.target(&model.id, &preferences, observed);
        let context_tokens = context.effective(target);
        let mut display = DisplayProfile {
            model: model.id.clone(),
            thinking: reasoning.map_or("off", ReasoningLevel::as_str).into(),
            context_tokens,
            automatic_compaction: context.policy.automatic(),
            context_policy: context.view(context_tokens),
        };
        let mut context_limit = context.limit;
        let mut context_choices = context.choices.to_vec();
        let mut context_reason = context.reason.to_string();
        let mut context_hint = context.hint.to_owned();
        let mut context_conservative = context.conservative;
        // The chat-level fields describe the current model (EP §6.4).
        if let Some(external) = view.external(&model.id) {
            let context = model.context.clone().unwrap_or_default();
            display.thinking = external
                .effort(&self.with_saved_effort(model, preferences.clone()))
                .unwrap_or_else(|| {
                    // An adaptive provider can choose its own effort.
                    // Reserve "off" for models without levels or a real off choice.
                    if model
                        .external
                        .as_ref()
                        .is_some_and(|info| !info.efforts.is_empty())
                    {
                        "auto".into()
                    } else {
                        "off".into()
                    }
                });
            display.context_tokens = external.ceiling(&preferences);
            display.context_policy = external
                .policy(display.context_tokens, self.context.policy.overrides)
                .map(CompactionPolicy::view);
            context_limit = model.context_tokens;
            context_choices = context.choices;
            context_reason = context.reason;
            context_hint = String::new();
            context_conservative = false;
        }
        // A saved model that cannot route stays named, so the chat shows
        // what its next turn will refuse.
        if view.unavailable(&preferences).is_some()
            && let Some(saved) = &preferences.model
        {
            display.model = saved.clone();
        }
        let mut models = view.models;
        self.set_child_windows(&mut models);
        for row in &mut models {
            if let Some(local) = &mut row.local {
                local.request_plan = worker
                    .as_ref()
                    .filter(|_| row.external.is_none() && local.child_windows.is_some())
                    .and_then(|worker| worker.current(&row.id, None))
                    .and_then(|(load, _)| load.request_plan());
            }
        }
        if self.managed.is_some()
            && target.is_some_and(|requested| requested > context_tokens)
            && let Some(row) = models
                .iter_mut()
                .find(|row| row.id == display.model && row.local.is_some())
        {
            // A normal picker can keep Auto visible when the prompt
            // outgrows it. A reduction must offer only usable choices.
            context_choices.retain(|&tokens| context.holds_fixed(tokens));
            if let Some(own) = row.context.as_mut() {
                own.choices.clone_from(&context_choices);
            }
        }
        ChatModelState {
            turn_preferences: None,
            session_id,
            preferences,
            models,
            display,
            context_limit,
            context_choices,
            context_reason,
            context_hint,
            context_conservative,
            default_thinking,
            thinking_default: self.thinking_default(),
            switch_thinking,
            switch_effort,
            providers: view
                .claude
                .as_deref()
                .map(ClaudeResolution::status)
                .into_iter()
                .chain(view.codex.as_deref().map(CodexResolution::status))
                .collect(),
        }
    }

    async fn preferences(&self, id: SessionId) -> quip_store::Result<ChatModelPreferences> {
        self.journal
            .call(move |store| store.chat_model_preferences(id))
            .await
    }

    async fn preferences_with_window(
        &self,
        id: SessionId,
    ) -> quip_store::Result<(ChatModelPreferences, Option<(String, u64)>)> {
        self.journal
            .call(move |store| store.chat_model_preferences_with_window(id))
            .await
    }

    /// The ceilings a summary in this chat must respect, as a route carries
    /// them: the current generation's limit and the chat's effective
    /// ceiling under it. An external model's route carries its own policy
    /// instead.
    pub(super) async fn context_ceilings(&self, id: SessionId) -> quip_store::Result<(u64, u64)> {
        let (preferences, observed) = self.preferences_with_window(id).await?;
        let view = self.view();
        let (model, _) = self.selection(&view, &preferences);
        Ok(self.local_ceilings(&model.id, &preferences, observed.as_ref()))
    }

    fn local_ceilings(
        &self,
        model: &str,
        preferences: &ChatModelPreferences,
        observed: Option<&(String, u64)>,
    ) -> (u64, u64) {
        let context = self.context_of(model);
        let target = context.target(model, preferences, observed);
        (context.limit, context.effective(target))
    }

    /// Size the review for the parent at installation time. The picker
    /// can fall back to a local row while a saved provider is unavailable.
    /// Never commit a checkpoint on that fallback.
    pub(super) async fn review_context(
        &self,
        id: SessionId,
        replay_thinking: bool,
    ) -> quip_store::Result<ReviewContext> {
        let (preferences, observed) = self.preferences_with_window(id).await?;
        let view = self.view();
        if let Some(saved) = preferences.model.as_deref()
            && view.unavailable(&preferences).is_some()
        {
            let checking = if saved.starts_with(CLAUDE_PREFIX) {
                view.claude
                    .as_ref()
                    .is_some_and(|r| r.status().is_checking())
            } else {
                view.codex
                    .as_ref()
                    .is_some_and(|r| r.status().is_checking())
            };
            return Ok(if checking {
                ReviewContext::Checking
            } else {
                ReviewContext::Unavailable
            });
        }
        if view.models.is_empty() {
            return Ok(ReviewContext::Unavailable);
        }
        let (model, _) = self.selection(&view, &preferences);
        let base = self.context.policy;
        let Some(external) = view.external(&model.id) else {
            let (limit, ceiling) = self.local_ceilings(&model.id, &preferences, observed.as_ref());
            let Ok((_, mut policy)) = base.with_ceilings(Some(limit), Some(ceiling)) else {
                return Ok(ReviewContext::Unavailable);
            };
            policy.replay_thinking = replay_thinking;
            return Ok(ReviewContext::Ready {
                policy,
                estimator: Box::new(LocalEstimator::new(replay_thinking)),
                images: model.images.then_some(self.provider.profile().image_tokens),
            });
        };

        let Some(mut policy) = external.policy(external.ceiling(&preferences), base.overrides)
        else {
            return Ok(ReviewContext::Unavailable);
        };
        policy.replay_thinking = replay_thinking;
        let (counter, profile) = match external {
            ExternalModel::Claude(_) => (
                TokenCounter::ClaudeEstimate,
                model
                    .external
                    .as_ref()
                    .and_then(|info| info.image_tier)
                    .and_then(ImageTokenProfile::for_image_tier)
                    .unwrap_or(ImageTokenProfile::AnthropicHighRes),
            ),
            ExternalModel::Codex(codex) => {
                let Some(profile) = view
                    .codex
                    .as_ref()
                    .and_then(|r| r.review_image_profile(codex))
                else {
                    return Ok(ReviewContext::Unavailable);
                };
                (TokenCounter::OpenAiEstimate, profile)
            }
        };
        // Planning calls request_tokens. A detached estimator leaves
        // the real chat's last request and usage anchor unchanged.
        let estimator = ExternalEstimator::new(model.id.clone(), counter, Arc::default());
        Ok(ReviewContext::Ready {
            policy,
            estimator: Box::new(estimator),
            images: model.images.then_some(profile),
        })
    }

    /// These preferences were already accepted in the draft. Recheck the
    /// choices against the destination view. A disappeared model must not
    /// silently turn a first send into a request to the default provider.
    pub(super) fn validate_first(
        &self,
        preferences: &ChatModelPreferences,
    ) -> std::result::Result<(), ProtocolError> {
        if preferences == &ChatModelPreferences::default() {
            return Ok(());
        }
        let mut changes = vec![
            ChatModelChange::Scope(preferences.scoped_models.clone()),
            ChatModelChange::ScopedThinking(preferences.scoped_thinking.clone()),
        ];
        if let Some(model) = &preferences.model {
            changes.push(ChatModelChange::Model(model.clone()));
        }
        if let Some(effort) = &preferences.effort {
            changes.push(ChatModelChange::Effort(Some(effort.clone())));
        }
        let view = self.view();
        let (selected, _) = self.selection(&view, preferences);
        // A switch keeps the local thinking level for a later switch back.
        // Only the active model's settings need to work on the first turn.
        if view.is_local(&selected.id) {
            if let Some(level) = preferences.thinking
                && !(level == ReasoningLevel::Off && selected.thinking_levels.is_empty())
            {
                changes.push(ChatModelChange::Thinking(level));
            }
            changes.push(ChatModelChange::Context(preferences.context_tokens));
        } else if let Some(tokens) = preferences.context_by_model.get(&selected.id)
            && !selected
                .context
                .as_ref()
                .is_some_and(|context| context.choices.contains(tokens))
        {
            return Err(protocol(
                ErrorCode::Conflict,
                "Review the model context before sending this draft.",
            ));
        }
        self.apply_in_view(
            &view,
            &mut preferences.clone(),
            ChatModelChange::Batch(changes),
        )
    }

    /// Applies one change, or one batch, as a single revision. Scoped
    /// thinking levels are checked against the scope that results from the
    /// whole change; without a new map, the levels of models no longer in
    /// scope are dropped. A scoped level is any of the seven, kept as requested:
    /// whoever applies it clamps it to its model, as cycling does.
    /// A model change without a level in the same batch takes the level
    /// saved for the new model, as a model switch does.
    fn apply(
        &self,
        preferences: &mut ChatModelPreferences,
        change: ChatModelChange,
    ) -> std::result::Result<(), ProtocolError> {
        self.apply_in_view(&self.view(), preferences, change)
    }

    fn apply_in_view(
        &self,
        view: &ChatView,
        preferences: &mut ChatModelPreferences,
        change: ChatModelChange,
    ) -> std::result::Result<(), ProtocolError> {
        let mut scoped_thinking = false;
        match change {
            ChatModelChange::Batch(changes) => {
                if changes.is_empty() || changes.len() > MAX_CHAT_MODEL_BATCH {
                    return Err(batch_error());
                }
                let level = changes
                    .iter()
                    .any(|change| matches!(change, ChatModelChange::Thinking(_)));
                for change in changes {
                    self.apply_one(view, preferences, change, level, &mut scoped_thinking)?;
                }
            }
            change => self.apply_one(view, preferences, change, false, &mut scoped_thinking)?,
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

    /// `level` says whether the change this belongs to sets a level.
    fn apply_one(
        &self,
        view: &ChatView,
        preferences: &mut ChatModelPreferences,
        change: ChatModelChange,
        level: bool,
        scoped_thinking: &mut bool,
    ) -> std::result::Result<(), ProtocolError> {
        match change {
            ChatModelChange::Model(id) => {
                let Some(model) = view.models.iter().find(|model| model.id == id) else {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "model is unavailable on this inference backend",
                    ));
                };
                // Only an explicit selection changes a child's destination.
                if let Some(route) = &mut preferences.agent_route {
                    **route = AgentModelRoute::from(model);
                }
                if !level {
                    preferences.thinking =
                        self.level_after_switch(view, preferences.thinking, model);
                }
                // An effort the new model does not offer is cleared.
                if preferences.effort.as_ref().is_some_and(|effort| {
                    view.external(&id).is_none_or(|model| {
                        model
                            .row()
                            .external
                            .as_ref()
                            .is_none_or(|external| !external.offers_effort(effort))
                    })
                }) {
                    preferences.effort = None;
                }
                preferences.model = Some(id);
            }
            ChatModelChange::Thinking(level) => {
                let (selected, _) = self.selection(view, preferences);
                if !selected.thinking_levels.contains(&level) {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "thinking level is unavailable for the current model",
                    ));
                }
                preferences.thinking = Some(level);
            }
            ChatModelChange::Effort(None) => preferences.effort = None,
            ChatModelChange::EncourageSideAgents(value) => {
                preferences.encourage_side_agents = value
            }
            ChatModelChange::Effort(Some(effort)) => {
                let (selected, _) = self.selection(view, preferences);
                if !selected
                    .external
                    .as_ref()
                    .is_some_and(|external| external.offers_effort(&effort))
                {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "effort is unavailable for the current model",
                    ));
                }
                preferences.effort = Some(effort);
            }
            ChatModelChange::Context(tokens) => {
                let (selected, _) = self.selection(view, preferences);
                if let Some(context) = selected
                    .context
                    .as_ref()
                    .filter(|_| view.external(&selected.id).is_some())
                {
                    let id = selected.id.clone();
                    return match tokens {
                        None => {
                            preferences.context_by_model.remove(&id);
                            Ok(())
                        }
                        Some(tokens) if !context.choices.contains(&tokens) => {
                            Err(context_error(tokens, &context.choices))
                        }
                        // The default is automatic, so a later default applies.
                        Some(tokens) if tokens == context.default => {
                            preferences.context_by_model.remove(&id);
                            Ok(())
                        }
                        Some(tokens) => {
                            preferences.context_by_model.insert(id, tokens);
                            Ok(())
                        }
                    };
                }
                match tokens {
                    None => preferences.context_tokens = None,
                    Some(tokens) => {
                        let context = self.context_of(&selected.id);
                        if !context.choices.contains(&tokens) {
                            return Err(context_error(tokens, &context.choices));
                        }
                        // A local 1M choice is explicit even when it
                        // equals today's limit. Home still sends None to
                        // follow later measurements automatically.
                        let full = tokens == FULL_CONTEXT_TOKENS;
                        preferences.context_tokens =
                            (full || tokens != context.automatic).then_some(tokens);
                    }
                }
            }
            ChatModelChange::Scope(scope) => {
                let ids: HashSet<_> = scope.iter().collect();
                if ids.len() != scope.len()
                    || ids.len() > view.models.len()
                    || !ids.iter().all(|id| view.contains(id))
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
                if !levels.keys().all(|id| view.contains(id)) {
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

fn context_error(tokens: u64, choices: &[u64]) -> ProtocolError {
    let choices = choices
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    protocol(
        ErrorCode::InvalidRequest,
        format!("context ceiling {tokens} is unavailable; choose one of {choices} tokens"),
    )
}

fn batch_error() -> ProtocolError {
    protocol(
        ErrorCode::InvalidRequest,
        "a chat model batch needs one to eight non-batch changes",
    )
}

impl InferenceRouter for ChatInference {
    fn route(&self, session: SessionId, run: Option<RunId>, private: bool) -> InferenceFuture<'_> {
        self.route_turn(session, run, private, RouteTurn::new(session, false))
    }

    fn route_turn(
        &self,
        session: SessionId,
        run: Option<RunId>,
        private: bool,
        turn: RouteTurn,
    ) -> InferenceFuture<'_> {
        Box::pin(async move {
            let (preferences, automatic_window) = self.preferences_with_window(session).await?;
            let mut view = self.view();
            // Only a request for a Codex model reads the login through the
            // user's Codex daemon (CP §3.1, §3.4).
            let model = match preferences.model.as_deref() {
                Some(saved) => saved,
                None => &self.selection(&view, &preferences).0.id,
            };
            // A local row never waits for a provider, whatever its id.
            let local = view.is_local(model);
            // A local id can become a provider id after a settings change.
            // Do not consult that provider's login for a local agent.
            if !local
                && matches!(
                    preferences.agent_route.as_deref(),
                    Some(AgentModelRoute::Local { .. })
                )
            {
                return Ok(Routing::Blocked(
                    "The agent's local model is unavailable. Check /model before continuing."
                        .into(),
                ));
            }
            if model.starts_with(CODEX_PREFIX) && !local {
                self.prepare().await;
                view = self.view();
            } else if let Some(external) = self
                .external
                .as_ref()
                .filter(|_| model.starts_with(CLAUDE_PREFIX) && !local)
            {
                external.prepare_claude();
                view = self.view();
            }
            if let Some(reason) = view.unavailable(&preferences) {
                return Ok(Routing::Blocked(reason));
            }
            let (model, reasoning) = self.selection(&view, &preferences);
            if let Some(why) = choice::child_route_error(&preferences, model) {
                return Ok(Routing::Blocked(why.into()));
            }
            // A restart can drop a worker whose weights no longer verify.
            // Keep routing and the removal claim on the same model for the
            // whole turn, even across tool calls and private summaries.
            if let Some(bound) = self
                .turn_models
                .as_ref()
                .and_then(|turn| turn.protected(&preferences))
                && bound != model.id
            {
                return Ok(Routing::Blocked(format!(
                    "{bound} is unavailable for this turn. Restore it or choose another model in /model."
                )));
            }
            let effort = || self.with_saved_effort(model, preferences.clone());
            if let (Some(external), Some(claude), Some(resolution)) = (
                &self.external,
                view.claude_model(&model.id),
                view.claude.as_ref(),
            ) {
                return Ok(external.providers.route(
                    &external.environment,
                    session,
                    resolution,
                    claude,
                    &effort(),
                    self.context.policy.overrides,
                ));
            }
            if let (Some(external), Some(codex), Some(resolution)) = (
                &self.external,
                view.codex_model(&model.id),
                view.codex.as_deref(),
            ) {
                return Ok(external.providers.route_codex(
                    &external.environment,
                    session,
                    resolution,
                    codex,
                    &effort(),
                    self.context.policy.overrides,
                ));
            }
            // Every local route carries the chat's ceiling. A managed route
            // takes it from the generation it routes to.
            let mut route = match &self.managed {
                Some(managed) => {
                    let target = managed.choices_of(&model.id).target(
                        &model.id,
                        &preferences,
                        automatic_window.as_ref(),
                    );
                    let previous = automatic_window
                        .filter(|(id, _)| *id == model.id)
                        .map(|(_, tokens)| tokens);
                    let requested = preferences.context_tokens.or(previous);
                    let reduction =
                        |old| self.context_reduction(&model.id, preferences.revision, old);
                    let route = match managed
                        .routing_turn(session, run, private, &model.id, target, turn)
                        .await
                    {
                        Routing::Ready(route) => *route,
                        Routing::Blocked(reason) => {
                            // This dedicated window has no clamped route.
                            if target == Some(FULL_CONTEXT_TOKENS)
                                && managed.is_available()
                                && self.context_of(&model.id).limit < FULL_CONTEXT_TOKENS
                                && reason == EngineRoutes::FULL_WINDOW_UNAVAILABLE
                            {
                                return Ok(reduction(FULL_CONTEXT_TOKENS));
                            }
                            return Ok(Routing::Blocked(reason));
                        }
                    };
                    // Consult the actual assignment after all waits and
                    // swaps. Drop it before blocking, without dispatching a
                    // request or building a smaller compaction prompt.
                    if let Some(tokens) = route.context_tokens {
                        if let Some(old) = requested.filter(|old| tokens < *old) {
                            return Ok(reduction(old));
                        }
                        if run.is_some()
                            && preferences.context_tokens.is_none()
                            && previous != Some(tokens)
                        {
                            let id = model.id.clone();
                            let revision = preferences.revision;
                            if let Some(old) = self
                                .journal
                                .call(move |store| {
                                    store.observe_chat_window(session, revision, &id, tokens)
                                })
                                .await?
                            {
                                return Ok(reduction(old));
                            }
                        }
                    }
                    route
                }
                None => {
                    let provider = self.provider.clone().for_model(&model.id);
                    InferenceRoute {
                        estimator: None,
                        provider: if private {
                            provider.without_cache_store()
                        } else {
                            provider
                        }
                        .into(),
                        permit: self.admission.clone(),
                        gate: None,
                        reasoning,
                        context_tokens: Some(self.context.effective(preferences.context_tokens)),
                        context_limit: Some(self.context.limit),
                        model: None,
                        policy: None,
                        // An explicitly configured Qwen endpoint uses the same
                        // tokenizer and output checks. Never change its destination.
                        full_context: preferences.context_tokens == Some(FULL_CONTEXT_TOKENS),
                        larger_policies: Vec::new(),
                        revoked: Cancellation::new(),
                        assignment: Box::new(()),
                        notices: Vec::new(),
                    }
                }
            };
            // A background summary has no preview and must not consume
            // the next turn's notice.
            if run.is_some()
                && let Some(managed) = &self.managed
                && let Some(saved) = &preferences.model
                && *saved != model.id
                && managed.first_removal_notice(saved, session, private)
            {
                route.notices.push(format!(
                    "{saved} was removed; this chat now uses {}",
                    model.id
                ));
            }
            route.reasoning = reasoning;
            // Every instance of a managed model counts alike.
            route.model = Some(model.id.clone());
            Ok(Some(route).into())
        })
    }
}

impl Supervisor {
    /// Check durable and ephemeral turns, including a turn that started
    /// under the previous default and has no inference slot right now.
    pub(crate) async fn removal_default(
        &mut self,
        id: &str,
    ) -> std::result::Result<Option<String>, ProtocolError> {
        let default = self.turn_settings().default_model;
        if default.as_deref() == Some(id) {
            return Err(protocol(
                ErrorCode::Busy,
                format!("{id} is the default model. Choose another default first."),
            ));
        }
        let busy = || {
            protocol(
                ErrorCode::Busy,
                format!(
                    "{id} has queued or running work. Wait for the chat, goal or agent to finish."
                ),
            )
        };
        for run in self.active.values() {
            let journal = run
                .ephemeral
                .as_ref()
                .map_or(&self.journal, |chat| &chat.journal);
            let session = run.session_id;
            let preferences = journal
                .call(move |store| store.chat_model_preferences(session))
                .await
                .map_err(store_error)?;
            let protected = run
                .turn_models
                .as_ref()
                .map_or(preferences.model.as_deref(), |models| {
                    models.protected(&preferences)
                });
            if protected == Some(id) {
                return Err(busy());
            }
        }
        let model = id.to_owned();
        if self
            .journal
            .call(move |store| store.selected_model_has_work(&model))
            .await
            .map_err(store_error)?
        {
            return Err(busy());
        }
        Ok(default)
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
            thinking: Arc::new(turn.thinking.clone()),
            context: self.context_choices(turn),
            saved_context: turn
                .has_launch_prompt()
                .then(|| Arc::new(self.saved_context_choices(turn))),
            provider: self.config.provider.clone(),
            admission: self.admission.clone(),
            managed: self.config.engine_routes.clone(),
            external: None,
            default_model: turn.default_model.clone(),
            turn_models: None,
        }
    }

    /// A chat's external provider context, from its record and snapshot.
    /// `None` when it has no snapshot to resolve from.
    pub(super) async fn external_chat(
        &self,
        journal: &JournalHandle,
        session_id: SessionId,
        ephemeral: Option<&Arc<EphemeralChat>>,
    ) -> Option<ExternalChat> {
        let session = journal
            .call(move |store| store.get_session(session_id))
            .await
            .ok()?;
        // Where the chat runs: an override moves its turns and their
        // providers' settings with them.
        let cwd = PathBuf::from(session.effective_cwd());
        let environment = match ephemeral {
            Some(chat) => ChatEnvironment::ephemeral(chat, cwd),
            None => {
                let id = session.environment?;
                ChatEnvironment::stored(id, cwd, self.environments.load(id).ok()?)
            }
        };
        Some(ExternalChat {
            providers: Arc::clone(&self.external),
            environment,
            settings: self.providers_source(),
        })
    }

    /// `/login`'s Recheck for one of a chat's providers (EP §6.5): what to
    /// run off the supervisor's loop, since the checks spawn the provider's
    /// CLI and wait for its endpoint. At most
    /// [`super::external::MAX_CHECKS`] run at once.
    pub(super) async fn provider_check(
        &self,
        session_id: SessionId,
        provider: ExternalProviderId,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<
        impl std::future::Future<Output = ServerResult> + Send + 'static,
        ProtocolError,
    > {
        if ephemeral.as_ref().is_some_and(|chat| chat.id != session_id) {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "session binding does not match the chat",
            ));
        }
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        journal
            .call(move |store| store.get_session(session_id))
            .await
            .map_err(store_error)?;
        let Some(external) = self
            .external_chat(journal, session_id, ephemeral.as_ref())
            .await
        else {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "this chat has no environment snapshot to resolve providers from",
            ));
        };
        let Some(permit) = external.providers.check_permit() else {
            return Err(protocol(
                ErrorCode::Busy,
                "other provider checks are running; retry shortly",
            ));
        };
        let (settings, _) = external.settings();
        Ok(async move {
            let _permit = permit;
            let report = super::external::checks::recheck(
                Arc::clone(&external.providers),
                &external.environment,
                (*settings).clone(),
                session_id,
                provider,
            )
            .await;
            ServerResult::ProviderCheck(Box::new(report))
        })
    }

    /// Where chats read `[providers]` at each model request.
    pub(super) fn providers_source(&self) -> ProvidersSource {
        match &self.live_settings {
            Some(live) => ProvidersSource::Live(Arc::clone(live)),
            None => ProvidersSource::Fixed(Arc::new(self.config.providers.clone())),
        }
    }

    pub(super) fn context_choices(&self, turn: &TurnSettings) -> ContextChoices {
        // The shared generation cache only covers saved settings. A launch
        // prompt must neither use its cost nor change another client's view.
        if turn.has_launch_prompt() {
            let base = turn
                .launch
                .system_prompt
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.config.base_system_prompt);
            let custom = [
                &*turn.custom_system_prompt,
                &turn.launch.append_system_prompt,
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
            return ContextChoices::with_prompt(
                &self.config.capacity,
                turn.policy,
                base,
                &self.tools,
                &custom,
                self.config.default_counts(),
            );
        }
        self.saved_context_choices(turn)
    }

    fn saved_context_choices(&self, turn: &TurnSettings) -> ContextChoices {
        self.coordination.saved_contexts.choices(
            turn.generation,
            &turn.custom_system_prompt,
            turn.policy,
        )
    }

    pub(super) async fn chat_models(
        &self,
        session_id: SessionId,
        update: Option<ChatModelUpdate>,
        ephemeral: Option<Arc<EphemeralChat>>,
        launch: Arc<LaunchResources>,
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
        let external = self
            .external_chat(journal, session_id, ephemeral.as_ref())
            .await;
        // Listing reads nothing through the Codex daemon: a Codex model's
        // first request does (CP §3.1, §3.4).
        let mut turn = self.turn_settings();
        if (launch.system_prompt.is_some() || !launch.append_system_prompt.is_empty())
            && journal
                .get_session(session_id)
                .await
                .map_err(store_error)?
                .parent_id
                .is_none()
        {
            turn.launch = launch;
        }
        let models = self
            .chat_inference_for(journal, &turn)
            .with_external(external);
        let (mut preferences, mut observed) = models
            .preferences_with_window(session_id)
            .await
            .map_err(store_error)?;
        if let Some(update) = update {
            if update.expected_revision != preferences.revision {
                return Err(protocol(ErrorCode::Conflict, "chat model settings changed"));
            }
            let switches_model = match &update.change {
                ChatModelChange::Model(_) => true,
                ChatModelChange::Batch(items) => items
                    .iter()
                    .any(|item| matches!(item, ChatModelChange::Model(_))),
                _ => false,
            };
            let changes = match &update.change {
                ChatModelChange::Batch(items) => items.as_slice(),
                other => std::slice::from_ref(other),
            };
            // An explicit size can be stored as Auto. Retain the exact
            // confirmation across a capacity change before the next route.
            let context_edit = changes.iter().rev().find_map(|change| match change {
                ChatModelChange::Context(tokens) => Some(*tokens),
                _ => None,
            });
            let local = preferences.context_tokens;
            let external = preferences.context_by_model.clone();
            models.apply(&mut preferences, update.change)?;
            let accepted = context_edit.and_then(|tokens| {
                if models.managed.is_none() || preferences.context_tokens.is_some() {
                    return None;
                }
                let view = models.view();
                let id = &models.selection(&view, &preferences).0.id;
                view.is_local(id).then(|| {
                    (
                        id.clone(),
                        tokens.unwrap_or_else(|| models.context_of(id).automatic),
                    )
                })
            });
            let active = self
                .active
                .values()
                .find(|run| run.session_id == session_id);
            let turn = active
                .filter(|_| switches_model)
                .and_then(|run| run.turn_models.clone());
            let resize = active
                .filter(|_| {
                    local != preferences.context_tokens || external != preferences.context_by_model
                })
                .map(|run| run.context_updates.clone());
            // A saved model switch can release a due wake even while
            // the local engine stays offline. Notify from the journal
            // job so disconnecting the client cannot lose the signal.
            let wake = (switches_model && ephemeral.is_none()).then(|| self.agent_signal());
            (preferences, observed) = journal
                .call(move |store| {
                    let saved = if let Some((model, tokens)) = accepted {
                        store.set_automatic_chat_window(
                            session_id,
                            preferences,
                            model,
                            tokens,
                            crate::now_ms(),
                        )
                    } else {
                        store.set_chat_model_preferences(session_id, preferences, crate::now_ms())
                    }?;
                    // Publish the switch before another journal read can observe it.
                    if let Some(turn) = turn {
                        let _ = turn.switched.set(saved.revision);
                    }
                    // Only a committed edit may invalidate the active run's
                    // reservation. Its next route reads the saved values.
                    if let Some(resize) = resize {
                        resize.send_replace(());
                    }
                    if let Some(wake) = wake {
                        wake.notify_one();
                    }
                    store.chat_model_preferences_with_window(session_id)
                })
                .await
                .map_err(store_error)?;
        }
        // A model installed outside the daemon, as by `quip model download`
        // in a terminal, is listed from a later answer.
        if let Some(routes) = &self.config.engine_routes {
            routes.request_reread();
        }
        let mut state = models.state_with_window(session_id, preferences, observed.as_ref());
        let encourage = self.coordination.settings().encourage_side_agents;
        state.turn_preferences = Some(match &self.live_settings {
            Some(live) => live.turn_preferences(encourage),
            None => quip_types::ChatTurnPreferences {
                steering: Default::default(),
                follow_up: Default::default(),
                auto_retry: self.config.retry.enabled,
                default_encourage_side_agents: Some(encourage),
            },
        });
        Ok(ServerResult::ChatModels(state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn automatic(limit: u64, output: u64) -> CompactionPolicy {
        CompactionPolicy::for_capacity(limit, output).unwrap()
    }

    /// Fixed costs that are all system prompt.
    fn prompt(tokens: u64) -> FixedContextCosts {
        FixedContextCosts {
            system_prompt: tokens,
            ..FixedContextCosts::default()
        }
    }

    #[test]
    fn an_irregular_shared_maximum_keeps_auto_and_honors_partial_health_caps() {
        let max = 764 * 1024;
        let mut capacity = ContextCapacity::configured(FULL_CONTEXT_TOKENS);
        capacity.limit = 262_144;
        let policy = automatic(FULL_CONTEXT_TOKENS, 32_768);
        let mut offered =
            ContextChoices::with_cost(&capacity, automatic(262_144, 32_768), prompt(8_000), true);
        offered.offer_shared(&capacity, policy, max);
        assert_eq!(offered.limit, 262_144, "honor the configured pin");
        capacity.automatic = true;
        capacity.measured = Some(crate::capacity::MeasuredCapacity {
            tokens: 262_144,
            at_ms: 1,
        });
        capacity.model_limit = Some(400_000);
        offered.offer_shared(&capacity, policy, max);
        assert_eq!(offered.limit, 400_000);
        assert_eq!(offered.automatic, 262_144, "a measurement still sets Auto");
        capacity.model_limit = None;
        offered.offer_shared(&capacity, policy, max);
        assert_eq!(offered.limit, max);
        let view = offered.refit(&offered);
        assert_eq!(
            view.choices.as_ref(),
            [16_384, 32_768, 65_536, 131_072, 262_144, 524_288, max]
        );
        assert_eq!(view.model_context().unwrap().default, 262_144);
        assert_eq!(view.effective(None), 262_144);
        assert_eq!(view.effective(Some(524_288)), 524_288);
        assert_eq!(view.effective(Some(max)), max);
        for cap in [124_928, 384_000, max] {
            let capped = view.with_engine_limits(Some(cap), None);
            assert_eq!(capped.choices.last(), Some(&cap));
            assert_eq!(capped.effective(None), cap.min(262_144));
            assert_eq!(capped.effective(Some(max)), cap);
            assert_eq!(view.dispatch_limit(Some(cap)), cap);
            let quip_store::ContextGrantTable::Ready {
                default,
                full,
                offered,
                ..
            } = view.child_grants(Some(cap), FULL_CONTEXT_TOKENS, true)
            else {
                panic!()
            };
            assert_eq!(default, cap.min(262_144));
            assert_eq!(full, cap);
            assert_eq!(offered.last(), Some(&full));
        }
        offered.fixed = prompt(300_000);
        let large_prompt = offered.refit(&offered);
        assert!(large_prompt.choices.contains(&large_prompt.automatic));
        offered.fixed = prompt(8_000);
        offered.automatic = 160_000;
        let refit = offered.refit(&offered);
        assert_eq!(refit.choices.iter().filter(|&&n| n == 160_000).count(), 1);
        assert_eq!(refit.model_context().unwrap().default, 160_000);
    }

    #[test]
    fn a_linux_pin_above_the_recommendation_still_bounds_the_shared_cache() {
        let mut capacity = ContextCapacity::configured(491_520);
        capacity.limit = 131_072;
        capacity.measured = Some(crate::capacity::MeasuredCapacity {
            tokens: capacity.limit,
            at_ms: 1,
        });
        let policy = automatic(FULL_CONTEXT_TOKENS, 32_768);
        for (usable, expected) in [(393_216, 393_216), (655_360, 491_520)] {
            let mut offered = ContextChoices::with_cost(
                &capacity,
                automatic(capacity.limit, 32_768),
                prompt(8_000),
                true,
            );
            assert!(!offered.hint.is_empty());
            offered.offer_shared(&capacity, policy, usable);
            assert!(offered.hint.is_empty());
            assert_eq!(offered.effective(None), capacity.limit);
            assert_eq!(offered.choices.last(), Some(&expected));
            assert_eq!(offered.dispatch_limit(None), expected);
            assert_eq!(offered.effective(Some(655_360)), expected);
            assert_eq!(
                offered.with_engine_limits(Some(300_000), None).limit,
                300_000
            );
        }
    }

    #[test]
    fn child_choices_drop_auto_when_only_a_larger_ordinary_window_fits() {
        let policy = automatic(FULL_CONTEXT_TOKENS, 32_768);
        let mut generation = ContextChoices::with_cost(
            &ContextCapacity::configured(FULL_CONTEXT_TOKENS),
            policy,
            prompt(8_000),
            true,
        );
        generation.automatic = 65_536;
        let mut turn = generation.clone();
        turn.fixed = prompt(45_000);
        let fitted = generation.refit(&turn);
        assert!(fitted.choices.contains(&65_536));
        let quip_store::ContextGrantTable::Ready {
            offered,
            minimum,
            default,
            full,
            ..
        } = fitted.child_grants(Some(150_000), FULL_CONTEXT_TOKENS, false)
        else {
            panic!()
        };
        assert_eq!((minimum, default, full), (131_072, 65_536, 150_000));
        assert_eq!(offered, [131_072, 150_000]);
        assert!(matches!(
            fitted.child_grants(Some(65_536), FULL_CONTEXT_TOKENS, false),
            quip_store::ContextGrantTable::Ready { minimum: 0, .. }
        ));
    }

    #[test]
    fn context_choices_start_at_the_usable_floor_and_end_at_the_limit() {
        assert_eq!(
            context_choices(automatic(1_048_576, 32_768), prompt(8_000)),
            [16_384, 32_768, 65_536, 131_072, 262_144, 524_288, 1_048_576]
        );
        // A limit that is not a power of two is still offered, as automatic sizing.
        assert_eq!(
            context_choices(automatic(200_000, 32_768), prompt(8_000)),
            [16_384, 32_768, 65_536, 131_072, 200_000]
        );
        // A ceiling must hold the fixed cost beside a summary: 10,000 tokens
        // fit 16K's 12,288-token trigger alone, but not with its 4,252
        // tokens of summary room, so a chat there could never compact.
        assert_eq!(
            context_choices(automatic(1_048_576, 32_768), prompt(10_000)),
            [32_768, 65_536, 131_072, 262_144, 524_288, 1_048_576]
        );
        // Likewise 45,000 counted tokens at 65,536 (trigger 49,152, 4,252
        // tokens of summary room).
        assert_eq!(
            context_choices(automatic(1_048_576, 32_768), prompt(45_000)),
            [131_072, 262_144, 524_288, 1_048_576]
        );
        // 8K is never offered, even when the fixed cost would fit.
        assert_eq!(
            context_choices(automatic(32_768, 4_096), prompt(1_000)),
            [16_384, 32_768]
        );
        // Large prompts raise the floor past ceilings that cannot hold them.
        assert_eq!(
            context_choices(automatic(262_144, 32_768), prompt(40_000)),
            [65_536, 131_072, 262_144]
        );
        // A limit below the floor remains the only choice.
        assert_eq!(
            context_choices(automatic(8_192, 1_024), prompt(10_000)),
            [8_192]
        );
    }

    /// Ceilings are offered under the turn's `[context]` settings, exactly
    /// when a turn at that ceiling passes its shortfall check.
    #[test]
    fn context_choices_follow_the_configured_reserve_as_turns_judge_ceilings() {
        use quip_agent::compaction::ContextOverrides;
        let reserve = |policy: CompactionPolicy, tokens| {
            policy.with_overrides(ContextOverrides {
                reserve: Some(tokens),
                ..ContextOverrides::default()
            })
        };
        // At 16,384 the automatic reserve is 4,096, so the trigger is
        // 12,288: 9,000 tokens of prompt and 4,252 tokens of summary room
        // do not fit, but they do under a 2,048-token reserve.
        assert_eq!(
            context_choices(automatic(65_536, 4_096), prompt(9_000)),
            [32_768, 65_536]
        );
        let smaller = reserve(automatic(65_536, 4_096), 2_048);
        assert_eq!(
            context_choices(smaller, prompt(9_000)),
            [16_384, 32_768, 65_536]
        );
        // A larger reserve removes no choice: a request whose fixed costs it
        // crowds out uses the automatic reserve.
        let larger = reserve(automatic(1_048_576, 32_768), 1 << 24);
        for tokens in [10_000, 400_000, 900_000] {
            assert_eq!(
                context_choices(larger, prompt(tokens)),
                context_choices(automatic(1_048_576, 32_768), prompt(tokens)),
                "{tokens}"
            );
        }
        assert_eq!(
            context_choices(larger, prompt(400_000)),
            [524_288, 1_048_576]
        );
        for (policy, tokens) in [(smaller, 9_000), (larger, 400_000), (larger, 900_000)] {
            let fixed = prompt(tokens);
            let offered = context_choices(policy, fixed);
            for ceiling in [16_384, 32_768, 65_536, 131_072, 262_144, 524_288] {
                if ceiling >= policy.context_window {
                    continue;
                }
                let chat = policy.with_ceiling(Some(ceiling)).unwrap();
                assert_eq!(
                    offered.contains(&ceiling),
                    chat.ceiling_shortfall(policy, fixed).is_none(),
                    "{tokens} at {ceiling}"
                );
            }
        }
    }

    /// Every ceiling `/model` offers lets a chat there compact: its turn
    /// policy passes the fit check compaction makes first, and every ceiling
    /// it leaves out fails it. This holds under a 32,768-token output limit,
    /// as under 4,096.
    #[test]
    fn every_offered_ceiling_leaves_room_to_compact() {
        use quip_agent::compaction::{ContextCosts, ContextOverrides};
        let reserves = [None, Some(2_048), Some(1 << 24)];
        for (limit, output) in [(1_048_576, 32_768), (1_048_576, 4_096), (65_536, 32_768)] {
            for reserve in reserves {
                let policy = automatic(limit, output).with_overrides(ContextOverrides {
                    reserve,
                    ..ContextOverrides::default()
                });
                for tokens in (1_000..1_000_000).step_by(1_999) {
                    let fixed = prompt(tokens);
                    let offered = context_choices(policy, fixed);
                    let mut ceiling = MINIMUM_CONTEXT_CHOICE;
                    while ceiling < limit {
                        let chat = policy
                            .with_ceiling(Some(ceiling))
                            .unwrap()
                            .with_fixed_costs(fixed);
                        let fits = chat.check_fixed_fit(&ContextCosts::from(fixed)).is_ok();
                        assert_eq!(
                            offered.contains(&ceiling),
                            fits,
                            "{limit}/{output} {reserve:?}: {tokens} at {ceiling}"
                        );
                        assert_eq!(
                            chat.ceiling_shortfall(policy, fixed).is_none(),
                            fits,
                            "{limit}/{output} {reserve:?}: {tokens} at {ceiling}"
                        );
                        ceiling *= 2;
                    }
                }
            }
        }
    }

    /// An import is charged for images as its chat's next request would send
    /// them: vision tokens, or while images are blocked their placeholder
    /// text. Saved settings decide when the daemon has them.
    #[test]
    fn imports_charge_blocked_images_as_their_placeholder() {
        use crate::settings::{LiveSettings, Settings, SettingsBaseline, SettingsStore};
        let mut config = ExecutionConfig::qwen(
            "http://127.0.0.1:1/v1/chat/completions",
            "fixture",
            std::env::current_exe().unwrap(),
            65_536,
            4_096,
        )
        .unwrap();
        let vision = config
            .provider
            .profile()
            .image_tokens
            .unknown_image_tokens();
        let placeholder = compaction::estimate_text(quip_agent::bridge::BLOCKED_IMAGE_TEXT).tokens;
        assert!(placeholder < vision);
        let charged = |config: &ExecutionConfig, live: Option<&Arc<LiveSettings>>| {
            config
                .import_destination(live.cloned())
                .target()
                .image_tokens
        };
        assert_eq!(charged(&config, None), vision);
        let cascade = ExecutionConfig::for_backend(
            quip_models::EndpointConfig::new("http://127.0.0.1:1/v1").unwrap(),
            BackendModels::omlx(catalog_entry(quip_models::catalog::CASCADE_ID).unwrap()),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        assert_eq!(charged(&cascade, None), placeholder);
        config.request_options.block_images = true;
        assert_eq!(charged(&config, None), placeholder);

        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let first = store.initialize(Settings::default()).unwrap();
        let live = Arc::new(LiveSettings::new(SettingsBaseline::new(
            store.clone(),
            Some(first.clone()),
            first.settings.clone(),
        )));
        // The saved value replaces the one the daemon started with.
        assert_eq!(charged(&config, Some(&live)), vision);
        let mut settings = first.settings.clone();
        settings.images.block_images = true;
        store.update(&first.stamp, settings).unwrap();
        assert_eq!(charged(&config, Some(&live)), placeholder);
    }

    /// Models with different levels, which one external endpoint cannot have.
    pub(super) fn inference(models: Vec<ChatModel>) -> ChatInference {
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
            thinking: Arc::default(),
            context: ContextChoices::new(&config, &NativeTools::new(), "", config.policy),
            saved_context: None,
            provider: config.provider.clone(),
            admission: Arc::new(Semaphore::new(1)),
            managed: None,
            external: None,
            default_model: None,
            turn_models: None,
        }
    }

    #[test]
    fn first_submission_accepts_a_switch_to_a_model_without_thinking_levels() {
        let chat = inference(vec![
            chat_model("qwen", "oMLX", true),
            chat_model("plain", "fixture", false),
        ]);
        let mut preferences = ChatModelPreferences::default();
        chat.apply(
            &mut preferences,
            ChatModelChange::Thinking(ReasoningLevel::High),
        )
        .unwrap();
        chat.apply(&mut preferences, ChatModelChange::Model("plain".into()))
            .unwrap();
        assert_eq!(preferences.thinking, Some(ReasoningLevel::Off));
        chat.validate_first(&preferences).unwrap();

        preferences.thinking = Some(ReasoningLevel::High);
        assert!(chat.validate_first(&preferences).is_err());
        preferences.thinking = None;
        preferences.model = Some("gone".into());
        assert!(chat.validate_first(&preferences).is_err());
    }

    #[test]
    fn explicit_qwen_endpoint_keeps_full_context_distinct_from_automatic() {
        let config = ExecutionConfig::qwen(
            "http://127.0.0.1:1/v1/chat/completions",
            "fixture",
            std::env::current_exe().unwrap(),
            FULL_CONTEXT_TOKENS,
            32_768,
        )
        .unwrap();
        let mut chats = inference(config.chat_models.to_vec());
        chats.context = ContextChoices::new(&config, &NativeTools::new(), "", config.policy);
        let mut preferences = ChatModelPreferences::default();
        for requested in [Some(FULL_CONTEXT_TOKENS), None] {
            chats
                .apply(&mut preferences, ChatModelChange::Context(requested))
                .unwrap();
            assert_eq!(preferences.context_tokens, requested);
            assert_eq!(
                chats.context.effective(preferences.context_tokens),
                FULL_CONTEXT_TOKENS
            );
        }
    }

    #[test]
    fn dflash_support_follows_the_serving_engine_and_model() {
        for (id, supported) in [
            ("muse-glimmer-1-5-qad-abliterated", true),
            ("muse-glimmer-1-5-standard", true),
            ("muse-glimmer-1-5-abliterated", false),
        ] {
            let mac = chat_model(id, "oMLX", true);
            assert_eq!(mac.id, id);
            assert_eq!(mac.name.contains("DFlash-2 support"), supported);
            let linux = chat_model(id, "llama.cpp", true);
            assert_eq!(linux.name, catalog_entry(id).unwrap().name);
            assert_eq!(chat_model(id, "OpenAI-compatible", true).name, id);
        }
    }

    #[test]
    fn a_mixed_catalog_preserves_each_models_own_capabilities() {
        use quip_models::catalog::{CASCADE_ID, DEFAULT_MODEL_ID};
        for backend in [
            BackendModels::omlx(catalog_entry(CASCADE_ID).unwrap()),
            BackendModels::llama(
                &ManagedLlamaSettings::default(),
                catalog_entry(DEFAULT_MODEL_ID).unwrap(),
            ),
        ] {
            let other = if backend.profile.cascade {
                DEFAULT_MODEL_ID
            } else {
                CASCADE_ID
            };
            let root = tempfile::tempdir().unwrap();
            let catalog = backend
                .serving([(other.to_owned(), None)])
                .catalog(
                    root.path(),
                    &crate::settings::Settings::default(),
                    &generations::mac_host(),
                )
                .unwrap();
            assert_eq!(catalog.models.len(), 2);
            for model in catalog.models {
                let caps = catalog_entry(&model.id).unwrap().mac_profile.capabilities;
                assert_eq!(model.images, caps.supports_images);
                assert_eq!(model.thinking_levels, caps.reasoning_levels);
                assert!(model.name.contains("A3B"));
                if model.id == CASCADE_ID {
                    assert!(model.name.contains("NVIDIA Nemotron Labs Cascade 3"));
                    assert!(!model.images);
                    assert_eq!(
                        model.thinking_levels,
                        [ReasoningLevel::Off, ReasoningLevel::High]
                    );
                }
            }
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
        let catalog = omlx.test_catalog();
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
        let [model] = &llama.test_catalog().models[..] else {
            panic!("one model");
        };
        // The request output limit is an eighth of a small window, below
        // the 8,192 the backend allows.
        assert_eq!(
            (model.context_tokens, model.output_tokens, model.images),
            (32_768, 4_096, true)
        );
    }

    /// A chat without a model of its own uses the saved default model at
    /// its next turn once the daemon lists it, with no restart; a chat that
    /// chose a model keeps it.
    #[test]
    fn a_chat_without_its_own_model_follows_the_saved_default() {
        let mut inference = inference(vec![
            chat_model("qwen4-abliterated", "oMLX", true),
            chat_model("qwen4-standard", "oMLX", true),
        ]);
        let view = inference.view();
        let unset = ChatModelPreferences::default();
        let chosen = ChatModelPreferences {
            model: Some("qwen4-abliterated".into()),
            ..ChatModelPreferences::default()
        };
        assert_eq!(inference.selection(&view, &unset).0.id, "qwen4-abliterated");
        inference.default_model = Some("qwen4-standard".into());
        assert_eq!(inference.selection(&view, &unset).0.id, "qwen4-standard");
        assert_eq!(
            inference.selection(&view, &chosen).0.id,
            "qwen4-abliterated"
        );
        // A default the daemon does not list leaves the first model.
        inference.default_model = Some("qwen4-other".into());
        assert_eq!(inference.selection(&view, &unset).0.id, "qwen4-abliterated");
    }

    #[tokio::test]
    async fn memory_review_uses_the_parent_models_image_support_and_context() {
        async fn context(chat: &ChatInference, parent: SessionId) -> (u64, bool) {
            let ReviewContext::Ready { policy, images, .. } =
                chat.review_context(parent, false).await.unwrap()
            else {
                panic!("expected a local review")
            };
            assert!(!policy.replay_thinking);
            assert!(policy.external_trigger.is_none());
            (policy.context_window, images.is_some())
        }

        let (journal, parent) = journal_with_chat().await;
        let mut chat = inference(vec![
            ChatModel {
                images: true,
                ..chat_model("vision", "fixture", true)
            },
            ChatModel {
                images: false,
                ..chat_model("text", "fixture", true)
            },
        ]);
        chat.journal = journal;
        let (limit, ceiling) = chat.context_ceilings(parent).await.unwrap();
        assert_eq!(context(&chat, parent).await, (ceiling, true));
        chat.default_model = Some("text".into());
        assert_eq!(context(&chat, parent).await, (ceiling, false));
        chat.default_model = Some("vision".into());
        let preferences = ChatModelPreferences {
            model: Some("text".into()),
            context_tokens: Some(65_536),
            ..ChatModelPreferences::default()
        };
        chat.journal
            .call(move |store| store.set_chat_model_preferences(parent, preferences, 2))
            .await
            .unwrap();
        assert_eq!(
            chat.context_ceilings(parent).await.unwrap(),
            (limit, 65_536)
        );
        assert_eq!(context(&chat, parent).await, (65_536, false));
    }

    #[test]
    fn a_side_agent_override_survives_model_switches_until_reset() {
        let inference = inference(vec![
            chat_model("qwen", "oMLX", true),
            chat_model("plain", "OpenAI-compatible", false),
        ]);
        let mut preferences = ChatModelPreferences::default();
        inference
            .apply(
                &mut preferences,
                ChatModelChange::Batch(vec![
                    ChatModelChange::EncourageSideAgents(Some(false)),
                    ChatModelChange::Model("plain".into()),
                ]),
            )
            .unwrap();
        assert_eq!(preferences.encourage_side_agents, Some(false));
        for value in [Some(true), None] {
            inference
                .apply(
                    &mut preferences,
                    ChatModelChange::EncourageSideAgents(value),
                )
                .unwrap();
            assert_eq!(preferences.encourage_side_agents, value);
            assert_eq!(preferences.model.as_deref(), Some("plain"));
        }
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
        // A scoped level is kept as the requested level, even one its model
        // lacks, because it is clamped where it applies.
        let requested = BTreeMap::from([
            ("off-only".into(), ThinkingLevel::Max),
            ("plain".into(), ThinkingLevel::Medium),
            ("qwen".into(), ThinkingLevel::Minimal),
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
                    ("off-only".into(), ThinkingLevel::Off),
                    ("qwen".into(), ThinkingLevel::Low),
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
                    ThinkingLevel::High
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

    /// The resolution: the chat's own level, then the level saved for the
    /// model, then the saved default, then the backend's, each clamped to
    /// the model's levels.
    #[test]
    fn levels_come_from_the_chat_then_the_saved_levels_then_the_backend_clamped() {
        let two = ChatModel {
            thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::Low],
            ..chat_model("two", "OpenAI-compatible", false)
        };
        let models = vec![
            chat_model("qwen", "oMLX", true),
            two,
            chat_model("plain", "OpenAI-compatible", false),
        ];
        // The level shown for the chat, and the level it gets without its
        // own.
        let resolve = |inference: &ChatInference, model: &str, own: Option<ReasoningLevel>| {
            let preferences = ChatModelPreferences {
                model: Some(model.into()),
                thinking: own,
                ..ChatModelPreferences::default()
            };
            let state = inference.state(SessionId::new(), preferences);
            (state.display.thinking, state.default_thinking)
        };
        let shown = |own: &str, default: Option<ReasoningLevel>| (own.to_owned(), default);
        let saved = |thinking: ThinkingPreferences| ChatInference {
            thinking: Arc::new(thinking),
            ..inference(models.clone())
        };
        use ReasoningLevel::{High, Low, Off, Xhigh};

        // Without saved levels the backend's high is clamped: a model
        // without it gets the nearest level below, not its first level.
        let backend = saved(ThinkingPreferences::default());
        assert_eq!(resolve(&backend, "qwen", None), shown("high", Some(High)));
        assert_eq!(resolve(&backend, "two", None), shown("low", Some(Low)));
        assert_eq!(resolve(&backend, "plain", None), shown("off", None));
        // The chat's own level is clamped too.
        assert_eq!(
            resolve(&backend, "two", Some(Xhigh)),
            shown("low", Some(Low))
        );
        assert_eq!(resolve(&backend, "plain", Some(Xhigh)), shown("off", None));

        // A saved default replaces the backend's, clamped upward first.
        let medium = saved(ThinkingPreferences {
            default: Some(ThinkingLevel::Medium),
            ..ThinkingPreferences::default()
        });
        assert_eq!(resolve(&medium, "qwen", None), shown("high", Some(High)));
        assert_eq!(resolve(&medium, "two", None), shown("low", Some(Low)));
        let minimal = saved(ThinkingPreferences {
            default: Some(ThinkingLevel::Minimal),
            ..ThinkingPreferences::default()
        });
        assert_eq!(resolve(&minimal, "qwen", None), shown("low", Some(Low)));
        // The chat's own level still comes first.
        assert_eq!(
            resolve(&minimal, "qwen", Some(Off)),
            shown("off", Some(Low))
        );

        // A level saved for a model comes before the default, and a value
        // that is not one of the seven levels is ignored.
        let per_model = saved(ThinkingPreferences {
            default: Some(ThinkingLevel::Max),
            models: BTreeMap::from([
                ("two".into(), "off".into()),
                ("qwen".into(), "turbo".into()),
            ]),
        });
        assert_eq!(resolve(&per_model, "two", None), shown("off", Some(Off)));
        assert_eq!(
            resolve(&per_model, "qwen", None),
            shown("xhigh", Some(Xhigh))
        );
        assert_eq!(
            resolve(&per_model, "two", Some(Low)),
            shown("low", Some(Off))
        );

        // Without a backend default a model starts at its first level.
        let first = ChatInference {
            default_reasoning: None,
            ..backend.clone()
        };
        assert_eq!(resolve(&first, "qwen", None), shown("off", Some(Off)));
        assert_eq!(resolve(&first, "two", Some(Xhigh)), shown("low", Some(Off)));

        // The marked global default is the saved default as saved, else
        // the backend's, whatever the chat's model offers.
        let marked = |inference: &ChatInference| {
            inference
                .state(SessionId::new(), ChatModelPreferences::default())
                .thinking_default
        };
        assert_eq!(marked(&backend).as_deref(), Some("high"));
        assert_eq!(marked(&medium).as_deref(), Some("medium"));
        assert_eq!(marked(&per_model).as_deref(), Some("max"));
        assert_eq!(marked(&first), None);
    }

    /// The upstream `_getThinkingLevelForModelSwitch`: a level saved for the new
    /// model, or a saved default, replaces the chat's own level, unless the
    /// same change sets one. Otherwise the chat keeps its level, stored
    /// clamped as the upstream `setThinkingLevel` stores it.
    #[test]
    fn a_model_switch_takes_the_saved_level_for_the_new_model() {
        let models = vec![
            chat_model("qwen", "oMLX", true),
            chat_model("other", "oMLX", true),
            chat_model("plain", "OpenAI-compatible", false),
            ChatModel {
                thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::Low],
                ..chat_model("two", "OpenAI-compatible", false)
            },
        ];
        let saved = |thinking: ThinkingPreferences| ChatInference {
            thinking: Arc::new(thinking),
            ..inference(models.clone())
        };
        let own = ChatModelPreferences {
            model: Some("qwen".into()),
            thinking: Some(ReasoningLevel::Xhigh),
            ..ChatModelPreferences::default()
        };
        let apply = |inference: &ChatInference, change| {
            let mut preferences = own.clone();
            inference.apply(&mut preferences, change).unwrap();
            preferences
        };
        let switch = |id: &str| ChatModelChange::Model(id.into());
        // The chat's level after switching through `ids` in turn.
        let through = |inference: &ChatInference, ids: &[&str]| {
            let mut preferences = own.clone();
            for id in ids {
                inference.apply(&mut preferences, switch(id)).unwrap();
            }
            preferences.thinking
        };

        // Without saved levels the chat keeps its own, stored clamped, so
        // the next switch starts from the clamped level; a model
        // without levels leaves `off`.
        let backend = saved(ThinkingPreferences::default());
        assert_eq!(
            apply(&backend, switch("other")).thinking,
            Some(ReasoningLevel::Xhigh)
        );
        assert_eq!(through(&backend, &["two"]), Some(ReasoningLevel::Low));
        assert_eq!(
            through(&backend, &["two", "qwen"]),
            Some(ReasoningLevel::Low)
        );
        assert_eq!(through(&backend, &["plain"]), Some(ReasoningLevel::Off));
        assert_eq!(
            through(&backend, &["plain", "qwen"]),
            Some(ReasoningLevel::Off)
        );
        // A chat without its own level keeps following the defaults.
        let mut follows = ChatModelPreferences::default();
        backend.apply(&mut follows, switch("two")).unwrap();
        assert_eq!(follows.thinking, None);

        // A level saved for the new model replaces it; a model without one
        // keeps it, and so does a value that is not one of the seven levels.
        let per_model = saved(ThinkingPreferences {
            default: None,
            models: BTreeMap::from([
                ("other".into(), "low".into()),
                ("qwen".into(), "turbo".into()),
            ]),
        });
        let switched = apply(&per_model, switch("other"));
        assert_eq!(
            (switched.model.as_deref(), switched.thinking),
            (Some("other"), None)
        );
        assert_eq!(
            per_model.state(SessionId::new(), switched).display.thinking,
            "low"
        );
        assert_eq!(
            apply(&per_model, switch("qwen")).thinking,
            Some(ReasoningLevel::Xhigh)
        );

        // A saved default replaces it on every model with levels, as
        // upstream applies the default on every model change. A model without levels
        // leaves `off`, as the default is clamped there, and the next switch
        // takes the default again.
        let default = saved(ThinkingPreferences {
            default: Some(ThinkingLevel::Low),
            ..ThinkingPreferences::default()
        });
        assert_eq!(apply(&default, switch("qwen")).thinking, None);
        assert_eq!(
            apply(&default, switch("plain")).thinking,
            Some(ReasoningLevel::Off)
        );
        assert_eq!(through(&default, &["plain", "other"]), None);

        // A level in the same batch is kept, before or after the model.
        assert_eq!(
            apply(
                &default,
                ChatModelChange::Batch(vec![
                    switch("other"),
                    ChatModelChange::Thinking(ReasoningLevel::Off),
                ])
            )
            .thinking,
            Some(ReasoningLevel::Off)
        );
        assert_eq!(
            apply(
                &default,
                ChatModelChange::Batch(vec![
                    ChatModelChange::Thinking(ReasoningLevel::High),
                    switch("other"),
                ])
            )
            .thinking,
            Some(ReasoningLevel::High)
        );
        // Other changes in the batch do not count as a level.
        assert_eq!(
            apply(
                &default,
                ChatModelChange::Batch(vec![switch("other"), ChatModelChange::Context(None)])
            )
            .thinking,
            None
        );
        // Changes without a model leave the level alone.
        assert_eq!(
            apply(&default, ChatModelChange::Context(None)).thinking,
            Some(ReasoningLevel::Xhigh)
        );
    }

    /// A chat's model state reports, for each other model with levels, the
    /// level a switch to it without a level gives, so the `/model` panel can
    /// preview it.
    #[test]
    fn the_state_reports_the_level_each_switch_gives() {
        use ReasoningLevel::{High, Low, Off, Xhigh};
        let models = vec![
            chat_model("qwen", "oMLX", true),
            chat_model("other", "oMLX", true),
            chat_model("plain", "OpenAI-compatible", false),
            ChatModel {
                thinking_levels: vec![Off, Low],
                ..chat_model("two", "OpenAI-compatible", false)
            },
        ];
        let saved = |thinking: ThinkingPreferences| ChatInference {
            thinking: Arc::new(thinking),
            ..inference(models.clone())
        };
        let preferences = |model: &str, thinking| ChatModelPreferences {
            model: Some(model.into()),
            thinking,
            ..ChatModelPreferences::default()
        };
        let reported = |inference: &ChatInference, model: &str, own| {
            inference
                .state(SessionId::new(), preferences(model, own))
                .switch_thinking
        };

        let backend = saved(ThinkingPreferences::default());
        assert_eq!(
            reported(&backend, "qwen", Some(Xhigh)),
            BTreeMap::from([("other".into(), Xhigh), ("two".into(), Low)])
        );
        assert_eq!(
            reported(&backend, "plain", None),
            BTreeMap::from([
                ("qwen".into(), High),
                ("other".into(), High),
                ("two".into(), Low),
            ])
        );
        let default = saved(ThinkingPreferences {
            default: Some(ThinkingLevel::Low),
            models: BTreeMap::from([("two".into(), "off".into())]),
        });
        assert_eq!(
            reported(&default, "qwen", Some(High)),
            BTreeMap::from([("other".into(), Low), ("two".into(), Off)])
        );

        // Each value is what the switch gives.
        for inference in [&backend, &default] {
            for current in ["qwen", "plain", "two"] {
                for own in [None, Some(Off), Some(Low), Some(High), Some(Xhigh)] {
                    let expected = models
                        .iter()
                        .filter(|target| target.id != current)
                        .filter_map(|target| {
                            let mut switched = preferences(current, own);
                            inference
                                .apply(&mut switched, ChatModelChange::Model(target.id.clone()))
                                .unwrap();
                            Some((
                                target.id.clone(),
                                inference.selection(&inference.view(), &switched).1?,
                            ))
                        })
                        .collect::<BTreeMap<_, _>>();
                    assert_eq!(
                        reported(inference, current, own),
                        expected,
                        "{current} {own:?}"
                    );
                }
            }
        }
    }

    /// A count a turn kept for the default model under the daemon's base
    /// and the same custom prompt replaces the estimate of what every chat
    /// carries; a count of another model or custom prompt does not.
    #[test]
    fn choices_and_budgets_use_the_count_of_the_configured_prompt() {
        let config = ExecutionConfig::qwen(
            "http://127.0.0.1:1/v1/chat/completions",
            "fixture",
            std::env::current_exe().unwrap(),
            65_536,
            4_096,
        )
        .unwrap();
        // About 72,000 estimated tokens: more than the window holds.
        let custom = "Keep this project rule. ".repeat(7_000);
        let tools = NativeTools::new();
        let (estimate, counted) = config.fixed_context_costs(&tools, &custom);
        assert!(
            !counted && estimate.prompt_and_tools() > 65_536,
            "{estimate:?}"
        );
        let estimated = ContextChoices::new(&config, &tools, &custom, config.policy);
        assert_eq!(*estimated.choices, [65_536]);
        let view = estimated.view(65_536).unwrap();
        assert_eq!(
            (view.fixed_tokens, view.fixed_counted),
            (Some(estimate.prompt_and_tools()), false)
        );

        let state = |custom: &str| {
            SystemState::new(
                config.base_system_prompt.clone(),
                vec![(
                    quip_agent::context::CUSTOM_PROMPT_SECTION.into(),
                    custom.into(),
                )],
                tools.definitions(),
            )
        };
        let keep = |model: &str, custom: &str, tokens| {
            config.system_tokens.insert(
                compaction::SystemKey::new(model, &state(custom)),
                ConfiguredPrompt::of(&state(custom)),
                tokens,
            );
        };
        keep("other-model", &custom, 1_000);
        keep("fixture", "A shorter prompt.", 2_000);
        assert!(!config.fixed_context_costs(&tools, &custom).1);
        keep("fixture", &custom, 20_000);
        let (fixed, counted) = config.fixed_context_costs(&tools, &custom);
        assert!(counted);
        assert_eq!(fixed, estimate.with_counted_prompt(20_000));
        // 20,000 tokens fit below a 32K ceiling's 24,576-token trigger.
        let measured = ContextChoices::new(&config, &tools, &custom, config.policy);
        assert_eq!(*measured.choices, [32_768, 65_536]);
        let view = measured.view(32_768).unwrap();
        assert_eq!(
            (view.fixed_tokens, view.fixed_counted, view.trigger_tokens),
            (Some(20_000), true, 24_576)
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
            llama.fixed_context_costs(&NativeTools::new(), "").0.total()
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
        let (fixed, counted) = config.fixed_context_costs(&NativeTools::new(), "");
        assert!(!counted);
        let fixed = fixed.total();
        let schemas = |tools| {
            FixedContextCosts::from_system(&SystemState::new("", Vec::new(), tools), 0, 0)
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
        let choices = ContextChoices::new(&config, &NativeTools::new(), "", config.policy);
        assert_eq!(choices.choices.first(), Some(&MINIMUM_CONTEXT_CHOICE));
        assert_eq!(choices.choices.last(), Some(&1_048_576));
        assert_eq!(choices.effective(None), 1_048_576);
        assert_eq!(choices.effective(Some(65_536)), 65_536);
        assert_eq!(choices.effective(Some(2_097_152)), 1_048_576);
    }

    /// A journal over an in-memory store with one chat, which `route`
    /// reads its preferences from.
    pub(super) async fn journal_with_chat() -> (JournalHandle, SessionId) {
        let (sender, mut jobs) = tokio::sync::mpsc::channel::<crate::journal::Job>(8);
        std::thread::spawn(move || {
            let mut store = quip_store::Store::in_memory().unwrap();
            while let Some(job) = jobs.blocking_recv() {
                job(&mut store);
            }
        });
        let journal = JournalHandle::new(sender);
        let session = SessionId::new();
        journal
            .call(move |store| {
                store.execute(
                    &CommandRequest::new(Command::CreateSession {
                        id: session,
                        branch_id: BranchId::new(),
                        parent_id: None,
                        cwd: "/project".into(),
                        name: "Codex".into(),
                        environment: None,
                        tools: None,
                    }),
                    1,
                )
            })
            .await
            .unwrap();
        (journal, session)
    }

    pub(super) async fn pending_codex_chat(root: &tempfile::TempDir) -> (ChatInference, SessionId) {
        use quip_models::wire::codex_pipe::DaemonPresence;
        let home = root.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let catalog = root.path().join("catalog.json");
        std::fs::write(
            &catalog,
            serde_json::json!({"models": [{
                "slug": "gpt-5.5", "display_name": "GPT-5.5", "context_window": 272_000,
                "visibility": "list", "priority": 1, "supported_in_api": true,
            }]})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!("model_catalog_json = {catalog:?}\nmodel = \"gpt-5.5\"\n"),
        )
        .unwrap();
        let providers = Arc::new(ExternalProviders::with_state(&root.path().join("state")));
        providers.fake_codex_daemon(Some(DaemonPresence::Running), None);
        let mut settings = ProvidersSettings::default();
        settings.codex.enabled = crate::settings::ProviderEnabled::On;
        let external = ExternalChat {
            providers,
            environment: ChatEnvironment::stored(
                EnvironmentId::new(),
                root.path().to_owned(),
                vec![
                    ("CODEX_HOME".into(), home.clone().into()),
                    ("PATH".into(), "/nonexistent".into()),
                ],
            ),
            settings: ProvidersSource::Fixed(Arc::new(settings)),
        };
        let (journal, session) = journal_with_chat().await;
        let inference = ChatInference {
            journal,
            ..inference(vec![chat_model("qwen", "oMLX", true)])
        }
        .with_external(Some(external));
        (inference, session)
    }

    #[tokio::test]
    async fn memory_review_does_not_open_a_login_or_change_the_parent_model() {
        let root = tempfile::tempdir().unwrap();
        let (mut chat, parent) = pending_codex_chat(&root).await;
        let id = "codex/gpt-5.5";
        let preferences = ChatModelPreferences {
            model: Some(id.into()),
            ..ChatModelPreferences::default()
        };
        chat.journal
            .call(move |store| store.set_chat_model_preferences(parent, preferences, 2))
            .await
            .unwrap();
        assert!(matches!(
            chat.review_context(parent, true).await.unwrap(),
            ReviewContext::Unavailable
        ));
        let listing = chat.external.take().unwrap().codex();
        assert!(listing.model(id).is_some());
        assert_eq!(listing.status().transport.unwrap().kind, "codex_login");
        // The saved provider is now absent. The local default cannot
        // stand in for it. An actual local row with the same ID can.
        assert!(matches!(
            chat.review_context(parent, true).await.unwrap(),
            ReviewContext::Unavailable
        ));
        chat.models = vec![chat_model(id, "fixture", true)].into();
        let ReviewContext::Ready { policy, .. } = chat.review_context(parent, true).await.unwrap()
        else {
            panic!("expected the matching local row")
        };
        assert!(policy.external_trigger.is_none());
    }

    /// Listing a chat's models and routing its local model never connect
    /// to the user's Codex daemon; only a request for a Codex model reads
    /// the login through it (CP §3.1, §3.4). The daemon's socket looks
    /// present, but under the temporary home nothing answers, so a read
    /// fails before any connect and says so.
    #[tokio::test]
    async fn only_a_request_for_a_codex_model_reads_the_login_through_the_daemon() {
        let root = tempfile::tempdir().unwrap();
        let (inference, session) = pending_codex_chat(&root).await;
        let external = inference.external.as_ref().unwrap();
        let login = || {
            let status = external.codex().status();
            (
                status.code,
                status.transport.map(|transport| transport.kind),
            )
        };
        let waiting = (String::new(), Some("codex_login".to_owned()));

        // The listing names the Codex model, read from files only.
        let state = inference.state(session, ChatModelPreferences::default());
        assert!(
            state.models.iter().any(|model| model.id == "codex/gpt-5.5"),
            "{:?}",
            state.models
        );
        assert_eq!(login(), waiting);
        // The local model routes without a look at the daemon.
        match inference.route(session, None, false).await.unwrap() {
            Routing::Ready(route) => assert_eq!(route.provider.model(), "qwen"),
            Routing::Blocked(reason) => panic!("{reason}"),
        }
        assert_eq!(login(), waiting);

        // A request for the Codex model reads the login first.
        inference
            .journal
            .call(move |store| {
                store.set_chat_model_preferences(
                    session,
                    ChatModelPreferences {
                        model: Some("codex/gpt-5.5".into()),
                        ..ChatModelPreferences::default()
                    },
                    2,
                )
            })
            .await
            .unwrap();
        let Routing::Blocked(reason) = inference.route(session, None, false).await.unwrap() else {
            panic!("no daemon answers");
        };
        assert!(reason.contains("codex.pipe_daemon_not_running"), "{reason}");
        assert_eq!(login(), ("codex.pipe_daemon_not_running".into(), None));
    }

    fn configured_providers(
        root: &tempfile::TempDir,
    ) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        let home = root.path().join("home");
        let codex_home = root.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&codex_home).unwrap();
        let catalog = root.path().join("catalog.json");
        std::fs::write(
            &catalog,
            serde_json::json!({"models": [{
                "slug": "gpt-5.5", "display_name": "GPT-5.5", "context_window": 272_000,
                "visibility": "list", "priority": 1, "supported_in_api": true,
            }, {
                "slug": "gpt-text", "display_name": "Text", "context_window": 272_000,
                "visibility": "list", "priority": 2, "supported_in_api": true,
                "input_modalities": ["text"],
            }]})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            codex_home.join("config.toml"),
            format!(
                "model_catalog_json = {catalog:?}\nmodel = \"gpt-5.5\"\n\
                 model_provider = \"gateway\"\n\
                 [model_providers.gateway]\nname = \"Gateway\"\n\
                 base_url = \"http://127.0.0.1:9/v1\"\nenv_key = \"GATEWAY_KEY\"\n\
                 wire_api = \"responses\"\n"
            ),
        )
        .unwrap();
        vec![
            ("HOME".into(), home.into()),
            ("CODEX_HOME".into(), codex_home.into()),
            ("PATH".into(), "/nonexistent".into()),
            ("ANTHROPIC_API_KEY".into(), "sk-ant-test-key".into()),
            ("GATEWAY_KEY".into(), "gateway-test-key".into()),
        ]
    }

    fn provider_chat(
        root: &tempfile::TempDir,
        variables: Vec<(std::ffi::OsString, std::ffi::OsString)>,
        local: &str,
    ) -> ChatInference {
        let external = ExternalChat {
            providers: Arc::new(ExternalProviders::with_state(&root.path().join("state"))),
            environment: ChatEnvironment::stored(
                EnvironmentId::new(),
                root.path().to_owned(),
                variables,
            ),
            settings: ProvidersSource::Fixed(Arc::new(ProvidersSettings::default())),
        };
        inference(vec![chat_model(local, "oMLX", true)]).with_external(Some(external))
    }

    #[tokio::test]
    async fn memory_review_uses_each_external_window_counter_and_image_profile() {
        use quip_agent::context::counters::count_message;

        let root = tempfile::tempdir().unwrap();
        let mut chat = provider_chat(&root, configured_providers(&root), "qwen");
        let (journal, parent) = journal_with_chat().await;
        chat.journal = journal;
        chat.context.policy = chat.context.policy.with_overrides(ContextOverrides {
            keep_recent: Some(1_234),
            ..Default::default()
        });
        let message = Message::text(Role::User, "review".repeat(512));
        for (id, ceiling, counter, profile) in [
            (
                "claude/claude-opus-5-5",
                200_000,
                TokenCounter::ClaudeEstimate,
                Some(ImageTokenProfile::AnthropicHighRes),
            ),
            (
                "codex/gpt-5.5",
                131_072,
                TokenCounter::OpenAiEstimate,
                Some(ImageTokenProfile::OpenAiResponses),
            ),
            (
                "codex/gpt-text",
                131_072,
                TokenCounter::OpenAiEstimate,
                None,
            ),
        ] {
            let mut preferences = chat.preferences(parent).await.unwrap();
            preferences.model = Some(id.into());
            preferences.context_tokens = Some(65_536);
            preferences.context_by_model.insert(id.into(), ceiling);
            chat.journal
                .call(move |store| store.set_chat_model_preferences(parent, preferences, 2))
                .await
                .unwrap();
            let ReviewContext::Ready {
                policy,
                estimator,
                images,
            } = chat.review_context(parent, false).await.unwrap()
            else {
                panic!("expected a review on {id}")
            };
            assert_eq!(policy.context_window, ceiling);
            assert!(policy.external_trigger.is_some());
            assert_eq!(policy.keep_recent_tokens, 1_234);
            assert!(!policy.replay_thinking);
            assert_eq!(images, profile);
            assert_eq!(
                estimator.message_tokens(&message),
                count_message(counter, &message)
            );
        }
    }

    /// With the default settings a configured Claude and Codex are listed
    /// beside the local model, but the chat stays on the local model, even
    /// when every local row is hidden behind a reserved prefix; an
    /// unconfigured provider lists nothing and hides nothing.
    #[tokio::test]
    async fn default_settings_list_claude_and_codex_but_select_the_local_model() {
        let root = tempfile::tempdir().unwrap();
        let configured = configured_providers(&root);
        let home = root.path().join("home");
        let chat = |variables, local: &str| provider_chat(&root, variables, local);
        let (journal, session) = journal_with_chat().await;

        let inference = chat(configured.clone(), "qwen");
        let state = inference.state(session, ChatModelPreferences::default());
        let ids: Vec<&str> = state.models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids[0], "qwen", "{ids:?}");
        assert!(
            ids.iter().any(|id| id.starts_with(CLAUDE_PREFIX)),
            "{ids:?}"
        );
        assert!(ids.contains(&"codex/gpt-5.5"), "{ids:?}");
        assert_eq!(state.display.model, "qwen");

        let view = inference.view();
        for name in ["codex", "gpt-5.5", "codex/gpt-5.5"] {
            let args = serde_json::from_value(serde_json::json!({
                "objective": "Review the plan",
                "model": name,
                "context": "full"
            }))
            .unwrap();
            let child = inference
                .select_child(&view, &state.preferences, "qwen", &args)
                .unwrap();
            assert_eq!(child.model, "codex/gpt-5.5");
            assert_eq!(
                child.preferences.context_by_model[&child.model],
                view.codex_model(&child.model).unwrap().row.context_tokens
            );
            assert!(child.external);
        }

        // A detected provider's prefix never hides the only local model,
        // which stays the chat's default.
        let reserved = chat(configured.clone(), "claude/local");
        let state = reserved.state(session, ChatModelPreferences::default());
        let ids: Vec<&str> = state.models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids[0], "claude/local", "{ids:?}");
        assert!(ids.len() > 2, "{ids:?}");
        assert_eq!(state.display.model, "claude/local");

        // Nothing configured: nothing listed, the local `claude/` row kept.
        let bare = chat(
            vec![
                ("HOME".into(), home.into()),
                ("CODEX_HOME".into(), root.path().join("missing").into()),
                ("PATH".into(), "/nonexistent".into()),
            ],
            "claude/local",
        );
        let state = bare.state(session, ChatModelPreferences::default());
        let ids: Vec<&str> = state.models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["claude/local"]);
        assert_eq!(state.display.model, "claude/local");

        // A kept local row named exactly like a listed Claude row: one row,
        // the local one, which the chat selects and routes locally.
        let listed = chat(configured.clone(), "qwen")
            .state(session, ChatModelPreferences::default())
            .models
            .into_iter()
            .find(|model| model.id.starts_with(CLAUDE_PREFIX))
            .unwrap()
            .id;
        let colliding = ChatInference {
            journal,
            ..chat(configured, &listed)
        };
        let state = colliding.state(session, ChatModelPreferences::default());
        let same: Vec<&ChatModel> = state
            .models
            .iter()
            .filter(|model| model.id == listed)
            .collect();
        assert_eq!(same.len(), 1, "{:?}", state.models);
        assert!(same[0].external.is_none(), "{:?}", same[0]);
        assert_eq!(state.display.model, listed);
        match colliding.route(session, None, false).await.unwrap() {
            Routing::Ready(route) => {
                assert!(
                    !matches!(route.provider, quip_models::ModelProvider::Anthropic(_)),
                    "{:?}",
                    route.provider
                );
                assert_eq!(route.provider.model(), listed);
            }
            Routing::Blocked(reason) => panic!("{reason}"),
        }
    }

    /// A chat whose saved model is a Claude one waits for Claude Code's
    /// answer about its login when a listing went on without it, and
    /// routes; the listing itself waited at most a second and showed no
    /// Claude row meanwhile.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_claude_chat_routes_after_a_slow_login_answer() {
        const FAKE_CLAUDE: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/fake-cli/claude"
        );
        const AUTH: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/claude-2.1.341/auth-status/claude-ai.json"
        );
        if !std::path::Path::new(FAKE_CLAUDE).exists() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        for dir in ["fast", "slow", "home", "config", "state"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        use std::os::unix::fs::PermissionsExt;
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::copy(FAKE_CLAUDE, root.path().join("fast/claude")).unwrap();
        std::fs::write(
            root.path().join("slow/claude"),
            format!(
                "#!/bin/sh\nif [ \"$1\" = auth ]; then sleep 2; fi\nexec {FAKE_CLAUDE:?} \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(root.path().join("slow/claude"), executable).unwrap();
        let scratch = tempfile::Builder::new()
            .prefix("qrs")
            .tempdir_in("/tmp")
            .unwrap();
        let environment = |bin: &str| {
            ChatEnvironment::stored(
                EnvironmentId::new(),
                root.path().join("home"),
                [
                    (
                        "PATH",
                        format!("{}:/usr/bin:/bin", root.path().join(bin).display()),
                    ),
                    ("HOME", root.path().join("home").display().to_string()),
                    (
                        "CLAUDE_CONFIG_DIR",
                        root.path().join("config").display().to_string(),
                    ),
                    (
                        "CODEX_HOME",
                        root.path().join("missing").display().to_string(),
                    ),
                    ("FAKE_CLAUDE_AUTH", AUTH.to_owned()),
                ]
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
            )
        };
        let chat = |bin: &str, journal: Option<JournalHandle>| {
            let external = ExternalChat {
                providers: Arc::new(ExternalProviders::with_state_and_scratch(
                    &root.path().join("state"),
                    std::fs::canonicalize(scratch.path()).unwrap().join(bin),
                )),
                environment: environment(bin),
                settings: ProvidersSource::Fixed(Arc::new(ProvidersSettings::default())),
            };
            let base = inference(vec![chat_model("qwen", "oMLX", true)]);
            ChatInference {
                journal: journal.unwrap_or_else(|| base.journal.clone()),
                ..base
            }
            .with_external(Some(external))
        };
        let (journal, session) = journal_with_chat().await;
        // The subscription's first row, as a fast `claude` lists it.
        let id = chat("fast", None)
            .state(session, ChatModelPreferences::default())
            .models
            .into_iter()
            .find(|model| model.id.starts_with(CLAUDE_PREFIX))
            .expect("a Claude row")
            .id;

        let slow = chat("slow", Some(journal.clone()));
        let started = std::time::Instant::now();
        let state = slow.state(session, ChatModelPreferences::default());
        assert!(started.elapsed() < std::time::Duration::from_millis(1_800));
        assert!(
            !state
                .models
                .iter()
                .any(|model| model.id.starts_with(CLAUDE_PREFIX)),
            "{:?}",
            state.models
        );
        let saved = id.clone();
        journal
            .call(move |store| {
                store.set_chat_model_preferences(
                    session,
                    ChatModelPreferences {
                        model: Some(saved),
                        ..ChatModelPreferences::default()
                    },
                    2,
                )
            })
            .await
            .unwrap();
        match slow.route(session, None, false).await.unwrap() {
            Routing::Ready(route) => {
                assert!(matches!(
                    route.provider,
                    quip_models::ModelProvider::ClaudeSession(_)
                ));
            }
            Routing::Blocked(reason) => panic!("{reason}"),
        }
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

        pub(super) fn mac_host() -> HostFacts {
            HostFacts {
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
            }
        }

        /// A generation launched with the measurement `measured`, or with
        /// none.
        fn generation(measured: Option<u64>) -> (ManagedInference, Arc<GenerationCapacity>) {
            let target = CapacityTarget::omlx_with_maximum(
                &ManagedOmlxSettings::new("/fixture/python".into()),
                3,
                &mac_host(),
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
            let inference =
                ManagedInference::single(config.provider.clone(), Arc::new(OpenGate), None);
            (inference, Arc::new(GenerationCapacity::new(&config)))
        }

        #[test]
        fn static_rows_cap_every_ordinary_choice_and_keep_the_dedicated_profile_separate() {
            let mut config = config();
            config
                .staged_windows
                .insert("qwen4-abliterated".into(), FULL_CONTEXT_TOKENS);
            for window in [65_536, 131_072, 262_144] {
                config.capacity = ContextCapacity::configured(window);
                config.full_window = true;
                let generation = GenerationCapacity::new(&config);
                assert_eq!(generation.choices.limit, window);
                assert_eq!(generation.choices.normal, window);
                assert_eq!(generation.choices.choices.last(), Some(&window));
                assert_eq!(generation.choices.effective(Some(524_288)), window);
                assert_eq!(generation.choices.effective(None), window);
                assert!(generation.full_window);
            }
        }

        #[test]
        fn a_mac_pin_and_reserve_bound_an_estimate_above_the_recommendation() {
            let host = mac_host();
            let mut managed = ManagedOmlxSettings::new("/fixture/python".into());
            managed.instances = std::num::NonZeroU32::new(2);
            managed.context_tokens = Some(490_123);
            let model = catalog_entry(&managed.model).unwrap();
            for (reserve, offload, expected) in [
                (25, false, 490_123),
                (40, false, 425_984),
                (40, true, 490_123),
            ] {
                managed.os_reserve_percent = reserve;
                managed.qwen4_ple_ssd_offload = offload;
                let target = CapacityTarget::omlx(&managed, &host).unwrap();
                let receipt = CapacityReceipt::new(
                    target.profile.clone(),
                    180_224,
                    MEASURED_AT,
                    "fixture probe",
                );
                let capacity = target.resolve_lookup(ReceiptLookup::Matched(receipt));
                let window = managed.staged_window(model, 256 << 30, &capacity);
                assert_eq!(window, expected);
                let mut config = config();
                config.capacity = capacity;
                config.staged_windows.insert(model.id.into(), window);
                let generation = GenerationCapacity::new(&config);
                assert_eq!(generation.choices.effective(None), 180_224);
                assert_eq!(generation.choices.choices.last(), Some(&expected));
                assert!(generation.requires_full_window_swap(model.id));
            }
        }

        #[test]
        fn an_ordinary_measurement_above_the_half_window_survives_a_manual_pin() {
            let mut capacity = generation(Some(786_432)).1.capacity.clone();
            capacity.automatic = false;
            capacity.measurement_bounds_pin = false;
            capacity.limit = FULL_CONTEXT_TOKENS;
            assert_eq!(ordinary_limit(&capacity), 786_432);
        }

        #[test]
        fn shared_choices_round_trip_through_the_chat_and_model_catalog() {
            let mut config = config();
            let (backend, mut capacity) = generation(None);
            let model = Arc::get_mut(&mut capacity).unwrap();
            let max = 764 * 1024;
            model
                .choices
                .offer_shared(&model.capacity, config.policy, max);
            config.engine_routes = Some(Arc::new(EngineRoutes::launched(backend, capacity)));
            let mut chats = super::inference(config.chat_models.to_vec());
            chats.managed = config.engine_routes.clone();
            chats.context = ContextChoices::new(&config, &NativeTools::new(), "", config.policy);
            let mut prefs = ChatModelPreferences::default();
            let session = SessionId::new();
            for tokens in [524_288, max, 262_144] {
                chats
                    .apply(&mut prefs, ChatModelChange::Context(Some(tokens)))
                    .unwrap();
                assert_eq!(prefs.context_tokens, (tokens != 262_144).then_some(tokens));
                let state = chats.state(session, prefs.clone());
                assert_eq!(state.display.context_tokens, tokens);
                assert_eq!(state.context_limit, max);
                assert!(!state.context_conservative);
                assert!(state.context_hint.is_empty());
                assert_eq!(state.context_choices.last(), Some(&max));
                assert_eq!(
                    config.test_catalog().models[0].context,
                    state.models[0].context
                );
            }
            assert!(
                chats
                    .apply(&mut prefs, ChatModelChange::Context(Some(max + 1)))
                    .is_err()
            );
            assert_eq!(prefs.context_tokens, None);
        }

        #[test]
        fn measured_and_temporary_full_choices_follow_the_live_prompt_and_count_revision() {
            for temporary in [false, true] {
                let mut config = config();
                let ordinary = if temporary {
                    262_144
                } else {
                    FULL_CONTEXT_TOKENS
                };
                let (inference, mut capacity) = generation(Some(ordinary));
                Arc::get_mut(&mut capacity).unwrap().full_window = temporary;
                config.engine_routes = Some(Arc::new(EngineRoutes::launched(inference, capacity)));
                let tools = NativeTools::new();
                let check = |config: &ExecutionConfig, available| {
                    let mut chats = super::inference(config.chat_models.to_vec());
                    chats.managed = config.engine_routes.clone();
                    chats.context = ContextChoices::new(
                        config,
                        &tools,
                        &config.custom_system_prompt,
                        config.policy,
                    );
                    let mut prefs = ChatModelPreferences::default();
                    let state = chats.state(SessionId::new(), prefs.clone());
                    let catalog = config.test_catalog();
                    assert_eq!(catalog.models[0].context, state.models[0].context);
                    assert_eq!(
                        state.context_choices.contains(&FULL_CONTEXT_TOKENS),
                        available
                    );
                    assert_eq!(state.display.context_tokens, ordinary);
                    let request = ChatModelChange::Context(Some(FULL_CONTEXT_TOKENS));
                    assert_eq!(chats.apply(&mut prefs, request).is_ok(), available);
                };
                check(&config, true);
                let custom = "Keep this project rule.";
                let prompt = SystemState::new(
                    config.base_system_prompt.clone(),
                    vec![(
                        quip_agent::context::CUSTOM_PROMPT_SECTION.into(),
                        custom.into(),
                    )],
                    tools.definitions(),
                );
                let count = |config: &ExecutionConfig, tokens| {
                    let revision = config.system_tokens.revision();
                    config.system_tokens.insert(
                        compaction::SystemKey::new("qwen4-abliterated", &prompt),
                        ConfiguredPrompt::of(&prompt),
                        tokens,
                    );
                    assert_ne!(config.system_tokens.revision(), revision);
                };
                // A counted prompt may include additional project text.
                count(&config, FULL_CONTEXT_TOKENS);
                check(&config, true);
                config.custom_system_prompt = custom.into();
                check(&config, false);
                count(&config, 20_000);
                check(&config, true);
            }
        }

        #[tokio::test]
        async fn child_capacity_tracks_the_ordinary_model_without_waking_a_stopped_engine() {
            let (journal, session) = journal_with_chat().await;
            let (initial, capacity) = generation(None);
            let routes = Arc::new(EngineRoutes::launched(initial, capacity));
            let mut chat = inference(vec![]);
            chat.context.policy = config().policy;
            chat.managed = Some(routes.clone());
            chat.journal = journal;
            let status = chat
                .child_capacity(session, || quip_store::AgentPolicy::new("test".into()))
                .await
                .unwrap();
            assert_eq!(status["model"], "qwen4-abliterated");
            assert_eq!(
                chat.default_child_window("qwen4-abliterated"),
                Some(262_144)
            );
            assert_eq!(chat.default_child_window("unknown"), None);
            assert_eq!(status["default_window_tokens"], 262_144);
            assert_eq!(status["full_window_tokens"], 262_144);
            assert_eq!(status["chats_at_once"], 1);
            assert_eq!(status["waiting"], 0);
            assert_eq!(status["running"], 0);
            assert_eq!(status["fallback"], true);
            assert!(status["note"].as_str().unwrap().contains("quip probe"));
            routes.stopped();
            assert_eq!(chat.default_child_window("qwen4-abliterated"), None);
            let stopped = chat
                .child_capacity(session, || quip_store::AgentPolicy::new("test".into()))
                .await
                .unwrap();
            assert!(stopped["full_window_tokens"].is_null());
            assert!(stopped.get("running").is_none());
            assert!(stopped["note"].as_str().unwrap().contains("stopped"));
            assert!(!routes.is_available());
            let (replacement, capacity) = generation(Some(524_288));
            routes.relaunch(replacement, capacity);
            let measured = chat
                .child_capacity(session, || quip_store::AgentPolicy::new("test".into()))
                .await
                .unwrap();
            assert_eq!(measured["full_window_tokens"], 524_288);
            assert!(measured.get("fallback").is_none());
        }

        #[test]
        fn spawn_rechecks_a_prompt_saved_during_approval_without_changing_the_parent() {
            use crate::settings::{LiveSettings, Settings, SettingsBaseline, SettingsStore};
            let root = tempfile::tempdir().unwrap();
            let store = SettingsStore::open(root.path().join("config")).unwrap();
            let initial = store.initialize(Settings::default()).unwrap();
            let live = LiveSettings::new(SettingsBaseline::new(
                store.clone(),
                Some(initial.clone()),
                initial.settings.clone(),
            ));
            let cache = SavedContexts::new(&config(), Arc::new(NativeTools::new()));
            let before = live.current();
            let parent = cache.choices(
                before.generation,
                &before.custom_system_prompt,
                config().policy,
            );
            let (backend, capacity) = generation(Some(262_144));
            let routes = EngineRoutes::launched(backend, capacity);
            let minimum = |turn: &ContextChoices| {
                let mut policy = quip_store::AgentPolicy::new("alias".into());
                routes.child_grants(&mut policy, None, turn);
                let Some(quip_store::ContextGrantTable::Ready { minimum, .. }) =
                    policy.context_grants
                else {
                    panic!()
                };
                minimum
            };
            let original = minimum(&parent);
            let mut settings = initial.settings;
            settings.system_prompt = "Project rule. ".repeat(6_000);
            settings.context.reserve_tokens = Some(8_192);
            store.update(&initial.stamp, settings).unwrap();
            let child = cache.for_spawn(&live.current());
            assert_eq!(child.policy.overrides.reserve, Some(8_192));
            assert!(minimum(&child) > original);
            assert_eq!(minimum(&parent), original);
        }

        #[test]
        fn child_windows_use_each_models_latest_matching_prompt_count() {
            let primary = "qwen4-abliterated";
            let other = "qwen4-standard";
            let mut config = config();
            config.configure_chat_models("oMLX", [primary, other]);
            config.capacity = ContextCapacity::configured(262_144);
            config.other_capacity = vec![(other.into(), ContextCapacity::configured(262_144))];
            let backend = ManagedInference::serving(vec![
                (primary, config.provider.clone(), Arc::new(OpenGate)),
                (
                    other,
                    config.provider.clone().for_model(other),
                    Arc::new(OpenGate),
                ),
            ]);
            let routes =
                EngineRoutes::launched(backend, Arc::new(GenerationCapacity::new(&config)));
            let cache = SavedContexts::new(&config, Arc::new(NativeTools::new()));
            let choices = || cache.choices(1, "", automatic(FULL_CONTEXT_TOKENS, 32_768));
            let prompt = SystemState::new(&config.base_system_prompt, vec![], vec![]);
            let configured = ConfiguredPrompt::new(&config.base_system_prompt, "");
            let keep = |model, settings, tokens| {
                let key = compaction::SystemKey::with_settings(model, &prompt, settings);
                config.system_tokens.insert(key.clone(), configured, tokens);
                key
            };
            let floors = |turn: &ContextChoices| {
                let mut policy = quip_store::AgentPolicy::new(primary.into());
                routes.child_grants(&mut policy, Some(other), turn);
                [primary, other].map(|model| {
                    let quip_store::ContextGrantTable::Ready { minimum, .. } =
                        &policy.context_by_model[model]
                    else {
                        panic!()
                    };
                    let display = turn.for_managed_model(&routes, model);
                    assert_eq!(display.choices[0], *minimum);
                    *minimum
                })
            };
            let estimated = floors(&choices());
            keep(primary, "primary", 45_000);
            assert_eq!(floors(&choices()), [131_072, estimated[1]]);
            let larger = keep(other, "larger", 45_000);
            keep(other, "smaller", 8_000);
            let before = choices();
            assert_eq!(floors(&before), [131_072, 16_384]);
            assert_eq!(config.system_tokens.get(&larger), Some(45_000));
            assert_eq!(floors(&choices()), [131_072, 131_072]);
            assert_eq!(floors(&before), [131_072, 16_384]);
        }

        #[test]
        fn picker_child_windows_use_the_saved_prompt_and_ordinary_worker() {
            let model = "qwen4-abliterated";
            let (backend, measured) = generation(Some(65_536));
            let mut config = config();
            config.capacity = measured.capacity.clone();
            config.full_window = true;
            config.staged_windows.insert(model.into(), 150_000);
            let mut chat = inference(vec![]);
            chat.managed = Some(Arc::new(EngineRoutes::launched(
                backend,
                Arc::new(GenerationCapacity::new(&config)),
            )));
            chat.context.policy = config.policy;
            chat.context.fixed = prompt(8_000);
            let mut saved = chat.context.clone();
            saved.fixed = prompt(45_000);
            chat.saved_context = Some(Arc::new(saved));

            let session = SessionId::new();
            let state = chat.state(session, ChatModelPreferences::default());
            assert_eq!(state.display.context_tokens, 65_536);
            assert_eq!(state.context_limit, FULL_CONTEXT_TOKENS);
            let preview = state.models[0].local.unwrap().child_windows.unwrap();
            assert_eq!(preview.minimum, 131_072);
            assert_eq!(preview.automatic, None);
            assert_eq!(preview.maximum, 150_000);
            assert_eq!(chat.default_child_window(model), preview.automatic);
            let list = &chat.child_models()[0]["child_context"];
            assert_eq!(list["minimum_window_tokens"], preview.minimum);
            assert!(list["default_window_tokens"].is_null());
            assert_eq!(list["full_window_tokens"], preview.maximum);

            let mut rows = state.models;
            Arc::make_mut(chat.saved_context.as_mut().unwrap()).fixed = prompt(200_000);
            chat.set_child_windows(&mut rows);
            assert_eq!(rows[0].local.unwrap().child_windows, None);
            chat.saved_context = None;
            chat.set_child_windows(&mut rows);
            let current = rows[0].local.unwrap().child_windows.unwrap();
            assert_eq!(current.automatic, Some(65_536));
            assert_eq!(current.minimum, 16_384);
        }

        #[test]
        fn the_picker_reports_only_the_current_workers_request_plan() {
            let (backend, capacity) = generation(None);
            let routes = Arc::new(EngineRoutes::launched(backend, capacity));
            let mut chat = inference(vec![]);
            chat.managed = Some(routes.clone());
            let session = SessionId::new();
            let rows = || chat.state(session, ChatModelPreferences::default()).models;
            let plan = || rows()[0].local.unwrap().request_plan;
            let limit = Some(quip_types::RequestPlan::Limit { requests: 1 });
            assert_eq!(plan(), limit);
            let endpoint = inference(rows()).state(session, ChatModelPreferences::default());
            assert_eq!(endpoint.models[0].local.unwrap().request_plan, None);
            let before = routes.child_load_snapshot().unwrap();
            {
                let _hold = routes.hold_transition();
                assert_eq!(plan(), None);
            }
            assert_eq!(plan(), limit);
            let (replacement, capacity) = generation(Some(131_072));
            routes.relaunch(replacement, capacity);
            assert!(before.current("qwen4-abliterated", None).is_none());
            assert_eq!(plan(), limit);
            routes.drain_worker();
            assert_eq!(plan(), None);
            routes.stopped();
            assert_eq!(plan(), None);
        }

        #[test]
        fn picker_clears_stale_child_windows_without_a_serving_worker() {
            let (backend, capacity) = generation(None);
            let routes = Arc::new(EngineRoutes::launched(backend, capacity));
            let mut chat = inference(vec![]);
            chat.managed = Some(routes.clone());
            let session = SessionId::new();
            let mut rows = chat.state(session, ChatModelPreferences::default()).models;
            assert!(rows[0].local.unwrap().child_windows.is_some());

            let endpoint = inference(rows.clone()).state(session, ChatModelPreferences::default());
            assert_eq!(endpoint.models[0].local.unwrap().child_windows, None);
            let mut unserved = rows.clone();
            unserved[0].id = "installed-later".into();
            chat.set_child_windows(&mut unserved);
            assert_eq!(unserved[0].local.unwrap().child_windows, None);
            routes.stopped();
            chat.set_child_windows(&mut rows);
            assert_eq!(rows[0].local.unwrap().child_windows, None);
            assert!(!routes.is_available());
        }

        #[test]
        fn child_windows_and_registration_follow_prompt_changes_without_a_relaunch() {
            let (backend, capacity) = generation(Some(262_144));
            let routes = Arc::new(EngineRoutes::launched(backend, capacity));
            let mut chat = inference(vec![]);
            chat.managed = Some(routes.clone());
            chat.context.policy = automatic(FULL_CONTEXT_TOKENS, 32_768);
            for (tokens, floor) in [(8_000, 16_384), (45_000, 131_072), (8_000, 16_384)] {
                chat.context.fixed = prompt(tokens);
                let row = &chat.child_models()[0]["child_context"];
                assert_eq!(row["minimum_window_tokens"], floor);
                assert_eq!(row["full_window_tokens"], 262_144);
                let mut policy = quip_store::AgentPolicy::new("alias".into());
                routes.child_grants(&mut policy, None, chat.child_context());
                let quip_store::ContextGrantTable::Ready {
                    minimum, offered, ..
                } = policy.context_grants.unwrap()
                else {
                    panic!()
                };
                assert_eq!(minimum, floor);
                assert_eq!(offered.first(), Some(&floor));
                assert_eq!(offered.last(), Some(&262_144));
            }
        }

        #[test]
        fn child_grants_follow_the_published_generation_and_defer_while_stopped() {
            use quip_store::{AgentPolicy, ContextGrantTable};
            let (inference, capacity) = generation(Some(262_144));
            let routes = EngineRoutes::launched(inference, capacity);
            let config = config();
            let turn = ContextChoices::new(&config, &NativeTools::new(), "", config.policy);
            let grants = || {
                let mut policy = AgentPolicy::new("alias".into());
                routes.child_grants(&mut policy, None, &turn);
                assert!(policy.context_by_model.contains_key("qwen4-abliterated"));
                policy.context_grants.unwrap()
            };
            let ContextGrantTable::Ready {
                offered,
                full,
                minimum,
                model_limit,
                ..
            } = grants()
            else {
                panic!()
            };
            assert_eq!(full, 262_144);
            assert_eq!(model_limit, FULL_CONTEXT_TOKENS);
            assert_eq!(offered.first(), Some(&minimum));
            assert_eq!(offered.last(), Some(&full));
            routes.stopped();
            assert!(matches!(
                grants(),
                ContextGrantTable::Stopped {
                    model_limit: FULL_CONTEXT_TOKENS
                }
            ));
            let (inference, capacity) = generation(Some(524_288));
            routes.relaunch(inference, capacity);
            assert!(matches!(
                grants(),
                ContextGrantTable::Ready { full: 524_288, .. }
            ));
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
                tools: None,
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
            match chats.route(session, None, false).await.unwrap() {
                Routing::Ready(route) => {
                    Some((route.context_tokens.unwrap(), route.context_limit.unwrap()))
                }
                Routing::Blocked(_) => None,
            }
        }

        #[tokio::test]
        async fn a_previous_automatic_window_that_still_fits_matches_the_display_and_summary() {
            let (journal, session) = journal_with_chat().await;
            let (initial, capacity) = generation(Some(524_288));
            let routes = Arc::new(EngineRoutes::launched(initial, capacity));
            let config = config();
            let mut chat = inference(config.chat_models.to_vec());
            chat.context = ContextChoices::new(&config, &NativeTools::new(), "", config.policy);
            chat.managed = Some(routes.clone());
            chat.journal = journal;
            let run = Some(RunId::new());
            let Routing::Ready(route) = chat.route(session, run, false).await.unwrap() else {
                panic!("first assignment must run");
            };
            drop(route);
            let (backend, mut capacity) = generation(None);
            let model = Arc::get_mut(&mut capacity).unwrap();
            let max = 764 * 1024;
            model
                .choices
                .offer_shared(&model.capacity, config.policy, max);
            routes.relaunch(backend, capacity);
            let (prefs, observed) = chat.preferences_with_window(session).await.unwrap();
            let state = chat.state_with_window(session, prefs, observed.as_ref());
            assert_eq!(state.preferences.context_tokens, None);
            assert_eq!(state.display.context_tokens, 524_288);
            assert_eq!(state.context_limit, max);
            assert_eq!(
                chat.context_ceilings(session).await.unwrap(),
                (max, 524_288)
            );
            assert_eq!(routed(&chat, session).await, Some((524_288, max)));
        }

        #[tokio::test]
        async fn a_smaller_mac_probe_keeps_saved_choices_until_the_backend_caps_them() {
            let (journal, id) = journal_with_chat().await;
            let model = "qwen4-abliterated";
            let mut config = config();
            let (backend, initial) = generation(None);
            config.capacity = initial.capacity.clone();
            config.staged_windows.insert(model.into(), 872_448);
            let routes = Arc::new(EngineRoutes::launched(
                backend,
                Arc::new(GenerationCapacity::new(&config)),
            ));
            config.engine_routes = Some(routes.clone());
            let mut chat = inference(config.chat_models.to_vec());
            chat.context = ContextChoices::new(&config, &NativeTools::new(), "", config.policy);
            chat.managed = Some(routes.clone());
            chat.journal = journal.clone();
            assert_eq!(routed(&chat, id).await, Some((262_144, 872_448)));
            let mut prefs = chat.preferences(id).await.unwrap();
            chat.apply(&mut prefs, ChatModelChange::Context(Some(524_288)))
                .unwrap();
            let saved = journal
                .call(move |store| store.set_chat_model_preferences(id, prefs, 1))
                .await
                .unwrap();
            assert_eq!(saved.context_tokens, Some(524_288));

            let (backend, measured) = generation(Some(180_224));
            config.capacity = measured.capacity.clone();
            routes.relaunch(backend, Arc::new(GenerationCapacity::new(&config)));
            routes
                .health()
                .launched_other(None, model, &config.capacity);
            let row = &config.test_catalog().models[0];
            let choices = row.context.as_ref().unwrap();
            assert_eq!(choices.default, 180_224);
            assert!(choices.choices.contains(&choices.default));
            assert_eq!(choices.choices.last(), Some(&872_448));
            assert_eq!(config.daemon_display(None).now().context_tokens, 180_224);
            let Routing::Ready(route) = chat.route(id, None, false).await.unwrap() else {
                panic!("the saved window still fits");
            };
            assert_eq!(route.context_tokens, Some(524_288));
            let gate = route.gate.as_ref().unwrap();
            assert!(gate.report_backend_limit(400_000).unwrap());
            assert!(gate.check_dispatch().await.is_err());
            assert!(gate.reassign_before_send().is_some());
            drop(route);
            let capped = chat.state(id, saved.clone());
            assert_eq!(capped.context_limit, 400_000);
            assert_eq!(capped.models[0].context.as_ref().unwrap().default, 180_224);
            let expected = quip_types::ContextReduction {
                requested: 524_288,
                suggested: 400_000,
                model: model.into(),
                revision: saved.revision,
            };
            assert!(matches!(chat.route(id, None, false).await.unwrap(),
                Routing::Blocked(reason) if reason == expected.reason()));
            assert_eq!(chat.preferences(id).await.unwrap(), saved);
        }

        #[tokio::test]
        async fn a_mac_with_room_for_an_ordinary_full_window_needs_no_trial_or_swap() {
            let (journal, id) = journal_with_chat().await;
            let model = "qwen4-abliterated";
            let mut config = config();
            let mut managed = ManagedOmlxSettings::new("/fixture/python".into());
            managed.instances = Some(std::num::NonZeroU32::MIN);
            let target = CapacityTarget::omlx(&managed, &mac_host()).unwrap();
            config.capacity = target.resolve_lookup(ReceiptLookup::Missing);
            let window =
                managed.staged_window(catalog_entry(model).unwrap(), 256 << 30, &config.capacity);
            assert_eq!(window, FULL_CONTEXT_TOKENS);
            config.staged_windows.insert(model.into(), window);
            let capacity = Arc::new(GenerationCapacity::new(&config));
            assert!(!capacity.full_window);
            assert!(!capacity.requires_full_window_swap(model));
            let routes = Arc::new(EngineRoutes::launched(generation(None).0, capacity));
            let mut chat = inference(config.chat_models.to_vec());
            chat.context = ContextChoices::new(&config, &NativeTools::new(), "", config.policy);
            chat.managed = Some(routes);
            chat.journal = journal.clone();
            assert_eq!(routed(&chat, id).await, Some((262_144, window)));
            let mut prefs = chat.preferences(id).await.unwrap();
            chat.apply(&mut prefs, ChatModelChange::Context(Some(window)))
                .unwrap();
            journal
                .call(move |store| store.set_chat_model_preferences(id, prefs, 1))
                .await
                .unwrap();
            assert_eq!(routed(&chat, id).await, Some((window, window)));
        }

        #[tokio::test]
        async fn a_smaller_automatic_window_blocks_before_compaction_until_the_chat_accepts() {
            let (journal, session) = journal_with_chat().await;
            let (initial, capacity) = generation(Some(524_288));
            let routes = Arc::new(EngineRoutes::launched(initial, capacity));
            let config = config();
            let mut chat = inference(config.chat_models.to_vec());
            chat.context = ContextChoices::new(&config, &NativeTools::new(), "", config.policy);
            chat.managed = Some(routes.clone());
            chat.journal = journal.clone();
            let run = Some(RunId::new());
            let Routing::Ready(route) = chat.route(session, run, false).await.unwrap() else {
                panic!("first assignment must run");
            };
            assert_eq!(route.context_tokens, Some(524_288));
            drop(route);
            let (next, capacity) = generation(Some(180_224));
            routes.relaunch(next, capacity);
            for private in [false, true] {
                let Routing::Blocked(reason) = chat.route(session, run, private).await.unwrap()
                else {
                    panic!("smaller window must be confirmed");
                };
                let record = quip_types::ContextReduction {
                    requested: 524_288,
                    suggested: 180_224,
                    model: "qwen4-abliterated".into(),
                    revision: 0,
                };
                assert_eq!(reason, record.reason());
            }
            let mut preferences = chat.preferences(session).await.unwrap();
            assert_eq!(preferences.context_tokens, None);
            chat.apply(&mut preferences, ChatModelChange::Context(Some(180_224)))
                .unwrap();
            assert_eq!(preferences.context_tokens, None);
            let saved = journal
                .call(move |store| {
                    store.set_automatic_chat_window(
                        session,
                        preferences,
                        "qwen4-abliterated".into(),
                        180_224,
                        1,
                    )
                })
                .await
                .unwrap();
            assert_eq!(saved.revision, 1);
            // Consent covers only the size the user saw.
            let (next, capacity) = generation(Some(131_072));
            routes.relaunch(next, capacity);
            let expected = quip_types::ContextReduction {
                requested: 180_224,
                suggested: 131_072,
                revision: 1,
                model: "qwen4-abliterated".into(),
            };
            assert!(matches!(chat.route(session, run, false).await.unwrap(),
                Routing::Blocked(reason) if reason == expected.reason()));
            let (next, capacity) = generation(Some(180_224));
            routes.relaunch(next, capacity);
            let Routing::Ready(route) = chat.route(session, run, false).await.unwrap() else {
                panic!("consent permits the smaller size");
            };
            assert_eq!(route.context_tokens, Some(180_224));
        }

        #[tokio::test]
        async fn a_stored_ceiling_needs_consent_for_a_smaller_generation_and_survives_refusal() {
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
            let mut config = config();
            config.engine_routes = Some(routes.clone());
            let chats = ChatInference {
                journal: journal.clone(),
                models: config.chat_models.clone(),
                default_reasoning: config.request_options.reasoning,
                thinking: Arc::default(),
                context: ContextChoices::new(&config, &NativeTools::new(), "", config.policy),
                provider: config.provider.clone(),
                admission: Arc::new(Semaphore::new(1)),
                managed: Some(routes.clone()),
                external: None,
                default_model: None,
                saved_context: None,
                turn_models: None,
            };

            // A full-window choice at the current maximum must not be
            // normalized to automatic sizing. Both routes have the same
            // ceiling now, but only one promises to preserve it.
            let full = session(&journal).await;
            let mut preferences = chats.preferences(full).await.unwrap();
            chats
                .apply(&mut preferences, ChatModelChange::Context(Some(1_048_576)))
                .unwrap();
            assert_eq!(preferences.context_tokens, Some(1_048_576));
            journal
                .call(move |store| store.set_chat_model_preferences(full, preferences, 1))
                .await
                .unwrap();
            for (id, explicit) in [(automatic, false), (full, true)] {
                let Routing::Ready(route) = chats.route(id, None, false).await.unwrap() else {
                    panic!("expected a managed route");
                };
                assert_eq!(route.full_context, explicit);
                assert_eq!(route.context_tokens, Some(1_048_576));
            }

            // A direct full-window assignment is a barrier even before
            // the executor takes its alias's semaphore.
            let Routing::Ready(long) = chats.route(full, None, false).await.unwrap() else {
                panic!("expected a full-window assignment");
            };
            let next = chats.route(automatic, None, false);
            tokio::pin!(next);
            tokio::select! {
                biased;
                _ = &mut next => panic!("ordinary route passed the full-window assignment"),
                () = tokio::task::yield_now() => {}
            }
            drop(long);
            assert!(matches!(next.await.unwrap(), Routing::Ready(_)));

            // A pin can advertise the maximum without proving the worker
            // can hold it. A separate trial chooses the measured profile.
            for available in [false, true] {
                let mut pinned_config = config.clone();
                pinned_config.capacity = ContextCapacity::configured(FULL_CONTEXT_TOKENS);
                pinned_config.full_window = available;
                let capacity = Arc::new(GenerationCapacity::new(&pinned_config));
                assert!(capacity.requires_full_window_swap("qwen4-abliterated"));
                assert_eq!(capacity.capacity.limit, FULL_CONTEXT_TOKENS);
                routes.relaunch(generation(None).0, capacity);
                let row = &config.test_catalog().models[0];
                let choices = row.context.as_ref().unwrap();
                assert_eq!(choices.choices.contains(&FULL_CONTEXT_TOKENS), available);
                assert_eq!(choices.reason.contains("reloads the engine"), available);
                assert!(choices.reason.contains("backend is set to 1M"));
                assert_eq!(choices.default, 524_288);
                assert_eq!(choices.effective(None), choices.default);
                assert_eq!(row.context_tokens, *choices.choices.last().unwrap());
                let state = chats.state(automatic, ChatModelPreferences::default());
                assert_eq!(state.models[0].context, row.context);
                assert_eq!(state.display.context_tokens, choices.default);
                assert_eq!(
                    config.daemon_display(None).now().context_tokens,
                    choices.default
                );
                assert_eq!(routed(&chats, automatic).await, Some((524_288, 524_288)));
            }

            // A single-card-sized ordinary launch has a smaller output
            // budget. RPC reads both limits from the selected model row.
            for available in [false, true] {
                let (inference, mut capacity) = generation(Some(180_224));
                Arc::get_mut(&mut capacity).unwrap().full_window = available;
                routes.relaunch(inference, capacity);
                let state = chats.state(full, chats.preferences(full).await.unwrap());
                let row = &state.models[0];
                let limits = if available {
                    (1_048_576, 32_768)
                } else {
                    (180_224, 22_528)
                };
                assert_eq!((row.context_tokens, row.output_tokens), limits);
                let catalog = config.test_catalog();
                let listed = &catalog.models[0];
                assert_eq!((listed.context_tokens, listed.output_tokens), limits);
                assert_eq!(state.display.context_tokens, limits.0);
                assert_eq!(row.context.as_ref().unwrap().default, 180_224);
                let ordinary = chats.state(automatic, chats.preferences(automatic).await.unwrap());
                assert_eq!(ordinary.display.context_tokens, 180_224);
            }

            // A smaller saved output limit also applies to a 1M chat.
            let original = config.policy;
            config.policy.output_tokens = 8_192;
            config.policy.provider_max_output_tokens = 8_192;
            let catalog = config.test_catalog();
            assert_eq!(catalog.models[0].context_tokens, FULL_CONTEXT_TOKENS);
            assert_eq!(catalog.models[0].output_tokens, 8_192);
            config.policy = original;

            // Separate trial evidence adds an explicit choice without
            // increasing automatic or stale intermediate requests.
            let (inference, mut capacity) = generation(Some(262_144));
            Arc::get_mut(&mut capacity).unwrap().full_window = true;
            routes.relaunch(inference, capacity);
            let state = chats.state(automatic, chats.preferences(automatic).await.unwrap());
            assert_eq!(state.display.context_tokens, 262_144);
            assert_eq!(state.context_limit, FULL_CONTEXT_TOKENS);
            assert_eq!(state.context_choices.last(), Some(&FULL_CONTEXT_TOKENS));
            assert_eq!(state.models[0].context.as_ref().unwrap().default, 262_144);
            assert!(state.context_reason.contains("reloads"));
            assert_eq!(routed(&chats, automatic).await, Some((262_144, 262_144)));
            let mut stale = state.preferences.clone();
            stale.context_tokens = Some(524_288);
            assert_eq!(
                chats.state(automatic, stale).display.context_tokens,
                262_144
            );
            let mut automatic_again = state.preferences;
            chats
                .apply(
                    &mut automatic_again,
                    ChatModelChange::Context(Some(262_144)),
                )
                .unwrap();
            assert_eq!(automatic_again.context_tokens, None);
            let (inference, capacity) = generation(Some(FULL_CONTEXT_TOKENS));
            routes.relaunch(inference, capacity);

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

            // A smaller measurement cannot silently reduce a saved choice.
            let (inference, capacity) = generation(Some(262_144));
            routes.relaunch(inference, capacity);
            // Reject a stale 1M pin before taking the smaller route.
            assert!(matches!(
                chats.route(full, None, false).await.unwrap(),
                Routing::Blocked(_)
            ));
            let mut preferences = chats.preferences(full).await.unwrap();
            chats
                .apply(&mut preferences, ChatModelChange::Context(None))
                .unwrap();
            assert_eq!(preferences.context_tokens, None);
            assert_eq!(routed(&chats, automatic).await, Some((262_144, 262_144)));
            let Routing::Blocked(reason) = chats.route(pinned, None, false).await.unwrap() else {
                panic!("a smaller window needs consent");
            };
            assert!(reason.contains("524288-token") && reason.contains("262144 tokens"));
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

        /// A client that finds no daemon lists each model a managed engine
        /// serves as its next launch would: the configured model with the
        /// fallback of its own target, and another installed model with a
        /// measured default. Each gets the maximum for its own copy count.
        #[test]
        fn the_catalog_without_a_daemon_reads_each_served_model_s_own_receipt() {
            use quip_types::LocalReceipt;
            let root = tempfile::tempdir().unwrap();
            let host = mac_host();
            let managed = ManagedOmlxSettings::new("/fixture/python".into());
            let first = CapacityTarget::omlx_with_maximum(&managed, 3, &host).unwrap();
            let other = CapacityTarget::omlx_other(&managed, "qwen4-standard", &host).unwrap();
            crate::capacity::write_receipt(
                root.path(),
                &CapacityReceipt::new(other.profile.clone(), 131_072, MEASURED_AT, "fixture probe"),
            )
            .unwrap();
            let fallback = first.resolve(root.path()).limit;
            assert_ne!(fallback, 131_072);
            let entry = quip_models::catalog::catalog_entry("qwen4-abliterated").unwrap();
            let settings = crate::settings::Settings {
                execution: crate::ExecutionSettings::ManagedOmlx(managed),
                ..Default::default()
            };
            let catalog = BackendModels::omlx(entry)
                .launching(Some(first))
                .serving([("qwen4-standard".to_owned(), Some(other))])
                .catalog(root.path(), &settings, &host)
                .unwrap();
            let rows: Vec<_> = catalog
                .models
                .iter()
                .map(|model| {
                    let local = model.local.unwrap();
                    (
                        model.id.as_str(),
                        model.context_tokens,
                        model.context.as_ref().unwrap().default,
                        local.receipt,
                        local.resident,
                    )
                })
                .collect();
            assert_eq!(
                rows,
                [
                    (
                        "qwen4-abliterated",
                        872_448,
                        fallback,
                        LocalReceipt::Fallback,
                        false
                    ),
                    (
                        "qwen4-standard",
                        FULL_CONTEXT_TOKENS,
                        131_072,
                        LocalReceipt::Measured,
                        false
                    ),
                ]
            );
            assert_eq!(catalog.default_model.as_deref(), Some("qwen4-abliterated"));
        }

        /// Each model of a generation that serves two has its own limit,
        /// ceilings and receipt: a chat's rows, its state, the ceilings it
        /// may choose and its routes follow the model it uses, and the row
        /// of the model the engine has loaded says so.
        #[tokio::test]
        async fn each_model_of_a_generation_has_its_own_ceilings_and_says_whether_it_is_loaded() {
            use quip_types::LocalReceipt;
            let (sender, mut receiver) = mpsc::channel::<Job>(16);
            let mut store = Store::in_memory().unwrap();
            let worker = tokio::spawn(async move {
                while let Some(job) = receiver.recv().await {
                    job(&mut store);
                }
            });
            let journal = JournalHandle::new(sender);
            let (default, standard) = (session(&journal).await, session(&journal).await);
            let mut config = config();
            config.configure_chat_models("oMLX", ["qwen4-abliterated", "qwen4-standard"]);
            // The configured model has no measurement; the other one does.
            let (_, fallback) = generation(None);
            config.capacity = fallback.capacity.clone();
            let measured = generation(Some(131_072)).1.capacity.clone();
            config.other_capacity = vec![("qwen4-standard".into(), measured)];
            let capacity = Arc::new(GenerationCapacity::new(&config));
            assert_eq!(capacity.of("qwen4-standard").0.limit, 131_072);
            assert_eq!(capacity.of("qwen4-abliterated").0.limit, 262_144);
            assert_eq!(capacity.of("claude/unknown").0.limit, 262_144);
            let inference = ManagedInference::serving(vec![
                (
                    "qwen4-abliterated",
                    config.provider.clone(),
                    Arc::new(OpenGate) as Arc<dyn InferenceGate>,
                ),
                (
                    "qwen4-standard",
                    config.provider.clone().for_model("local-qwen4-standard"),
                    Arc::new(OpenGate),
                ),
            ]);
            let routes = Arc::new(EngineRoutes::launched(inference, capacity));
            let chats = ChatInference {
                journal: journal.clone(),
                models: config.chat_models.clone(),
                default_reasoning: config.request_options.reasoning,
                thinking: Arc::default(),
                context: ContextChoices::new(&config, &NativeTools::new(), "", config.policy),
                provider: config.provider.clone(),
                admission: Arc::new(Semaphore::new(1)),
                managed: Some(routes.clone()),
                external: None,
                default_model: None,
                saved_context: None,
                turn_models: None,
            };

            let mut preferences = chats.preferences(standard).await.unwrap();
            chats
                .apply(
                    &mut preferences,
                    ChatModelChange::Model("qwen4-standard".into()),
                )
                .unwrap();
            // The other model's ceilings stop at its own limit.
            assert!(
                chats
                    .apply(&mut preferences, ChatModelChange::Context(Some(262_144)))
                    .is_err()
            );
            journal
                .call(move |store| store.set_chat_model_preferences(standard, preferences, 1))
                .await
                .unwrap();
            let state = chats.state(standard, chats.preferences(standard).await.unwrap());
            assert_eq!(state.display.model, "qwen4-standard");
            assert_eq!(state.context_limit, 131_072);
            assert_eq!(state.display.context_tokens, 131_072);
            assert_eq!(
                state.context_reason,
                "measured on 2026-12-09; configured 1,048,576"
            );
            let rows: Vec<_> = state
                .models
                .iter()
                .map(|model| {
                    let context = model.context.as_ref().unwrap();
                    let local = model.local.unwrap();
                    (
                        model.id.as_str(),
                        model.context_tokens,
                        context.default,
                        local.receipt,
                        local.resident,
                    )
                })
                .collect();
            assert_eq!(
                rows,
                [
                    (
                        "qwen4-abliterated",
                        262_144,
                        262_144,
                        LocalReceipt::Fallback,
                        false
                    ),
                    (
                        "qwen4-standard",
                        131_072,
                        131_072,
                        LocalReceipt::Measured,
                        false
                    ),
                ]
            );
            assert_eq!(routed(&chats, standard).await, Some((131_072, 131_072)));
            assert_eq!(routed(&chats, default).await, Some((262_144, 262_144)));
            assert_eq!(
                chats.context_ceilings(standard).await.unwrap(),
                (131_072, 131_072)
            );

            // A request on the other model that the residency admitted makes
            // its row the loaded one.
            let Routing::Ready(route) = chats.route(standard, None, false).await.unwrap() else {
                panic!("the chat routes");
            };
            let gate = route.gate.clone().unwrap();
            let lease = gate.acquire().unwrap();
            gate.check_dispatch().await.unwrap();
            assert_eq!(routes.resident().as_deref(), Some("qwen4-standard"));
            let state = chats.state(default, chats.preferences(default).await.unwrap());
            let resident: Vec<_> = state
                .models
                .iter()
                .map(|model| model.local.unwrap().resident)
                .collect();
            assert_eq!(resident, [false, true]);
            drop((lease, route));
            worker.abort();
        }

        #[tokio::test]
        async fn independent_child_hints_use_the_limit_of_the_selected_model() {
            let primary = "qwen4-abliterated";
            let selected = "qwen4-standard";
            for limit in [131_072, 524_288] {
                let (journal, session) = journal_with_chat().await;
                let mut config = config();
                config.configure_chat_models("oMLX", [primary, selected]);
                config.capacity = ContextCapacity::configured(262_144);
                config.other_capacity = vec![(selected.into(), ContextCapacity::configured(limit))];
                let backend = ManagedInference::serving(vec![
                    (primary, config.provider.clone(), Arc::new(OpenGate)),
                    (
                        selected,
                        config.provider.clone().for_model("local-qwen4-standard"),
                        Arc::new(OpenGate),
                    ),
                ]);
                let routes = Arc::new(EngineRoutes::launched(
                    backend,
                    Arc::new(GenerationCapacity::new(&config)),
                ));
                let chats = ChatInference {
                    journal,
                    managed: Some(routes.clone()),
                    default_model: Some(selected.into()),
                    context: ContextChoices::new(&config, &NativeTools::new(), "", config.policy),
                    ..inference(config.chat_models.to_vec())
                };
                let Routing::Ready(route) = chats.route(session, None, false).await.unwrap() else {
                    panic!("the selected model must route");
                };
                let _permit = route.permit.try_acquire().unwrap();
                let model = route.model.as_deref().unwrap();
                assert_eq!(model, selected);
                assert_eq!(route.provider.model(), "local-qwen4-standard");
                let child = chats.default_child_window(model).unwrap();
                assert_eq!(child, limit);
                assert_eq!(route.context_tokens, Some(child));
                // The parent occupies the selected model's only worker.
                assert_eq!(routes.independent_child_room(model, child), Some((0, 1)));
                assert_eq!(routes.independent_child_room(model, child + 1), None);
            }
        }

        #[tokio::test]
        async fn a_newly_discovered_default_is_used_only_by_the_next_turn() {
            check_new_model_during_turn(false).await;
        }

        #[tokio::test]
        async fn reinstalling_a_saved_model_does_not_redirect_a_running_turn() {
            check_new_model_during_turn(true).await;
        }

        async fn check_new_model_during_turn(saved: bool) {
            let (journal, session) = journal_with_chat().await;
            let (backend, capacity) = generation(None);
            let routes = Arc::new(EngineRoutes::launched(backend, capacity));
            let mut config = config();
            let first = "qwen4-abliterated";
            let next = "qwen4-standard";
            if saved {
                journal
                    .call(move |store| {
                        store.set_chat_model_preferences(
                            session,
                            ChatModelPreferences {
                                model: Some(next.into()),
                                ..Default::default()
                            },
                            1,
                        )
                    })
                    .await
                    .unwrap();
            }
            let new_turn = || ChatInference {
                journal: journal.clone(),
                managed: Some(routes.clone()),
                default_model: Some(next.into()),
                ..inference(config.chat_models.to_vec())
            };
            let mut current = new_turn();
            let mut later = new_turn();
            let bound = current.bind_turn_models().unwrap();
            let preferences = current.preferences(session).await.unwrap();
            assert_eq!(bound.protected(&preferences), Some(first));
            assert!(routes.take_reread());
            let run = RunId::new();
            let request = async |turn: &ChatInference, id| {
                let Routing::Ready(route) = turn.route(session, Some(id), false).await.unwrap()
                else {
                    panic!("expected a local route")
                };
                route.model.clone().unwrap()
            };
            assert_eq!(request(&current, run).await, first);
            // The engine restarts between two requests on the same run.
            config.configure_chat_models("oMLX", [first, next]);
            config.other_capacity = vec![(next.into(), config.capacity.clone())];
            let backend = ManagedInference::serving(vec![
                (first, config.provider.clone(), Arc::new(OpenGate)),
                (
                    next,
                    config.provider.clone().for_model(next),
                    Arc::new(OpenGate),
                ),
            ]);
            routes.relaunch(backend, Arc::new(GenerationCapacity::new(&config)));
            assert_eq!(request(&current, run).await, first);
            assert_eq!(bound.protected(&preferences), Some(first));
            let new_bound = later.bind_turn_models().unwrap();
            assert_eq!(new_bound.protected(&preferences), Some(next));
            assert_eq!(request(&later, RunId::new()).await, next);

            // An intentional switch, even back to the same saved model, wins.
            let selected = ChatModelPreferences {
                model: Some(next.into()),
                ..preferences.clone()
            };
            let switched = journal
                .call(move |store| store.set_chat_model_preferences(session, selected, 2))
                .await
                .unwrap();
            bound.switched.set(switched.revision).unwrap();
            if saved {
                // Re-selecting the saved id does not advance the journal.
                assert_eq!(switched, preferences);
            } else {
                assert!(switched.revision > preferences.revision);
                assert_eq!(bound.protected(&preferences), Some(first));
            }
            assert_eq!(bound.protected(&switched), Some(next));
            assert_eq!(request(&current, run).await, next);

            // An inventory refresh loses the model selected for the turn.
            // The other model still serves chats, but cannot take this run.
            let (backend, capacity) = generation(None);
            routes.relaunch(backend, capacity);
            for turn in [&current, &later] {
                assert!(matches!(
                    turn.route(session, Some(run), false).await.unwrap(),
                    Routing::Blocked(reason) if reason.contains(next)
                ));
            }
            assert_eq!(bound.protected(&switched), Some(next));
            assert_eq!(new_bound.protected(&switched), Some(next));
        }

        #[test]
        fn activity_does_not_request_an_inventory_refresh_for_an_unlisted_default() {
            use crate::settings::{
                ExecutionSettings, LiveSettings, Settings, SettingsBaseline, SettingsStore,
            };

            let root = tempfile::tempdir().unwrap();
            let store = SettingsStore::open(root.path().join("config")).unwrap();
            let mut settings = ManagedOmlxSettings::new("/fixture/python".into());
            settings.model = "qwen4-standard".into();
            let initial = Settings {
                execution: ExecutionSettings::ManagedOmlx(settings),
                ..Settings::default()
            };
            let live = Arc::new(LiveSettings::new(SettingsBaseline::new(
                store, None, initial,
            )));
            let (backend, capacity) = generation(None);
            let routes = Arc::new(EngineRoutes::launched(backend, capacity));
            let mut config = config();
            config.engine_routes = Some(routes.clone());
            let display = config.daemon_display(Some(live));

            assert_eq!(display.activity().unwrap().0, "qwen4-abliterated");
            assert!(!routes.take_reread());
            let profile = display.now();
            assert!(routes.take_reread());
            assert_eq!(display.activity().unwrap().1, profile.thinking);
            assert!(!routes.take_reread());
        }

        #[tokio::test]
        async fn a_linux_default_switch_keeps_full_window_evidence_on_its_own_model() {
            use crate::settings::{
                ExecutionSettings, LiveSettings, Settings, SettingsBaseline, SettingsStore,
            };

            let primary = "qwen4-abliterated";
            let other = "qwen4-standard";
            let root = tempfile::tempdir().unwrap();
            let store = SettingsStore::open(root.path().join("config")).unwrap();
            let first = store
                .initialize(Settings {
                    execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
                        context_tokens: Some(FULL_CONTEXT_TOKENS as u32),
                        ..ManagedLlamaSettings::default()
                    }),
                    ..Settings::default()
                })
                .unwrap();
            let live = Arc::new(LiveSettings::new(SettingsBaseline::new(
                store.clone(),
                Some(first.clone()),
                first.settings.clone(),
            )));
            let mut config = ExecutionConfig::llama_with_endpoint(
                quip_models::EndpointConfig::new("http://127.0.0.1:1/v1").unwrap(),
                primary,
                std::env::current_exe().unwrap(),
                FULL_CONTEXT_TOKENS,
                32_768,
            )
            .unwrap();
            config.configure_chat_models("llama.cpp", [primary, other]);
            // Both launches have a common pin. Only the configured model
            // has passed the separate full-window trial.
            config.capacity = ContextCapacity::configured(FULL_CONTEXT_TOKENS);
            config.other_capacity = vec![(other.into(), config.capacity.clone())];
            config.full_window = true;
            let engine = ManagedInference::serving(vec![
                (primary, config.provider.clone(), Arc::new(OpenGate)),
                (
                    other,
                    config.provider.clone().for_model(other),
                    Arc::new(OpenGate),
                ),
            ]);
            config.engine_routes = Some(Arc::new(EngineRoutes::launched(
                engine,
                Arc::new(GenerationCapacity::new(&config)),
            )));
            let display = config.daemon_display(Some(live.clone()));
            let (journal, existing) = journal_with_chat().await;
            let next_turn = || ChatInference {
                journal: journal.clone(),
                managed: config.engine_routes.clone(),
                context: ContextChoices::new(&config, &NativeTools::new(), "", config.policy),
                default_model: live.current().default_model.clone(),
                ..inference(config.chat_models.to_vec())
            };
            let current = next_turn();
            let full = session(&journal).await;
            let mut preferences = current.preferences(full).await.unwrap();
            current
                .apply(
                    &mut preferences,
                    ChatModelChange::Context(Some(FULL_CONTEXT_TOKENS)),
                )
                .unwrap();
            journal
                .call(move |store| store.set_chat_model_preferences(full, preferences, 1))
                .await
                .unwrap();

            store
                .set(&first.stamp, "execution.model", Some(other))
                .unwrap();
            let next = next_turn();
            assert_eq!(display.activity().unwrap().0, other);
            assert_eq!(display.now().model, other);
            assert_eq!(display.now().context_tokens, 524_288);
            for id in [existing, session(&journal).await] {
                let state = next.state(id, next.preferences(id).await.unwrap());
                assert_eq!(state.display.model, other);
                assert!(!state.context_choices.contains(&FULL_CONTEXT_TOKENS));
                assert_eq!(routed(&next, id).await, Some((524_288, 524_288)));
                assert_eq!(next.context_ceilings(id).await.unwrap(), (524_288, 524_288));
            }
            let before = current.state(existing, current.preferences(existing).await.unwrap());
            assert_eq!(before.display.model, primary);
            assert!(before.context_choices.contains(&FULL_CONTEXT_TOKENS));
            let chosen = next.state(
                existing,
                ChatModelPreferences {
                    model: Some(primary.into()),
                    ..Default::default()
                },
            );
            assert_eq!(chosen.display.model, primary);
            assert!(chosen.context_choices.contains(&FULL_CONTEXT_TOKENS));
            // A saved 1M choice cannot silently route to the other model.
            let expected = quip_types::ContextReduction {
                requested: FULL_CONTEXT_TOKENS,
                suggested: 524_288,
                model: other.into(),
                revision: next.preferences(full).await.unwrap().revision,
            };
            assert!(matches!(next.route(full, None, false).await.unwrap(),
                Routing::Blocked(reason) if reason == expected.reason()));
        }

        #[tokio::test]
        async fn a_removed_model_uses_the_default_with_one_notice_and_keeps_the_saved_preference() {
            let (journal, session) = journal_with_chat().await;
            let saved = ChatModelPreferences {
                model: Some("qwen4-standard".into()),
                ..Default::default()
            };
            let saved = journal
                .call(move |store| store.set_chat_model_preferences(session, saved, 2))
                .await
                .unwrap();
            let (backend, capacity) = generation(None);
            let routes = Arc::new(EngineRoutes::launched(backend, capacity));
            let chats = ChatInference {
                journal,
                managed: Some(routes.clone()),
                ..inference(config().chat_models.to_vec())
            };
            routes.withdraw("qwen4-standard");
            let Routing::Ready(summary) = chats.route(session, None, false).await.unwrap() else {
                panic!("chat lost its summary route")
            };
            assert!(summary.notices.is_empty());
            drop(summary);
            for first in [true, false] {
                let Routing::Ready(route) = chats
                    .route(session, Some(RunId::new()), false)
                    .await
                    .unwrap()
                else {
                    panic!("chat lost its default model")
                };
                assert_eq!(route.model.as_deref(), Some("qwen4-abliterated"));
                if first {
                    assert_eq!(
                        route.notices,
                        ["qwen4-standard was removed; this chat now uses qwen4-abliterated"]
                    );
                } else {
                    assert!(route.notices.is_empty());
                }
                assert_eq!(chats.preferences(session).await.unwrap(), saved);
            }
        }

        /// An engine that serves one model and unloads it once idle, as
        /// managed llama.cpp's idle release does, reads as not loaded once
        /// that long has passed since its last request ended.
        #[tokio::test]
        async fn a_single_model_engine_reads_as_unloaded_after_its_idle_timeout() {
            let config = config();
            let idle = std::time::Duration::from_millis(100);
            let inference =
                ManagedInference::single(config.provider.clone(), Arc::new(OpenGate), Some(idle));
            assert_eq!(inference.idle(), Some(idle));
            let model = config.provider.profile().model.clone();
            let route = inference.route_model(SessionId::new(), &model).unwrap();
            let lease = route.gate.acquire().unwrap();
            route.gate.check_dispatch().await.unwrap();
            tokio::time::sleep(idle * 2).await;
            assert_eq!(inference.resident(), Some(model.clone()));
            drop((lease, route));
            assert_eq!(inference.resident(), Some(model));
            tokio::time::sleep(idle + idle / 2).await;
            assert_eq!(inference.resident(), None);
        }

        #[tokio::test]
        async fn a_smaller_backend_limit_rechecks_consent_without_counting_an_error() {
            let (journal, session) = journal_with_chat().await;
            let (initial, capacity) = generation(Some(524_288));
            let routes = Arc::new(EngineRoutes::launched(initial, capacity.clone()));
            routes
                .health()
                .launched_other(None, "qwen4-abliterated", &capacity.capacity);
            let config = config();
            let mut chat = inference(config.chat_models.to_vec());
            chat.context = ContextChoices::new(&config, &NativeTools::new(), "", config.policy);
            chat.managed = Some(routes.clone());
            chat.journal = journal;
            let run = Some(RunId::new());
            let Routing::Ready(route) = chat.route(session, run, false).await.unwrap() else {
                panic!("the original assignment must run");
            };
            let gate = route.gate.as_ref().unwrap();
            assert!(gate.report_backend_limit(192_023).unwrap());
            assert!(gate.report_backend_limit(262_144).unwrap());
            drop(route);
            assert_eq!(routes.health().cap(), Some(192_023));
            assert!(routes.health().record().is_none_or(|r| r.errors.is_empty()));
            let expected = quip_types::ContextReduction {
                requested: 524_288,
                suggested: 192_023,
                model: "qwen4-abliterated".into(),
                revision: 0,
            };
            assert!(matches!(chat.route(session, run, false).await.unwrap(),
                Routing::Blocked(reason) if reason == expected.reason()));
            let state = chat.state(session, ChatModelPreferences::default());
            assert_eq!(state.context_choices.last(), Some(&192_023));
            assert!(state.context_reason.contains("token counting"));
        }

        /// Separate errors lower each model's ceiling independently.
        #[tokio::test]
        async fn capacity_errors_on_another_model_leave_the_configured_model_s_health_alone() {
            use crate::capacity::{AppliedCapacity, CAPACITY_RECORD_SCHEMA_VERSION};
            use quip_models::{ErrorKind, ModelError};
            let (sender, mut receiver) = mpsc::channel::<Job>(16);
            let mut store = Store::in_memory().unwrap();
            let worker = tokio::spawn(async move {
                while let Some(job) = receiver.recv().await {
                    job(&mut store);
                }
            });
            let journal = JournalHandle::new(sender);
            let (default, standard) = (session(&journal).await, session(&journal).await);
            let mut config = config();
            config.configure_chat_models("oMLX", ["qwen4-abliterated", "qwen4-standard"]);
            let measured = generation(Some(FULL_CONTEXT_TOKENS)).1.capacity.clone();
            config.capacity = measured.clone();
            config.full_window = true;
            config.other_capacity = vec![("qwen4-standard".into(), measured)];
            let capacity = Arc::new(GenerationCapacity::new(&config));
            assert!(capacity.is_configured("qwen4-abliterated"));
            assert!(!capacity.is_configured("qwen4-standard"));
            let inference = ManagedInference::serving(vec![
                (
                    "qwen4-abliterated",
                    config.provider.clone(),
                    Arc::new(OpenGate) as Arc<dyn InferenceGate>,
                ),
                (
                    "qwen4-standard",
                    config.provider.clone().for_model("local-qwen4-standard"),
                    Arc::new(OpenGate),
                ),
            ]);
            let routes = Arc::new(EngineRoutes::launched(inference, capacity));
            config.engine_routes = Some(routes.clone());
            routes.health().launched(
                &AppliedCapacity {
                    schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
                    applied_at_ms: MEASURED_AT,
                    backend: "omlx".into(),
                    model: "qwen4-abliterated".into(),
                    receipt_digest: None,
                    worker: None,
                    context_tokens: FULL_CONTEXT_TOKENS,
                    instances: 1,
                    automatic: true,
                    reason: "fixture".into(),
                    gpus: Vec::new(),
                    models: Vec::new(),
                },
                Some(FULL_CONTEXT_TOKENS),
            );
            let chats = ChatInference {
                journal: journal.clone(),
                models: config.chat_models.clone(),
                default_reasoning: config.request_options.reasoning,
                thinking: Arc::default(),
                context: ContextChoices::new(&config, &NativeTools::new(), "", config.policy),
                provider: config.provider.clone(),
                admission: Arc::new(Semaphore::new(1)),
                managed: Some(routes.clone()),
                external: None,
                default_model: None,
                saved_context: None,
                turn_models: None,
            };
            let mut preferences = chats.preferences(standard).await.unwrap();
            chats
                .apply(
                    &mut preferences,
                    ChatModelChange::Model("qwen4-standard".into()),
                )
                .unwrap();
            journal
                .call(move |store| store.set_chat_model_preferences(standard, preferences, 1))
                .await
                .unwrap();
            // Each error comes from a run of its own, so each would count.
            let fail = |session: SessionId, size| {
                let chats = &chats;
                async move {
                    let Routing::Ready(route) = chats
                        .route(session, Some(RunId::new()), false)
                        .await
                        .unwrap()
                    else {
                        panic!("the chat routes");
                    };
                    let error = ModelError::new(ErrorKind::MemoryAdmission, "guard");
                    route.gate.unwrap().capacity_error(size, &error);
                }
            };

            fail(standard, 150_000).await;
            assert_eq!(
                routed(&chats, standard).await,
                Some((FULL_CONTEXT_TOKENS, FULL_CONTEXT_TOKENS))
            );
            fail(standard, 150_000).await;
            assert_eq!(routes.health().cap(), None);
            assert!(routes.health().record().unwrap().errors.is_empty());
            assert_eq!(
                routed(&chats, default).await,
                Some((FULL_CONTEXT_TOKENS, FULL_CONTEXT_TOKENS))
            );
            let needs_consent = |session, suggested| {
                let chats = &chats;
                async move {
                    let state = chats.state(session, chats.preferences(session).await.unwrap());
                    let expected = quip_types::ContextReduction {
                        requested: FULL_CONTEXT_TOKENS,
                        suggested,
                        model: state.display.model,
                        revision: state.preferences.revision,
                    };
                    assert!(
                        matches!(chats.route(session, Some(RunId::new()), false).await.unwrap(),
                        Routing::Blocked(reason) if reason == expected.reason())
                    );
                }
            };
            needs_consent(standard, 135_000).await;

            let uncapped = config.test_catalog();
            assert_eq!(uncapped.models[0].context_tokens, FULL_CONTEXT_TOKENS);
            fail(default, 100_000).await;
            fail(default, 100_000).await;
            assert_eq!(routes.health().cap(), Some(90_000));
            assert_eq!(routes.health().record().unwrap().errors.len(), 2);
            needs_consent(default, 90_000).await;
            needs_consent(standard, 135_000).await;
            let mut prefs = ChatModelPreferences::default();
            let state = chats.state(default, prefs.clone());
            let catalog = config.test_catalog();
            for (row, cap) in state.models.iter().zip([90_000, 135_000]) {
                let preview = row.local.unwrap().child_windows.unwrap();
                assert_eq!(preview.automatic, Some(cap));
                assert_eq!(preview.maximum, cap);
            }
            assert_eq!(state.context_limit, 90_000);
            assert_eq!(state.display.context_tokens, 90_000);
            assert_eq!(config.daemon_display(None).now().context_tokens, 90_000);
            for rows in [&state.models, &catalog.models] {
                let context = rows[0].context.as_ref().unwrap();
                assert_eq!(rows[0].context_tokens, 90_000);
                assert_eq!(rows[0].output_tokens, 11_250);
                assert_eq!(context.default, 90_000);
                assert_eq!(context.choices.last(), Some(&90_000));
                assert!(context.reason.contains("capacity errors"));
                assert_eq!(rows[1].context_tokens, 135_000);
                let other = rows[1].context.as_ref().unwrap();
                assert!(other.reason.contains("capacity errors"));
                assert_eq!(other.choices.last(), Some(&135_000));
            }
            let request = ChatModelChange::Context(Some(FULL_CONTEXT_TOKENS));
            assert!(chats.apply(&mut prefs, request).is_err());
            assert!(matches!(
                routes
                    .routing(
                        default,
                        None,
                        false,
                        "qwen4-abliterated",
                        Some(FULL_CONTEXT_TOKENS)
                    )
                    .await,
                Routing::Blocked(_)
            ));
            let mut policy = quip_store::AgentPolicy::new("alias".into());
            routes.child_grants(
                &mut policy,
                Some("qwen4-standard"),
                &routes.capacity().choices,
            );
            use quip_store::ContextGrantTable::Ready;
            assert!(matches!(
                policy.context_grants,
                Some(Ready { full: 135_000, .. })
            ));
            assert!(matches!(
                policy.context_by_model["qwen4-abliterated"],
                Ready { full: 90_000, .. }
            ));
            assert!(matches!(
                policy.context_by_model["qwen4-standard"],
                Ready { full: 135_000, .. }
            ));
            assert!(matches!(
                routes
                    .routing(
                        standard,
                        None,
                        false,
                        "qwen4-standard",
                        Some(FULL_CONTEXT_TOKENS)
                    )
                    .await,
                Routing::Blocked(_)
            ));
            worker.abort();
        }
    }
}
