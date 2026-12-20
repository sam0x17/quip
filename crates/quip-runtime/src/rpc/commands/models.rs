//! The commands that change the bound chat's model, thinking level and
//! context size. Each reads the chat's model settings, builds one change
//! from them and sets it with the revision rule of [`Expected`], so a model
//! and its level change in one revision.

use super::{Answer, Data, Expected};
use crate::{
    chat_setup::ModelChoice,
    rpc::{
        Shared, hydrate::chat_models, output::Mark, pool::Pool, requests::Ticket, shape, unexpected,
    },
};
use quip_types::{
    ChatModel, ChatModelChange, ChatModelState, ChatModelUpdate, ClientAction,
    InvalidThinkingLevel, ReasoningLevel, Revision, ServerResult,
    rpc::{RpcError, RpcErrorCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// Reads the chat's model settings, asks `plan` for a change and sets it.
/// `plan` answers `None` when there is nothing to change. Returns the
/// settings afterwards and the mark the answer follows: the chat's head
/// once the change is journaled.
async fn change_models(
    pool: &Arc<Pool>,
    ticket: &Ticket,
    expected: Expected,
    plan: impl Fn(&ChatModelState) -> Result<Option<ChatModelChange>, RpcError>,
) -> Result<(ChatModelState, Option<Mark>), RpcError> {
    pool.binding.check()?;
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    for attempt in 0.. {
        let state = chat_models(&mut lease, session_id).await?;
        let Some(change) = plan(&state)? else {
            return Ok((state, None));
        };
        if attempt == 0 {
            ticket.submit()?;
        }
        let update = ClientAction::SetChatModels(ChatModelUpdate {
            session_id,
            expected_revision: expected.revision(state.preferences.revision),
            change,
        });
        match lease.request(update).await {
            Ok(ServerResult::ChatModels(state)) => {
                let heads = ClientAction::WaitEvents {
                    session_id,
                    after: 0,
                    limit: 0,
                    preview: None,
                    wait_ms: 0,
                };
                let ServerResult::EventWait(wait) = lease.request(heads).await? else {
                    return Err(unexpected("event"));
                };
                let mark = Mark::new(pool.binding.generation, wait.session_head);
                return Ok((state, Some(mark)));
            }
            Ok(_) => return Err(unexpected("chat model")),
            Err(error) if expected.retries(&error, attempt) => {}
            Err(error) => return Err(error),
        }
    }
    unreachable!("the second conflict is returned")
}

fn answer(data: Value, through: Option<Mark>) -> Answer {
    Answer {
        data: Data::Value(data),
        receipt: None,
        through,
    }
}

/// The model the chat uses.
fn current(state: &ChatModelState) -> Option<&ChatModel> {
    state
        .models
        .iter()
        .find(|model| model.id == state.display.model)
}

/// The chat's thinking level.
fn level_of(state: &ChatModelState) -> &str {
    &state.display.thinking
}

/// The level `name` asks for, one of the seven `set_thinking_level` takes,
/// clamped to `offered`: that level, else the nearest offered above it,
/// else the nearest below. `None` for a model without levels.
fn clamped(name: &str, offered: &[ReasoningLevel]) -> Result<Option<ReasoningLevel>, RpcError> {
    // A choice's level is any of the seven, which it clamps.
    let wanted =
        ModelChoice {
            model: None,
            thinking: Some(name.parse().map_err(|error: InvalidThinkingLevel| {
                RpcError::invalid_request(error.to_string())
            })?),
            scope: None,
        };
    Ok(wanted.thinking.and_then(|level| level.clamp(offered)))
}

/// The models cycling goes through: the chat's scope, in its order, when it
/// has one, else every model.
fn cycled(state: &ChatModelState) -> Vec<&ChatModel> {
    let scope = &state.preferences.scoped_models;
    if scope.is_empty() {
        state.models.iter().collect()
    } else {
        scope
            .iter()
            .filter_map(|id| state.models.iter().find(|model| model.id == *id))
            .collect()
    }
}

/// The model after the current one in `models`, or `None` when there is
/// no other.
fn next_model<'a>(models: &[&'a ChatModel], current: &str) -> Option<&'a ChatModel> {
    match models.iter().position(|model| model.id == current) {
        _ if models.is_empty() => None,
        Some(_) if models.len() == 1 => None,
        Some(index) => Some(models[(index + 1) % models.len()]),
        None => Some(models[0]),
    }
}

