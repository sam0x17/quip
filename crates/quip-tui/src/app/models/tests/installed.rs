//! Managed models come from the daemon. A downloaded file alone is never
//! enough to route the chat or invent a context ceiling.

use super::*;
use quip_types::RequestPlan;

fn fixture() -> (App, ChatModelState) {
    let mut app = attached();
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.set_model_catalog(Some(curated(CatalogModelState::Installed)));
    (app, state)
}

fn sizing_fixture() -> (App, ChatModelState) {
    let (mut app, mut state) = fixture();
    let local = state.models[0].local.as_mut().unwrap();
    local.child_windows = Some(quip_types::ChildWindows {
        minimum: 32_768,
        automatic: Some(65_536),
        maximum: 131_072,
    });
    local.request_plan = Some(RequestPlan::Fixed {
        requests: 4,
        tokens: 524_288,
    });
    chat_model_update(&mut app, &state, None);
    (app, state)
}

fn pinned_sizing_fixture() -> (App, ChatModelState) {
    let (mut app, mut state) = sizing_fixture();
    state.preferences.context_tokens = Some(FULL_CONTEXT_TOKENS);
    state.display.context_tokens = FULL_CONTEXT_TOKENS;
    chat_model_update(&mut app, &state, None);
    (app, state)
}

#[test]
fn a_dedicated_chat_window_never_sets_the_agent_preview() {
    let (mut app, mut state) = pinned_sizing_fixture();
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/effort", &tx);
    let text = panel_text(&app, 120);
    assert!(
        text.contains("Chat window   Auto 256K · up to 1M"),
        "{text}"
    );
    assert!(
        text.contains("Agent window  Auto 64K · up to 128K"),
        "{text}"
    );
    assert!(text.contains("/agents for capacity"), "{text}");
    assert!(text.contains("(pinned)"), "{text}");
    assert!(!text.contains("Engine plan"), "{text}");

    app.models.probing = true;
    let pending = panel_text(&app, 120);
    assert!(pending.contains("probing…"), "{pending}");
    assert!(!pending.contains("Agent window"), "{pending}");
    app.models.probing = false;
    let child = state.models[0]
        .local
        .as_mut()
        .unwrap()
        .child_windows
        .as_mut()
        .unwrap();
    child.automatic = None;
    chat_model_update(&mut app, &state, None);
    let text = panel_text(&app, 120);
    assert!(
        text.contains("Agent window  32K to 128K · Auto too small"),
        "{text}"
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn remote_sizing_uses_the_highlighted_model_and_preserves_the_pin_warning() {
    use crate::app::tests::drawn_screen;
    let (mut app, mut state) = pinned_sizing_fixture();
    let mut paths =
        quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap();
    paths.remote = true;
    app.paths = Some(paths);
    let next = state
        .models
        .iter_mut()
        .find(|m| m.id == "qwen4-standard")
        .unwrap();
    let local = next.local.as_mut().unwrap();
    local.child_windows = Some(quip_types::ChildWindows {
        minimum: 16_384,
        automatic: Some(32_768),
        maximum: 65_536,
    });
    local.request_plan = Some(RequestPlan::Fixed {
        requests: 2,
        tokens: 65_536,
    });
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/model", &tx);
    read_inventory(&mut app, &tx, &mut rx);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    choose_model(&mut app, &tx, "qwen4-standard");
    for (width, height) in [(120, 40), (80, 24)] {
        let text = drawn_screen(&mut app, width, height);
        assert!(text.contains("Chat window   Auto 64K"), "{text}");
        assert!(
            text.contains("Agent window  Auto 32K · up to 64K"),
            "{text}"
        );
        assert!(
            text.contains("Engine plan   Up to 2 requests at once · 64K fixed per request"),
            "{text}"
        );
        assert!(text.contains("replaces the 1M pin"), "{text}");
    }
    for (width, height) in [(48, 17), (32, 14)] {
        let text = drawn_screen(&mut app, width, height);
        assert!(!text.contains("Agent window"), "{text}");
        assert!(!text.contains("Chat window"), "{text}");
        assert!(!text.contains("Engine plan"), "{text}");
        assert!(
            text.contains("1M →") || text.contains("replaces the 1M pin"),
            "{text}"
        );
        assert!(text.contains("64K"), "{text}");
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn effort_shows_the_shared_plan_only_after_both_windows_fit() {
    use crate::app::tests::drawn_screen;
    let (mut app, mut state) = sizing_fixture();
    state.models[0].provider = "llama.cpp".into();
    state.models[0].local.as_mut().unwrap().request_plan = Some(RequestPlan::Shared {
        requests: 4,
        tokens: 524_288,
    });
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/effort", &tx);
    let text = drawn_screen(&mut app, 80, 24);
    assert!(
        text.contains("Engine plan   Up to 4 requests at once · 512K shared"),
        "{text}"
    );
    for (width, height) in [(80, 20), (48, 40)] {
        let text = drawn_screen(&mut app, width, height);
        assert!(text.contains("Chat window   Auto 256K"), "{text}");
        assert!(text.contains("Agent window  Auto 64K"), "{text}");
        assert!(text.contains("enter apply"), "{text}");
        assert!(!text.contains("Engine plan"), "{text}");
    }
    app.models.probing = true;
    assert!(!panel_text(&app, 120).contains("Engine plan"));
    app.models.probing = false;
    state.models[0].local.as_mut().unwrap().request_plan = Some(RequestPlan::Copies {
        requests: 2,
        tokens: 131_072,
    });
    chat_model_update(&mut app, &state, None);
    let copies = panel_text(&app, 120);
    assert!(
        copies.contains("Engine plan   Up to 2 requests at once · 128K per copy"),
        "{copies}"
    );
    for _ in 0..2 {
        app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    }
    let draft = panel_text(&app, 120);
    assert!(draft.contains("(pinned)"), "{draft}");
    assert!(!draft.contains("Engine plan"), "{draft}");
    assert!(rx.try_recv().is_err());
}

#[test]
fn missing_or_invalid_plans_leave_both_windows_intact() {
    let (mut app, mut state) = sizing_fixture();
    let local = state.models[0].local.as_mut().unwrap();
    local.pool = Some(quip_types::PoolStatus {
        max_requests: Some(1),
        ..Default::default()
    });
    local.request_plan = Some(RequestPlan::Limit { requests: 1 });
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/effort", &tx);
    let text = panel_text(&app, 120);
    let plan = text.lines().find(|line| line.contains("Engine plan"));
    assert_eq!(plan, Some("  Engine plan   1 request at a time"), "{text}");
    for plan in [
        None,
        Some(RequestPlan::Limit { requests: 0 }),
        Some(RequestPlan::Limit { requests: 2 }),
        Some(RequestPlan::Fixed {
            requests: 1,
            tokens: 0,
        }),
    ] {
        state.models[0].local.as_mut().unwrap().request_plan = plan;
        chat_model_update(&mut app, &state, None);
        let text = panel_text(&app, 120);
        assert!(text.contains("Chat window   Auto 256K"), "{text}");
        assert!(text.contains("Agent window  Auto 64K"), "{text}");
        assert!(!text.contains("Engine plan"), "{text}");
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn refreshing_child_sizes_preserves_a_pending_chat_window() {
    let (mut app, mut state) = pinned_sizing_fixture();
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/effort", &tx);
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
    state.models[0].local.as_mut().unwrap().child_windows = Some(quip_types::ChildWindows {
        minimum: 65_536,
        automatic: Some(65_536),
        maximum: 105_123,
    });
    chat_model_update(&mut app, &state, None);
    let panel = panel_text(&app, 120);
    assert!(
        panel.contains("Agent window  Auto 64K · up to 105123"),
        "{panel}"
    );
    assert!(panel.contains("●512K"), "{panel}");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Context(Some(524_288))
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn stale_and_older_managed_rows_do_not_guess_a_child_window() {
    let (mut app, valid) = sizing_fixture();
    let (tx, _rx) = mpsc::channel(4);
    app.command("/effort", &tx);
    for change in 0..6 {
        let mut state = valid.clone();
        let row = &mut state.models[0];
        let local = row.local.as_mut().unwrap();
        match change {
            0 => local.child_windows = None,
            1 => local.child_windows.as_mut().unwrap().minimum = 0,
            2 => local.child_windows.as_mut().unwrap().automatic = Some(16_384),
            3 => row.context = None,
            4 => state.context_limit = 262_144,
            _ => row.local = None,
        }
        chat_model_update(&mut app, &state, None);
        let text = panel_text(&app, 120);
        assert!(!text.contains("Agent window"), "{change} {text}");
        assert!(!text.contains("Engine plan"), "{change} {text}");
        assert!(text.contains("Context"), "{change} {text}");
    }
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
fn switching_back_previews_offered_windows_above_auto_and_keeps_full_explicit() {
    for (requested, expected) in [
        (None, 262_144),
        (Some(32_768), 32_768),
        (Some(524_288), 524_288),
        (Some(657_152), 657_152),
        (Some(360_000), 360_000),
        (Some(786_432), 657_152),
        (Some(FULL_CONTEXT_TOKENS), FULL_CONTEXT_TOKENS),
    ] {
        let (mut app, mut state) = fixture();
        state.display.model = "qwen4-standard".into();
        state.models[0].context.as_mut().unwrap().choices =
            vec![32_768, 262_144, 524_288, 657_152, FULL_CONTEXT_TOKENS];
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
            text.contains("Effective ceiling 1,048,576 tokens"),
            "{text}"
        );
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

fn refresh_context(app: &mut App, state: &mut ChatModelState, maximum: u64) {
    state.context_limit = maximum;
    state.context_choices = vec![131_072, 262_144, 524_288, maximum];
    state.models[0].context_tokens = maximum;
    state.models[0].context.as_mut().unwrap().choices = state.context_choices.clone();
    chat_model_update(app, state, None);
}

#[test]
fn refreshed_context_drafts_show_the_choice_enter_saves() {
    for (initial, maximum, expected) in [
        (657_152, 722_688, 524_288),
        (657_152, 589_824, 589_824),
        (FULL_CONTEXT_TOKENS, 722_688, 722_688),
    ] {
        let (mut app, mut state) = fixture();
        refresh_context(&mut app, &mut state, initial);
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/effort", &tx);
        // Focus the slider, then select the current maximum.
        app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
        app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
        refresh_context(&mut app, &mut state, maximum);
        let text = panel_text(&app, 120);
        assert!(
            text.contains(&format!("●{}", context_window(expected))),
            "{text}"
        );
        assert_eq!(text.contains("(pinned)"), expected == FULL_CONTEXT_TOKENS);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert_eq!(
            sent_change(&mut rx),
            ChatModelChange::Context(Some(expected))
        );
    }
}

fn smaller_target() -> App {
    let (mut app, mut state) = fixture();
    state.display.model = "qwen4-standard".into();
    state.preferences.context_tokens = Some(FULL_CONTEXT_TOKENS);
    state.display.context_tokens = FULL_CONTEXT_TOKENS;
    let target = state.models[0].context.as_mut().unwrap();
    target.default = 262_144;
    target.choices = vec![131_072, 262_144, 524_288, 657_152];
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/model", &tx);
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err());
    app
}

#[test]
fn switching_to_a_smaller_model_saves_its_displayed_ceiling_with_the_switch() {
    let mut app = smaller_target();
    let (tx, mut rx) = mpsc::channel(4);
    choose_model(&mut app, &tx, "qwen4-abliterated");
    assert!(panel_text(&app, 120).contains("●657152"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen4-abliterated".into()),
            ChatModelChange::Context(Some(657_152)),
        ])
    );
}

#[test]
fn short_model_panels_show_the_pin_and_its_replacement_before_apply() {
    use crate::app::tests::drawn_screen;

    for width in [24, 80] {
        let mut app = smaller_target();
        let (tx, mut rx) = mpsc::channel(4);
        choose_model(&mut app, &tx, "qwen4-abliterated");
        let mut state = app.models.state().unwrap().clone();
        state.turn_preferences = Some(hint_defaults(Some(false)));
        chat_model_update(&mut app, &state, None);
        let screen = drawn_screen(&mut app, width, 12);
        assert!(screen.contains("Context  1M → ●657152"), "{screen}");
        assert!(screen.contains("default (Off)"), "{screen}");

        app.models.probing = true;
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err());
        let screen = drawn_screen(&mut app, width, 12);
        assert!(screen.contains("→ Context  1M → probing…"), "{screen}");
        assert!(!screen.contains("●657152"), "{screen}");

        app.models.probing = false;
        app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
        let screen = drawn_screen(&mut app, width, 12);
        assert!(screen.contains("→ Context  1M → ●512K"), "{screen}");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert_eq!(
            sent_change(&mut rx),
            ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Context(Some(524_288)),
            ])
        );
    }
}

#[test]
fn a_smaller_window_is_confirmed_only_after_the_probe_shows_the_ceiling() {
    let mut app = smaller_target();
    let (tx, mut rx) = mpsc::channel(4);
    choose_model(&mut app, &tx, "qwen4-abliterated");
    app.models.probing = true;
    for confirm in [key(KeyCode::Enter, KeyModifiers::NONE), ctrl_s()] {
        app.key(confirm, &tx);
        assert!(rx.try_recv().is_err());
        let text = panel_text(&app, 120);
        assert!(text.contains("Wait for the hardware probe"), "{text}");
        assert!(!text.contains("size shown above"), "{text}");
    }
    app.models.probing = false;
    let mut state = app.models.state().unwrap().clone();
    *state.models[0]
        .context
        .as_mut()
        .unwrap()
        .choices
        .last_mut()
        .unwrap() = 589_824;
    chat_model_update(&mut app, &state, None);
    assert!(panel_text(&app, 120).contains("●576K"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen4-abliterated".into()),
            ChatModelChange::Context(Some(589_824)),
        ])
    );
}

#[test]
fn saving_from_the_model_list_shows_a_replacement_window_before_applying_it() {
    let mut app = smaller_target();
    let (tx, mut rx) = mpsc::channel(4);
    app.key(ctrl_s(), &tx);
    assert!(rx.try_recv().is_err());
    let text = panel_text(&app, 120);
    assert!(
        text.contains("●657152") && text.contains("size shown above"),
        "{text}"
    );
    app.key(ctrl_s(), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen4-abliterated".into()),
            ChatModelChange::Context(Some(657_152)),
        ])
    );
}

#[test]
fn refreshing_an_untouched_context_keeps_the_saved_value_between_ticks() {
    let (mut app, mut state) = fixture();
    state.preferences.context_tokens = Some(657_152);
    state.display.context_tokens = 657_152;
    refresh_context(&mut app, &mut state, 657_152);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/effort", &tx);
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    refresh_context(&mut app, &mut state, 722_688);
    let text = panel_text(&app, 120);
    assert!(text.contains("●657152"), "{text}");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_held_automatic_window_accepts_only_explicit_context_edits_in_the_picker() {
    use KeyCode::{End, Enter, Esc, Home, Left, Right, Up};
    for (held, keys, expected) in [
        (
            true,
            vec![End, Home, Enter],
            Some(ChatModelChange::Context(None)),
        ),
        (
            true,
            vec![End, Left, Right, Enter],
            Some(ChatModelChange::Context(None)),
        ),
        (true, vec![End, Enter], None),
        (true, vec![End, Home, Esc, Esc], None),
        (
            true,
            vec![Up, Enter],
            Some(ChatModelChange::Thinking(ReasoningLevel::Low)),
        ),
        (false, vec![End, Home, Enter], None),
    ] {
        let (mut app, mut state) = fixture();
        state.context_limit = 262_144;
        state.context_choices = vec![131_072, 262_144];
        state.models[0].context_tokens = state.context_limit;
        state.models[0].context.as_mut().unwrap().choices = state.context_choices.clone();
        chat_model_update(&mut app, &state, None);
        if held {
            let mut run = running(&app);
            run.state = quip_types::RunState::Blocked;
            run.reason = Some(
                quip_types::ContextReduction {
                    model: state.display.model.clone(),
                    requested: 524_288,
                    suggested: 262_144,
                    revision: state.preferences.revision,
                }
                .reason(),
            );
            app.update(Update::Run(Some(run)));
        }
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/model", &tx);
        choose_model(&mut app, &tx, "qwen4-abliterated");
        for code in keys {
            app.key(key(code, KeyModifiers::NONE), &tx);
        }
        if let Some(expected) = expected {
            assert_eq!(sent_change(&mut rx), expected);
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn context_above_auto_selects_the_exact_fit_and_restores_auto() {
    let (mut app, mut state) = fixture();
    refresh_context(&mut app, &mut state, 657_152);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/model", &tx);
    choose_model(&mut app, &tx, "qwen4-abliterated");
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    let text = panel_text(&app, 120);
    assert!(
        text.contains("●256K (auto) ─ 512K ─ 657152 (max)"),
        "{text}"
    );
    assert!(text.contains("End selects the largest"), "{text}");
    assert!(text.contains("Effective ceiling 657,152 tokens"), "{text}");
    for (code, tick) in [
        (KeyCode::Right, "●512K"),
        (KeyCode::Right, "●657152 (max)"),
        (KeyCode::Home, "●256K (auto)"),
        (KeyCode::End, "●657152 (max)"),
    ] {
        app.key(key(code, KeyModifiers::NONE), &tx);
        let text = panel_text(&app, 80);
        assert!(text.contains(tick), "{text}");
    }
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let change = sent_change(&mut rx);
    assert_eq!(change, ChatModelChange::Context(Some(657_152)));
    state.preferences.context_tokens = Some(657_152);
    state.display.context_tokens = 657_152;
    state.preferences.revision += 1;
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Context ceiling: 657152");
    assert!(footer(&mut app).contains("• 657.2k"));

    app.command("/effort", &tx);
    for code in [KeyCode::End, KeyCode::Home, KeyCode::Enter] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    let Action::SetChatModels(reset) = rx.try_recv().unwrap() else {
        panic!("expected a context reset");
    };
    assert_eq!(reset.change, ChatModelChange::Context(None));
    state.preferences.context_tokens = None;
    state.display.context_tokens = 262_144;
    state.preferences.revision += 1;
    chat_model_update(&mut app, &state, Some(reset.change));
    assert_eq!(app.status, "Context ceiling: auto (256K)");
    assert!(footer(&mut app).contains("• 256K"));
    app.transcript.show_session_stats(
        app.session.as_ref().unwrap(),
        "/session",
        Default::default(),
        Some(&state),
    );
    assert!(app.transcript.rows(100).iter().any(|line| {
        line.to_string()
            .contains("Chat ceiling: 262,144 tokens (automatic)")
    }));
}

#[test]
fn a_model_switch_can_apply_an_intermediate_window_below_a_dedicated_one() {
    let (mut app, mut state) = fixture();
    state.display.model = "qwen4-standard".into();
    state.display.context_tokens = 65_536;
    state.context_limit = 65_536;
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/model", &tx);
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
    choose_model(&mut app, &tx, "qwen4-abliterated");
    for code in [KeyCode::End, KeyCode::Right, KeyCode::Enter] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen4-abliterated".into()),
            ChatModelChange::Context(Some(524_288)),
        ])
    );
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
            "  ✓ Qwen4 35B A3B Uncensored (8-bit)",
            "→   Qwen4 35B A3B Standard (8-bit)",
            "  Claude",
            "    claude-opus-5-5",
            "  Text and images · qwen4-standard",
        ],
    );
    assert!(text.contains("enter next"), "{text}");
    let standard_rows = text.lines().filter(|row| {
        row.trim_start_matches([' ', '→', '✓'])
            .starts_with("Qwen4 35B A3B Standard (8-bit)")
    });
    assert_eq!(standard_rows.count(), 1, "{text}");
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
    assert!(text.contains("ctrl+s apply + edit default"), "{text}");
    state.models[2].local.as_mut().unwrap().resident = true;
    state.models[0].local.as_mut().unwrap().resident = false;
    chat_model_update(&mut app, &state, None);
    let text = panel_text(&app, 110);
    let next = text
        .lines()
        .find(|line| line.starts_with("→   Qwen4 35B A3B Standard (8-bit)"))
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

#[test]
fn cascade_and_qwen_keep_their_own_names_and_effort_choices_when_switching() {
    const ID: &str = "nemotron-cascade-3";
    const NAME: &str = "NVIDIA Nemotron Labs Cascade 3 30B A3B (oQ8e)";
    let (mut app, mut state) = fixture();
    state.models.push(ChatModel {
        id: ID.into(),
        name: NAME.into(),
        images: false,
        thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::High],
        ..state.models[2].clone()
    });
    state.display.thinking = "xhigh".into();
    state.preferences.thinking = Some(ReasoningLevel::Xhigh);
    state
        .switch_thinking
        .insert(ID.into(), ReasoningLevel::High);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(4);
    let press = |app: &mut App, code| app.key(key(code, KeyModifiers::NONE), &tx);

    app.command("/model", &tx);
    assert!(panel_text(&app, 110).contains("→ ✓ Qwen4 35B A3B Uncensored (8-bit)"));
    app.paste_model_search(ID);
    let list = panel_text(&app, 110);
    assert!(list.contains(&format!("→   {NAME}")), "{list}");
    assert!(list.contains("Text only · nemotron-cascade-3"), "{list}");
    let compact = panel_text(&app, 80);
    let row = compact.lines().find(|row| row.starts_with("→   ")).unwrap();
    assert!(
        row.ends_with("on demand") && row.chars().count() <= 80,
        "{row}"
    );
    assert!(panel_text(&app, 32).contains("→   nemotron-cascade-3"));
    let levels = choose_model(&mut app, &tx, NAME);
    assert!(panel_text(&app, 32).contains("  Model  nemotron-cascade-3"));
    assert_in_order(&levels, &["   off", "→ ●high"]);
    assert!(
        !levels.contains("   low") && !levels.contains("xhigh"),
        "{levels}"
    );
    press(&mut app, KeyCode::Up);
    assert!(panel_text(&app, 110).contains("→ ●off"));
    press(&mut app, KeyCode::Esc);
    assert_eq!(panel_text(&app, 110), list);
    // Cancelling effort selection returns focus to the unfinished search.
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(
        app.models.modal.as_ref().unwrap().search.text(),
        format!("{ID}x")
    );
    press(&mut app, KeyCode::Esc);
    assert!(rx.try_recv().is_err());

    // A new selection by display name must not inherit the cancelled edit.
    app.command("/model NVIDIA 30B", &tx);
    assert!(choose_model(&mut app, &tx, NAME).contains("→ ●high"));
    press(&mut app, KeyCode::Enter);
    let change = sent_change(&mut rx);
    assert_eq!(change, ChatModelChange::Model(ID.into()));
    state.preferences.revision += 1;
    state.preferences.model = Some(ID.into());
    state.display.model = ID.into();
    state.display.thinking = "high".into();
    state
        .switch_thinking
        .insert("qwen4-abliterated".into(), ReasoningLevel::Xhigh);
    chat_model_update(&mut app, &state, Some(change));

    app.command("/model", &tx);
    assert!(panel_text(&app, 110).contains(&format!("→ ✓ {NAME}")));
    app.paste_model_search("qwen4-abliterated");
    let levels = choose_model(&mut app, &tx, "qwen4-abliterated");
    assert_in_order(&levels, &["   off", "   low", "   high", "→ ●xhigh"]);
    press(&mut app, KeyCode::Enter);
    let update = next_update(&mut rx);
    assert_eq!(update.expected_revision, state.preferences.revision);
    assert_eq!(
        update.change,
        ChatModelChange::Model("qwen4-abliterated".into())
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn side_agent_draft_survives_the_gpu_tab() {
    let (mut app, mut state) = fixture();
    state.turn_preferences = Some(hint_defaults(Some(false)));
    chat_model_update(&mut app, &state, None);
    // A remote allocation screen without an editor is read-only.
    let mut paths =
        quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap();
    paths.remote = true;
    app.paths = Some(paths);
    app.probe.status = Some(quip_types::CapacityStatus {
        backend: quip_types::EngineBackend::LlamaCpp,
        probe_model: None,
        current: None,
        run: None,
        work: None,
        other_health: Default::default(),
        health: None,
        auto_probe: Default::default(),
    });
    let (tx, mut rx) = mpsc::channel(8);
    app.command("/effort", &tx);
    for code in [KeyCode::End, KeyCode::Down, KeyCode::Right] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(app.allocation_open() && rx.try_recv().is_err());
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(!app.allocation_open());
    assert!(panel_text(&app, 110).contains("Use default (Off) ─ ●On ─ Off"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::EncourageSideAgents(Some(true))
    );
}

#[tokio::test]
async fn side_agent_override_saves_before_ctrl_s_opens_the_default_picker() {
    let (mut app, mut state) = fixture();
    state.turn_preferences = Some(hint_defaults(Some(false)));
    chat_model_update(&mut app, &state, None);
    settings(&mut app);
    let (tx, mut rx) = mpsc::channel(8);
    app.command("/model", &tx);
    read_inventory(&mut app, &tx, &mut rx);
    for code in [KeyCode::Enter, KeyCode::End, KeyCode::Down, KeyCode::Right] {
        app.key(key(code, KeyModifiers::NONE), &tx);
    }
    app.key(ctrl_s(), &tx);
    let change = sent_change(&mut rx);
    assert_eq!(change, ChatModelChange::EncourageSideAgents(Some(true)));
    assert!(app.settings.is_none());
    state.preferences.encourage_side_agents = Some(true);
    state.preferences.revision += 1;
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.settings.is_some() && app.models.modal.is_none());
    assert!(rx.try_recv().is_err());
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
    assert!(panel_text(&app, 110).contains("f8 apply + edit default"));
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
    assert!(!panel_text(&app, 110).contains("apply + edit default"));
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
    assert!(!panel_text(&app, 110).contains("apply + edit default"));
    app.key(ctrl_s(), &tx);
    assert!(app.models.modal.is_some() && app.settings.is_none());
    app.set_keymap(Keymap::test_bindings(&[
        (AppModelsSave, "p"),
        (TuiSelectConfirm, "home ctrl+end"),
    ]));
    app.key(key(KeyCode::BackTab, KeyModifiers::NONE), &tx);
    let panel = panel_text(&app, 110);
    assert!(
        panel.contains("p apply + edit default") && !panel.contains("p re-probe"),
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
                assert!(
                    screen.contains(if width < 36 {
                        "→ ✓ qwen4-abliterated"
                    } else {
                        "→ ✓ Qwen4 35B A3B Uncensored (8-bit)"
                    }),
                    "{screen}"
                );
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
                if width < 41 {
                    "  Model  qwen4-abliterated"
                } else {
                    "  Model  Qwen4 35B A3B Uncensored (8-bit)"
                },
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

#[tokio::test]
async fn context_shortcuts_respect_cancel_before_save_and_slider_keys() {
    let (mut app, _) = fixture();
    settings(&mut app);
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[
        (AppModelsSave, "p"),
        (TuiSelectCancel, "home"),
    ]));
    app.command("/model", &tx);
    read_inventory(&mut app, &tx, &mut rx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    for width in [110, 48, 80, 100, 120] {
        let text = panel_text(&app, width);
        let hint = text.lines().last().unwrap();
        assert!(hint.contains("enter apply · home back"), "{hint}");
        assert!(!text.contains("Home"), "{text}");
        if width >= 80 {
            assert!(hint.contains("p apply + edit default"), "{hint}");
        }
    }
    app.key(key(KeyCode::Home, KeyModifiers::NONE), &tx);
    assert!(!panel_text(&app, 120).contains("Reasoning effort"));
    assert!(app.models.modal.is_some() && rx.try_recv().is_err());
}

#[test]
fn context_shortcuts_hide_cancelled_arrows_and_end() {
    let (mut app, _) = fixture();
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[(TuiSelectCancel, "left end")]));
    app.command("/effort", &tx);
    assert!(!panel_text(&app, 120).contains("End context"));
    app.key(key(KeyCode::BackTab, KeyModifiers::NONE), &tx);
    let text = panel_text(&app, 120);
    let hint = text.lines().last().unwrap();
    assert!(hint.contains("left/end cancel"), "{hint}");
    assert!(hint.contains("→ ceiling · Home automatic"), "{hint}");
    assert!(!text.contains('←') && !text.contains("End pins"), "{text}");
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    assert!(app.models.modal.is_none() && rx.try_recv().is_err());
}

#[test]
fn context_shortcuts_filter_claimed_keys_on_an_external_model() {
    let mut app = attached();
    let mut state = claude_state(&app);
    on_claude(&mut state);
    chat_model_update(&mut app, &state, None);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectUp, "right up"),
        (TuiSelectConfirm, "end ctrl+end"),
        (TuiSelectCancel, "end home"),
    ]));
    let (tx, _) = mpsc::channel(4);
    app.command("/effort", &tx);
    app.key(key(KeyCode::BackTab, KeyModifiers::NONE), &tx);
    let text = panel_text(&app, 120);
    let hint = text.lines().last().unwrap();
    assert!(hint.contains("end/ctrl+end apply · home cancel"), "{hint}");
    assert!(hint.contains("←/→ ceiling · up levels"), "{hint}");
    assert!(!text.contains("Home"), "{text}");
}

