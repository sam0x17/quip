//! The model panel and the thinking selector: the level or effort a model
//! switch carries, the effort choices for the selected model, Ctrl+S's save through
//! `/settings`, Ctrl+P's model switch with the level the chat's model scope
//! gives the next model, the status and footer once the daemon applied it,
//! and the panel's search ranking.

use super::super::tests::{
    attached, chat_model_update, choose_model, claude_state, codex_row, key, model_state,
    on_claude, panel_text, running, sent_change,
};
use super::*;
use crate::network::{ModelJobsUpdate, Update};
use crate::settings::{
    CatalogModel, CatalogModelState, CuratedModels, InstallFacts, ModelCatalog, ModelSwitch,
};
use quip_types::ThinkingLevel;
use std::collections::BTreeMap;

mod installed;

#[test]
fn waiting_for_chat_settings_never_advertises_a_different_model() {
    use super::super::tests::drawn_screen;
    let mut app = attached();
    let state = model_state(&app);
    app.show_default_model = false;
    app.profile = Some(DisplayProfile {
        model: "wrong-default".into(),
        context_tokens: 16_384,
        ..state.display.clone()
    });
    app.model = Some("previous-reply".into());
    let footer = |app: &mut App| {
        drawn_screen(app, 120, 24)
            .lines()
            .last()
            .unwrap()
            .to_owned()
    };
    let waiting = footer(&mut app);
    assert!(waiting.contains("Reading chat model"), "{waiting}");
    assert!(!waiting.contains("wrong-default") && !waiting.contains("previous-reply"));
    assert!(!waiting.contains("16K") && !waiting.contains("?/0"));
    app.chat_models_update(SessionId::new(), None, None, Some("stale".into()));
    assert_eq!(footer(&mut app), waiting);
    app.chat_models_update(state.session_id, None, None, Some("busy".into()));
    assert!(footer(&mut app).contains("/model to retry"));
    chat_model_update(&mut app, &state, None);
    let ready = footer(&mut app);
    assert!(ready.contains("high") && ready.contains("◖"), "{ready}");
    assert_eq!(app.effective_profile(), Some(&state.display));
    app.chat_models_update(state.session_id, None, None, Some("busy".into()));
    assert_eq!(footer(&mut app), ready);
}

/// Each palette role as a color of its own, which the model controls draw
/// with in unit tests.
pub(in crate::app) fn role(name: &str) -> ratatui::style::Style {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let [red, green, blue, ..] = hasher.finish().to_le_bytes();
    ratatui::style::Style::new().fg(ratatui::style::Color::Rgb(red, green, blue))
}

#[test]
fn model_picker_and_effort_work_while_a_turn_receipt_is_pending() {
    for command in ["/model", "/effort low", "/thinking low"] {
        let mut app = attached();
        let run = running(&app);
        app.run = Some(run.clone());
        app.pending = true;
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.editor.set_text(command).unwrap();
        assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
        assert!(app.editor.is_empty(), "{command}");
        let expected = if command == "/model" {
            assert!(app.models.modal.is_some());
            app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
            choose_model(&mut app, &actions, "qwen-standard");
            assert!(messages.try_recv().is_err());
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
            state.display.model = "qwen-standard".into();
            ChatModelChange::Model(state.display.model.clone())
        } else {
            state.display.thinking = "low".into();
            ChatModelChange::Thinking(ReasoningLevel::Low)
        };
        let change = sent_change(&mut messages);
        assert_eq!(change, expected);
        // Only one preference save can own revision 5.
        app.request_chat_model(&actions, Request::CycleThinking);
        assert!(messages.try_recv().is_err());
        state.preferences.revision += 1;
        chat_model_update(&mut app, &state, Some(change));
        assert!(app.status.contains("next model request"), "{}", app.status);
        assert!(!app.models.saving && app.models.modal.is_none());
        assert!(app.pending);
        assert_eq!(app.run.as_ref().unwrap().lease(), run.lease());
    }
}

#[test]
fn effort_requested_before_the_model_snapshot_survives_a_pending_receipt() {
    let mut app = attached();
    app.run = Some(running(&app));
    app.pending = true;
    let state = model_state(&app);
    let (actions, mut messages) = mpsc::channel(4);
    app.request_chat_model(&actions, Request::Effort("low".into()));
    assert!(
        matches!(messages.try_recv(), Ok(Action::ReadChatModels(id)) if id == state.session_id)
    );
    chat_model_update(&mut app, &state, None);
    app.apply_requested_chat_model(&actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::Low)
    );
    assert!(app.pending);
}

#[test]
fn a_delayed_model_panel_waits_for_login_to_close() {
    let mut app = attached();
    app.run = Some(running(&app));
    crate::app::tests::prime_patch_subscription(&mut app);
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/effort low", &tx);
    let change = sent_change(&mut rx);
    app.command("/model", &tx);
    app.command("/login", &tx);
    assert!(app.login.dialog.is_some() && app.models.modal.is_none());

    // A preference receipt used to open an invisible panel that took
    // the keys intended for the provider selector.
    state.preferences.revision += 1;
    state.preferences.thinking = Some(ReasoningLevel::Low);
    state.display.thinking = "low".into();
    app.worker_update(
        Update::ChatModels {
            session_id: state.session_id,
            state: Some(Box::new(state)),
            change: Some(change),
            error: None,
        },
        &tx,
    );
    assert!(app.models.modal.is_none());
    assert!(!app.chat_model_needs_tick());
    assert!(!app.apply_requested_chat_model(&tx));
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.login.dialog.is_none());
    assert!(app.chat_model_needs_tick());
    assert!(app.apply_requested_chat_model(&tx));
    assert!(app.models.modal.is_some());
    assert!(!app.apply_requested_chat_model(&tx));
    assert!(rx.try_recv().is_err());
}

fn next_update(messages: &mut mpsc::Receiver<Action>) -> ChatModelUpdate {
    let Action::SetChatModels(update) = messages.try_recv().expect("a model change") else {
        panic!("expected a model change");
    };
    update
}

#[test]
fn rapid_model_then_effort_resolves_in_order_even_before_the_first_snapshot() {
    for loading in [false, true] {
        let mut app = attached();
        crate::app::tests::prime_patch_subscription(&mut app);
        app.pending = true;
        let mut state = claude_state(&app);
        let (tx, mut rx) = mpsc::channel(4);
        if !loading {
            chat_model_update(&mut app, &state, None);
        }
        for command in ["/model claude-opus-5-5", "/effort max", "/thinking low"] {
            app.editor.set_text(command).unwrap();
            app.submit(&tx, quip_types::QueuedInputKind::Steering);
            assert!(app.editor.is_empty(), "{command}");
        }
        app.editor.set_text("keep my draft").unwrap();
        if loading {
            assert!(
                matches!(rx.try_recv(), Ok(Action::ReadChatModels(id)) if id == state.session_id)
            );
            assert!(!app.apply_requested_chat_model(&tx));
            assert!(rx.try_recv().is_err(), "one read serves every command");
            chat_model_update(&mut app, &state, None);
            app.apply_requested_chat_model(&tx);
        }
        let switch = next_update(&mut rx);
        assert_eq!(switch.session_id, state.session_id);
        assert_eq!(switch.expected_revision, 5);
        assert_eq!(
            switch.change,
            ChatModelChange::Model("claude/claude-opus-5-5".into())
        );
        assert!(rx.try_recv().is_err());

        // Refreshes and other chats cannot acknowledge a pending write.
        chat_model_update(&mut app, &state, None);
        let mut other = state.clone();
        other.session_id = SessionId::new();
        chat_model_update(&mut app, &other, Some(switch.change.clone()));
        assert!(!app.apply_requested_chat_model(&tx));
        assert!(rx.try_recv().is_err());

        on_claude(&mut state);
        state.preferences.revision += 1;
        app.worker_update(
            Update::ChatModels {
                session_id: state.session_id,
                state: Some(Box::new(state.clone())),
                change: Some(switch.change),
                error: None,
            },
            &tx,
        );
        let effort = next_update(&mut rx);
        assert_eq!(effort.expected_revision, 6);
        assert_eq!(effort.change, ChatModelChange::Effort(Some("max".into())));
        assert!(rx.try_recv().is_err());

        state.preferences.revision += 1;
        state.display.thinking = "max".into();
        chat_model_update(&mut app, &state, Some(effort.change));
        assert!(app.apply_requested_chat_model(&tx));
        let thinking = next_update(&mut rx);
        assert_eq!(thinking.expected_revision, 7);
        assert_eq!(thinking.change, ChatModelChange::Effort(Some("low".into())));
        assert_eq!(app.editor.text(), "keep my draft");
        assert!(app.pending);
    }
}

#[test]
fn a_full_worker_queue_retries_chat_model_reads_and_writes_on_a_draw_tick() {
    use crate::app::frame_trace::Frames;
    let mut app = attached();
    let mut state = model_state(&app);
    let (tx, mut rx) = mpsc::channel(1);
    let tick = |app: &mut App| {
        app.draw_tick(&tx, &mut Frames::new(None), false, |_, _, _| Ok(()))
            .unwrap();
    };
    assert!(tx.try_send(Action::CapacityCheck).is_ok());
    app.command("/effort low", &tx);
    assert!(app.ticking());
    tick(&mut app);
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    tick(&mut app);
    assert!(matches!(rx.try_recv(), Ok(Action::ReadChatModels(id)) if id == state.session_id));

    assert!(tx.try_send(Action::CapacityCheck).is_ok());
    chat_model_update(&mut app, &state, None);
    tick(&mut app);
    assert!(app.ticking());
    state.preferences.revision += 1;
    chat_model_update(&mut app, &state, None);
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    tick(&mut app);
    let effort = next_update(&mut rx);
    assert_eq!(effort.expected_revision, 6);
    assert_eq!(
        effort.change,
        ChatModelChange::Thinking(ReasoningLevel::Low)
    );
    tick(&mut app);
    assert!(rx.try_recv().is_err(), "a sent edit is never replayed");
    assert!(!app.ticking());
}

