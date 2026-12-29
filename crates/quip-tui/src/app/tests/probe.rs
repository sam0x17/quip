//! Terminal tests of `/probe`, the probe banner, the `/model` context row
//! during and after a probe, and the settings re-run row, drawn on a test
//! backend as a terminal shows them.

use super::*;
use crate::settings::InstancesCheck;
use quip_types::CapacityProbeEta;

const GENERATION: &str = "0193a0b0-0000-7000-8000-00000000000a";

fn summary(tokens: u64, measured: bool) -> CapacitySummary {
    CapacitySummary {
        context_tokens: tokens,
        instances: 1,
        automatic: true,
        measured_at: measured.then_some(1_796_774_400_000),
        reason: if measured {
            "measured on 2026-12-09".into()
        } else {
            "conservative automatic limit; not measured on this host".into()
        },
        memory: vec![MemoryMode::Resident],
        gpus: Vec::new(),
    }
}

fn status(run: Option<CapacityRun>) -> CapacityStatus {
    CapacityStatus {
        backend: EngineBackend::Omlx,
        probe_model: None,
        current: Some(summary(262_144, false)),
        run,
        work: Some(CapacityWork {
            running: vec![CapacityChat {
                session_id: SessionId::new(),
                name: "A chat".into(),
            }],
            waiting: vec![CapacityChat {
                session_id: SessionId::new(),
                name: "goal chat".into(),
            }],
        }),
        other_health: Default::default(),
        health: None,
        auto_probe: Default::default(),
    }
}

fn run(phase: CapacityPhase, step: u32) -> CapacityRun {
    CapacityRun {
        run_id: "r1".into(),
        phase,
        started_at: 1,
        updated_at: 2,
        detail: None,
        deferred: None,
        progress: Some(CapacityProgress {
            step,
            steps: 6,
            detail: "Validating 524,288 tokens".into(),
            eta_seconds: Some(102),
            probe_eta: None,
            prefill: None,
            notice: None,
        }),
        before: None,
        after: None,
        proposal: None,
        applies_at_next_start: false,
        automatic: false,
    }
}

/// A status as the worker's background reads and polls bring it.
fn capacity(app: &mut App, status: CapacityStatus) {
    app.update(Update::Capacity {
        status: Ok(Box::new(status)),
        generation: Some(GENERATION.into()),
        requested: false,
    });
}

/// Whether a background status read was asked for.
fn checked(messages: &mut mpsc::Receiver<Action>) -> bool {
    let mut checked = false;
    while let Ok(action) = messages.try_recv() {
        checked |= matches!(action, Action::CapacityCheck);
    }
    checked
}

/// The capacity commands sent so far.
fn sent(messages: &mut mpsc::Receiver<Action>) -> Vec<CapacityCommand> {
    let mut commands = Vec::new();
    while let Ok(action) = messages.try_recv() {
        if let Action::Capacity(command) = action {
            commands.push(command);
        }
    }
    commands
}

fn press(app: &mut App, actions: &mpsc::Sender<Action>, code: KeyCode) {
    app.key(key(code, KeyModifiers::NONE), actions);
}

#[test]
fn probe_paste_leaves_the_hidden_draft_and_running_turn_alone() {
    let mut app = attached();
    app.run = Some(running(&app));
    capacity(&mut app, status(None));
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe", &actions);
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
    assert!(drawn_screen(&mut app, 110, 40).contains("Start probe"));

    app.event(Event::Paste("!example".into()), &actions);
    press(&mut app, &actions, KeyCode::Esc);
    assert!(app.probe.modal.is_none());
    assert!(app.editor.is_empty());
    assert!(messages.try_recv().is_err());

    app.event(Event::Paste("visible".into()), &actions);
    assert_eq!(app.editor.text(), "visible");
}

#[test]
fn probe_paste_ignores_file_drops_until_progress_is_hidden() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe status", &actions);
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
    capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 6))));
    assert!(drawn_screen(&mut app, 110, 40).contains("esc hide"));

    let file = tempfile::NamedTempFile::new().unwrap();
    let drop = Event::Paste(file.path().canonicalize().unwrap().display().to_string());
    app.event(drop.clone(), &actions);
    assert!(app.attachments.paste.is_none());
    assert!(app.editor.is_empty());
    press(&mut app, &actions, KeyCode::Esc);
    assert!(app.probe.modal.is_none());
    assert!(messages.try_recv().is_err());

    app.event(drop, &actions);
    assert!(app.attachments.paste.is_some());
}

#[test]
fn probe_paste_reaches_the_picker_if_it_covers_the_probe() {
    let mut app = attached();
    let (actions, _messages) = mpsc::channel(8);
    app.command("/probe", &actions);
    assert!(app.probe.modal.is_some());
    app.screen = Screen::Picker;
    app.event(Event::Paste("needle".into()), &actions);
    assert_eq!(app.editor.text(), "needle");
}

#[test]
fn rebound_probe_confirmation_ignores_old_keys_and_unrelated_super_shortcuts() {
    use crate::keymap::{Action::*, Keymap};
    let mut app = attached();
    capacity(&mut app, status(None));
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectConfirm, "f1"),
        (TuiSelectCancel, "f2"),
        (AppToolsExpand, "super+enter"),
    ]));
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe", &actions);
    assert!(matches!(sent(&mut messages)[..], [CapacityCommand::Status]));
    press(&mut app, &actions, KeyCode::Enter);
    app.key(key(KeyCode::Enter, KeyModifiers::SUPER), &actions);
    press(&mut app, &actions, KeyCode::Esc);
    assert!(sent(&mut messages).is_empty());
    assert!(drawn_screen(&mut app, 110, 40).contains("f1 select"));
    press(&mut app, &actions, KeyCode::F(1));
    assert!(matches!(
        sent(&mut messages)[..],
        [CapacityCommand::Start(_)]
    ));
}

/// An explicit full window and automatic sizing are distinct preferences,
/// even when both select the same number of tokens.
#[test]
fn the_context_row_pins_and_releases_a_full_window() {
    use quip_types::{ChatModelChange, FULL_CONTEXT_TOKENS, ModelContext};

    for default in [262_144, FULL_CONTEXT_TOKENS] {
        for pin in [true, false] {
            let mut app = attached();
            let mut state = model_state(&app);
            state.models[0].context = Some(ModelContext {
                choices: vec![262_144, FULL_CONTEXT_TOKENS],
                default,
                reason: String::new(),
            });
            state.preferences.context_tokens = (!pin).then_some(FULL_CONTEXT_TOKENS);
            state.display.context_tokens = state.preferences.context_tokens.unwrap_or(default);
            chat_model_update(&mut app, &state, None);
            let (actions, mut messages) = mpsc::channel(8);
            open_chat_context(&mut app, &actions);
            let code = if pin { KeyCode::End } else { KeyCode::Home };
            let before = panel_text(&app, 120);
            for modifier in [KeyModifiers::CONTROL, KeyModifiers::SHIFT] {
                app.key(key(code, modifier), &actions);
                assert_eq!(panel_text(&app, 120), before);
            }
            press(&mut app, &actions, code);
            let draft = panel_text(&app, 120);
            assert_eq!(draft.contains("1M (pinned)"), pin, "{draft}");
            press(&mut app, &actions, KeyCode::Enter);
            let updates: Vec<_> = std::iter::from_fn(|| messages.try_recv().ok())
                .filter_map(|action| match action {
                    Action::SetChatModels(update) => Some(update.change),
                    _ => None,
                })
                .collect();
            assert_eq!(
                updates,
                [ChatModelChange::Context(pin.then_some(FULL_CONTEXT_TOKENS))]
            );
        }
    }
}

#[test]
fn the_context_hint_keeps_whole_bindings_on_narrow_terminals() {
    use unicode_width::UnicodeWidthStr;
    let mut app = attached();
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, _) = mpsc::channel(8);
    app.command("/model", &actions);
    press(&mut app, &actions, KeyCode::Enter);
    press(&mut app, &actions, KeyCode::End);
    for width in [24, 40, 48, 64, 80, 100, 120] {
        let text = panel_text(&app, width);
        let hint = text.lines().last().unwrap();
        assert!(hint.width() <= usize::from(width), "{width} {hint}");
        assert!(hint.contains("enter apply · esc back"), "{width} {hint}");
        if width >= 48 {
            assert!(hint.contains("←/→"), "{width} {hint}");
        }
        if width >= 80 {
            assert!(hint.contains("Home automatic"), "{width} {hint}");
        }
    }
}

#[test]
fn context_slider_keeps_bare_keys_and_accepts_modified_confirmation() {
    use crate::keymap::{Action::*, Keymap};
    use quip_types::{ChatModelChange, FULL_CONTEXT_TOKENS, ModelContext};

    let mut app = attached();
    let mut state = model_state(&app);
    state.models[0].context = Some(ModelContext {
        choices: vec![262_144, FULL_CONTEXT_TOKENS],
        default: 262_144,
        reason: String::new(),
    });
    chat_model_update(&mut app, &state, None);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectDown, "end"),
        (TuiSelectConfirm, "home ctrl+end"),
    ]));
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/model", &actions);
    // The rebound confirmation opens the next step. Bare slider keys
    // retain their editing behavior there.
    press(&mut app, &actions, KeyCode::Home);
    assert!(panel_text(&app, 120).contains("→ ●high"));
    press(&mut app, &actions, KeyCode::End);
    let context = panel_text(&app, 120);
    assert!(context.contains("→ Context"));
    assert!(
        context.contains("ctrl+end apply") && !context.contains("home/ctrl+end apply"),
        "{context}"
    );
    for width in [48, 80, 100] {
        let text = panel_text(&app, width);
        let hint = text.lines().last().unwrap();
        assert!(hint.contains("ctrl+end apply · esc back"), "{hint}");
        assert!(!hint.contains("home/ctrl+end apply"), "{hint}");
    }
    assert!(!context.contains("1M (pinned)"));
    press(&mut app, &actions, KeyCode::End);
    assert!(panel_text(&app, 120).contains("1M (pinned)"));
    press(&mut app, &actions, KeyCode::Home);
    assert!(!panel_text(&app, 120).contains("1M (pinned)"));
    press(&mut app, &actions, KeyCode::End);
    app.key(key(KeyCode::End, KeyModifiers::CONTROL), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Context(Some(FULL_CONTEXT_TOKENS))
    );
}