#[test]
fn context_shortcuts_do_not_claim_the_gpu_tab_binding() {
    let (mut app, _) = fixture();
    settings(&mut app);
    app.gpu_settings = true;
    app.set_keymap(Keymap::test_bindings(&[
        (KeyAction::TuiInputTab, "p home"),
        (AppModelsSave, "p"),
    ]));
    let (tx, _) = mpsc::channel(4);
    app.command("/effort", &tx);
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    let text = panel_text(&app, 120);
    assert!(text.contains("p/home to switch"), "{text}");
    assert!(
        !text.contains("Home") && !text.contains("p apply + edit default"),
        "{text}"
    );
}

#[test]
fn context_shortcuts_show_end_focus_before_custom_effort_navigation() {
    let (mut app, _) = fixture();
    app.set_keymap(Keymap::test_bindings(&[(TuiSelectDown, "end down")]));
    let (tx, _) = mpsc::channel(4);
    app.command("/effort", &tx);
    let text = panel_text(&app, 120);
    let hint = text.lines().last().unwrap();
    assert!(
        hint.contains("↑↓ choose") && hint.contains("End context"),
        "{hint}"
    );
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    assert!(panel_text(&app, 120).contains("→ Context"));
}

#[test]
fn context_shortcuts_hide_gpu_tab_binding_claimed_by_selector() {
    let (mut app, _) = fixture();
    settings(&mut app);
    app.gpu_settings = true;
    app.set_keymap(Keymap::test_bindings(&[
        (KeyAction::TuiInputTab, "p home"),
        (TuiSelectCancel, "home"),
    ]));
    let (tx, _) = mpsc::channel(4);
    app.command("/effort", &tx);
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    let text = panel_text(&app, 120);
    assert!(
        text.contains("p to switch") && text.contains("home cancel"),
        "{text}"
    );
    app.key(key(KeyCode::Home, KeyModifiers::NONE), &tx);
    assert!(app.models.modal.is_none());
}