#[test]
fn a_confirmed_panel_edit_waits_for_channel_space_with_its_original_revision() {
    let mut app = attached();
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(1);
    app.command("/effort", &tx);
    assert!(tx.try_send(Action::CapacityCheck).is_ok());
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.models.saving);
    assert!(app.ticking());
    state.preferences.revision += 1;
    chat_model_update(&mut app, &state, None);
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    assert!(app.apply_requested_chat_model(&tx));
    let effort = next_update(&mut rx);
    assert_eq!(effort.expected_revision, 5);
    assert_eq!(
        effort.change,
        ChatModelChange::Thinking(ReasoningLevel::Low)
    );
    assert!(!app.apply_requested_chat_model(&tx));
    assert!(!app.ticking());
}

#[test]
fn a_full_chat_model_queue_preserves_the_unsent_command_in_the_editor() {
    let mut app = attached();
    let (tx, _rx) = mpsc::channel(1);
    for _ in 0..MAX_REQUESTS {
        app.command("/thinking low", &tx);
    }
    app.editor.set_text("/effort high").unwrap();
    app.submit(&tx, quip_types::QueuedInputKind::Steering);
    assert_eq!(app.editor.text(), "/effort high");
    assert!(app.status.contains("Draft preserved"));
}

#[test]
fn a_lost_save_reply_and_newer_readback_do_not_imply_a_competing_client() {
    let mut app = attached();
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/effort", &tx);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let update = next_update(&mut rx);
    state.preferences.revision += 1;
    state.display.thinking = "low".into();
    app.chat_models_update(
        state.session_id,
        Some(Box::new(state)),
        Some(update.change),
        Some("Reply timed out".into()),
    );
    assert_eq!(app.status, "Reply timed out");
    assert!(app.models.modal.is_some());
    assert!(!app.models.saving);
}

#[test]
fn a_delayed_save_reply_never_rolls_back_the_revision_for_a_queued_change() {
    let mut app = attached();
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/thinking low", &tx);
    let first = next_update(&mut rx);
    app.command("/effort high", &tx);
    state.preferences.revision = 8;
    chat_model_update(&mut app, &state, None);
    state.preferences.revision = 6;
    chat_model_update(&mut app, &state, Some(first.change));
    assert!(app.apply_requested_chat_model(&tx));
    let next = next_update(&mut rx);
    assert_eq!(next.expected_revision, 8);
    assert_eq!(next.change, ChatModelChange::Thinking(ReasoningLevel::High));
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
    choose_model(&mut app, &actions, "qwen-standard");
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("→ ●low"));
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("→ ●high"));
    assert!(messages.try_recv().is_err());
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen-standard".into()),
            ChatModelChange::Thinking(ReasoningLevel::High),
        ])
    );
}

#[test]
fn effort_never_selects_the_first_scoped_provider_over_the_active_chat() {
    let mut app = attached();
    let mut state = model_state(&app);
    let gpt = codex_row("gpt-5.5", "GPT 5.5", false);
    state.preferences.scoped_models = vec![gpt.id.clone()];
    state.models.push(gpt);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    let rows = panel_text(&app, 80);
    assert!(
        rows.contains("All models") && rows.contains("→ ✓ qwen-abliterated"),
        "{rows}"
    );
    choose_model(&mut app, &actions, "qwen-abliterated");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(app.models.modal.is_none() && messages.try_recv().is_err());

    app.command("/effort", &actions);
    let rows = panel_text(&app, 80);
    assert!(
        rows.contains("  Model  qwen-abliterated") && !rows.contains("gpt-5.5"),
        "{rows}"
    );
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(app.models.modal.is_none() && messages.try_recv().is_err());
    app.command("/effort", &actions);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::Low)
    );
}

#[test]
fn a_refresh_cannot_expand_an_empty_scoped_search_to_other_providers() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.models.push(codex_row("gpt-5.5", "GPT 5.5", false));
    state.preferences.scoped_models = vec!["qwen-standard".into()];
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/model gpt", &actions);
    for _ in 0..2 {
        let modal = app.models.modal.as_ref().unwrap();
        assert!(modal.items(&state).is_empty());
        assert!(panel_text(&app, 80).contains("Scoped models"));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert!(!app.choosing_effort());
        chat_model_update(&mut app, &state, None);
    }
    assert!(messages.try_recv().is_err());
}

#[test]
fn removing_the_active_model_from_scope_keeps_both_picker_steps_on_it() {
    for editing in [false, true] {
        let mut app = attached();
        let mut state = model_state(&app);
        state.models.truncate(1);
        state.models.push(codex_row("gpt-5.5", "GPT 5.5", false));
        state.preferences.scoped_models = state.models.iter().map(|m| m.id.clone()).collect();
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(8);
        app.command("/model", &actions);
        if editing {
            choose_model(&mut app, &actions, "qwen-abliterated");
            for code in [KeyCode::Up, KeyCode::End, KeyCode::Left] {
                app.key(key(code, KeyModifiers::NONE), &actions);
            }
        }
        state.preferences.revision += 1;
        state.preferences.scoped_models.remove(0);
        chat_model_update(&mut app, &state, None);
        if editing {
            let text = panel_text(&app, 110);
            assert!(text.contains("●low") && text.contains("●512K"), "{text}");
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        }
        let list = panel_text(&app, 110);
        assert!(
            list.contains("→ ✓ qwen-abliterated") && list.contains("All models"),
            "{list}"
        );
        choose_model(&mut app, &actions, "qwen-abliterated");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert!(messages.try_recv().is_err());
    }
}

#[test]
fn a_sole_right_confirmation_can_apply_the_highlighted_level() {
    let mut app = attached();
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectConfirm, "right"),
        (AppModelsSave, ""),
    ]));
    app.command("/model", &actions);
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("right apply"));
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
    assert!(messages.try_recv().is_err());
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::Low)
    );
}

#[test]
fn choosing_effort_cannot_navigate_to_a_neighboring_provider() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.models.truncate(1);
    state.models.push(codex_row("gpt-5.5", "GPT 5.5", false));
    state.preferences.scoped_models = state.models.iter().map(|m| m.id.clone()).collect();
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.key(key(KeyCode::Char('l'), KeyModifiers::CONTROL), &actions);
    let rows = panel_text(&app, 80);
    assert!(
        rows.contains("→ ✓ qwen-abliterated") && rows.contains("enter next"),
        "{rows}"
    );
    assert!(
        !rows.contains("●high") && !rows.contains("Context  "),
        "{rows}"
    );
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    let rows = panel_text(&app, 80);
    assert!(
        rows.contains("→   gpt-5.5") && rows.contains("  ✓ qwen-abliterated"),
        "{rows}"
    );
    // Down after the last model wraps to Qwen. Enter opens only its controls.
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    choose_model(&mut app, &actions, "qwen-abliterated");
    assert!(messages.try_recv().is_err());
    for (code, marker) in [
        (KeyCode::Down, "→ ●xhigh"),
        (KeyCode::Down, "→ Context  "),
        (KeyCode::Up, "→ ●xhigh"),
        (KeyCode::Up, "→ ●high"),
        (KeyCode::Up, "→ ●low"),
    ] {
        app.key(key(code, KeyModifiers::NONE), &actions);
        let rows = panel_text(&app, 40);
        assert!(
            rows.contains("  Model  qwen-abliterated") && rows.contains(marker),
            "{rows}"
        );
        assert!(!rows.contains("gpt-5.5"), "{rows}");
    }
    state.models.reverse();
    state.preferences.scoped_models.reverse();
    chat_model_update(&mut app, &state, None);
    assert!(panel_text(&app, 80).contains("→ ●low"));
    assert!(messages.try_recv().is_err());
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::Low)
    );
    assert!(messages.try_recv().is_err());
}

#[test]
fn model_search_and_rebound_selection_only_affect_the_visible_step() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.models.truncate(1);
    state.models.push(codex_row("gpt-5.5", "GPT 5.5", false));
    state.preferences.scoped_models = state.models.iter().map(|m| m.id.clone()).collect();
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.paste_model_search("qwen");
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions);
    assert_eq!(app.models.modal.as_ref().unwrap().search.cursor(), 3);
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    assert_eq!(app.models.modal.as_ref().unwrap().search.cursor(), 4);
    // Right at the end is still an editor key. Only Enter leaves the list.
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 80).contains("→ ✓ qwen-abliterated"));
    choose_model(&mut app, &actions, "qwen-abliterated");
    app.paste_model_search("gpt");
    app.key(key(KeyCode::Char('g'), KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::PageDown, KeyModifiers::NONE), &actions);
    assert_eq!(app.models.modal.as_ref().unwrap().search.text(), "qwen");
    let rows = panel_text(&app, 80);
    assert!(
        rows.contains("  Model  qwen-abliterated") && rows.contains("→ ●high"),
        "{rows}"
    );
    app.key(key(KeyCode::End, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 80).contains("→ Context"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Context(Some(524_288)));
    chat_model_update(&mut app, &state, Some(change));

    app.set_keymap(Keymap::test_bindings(&[(TuiSelectDown, "right")]));
    app.command("/model", &actions);
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    let rows = panel_text(&app, 80);
    assert!(
        rows.contains("→   gpt-5.5") && !rows.contains("Reasoning effort"),
        "{rows}"
    );
    choose_model(&mut app, &actions, "gpt-5.5");
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    let rows = panel_text(&app, 80);
    assert!(
        rows.contains("  Model  gpt-5.5") && rows.contains("→ ●high"),
        "{rows}"
    );
    assert!(messages.try_recv().is_err());
}

#[test]
fn a_passive_model_switch_cannot_redirect_an_effort_draft() {
    for command in ["/model", "/effort"] {
        let mut app = attached();
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command(command, &actions);
        if command == "/model" {
            choose_model(&mut app, &actions, "qwen-abliterated");
        }
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 80).contains("→ ●low"));
        state.preferences.revision += 1;
        state.preferences.model = Some("qwen-standard".into());
        state.display.model = "qwen-standard".into();
        chat_model_update(&mut app, &state, None);
        if command == "/model" {
            assert!(panel_text(&app, 80).contains("Select Model"));
            choose_model(&mut app, &actions, "qwen-standard");
        }
        assert!(panel_text(&app, 80).contains("→ ●high"));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert!(messages.try_recv().is_err());
    }
}

