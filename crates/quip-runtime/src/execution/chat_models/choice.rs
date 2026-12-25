//! Agent selection uses the same snapshot as the model picker. Unlike model
//! search, an ambiguous prefix cannot pick a winner on the user's behalf.

mod capacity;

use super::{ChatInference, ChatView};
use crate::execution::external::{ClaudeState, codex::CodexState};
use quip_types::{
    AgentModelRoute, AgentSpawnArgs, ChatModel, ChatModelPreferences, ContextRequest,
    ExternalModelInfo, ExternalProviderId, Revision, SessionId, ThinkingLevel,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::execution) struct Selection {
    pub parent_revision: Revision,
    pub parent_model: String,
    pub model: String,
    pub preferences: ChatModelPreferences,
    pub external: bool,
    pub provider: Option<ExternalModelInfo>,
}

impl ChatInference {
    /// Return only public catalog fields. In particular, the provider
    /// environment and endpoint are not part of this tool's response.
    pub(in crate::execution) fn child_models(&self) -> Vec<serde_json::Value> {
        let grants = self.grants();
        self.view()
            .models
            .iter()
            .map(|row| {
                let levels: Vec<&str> = if let Some(info) = &row.external {
                    info.efforts
                        .iter()
                        .map(|effort| effort.id.as_str())
                        .collect()
                } else {
                    row.thinking_levels
                        .iter()
                        .map(|level| level.as_str())
                        .collect()
                };
                serde_json::json!({
                    "model": row.id,
                    "efforts": levels,
                    "context_tokens": row.context_tokens,
                    "child_context": grants.windows(row)
                })
            })
            .collect()
    }

    pub(in crate::execution) async fn child_selection(
        &self,
        parent: SessionId,
        daemon_model: &str,
        args: &AgentSpawnArgs,
    ) -> Result<Selection, String> {
        let parent = self
            .preferences(parent)
            .await
            .map_err(|error| error.to_string())?;
        let mut view = self.view();
        // Listings are deliberately fast and may omit providers while
        // their CLI metadata is loading. An explicit spawn can wait for
        // discovery, but never open a Codex login for a missing alias.
        let mut selected = self.select_child(&view, &parent, daemon_model, args);
        if selected.is_err()
            && args.model.is_some()
            && let Some(external) = self.external.clone()
        {
            tokio::task::spawn_blocking(move || {
                let (settings, generation) = external.settings();
                external
                    .providers
                    .prepare_claude(&external.environment, &settings, generation);
                external.providers.prepare_codex_catalog(
                    &external.environment,
                    &settings,
                    generation,
                );
            })
            .await
            .map_err(|_| "Could not finish model discovery".to_owned())?;
            view = self.view();
            selected = self.select_child(&view, &parent, daemon_model, args);
        }
        let selected = selected?;
        if selected
            .provider
            .as_ref()
            .is_some_and(|p| p.provider_id == ExternalProviderId::Codex)
        {
            // The first Codex login lookup can refine the available models
            // and billing. Pin and present only the resolved destination.
            self.prepare().await;
            let resolved = self.select_child(&self.view(), &parent, daemon_model, args)?;
            if selected.model != resolved.model || !resolved.external {
                return Err("The requested Codex model changed during login. Check /model".into());
            }
            return Ok(resolved);
        }
        Ok(selected)
    }