#[test]
fn context_shortcuts_offer_ctrl_c_when_escape_confirms() {
    let (mut app, _) = fixture();
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[(TuiSelectConfirm, "ctrl+[")]));
    app.command("/effort", &tx);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
    let text = panel_text(&app, 120);
    assert!(text.contains("ctrl+[ apply · ctrl+c cancel"), "{text}");
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Thinking(ReasoningLevel::Low)
    );
}

#[test]
fn context_shortcuts_hide_gpu_tab_when_ctrl_i_moves_the_selection() {
    let (mut app, _) = fixture();
    settings(&mut app);
    app.gpu_settings = true;
    let (tx, _) = mpsc::channel(4);
    app.command("/effort", &tx);
    let text = panel_text(&app, 120);
    assert!(text.contains("tab to switch"), "{text}");
    assert!(text.contains("enter apply · esc cancel"), "{text}");

    app.set_keymap(Keymap::test_bindings(&[(TuiSelectUp, "ctrl+i")]));
    let text = panel_text(&app, 120);
    assert!(!text.contains("to switch"), "{text}");
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(panel_text(&app, 120).contains("→ ●low"));
}

#[test]
fn context_shortcuts_keep_distinct_keys_even_when_they_share_an_alias() {
    for (up, confirm, expected) in [
        ("ctrl+m", "enter f8", "f8"),
        ("ctrl+j", "enter f8", "enter/f8"),
        ("ctrl+-", "ctrl+_ ctrl+7", "ctrl+_"),
        ("!", "shift+! f8", "f8"),
        ("shift+!", "! f8", "!/f8"),
    ] {
        let keys = Keymap::test_bindings(&[(TuiSelectUp, up), (TuiSelectConfirm, confirm)]);
        assert_eq!(
            effort::selection_hint(&keys, TuiSelectConfirm, |_| true),
            expected,
            "{up} before {confirm}"
        );
    }
}

