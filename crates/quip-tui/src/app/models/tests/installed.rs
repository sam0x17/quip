//! Managed models come from the daemon. A downloaded file alone is never
//! enough to route the chat or invent a context ceiling.

use super::*;

fn fixture() -> (App, ChatModelState) {
    let mut app = attached();
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.set_model_catalog(Some(curated(CatalogModelState::Installed)));
    (app, state)
}

fn settings(app: &mut App) {
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(crate::app::settings::managed_source());
}

fn read_inventory(app: &mut App, tx: &mpsc::Sender<Action>, rx: &mut mpsc::Receiver<Action>) {
    app.send_install_requests(tx);
    assert!(matches!(rx.try_recv().unwrap(), Action::ModelJobs(_)));
    let session = app.session.as_ref().unwrap().id;
    assert!(matches!(rx.try_recv().unwrap(), Action::ReadChatModels(id) if id == session));
}

#[test]
fn switching_back_to_a_model_with_a_dedicated_window_preserves_only_an_explicit_full_pin() {
    for (requested, expected) in [
        (None, 262_144),
        (Some(32_768), 32_768),
        (Some(524_288), 262_144),
        (Some(FULL_CONTEXT_TOKENS), FULL_CONTEXT_TOKENS),
    ] {
        let (mut app, mut state) = fixture();
        state.display.model = "qwen4-standard".into();
        state.preferences.context_tokens = requested;
        state.context_reason = "not measured on this host".into();
        state.context_limit = 65_536;
        state.display.context_tokens = 65_536;
        chat_model_update(&mut app, &state, None);
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/model", &tx);
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
        choose_model(&mut app, &tx, "qwen4-abliterated");
        assert!(rx.try_recv().is_err());
        let text = panel_text(&app, 120);
        let slider = text.lines().find(|line| line.contains("Context ")).unwrap();
        assert!(!slider.contains("not measured"), "{slider}");
        assert!(
            slider.contains(&format!("●{}", context_window(expected))),
            "{slider}"
        );
        assert_eq!(slider.contains("(pinned)"), expected == FULL_CONTEXT_TOKENS);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert_eq!(
            sent_change(&mut rx),
            ChatModelChange::Model("qwen4-abliterated".into())
        );
    }
}

#[tokio::test]
async fn a_changed_backend_cannot_offer_the_wrong_default_after_a_switch() {
    let (mut app, mut state) = fixture();
    settings(&mut app);
    let (tx, mut rx) = mpsc::channel(8);
    app.command("/model standard", &tx);
    read_inventory(&mut app, &tx, &mut rx);
    app.key(ctrl_s(), &tx);
    let change = sent_change(&mut rx);
    app.settings_source = Some(crate::app::settings::test_source());
    state.display.model = "qwen4-standard".into();
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.settings.is_none() && app.models.modal.is_none());
    assert!(
        app.status.contains("Model: qwen4-standard")
            && app.status.contains("unavailable as a default"),
        "{}",
        app.status
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_served_model_replaces_the_download_and_uses_its_own_measurement_and_effort() {
    let mut app = managed_panel(CatalogModelState::Partial("12.3 GB".into()));
    let (tx, mut rx) = mpsc::channel(8);
    app.command("/model", &tx);
    for _ in 0..2 {
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    }
    assert!(panel_text(&app, 110).contains("enter install"));
    // The service has the new generation before the catalog refreshes.
    let mut state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &[
            "  Installed",
            "  ✓ qwen4-abliterated",
            "→   qwen4-standard",
            "  Claude",
            "    claude-opus-5-5",
            "  Model Name: Qwen4 35B A3B Standard (8-bit).",
        ],
    );
    assert!(text.contains("enter next"), "{text}");
    assert_eq!(text.matches("qwen4-standard").count(), 1);
    assert!(
        !text.contains("Reasoning effort") && !text.contains("Context  "),
        "{text}"
    );
    assert!(text.contains("[oMLX] · default"), "{text}");
    assert!(
        text.contains("not measured · loads on first use (about 20 s)"),
        "{text}"
    );
    assert!(
        !text.contains("Available") && !text.contains("1M"),
        "{text}"
    );
    assert!(text.contains("ctrl+s set as default"), "{text}");
    state.models[2].local.as_mut().unwrap().resident = true;
    state.models[0].local.as_mut().unwrap().resident = false;
    chat_model_update(&mut app, &state, None);
    let text = panel_text(&app, 110);
    let next = text
        .lines()
        .find(|line| line.starts_with("→   qwen4-standard"))
        .unwrap();
    assert!(!next.contains("loads on first use"), "{next}");
    let controls = choose_model(&mut app, &tx, "qwen4-standard");
    assert_in_order(
        &controls,
        &[
            "   off",
            "→ ●low",
            "  Context",
            "  Effective ceiling 65,536 tokens (not measured on this host)",
        ],
    );
    assert!(!controls.contains("1M"), "{controls}");
    assert!(rx.try_recv().is_err());
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Model("qwen4-standard".into())
    );
    assert!(app.settings.is_none() && rx.try_recv().is_err());
}