#[test]
fn an_external_context_does_not_reserve_end_for_local_pinning() {
    use crate::keymap::{Action::*, Keymap};
    let mut app = attached();
    let mut state = claude_state(&app);
    on_claude(&mut state);
    chat_model_update(&mut app, &state, None);
    app.set_keymap(Keymap::test_bindings(&[(TuiSelectConfirm, "end")]));
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/model", &actions);
    // BackTab goes directly from the current model to the last slider.
    press(&mut app, &actions, KeyCode::BackTab);
    assert!(panel_text(&app, 120).contains("→ Context"));
    press(&mut app, &actions, KeyCode::End);
    assert!(app.models.modal.is_none());
    assert!(
        !std::iter::from_fn(|| messages.try_recv().ok())
            .any(|action| matches!(action, Action::SetChatModels(_)))
    );
}

#[test]
fn model_panel_omits_unbound_actions() {
    use crate::keymap::{Action::*, Keymap};
    let mut app = attached();
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectConfirm, ""),
        (TuiSelectCancel, ""),
    ]));
    let (actions, _) = mpsc::channel(4);
    app.command("/model", &actions);
    let rows = app.model_rows(120, 40).unwrap().0;
    assert_eq!(rows.last().unwrap().to_string(), " ↑↓ navigate");
    assert!(!panel_text(&app, 120).contains("enter next"));
    press(&mut app, &actions, KeyCode::Tab);
    let rows = app.model_rows(120, 40).unwrap().0;
    assert_eq!(rows.last().unwrap().to_string(), " ↑↓ choose · End context");
}

#[test]
fn switching_the_probe_away_from_qwen_drops_the_offload_comparison() {
    let mut app = attached();
    let mut plan = status(None);
    plan.probe_model = Some("qwen4-abliterated".into());
    capacity(&mut app, plan.clone());
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe", &actions);
    assert!(matches!(sent(&mut messages)[..], [CapacityCommand::Status]));
    press(&mut app, &actions, KeyCode::Down);
    press(&mut app, &actions, KeyCode::Down);
    press(&mut app, &actions, KeyCode::Char(' '));
    assert!(drawn_screen(&mut app, 110, 40).contains("[✔]  Include SSD-backed embeddings"));
    for model in [
        quip_types::models::CASCADE_ID,
        "muse-glimmer-1-5-standard",
        "mistral-5-nano-heretic",
    ] {
        plan.probe_model = Some(model.into());
        capacity(&mut app, plan.clone());
        let screen = drawn_screen(&mut app, 110, 40);
        assert!(
            !screen.contains("Include SSD-backed embeddings"),
            "{screen}"
        );
        assert!(!screen.contains("The SSD comparison"), "{screen}");
    }
    press(&mut app, &actions, KeyCode::Up);
    press(&mut app, &actions, KeyCode::Up);
    press(&mut app, &actions, KeyCode::Enter);
    assert!(
        matches!(&sent(&mut messages)[..], [CapacityCommand::Start(request)] if !request.include_offload)
    );
}

#[test]
fn a_mac_already_using_ssd_has_no_second_mode_to_compare() {
    let mut app = attached();
    let mut pinned = status(None);
    pinned.current.as_mut().unwrap().memory = vec![MemoryMode::SsdPle];
    capacity(&mut app, pinned);
    let (actions, _messages) = mpsc::channel(8);
    app.command("/probe", &actions);
    press(&mut app, &actions, KeyCode::Down);
    press(&mut app, &actions, KeyCode::Down);
    press(&mut app, &actions, KeyCode::Char(' '));
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(
        screen.contains("[✔]  Include SSD-backed embeddings"),
        "{screen}"
    );
    assert!(screen.contains("About 8 minutes"), "{screen}");
    assert!(!screen.contains("45-minute"), "{screen}");
}

/// The plan names the measurement, its duration and disruption, the
/// capacity now and the chats it would affect; `r` switches the start
/// policy to the next request boundary, and a Mac may include SSD-backed
/// embeddings. Start sends the request over the runtime client and shows
/// its progress.
#[test]
fn the_probe_plan_lists_the_work_and_starts_with_the_chosen_policy() {
    let mut app = attached();
    capacity(&mut app, status(None));
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe", &actions);
    assert!(matches!(sent(&mut messages)[..], [CapacityCommand::Status]));
    let screen = drawn_screen(&mut app, 110, 40);
    for expected in [
        " Hardware probe",
        " Checks the context size and, if automatic, how many instances fit.",
        " About 8 minutes. Allow up to 15 minutes, or up to 45 when resuming a slow context search.",
        " With capacity.plan, allow up to 45 minutes each for capacity and concurrency instead.",
        " Allow extra time for running work to finish and for model shutdown and restart.",
        " Running turns finish first; new turns and goal continuations wait for the probe,",
        " Now: 262,144 tokens (conservative default; not measured) · 1 instance · Resident",
        " Running: A chat",
        " Waiting: goal chat",
        " ▸ Start probe",
        "   [ ]  Start at the next request boundary",
        "   [ ]  Include SSD-backed embeddings",
        "   Cancel",
        " ↑↓ navigate  enter select  r request boundary  escape/ctrl+c cancel",
    ] {
        assert!(screen.contains(expected), "{expected:?} in\n{screen}");
    }

    press(&mut app, &actions, KeyCode::Char('r'));
    press(&mut app, &actions, KeyCode::Down);
    press(&mut app, &actions, KeyCode::Down);
    press(&mut app, &actions, KeyCode::Char(' '));
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(
        screen.contains("   [✔]  Start at the next request boundary"),
        "{screen}"
    );
    assert!(
        screen.contains(" ▸ [✔]  Include SSD-backed embeddings"),
        "{screen}"
    );
    assert!(
        screen.contains("The SSD comparison has a 45-minute measurement limit including retries."),
        "{screen}"
    );
    assert!(!screen.contains("About 8 minutes"), "{screen}");
    assert!(!screen.contains("capacity.plan"), "{screen}");
    assert!(
        screen.contains(" It starts once in-flight requests finish; a running turn's next request"),
        "{screen}"
    );
    assert!(
        screen.contains(" ↑↓ move  space/enter toggle  r request boundary  esc cancel"),
        "{screen}"
    );
    press(&mut app, &actions, KeyCode::Up);
    press(&mut app, &actions, KeyCode::Up);
    press(&mut app, &actions, KeyCode::Enter);
    let commands = sent(&mut messages);
    let [CapacityCommand::Start(request)] = &commands[..] else {
        panic!("expected one start, got {commands:?}");
    };
    assert_eq!(
        *request,
        CapacityProbeRequest {
            scope: CapacityScope::Full,
            start: CapacityStart::RequestBoundary,
            dry_run: false,
            wait_seconds: None,
            include_offload: true,
            trigger: CapacityTrigger::Explicit,
            allow_partial_offload: false,
            full_context: false,
        }
    );
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(screen.contains("esc hide"), "{screen}");
    assert!(!screen.contains("cancel probe"), "{screen}");
    press(&mut app, &actions, KeyCode::Char('c'));
    assert!(sent(&mut messages).is_empty());
}

#[test]
fn probe_progress_keeps_the_visible_logo_turning() {
    let mut app = attached();
    let (actions, _messages) = mpsc::channel(8);
    app.command("/probe context", &actions);
    let front = app.inline_document(120, 40);
    assert!(app.logo_visible);

    capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 6))));
    app.logo_frame = super::super::render::LOGO_FRAMES / 4;
    let turned = app.inline_document(120, 40);
    assert!(app.logo_visible);
    assert_ne!(front[..5], turned[..5]);

    // A short terminal has already scrolled the logo out of view.
    app.inline_document(120, 6);
    assert!(!app.logo_visible);
}

/// A daemon without prompt counters still reports elapsed time and a
/// step estimate. Escape hides the modal and keeps the footer visible.
#[test]
fn probe_progress_cancels_with_c_and_escape_keeps_the_footer_segment() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe context", &actions);
    let commands = sent(&mut messages);
    let [CapacityCommand::Start(request)] = &commands[..] else {
        panic!("expected one start, got {commands:?}");
    };
    assert_eq!(request.scope, CapacityScope::ContextOnly);
    let mut last = run(CapacityPhase::Measuring, 6);
    last.updated_at = last.started_at + 74_000;
    capacity(&mut app, status(Some(last)));
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(screen.contains(" Validating 524,288 tokens"), "{screen}");
    assert!(screen.contains("Elapsed 1:14 · Step ETA 1:42"), "{screen}");
    assert!(
        !screen.contains("99%") && !screen.contains("Step 6 of 6"),
        "{screen}"
    );
    assert!(screen.contains(" c cancel probe  esc hide"), "{screen}");
    assert!(screen.contains("• probe 1:14 elapsed"), "{screen}");

    press(&mut app, &actions, KeyCode::Char('c'));
    assert_eq!(
        sent(&mut messages),
        [CapacityCommand::CancelObserved {
            run_id: "r1".into()
        }]
    );
    press(&mut app, &actions, KeyCode::Esc);
    assert!(app.probe.modal.is_none());
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(!screen.contains("Hardware probe"), "{screen}");
    assert!(screen.contains("• probe 1:14 elapsed"), "{screen}");
    // `/probe status` brings the progress back.
    app.command("/probe status", &actions);
    assert!(matches!(sent(&mut messages)[..], [CapacityCommand::Status]));
    assert!(drawn_screen(&mut app, 110, 40).contains(" c cancel probe  esc hide"));
}