#[test]
fn an_automatic_provider_switch_cannot_carry_a_local_effort_to_gpt() {
    let mut app = attached();
    let mut state = model_state(&app);
    let gpt = codex_row("gpt-5.5", "GPT 5.5", false);
    state.models.push(gpt.clone());
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/effort", &actions);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 80).contains("●low"));
    state.preferences.revision += 1;
    state.preferences.model = Some(gpt.id.clone());
    state.display.model = gpt.id;
    state.display.thinking = "medium".into();
    chat_model_update(&mut app, &state, None);
    let rows = panel_text(&app, 80);
    assert!(
        rows.contains("  Model  gpt-5.5") && rows.contains("→ ●medium"),
        "{rows}"
    );
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(messages.try_recv().is_err());
}

#[test]
fn a_saved_external_effort_is_previewed_without_making_it_a_chat_override() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.models.truncate(1);
    let gpt = codex_row("gpt-5.5", "GPT-5.5", false);
    let id = gpt.id.clone();
    assert_eq!(
        gpt.external.as_ref().unwrap().default_effort.as_deref(),
        Some("medium")
    );
    state.switch_effort.insert(id.clone(), "high".into());
    state.models.push(gpt);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    let rows = choose_model(&mut app, &actions, "gpt-5.5");
    assert!(rows.contains("→ ●high"), "{rows}");
    assert!(messages.try_recv().is_err());
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(sent_change(&mut messages), ChatModelChange::Model(id));
}

#[test]
fn an_external_preview_keeps_supported_chat_efforts_and_distinguishes_none_from_absent() {
    let mut state = claude_state(&attached());
    on_claude(&mut state);
    let mut gpt = codex_row("gpt-5.5", "GPT-5.5", false);
    assert_eq!(resolved_effort(&state, &gpt).as_deref(), Some("medium"));
    state.switch_effort.insert(gpt.id.clone(), "none".into());
    // A stale entry for an effort the model no longer offers is ignored.
    assert_eq!(resolved_effort(&state, &gpt).as_deref(), Some("medium"));
    gpt.external.as_mut().unwrap().efforts[0].id = "none".into();
    state.preferences.effort = Some("max".into());
    assert_eq!(resolved_effort(&state, &gpt).as_deref(), Some("none"));
    state.preferences.effort = Some("high".into());
    assert_eq!(resolved_effort(&state, &gpt).as_deref(), Some("high"));
    let external = gpt.external.as_mut().unwrap();
    external.default_effort = None;
    external.efforts.clear();
    assert_eq!(resolved_effort(&state, &gpt), None);
}

#[test]
fn an_unspecified_provider_default_and_a_named_none_are_separate_choices() {
    for select_none in [false, true] {
        let mut app = attached();
        let mut state = model_state(&app);
        state.models.truncate(1);
        let mut gpt = codex_row("gpt-5.5", "GPT-5.5", false);
        let external = gpt.external.as_mut().unwrap();
        external.default_effort = None;
        external.efforts[0].id = "none".into();
        external.efforts[0].description = "No reasoning".into();
        let switch = ChatModelChange::Model(gpt.id.clone());
        state.models.push(gpt);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/model", &actions);
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        let rows = choose_model(&mut app, &actions, "gpt-5.5");
        assert!(rows.contains("→ ●Provider default"), "{rows}");
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        let rows = panel_text(&app, 80);
        assert!(
            rows.lines()
                .any(|row| row.contains("→ ●none") && row.contains("No reasoning")),
            "{rows}"
        );
        let expected = if select_none {
            ChatModelChange::Batch(vec![switch, ChatModelChange::Effort(Some("none".into()))])
        } else {
            app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
            assert!(panel_text(&app, 80).contains("→ ●Provider default"));
            switch
        };
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert_eq!(sent_change(&mut messages), expected);
    }
}

/// A switch carries an effort the user explicitly chose even when it
/// matches the preview.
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
    assert!(
        text.contains("  Model  claude-opus-5-5") && text.contains("→ ●medium"),
        "{text}"
    );
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("claude/claude-opus-5-5".into()),
            ChatModelChange::Effort(Some("medium".into())),
        ])
    );
}

/// The effort step of a selected model other than the chat's shows the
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
    assert!(choose_model(&mut app, &actions, "qwen-abliterated").contains("→ ●high"));
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(choose_model(&mut app, &actions, "qwen-standard").contains("→ ●low"));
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
    assert!(choose_model(&mut app, &actions, "qwen-standard").contains("→ ●high"));
}

fn ctrl_s() -> KeyEvent {
    key(KeyCode::Char('s'), KeyModifiers::CONTROL)
}

fn hint_defaults(default: Option<bool>) -> quip_types::ChatTurnPreferences {
    quip_types::ChatTurnPreferences {
        steering: Default::default(),
        follow_up: Default::default(),
        auto_retry: true,
        default_encourage_side_agents: default,
    }
}

#[test]
fn side_agent_hints_save_with_model_effort_and_context_in_one_revision() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.turn_preferences = Some(hint_defaults(Some(true)));
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/model", &tx);
    assert!(!panel_text(&app, 110).contains("side agents"));
    for code in [
        KeyCode::Down,
        KeyCode::Enter,
        KeyCode::Left,
        KeyCode::End,
        KeyCode::Left,
        KeyCode::Down,
    ] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    let text = panel_text(&app, 110);
    assert!(
        text.contains("→ Encourage use of side agents  ●Use default (On) ─ On ─ Off"),
        "{text}"
    );
    assert!(text.contains("Home default"), "{text}");
    // An explicit On must stay pinned even when it matches today's default.
    for code in [KeyCode::Right, KeyCode::Right, KeyCode::Left, KeyCode::Up] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    assert!(panel_text(&app, 110).contains("→ Context"));
    assert!(rx.try_recv().is_err());
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen-standard".into()),
            ChatModelChange::Thinking(ReasoningLevel::Low),
            ChatModelChange::Context(Some(524_288)),
            ChatModelChange::EncourageSideAgents(Some(true)),
        ])
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_single_free_arrow_can_reach_each_side_agent_setting() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.turn_preferences = Some(hint_defaults(Some(true)));
    chat_model_update(&mut app, &state, None);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectConfirm, "right"),
        (AppModelsSave, ""),
    ]));
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/effort", &tx);
    for code in [KeyCode::End, KeyCode::Down] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    for expected in ["●Off", "●On", "●Use default (On)", "●Off"] {
        app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
        assert!(panel_text(&app, 110).contains(expected));
    }
    assert!(rx.try_recv().is_err());
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::EncourageSideAgents(Some(false))
    );
}

#[test]
fn home_clears_a_side_agent_override_and_follows_the_live_default() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.turn_preferences = Some(hint_defaults(Some(true)));
    state.preferences.encourage_side_agents = Some(false);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/effort", &tx);
    for code in [KeyCode::End, KeyCode::Down] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    assert!(panel_text(&app, 110).contains("Use default (On) ─ On ─ ●Off"));
    app.key(key(KeyCode::Home, KeyModifiers::NONE), &tx);
    assert!(panel_text(&app, 110).contains("●Use default (On)"));
    state.turn_preferences = Some(hint_defaults(Some(false)));
    chat_model_update(&mut app, &state, None);
    assert!(panel_text(&app, 110).contains("●Use default (Off)"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let change = sent_change(&mut rx);
    assert_eq!(change, ChatModelChange::EncourageSideAgents(None));
    state.preferences.encourage_side_agents = None;
    state.preferences.revision += 1;
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.models.modal.is_none());
    assert!(app.status.contains("Use default (Off)"));
}

