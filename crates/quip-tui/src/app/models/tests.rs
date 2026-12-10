use super::super::tests::{attached, chat_model_update, key, model_state, panel_text, sent_change};
use super::*;
use std::collections::BTreeMap;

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

/// A settings source that records each preference write and answers with
/// `result`.
struct Preferences {
    writes: std::sync::Mutex<Vec<(String, Option<String>)>>,
    result: Result<(), String>,
}

impl crate::settings::Source for Preferences {
    fn open(
        &self,
        _paths: &quip_runtime::RuntimePaths,
    ) -> Result<crate::settings::Snapshot, String> {
        Err("the panel is not under test".into())
    }

    fn set_preference(
        &self,
        _paths: &quip_runtime::RuntimePaths,
        path: &str,
        value: Option<&str>,
    ) -> crate::settings::PreferenceFuture {
        self.writes
            .lock()
            .unwrap()
            .push((path.to_owned(), value.map(str::to_owned)));
        let result = self.result.clone();
        Box::pin(async move { result })
    }
}

/// An attached app whose settings writes go to a recording source.
fn with_preferences(result: Result<(), String>) -> (App, std::sync::Arc<Preferences>) {
    let mut app = attached();
    let source = std::sync::Arc::new(Preferences {
        writes: Default::default(),
        result,
    });
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(source.clone());
    (app, source)
}

/// Lets the spawned settings write finish and hands its result to the app.
async fn finish_write(app: &mut App, actions: &mpsc::Sender<Action>) {
    for _ in 0..100 {
        if app.poll_settings(actions) {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the settings write did not finish");
}

fn ctrl_s() -> KeyEvent {
    key(KeyCode::Char('s'), KeyModifiers::CONTROL)
}

/// Pi's thinking selector names its keys from the keybindings and marks
/// the global default, which the daemon reports as `thinking_default`.
#[test]
fn the_thinking_selector_names_pi_keys_and_marks_the_saved_default() {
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
        "  Enter to select · Ctrl+S to set as default · Escape/Ctrl+C to cancel"
    );
    assert_eq!(hint.style, role("dim"));
    let marked: Vec<_> = text
        .iter()
        .filter(|row| row.ends_with(" · default"))
        .collect();
    assert_eq!(marked, ["    xhigh  Extra-high reasoning · default"]);
    // The search reads the marker, as Pi's filter reads the description.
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

/// Ctrl+S saves the selected level as `[thinking].default`, then sets the
/// chat's level, as Pi's `setThinkingLevel(level, {persist: true})` does,
/// and reports the default once the chat's receipt arrives.
#[tokio::test]
async fn ctrl_s_saves_the_default_level_then_sets_the_chat_level() {
    let (mut app, source) = with_preferences(Ok(()));
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    assert_eq!(
        *source.writes.lock().unwrap(),
        [("thinking.default".to_owned(), Some("xhigh".to_owned()))]
    );
    assert_eq!(app.status, "Saving default thinking level...");
    assert!(app.settings_pending());
    assert!(app.models.modal.is_some());
    assert!(messages.try_recv().is_err(), "the chat waits for the write");
    // Nothing else changes the chat's model until the write lands.
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions);
    assert!(messages.try_recv().is_err());

    finish_write(&mut app, &actions).await;
    assert!(!app.settings_pending());
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));
    state.preferences.thinking = Some(ReasoningLevel::Xhigh);
    state.display.thinking = "xhigh".into();
    state.thinking_default = Some("xhigh".into());
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.models.modal.is_none());
    assert_eq!(app.status, "Default thinking level: xhigh");

    // Reopening marks the saved level, and Enter only sets the chat's.
    app.command("/thinking", &actions);
    assert!(panel_text(&app, 110).contains("→ ✓ xhigh  Extra-high reasoning · default"));
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    state.preferences.revision = 5;
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::High));
    state.display.thinking = "high".into();
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Thinking level: high");
    assert_eq!(source.writes.lock().unwrap().len(), 1);
}

/// A failed write still sets the chat's level, and the status says why the
/// default was not saved; without a settings source nothing is written.
#[tokio::test]
async fn a_failed_default_write_still_sets_the_chat_level() {
    let reason = "settings changed since they were read; reload before updating";
    let (with_source, _) = with_preferences(Err(reason.into()));
    for (mut app, reason) in [
        (with_source, reason),
        (attached(), "global settings are unavailable"),
    ] {
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/thinking", &actions);
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
        app.key(ctrl_s(), &actions);
        finish_write(&mut app, &actions).await;
        let change = sent_change(&mut messages);
        assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Low));
        state.display.thinking = "low".into();
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(
            app.status,
            format!("Thinking level: low · default not saved: {reason}")
        );
    }
}

/// When the chat change is refused after the write, the next change
/// reports only itself.
#[tokio::test]
async fn a_refused_chat_change_after_ctrl_s_leaves_no_default_status_behind() {
    let (mut app, _source) = with_preferences(Ok(()));
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    app.key(ctrl_s(), &actions);
    finish_write(&mut app, &actions).await;
    let change = sent_change(&mut messages);
    app.update(crate::network::Update::ChatModels {
        session_id: state.session_id,
        state: None,
        change: Some(change),
        error: Some("chat is unavailable".into()),
    });
    assert_eq!(app.status, "chat is unavailable");
    assert!(!app.models.busy());
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    let change = sent_change(&mut messages);
    state.preferences.revision = 6;
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Thinking level: high");
}

/// Escape during the write closes the selector as it does during a save,
/// and the chat change still follows the write.
#[tokio::test]
async fn escape_during_the_default_write_keeps_the_pending_change() {
    let (mut app, _source) = with_preferences(Ok(()));
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    app.key(ctrl_s(), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert!(app.models.modal.is_none());
    assert_eq!(app.status, "Saving default thinking level...");
    app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions);
    assert_eq!(app.status, "Waiting for the current command receipt.");
    assert!(messages.try_recv().is_err());
    finish_write(&mut app, &actions).await;
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::High));
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Default thinking level: high");
}
