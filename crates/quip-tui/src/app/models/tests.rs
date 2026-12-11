//! Ctrl+P's model switch, with the level the chat's model scope gives the
//! next model, and the status and footer once the daemon applied it; and the
//! panel's search ranking.

use super::super::tests::{attached, key, model_state};
use super::*;
use crate::network::Update;
use quip_types::PiThinkingLevel;
use std::collections::BTreeMap;

fn acknowledge(app: &mut App, state: &ChatModelState, change: Option<ChatModelChange>) {
    app.update(Update::ChatModels {
        session_id: state.session_id,
        state: Some(Box::new(state.clone())),
        change,
        error: None,
    });
}

/// Presses `key`, takes the chat model update it sent, and acknowledges it
/// with the state the daemon would give: a batch's level, or the chat's
/// level clamped to the new model, as the daemon keeps it on a switch.
fn press(
    app: &mut App,
    state: &mut ChatModelState,
    code: KeyCode,
    modifiers: KeyModifiers,
) -> ChatModelChange {
    let (actions, mut messages) = mpsc::channel(4);
    app.key(key(code, modifiers), &actions);
    let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
        panic!("expected a chat model update");
    };
    assert_eq!(update.expected_revision, state.preferences.revision);
    let changes = match &update.change {
        ChatModelChange::Batch(changes) => changes.clone(),
        change => vec![change.clone()],
    };
    let mut level = parse_level(&state.display.thinking);
    for change in &changes {
        match change {
            ChatModelChange::Model(id) => {
                state.preferences.model = Some(id.clone());
                state.display.model = id.clone();
            }
            ChatModelChange::Thinking(chosen) => level = Some(*chosen),
            change => panic!("unexpected change {change:?}"),
        }
    }
    let levels = thinking_levels(state).to_vec();
    state.display.thinking = level
        .and_then(|level| clamp_level(level, &levels))
        .unwrap_or(ReasoningLevel::Off)
        .as_str()
        .into();
    state.preferences.revision += 1;
    acknowledge(app, state, Some(update.change.clone()));
    update.change
}

fn ctrl_p(app: &mut App, state: &mut ChatModelState) -> ChatModelChange {
    press(app, state, KeyCode::Char('p'), KeyModifiers::CONTROL)
}

fn footer(app: &mut App) -> String {
    app.inline_document(120, 32).last().unwrap().to_string()
}

/// Ctrl+P sends a scoped model's level with the model as one batch,
/// clamped to the model's levels, and the model alone when the scope gives
/// it no level or the model has none. Each switch reports the model's name
/// and, when it has levels, the level, as the reference does.
#[test]
fn ctrl_p_applies_the_level_the_scope_gives_the_next_model() {
    use ChatModelChange::{Batch, Model, Thinking};
    let mut app = attached();
    let mut state = model_state(&app);
    state.models.push(ChatModel {
        id: "plain".into(),
        name: String::new(),
        provider: "external".into(),
        ..Default::default()
    });
    state.preferences.scoped_models = [
        "qwen-abliterated",
        "qwen-standard",
        "non-reasoning",
        "plain",
    ]
    .map(String::from)
    .to_vec();
    state.preferences.scoped_thinking = BTreeMap::from([
        ("qwen-standard".to_owned(), PiThinkingLevel::Medium),
        ("non-reasoning".to_owned(), PiThinkingLevel::High),
        ("plain".to_owned(), PiThinkingLevel::High),
    ]);
    acknowledge(&mut app, &state, None);
    // `medium` clamps up to `high` on qwen-standard.
    assert_eq!(
        ctrl_p(&mut app, &mut state),
        Batch(vec![
            Model("qwen-standard".into()),
            Thinking(ReasoningLevel::High)
        ])
    );
    assert_eq!(app.status, "Switched to Standard Qwen (thinking: high)");
    // `high` clamps down to `off`, the only level non-reasoning offers, and
    // a model without levels other than `off` names none.
    assert_eq!(
        ctrl_p(&mut app, &mut state),
        Batch(vec![
            Model("non-reasoning".into()),
            Thinking(ReasoningLevel::Off)
        ])
    );
    assert_eq!(app.status, "Switched to Other model");
    // A model without levels takes none, and one without a name shows its
    // ID.
    assert_eq!(ctrl_p(&mut app, &mut state), Model("plain".into()));
    assert_eq!(app.status, "Switched to plain");
    // The scope gives qwen-abliterated no level, so the daemon picks one;
    // `off` is not named.
    assert_eq!(
        ctrl_p(&mut app, &mut state),
        Model("qwen-abliterated".into())
    );
    assert_eq!(app.status, "Switched to Abliterated Qwen");
    assert!(footer(&mut app).contains("qwen-abliterated • thinking off"));
}