    /// A follow-up keeps the child's current, pinned route. Never resolve
    /// the original alias again or substitute the parent's default for it.
    pub(in crate::execution) fn follow_up_selection(
        &self,
        target: &quip_store::ChildFollowUp,
    ) -> Result<Selection, &'static str> {
        let view = self.view();
        if view.models.is_empty() {
            return Err("This chat has no available models");
        }
        let parent_model = target
            .parent
            .model
            .clone()
            .unwrap_or_else(|| self.selection(&view, &target.parent).0.id.clone());
        let (model, _) = self.selection(&view, &target.child);
        if let Some(why) = child_route_error(&target.child, model) {
            return Err(why);
        }
        if target
            .child
            .model
            .as_ref()
            .is_some_and(|saved| *saved != model.id)
        {
            return Err("The child's selected model is unavailable. Check /model");
        }
        Ok(Selection {
            parent_revision: target.parent.revision,
            parent_model,
            model: model.id.clone(),
            preferences: target.child.clone(),
            external: model.external.is_some(),
            provider: model.external.clone(),
        })
    }

    pub(in crate::execution) fn endpoint_grants(&self) -> quip_store::ContextGrantTable {
        self.context
            .child_grants(None, self.context.effective(None), false)
    }

    pub(super) fn select_child(
        &self,
        view: &ChatView,
        parent: &ChatModelPreferences,
        daemon_model: &str,
        args: &AgentSpawnArgs,
    ) -> Result<Selection, String> {
        if view.models.is_empty() {
            return Err("This chat has no available models".into());
        }
        // The picker's fallback is for display only. A removed selection
        // must never turn a cross-model spawn into an inherited one.
        let parent_model = parent
            .model
            .as_deref()
            .unwrap_or_else(|| &self.selection(view, parent).0.id);
        let mut requested = args.effort.as_deref();
        let name = args
            .model
            .as_deref()
            .map(|name| name.trim().to_ascii_lowercase());
        let model = if let Some(name) = &name {
            let (name, suffix) = split_effort(view, name);
            if let Some(suffix) = suffix {
                if requested.is_some_and(|level| !level.eq_ignore_ascii_case(suffix)) {
                    return Err(
                        "The agent model suffix and effort disagree. Specify one effort".into(),
                    );
                }
                requested = Some(suffix);
            }
            view.child_model(name, daemon_model)?
        } else {
            view.models
                .iter()
                .find(|row| row.id == parent_model)
                .ok_or_else(|| {
                    "The parent model is unavailable. Check /model before starting a child"
                        .to_owned()
                })?
        };
        let same = model.id == parent_model;
        if same && let Some(why) = child_route_error(parent, model) {
            return Err(why.into());
        }
        let mut preferences = ChatModelPreferences {
            model: Some(model.id.clone()),
            agent_route: Some(Box::new(AgentModelRoute::from(model))),
            ..Default::default()
        };
        if let Some(external) = &model.external {
            let mut defaults = ChatModelPreferences::default();
            if same {
                defaults.effort.clone_from(&parent.effort);
            }
            let inherited = self.with_saved_effort(model, defaults).effort;
            preferences.effort = match requested {
                Some(level) => Some(explicit_effort(model, level)?.to_owned()),
                None => inherited
                    .filter(|level| external.offers_effort(level))
                    .or_else(|| external.default_effort.clone()),
            };
            let tokens = external_context(model, args.context.unwrap_or_default())?;
            preferences
                .context_by_model
                .insert(model.id.clone(), tokens);
        } else {
            preferences.thinking = match requested {
                Some(level) => ThinkingLevel::parse(explicit_effort(model, level)?)
                    .and_then(ThinkingLevel::reasoning),
                None if same => self.level_on(model, parent.thinking),
                None => self.default_level(model),
            };
            // A managed model's window is granted by the store using the
            // generation's live limits. Do not copy a parent window here.
        }
        Ok(Selection {
            parent_revision: parent.revision,
            parent_model: parent_model.to_owned(),
            model: model.id.clone(),
            preferences,
            external: model.external.is_some(),
            provider: model.external.clone(),
        })
    }
}

/// A removed model, changed endpoint or unavailable effort must never
/// redirect an agent's work, including private summaries and descendants.
pub(super) fn child_route_error(
    preferences: &ChatModelPreferences,
    model: &ChatModel,
) -> Option<&'static str> {
    let route = preferences.agent_route.as_deref()?;
    if preferences.model.as_ref() != Some(&model.id) || route != &AgentModelRoute::from(model) {
        return Some("The agent's model or provider changed. Check /model before continuing.");
    }
    let unavailable = match &model.external {
        None => preferences
            .thinking
            .is_some_and(|level| !model.thinking_levels.contains(&level)),
        Some(info) => preferences
            .effort
            .as_deref()
            .is_some_and(|level| !info.offers_effort(level)),
    };
    unavailable.then_some("The agent's effort is unavailable. Choose another level in /model.")
}

/// A real model id such as a provider's own "…-max" wins over shorthand.
fn split_effort<'a>(view: &ChatView, name: &'a str) -> (&'a str, Option<&'a str>) {
    if view.models.iter().any(|row| {
        row.id.eq_ignore_ascii_case(name)
            || row
                .display_id
                .as_ref()
                .is_some_and(|id| id.eq_ignore_ascii_case(name))
    }) {
        return (name, None);
    }
    if let Some((model, level)) = name.rsplit_once(':')
        && ThinkingLevel::parse(level).is_some()
    {
        return (model, Some(level));
    }
    if let Some(model) = name
        .strip_suffix("-max")
        .or_else(|| name.strip_suffix(" max"))
    {
        return (model, Some("max"));
    }
    (name, None)
}