#[test]
fn side_agent_drafts_are_discarded_on_escape_or_loss_of_daemon_support() {
    for older in [None, Some(hint_defaults(None))] {
        let mut app = attached();
        let mut state = model_state(&app);
        state.turn_preferences = Some(hint_defaults(Some(false)));
        chat_model_update(&mut app, &state, None);
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/model", &tx);
        for code in [KeyCode::Enter, KeyCode::End, KeyCode::Down, KeyCode::Right] {
            app.key(key(code, KeyModifiers::NONE), &tx);
        }
        assert!(panel_text(&app, 110).contains("●On"));
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        let text = choose_model(&mut app, &tx, "qwen-abliterated");
        assert!(text.contains("●Use default (Off)"), "{text}");
        for code in [KeyCode::End, KeyCode::Down, KeyCode::Right] {
            app.key(key(code, KeyModifiers::NONE), &tx);
        }
        state.turn_preferences = older;
        chat_model_update(&mut app, &state, None);
        let text = panel_text(&app, 110);
        assert!(
            text.contains("→ ●high") && !text.contains("side agents"),
            "{text}"
        );
        for code in [KeyCode::End, KeyCode::Down, KeyCode::Left, KeyCode::Enter] {
            app.key(key(code, KeyModifiers::NONE), &tx);
        }
        assert_eq!(
            sent_change(&mut rx),
            ChatModelChange::Context(Some(524_288))
        );
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn a_queued_batch_with_side_agent_hints_never_reaches_an_older_daemon() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.turn_preferences = Some(hint_defaults(Some(true)));
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(1);
    app.command("/effort", &tx);
    assert!(tx.try_send(Action::CapacityCheck).is_ok());
    for code in [
        KeyCode::Left,
        KeyCode::End,
        KeyCode::Down,
        KeyCode::Right,
        KeyCode::Enter,
    ] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    assert!(app.models.saving);
    state.turn_preferences = None;
    chat_model_update(&mut app, &state, None);
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    assert!(app.apply_requested_chat_model(&tx));
    assert!(!app.models.saving && rx.try_recv().is_err());
    assert!(app.status.contains("No chat changes were sent"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Thinking(ReasoningLevel::Low)
    );
}

#[test]
fn side_agent_hints_fit_short_terminals_and_models_without_context_or_effort() {
    for off_only in [true, false] {
        let mut app = attached();
        let mut state = model_state(&app);
        state.turn_preferences = Some(hint_defaults(Some(false)));
        state.context_choices.clear();
        state.context_limit = 0;
        state.display.thinking = "off".into();
        state.models[0].thinking_levels = if off_only {
            vec![ReasoningLevel::Off]
        } else {
            vec![]
        };
        chat_model_update(&mut app, &state, None);
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/model", &tx);
        choose_model(&mut app, &tx, "qwen-abliterated");
        if off_only {
            app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
        }
        for width in [24, 32, 40, 48, 60, 80] {
            let (rows, _) = app.model_rows(width, 12).unwrap();
            let row = rows
                .iter()
                .find(|row| row.to_string().starts_with("→ "))
                .unwrap();
            assert!(row.width() <= usize::from(width), "{row}");
            assert!(row.to_string().contains("default (Off)"), "{row}");
            assert!(rows.len() <= 7);
        }
        for code in [KeyCode::Right, KeyCode::Right, KeyCode::Enter] {
            app.key(key(code, KeyModifiers::NONE), &tx);
        }
        assert_eq!(
            sent_change(&mut rx),
            ChatModelChange::EncourageSideAgents(Some(false))
        );
    }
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
    assert!(text.contains(&" Shift+Tab cycles thinking levels in this chat".to_owned()));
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

#[test]
fn thinking_labels_and_keys_change_together() {
    use crate::keymap::{KeyId, Platform};
    let mut app = attached();
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::new(
        Platform::default(),
        vec![
            (AppThinkingCycle, vec![KeyId::parse("f1").unwrap()]),
            (AppThinkingSave, vec![KeyId::parse("f2").unwrap()]),
            (TuiSelectConfirm, vec![KeyId::parse("f3").unwrap()]),
            (TuiSelectCancel, vec![KeyId::parse("super+c").unwrap()]),
        ],
    ));
    app.command("/thinking", &tx);
    let rows = app.model_rows(110, 40).unwrap().0;
    assert!(
        rows.iter()
            .any(|row| row.to_string().contains("F1 cycles thinking levels"))
    );
    assert_eq!(
        rows.last().unwrap().to_string(),
        "  F3 to select · F2 to set as default in /settings · Super+C to cancel"
    );
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    app.key(ctrl_s(), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.models.modal.is_some());
    assert!(rx.try_recv().is_err());
    app.key(key(KeyCode::Char('c'), KeyModifiers::SUPER), &tx);
    assert!(app.models.modal.is_none());
    app.command("/thinking", &tx);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::F(2), KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Thinking(ReasoningLevel::Xhigh)
    );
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

/// The chat on the managed engine's model, with a Claude model beside it.
pub(in crate::app) fn managed_state(app: &App) -> ChatModelState {
    let mut state = claude_state(app);
    state
        .models
        .retain(|model| model.id != "qwen-standard" && model.id != "non-reasoning");
    let local = &mut state.models[0];
    local.id = "qwen4-abliterated".into();
    local.name = "Qwen4 35B A3B Uncensored (8-bit)".into();
    local.images = true;
    local.provider = "oMLX".into();
    state.display.model = "qwen4-abliterated".into();
    state
}

/// Two routable models with different context choices and a provider.
pub(in crate::app) fn installed_state(app: &App) -> ChatModelState {
    let mut state = managed_state(app);
    let first = &mut state.models[0];
    first.local = Some(quip_types::LocalModelInfo {
        resident: true,
        receipt: quip_types::LocalReceipt::Measured,
        ..Default::default()
    });
    first.context_tokens = state.context_limit;
    first.context = Some(quip_types::ModelContext {
        choices: state.context_choices.clone(),
        default: 262_144,
        reason: "measured on this host".into(),
    });
    state.display.context_tokens = 262_144;
    state.context_reason = "measured on this host".into();
    state.context_hint.clear();
    let mut next = first.clone();
    next.id = "qwen4-standard".into();
    next.name = "Qwen4 35B A3B Standard (8-bit)".into();
    next.local = Some(Default::default());
    next.context_tokens = 65_536;
    next.context = Some(quip_types::ModelContext {
        choices: vec![16_384, 32_768, 65_536],
        default: 65_536,
        reason: "not measured on this host".into(),
    });
    state
        .switch_thinking
        .insert(next.id.clone(), ReasoningLevel::Low);
    state.models.push(next);
    state
}

/// The size of each fixture model's download, `62.1 GB`.
pub(in crate::app) const FIXTURE_BYTES: u64 = 62_060_000_000;

pub(in crate::app) fn catalog_model(
    id: &str,
    name: &str,
    state: CatalogModelState,
) -> CatalogModel {
    let present_bytes = match &state {
        CatalogModelState::Installed | CatalogModelState::Unverified => Some(FIXTURE_BYTES),
        CatalogModelState::NotDownloaded | CatalogModelState::EarlierInstall => Some(0),
        CatalogModelState::Partial(_) => Some(12_300_000_000),
        CatalogModelState::Unknown(_) => None,
    };
    CatalogModel {
        id: id.into(),
        name: name.into(),
        size: "62.1 GB".into(),
        state,
        download: format!("quip model download {id}"),
        setup: format!("quip setup --model {id}"),
        install: InstallFacts {
            repository: format!("fixture-models/{id}-8bit"),
            revision: "0123456789abcdef0123456789abcdef01234567".into(),
            total_bytes: FIXTURE_BYTES,
            present_bytes,
            destination: Some(format!("/Users/fixture/.quip/models/{id}").into()),
            free_bytes: Some(812_400_000_000),
            margin_bytes: 2 << 30,
            license: Some("Apache-2.0".into()),
            quantization: None,
            configured: id == "qwen4-abliterated",
        },
    }
}

/// Both curated models: the abliterated one installed and served, the
/// standard one in `standard`, switched to as `switch` says.
pub(in crate::app) fn curated_with(
    standard: CatalogModelState,
    switch: ModelSwitch,
) -> ModelCatalog {
    ModelCatalog::Managed(CuratedModels {
        models: vec![
            catalog_model(
                "qwen4-abliterated",
                "Qwen4 35B A3B Uncensored (8-bit)",
                CatalogModelState::Installed,
            ),
            catalog_model("qwen4-standard", "Qwen4 35B A3B Standard (8-bit)", standard),
        ],
        switch,
    })
}

/// [`curated_with`] on a Mac's managed oMLX, whose `/settings` default
/// applies at the next turn.
pub(in crate::app) fn curated(standard: CatalogModelState) -> ModelCatalog {
    curated_with(standard, ModelSwitch::SettingsNextTurn)
}

pub(in crate::app) fn managed_panel(standard: CatalogModelState) -> App {
    let mut app = attached();
    let state = managed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.set_model_catalog(Some(curated(standard)));
    app
}

/// The service answered that it is older than model installs.
pub(in crate::app) fn older_service(app: &mut App) {
    app.update(Update::ModelJobs(ModelJobsUpdate::Older {
        state: crate::network::older_service_note(),
        rejected: Vec::new(),
    }));
}

/// The rows of `text` that start with each of `expected`, in that order.
fn assert_in_order(text: &str, expected: &[&str]) {
    let rows: Vec<&str> = text.lines().collect();
    let mut from = 0;
    for wanted in expected {
        let Some(at) = rows[from..].iter().position(|row| row.starts_with(wanted)) else {
            panic!("missing {wanted:?} after row {from} in\n{text}");
        };
        from += at + 1;
    }
}

/// `text` on one line with single spaces, so a wrapped sentence reads whole.
pub(in crate::app) fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(in crate::app) fn notices(app: &mut App) -> Vec<String> {
    app.transcript
        .rows(2_000)
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// With the host's catalog, the daemon's local model is under Installed,
/// each external provider's models under its name, and the curated models
/// not installed under Available, with their size and a partial download.
#[test]
fn the_panel_lists_installed_provider_and_available_sections() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &[
            " Select Model",
            "  Installed",
            "→ ✓ Qwen4 35B A3B Uncensored (8-bit)  qwen4-abliterated  [oMLX]",
            "  Claude",
            "    claude-opus-5-5  Claude Opus 5.5  [Claude]",
            "  Available",
            "    Qwen4 35B A3B Standard (8-bit)  qwen4-standard · 62.1 GB · not installed",
        ],
    );
    assert!(text.contains("enter next"), "{text}");
    assert!(
        !text.contains("Context  ") && !text.contains("●high"),
        "{text}"
    );

    for (state, shown) in [
        (
            CatalogModelState::Partial("12.3 GB".into()),
            "partial 12.3 GB",
        ),
        (CatalogModelState::Unverified, "not verified"),
        (CatalogModelState::EarlierInstall, "in earlier install"),
        // A model whose storage could not be read says so in a few words.
        (
            CatalogModelState::Unknown("permission denied".into()),
            "could not check",
        ),
    ] {
        let mut app = managed_panel(state);
        app.command("/model", &actions);
        let text = panel_text(&app, 110);
        assert!(
            text.contains(&format!(
                "    Qwen4 35B A3B Standard (8-bit)  qwen4-standard · 62.1 GB · {shown}"
            )),
            "{text}"
        );
    }

    // A host without a catalog lists the daemon's models as before.
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.set_model_catalog(None);
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert!(
        !text.contains("Installed") && !text.contains("Available"),
        "{text}"
    );
    assert!(!text.contains("qwen4-standard"), "{text}");
}

/// Available rows offer installation through the service, or a terminal
/// command on an older service. Neither offers effort or context controls.
#[test]
fn an_available_row_shows_its_command_without_effort_or_context() {
    let mut app = managed_panel(CatalogModelState::Partial("12.3 GB".into()));
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    let (rows, _) = app.model_rows(110, 40).unwrap();
    let text = rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("→   Qwen4 35B A3B Standard (8-bit)"),
        "{text}"
    );
    assert!(
        flat(&text).contains(
            "Qwen4 35B A3B Standard (8-bit) is partly downloaded, 12.3 GB of 62.1 GB. Enter \
             finishes the install through the Quip service, continuing from the files already \
             here. Once listed, choose it in /model for this chat or in /settings to change the \
             default. Chats with their own model keep it."
        ),
        "{text}"
    );
    assert!(!text.contains("to edit"), "{text}");
    assert!(!text.contains("Effective ceiling"), "{text}");
    assert_eq!(
        rows.last().unwrap().to_string(),
        " d to download · ↑↓ navigate · enter install · escape cancel"
    );
    // A service from before model installs keeps the earlier line and hint.
    older_service(&mut app);
    let (rows, _) = app.model_rows(110, 40).unwrap();
    let older = rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        flat(&older).contains(
            "Qwen4 35B A3B Standard (8-bit) is partly downloaded, 12.3 GB of 62.1 GB. Run `quip \
             model download qwen4-standard` in a terminal to finish the download, then choose it \
             in /settings on the Model row."
        ),
        "{older}"
    );
    assert_eq!(
        rows.last().unwrap().to_string(),
        " ↑↓ navigate · enter copy command · escape cancel"
    );
    for screen in [&text, &older] {
        assert!(
            !screen.contains("Context  ") && !screen.contains("●high"),
            "{screen}"
        );
    }
    // Tab and Shift+Tab stay on the list, and Down from the last row goes
    // back to the first instead of to the effort row.
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions);
    assert!(panel_text(&app, 110).contains("→   Qwen4 35B A3B Standard (8-bit)"));
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    let text = panel_text(&app, 110);
    assert!(
        text.contains("→ ✓ Qwen4 35B A3B Uncensored (8-bit)"),
        "{text}"
    );
    let text = choose_model(&mut app, &actions, "qwen4-abliterated");
    assert!(text.contains("→ ●high"), "{text}");
    assert!(text.contains("Effective ceiling"), "{text}");
    assert!(messages.try_recv().is_err());
}

