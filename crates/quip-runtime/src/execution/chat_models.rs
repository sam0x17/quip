use super::external::{
    CLAUDE_PREFIX, ChatEnvironment, ClaudeModel, ClaudeResolution, ExternalProviders,
    codex::{CODEX_PREFIX, CodexModel, CodexResolution},
};
use super::*;
use crate::capacity::CapacityTarget;
use crate::engine::EngineRoutes;
use crate::settings::ProvidersSettings;
use crate::settings::{ExternalQwenSettings, ManagedLlamaSettings, ManagedOmlxSettings};
use quip_agent::{
    compaction::{self, FixedContextCosts},
    context::SystemState,
    executor::{
        InferenceFuture, InferenceRoute, InferenceRouter, Routing, coordinated_tool_definitions,
    },
    redact::SecretRedactor,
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
    pub(super) capacity_target: Option<CapacityTarget>,
}

impl BackendModels {
    /// An endpoint Quip does not manage, with the settings' models.
    pub(crate) fn external(external: &ExternalQwenSettings) -> Self {
        Self {
            provider: "OpenAI-compatible",
            models: external.models().map(str::to_owned).collect(),
            profile: ExecutionConfig::external_profile(&external.model),
            context_tokens: external.context_tokens,
            output_tokens: external.output_tokens,
            capacity_target: Some(CapacityTarget::external(external)),
        }
    }

    /// The managed oMLX server, with the Mac profile of `entry`.
    pub(crate) fn omlx(managed: &ManagedOmlxSettings, entry: &CatalogEntry) -> Self {
        let profile = entry.mac_profile;
        Self {
            provider: "oMLX",
            models: vec![entry.id.to_owned()],
            profile: ProviderProfile::qwen_omlx(profile.model_alias),
            context_tokens: u64::from(profile.context_tokens),
            output_tokens: profile.max_output_tokens,
            capacity_target: CapacityTarget::omlx(managed),
        }
    }

    /// The managed llama.cpp server, with the settings' limits.
    pub(crate) fn llama(managed: &ManagedLlamaSettings, entry: &CatalogEntry) -> Self {
        Self {
            provider: "llama.cpp",
            models: vec![entry.id.to_owned()],
            profile: ProviderProfile::qwen_llama_cpp(entry.id),
            context_tokens: u64::from(managed.context_tokens),
            output_tokens: managed.output_tokens,
            capacity_target: CapacityTarget::llama(managed),
        }
    }