impl ChatView {
    fn child_model(&self, name: &str, daemon_model: &str) -> Result<&ChatModel, String> {
        if name.is_empty() {
            return Err("The agent model cannot be empty".into());
        }
        let claude = self
            .claude
            .as_deref()
            .and_then(|resolution| match &resolution.state {
                ClaudeState::Ready(ready) => Some(ready),
                _ => None,
            });
        let alias = name.strip_prefix("claude/").unwrap_or(name);
        let claude_alias = claude.and_then(|ready| {
            ready
                .aliases
                .iter()
                .find(|(key, _)| key == alias)
                .map(|(_, id)| id.as_str())
        });
        let default = match name {
            "local" => self.local.first().map(String::as_str),
            "claude" => {
                claude.and_then(|ready| ready.models.first().map(|model| model.row.id.as_str()))
            }
            "codex" => self
                .codex
                .as_deref()
                .and_then(|resolution| match &resolution.state {
                    CodexState::Ready(ready) => ready.default_model.as_deref(),
                    _ => None,
                }),
            _ => None,
        };
        // Never let an unavailable provider or a filtered alias fall
        // through to a similarly named row on some other route.
        let allow_prefix = !matches!(name, "claude" | "codex" | "local" | "opusplan")
            && !quip_external_config::claude::models::ALIASES
                .iter()
                .any(|(key, _)| *key == alias);
        let mut candidates = Vec::new();
        let mut best = u8::MAX;
        for model in &self.models {
            let display = model.display_id.as_deref().unwrap_or(&model.id);
            let provider = model.external.as_ref().map(|info| info.provider_id);
            let rank = if model.id.eq_ignore_ascii_case(name) {
                0
            } else if name.split_once('/').is_some_and(|(owner, label)| {
                model.provider.eq_ignore_ascii_case(owner) && display.eq_ignore_ascii_case(label)
            }) {
                1
            } else if provider.is_none()
                && ((self.local.first() == Some(&model.id) && local_alias(name, daemon_model))
                    || (model.provider == "oMLX"
                        && name
                            .strip_prefix("local-")
                            .is_some_and(|id| id.eq_ignore_ascii_case(&model.id))))
            {
                2
            } else if display.eq_ignore_ascii_case(name)
                || (provider == Some(ExternalProviderId::Claude) && claude_alias == Some(&model.id))
            {
                3
            } else if default == Some(&model.id) && (provider.is_none() == (name == "local")) {
                4
            } else if allow_prefix
                && [model.id.as_str(), display, model.name.as_str()]
                    .iter()
                    .any(|label| label.to_ascii_lowercase().starts_with(name))
            {
                5
            } else if allow_prefix
                && provider == Some(ExternalProviderId::Codex)
                && display.rsplit_once('-').is_some_and(|(_, suffix)| {
                    name.len() >= 3
                        && name.bytes().all(|b| b.is_ascii_alphabetic())
                        && suffix.eq_ignore_ascii_case(name)
                })
            {
                // Short family names may appear at the end of a versioned
                // catalog id. Never choose between two matching versions.
                6
            } else {
                continue;
            };
            if rank < best {
                candidates.clear();
                best = rank;
            }
            if rank == best {
                candidates.push(model);
            }
        }
        match candidates.as_slice() {
            [row] => Ok(row),
            [] => Err(
                "The requested model is unavailable in this chat. Check /model and /login. \
                 Do not substitute another model"
                    .into(),
            ),
            _ => {
                let ids = candidates
                    .iter()
                    .take(16)
                    .map(|row| row.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "Ambiguous agent model. Specify a full id from /model ({ids})"
                ))
            }
        }
    }
}

fn local_alias(name: &str, alias: &str) -> bool {
    alias.eq_ignore_ascii_case(name)
        || name.rsplit_once('-').is_some_and(|(prefix, slot)| {
            prefix.eq_ignore_ascii_case(alias) && slot.parse::<u32>().is_ok_and(|n| n >= 2)
        })
}