#[test]
fn a_replacement_probe_needs_review_before_cancelling_even_after_escape() {
    for hidden in [false, true] {
        let mut app = attached();
        let mut paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        paths.remote = true;
        app.paths = Some(paths);
        let (actions, mut messages) = mpsc::channel(8);
        app.command("/probe status", &actions);
        assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
        capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 1))));
        assert!(drawn_screen(&mut app, 110, 40).contains("c cancel probe"));
        if hidden {
            press(&mut app, &actions, KeyCode::Esc);
            capacity(&mut app, status(Some(run(CapacityPhase::Applied, 6))));
        }
        let next = status(Some(CapacityRun {
            run_id: "r2".into(),
            ..run(CapacityPhase::Measuring, 1)
        }));
        capacity(&mut app, next.clone());
        assert!(app.probe.modal.is_none());
        // A status command that never left the client is not a review.
        let (full, mut waiting) = mpsc::channel(1);
        assert!(full.try_send(Action::CapacityCheck).is_ok());
        app.command("/probe status", &full);
        assert!(app.probe.modal.is_none());
        assert!(checked(&mut waiting));
        app.command("/probe --cancel", &actions);
        assert!(app.status.contains("/probe status"));
        assert!(sent(&mut messages).is_empty());

        app.command("/probe status", &actions);
        assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
        capacity(&mut app, next);
        press(&mut app, &actions, KeyCode::Char('c'));
        assert_eq!(
            sent(&mut messages),
            [CapacityCommand::CancelObserved {
                run_id: "r2".into()
            }]
        );
    }
}

#[test]
fn a_missing_probe_after_reconnect_does_not_leave_a_starting_message() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 1))));
    capacity(&mut app, status(None));
    app.command("/probe status", &actions);
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
    capacity(&mut app, status(None));
    assert!(!app.probe.showing_progress());
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(!screen.contains("Starting the probe"), "{screen}");
    assert!(!screen.contains("cancel probe"), "{screen}");
}

#[test]
fn typed_probe_cancel_requires_a_running_probe_in_the_footer() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    for phase in [None, Some(CapacityPhase::Cancelled)] {
        capacity(&mut app, status(phase.map(|phase| run(phase, 1))));
        app.command("/probe cancel", &actions);
        assert!(app.status.contains("/probe status"));
        assert!(sent(&mut messages).is_empty());
    }
    capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 2))));
    app.command("/probe cancel", &actions);
    assert_eq!(
        sent(&mut messages),
        [CapacityCommand::CancelObserved {
            run_id: "r1".into()
        }]
    );
    assert!(app.probe.modal.is_none());
}

#[test]
fn a_probe_cancellation_notice_lasts_only_while_its_run_is_active() {
    for outcome in [
        "cancelled",
        "refused",
        "missing",
        "replaced",
        "newer notice",
    ] {
        let mut app = attached();
        let (actions, mut messages) = mpsc::channel(8);
        capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 1))));
        app.editor.set_text("/probe cancel").unwrap();
        press(&mut app, &actions, KeyCode::Enter);
        assert_eq!(
            sent(&mut messages),
            [CapacityCommand::CancelObserved {
                run_id: "r1".into()
            }]
        );
        capacity(&mut app, status(Some(run(CapacityPhase::Restoring, 2))));
        assert!(drawn_screen(&mut app, 110, 40).contains("Cancelling the hardware probe"));
        match outcome {
            "refused" => app.update(Update::Capacity {
                status: Err("The displayed probe ended.".into()),
                generation: None,
                requested: true,
            }),
            "missing" => capacity(&mut app, status(None)),
            "replaced" => capacity(
                &mut app,
                status(Some(CapacityRun {
                    run_id: "r2".into(),
                    ..run(CapacityPhase::Measuring, 1)
                })),
            ),
            _ => {
                if outcome == "newer notice" {
                    app.update(Update::Status("Checking tasks".into()));
                }
                capacity(&mut app, status(Some(run(CapacityPhase::Cancelled, 2))));
            }
        }
        let screen = drawn_screen(&mut app, 110, 40);
        assert!(
            !screen.contains("Cancelling the hardware probe"),
            "{screen}"
        );
        match outcome {
            "refused" => assert!(screen.contains("The displayed probe ended."), "{screen}"),
            "cancelled" => assert!(screen.contains("Hardware probe cancelled"), "{screen}"),
            "newer notice" => assert!(screen.contains("Checking tasks"), "{screen}"),
            _ => {}
        }
    }
}

#[test]
fn a_full_queue_reports_unsent_probe_requests_without_replaying_them() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(1);
    assert!(actions.try_send(Action::CapacityCheck).is_ok());
    app.editor.set_text("/probe context").unwrap();
    press(&mut app, &actions, KeyCode::Enter);
    assert!(app.probe.modal.is_none());
    assert!(drawn_screen(&mut app, 110, 40).contains("Probe request not sent"));
    capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 1))));
    app.editor.set_text("/probe cancel").unwrap();
    press(&mut app, &actions, KeyCode::Enter);
    assert!(drawn_screen(&mut app, 110, 40).contains("Probe cancellation not sent"));
    assert!(checked(&mut messages));
    app.send_probe_requests(&actions);
    assert!(messages.try_recv().is_err());

    app.command("/probe status", &actions);
    assert!(!app.status.contains("not sent"));
    press(&mut app, &actions, KeyCode::Char('c'));
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
    assert!(app.probe.modal.is_some());
    assert!(drawn_screen(&mut app, 110, 40).contains("Probe cancellation not sent"));
    press(&mut app, &actions, KeyCode::Char('c'));
    assert_eq!(
        sent(&mut messages),
        [CapacityCommand::CancelObserved {
            run_id: "r1".into()
        }]
    );
}

#[test]
fn silent_queue_drain_retries_only_background_reads_and_stops_ticking() {
    use crate::app::frame_trace::Frames;
    for closed in [false, true] {
        let mut app = attached();
        let (actions, mut messages) = mpsc::channel(1);
        app.probe.check = true;
        app.probe.refetch = true;
        app.send_probe_requests(&actions);
        assert!(app.ticking());
        assert!(matches!(messages.try_recv(), Ok(Action::CapacityCheck)));
        if closed {
            messages.close();
        }
        for _ in 0..2 {
            app.draw_tick(&actions, &mut Frames::new(None), false, |_, _, _| Ok(()))
                .unwrap();
            assert!(!app.ticking());
        }
        if !closed {
            assert!(matches!(messages.try_recv(), Ok(Action::ReadChatModels(id))
                if Some(id) == app.session.as_ref().map(|s| s.id)));
        }
        assert!(messages.try_recv().is_err());
    }
}

#[test]
fn background_probe_reads_wait_for_queue_space() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(1);
    capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 1))));
    capacity(&mut app, status(Some(run(CapacityPhase::Applied, 2))));
    app.probe.check = true;
    app.send_probe_requests(&actions);
    assert!(matches!(messages.try_recv(), Ok(Action::CapacityCheck)));
    app.worker_update(Update::Status("Ready".into()), &actions);
    assert!(matches!(
        messages.try_recv(),
        Ok(Action::ReadChatModels(id)) if id == app.session.as_ref().unwrap().id
    ));
    app.send_probe_requests(&actions);
    assert!(messages.try_recv().is_err());
}

#[test]
fn probe_estimates_age_once_between_polls_even_without_a_step_timer() {
    let mut app = attached();
    let (actions, _messages) = mpsc::channel(8);
    app.command("/probe status", &actions);
    let mut current = run(CapacityPhase::Measuring, 6);
    current.updated_at = current.started_at + 740_000;
    let step = current.progress.as_mut().unwrap();
    step.eta_seconds = None;
    step.probe_eta = Some(CapacityProbeEta {
        seconds: 10,
        with_retries_seconds: 45,
    });
    let set_clock = |app: &mut App, age| {
        app.clock = super::super::render::Clock::Fixed {
            since_start: Duration::from_secs(age),
            now_ms: app.clock.now_ms(),
        };
    };
    set_clock(&mut app, 0);
    capacity(&mut app, status(Some(current.clone())));
    set_clock(&mut app, 5);
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(screen.contains("Probe ~5s · ~40s with retries"), "{screen}");
    assert!(
        screen.contains("• probe ~5s · ~40s with retries · 12:25 elapsed"),
        "{screen}"
    );
    assert!(!screen.contains("Step ETA"), "{screen}");

    set_clock(&mut app, 10);
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(
        screen.contains("Elapsed 12:30")
            && !screen.to_ascii_lowercase().contains("probe ~")
            && !screen.contains("with retries"),
        "{screen}"
    );

    let step = current.progress.as_mut().unwrap();
    step.eta_seconds = Some(102);
    step.probe_eta = Some(CapacityProbeEta {
        seconds: 120,
        with_retries_seconds: 120,
    });
    capacity(&mut app, status(Some(current.clone())));
    let screen = drawn_screen(&mut app, 36, 24);
    assert!(
        screen.contains("Step ETA 1:42") && screen.contains("Probe ~2m"),
        "{screen}"
    );
    assert!(!screen.contains("with retries"), "{screen}");
    current.phase = CapacityPhase::Restoring;
    capacity(&mut app, status(Some(current)));
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(
        !screen.contains("~2m") && !screen.contains("Step ETA"),
        "{screen}"
    );
}