/// What a curated row says and what Enter copies follow the engine the
/// settings choose. Managed engines pick up the default on the next turn,
/// older services can require a restart, and without an engine setup does
/// both jobs. Unreadable settings point at `quip doctor`.
#[test]
fn each_engine_names_its_own_way_to_a_model() {
    use CatalogModelState as State;
    let row = |state: State, switch: ModelSwitch| CatalogRow {
        id: "qwen4-standard".into(),
        name: "Standard".into(),
        size: "30.6 GB".into(),
        state,
        download: "quip model download qwen4-standard".into(),
        setup: "quip setup --linux-candidate --model qwen4-standard".into(),
        switch,
        install: InstallFacts::default(),
        installs: false,
        job: None,
        failed: None,
    };
    let download = Some("quip model download qwen4-standard");
    let mut legacy = row(State::NotDownloaded, ModelSwitch::Settings);
    legacy.installs = true;
    let hint = legacy.install_detail("Enter");
    assert!(
        hint.ends_with(
            "Then choose it in /settings on the Model row. Saving restarts the Quip service."
        ),
        "{hint}"
    );
    assert!(!hint.contains("/model"), "{hint}");
    let setup = Some("quip setup --linux-candidate --model qwen4-standard");
    let unreadable = || ModelSwitch::UnreadableSettings {
        reason: "settings.toml is invalid".into(),
        doctor: "quip doctor".into(),
    };
    let cases = [
        (
            State::NotDownloaded,
            ModelSwitch::Settings,
            download,
            "Run `quip model download qwen4-standard` in a terminal to download Standard, 30.6 \
             GB, then choose it in /settings on the Model row.",
        ),
        (
            State::Partial("1.0 GB".into()),
            ModelSwitch::Settings,
            download,
            "Standard is partly downloaded, 1.0 GB of 30.6 GB. Run `quip model download \
             qwen4-standard` in a terminal to finish the download, then choose it in /settings on \
             the Model row.",
        ),
        (
            State::Unverified,
            ModelSwitch::Settings,
            download,
            "Standard is downloaded but not verified. Run `quip model download qwen4-standard` in \
             a terminal to verify it, with no download, then choose it in /settings on the Model \
             row.",
        ),
        (
            State::Installed,
            ModelSwitch::Settings,
            None,
            "qwen4-standard is downloaded. Selecting it prepares the host engine for this chat and may restart the service. Your default stays unchanged.",
        ),
        (
            State::NotDownloaded,
            ModelSwitch::SettingsNextTurn,
            download,
            "Run `quip model download qwen4-standard` in a terminal to download Standard, 30.6 \
             GB, then choose it in /settings on the Model row.",
        ),
        (
            State::Unverified,
            ModelSwitch::SettingsNextTurn,
            download,
            "Standard is downloaded but not verified. Run `quip model download qwen4-standard` in \
             a terminal to verify it, with no download, then choose it in /settings on the Model \
             row.",
        ),
        (
            State::Installed,
            ModelSwitch::SettingsNextTurn,
            None,
            "qwen4-standard is downloaded. Selecting it prepares the host engine for this chat and may restart the service. Your default stays unchanged.",
        ),
        (
            State::EarlierInstall,
            ModelSwitch::SettingsNextTurn,
            setup,
            "Your earlier install has Standard. Run `quip setup --linux-candidate --model \
             qwen4-standard` in a terminal to verify its files and switch to it, with no \
             download.",
        ),
        (
            State::NotDownloaded,
            ModelSwitch::Setup,
            download,
            "Run `quip setup --linux-candidate --model qwen4-standard` in a terminal to download \
             Standard, 30.6 GB, and set up Quip's managed engine with it, or `quip model download \
             qwen4-standard` to download it only.",
        ),
        (
            State::Partial("1.0 GB".into()),
            ModelSwitch::Setup,
            download,
            "Standard is partly downloaded, 1.0 GB of 30.6 GB. Run `quip setup --linux-candidate \
             --model qwen4-standard` in a terminal to finish it and set up Quip's managed engine \
             with it, or `quip model download qwen4-standard` to finish the download only.",
        ),
        (
            State::Installed,
            ModelSwitch::Setup,
            setup,
            "Standard is downloaded. Run `quip setup --linux-candidate --model qwen4-standard` in \
             a terminal to set up Quip's managed engine with it.",
        ),
        (
            State::EarlierInstall,
            ModelSwitch::Setup,
            setup,
            "Your earlier install has Standard. Run `quip setup --linux-candidate --model \
             qwen4-standard` in a terminal to verify its files and set up Quip's managed engine \
             with it, with no download.",
        ),
        (
            State::Unknown("permission denied".into()),
            ModelSwitch::Settings,
            download,
            "Quip could not check the files of Standard (permission denied). Run `quip model \
             download qwen4-standard` in a terminal to download or verify it, 30.6 GB.",
        ),
        (
            State::Unknown("settings.toml is invalid".into()),
            unreadable(),
            Some("quip doctor"),
            "Quip could not read its settings (settings.toml is invalid), so it could not check \
             Standard. Run `quip doctor` in a terminal to see what to fix.",
        ),
    ];
    for (state, switch, command, detail) in cases {
        let row = row(state, switch);
        assert_eq!(row.command(), command, "{row:?}");
        assert_eq!(row.detail(), detail, "{row:?}");
    }
}

/// With a service from before model installs, Enter on an Available row
/// installs nothing and changes nothing: it closes the panel, copies the
/// command and leaves what the row said as a notice, with the service's
/// state.
#[test]
fn enter_on_an_available_row_copies_the_command_and_says_how_to_install() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    older_service(&mut app);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("→   Qwen4 35B A3B Standard (8-bit)"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(app.models.modal.is_none());
    assert!(matches!(
        messages.try_recv().unwrap(),
        Action::CopyText(command) if command == "quip model download qwen4-standard"
    ));
    assert!(messages.try_recv().is_err(), "no chat model change");
    let shown = flat(&notices(&mut app).join("\n"));
    assert!(
        shown.contains(
            "Run `quip model download qwen4-standard` in a terminal to download Qwen4 35B A3B \
             Standard (8-bit), 62.1 GB, then choose it in /settings on the Model row. This Quip \
             service is older than model installs; it updates at its next restart. Run quip \
             restart to install from /model."
        ),
        "{shown}"
    );
    assert!(app.flashes.is_empty());
    // The clipboard's answer flashes as a selection's copy does.
    app.update(Update::Copied(Ok(crate::terminal::Delivery::Clipboard)));
    assert_eq!(flashes(&app), ["Copied 34 chars"]);

    // A copy the worker cannot take flashes, as a selection's copy does.
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    older_service(&mut app);
    let (actions, _messages) = mpsc::channel(1);
    app.command("/model qwen4-standard", &actions);
    actions.try_send(Action::CopyText("full".into())).unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(app.models.modal.is_none());
    assert_eq!(flashes(&app), ["Copy failed · try again"]);

    // While a selection's copy runs, Enter copies nothing and says so, and
    // the selection's copy reports for itself.
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    older_service(&mut app);
    let (actions, mut messages) = mpsc::channel(4);
    app.editor.set_text("selected").unwrap();
    app.editor.select(0, 8);
    assert!(app.copy_text(
        "selected".into(),
        Some(super::super::selection::CopySource::Composer),
        &actions
    ));
    messages.try_recv().unwrap();
    app.command("/model qwen4-standard", &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(app.models.modal.is_none());
    assert!(messages.try_recv().is_err(), "nothing more is copied");
    assert_eq!(flashes(&app), ["Copy already in progress"]);
    assert!(
        flat(&notices(&mut app).join("\n")).contains("quip model download qwen4-standard"),
        "the notice still names the command"
    );
    app.update(Update::Copied(Ok(crate::terminal::Delivery::Clipboard)));
    assert_eq!(
        flashes(&app),
        ["Copy already in progress", "Copied 8 chars"]
    );
    assert_eq!(
        app.editor.selection(),
        None,
        "the selection's copy cleared it"
    );
}

/// The flashes showing, oldest first.
fn flashes(app: &App) -> Vec<&str> {
    app.flashes
        .iter()
        .map(super::super::selection::Flash::text)
        .collect()
}

/// The search filters every section and keeps their order, so a query can
/// leave only an Available row, which Enter then offers to install.
#[test]
fn the_search_filters_every_section() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (actions, mut messages) = mpsc::channel(4);
    // Both rows hold "qwen4", so the selection stays on the model the chat
    // can use rather than the one it would first have to download.
    app.command("/model qwen4", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &[
            "  Installed",
            "→ ✓ Qwen4 35B A3B Uncensored (8-bit)",
            "  Available",
            "    Qwen4 35B A3B Standard (8-bit)",
        ],
    );
    assert!(!text.contains("Claude"), "{text}");

    // Only the curated row holds "standard" as written, so the search finds
    // the download even though the served model also matches in order.
    app.command("/model standard", &actions);
    let text = panel_text(&app, 110);
    assert!(
        text.contains("→   Qwen4 35B A3B Standard (8-bit)"),
        "{text}"
    );

    app.command("/model opus", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(&text, &["  Claude", "→   claude-opus-5-5"]);
    assert!(
        !text.contains("Installed") && !text.contains("Available"),
        "{text}"
    );

    // An exact catalog ID is not a model the daemon serves, so it opens the
    // panel on its row.
    app.command("/model qwen4-standard", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &["  Available", "→   Qwen4 35B A3B Standard (8-bit)"],
    );
    assert!(!text.contains("Installed"), "{text}");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    let screen = app.install_rows(110, 40).expect("the install confirmation");
    assert!(
        screen
            .iter()
            .any(|row| row.to_string().trim() == "Install model")
    );
    while let Ok(action) = messages.try_recv() {
        assert!(
            !matches!(action, Action::CopyText(_) | Action::SetChatModels(_)),
            "Enter copied or changed something"
        );
    }
}

/// Sections keep their order in a search, but the selection starts on the
/// best match, so Enter opens its controls even with a weaker match in an
/// earlier section.
#[test]
fn a_search_selects_the_best_match_in_any_section() {
    let mut app = attached();
    let mut state = managed_state(&app);
    let mut mini = state.models[1].clone();
    mini.id = "claude/claude-mini-5".into();
    mini.name = "Claude Mini 5".into();
    mini.display_id = Some("claude-mini-5".into());
    state.models.push(mini);
    chat_model_update(&mut app, &state, None);
    app.set_model_catalog(Some(curated(CatalogModelState::NotDownloaded)));
    let (actions, mut messages) = mpsc::channel(4);
    // "mini" is also in order in "omlx/qwen4-abliterated … (8-bit)".
    app.command("/model mini", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &[
            "  Installed",
            "  ✓ Qwen4 35B A3B Uncensored (8-bit)",
            "  Claude",
            "→   claude-mini-5",
        ],
    );
    choose_model(&mut app, &actions, "claude-mini-5");
    assert!(messages.try_recv().is_err());
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);

    // Typing moves the selection to the best match too.
    app.command("/model", &actions);
    for character in "mini".chars() {
        app.key(key(KeyCode::Char(character), KeyModifiers::NONE), &actions);
    }
    assert!(panel_text(&app, 110).contains("→   claude-mini-5"));
    choose_model(&mut app, &actions, "claude-mini-5");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Model("claude/claude-mini-5".into())
    );
}