fn explicit_effort<'a>(model: &'a ChatModel, requested: &str) -> Result<&'a str, String> {
    let offered: Vec<_> = match &model.external {
        Some(external) => external
            .efforts
            .iter()
            .map(|level| level.id.as_str())
            .collect(),
        None => model
            .thinking_levels
            .iter()
            .map(|level| level.as_str())
            .collect(),
    };
    if offered.is_empty() {
        return Err(format!("{} offers no effort control", model.id));
    }
    if requested.eq_ignore_ascii_case("max") {
        // A literal max always wins. Otherwise use the semantic order
        // when every effort is known, even for a descending catalog.
        // For provider-specific names retain the provider's ordering.
        if let Some(&level) = offered
            .iter()
            .find(|level| level.eq_ignore_ascii_case("max"))
        {
            return Ok(level);
        }
        if offered
            .iter()
            .any(|level| ThinkingLevel::parse(level).is_none())
        {
            return Ok(offered[offered.len() - 1]);
        }
        return Ok(offered
            .iter()
            .copied()
            .max_by_key(|level| ThinkingLevel::parse(level))
            .expect("nonempty levels"));
    }
    offered
        .iter()
        .copied()
        .find(|level| level.eq_ignore_ascii_case(requested))
        .ok_or_else(|| format!("{} offers these efforts ({})", model.id, offered.join(", ")))
}

fn external_context(model: &ChatModel, requested: ContextRequest) -> Result<u64, String> {
    let context = model
        .context
        .as_ref()
        .ok_or("The provider has no context choices for this model")?;
    let limit = match requested {
        ContextRequest::Default => context.default,
        ContextRequest::Tokens(count) => count,
        ContextRequest::Full => model.context_tokens,
    };
    context
        .choices
        .iter()
        .copied()
        .filter(|&choice| choice > 0 && choice <= limit.min(model.context_tokens))
        .max()
        .ok_or_else(|| "No available context window fits this request".to_owned())
}

#[cfg(test)]
mod tests {
    use super::super::{
        ChatEnvironment, ExternalChat, ExternalProviders, ProvidersSettings, ProvidersSource,
        chat_model,
        tests::{inference, journal_with_chat, pending_codex_chat},
    };
    use super::*;
    use quip_agent::executor::{InferenceRouter, Routing};
    use quip_types::{Billing, ChatModelChange, EnvironmentId, ReasoningLevel, RunId};
    use std::sync::Arc;

    fn request(model: Option<&str>, effort: Option<&str>) -> AgentSpawnArgs {
        AgentSpawnArgs {
            inherit_memory: false,
            model: model.map(str::to_owned),
            effort: effort.map(str::to_owned),
            context: None,
            name: None,
            reason: None,
            objective: "Review the plan".into(),
            workspace: None,
            permissions: None,
        }
    }

    #[test]
    fn a_child_on_the_same_model_gets_the_effective_level_or_its_own_choice() {
        let mut chat = inference(vec![
            chat_model("qwen-first", "oMLX", true),
            chat_model("qwen-second", "oMLX", true),
        ]);
        chat.default_model = Some("qwen-second".into());
        let view = chat.view();
        let parent = ChatModelPreferences {
            revision: 17,
            thinking: Some(ReasoningLevel::Low),
            context_tokens: Some(65_536),
            ..Default::default()
        };
        let choose = |model, effort| {
            chat.select_child(&view, &parent, "local-qwen4", &request(model, effort))
        };
        let inherited = choose(None, None).unwrap();
        assert_eq!(inherited.parent_revision, 17);
        assert_eq!(inherited.parent_model, "qwen-second");
        assert_eq!(inherited.model, "qwen-second");
        assert_eq!(inherited.preferences.thinking, Some(ReasoningLevel::Low));
        assert_eq!(inherited.preferences.context_tokens, None);
        assert!(!inherited.external);
        assert_eq!(choose(Some("qwen-SECOND"), None).unwrap(), inherited);
        let highest = choose(None, Some("max")).unwrap();
        assert_eq!(highest.preferences.thinking, Some(ReasoningLevel::Xhigh));
        let first = choose(Some("local-qwen4-2"), None).unwrap();
        assert_eq!(choose(Some("local-qwen-first"), None).unwrap(), first);
        assert_eq!(first.model, "qwen-first");
        assert_eq!(first.preferences.thinking, Some(ReasoningLevel::High));
        assert_eq!(choose(Some("omlx/qwen-first"), None).unwrap(), first);
        assert_eq!(choose(Some("qwen-f"), None).unwrap(), first);
        assert!(
            choose(Some("qwen"), None)
                .unwrap_err()
                .contains("Ambiguous")
        );
        assert!(choose(None, Some("medium")).unwrap_err().contains("xhigh"));
    }