#[test]
fn context_shortcuts_respect_global_keys_before_the_selector() {
    let keys = Keymap::test_bindings(&[
        (KeyAction::AppSuspend, "home f7"),
        (TuiSelectCancel, "ctrl+shift+d f7 f8"),
    ]);
    assert_eq!(
        effort::selection_hint(&keys, TuiSelectCancel, |_| true),
        "f8"
    );
    let (mut app, _) = fixture();
    let (tx, _) = mpsc::channel(4);
    app.set_keymap(keys);
    app.command("/effort", &tx);
    app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
    let text = panel_text(&app, 120);
    assert!(!text.contains("Home"), "{text}");
    assert!(text.contains("f8 cancel"), "{text}");
    app.key(key(KeyCode::F(8), KeyModifiers::NONE), &tx);
    assert!(app.models.modal.is_none());
}

#[test]
fn model_list_shortcuts_show_only_available_keys_through_both_steps() {
    let (mut app, _) = fixture();
    let (tx, _rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[
        (KeyAction::AppSuspend, "f7"),
        (TuiSelectConfirm, "ctrl+shift+d f6"),
        (TuiSelectCancel, "f7 f6 f8"),
    ]));
    app.command("/model", &tx);
    let list = panel_text(&app, 120);
    assert!(list.contains("f6 next"), "{list}");
    assert!(list.contains("f8 cancel"), "{list}");
    for unavailable in ["f7", "f6/", "shift+d"] {
        assert!(!list.contains(unavailable), "{list}");
    }
    app.key(key(KeyCode::F(6), KeyModifiers::NONE), &tx);
    let effort = panel_text(&app, 120);
    assert!(effort.contains("f6 apply · f8 back"), "{effort}");
    app.key(key(KeyCode::F(8), KeyModifiers::NONE), &tx);
    assert_eq!(list, panel_text(&app, 120));
    app.key(key(KeyCode::F(8), KeyModifiers::NONE), &tx);
    assert!(app.models.modal.is_none());
}

