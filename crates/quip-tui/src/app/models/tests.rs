//! The model panel and the thinking selector: the level or effort a model
//! switch carries, the effort row's preview, Ctrl+S's save through
//! `/settings`, Ctrl+P's model switch with the level the chat's model scope
//! gives the next model, the status and footer once the daemon applied it,
//! and the panel's search ranking.

use super::super::tests::{
    attached, chat_model_update, claude_state, key, model_state, on_claude, panel_text, sent_change,
};
use super::*;
use crate::network::Update;
use quip_types::ThinkingLevel;
use std::collections::BTreeMap;

/// Each palette role as a color of its own, which the model controls draw
/// with in unit tests.
pub(in crate::app) fn role(name: &str) -> ratatui::style::Style {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let [red, green, blue, ..] = hasher.finish().to_le_bytes();
    ratatui::style::Style::new().fg(ratatui::style::Color::Rgb(red, green, blue))
}

/// A model switch without a level takes the level saved for the new model,
/// so a level the user chose travels with the switch even when the chat
/// already has it.
#[test]
fn a_chosen_level_goes_with_a_model_switch_even_when_the_chat_has_it() {
    let mut app = attached();
    let state = model_state(&app);
    assert_eq!(state.preferences.thinking, Some(ReasoningLevel::High));
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen-standard".into()),
            ChatModelChange::Thinking(ReasoningLevel::High),
        ])
    );
}

/// A switch to a Claude or Codex model carries an effort the user chose
/// on the effort row even when it matches the row's preview, which does not
/// show an effort `[thinking.models]` saves for the model.
#[test]
fn a_chosen_effort_goes_with_a_switch_to_an_external_model() {
    let mut app = attached();
    let state = claude_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    for _ in 0..3 {
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    }
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions);
    let text = panel_text(&app, 110);
    assert!(text.contains("Effort   low · ●medium · high"), "{text}");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("claude/claude-opus-5-5".into()),
            ChatModelChange::Effort(Some("medium".into())),
        ])
    );
}

/// The effort row of a highlighted model other than the chat's shows the
/// level the daemon reports a switch gives, such as a saved default that
/// replaces the chat's own level, and Enter leaves the daemon to apply it.
#[test]
fn the_effort_row_previews_the_level_a_switch_gives() {
    let mut app = attached();
    let mut state = model_state(&app);
    assert_eq!(state.preferences.thinking, Some(ReasoningLevel::High));
    state.switch_thinking = BTreeMap::from([("qwen-standard".into(), ReasoningLevel::Low)]);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    assert!(panel_text(&app, 110).contains("  Effort   off · low · ●high · xhigh"));
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("  Effort   off · ●low · high · xhigh"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Model("qwen-standard".into())
    );
}

/// A daemon from before `switch_thinking` keeps the chat's own level on a
/// model that offers it, so the preview does too.
#[test]
fn the_effort_row_keeps_the_chat_level_for_an_older_daemon() {
    let mut app = attached();
    let state = model_state(&app);
    assert!(state.switch_thinking.is_empty());
    chat_model_update(&mut app, &state, None);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("  Effort   off · low · ●high · xhigh"));
}

fn ctrl_s() -> KeyEvent {
    key(KeyCode::Char('s'), KeyModifiers::CONTROL)
}

/// The thinking selector names its keys from the keybindings and marks the
/// global default, which the daemon reports as `thinking_default`.
#[test]
fn the_thinking_selector_names_its_keys_and_marks_the_saved_default() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.thinking_default = Some("xhigh".into());
    chat_model_update(&mut app, &state, None);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    let (rows, _) = app.model_rows(110, 40).unwrap();
    let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
    assert!(text.contains(&" Shift+Tab cycles thinking levels in-session".to_owned()));
    let hint = rows.last().unwrap();
    assert_eq!(
        hint.to_string(),
        "  Enter to select · Ctrl+S to set as default in /settings · Escape/Ctrl+C to cancel"
    );
    // Upstream draws the hint with theme.fg("dim"), which is fainter than muted.
    assert_ne!(role("dim"), role("muted"));
    assert_eq!(hint.style, role("dim"));
    let marked: Vec<_> = text
        .iter()
        .filter(|row| row.ends_with(" · default"))
        .collect();
    assert_eq!(marked, ["    xhigh  Extra-high reasoning · default"]);
    // The search reads the marker, as the upstream filter reads the description.
    app.key(key(KeyCode::Char('d'), KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Char('e'), KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Char('f'), KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("→   xhigh  Extra-high reasoning · default"));

    // A default the model does not offer, or none from an older daemon,
    // marks nothing.
    for default in [Some("medium"), None] {
        state.thinking_default = default.map(Into::into);
        chat_model_update(&mut app, &state, None);
        app.command("/thinking", &actions);
        assert!(!panel_text(&app, 110).contains(" · default"));
    }
}