    #[test]
    fn a_missing_route_never_silently_chooses_the_default() {
        let chat = inference(vec![
            chat_model("plain", "fixture", false),
            chat_model("fable-lookalike", "fixture", true),
            chat_model("real-max", "fixture", true),
        ]);
        let view = chat.view();
        let parent = ChatModelPreferences {
            model: Some("claude/unavailable".into()),
            ..Default::default()
        };
        let choose =
            |model, effort| chat.select_child(&view, &parent, "plain", &request(model, effort));
        assert!(choose(None, None).is_err());
        assert!(choose(Some("fable-max"), None).is_err());
        assert!(choose(Some("claude/fable"), None).is_err());
        assert!(choose(Some("codex"), None).is_err());
        assert!(choose(Some("plain"), Some("max")).is_err());
        let local = choose(Some("real-max"), None).unwrap();
        assert_eq!(local.parent_model, "claude/unavailable");
        assert_eq!(local.model, "real-max");
        assert_eq!(local.preferences.thinking, Some(ReasoningLevel::High));
    }

    async fn fable_chat(home: &std::path::Path) -> (ChatInference, SessionId) {
        let external = ExternalChat {
            providers: Arc::new(ExternalProviders::with_state(&home.join("state"))),
            environment: ChatEnvironment::stored(
                EnvironmentId::new(),
                home.to_owned(),
                vec![
                    ("HOME".into(), home.into()),
                    ("PATH".into(), "/nonexistent".into()),
                    ("ANTHROPIC_API_KEY".into(), "sk-ant-test-key".into()),
                    (
                        "ANTHROPIC_DEFAULT_FABLE_MODEL".into(),
                        "claude-fable-5-1".into(),
                    ),
                ],
            ),
            settings: ProvidersSource::Fixed(Arc::new(ProvidersSettings::default())),
        };
        let (journal, session) = journal_with_chat().await;
        let chat = ChatInference {
            journal,
            external: Some(external),
            ..inference(vec![chat_model("qwen", "oMLX", true)])
        };
        (chat, session)
    }

    #[tokio::test]
    async fn a_first_submission_after_switching_to_fable_keeps_the_local_thinking_level() {
        let home = tempfile::tempdir().unwrap();
        let (chat, _) = fable_chat(home.path()).await;
        let id = "claude/claude-fable-5-1";
        let mut preferences = ChatModelPreferences::default();
        for change in [
            ChatModelChange::Thinking(ReasoningLevel::High),
            ChatModelChange::Model(id.into()),
            ChatModelChange::Effort(Some("max".into())),
            ChatModelChange::Context(Some(200_000)),
        ] {
            chat.apply(&mut preferences, change).unwrap();
        }
        assert_eq!(preferences.thinking, Some(ReasoningLevel::High));
        assert_eq!(preferences.effort.as_deref(), Some("max"));
        assert_eq!(preferences.context_by_model[id], 200_000);
        chat.validate_first(&preferences).unwrap();

        let mut invalid = preferences.clone();
        invalid.effort = Some("unsupported".into());
        assert!(chat.validate_first(&invalid).is_err());
        let mut invalid = preferences.clone();
        invalid.context_by_model.insert(id.into(), 1);
        assert!(chat.validate_first(&invalid).is_err());

        chat.apply(&mut preferences, ChatModelChange::Model("qwen".into()))
            .unwrap();
        assert_eq!(preferences.thinking, Some(ReasoningLevel::High));
        assert_eq!(preferences.effort, None);
        assert_eq!(preferences.context_by_model[id], 200_000);
        // Removing the inactive provider must leave the new selection usable.
        let local = inference(vec![chat_model("qwen", "oMLX", true)]);
        local.validate_first(&preferences).unwrap();
    }