/// A refresh of the chat's models, as another client's change sends,
/// keeps the highlighted curated row and the line it shows.
#[test]
fn a_refresh_keeps_the_highlighted_curated_row() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("→   Qwen4 35B A3B Standard (8-bit)"));
    let mut state = managed_state(&app);
    state.preferences.revision += 1;
    chat_model_update(&mut app, &state, None);
    let text = panel_text(&app, 110);
    assert!(
        text.contains("→   Qwen4 35B A3B Standard (8-bit)"),
        "{text}"
    );
    assert!(
        flat(&text).contains("Enter installs Qwen4 35B A3B Standard (8-bit) through the Quip"),
        "{text}"
    );
}

/// An inference server Quip does not manage serves its own models, so the
/// panel heads them by the server, says so in place of the Available
/// section, and offers no curated model: whether the settings or the
/// daemon say so.
#[test]
fn an_external_endpoint_shows_a_note_instead_of_available_models() {
    let mut app = attached();
    let mut state = managed_state(&app);
    let local = &mut state.models[0];
    local.id = "qwen3.6-35b".into();
    local.name = "qwen3.6-35b".into();
    local.provider = "OpenAI-compatible".into();
    state.display.model = "qwen3.6-35b".into();
    chat_model_update(&mut app, &state, None);
    let (actions, _messages) = mpsc::channel(4);
    for catalog in [
        ModelCatalog::ExternalEndpoint,
        curated(CatalogModelState::Installed),
    ] {
        app.set_model_catalog(Some(catalog));
        app.command("/model", &actions);
        let text = panel_text(&app, 110);
        assert_in_order(
            &text,
            &[
                "  Inference server",
                "→ ✓ qwen3.6-35b  [OpenAI-compatible]",
                "  Claude",
                "    claude-opus-5-5",
                "  Models are managed by your inference server.",
            ],
        );
        assert!(
            !text.contains("Installed")
                && !text.contains("Available")
                && !text.contains("qwen4-standard"),
            "{text}"
        );
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    }

    // Settings saved for an external endpoint before the daemon applies
    // them: the managed model is still installed here.
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.set_model_catalog(Some(ModelCatalog::ExternalEndpoint));
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &[
            "  Installed",
            "→ ✓ Qwen4 35B A3B Uncensored (8-bit)",
            "  Models are managed by your inference server.",
        ],
    );
    assert!(!text.contains("Available"), "{text}");
}

/// A downloaded curated model the daemon does not serve is installed, but
/// Enter refreshes the served list before switching this chat.
#[test]
fn a_downloaded_model_the_daemon_does_not_serve_says_where_to_switch() {
    let mut app = managed_panel(CatalogModelState::Installed);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &[
            "  Installed",
            "→ ✓ Qwen4 35B A3B Uncensored (8-bit)",
            "    Qwen4 35B A3B Standard (8-bit)  qwen4-standard · 62.1 GB · downloaded",
            "  Claude",
        ],
    );
    assert!(!text.contains("Available"), "{text}");
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("enter use in this chat"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    let state = installed_state(&app);
    assert!(
        matches!(messages.try_recv(), Ok(Action::ReadChatModels(id)) if id == state.session_id)
    );
    assert!(app.models.install_open());
    assert!(!app.apply_requested_chat_model(&actions));
    assert!(messages.try_recv().is_err());
    chat_model_update(&mut app, &state, None);
    assert!(app.apply_requested_chat_model(&actions));
    assert_eq!(
        next_update(&mut messages).change,
        ChatModelChange::Model("qwen4-standard".into())
    );
    assert!(!app.models.shown() && app.settings.is_none());
}

/// A host whose catalog read blocks until released.
struct SlowCatalog {
    release: std::sync::Mutex<std::sync::mpsc::Receiver<Option<ModelCatalog>>>,
    reads: std::sync::atomic::AtomicUsize,
}

impl SlowCatalog {
    fn new(released: std::sync::mpsc::Receiver<Option<ModelCatalog>>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            release: std::sync::Mutex::new(released),
            reads: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::settings::Source for SlowCatalog {
    fn open(
        &self,
        _paths: &quip_runtime::RuntimePaths,
    ) -> Result<crate::settings::Snapshot, String> {
        Err("not used".into())
    }

    fn model_catalog(&self, _paths: &quip_runtime::RuntimePaths) -> Option<ModelCatalog> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.release.lock().unwrap().recv().unwrap()
    }
}

fn reading_app(source: std::sync::Arc<SlowCatalog>) -> App {
    let mut app = attached();
    let state = managed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(source);
    app
}

/// Poll until the read answers, within a budget that a loaded CI host
/// still meets.
fn poll_until_read(app: &mut App) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if app.poll_model_catalog() && !app.model_catalog_reading() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    panic!("the catalog read did not finish");
}

/// The panel opens at once and reads the catalog off the UI thread: the
/// first read shows that it is checking, its answer fills the sections, and
/// a later open shows the last answer while it reads again.
#[test]
fn the_catalog_is_read_off_the_ui_thread_each_time_the_panel_opens() {
    let (release, released) = std::sync::mpsc::channel();
    let source = SlowCatalog::new(released);
    let mut app = reading_app(source.clone());
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    assert!(app.model_catalog_reading());
    let text = panel_text(&app, 110);
    assert!(text.contains("  Checking downloaded models…"), "{text}");
    assert!(!text.contains("Installed"), "{text}");
    assert!(!app.poll_model_catalog());

    release
        .send(Some(curated(CatalogModelState::NotDownloaded)))
        .unwrap();
    poll_until_read(&mut app);
    let text = panel_text(&app, 110);
    assert!(!text.contains("Checking"), "{text}");
    assert_in_order(
        &text,
        &[
            "  Installed",
            "→ ✓ Qwen4 35B A3B Uncensored (8-bit)",
            "  Available",
            "    Qwen4 35B A3B Standard (8-bit)",
        ],
    );

    // Reopened, the panel shows the last answer until the new one, which
    // here finds the model installed.
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert!(
        !text.contains("Checking") && text.contains("  Available"),
        "{text}"
    );
    release
        .send(Some(curated(CatalogModelState::Installed)))
        .unwrap();
    poll_until_read(&mut app);
    let text = panel_text(&app, 110);
    assert!(!text.contains("Available"), "{text}");
    assert!(text.contains("62.1 GB · downloaded"), "{text}");
    assert_eq!(source.reads(), 2);
}

/// A host that offers no curated models, as on a platform without a
/// managed engine, answers once: later opens neither ask again nor show
/// that they check.
#[test]
fn a_host_without_a_catalog_is_asked_once() {
    let (release, released) = std::sync::mpsc::channel();
    let source = SlowCatalog::new(released);
    let mut app = reading_app(source.clone());
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    release.send(None).unwrap();
    poll_until_read(&mut app);
    for _ in 0..2 {
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        app.command("/model", &actions);
        assert!(!app.model_catalog_reading());
        let text = panel_text(&app, 110);
        assert!(
            !text.contains("Installed") && !text.contains("Checking"),
            "{text}"
        );
    }
    assert_eq!(source.reads(), 1);
}