#[test]
fn model_list_shortcuts_show_available_navigation_and_cancel_aliases() {
    let (mut app, _) = fixture();
    let (tx, _rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[
        (KeyAction::AppSuspend, "up"),
        (TuiSelectConfirm, "ctrl+["),
    ]));
    app.command("/model", &tx);
    let list = panel_text(&app, 120);
    assert!(list.contains("down navigate · ctrl+[ next"), "{list}");
    assert!(list.contains("ctrl+c cancel"), "{list}");
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(panel_text(&app, 120).contains("Reasoning effort"));
}

#[test]
fn model_list_shortcuts_filter_catalog_instructions_and_default_actions() {
    let mut app = managed_panel(CatalogModelState::Partial("12.3 GB".into()));
    settings(&mut app);
    app.gpu_settings = true;
    let (tx, _rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[
        (KeyAction::AppSuspend, "f7"),
        (TuiSelectConfirm, "f7 f6"),
        (AppModelsSave, "tab f6 f8"),
    ]));
    app.command("/model", &tx);
    let list = panel_text(&app, 120);
    assert!(list.contains("tab to switch"), "{list}");
    assert!(
        list.contains("f6 next · f8 apply + edit default · escape cancel"),
        "{list}"
    );
    for _ in 0..2 {
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    }
    let catalog = panel_text(&app, 120);
    assert!(catalog.contains("f6 install · escape cancel"), "{catalog}");
    assert!(catalog.contains("F6 finishes the install"), "{catalog}");
    assert!(!catalog.to_lowercase().contains("f7"), "{catalog}");
}