#[tokio::test]
async fn save_applies_the_chat_batch_then_opens_the_matching_default_without_saving_settings() {
    let (mut app, mut state) = fixture();
    settings(&mut app);
    let (tx, mut rx) = mpsc::channel(8);
    app.command("/model", &tx);
    read_inventory(&mut app, &tx, &mut rx);
    for code in [
        KeyCode::Down,
        KeyCode::Enter,
        KeyCode::Right,
        KeyCode::End,
        KeyCode::Left,
    ] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    assert!(panel_text(&app, 110).contains("/probe to review the engine plan"));
    app.key(key(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
    app.key(ctrl_s(), &tx);
    let change = sent_change(&mut rx);
    assert_eq!(
        change,
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen4-standard".into()),
            ChatModelChange::Thinking(ReasoningLevel::High),
            ChatModelChange::Context(Some(32_768)),
        ])
    );
    chat_model_update(&mut app, &state, None);
    assert!(app.settings.is_none());
    state.display.model = "qwen4-standard".into();
    state.preferences.revision += 1;
    state.preferences.context_tokens = Some(32_768);
    state.display.context_tokens = 32_768;
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.models.modal.is_none() && rx.try_recv().is_err());
    let modal = app.settings.as_mut().expect("settings opened");
    let (rows, _) = modal.rows(110, 40, Default::default(), Default::default());
    assert!(
        rows.iter()
            .any(|row| row.to_string().starts_with(" ▸ Qwen4 35B A3B Standard"))
    );
    assert!(
        rows.iter()
            .any(|row| row.to_string().contains("Uncensored (8-bit) (saved)"))
    );
}