/// A first read that takes long, as on a stalled network volume, says it
/// could not check yet instead of checking forever, and its answer still
/// fills the panel.
#[test]
fn a_slow_first_read_says_it_could_not_check_yet() {
    let (release, released) = std::sync::mpsc::channel();
    let mut app = reading_app(SlowCatalog::new(released));
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    assert!(!app.poll_model_catalog());
    app.models.catalog.started = Instant::now().checked_sub(SLOW_CATALOG);
    assert!(app.poll_model_catalog(), "the note changes");
    assert!(!app.poll_model_catalog(), "once");
    let text = panel_text(&app, 110);
    assert!(
        text.contains("  Could not check downloaded models yet."),
        "{text}"
    );
    assert!(!text.contains("Checking"), "{text}");
    release
        .send(Some(curated(CatalogModelState::NotDownloaded)))
        .unwrap();
    poll_until_read(&mut app);
    let text = panel_text(&app, 110);
    assert!(!text.contains("Could not check"), "{text}");
    assert!(text.contains("  Available"), "{text}");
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

#[test]
fn scoped_shortcuts_reorder_only_on_the_chosen_key_and_use_the_same_hint() {
    use crate::keymap::{KeyId, Platform};
    let mut app = attached();
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::new(
        Platform::default(),
        vec![
            (AppModelsReorderUp, vec![KeyId::parse("f6").unwrap()]),
            (TuiSelectDown, vec![KeyId::parse("f7").unwrap()]),
            (AppModelsSave, vec![KeyId::parse("f8").unwrap()]),
        ],
    ));
    app.command("/scoped-models", &tx);
    let hint = app
        .model_rows(160, 40)
        .unwrap()
        .0
        .last()
        .unwrap()
        .to_string();
    assert!(hint.contains("f6/") && hint.contains("f8 save"), "{hint}");
    app.key(ctrl_s(), &tx);
    assert!(app.models.modal.is_some());
    app.key(key(KeyCode::F(8), KeyModifiers::NONE), &tx);
    assert!(app.models.modal.is_none());
    app.command("/scoped-models", &tx);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::F(7), KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Up, KeyModifiers::ALT), &tx);
    assert!(rx.try_recv().is_err());
    app.key(key(KeyCode::F(6), KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Scope(vec![
            "qwen-standard".into(),
            "qwen-abliterated".into(),
            "non-reasoning".into()
        ])
    );
}

#[test]
fn the_model_panel_uses_select_bindings_and_literal_effort_arrows() {
    use crate::keymap::{KeyId, Platform};
    let mut app = attached();
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::new(
        Platform::default(),
        vec![
            (TuiSelectDown, vec![KeyId::parse("f1").unwrap()]),
            (TuiSelectConfirm, vec![KeyId::parse("f2").unwrap()]),
            (
                KeyAction::TuiEditorCursorLeft,
                vec![KeyId::parse("f3").unwrap()],
            ),
        ],
    ));
    app.command("/model", &tx);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::F(1), KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let list = panel_text(&app, 110);
    assert!(list.contains("f2 next"), "{list}");
    app.key(key(KeyCode::F(2), KeyModifiers::NONE), &tx);
    let before = panel_text(&app, 110);
    assert!(before.contains("  Model  qwen-standard"), "{before}");
    assert!(before.contains("→ ●high"), "{before}");
    assert!(rx.try_recv().is_err());
    app.key(key(KeyCode::F(3), KeyModifiers::NONE), &tx);
    assert!(panel_text(&app, 110).contains("●high"));
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
    assert!(panel_text(&app, 110).contains("→ ●low"));
    app.key(key(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(panel_text(&app, 110).contains("→ ●high"));
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err());
    app.key(key(KeyCode::F(2), KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen-standard".into()),
            ChatModelChange::Thinking(ReasoningLevel::Low),
        ])
    );
}

#[test]
fn model_search_uses_the_visible_provider_and_label_in_both_orders() {
    let item = model_item(
        &ChatModel {
            id: "internal/alias".into(),
            display_id: Some("m7".into()),
            name: "Light".into(),
            provider: "alpha".into(),
            ..Default::default()
        },
        false,
        Section::Plain,
    );
    assert_eq!(item.search, "alpha alpha/m7 alpha m7 light");
    assert!(search_score(&search_words("m7alpha"), &item.search).is_some());
    let proxy = model_item(
        &ChatModel {
            id: "alpha/m7".into(),
            provider: "gateway".into(),
            ..Default::default()
        },
        false,
        Section::Plain,
    );
    let words = search_words("alpha/m7");
    assert!(
        search_score(&words, &item.search).unwrap() < search_score(&words, &proxy.search).unwrap()
    );
}

#[test]
fn model_search_finds_the_configured_default_even_when_another_model_is_active() {
    let mut app = attached();
    let mut state = installed_state(&app);
    state.display.model = "qwen4-standard".into();
    state.models.last_mut().unwrap().name = "Deflector".into();
    chat_model_update(&mut app, &state, None);
    app.set_model_catalog(Some(curated(CatalogModelState::Installed)));
    let (actions, _messages) = mpsc::channel(4);
    for query in ["DEF", "default"] {
        app.command(&format!("/model {query}"), &actions);
        let modal = app.models.modal.take().expect("the panel opens");
        let items = modal.items(&state);
        assert_eq!(
            items[modal.selected].label,
            "Qwen4 35B A3B Uncensored (8-bit)"
        );
        assert_eq!(items[0].label, "Qwen4 35B A3B Uncensored (8-bit)");
    }
}

#[test]
fn a_late_catalog_selects_the_default_model_for_preview_and_enter() {
    for query in ["default", "DEF"] {
        let (release, released) = std::sync::mpsc::channel();
        let mut app = reading_app(SlowCatalog::new(released));
        let mut state = installed_state(&app);
        state.display.model = "qwen4-standard".into();
        state.models.last_mut().unwrap().name = "Deflector".into();
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(16);
        app.command(&format!("/model {query}"), &actions);
        assert!(app.model_catalog_reading());
        release
            .send(Some(curated(CatalogModelState::Installed)))
            .unwrap();
        poll_until_read(&mut app);
        let modal = app.models.modal.as_ref().unwrap();
        assert_eq!(
            modal.highlighted_id(&state).as_deref(),
            Some("qwen4-abliterated")
        );
        assert_eq!(modal.panel_target(&state).unwrap().id, "qwen4-abliterated");
        while messages.try_recv().is_ok() {}
        choose_model(&mut app, &actions, "qwen4-abliterated");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert_eq!(
            sent_change(&mut messages),
            ChatModelChange::Model("qwen4-abliterated".into())
        );
    }
}

/// Empty search results offer no controls. Once a model matches and the
/// user edits it, a new top search match cannot redirect those edits.
#[test]
fn a_late_catalog_keeps_the_model_whose_effort_and_context_were_edited() {
    let (release, released) = std::sync::mpsc::channel();
    let mut app = reading_app(SlowCatalog::new(released));
    let mut state = installed_state(&app);
    state.display.model = "qwen4-standard".into();
    state.display.context_tokens = 65_536;
    state.models.last_mut().unwrap().name = "Deflector".into();
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(16);
    app.command("/model default", &actions);
    assert!(app.model_catalog_reading());
    assert!(app.models.modal.as_ref().unwrap().items(&state).is_empty());
    for code in [KeyCode::Tab, KeyCode::Enter] {
        app.key(key(code, KeyModifiers::NONE), &actions);
        let rows = panel_text(&app, 110);
        assert!(
            rows.contains("Select Model") && rows.contains("No matches"),
            "{rows}"
        );
        while let Ok(action) = messages.try_recv() {
            assert!(!matches!(action, Action::SetChatModels(_)));
        }
    }
    for _ in 0..4 {
        app.key(key(KeyCode::Backspace, KeyModifiers::NONE), &actions);
    }
    choose_model(&mut app, &actions, "qwen4-standard");
    for code in [KeyCode::Left, KeyCode::End, KeyCode::Left] {
        app.key(key(code, KeyModifiers::NONE), &actions);
    }
    let before = panel_text(&app, 110);
    assert!(
        before.contains("  ●low") && before.contains("→ Context  "),
        "{before}"
    );
    release
        .send(Some(curated(CatalogModelState::Installed)))
        .unwrap();
    poll_until_read(&mut app);
    let modal = app.models.modal.as_ref().unwrap();
    assert_eq!(
        modal.items(&state)[0].label,
        "Qwen4 35B A3B Uncensored (8-bit)"
    );
    assert_eq!(modal.panel_target(&state).unwrap().id, "qwen4-standard");
    let after = panel_text(&app, 110);
    assert!(
        after.contains("  Model  Deflector") && after.contains("  ●low"),
        "{after}"
    );
    while messages.try_recv().is_ok() {}
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Batch(vec![
            ChatModelChange::Thinking(ReasoningLevel::Low),
            ChatModelChange::Context(Some(32_768)),
        ])
    );
}

/// The disk read changes which model matches "default". The daemon's
/// following model read must not redirect either slider to that new match.
#[test]
fn a_second_refresh_keeps_edits_on_the_model_hidden_by_search() {
    let (release, released) = std::sync::mpsc::channel();
    let mut app = reading_app(SlowCatalog::new(released));
    let mut state = installed_state(&app);
    state.display.model = "qwen4-standard".into();
    state.display.context_tokens = 65_536;
    chat_model_update(&mut app, &state, None);
    app.set_model_catalog(Some(curated(CatalogModelState::Installed)));
    let (actions, mut messages) = mpsc::channel(16);
    app.command("/model default", &actions);
    choose_model(&mut app, &actions, "qwen4-abliterated");
    for code in [KeyCode::Left, KeyCode::End, KeyCode::Left] {
        app.key(key(code, KeyModifiers::NONE), &actions);
    }
    let ModelCatalog::Managed(mut catalog) = curated(CatalogModelState::Installed) else {
        unreachable!()
    };
    for row in &mut catalog.models {
        row.install.configured = row.id == "qwen4-standard";
    }
    release.send(Some(ModelCatalog::Managed(catalog))).unwrap();
    poll_until_read(&mut app);
    let modal = app.models.modal.as_ref().unwrap();
    assert_eq!(
        modal.items(&state)[0].label,
        "Qwen4 35B A3B Standard (8-bit)"
    );
    assert_eq!(modal.panel_target(&state).unwrap().id, "qwen4-abliterated");

    chat_model_update(&mut app, &state, None);
    let modal = app.models.modal.as_ref().unwrap();
    assert_eq!(modal.panel_target(&state).unwrap().id, "qwen4-abliterated");
    while messages.try_recv().is_ok() {}
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen4-abliterated".into()),
            ChatModelChange::Thinking(ReasoningLevel::Low),
            ChatModelChange::Context(Some(131_072)),
        ])
    );
}