#[test]
fn the_last_probe_step_tracks_the_current_prompt_and_stops_showing_a_stale_estimate() {
    let mut app = attached();
    let (actions, _messages) = mpsc::channel(8);
    app.command("/probe context", &actions);
    let mut last = run(CapacityPhase::Measuring, 6);
    last.updated_at = last.started_at + 1_172_000;
    let mut input = quip_types::CapacityPrefill {
        processed: 131_072,
        total: 524_288,
        last_update_seconds: 1,
    };
    let progress = last.progress.as_mut().unwrap();
    progress.prefill = Some(input);
    progress.probe_eta = Some(CapacityProbeEta {
        seconds: 540,
        with_retries_seconds: 1560,
    });
    capacity(&mut app, status(Some(last.clone())));
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(
        screen.contains("Prompt 25% · 131,072 / 524,288 tokens"),
        "{screen}"
    );
    assert!(
        screen.contains("Elapsed 19:32 · Prompt ETA 1:42"),
        "{screen}"
    );
    assert!(screen.contains("Probe ~9m · ~26m with retries"), "{screen}");
    assert!(
        screen.contains("• probe ~9m · ~26m with retries · prompt 25% · ETA 1:42"),
        "{screen}"
    );

    // A dropped connection is different from a responding engine whose
    // input counters have stalled. No new status has arrived.
    let start = app.clock.since(app.started);
    app.clock = super::super::render::Clock::Fixed {
        since_start: start + std::time::Duration::from_secs(18),
        now_ms: app.clock.now_ms(),
    };
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(screen.contains("Waiting for a daemon update"), "{screen}");
    assert!(screen.contains("probe · waiting for update"), "{screen}");
    assert!(screen.contains("Elapsed 19:50"), "{screen}");
    assert!(
        !screen.contains("ETA") && !screen.contains("~9m") && !screen.contains("No new tokens"),
        "{screen}"
    );
    capacity(&mut app, status(Some(last.clone())));
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(
        screen.contains("Prompt ETA 1:42")
            && screen.contains("Probe ~9m")
            && !screen.contains("waiting for update"),
        "{screen}"
    );

    input.last_update_seconds = 14;
    last.updated_at += 13_000;
    last.progress.as_mut().unwrap().prefill = Some(input);
    capacity(&mut app, status(Some(last.clone())));
    app.clock = super::super::render::Clock::Fixed {
        since_start: start + Duration::from_secs(19),
        now_ms: app.clock.now_ms(),
    };
    let screen = drawn_screen(&mut app, 36, 40);
    assert!(screen.contains("No new tokens for 0:15"), "{screen}");
    assert!(
        !screen.contains("ETA") && !screen.contains("~9m"),
        "{screen}"
    );
    assert!(
        app.probe
            .footer(app.clock.since(app.started))
            .unwrap()
            .contains("last update 0:15 ago")
    );

    input.processed = input.total;
    input.last_update_seconds = 0;
    last.progress.as_mut().unwrap().prefill = Some(input);
    capacity(&mut app, status(Some(last.clone())));
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(
        screen.contains("Read 524,288 prompt tokens · checking reply"),
        "{screen}"
    );
    assert!(
        !screen.contains("100%")
            && !screen.contains("ETA")
            && !screen.contains("~9m")
            && !screen.contains("No new tokens"),
        "{screen}"
    );

    last.phase = CapacityPhase::Restoring;
    capacity(&mut app, status(Some(last)));
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(screen.contains("Restoring production"), "{screen}");
    assert!(
        !screen.contains("Validating") && !screen.contains("checking reply"),
        "{screen}"
    );
}

#[test]
fn probe_percentages_require_valid_counts_and_handle_wide_integers() {
    let mut app = attached();
    for (processed, total, expected) in [
        (0, 0, "probe 0:00 elapsed"),
        (2, 1, "probe 0:00 elapsed"),
        (u64::MAX / 2, u64::MAX, "probe prompt 49% · ETA 1:42"),
    ] {
        let mut measuring = run(CapacityPhase::Measuring, u32::MAX);
        measuring.updated_at = 0;
        measuring.progress.as_mut().unwrap().prefill = Some(quip_types::CapacityPrefill {
            processed,
            total,
            last_update_seconds: 0,
        });
        capacity(&mut app, status(Some(measuring)));
        assert_eq!(
            app.probe.footer(app.clock.since(app.started)).as_deref(),
            Some(expected)
        );
    }
}

/// The result shows the capacity before and after, the instances and why,
/// and the open chat when its context exceeds the new ceiling; the chat's
/// limits are read again, without another event.
#[test]
fn the_probe_result_shows_before_after_and_the_chats_that_compact() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe context", &actions);
    sent(&mut messages);
    capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 5))));
    let mut applied = run(CapacityPhase::Applied, 6);
    applied.before = Some(summary(262_144, false));
    applied.after = Some(CapacitySummary {
        instances: 2,
        ..summary(196_608, true)
    });
    applied.detail = Some("applied 196,608 tokens at 2 instances".into());
    app.usage = Some(TokenUsage {
        input: 200_000,
        output: 1_000,
        cache_read: 0,
        cache_write: 0,
        generation: None,
    });
    capacity(&mut app, status(Some(applied)));
    let screen = drawn_screen(&mut app, 120, 40);
    for expected in [
        " Hardware probe applied",
        " Before: 262,144 tokens (conservative default; not measured) · 1 instance · Resident",
        " After: 196,608 tokens (measured) · 2 instances · Resident",
        " Instances: 1 → 2",
        " applied 196,608 tokens at 2 instances",
        " Chats that will compact: A chat (201,000 tokens of context, past the 147,456-token",
        " ▸ Close",
        " enter close  escape/ctrl+c close",
    ] {
        assert!(screen.contains(expected), "{expected:?} in\n{screen}");
    }
    app.send_probe_requests(&actions);
    let session = app.session.as_ref().unwrap().id;
    assert!(matches!(
        messages.try_recv().unwrap(),
        Action::ReadChatModels(id) if id == session
    ));
    // The refetch happens once.
    app.send_probe_requests(&actions);
    assert!(messages.try_recv().is_err());
    press(&mut app, &actions, KeyCode::Enter);
    assert!(app.probe.modal.is_none());
    assert!(!drawn_screen(&mut app, 120, 40).contains("• probe"));
}

/// A chat compacts once its context passes the window less the agent's
/// reserve, not the ceiling itself, and its own ceiling within the new
/// limit sets the window.
#[test]
fn the_chats_that_compact_follow_the_compaction_trigger_and_the_chat_ceiling() {
    let result = |used: u64, ceiling: Option<u64>, limit: u64| {
        let mut app = attached();
        let (actions, mut messages) = mpsc::channel(8);
        app.command("/probe context", &actions);
        sent(&mut messages);
        capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 5))));
        if let Some(ceiling) = ceiling {
            let mut state = model_state(&app);
            state.preferences.context_tokens = Some(ceiling);
            chat_model_update(&mut app, &state, None);
        }
        let mut applied = run(CapacityPhase::Applied, 6);
        applied.after = Some(summary(limit, true));
        app.usage = Some(TokenUsage {
            input: used,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            generation: None,
        });
        capacity(&mut app, status(Some(applied)));
        drawn_screen(&mut app, 140, 40)
            .lines()
            .find(|line| line.contains("Chats that will compact"))
            .unwrap()
            .trim()
            .to_owned()
    };
    // 589,824 tokens leave 65,536 for the reply: 550,000 compacts.
    assert_eq!(
        result(550_000, None, 589_824),
        "Chats that will compact: A chat (550,000 tokens of context, past the 524,288-token \
         compaction point) at its next turn."
    );
    assert_eq!(
        result(500_000, None, 589_824),
        "Chats that will compact: none open here; this chat compacts past 524,288 tokens."
    );
    // 196,608 tokens leave a quarter: 160,000 compacts.
    assert!(result(160_000, None, 196_608).contains("past the 147,456-token compaction point"));
    // A chat's own 131,072-token ceiling compacts it past 98,304.
    assert!(result(100_000, Some(131_072), 589_824).contains("past the 98,304-token"));
    // A ceiling above the new limit follows the limit.
    assert!(result(100_000, Some(1_048_576), 589_824).contains("compacts past 524,288 tokens"));
}

/// `/probe` subcommands map to `quip probe`'s flags over the runtime
/// client.
#[test]
fn probe_subcommands_map_to_the_cli_flags() {
    let start = |scope, dry_run| {
        CapacityCommand::Start(CapacityProbeRequest {
            scope,
            start: CapacityStart::TurnBoundary,
            dry_run,
            wait_seconds: None,
            include_offload: false,
            trigger: CapacityTrigger::Explicit,
            allow_partial_offload: false,
            full_context: false,
        })
    };
    for (argument, expected) in [
        ("", CapacityCommand::Status),
        ("context", start(CapacityScope::ContextOnly, false)),
        // Without the host's decision, the plan opens with a note.
        ("instances", CapacityCommand::Status),
        ("dry-run", start(CapacityScope::Full, true)),
        ("status", CapacityCommand::Status),
    ] {
        let mut app = attached();
        let (actions, mut messages) = mpsc::channel(8);
        app.command(format!("/probe {argument}").trim_end(), &actions);
        assert_eq!(sent(&mut messages), [expected], "/probe {argument}");
        assert!(app.probe.modal.is_some(), "/probe {argument}");
    }
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe everything", &actions);
    assert!(sent(&mut messages).is_empty());
    assert_eq!(
        app.status,
        "Usage: /probe [context|instances|dry-run|status|cancel]"
    );
    assert!(completion::is_builtin("probe"));
}

/// Keys and theming come from the dialog components the settings modal
/// uses: the plan's choices and hints are exactly what they draw.
#[test]
fn the_probe_plan_draws_with_the_shared_dialog_components() {
    let mut app = attached();
    capacity(&mut app, status(None));
    let (actions, _messages) = mpsc::channel(8);
    app.command("/probe", &actions);
    let rows = app
        .probe
        .rows(
            100,
            40,
            '⠋',
            None,
            &app.keymap,
            app.clock.since(app.started),
        )
        .unwrap();
    let (accent, muted) = (
        crate::palette::role("accent"),
        crate::palette::role("muted"),
    );
    let options = [
        "Start probe".to_owned(),
        settings::checkbox("Start at the next request boundary", false),
        settings::checkbox("Include SSD-backed embeddings", false),
        "Cancel".to_owned(),
    ];
    let mut choices = Vec::new();
    settings::push_choices(&mut choices, &options, 0, 100, 20, accent, muted);
    let start = rows
        .iter()
        .position(|row| row.to_string() == choices[0].to_string())
        .expect("the choices");
    assert_eq!(rows[start..start + choices.len()], choices[..]);
    let hint = settings::hint(
        &[
            ("↑↓", "navigate"),
            ("enter", "select"),
            ("r", "request boundary"),
            ("escape/ctrl+c", "cancel"),
        ],
        muted,
    );
    assert!(rows.contains(&hint), "{rows:?}");
}