/// Ctrl+S sets the chat's level at once, as Enter does, and opens
/// `/settings` on the default thinking level with that level chosen, so the
/// panel's save is the only writer of the default. The settings file is
/// left alone.
#[tokio::test]
async fn ctrl_s_sets_the_chat_level_and_opens_the_default_in_settings() {
    let mut app = attached();
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(super::super::settings::test_source());
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    assert!(app.models.modal.is_none());
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));
    assert!(app.models.saving);
    assert!(messages.try_recv().is_err());
    let modal = app.settings.as_mut().expect("/settings opens");
    let (rows, _) = modal.rows(100, 40, Default::default(), Default::default());
    let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
    assert_eq!(
        text[1], " Default thinking level for new chats",
        "{text:#?}"
    );
    let selected: Vec<_> = text.iter().filter(|row| row.contains('▸')).collect();
    assert_eq!(selected.len(), 1, "{text:#?}");
    assert!(selected[0].starts_with(" ▸ xhigh"), "{text:#?}");
    // The receipt reports the chat's level, as after Enter, and leaves the
    // panel open.
    state.preferences.thinking = Some(ReasoningLevel::Xhigh);
    state.display.thinking = "xhigh".into();
    chat_model_update(&mut app, &state, Some(change));
    assert!(!app.models.saving);
    assert_eq!(app.status, "Thinking level: xhigh");
    assert!(app.settings.is_some());

    // Without a settings source, Ctrl+S still sets the chat's level and
    // says why `/settings` did not open, then adds the level once the
    // receipt is in.
    let mut app = attached();
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    assert!(app.settings.is_none());
    assert!(app.models.modal.is_some());
    assert_eq!(app.status, "Global settings are unavailable.");
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));
    state.preferences.thinking = Some(ReasoningLevel::Xhigh);
    state.display.thinking = "xhigh".into();
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.models.modal.is_none());
    assert_eq!(
        app.status,
        "Thinking level: xhigh · Global settings are unavailable."
    );
    // A later change reports only itself.
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    let change = sent_change(&mut messages);
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Thinking level: xhigh");
    assert!(messages.try_recv().is_err());
}

/// On a Claude model, `/thinking` lists its efforts, and Ctrl+S sends the
/// effort as `ChatModelChange::Effort` and opens `/settings` on the model's
/// own page of the thinking level per model, keyed by its full ID, with the
/// effort chosen: `[thinking].default` does not reach the model.
#[tokio::test]
async fn ctrl_s_on_an_effort_opens_the_models_own_level_in_settings() {
    let mut app = attached();
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(super::super::settings::test_source());
    let mut state = claude_state(&app);
    on_claude(&mut state);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    let text = panel_text(&app, 110);
    assert!(text.contains("→ ✓ medium"), "{text}");
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    assert!(app.models.modal.is_none());
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Effort(Some("high".into())));
    let modal = app.settings.as_mut().expect("/settings opens");
    let (rows, _) = modal.rows(100, 40, Default::default(), Default::default());
    let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
    assert_eq!(
        text[1], " Thinking level for claude-opus-5-5 [Claude]",
        "{text:#?}"
    );
    let selected: Vec<_> = text.iter().filter(|row| row.contains('▸')).collect();
    assert_eq!(selected.len(), 1, "{text:#?}");
    assert!(selected[0].starts_with(" ▸ high"), "{text:#?}");
    // The receipt reports the effort, as after Enter, and leaves the panel
    // open.
    state.preferences.effort = Some("high".into());
    state.display.thinking = "high".into();
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Effort: high");
    assert!(app.settings.is_some());

    // Without a settings source, Ctrl+S still sets the chat's effort and
    // says why `/settings` did not open, then adds the effort once the
    // receipt is in.
    let mut app = attached();
    let mut state = claude_state(&app);
    on_claude(&mut state);
    chat_model_update(&mut app, &state, None);
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    assert!(app.settings.is_none());
    assert!(app.models.modal.is_some());
    assert_eq!(app.status, "Global settings are unavailable.");
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Effort(Some("high".into())));
    state.preferences.effort = Some("high".into());
    state.display.thinking = "high".into();
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.models.modal.is_none());
    assert_eq!(
        app.status,
        "Effort: high · Global settings are unavailable."
    );
    // A later change reports only itself.
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    let change = sent_change(&mut messages);
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Effort: high");
    assert!(messages.try_recv().is_err());
}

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
        ("qwen-standard".to_owned(), ThinkingLevel::Medium),
        ("non-reasoning".to_owned(), ThinkingLevel::High),
        ("plain".to_owned(), ThinkingLevel::High),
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
