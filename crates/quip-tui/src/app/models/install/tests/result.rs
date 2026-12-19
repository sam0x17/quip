use super::*;
use crate::app::{
    models::tests::installed_state,
    tests::{chat_model_update, sent_change},
};

#[test]
fn switch_uses_the_new_inventory_and_changes_only_this_chat() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    sent(&mut messages);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
        &actions,
    );
    let state = installed_state(&app);
    assert!(
        matches!(messages.try_recv(), Ok(Action::ReadChatModels(session)) if session == state.session_id)
    );
    let text = screen(&app, 110);
    assert!(!text.contains("Switch this chat") && text.contains(" ▸ Set as default"));
    sent(&mut messages);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
        &actions,
    );
    assert!(messages.try_recv().is_err(), "read once per completion");

    chat_model_update(&mut app, &state, None);
    let text = screen(&app, 80);
    assert!(
        text.contains("Context 65,536 tokens (not measured)."),
        "{text}"
    );
    assert_rows(
        &text,
        &[
            "   Switch this chat",
            "",
            " ▸ Set as default",
            "",
            "   Done",
        ],
    );
    assert!(!text.contains("Measure capacity"));
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Model("qwen4-standard".into())
    );
    assert!(messages.try_recv().is_err());
    assert!(
        app.settings.is_none()
            && app.models.modal.is_none()
            && app.models.installs.screen.is_none()
    );
}

#[test]
fn enter_for_done_cannot_activate_an_unseen_result() {
    for (phase, switch) in [
        (ModelJobPhase::Installed, false),
        (ModelJobPhase::Installed, true),
        (ModelJobPhase::Failed, false),
    ] {
        let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
        assert!(screen(&app, 110).contains(" ▸ Done"));
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, phase)]),
            &actions,
        );
        if switch {
            let state = installed_state(&app);
            chat_model_update(&mut app, &state, None);
        }
        sent(&mut messages);
        // Neither a stray key nor a repeat paints the result.
        press(&mut app, KeyCode::Left, &actions);
        let mut held = key(KeyCode::Enter, KeyModifiers::NONE);
        held.kind = crossterm::event::KeyEventKind::Repeat;
        app.key(held, &actions);
        assert!(app.models.installs.screen.is_some());
        press(&mut app, KeyCode::Enter, &actions);
        assert!(app.models.installs.screen.is_none());
        assert!(app.settings.is_none() && app.models.modal.is_some());
        assert!(messages.try_recv().is_err());
    }
}

#[test]
fn done_stays_selected_when_the_service_adds_a_switch_option() {
    for (stopping, reading) in [(false, false), (false, true), (true, false)] {
        let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
        let (_tx, rx) = tokio::sync::oneshot::channel();
        if stopping {
            choose_stop(&mut app, &actions);
        } else if reading {
            app.models.catalog.reading = Some(rx);
        }
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
            &actions,
        );
        if !stopping && !reading {
            screen(&app, 110);
            press(&mut app, KeyCode::Down, &actions);
        }
        assert!(screen(&app, 110).contains(" ▸ Done"));
        app.models.catalog.reading = None;
        let state = installed_state(&app);
        chat_model_update(&mut app, &state, None);
        let text = screen(&app, 110);
        assert!(text.contains("Switch this chat") && text.contains(" ▸ Done"));
        sent(&mut messages);
        press(&mut app, KeyCode::Enter, &actions);
        assert!(app.models.installs.screen.is_none() && app.settings.is_none());
        assert!(messages.try_recv().is_err());
    }
}

#[test]
fn a_lost_action_stays_on_done_even_if_the_action_returns() {
    let (mut app, actions, mut messages, _) = installing(ModelJobPhase::Installed);
    let mut state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    assert!(screen(&app, 110).contains(" ▸ Switch this chat"));
    let previous = std::mem::replace(&mut state.display.model, "qwen4-standard".into());
    chat_model_update(&mut app, &state, None);
    assert!(screen(&app, 110).contains(" ▸ Done"));
    state.display.model = previous;
    chat_model_update(&mut app, &state, None);
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.models.installs.screen.is_none() && app.settings.is_none());
    assert!(messages.try_recv().is_err());
}