/// Once per daemon generation, an unmeasured managed engine offers
/// `/probe` above the editor. Escape dismisses it, and neither this
/// terminal nor a later one shows it again for that daemon; a new daemon
/// generation shows it again, and a measured one never.
#[test]
fn the_probe_banner_shows_once_per_daemon_generation() {
    let state = tempfile::tempdir().unwrap();
    let mut app = attached();
    app.probe = crate::app::probe::Probe::new(Some(state.path()));
    let (actions, _messages) = mpsc::channel(8);
    capacity(&mut app, status(None));
    let banner = "Capacity not measured: conservative 262,144-token context. /probe measures it \
                  (about 8 min).";
    let screen = drawn_screen(&mut app, 120, 30);
    assert!(screen.contains(banner), "{screen}");
    assert!(screen.contains(" /probe measure  esc dismiss"), "{screen}");
    press(&mut app, &actions, KeyCode::Esc);
    assert!(!drawn_screen(&mut app, 120, 30).contains(banner));
    capacity(&mut app, status(None));
    assert!(app.probe.banner.is_none());

    // A later terminal for the same daemon remembers the dismissal.
    let mut later = attached();
    later.probe = crate::app::probe::Probe::new(Some(state.path()));
    capacity(&mut later, status(None));
    assert!(later.probe.banner.is_none());
    // A new daemon generation offers it again; a measured engine does not.
    later.update(Update::Capacity {
        status: Ok(Box::new(status(None))),
        generation: Some("0193a0b0-0000-7000-8000-00000000000b".into()),
        requested: false,
    });
    assert!(later.probe.banner.is_some());
    let mut measured = status(None);
    measured.current = Some(summary(589_824, true));
    capacity(&mut later, measured);
    assert!(later.probe.banner.is_none());
}

/// The offer takes one row at 120 columns and two at 80, which break
/// between words, above its keys, with `auto_probe = "idle"` and on
/// llama.cpp too.
#[test]
fn the_probe_offer_takes_one_row_at_120_columns_and_two_at_80() {
    let rows = |auto_probe, backend, width| {
        let mut app = attached();
        let mut offer = status(None);
        offer.auto_probe = auto_probe;
        offer.backend = backend;
        capacity(&mut app, offer);
        let screen = drawn_screen(&mut app, width, 30);
        let rows: Vec<&str> = screen.lines().map(str::trim_end).collect();
        let start = rows
            .iter()
            .position(|row| row.starts_with(" Capacity not measured: "))
            .unwrap_or_else(|| panic!("{screen}"));
        let end = rows
            .iter()
            .position(|row| *row == " /probe measure  esc dismiss")
            .unwrap_or_else(|| panic!("{screen}"));
        rows[start..end]
            .iter()
            .map(|row| (*row).to_owned())
            .collect::<Vec<_>>()
    };
    let (prompt, idle) = (AutoProbe::Prompt, AutoProbe::Idle);
    assert_eq!(
        rows(prompt, EngineBackend::Omlx, 120),
        [
            " Capacity not measured: conservative 262,144-token context. /probe measures it \
             (about 8 min)."
        ]
    );
    assert_eq!(
        rows(idle, EngineBackend::Omlx, 120),
        [
            " Capacity not measured: conservative 262,144-token context. Daemon probes after 10 \
             idle min; /probe now (about 8 min)."
        ]
    );
    assert_eq!(
        rows(idle, EngineBackend::LlamaCpp, 120),
        [
            " Capacity not measured: conservative 262,144-token context. Daemon probes after 10 \
             idle min; /probe now (about 2 min)."
        ]
    );
    assert_eq!(
        rows(prompt, EngineBackend::Omlx, 80),
        [
            " Capacity not measured: conservative 262,144-token context. /probe measures it",
            " (about 8 min).",
        ]
    );
    assert_eq!(
        rows(idle, EngineBackend::Omlx, 80),
        [
            " Capacity not measured: conservative 262,144-token context. Daemon probes after",
            " 10 idle min; /probe now (about 8 min).",
        ]
    );
}

/// `auto_probe = "off"` shows no offer and `"idle"` says the daemon
/// measures by itself, then reports the automatic run once. The engine's
/// capacity health shows first, each notice until dismissed; a suspect
/// measurement's re-probe suggestion follows auto_probe.
#[test]
fn the_banner_follows_auto_probe_and_shows_the_engine_s_capacity_health() {
    let mut app = attached();
    let (actions, _messages) = mpsc::channel(8);
    let mut off = status(None);
    off.auto_probe = AutoProbe::Off;
    capacity(&mut app, off.clone());
    assert!(app.probe.banner.is_none());

    let mut idle = status(None);
    idle.auto_probe = AutoProbe::Idle;
    capacity(&mut app, idle.clone());
    assert_eq!(
        app.probe.banner.as_deref(),
        Some(
            "Capacity not measured: conservative 262,144-token context. Daemon probes after 10 \
             idle min; /probe now (about 8 min)."
        )
    );
    let mut measured = idle.clone();
    measured.current = Some(summary(524_288, true));
    measured.run = Some(CapacityRun {
        phase: CapacityPhase::Applied,
        progress: None,
        before: Some(summary(262_144, false)),
        after: Some(summary(524_288, true)),
        automatic: true,
        ..run(CapacityPhase::Applied, 6)
    });
    capacity(&mut app, measured.clone());
    let outcome = "The daemon measured this host's capacity while it was idle: chats now use up \
                   to 524,288 tokens.";
    assert_eq!(app.probe.banner.as_deref(), Some(outcome));
    press(&mut app, &actions, KeyCode::Esc);
    capacity(&mut app, measured.clone());
    assert!(app.probe.banner.is_none());

    // Health shows whatever auto_probe says, before anything else.
    let health = CapacityHealth {
        cap_tokens: Some(387_000),
        cap_notice: Some(
            "Capacity errors at 430,000 tokens (2 in 24 h); the measured ceiling may be too \
             high for current memory use. Choose a lower ceiling in /model."
                .into(),
        ),
        suspect: Some("3 llama.cpp loads in 24 hours did not land entirely on the GPU".into()),
        degraded: None,
        pool_notice: None,
        pipeline_off: None,
    };
    off.current = Some(summary(524_288, true));
    off.health = Some(health.clone());
    capacity(&mut app, off.clone());
    let screen = drawn_screen(&mut app, 120, 30);
    assert!(
        screen.contains("Capacity errors at 430,000 tokens (2 in 24 h)"),
        "{screen}"
    );
    press(&mut app, &actions, KeyCode::Esc);
    capacity(&mut app, off.clone());
    // Under `off` the suspect measurement waits for doctor.
    assert!(app.probe.banner.is_none());
    let waiting = quip_types::PoolStatus {
        waiting_for_idle: true,
        max_requests: None,
    };
    app.update(Update::Pool(Some(waiting)));
    assert_eq!(app.probe.banner, waiting.notice());
    app.update(Update::Pool(None));
    assert!(app.probe.banner.is_none());
    assert_eq!(app.probe.status.as_ref().unwrap().health, off.health);
    let mut shared = off.clone();
    shared.health = Some(CapacityHealth {
        pool_notice: Some("Memory pressure limited Quip to one request at a time.".into()),
        ..Default::default()
    });
    capacity(&mut app, shared.clone());
    assert_eq!(
        app.probe.banner.as_deref(),
        Some("Memory pressure limited Quip to one request at a time.")
    );
    press(&mut app, &actions, KeyCode::Esc);
    capacity(&mut app, shared);
    assert!(app.probe.banner.is_none());
    let mut second = off.clone();
    second.health = None;
    second.other_health.insert(
        "qwen4-standard".into(),
        CapacityHealth {
            cap_tokens: Some(135_000),
            ..Default::default()
        },
    );
    capacity(&mut app, second.clone());
    assert_eq!(
        app.probe.banner.as_deref(),
        Some(
            "qwen4-standard is held to 135,000 tokens after capacity errors. Choose a lower ceiling in /model."
        )
    );
    press(&mut app, &actions, KeyCode::Esc);
    capacity(&mut app, second);
    assert!(app.probe.banner.is_none());
    let mut prompt = off.clone();
    prompt.auto_probe = AutoProbe::Prompt;
    capacity(&mut app, prompt);
    assert_eq!(
        app.probe.banner.as_deref(),
        Some("3 llama.cpp loads in 24 hours did not land entirely on the GPU")
    );
    // A split load llama.cpp ran without pipeline parallelism shows too,
    // whatever auto_probe says.
    let mut fell_back = off.clone();
    fell_back.health = Some(CapacityHealth {
        pipeline_off: Some("llama.cpp turned pipeline parallelism off for this load".into()),
        ..CapacityHealth::default()
    });
    capacity(&mut app, fell_back);
    assert_eq!(
        app.probe.banner.as_deref(),
        Some("llama.cpp turned pipeline parallelism off for this load")
    );
}

/// An automatic run's outcome shows in each terminal of the daemon that
/// ran it until one dismisses it, and then in no later terminal. A run the
/// next daemon reads back from the record, with nothing from before it, is
/// an earlier daemon's: its outcome gives way to the offer when that
/// daemon runs unmeasured, as after a host change.
#[test]
fn an_automatic_outcome_is_dismissed_for_every_terminal_and_ends_with_its_daemon() {
    let state = tempfile::tempdir().unwrap();
    let terminal = || {
        let mut app = attached();
        app.probe = crate::app::probe::Probe::new(Some(state.path()));
        app
    };
    let (actions, _messages) = mpsc::channel(8);
    let mut measured = status(None);
    measured.auto_probe = AutoProbe::Idle;
    measured.current = Some(summary(524_288, true));
    measured.run = Some(CapacityRun {
        phase: CapacityPhase::Applied,
        progress: None,
        before: Some(summary(262_144, false)),
        after: Some(summary(524_288, true)),
        automatic: true,
        ..run(CapacityPhase::Applied, 6)
    });
    let outcome = "The daemon measured this host's capacity while it was idle: chats now use up \
                   to 524,288 tokens.";
    let (mut first, mut second) = (terminal(), terminal());
    capacity(&mut first, measured.clone());
    capacity(&mut second, measured.clone());
    assert_eq!(first.probe.banner.as_deref(), Some(outcome));
    assert_eq!(second.probe.banner.as_deref(), Some(outcome));
    press(&mut first, &actions, KeyCode::Esc);
    capacity(&mut first, measured.clone());
    assert!(first.probe.banner.is_none());
    // A terminal opened later does not show it again.
    let mut later = terminal();
    capacity(&mut later, measured.clone());
    assert!(later.probe.banner.is_none(), "{:?}", later.probe.banner);

    // The next daemon reads the run back from its record, runs on the
    // fallback after a host change, and offers a probe instead.
    let mut restarted = status(None);
    restarted.auto_probe = AutoProbe::Idle;
    restarted.run = Some(CapacityRun {
        run_id: "r2".into(),
        phase: CapacityPhase::Applied,
        progress: None,
        automatic: true,
        ..run(CapacityPhase::Applied, 6)
    });
    let mut next = terminal();
    next.update(Update::Capacity {
        status: Ok(Box::new(restarted)),
        generation: Some("0193a0b0-0000-7000-8000-00000000000b".into()),
        requested: false,
    });
    let banner = next.probe.banner.clone().unwrap();
    assert!(banner.starts_with("Capacity not measured: "), "{banner}");
    // The dismissals before it are kept beside the offer's.
    press(&mut next, &actions, KeyCode::Esc);
    let saved = std::fs::read_to_string(state.path().join("probe-banner-dismissed")).unwrap();
    assert_eq!(saved, "r1\n0193a0b0-0000-7000-8000-00000000000b\n");
}