/// `--models a:high,b` and then Ctrl+P twice: `b` keeps the chat's level,
/// and returning to `a` restores `high` after the level changed on `b`.
/// The footer follows each switch. `/model ID` still reports `Model: ID`.
#[test]
fn ctrl_p_keeps_the_level_for_an_unscoped_model_and_restores_a_scoped_one() {
    use ChatModelChange::{Batch, Model, Thinking};
    let mut app = attached();
    let mut state = model_state(&app);
    state.preferences.scoped_models = ["qwen-abliterated", "qwen-standard"]
        .map(String::from)
        .to_vec();
    state.preferences.scoped_thinking =
        BTreeMap::from([("qwen-abliterated".to_owned(), ReasoningLevel::High.into())]);
    acknowledge(&mut app, &state, None);
    assert!(footer(&mut app).contains("qwen-abliterated • high"));

    assert_eq!(ctrl_p(&mut app, &mut state), Model("qwen-standard".into()));
    assert_eq!(app.status, "Switched to Standard Qwen (thinking: high)");
    assert!(footer(&mut app).contains("qwen-standard • high"));

    press(&mut app, &mut state, KeyCode::Tab, KeyModifiers::SHIFT);
    assert_eq!(app.status, "Thinking level: xhigh");
    assert!(footer(&mut app).contains("qwen-standard • xhigh"));

    assert_eq!(
        ctrl_p(&mut app, &mut state),
        Batch(vec![
            Model("qwen-abliterated".into()),
            Thinking(ReasoningLevel::High)
        ])
    );
    assert_eq!(app.status, "Switched to Abliterated Qwen (thinking: high)");
    assert!(footer(&mut app).contains("qwen-abliterated • high"));

    // A refused switch reports the error, and the next acknowledgment of
    // another request does not read as a switch.
    let (actions, mut messages) = mpsc::channel(4);
    app.key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &actions);
    let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
        panic!("expected a chat model update");
    };
    app.update(Update::ChatModels {
        session_id: state.session_id,
        state: None,
        change: Some(update.change),
        error: Some("model is unavailable".into()),
    });
    assert_eq!(app.status, "model is unavailable");
    app.command("/model qwen-standard", &actions);
    let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
        panic!("expected a chat model update");
    };
    state.preferences.model = Some("qwen-standard".into());
    state.display.model = "qwen-standard".into();
    state.preferences.revision += 1;
    acknowledge(&mut app, &state, Some(update.change));
    assert_eq!(app.status, "Model: qwen-standard");
}

/// The panel's search ranks models as the slash menu ranks commands: each
/// word, or each part between slashes, must match, best first, and a query of
/// letters then digits also finds its swapped form, below direct matches.
#[test]
fn model_search_ranks_rows_with_the_slash_menu_matcher() {
    let mut app = attached();
    let mut state = model_state(&app);
    for id in ["mini-4o", "mini-o4"] {
        state.models.push(ChatModel {
            id: id.into(),
            name: String::new(),
            provider: "external".into(),
            ..Default::default()
        });
    }
    acknowledge(&mut app, &state, None);
    let (actions, _messages) = mpsc::channel(4);
    let mut rows = |query: &str| -> Vec<String> {
        app.command(&format!("/model {query}"), &actions);
        let modal = app.models.modal.take().expect("the panel opens");
        modal
            .items(&state)
            .into_iter()
            .map(|item| item.label)
            .collect()
    };
    assert_eq!(rows("o4"), ["mini-o4", "mini-4o"]);
    assert_eq!(rows("4o"), ["mini-4o", "mini-o4"]);
    assert_eq!(rows("mini/external"), ["mini-4o", "mini-o4"]);
    assert_eq!(rows("abliterated   QWEN"), ["qwen-abliterated"]);
}