/// The choice cycling to `next` makes: that model, with its scoped level
/// when the scope gives it one, else the chat's level, which carries across
/// a model change, or the daemon's default when the current model has no
/// levels. The level is clamped to `next`.
fn cycle_choice(state: &ChatModelState, next: &ChatModel) -> ModelChoice {
    let carried = match current(state) {
        Some(model) if !model.thinking_levels.is_empty() => state.display.thinking.parse().ok(),
        _ => state.default_thinking.map(Into::into),
    };
    ModelChoice {
        model: Some(next.id.clone()),
        thinking: state
            .preferences
            .scoped_thinking
            .get(&next.id)
            .copied()
            .or(carried),
        scope: None,
    }
}

/// The level after `current` among a model's levels, wrapping around, or
/// `None` for a model without thinking. A model with one level cycles to it.
fn next_level(levels: &[ReasoningLevel], current: &str) -> Option<ReasoningLevel> {
    if !levels.iter().any(|level| *level != ReasoningLevel::Off) {
        return None;
    }
    let next = levels
        .iter()
        .position(|level| level.as_str() == current)
        .map_or(0, |index| (index + 1) % levels.len());
    Some(levels[next])
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Revisioned {
    expected_revision: Option<Revision>,
}

fn expected(command: &str, record: &Value) -> Result<Expected, RpcError> {
    let Revisioned { expected_revision } = super::fields(command, record.clone())?;
    Ok(Expected::new(expected_revision))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetModel {
    provider: String,
    model_id: String,
}

/// `set_model`: selects a model the daemon routes, answering it in the
/// shape `get_available_models` lists it.
pub(super) async fn set_model(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let expected = expected("set_model", &record)?;
    let SetModel { provider, model_id } = super::fields("set_model", record)?;
    let pool = shared.pool();
    let (state, through) = change_models(&pool, ticket, expected, |state| {
        let found = state
            .models
            .iter()
            .any(|model| model.provider == provider && model.id == model_id);
        if !found {
            return Err(RpcError::new(
                RpcErrorCode::NotFound,
                format!("Model not found: {provider}/{model_id}"),
            ));
        }
        Ok(Some(ChatModelChange::Model(model_id.clone())))
    })
    .await?;
    let model = state
        .models
        .iter()
        .find(|model| model.id == model_id)
        .ok_or_else(|| unexpected("chat model"))?;
    Ok(answer(shape::model(model), through))
}

/// `cycle_model`: selects the next model of the chat's scope, or of every
/// model, with its level, or answers `null` when there is no other.
pub(super) async fn cycle_model(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let expected = expected("cycle_model", &record)?;
    let pool = shared.pool();
    let (state, through) = change_models(&pool, ticket, expected, |state| {
        let models = cycled(state);
        Ok(next_model(&models, &state.display.model).map(|next| {
            cycle_choice(state, next)
                .change(state, false)
                // The daemon already selects the next model, as when the
                // saved model is one it no longer routes.
                .unwrap_or(ChatModelChange::Model(next.id.clone()))
        }))
    })
    .await?;
    if through.is_none() {
        return Ok(answer(Value::Null, None));
    }
    let model = current(&state).ok_or_else(|| unexpected("chat model"))?;
    Ok(answer(
        json!({
            "model": shape::model(model),
            "thinkingLevel": level_of(&state),
            "isScoped": !state.preferences.scoped_models.is_empty(),
        }),
        through,
    ))
}

#[derive(Deserialize)]
struct SetThinkingLevel {
    level: String,
}

/// `set_thinking_level`: one of seven levels, from `off` to `max`, clamped
/// to the levels the chat's model offers. Answers the level applied, `off`
/// for a model without thinking.
pub(super) async fn set_thinking_level(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let expected = expected("set_thinking_level", &record)?;
    let SetThinkingLevel { level } = super::fields("set_thinking_level", record)?;
    clamped(&level, &[])?;
    let pool = shared.pool();
    let (state, through) = change_models(&pool, ticket, expected, |state| {
        let offered = current(state).map_or(&[][..], |model| &model.thinking_levels[..]);
        Ok(clamped(&level, offered)?.map(ChatModelChange::Thinking))
    })
    .await?;
    let applied = match through {
        Some(_) => level_of(&state),
        None => ReasoningLevel::Off.as_str(),
    };
    Ok(answer(json!({ "level": applied }), through))
}

/// `cycle_thinking_level`: the model's next level, or `null` for a model
/// without thinking.
pub(super) async fn cycle_thinking_level(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let expected = expected("cycle_thinking_level", &record)?;
    let pool = shared.pool();
    let (state, through) = change_models(&pool, ticket, expected, |state| {
        let offered = current(state).map_or(&[][..], |model| &model.thinking_levels[..]);
        Ok(next_level(offered, &state.display.thinking).map(ChatModelChange::Thinking))
    })
    .await?;
    if through.is_none() {
        return Ok(answer(Value::Null, None));
    }
    Ok(answer(json!({ "level": level_of(&state) }), through))
}

#[derive(Deserialize)]
struct SetContextTokens {
    /// Absent is an error; `null` is automatic sizing.
    #[serde(default, deserialize_with = "present")]
    tokens: Option<Value>,
}

/// A field that is present, `null` included.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// The context size a `tokens` value asks for, checked against the sizes
/// the daemon offers.
fn context_change(tokens: &Value, state: &ChatModelState) -> Result<ChatModelChange, RpcError> {
    let tokens = match tokens {
        Value::Null => return Ok(ChatModelChange::Context(None)),
        tokens => tokens.as_u64().ok_or_else(|| {
            RpcError::invalid_request("tokens must be a whole number of tokens, or null")
        })?,
    };
    if state.context_choices.contains(&tokens) {
        return Ok(ChatModelChange::Context(Some(tokens)));
    }
    let choices: Vec<String> = state.context_choices.iter().map(u64::to_string).collect();
    Err(RpcError::invalid_request(if choices.is_empty() {
        format!(
            "context size {tokens} is unavailable; the daemon offers no sizes, so send null for automatic sizing"
        )
    } else {
        format!(
            "context size {tokens} is unavailable; choose one of {} tokens, or null for automatic sizing",
            choices.join(", ")
        )
    }))
}

/// `set_context_tokens`: one of the context sizes the daemon offers, or
/// `null` for automatic sizing. Answers the chat's effective size.
pub(super) async fn set_context_tokens(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let expected = expected("set_context_tokens", &record)?;
    let SetContextTokens { tokens } = super::fields("set_context_tokens", record)?;
    let tokens = tokens.ok_or_else(|| {
        RpcError::invalid_request("set_context_tokens needs tokens: a number of tokens, or null")
    })?;
    let pool = shared.pool();
    let (state, through) = change_models(&pool, ticket, expected, |state| {
        context_change(&tokens, state).map(Some)
    })
    .await?;
    Ok(answer(
        json!({"contextTokens": state.display.context_tokens}),
        through,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{ChatModelPreferences, DisplayProfile, SessionId};
    use std::collections::BTreeMap;

    fn model(id: &str, levels: &[ReasoningLevel]) -> ChatModel {
        ChatModel {
            id: id.into(),
            name: id.into(),
            provider: "local".into(),
            thinking_levels: levels.to_vec(),
            ..ChatModel::default()
        }
    }

    fn state(models: Vec<ChatModel>, model: &str, thinking: &str) -> ChatModelState {
        ChatModelState {
            turn_preferences: None,
            session_id: SessionId::new(),
            preferences: ChatModelPreferences::default(),
            models,
            display: DisplayProfile {
                model: model.into(),
                thinking: thinking.into(),
                context_tokens: 65_536,
                automatic_compaction: true,
                context_policy: None,
            },
            context_limit: 65_536,
            context_choices: vec![32_768, 65_536],
            context_reason: String::new(),
            context_hint: String::new(),
            context_conservative: false,
            default_thinking: Some(ReasoningLevel::High),
            providers: Vec::new(),
            switch_thinking: Default::default(),
            switch_effort: Default::default(),
            thinking_default: None,
        }
    }

    use ReasoningLevel::{High, Low, Off, Xhigh};

    #[test]
    fn cycling_goes_through_the_scope_in_order_and_needs_another_model() {
        let mut chat = state(
            vec![model("a", &[]), model("b", &[]), model("c", &[])],
            "a",
            "off",
        );
        let ids = |chat: &ChatModelState| {
            let models = cycled(chat);
            next_model(&models, &chat.display.model).map(|model| model.id.clone())
        };
        assert_eq!(ids(&chat).as_deref(), Some("b"));
        chat.display.model = "c".into();
        assert_eq!(ids(&chat).as_deref(), Some("a"));
        // A scope cycles in its own order and skips models no longer routed.
        chat.preferences.scoped_models = vec!["c".into(), "gone".into(), "b".into()];
        assert_eq!(ids(&chat).as_deref(), Some("b"));
        chat.display.model = "a".into();
        assert_eq!(ids(&chat).as_deref(), Some("c"));
        chat.preferences.scoped_models = vec!["a".into()];
        assert_eq!(ids(&chat), None);
        let single = state(vec![model("a", &[])], "a", "off");
        assert_eq!(ids(&single), None);
        assert_eq!(ids(&state(Vec::new(), "a", "off")), None);
    }

    #[test]
    fn a_cycled_model_gets_its_scoped_level_or_the_chats_clamped_to_it() {
        let mut chat = state(
            vec![model("a", &[Off, Low, High]), model("b", &[Off, Xhigh])],
            "a",
            "low",
        );
        let next = chat.models[1].clone();
        // The chat's level carries over, clamped up to the nearest offered.
        assert_eq!(
            cycle_choice(&chat, &next).change(&chat, false),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("b".into()),
                ChatModelChange::Thinking(Xhigh),
            ]))
        );
        chat.preferences.scoped_models = vec!["a".into(), "b".into()];
        chat.preferences.scoped_thinking = BTreeMap::from([("b".into(), "off".parse().unwrap())]);
        assert_eq!(
            cycle_choice(&chat, &next).change(&chat, false),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("b".into()),
                ChatModelChange::Thinking(Off),
            ]))
        );
        // A model without levels carries the daemon's default instead.
        let plain = state(vec![model("p", &[]), model("q", &[Low, High])], "p", "off");
        let choice = cycle_choice(&plain, &plain.models[1]);
        assert_eq!(choice.thinking.map(|level| level.as_str()), Some("high"));
    }

    #[test]
    fn thinking_cycles_through_the_models_levels() {
        assert_eq!(next_level(&[Off, Low, High], "off"), Some(Low));
        assert_eq!(next_level(&[Off, Low, High], "high"), Some(Off));
        // A level the model does not list starts the cycle over.
        assert_eq!(next_level(&[Off, Low, High], "xhigh"), Some(Off));
        assert_eq!(next_level(&[High], "high"), Some(High));
        assert_eq!(next_level(&[Off], "off"), None);
        assert_eq!(next_level(&[], "off"), None);
    }

    #[test]
    fn a_requested_level_is_clamped_to_the_models_levels() {
        assert_eq!(clamped("medium", &[Off, Low, High]).unwrap(), Some(High));
        assert_eq!(clamped("max", &[Off, Low, High]).unwrap(), Some(High));
        assert_eq!(clamped("minimal", &[Low, Xhigh]).unwrap(), Some(Low));
        assert_eq!(clamped("off", &[]).unwrap(), None);
        let unknown = clamped("telepathy", &[Low]).unwrap_err();
        assert_eq!(unknown.code, RpcErrorCode::InvalidRequest);
        assert!(
            unknown.message.starts_with("Invalid thinking level"),
            "{unknown}"
        );
    }

    #[test]
    fn a_context_size_must_be_offered_and_null_is_automatic() {
        let chat = state(vec![model("a", &[])], "a", "off");
        assert_eq!(
            context_change(&Value::Null, &chat).unwrap(),
            ChatModelChange::Context(None)
        );
        assert_eq!(
            context_change(&json!(32_768), &chat).unwrap(),
            ChatModelChange::Context(Some(32_768))
        );
        let refused = context_change(&json!(1000), &chat).unwrap_err();
        assert_eq!(refused.code, RpcErrorCode::InvalidRequest);
        assert!(refused.message.contains("32768, 65536"), "{refused}");
        let fractional = context_change(&json!(1.5), &chat).unwrap_err();
        assert_eq!(fractional.code, RpcErrorCode::InvalidRequest);
    }
}