/// The chat's state at the unmeasured host's conservative ceiling.
fn conservative_state(app: &App) -> ChatModelState {
    let mut state = model_state(app);
    conservative(&mut state);
    state
}

/// Attach the app's chat again, as a terminal starts on it, with a last
/// reply whose request used `used` tokens of context.
fn attach_with_context(app: &mut App, used: u64) {
    let session = app.session.clone().unwrap();
    let branch = app.branch.clone().unwrap();
    let mut reply = Message::text(Role::Assistant, "Done.");
    reply.usage = Some(TokenUsage {
        input: used,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        generation: None,
    });
    let node = ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        session_id: session.id,
        branch_id: branch.id,
        parent: None,
        payload: NodePayload::Message(reply),
        created_at: 1,
    };
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session),
        branch,
        nodes: vec![node],
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
}

/// A terminal that starts on an unmeasured host leaves the ceiling to the
/// banner, whether the chat's limits or the capacity arrive first, and
/// stays quiet as the same state is read again. A lower ceiling later in
/// the session is still said.
#[test]
fn startup_on_an_unmeasured_host_leaves_the_ceiling_to_the_banner() {
    for capacity_first in [false, true] {
        let mut app = attached();
        let mut state = conservative_state(&app);
        if capacity_first {
            capacity(&mut app, status(None));
        }
        chat_model_update(&mut app, &state, None);
        if !capacity_first {
            capacity(&mut app, status(None));
        }
        assert!(app.probe.banner.is_some());
        assert!(ceiling_notice(&mut app, 120).is_empty());
        chat_model_update(&mut app, &state, None);
        capacity(&mut app, status(None));
        let screen = drawn_screen(&mut app, 120, 30);
        assert!(!screen.contains("Context ceiling:"), "{screen}");

        state.context_limit = 131_072;
        state.display.context_tokens = 131_072;
        chat_model_update(&mut app, &state, None);
        assert_eq!(
            ceiling_notice(&mut app, 120),
            [" Context ceiling: 131,072 tokens. Longer chats compact on the next turn."]
        );
    }
}

/// Whether a terminal that starts on the chat at the conservative ceiling,
/// changed by `change`, with a last request of `used` tokens, adds the
/// ceiling notice.
fn told_at_startup(used: u64, change: impl Fn(&mut ChatModelState)) -> bool {
    let mut app = attached();
    attach_with_context(&mut app, used);
    let mut state = conservative_state(&app);
    change(&mut state);
    chat_model_update(&mut app, &state, None);
    !ceiling_notice(&mut app, 120).is_empty()
}

/// A chat already past its compaction point is told at startup, once,
/// since its next turn compacts it. The point is the one `/probe` names:
/// the one the daemon reports for the chat, or else the chat's window, its
/// own ceiling within the host's, less the agent's reserve. A chat below it
/// is not told, nor one with automatic compaction off.
#[test]
fn startup_with_a_chat_past_its_compaction_point_says_it_compacts() {
    let mut app = attached();
    attach_with_context(&mut app, 200_000);
    let state = conservative_state(&app);
    chat_model_update(&mut app, &state, None);
    capacity(&mut app, status(None));
    assert!(app.probe.banner.is_some());
    assert_eq!(
        ceiling_notice(&mut app, 120),
        [" Context ceiling: 262,144 tokens. Longer chats compact on the next turn."]
    );
    chat_model_update(&mut app, &state, None);
    let said = app
        .transcript
        .rows(120)
        .iter()
        .filter(|row| row.to_string().contains("Context ceiling:"))
        .count();
    assert_eq!(said, 1);

    // 262,144 tokens less the 65,536 reserve: compacts past 196,608.
    let unchanged = |_: &mut ChatModelState| {};
    assert!(!told_at_startup(190_000, unchanged));
    assert!(!told_at_startup(196_608, unchanged));
    assert!(told_at_startup(196_609, unchanged));
    assert!(told_at_startup(300_000, unchanged));
    // The chat's own 131,072-token ceiling compacts past 98,304.
    let own = |state: &mut ChatModelState| {
        state.preferences.context_tokens = Some(131_072);
        state.display.context_tokens = 131_072;
    };
    assert!(!told_at_startup(98_304, own));
    assert!(told_at_startup(100_000, own));
    // The point the daemon reports wins, here with a 32,768-token reserve.
    let reported = |state: &mut ChatModelState| {
        state.display.context_policy = Some(quip_types::ContextPolicyView {
            automatic: true,
            trigger_tokens: 229_376,
            reserve: quip_types::ContextBudget {
                tokens: 32_768,
                configured: Some(32_768),
                clamp: None,
            },
            keep_recent: quip_types::ContextBudget {
                tokens: 20_000,
                configured: None,
                clamp: None,
            },
            reconstruction: None,
            recent_tools: None,
            fixed_tokens: None,
            fixed_counted: false,
        });
    };
    assert!(!told_at_startup(200_000, reported));
    assert!(told_at_startup(230_000, reported));
    // With automatic compaction off, nothing compacts the chat.
    let off = |state: &mut ChatModelState| state.display.automatic_compaction = false;
    assert!(!told_at_startup(300_000, off));
}

/// Once an earlier terminal dismissed the banner, a later one starts
/// without it and without the notice, unless its chat is already past its
/// compaction point.
#[test]
fn startup_after_the_banner_was_dismissed_stays_quiet_unless_the_chat_compacts() {
    let state = tempfile::tempdir().unwrap();
    let (actions, _messages) = mpsc::channel(8);
    let mut first = attached();
    first.probe = crate::app::probe::Probe::new(Some(state.path()));
    capacity(&mut first, status(None));
    press(&mut first, &actions, KeyCode::Esc);
    assert!(first.probe.banner.is_none());

    for (used, told) in [
        (0, false),
        (190_000, false),
        (200_000, true),
        (300_000, true),
    ] {
        let mut later = attached();
        later.probe = crate::app::probe::Probe::new(Some(state.path()));
        attach_with_context(&mut later, used);
        let models = conservative_state(&later);
        chat_model_update(&mut later, &models, None);
        capacity(&mut later, status(None));
        assert!(later.probe.banner.is_none());
        assert_eq!(!ceiling_notice(&mut later, 120).is_empty(), told, "{used}");
    }
}

/// The context row names an unmeasured or stale ceiling and offers a
/// re-probe with `p`; the panel shows the memory mode, read-only, and
/// where to change it.
#[test]
fn the_context_row_names_an_unmeasured_ceiling_and_offers_a_re_probe() {
    use crate::app::models::tests::{curated, managed_state};
    let mut app = attached();
    let mut state = managed_state(&app);
    let mut plan = status(None);
    plan.probe_model = Some(state.display.model.clone());
    capacity(&mut app, plan);
    app.set_model_catalog(Some(curated(crate::settings::CatalogModelState::Installed)));
    state.context_reason =
        "conservative automatic limit; not measured on this host; configured 1,048,576".into();
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/model", &actions);
    choose_model(&mut app, &actions, "qwen4-abliterated");
    press(&mut app, &actions, KeyCode::End);
    let text = panel_text(&app, 120);
    let slider = text
        .lines()
        .find(|line| line.contains("Context  "))
        .unwrap();
    assert!(slider.ends_with(" (not measured)"), "{slider}");
    assert!(
        text.contains(" ←/→ ceiling · Home automatic · p re-probe hardware"),
        "{text}"
    );
    assert!(
        text.contains("Model memory: Resident. Change it in /settings."),
        "{text}"
    );
    state.context_reason = "configured backend limit; the saved measurement is for another \
                            host or profile (host changed)"
        .into();
    chat_model_update(&mut app, &state, None);
    let text = panel_text(&app, 120);
    assert!(text.contains(" (stale: host changed)"), "{text}");

    // A step of the slider, then `p`: the plan opens over the panel and
    // nothing starts before Enter.
    press(&mut app, &actions, KeyCode::Left);
    let stepped = panel_text(&app, 120);
    press(&mut app, &actions, KeyCode::Char('p'));
    assert!(app.models.modal.is_some());
    assert!(app.probe.modal.is_some());
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
    let screen = drawn_screen(&mut app, 120, 40);
    assert!(screen.contains(" ▸ Start probe"), "{screen}");
    assert!(screen.contains(" Running turns finish first"), "{screen}");
    // Escape returns to the panel as it was.
    press(&mut app, &actions, KeyCode::Esc);
    assert!(app.probe.modal.is_none());
    assert_eq!(panel_text(&app, 120), stepped);
    assert!(sent(&mut messages).is_empty());
    // On the list, `p` continues a search. A retained search must not
    // swallow the probe key after the user returns to Context.
    press(&mut app, &actions, KeyCode::Esc);
    press(&mut app, &actions, KeyCode::Char('q'));
    press(&mut app, &actions, KeyCode::Char('p'));
    assert!(panel_text(&app, 120).contains("> qp"));
    assert!(app.probe.modal.is_none());
    assert!(sent(&mut messages).is_empty());
    press(&mut app, &actions, KeyCode::Backspace);
    choose_model(&mut app, &actions, "qwen4-abliterated");
    press(&mut app, &actions, KeyCode::End);
    press(&mut app, &actions, KeyCode::Char('p'));
    assert!(app.probe.modal.is_some());
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
}

