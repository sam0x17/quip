use super::*;
use crate::engine::EngineRoutes;
use quip_agent::executor::{InferenceFuture, InferenceRoute, InferenceRouter};
use quip_models::catalog::{QWEN_REASONING_LEVELS, catalog_entry};
use std::collections::HashSet;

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
}

#[derive(Clone)]
pub(super) struct ChatInference {
    journal: JournalHandle,
    models: Arc<[ChatModel]>,
    default_reasoning: Option<ReasoningLevel>,
    context_tokens: u64,
    provider: OpenAiProvider,
    admission: Arc<Semaphore>,
    managed: Option<Arc<EngineRoutes>>,
}

impl ChatInference {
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
        let display = DisplayProfile {
            model: model.id.clone(),
            thinking: reasoning.map_or("off", ReasoningLevel::as_str).into(),
            context_tokens: self.context_tokens,
            automatic_compaction: true,
        };
        ChatModelState {
            session_id,
            preferences,
            models: self.models.to_vec(),
            display,
        }
    }

    async fn preferences(&self, id: SessionId) -> quip_store::Result<ChatModelPreferences> {
        self.journal
            .call(move |store| store.chat_model_preferences(id))
            .await
    }
}

impl InferenceRouter for ChatInference {
    fn route(&self, session: SessionId, run: Option<RunId>, private: bool) -> InferenceFuture<'_> {
        Box::pin(async move {
            let preferences = self.preferences(session).await?;
            let (model, reasoning) = self.selection(&preferences);
            let mut route = match &self.managed {
                Some(managed) => {
                    let Some(route) = managed.route_model(session, run, private, &model.id).await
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
                        revoked: Cancellation::new(),
                        assignment: Box::new(()),
                        reasoning,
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
            context_tokens: self.config.policy.context_window,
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
            match update.change {
                ChatModelChange::Model(id) => {
                    if !models.models.iter().any(|model| model.id == id) {
                        return Err(protocol(
                            ErrorCode::InvalidRequest,
                            "model is unavailable on this inference backend",
                        ));
                    }
                    preferences.model = Some(id);
                }
                ChatModelChange::Thinking(level) => {
                    let (selected, _) = models.selection(&preferences);
                    if !selected.thinking_levels.contains(&level) {
                        return Err(protocol(
                            ErrorCode::InvalidRequest,
                            "thinking level is unavailable for the current model",
                        ));
                    }
                    preferences.thinking = Some(level);
                }
                ChatModelChange::Scope(scope) => {
                    let ids: HashSet<_> = scope.iter().collect();
                    if ids.len() != scope.len()
                        || ids.len() > models.models.len()
                        || !ids.iter().all(|id| {
                            models
                                .models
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
            }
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