    /// The catalog a daemon serving these models lists, after it applies a
    /// capacity receipt in `state_dir` as it does at startup.
    pub(crate) fn catalog(&self, state_dir: &Path) -> Result<ChatModelCatalog> {
        let mut policy =
            CompactionPolicy::for_capacity(self.context_tokens, u64::from(self.output_tokens))
                .map_err(|error| RuntimeError::State(error.to_string()))?;
        if let Some(target) = &self.capacity_target {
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
    /// chat without a saved model uses.
    pub(crate) fn chat_model_catalog(&self) -> ChatModelCatalog {
        ChatModelCatalog {
            models: self.chat_models.to_vec(),
            default_model: self.chat_models.first().map(|model| model.id.clone()),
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
        let mut definitions = tools.definitions();
        definitions.extend(coordinated_tool_definitions());
        let system = SystemState {
            content: self.base_system_prompt.clone(),
            sections: vec![("custom".into(), custom_system_prompt.to_owned())],
            tools: definitions,
        };
        FixedContextCosts::from_system(&system, 0, 0)
    }

    /// The chat a Claude Code or Codex import is fitted to: a new chat at
    /// the daemon's ceiling, with its fixed prompt and tool costs. The custom
    /// prompt is the one the daemon started with.
    pub(crate) fn import_target(&self) -> crate::interchange::ImportTarget {
        crate::interchange::ImportTarget::new(
            self.policy,
            self.fixed_context_costs(&NativeTools::new(), &self.custom_system_prompt),
            self.provider.profile().image_tokens.unknown_image_tokens(),
        )
    }
}

/// Per-chat ceilings offered for one backend. The last entry is the
/// effective daemon ceiling and stands for automatic sizing.
#[derive(Clone)]
pub(super) struct ContextChoices {
    limit: u64,
    choices: Arc<[u64]>,
    reason: Arc<str>,
    hint: &'static str,
}

impl ContextChoices {
    pub(super) fn new(
        config: &ExecutionConfig,
        tools: &NativeTools,
        custom_system_prompt: &str,
    ) -> Self {
        let limit = config.policy.context_window;
        Self {
            limit,
            choices: context_choices(
                limit,
                config.fixed_context_estimate(tools, custom_system_prompt),
                config.policy.provider_max_output_tokens,
            )
            .into(),
            reason: config.capacity.reason().into(),
            hint: config.capacity.raise_hint(),
        }
    }

    /// A stored request above a later, smaller ceiling is clamped rather than
    /// discarded, so it applies again if the ceiling returns.
    fn effective(&self, requested: Option<u64>) -> u64 {
        requested.map_or(self.limit, |tokens| tokens.min(self.limit))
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
    context: ContextChoices,
    provider: OpenAiProvider,
    admission: Arc<Semaphore>,
    managed: Option<Arc<EngineRoutes>>,
    external: Option<ExternalChat>,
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

    /// The effort the chat shows for this model.
    fn effort(&self, preferences: &ChatModelPreferences) -> Option<String> {
        match self {
            Self::Claude(model) => model.effort(preferences),
            Self::Codex(model) => model.effort(preferences),
        }
        .or_else(|| self.row().external.as_ref()?.default_effort.clone())
    }
}

/// The models one chat can select now: the daemon's, then the Claude and
/// Codex models its configurations list.
struct ChatView {
    models: Vec<ChatModel>,
    claude: Option<Arc<ClaudeResolution>>,
    codex: Option<Arc<CodexResolution>>,
}

impl ChatView {
    fn claude_model(&self, id: &str) -> Option<&ClaudeModel> {
        self.claude.as_deref()?.model(id)
    }

    fn codex_model(&self, id: &str) -> Option<&CodexModel> {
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

impl ChatInference {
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

    fn view(&self) -> ChatView {
        let claude = self.external.as_ref().map(ExternalChat::claude);
        let codex = self.external.as_ref().map(ExternalChat::codex);
        let claude_enabled = claude
            .as_deref()
            .is_some_and(|claude| !claude.is_disabled());
        let codex_enabled = codex.as_deref().is_some_and(|codex| !codex.is_disabled());
        // `claude/` and `codex/` are reserved while their provider is
        // enabled (EP §6.1). Local rows carry the daemon's choices as their
        // own context, so a panel that highlights one while an external
        // model is current shows them.
        let local = (!self.context.choices.is_empty()).then(|| ModelContext {
            choices: self.context.choices.to_vec(),
            default: self.context.limit,
            reason: self.context.reason.to_string(),
        });
        let mut models: Vec<ChatModel> = self
            .models
            .iter()
            .filter(|model| {
                !(claude_enabled && model.id.starts_with(CLAUDE_PREFIX)
                    || codex_enabled && model.id.starts_with(CODEX_PREFIX))
            })
            .map(|model| ChatModel {
                context: model.context.clone().or_else(|| local.clone()),
                ..model.clone()
            })
            .collect();
        if let Some(claude) = &claude {
            models.extend(claude.models().iter().map(|model| model.row.clone()));
        }
        if let Some(codex) = &codex {
            models.extend(codex.models().iter().map(|model| model.row.clone()));
        }
        ChatView {
            models,
            claude,
            codex,
        }
    }

    fn selection<'a>(
        &self,
        view: &'a ChatView,
        preferences: &ChatModelPreferences,
    ) -> (&'a ChatModel, Option<ReasoningLevel>) {
        let model = preferences
            .model
            .as_ref()
            .and_then(|id| view.models.iter().find(|model| model.id == *id))
            .unwrap_or(&view.models[0]);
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
        let view = self.view();
        let (model, reasoning) = self.selection(&view, &preferences);
        let mut display = DisplayProfile {
            model: model.id.clone(),
            thinking: reasoning.map_or("off", ReasoningLevel::as_str).into(),
            context_tokens: self.context.effective(preferences.context_tokens),
            automatic_compaction: true,
        };
        let mut context_limit = self.context.limit;
        let mut context_choices = self.context.choices.to_vec();
        let mut context_reason = self.context.reason.to_string();
        let mut context_hint = self.context.hint.to_owned();
        // The chat-level fields describe the current model (EP §6.4).
        if let Some(external) = view.external(&model.id) {
            let context = model.context.clone().unwrap_or_default();
            display.thinking = external
                .effort(&preferences)
                .unwrap_or_else(|| "off".into());
            display.context_tokens = external.ceiling(&preferences);
            context_limit = model.context_tokens;
            context_choices = context.choices;
            context_reason = context.reason;
            context_hint = String::new();
        }
        // A saved model that cannot route stays named, so the chat shows
        // what its next turn will refuse.
        if view.unavailable(&preferences).is_some()
            && let Some(saved) = &preferences.model
        {
            display.model = saved.clone();
        }
        ChatModelState {
            session_id,
            preferences,
            models: view.models,
            display,
            context_limit,
            context_choices,
            context_reason,
            context_hint,
            default_thinking: self.default_reasoning,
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

    /// The effective ceiling a summary or turn in this chat must respect, or
    /// `None` when the chat follows the daemon's ceiling. An external
    /// model's route carries its own policy instead.
    pub(super) async fn context_ceiling(&self, id: SessionId) -> quip_store::Result<Option<u64>> {
        let preferences = self.preferences(id).await?;
        Ok(preferences
            .context_tokens
            .map(|_| self.context.effective(preferences.context_tokens)))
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
        let view = self.view();
        let mut scoped_thinking = false;
        match change {
            ChatModelChange::Batch(changes) => {
                if changes.is_empty() || changes.len() > MAX_CHAT_MODEL_BATCH {
                    return Err(batch_error());
                }
                for change in changes {
                    self.apply_one(&view, preferences, change, &mut scoped_thinking)?;
                }
            }
            change => self.apply_one(&view, preferences, change, &mut scoped_thinking)?,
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
        view: &ChatView,
        preferences: &mut ChatModelPreferences,
        change: ChatModelChange,
        scoped_thinking: &mut bool,
    ) -> std::result::Result<(), ProtocolError> {
        match change {
            ChatModelChange::Model(id) => {
                if !view.contains(&id) {
                    return Err(protocol(
                        ErrorCode::InvalidRequest,
                        "model is unavailable on this inference backend",
                    ));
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
                        if !self.context.choices.contains(&tokens) {
                            return Err(context_error(tokens, &self.context.choices));
                        }
                        // The effective ceiling itself means automatic sizing,
                        // so a later measurement can raise or lower it.
                        preferences.context_tokens =
                            (tokens != self.context.limit).then_some(tokens);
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
        Box::pin(async move {
            let preferences = self.preferences(session).await?;
            let mut view = self.view();
            // Only a request for a Codex model reads the login through the
            // user's Codex daemon (CP §3.1, §3.4).
            let model = match preferences.model.as_deref() {
                Some(saved) => saved,
                None => &self.selection(&view, &preferences).0.id,
            };
            if model.starts_with(CODEX_PREFIX) {
                self.prepare().await;
                view = self.view();
            }
            if let Some(reason) = view.unavailable(&preferences) {
                return Ok(Routing::Blocked(reason));
            }
            let (model, reasoning) = self.selection(&view, &preferences);
            if let (Some(external), Some(claude), Some(resolution)) = (
                &self.external,
                view.claude_model(&model.id),
                view.claude.as_deref(),
            ) {
                return Ok(external.providers.route(
                    &external.environment,
                    session,
                    resolution,
                    claude,
                    &preferences,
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
                    &preferences,
                ));
            }
            let mut route = match &self.managed {
                Some(managed) => {
                    let Some(route) = managed.route_model(session, run, private, &model.id).await
                    else {
                        return Ok(None.into());
                    };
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
                        context_tokens: None,
                        policy: None,
                        larger_policies: Vec::new(),
                        revoked: Cancellation::new(),
                        assignment: Box::new(()),
                        notices: Vec::new(),
                    }
                }
            };
            route.reasoning = reasoning;
            route.context_tokens = preferences
                .context_tokens
                .map(|_| self.context.effective(preferences.context_tokens));
            Ok(Some(route).into())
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
            external: None,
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
        let cwd = PathBuf::from(&session.cwd);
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
        let external = self
            .external_chat(journal, session_id, ephemeral.as_ref())
            .await;
        // Listing reads nothing through the Codex daemon: a Codex model's
        // first request does (CP §3.1, §3.4).
        let models = self.chat_inference(journal).with_external(external);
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
            journal: JournalHandle(sender, None),
            models: models.into(),
            default_reasoning: Some(ReasoningLevel::High),
            context: ContextChoices::new(&config, &NativeTools::new(), ""),
            provider: config.provider.clone(),
            admission: Arc::new(Semaphore::new(1)),
            managed: None,
            external: None,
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
        // Quip's prompt and tools are about 10K tokens: 8K is never usable.
        assert!((8_192..12_288).contains(&fixed), "{fixed}");
        let choices = ContextChoices::new(&config, &NativeTools::new(), "");
        assert_eq!(choices.choices.first(), Some(&MINIMUM_CONTEXT_CHOICE));
        assert_eq!(choices.choices.last(), Some(&1_048_576));
        assert_eq!(choices.effective(None), 1_048_576);
        assert_eq!(choices.effective(Some(65_536)), 65_536);
        assert_eq!(choices.effective(Some(2_097_152)), 1_048_576);
    }

    /// A journal over an in-memory store with one chat, which `route`
    /// reads its preferences from.
    async fn journal_with_chat() -> (JournalHandle, SessionId) {
        let (sender, mut jobs) = tokio::sync::mpsc::channel::<crate::journal::Job>(8);
        std::thread::spawn(move || {
            let mut store = quip_store::Store::in_memory().unwrap();
            while let Some(job) = jobs.blocking_recv() {
                job(&mut store);
            }
        });
        let journal = JournalHandle(sender, None);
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
                    }),
                    1,
                )
            })
            .await
            .unwrap();
        (journal, session)
    }

    /// Listing a chat's models and routing its local model never connect
    /// to the user's Codex daemon; only a request for a Codex model reads
    /// the login through it (CP §3.1, §3.4). The daemon's socket looks
    /// present, but under the temporary home nothing answers, so a read
    /// fails before any connect and says so.
    #[tokio::test]
    async fn only_a_request_for_a_codex_model_reads_the_login_through_the_daemon() {
        use quip_models::wire::codex_pipe::DaemonPresence;
        let root = tempfile::tempdir().unwrap();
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
            journal: journal.clone(),
            ..inference(vec![chat_model("qwen", "oMLX", true)])
        }
        .with_external(Some(external.clone()));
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
        journal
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
}