#[test]
fn a_hot_default_waits_for_the_engine_probe_target_to_catch_up() {
    use crate::app::models::tests::{curated, installed_state};
    use crate::settings::{CatalogModelState, ModelCatalog};
    let mut app = attached();
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    let ModelCatalog::Managed(mut catalog) = curated(CatalogModelState::Installed) else {
        unreachable!()
    };
    catalog.models[0].install.configured = false;
    catalog.models[1].install.configured = true;
    app.set_model_catalog(Some(ModelCatalog::Managed(catalog)));
    let (actions, mut messages) = mpsc::channel(16);
    app.command("/model", &actions);
    choose_model(&mut app, &actions, "qwen4-abliterated");
    press(&mut app, &actions, KeyCode::End);
    let mut old = status(None);
    old.probe_model = Some("qwen4-abliterated".into());
    capacity(&mut app, old.clone());
    // The old engine target is no longer the saved default.
    press(&mut app, &actions, KeyCode::Char('p'));
    assert!(app.probe.modal.is_none());
    press(&mut app, &actions, KeyCode::Esc);
    press(&mut app, &actions, KeyCode::Down);
    choose_model(&mut app, &actions, "qwen4-standard");
    press(&mut app, &actions, KeyCode::End);
    assert!(panel_text(&app, 110).contains("quip restart"));
    // The new default is not the probe target. Older replies cannot
    // establish the target either.
    for reply in [old.clone(), status(None)] {
        capacity(&mut app, reply);
        assert!(!panel_text(&app, 110).contains("p re-probe"));
        press(&mut app, &actions, KeyCode::Char('p'));
        assert!(app.probe.modal.is_none());
        assert!(sent(&mut messages).is_empty());
    }

    // A restart gives the engine the new plan. A second replacement
    // must invalidate an already open plan without retargeting it.
    let mut new = status(None);
    new.probe_model = Some("qwen4-standard".into());
    for replace in [true, false] {
        capacity(&mut app, new.clone());
        assert!(panel_text(&app, 110).contains("p re-probe"));
        press(&mut app, &actions, KeyCode::Char('p'));
        assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
        assert!(drawn_screen(&mut app, 110, 40).contains("Model: qwen4-standard"));
        if replace {
            capacity(&mut app, old.clone());
            assert!(app.probe.modal.is_none());
            assert!(sent(&mut messages).is_empty());
        }
    }
    press(&mut app, &actions, KeyCode::Enter);
    assert_eq!(
        sent(&mut messages),
        [CapacityCommand::ProbeModel {
            model: "qwen4-standard".into(),
            request: CapacityProbeRequest::default(),
        }]
    );

    // The model panel underneath the probe must not pause the logo.
    app.fullscreen = true;
    new.run = Some(run(CapacityPhase::Measuring, 1));
    capacity(&mut app, new);
    assert!(app.models.modal.is_some());
    assert!(drawn_screen(&mut app, 110, 40).contains("Validating 524,288 tokens"));
    assert!(app.logo_visible);
}

#[test]
fn a_replacement_probe_of_the_same_model_cannot_inherit_the_cancel_key() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    let model = "qwen4-standard";
    let mut active = status(Some(run(CapacityPhase::Measuring, 1)));
    active.probe_model = Some(model.into());
    capacity(&mut app, active.clone());
    app.probe.model_plan(model.into());
    app.send_probe_requests(&actions);
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
    capacity(&mut app, active.clone());
    assert!(app.probe.modal.is_some());
    active.run.as_mut().unwrap().run_id = "r2".into();
    capacity(&mut app, active);
    assert!(app.probe.modal.is_none());
    press(&mut app, &actions, KeyCode::Char('c'));
    assert!(sent(&mut messages).is_empty());
}

#[test]
fn a_model_probe_does_not_follow_another_models_run_after_reconnection() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    let model = "qwen4-standard";
    let mut plan = status(None);
    plan.probe_model = Some(model.into());
    capacity(&mut app, plan.clone());
    app.probe.model_plan(model.into());
    app.send_probe_requests(&actions);
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
    plan.run = Some(run(CapacityPhase::Measuring, 1));
    capacity(&mut app, plan);
    assert!(app.probe.modal.is_some());

    // The daemon could replace a run before the next status reaches us.
    press(&mut app, &actions, KeyCode::Char('c'));
    assert_eq!(
        sent(&mut messages),
        [CapacityCommand::CancelRun {
            model: "qwen4-standard".into(),
            run_id: "r1".into()
        }]
    );
    let mut replacement = status(Some(run(CapacityPhase::Measuring, 2)));
    replacement.probe_model = Some("qwen4-abliterated".into());
    capacity(&mut app, replacement);
    assert!(app.probe.modal.is_none());
    press(&mut app, &actions, KeyCode::Char('c'));
    assert!(sent(&mut messages).is_empty());
}

/// While a probe runs, the context row reads `probing…` and cannot change;
/// once the probe applies, the chat's limits are read again.
#[test]
fn the_context_row_is_read_only_while_probing_and_reread_after_applied() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.preferences.context_tokens = Some(65_536);
    state.display.context_tokens = 65_536;
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe context", &actions);
    sent(&mut messages);
    capacity(&mut app, status(Some(run(CapacityPhase::Measuring, 2))));
    press(&mut app, &actions, KeyCode::Esc);
    open_chat_context(&mut app, &actions);
    let text = panel_text(&app, 120);
    assert!(text.contains("→ Context  probing…"), "{text}");
    assert!(text.contains(" probing… · up levels"), "{text}");
    assert!(!text.contains("End pins"), "{text}");
    app.set_keymap(crate::keymap::Keymap::test_bindings(&[(
        crate::keymap::Action::AppModelsSave,
        "end ctrl+end",
    )]));
    // Neither the slider nor `p` does anything while a probe runs.
    for code in [
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::Char('p'),
    ] {
        press(&mut app, &actions, code);
    }
    assert!(app.probe.modal.is_none());
    assert_eq!(panel_text(&app, 120), text);
    assert!(sent(&mut messages).is_empty());
    app.key(key(KeyCode::End, KeyModifiers::CONTROL), &actions);
    assert!(app.models.modal.is_none());
    assert!(messages.try_recv().is_err(), "nothing changed");

    let mut applied = run(CapacityPhase::Applied, 6);
    applied.after = Some(summary(589_824, true));
    capacity(&mut app, status(Some(applied)));
    assert!(!app.models.probing);
    app.send_probe_requests(&actions);
    let session = app.session.as_ref().unwrap().id;
    // After the read `/model` asked for when it opened.
    assert!(matches!(
        messages.try_recv().unwrap(),
        Action::CapacityCheck
    ));
    assert!(matches!(
        messages.try_recv().unwrap(),
        Action::ReadChatModels(id) if id == session
    ));
    // Hidden, the result is a notice.
    assert!(
        app.transcript
            .rows(2_000)
            .iter()
            .any(|row| row.to_string().contains("Hardware probe applied")),
    );
}

/// The settings row opens the probe's plan, as `/probe` does: nothing
/// starts before Enter.
#[test]
fn the_settings_probe_row_opens_the_plan() {
    let mut app = attached();
    capacity(&mut app, status(None));
    app.settings = Some(settings::probe_row_modal());
    let (actions, mut messages) = mpsc::channel(8);
    press(&mut app, &actions, KeyCode::Enter);
    assert!(app.settings.is_none());
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(screen.contains(" ▸ Start probe"), "{screen}");
    press(&mut app, &actions, KeyCode::Enter);
    assert!(matches!(
        sent(&mut messages)[..],
        [CapacityCommand::Start(CapacityProbeRequest {
            scope: CapacityScope::Full,
            ..
        })]
    ));
}

/// A host that decides `/probe instances` as `quip probe --instances-only`
/// does.
struct Instances(InstancesCheck);

impl crate::settings::Source for Instances {
    fn open(&self, _paths: &RuntimePaths) -> Result<crate::settings::Snapshot, String> {
        Err("not needed".into())
    }

    fn instances_only(&self, _paths: &RuntimePaths) -> Option<Result<InstancesCheck, String>> {
        Some(Ok(self.0.clone()))
    }
}

/// `/probe instances` starts nothing when `quip probe --instances-only`
/// would not, and says why; when the automatic count would change it starts
/// the full probe that measures it. Without the host's decision the plan
/// says so before anything starts.
#[test]
fn probe_instances_decides_as_the_cli_does() {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    for (message, probe) in [
        (
            "Recommended instances: 2; your saved setting pins 1. Run `quip probe --unpin` to let \
             the probe choose.",
            false,
        ),
        (
            "Recommended instances: 2, production runs 1; measuring the context for the new \
             count.",
            true,
        ),
    ] {
        let mut app = attached();
        app.paths = Some(paths.clone());
        app.settings_source = Some(Arc::new(Instances(InstancesCheck {
            message: message.into(),
            probe,
        })));
        let (actions, mut messages) = mpsc::channel(8);
        // The banner's first read goes out on its own.
        app.send_probe_requests(&actions);
        sent(&mut messages);
        app.command("/probe instances", &actions);
        let commands = sent(&mut messages);
        assert!(
            app.transcript
                .rows(2_000)
                .iter()
                .any(|row| row.to_string().contains(&message[..40])),
        );
        if probe {
            let [CapacityCommand::Start(request)] = &commands[..] else {
                panic!("expected one start, got {commands:?}");
            };
            assert_eq!(request.scope, CapacityScope::Full);
            assert!(app.probe.modal.is_some());
        } else {
            assert!(commands.is_empty(), "{commands:?}");
            assert!(app.probe.modal.is_none());
        }
    }

    let mut app = attached();
    capacity(&mut app, status(None));
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/probe instances", &actions);
    assert_eq!(sent(&mut messages), [CapacityCommand::Status]);
    let screen = drawn_screen(&mut app, 110, 40);
    assert!(
        screen.contains(" This terminal cannot check the instance count by itself: Start probe"),
        "{screen}"
    );
    assert!(screen.contains(" ▸ Start probe"), "{screen}");
}