#[tokio::test]
async fn a_rejected_change_or_dismissed_panel_cannot_open_a_default() {
    for dismissed in [false, true] {
        let (mut app, mut state) = fixture();
        settings(&mut app);
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/model standard", &tx);
        read_inventory(&mut app, &tx, &mut rx);
        app.key(ctrl_s(), &tx);
        let change = sent_change(&mut rx);
        if dismissed {
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        }
        state.display.model = "qwen4-standard".into();
        state.preferences.revision += 1;
        app.chat_models_update(
            state.session_id,
            Some(Box::new(state)),
            Some(change),
            (!dismissed).then(|| "changed elsewhere".into()),
        );
        assert!(app.settings.is_none());
        assert_eq!(app.models.modal.is_none(), dismissed);
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn remapping_default_keeps_the_hint_and_binding_together() {
    use crate::keymap::{KeyId, Platform};
    let (mut app, _) = fixture();
    settings(&mut app);
    app.set_keymap(Keymap::new(
        Platform::default(),
        vec![(AppModelsSave, vec![KeyId::parse("f8").unwrap()])],
    ));
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/model", &tx);
    read_inventory(&mut app, &tx, &mut rx);
    assert!(panel_text(&app, 110).contains("f8 set as default"));
    app.key(ctrl_s(), &tx);
    assert!(app.models.modal.is_some() && app.settings.is_none());
    app.key(key(KeyCode::F(8), KeyModifiers::NONE), &tx);
    assert!(app.models.modal.is_none() && app.settings.is_some());
    assert!(rx.try_recv().is_err(), "no change to the current model");
}

#[tokio::test]
async fn a_provider_can_apply_to_this_chat_but_cannot_become_the_managed_default() {
    let (mut app, mut state) = fixture();
    settings(&mut app);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/model", &tx);
    read_inventory(&mut app, &tx, &mut rx);
    for _ in 0..2 {
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    }
    assert!(!panel_text(&app, 110).contains("set as default"));
    app.key(ctrl_s(), &tx);
    let change = sent_change(&mut rx);
    state.display.model = state.models[1].id.clone();
    assert_eq!(change, ChatModelChange::Model(state.display.model.clone()));
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.models.modal.is_none() && app.settings.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_rebound_confirm_key_never_advertises_a_probe() {
    let (mut app, state) = fixture();
    super::super::install::tests::report_target(&mut app, Some(&state.display.model));
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[(TuiSelectConfirm, "p")]));
    app.command("/effort", &tx);
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    let panel = panel_text(&app, 110);
    assert!(
        panel.contains("p apply") && !panel.contains("p re-probe"),
        "{panel}"
    );
    app.key(key(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
    assert!(app.models.modal.is_none() && app.probe.modal.is_none());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn a_rebound_model_save_beats_the_probe_letter_on_the_context_row() {
    let (mut app, _) = fixture();
    settings(&mut app);
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[(AppModelsSave, "")]));
    app.command("/model", &tx);
    read_inventory(&mut app, &tx, &mut rx);
    assert!(!panel_text(&app, 110).contains("set as default"));
    app.key(ctrl_s(), &tx);
    assert!(app.models.modal.is_some() && app.settings.is_none());
    app.set_keymap(Keymap::test_bindings(&[
        (AppModelsSave, "p"),
        (TuiSelectConfirm, "home ctrl+end"),
    ]));
    app.key(key(KeyCode::BackTab, KeyModifiers::NONE), &tx);
    let panel = panel_text(&app, 110);
    assert!(
        panel.contains("p set as default") && !panel.contains("p re-probe"),
        "{panel}"
    );
    for width in [48, 80, 110] {
        let text = panel_text(&app, width);
        let hint = text.lines().last().unwrap();
        assert!(hint.contains("ctrl+end apply · esc back"), "{hint}");
        assert!(!hint.contains("home/ctrl+end apply"), "{hint}");
    }
    app.key(key(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
    assert!(app.settings.is_some() && app.probe.modal.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn long_local_context_notes_cannot_push_effort_or_the_current_model_off_screen() {
    use crate::app::tests::drawn_screen;
    for command in ["/model", "/effort"] {
        let (mut app, mut state) = fixture();
        state.context_reason = "measured at 765,952 tokens on this host with one instance".into();
        state.context_hint = "The engine is using a measured context limit. To try a different limit, run /probe or choose a different memory mode in /settings.".into();
        state.providers[0].state = ProviderState::Unavailable;
        state.providers[0].guidance =
            "Sign in to this provider and run the connection check again.".into();
        chat_model_update(&mut app, &state, None);
        app.models.memory = Some(quip_types::MemoryMode::Resident);
        let (tx, mut rx) = mpsc::channel(4);
        app.command(command, &tx);
        if command == "/model" {
            for (width, height) in [(48, 17), (80, 24), (120, 40), (32, 14)] {
                let screen = drawn_screen(&mut app, width, height);
                assert!(screen.contains("→ ✓ qwen4-abliterated"), "{screen}");
                assert!(
                    !screen.contains("●high") && !screen.contains("Context  "),
                    "{screen}"
                );
            }
            choose_model(&mut app, &tx, "qwen4-abliterated");
        }
        for (width, height) in [(48, 17), (80, 24), (120, 40), (32, 14)] {
            let screen = drawn_screen(&mut app, width, height);
            for expected in [
                "Reasoning effort",
                "  Model  qwen4-abliterated",
                "→ ●high",
                "Context  ",
            ] {
                assert!(
                    screen.contains(expected),
                    "missing {expected} at {width}x{height} in {command}\n{screen}"
                );
            }
        }
        app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
        let screen = drawn_screen(&mut app, 48, 17);
        assert!(screen.contains("→ ●low"), "{screen}");
        assert!(rx.try_recv().is_err());
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert_eq!(
            sent_change(&mut rx),
            ChatModelChange::Thinking(ReasoningLevel::Low)
        );
    }
}

#[test]
fn model_hint_follows_confirmation_and_tab_reaches_effort_only_without_a_scope() {
    use crate::app::tests::drawn_screen;
    let (mut app, mut state) = fixture();
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/model", &tx);
    assert!(panel_text(&app, 110).contains("enter next"));
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectConfirm, "f8"),
        (TuiSelectCancel, "tab"),
    ]));
    let text = panel_text(&app, 110);
    assert!(
        text.contains("f8 next") && text.contains("tab cancel"),
        "{text}"
    );
    assert!(!text.contains("enter next"), "{text}");
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(app.models.modal.is_none());

    app.set_keymap(Keymap::test_bindings(&[]));
    state.preferences.scoped_models = vec![state.display.model.clone()];
    chat_model_update(&mut app, &state, None);
    app.command("/model", &tx);
    assert!(panel_text(&app, 110).contains("tab to show all"));
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(panel_text(&app, 110).contains("tab for scoped models"));
    state.preferences.scoped_models.clear();
    chat_model_update(&mut app, &state, None);
    assert!(panel_text(&app, 110).contains("enter next"));
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &tx);
    let screen = drawn_screen(&mut app, 28, 14);
    assert!(
        screen.contains("  Model  qwen4-abliterated") && screen.contains("→ ●xhigh"),
        "{screen}"
    );
    assert!(rx.try_recv().is_err());
}