#[test]
fn a_late_target_change_cannot_replace_measure_with_switch_on_enter() {
    let (mut app, actions, mut messages, _) = installing(ModelJobPhase::Installed);
    let mut standard = catalog_model("qwen4-standard", NAME, CatalogModelState::Installed);
    standard.install.configured = true;
    app.set_model_catalog(Some(ModelCatalog::Managed(CuratedModels {
        models: vec![standard],
        switch: ModelSwitch::SettingsNextTurn,
    })));
    report_target(&mut app, Some("qwen4-standard"));
    assert!(screen(&app, 110).contains(" ▸ Measure capacity"));
    sent(&mut messages);

    // Both updates arrive between the last frame and the user's Enter.
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    report_target(&mut app, Some("qwen4-abliterated"));
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.models.installs.screen.is_none() && app.probe.modal.is_none());
    assert!(messages.try_recv().is_err());
}

#[test]
fn an_immediate_install_refreshes_the_default_even_without_a_panel() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    report_target(&mut app, Some("qwen4-standard"));
    let (actions, mut messages) = mpsc::channel(16);
    app.command("/model install qwen4-standard", &actions);
    press(&mut app, KeyCode::Enter, &actions);
    sent(&mut messages);
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.models.catalog.reading = Some(rx);
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(
            command_id,
            Box::new(job(ModelJobId::new(), ModelJobPhase::Installed)),
        ),
        &actions,
    );
    assert!(app.models.modal.is_none() && app.model_catalog_reading());
    assert!(matches!(messages.try_recv(), Ok(Action::ReadChatModels(_))));
    assert!(!screen(&app, 110).contains("Measure capacity"));
    let mut standard = catalog_model("qwen4-standard", NAME, CatalogModelState::Installed);
    standard.install.configured = true;
    tx.send(Some(ModelCatalog::Managed(CuratedModels {
        models: vec![standard],
        switch: ModelSwitch::SettingsNextTurn,
    })))
    .unwrap();
    assert!(app.poll_model_catalog());
    let mut state = installed_state(&app);
    state.display.model = "qwen4-standard".into();
    state.models[2].local.as_mut().unwrap().receipt = LocalReceipt::Measured;
    chat_model_update(&mut app, &state, None);
    let text = screen(&app, 110);
    assert_rows(&text, &["   Measure capacity", "", " ▸ Done"]);
    assert!(text.contains("Context 65,536 tokens."));
    assert!(!text.contains("Set as default") && !text.contains("Switch this chat"));
    app.set_model_catalog(Some(curated_with(
        CatalogModelState::Installed,
        ModelSwitch::Settings,
    )));
    let text = screen(&app, 110);
    assert!(!text.contains("Measure capacity"));
    assert!(
        flat(&text).contains("restarts the Quip service.") && text.contains(" ▸ Done"),
        "{text}"
    );
}

#[tokio::test]
async fn the_default_picker_can_be_cancelled_without_switching_this_chat() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
        &actions,
    );
    assert!(screen(&app, 110).contains(" ▸ Set as default"));
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(crate::app::settings::managed_source());
    app.send_install_requests(&actions);
    sent(&mut messages);
    assert!(screen(&app, 110).contains(" ▸ Set as default"));
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.settings.is_some());
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.settings.is_none());
    assert_eq!(app.models.state(), Some(&state));
    assert!(messages.try_recv().is_err());
}

#[test]
fn stale_navigation_cannot_select_an_unseen_install_action() {
    for stopping in [false, true] {
        let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
        if stopping {
            choose_stop(&mut app, &actions);
            assert!(screen(&app, 110).contains(" ▸ No"));
        } else {
            assert!(screen(&app, 110).contains(" ▸ Done"));
        }
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Failed)]),
            &actions,
        );
        sent(&mut messages);
        press(
            &mut app,
            if stopping {
                KeyCode::Up
            } else {
                KeyCode::PageUp
            },
            &actions,
        );
        press(&mut app, KeyCode::Enter, &actions);
        assert!(app.models.installs.screen.is_none());
        assert!(messages.try_recv().is_err());
    }
}