#[test]
fn a_removed_model_does_not_pass_its_effort_draft_to_the_active_model() {
    let mut app = attached();
    let mut state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, _messages) = mpsc::channel(16);
    app.command("/model standard", &actions);
    for code in [KeyCode::Tab, KeyCode::Left] {
        app.key(key(code, KeyModifiers::NONE), &actions);
    }
    let modal = app.models.modal.as_ref().unwrap();
    assert_eq!(modal.panel_target(&state).unwrap().id, "qwen4-standard");
    state.models.retain(|model| model.id != "qwen4-standard");
    chat_model_update(&mut app, &state, None);
    let Mode::Panel(panel) = &app.models.modal.as_ref().unwrap().mode else {
        panic!("expected model panel");
    };
    assert_eq!(panel.focus, Focus::List);
    assert!(panel.changes(&state).is_empty());
}

#[test]
fn a_late_catalog_keeps_a_manual_search_selection() {
    let (release, released) = std::sync::mpsc::channel();
    let mut app = reading_app(SlowCatalog::new(released));
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(16);
    app.command("/model qwen4", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    let choice = app
        .models
        .modal
        .as_ref()
        .unwrap()
        .highlighted_id(&state)
        .unwrap();
    assert_eq!(choice, "qwen4-standard");
    release
        .send(Some(curated(CatalogModelState::Installed)))
        .unwrap();
    poll_until_read(&mut app);
    let modal = app.models.modal.as_ref().unwrap();
    assert_eq!(modal.highlighted_id(&state).as_ref(), Some(&choice));
    assert_eq!(modal.panel_target(&state).unwrap().id, choice);
    while messages.try_recv().is_ok() {}
    choose_model(&mut app, &actions, &choice);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(sent_change(&mut messages), ChatModelChange::Model(choice));
}

#[test]
fn pasting_a_model_search_updates_the_choice_even_if_the_row_number_is_unchanged() {
    let mut app = attached();
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.set_model_catalog(Some(curated(CatalogModelState::Installed)));
    let (actions, mut messages) = mpsc::channel(16);
    app.command("/model", &actions);
    app.paste_model_search("standard");
    let modal = app.models.modal.as_ref().unwrap();
    assert_eq!(modal.selected, 0);
    assert_eq!(modal.panel_target(&state).unwrap().id, "qwen4-standard");
    while messages.try_recv().is_ok() {}
    choose_model(&mut app, &actions, "qwen4-standard");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Model("qwen4-standard".into())
    );
}

#[test]
fn context_save_adds_one_timeline_entry_even_when_a_refresh_arrives_first() {
    let mut app = attached();
    let run = running(&app);
    app.run = Some(run.clone());
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    let mut saved_change = |revision| {
        let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
            panic!("expected a chat model update");
        };
        assert_eq!(update.expected_revision, revision);
        update.change
    };
    let context_lines = |app: &mut App| {
        app.transcript
            .rows(120)
            .iter()
            .map(|row| row.to_string().trim().to_owned())
            .filter(|row| row.starts_with("Context window "))
            .collect::<Vec<_>>()
    };
    let change = ChatModelChange::Batch(vec![
        ChatModelChange::Thinking(ReasoningLevel::Xhigh),
        ChatModelChange::Context(Some(262_144)),
    ]);
    app.set_chat_model(&actions, change.clone());
    assert_eq!(saved_change(state.preferences.revision), change);
    state.preferences.revision += 1;
    state.preferences.context_tokens = Some(262_144);
    state.display.context_tokens = 262_144;
    chat_model_update(&mut app, &state, None);
    assert!(context_lines(&mut app).is_empty());
    chat_model_update(&mut app, &state, Some(change));
    chat_model_update(&mut app, &state, None);
    assert_eq!(
        context_lines(&mut app),
        ["Context window 1M → 256K · saved for the next model request"]
    );
    assert_eq!(app.run.as_ref().unwrap().lease(), run.lease());
    assert!(!app.status.contains("next model request"));

    // An unsuccessful save must not claim the refreshed window as its own.
    app.set_chat_model(&actions, ChatModelChange::Context(None));
    let change = saved_change(state.preferences.revision);
    state.preferences.revision += 1;
    state.preferences.context_tokens = None;
    state.display.context_tokens = 1_048_576;
    app.chat_models_update(
        state.session_id,
        Some(Box::new(state.clone())),
        Some(change),
        Some("Conflict: settings changed".into()),
    );
    assert_eq!(context_lines(&mut app).len(), 1);

    app.run = None;
    app.set_chat_model(&actions, ChatModelChange::Context(Some(524_288)));
    let change = saved_change(state.preferences.revision);
    state.preferences.revision += 1;
    state.preferences.context_tokens = Some(524_288);
    state.display.context_tokens = 524_288;
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(context_lines(&mut app)[1], "Context window 1M → 512K");
}

#[test]
fn managed_model_idle_countdown_stays_local_to_the_displayed_chat_and_model() {
    use quip_types::ModelLoad;
    let label = |app: &App, now| match app.models.load_label(now) {
        Some(LoadLabel::Status(text) | LoadLabel::Idle(text)) => Some(text),
        _ => None,
    };
    let mut app = attached();
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    let model = state.display.model.clone();
    let now = Instant::now();
    let sample = |session_id, load| Update::ModelLoad {
        session_id,
        model: model.clone(),
        load,
        observed: now,
    };
    app.update(sample(
        state.session_id,
        ModelLoad::Idle {
            remaining_ms: 840_000,
        },
    ));
    let lines = app.inline_document(120, 32);
    assert!(lines.iter().any(|l| {
        l.to_string()
            .contains(" • automatically unloading in 14:00")
    }));
    assert_eq!(
        label(&app, now + Duration::from_secs(2)).as_deref(),
        Some("13:58")
    );
    app.update(sample(SessionId::new(), ModelLoad::Unloaded));
    assert_eq!(label(&app, now).as_deref(), Some("14:00"));
    app.update(sample(
        state.session_id,
        ModelLoad::Idle { remaining_ms: 800 },
    ));
    assert_eq!(
        label(&app, now + Duration::from_secs(1)).as_deref(),
        Some("Checking model…")
    );
    app.update(sample(state.session_id, ModelLoad::Active));
    assert!(matches!(
        app.models.load_label(now),
        Some(LoadLabel::VersionOnly)
    ));
    app.update(sample(state.session_id, ModelLoad::IdleExpired));
    assert_eq!(label(&app, now).as_deref(), Some("Idle timeout reached"));
    app.update(sample(state.session_id, ModelLoad::Unloaded));
    assert!(matches!(
        app.models.load_label(now),
        Some(LoadLabel::VersionOnly)
    ));
    let mut displayed = None;
    assert!(app.models.refresh_load_label(&mut displayed, now));
    assert!(
        !app.models
            .refresh_load_label(&mut displayed, now + Duration::from_secs(2))
    );
    assert!(
        app.models
            .refresh_load_label(&mut displayed, now + Duration::from_secs(11))
    );
    assert!(matches!(&displayed, Some(LoadLabel::Status(text)) if text == "Model status pending"));
    assert!(
        !app.models
            .refresh_load_label(&mut displayed, now + Duration::from_secs(12))
    );
    let mut other = state;
    other.display.model = other.models.last().unwrap().id.clone();
    chat_model_update(&mut app, &other, None);
    assert!(app.models.load_label(now).is_none());
}

#[test]
fn active_model_shows_the_client_version_in_the_directory_style() {
    use quip_types::ModelLoad;
    let mut app = attached();
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    let build = quip_runtime::build_identity();
    let mut expected = format!("v{}", build.version());
    if let Some(hash) = build
        .commit()
        .filter(|hash| hash.len() >= 8 && hash.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        expected.push_str(&format!("-{}", hash[..8].to_ascii_lowercase()));
    }
    for load in [
        ModelLoad::Active,
        ModelLoad::Idle {
            remaining_ms: 297_000,
        },
        ModelLoad::Unloaded,
    ] {
        let idle = matches!(load, ModelLoad::Idle { .. });
        app.update(Update::ModelLoad {
            session_id: state.session_id,
            model: state.display.model.clone(),
            observed: Instant::now(),
            load,
        });
        for width in [40, 80, 120, 180] {
            let lines = app.inline_document(width, 24);
            let status = &lines[lines.len() - 2];
            assert_eq!(status.width(), usize::from(width));
            let version = status.spans.last().unwrap();
            assert_eq!(version.content, expected);
            assert_eq!(version.style, status.spans[0].style);
            assert_eq!(version.style, crate::palette::role("dim"));
            assert!(!version.style.add_modifier.contains(Modifier::BOLD));
            assert!(!status.to_string().to_ascii_lowercase().contains("unload"));
            let stats = lines.last().unwrap().to_string();
            if idle && width >= 120 {
                assert!(
                    stats.ends_with(" • automatically unloading in 4:57"),
                    "{stats}"
                );
            } else {
                assert!(
                    !stats.contains("unload") && !stats.contains("4:57"),
                    "{stats}"
                );
            }
        }
    }
}

#[test]
fn model_unload_clears_the_notice_without_hiding_the_version() {
    use quip_types::ModelLoad;
    let mut app = attached();
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    let mut status = |load| {
        app.update(Update::ModelLoad {
            session_id: state.session_id,
            model: state.display.model.clone(),
            observed: Instant::now(),
            load,
        });
        let lines = app.inline_document(120, 24);
        lines[lines.len() - 2].to_string()
    };
    let active = status(ModelLoad::Active);
    assert!(status(ModelLoad::Unloading).contains("Unloading…"));
    assert_eq!(status(ModelLoad::Unloaded), active);
    assert!(status(ModelLoad::Loading).contains("Loading model…"));
}

#[test]
fn custom_context_is_short_only_in_the_footer() {
    let mut app = attached();
    let mut state = installed_state(&app);
    state.display.context_tokens = 726_400;
    state.preferences.context_tokens = Some(726_400);
    chat_model_update(&mut app, &state, None);
    for width in [40, 80, 120, 180] {
        let lines = app.inline_document(width, 24);
        let stats = lines.last().unwrap();
        assert!(stats.to_string().ends_with("726.4k"), "{stats}");
        assert!(stats.width() <= usize::from(width));
    }
    assert_eq!(app.effective_profile().unwrap().context_tokens, 726_400);
    assert_eq!(context_window(726_400), "726400");
}