    #[tokio::test]
    async fn child_capacity_uses_provider_windows_and_keeps_external_models_out_of_local_counts() {
        let home = tempfile::tempdir().unwrap();
        let (chat, session) = fable_chat(home.path()).await;
        let models = chat.child_models();
        let fable = models
            .iter()
            .find(|row| row["model"] == "claude/claude-fable-5-1")
            .unwrap();
        assert_eq!(fable["child_context"]["default_window_tokens"], 400_000);
        assert_eq!(fable["child_context"]["full_window_tokens"], 1_000_000);
        let status = chat
            .child_capacity(session, || quip_store::AgentPolicy::new("test".into()))
            .await
            .unwrap();
        assert_eq!(status["model"], "qwen");
        assert_eq!(status["backend"], "endpoint");
        assert!(status.get("chats_at_once").is_none());
        assert_eq!(status["full_window_tokens"], 262_144);
        let mut prefs = chat.preferences(session).await.unwrap();
        let id = "claude/claude-fable-5-1";
        chat.apply(&mut prefs, ChatModelChange::Model(id.into()))
            .unwrap();
        chat.journal
            .call(move |store| store.set_chat_model_preferences(session, prefs, 1))
            .await
            .unwrap();
        let external = chat
            .child_capacity(session, || quip_store::AgentPolicy::new("test".into()))
            .await
            .unwrap();
        assert!(external["additional_agents"]["parallel_now"].is_null());
        assert!(
            external["additional_agents"]["including_queued"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(external["backend"], "external");
        assert_eq!(external["model"], id);
        assert_eq!(external["default_window_tokens"], 400_000);
        assert_eq!(external["full_window_tokens"], 1_000_000);
        for key in ["chats_at_once", "pool_tokens", "running", "waiting"] {
            assert!(external.get(key).is_none());
        }
    }

    #[tokio::test]
    async fn fable_max_resolves_the_configured_alias_without_growing_its_context() {
        let home = tempfile::tempdir().unwrap();
        let (chat, session) = fable_chat(home.path()).await;
        let selected = chat
            .child_selection(session, "qwen", &request(Some("fable-max"), None))
            .await
            .unwrap();
        let id = "claude/claude-fable-5-1";
        assert_eq!(selected.parent_model, "qwen");
        assert_eq!(selected.model, id);
        assert_eq!(selected.preferences.model.as_deref(), Some(id));
        assert_eq!(selected.preferences.thinking, None);
        assert_eq!(selected.preferences.effort.as_deref(), Some("max"));
        assert_eq!(selected.preferences.context_by_model[id], 400_000);
        assert!(selected.external);
        assert_eq!(
            selected.provider.as_ref().unwrap().wire_model,
            "claude-fable-5-1"
        );
        let view = chat.view();
        let parent = ChatModelPreferences::default();
        let choose = |name, effort, context| {
            let mut args = request(Some(name), effort);
            args.context = Some(context);
            chat.select_child(&view, &parent, "qwen", &args)
        };
        for alias in ["fable", "CLAUDE/FABLE", "claude-fable-5-1", id] {
            assert_eq!(
                choose(alias, Some("max"), ContextRequest::Default).unwrap(),
                selected
            );
        }
        assert!(choose("fable-max", Some("low"), ContextRequest::Full).is_err());
        assert!(choose("fable", Some("off"), ContextRequest::Default).is_err());
        assert!(choose("fable", None, ContextRequest::Tokens(123_456)).is_err());
        let smaller = choose("fable", None, ContextRequest::Tokens(300_000)).unwrap();
        assert_eq!(smaller.preferences.context_by_model[id], 200_000);
        assert_eq!(smaller.preferences.effort.as_deref(), Some("high"));
        let full = choose("claude/fable:max", None, ContextRequest::Full).unwrap();
        assert_eq!(full.preferences.context_by_model[id], 1_000_000);
        let inherited = chat
            .select_child(&view, &full.preferences, "qwen", &request(None, None))
            .unwrap();
        assert_eq!(inherited.parent_model, id);
        assert_eq!(inherited.preferences, selected.preferences);
        let local = chat
            .select_child(
                &view,
                &full.preferences,
                "qwen",
                &request(Some("qwen"), Some("low")),
            )
            .unwrap();
        assert_eq!(local.preferences.thinking, Some(ReasoningLevel::Low));
        assert!(local.preferences.context_by_model.is_empty());
    }

    async fn save(chat: &ChatInference, session: SessionId, preferences: ChatModelPreferences) {
        chat.journal
            .call(move |store| store.set_chat_model_preferences(session, preferences, 2))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_first_codex_child_pins_the_login_billing_before_approval() {
        use quip_models::wire::codex_pipe::{AccountKind, AccountSummary};
        let root = tempfile::tempdir().unwrap();
        let (chat, session) = pending_codex_chat(&root).await;
        let external = chat.external.as_ref().unwrap();
        external.providers.fake_codex_login_reply(AccountSummary {
            kind: AccountKind::ApiKey,
            plan_type: None,
        });

        // A listing and a local child leave the login unread.
        let id = "codex/gpt-5.5";
        let view = chat.view();
        let listed = view.models.iter().find(|row| row.id == id).unwrap();
        assert_eq!(listed.external.as_ref().unwrap().billing, Billing::Unknown);
        chat.child_selection(session, "qwen", &request(None, None))
            .await
            .unwrap();
        assert_eq!(
            external.codex().status().transport.unwrap().kind,
            "codex_login"
        );

        // The prompt and the saved route must both describe the resolved account.
        let selected = chat
            .child_selection(session, "qwen", &request(Some(id), None))
            .await
            .unwrap();
        assert_eq!(selected.model, id);
        assert_eq!(
            selected.provider.as_ref().unwrap().billing,
            Billing::Metered
        );
        assert!(matches!(
            selected.preferences.agent_route.as_deref(),
            Some(AgentModelRoute::External {
                billing: Billing::Metered,
                ..
            })
        ));
        save(&chat, session, selected.preferences).await;
        if let Routing::Blocked(why) = chat.route(session, None, false).await.unwrap() {
            panic!("{why}");
        }
    }

    #[tokio::test]
    async fn a_local_agent_never_follows_a_removed_model_or_clamped_effort() {
        let (journal, session) = journal_with_chat().await;
        let default = chat_model("default", "oMLX", true);
        let mut chosen = chat_model("second", "oMLX", true);
        let mut chat = ChatInference {
            journal,
            ..inference(vec![default.clone(), chosen.clone()])
        };
        let selection = chat
            .child_selection(session, "default", &request(Some("second"), Some("max")))
            .await
            .unwrap();
        save(&chat, session, selection.preferences).await;
        assert!(matches!(
            chat.route(session, None, false).await.unwrap(),
            Routing::Ready(_)
        ));
        chosen.thinking_levels = vec![ReasoningLevel::Low];
        chat.models = vec![default.clone(), chosen].into();
        assert!(
            matches!(chat.route(session, None, false).await.unwrap(), Routing::Blocked(why) if why.contains("effort"))
        );
        chat.models = vec![default].into();
        for run in [None, Some(RunId::new())] {
            assert!(matches!(
                chat.route(session, run, false).await.unwrap(),
                Routing::Blocked(_)
            ));
        }
        let mut preferences = chat.preferences(session).await.unwrap();
        chat.apply(&mut preferences, ChatModelChange::Model("default".into()))
            .unwrap();
        save(&chat, session, preferences).await;
        assert!(
            matches!(chat.route(session, None, false).await.unwrap(), Routing::Ready(route) if route.model.as_deref() == Some("default"))
        );
    }

    #[tokio::test]
    async fn a_provider_agent_checks_the_destination_for_each_request_and_descendant() {
        let home = tempfile::tempdir().unwrap();
        let (mut chat, session) = fable_chat(home.path()).await;
        let selection = chat
            .child_selection(session, "qwen", &request(Some("fable-max"), None))
            .await
            .unwrap();
        let row = chat
            .view()
            .models
            .into_iter()
            .find(|m| m.id == selection.model)
            .unwrap();
        let check = |change: fn(&mut ExternalModelInfo)| {
            let mut changed = row.clone();
            change(changed.external.as_mut().unwrap());
            assert!(child_route_error(&selection.preferences, &changed).is_some());
        };
        check(|info| info.wire_model.push_str("-other"));
        check(|info| info.endpoint_label = "new.invalid".into());
        check(|info| info.billing = Billing::Free);
        check(|info| info.efforts.clear());
        save(&chat, session, selection.preferences).await;
        assert!(matches!(
            chat.route(session, None, false).await.unwrap(),
            Routing::Ready(_)
        ));
        // The same catalog id now points to a local model.
        chat.external = None;
        chat.models = vec![chat_model(&selection.model, "oMLX", true)].into();
        assert!(matches!(
            chat.route(session, None, false).await.unwrap(),
            Routing::Blocked(_)
        ));
        assert!(
            chat.child_selection(session, "qwen", &request(None, None))
                .await
                .is_err()
        );
        // A deliberate /model selection accepts the new destination.
        let mut preferences = chat.preferences(session).await.unwrap();
        chat.apply(&mut preferences, ChatModelChange::Model(selection.model))
            .unwrap();
        save(&chat, session, preferences).await;
        assert!(matches!(
            chat.route(session, None, false).await.unwrap(),
            Routing::Ready(_)
        ));
    }

    #[tokio::test]
    async fn max_preserves_the_providers_order_for_custom_efforts() {
        let home = tempfile::tempdir().unwrap();
        let (chat, _) = fable_chat(home.path()).await;
        let mut view = chat.view();
        let row = view
            .models
            .iter_mut()
            .find(|row| row.external.is_some())
            .unwrap();
        let levels = &mut row.external.as_mut().unwrap().efforts;
        *levels = ["low", "xhigh", "ultra"]
            .into_iter()
            .map(|id| quip_types::EffortOption {
                id: id.into(),
                ..Default::default()
            })
            .collect();
        assert_eq!(explicit_effort(row, "max").unwrap(), "ultra");
        assert_eq!(explicit_effort(row, "xhigh").unwrap(), "xhigh");
    }

    #[test]
    fn all_supported_effort_pairs_resolve_to_the_exact_child() {
        use quip_types::{EffortOption, ModelContext};
        let chat = inference(vec![
            chat_model("qwen", "oMLX", true),
            chat_model("other-local", "llama", true),
        ]);
        let mut view = chat.view();
        for (provider, slug, levels) in [
            (
                ExternalProviderId::Claude,
                "claude/claude-fable-5-1",
                "low medium high xhigh max",
            ),
            (
                ExternalProviderId::Claude,
                "claude/claude-opus-5-5",
                "low medium high xhigh max",
            ),
            (
                ExternalProviderId::Codex,
                "codex/gpt-5.5",
                "low medium high xhigh",
            ),
            (
                ExternalProviderId::Codex,
                "codex/astra",
                "low medium high xhigh max",
            ),
        ] {
            let wire = slug.split_once('/').unwrap().1;
            view.models.push(ChatModel {
                id: slug.to_owned(),
                name: wire.into(),
                display_id: Some(wire.into()),
                provider: slug.split_once('/').unwrap().0.into(),
                context_tokens: 400_000,
                context: Some(ModelContext {
                    choices: vec![200_000, 400_000],
                    default: 200_000,
                    reason: String::new(),
                }),
                external: Some(ExternalModelInfo {
                    provider_id: provider,
                    wire_model: wire.to_owned(),
                    api_window: 400_000,
                    efforts: levels
                        .split_whitespace()
                        .rev()
                        .map(|level| EffortOption {
                            id: level.into(),
                            ..Default::default()
                        })
                        .collect(),
                    default_effort: Some("medium".into()),
                    image_tier: None,
                    billing: Billing::Metered,
                    endpoint_label: "fixture.invalid".into(),
                    via: None,
                    untested: false,
                }),
                ..Default::default()
            });
        }
        let mut pairs = Vec::new();
        for row in &view.models {
            if let Some(info) = &row.external {
                for level in &info.efforts {
                    pairs.push((row, level.id.as_str()));
                }
            } else {
                for level in &row.thinking_levels {
                    pairs.push((row, level.as_str()));
                }
            }
        }
        let mut count = 0;
        for (parent, level) in &pairs {
            let prior = chat
                .select_child(
                    &view,
                    &Default::default(),
                    "qwen",
                    &request(Some(&parent.id), Some(level)),
                )
                .unwrap();
            for (model, target) in &pairs {
                for ctx in [ContextRequest::Full, ContextRequest::Default] {
                    let mut args = request(Some(&model.id), Some(target));
                    args.context = Some(ctx);
                    let child = chat
                        .select_child(&view, &prior.preferences, "qwen", &args)
                        .unwrap();
                    assert_eq!(prior.model, child.parent_model);
                    assert_eq!(child.model, model.id);
                    assert_eq!(child_route_error(&child.preferences, model), None);
                    let effort = child
                        .preferences
                        .effort
                        .as_deref()
                        .or_else(|| child.preferences.thinking.map(|r| r.as_str()));
                    assert_eq!(effort, Some(*target));
                    if child.external {
                        assert_eq!(
                            child.preferences.context_by_model[&model.id],
                            if ctx == ContextRequest::Full {
                                400_000
                            } else {
                                200_000
                            }
                        );
                    }
                    count += 1;
                }
            }
            assert!(
                chat.select_child(
                    &view,
                    &prior.preferences,
                    "qwen",
                    &request(Some("removed-model"), None)
                )
                .is_err()
            );
            assert!(
                chat.select_child(
                    &view,
                    &prior.preferences,
                    "qwen",
                    &request(Some("qwen"), Some("unknown"))
                )
                .is_err()
            );
        }
        assert!(pairs.len() >= 25);
        println!(
            "Verified {} models, {} model-effort choices, {} routes and contexts",
            view.models.len(),
            pairs.len(),
            count
        );
    }
}