/// A refused background read, such as an older daemon's, is said once on
/// the status line and never in the transcript; a refused request the user
/// made is a notice.
#[test]
fn a_refused_background_read_is_said_once_on_the_status_line() {
    let mut app = attached();
    let refused = |app: &mut App, requested: bool| {
        app.update(Update::Capacity {
            status: Err("an engine transition is in progress".into()),
            generation: None,
            requested,
        });
    };
    let notices = |app: &mut App| {
        app.transcript
            .rows(2_000)
            .iter()
            .filter(|row| row.to_string().contains("an engine transition"))
            .count()
    };
    refused(&mut app, false);
    assert_eq!(app.status, "an engine transition is in progress");
    app.status.clear();
    for _ in 0..4 {
        refused(&mut app, false);
    }
    assert_eq!(app.status, "");
    assert_eq!(notices(&mut app), 0);
    // An answer resets it, so a later refusal is said again.
    capacity(&mut app, status(None));
    refused(&mut app, false);
    assert_eq!(app.status, "an engine transition is in progress");
    assert_eq!(notices(&mut app), 0);
    refused(&mut app, true);
    assert_eq!(notices(&mut app), 1);
}

/// Capacity is read again in the background when `/model` opens and after
/// a settings save, so a probe started elsewhere or a restarted daemon
/// shows here.
#[test]
fn capacity_is_read_again_when_model_opens_and_after_a_settings_save() {
    let mut app = attached();
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(8);
    app.send_probe_requests(&actions);
    checked(&mut messages);
    app.command("/model", &actions);
    app.event(Event::Key(key(KeyCode::Down, KeyModifiers::NONE)), &actions);
    assert!(checked(&mut messages));
    app.event(Event::Key(key(KeyCode::Down, KeyModifiers::NONE)), &actions);
    assert!(!checked(&mut messages));
    app.models.modal = None;

    app.settings = Some(settings::saved_modal());
    assert!(app.poll_settings(&actions));
    assert!(app.settings.is_none());
    assert!(checked(&mut messages));
}

fn assert_measure_only(app: &mut App) {
    let screen = drawn_screen(app, 120, 32);
    assert!(
        screen.lines().any(|row| row.trim() == "/probe measure"),
        "{screen}"
    );
}

#[test]
fn probe_banner_shows_the_rebound_dismiss_key_only_when_it_works() {
    use crate::keymap::{Action::AppInterrupt, Keymap};
    let mut app = attached();
    app.set_keymap(Keymap::test_bindings(&[(AppInterrupt, "f3")]));
    capacity(&mut app, status(None));
    app.run = Some(running(&app));
    assert_measure_only(&mut app);
    assert!(drawn_screen(&mut app, 120, 32).contains("f3 to interrupt"));

    app.run = None;
    app.editor.set_text("draft").unwrap();
    assert_measure_only(&mut app);
    app.editor.set_text("").unwrap();
    assert!(drawn_screen(&mut app, 120, 32).contains("/probe measure  f3 dismiss"));
    let (actions, _messages) = mpsc::channel(4);
    press(&mut app, &actions, KeyCode::F(3));
    assert!(app.probe.banner.is_none());
}

#[test]
fn probe_banner_omits_dismiss_while_escape_cancels_other_work() {
    let mut app = attached();
    capacity(&mut app, status(None));
    app.mailbox = Some(Box::new(quip_types::MailboxSummary {
        timer: Some(quip_types::ToolInvocationId::new()),
        ..Default::default()
    }));
    assert_measure_only(&mut app);
    app.mailbox = None;
    app.extension_running = Some("hello".into());
    assert_measure_only(&mut app);
    app.extension_running = None;
    let (actions, _messages) = mpsc::channel(4);
    assert!(app.start_compaction("", &actions));
    assert_measure_only(&mut app);
}

/// Escape stops a running `!` command before it dismisses the banner, as
/// the reference agent's abort comes first.
#[test]
fn escape_cancels_a_running_shell_command_before_the_banner() {
    let mut app = attached();
    capacity(&mut app, status(None));
    assert!(app.probe.banner.is_some());
    let (actions, mut messages) = mpsc::channel(8);
    app.editor.set_text("!sleep 10").unwrap();
    press(&mut app, &actions, KeyCode::Enter);
    let Ok(Action::RunShell(request)) = messages.try_recv() else {
        panic!("expected the shell command");
    };
    assert!(app.editor.is_empty());
    assert_measure_only(&mut app);
    press(&mut app, &actions, KeyCode::Esc);
    assert!(matches!(
        messages.try_recv(),
        Ok(Action::CancelShell { id, .. }) if id == request.id
    ));
    assert!(app.probe.banner.is_some());
}

/// A daemon whose llama.cpp engine splits the model across two GPUs, with
/// the ceiling a measurement on one of them sets until a probe.
fn two_gpu_status(measured: bool) -> CapacityStatus {
    let mut status = status(None);
    status.backend = EngineBackend::LlamaCpp;
    status.work = None;
    status.current = Some(CapacitySummary {
        context_tokens: if measured { 765_952 } else { 184_320 },
        memory: vec![MemoryMode::SsdPle],
        gpus: vec![
            "GPU 0 (GPU-e97ced9a…)".into(),
            "GPU 1 (GPU-f3a81c52…)".into(),
        ],
        reason: if measured {
            "measured on 2026-12-12 across 2 GPUs; configured 1,048,576".into()
        } else {
            "measured on 2026-12-09 on 1 GPU; provisional across 2 GPUs until a probe measures \
             them; configured 1,048,576"
                .into()
        },
        ..summary(0, measured)
    });
    status
}

/// `/probe` on two GPUs names them and the longer probe, the summary adds
/// the GPU count, and a provisional ceiling from one GPU's measurement is
/// called that in the summary and the banner, not the conservative
/// default.
#[test]
fn the_probe_plan_and_banner_name_two_gpus_and_a_provisional_ceiling() {
    let state = tempfile::tempdir().unwrap();
    let mut app = attached();
    app.probe = crate::app::probe::Probe::new(Some(state.path()));
    let (actions, _messages) = mpsc::channel(8);
    capacity(&mut app, two_gpu_status(false));
    assert_eq!(
        app.probe.banner.as_deref(),
        Some("Provisional 184,320-token context from 1 GPU. /probe measures it (about 5 min).")
    );
    press(&mut app, &actions, KeyCode::Esc);

    app.command("/probe", &actions);
    let screen = drawn_screen(&mut app, 200, 40);
    for expected in [
        "About 5 minutes, 80 seconds more if the weights are read from disk, at most 40",
        " On 2 GPUs: GPU 0 (GPU-e97ced9a…) and GPU 1 (GPU-f3a81c52…), one copy split by layers.",
        " Now: 184,320 tokens (provisional; measured 2026-12-09 on 1 GPU) · 1 instance · 2 GPUs \
         · SSD-backed embeddings",
    ] {
        assert!(screen.contains(expected), "{expected:?} in\n{screen}");
    }
    press(&mut app, &actions, KeyCode::Esc);

    capacity(&mut app, two_gpu_status(true));
    app.command("/probe", &actions);
    let screen = drawn_screen(&mut app, 200, 40);
    assert!(
        screen.contains(" Now: 765,952 tokens (measured) · 1 instance · 2 GPUs · SSD-backed"),
        "{screen}"
    );

    // One GPU keeps today's texts.
    let mut one = two_gpu_status(true);
    one.current.as_mut().unwrap().gpus.truncate(1);
    capacity(&mut app, one);
    let screen = drawn_screen(&mut app, 200, 40);
    assert!(!screen.contains("On 2 GPUs"), "{screen}");
    assert!(!screen.contains("· 1 GPU"), "{screen}");
    assert!(screen.contains("at most 20"), "{screen}");
}

#[test]
fn a_probe_retry_keeps_the_current_prompt_and_the_previous_limit_distinct() {
    let mut app = attached();
    let (actions, _messages) = mpsc::channel(8);
    app.command("/probe context", &actions);
    let mut current = run(CapacityPhase::Measuring, 6);
    let step = current.progress.as_mut().unwrap();
    step.notice = Some("Attempt 3 · Memory limit reached at 876,544 tokens".into());
    step.probe_eta = Some(CapacityProbeEta {
        seconds: 540,
        with_retries_seconds: 1560,
    });
    step.prefill = Some(quip_types::CapacityPrefill {
        processed: 131_072,
        total: 524_288,
        last_update_seconds: 1,
    });
    capacity(&mut app, status(Some(current)));
    for (width, height) in [(110, 40), (80, 24), (46, 20)] {
        let screen = drawn_screen(&mut app, width, height);
        for text in [
            "Validating 524,288",
            "Prompt 25%",
            "Prompt ETA 1:42",
            "Probe ~9m · ~26m with retries",
            "Attempt 3",
            "Memory limit reached",
            "876,544",
            "cancel probe",
        ] {
            assert!(
                screen.contains(text),
                "{width}x{height} missing {text}\n{screen}"
            );
        }
    }
}

#[test]
fn remote_model_allocation_shows_only_the_connected_hosts_capacity() {
    let mut app = attached();
    let mut paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
    paths.remote = true;
    app.paths = Some(paths);
    let mut state = model_state(&app);
    state.preferences.scoped_models = vec!["qwen-abliterated".into()];
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(8);
    capacity(&mut app, status(None));
    app.command("/model", &actions);
    assert!(!panel_text(&app, 90).contains("GPU Allocation"));
    let mut current = status(None);
    current.backend = EngineBackend::LlamaCpp;
    current.current.as_mut().unwrap().gpus = vec!["GPU 1".into(), "GPU 0".into()];
    capacity(&mut app, current);
    assert!(panel_text(&app, 90).contains("shift+tab to show all"));
    app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions);
    assert!(panel_text(&app, 90).contains("qwen-standard"));
    press(&mut app, &actions, KeyCode::Tab);
    let text = drawn_screen(&mut app, 90, 35);
    for expected in [
        "[GPU Allocation]",
        "GPU 1, GPU 0",
        "262,144 tokens",
        "read-only",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    press(&mut app, &actions, KeyCode::Left);
    app.key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &actions);
    assert!(app.settings.is_none());
    press(&mut app, &actions, KeyCode::Esc);
    assert!(panel_text(&app, 90).contains("[Select Model]"));
    assert!(sent(&mut messages).is_empty());
}
