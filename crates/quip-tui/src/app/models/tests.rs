use super::super::tests::{attached, chat_model_update, key, model_state, panel_text, sent_change};
use super::*;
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
/// `result` once `lock` reads `true`, as a write waits while another
/// process holds the settings lock.
struct Preferences {
    writes: std::sync::Mutex<Vec<(String, Option<String>)>>,
    result: Result<(), String>,
    lock: tokio::sync::watch::Receiver<bool>,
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
        let mut lock = self.lock.clone();
        Box::pin(async move {
            let _ = lock.wait_for(|released| *released).await;
            result
        })
    }
}

/// An attached app whose settings writes go to a recording source. The
/// writes wait until the returned sender sends `true` when `held`.
fn with_preferences(
    result: Result<(), String>,
    held: bool,
) -> (
    App,
    std::sync::Arc<Preferences>,
    tokio::sync::watch::Sender<bool>,
) {
    let mut app = attached();
    let (release, lock) = tokio::sync::watch::channel(!held);
    let source = std::sync::Arc::new(Preferences {
        writes: Default::default(),
        result,
        lock,
    });
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(source.clone());
    (app, source, release)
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

/// Takes the chat-model read the app sent after a saved default.
fn sent_read(app: &App, messages: &mut mpsc::Receiver<Action>) {
    let Ok(Action::ReadChatModels(session_id)) = messages.try_recv() else {
        panic!("expected a chat model read");
    };
    assert_eq!(
        Some(session_id),
        app.session.as_ref().map(|session| session.id)
    );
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
    // Pi draws the hint with theme.fg("dim"), which is fainter than muted.
    assert_ne!(role("dim"), role("muted"));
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

/// Ctrl+S sends the chat change at once, as Enter does, and writes
/// `[thinking].default` beside it, as Pi's `setThinkingLevel(level,
/// {persist: true})` sets the session's level and queues the write. Once
/// both are in, the status reports the default and the app reads the
/// chat's model state again, so the selector marks it.
#[tokio::test]
async fn ctrl_s_sets_the_chat_level_at_once_and_saves_the_default_beside_it() {
    let (mut app, source, _release) = with_preferences(Ok(()), false);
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
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));
    assert_eq!(app.status, "Saving default thinking level...");
    assert!(app.settings_pending());
    // The selector closes on the receipt, as after Enter, and other model
    // changes wait for it.
    assert!(app.models.modal.is_some());
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions);
    assert!(messages.try_recv().is_err());

    // The receipt arrives before the write lands.
    state.preferences.thinking = Some(ReasoningLevel::Xhigh);
    state.display.thinking = "xhigh".into();
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.models.modal.is_none());
    assert!(!app.models.saving);
    assert_eq!(app.status, "Saving default thinking level...");

    finish_write(&mut app, &actions).await;
    assert!(!app.settings_pending());
    assert_eq!(app.status, "Default thinking level: xhigh");
    sent_read(&app, &mut messages);
    state.thinking_default = Some("xhigh".into());
    chat_model_update(&mut app, &state, None);
    assert_eq!(app.status, "Default thinking level: xhigh");

    // Reopening marks the saved level, and Enter only sets the chat's.
    app.command("/thinking", &actions);
    assert!(panel_text(&app, 110).contains("→ ✓ xhigh  Extra-high reasoning · default"));
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::High));
    state.display.thinking = "high".into();
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Thinking level: high");
    assert_eq!(source.writes.lock().unwrap().len(), 1);
    assert!(messages.try_recv().is_err());
}

/// A write that waits for the settings lock holds none of the chat's model
/// controls: once the chat's receipt is in, Shift+Tab and another Ctrl+S
/// work, each reports itself, and the queued writes still land.
#[tokio::test]
async fn a_held_default_write_leaves_the_chat_model_controls_free() {
    let (mut app, source, release) = with_preferences(Ok(()), true);
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));
    state.display.thinking = "xhigh".into();
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Saving default thinking level...");
    assert!(app.settings_pending());
    assert!(!app.poll_settings(&actions), "the write is still held");

    app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions);
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Off));
    state.display.thinking = "off".into();
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Thinking level: off");

    // A second Ctrl+S replaces the first one's report.
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Low));
    state.display.thinking = "low".into();
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Saving default thinking level...");

    release.send(true).unwrap();
    finish_write(&mut app, &actions).await;
    assert_eq!(app.status, "Default thinking level: low");
    sent_read(&app, &mut messages);
    assert!(messages.try_recv().is_err());
    assert_eq!(
        *source.writes.lock().unwrap(),
        [
            ("thinking.default".to_owned(), Some("xhigh".to_owned())),
            ("thinking.default".to_owned(), Some("low".to_owned())),
        ]
    );
}

/// A failed write still sets the chat's level, and the status says why the
/// default was not saved; without a settings source nothing is written.
#[tokio::test]
async fn a_failed_default_write_still_sets_the_chat_level() {
    let reason = "settings changed since they were read; reload before updating";
    let (with_source, _, _release) = with_preferences(Err(reason.into()), false);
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
        let change = sent_change(&mut messages);
        assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Low));
        // The write fails before the receipt arrives.
        finish_write(&mut app, &actions).await;
        assert_eq!(app.status, "Saving default thinking level...");
        assert!(messages.try_recv().is_err(), "nothing was saved to read");
        state.display.thinking = "low".into();
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(
            app.status,
            format!("Thinking level: low · default not saved: {reason}")
        );
    }
}

/// A refused chat change reports itself whether the write then saves the
/// default or fails, and the next change reports only itself.
#[tokio::test]
async fn a_refused_chat_change_after_ctrl_s_leaves_no_default_status_behind() {
    for written in [Ok(()), Err("disk full".to_owned())] {
        let saved = written.is_ok();
        let (mut app, _source, _release) = with_preferences(written, false);
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/thinking", &actions);
        app.key(ctrl_s(), &actions);
        let change = sent_change(&mut messages);
        app.update(crate::network::Update::ChatModels {
            session_id: state.session_id,
            state: None,
            change: Some(change),
            error: Some("chat is unavailable".into()),
        });
        assert_eq!(app.status, "chat is unavailable");
        assert!(!app.models.saving);
        finish_write(&mut app, &actions).await;
        assert_eq!(app.status, "chat is unavailable");
        if saved {
            sent_read(&app, &mut messages);
        }
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let change = sent_change(&mut messages);
        state.preferences.revision = 6;
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(app.status, "Thinking level: high");
    }
}

/// Escape before the receipt closes the selector as it does during a save,
/// the change still applies, and a write that landed first is reported
/// with the receipt.
#[tokio::test]
async fn escape_before_the_receipt_keeps_the_ctrl_s_change() {
    let (mut app, _source, _release) = with_preferences(Ok(()), false);
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    app.key(ctrl_s(), &actions);
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::High));
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert!(app.models.modal.is_none());
    assert_eq!(app.status, "Saving default thinking level...");
    app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions);
    assert_eq!(app.status, "Waiting for the current command receipt.");
    assert!(messages.try_recv().is_err());
    finish_write(&mut app, &actions).await;
    sent_read(&app, &mut messages);
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Default thinking level: high");
    assert!(!app.settings_pending());
}
