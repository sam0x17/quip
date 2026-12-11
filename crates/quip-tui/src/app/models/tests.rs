//! Ctrl+P's model switch, with the level the chat's model scope gives the
//! next model.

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

/// Ctrl+P sends a scoped model's level with the model as one batch,
/// clamped to the model's levels, and the model alone when the scope gives
/// it no level or the model has none.
#[test]
fn ctrl_p_applies_the_level_the_scope_gives_the_next_model() {
    use ChatModelChange::{Batch, Model, Thinking};
    let mut app = attached();
    let mut state = model_state(&app);
    state.models.push(ChatModel {
        id: "plain".into(),
        name: "plain".into(),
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
    let (actions, mut messages) = mpsc::channel(4);
    let mut cycle = |app: &mut App, state: &mut ChatModelState| {
        app.key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &actions);
        let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
            panic!("expected a chat model update");
        };
        assert_eq!(update.expected_revision, state.preferences.revision);
        let Model(id) = (match &update.change {
            Batch(changes) => &changes[0],
            change => change,
        }) else {
            panic!("expected a model switch: {:?}", update.change);
        };
        state.preferences.revision += 1;
        state.preferences.model = Some(id.clone());
        state.display.model = id.clone();
        acknowledge(app, state, Some(update.change.clone()));
        assert!(
            app.status.starts_with(&format!("Model: {id}")),
            "{}",
            app.status
        );
        update.change
    };
    // `medium` clamps up to `high` on qwen-standard.
    assert_eq!(
        cycle(&mut app, &mut state),
        Batch(vec![
            Model("qwen-standard".into()),
            Thinking(ReasoningLevel::High)
        ])
    );
    // `high` clamps down to `off`, the only level non-reasoning offers.
    assert_eq!(
        cycle(&mut app, &mut state),
        Batch(vec![
            Model("non-reasoning".into()),
            Thinking(ReasoningLevel::Off)
        ])
    );
    // A model without levels takes none.
    assert_eq!(cycle(&mut app, &mut state), Model("plain".into()));
    // The scope gives qwen-abliterated no level, so the daemon picks one.
    assert_eq!(
        cycle(&mut app, &mut state),
        Model("qwen-abliterated".into())
    );
}
